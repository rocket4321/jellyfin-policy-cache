use crate::selection::{InventoryPathIndex, MediaLibraryIndex};
use crate::{app, config, filesystem, jellyfin};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct ReloadViewSummary {
    pub view_id: String,
    pub proposed_files: usize,
    pub proposed_size: u64,
    pub current_files: Option<usize>,
    pub current_size: Option<u64>,
}

#[derive(Debug)]
pub struct CurrentViewSummary {
    pub view_id: String,
    pub file_count: usize,
    pub size: Option<u64>,
    pub size_error: Option<String>,
}

pub fn summarize_current_views(runtime_views: &[RuntimeView]) -> Vec<CurrentViewSummary> {
    runtime_views
        .iter()
        .map(|runtime_view| {
            let application = &runtime_view.application;
            match calculate_selected_size_with_inventory(
                application,
                Some(&application.master_file_inventory),
            ) {
                Ok(size) => CurrentViewSummary {
                    view_id: application.view.id.clone(),
                    file_count: application.selected.len(),
                    size: Some(size),
                    size_error: None,
                },
                Err(error) => CurrentViewSummary {
                    view_id: application.view.id.clone(),
                    file_count: application.selected.len(),
                    size: None,
                    size_error: Some(error.to_string()),
                },
            }
        })
        .collect()
}

#[derive(Debug)]
pub struct ReloadCacheSummary {
    pub cache_id: String,
    pub proposed_files: usize,
    pub proposed_size: u64,
    pub current_files: usize,
    pub current_size: u64,
}
#[derive(Debug)]
pub struct ReloadCacheFileDiff {
    pub cache_id: String,
    pub added: Vec<(String, PathBuf, u64)>,
    pub refreshed: Vec<(String, PathBuf, u64)>,
    pub removed: Vec<(String, PathBuf, u64)>,
    pub unchanged: usize,
}
pub struct RuntimeView {
    pub application: app::Application,
    pub filesystem: filesystem::ViewFilesystem,
    pub(crate) library_index: MediaLibraryIndex,
}

impl RuntimeView {
    pub fn new(application: app::Application, filesystem: filesystem::ViewFilesystem) -> Self {
        let library_index = MediaLibraryIndex::new(&application.library);
        Self {
            application,
            filesystem,
            library_index,
        }
    }

    pub fn replace_application(&mut self, application: app::Application) {
        self.library_index = MediaLibraryIndex::new(&application.library);
        self.application = application;
    }

    pub async fn update_library_async(
        &mut self,
        library: jellyfin::MediaLibrary,
    ) -> app::RefreshSelectionResult {
        let result = self.application.update_library_async(library).await;
        if !matches!(&result, app::RefreshSelectionResult::MasterUnavailable) {
            self.library_index = MediaLibraryIndex::new(&self.application.library);
        }
        result
    }
}

#[derive(Debug)]
pub struct ReloadEvaluation {
    pub view_summaries: Vec<ReloadViewSummary>,
    pub cache_summaries: Vec<ReloadCacheSummary>,
    pub cache_file_diffs: Vec<ReloadCacheFileDiff>,
}

pub struct ReloadResult {
    pub evaluation: ReloadEvaluation,

    /// Prepared Jellyfin clients for the deferred playback-read poller.
    pub session_poll_apis: Vec<(String, jellyfin::JellyfinApi)>,

    /// Applications that require FUSE topology changes in main.rs.
    ///
    /// These are new views or existing views whose mountpoint changed.
    /// Existing views whose mountpoint is unchanged are already updated
    /// in their RuntimeView by apply_reload_config().
    pub topology_applications: Vec<app::Application>,

    /// Errors encountered while applying staged applications to existing views.
    pub apply_errors: Vec<String>,

    /// View IDs present in the newly loaded configuration.
    pub configured_view_ids: Vec<String>,

    /// Read-completion threshold from the newly loaded configuration.
    pub read_completion_threshold: u64,

    pub share_cached_files_across_views: bool,

    /// Complete configuration loaded for this reload.
    pub config: crate::config::Config,
}

#[derive(Default)]
pub struct ReloadApplyResult {
    /// Applications that require FUSE topology changes in main.rs.
    pub topology_applications: Vec<app::Application>,

    /// Errors applying already-staged applications to existing views.
    pub errors: Vec<String>,
}

pub type ProposedCacheFiles = HashMap<String, HashMap<(String, PathBuf), u64>>;

pub type CurrentCacheFiles = HashMap<String, HashMap<(String, PathBuf), crate::cache::CachedFile>>;

struct WhatIfCandidate {
    view_id: String,
    master_id: String,
    cache_relative_path: PathBuf,
    size: u64,
    priority: i32,
    rule_order: usize,
    item_order: usize,
    has_valid_existing_copy: bool,
    tiers: Vec<app::CacheTier>,
}

fn sort_what_if_candidates(candidates: &mut [WhatIfCandidate]) {
    candidates.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.has_valid_existing_copy.cmp(&a.has_valid_existing_copy))
            .then_with(|| a.rule_order.cmp(&b.rule_order))
            .then_with(|| a.item_order.cmp(&b.item_order))
            .then_with(|| a.view_id.cmp(&b.view_id))
            .then_with(|| a.master_id.cmp(&b.master_id))
            .then_with(|| a.cache_relative_path.cmp(&b.cache_relative_path))
    });
}
fn what_if_tier_rejects_file(tier: &app::CacheTier, size: u64, planned_size: u64) -> bool {
    if tier.parsed_limits.limit == Some(0) {
        return true;
    }

    if tier
        .parsed_limits
        .maximum_file_size
        .is_some_and(|maximum| size > maximum)
    {
        return true;
    }

    tier.parsed_limits
        .maximum_size
        .is_some_and(|maximum| planned_size.saturating_add(size) > maximum)
}

fn what_if_eligible_tiers<'a>(
    tiers: &'a [app::CacheTier],
    size: u64,
    planned_sizes: &HashMap<String, u64>,
    planned_files: &HashMap<String, usize>,
    proposed_cache_files: &ProposedCacheFiles,
    key: &(String, std::path::PathBuf),
) -> Vec<&'a app::CacheTier> {
    let mut eligible = Vec::new();
    let mut placed_in_earlier_tier = false;

    for tier in tiers {
        if app::should_skip_cache_tier(
            tier.config.placement,
            tier.config.allow_duplicates,
            placed_in_earlier_tier,
        ) {
            continue;
        }

        // A physical copy already proposed by another view needs no
        // additional capacity. Preserve this view's tier ordering.
        if proposed_cache_files
            .get(&tier.config.id)
            .is_some_and(|files| files.contains_key(key))
        {
            eligible.push(tier);
            placed_in_earlier_tier = true;

            if tier.config.placement == crate::config::CachePlacementPolicy::Fallback {
                break;
            }

            continue;
        }

        let planned_size = *planned_sizes.get(&tier.config.id).unwrap_or(&0);

        if what_if_tier_rejects_file(tier, size, planned_size) {
            continue;
        }

        let planned_count = *planned_files.get(&tier.config.id).unwrap_or(&0);

        if tier
            .config
            .limits
            .as_ref()
            .and_then(|limits| limits.limit)
            .is_some_and(|limit| planned_count >= limit)
        {
            continue;
        }

        eligible.push(tier);
        placed_in_earlier_tier = true;

        if tier.config.placement == crate::config::CachePlacementPolicy::Fallback {
            break;
        }
    }

    eligible
}

/// Find the FUSE mount helper using the same precedence as fuser.
///
/// An explicitly configured FUSERMOUNT_PATH takes precedence. If it is
/// invalid, do not silently select a different helper.
pub fn discover_fuse_helper() -> Option<std::path::PathBuf> {
    use std::process::Command;

    if let Some(path) = std::env::var_os("FUSERMOUNT_PATH") {
        let path = std::path::PathBuf::from(path);

        if Command::new(&path).arg("-h").output().is_ok() {
            return Some(path);
        }

        tracing::warn!(
            "FUSERMOUNT_PATH is set to '{}', but the helper could not be executed.",
            path.display()
        );
        return None;
    }

    let candidates = [
        "fusermount3",
        "fusermount",
        "mount_fusefs",
        "/sbin/fusermount3",
        "/sbin/fusermount",
        "/sbin/mount_fusefs",
        "/bin/fusermount3",
        "/bin/fusermount",
    ];

    candidates.iter().find_map(|name| {
        Command::new(name)
            .arg("-h")
            .output()
            .ok()
            .map(|_| std::path::PathBuf::from(name))
    })
}

/// Check system prerequisites for the Linux FUSE mount implementation.
pub fn check_fuse_requirements() -> std::io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    use std::process::Command;

    // Report the running kernel version for startup diagnostics.
    match std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        Ok(version) => tracing::info!("Running Linux kernel {}.", version.trim()),
        Err(error) => tracing::warn!("Could not determine kernel version: {error}"),
    }

    // The kernel must expose FUSE support.
    let filesystems = std::fs::read_to_string("/proc/filesystems")?;
    if !filesystems
        .lines()
        .any(|line| line.split_whitespace().last() == Some("fuse"))
    {
        return Err(std::io::Error::other(
            "Kernel FUSE support is unavailable: /proc/filesystems does not list fuse.",
        ));
    }

    // /dev/fuse must exist as a character device and be accessible
    // to this process, including when running under a service account.
    let device_path = std::path::Path::new("/dev/fuse");
    let metadata = std::fs::metadata(device_path).map_err(|error| {
        std::io::Error::new(error.kind(), format!("Cannot access /dev/fuse: {error}"))
    })?;

    if !metadata.file_type().is_char_device() {
        return Err(std::io::Error::other(
            "/dev/fuse exists but is not a character device.",
        ));
    }

    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device_path)
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "Cannot open /dev/fuse as the current service user: {error}. \
                     Check device permissions and service restrictions."
                ),
            )
        })?;

    tracing::info!("Kernel FUSE support and /dev/fuse access verified.");

    // Helper absence is diagnostic, not fatal.
    let helper = discover_fuse_helper();

    if let Some(helper) = helper {
        match Command::new(&helper).arg("--version").output() {
            Ok(output) => {
                let version = if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let combined = format!("{stdout}{stderr}");
                    combined.trim().to_owned()
                } else {
                    String::new()
                };

                if version.is_empty() {
                    tracing::info!(
                        "FUSE mount helper found at '{}'; version unavailable.",
                        helper.display()
                    );
                } else {
                    tracing::info!("FUSE mount helper: '{}' ({})", helper.display(), version);
                }
            }
            Err(error) => tracing::warn!(
                "FUSE mount helper '{}' was found but its version could not be read: {error}",
                helper.display()
            ),
        }
    } else {
        tracing::warn!(
            "No fusermount helper was found. Direct FUSE mounting may still work; \
             helper-based fallback and some unmount operations may fail."
        );
    }

    Ok(())
}

