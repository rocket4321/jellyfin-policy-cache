use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use crate::config::MasterConfig;

const FORMAT_VERSION: u32 = 1;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn ensure_snapshot_directory(path: &Path) -> std::io::Result<()> {
    let mut current = PathBuf::new();

    for component in path.components() {
        match component {
            std::path::Component::RootDir => current.push("/"),
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(name) => current.push(name),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "snapshot directory contains an unsupported path component",
                ));
            }
        }

        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                tracing::warn!(
                    "Snapshot creation path traverses symlinked directory '{}'.",
                    current.display()
                );
                if !fs::metadata(&current)?.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("snapshot path '{}' is not a directory", current.display()),
                    ));
                }
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("snapshot path '{}' is not a directory", current.display()),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }

                let metadata = fs::symlink_metadata(&current)?;
                if metadata.file_type().is_symlink() {
                    tracing::warn!(
                        "Snapshot creation path traverses symlinked directory '{}'.",
                        current.display()
                    );
                    if !fs::metadata(&current)?.is_dir() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::NotADirectory,
                            format!("snapshot path '{}' is not a directory", current.display()),
                        ));
                    }
                } else if !metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("snapshot path '{}' is not a directory", current.display()),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}

type SnapshotResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const MAX_SCAN_REPORTS_PER_TARGET: usize = 30;
const MAX_SCAN_ISSUES: usize = 100;

struct ScanLog {
    target: String,
    scan_type: Option<&'static str>,
    started: Timestamp,
    issues: Vec<String>,
    omitted_issues: usize,
    skipped: usize,
    cycles: usize,
}

impl ScanLog {
    fn new(target: String) -> Self {
        Self {
            target,
            scan_type: None,
            started: Timestamp::now(),
            issues: Vec::new(),
            omitted_issues: 0,
            skipped: 0,
            cycles: 0,
        }
    }

    fn record_issue(&mut self, issue: String) {
        if self.issues.len() < MAX_SCAN_ISSUES {
            self.issues.push(issue);
        } else {
            self.omitted_issues += 1;
        }
    }

    fn skip(&mut self, reason: &str, path: &Path) {
        self.skipped += 1;
        self.record_issue(format!("[SKIPPED] {reason}: {}", path.display()));
    }

    fn cycle(&mut self, path: &Path) {
        self.cycles += 1;
        self.record_issue(format!("[SKIPPED CYCLE] {}", path.display()));
    }

    fn write(
        &self,
        dir: &Path,
        outcome: &str,
        count: usize,
        error: Option<&str>,
    ) -> SnapshotResult<PathBuf> {
        ensure_snapshot_directory(dir)?;

        let safe: String = self
            .target
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();

        let safe = if safe.is_empty() { "scan" } else { &safe };

        let (path, mut file) = loop {
            let n = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(
                "{safe}.namespace-scan-{}-{}-{n}.log",
                Timestamp::now().strftime("%Y%m%dT%H%M%S%.fZ"),
                std::process::id()
            ));

            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => break (path, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };

        writeln!(file, "Namespace scan report")?;
        writeln!(file, "Target: {}", self.target)?;
        if let Some(scan_type) = self.scan_type {
            writeln!(file, "Scan type: {scan_type}")?;
        }
        writeln!(file, "Started: {}", self.started)?;
        writeln!(file, "Finished: {}", Timestamp::now())?;
        writeln!(file, "Outcome: {outcome}")?;
        writeln!(file, "Entries discovered: {count}")?;
        writeln!(file, "Skipped entries: {}", self.skipped)?;
        writeln!(file, "Directory cycles: {}", self.cycles)?;

        if let Some(error) = error {
            writeln!(file, "Failure: {error}")?;
        }

        if !self.issues.is_empty() {
            writeln!(file, "\nIssues:")?;
            for issue in &self.issues {
                writeln!(file, "{issue}")?;
            }
        }

        if self.omitted_issues > 0 {
            writeln!(file, "Additional issues omitted: {}", self.omitted_issues)?;
        }

        file.sync_all()?;

        if let Err(error) = prune_scan_reports(dir, safe, &path) {
            tracing::warn!(
                "Could not prune old namespace scan reports for target '{}': {}",
                self.target,
                error
            );
        }

        Ok(path)
    }
}

fn prune_scan_reports(dir: &Path, safe_target: &str, current: &Path) -> io::Result<()> {
    let prefix = format!("{safe_target}.namespace-scan-");

    let mut reports = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        let file_type = entry.file_type()?;

        if file_type.is_file()
            && entry.file_name().to_string_lossy().starts_with(&prefix)
            && path.extension().is_some_and(|extension| extension == "log")
        {
            reports.push(path);
        }
    }

    // The existing filenames contain sortable UTC timestamps.
    reports.sort_unstable_by(|a, b| a.file_name().cmp(&b.file_name()));

    while reports.len() > MAX_SCAN_REPORTS_PER_TARGET {
        let oldest_index = reports
            .iter()
            .position(|path| path != current)
            .ok_or_else(|| {
                io::Error::other("cannot identify an old namespace scan report to prune")
            })?;

        let oldest = reports.remove(oldest_index);
        fs::remove_file(oldest)?;
    }

    Ok(())
}

struct ScanProgress {
    label: String,
    started: Instant,
    last_log: Instant,
    entries: usize,
}

impl ScanProgress {
    fn new(label: impl Into<String>) -> Self {
        let label = label.into();
        let started = Instant::now();

        tracing::info!("Starting {} scan.", label);

        Self {
            label,
            started,
            last_log: started,
            entries: 0,
        }
    }

    fn record_entry(&mut self) {
        self.entries += 1;

        let now = Instant::now();
        if now.duration_since(self.last_log) >= Duration::from_secs(15) {
            let elapsed = now.duration_since(self.started).as_secs_f64();
            let rate = self.entries as f64 / elapsed.max(0.001);

            tracing::info!(
                "{} scan progress: {} entries discovered, {:.1}s elapsed, {:.1} entries/s average.",
                self.label,
                self.entries,
                elapsed,
                rate
            );

            self.last_log = now;
        }
    }

    fn finish(&self) {
        let elapsed = self.started.elapsed().as_secs_f64();

        tracing::info!(
            "{} scan completed: {} entries in {:.1}s ({:.1} entries/s average).",
            self.label,
            self.entries,
            elapsed,
            self.entries as f64 / elapsed.max(0.001)
        );
    }
}

fn finish_scan_log<T>(
    result: SnapshotResult<T>,
    report: &ScanLog,
    dir: &Path,
    count: usize,
    registry: &crate::status::NamespaceScanRegistry,
) -> SnapshotResult<T> {
    let failure = result.as_ref().err().map(ToString::to_string);

    crate::status::record_namespace_scan(
        registry,
        &report.target,
        if result.is_ok() { "success" } else { "failed" },
        count,
        report.skipped,
        report.cycles,
        failure.clone(),
    );

    if let Err(error) = report.write(
        dir,
        if result.is_ok() { "SUCCESS" } else { "FAILED" },
        count,
        failure.as_deref(),
    ) {
        tracing::warn!(
            "Could not write namespace scan report for target '{}' in '{}': {}",
            report.target,
            dir.display(),
            error
        );
    }

    result
}

