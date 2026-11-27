use std::{
    collections::BTreeSet,
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tracing::{error, info, warn};

use crate::filesystem::ViewFilesystem;
use crate::runtime::{RuntimeView, discover_fuse_helper};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backing {
    Master,
    Cache,
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct InventoryEntry {
    pub relative_path: PathBuf,
    pub size: u64,
    pub backing: Backing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Warn,
    Fatal,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub check: &'static str,
    pub severity: Severity,
    pub detail: String,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckProfile {
    /// Wait before checking, so kernel dentry/attr caches (1 s TTL in `lookup`/`getattr`)
    /// have expired after a namespace rebuild.
    pub settle: Duration,
    pub max_samples: usize,
    /// How many master-backed files may be read (1 byte) to prove the read path.
    pub master_read_probes: usize,
    pub timeout: Duration,
}

impl CheckProfile {
    pub fn startup() -> Self {
        Self {
            settle: Duration::ZERO,
            max_samples: 12,
            master_read_probes: 2,
            timeout: Duration::from_secs(60),
        }
    }

    pub fn post_refresh() -> Self {
        Self {
            settle: Duration::from_millis(1500),
            max_samples: 12,
            master_read_probes: 0,
            timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MountCheckSpec {
    pub view_id: String,
    pub mount: PathBuf,
    pub inventory: Vec<InventoryEntry>,
    pub selected_count: usize,
    pub read_completion_threshold: u64,
    pub profile: CheckProfile,
}

#[derive(Debug, Clone)]
pub struct MountCheckReport {
    pub view_id: String,
    pub checks_run: usize,
    pub findings: Vec<Finding>,
    pub elapsed: Duration,
}

impl MountCheckReport {
    pub fn is_fatal(&self) -> bool {
        self.findings
            .iter()
            .any(|finding| finding.severity == Severity::Fatal)
    }

    pub fn log(&self, phase: &str) {
        for finding in &self.findings {
            match finding.severity {
                Severity::Fatal => error!(
                    "Mount check ({phase}) view '{}' [{}]: {}",
                    self.view_id, finding.check, finding.detail
                ),
                Severity::Warn => warn!(
                    "Mount check ({phase}) view '{}' [{}]: {}",
                    self.view_id, finding.check, finding.detail
                ),
            }
        }

        if self.findings.is_empty() {
            info!(
                "Mount check ({phase}) passed for view '{}': {} checks in {:?}.",
                self.view_id, self.checks_run, self.elapsed
            );
        } else if self.is_fatal() {
            error!(
                "Mount check ({phase}) FAILED for view '{}': {} findings in {} checks.",
                self.view_id,
                self.findings.len(),
                self.checks_run
            );
        } else {
            warn!(
                "Mount check ({phase}) passed with warnings for view '{}': {} findings in {} checks.",
                self.view_id,
                self.findings.len(),
                self.checks_run
            );
        }
    }
}

#[derive(Default)]
struct Recorder {
    checks_run: usize,
    findings: Vec<Finding>,
}

impl Recorder {
    fn ran(&mut self) {
        self.checks_run += 1;
    }

    fn fail(&mut self, check: &'static str, severity: Severity, detail: impl Into<String>) {
        self.findings.push(Finding {
            check,
            severity,
            detail: detail.into(),
        });
    }
}

fn describe(error: &std::io::Error) -> String {
    if error.raw_os_error() == Some(libc::ENOTCONN) {
        let cleanup = match discover_fuse_helper() {
            Some(helper) => format!("clear with `{} -uz <mount>`", helper.display()),
            None => "no usable fusermount helper was found".to_string(),
        };

        format!("{error} (FUSE daemon is gone; stale mount, {cleanup})")
    } else {
        error.to_string()
    }
}

/// Blocking. Call from `spawn_blocking`, or use [`check_view`] / [`check_all`].
pub fn verify_mount(spec: &MountCheckSpec) -> MountCheckReport {
    let start = Instant::now();
    let mut rec = Recorder::default();

    check_coverage(&mut rec, spec);

    if !spec.profile.settle.is_zero() {
        std::thread::sleep(spec.profile.settle);
    }

    match std::path::absolute(&spec.mount) {
        Ok(mount) => {
            check_mountinfo(&mut rec, spec, &mount);

            if check_root(&mut rec, &mount) {
                check_top_level(&mut rec, spec, &mount);
                check_samples(&mut rec, spec, &mount);
                check_negative_lookup(&mut rec, &mount);
                check_read_only(&mut rec, &mount);
            }
        }
        Err(error) => rec.fail(
            "mount-path",
            Severity::Fatal,
            format!(
                "cannot resolve mount path '{}': {error}",
                spec.mount.display()
            ),
        ),
    }

    MountCheckReport {
        view_id: spec.view_id.clone(),
        checks_run: rec.checks_run,
        findings: rec.findings,
        elapsed: start.elapsed(),
    }
}

fn check_coverage(rec: &mut Recorder, spec: &MountCheckSpec) {
    rec.ran();

    let total = spec.inventory.len();

    if total == 0 && spec.selected_count > 0 {
        rec.fail(
            "coverage",
            Severity::Fatal,
            format!(
                "{} items are selected but the namespace has no files (check path mappings)",
                spec.selected_count
            ),
        );
    } else if spec.selected_count > total {
        rec.fail(
            "coverage",
            Severity::Warn,
            format!(
                "{} of {} selected items are not in the namespace (no path mapping, or duplicate paths)",
                spec.selected_count - total,
                spec.selected_count
            ),
        );
    }

    let unavailable: Vec<&InventoryEntry> = spec
        .inventory
        .iter()
        .filter(|entry| entry.backing == Backing::Unavailable)
        .collect();

    if !unavailable.is_empty() {
        let examples = unavailable
            .iter()
            .take(3)
            .map(|entry| entry.relative_path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");

        rec.fail(
            "coverage",
            Severity::Warn,
            format!(
                "{} files are listed but have no readable content (master offline and not cached), e.g. {examples}",
                unavailable.len()
            ),
        );
    }

    let zero_size = spec
        .inventory
        .iter()
        .filter(|entry| entry.size == 0)
        .count();

    if zero_size > 0 {
        rec.fail(
            "coverage",
            Severity::Warn,
            format!("{zero_size} files report size 0 (metadata was unavailable when the namespace was built)"),
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct MountEntry {
    fstype: String,
    source: String,
    options: String,
}

/// Decode the octal escapes (`\040` for a space, etc.) used in /proc/self/mountinfo.
pub(crate) fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..=index + 3]
                .iter()
                .all(|byte| (b'0'..=b'7').contains(byte))
        {
            let value = u32::from(bytes[index + 1] - b'0') * 64
                + u32::from(bytes[index + 2] - b'0') * 8
                + u32::from(bytes[index + 3] - b'0');

            if let Ok(value) = u8::try_from(value) {
                out.push(value);
                index += 4;
                continue;
            }
        }

        out.push(bytes[index]);
        index += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

/// Returns the top-most mount at any of `candidates` (later lines shadow earlier ones).
fn find_mount(contents: &str, candidates: &[PathBuf]) -> Option<MountEntry> {
    let mut found = None;

    for line in contents.lines() {
        let Some((head, tail)) = line.split_once(" - ") else {
            continue;
        };

        let mut head_fields = head.split_whitespace();
        let Some(mount_point) = head_fields.nth(4) else {
            continue;
        };
        let options = head_fields.next().unwrap_or("").to_string();
        let mount_point = unescape_mountinfo(mount_point);

        if !candidates
            .iter()
            .any(|candidate| candidate.as_path() == Path::new(&mount_point))
        {
            continue;
        }

        let mut tail_fields = tail.split_whitespace();
        let (Some(fstype), Some(source)) = (tail_fields.next(), tail_fields.next()) else {
            continue;
        };

        found = Some(MountEntry {
            fstype: fstype.to_string(),
            source: unescape_mountinfo(source),
            options,
        });
    }

    found
}

/// Looks up a mount using only the supplied mountinfo contents.
/// Does not access or canonicalize any filesystem mountpoint.
fn find_mount_exact(contents: &str, mount: &Path) -> Option<MountEntry> {
    find_mount(contents, &[mount.to_path_buf()])
}

/// Checks mount presence using mountinfo only; never accesses the mount path.
pub(crate) fn mount_present_exact(mount: &Path) -> std::io::Result<bool> {
    let contents = fs::read_to_string("/proc/self/mountinfo")?;
    Ok(find_mount_exact(&contents, mount).is_some())
}

/// Returns the mount entry currently occupying `mount`, if any.
pub fn current_mount(mount: &Path) -> std::io::Result<Option<MountEntry>> {
    let contents = fs::read_to_string("/proc/self/mountinfo")?;

    let mut candidates = vec![mount.to_path_buf()];

    if let Ok(real) = fs::canonicalize(mount) {
        if real.as_path() != mount {
            candidates.push(real);
        }
    }

    Ok(find_mount(&contents, &candidates))
}

/// Unmount a stale Jellyfin Policy Cache FUSE mount.
///
/// This function will refuse to touch the mount unless the currently
/// mounted filesystem is both FUSE and has the exact expected Jellyfin
/// Policy Cache source for `view_id`.
pub fn auto_unmount_stale(mount: &Path, view_id: &str) -> Result<(), String> {
    let expected_source = format!("jellyfin-policy-cache-{view_id}");

    let entry =
        current_mount(mount).map_err(|error| format!("cannot inspect mount table: {error}"))?;

    let Some(entry) = entry else {
        return Ok(());
    };

    if !entry.fstype.starts_with("fuse") {
        return Err(format!(
            "refusing to unmount '{}': filesystem type is '{}', not FUSE",
            mount.display(),
            entry.fstype
        ));
    }

    if entry.source != expected_source {
        return Err(format!(
            "refusing to unmount '{}': mount source is '{}', expected '{}'",
            mount.display(),
            entry.source,
            expected_source
        ));
    }

    warn!(
        "Removing stale Jellyfin Policy Cache mount '{}' (source '{}').",
        mount.display(),
        entry.source
    );

    let helper = discover_fuse_helper().ok_or_else(|| {
        "cannot remove stale FUSE mount: no usable fusermount helper was found".to_string()
    })?;

    let helper_name = helper.display().to_string();

    let output = std::process::Command::new(&helper)
        .args(["-uz"])
        .arg(mount)
        .output()
        .map_err(|error| {
            format!(
                "failed to execute '{}' for '{}': {error}",
                helper_name,
                mount.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();

        return Err(if stderr.is_empty() {
            format!(
                "'{}' failed for '{}' with {}",
                helper_name,
                mount.display(),
                output.status
            )
        } else {
            format!(
                "'{}' failed for '{}': {}",
                helper_name,
                mount.display(),
                stderr
            )
        });
    }

    if current_mount(mount)
        .map_err(|error| format!("cannot verify mount removal: {error}"))?
        .is_some()
    {
        return Err(format!(
            "'{helper_name}' reported success, but '{}' is still mounted",
            mount.display()
        ));
    }

    info!(
        "Removed stale Jellyfin Policy Cache mount '{}'.",
        mount.display()
    );

    Ok(())
}
fn check_mountinfo(rec: &mut Recorder, spec: &MountCheckSpec, mount: &Path) {
    rec.ran();

    let expected_source = format!("jellyfin-policy-cache-{}", spec.view_id);

    let entry = match current_mount(mount) {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            rec.fail(
                "mountinfo",
                Severity::Fatal,
                format!("no mount found at '{}'", mount.display()),
            );
            return;
        }
        Err(error) => {
            rec.fail(
                "mountinfo",
                Severity::Warn,
                format!("cannot read /proc/self/mountinfo: {error}"),
            );
            return;
        }
    };

    if !entry.fstype.starts_with("fuse") {
        rec.fail(
            "mountinfo",
            Severity::Fatal,
            format!(
                "'{}' is a '{}' mount, expected FUSE",
                mount.display(),
                entry.fstype
            ),
        );
    }

    if entry.source != expected_source {
        rec.fail(
            "mountinfo",
            Severity::Fatal,
            format!(
                "mount source is '{}', expected '{expected_source}' (another filesystem is mounted here)",
                entry.source
            ),
        );
    }

    if !entry.options.split(',').any(|option| option == "ro") {
        rec.fail(
            "mountinfo",
            Severity::Fatal,
            format!("mount is not read-only (options: {})", entry.options),
        );
    }
}

/// Returns false when the root is unusable and further checks would only add noise.
fn check_root(rec: &mut Recorder, mount: &Path) -> bool {
    rec.ran();

    let metadata = match fs::metadata(mount) {
        Ok(metadata) => metadata,
        Err(error) => {
            rec.fail(
                "root",
                Severity::Fatal,
                format!("stat '{}' failed: {}", mount.display(), describe(&error)),
            );
            return false;
        }
    };

    if !metadata.is_dir() {
        rec.fail(
            "root",
            Severity::Fatal,
            format!("'{}' is not a directory", mount.display()),
        );
        return false;
    }

    if let Some(parent) = mount.parent() {
        match fs::metadata(parent) {
            Ok(parent_metadata) if parent_metadata.dev() == metadata.dev() => rec.fail(
                "root",
                Severity::Fatal,
                "mount point is on the same device as its parent; the FUSE mount is not active",
            ),
            Ok(_) => {}
            Err(error) => rec.fail(
                "root",
                Severity::Warn,
                format!("cannot stat parent of mount point: {error}"),
            ),
        }
    }

    true
}

fn check_top_level(rec: &mut Recorder, spec: &MountCheckSpec, mount: &Path) {
    rec.ran();

    let expected: BTreeSet<String> = spec
        .inventory
        .iter()
        .filter_map(|entry| entry.relative_path.components().next())
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();

    let entries = match fs::read_dir(mount) {
        Ok(entries) => entries,
        Err(error) => {
            rec.fail(
                "top-level",
                Severity::Fatal,
                format!("readdir on mount failed: {}", describe(&error)),
            );
            return;
        }
    };

    let mut actual = BTreeSet::new();

    for entry in entries {
        match entry {
            Ok(entry) => {
                actual.insert(entry.file_name().to_string_lossy().into_owned());
            }
            Err(error) => {
                rec.fail(
                    "top-level",
                    Severity::Fatal,
                    format!("readdir entry failed: {}", describe(&error)),
                );
                return;
            }
        }
    }

    let missing: Vec<&String> = expected.difference(&actual).collect();
    let extra: Vec<&String> = actual.difference(&expected).collect();

    if !missing.is_empty() {
        rec.fail(
            "top-level",
            Severity::Fatal,
            format!(
                "{} top-level entries in the namespace are not visible through the mount, e.g. {:?}",
                missing.len(),
                missing.iter().take(3).collect::<Vec<_>>()
            ),
        );
    }

    if !extra.is_empty() {
        rec.fail(
            "top-level",
            Severity::Warn,
            format!(
                "{} entries are visible through the mount but not in the namespace, e.g. {:?}",
                extra.len(),
                extra.iter().take(3).collect::<Vec<_>>()
            ),
        );
    }

    if expected.is_empty() && actual.is_empty() {
        rec.fail("top-level", Severity::Warn, "the view is empty");
    }
}

/// Evenly spaced picks across the path-sorted inventory, always including first and last.
fn pick_samples(inventory: &[InventoryEntry], max: usize) -> Vec<&InventoryEntry> {
    if inventory.is_empty() || max == 0 {
        return Vec::new();
    }

    let mut sorted: Vec<&InventoryEntry> = inventory.iter().collect();
    sorted.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

    if sorted.len() <= max {
        return sorted;
    }

    let divisor = (max - 1).max(1);
    let mut picked: Vec<&InventoryEntry> = (0..max)
        .map(|index| sorted[index * (sorted.len() - 1) / divisor])
        .collect();

    picked.dedup_by(|a, b| a.relative_path == b.relative_path);
    picked
}

fn check_samples(rec: &mut Recorder, spec: &MountCheckSpec, mount: &Path) {
    // The kernel may read ahead far more than the 1 byte we ask for; keep well clear of
    // the read-completion threshold that schedules an automatic refresh.
    const READAHEAD_MARGIN: u64 = 8 * 1024 * 1024;

    let mut master_probes_left = spec.profile.master_read_probes;

    for entry in pick_samples(&spec.inventory, spec.profile.max_samples) {
        let path = mount.join(&entry.relative_path);
        let shown = entry.relative_path.display();

        rec.ran();

        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                rec.fail(
                    "sample-stat",
                    Severity::Fatal,
                    format!(
                        "'{shown}' is in the namespace but stat via the mount failed: {}",
                        describe(&error)
                    ),
                );
                continue;
            }
        };

        if !metadata.is_file() {
            rec.fail(
                "sample-stat",
                Severity::Fatal,
                format!("'{shown}' is not a regular file through the mount"),
            );
            continue;
        }

        if metadata.len() != entry.size {
            rec.fail(
                "sample-size",
                Severity::Warn,
                format!(
                    "'{shown}' reports {} bytes through the mount, namespace has {}",
                    metadata.len(),
                    entry.size
                ),
            );
        }

        let large_enough = entry.size
            > spec
                .read_completion_threshold
                .saturating_add(READAHEAD_MARGIN);

        let probe = large_enough
            && match entry.backing {
                Backing::Unavailable => false,
                Backing::Cache => true,
                Backing::Master => {
                    if master_probes_left > 0 {
                        master_probes_left -= 1;
                        true
                    } else {
                        false
                    }
                }
            };

        if !probe {
            continue;
        }

        rec.ran();

        match fs::File::open(&path) {
            Ok(mut file) => {
                let mut byte = [0u8; 1];

                match file.read(&mut byte) {
                    Ok(0) => rec.fail(
                        "sample-read",
                        Severity::Fatal,
                        format!("'{shown}' read returned EOF for a {} byte file", entry.size),
                    ),
                    Ok(_) => {}
                    Err(error) => rec.fail(
                        "sample-read",
                        Severity::Fatal,
                        format!("'{shown}' read failed: {}", describe(&error)),
                    ),
                }
            }
            Err(error) => rec.fail(
                "sample-read",
                Severity::Fatal,
                format!("'{shown}' open failed: {}", describe(&error)),
            ),
        }
    }
}

fn check_negative_lookup(rec: &mut Recorder, mount: &Path) {
    rec.ran();

    let probe = mount.join(format!(".jpc-mount-check-missing-{}", std::process::id()));

    match fs::symlink_metadata(&probe) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => rec.fail(
            "negative-lookup",
            Severity::Fatal,
            format!(
                "lookup of a missing name returned '{}' instead of ENOENT",
                describe(&error)
            ),
        ),
        Ok(_) => rec.fail(
            "negative-lookup",
            Severity::Fatal,
            "a name that cannot exist was found through the mount",
        ),
    }
}

fn check_read_only(rec: &mut Recorder, mount: &Path) {
    rec.ran();

    let probe = mount.join(format!(".jpc-mount-check-write-{}", std::process::id()));

    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            rec.fail(
                "read-only",
                Severity::Fatal,
                "the mount accepted a file creation; it must be read-only",
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::ReadOnlyFilesystem => {}
        Err(error) => rec.fail(
            "read-only",
            Severity::Warn,
            format!(
                "file creation was refused with '{error}', expected a read-only filesystem error"
            ),
        ),
    }
}

fn synthetic_failure(view_id: String, detail: String, started: Instant) -> MountCheckReport {
    MountCheckReport {
        view_id,
        checks_run: 0,
        findings: vec![Finding {
            check: "runner",
            severity: Severity::Fatal,
            detail,
        }],
        elapsed: started.elapsed(),
    }
}

/// Runs the checks on a blocking thread with a hard timeout.
///
/// If a FUSE request hangs, the timeout fires and the report is fatal, but the blocking
/// thread stays stuck in the kernel until the request completes or the mount is torn down.
pub async fn check_view(
    filesystem: ViewFilesystem,
    view_id: String,
    mount: String,
    selected_count: usize,
    profile: CheckProfile,
) -> MountCheckReport {
    let started = Instant::now();
    let timeout = profile.timeout;
    let task_view_id = view_id.clone();

    let task = tokio::task::spawn_blocking(move || {
        let spec = MountCheckSpec {
            view_id: task_view_id,
            mount: PathBuf::from(mount),
            inventory: filesystem.file_inventory(),
            selected_count,
            read_completion_threshold: filesystem.read_completion_threshold(),
            profile,
        };

        verify_mount(&spec)
    });

    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(report)) => report,
        Ok(Err(error)) => synthetic_failure(
            view_id,
            format!("mount check task failed: {error}"),
            started,
        ),
        Err(_) => synthetic_failure(
            view_id,
            format!(
                "mount check did not finish within {timeout:?}; a FUSE request is probably hung"
            ),
            started,
        ),
    }
}

/// Checks every view one at a time (no I/O stampede). Reports are in `views` order.
pub async fn check_all(views: &[RuntimeView], profile: CheckProfile) -> Vec<MountCheckReport> {
    let mut reports = Vec::with_capacity(views.len());

    for view in views {
        reports.push(
            check_view(
                view.filesystem.clone(),
                view.application.view.id.clone(),
                view.application.view.mount.clone(),
                view.application.selected.len(),
                profile,
            )
            .await,
        );
    }

    reports
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> InventoryEntry {
        InventoryEntry {
            relative_path: PathBuf::from(path),
            size: 1,
            backing: Backing::Master,
        }
    }

    #[test]
    fn unescapes_octal_sequences() {
        assert_eq!(unescape_mountinfo("/mnt/my\\040view"), "/mnt/my view");
        assert_eq!(unescape_mountinfo("/mnt/plain"), "/mnt/plain");
        assert_eq!(unescape_mountinfo("/mnt/odd\\9"), "/mnt/odd\\9");
    }

    #[test]
    fn find_mount_returns_topmost_match() {
        let contents = "\
36 35 0:30 / /mnt/tv rw,relatime shared:1 - ext4 /dev/sda1 rw
45 30 0:41 / /mnt/tv ro,nosuid,nodev,relatime shared:99 - fuse jellyfin-policy-cache-tv ro,user_id=1000
46 30 0:42 / /mnt/other ro shared:100 - fuse other ro
";

        let found = find_mount(contents, &[PathBuf::from("/mnt/tv")]).expect("mount found");

        assert_eq!(found.fstype, "fuse");
        assert_eq!(found.source, "jellyfin-policy-cache-tv");
        assert!(found.options.split(',').any(|option| option == "ro"));
        assert!(find_mount(contents, &[PathBuf::from("/mnt/missing")]).is_none());
    }

    #[test]
    fn find_mount_exact_matches_only_the_supplied_mountpoint() {
        let contents = "\
36 35 0:30 / /mnt/tv rw,relatime shared:1 - ext4 /dev/sda1 rw
45 30 0:41 / /mnt/tv ro,nosuid,nodev shared:99 - fuse jellyfin-policy-cache-tv ro
46 30 0:42 / /mnt/tv-extra rw - nfs4 server:/media rw
";

        let found = find_mount_exact(contents, Path::new("/mnt/tv")).expect("mount found");

        assert_eq!(found.fstype, "fuse");
        assert_eq!(found.source, "jellyfin-policy-cache-tv");

        assert!(find_mount_exact(contents, Path::new("/mnt/t")).is_none());
        assert!(find_mount_exact(contents, Path::new("/mnt/missing")).is_none());
    }

    #[test]
    fn find_mount_exact_handles_escaped_mountpoint() {
        let contents = "45 30 0:41 / /mnt/my\\040media ro - nfs4 server:/media ro\n";

        let found = find_mount_exact(contents, Path::new("/mnt/my media"))
            .expect("escaped mountpoint found");

        assert_eq!(found.fstype, "nfs4");
        assert_eq!(found.source, "server:/media");
    }

    #[test]
    fn samples_include_first_and_last_and_respect_max() {
        let inventory: Vec<InventoryEntry> = (0..100).map(|i| entry(&format!("f{i:03}"))).collect();
        let picked = pick_samples(&inventory, 5);

        assert_eq!(picked.len(), 5);
        assert_eq!(picked.first().unwrap().relative_path, PathBuf::from("f000"));
        assert_eq!(picked.last().unwrap().relative_path, PathBuf::from("f099"));
    }

    #[test]
    fn samples_handle_small_and_empty_inventories() {
        assert!(pick_samples(&[], 5).is_empty());
        assert_eq!(pick_samples(&[entry("a"), entry("b")], 5).len(), 2);
        assert_eq!(
            pick_samples(&[entry("a"), entry("b"), entry("c")], 1).len(),
            1
        );
    }

    #[test]
    fn find_mount_returns_expected_jellyfin_policy_cache_source() {
        let contents = "\
36 35 0:30 / /mnt/tv rw,relatime shared:1 - ext4 /dev/sda1 rw
45 30 0:41 / /mnt/tv ro,nosuid,nodev,relatime shared:99 - fuse jellyfin-policy-cache-tv ro,user_id=1000
";

        let found = find_mount(contents, &[PathBuf::from("/mnt/tv")]).expect("mount found");

        assert!(found.fstype.starts_with("fuse"));
        assert_eq!(found.source, "jellyfin-policy-cache-tv");
    }

    #[test]
    fn find_mount_rejects_unrelated_fuse_source() {
        let contents = "\
45 30 0:41 / /mnt/tv ro,nosuid,nodev,relatime shared:99 - fuse sshfs-other ro,user_id=1000
";

        let found = find_mount(contents, &[PathBuf::from("/mnt/tv")]).expect("mount found");

        assert!(!(found.fstype.starts_with("fuse") && found.source == "jellyfin-policy-cache-tv"));
    }
}