fn access_policy_requires_allow_other(access: &config::AccessPolicy) -> bool {
    matches!(
        access,
        config::AccessPolicy::Preset(config::AccessPreset::All) | config::AccessPolicy::Users(_)
    )
}

fn effective_uid_from_proc_status(status: &str) -> Option<u32> {
    let uid_line = status.lines().find(|line| line.starts_with("Uid:"))?;
    uid_line
        .split_once(':')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn fuse_conf_has_user_allow_other(contents: &str) -> bool {
    contents.lines().any(|line| {
        let active = line.split('#').next().unwrap_or("").trim();
        active.split_whitespace().next() == Some("user_allow_other")
    })
}

fn validate_allow_other_prerequisite(
    view_id: &str,
    mount: &Path,
    access: &config::AccessPolicy,
) -> std::io::Result<()> {
    if !access_policy_requires_allow_other(access) {
        return Ok(());
    }

    let process_status = std::fs::read_to_string("/proc/self/status")?;
    let effective_uid = effective_uid_from_proc_status(&process_status).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "could not determine the effective UID from /proc/self/status",
        )
    })?;

    if effective_uid == 0 {
        return Ok(());
    }

    let fuse_conf = std::fs::read_to_string("/etc/fuse.conf").map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "Cannot mount view/reflection '{view_id}' at '{}': this access policy requires \
                 FUSE allow_other, but /etc/fuse.conf could not be read ({error}). Add an \
                 uncommented 'user_allow_other' line to /etc/fuse.conf, or use the \
                 'owner' or 'root_and_owner' access policy.",
                mount.display()
            ),
        )
    })?;

    if !fuse_conf_has_user_allow_other(&fuse_conf) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Cannot mount view/reflection '{view_id}' at '{}': this access policy requires \
                 FUSE allow_other, but /etc/fuse.conf does not contain an active \
                 'user_allow_other' directive. Add an uncommented 'user_allow_other' line \
                 to /etc/fuse.conf and restart JPC, or use the 'owner' or 'root_and_owner' \
                 access policy.",
                mount.display()
            ),
        ));
    }

    Ok(())
}

pub fn validate_config_allow_other_prerequisite(config: &config::Config) -> std::io::Result<()> {
    validate_config_allow_other_prerequisite_with(
        config,
        || std::fs::read_to_string("/proc/self/status"),
        || std::fs::read_to_string("/etc/fuse.conf"),
    )
}

fn validate_config_allow_other_prerequisite_with<ReadStatus, ReadFuseConf>(
    config: &config::Config,
    read_status: ReadStatus,
    read_fuse_conf: ReadFuseConf,
) -> std::io::Result<()>
where
    ReadStatus: FnOnce() -> std::io::Result<String>,
    ReadFuseConf: FnOnce() -> std::io::Result<String>,
{
    let affected_mounts: Vec<(&str, &str, &str)> = config
        .views
        .iter()
        .filter(|view| access_policy_requires_allow_other(config.effective_view_access(view)))
        .map(|view| ("view", view.id.as_str(), view.mount.as_str()))
        .chain(
            config
                .reflections
                .iter()
                .filter(|reflection| {
                    access_policy_requires_allow_other(
                        config.effective_reflection_access(reflection),
                    )
                })
                .map(|reflection| {
                    (
                        "reflection",
                        reflection.id.as_str(),
                        reflection.mount.as_str(),
                    )
                }),
        )
        .collect();

    if affected_mounts.is_empty() {
        return Ok(());
    }

    let process_status = read_status()?;
    let effective_uid = effective_uid_from_proc_status(&process_status).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "could not determine the effective UID from /proc/self/status",
        )
    })?;

    if effective_uid == 0 {
        return Ok(());
    }

    let mount_list = affected_mounts
        .iter()
        .map(|(kind, id, mount)| format!("  - {kind} '{id}' at '{mount}'"))
        .collect::<Vec<_>>()
        .join("\n");

    let fuse_conf = read_fuse_conf().map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "Cannot start or reload this configuration: these mounts require FUSE \
                 allow_other, but /etc/fuse.conf could not be read ({error}). Add an \
                 uncommented 'user_allow_other' line to /etc/fuse.conf, or change their \
                 effective access policies to 'owner' or 'root_and_owner'.\n\
                 Affected mounts:\n{mount_list}"
            ),
        )
    })?;

    if !fuse_conf_has_user_allow_other(&fuse_conf) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Cannot start or reload this configuration: these mounts require FUSE \
                 allow_other, but /etc/fuse.conf does not contain an active \
                 'user_allow_other' directive. Add an uncommented 'user_allow_other' \
                 line to /etc/fuse.conf and restart JPC, or change their effective \
                 access policies to 'owner' or 'root_and_owner'.\n\
                 Affected mounts:\n{mount_list}"
            ),
        ));
    }

    Ok(())
}

pub fn mount_view_with_max_pending(
    view_id: &str,
    mount: &std::path::Path,
    filesystem: filesystem::ViewFilesystem,
    access: config::AccessPolicy,
    max_pending: usize,
) -> std::io::Result<(filesystem::ViewFilesystem, fuser::BackgroundSession)> {
    validate_allow_other_prerequisite(view_id, mount, &access)?;

    if !mount.exists() {
        tracing::warn!(
            "Mountpoint '{}' does not exist; creating it.",
            mount.display()
        );

        std::fs::create_dir(mount)?;
    }

    let mut mount_config = fuser::Config::default();
    // Keep a slow master activation from monopolizing the mount worker.
    mount_config.n_threads = Some(4);
    mount_config.mount_options.push(fuser::MountOption::RO);
    mount_config
        .mount_options
        .push(fuser::MountOption::FSName(format!(
            "jellyfin-policy-cache-{}",
            view_id
        )));
    mount_config
        .mount_options
        .push(fuser::MountOption::DefaultPermissions);
    filesystem.set_access_policy(access.clone());
    mount_config.acl = access.session_acl();

    let filesystem_handle = filesystem.clone();

    let playback_gate = crate::playback_gate::register_mount_with_max_pending(view_id, max_pending);
    filesystem_handle.set_mount_playback_gate(playback_gate);

    let session = fuser::spawn_mount(filesystem, mount, &mount_config)?;

    Ok((filesystem_handle, session))
}

pub async fn mount_view_blocking(
    view_id: String,
    mount: std::path::PathBuf,
    filesystem: filesystem::ViewFilesystem,
    access: config::AccessPolicy,
) -> std::io::Result<(filesystem::ViewFilesystem, fuser::BackgroundSession)> {
    mount_view_blocking_with_max_pending(
        view_id,
        mount,
        filesystem,
        access,
        config::DEFAULT_PLAYBACK_GATE_MAX_PENDING,
    )
    .await
}

pub async fn mount_view_blocking_with_max_pending(
    view_id: String,
    mount: std::path::PathBuf,
    filesystem: filesystem::ViewFilesystem,
    access: config::AccessPolicy,
    max_pending: usize,
) -> std::io::Result<(filesystem::ViewFilesystem, fuser::BackgroundSession)> {
    tokio::task::spawn_blocking(move || {
        mount_view_with_max_pending(&view_id, &mount, filesystem, access, max_pending)
    })
    .await
    .map_err(std::io::Error::other)?
}

pub fn load_reload_config(
    path: &std::path::Path,
) -> Result<config::Config, Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!("Loading reload configuration from '{}'.", path.display());

    let yaml = std::fs::read_to_string(path)?;
    let config: config::Config = serde_yaml::from_str(&yaml)?;

    config.validate_with_mount_checks(false)?;
    config.warn_inactive_episode_refresh_threshold_triggers();

    Ok(config)
}

pub async fn load_reload_config_blocking(
    path: &std::path::Path,
) -> Result<config::Config, Box<dyn std::error::Error + Send + Sync>> {
    let path = path.to_path_buf();

    tokio::task::spawn_blocking(move || load_reload_config(&path))
        .await
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?
}

pub fn calculate_selected_size_with_inventory(
    application: &app::Application,
    master_inventory: Option<&app::MasterFileInventory>,
) -> std::io::Result<u64> {
    calculate_selected_size_with_inventory_and_index(
        application,
        master_inventory.map(|inventory| inventory.files.as_ref()),
        master_inventory.map(|inventory| inventory.path_index.as_ref()),
    )
}

fn calculate_selected_size_with_inventory_and_index(
    application: &app::Application,
    master_files: Option<
        &std::collections::HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    >,
    inventory_index: Option<&InventoryPathIndex>,
) -> std::io::Result<u64> {
    if let Some(master_files) = master_files {
        let inventory_index = inventory_index.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "inventory index is missing while master inventory is available",
            )
        })?;
        return crate::selection::inventory_total_selected_size_with_index(
            &application.selected,
            master_files,
            inventory_index,
        );
    }

    let mut total_size = 0u64;

    for item in &application.selected {
        let source_path = application
            .master
            .resolve_local_path(std::path::Path::new(&item.path))
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no path mapping for {}", item.path),
                )
            })?;

        total_size = total_size.saturating_add(std::fs::metadata(source_path)?.len());
    }

    Ok(total_size)
}

#[derive(Debug, Clone, Copy)]
pub enum ReloadOperation {
    WhatIf,
    Full,
}

impl ReloadOperation {
    fn label(self) -> &'static str {
        match self {
            Self::WhatIf => "What-if",
            Self::Full => "Reload",
        }
    }
}