fn write_snapshot_atomically(path: &Path, bytes: &[u8]) -> SnapshotResult<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_snapshot_directory(parent)?;
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();

    let (temp_path, mut file) = loop {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".{file_name}.{}.{}.tmp",
            std::process::id(),
            counter
        ));

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
        {
            Ok(file) => break (temp_path, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };

    let result: SnapshotResult<()> = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);

        fs::rename(&temp_path, path)?;
        File::open(parent)?.sync_all()?;

        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }

    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Directory,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NamespaceEntry {
    /// Full Jellyfin-visible path, e.g. /media/movies/example.mkv.
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanoseconds: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MappingIdentity {
    jellyfin: String,
    local: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespaceSnapshot {
    format_version: u32,
    pub master_id: String,
    mappings: Vec<MappingIdentity>,
    pub saved_at: Timestamp,
    pub entries: Vec<NamespaceEntry>,
    #[serde(default)]
    reflection_scope: Option<ReflectionScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ReflectionScope {
    root: String,
    subpaths: Vec<String>,
}

fn reflection_snapshot_path(base_dir: &Path, reflection_id: &str) -> PathBuf {
    base_dir.join(format!("{reflection_id}.reflection.namespace.json"))
}

fn validate_reflection_snapshot(
    snapshot: &NamespaceSnapshot,
    master: &MasterConfig,
    root: &Path,
    subpaths: &[String],
) -> SnapshotResult<()> {
    if snapshot.format_version != FORMAT_VERSION {
        return Err(format!(
            "unsupported namespace snapshot format version {}",
            snapshot.format_version
        )
        .into());
    }

    if snapshot.master_id != master.id {
        return Err("reflection snapshot master ID does not match configuration".into());
    }

    if snapshot.mappings != mapping_identity(master) {
        return Err("reflection snapshot mappings do not match configuration".into());
    }

    let jellyfin_root = master
        .resolve_jellyfin_path(root)
        .ok_or("reflection snapshot root does not match a master path mapping")?;

    let expected_scope = ReflectionScope {
        root: root.to_string_lossy().into_owned(),
        subpaths: subpaths.to_vec(),
    };
    if snapshot.reflection_scope.as_ref() != Some(&expected_scope) {
        return Err("reflection snapshot scope does not match configuration".into());
    }

    let mut seen_paths = std::collections::HashSet::new();
    for entry in &snapshot.entries {
        let path = Path::new(&entry.path);

        if !path.is_absolute()
            || path.components().any(|component| {
                matches!(
                    component,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
        {
            return Err(format!(
                "reflection snapshot contains a non-normalized absolute path: {}",
                entry.path
            )
            .into());
        }

        let relative = path.strip_prefix(&jellyfin_root).map_err(|_| {
            format!(
                "reflection snapshot path is outside configured reflection root: {}",
                entry.path
            )
        })?;

        if relative.as_os_str().is_empty() {
            return Err("reflection snapshot must not contain the reflection root itself".into());
        }

        let in_subpaths = subpaths.is_empty()
            || subpaths.iter().any(|subpath| {
                let subpath = Path::new(subpath);
                relative.starts_with(subpath) || subpath.starts_with(relative)
            });

        if !in_subpaths {
            return Err(format!(
                "reflection snapshot path is outside configured reflection subpaths: {}",
                entry.path
            )
            .into());
        }

        if !seen_paths.insert(path.to_path_buf()) {
            return Err(format!(
                "reflection snapshot contains a duplicate path: {}",
                entry.path
            )
            .into());
        }

        if entry.modified_nanoseconds >= 1_000_000_000 {
            return Err(format!(
                "reflection snapshot contains invalid nanoseconds for path: {}",
                entry.path
            )
            .into());
        }
    }

    Ok(())
}

/// Persist a reflection-scoped namespace under a reflection-specific filename.
pub fn save_reflection(
    base_dir: &Path,
    reflection_id: &str,
    master: &MasterConfig,
    root: &Path,
    subpaths: &[String],
    snapshot: &NamespaceSnapshot,
) -> SnapshotResult<()> {
    validate_reflection_snapshot(snapshot, master, root, subpaths)?;

    let path = reflection_snapshot_path(base_dir, reflection_id);
    let bytes = serde_json::to_vec_pretty(snapshot)?;

    write_snapshot_atomically(&path, &bytes)
}

/// Load a reflection snapshot only when its configured scope still matches.
pub fn load_reflection(
    base_dir: &Path,
    reflection_id: &str,
    master: &MasterConfig,
    root: &Path,
    subpaths: &[String],
) -> SnapshotResult<NamespaceSnapshot> {
    let bytes = fs::read(reflection_snapshot_path(base_dir, reflection_id))?;
    let snapshot: NamespaceSnapshot = serde_json::from_slice(&bytes)?;

    validate_reflection_snapshot(&snapshot, master, root, subpaths)?;
    Ok(snapshot)
}

/// Filter a full master snapshot to the namespace exposed by one reflection.
/// Entry paths remain in their original Jellyfin namespace so cache lookup
/// can still resolve them against the master mappings.
pub fn filter_reflection(
    snapshot: &NamespaceSnapshot,
    root: &str,
    subpaths: &[String],
) -> SnapshotResult<NamespaceSnapshot> {
    let root = Path::new(root);
    if !root.is_absolute()
        || root
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("reflection root must be an absolute normalized path".into());
    }

    let mut selected = Vec::new();

    for entry in &snapshot.entries {
        let path = Path::new(&entry.path);
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };

        if relative.as_os_str().is_empty() {
            continue;
        }

        let include = subpaths.is_empty()
            || subpaths.iter().any(|subpath| {
                let subpath = Path::new(subpath);
                relative.starts_with(subpath) || subpath.starts_with(relative)
            });

        if include {
            selected.push(entry.clone());
        }
    }

    let mut filtered = snapshot.clone();
    filtered.entries = selected;
    Ok(filtered)
}

/// Restore missing file sizes from the corresponding master's saved inventory.
/// Paths are Jellyfin-visible paths and must match exactly.
pub fn enrich_reflection_sizes(
    snapshot: &mut NamespaceSnapshot,
    master_files: &std::collections::HashMap<String, crate::library_snapshot::MasterFileMetadata>,
) -> usize {
    let mut enriched = 0;

    for entry in &mut snapshot.entries {
        if entry.kind != EntryKind::File || entry.size != 0 {
            continue;
        }

        if let Some(metadata) = master_files.get(&entry.path) {
            // A zero-sized inventory record may represent a legitimate empty file.
            if metadata.size != 0 {
                entry.size = metadata.size;
                enriched += 1;
            }
        }
    }

    enriched
}

fn master_snapshot_path(base_dir: &Path, master: &MasterConfig) -> PathBuf {
    base_dir.join(format!("{}.namespace.json", master.id))
}

fn validate_master_snapshot(
    snapshot: &NamespaceSnapshot,
    master: &MasterConfig,
) -> SnapshotResult<()> {
    if snapshot.format_version != FORMAT_VERSION {
        return Err(format!(
            "unsupported namespace snapshot format version {}",
            snapshot.format_version
        )
        .into());
    }
    if snapshot.master_id != master.id {
        return Err("namespace snapshot master ID does not match configuration".into());
    }
    if snapshot.mappings != mapping_identity(master) {
        return Err("namespace snapshot mappings do not match configuration".into());
    }
    if snapshot.reflection_scope.is_some() {
        return Err("full-master snapshot contains reflection scope".into());
    }

    let mut seen = std::collections::HashSet::new();
    for entry in &snapshot.entries {
        let path = Path::new(&entry.path);
        if !path.is_absolute() || master.resolve_local_path_with_mapping(path).is_none() {
            return Err(format!(
                "namespace snapshot path is outside configured mappings: {}",
                entry.path
            )
            .into());
        }
        if !seen.insert(path.to_path_buf()) {
            return Err(format!("duplicate namespace snapshot path: {}", entry.path).into());
        }
        if entry.modified_nanoseconds >= 1_000_000_000 {
            return Err(format!("invalid timestamp nanoseconds for path: {}", entry.path).into());
        }
    }
    Ok(())
}

/// Atomically persist a validated full-master namespace snapshot.
pub fn save_master(
    base_dir: &Path,
    master: &MasterConfig,
    snapshot: &NamespaceSnapshot,
) -> SnapshotResult<()> {
    validate_master_snapshot(snapshot, master)?;
    let path = master_snapshot_path(base_dir, master);
    let bytes = serde_json::to_vec_pretty(snapshot)?;

    write_snapshot_atomically(&path, &bytes)
}

/// Load a full-master snapshot only when its master and mappings still match.
pub fn load_master(base_dir: &Path, master: &MasterConfig) -> SnapshotResult<NamespaceSnapshot> {
    let bytes = fs::read(master_snapshot_path(base_dir, master))?;
    let snapshot: NamespaceSnapshot = serde_json::from_slice(&bytes)?;
    validate_master_snapshot(&snapshot, master)?;
    Ok(snapshot)
}

fn mapping_identity(master: &MasterConfig) -> Vec<MappingIdentity> {
    master
        .path_mappings
        .iter()
        .map(|mapping| MappingIdentity {
            jellyfin: mapping.jellyfin.clone(),
            local: mapping.local.clone(),
        })
        .collect()
}

fn modified_time(
    metadata: &fs::Metadata,
    path: &Path,
    scan_label: &str,
    master_id: &str,
) -> io::Result<(i64, u32)> {
    let modified = metadata.modified().map_err(|error| {
        contextual_scan_error(
            error,
            "read modification time for",
            path,
            scan_label,
            master_id,
        )
    })?;

    let timestamp = Timestamp::try_from(modified).map_err(io::Error::other)?;
    Ok((
        timestamp.as_second(),
        u32::try_from(timestamp.subsec_nanosecond()).map_err(std::io::Error::other)?,
    ))
}

trait NamespaceScanVisitor {
    fn should_inspect(&mut self, relative_path: &Path) -> SnapshotResult<bool>;

    fn visit_entry(
        &mut self,
        child_path: &Path,
        relative_path: &Path,
        metadata: &fs::Metadata,
        kind: EntryKind,
    ) -> SnapshotResult<()>;
}

fn contextual_scan_error(
    error: io::Error,
    operation: &str,
    path: &Path,
    scan_label: &str,
    master_id: &str,
) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "Cannot {operation} '{}' during {scan_label} scan for master '{master_id}': {error}",
            path.display()
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_namespace<V: NamespaceScanVisitor>(
    master_id: &str,
    scan_label: &str,
    directory: &Path,
    relative_directory: &Path,
    visitor: &mut V,
    visited: &mut HashSet<PathBuf>,
    report: &mut ScanLog,
    progress: &mut ScanProgress,
) -> SnapshotResult<()> {
    if !visitor.should_inspect(relative_directory)? {
        return Ok(());
    }

    let canonical = fs::canonicalize(directory).map_err(|error| {
        contextual_scan_error(
            error,
            "canonicalize directory",
            directory,
            scan_label,
            master_id,
        )
    })?;

    if !visited.insert(canonical.clone()) {
        tracing::warn!(
            "Skipping directory symlink cycle during {} scan for master '{}': {}",
            scan_label,
            master_id,
            directory.display()
        );
        report.cycle(directory);
        return Ok(());
    }

    let directory_entries = fs::read_dir(directory).map_err(|error| {
        contextual_scan_error(error, "open directory", directory, scan_label, master_id)
    })?;

    let mut children = directory_entries
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            contextual_scan_error(
                error,
                "read directory entry from",
                directory,
                scan_label,
                master_id,
            )
        })?;

    children.sort_by_cached_key(|entry| entry.file_name());

    for child in children {
        let name = child.file_name();
        let Some(name_text) = name.to_str() else {
            tracing::warn!(
                "Skipping non-UTF-8 filename during {} scan for master '{}': {}",
                scan_label,
                master_id,
                child.path().display()
            );
            report.skip("non-UTF-8 filename", &child.path());
            continue;
        };

        let child_path = child.path();
        let relative_path = relative_directory.join(name_text);

        if !visitor.should_inspect(&relative_path)? {
            continue;
        }

        let file_type = child.file_type().map_err(|error| {
            contextual_scan_error(
                error,
                "read filesystem entry type for",
                &child_path,
                scan_label,
                master_id,
            )
        })?;

        let metadata = match fs::metadata(&child_path) {
            Ok(metadata) => metadata,
            Err(error) if file_type.is_symlink() && error.kind() == io::ErrorKind::NotFound => {
                tracing::warn!(
                    "Skipping broken symlink during {} scan for master '{}': '{}' ({})",
                    scan_label,
                    master_id,
                    child_path.display(),
                    error
                );
                report.skip("broken symlink", &child_path);
                continue;
            }
            Err(error) => {
                return Err(contextual_scan_error(
                    error,
                    "read metadata for",
                    &child_path,
                    scan_label,
                    master_id,
                )
                .into());
            }
        };

        let kind = if metadata.is_dir() {
            EntryKind::Directory
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            tracing::warn!(
                "Skipping unsupported filesystem entry during {} scan for master '{}': {}",
                scan_label,
                master_id,
                child_path.display()
            );
            report.skip("unsupported filesystem entry", &child_path);
            continue;
        };

        visitor.visit_entry(&child_path, &relative_path, &metadata, kind)?;
        progress.record_entry();

        if kind == EntryKind::Directory {
            walk_namespace(
                master_id,
                scan_label,
                &child_path,
                &relative_path,
                visitor,
                visited,
                report,
                progress,
            )?;
        }
    }

    visited.remove(&canonical);
    Ok(())
}

struct MasterNamespaceVisitor<'a> {
    master: &'a MasterConfig,
    mapping_index: usize,
    entries: &'a mut Vec<NamespaceEntry>,
}

impl NamespaceScanVisitor for MasterNamespaceVisitor<'_> {
    fn should_inspect(&mut self, relative_path: &Path) -> SnapshotResult<bool> {
        Ok(!self.master.is_excluded_path(relative_path))
    }

    fn visit_entry(
        &mut self,
        child_path: &Path,
        relative_path: &Path,
        metadata: &fs::Metadata,
        kind: EntryKind,
    ) -> SnapshotResult<()> {
        let (modified_seconds, modified_nanoseconds) =
            modified_time(metadata, child_path, "namespace", &self.master.id)?;

        let jellyfin_path =
            Path::new(&self.master.path_mappings[self.mapping_index].jellyfin).join(relative_path);

        self.entries.push(NamespaceEntry {
            path: jellyfin_path.to_string_lossy().into_owned(),
            kind,
            size: if kind == EntryKind::File {
                metadata.len()
            } else {
                0
            },
            modified_seconds,
            modified_nanoseconds,
        });

        Ok(())
    }
}