pub fn evaluate_reload(
    operation: ReloadOperation,
    config: &config::Config,
    master_libraries: &HashMap<String, jellyfin::MediaLibrary>,
    master_file_inventories: &app::MasterFileInventories,
    current_views: &[CurrentViewSummary],
) -> ReloadEvaluation {
    let mut view_summaries = Vec::new();
    let mut proposed_cache_files = ProposedCacheFiles::new();
    let mut planned_sizes = HashMap::<String, u64>::new();
    let mut planned_files = HashMap::<String, usize>::new();
    let mut planning_candidates = Vec::<WhatIfCandidate>::new();

    let mut current_cache_files = CurrentCacheFiles::new();

    for cache in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let cache_store = crate::cache::CacheStore::new(cache);

        match cache_store.cached_file_map() {
            Ok(files) => {
                let current = current_cache_files.entry(cache.id.clone()).or_default();

                for ((master_id, cache_relative_path), file) in files {
                    current.insert((master_id, cache_relative_path), file);
                }
            }

            Err(error) => {
                tracing::error!(
                    "{} cache '{}' inventory scan failed: {error}",
                    operation.label(),
                    cache.id
                );
            }
        }
    }

    for view in &config.views {
        let Some(library) = master_libraries.get(&view.master) else {
            tracing::error!(
                "{} view '{}' has no loaded library for master '{}'.",
                operation.label(),
                view.id,
                view.master
            );
            continue;
        };

        let master_inventory = master_file_inventories.get(&view.master);
        let master_files = master_inventory.map(|inventory| inventory.files.as_ref());

        match app::Application::new_with_master_inventories(
            config,
            &view.id,
            library.clone(),
            master_libraries,
            master_file_inventories,
        ) {
            Ok(application) => {
                match calculate_selected_size_with_inventory_and_index(
                    &application,
                    master_files,
                    master_inventory.map(|inventory| inventory.path_index.as_ref()),
                ) {
                    Ok(proposed_size) => {
                        let current = current_views
                            .iter()
                            .find(|current_view| current_view.view_id == view.id);

                        let (current_files, current_size) = match current {
                            Some(current_view) => {
                                if let Some(error) = &current_view.size_error {
                                    tracing::warn!(
                                        "{} current size calculation failed for view '{}': {error}",
                                        operation.label(),
                                        view.id
                                    );
                                }

                                (Some(current_view.file_count), current_view.size)
                            }
                            None => (None, None),
                        };

                        view_summaries.push(ReloadViewSummary {
                            view_id: view.id.clone(),
                            proposed_files: application.selected.len(),
                            proposed_size,
                            current_files,
                            current_size,
                        });

                        tracing::info!(
                            "{} view '{}': {} files selected, {} bytes.",
                            operation.label(),
                            view.id,
                            application.selected.len(),
                            proposed_size
                        );
                    }

                    Err(error) => {
                        tracing::error!(
                            "{} view '{}' size calculation failed: {error}",
                            operation.label(),
                            view.id
                        );
                    }
                }

                // Plan each selected item against this view's configured tier order.
                // Keep placement decisions local to the view: another view may use
                // a different order for the same physical caches.
                let tiers = application.cache_tiers.clone();

                for selection in &application.effective_cache_selections {
                    let master_id = selection.master_id.clone();

                    let Some(master) = config.master(&master_id) else {
                        tracing::error!("Could not find master '{master_id}' for selected item");
                        continue;
                    };

                    let inventory = master_file_inventories.get(&master_id);

                    let concrete_files = match inventory {
                        Some(inventory) => {
                            let files = inventory.files.as_ref();
                            let inventory_index = inventory.path_index.as_ref();
                            let files = inventory_index.file_sizes_for_item(
                                &selection.selected.item_type,
                                &selection.selected.path,
                                files,
                            );

                            if files.is_empty() {
                                tracing::error!(
                                    "No inventory files found for selected item '{}' on master '{}'",
                                    selection.selected.path,
                                    master_id
                                );
                                continue;
                            }

                            files
                        }
                        None => {
                            if matches!(
                                selection.selected.item_type,
                                crate::jellyfin::MediaType::Series
                            ) {
                                tracing::error!(
                                    "Cannot plan Series '{}' without a master file inventory",
                                    selection.selected.path
                                );
                                continue;
                            }

                            let Some(source_path) =
                                master.resolve_local_path(Path::new(&selection.selected.path))
                            else {
                                tracing::error!(
                                    "Could not resolve selected path '{}' for master '{}'",
                                    selection.selected.path,
                                    master_id
                                );
                                continue;
                            };

                            match std::fs::metadata(&source_path) {
                                Ok(metadata) if metadata.is_file() => {
                                    vec![(selection.selected.path.clone(), metadata.len())]
                                }
                                Ok(_) => {
                                    tracing::error!(
                                        "Selected path '{}' is not a regular file",
                                        source_path.display()
                                    );
                                    continue;
                                }
                                Err(error) => {
                                    tracing::error!(
                                        "Could not read selected file '{}': {}",
                                        source_path.display(),
                                        error
                                    );
                                    continue;
                                }
                            }
                        }
                    };

                    for (file_path, size) in concrete_files {
                        let Some(cache_relative_path) =
                            master.cache_relative_path(Path::new(&file_path))
                        else {
                            tracing::error!(
                                "Could not derive cache path for selected file '{}' on master '{}'",
                                file_path,
                                master_id
                            );
                            continue;
                        };

                        let expected_metadata = inventory.and_then(|files| files.get(&file_path));

                        let key = (master_id.clone(), cache_relative_path.clone());

                        // Retention is based on a verified, current copy, not merely on
                        // the existence of a cache inventory entry.
                        let has_valid_existing_copy = expected_metadata.is_some_and(|expected| {
                            tiers.iter().any(|tier| {
                                let exists_in_inventory = current_cache_files
                                    .get(&tier.config.id)
                                    .is_some_and(|files| files.contains_key(&key));

                                exists_in_inventory
                                    && matches!(
                                        tier.store.file_state(
                                            master,
                                            &cache_relative_path,
                                            expected
                                        ),
                                        Ok(crate::cache::CacheFileState::Valid)
                                    )
                            })
                        });

                        planning_candidates.push(WhatIfCandidate {
                            view_id: view.id.clone(),
                            master_id: master_id.clone(),
                            cache_relative_path,
                            size,
                            priority: selection.selected.priority,
                            rule_order: selection.selected.rule_order,
                            item_order: selection.selected.item_order,
                            has_valid_existing_copy,
                            tiers: tiers.clone(),
                        });
                    }
                }
            }
            Err(error) => {
                tracing::error!("What-if view '{}' evaluation failed: {error}", view.id);
            }
        }
    }

    sort_what_if_candidates(&mut planning_candidates);

    for candidate in planning_candidates {
        let key = (
            candidate.master_id.clone(),
            candidate.cache_relative_path.clone(),
        );

        let tiers = &candidate.tiers;

        for tier in what_if_eligible_tiers(
            tiers,
            candidate.size,
            &planned_sizes,
            &planned_files,
            &proposed_cache_files,
            &key,
        ) {
            let cache_files = proposed_cache_files
                .entry(tier.config.id.clone())
                .or_default();

            // Another view may already have proposed this same physical copy.
            if cache_files.contains_key(&key) {
                continue;
            }

            cache_files.insert(key.clone(), candidate.size);

            let planned_size = planned_sizes.entry(tier.config.id.clone()).or_default();
            *planned_size = planned_size.saturating_add(candidate.size);

            let planned_count = planned_files.entry(tier.config.id.clone()).or_default();
            *planned_count = planned_count.saturating_add(1);
        }
    }

    let mut cache_summaries = Vec::new();

    let mut cache_file_diffs = Vec::new();

    for cache in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let proposed = proposed_cache_files
            .get(&cache.id)
            .cloned()
            .unwrap_or_default();

        let current = current_cache_files
            .get(&cache.id)
            .cloned()
            .unwrap_or_default();

        let mut added = Vec::new();
        let mut refreshed = Vec::new();
        let mut removed = Vec::new();
        let mut unchanged = 0;

        for ((master_id, path), size) in &proposed {
            let Some(master) = config.master(master_id) else {
                tracing::error!(
                    "{} cache '{}' references unknown master '{}'.",
                    operation.label(),
                    cache.id,
                    master_id
                );
                continue;
            };

            let Some(master_files) = master_file_inventories.get(master_id) else {
                tracing::error!(
                    "{} cache '{}' has no file inventory for master '{}'.",
                    operation.label(),
                    cache.id,
                    master_id
                );
                continue;
            };

            let jellyfin_path = Path::new("/").join(path);

            if !master_files.contains_key(&jellyfin_path.to_string_lossy().to_string()) {
                tracing::error!(
                    "{} cache '{}' has no inventory metadata for master '{}' file '{}'.",
                    operation.label(),
                    cache.id,
                    master_id,
                    path.display()
                );
                continue;
            }

            let Some(expected) = master_files.get(&jellyfin_path.to_string_lossy().to_string())
            else {
                unreachable!("Jellyfin path was confirmed in master inventory");
            };

            let cache_store = crate::cache::CacheStore::new(cache);

            match cache_store.file_state(master, path, expected) {
                Ok(crate::cache::CacheFileState::Valid) => {
                    unchanged += 1;
                }

                Ok(crate::cache::CacheFileState::Missing) => {
                    added.push((master_id.clone(), path.clone(), *size));
                }

                Ok(crate::cache::CacheFileState::Stale) => {
                    refreshed.push((master_id.clone(), path.clone(), *size));
                }

                Err(error) => {
                    tracing::error!(
                        "{} cache '{}' could not inspect master '{}' file '{}': {error}",
                        operation.label(),
                        cache.id,
                        master_id,
                        path.display()
                    );
                }
            }
        }

        for ((master_id, path), file) in &current {
            if !proposed.contains_key(&(master_id.clone(), path.clone())) {
                removed.push((master_id.clone(), path.clone(), file.size));
            }
        }

        cache_file_diffs.push(ReloadCacheFileDiff {
            cache_id: cache.id.clone(),
            added,
            refreshed,
            removed,
            unchanged,
        });
    }

    for cache in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let proposed = proposed_cache_files.get(&cache.id);

        let current = current_cache_files.get(&cache.id);

        cache_summaries.push(ReloadCacheSummary {
            cache_id: cache.id.clone(),
            proposed_files: proposed.map(|files| files.len()).unwrap_or(0),
            proposed_size: proposed.map(|files| files.values().sum()).unwrap_or(0),
            current_files: current.map(|files| files.len()).unwrap_or(0),
            current_size: current
                .map(|files| files.values().map(|file| file.size).sum())
                .unwrap_or(0),
        });
    }

    ReloadEvaluation {
        view_summaries,
        cache_summaries,
        cache_file_diffs,
    }
}
fn build_reload_application(
    config: &config::Config,
    view_id: &str,
    master_libraries: &HashMap<String, jellyfin::MediaLibrary>,
    master_file_inventories: &app::MasterFileInventories,
) -> Result<app::Application, app::ApplicationError> {
    let resolved =
        config
            .resolve_view(view_id)
            .ok_or_else(|| app::ApplicationError::ViewNotFound {
                view_id: view_id.to_string(),
            })?;

    let library = master_libraries
        .get(&resolved.master.id)
        .cloned()
        .ok_or_else(|| app::ApplicationError::LibraryLoad {
            source: format!(
                "no loaded library available for master '{}' while reloading view '{}'",
                resolved.master.id, view_id
            )
            .into(),
        })?;

    app::Application::new_with_master_inventories(
        config,
        view_id,
        library,
        master_libraries,
        master_file_inventories,
    )
}
pub async fn apply_reload_config(
    config: &config::Config,
    master_libraries: &HashMap<String, jellyfin::MediaLibrary>,
    master_file_inventories: &app::MasterFileInventories,
    runtime_views: &mut [RuntimeView],
) -> Result<ReloadApplyResult, app::ApplicationError> {
    // Staging caches are created or updated first: a failure here (for
    // example an unwritable directory) leaves every running view untouched.
    crate::staging::registry()
        .apply_config(config)
        .map_err(|message| app::ApplicationError::CacheInit {
            source: std::io::Error::other(message),
        })?;

    // Stage an Application for every view in the NEW configuration.
    //
    // Nothing in the live runtime is modified until every Application has
    // been constructed successfully. A staging error therefore preserves
    // the existing transactional guarantee.
    let config_for_staging = config.clone();
    let libraries_for_staging = master_libraries.clone();
    let inventories_for_staging = master_file_inventories.clone();

    let mut staged = tokio::task::spawn_blocking(move || {
        let mut staged = HashMap::with_capacity(config_for_staging.views.len());

        for view in &config_for_staging.views {
            let application = build_reload_application(
                &config_for_staging,
                &view.id,
                &libraries_for_staging,
                &inventories_for_staging,
            )?;

            staged.insert(view.id.clone(), application);
        }

        Ok::<_, app::ApplicationError>(staged)
    })
    .await
    .map_err(|source| app::ApplicationError::BlockingTask { source })??;

    let mut result = ReloadApplyResult::default();

    // Applications whose mountpoint or access policy requires a new FUSE
    // session are returned for topology reconciliation in main.rs.
    for runtime_view in runtime_views.iter_mut() {
        let view_id = runtime_view.application.view.id.clone();

        let Some(application) = staged.remove(&view_id) else {
            // This runtime view no longer exists in the new configuration.
            // main.rs will unmount and remove it.
            continue;
        };

        if runtime_view.application.view.mount != application.view.mount
            || runtime_view.filesystem.access_policy()
                != config.effective_view_access(&application.view).clone()
        {
            result.topology_applications.push(application);
            continue;
        }

        runtime_view.replace_application(application);

        runtime_view
            .filesystem
            .set_read_trigger_enabled(config.refresh.read_trigger_enabled());

        runtime_view
            .filesystem
            .reload_cache_stores(&runtime_view.application.cache_stores);

        runtime_view.filesystem.set_staging(
            crate::staging::registry().staging_for_view(&runtime_view.application.view.id),
        );

        runtime_view
            .filesystem
            .reload_master(&runtime_view.application.master);

        let filesystem = runtime_view.filesystem.clone();
        let selected = runtime_view.application.selected.clone();

        if let Err(error) =
            tokio::task::spawn_blocking(move || filesystem.reload_namespace(&selected)).await
        {
            let message = format!(
                "View '{}' application was updated, but its namespace reload task failed: {error}",
                view_id
            );
            result.errors.push(message);
        }
    }

    // Anything remaining is a newly configured view.
    result.topology_applications.extend(staged.into_values());

    Ok(result)
}