/// Require each mapping root to be an actual mountpoint before scanning.
/// This prevents scanning an empty underlying directory when removable
/// media is not mounted.
pub fn validate_mapping_mounts(master: &MasterConfig) -> SnapshotResult<()> {
    if master.path_mappings.is_empty() {
        return Err("master has no path mappings".into());
    }

    for mapping in &master.path_mappings {
        let root = Path::new(&mapping.local);

        // Check mountinfo before touching the path. A stale network mount
        // can otherwise block or fail during filesystem metadata access.
        if !crate::mount_check::mount_present_exact(root)? {
            return Err(format!(
                "namespace mapping root is not a mountpoint: {}",
                root.display()
            )
            .into());
        }

        if !root.is_dir() {
            return Err(
                format!("namespace mapping root is unavailable: {}", root.display()).into(),
            );
        }
    }

    Ok(())
}

#[cfg(test)]
/// Build a complete candidate from every configured mapping.
///
/// Any inaccessible root, failed traversal, symlink, or unsupported entry
/// fails the entire scan. Callers must not replace the active snapshot on
/// failure.
pub fn scan(master: &MasterConfig) -> SnapshotResult<NamespaceSnapshot> {
    scan_internal(master, &mut ScanLog::new(master.id.clone()))
}

pub fn scan_with_log(
    master: &MasterConfig,
    snapshot_dir: &Path,
    registry: &crate::status::NamespaceScanRegistry,
) -> SnapshotResult<NamespaceSnapshot> {
    let mut report = ScanLog::new(master.id.clone());
    let result = scan_internal(master, &mut report);
    let count = result.as_ref().map_or(0, |v| v.entries.len());
    finish_scan_log(result, &report, snapshot_dir, count, registry)
}

fn scan_internal(master: &MasterConfig, report: &mut ScanLog) -> SnapshotResult<NamespaceSnapshot> {
    if master.path_mappings.is_empty() {
        return Err("master has no path mappings".into());
    }

    let mut entries = Vec::new();
    let mut progress = ScanProgress::new(format!("master namespace for '{}'", master.id));

    for (mapping_index, mapping) in master.path_mappings.iter().enumerate() {
        let root = Path::new(&mapping.local);
        let metadata = fs::metadata(root)?;

        if !metadata.is_dir() {
            return Err(format!("namespace root is not a directory: {}", root.display()).into());
        }

        // The mapping root itself is the mount root, not a child entry.
        let mut visitor = MasterNamespaceVisitor {
            master,
            mapping_index,
            entries: &mut entries,
        };

        walk_namespace(
            &master.id,
            "namespace",
            root,
            Path::new(""),
            &mut visitor,
            &mut HashSet::new(),
            report,
            &mut progress,
        )?;
    }

    progress.finish();
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(NamespaceSnapshot {
        format_version: FORMAT_VERSION,
        master_id: master.id.clone(),
        mappings: mapping_identity(master),
        saved_at: Timestamp::now(),
        entries,
        reflection_scope: None,
    })
}

#[cfg(test)]
/// Scan only a reflection's root and the subpaths it exposes.
/// Snapshot entries retain their original Jellyfin paths for cache lookup.
pub fn scan_reflection(
    master: &MasterConfig,
    root_local: &Path,
    subpaths: &[String],
) -> SnapshotResult<NamespaceSnapshot> {
    scan_reflection_internal(
        master,
        root_local,
        subpaths,
        &mut ScanLog::new(master.id.clone()),
    )
}

pub fn scan_reflection_with_log(
    master: &MasterConfig,
    root_local: &Path,
    subpaths: &[String],
    target: &str,
    snapshot_dir: &Path,
    registry: &crate::status::NamespaceScanRegistry,
) -> SnapshotResult<NamespaceSnapshot> {
    let mut report = ScanLog::new(target.to_string());
    report.scan_type = Some("reflection");
    let result = scan_reflection_internal(master, root_local, subpaths, &mut report);
    let count = result.as_ref().map_or(0, |snapshot| snapshot.entries.len());
    finish_scan_log(result, &report, snapshot_dir, count, registry)
}

struct ReflectionPathFilter {
    reflection_root_relative: PathBuf,
    subpaths: Vec<String>,
}

impl ReflectionPathFilter {
    fn new(reflection_root_relative: &Path, subpaths: &[String]) -> Self {
        Self {
            reflection_root_relative: reflection_root_relative.to_path_buf(),
            subpaths: subpaths.to_vec(),
        }
    }

    fn should_inspect(&self, relative_path: &Path) -> SnapshotResult<bool> {
        let relative_to_root = relative_path
            .strip_prefix(&self.reflection_root_relative)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid reflection-relative path",
                )
            })?;

        Ok(self.subpaths.is_empty()
            || self.subpaths.iter().any(|subpath| {
                let subpath = Path::new(subpath);
                relative_to_root.starts_with(subpath) || subpath.starts_with(relative_to_root)
            }))
    }
}

struct ReflectionNamespaceVisitor<'a> {
    master: &'a MasterConfig,
    mapping_index: usize,
    filter: ReflectionPathFilter,
    entries: &'a mut Vec<NamespaceEntry>,
}

impl NamespaceScanVisitor for ReflectionNamespaceVisitor<'_> {
    fn should_inspect(&mut self, relative_path: &Path) -> SnapshotResult<bool> {
        if self.master.is_excluded_path(relative_path) {
            return Ok(false);
        }

        self.filter.should_inspect(relative_path)
    }

    fn visit_entry(
        &mut self,
        child_path: &Path,
        relative_path: &Path,
        metadata: &fs::Metadata,
        kind: EntryKind,
    ) -> SnapshotResult<()> {
        let (modified_seconds, modified_nanoseconds) =
            modified_time(metadata, child_path, "reflection", &self.master.id)?;

        let jellyfin_path =
            Path::new(&self.master.path_mappings[self.mapping_index].jellyfin).join(relative_path);

        self.entries.push(NamespaceEntry {
            path: jellyfin_path.to_string_lossy().into_owned(),
            kind,
            size: if kind == EntryKind::File {
                metadata.len()
            } else {
                0
            },
            modified_seconds,
            modified_nanoseconds,
        });

        Ok(())
    }
}