pub async fn reload_full(
    config_path: &std::path::Path,
    runtime_views: &mut [RuntimeView],
    apply: bool,
    force: bool,
) -> Result<ReloadResult, Box<dyn std::error::Error + Send + Sync>> {
    let new_config = load_reload_config_blocking(config_path).await?;
    if apply {
        validate_config_allow_other_prerequisite(&new_config)?;
    }

    let session_poll_apis = if apply {
        crate::playback_gate::ensure_configured()?;
        new_config
            .masters
            .iter()
            .map(|master| {
                jellyfin::JellyfinApi::new(&master.jellyfin)
                    .map(|api| (master.id.clone(), api))
                    .map_err(|error| {
                        format!(
                            "Cannot initialize Jellyfin /Sessions poller for master '{}': {error}",
                            master.id
                        )
                    })
            })
            .collect::<Result<Vec<_>, String>>()?
    } else {
        Vec::new()
    };
    let read_completion_threshold = new_config
        .refresh
        .read_completion_threshold()
        .expect("refresh read completion threshold was validated");
    let mut master_libraries = HashMap::new();
    let mut master_file_inventories = HashMap::new();

    for master in &new_config.masters {
        let (library, source) = app::load_master_library_with_source(
            master,
            &new_config.library_snapshots,
            &new_config.library_retry,
        )
        .await?;

        let master_files = match source {
            app::LibrarySource::Live => {
                let filesystem_readiness_enabled = new_config.availability.enabled
                    && new_config.availability.readiness.filesystem.enabled;

                let source_mounts: Vec<PathBuf> = master
                    .path_mappings
                    .iter()
                    .map(|mapping| PathBuf::from(&mapping.local))
                    .collect();

                let master_is_offline = if filesystem_readiness_enabled {
                    let mut offline = source_mounts.is_empty();

                    if offline {
                        tracing::warn!(
                            "Master '{}' has no configured source mounts; using saved file inventory",
                            master.id
                        );
                    }

                    for mount in &source_mounts {
                        match crate::mount_check::mount_present_exact(mount) {
                            Ok(true) => {}
                            Ok(false) => {
                                tracing::info!(
                                    "Master '{}' source mount is absent; using saved file inventory. mount={}",
                                    master.id,
                                    mount.display()
                                );
                                offline = true;
                                break;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    "Could not verify master '{}' source mount; using saved file inventory. mount={} error={}",
                                    master.id,
                                    mount.display(),
                                    error
                                );
                                offline = true;
                                break;
                            }
                        }
                    }
                    offline
                } else {
                    false
                };

                if master_is_offline {
                    if !new_config.library_snapshots.enabled {
                        return Err(format!(
                            "Master '{}' is offline and library snapshots are disabled; refusing to build an empty live inventory",
                            master.id
                        )
                        .into());
                    }

                    let snapshot_dir = PathBuf::from(&new_config.library_snapshots.path);
                    let master_id = master.id.clone();

                    let master_files = tokio::task::spawn_blocking(move || {
                        crate::library_snapshot::load_with_metadata(
                            &snapshot_dir,
                            &master_id,
                        )
                        .map(|(_, _, master_files)| master_files)
                        .map_err(|error| {
                            std::io::Error::other(format!(
                                "could not load saved file inventory for offline master '{}': {}",
                                master_id, error
                            ))
                        })
                    })
                    .await??;

                    if master_files.is_empty() {
                        return Err(format!(
                            "Saved file inventory for offline master '{}' is empty; refusing to apply reload",
                            master.id
                        )
                        .into());
                    }

                    let inventory_index = InventoryPathIndex::new(&master_files);
                    let has_matching_item = library.items.iter().any(|item| {
                        inventory_index.contains_item(&item.item_type, &item.path, &master_files)
                    });

                    if !has_matching_item {
                        return Err(format!(
                            "Saved file inventory for offline master '{}' contains no files matching the live Jellyfin library; refusing to apply reload",
                            master.id
                        )
                        .into());
                    }

                    tracing::info!(
                        "Loaded saved file inventory for offline master '{}': {} files; retaining live Jellyfin library ({} items)",
                        master.id,
                        master_files.len(),
                        library.items.len()
                    );

                    master_files
                } else {
                    let master_for_scan = master.clone();
                    let library_for_scan = library.clone();

                    tokio::task::spawn_blocking(move || {
                        crate::library_snapshot::build_master_file_inventory_with_force(
                            &master_for_scan,
                            &library_for_scan,
                            force,
                        )
                    })
                    .await??
                }
            }
            app::LibrarySource::Snapshot { master_files, .. } => master_files,
        };

        master_file_inventories.insert(
            master.id.clone(),
            crate::app::MasterFileInventory::new(master_files),
        );
        master_libraries.insert(master.id.clone(), library);
    }

    let current_views = summarize_current_views(runtime_views);
    let config_for_evaluation = new_config.clone();
    let libraries_for_evaluation = master_libraries.clone();
    let inventories_for_evaluation = master_file_inventories.clone();

    let evaluation = tokio::task::spawn_blocking(move || {
        evaluate_reload(
            ReloadOperation::Full,
            &config_for_evaluation,
            &libraries_for_evaluation,
            &inventories_for_evaluation,
            &current_views,
        )
    })
    .await?;

    let configured_view_ids = new_config
        .views
        .iter()
        .map(|view| view.id.clone())
        .collect();

    let apply_result = if apply {
        apply_reload_config(
            &new_config,
            &master_libraries,
            &master_file_inventories,
            runtime_views,
        )
        .await?
    } else {
        ReloadApplyResult::default()
    };

    Ok(ReloadResult {
        evaluation,
        session_poll_apis,
        topology_applications: apply_result.topology_applications,
        apply_errors: apply_result.errors,
        configured_view_ids,
        read_completion_threshold,
        share_cached_files_across_views: new_config.share_cached_files_across_views,
        config: new_config,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ReloadOperation, RuntimeView, apply_reload_config, evaluate_reload, summarize_current_views,
    };
    use crate::library_snapshot::build_master_file_inventory_with_force;
    use crate::{
        app::Application,
        config::{
            CacheConfig, Config, JellyfinConfig, MasterConfig, MasterType, PathMapping,
            PlaybackGateConfig, RefreshConfig, Rule, RuleType, ViewConfig,
        },
        filesystem::ViewFilesystem,
        io_stats::IoStats,
        jellyfin::{MediaItem, MediaLibrary, MediaType},
    };
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    #[tokio::test]
    async fn apply_reload_config_is_transactional_when_later_view_fails() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master1_dir = temp_dir.path().join("master1");
        let master2_dir = temp_dir.path().join("master2");
        let cache1_dir = temp_dir.path().join("cache1");
        let cache2_dir = temp_dir.path().join("cache2");

        std::fs::create_dir_all(&master1_dir).unwrap();
        std::fs::create_dir_all(&master2_dir).unwrap();
        std::fs::create_dir_all(&cache1_dir).unwrap();
        std::fs::create_dir_all(&cache2_dir).unwrap();

        std::fs::write(master1_dir.join("old.mkv"), b"old").unwrap();
        std::fs::write(master1_dir.join("new.mkv"), b"new").unwrap();
        std::fs::write(master2_dir.join("second.mkv"), b"second").unwrap();

        let master1 = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master1".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: master1_dir.to_string_lossy().into_owned(),
            }],
        };

        let master2 = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master2".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: master2_dir.to_string_lossy().into_owned(),
            }],
        };

        let cache1 = CacheConfig {
            id: "cache1".to_string(),
            path: cache1_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache2 = CacheConfig {
            id: "cache2".to_string(),
            path: cache2_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view1 = ViewConfig {
            id: "view1".to_string(),
            mount: temp_dir
                .path()
                .join("mount1")
                .to_string_lossy()
                .into_owned(),
            master: "master1".to_string(),
            cache: "cache1".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "view1".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: Some(1),
                limit_series: None,
                limit_per_series: None,
                behind: None,
                ahead: None,
                ids: Some(vec!["old".to_string()]),
                seasons: None,
            }],
        };

        let view2 = ViewConfig {
            id: "view2".to_string(),
            mount: temp_dir
                .path()
                .join("mount2")
                .to_string_lossy()
                .into_owned(),
            master: "master2".to_string(),
            cache: "cache2".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "view2".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                limit_series: None,
                limit_per_series: None,
                behind: None,
                ahead: None,
                ids: Some(vec!["second".to_string()]),
                seasons: None,
            }],
        };

        let initial_config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master1.clone(), master2.clone()],
            caches: vec![cache1, cache2],
            views: vec![view1, view2],
            reflections: Vec::new(),
            refresh: RefreshConfig {
                read_trigger: crate::config::ReadTrigger::Disabled,
                playback_episode_refresh_threshold: 0,
                jellyfin_library_scan: Default::default(),
                interval: "1h".to_string(),
                lockout: "1m".to_string(),
                read_delay: "0s".to_string(),
                read_completion_threshold: "0".to_string(),
            },
            library_snapshots: Default::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library1 = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "old".to_string(),
                    item_type: MediaType::Movie,
                    name: "Old".to_string(),
                    path: "/media/old.mkv".to_string(),
                    size: Some(3),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "new".to_string(),
                    item_type: MediaType::Movie,
                    name: "New".to_string(),
                    path: "/media/new.mkv".to_string(),
                    size: Some(3),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let library2 = MediaLibrary {
            items: vec![MediaItem {
                id: "second".to_string(),
                item_type: MediaType::Movie,
                name: "Second".to_string(),
                path: "/media/second.mkv".to_string(),
                size: Some(6),
                date_created: None,
                date_last_content_added: None,
                premiere_date: None,
                series_id: None,
                series_name: None,
                season_number: None,
                episode_number: None,
                runtime_ticks: None,
                played: false,
                play_count: 0,
            }],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let mut master_libraries = HashMap::new();
        master_libraries.insert("master1".to_string(), library1.clone());
        master_libraries.insert("master2".to_string(), library2.clone());

        let mut master_file_inventories = HashMap::new();

        let mut inventory1 = HashMap::new();
        inventory1.insert(
            "/media/old.mkv".to_string(),
            crate::library_snapshot::MasterFileMetadata {
                size: 3,
                modified: jiff::Timestamp::now(),
            },
        );
        inventory1.insert(
            "/media/new.mkv".to_string(),
            crate::library_snapshot::MasterFileMetadata {
                size: 3,
                modified: jiff::Timestamp::now(),
            },
        );

        let mut inventory2 = HashMap::new();
        inventory2.insert(
            "/media/second.mkv".to_string(),
            crate::library_snapshot::MasterFileMetadata {
                size: 6,
                modified: jiff::Timestamp::now(),
            },
        );

        master_file_inventories.insert(
            "master1".to_string(),
            crate::app::MasterFileInventory::new(inventory1),
        );
        master_file_inventories.insert(
            "master2".to_string(),
            crate::app::MasterFileInventory::new(inventory2),
        );

        let application1 = Application::new_with_master_inventories(
            &initial_config,
            "view1",
            library1,
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        let application2 = Application::new_with_master_inventories(
            &initial_config,
            "view2",
            library2,
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        assert_eq!(application1.selected.len(), 1);
        assert_eq!(application1.selected[0].item_id, "old");

        assert_eq!(application2.selected.len(), 1);
        assert_eq!(application2.selected[0].item_id, "second");

        let (read_refresh_tx, _) = tokio::sync::watch::channel(None);

        let io_stats = Arc::new(Mutex::new(IoStats::default()));

        let filesystem1 = ViewFilesystem::new(
            &application1.master,
            application1.cache_store.clone(),
            &application1.selected,
            read_refresh_tx.clone(),
            u64::MAX,
            io_stats.clone(),
        );

        let filesystem2 = ViewFilesystem::new(
            &application2.master,
            application2.cache_store.clone(),
            &application2.selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let mut runtime_views = vec![
            RuntimeView::new(application1, filesystem1),
            RuntimeView::new(application2, filesystem2),
        ];

        // First verify that a full reload follows the new configuration when
        // an existing view is reassigned to a different master.
        let mut master_reassignment_config = initial_config.clone();

        master_reassignment_config.views[0].master = "master2".to_string();
        master_reassignment_config.views[0].cache = "cache2".to_string();
        master_reassignment_config.views[0].rules[0].ids = Some(vec!["second".to_string()]);

        apply_reload_config(
            &master_reassignment_config,
            &master_libraries,
            &master_file_inventories,
            &mut runtime_views,
        )
        .await
        .unwrap();

        assert_eq!(runtime_views[0].application.master.id, "master2");
        assert_eq!(runtime_views[0].application.cache.id, "cache2");
        assert_eq!(runtime_views[0].application.selected.len(), 1);
        assert_eq!(runtime_views[0].application.selected[0].item_id, "second");

        // The first view has a valid replacement that would select "new".
        //
        // The second view's master inventory is deliberately omitted. Its
        // replacement therefore fails after the first replacement has already
        // been successfully staged.
        let mut reload_config = initial_config.clone();

        reload_config.views[0].rules[0].ids = Some(vec!["new".to_string()]);

        let mut reload_inventories = master_file_inventories.clone();
        reload_inventories.remove("master2");

        let result = apply_reload_config(
            &reload_config,
            &master_libraries,
            &reload_inventories,
            &mut runtime_views,
        )
        .await;

        assert!(result.is_err());

        // Transactional guarantee: the first view must still contain the
        // successfully committed master2 application. The staged change
        // back to master1 selecting "new" must not have been committed.
        assert_eq!(runtime_views[0].application.master.id, "master2");
        assert_eq!(runtime_views[0].application.cache.id, "cache2");
        assert_eq!(runtime_views[0].application.selected.len(), 1);
        assert_eq!(runtime_views[0].application.selected[0].item_id, "second");

        // The second view must also remain unchanged.
        assert_eq!(runtime_views[1].application.selected.len(), 1);
        assert_eq!(runtime_views[1].application.selected[0].item_id, "second");
    }

    #[tokio::test]
    async fn evaluate_reload_classifies_cache_file_diffs() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        let cache_master_dir = cache_dir.join("master1").join("media");
        std::fs::create_dir_all(&cache_master_dir).unwrap();

        std::fs::write(master_dir.join("unchanged.mkv"), b"unchanged").unwrap();
        std::fs::write(master_dir.join("refresh.mkv"), b"refresh").unwrap();
        std::fs::write(master_dir.join("added.mkv"), b"added").unwrap();
        std::fs::write(master_dir.join("removed.mkv"), b"removed").unwrap();

        // Physical cache state:
        //
        // unchanged.mkv -> valid
        // refresh.mkv   -> stale because size differs
        // added.mkv     -> missing
        // removed.mkv   -> physical cache file but not proposed
        std::fs::copy(
            master_dir.join("unchanged.mkv"),
            cache_master_dir.join("unchanged.mkv"),
        )
        .unwrap();

        let unchanged_modified = std::fs::metadata(master_dir.join("unchanged.mkv"))
            .unwrap()
            .modified()
            .unwrap();

        std::fs::File::open(cache_master_dir.join("unchanged.mkv"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(unchanged_modified))
            .unwrap();

        std::fs::write(cache_master_dir.join("refresh.mkv"), b"stale").unwrap();

        std::fs::copy(
            master_dir.join("removed.mkv"),
            cache_master_dir.join("removed.mkv"),
        )
        .unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master1".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: master_dir.to_string_lossy().into_owned(),
            }],
        };

        let cache = CacheConfig {
            id: "cache1".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "view1".to_string(),
            mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
            master: "master1".to_string(),
            cache: "cache1".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "view1".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                limit_series: None,
                limit_per_series: None,
                behind: None,
                ahead: None,
                ids: Some(vec![
                    "unchanged".to_string(),
                    "refresh".to_string(),
                    "added".to_string(),
                ]),
                seasons: None,
            }],
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master],
            caches: vec![cache],
            views: vec![view],
            reflections: Vec::new(),
            refresh: RefreshConfig {
                read_trigger: crate::config::ReadTrigger::Disabled,
                playback_episode_refresh_threshold: 0,
                jellyfin_library_scan: Default::default(),
                interval: "1h".to_string(),
                lockout: "1m".to_string(),
                read_delay: "0s".to_string(),
                read_completion_threshold: "0".to_string(),
            },
            library_snapshots: Default::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "unchanged".to_string(),
                    item_type: MediaType::Movie,
                    name: "Unchanged".to_string(),
                    path: "/media/unchanged.mkv".to_string(),
                    size: Some(9),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "refresh".to_string(),
                    item_type: MediaType::Movie,
                    name: "Refresh".to_string(),
                    path: "/media/refresh.mkv".to_string(),
                    size: Some(7),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "added".to_string(),
                    item_type: MediaType::Movie,
                    name: "Added".to_string(),
                    path: "/media/added.mkv".to_string(),
                    size: Some(5),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let mut master_libraries = HashMap::new();
        master_libraries.insert("master1".to_string(), library);

        let mut inventory = HashMap::new();

        for (path, size) in [
            ("/media/unchanged.mkv", 9),
            ("/media/refresh.mkv", 7),
            ("/media/added.mkv", 5),
        ] {
            let source_path = master_dir.join(path.trim_start_matches("/media/"));
            let modified = std::fs::metadata(source_path).unwrap().modified().unwrap();
            let modified = jiff::Timestamp::try_from(modified).unwrap();

            inventory.insert(
                path.to_string(),
                crate::library_snapshot::MasterFileMetadata { size, modified },
            );
        }

        let mut master_file_inventories = HashMap::new();

        master_file_inventories.insert(
            "master1".to_string(),
            crate::app::MasterFileInventory::new(inventory),
        );

        let application = Application::new_with_master_inventories(
            &config,
            "view1",
            master_libraries["master1"].clone(),
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        assert_eq!(application.selected.len(), 3);

        let read_refresh_tx = tokio::sync::watch::channel(None).0;
        let io_stats = Arc::new(Mutex::new(IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &application.master,
            application.cache_store.clone(),
            &application.selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let runtime_views = vec![RuntimeView::new(application, filesystem)];

        let evaluation = evaluate_reload(
            ReloadOperation::WhatIf,
            &config,
            &master_libraries,
            &master_file_inventories,
            &summarize_current_views(&runtime_views),
        );

        let diff = evaluation
            .cache_file_diffs
            .iter()
            .find(|diff| diff.cache_id == "cache1")
            .unwrap();

        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.refreshed.len(), 1);
        assert_eq!(diff.removed.len(), 1);

        assert_eq!(diff.added[0].1, std::path::PathBuf::from("media/added.mkv"));
        assert_eq!(
            diff.refreshed[0].1,
            std::path::PathBuf::from("media/refresh.mkv")
        );
        assert_eq!(
            diff.removed[0].1,
            std::path::PathBuf::from("media/removed.mkv")
        );

        // With a one-file cache and equal priorities, retain the valid
        // existing copy instead of replacing it with another selected file.
        let mut equal_priority_config = config.clone();
        equal_priority_config.caches[0].limits = Some(crate::config::CacheLimits {
            maximum_size: None,
            minimum_free_space: None,
            maximum_file_size: None,
            limit: Some(1),
        });

        let equal_priority_evaluation = evaluate_reload(
            ReloadOperation::WhatIf,
            &equal_priority_config,
            &master_libraries,
            &master_file_inventories,
            &summarize_current_views(&runtime_views),
        );

        let equal_priority_diff = equal_priority_evaluation
            .cache_file_diffs
            .iter()
            .find(|diff| diff.cache_id == "cache1")
            .unwrap();

        assert_eq!(equal_priority_diff.unchanged, 1);
        assert!(equal_priority_diff.added.is_empty());
        assert!(equal_priority_diff.refreshed.is_empty());
        assert_eq!(equal_priority_diff.removed.len(), 2);
        assert!(
            equal_priority_diff
                .removed
                .iter()
                .any(|entry| { entry.1 == std::path::Path::new("media/refresh.mkv") })
        );
        assert!(
            equal_priority_diff
                .removed
                .iter()
                .any(|entry| { entry.1 == std::path::Path::new("media/removed.mkv") })
        );

        // A higher-priority candidate must win even when another file
        // already has a valid cache copy.
        let mut higher_priority_config = equal_priority_config.clone();

        let mut existing_rule = higher_priority_config.views[0].rules[0].clone();
        existing_rule.name = "existing".to_string();
        existing_rule.priority = 100;
        existing_rule.ids = Some(vec!["unchanged".to_string()]);

        let mut higher_priority_rule = existing_rule.clone();
        higher_priority_rule.name = "higher-priority".to_string();
        higher_priority_rule.priority = 200;
        higher_priority_rule.ids = Some(vec!["added".to_string()]);

        higher_priority_config.views[0].rules = vec![existing_rule, higher_priority_rule];

        let higher_priority_application = Application::new_with_master_inventories(
            &higher_priority_config,
            "view1",
            master_libraries["master1"].clone(),
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        dbg!(&higher_priority_application.effective_cache_selections);

        let higher_priority_read_refresh_tx = tokio::sync::watch::channel(None).0;
        let higher_priority_io_stats = Arc::new(Mutex::new(IoStats::default()));

        let higher_priority_filesystem = ViewFilesystem::new(
            &higher_priority_application.master,
            higher_priority_application.cache_store.clone(),
            &higher_priority_application.selected,
            higher_priority_read_refresh_tx,
            u64::MAX,
            higher_priority_io_stats,
        );

        let higher_priority_runtime_views = vec![RuntimeView::new(
            higher_priority_application,
            higher_priority_filesystem,
        )];

        let higher_priority_evaluation = evaluate_reload(
            ReloadOperation::WhatIf,
            &higher_priority_config,
            &master_libraries,
            &master_file_inventories,
            &summarize_current_views(&higher_priority_runtime_views),
        );

        let higher_priority_diff = higher_priority_evaluation
            .cache_file_diffs
            .iter()
            .find(|diff| diff.cache_id == "cache1")
            .unwrap();

        assert_eq!(higher_priority_diff.unchanged, 0);
        assert_eq!(higher_priority_diff.added.len(), 1);
        assert_eq!(
            higher_priority_diff.added[0].1,
            std::path::PathBuf::from("media/added.mkv")
        );
        assert!(higher_priority_diff.refreshed.is_empty());
        assert_eq!(higher_priority_diff.removed.len(), 3);

        // Cache membership must be respected when multiple views select
        // the same media item but have different eligible cache tiers.
        let mut membership_config = config.clone();

        let mut cache_ssd = config.caches[0].clone();
        cache_ssd.id = "cache_ssd".to_string();
        cache_ssd.path = temp_dir
            .path()
            .join("cache-ssd")
            .to_string_lossy()
            .into_owned();

        let mut cache_usb = config.caches[0].clone();
        cache_usb.id = "cache_usb".to_string();
        cache_usb.path = temp_dir
            .path()
            .join("cache-usb")
            .to_string_lossy()
            .into_owned();

        let mut cache_hdd = config.caches[0].clone();
        cache_hdd.id = "cache_hdd".to_string();
        cache_hdd.path = temp_dir
            .path()
            .join("cache-hdd")
            .to_string_lossy()
            .into_owned();

        membership_config.caches = vec![cache_ssd, cache_usb, cache_hdd];

        membership_config.cache_order = Some(vec![
            "cache_ssd".to_string(),
            "cache_usb".to_string(),
            "cache_hdd".to_string(),
        ]);

        let mut view_a = config.views[0].clone();
        let mut view_b = view_a.clone();

        view_a.cache = "cache_ssd".to_string();
        view_a.cache_tiers = Some(vec!["cache_ssd".to_string(), "cache_usb".to_string()]);
        view_a.rules[0].ids = Some(vec!["added".to_string()]);

        view_b.id = "view2".to_string();
        view_b.mount = temp_dir
            .path()
            .join("mount-view2")
            .to_string_lossy()
            .into_owned();
        view_b.cache = "cache_usb".to_string();
        view_b.cache_tiers = Some(vec!["cache_usb".to_string(), "cache_hdd".to_string()]);
        view_b.rules[0].ids = Some(vec!["added".to_string()]);

        membership_config.views = vec![view_a, view_b];

        let application_a = Application::new_with_master_inventories(
            &membership_config,
            "view1",
            master_libraries["master1"].clone(),
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        let application_b = Application::new_with_master_inventories(
            &membership_config,
            "view2",
            master_libraries["master1"].clone(),
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        assert_eq!(application_a.selected.len(), 1);
        assert_eq!(application_b.selected.len(), 1);

        let read_refresh_tx = tokio::sync::watch::channel(None).0;
        let io_stats = Arc::new(Mutex::new(IoStats::default()));

        let filesystem_a = ViewFilesystem::new(
            &application_a.master,
            application_a.cache_store.clone(),
            &application_a.selected,
            read_refresh_tx.clone(),
            u64::MAX,
            io_stats.clone(),
        );

        let filesystem_b = ViewFilesystem::new(
            &application_b.master,
            application_b.cache_store.clone(),
            &application_b.selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let membership_runtime_views = vec![
            RuntimeView::new(application_a, filesystem_a),
            RuntimeView::new(application_b, filesystem_b),
        ];

        let membership_evaluation = evaluate_reload(
            ReloadOperation::WhatIf,
            &membership_config,
            &master_libraries,
            &master_file_inventories,
            &summarize_current_views(&membership_runtime_views),
        );

        let added_in = |cache_id: &str| {
            membership_evaluation
                .cache_file_diffs
                .iter()
                .find(|diff| diff.cache_id == cache_id)
                .unwrap()
                .added
                .iter()
                .filter(|(_, path, _)| *path == std::path::Path::new("media/added.mkv"))
                .count()
        };

        // View A proposes SSD. View B cannot use that copy because SSD
        // is not one of its eligible cache tiers, so it proposes USB.
        assert_eq!(added_in("cache_ssd"), 1);
        assert_eq!(added_in("cache_usb"), 1);
        assert_eq!(added_in("cache_hdd"), 0);
    }

    #[test]
    fn what_if_rejects_zero_file_limit() {
        use crate::app;
        use crate::config::{CacheConfig, CacheLimits, CachePlacementPolicy};
        use crate::runtime::what_if_tier_rejects_file;

        let cache = CacheConfig {
            id: "primary".to_string(),
            path: "/tmp/primary".to_string(),
            limits: Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(0),
            }),
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let tier =
            app::CacheTier::new(cache.clone(), crate::cache::CacheStore::new(&cache)).unwrap();

        assert!(what_if_tier_rejects_file(&tier, 100, 0));
    }

    #[test]
    fn what_if_eligible_tiers() {
        use crate::app;
        use crate::config::{CacheConfig, CacheLimits, CachePlacementPolicy};
        use crate::runtime::ProposedCacheFiles;
        use crate::runtime::what_if_eligible_tiers;

        let primary = CacheConfig {
            id: "primary".to_string(),
            path: "/tmp/primary".to_string(),
            limits: Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(0),
            }),
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let secondary = CacheConfig {
            id: "secondary".to_string(),
            path: "/tmp/secondary".to_string(),
            limits: None,
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let tiers = vec![
            app::CacheTier::new(primary.clone(), crate::cache::CacheStore::new(&primary)).unwrap(),
            app::CacheTier::new(secondary.clone(), crate::cache::CacheStore::new(&secondary))
                .unwrap(),
        ];

        let planned_sizes = std::collections::HashMap::new();
        let planned_files = std::collections::HashMap::new();

        let proposed = ProposedCacheFiles::new();
        let key = ("master".to_string(), std::path::PathBuf::from("test.mkv"));

        let eligible =
            what_if_eligible_tiers(&tiers, 100, &planned_sizes, &planned_files, &proposed, &key);

        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].config.id, "secondary");
    }

    #[test]
    fn what_if_skips_full_tier_and_uses_fallback() {
        use crate::app;
        use crate::config::{CacheConfig, CacheLimits, CachePlacementPolicy};
        use crate::runtime::ProposedCacheFiles;
        use crate::runtime::what_if_eligible_tiers;

        let make_cache = |id: &str, limit: Option<usize>| CacheConfig {
            id: id.to_string(),
            path: format!("/tmp/{id}"),
            limits: limit.map(|limit| CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(limit),
            }),
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let primary = make_cache("primary", Some(1));
        let secondary = make_cache("secondary", None);

        let tiers = vec![
            app::CacheTier::new(primary.clone(), crate::cache::CacheStore::new(&primary)).unwrap(),
            app::CacheTier::new(secondary.clone(), crate::cache::CacheStore::new(&secondary))
                .unwrap(),
        ];

        let planned_sizes = std::collections::HashMap::new();
        let planned_files = std::collections::HashMap::from([("primary".to_string(), 1usize)]);

        let proposed = ProposedCacheFiles::new();
        let key = ("master".to_string(), std::path::PathBuf::from("test.mkv"));

        let eligible =
            what_if_eligible_tiers(&tiers, 100, &planned_sizes, &planned_files, &proposed, &key);

        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].config.id, "secondary");
    }

    #[test]
    fn what_if_accepts_existing_proposal_in_full_tier() {
        use crate::app;
        use crate::config::{CacheConfig, CacheLimits, CachePlacementPolicy};
        use crate::runtime::{ProposedCacheFiles, what_if_eligible_tiers};

        let cache = CacheConfig {
            id: "primary".to_string(),
            path: "/tmp/primary".to_string(),
            limits: Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(1),
            }),
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let tiers = vec![
            app::CacheTier::new(cache.clone(), crate::cache::CacheStore::new(&cache)).unwrap(),
        ];

        let key = ("master".to_string(), std::path::PathBuf::from("test.mkv"));
        let planned_sizes = std::collections::HashMap::from([("primary".to_string(), 100_u64)]);
        let planned_files = std::collections::HashMap::from([("primary".to_string(), 1_usize)]);

        let proposed = ProposedCacheFiles::from([(
            "primary".to_string(),
            std::collections::HashMap::from([(key.clone(), 100_u64)]),
        )]);

        let eligible =
            what_if_eligible_tiers(&tiers, 100, &planned_sizes, &planned_files, &proposed, &key);

        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].config.id, "primary");
    }

    #[test]
    fn what_if_existing_proposal_stops_at_fallback_tier() {
        use crate::app;
        use crate::config::{CacheConfig, CachePlacementPolicy};
        use crate::runtime::{ProposedCacheFiles, what_if_eligible_tiers};

        let make_cache = |id: &str| CacheConfig {
            id: id.to_string(),
            path: format!("/tmp/{id}"),
            limits: None,
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let primary = make_cache("primary");
        let secondary = make_cache("secondary");

        let tiers = vec![
            app::CacheTier::new(primary.clone(), crate::cache::CacheStore::new(&primary)).unwrap(),
            app::CacheTier::new(secondary.clone(), crate::cache::CacheStore::new(&secondary))
                .unwrap(),
        ];

        let key = ("master".to_string(), std::path::PathBuf::from("test.mkv"));
        let proposed = ProposedCacheFiles::from([(
            "primary".to_string(),
            std::collections::HashMap::from([(key.clone(), 100_u64)]),
        )]);

        let eligible = what_if_eligible_tiers(
            &tiers,
            100,
            &std::collections::HashMap::new(),
            &std::collections::HashMap::new(),
            &proposed,
            &key,
        );

        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].config.id, "primary");
    }

    #[test]
    fn what_if_candidates_prefer_valid_existing_copy_at_equal_priority() {
        use crate::runtime::WhatIfCandidate;
        use crate::runtime::sort_what_if_candidates;
        use std::path::PathBuf;
        let candidate = |view_id: &str, priority: i32, existing: bool| WhatIfCandidate {
            view_id: view_id.to_string(),
            master_id: "master".to_string(),
            cache_relative_path: PathBuf::from(format!("{view_id}.mkv")),
            size: 100,
            priority,
            rule_order: 0,
            item_order: 0,
            has_valid_existing_copy: existing,
            tiers: Vec::new(),
        };

        let mut candidates = vec![
            candidate("new-copy", 50, false),
            candidate("existing-copy", 50, true),
            candidate("higher-priority", 60, false),
        ];

        sort_what_if_candidates(&mut candidates);

        assert_eq!(candidates[0].view_id, "higher-priority");
        assert_eq!(candidates[1].view_id, "existing-copy");
        assert_eq!(candidates[2].view_id, "new-copy");
    }

    #[test]
    fn master_file_inventory_skips_missing_master_file_without_force() {
        let temp_dir = tempfile::tempdir().unwrap();
        let media_file = temp_dir.path().join("movie.mkv");

        std::fs::write(&media_file, b"movie").unwrap();

        let master = crate::config::MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test-master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://127.0.0.1:8096".to_string(),
                api_key: "test".to_string(),
                user_id: "test".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: temp_dir.path().to_string_lossy().to_string(),
            }],
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "movie-1".to_string(),
                    item_type: MediaType::Movie,
                    name: "Movie".to_string(),
                    path: "/media/movie.mkv".to_string(),
                    size: Some(5),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "missing-1".to_string(),
                    item_type: MediaType::Movie,
                    name: "Missing".to_string(),
                    path: "/media/missing.mkv".to_string(),
                    size: Some(7),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let result = build_master_file_inventory_with_force(&master, &library, false);

        let inventory = result.expect("missing library entries should be skipped");
        assert_eq!(inventory.len(), 1);
        assert!(inventory.contains_key("/media/movie.mkv"));
        assert!(!inventory.contains_key("/media/missing.mkv"));
    }

    #[test]
    fn master_file_inventory_force_skips_missing_master_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let media_file = temp_dir.path().join("movie.mkv");

        std::fs::write(&media_file, b"movie").unwrap();

        let master = crate::config::MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test-master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://127.0.0.1:8096".to_string(),
                api_key: "test".to_string(),
                user_id: "test".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: temp_dir.path().to_string_lossy().to_string(),
            }],
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "movie-1".to_string(),
                    item_type: MediaType::Movie,
                    name: "Movie".to_string(),
                    path: "/media/movie.mkv".to_string(),
                    size: Some(999_999),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "missing-1".to_string(),
                    item_type: MediaType::Movie,
                    name: "Missing".to_string(),
                    path: "/media/missing.mkv".to_string(),
                    size: Some(7),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let inventory = build_master_file_inventory_with_force(&master, &library, true).unwrap();

        assert_eq!(inventory.len(), 1);

        let recorded = inventory.get("/media/movie.mkv").unwrap();
        assert_eq!(recorded.size, 5);
        assert!(!inventory.contains_key("/media/missing.mkv"));
    }

    #[tokio::test]
    async fn evaluate_reload_uses_saved_snapshot_when_master_is_offline() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");
        let snapshot_dir = temp_dir.path().join("snapshots");

        std::fs::create_dir_all(&master_dir).unwrap();
        let cache_master_dir = cache_dir.join("master1").join("media");
        std::fs::create_dir_all(&cache_master_dir).unwrap();

        let files = [
            ("unchanged.mkv", b"unchanged".as_slice()),
            ("refresh.mkv", b"refresh".as_slice()),
            ("added.mkv", b"added".as_slice()),
            ("removed.mkv", b"removed".as_slice()),
            (
                "Matlock (2024)/Season 1/S01E01.mkv",
                b"episode one".as_slice(),
            ),
            (
                "Matlock (2024)/Season 1/S01E02.mkv",
                b"episode two".as_slice(),
            ),
        ];

        for (name, contents) in files {
            let file_path = master_dir.join(name);
            std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
            std::fs::write(file_path, contents).unwrap();
        }

        std::fs::copy(
            master_dir.join("unchanged.mkv"),
            cache_master_dir.join("unchanged.mkv"),
        )
        .unwrap();

        let unchanged_modified = std::fs::metadata(master_dir.join("unchanged.mkv"))
            .unwrap()
            .modified()
            .unwrap();

        std::fs::File::open(cache_master_dir.join("unchanged.mkv"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(unchanged_modified))
            .unwrap();

        std::fs::write(cache_master_dir.join("refresh.mkv"), b"stale").unwrap();

        std::fs::copy(
            master_dir.join("removed.mkv"),
            cache_master_dir.join("removed.mkv"),
        )
        .unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master1".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: master_dir.to_string_lossy().into_owned(),
            }],
        };

        let cache = CacheConfig {
            id: "cache1".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "view1".to_string(),
            mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
            master: "master1".to_string(),
            cache: "cache1".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "view1".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                limit_series: None,
                limit_per_series: None,
                behind: None,
                ahead: None,
                ids: Some(vec![
                    "unchanged".to_string(),
                    "refresh".to_string(),
                    "added".to_string(),
                    "series".to_string(),
                ]),
                seasons: None,
            }],
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master],
            caches: vec![cache],
            views: vec![view],
            reflections: Vec::new(),
            refresh: RefreshConfig {
                read_trigger: crate::config::ReadTrigger::Disabled,
                playback_episode_refresh_threshold: 0,
                jellyfin_library_scan: Default::default(),
                interval: "1h".to_string(),
                lockout: "1m".to_string(),
                read_delay: "0s".to_string(),
                read_completion_threshold: "0".to_string(),
            },
            library_snapshots: Default::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "unchanged".to_string(),
                    item_type: MediaType::Movie,
                    name: "Unchanged".to_string(),
                    path: "/media/unchanged.mkv".to_string(),
                    size: Some(9),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "refresh".to_string(),
                    item_type: MediaType::Movie,
                    name: "Refresh".to_string(),
                    path: "/media/refresh.mkv".to_string(),
                    size: Some(7),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "added".to_string(),
                    item_type: MediaType::Movie,
                    name: "Added".to_string(),
                    path: "/media/added.mkv".to_string(),
                    size: Some(5),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "series".to_string(),
                    item_type: MediaType::Series,
                    name: "Matlock (2024)".to_string(),
                    path: "/media/Matlock (2024)".to_string(),
                    size: None,
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: None,
                    played: false,
                    play_count: 0,
                },
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let mut inventory = HashMap::new();

        for (path, size) in [
            ("/media/unchanged.mkv", 9),
            ("/media/refresh.mkv", 7),
            ("/media/added.mkv", 5),
            ("/media/Matlock (2024)/Season 1/S01E01.mkv", 11),
            ("/media/Matlock (2024)/Season 1/S01E02.mkv", 13),
        ] {
            let source_path = master_dir.join(path.trim_start_matches("/media/"));
            let modified = std::fs::metadata(source_path).unwrap().modified().unwrap();
            let modified = jiff::Timestamp::try_from(modified).unwrap();

            inventory.insert(
                path.to_string(),
                crate::library_snapshot::MasterFileMetadata { size, modified },
            );
        }

        crate::library_snapshot::save(&snapshot_dir, "master1", &library, &inventory).unwrap();

        let (saved_library, _, saved_inventory) =
            crate::library_snapshot::load_with_metadata(&snapshot_dir, "master1").unwrap();

        // The snapshot is now the only source of master metadata.
        std::fs::remove_dir_all(&master_dir).unwrap();

        let mut master_libraries = HashMap::new();
        master_libraries.insert("master1".to_string(), saved_library);

        let mut master_file_inventories = HashMap::new();
        master_file_inventories.insert(
            "master1".to_string(),
            crate::app::MasterFileInventory::new(saved_inventory),
        );

        let application = Application::new_with_master_inventories(
            &config,
            "view1",
            master_libraries["master1"].clone(),
            &master_libraries,
            &master_file_inventories,
        )
        .unwrap();

        assert_eq!(application.selected.len(), 4);

        let read_refresh_tx = tokio::sync::watch::channel(None).0;
        let io_stats = Arc::new(Mutex::new(IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &application.master,
            application.cache_store.clone(),
            &application.selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let runtime_views = vec![RuntimeView::new(application, filesystem)];

        let evaluation = evaluate_reload(
            ReloadOperation::WhatIf,
            &config,
            &master_libraries,
            &master_file_inventories,
            &summarize_current_views(&runtime_views),
        );

        let diff = evaluation
            .cache_file_diffs
            .iter()
            .find(|diff| diff.cache_id == "cache1")
            .unwrap();

        assert_eq!(diff.unchanged, 1);
        assert_eq!(diff.added.len(), 3);

        for expected_path in [
            "media/Matlock (2024)/Season 1/S01E01.mkv",
            "media/Matlock (2024)/Season 1/S01E02.mkv",
        ] {
            assert!(
                diff.added
                    .iter()
                    .any(|(_, path, _)| path == std::path::Path::new(expected_path)),
                "missing Series episode cache candidate: {expected_path}"
            );
        }
        assert_eq!(diff.refreshed.len(), 1);
        assert_eq!(diff.removed.len(), 1);

        assert!(
            diff.added
                .iter()
                .any(|(_, path, _)| path == std::path::Path::new("media/added.mkv")),
            "missing added Movie cache candidate"
        );
        assert_eq!(
            diff.refreshed[0].1,
            std::path::PathBuf::from("media/refresh.mkv")
        );
        assert_eq!(
            diff.removed[0].1,
            std::path::PathBuf::from("media/removed.mkv")
        );
    }
}

#[cfg(test)]
mod allow_other_prerequisite_tests {
    use super::{
        access_policy_requires_allow_other, effective_uid_from_proc_status,
        fuse_conf_has_user_allow_other, validate_config_allow_other_prerequisite_with,
    };
    use crate::config::{AccessPolicy, AccessPreset, AccessUsers, Config};
    use std::cell::Cell;

    fn sample_config() -> Config {
        let mut config: Config = serde_yaml::from_str(include_str!("../config.full.sample.yaml"))
            .expect("sample configuration should deserialize");

        // Preserve the mount-access fixture expected by these tests.
        config.views[0].id = "view_secondary".to_string();
        config.views[1].access = Some(AccessPolicy::Preset(AccessPreset::Owner));
        config.reflections[0].id = "reflect_exfat".to_string();

        config
    }

    fn non_root_status() -> String {
        "Name:\ttest\nUid:\t1000\t1000\t1000\t1000\n".to_owned()
    }

    #[test]
    fn detects_active_user_allow_other_directive() {
        assert!(fuse_conf_has_user_allow_other("user_allow_other\n"));
        assert!(fuse_conf_has_user_allow_other("  user_allow_other  \n"));
        assert!(fuse_conf_has_user_allow_other(
            "user_allow_other # permit non-root mounts\n"
        ));
    }