fn scan_reflection_internal(
    master: &MasterConfig,
    root_local: &Path,
    subpaths: &[String],
    report: &mut ScanLog,
) -> SnapshotResult<NamespaceSnapshot> {
    if !root_local.is_absolute()
        || root_local
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("reflection root must be an absolute normalized path".into());
    }

    for subpath in subpaths {
        let path = Path::new(subpath);
        if path.is_absolute()
            || path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::RootDir
                )
            })
        {
            return Err(format!("invalid reflection subpath: {subpath}").into());
        }
    }

    let metadata = fs::metadata(root_local).map_err(|error| {
        contextual_scan_error(
            error,
            "read reflection root metadata for",
            root_local,
            "reflection",
            &master.id,
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "reflection root is not a directory: {}",
            root_local.display()
        )
        .into());
    }

    let mapping = master
        .path_mappings
        .iter()
        .enumerate()
        .filter_map(|(index, mapping)| {
            root_local
                .strip_prefix(Path::new(&mapping.local))
                .ok()
                .map(|relative| (index, relative.to_path_buf()))
        })
        .max_by_key(|(_, relative)| relative.components().count());

    let Some((mapping_index, root_relative)) = mapping else {
        return Err(format!(
            "reflection root is outside configured master mappings: {}",
            root_local.display()
        )
        .into());
    };

    let mut entries = Vec::new();
    let mut visitor = ReflectionNamespaceVisitor {
        master,
        mapping_index,
        filter: ReflectionPathFilter::new(&root_relative, subpaths),
        entries: &mut entries,
    };
    let mut progress = ScanProgress::new(format!(
        "reflection root='{}', subpaths={:?}",
        root_local.display(),
        subpaths
    ));

    walk_namespace(
        &master.id,
        "reflection",
        root_local,
        &root_relative,
        &mut visitor,
        &mut HashSet::new(),
        report,
        &mut progress,
    )?;
    progress.finish();

    entries.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(NamespaceSnapshot {
        format_version: FORMAT_VERSION,
        master_id: master.id.clone(),
        mappings: mapping_identity(master),
        saved_at: Timestamp::now(),
        entries,
        reflection_scope: Some(ReflectionScope {
            root: root_local.to_string_lossy().into_owned(),
            subpaths: subpaths.to_vec(),
        }),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflectionStructureEntry {
    pub path: String,
    pub kind: EntryKind,
}

#[cfg(test)]
/// Quickly inventories paths and entry types without collecting file metadata.
pub fn scan_reflection_structure(
    master: &MasterConfig,
    root_local: &Path,
    subpaths: &[String],
) -> SnapshotResult<Vec<ReflectionStructureEntry>> {
    scan_reflection_structure_internal(
        master,
        root_local,
        subpaths,
        &mut ScanLog::new(master.id.clone()),
    )
}

pub fn scan_reflection_structure_with_log(
    master: &MasterConfig,
    root_local: &Path,
    subpaths: &[String],
    target: &str,
    snapshot_dir: &Path,
    registry: &crate::status::NamespaceScanRegistry,
) -> SnapshotResult<Vec<ReflectionStructureEntry>> {
    let mut report = ScanLog::new(target.to_string());
    report.scan_type = Some("reflection structure");
    let result = scan_reflection_structure_internal(master, root_local, subpaths, &mut report);
    let count = result.as_ref().map_or(0, |entries| entries.len());
    finish_scan_log(result, &report, snapshot_dir, count, registry)
}

struct ReflectionStructureVisitor<'a> {
    master: &'a MasterConfig,
    mapping_index: usize,
    filter: ReflectionPathFilter,
    entries: &'a mut Vec<ReflectionStructureEntry>,
}

impl NamespaceScanVisitor for ReflectionStructureVisitor<'_> {
    fn should_inspect(&mut self, relative_path: &Path) -> SnapshotResult<bool> {
        self.filter.should_inspect(relative_path)
    }

    fn visit_entry(
        &mut self,
        _child_path: &Path,
        relative_path: &Path,
        _metadata: &fs::Metadata,
        kind: EntryKind,
    ) -> SnapshotResult<()> {
        let jellyfin_path =
            Path::new(&self.master.path_mappings[self.mapping_index].jellyfin).join(relative_path);

        self.entries.push(ReflectionStructureEntry {
            path: jellyfin_path.to_string_lossy().into_owned(),
            kind,
        });

        Ok(())
    }
}