    #[test]
    fn ignores_commented_or_nonmatching_directives() {
        assert!(!fuse_conf_has_user_allow_other("#user_allow_other\n"));
        assert!(!fuse_conf_has_user_allow_other("  # user_allow_other\n"));
        assert!(!fuse_conf_has_user_allow_other("not_user_allow_other\n"));
        assert!(!fuse_conf_has_user_allow_other(""));
    }

    #[test]
    fn parses_effective_uid_from_proc_status() {
        let status = "Name:\ttest\nUid:\t1000\t1001\t1002\t1003\n";
        assert_eq!(effective_uid_from_proc_status(status), Some(1001));
        assert_eq!(effective_uid_from_proc_status("Name:\ttest\n"), None);
    }

    #[test]
    fn identifies_policies_that_require_allow_other() {
        assert!(access_policy_requires_allow_other(&AccessPolicy::default()));
        assert!(access_policy_requires_allow_other(&AccessPolicy::Preset(
            AccessPreset::All
        )));
        assert!(access_policy_requires_allow_other(&AccessPolicy::Users(
            AccessUsers { users: vec![1000] }
        )));

        assert!(!access_policy_requires_allow_other(&AccessPolicy::Preset(
            AccessPreset::Owner
        )));
        assert!(!access_policy_requires_allow_other(&AccessPolicy::Preset(
            AccessPreset::RootAndOwner
        )));
    }

    #[test]
    fn skips_system_file_reads_when_no_mount_requires_allow_other() {
        let mut config = sample_config();
        config.access = AccessPolicy::Preset(AccessPreset::Owner);

        let status_read = Cell::new(false);
        let fuse_read = Cell::new(false);

        let result = validate_config_allow_other_prerequisite_with(
            &config,
            || {
                status_read.set(true);
                Ok(non_root_status())
            },
            || {
                fuse_read.set(true);
                Ok(String::new())
            },
        );

        assert!(result.is_ok());
        assert!(!status_read.get());
        assert!(!fuse_read.get());
    }

    #[test]
    fn root_skips_fuse_conf_check() {
        let config = sample_config();
        let fuse_read = Cell::new(false);

        let result = validate_config_allow_other_prerequisite_with(
            &config,
            || Ok("Name:\ttest\nUid:\t0\t0\t0\t0\n".to_owned()),
            || {
                fuse_read.set(true);
                Ok(String::new())
            },
        );

        assert!(result.is_ok());
        assert!(!fuse_read.get());
    }

    #[test]
    fn reports_all_affected_mounts_when_directive_is_missing() {
        let config = sample_config();

        let error = validate_config_allow_other_prerequisite_with(
            &config,
            || Ok(non_root_status()),
            || Ok("# user_allow_other\n".to_owned()),
        )
        .expect_err("missing directive should fail");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);