fn scan_reflection_structure_internal(
    master: &MasterConfig,
    root_local: &Path,
    subpaths: &[String],
    report: &mut ScanLog,
) -> SnapshotResult<Vec<ReflectionStructureEntry>> {
    if !root_local.is_absolute()
        || root_local
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reflection root must be an absolute normalized path",
        )
        .into());
    }

    for subpath in subpaths {
        let path = Path::new(subpath);
        if path.is_absolute()
            || path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::RootDir
                )
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid reflection subpath: {subpath}"),
            )
            .into());
        }
    }

    let root_metadata = fs::metadata(root_local).map_err(|error| {
        contextual_scan_error(
            error,
            "read reflection root metadata for",
            root_local,
            "reflection structure",
            &master.id,
        )
    })?;
    if !root_metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "reflection root is not a directory: {}",
                root_local.display()
            ),
        )
        .into());
    }

    let mapping = master
        .path_mappings
        .iter()
        .enumerate()
        .filter_map(|(index, mapping)| {
            root_local
                .strip_prefix(Path::new(&mapping.local))
                .ok()
                .map(|relative| (index, relative.to_path_buf()))
        })
        .max_by_key(|(_, relative)| relative.components().count());

    let Some((mapping_index, root_relative)) = mapping else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("reflection root is outside master '{}' mappings", master.id),
        )
        .into());
    };

    let mut entries = Vec::new();
    let mut visitor = ReflectionStructureVisitor {
        master,
        mapping_index,
        filter: ReflectionPathFilter::new(&root_relative, subpaths),
        entries: &mut entries,
    };
    let mut progress = ScanProgress::new(format!(
        "reflection structure root='{}', subpaths={:?}",
        root_local.display(),
        subpaths
    ));

    walk_namespace(
        &master.id,
        "reflection structure",
        root_local,
        &root_relative,
        &mut visitor,
        &mut HashSet::new(),
        report,
        &mut progress,
    )?;
    progress.finish();

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_records_files_directories_and_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("movie.mkv"), b"abc").unwrap();

        let master = test_master(&root);
        let snapshot = scan(&master).unwrap();

        assert!(
            snapshot.entries.iter().any(|entry| {
                entry.path == "/media/empty" && entry.kind == EntryKind::Directory
            })
        );

        let file = snapshot
            .entries
            .iter()
            .find(|entry| entry.path == "/media/movie.mkv")
            .unwrap();

        assert_eq!(file.kind, EntryKind::File);
        assert_eq!(file.size, 3);
    }

    #[test]
    fn namespace_scan_excludes_directory_and_all_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");

        fs::create_dir_all(root.join("lost+found/recovered")).unwrap();
        fs::create_dir_all(root.join("lost+found-media")).unwrap();

        fs::write(root.join("lost+found/recovered/old.mkv"), b"old").unwrap();
        fs::write(root.join("lost+found-media/keep.mkv"), b"keep").unwrap();
        fs::write(root.join("movie.mkv"), b"movie").unwrap();

        let mut master = test_master(&root);
        master.exclude = vec![PathBuf::from("lost+found")];

        let snapshot = scan(&master).unwrap();
        let paths: Vec<_> = snapshot
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();

        assert!(!paths.iter().any(|path| path.contains("lost+found/")));
        assert!(!paths.contains(&"/media/lost+found"));
        assert!(paths.contains(&"/media/movie.mkv"));
        assert!(paths.contains(&"/media/lost+found-media"));
        assert!(paths.contains(&"/media/lost+found-media/keep.mkv"));
    }

    #[test]
    fn contextual_scan_error_preserves_kind_and_adds_context() {
        let path = Path::new("/mnt/media/lost+found");

        let error = contextual_scan_error(
            io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
            "open directory",
            path,
            "namespace",
            "jellyfin_main",
        );

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);

        let message = error.to_string();
        assert!(message.contains("/mnt/media/lost+found"));
        assert!(message.contains("open directory"));
        assert!(message.contains("namespace"));
        assert!(message.contains("jellyfin_main"));
        assert!(message.contains("permission denied"));
    }

    #[test]
    fn master_scan_log_records_success() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("movie.mkv"), b"movie").unwrap();

        let snapshot_dir = temp.path().join("snapshots");
        let registry = crate::status::new_namespace_scan_registry();
        let snapshot = scan_with_log(&test_master(&root), &snapshot_dir, &registry).unwrap();

        assert_eq!(snapshot.entries.len(), 1);
        let logs: Vec<_> = fs::read_dir(&snapshot_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(logs.len(), 1);

        let contents = fs::read_to_string(&logs[0]).unwrap();
        assert!(contents.contains("Outcome: SUCCESS"));
        assert!(contents.contains("Entries discovered: 1"));
        assert!(contents.contains("Target: test_master"));
    }

    #[test]
    fn master_scan_log_records_failure() {
        let temp = tempfile::tempdir().unwrap();
        let missing_root = temp.path().join("missing");
        let snapshot_dir = temp.path().join("snapshots");
        let registry = crate::status::new_namespace_scan_registry();

        let result = scan_with_log(&test_master(&missing_root), &snapshot_dir, &registry);
        assert!(result.is_err());

        let logs: Vec<_> = fs::read_dir(&snapshot_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(logs.len(), 1);

        let contents = fs::read_to_string(&logs[0]).unwrap();
        assert!(contents.contains("Outcome: FAILED"));
        assert!(contents.contains("Failure:"));
    }

    #[test]
    fn reflection_scans_write_separate_logs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("movie.mkv"), b"movie").unwrap();

        let master = test_master(&root);
        let snapshot_dir = temp.path().join("snapshots");
        let registry = crate::status::new_namespace_scan_registry();

        scan_reflection_with_log(
            &master,
            &root,
            &[],
            "reflection:test-reflection",
            &snapshot_dir,
            &registry,
        )
        .unwrap();
        scan_reflection_structure_with_log(
            &master,
            &root,
            &[],
            "reflection:test-reflection",
            &snapshot_dir,
            &registry,
        )
        .unwrap();

        let logs: Vec<_> = fs::read_dir(&snapshot_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(logs.len(), 2);

        let contents: Vec<_> = logs
            .iter()
            .map(|path| fs::read_to_string(path).unwrap())
            .collect();
        assert!(
            contents
                .iter()
                .all(|text| text.contains("Outcome: SUCCESS"))
        );
        assert!(
            contents
                .iter()
                .any(|text| text.contains("reflection structure"))
        );
        assert!(contents.iter().any(|text| text.contains("reflection ")));
    }

    #[cfg(unix)]
    #[test]
    fn namespace_scans_skip_non_utf8_filenames_and_continue() {
        use std::os::unix::ffi::OsStrExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(&root).unwrap();

        fs::write(
            root.join(std::ffi::OsStr::from_bytes(b"bad-\xff.mkv")),
            b"bad",
        )
        .unwrap();
        fs::write(root.join("good.mkv"), b"good").unwrap();

        let master = test_master(&root);

        let snapshot = scan(&master).unwrap();
        assert!(
            snapshot
                .entries
                .iter()
                .any(|entry| entry.path == "/media/good.mkv")
        );
        assert_eq!(snapshot.entries.len(), 1);

        let reflection = scan_reflection(&master, &root, &[]).unwrap();
        assert!(
            reflection
                .entries
                .iter()
                .any(|entry| entry.path == "/media/good.mkv")
        );
        assert_eq!(reflection.entries.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn namespace_scans_skip_socket_entries_and_continue() {
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(&root).unwrap();

        let socket_path = root.join("test.sock");
        let _socket = UnixListener::bind(&socket_path).unwrap();
        fs::write(root.join("good.mkv"), b"good").unwrap();

        let master = test_master(&root);

        let snapshot = scan(&master).unwrap();
        assert!(
            snapshot
                .entries
                .iter()
                .any(|entry| entry.path == "/media/good.mkv")
        );
        assert!(
            !snapshot
                .entries
                .iter()
                .any(|entry| entry.path == "/media/test.sock")
        );

        let reflection = scan_reflection(&master, &root, &[]).unwrap();
        assert!(
            reflection
                .entries
                .iter()
                .any(|entry| entry.path == "/media/good.mkv")
        );
        assert!(
            !reflection
                .entries
                .iter()
                .any(|entry| entry.path == "/media/test.sock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn reflection_structure_scan_skips_non_utf8_and_socket_entries() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(&root).unwrap();

        fs::write(
            root.join(std::ffi::OsStr::from_bytes(b"bad-\xff.mkv")),
            b"bad",
        )
        .unwrap();

        let socket_path = root.join("test.sock");
        let _socket = UnixListener::bind(&socket_path).unwrap();

        fs::write(root.join("good.mkv"), b"good").unwrap();

        let master = test_master(&root);
        let entries = scan_reflection_structure(&master, &root, &[]).unwrap();

        assert!(
            entries
                .iter()
                .any(|entry| entry.path == "/media/good.mkv" && entry.kind == EntryKind::File)
        );

        assert!(
            !entries
                .iter()
                .any(|entry| entry.path.contains("bad-") || entry.path == "/media/test.sock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn namespace_scans_fail_on_unreadable_subdirectory() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            eprintln!("Skipping permission test when running as root");
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        let inaccessible = root.join("inaccessible");
        let accessible = root.join("accessible");

        fs::create_dir_all(&inaccessible).unwrap();
        fs::create_dir_all(&accessible).unwrap();

        fs::write(inaccessible.join("hidden.mkv"), b"hidden").unwrap();
        fs::write(accessible.join("visible.mkv"), b"visible").unwrap();

        let original_permissions = fs::metadata(&inaccessible).unwrap().permissions();
        let mut restricted_permissions = original_permissions.clone();
        restricted_permissions.set_mode(0o000);
        fs::set_permissions(&inaccessible, restricted_permissions).unwrap();

        let master = test_master(&root);

        // All scanners must reject an inaccessible subtree.
        let snapshot_result = scan(&master);
        let reflection_result = scan_reflection(&master, &root, &[]);
        let structure_result = scan_reflection_structure(&master, &root, &[]);

        // Restore permissions before assertions and temporary-directory cleanup.
        fs::set_permissions(&inaccessible, original_permissions).unwrap();

        assert!(
            snapshot_result
                .unwrap_err()
                .to_string()
                .contains("Permission denied"),
            "master scan should fail on an inaccessible subtree"
        );
        assert!(
            reflection_result
                .unwrap_err()
                .to_string()
                .contains("Permission denied"),
            "reflection scan should fail on an inaccessible subtree"
        );
        assert!(
            structure_result
                .unwrap_err()
                .to_string()
                .contains("Permission denied"),
            "reflection structure scan should fail on an inaccessible subtree"
        );
    }

    #[cfg(unix)]
    #[test]
    fn namespace_scan_follows_symlinks_skips_broken_links_and_cycles() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("real/nested")).unwrap();
        fs::write(root.join("real/nested/movie.mkv"), b"movie").unwrap();

        symlink(root.join("real"), root.join("alias-a")).unwrap();
        symlink(root.join("real"), root.join("alias-b")).unwrap();
        symlink(
            root.join("real/nested/movie.mkv"),
            root.join("file-link.mkv"),
        )
        .unwrap();
        symlink(root.join("missing"), root.join("broken")).unwrap();
        symlink(&root, root.join("real/nested/back-to-root")).unwrap();

        let snapshot = scan(&test_master(&root)).unwrap();
        let paths: Vec<_> = snapshot.entries.iter().map(|e| e.path.as_str()).collect();

        assert!(paths.contains(&"/media/file-link.mkv"));
        assert!(paths.contains(&"/media/alias-a/nested/movie.mkv"));
        assert!(paths.contains(&"/media/alias-b/nested/movie.mkv"));
        assert!(paths.contains(&"/media/real/nested/movie.mkv"));
        assert!(paths.contains(&"/media/alias-a/nested/back-to-root"));
        assert!(!paths.iter().any(|p| p.contains("back-to-root/")));
        assert!(!paths.contains(&"/media/broken"));
    }

    #[cfg(unix)]
    #[test]
    fn reflection_scan_follows_symlinks_and_skips_broken_links_and_cycles() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("real/nested")).unwrap();
        fs::write(root.join("real/nested/movie.mkv"), b"movie").unwrap();

        symlink(
            root.join("real/nested/movie.mkv"),
            root.join("real/file-link.mkv"),
        )
        .unwrap();
        symlink(root.join("real/nested"), root.join("real/dir-link")).unwrap();
        symlink(root.join("missing"), root.join("real/broken")).unwrap();
        symlink(&root, root.join("real/nested/back-to-root")).unwrap();

        let master = test_master(&root);
        let subpaths = vec!["real".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let paths: Vec<_> = snapshot.entries.iter().map(|e| e.path.as_str()).collect();

        assert!(paths.contains(&"/media/real/file-link.mkv"));
        assert!(paths.contains(&"/media/real/dir-link/movie.mkv"));
        assert!(paths.contains(&"/media/real/nested/movie.mkv"));
        assert!(paths.contains(&"/media/real/nested/back-to-root"));
        assert!(!paths.iter().any(|p| p.contains("back-to-root/")));
        assert!(!paths.contains(&"/media/real/broken"));
    }

    #[cfg(unix)]
    #[test]
    fn reflection_structure_scan_follows_symlinks_and_skips_broken_links_and_cycles() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("real/nested")).unwrap();
        fs::write(root.join("real/nested/movie.mkv"), b"movie").unwrap();

        symlink(
            root.join("real/nested/movie.mkv"),
            root.join("real/file-link.mkv"),
        )
        .unwrap();
        symlink(root.join("real/nested"), root.join("real/dir-link")).unwrap();
        symlink(root.join("missing"), root.join("real/broken")).unwrap();
        symlink(&root, root.join("real/nested/back-to-root")).unwrap();

        let master = test_master(&root);
        let subpaths = vec!["real".to_string()];
        let entries = scan_reflection_structure(&master, &root, &subpaths).unwrap();
        let paths: Vec<_> = entries.iter().map(|e| e.path.as_str()).collect();

        assert!(paths.contains(&"/media/real/file-link.mkv"));
        assert!(paths.contains(&"/media/real/dir-link/movie.mkv"));
        assert!(paths.contains(&"/media/real/nested/movie.mkv"));
        assert!(paths.contains(&"/media/real/nested/back-to-root"));
        assert!(!paths.iter().any(|p| p.contains("back-to-root/")));
        assert!(!paths.contains(&"/media/real/broken"));
    }

    #[test]
    fn reflection_scan_skips_unrequested_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("exfat1/Movies")).unwrap();
        fs::create_dir_all(root.join("OLD/Photos/Dups")).unwrap();
        fs::write(root.join("exfat1/Movies/movie.mkv"), b"movie").unwrap();
        fs::write(root.join("OLD/Photos/Dups/old.jpg"), b"old").unwrap();

        let master = test_master(&root);
        let subpaths = vec!["exfat1".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();

        assert!(
            snapshot
                .entries
                .iter()
                .any(|e| e.path == "/media/exfat1/Movies/movie.mkv")
        );
        assert!(
            !snapshot
                .entries
                .iter()
                .any(|e| e.path.starts_with("/media/OLD"))
        );
        assert!(snapshot.reflection_scope.is_some());
    }

    #[test]
    fn reflection_snapshot_save_load_accepts_matching_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("Movies")).unwrap();
        fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

        let master = test_master(&root);
        let subpaths = vec!["Movies".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        save_reflection(
            &snapshot_dir,
            "movies",
            &master,
            &root,
            &subpaths,
            &snapshot,
        )
        .unwrap();

        let loaded = load_reflection(&snapshot_dir, "movies", &master, &root, &subpaths).unwrap();

        assert_eq!(loaded.reflection_scope, snapshot.reflection_scope);
        assert_eq!(loaded.entries.len(), snapshot.entries.len());
    }

    #[test]
    fn reflection_snapshot_rejects_invalid_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("Movies")).unwrap();
        fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

        let master = test_master(&root);
        let subpaths = vec!["Movies".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        let mut duplicate = snapshot.clone();
        duplicate.entries.push(duplicate.entries[0].clone());
        assert!(
            save_reflection(
                &snapshot_dir,
                "duplicate",
                &master,
                &root,
                &subpaths,
                &duplicate
            )
            .unwrap_err()
            .to_string()
            .contains("duplicate path")
        );

        let mut relative = snapshot.clone();
        relative.entries[0].path = "Movies/movie.mkv".to_string();
        assert!(
            save_reflection(
                &snapshot_dir,
                "relative",
                &master,
                &root,
                &subpaths,
                &relative
            )
            .unwrap_err()
            .to_string()
            .contains("non-normalized absolute path")
        );

        let mut parent_traversal = snapshot.clone();
        parent_traversal.entries[0].path = "/media/Movies/../movie.mkv".to_string();
        assert!(
            save_reflection(
                &snapshot_dir,
                "traversal",
                &master,
                &root,
                &subpaths,
                &parent_traversal
            )
            .unwrap_err()
            .to_string()
            .contains("non-normalized absolute path")
        );

        let mut outside_root = snapshot.clone();
        outside_root.entries[0].path = "/outside/escape.mkv".to_string();
        assert!(
            save_reflection(
                &snapshot_dir,
                "outside-root",
                &master,
                &root,
                &subpaths,
                &outside_root
            )
            .unwrap_err()
            .to_string()
            .contains("outside configured reflection root")
        );

        let mut outside_subpath = snapshot.clone();
        outside_subpath.entries[0].path = "/media/OLD/Photos/Dups/old.jpg".to_string();
        assert!(
            save_reflection(
                &snapshot_dir,
                "outside-subpath",
                &master,
                &root,
                &subpaths,
                &outside_subpath
            )
            .unwrap_err()
            .to_string()
            .contains("outside configured reflection subpaths")
        );

        let mut invalid_time = snapshot;
        invalid_time.entries[0].modified_nanoseconds = 1_000_000_000;
        assert!(
            save_reflection(
                &snapshot_dir,
                "invalid-time",
                &master,
                &root,
                &subpaths,
                &invalid_time
            )
            .unwrap_err()
            .to_string()
            .contains("invalid nanoseconds")
        );
    }

    #[test]
    fn reflection_snapshot_accepts_ancestor_of_selected_subpath() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("Movies")).unwrap();
        fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

        let master = test_master(&root);
        let subpaths = vec!["Movies/movie.mkv".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        assert!(
            snapshot
                .entries
                .iter()
                .any(|entry| entry.path == "/media/Movies")
        );

        save_reflection(
            &snapshot_dir,
            "ancestor",
            &master,
            &root,
            &subpaths,
            &snapshot,
        )
        .unwrap();
    }

    #[test]
    fn reflection_snapshot_rejects_changed_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        let other_root = temp.path().join("other");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other_root).unwrap();

        let master = test_master(&root);
        let subpaths = vec!["Movies".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        save_reflection(
            &snapshot_dir,
            "movies",
            &master,
            &root,
            &subpaths,
            &snapshot,
        )
        .unwrap();

        assert!(
            load_reflection(&snapshot_dir, "movies", &master, &other_root, &subpaths,).is_err()
        );
    }

    #[test]
    fn reflection_snapshot_rejects_changed_subpaths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(&root).unwrap();

        let master = test_master(&root);
        let subpaths = vec!["Movies".to_string()];
        let changed_subpaths = vec!["TV".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        save_reflection(&snapshot_dir, "media", &master, &root, &subpaths, &snapshot).unwrap();

        assert!(
            load_reflection(&snapshot_dir, "media", &master, &root, &changed_subpaths,).is_err()
        );
    }

    #[test]
    fn reflection_snapshot_rejects_changed_master_or_mappings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        let other_root = temp.path().join("other");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other_root).unwrap();

        let master = test_master(&root);
        let subpaths = vec!["Movies".to_string()];
        let snapshot = scan_reflection(&master, &root, &subpaths).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        save_reflection(&snapshot_dir, "media", &master, &root, &subpaths, &snapshot).unwrap();

        let mut changed_id = test_master(&root);
        changed_id.id = "different_master".to_string();
        assert!(load_reflection(&snapshot_dir, "media", &changed_id, &root, &subpaths,).is_err());

        let changed_mapping = test_master(&other_root);
        assert!(
            load_reflection(&snapshot_dir, "media", &changed_mapping, &root, &subpaths,).is_err()
        );
    }

    #[test]
    fn mapping_mount_validation_rejects_unmounted_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ordinary-directory");
        fs::create_dir_all(&root).unwrap();

        let master = test_master(&root);

        assert!(validate_mapping_mounts(&master).is_err());
    }

    #[test]
    fn master_snapshot_save_load_accepts_matching_mappings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir_all(root.join("Movies")).unwrap();
        fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

        let master = test_master(&root);
        let snapshot = scan(&master).unwrap();
        let snapshot_dir = temp.path().join("snapshots");

        save_master(&snapshot_dir, &master, &snapshot).unwrap();
        let loaded = load_master(&snapshot_dir, &master).unwrap();

        assert_eq!(loaded.master_id, snapshot.master_id);
        assert_eq!(loaded.entries, snapshot.entries);
    }

    #[test]
    fn master_snapshot_rejects_changed_mappings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        let other_root = temp.path().join("other");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other_root).unwrap();

        let master = test_master(&root);
        let snapshot = scan(&master).unwrap();
        let snapshot_dir = temp.path().join("snapshots");
        save_master(&snapshot_dir, &master, &snapshot).unwrap();

        let changed_master = test_master(&other_root);
        assert!(load_master(&snapshot_dir, &changed_master).is_err());
    }

    fn test_master(root: &Path) -> MasterConfig {
        use crate::config::{JellyfinConfig, MasterType, PathMapping};

        MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://localhost:8096".to_string(),
                api_key: "test".to_string(),
                user_id: "test".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: root.to_string_lossy().into_owned(),
            }],
        }
    }

    #[test]
    fn reflection_size_enrichment_restores_only_missing_file_sizes() {
        use crate::library_snapshot::MasterFileMetadata;
        use jiff::Timestamp;
        use std::collections::HashMap;

        let mut snapshot = NamespaceSnapshot {
            format_version: FORMAT_VERSION,
            master_id: "test".to_string(),
            mappings: Vec::new(),
            saved_at: Timestamp::now(),
            reflection_scope: None,
            entries: vec![
                NamespaceEntry {
                    path: "/media/movie.mkv".to_string(),
                    kind: EntryKind::File,
                    size: 0,
                    modified_seconds: 0,
                    modified_nanoseconds: 0,
                },
                NamespaceEntry {
                    path: "/media/empty.mkv".to_string(),
                    kind: EntryKind::File,
                    size: 0,
                    modified_seconds: 0,
                    modified_nanoseconds: 0,
                },
                NamespaceEntry {
                    path: "/media/existing.mkv".to_string(),
                    kind: EntryKind::File,
                    size: 123,
                    modified_seconds: 0,
                    modified_nanoseconds: 0,
                },
                NamespaceEntry {
                    path: "/media/Movies".to_string(),
                    kind: EntryKind::Directory,
                    size: 0,
                    modified_seconds: 0,
                    modified_nanoseconds: 0,
                },
            ],
        };

        let mut inventory = HashMap::new();

        inventory.insert(
            "/media/movie.mkv".to_string(),
            MasterFileMetadata {
                size: 1024,
                modified: Timestamp::now(),
            },
        );
        inventory.insert(
            "/media/empty.mkv".to_string(),
            MasterFileMetadata {
                size: 0,
                modified: Timestamp::now(),
            },
        );
        inventory.insert(
            "/media/existing.mkv".to_string(),
            MasterFileMetadata {
                size: 999,
                modified: Timestamp::now(),
            },
        );

        let enriched = enrich_reflection_sizes(&mut snapshot, &inventory);

        assert_eq!(enriched, 1);
        assert_eq!(snapshot.entries[0].size, 1024);
        assert_eq!(snapshot.entries[1].size, 0);
        assert_eq!(snapshot.entries[2].size, 123);
        assert_eq!(snapshot.entries[3].size, 0);
    }

    #[test]
    fn scan_log_caps_issues_and_counts_omitted_messages() {
        let mut report = ScanLog::new("test_master".to_string());

        for index in 0..105 {
            report.skip("test issue", Path::new(&format!("file-{index}")));
        }

        assert_eq!(report.skipped, 105);
        assert_eq!(report.issues.len(), MAX_SCAN_ISSUES);
        assert_eq!(report.omitted_issues, 5);
    }

    #[test]
    fn scan_log_report_includes_omitted_issue_count() {
        let temp = tempfile::tempdir().unwrap();
        let mut report = ScanLog::new("test_master".to_string());

        for index in 0..105 {
            report.skip("test issue", Path::new(&format!("file-{index}")));
        }

        report.write(temp.path(), "SUCCESS", 0, None).unwrap();

        let path = fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();

        let contents = fs::read_to_string(path).unwrap();

        assert!(contents.contains("Skipped entries: 105"));
        assert!(contents.contains("Additional issues omitted: 5"));
    }

    #[test]
    fn scan_log_retains_only_latest_reports_for_target() {
        let temp = tempfile::tempdir().unwrap();
        let report = ScanLog::new("test_master".to_string());

        for _ in 0..(MAX_SCAN_REPORTS_PER_TARGET + 5) {
            report.write(temp.path(), "SUCCESS", 0, None).unwrap();
        }

        let reports: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();

        assert_eq!(reports.len(), MAX_SCAN_REPORTS_PER_TARGET);
    }

    #[test]
    fn scan_report_write_failure_does_not_fail_successful_scan() {
        let temp = tempfile::tempdir().unwrap();
        let report_dir = temp.path().join("not-a-directory");
        fs::write(&report_dir, b"block directory creation").unwrap();

        let report = ScanLog::new("test_master".to_string());
        let registry = crate::status::new_namespace_scan_registry();

        let result: SnapshotResult<usize> = Ok(42);
        let result = finish_scan_log(result, &report, &report_dir, 42, &registry);

        assert_eq!(result.unwrap(), 42);
    }

    #[test]
    fn new_namespace_snapshot_directory_and_file_have_restrictive_modes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir(&root).unwrap();
        let master = test_master(&root);
        let snapshot = scan(&master).unwrap();
        let base_dir = temp.path().join("snapshots");

        save_master(&base_dir, &master, &snapshot).unwrap();

        let file = master_snapshot_path(&base_dir, &master);
        assert_eq!(
            fs::metadata(&base_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn namespace_snapshot_save_preserves_existing_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir(&root).unwrap();
        let master = test_master(&root);
        let snapshot = scan(&master).unwrap();
        let base_dir = temp.path().join("snapshots");
        fs::create_dir(&base_dir).unwrap();
        fs::set_permissions(&base_dir, fs::Permissions::from_mode(0o750)).unwrap();

        save_master(&base_dir, &master, &snapshot).unwrap();

        assert_eq!(
            fs::metadata(&base_dir).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(master_snapshot_path(&base_dir, &master))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn namespace_snapshot_save_accepts_symlinked_directory() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("master");
        fs::create_dir(&root).unwrap();
        let master = test_master(&root);
        let snapshot = scan(&master).unwrap();

        let target = temp.path().join("actual-snapshots");
        let alias = temp.path().join("snapshot-alias");
        fs::create_dir(&target).unwrap();
        symlink(&target, &alias).unwrap();

        save_master(&alias, &master, &snapshot).unwrap();

        assert!(master_snapshot_path(&target, &master).is_file());
        assert!(
            fs::symlink_metadata(&alias)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn scan_report_directory_and_file_have_restrictive_modes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let report_dir = temp.path().join("reports");
        let report = ScanLog::new("test_master".to_string());

        report.write(&report_dir, "SUCCESS", 0, None).unwrap();

        let path = fs::read_dir(&report_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();

        assert_eq!(
            fs::metadata(&report_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