        let message = error.to_string();
        assert!(message.contains("view 'view_secondary'"));
        assert!(message.contains("reflection 'reflect_exfat'"));
        assert!(message.contains("user_allow_other"));
    }

    #[test]
    fn checks_users_policy_and_accepts_active_directive() {
        let mut config = sample_config();
        config.access = AccessPolicy::Users(AccessUsers { users: vec![1000] });

        let result = validate_config_allow_other_prerequisite_with(
            &config,
            || Ok(non_root_status()),
            || Ok("user_allow_other\n".to_owned()),
        );

        assert!(result.is_ok());
    }

    #[test]
    fn effective_restrictive_overrides_remove_mounts_from_preflight() {
        let mut config = sample_config();
        config.access = AccessPolicy::Preset(AccessPreset::All);
        config.views[0].access = Some(AccessPolicy::Preset(AccessPreset::Owner));
        config.reflections[0].access = Some(AccessPolicy::Preset(AccessPreset::RootAndOwner));

        let status_read = Cell::new(false);
        let fuse_read = Cell::new(false);

        let result = validate_config_allow_other_prerequisite_with(
            &config,
            || {
                status_read.set(true);
                Ok(non_root_status())
            },
            || {
                fuse_read.set(true);
                Ok(String::new())
            },
        );

        assert!(result.is_ok());
        assert!(!status_read.get());
        assert!(!fuse_read.get());
    }

    #[test]
    fn effective_users_override_still_requires_allow_other() {
        let mut config = sample_config();
        config.access = AccessPolicy::Preset(AccessPreset::Owner);
        config.views[0].access = Some(AccessPolicy::Users(AccessUsers { users: vec![1000] }));

        let error = validate_config_allow_other_prerequisite_with(
            &config,
            || Ok(non_root_status()),
            || Ok(String::new()),
        )
        .expect_err("users override still requires allow_other");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("view 'view_secondary'"));
        assert!(!error.to_string().contains("reflection 'reflect_exfat'"));
    }
}
