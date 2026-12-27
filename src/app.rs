use crate::cache::CacheStore;
use crate::jellyfin::MediaLibrary;
use crate::selection::{InventoryPathIndex, SelectedMedia, SelectionEngine};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::config::{CacheConfig, Config, LibraryRetryConfig, MasterConfig, ViewConfig};

#[derive(Debug)]
pub enum LibrarySource {
    Live,
    Snapshot {
        library_saved_at: jiff::Timestamp,
        master_metadata_saved_at: Option<jiff::Timestamp>,
        master_files:
            std::collections::HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    },
}

pub struct LibrarySnapshotRefreshResult {
    pub library: MediaLibrary,
    pub library_snapshot_saved: bool,
    pub library_snapshot_error: Option<String>,
    pub master_metadata_saved: bool,
    pub master_metadata_skipped: bool,
    pub master_metadata_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MasterFileInventory {
    pub files: std::sync::Arc<HashMap<String, crate::library_snapshot::MasterFileMetadata>>,
    pub path_index: std::sync::Arc<InventoryPathIndex>,
}

impl MasterFileInventory {
    pub fn new(files: HashMap<String, crate::library_snapshot::MasterFileMetadata>) -> Self {
        Self::from_shared(std::sync::Arc::new(files))
    }

    pub fn from_shared(
        files: std::sync::Arc<HashMap<String, crate::library_snapshot::MasterFileMetadata>>,
    ) -> Self {
        let path_index = std::sync::Arc::new(InventoryPathIndex::new(files.as_ref()));
        Self { files, path_index }
    }
}

impl std::ops::Deref for MasterFileInventory {
    type Target = HashMap<String, crate::library_snapshot::MasterFileMetadata>;

    fn deref(&self) -> &Self::Target {
        self.files.as_ref()
    }
}

impl AsRef<HashMap<String, crate::library_snapshot::MasterFileMetadata>> for MasterFileInventory {
    fn as_ref(&self) -> &HashMap<String, crate::library_snapshot::MasterFileMetadata> {
        self.files.as_ref()
    }
}

pub type MasterFileInventories = HashMap<String, MasterFileInventory>;

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];

    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}
#[derive(Clone)]
pub struct CacheSelection {
    pub view_id: String,
    pub master_id: String,
    pub selected: Vec<SelectedMedia>,
}
#[derive(Debug, Clone)]
pub struct EffectiveCacheSelection {
    pub view_id: String,
    pub master_id: String,
    pub selected: SelectedMedia,
}
#[derive(Clone)]
pub struct CacheTier {
    pub config: CacheConfig,
    pub store: CacheStore,
    pub parsed_limits: crate::config::ParsedCacheLimits,
}

impl CacheTier {
    pub fn new(config: CacheConfig, store: CacheStore) -> Result<Self, String> {
        let parsed_limits = match &config.limits {
            Some(limits) => crate::config::ParsedCacheLimits::try_from(limits)?,
            None => crate::config::ParsedCacheLimits::default(),
        };

        Ok(Self {
            config,
            store,
            parsed_limits,
        })
    }
}

pub(crate) fn should_skip_cache_tier(
    placement: crate::config::CachePlacementPolicy,
    allow_duplicates: bool,
    already_in_earlier_tier: bool,
) -> bool {
    already_in_earlier_tier
        && (placement == crate::config::CachePlacementPolicy::Fallback || !allow_duplicates)
}

pub(crate) struct CachePlacementView<'a> {
    pub(crate) master_id: &'a str,
    pub(crate) selected: &'a [SelectedMedia],
    pub(crate) cache_tiers: &'a [CacheTier],
}

fn should_skip_population_for_views(
    placement: crate::config::CachePlacementPolicy,
    allow_duplicates: bool,
    earlier_copy_by_view: impl IntoIterator<Item = bool>,
) -> bool {
    let (any_matching_view, all_have_earlier_copy) = earlier_copy_by_view
        .into_iter()
        .fold((false, true), |(_, all), has_copy| (true, all && has_copy));

    any_matching_view && should_skip_cache_tier(placement, allow_duplicates, all_have_earlier_copy)
}

pub(crate) fn cache_population_selections(
    selections: &[EffectiveCacheSelection],
    masters: &HashMap<String, MasterConfig>,
    dependent_views: &[CachePlacementView<'_>],
    target_cache: &CacheConfig,
) -> Vec<EffectiveCacheSelection> {
    selections
        .iter()
        .filter(|selection| {
            let Some(master) = masters.get(&selection.master_id) else {
                return true;
            };

            let Some(relative) =
                master.cache_relative_path(std::path::Path::new(&selection.selected.path))
            else {
                return true;
            };

            let earlier_copy_by_view = dependent_views
                .iter()
                .filter(|view| {
                    view.master_id == selection.master_id
                        && view
                            .selected
                            .iter()
                            .any(|item| item.path == selection.selected.path)
                })
                .map(|view| {
                    let Some(tier_index) = view
                        .cache_tiers
                        .iter()
                        .position(|tier| tier.config.id == target_cache.id)
                    else {
                        return false;
                    };

                    view.cache_tiers[..tier_index]
                        .iter()
                        .any(|earlier| earlier.store.contains(&selection.master_id, &relative))
                });

            !should_skip_population_for_views(
                target_cache.placement,
                target_cache.allow_duplicates,
                earlier_copy_by_view,
            )
        })
        .cloned()
        .collect()
}

#[derive(Debug, Error)]
enum TierPlacementError {
    #[error("{0}")]
    Rejected(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy)]
enum CacheItemOutcome {
    PreExisting {
        size: u64,
    },
    Copied {
        size: u64,
        elapsed: std::time::Duration,
    },
}
pub struct Application {
    pub masters: HashMap<String, MasterConfig>,
    pub view: ViewConfig,
    pub master: MasterConfig,
    pub cache: CacheConfig,
    pub cache_store: CacheStore,
    pub cache_stores: Vec<CacheStore>,
    pub cache_tiers: Vec<CacheTier>,
    pub library: MediaLibrary,
    pub selected: Vec<SelectedMedia>,
    pub cache_selections: Vec<CacheSelection>,
    pub effective_cache_selections: Vec<EffectiveCacheSelection>,
    pub master_file_inventory: MasterFileInventory,
    pub effective_rules: Vec<crate::config::Rule>,
    pub effective_limits: Option<crate::config::ParsedViewLimits>,
    pub effective_filters: Vec<crate::selection::CompiledFilter>,
}

#[derive(Debug, Error)]
pub enum ApplicationError {
    #[error("view '{view_id}' could not be resolved")]
    ViewNotFound { view_id: String },

    #[error("failed to load Jellyfin library: {source}")]
    LibraryLoad {
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("failed to load Jellyfin Next Up: {source}")]
    NextUpLoad {
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("library retry configuration is invalid: {reason}")]
    RetryConfiguration { reason: String },

    #[error(
        "Jellyfin library load for master '{master_id}' stopped after \
         {attempts} attempts and {elapsed:?}: {last_error}"
    )]
    LibraryRetryExhausted {
        master_id: String,
        attempts: usize,
        elapsed: std::time::Duration,
        last_error: String,
    },

    #[error("failed to initialize cache: {source}")]
    CacheInit { source: std::io::Error },

    #[error("blocking filesystem task failed: {source}")]
    BlockingTask { source: tokio::task::JoinError },

    #[error("failed to compile selection policy: {reason}")]
    SelectionPolicy { reason: String },

    #[error("invalid limits for cache '{cache_id}': {reason}")]
    CacheLimits { cache_id: String, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshSelectionResult {
    Changed,
    Unchanged,
    MasterUnavailable,
}

async fn load_master_library_with_api(
    api: &crate::jellyfin::JellyfinApi,
) -> Result<MediaLibrary, ApplicationError> {
    let library_start = std::time::Instant::now();

    let mut library = api
        .load_library()
        .await
        .map_err(|source| ApplicationError::LibraryLoad { source })?;

    info!(
        "Jellyfin library API: {:?} ({} items)",
        library_start.elapsed(),
        library.items.len()
    );

    let next_up_start = std::time::Instant::now();

    library.next_up = api
        .load_next_up()
        .await
        .map_err(|source| ApplicationError::NextUpLoad { source })?;

    info!(
        "Jellyfin Next Up API: {:?} ({} items)",
        next_up_start.elapsed(),
        library.next_up.len()
    );

    let watching_start = std::time::Instant::now();
    library.currently_watching = api
        .load_currently_watching()
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Could not load currently-watching Jellyfin sessions; continuing without playback anchors.");
            Vec::new()
        });
    info!(
        "Jellyfin currently-watching API: {:?} ({} episodes)",
        watching_start.elapsed(),
        library.currently_watching.len()
    );

    Ok(library)
}

pub async fn load_master_library_with_retry(
    master: &MasterConfig,
    retry: &LibraryRetryConfig,
) -> Result<MediaLibrary, ApplicationError> {
    load_master_library_with_retry_and_source(master, retry, None)
        .await
        .map(|(library, _source)| library)
}

async fn load_master_library_with_retry_and_source(
    master: &MasterConfig,
    retry: &LibraryRetryConfig,
    snapshot_config: Option<&crate::config::LibrarySnapshotConfig>,
) -> Result<(MediaLibrary, LibrarySource), ApplicationError> {
    use std::time::{Duration, Instant};

    let initial_delay = retry
        .initial_delay_duration()
        .map_err(|reason| ApplicationError::RetryConfiguration { reason })?;
    let max_delay = retry
        .max_delay_duration()
        .map_err(|reason| ApplicationError::RetryConfiguration { reason })?;
    let timeout = retry
        .timeout_duration()
        .map_err(|reason| ApplicationError::RetryConfiguration { reason })?;

    let started = Instant::now();
    let mut attempts = 0usize;
    let mut delay = initial_delay;
    let mut last_error = "no library load attempt completed".to_string();

    // Reuse one HTTP client for all API calls and retries.
    // Keep initialization errors inside the retry loop so snapshot
    // fallback still gets its existing opportunity.
    let api_result =
        crate::jellyfin::JellyfinApi::new(&master.jellyfin).map_err(|error| error.to_string());

    loop {
        let elapsed = started.elapsed();

        if !timeout.is_zero() && elapsed >= timeout {
            return Err(ApplicationError::LibraryRetryExhausted {
                master_id: master.id.clone(),
                attempts,
                elapsed,
                last_error,
            });
        }

        attempts += 1;

        let attempt_result: Result<MediaLibrary, String> = match &api_result {
            Err(error) => Err(error.clone()),
            Ok(api) if timeout.is_zero() => load_master_library_with_api(api)
                .await
                .map_err(|error| error.to_string()),
            Ok(api) => {
                let remaining = timeout.saturating_sub(elapsed);

                match tokio::time::timeout(remaining, load_master_library_with_api(api)).await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Err(format!(
                        "overall library retry timeout of {:?} elapsed during load",
                        timeout
                    )),
                }
            }
        };

        match attempt_result {
            Ok(library) => {
                if attempts > 1 {
                    info!(
                        master = %master.id,
                        attempts,
                        elapsed = ?started.elapsed(),
                        "Jellyfin library load recovered successfully."
                    );
                }

                return Ok((library, LibrarySource::Live));
            }
            Err(error) => {
                let elapsed = started.elapsed();
                last_error = error;

                // Prefer a valid snapshot immediately after the first live
                // failure, before retry limits or backoff can delay startup.
                if attempts == 1
                    && let Some(snapshot_config) = snapshot_config.filter(|config| config.enabled)
                {
                    warn!(
                        master = %master.id,
                        error = %last_error,
                        "Initial Jellyfin library load failed; attempting library snapshot fallback."
                    );

                    let snapshot_path = std::path::PathBuf::from(&snapshot_config.path);
                    let snapshot_master_id = master.id.clone();
                    let snapshot_result = tokio::task::spawn_blocking(move || {
                        crate::library_snapshot::load_with_metadata(
                            &snapshot_path,
                            &snapshot_master_id,
                        )
                        .map_err(|error| error.to_string())
                    })
                    .await
                    .map_err(|source| ApplicationError::BlockingTask { source })?;

                    match snapshot_result {
                        Ok((mut library, metadata, master_files)) => {
                            if let Ok(api) = &api_result {
                                library.currently_watching = api
                                    .load_currently_watching()
                                    .await
                                    .unwrap_or_else(|error| {
                                        tracing::warn!(%error, "Could not load currently-watching sessions alongside library snapshot.");
                                        Vec::new()
                                    });
                            }
                            info!(
                                master = %master.id,
                                library_saved_at = %metadata.library_saved_at,
                                "Using library snapshot after initial Jellyfin load failure."
                            );

                            return Ok((
                                library,
                                LibrarySource::Snapshot {
                                    library_saved_at: metadata.library_saved_at,
                                    master_metadata_saved_at: metadata.master_metadata_saved_at,
                                    master_files,
                                },
                            ));
                        }
                        Err(snapshot_error) => {
                            warn!(
                                master = %master.id,
                                "Library snapshot unavailable or invalid; continuing Jellyfin retries: {snapshot_error}"
                            );
                        }
                    }
                }

                let attempts_exhausted = retry.max_attempts > 0 && attempts >= retry.max_attempts;
                let timeout_exhausted = !timeout.is_zero() && elapsed >= timeout;

                if attempts_exhausted || timeout_exhausted {
                    return Err(ApplicationError::LibraryRetryExhausted {
                        master_id: master.id.clone(),
                        attempts,
                        elapsed,
                        last_error,
                    });
                }

                warn!(
                    master = %master.id,
                    attempt = attempts,
                    elapsed = ?elapsed,
                    retry_in = ?delay,
                    error = %last_error,
                    "Jellyfin library load failed; retrying."
                );

                let sleep_for = if timeout.is_zero() {
                    delay
                } else {
                    delay.min(timeout.saturating_sub(elapsed))
                };

                tokio::time::sleep(sleep_for).await;

                let next_seconds =
                    (delay.as_secs_f64() * retry.multiplier).min(max_delay.as_secs_f64());

                delay = Duration::from_secs_f64(next_seconds);
            }
        }
    }
}

pub(crate) struct MediaInfoRepairContext<'a> {
    pub(crate) media_info_repair: &'a crate::config::MediaInfoRepairConfig,
    pub(crate) availability_manager:
        &'a std::sync::Arc<crate::master_availability::MasterAvailabilityManager>,
    pub(crate) task_lockout_manager: &'a std::sync::Arc<crate::task_lockout::TaskLockoutManager>,
    pub(crate) repair_started_at: &'a std::sync::Mutex<Option<std::time::Instant>>,
    pub(crate) status: &'a std::sync::Arc<tokio::sync::Mutex<crate::status::RuntimeStatus>>,
    pub(crate) availability_enabled: bool,
}

pub async fn record_media_info_repair_interrupted(
    master: &MasterConfig,
    status: &std::sync::Arc<tokio::sync::Mutex<crate::status::RuntimeStatus>>,
    started_at: std::time::Instant,
) {
    let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let reason = "Shutdown requested during media-info repair.".to_string();

    {
        let mut guard = status.lock().await;
        if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id) {
            master_status
                .media_info_repair
                .record_interrupted(duration_ms, reason);
        }
    }

    warn!(
        master = %master.id,
        duration_ms,
        "Media-info repair interrupted by shutdown."
    );
}

pub async fn repair_master_media_info<F>(
    master: &MasterConfig,
    library: &mut MediaLibrary,
    retry: &LibraryRetryConfig,
    repair_context: MediaInfoRepairContext<'_>,
    shutdown: F,
) where
    F: std::future::Future<Output = ()>,
{
    let MediaInfoRepairContext {
        media_info_repair,
        availability_manager,
        task_lockout_manager,
        repair_started_at,
        status,
        availability_enabled,
    } = repair_context;

    if !media_info_repair.enabled {
        return;
    }

    let unprobed = crate::media_info_repair::unprobed_items(master, library).len();
    if unprobed == 0 {
        let report = crate::media_info_repair::RepairReport::default();
        let mut guard = status.lock().await;
        if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id) {
            master_status.media_info_repair.record(&report);
        }
        return;
    }

    let lockout = media_info_repair
        .min_interval_duration()
        .unwrap_or_default();

    let mut claim = match task_lockout_manager.try_claim(&master.id, "media-info repair", lockout) {
        Ok(claim) => claim,
        Err(block) => {
            let reason = match block {
                crate::task_lockout::TaskLockoutBlock::AlreadyRunning => {
                    "Media-info repair is already running.".to_string()
                }
                crate::task_lockout::TaskLockoutBlock::LockedOut(remaining) => format!(
                    "Media-info repair minimum interval active for another {}.",
                    crate::format_duration(remaining)
                ),
            };

            debug!(
                master = %master.id,
                reason = %reason,
                "Skipping media-info repair because its claim was refused."
            );

            let report = crate::media_info_repair::RepairReport::skipped(unprobed, reason);
            let mut guard = status.lock().await;
            if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id)
            {
                master_status.media_info_repair.record(&report);
            }
            return;
        }
    };

    let requirement = crate::master_gate::MasterRequirement {
        require_master: media_info_repair.require_master,
        wake_master: media_info_repair.wake_master,
    };

    match crate::master_gate::acquire_master_for_operation(
        availability_manager,
        availability_enabled,
        master,
        "media-info repair",
        requirement,
    )
    .await
    {
        Ok(_lease) => {
            claim.mark_attempted();

            let repair_started = std::time::Instant::now();
            *repair_started_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(repair_started);
            crate::history::step_started("media-info repair");

            let repair_result = tokio::select! {
                report = crate::media_info_repair::repair_unprobed(
                    master,
                    media_info_repair,
                    library,
                ) => Some(report),
                _ = shutdown => None,
            };

            *repair_started_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

            let Some(report) = repair_result else {
                record_media_info_repair_interrupted(master, status, repair_started).await;
                return;
            };

            info!(
                master = %master.id,
                status = report.outcome(),
                timed_out = report.timed_out,
                duration_ms = report.duration_ms.unwrap_or_else(|| {
                    u64::try_from(repair_started.elapsed().as_millis())
                        .unwrap_or(u64::MAX)
                }),
                "Media-info repair completed."
            );

            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    master_status.media_info_repair.record(&report);
                }
            }

            if report.repaired > 0 {
                match load_master_library_with_retry(master, retry).await {
                    Ok(reloaded) => *library = reloaded,
                    Err(error) => warn!(
                        master = %master.id,
                        %error,
                        "Could not reload the library after media-info repair; using the pre-repair library."
                    ),
                }
            }
        }
        Err(reason) => {
            debug!(
                master = %master.id,
                %reason,
                "Skipping media-info repair because the master gate refused the operation."
            );

            let report = crate::media_info_repair::RepairReport::skipped(unprobed, reason);
            let mut guard = status.lock().await;
            if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id)
            {
                master_status.media_info_repair.record(&report);
            }
        }
    }
}

pub async fn refresh_master_library_snapshot(
    master: &MasterConfig,
    snapshot_config: &crate::config::LibrarySnapshotConfig,
    retry: &LibraryRetryConfig,
    scan_master_inventory: bool,
    master_lease: Option<crate::staging::MasterLeaseGuard>,
    repair_context: MediaInfoRepairContext<'_>,
) -> Result<LibrarySnapshotRefreshResult, ApplicationError> {
    let mut library = load_master_library_with_retry(master, retry).await?;

    repair_master_media_info(
        master,
        &mut library,
        retry,
        repair_context,
        std::future::pending::<()>(),
    )
    .await;

    if !snapshot_config.enabled {
        return Ok(LibrarySnapshotRefreshResult {
            library,
            library_snapshot_saved: false,
            library_snapshot_error: Some("Snapshot saving is disabled.".to_string()),
            master_metadata_saved: false,
            master_metadata_skipped: false,
            master_metadata_error: Some("Snapshot saving is disabled.".to_string()),
        });
    }

    let master_for_snapshot = master.clone();
    let library_for_snapshot = library.clone();
    let snapshot_path = snapshot_config.path.clone();

    let (
        library_snapshot_saved,
        library_snapshot_error,
        master_metadata_skipped,
        master_metadata_error,
    ) = tokio::task::spawn_blocking(move || {
        // Keep the master online for the entire blocking inventory scan.
        // The guard belongs in this closure so caller cancellation cannot
        // release the lease while the blocking scan is still running.
        let _master_lease = master_lease;
        let base_dir = std::path::Path::new(&snapshot_path);

        // Persist the fresh Jellyfin library first, retaining the previous
        // master-file metadata and its timestamp.
        let library_snapshot_error =
            match crate::library_snapshot::save_library_preserving_master_files(
                base_dir,
                &master_for_snapshot.id,
                &library_for_snapshot,
            ) {
                Ok(()) => None,
                Err(error) => Some(error.to_string()),
            };

        let mut library_snapshot_saved = library_snapshot_error.is_none();
        let mut master_metadata_skipped = false;

        let master_metadata_error = if !scan_master_inventory {
            master_metadata_skipped = true;
            None
        } else {
            // A failed filesystem scan must not discard the fresh API result.
            let inventory_start = std::time::Instant::now();

            let master_files = crate::library_snapshot::build_master_file_inventory_complete(
                &master_for_snapshot,
                &library_for_snapshot,
            );

            match master_files {
                Ok(master_files) => {
                    info!(
                        master = %master_for_snapshot.id,
                        "Master file inventory built in {:?} ({} files).",
                        inventory_start.elapsed(),
                        master_files.len()
                    );

                    match crate::library_snapshot::save(
                        base_dir,
                        &master_for_snapshot.id,
                        &library_for_snapshot,
                        &master_files,
                    ) {
                        Ok(()) => {
                            library_snapshot_saved = true;
                            info!(
                                master = %master_for_snapshot.id,
                                "Library and master metadata snapshots saved."
                            );
                            None
                        }
                        Err(error) => Some(error.to_string()),
                    }
                }
                Err(error) => Some(error.to_string()),
            }
        };

        (
            library_snapshot_saved,
            library_snapshot_error,
            master_metadata_skipped,
            master_metadata_error,
        )
    })
    .await
    .map_err(|source| ApplicationError::BlockingTask { source })?;

    Ok(LibrarySnapshotRefreshResult {
        library,
        library_snapshot_saved,
        library_snapshot_error,
        master_metadata_saved: master_metadata_error.is_none() && !master_metadata_skipped,
        master_metadata_skipped,
        master_metadata_error,
    })
}

pub async fn load_master_library_with_source(
    master: &MasterConfig,
    snapshot_config: &crate::config::LibrarySnapshotConfig,
    retry: &LibraryRetryConfig,
) -> Result<(MediaLibrary, LibrarySource), ApplicationError> {
    load_master_library_with_retry_and_source(master, retry, Some(snapshot_config)).await
}

#[derive(Debug, Error)]
#[error("{message}")]
pub(crate) struct ReconciliationDeletionLimitExceeded {
    message: String,
}
pub(crate) fn is_reconciliation_deletion_limit_error(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<ReconciliationDeletionLimitExceeded>())
}

pub(crate) fn reconciliation_deletion_limit_exceeded(
    limit: crate::config::ReconciliationDeletionLimit,
    initial_count: usize,
    candidate_count: usize,
    force: bool,
) -> Option<usize> {
    if force {
        return None;
    }

    let allowed = match limit {
        crate::config::ReconciliationDeletionLimit::Disabled => usize::MAX,
        crate::config::ReconciliationDeletionLimit::Percentage(pct) => {
            ((initial_count as u128 * pct as u128) / 100) as usize
        }
    };

    (candidate_count > allowed).then_some(allowed)
}

type CacheRank = (i32, std::cmp::Reverse<usize>, std::cmp::Reverse<usize>);
type CacheRankKey = (String, std::path::PathBuf);
type CacheRankMap = HashMap<CacheRankKey, CacheRank>;

pub(crate) struct CacheOperations<'a> {
    pub(crate) masters: &'a HashMap<String, MasterConfig>,
    pub(crate) cache_tiers: &'a [CacheTier],
}

struct EvictionPlan<'a> {
    tier: &'a CacheTier,
    master_id: &'a str,
    relative: &'a std::path::Path,
    item_path: &'a str,
    incoming_rank: CacheRank,
    cache_ranks: &'a CacheRankMap,
    candidates: &'a [crate::cache::CachedFile],
    candidate_cursor: &'a mut usize,
    planned: &'a mut Vec<(usize, crate::cache::CachedFile)>,
    projected_size: &'a mut u64,
    projected_files: &'a mut usize,
    planned_bytes: &'a mut u64,
    required_for: &'a str,
}

struct CacheItemContext<'a> {
    tier: &'a CacheTier,
    master: &'a MasterConfig,
    item: &'a SelectedMedia,
    cache_ranks: &'a CacheRankMap,
    eviction_candidates: &'a [crate::cache::CachedFile],
    eviction_cursor: &'a mut usize,
    current_cache_size: &'a mut u64,
    current_cache_files: &'a mut usize,
    io_stats: &'a crate::io_stats::SharedIoStats,
    shutdown_requested: Option<&'a std::sync::atomic::AtomicBool>,
}

impl CacheOperations<'_> {
    fn build_eviction_candidates(
        &self,
        tier: &CacheTier,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        cache_ranks: &CacheRankMap,
    ) -> Result<Vec<crate::cache::CachedFile>, std::io::Error> {
        let mut candidates = tier.store.cached_files()?;

        // Protect media selected by any active view. The shared inventory
        // is immutable during this population pass.
        candidates.retain(|file| {
            let Some(inventory) = shared_inventory else {
                return true;
            };

            let media = crate::cache_shared::MediaKey::new(
                file.master_id.clone(),
                file.relative_path.clone(),
            );

            !inventory.needed_by_view_using_cache(&media, &tier.config.id)
        });

        // Stable sorting preserves inventory order for equal-ranked files.
        candidates.sort_by_cached_key(|file| {
            cache_ranks
                .get(&(file.master_id.clone(), file.relative_path.clone()))
                .copied()
                .unwrap_or((
                    i32::MIN,
                    std::cmp::Reverse(usize::MAX),
                    std::cmp::Reverse(usize::MAX),
                ))
        });

        Ok(candidates)
    }

    fn plan_cache_eviction(&self, plan: EvictionPlan<'_>) -> Result<(), TierPlacementError> {
        let EvictionPlan {
            tier,
            master_id,
            relative,
            item_path,
            incoming_rank,
            cache_ranks,
            candidates,
            candidate_cursor,
            planned,
            projected_size,
            projected_files,
            planned_bytes,
            required_for,
        } = plan;

        let mut index = *candidate_cursor;

        // Candidates are already sorted lowest-rank first. Advance past
        // the incoming destination, which must never evict itself.
        let (candidate_index, file) = loop {
            let Some(file) = candidates.get(index) else {
                return Err(TierPlacementError::Rejected(format!(
                    "file '{}' does not fit within cache '{}' limits ({})",
                    item_path, tier.config.id, required_for
                )));
            };

            let current_index = index;
            index += 1;

            if file.master_id == master_id && file.relative_path == relative {
                continue;
            }

            break (current_index, file.clone());
        };

        self.masters.get(&file.master_id).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("unknown master {}", file.master_id),
            )
        })?;

        let eviction_rank = cache_ranks
            .get(&(file.master_id.clone(), file.relative_path.clone()))
            .copied()
            .unwrap_or((
                i32::MIN,
                std::cmp::Reverse(usize::MAX),
                std::cmp::Reverse(usize::MAX),
            ));

        if eviction_rank >= incoming_rank {
            return Err(TierPlacementError::Rejected(format!(
                "file '{}' cannot fit without evicting equal- or higher-ranked cached content",
                item_path
            )));
        }

        *planned_bytes = planned_bytes.saturating_add(file.size);
        *projected_size = projected_size.saturating_sub(file.size);
        *projected_files = projected_files.saturating_sub(1);

        *candidate_cursor = index;
        planned.push((candidate_index, file));

        Ok(())
    }

    fn build_cache_rank_map(&self, selections: &[EffectiveCacheSelection]) -> CacheRankMap {
        let mut ranks = HashMap::new();

        for selection in selections {
            let Some(master) = self.masters.get(&selection.master_id) else {
                continue;
            };

            let jellyfin_path = std::path::Path::new(&selection.selected.path);

            let Some(relative_path) = master.cache_relative_path(jellyfin_path) else {
                continue;
            };

            let rank = (
                selection.selected.priority,
                std::cmp::Reverse(selection.selected.rule_order),
                std::cmp::Reverse(selection.selected.item_order),
            );

            let key = (selection.master_id.clone(), relative_path);

            ranks
                .entry(key)
                .and_modify(|existing| {
                    if rank > *existing {
                        *existing = rank;
                    }
                })
                .or_insert(rank);
        }

        ranks
    }

    fn cache_files_to_remove_from(
        &self,
        store: &crate::cache::CacheStore,
        selections: &[EffectiveCacheSelection],
    ) -> Result<(usize, Vec<crate::cache::CachedFile>), std::io::Error> {
        let start = std::time::Instant::now();
        let mut selected_paths = std::collections::HashSet::new();

        // Fail closed: unresolved selections must never make cached files stale.
        for selection in selections {
            let master = self.masters.get(&selection.master_id).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Unknown master '{}'", selection.master_id),
                )
            })?;
            let jellyfin_path = std::path::Path::new(&selection.selected.path);
            let relative_path = master.cache_relative_path(jellyfin_path).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Cannot map selected path '{}' for master '{}'",
                        selection.selected.path, selection.master_id
                    ),
                )
            })?;
            selected_paths.insert((selection.master_id.clone(), relative_path));
        }

        let cached_files = store.cached_files()?;
        let cached_count = cached_files.len();
        let stale = cached_files
            .into_iter()
            .filter(|file| {
                !selected_paths.contains(&(file.master_id.clone(), file.relative_path.clone()))
            })
            .collect::<Vec<_>>();

        info!(
            "Cache reconciliation: cache='{}', {} cached files, {} selected paths, {} no longer selected, elapsed={:?}",
            store.path.display(),
            cached_count,
            selected_paths.len(),
            stale.len(),
            start.elapsed()
        );
        Ok((cached_count, stale))
    }

    pub(crate) fn remove_stale_cache_files_from_store_with_inventory(
        &self,
        store: &crate::cache::CacheStore,
        selections: &[EffectiveCacheSelection],
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
    ) -> Result<usize, std::io::Error> {
        let tier = self
            .cache_tiers
            .iter()
            .find(|tier| tier.store.path == store.path)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "No cache tier configuration found for '{}'",
                        store.path.display()
                    ),
                )
            })?;

        self.remove_stale_cache_files_from_store_with_inventory_and_force(
            &tier.config,
            store,
            selections,
            shared_inventory,
            false,
        )
    }

    pub(crate) fn prepare_stale_cache_reconciliation(
        &self,
        tier_config: &crate::config::CacheConfig,
        store: &crate::cache::CacheStore,
        selections: &[EffectiveCacheSelection],
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        force: bool,
    ) -> Result<Vec<crate::cache::CachedFile>, std::io::Error> {
        let (initial_count, stale) = self.cache_files_to_remove_from(store, selections)?;

        // Exclude files still needed by another active view before applying
        // the percentage limit. This method must never modify the cache.
        let candidates = stale
            .into_iter()
            .filter(|file| {
                let media = crate::cache_shared::MediaKey::new(
                    file.master_id.clone(),
                    file.relative_path.clone(),
                );
                !shared_inventory.is_some_and(|inventory| {
                    inventory.needed_by_view_using_cache(&media, &tier_config.id)
                })
            })
            .collect::<Vec<_>>();

        if let Some(allowed) = reconciliation_deletion_limit_exceeded(
            tier_config.max_reconciliation_deletion_percentage,
            initial_count,
            candidates.len(),
            force,
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                ReconciliationDeletionLimitExceeded {
                    message: format!(
                        "Reconciliation refused for '{}': {} of {} cached files would be deleted; configured limit is {}",
                        store.path.display(),
                        candidates.len(),
                        initial_count,
                        allowed
                    ),
                },
            ));
        }

        Ok(candidates)
    }

    pub(crate) fn execute_stale_cache_reconciliation(
        store: &crate::cache::CacheStore,
        candidates: Vec<crate::cache::CachedFile>,
    ) -> (usize, Vec<String>) {
        let mut removed = 0;
        let mut errors = Vec::new();

        for file in candidates {
            info!(
                "Removing stale cache file: {} (master={}, cache='{}')",
                file.relative_path.display(),
                file.master_id,
                store.path.display()
            );

            match store.evict(&file.master_id, &file.relative_path) {
                Ok(()) => removed += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    debug!(
                        "Stale cache file was already absent: {} (master={})",
                        file.relative_path.display(),
                        file.master_id
                    );
                    removed += 1;
                }
                Err(error) => {
                    let message = format!(
                        "Unable to remove stale cache file {} (master={}, cache='{}'): {}",
                        file.relative_path.display(),
                        file.master_id,
                        store.path.display(),
                        error
                    );
                    tracing::warn!("{message}");
                    errors.push(message);
                }
            }
        }

        info!(
            "Cache reconciliation removed {} stale files from '{}'.",
            removed,
            store.path.display()
        );

        (removed, errors)
    }

    pub(crate) fn remove_stale_cache_files_from_store_with_inventory_and_force(
        &self,
        tier_config: &crate::config::CacheConfig,
        store: &crate::cache::CacheStore,
        selections: &[EffectiveCacheSelection],
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        force: bool,
    ) -> Result<usize, std::io::Error> {
        let candidates = self.prepare_stale_cache_reconciliation(
            tier_config,
            store,
            selections,
            shared_inventory,
            force,
        )?;

        // Preserve the existing best-effort behavior for background callers.
        let (removed, _errors) = Self::execute_stale_cache_reconciliation(store, candidates);

        Ok(removed)
    }

    pub(crate) fn populate_cache_tier_with_inventory_cancellable(
        &self,
        cache_id: &str,
        selections: &[EffectiveCacheSelection],
        io_stats: &crate::io_stats::SharedIoStats,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        shutdown_requested: Option<&AtomicBool>,
    ) -> Result<(), std::io::Error> {
        self.populate_cache_tier_with_inventory_cancellable_with_placement(
            cache_id,
            selections,
            io_stats,
            shared_inventory,
            shutdown_requested,
            true,
        )
    }

    pub(crate) fn populate_cache_tier_with_inventory_cancellable_with_placement(
        &self,
        cache_id: &str,
        selections: &[EffectiveCacheSelection],
        io_stats: &crate::io_stats::SharedIoStats,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        shutdown_requested: Option<&AtomicBool>,
        check_earlier_tiers: bool,
    ) -> Result<(), std::io::Error> {
        let Some(tier_index) = self
            .cache_tiers
            .iter()
            .position(|tier| tier.config.id == cache_id)
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Cache tier '{cache_id}' is not configured for this application"),
            ));
        };

        let tier = &self.cache_tiers[tier_index];

        let mut selections = selections.to_vec();
        selections.sort_by(|a, b| {
            b.selected
                .priority
                .cmp(&a.selected.priority)
                .then_with(|| a.selected.rule_order.cmp(&b.selected.rule_order))
                .then_with(|| a.selected.item_order.cmp(&b.selected.item_order))
        });

        info!(
            "Cache population candidates: cache='{}', {}",
            cache_id,
            selections.len()
        );

        let cache_ranks = self.build_cache_rank_map(&selections);
        let population_start = std::time::Instant::now();
        crate::history::add_copies(0, 0);
        let mut pre_existing_files = 0usize;
        let mut failed_files = 0usize;
        let mut copied_files = 0usize;
        let mut copied_bytes = 0u64;
        let mut copied_time = std::time::Duration::ZERO;
        let mut tier_usage = (tier.store.total_size()?, tier.store.file_count()?);

        let eviction_candidates =
            self.build_eviction_candidates(tier, shared_inventory, &cache_ranks)?;
        let mut eviction_cursor = 0usize;

        // Earlier tiers still determine whether this tier should receive a copy.
        for selection in &selections {
            if shutdown_requested.is_some_and(|requested| requested.load(Ordering::Relaxed)) {
                info!(
                    "Cache population interrupted by shutdown: cache='{}'",
                    cache_id
                );
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cache population cancelled by shutdown",
                ));
            }

            let item = &selection.selected;

            let Some(master) = self.masters.get(&selection.master_id) else {
                failed_files += 1;
                crate::history::add_copies(0, 1);
                warn!(
                    "Skipped: {} (unknown master {})",
                    item.path, selection.master_id
                );
                continue;
            };

            let Some(relative) = master.cache_relative_path(std::path::Path::new(&item.path))
            else {
                failed_files += 1;
                crate::history::add_copies(0, 1);
                warn!("Skipped: {} (no relative cache path)", item.path);
                continue;
            };

            let already_in_earlier_tier = check_earlier_tiers
                && self.cache_tiers[..tier_index]
                    .iter()
                    .any(|earlier| earlier.store.contains(&selection.master_id, &relative));

            if should_skip_cache_tier(
                tier.config.placement,
                tier.config.allow_duplicates,
                already_in_earlier_tier,
            ) {
                continue;
            }

            // When duplicate physical copies are disabled, a verified copy
            // anywhere else is sufficient; don't create another copy here.
            if !tier.config.allow_duplicates
                && let Some(inventory) = shared_inventory
            {
                let media = crate::cache_shared::MediaKey::new(
                    selection.master_id.clone(),
                    relative.to_path_buf(),
                );

                let master_path = master.resolve_local_path(std::path::Path::new(&item.path));

                if let Some(master_path) = master_path
                    && inventory.has_verified_alternative_for_cache_membership(
                        &media,
                        &tier.config.id,
                        &crate::cache_shared::PhysicalCacheRoot::resolve(&tier.store.path)?,
                        &master_path,
                    )
                {
                    debug!(
                        "Skipping duplicate cache placement: {} \
                                 (verified copy exists in another physical cache)",
                        item.path
                    );
                    continue;
                }
            }

            debug!(
                "Processing: {} (master={}, view={}, cache={})",
                item.path, selection.master_id, selection.view_id, tier.config.id
            );

            let Some(master) = self.masters.get(&selection.master_id) else {
                failed_files += 1;
                crate::history::add_copies(0, 1);
                warn!(
                    "Skipped: {} (unknown master {})",
                    item.path, selection.master_id
                );
                continue;
            };

            let Some(source) = master.resolve_local_path(std::path::Path::new(&item.path)) else {
                failed_files += 1;
                crate::history::add_copies(0, 1);
                warn!(
                    "Skipped: {} (no path mapping; master={})",
                    item.path, selection.master_id
                );
                continue;
            };

            let metadata = match std::fs::metadata(&source) {
                Ok(metadata) => metadata,
                Err(error) => {
                    failed_files += 1;
                    crate::history::add_copies(0, 1);
                    warn!(
                        "Skipped: {} (resolved path: {}; metadata error: {})",
                        item.path,
                        source.display(),
                        error
                    );
                    continue;
                }
            };

            if !metadata.is_file() {
                failed_files += 1;
                crate::history::add_copies(0, 1);
                warn!(
                    "Skipped: {} (resolved path: {}; not a regular file)",
                    item.path,
                    source.display()
                );
                continue;
            }

            let result = self.cache_item_with_count(CacheItemContext {
                tier,
                master,
                item,
                cache_ranks: &cache_ranks,
                eviction_candidates: &eviction_candidates,
                eviction_cursor: &mut eviction_cursor,
                current_cache_size: &mut tier_usage.0,
                current_cache_files: &mut tier_usage.1,
                io_stats,
                shutdown_requested,
            });

            match result {
                Ok(CacheItemOutcome::PreExisting { size }) => {
                    pre_existing_files += 1;
                    debug!(
                        "Already cached: {} ({} bytes, cache={})",
                        item.path, size, tier.config.id
                    );
                }
                Ok(CacheItemOutcome::Copied { size, elapsed }) => {
                    copied_files += 1;
                    crate::history::add_copies(1, 0);
                    copied_bytes += size;
                    copied_time += elapsed;

                    debug!(
                        "Added to cache: {} ({} bytes, cache={})",
                        item.path, size, tier.config.id
                    );
                }
                Err(TierPlacementError::Rejected(error)) => {
                    failed_files += 1;
                    debug!(
                        "Cache '{}' rejected '{}': {}",
                        tier.config.id, item.path, error
                    );
                }
                Err(TierPlacementError::Io(error)) => {
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                    failed_files += 1;
                    crate::history::add_copies(0, 1);
                    warn!(
                        "Cache '{}' failed for '{}': {}",
                        tier.config.id, item.path, error
                    );
                }
            }
        }

        if shutdown_requested.is_some_and(|requested| requested.load(Ordering::Relaxed)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cache population cancelled by shutdown",
            ));
        }

        info!(
            "Cache population summary: cache='{}', pre_existing={}, failed={}, copied={} files ({} bytes in {:?}, {:.2} MiB/s); total population time: {:?}",
            tier.config.id,
            pre_existing_files,
            failed_files,
            copied_files,
            copied_bytes,
            copied_time,
            if copied_time.is_zero() {
                0.0
            } else {
                copied_bytes as f64 / copied_time.as_secs_f64() / (1024.0 * 1024.0)
            },
            population_start.elapsed()
        );

        Ok(())
    }

    fn cache_item_with_count(
        &self,
        context: CacheItemContext<'_>,
    ) -> Result<CacheItemOutcome, TierPlacementError> {
        let CacheItemContext {
            tier,
            master,
            item,
            cache_ranks,
            eviction_candidates,
            eviction_cursor,
            current_cache_size,
            current_cache_files,
            io_stats,
            shutdown_requested,
        } = context;

        let jellyfin_path = std::path::Path::new(&item.path);

        let source = master.resolve_local_path(jellyfin_path).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no path mapping for {}", item.path),
            )
        })?;

        let source_metadata = std::fs::metadata(&source)?;
        let size = source_metadata.len();
        let source_modified = source_metadata.modified()?;

        if let Some(maximum) = tier.parsed_limits.maximum_file_size
            && size > maximum
        {
            return Err(TierPlacementError::Rejected(format!(
                "file '{}' is {} bytes, maximum is {} bytes",
                item.path, size, maximum
            )));
        }

        let incoming_rank = (
            item.priority,
            std::cmp::Reverse(item.rule_order),
            std::cmp::Reverse(item.item_order),
        );

        let relative = master.cache_relative_path(jellyfin_path).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no relative path for {}", item.path),
            )
        })?;

        // An existing cached file is either reusable or reclaimable space.
        let existing_cache_size = if tier.store.contains(&master.id, &relative) {
            let cached_path = tier.store.path_for(&master.id, &relative);
            let cached_metadata = std::fs::metadata(&cached_path)?;
            let cached_size = cached_metadata.len();
            let cached_modified = cached_metadata.modified()?;

            if cached_size == size
                && crate::cache::modified_times_match(cached_modified, source_modified)
            {
                return Ok(CacheItemOutcome::PreExisting { size: cached_size });
            }

            debug!("Cached file is stale: {}; planning replacement", item.path);

            Some(cached_size)
        } else {
            None
        };

        let reclaimable_size = existing_cache_size.unwrap_or(0);
        let is_replacement = existing_cache_size.is_some();

        let maximum_files = tier.parsed_limits.limit;

        if maximum_files == Some(0) && !is_replacement {
            return Err(TierPlacementError::Rejected(format!(
                "cache '{}' has a file-count limit of zero; cannot cache '{}'",
                tier.config.id, item.path
            )));
        }

        let maximum_size = tier.parsed_limits.maximum_size;

        if let Some(maximum) = maximum_size
            && size > maximum
        {
            return Err(TierPlacementError::Rejected(format!(
                "file '{}' is {} bytes, maximum cache size is {} bytes",
                item.path, size, maximum
            )));
        }

        let minimum_free = tier.parsed_limits.minimum_free_space;

        // Plan evictions without deleting anything. Projected counters include
        // the planned evictions and exclude the stale destination if replacing.
        let mut planned = Vec::<(usize, crate::cache::CachedFile)>::new();
        let mut planning_cursor = *eviction_cursor;
        let mut planned_bytes = 0u64;
        let mut projected_size = current_cache_size.saturating_sub(reclaimable_size);
        let mut projected_files = *current_cache_files;

        if is_replacement {
            projected_files = projected_files.saturating_sub(1);
        }

        // Satisfy the file-count limit first.
        if let Some(limit) = maximum_files {
            while projected_files >= limit {
                self.plan_cache_eviction(EvictionPlan {
                    tier,
                    master_id: &master.id,
                    relative: &relative,
                    item_path: &item.path,
                    incoming_rank,
                    cache_ranks,
                    candidates: eviction_candidates,
                    candidate_cursor: &mut planning_cursor,
                    planned: &mut planned,
                    projected_size: &mut projected_size,
                    projected_files: &mut projected_files,
                    planned_bytes: &mut planned_bytes,
                    required_for: "file-count limit",
                })?;
            }
        }

        // Then satisfy the size limit.
        if let Some(maximum) = maximum_size {
            while projected_size.saturating_add(size) > maximum {
                self.plan_cache_eviction(EvictionPlan {
                    tier,
                    master_id: &master.id,
                    relative: &relative,
                    item_path: &item.path,
                    incoming_rank,
                    cache_ranks,
                    candidates: eviction_candidates,
                    candidate_cursor: &mut planning_cursor,
                    planned: &mut planned,
                    projected_size: &mut projected_size,
                    projected_files: &mut projected_files,
                    planned_bytes: &mut planned_bytes,
                    required_for: "maximum cache size",
                })?;
            }
        }

        // Check free space before committing any eviction. Planned evictions
        // and a stale destination are included as space that will be reclaimed.
        if let Some(minimum_free) = minimum_free {
            let free_space = tier.store.filesystem_free_space()?;
            let available_after_evictions = free_space
                .saturating_add(planned_bytes)
                .saturating_add(reclaimable_size);
            let required_free = minimum_free.saturating_add(size);

            if available_after_evictions < required_free {
                return Err(TierPlacementError::Rejected(format!(
                    "caching '{}' would violate minimum free space",
                    item.path
                )));
            }
        }

        // All capacity checks passed. Check shutdown again before
        // committing destructive evictions.
        if shutdown_requested.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cache operation cancelled by shutdown",
            )
            .into());
        }

        for (candidate_index, file) in &planned {
            if shutdown_requested
                .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cache operation cancelled during eviction",
                )
                .into());
            }

            info!(
                "Evicting for cache limits: {} (master={}, cache={})",
                file.relative_path.display(),
                file.master_id,
                tier.config.id
            );

            tier.store.evict(&file.master_id, &file.relative_path)?;
            *eviction_cursor = candidate_index + 1;

            *current_cache_size = current_cache_size.saturating_sub(file.size);
            *current_cache_files = current_cache_files.saturating_sub(1);
        }

        // copy_in writes to a sibling temporary file and renames it over the
        // destination only after the new copy succeeds. Keep the old cached file
        // intact if copying fails.
        //
        // A file that was staged on demand while the master was being read is
        // promoted from the staging cache (moved when it is on the same
        // filesystem, otherwise copied and removed) instead of being copied
        // from the master again.
        let promoted = promote_from_staging(
            tier,
            &master.id,
            &relative,
            size,
            source_modified,
            io_stats,
            shutdown_requested,
        )?;

        let (copied_size, elapsed) = match promoted {
            Some(result) => result,
            None => tier.store.copy_in_cancellable(
                &master.id,
                &source,
                &relative,
                io_stats,
                shutdown_requested,
            )?,
        };

        if is_replacement {
            *current_cache_size = current_cache_size.saturating_sub(reclaimable_size);
        } else {
            *current_cache_files += 1;
        }

        *current_cache_size += copied_size;

        Ok(CacheItemOutcome::Copied {
            size: copied_size,
            elapsed,
        })
    }
}

/// Promote a valid staged copy of `relative` into `tier`, if any staging cache
/// used by the tier's views holds one. Returns the size and elapsed time.
fn promote_from_staging(
    tier: &CacheTier,
    master_id: &str,
    relative: &std::path::Path,
    size: u64,
    modified: std::time::SystemTime,
    io_stats: &crate::io_stats::SharedIoStats,
    shutdown_requested: Option<&AtomicBool>,
) -> std::io::Result<Option<(u64, std::time::Duration)>> {
    for staging in crate::staging::registry().staging_for_policy_cache(&tier.config.id) {
        let started = std::time::Instant::now();

        match staging.try_promote(
            &tier.store,
            master_id,
            relative,
            size,
            modified,
            io_stats,
            shutdown_requested,
        )? {
            crate::staging::PromoteOutcome::Moved | crate::staging::PromoteOutcome::Copied => {
                return Ok(Some((size, started.elapsed())));
            }
            crate::staging::PromoteOutcome::NotStaged => {}
        }
    }

    Ok(None)
}

pub(crate) struct CacheRankSource {
    pub(crate) masters: HashMap<String, MasterConfig>,
    pub(crate) selections: Vec<EffectiveCacheSelection>,
}

pub(crate) fn maintain_cache_for_rank_sources(
    tier: &CacheTier,
    rank_sources: &[CacheRankSource],
    shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
) -> std::io::Result<(usize, u64)> {
    let mut cache_ranks = HashMap::new();
    let mut masters = HashMap::new();

    for source in rank_sources {
        let operations = CacheOperations {
            masters: &source.masters,
            cache_tiers: &[],
        };

        for (key, rank) in operations.build_cache_rank_map(&source.selections) {
            cache_ranks
                .entry(key)
                .and_modify(|existing| {
                    if rank > *existing {
                        *existing = rank;
                    }
                })
                .or_insert(rank);
        }

        for (master_id, master) in &source.masters {
            masters
                .entry(master_id.clone())
                .or_insert_with(|| master.clone());
        }
    }

    Application::maintain_cache_with_inventory(tier, cache_ranks, shared_inventory, &masters)
}
fn selected_media_file_sizes(
    item: &SelectedMedia,
    library_sizes: &HashMap<&str, Option<u64>>,
    master: &MasterConfig,
    master_files: &HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    inventory_index: &InventoryPathIndex,
) -> Option<Vec<(String, u64)>> {
    let inventory_files =
        inventory_index.file_sizes_for_item(&item.item_type, &item.path, master_files);
    if !inventory_files.is_empty() {
        return Some(inventory_files);
    }

    // A Series is a directory. Its size must come from descendant inventory
    // entries; never use the directory's own filesystem metadata length.
    if matches!(&item.item_type, crate::jellyfin::MediaType::Series) {
        return None;
    }

    if let Some(Some(size)) = library_sizes.get(item.path.as_str()) {
        return Some(vec![(item.path.clone(), *size)]);
    }

    debug!(
        "File size metadata unavailable from inventory and Jellyfin for '{}'; attempting filesystem metadata fallback",
        item.path
    );

    let jellyfin_path = std::path::Path::new(&item.path);

    match master.resolve_local_path(jellyfin_path) {
        Some(source_path) => match std::fs::metadata(&source_path) {
            Ok(metadata) if metadata.is_file() => {
                let size = metadata.len();
                debug!(
                    "Recovered file size for '{}' from filesystem metadata: {} bytes",
                    item.path, size
                );
                Some(vec![(item.path.clone(), size)])
            }
            Ok(_) => {
                warn!(
                    "Cannot determine file size for '{}': mapped master path '{}' is not a regular file; excluding it from the view",
                    item.path,
                    source_path.display()
                );
                None
            }
            Err(error) => {
                warn!(
                    "Cannot determine file size for '{}': filesystem metadata lookup failed for '{}': {}; excluding it from the view",
                    item.path,
                    source_path.display(),
                    error
                );
                None
            }
        },
        None => {
            warn!(
                "Cannot determine file size for '{}': no master path mapping exists; excluding it from the view",
                item.path
            );
            None
        }
    }
}

fn apply_selection_limits(
    selected: &mut Vec<SelectedMedia>,
    limits: Option<&crate::config::ParsedViewLimits>,
    library: &MediaLibrary,
    master: &MasterConfig,
    master_files: &HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    inventory_index: &InventoryPathIndex,
    log_prefix: &str,
) {
    let needs_size = limits
        .is_some_and(|limits| limits.maximum_file_size.is_some() || limits.maximum_size.is_some());

    let mut sizes = HashMap::new();

    if needs_size {
        // Preserve the first matching library item for duplicate paths,
        // including when that item's size is None.
        let mut library_sizes = HashMap::with_capacity(library.items.len());

        for media in &library.items {
            library_sizes
                .entry(media.path.as_str())
                .or_insert(media.size);
        }

        for item in selected.iter() {
            sizes.insert(
                item.item_id.clone(),
                selected_media_file_sizes(
                    item,
                    &library_sizes,
                    master,
                    master_files,
                    inventory_index,
                ),
            );
        }
    }

    if let Some(limits) = limits
        && let Some(maximum_file_size) = limits.maximum_file_size
    {
        selected.retain(|item| {
            sizes
                .get(&item.item_id)
                .and_then(Option::as_ref)
                .is_some_and(|files| files.iter().all(|(_, size)| *size <= maximum_file_size))
        });

        info!(
            "{} maximum file size: {} bytes limit",
            log_prefix, maximum_file_size
        );
    }

    selected.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.rule_order.cmp(&b.rule_order))
            .then_with(|| a.item_order.cmp(&b.item_order))
    });

    if let Some(limits) = limits {
        if let Some(maximum_size) = limits.maximum_size {
            let mut total_size = 0u64;
            let mut accounted_files = std::collections::HashSet::new();

            selected.retain(|item| {
                let Some(files) = sizes.get(&item.item_id).and_then(Option::as_ref) else {
                    return false;
                };

                let additional_size = files
                    .iter()
                    .filter(|(path, _)| !accounted_files.contains(path))
                    .fold(0u64, |total, (_, size)| total.saturating_add(*size));

                if additional_size > maximum_size.saturating_sub(total_size) {
                    return false;
                }

                for (path, _) in files {
                    accounted_files.insert(path.clone());
                }
                total_size = total_size.saturating_add(additional_size);
                true
            });

            info!(
                "{} maximum size: {} bytes selected (limit={} bytes)",
                log_prefix, total_size, maximum_size
            );
        }

        if let Some(limit) = limits.limit {
            selected.truncate(limit);
        }
    }
}

impl Application {
    pub fn new(
        config: &Config,
        view_id: &str,
        library: MediaLibrary,
        master_libraries: &HashMap<String, MediaLibrary>,
    ) -> Result<Self, ApplicationError> {
        Self::build(config, view_id, library, master_libraries, None)
    }

    pub fn new_with_master_inventories(
        config: &Config,
        view_id: &str,
        library: MediaLibrary,
        master_libraries: &HashMap<String, MediaLibrary>,
        master_file_inventories: &MasterFileInventories,
    ) -> Result<Self, ApplicationError> {
        Self::build(
            config,
            view_id,
            library,
            master_libraries,
            Some(master_file_inventories),
        )
    }

    fn build(
        config: &Config,
        view_id: &str,
        library: MediaLibrary,
        master_libraries: &HashMap<String, MediaLibrary>,
        master_file_inventories: Option<&MasterFileInventories>,
    ) -> Result<Self, ApplicationError> {
        let resolved =
            config
                .resolve_view(view_id)
                .ok_or_else(|| ApplicationError::ViewNotFound {
                    view_id: view_id.to_string(),
                })?;
        let view = resolved.view;
        let master = resolved.master;
        let cache = resolved.cache;

        let cache_store = CacheStore::new(cache);

        cache_store
            .ensure_exists()
            .map_err(|source| ApplicationError::CacheInit { source })?;

        let cache_tiers: Vec<CacheTier> = config
            .effective_cache_tier_ids(view)
            .into_iter()
            .map(|id| {
                let cache_config = config
                    .cache(id)
                    .expect("cache tier IDs were validated")
                    .clone();

                let store = CacheStore::new(&cache_config);

                store
                    .ensure_exists()
                    .map_err(|source| ApplicationError::CacheInit { source })?;

                let cache_id = cache_config.id.clone();
                CacheTier::new(cache_config, store)
                    .map_err(|reason| ApplicationError::CacheLimits { cache_id, reason })
            })
            .collect::<Result<_, ApplicationError>>()?;

        let cache_stores: Vec<CacheStore> =
            cache_tiers.iter().map(|tier| tier.store.clone()).collect();

        let (effective_rules, effective_limits) = config
            .effective_selection_policy(view)
            .map_err(|reason| ApplicationError::SelectionPolicy { reason })?;

        let effective_filters =
            crate::selection::compile_filters(&effective_rules).map_err(|error| {
                ApplicationError::SelectionPolicy {
                    reason: error.to_string(),
                }
            })?;

        let mut application = Self {
            masters: config
                .masters
                .iter()
                .map(|master| (master.id.clone(), master.clone()))
                .collect(),
            view: view.clone(),
            master: master.clone(),
            cache: cache.clone(),
            cache_store,
            cache_stores,
            cache_tiers,
            library,
            selected: Vec::new(),
            cache_selections: Vec::new(),
            effective_cache_selections: Vec::new(),
            master_file_inventory: MasterFileInventory::new(HashMap::new()),
            effective_rules,
            effective_limits,
            effective_filters,
        };

        if let Some(inventories) = master_file_inventories {
            let master_files = inventories.get(&application.master.id).ok_or_else(|| {
                ApplicationError::LibraryLoad {
                    source: format!(
                        "no master file inventory available for master '{}'",
                        application.master.id
                    )
                    .into(),
                }
            })?;

            application.master_file_inventory = master_files.clone();
            let inventory_files = std::sync::Arc::clone(&application.master_file_inventory.files);
            let inventory_index =
                std::sync::Arc::clone(&application.master_file_inventory.path_index);
            application.select_with_master_inventory_and_index(
                inventory_files.as_ref(),
                inventory_index.as_ref(),
            );
        } else {
            application.refresh_selection();
        }

        application.cache_selections.push(CacheSelection {
            view_id: application.view.id.clone(),
            master_id: application.master.id.clone(),
            selected: application.selected.clone(),
        });

        let empty_inventory: HashMap<String, crate::library_snapshot::MasterFileMetadata> =
            HashMap::new();
        let empty_inventory_index = InventoryPathIndex::new(&empty_inventory);

        for sibling_view in config.views_for_cache(&cache.id) {
            if sibling_view.id == view_id {
                continue;
            }

            let Some(sibling_master) = config.master(&sibling_view.master) else {
                continue;
            };

            let Some(sibling_library) = master_libraries.get(&sibling_master.id) else {
                continue;
            };

            let (sibling_rules, sibling_limits) =
                config
                    .effective_selection_policy(sibling_view)
                    .map_err(|reason| ApplicationError::SelectionPolicy { reason })?;

            let sibling_filters =
                crate::selection::compile_filters(&sibling_rules).map_err(|error| {
                    ApplicationError::SelectionPolicy {
                        reason: error.to_string(),
                    }
                })?;

            let engine = SelectionEngine::new(sibling_library);
            let mut selected = engine.select_compiled(&sibling_rules, &sibling_filters);

            let sibling_master_files = if let Some(inventories) = master_file_inventories {
                let Some(master_inventory) = inventories.get(&sibling_master.id) else {
                    continue;
                };
                let master_files = master_inventory.files.as_ref();
                let inventory_index = master_inventory.path_index.as_ref();

                selected.retain(|item| {
                    inventory_index.contains_item(&item.item_type, &item.path, master_files)
                });

                (master_files, inventory_index)
            } else {
                selected.retain(|item| {
                    let jellyfin_path = std::path::Path::new(&item.path);
                    let source = sibling_master.resolve_local_path(jellyfin_path);

                    matches!(source, Some(path) if path.is_file())
                });

                // Live sibling selection has no inventory for this master.
                // Jellyfin metadata and filesystem metadata remain available
                // through the shared size resolver.
                (&empty_inventory, &empty_inventory_index)
            };

            let (sibling_master_files, sibling_inventory_index) = sibling_master_files;

            apply_selection_limits(
                &mut selected,
                sibling_limits.as_ref(),
                sibling_library,
                sibling_master,
                sibling_master_files,
                sibling_inventory_index,
                if master_file_inventories.is_some() {
                    "Snapshot sibling view"
                } else {
                    "Sibling view"
                },
            );

            application.cache_selections.push(CacheSelection {
                view_id: sibling_view.id.clone(),
                master_id: sibling_master.id.clone(),
                selected,
            });
        }

        application.rebuild_effective_cache_selections();

        Ok(application)
    }

    fn rebuild_effective_cache_selections(&mut self) {
        self.effective_cache_selections = Self::effective_selections_from(&self.cache_selections);
    }

    pub fn effective_selections_from(
        selections: &[CacheSelection],
    ) -> Vec<EffectiveCacheSelection> {
        let mut effective: Vec<EffectiveCacheSelection> = Vec::new();
        let mut positions: HashMap<(String, String), usize> = HashMap::new();

        for cache_selection in selections {
            for item in &cache_selection.selected {
                let key = (cache_selection.master_id.clone(), item.path.clone());

                if let Some(&index) = positions.get(&key) {
                    let existing = &mut effective[index];

                    let new_rank = (
                        item.priority,
                        std::cmp::Reverse(item.rule_order),
                        std::cmp::Reverse(item.item_order),
                    );

                    let existing_rank = (
                        existing.selected.priority,
                        std::cmp::Reverse(existing.selected.rule_order),
                        std::cmp::Reverse(existing.selected.item_order),
                    );

                    if new_rank > existing_rank {
                        existing.view_id = cache_selection.view_id.clone();
                        existing.master_id = cache_selection.master_id.clone();
                        existing.selected = item.clone();
                    }
                } else {
                    let index = effective.len();

                    effective.push(EffectiveCacheSelection {
                        view_id: cache_selection.view_id.clone(),
                        master_id: cache_selection.master_id.clone(),
                        selected: item.clone(),
                    });

                    positions.insert(key, index);
                }
            }
        }

        effective
    }

    pub fn rebuild_cache_selections(&mut self, selections: Vec<CacheSelection>) {
        self.cache_selections = selections;
        self.rebuild_effective_cache_selections();
    }
    #[cfg(test)]
    pub fn update_library(&mut self, library: MediaLibrary) -> RefreshSelectionResult {
        let available = self.master.is_local_media_available();
        self.update_library_with_availability(library, available)
    }

    pub async fn update_library_async(&mut self, library: MediaLibrary) -> RefreshSelectionResult {
        let master = self.master.clone();
        let available =
            match tokio::task::spawn_blocking(move || master.is_local_media_available()).await {
                Ok(available) => available,
                Err(error) => {
                    warn!(
                        "Could not check local media availability for master '{}': {error}",
                        self.master.id
                    );
                    false
                }
            };

        self.update_library_with_availability(library, available)
    }

    fn update_library_with_availability(
        &mut self,
        library: MediaLibrary,
        available: bool,
    ) -> RefreshSelectionResult {
        if !available {
            warn!(
                "Master '{}' local media is unavailable; preserving current library and selection.",
                self.master.id
            );
            return RefreshSelectionResult::MasterUnavailable;
        }

        self.library = library;

        let result = self.refresh_selection_after_availability_check();

        if let Some(current) = self
            .cache_selections
            .iter_mut()
            .find(|selection| selection.view_id == self.view.id)
        {
            current.master_id = self.master.id.clone();
            current.selected = self.selected.clone();
        } else {
            self.cache_selections.push(CacheSelection {
                view_id: self.view.id.clone(),
                master_id: self.master.id.clone(),
                selected: self.selected.clone(),
            });
        }

        self.rebuild_effective_cache_selections();

        result
    }

    fn select_with_master_inventory_and_index(
        &mut self,
        master_files: &std::collections::HashMap<
            String,
            crate::library_snapshot::MasterFileMetadata,
        >,
        inventory_index: &InventoryPathIndex,
    ) {
        let engine = SelectionEngine::new(&self.library);
        let selection_start = std::time::Instant::now();

        self.selected = engine.select_compiled(&self.effective_rules, &self.effective_filters);

        info!(
            "Snapshot selection: {:?} for {} items",
            selection_start.elapsed(),
            self.selected.len()
        );

        // Snapshot-backed selection still requires inventory membership.
        self.selected.retain(|item| {
            inventory_index.contains_item(&item.item_type, &item.path, master_files)
        });

        apply_selection_limits(
            &mut self.selected,
            self.effective_limits.as_ref(),
            &self.library,
            &self.master,
            master_files,
            inventory_index,
            "Snapshot view",
        );
    }

    pub fn refresh_selection(&mut self) -> RefreshSelectionResult {
        if !self.master.is_local_media_available() {
            warn!(
                "Master '{}' local media is unavailable; preserving current selection.",
                self.master.id
            );
            return RefreshSelectionResult::MasterUnavailable;
        }

        self.refresh_selection_after_availability_check()
    }

    fn refresh_selection_after_availability_check(&mut self) -> RefreshSelectionResult {
        let previous_selection = self.selected.clone();

        let engine = SelectionEngine::new(&self.library);

        let selection_start = std::time::Instant::now();

        self.selected = engine.select_compiled(&self.effective_rules, &self.effective_filters);

        info!(
            "Selection: {:?} for {} items",
            selection_start.elapsed(),
            self.selected.len()
        );

        // Policy selection is independent of master availability.
        // Do not remove selected items merely because the master is offline;
        // the FUSE namespace may still serve them from a cache tier.

        apply_selection_limits(
            &mut self.selected,
            self.effective_limits.as_ref(),
            &self.library,
            &self.master,
            self.master_file_inventory.files.as_ref(),
            self.master_file_inventory.path_index.as_ref(),
            "View",
        );

        if self.selected == previous_selection {
            RefreshSelectionResult::Unchanged
        } else {
            RefreshSelectionResult::Changed
        }
    }

    #[cfg(test)]
    pub fn populate_cache_once(
        &self,
        io_stats: &crate::io_stats::SharedIoStats,
    ) -> Result<(), std::io::Error> {
        self.populate_cache_once_cancellable(io_stats, None)
    }

    pub fn populate_cache_once_cancellable(
        &self,
        io_stats: &crate::io_stats::SharedIoStats,
        shutdown_requested: Option<&AtomicBool>,
    ) -> Result<(), std::io::Error> {
        info!("Populating cache '{}':", self.cache.id);
        self.populate_cache_with_inventory_cancellable(io_stats, None, shutdown_requested)
    }

    #[cfg(test)]
    fn build_cache_rank_map(&self, selections: &[EffectiveCacheSelection]) -> CacheRankMap {
        CacheOperations {
            masters: &self.masters,
            cache_tiers: &self.cache_tiers,
        }
        .build_cache_rank_map(selections)
    }

    #[cfg(test)]
    pub fn remove_stale_cache_files(&self) -> Result<usize, std::io::Error> {
        self.remove_stale_cache_files_with_inventory(None)
    }

    #[cfg(test)]
    pub fn remove_stale_cache_files_with_inventory(
        &self,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
    ) -> Result<usize, std::io::Error> {
        self.remove_stale_cache_files_from_store_with_inventory(
            &self.cache_store,
            &self.effective_cache_selections,
            shared_inventory,
        )
    }

    #[cfg(test)]
    pub fn remove_stale_cache_files_from_store_with_inventory(
        &self,
        store: &crate::cache::CacheStore,
        selections: &[EffectiveCacheSelection],
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
    ) -> Result<usize, std::io::Error> {
        CacheOperations {
            masters: &self.masters,
            cache_tiers: &self.cache_tiers,
        }
        .remove_stale_cache_files_from_store_with_inventory(
            store,
            selections,
            shared_inventory,
        )
    }

    pub fn populate_cache_with_inventory_cancellable(
        &self,
        io_stats: &crate::io_stats::SharedIoStats,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        shutdown_requested: Option<&AtomicBool>,
    ) -> Result<(), std::io::Error> {
        for tier in &self.cache_tiers {
            if shutdown_requested.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cache population cancelled by shutdown",
                ));
            }
            self.populate_cache_tier_with_inventory_cancellable(
                &tier.config.id,
                &self.effective_cache_selections,
                io_stats,
                shared_inventory,
                shutdown_requested,
            )?;
        }

        Ok(())
    }

    #[cfg(test)]
    pub fn populate_cache_tier_with_inventory(
        &self,
        cache_id: &str,
        selections: &[EffectiveCacheSelection],
        io_stats: &crate::io_stats::SharedIoStats,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
    ) -> Result<(), std::io::Error> {
        self.populate_cache_tier_with_inventory_cancellable(
            cache_id,
            selections,
            io_stats,
            shared_inventory,
            None,
        )
    }

    pub fn populate_cache_tier_with_inventory_cancellable(
        &self,
        cache_id: &str,
        selections: &[EffectiveCacheSelection],
        io_stats: &crate::io_stats::SharedIoStats,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        shutdown_requested: Option<&AtomicBool>,
    ) -> Result<(), std::io::Error> {
        CacheOperations {
            masters: &self.masters,
            cache_tiers: &self.cache_tiers,
        }
        .populate_cache_tier_with_inventory_cancellable(
            cache_id,
            selections,
            io_stats,
            shared_inventory,
            shutdown_requested,
        )
    }

    pub fn log_cache_summary(&self) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }

        let size = match self.cache_store.total_size() {
            Ok(size) => size,
            Err(error) => {
                debug!("Could not calculate cache size: {error}");
                return;
            }
        };

        let file_count = match self.cache_store.file_count() {
            Ok(file_count) => file_count,
            Err(error) => {
                debug!("Could not count cached files: {error}");
                return;
            }
        };

        debug!("Cache:");
        debug!("  Path:   {}", self.cache_store.path.display());
        debug!("  Size:   {}", format_bytes(size));
        debug!("  Files:  {file_count}");

        debug!("Cache limits:");

        if let Some(limits) = &self.cache.limits {
            match &limits.maximum_size {
                Some(value) => debug!("  Maximum size:       {value}"),
                None => debug!("  Maximum size:       unlimited"),
            }

            match &limits.minimum_free_space {
                Some(value) => debug!("  Minimum free space:  {value}"),
                None => debug!("  Minimum free space:  unlimited"),
            }

            match &limits.maximum_file_size {
                Some(value) => debug!("  Maximum file size:   {value}"),
                None => debug!("  Maximum file size:   unlimited"),
            }
        } else {
            debug!("  Maximum size:       unlimited");
            debug!("  Minimum free space:  unlimited");
            debug!("  Maximum file size:   unlimited");
        }
    }

    #[cfg(test)]
    pub fn maintain_cache(&self) -> std::io::Result<(usize, u64)> {
        self.maintain_cache_for(&self.cache, &self.cache_store, &[self])
    }

    #[cfg(test)]
    pub fn maintain_cache_for(
        &self,
        cache: &CacheConfig,
        store: &CacheStore,
        rank_sources: &[&Application],
    ) -> std::io::Result<(usize, u64)> {
        let mut cache_ranks = HashMap::new();

        for source in rank_sources {
            for (key, rank) in source.build_cache_rank_map(&source.effective_cache_selections) {
                cache_ranks
                    .entry(key)
                    .and_modify(|existing| {
                        if rank > *existing {
                            *existing = rank;
                        }
                    })
                    .or_insert(rank);
            }
        }

        let tier = CacheTier::new(cache.clone(), store.clone())
            .map_err(|reason| std::io::Error::new(std::io::ErrorKind::InvalidInput, reason))?;

        Self::maintain_cache_with_ranks(&tier, cache_ranks)
    }

    #[cfg(test)]
    pub(crate) fn maintain_cache_with_ranks(
        tier: &CacheTier,
        cache_ranks: CacheRankMap,
    ) -> std::io::Result<(usize, u64)> {
        Self::maintain_cache_with_inventory(tier, cache_ranks, None, &HashMap::new())
    }

    fn maintain_cache_with_inventory(
        tier: &CacheTier,
        cache_ranks: CacheRankMap,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        masters: &HashMap<String, MasterConfig>,
    ) -> std::io::Result<(usize, u64)> {
        Self::maintain_cache_with_ranks_and_evict(
            tier,
            cache_ranks,
            shared_inventory.map(|inventory| (inventory, masters)),
            |master_id, relative_path| tier.store.evict(master_id, relative_path),
        )
    }

    fn is_shared_eviction_candidate(
        file: &crate::cache::CachedFile,
        candidate_root: &crate::cache_shared::PhysicalCacheRoot,
        inventory: &crate::cache_shared::SharedCacheInventory,
        masters: &HashMap<String, MasterConfig>,
    ) -> bool {
        let media =
            crate::cache_shared::MediaKey::new(file.master_id.clone(), file.relative_path.clone());

        let Some(candidate_copy) = inventory
            .copies_for(&media)
            .find(|copy| &copy.key.root == candidate_root)
        else {
            return false;
        };

        let Some(master) = masters.get(&file.master_id) else {
            return false;
        };

        let jellyfin_path = std::path::Path::new("/").join(&file.relative_path);
        let Some(master_path) = master.resolve_local_path(&jellyfin_path) else {
            return false;
        };

        if inventory.dependent_views(&media).is_none() {
            // Independent placement retains the legacy verified-copy
            // requirement; a missing master or alternative protects it.
            return inventory.has_verified_alternative(&media, candidate_root, &master_path);
        }

        // A physical root can be represented by several cache IDs.
        // Treat all of those IDs as one eviction target.
        let target_cache_ids = candidate_copy
            .cache_ids
            .iter()
            .filter(|cache_id| inventory.needed_by_view_using_cache(&media, cache_id))
            .map(String::as_str)
            .collect::<Vec<_>>();

        // Dependencies exist, but no dependent view is eligible for
        // any cache ID sharing this physical root.
        if target_cache_ids.is_empty() {
            return true;
        }

        // Every view using any alias of this physical root must have
        // a verified alternative in a different eligible physical root.
        target_cache_ids.into_iter().all(|cache_id| {
            inventory.has_verified_alternative_for_cache_membership(
                &media,
                cache_id,
                candidate_root,
                &master_path,
            )
        })
    }

    fn maintain_cache_with_ranks_and_evict<F>(
        tier: &CacheTier,
        cache_ranks: CacheRankMap,
        shared_inventory: Option<(
            &crate::cache_shared::SharedCacheInventory,
            &HashMap<String, MasterConfig>,
        )>,
        mut evict: F,
    ) -> std::io::Result<(usize, u64)>
    where
        F: FnMut(&str, &std::path::Path) -> std::io::Result<()>,
    {
        let cache = &tier.config;
        let store = &tier.store;
        let start = std::time::Instant::now();

        let maximum_size = tier.parsed_limits.maximum_size;
        let minimum_free_space = tier.parsed_limits.minimum_free_space;
        let maximum_files = tier.parsed_limits.limit;

        if maximum_size.is_none() && minimum_free_space.is_none() && maximum_files.is_none() {
            info!(
                "Cache '{}' maintenance: no size or free-space limits configured.",
                cache.id
            );
            return Ok((0, 0));
        }

        // Scan the cache once and reuse this inventory for all eviction decisions.
        let mut files = store.cached_files()?;
        let mut cache_size = files
            .iter()
            .fold(0u64, |total, file| total.saturating_add(file.size));
        let mut file_count = files.len();

        // In shared-cache mode, remove only candidates that are not needed by
        // a dependent view or have verified alternatives for every such view.
        // Keep protected files in cache_size and file_count; only the candidate
        // list is filtered.
        if let Some((inventory, masters)) = shared_inventory {
            let candidate_root = crate::cache_shared::PhysicalCacheRoot::resolve(&store.path)?;

            files.retain(|file| {
                Self::is_shared_eviction_candidate(file, &candidate_root, inventory, masters)
            });
        }

        // Preserve the existing eviction policy: lowest rank first. Stable sorting
        // retains the inventory order when two files have equal ranks.
        files.sort_by_key(|file| {
            cache_ranks
                .get(&(file.master_id.clone(), file.relative_path.clone()))
                .copied()
                .unwrap_or((
                    i32::MIN,
                    std::cmp::Reverse(usize::MAX),
                    std::cmp::Reverse(usize::MAX),
                ))
        });

        let mut remaining_candidate_bytes = files
            .iter()
            .fold(0u64, |total, file| total.saturating_add(file.size));
        let mut free_space = store.filesystem_free_space()?;

        // Fail before deleting anything if even the logical size of every cached
        // file cannot bridge the free-space shortfall.
        if let Some(minimum) = minimum_free_space
            && free_space.saturating_add(remaining_candidate_bytes) < minimum
        {
            return Err(std::io::Error::other(format!(
                "cache '{}' cannot satisfy minimum_free_space; no files evicted",
                cache.id
            )));
        }

        let mut evicted_files = 0usize;
        let mut evicted_bytes = 0u64;
        let mut candidates = files.into_iter();

        loop {
            let file_limit_exceeded = maximum_files.is_some_and(|maximum| file_count > maximum);
            let maximum_exceeded = maximum_size.is_some_and(|maximum| cache_size > maximum);
            let minimum_free_violated =
                minimum_free_space.is_some_and(|minimum| free_space < minimum);

            if !maximum_exceeded && !minimum_free_violated && !file_limit_exceeded {
                break;
            }

            let Some(file) = candidates.next() else {
                return Err(std::io::Error::other(format!(
                    "cache '{}' cannot satisfy its configured limits because no eviction candidate remains",
                    cache.id
                )));
            };

            // Include the current candidate and all later candidates in the
            // feasibility estimate. Avoid further deletions if they cannot bridge
            // the current free-space shortfall.
            if let Some(minimum) = minimum_free_space
                && free_space.saturating_add(remaining_candidate_bytes) < minimum
            {
                return Err(std::io::Error::other(format!(
                    "cache '{}' cannot satisfy minimum_free_space; stopped evicting",
                    cache.id
                )));
            }

            info!(
                "Cache maintenance evicting: {} (master={}, size={}, cache_size={}, free_space={})",
                file.relative_path.display(),
                file.master_id,
                file.size,
                cache_size,
                free_space,
            );

            // The current candidate is no longer available for this pass,
            // regardless of whether its deletion succeeds.
            remaining_candidate_bytes = remaining_candidate_bytes.saturating_sub(file.size);

            let refresh_free_space = match evict(&file.master_id, &file.relative_path) {
                Ok(()) => {
                    cache_size = cache_size.saturating_sub(file.size);
                    file_count = file_count.saturating_sub(1);
                    evicted_files += 1;
                    evicted_bytes = evicted_bytes.saturating_add(file.size);
                    true
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    debug!(
                        "Cache maintenance candidate was already absent: {} (master={})",
                        file.relative_path.display(),
                        file.master_id
                    );
                    cache_size = cache_size.saturating_sub(file.size);
                    file_count = file_count.saturating_sub(1);
                    true
                }
                Err(error) => {
                    tracing::warn!(
                        "Cache maintenance could not evict {} (master={}, cache='{}'); continuing: {}",
                        file.relative_path.display(),
                        file.master_id,
                        cache.id,
                        error
                    );
                    false
                }
            };

            // A successful or already-completed removal may have freed space.
            if refresh_free_space {
                free_space = store.filesystem_free_space()?;
            }
        }

        info!(
            "Cache '{}' maintenance complete: evicted={} files, {} bytes in {:?}",
            cache.id,
            evicted_files,
            evicted_bytes,
            start.elapsed()
        );

        Ok((evicted_files, evicted_bytes))
    }

    #[cfg(test)]
    pub fn cache_item(
        &self,
        master: &MasterConfig,
        item: &SelectedMedia,
        cache_ranks: &CacheRankMap,
        current_cache_size: &mut u64,
        io_stats: &crate::io_stats::SharedIoStats,
    ) -> Result<(u64, std::time::Duration), std::io::Error> {
        let mut current_cache_files = self.cache_store.file_count()?;

        let eviction_candidates =
            self.build_eviction_candidates(&self.cache_tiers[0], None, cache_ranks)?;
        let mut eviction_cursor = 0usize;

        CacheOperations {
            masters: &self.masters,
            cache_tiers: &self.cache_tiers,
        }
        .cache_item_with_count(CacheItemContext {
            tier: &self.cache_tiers[0],
            master,
            item,
            cache_ranks,
            eviction_candidates: &eviction_candidates,
            eviction_cursor: &mut eviction_cursor,
            current_cache_size,
            current_cache_files: &mut current_cache_files,
            io_stats,
            shutdown_requested: None,
        })
        .map(|outcome| match outcome {
            CacheItemOutcome::PreExisting { size } => (size, std::time::Duration::ZERO),
            CacheItemOutcome::Copied { size, elapsed } => (size, elapsed),
        })
        .map_err(|error| match error {
            TierPlacementError::Rejected(message) => std::io::Error::other(message),
            TierPlacementError::Io(error) => error,
        })
    }

    #[cfg(test)]
    fn build_eviction_candidates(
        &self,
        tier: &CacheTier,
        shared_inventory: Option<&crate::cache_shared::SharedCacheInventory>,
        cache_ranks: &CacheRankMap,
    ) -> Result<Vec<crate::cache::CachedFile>, std::io::Error> {
        CacheOperations {
            masters: &self.masters,
            cache_tiers: &self.cache_tiers,
        }
        .build_eviction_candidates(tier, shared_inventory, cache_ranks)
    }

    pub fn log_selection_summary(&self) {
        let movies = self
            .library
            .items
            .iter()
            .filter(|item| matches!(item.item_type, crate::jellyfin::MediaType::Movie))
            .count();

        let series = self
            .library
            .items
            .iter()
            .filter(|item| matches!(item.item_type, crate::jellyfin::MediaType::Series))
            .count();

        let episodes = self
            .library
            .items
            .iter()
            .filter(|item| matches!(item.item_type, crate::jellyfin::MediaType::Episode))
            .count();

        debug!("Jellyfin library loaded:");
        debug!("  Total:    {}", self.library.items.len());
        debug!("  Movies:   {movies}");
        debug!("  Series:   {series}");
        debug!("  Episodes: {episodes}");
        debug!("  Next Up:  {}", self.library.next_up.len());

        debug!("Selected media: {}", self.selected.len());

        debug!("Media by rule:");

        for rule in &self.effective_rules {
            let total = self
                .selected
                .iter()
                .filter(|item| item.selected_by.contains(&rule.name))
                .count();

            let unique = self
                .selected
                .iter()
                .filter(|item| item.selected_by.len() == 1 && item.selected_by.contains(&rule.name))
                .count();

            debug!(
                "  {:<20} priority={:<3} total={:<4} unique={}",
                rule.name, rule.priority, total, unique
            );
        }

        for item in &self.selected {
            debug!(
                "  priority={} rules={:?} {}",
                item.priority, item.selected_by, item.path
            );
        }

        debug!("Effective cache selection:");
        debug!(
            "  Total unique files: {}",
            self.effective_cache_selections.len()
        );

        let mut effective = self.effective_cache_selections.iter().collect::<Vec<_>>();

        effective.sort_by(|a, b| {
            b.selected
                .priority
                .cmp(&a.selected.priority)
                .then_with(|| a.selected.rule_order.cmp(&b.selected.rule_order))
                .then_with(|| a.selected.item_order.cmp(&b.selected.item_order))
        });

        for (index, selection) in effective.iter().enumerate() {
            debug!(
                "  {:4}. priority={} rule_order={} item_order={} view={} master={} rules={:?}",
                index + 1,
                selection.selected.priority,
                selection.selected.rule_order,
                selection.selected.item_order,
                selection.view_id,
                selection.master_id,
                selection.selected.selected_by,
            );
            debug!("       {}", selection.selected.path);
        }
    }
    pub fn verified_cached_count(&self) -> usize {
        use crate::cache::CacheFileState;

        self.selected
            .iter()
            .filter(|item| {
                let Some(expected) = self.master_file_inventory.get(&item.path) else {
                    return false;
                };

                self.cache_tiers.iter().any(|tier| {
                    matches!(
                        tier.store
                            .file_state(&self.master, item.path.as_ref(), expected),
                        Ok(CacheFileState::Valid)
                    )
                })
            })
            .count()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        Application, ApplicationError, CacheSelection, LibrarySource,
        load_master_library_with_retry, load_master_library_with_source,
    };
    use crate::config::{
        CacheConfig, Config, Filter, JellyfinConfig, LibraryRetryConfig, LibrarySnapshotConfig,
        MasterConfig, MasterType, PathMapping, PlaybackGateConfig, RefreshConfig, Rule, RuleType,
        ViewConfig, ViewLimits,
    };
    use crate::jellyfin::{MediaItem, MediaLibrary, MediaType};

    #[test]
    fn cache_maintenance_continues_after_not_found_and_other_eviction_errors() {
        use super::Application;
        use crate::cache::CacheStore;
        use crate::config::{CacheConfig, CacheLimits};
        use std::cell::Cell;
        use std::io::ErrorKind;

        let temp = tempfile::tempdir().unwrap();
        let cache_config = CacheConfig {
            id: "maintenance-race-test".to_string(),
            path: temp.path().to_string_lossy().into_owned(),
            limits: Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(1),
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };
        let store = CacheStore::new(&cache_config);

        for name in ["first.mkv", "second.mkv", "third.mkv"] {
            let path = temp.path().join("master").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"12345").unwrap();
        }

        let attempts = Cell::new(0usize);
        let tier = crate::app::CacheTier::new(cache_config.clone(), store.clone()).unwrap();
        let result = Application::maintain_cache_with_ranks_and_evict(
            &tier,
            HashMap::new(),
            None,
            |master_id, relative_path| {
                let attempt = attempts.get();
                attempts.set(attempt + 1);

                match attempt {
                    0 => {
                        // Simulate another actor deleting this candidate first.
                        std::fs::remove_file(temp.path().join(master_id).join(relative_path))?;
                        Err(std::io::Error::new(ErrorKind::NotFound, "already removed"))
                    }
                    1 => Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        "simulated per-file failure",
                    )),
                    _ => store.evict(master_id, relative_path),
                }
            },
        )
        .unwrap();

        assert_eq!(
            attempts.get(),
            3,
            "maintenance must continue after both errors"
        );
        assert_eq!(result, (1, 5), "only the successful deletion is counted");
        assert_eq!(store.cached_files().unwrap().len(), 1);
    }

    #[test]
    fn shared_cache_maintenance_preserves_protected_files_when_limits_cannot_be_met() {
        use crate::cache::CacheStore;
        use crate::cache_shared::{MediaKey, SharedCacheInventory};
        use crate::config::{CacheConfig, CacheLimits};
        use std::cell::Cell;
        use std::path::PathBuf;

        let temp = tempfile::tempdir().unwrap();
        let master_dir = temp.path().join("master-source");
        let cache_root = temp.path().join("cache-a");

        let cache_config = CacheConfig {
            id: "shared-maintenance-protected-test".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(1),
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };
        let store = CacheStore::new(&cache_config);
        let tier = crate::app::CacheTier::new(cache_config, store.clone()).unwrap();

        let master = MasterConfig {
            id: "master-a".to_string(),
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
            exclude: Vec::new(),
            availability: Default::default(),
        };
        let masters = HashMap::from([("master-a".to_string(), master)]);
        let mut inventory = SharedCacheInventory::new();

        for name in ["first.mkv", "second.mkv"] {
            let relative_path = PathBuf::from("media").join(name);
            let media = MediaKey::new("master-a", relative_path.clone());

            let master_path = master_dir.join(name);
            std::fs::create_dir_all(master_path.parent().unwrap()).unwrap();
            std::fs::write(&master_path, b"12345").unwrap();
            let master_modified = std::fs::metadata(&master_path).unwrap().modified().unwrap();

            let cache_path = cache_root.join("master-a").join(&relative_path);
            std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
            std::fs::write(&cache_path, b"12345").unwrap();
            std::fs::File::open(&cache_path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(master_modified))
                .unwrap();

            let metadata = std::fs::metadata(&cache_path).unwrap();
            inventory
                .add_copy(
                    "cache-a",
                    &cache_root,
                    media.clone(),
                    metadata.len(),
                    metadata.modified().unwrap(),
                )
                .unwrap();
            inventory.add_dependency_for_caches(
                "view-main",
                media,
                ["cache-a".to_string()].into_iter().collect(),
            );
        }

        let eviction_attempts = Cell::new(0usize);
        let result = Application::maintain_cache_with_ranks_and_evict(
            &tier,
            HashMap::new(),
            Some((&inventory, &masters)),
            |_, _| {
                eviction_attempts.set(eviction_attempts.get() + 1);
                store.evict("master-a", PathBuf::from("media/unused").as_path())
            },
        );

        assert!(
            result.is_err(),
            "maintenance must fail when protected files prevent meeting the file limit"
        );
        assert_eq!(
            eviction_attempts.get(),
            0,
            "maintenance must not attempt to evict protected files"
        );
        assert_eq!(
            store.cached_files().unwrap().len(),
            2,
            "both protected cached files must remain present"
        );
    }

    #[test]
    fn shared_eviction_candidates_require_verified_eligible_alternatives() {
        use crate::cache::CachedFile;
        use crate::cache_shared::{MediaKey, PhysicalCacheRoot, SharedCacheInventory};
        use std::collections::HashMap;
        use std::path::{Path, PathBuf};

        let temp = tempfile::tempdir().unwrap();
        let master_dir = temp.path().join("master");
        let candidate_root = temp.path().join("cache-a");
        let alternative_root = temp.path().join("cache-b");
        let relative_path = PathBuf::from("media/movie.mkv");
        let media = MediaKey::new("master-a", relative_path.clone());

        std::fs::create_dir_all(&master_dir).unwrap();
        let master_path = master_dir.join("movie.mkv");
        std::fs::write(&master_path, b"matching-content").unwrap();
        let master_modified = std::fs::metadata(&master_path).unwrap().modified().unwrap();

        let master = MasterConfig {
            id: "master-a".to_string(),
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
            exclude: Vec::new(),
            availability: Default::default(),
        };
        let masters = HashMap::from([("master-a".to_string(), master)]);

        let write_copy = |root: &Path| {
            let path = root.join("master-a").join(&relative_path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"matching-content").unwrap();
            std::fs::File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(master_modified))
                .unwrap();

            let metadata = std::fs::metadata(&path).unwrap();
            (metadata.len(), metadata.modified().unwrap())
        };

        let (candidate_size, candidate_modified) = write_copy(&candidate_root);
        let file = CachedFile {
            master_id: "master-a".to_string(),
            relative_path: relative_path.clone(),
            size: candidate_size,
            modified: candidate_modified,
        };
        let candidate_physical_root = PhysicalCacheRoot::resolve(&candidate_root).unwrap();

        let mut inventory = SharedCacheInventory::new();
        inventory
            .add_copy(
                "cache-a",
                &candidate_root,
                media.clone(),
                candidate_size,
                candidate_modified,
            )
            .unwrap();
        inventory.add_dependency_for_caches(
            "view-main",
            media.clone(),
            ["cache-a".to_string(), "cache-b".to_string()]
                .into_iter()
                .collect(),
        );

        assert!(
            !Application::is_shared_eviction_candidate(
                &file,
                &candidate_physical_root,
                &inventory,
                &masters,
            ),
            "a dependent copy without an alternative must be protected"
        );

        let (alternative_size, alternative_modified) = write_copy(&alternative_root);
        inventory
            .add_copy(
                "cache-b",
                &alternative_root,
                media.clone(),
                alternative_size,
                alternative_modified,
            )
            .unwrap();

        assert!(
            Application::is_shared_eviction_candidate(
                &file,
                &candidate_physical_root,
                &inventory,
                &masters,
            ),
            "a fresh copy in another eligible physical cache permits eviction"
        );

        // A second cache ID on the candidate's same physical root is only
        // an alias, not an alternative location.
        let mut alias_inventory = SharedCacheInventory::new();
        alias_inventory
            .add_copy(
                "cache-a",
                &candidate_root,
                media.clone(),
                candidate_size,
                candidate_modified,
            )
            .unwrap();
        alias_inventory
            .add_copy(
                "cache-alias",
                &candidate_root,
                media.clone(),
                candidate_size,
                candidate_modified,
            )
            .unwrap();
        alias_inventory.add_dependency_for_caches(
            "view-main",
            media.clone(),
            ["cache-a".to_string(), "cache-alias".to_string()]
                .into_iter()
                .collect(),
        );

        assert!(
            !Application::is_shared_eviction_candidate(
                &file,
                &candidate_physical_root,
                &alias_inventory,
                &masters,
            ),
            "cache aliases on one physical root must not count as alternatives"
        );

        // Missing authoritative master metadata must protect the cached copy.
        std::fs::remove_file(&master_path).unwrap();
        assert!(
            !Application::is_shared_eviction_candidate(
                &file,
                &candidate_physical_root,
                &inventory,
                &masters,
            ),
            "missing master metadata must protect the cached copy"
        );

        assert!(
            !Application::is_shared_eviction_candidate(
                &file,
                &candidate_physical_root,
                &inventory,
                &HashMap::new(),
            ),
            "missing master configuration must protect the cached copy"
        );
    }

    #[tokio::test]
    async fn library_load_retry_stops_at_max_attempts() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "retry_test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: Vec::new(),
        };

        let retry_config = LibraryRetryConfig {
            initial_delay: "1s".to_string(),
            max_delay: "1s".to_string(),
            multiplier: 2.0,
            max_attempts: 2,
            timeout: "0s".to_string(),
        };

        let result = load_master_library_with_retry(&master, &retry_config).await;

        match result {
            Err(ApplicationError::LibraryRetryExhausted {
                master_id,
                attempts,
                last_error,
                ..
            }) => {
                assert_eq!(master_id, "retry_test_master");
                assert_eq!(attempts, 2);
                assert!(!last_error.is_empty());
            }
            other => panic!("Expected retry exhaustion, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn library_load_retry_timeout_cancels_stalled_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        // Accept the HTTP connection but never send a response.
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "timeout_test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: format!("http://{address}"),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: Vec::new(),
        };

        let retry_config = LibraryRetryConfig {
            initial_delay: "1s".to_string(),
            max_delay: "1s".to_string(),
            multiplier: 2.0,
            max_attempts: 0,
            timeout: "1s".to_string(),
        };

        let result = load_master_library_with_retry(&master, &retry_config).await;
        server.abort();

        match result {
            Err(ApplicationError::LibraryRetryExhausted {
                master_id,
                attempts,
                last_error,
                ..
            }) => {
                assert_eq!(master_id, "timeout_test_master");
                assert_eq!(attempts, 1);
                assert!(
                    last_error.contains("overall library retry timeout"),
                    "Unexpected error: {last_error}"
                );
            }
            other => panic!("Expected timeout exhaustion, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn library_load_falls_back_to_snapshot_when_jellyfin_unavailable() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: Vec::new(),
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "snapshot-item".to_string(),
                item_type: MediaType::Movie,
                name: "Snapshot Movie".to_string(),
                path: "/media/Movies/Snapshot Movie.mkv".to_string(),
                size: Some(1234),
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

        crate::library_snapshot::save(
            temp_dir.path(),
            &master.id,
            &library,
            &std::collections::HashMap::new(),
        )
        .unwrap();

        let snapshot_config = LibrarySnapshotConfig {
            enabled: true,
            path: temp_dir.path().to_string_lossy().into_owned(),
            refresh_interval: "6h".to_string(),
        };

        let retry_config = LibraryRetryConfig {
            initial_delay: "5s".to_string(),
            max_delay: "5s".to_string(),
            multiplier: 2.0,
            max_attempts: 2,
            timeout: "0s".to_string(),
        };

        let (loaded, source) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            load_master_library_with_source(&master, &snapshot_config, &retry_config),
        )
        .await
        .expect("valid snapshot fallback should not wait for retry backoff")
        .unwrap();

        assert_eq!(loaded.items.len(), 1);
        assert_eq!(loaded.items[0].id, "snapshot-item");
        assert_eq!(loaded.items[0].name, "Snapshot Movie");

        match source {
            LibrarySource::Snapshot {
                library_saved_at, ..
            } => {
                assert!(library_saved_at <= jiff::Timestamp::now());
            }
            LibrarySource::Live => {
                panic!("expected snapshot source");
            }
        }
    }

    #[tokio::test]
    async fn maximum_file_size_uses_filesystem_fallback_when_metadata_missing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let existing_path = master_dir.join("existing.mkv");
        std::fs::write(&existing_path, b"existing").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "primary".to_string(),
            mount: temp_dir
                .path()
                .join("mount-primary")
                .to_string_lossy()
                .into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: Some(ViewLimits {
                maximum_size: None,
                maximum_file_size: Some("1KiB".to_string()),
                limit: None,
            }),
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "existing".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: Some(Filter {
                    media_type: Some("movie".to_string()),
                    title: Some("Existing".to_string()),
                    series: None,
                    title_regex: None,
                    series_regex: None,
                }),
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                behind: None,
                ahead: None,
                ids: None,
                seasons: None,
                limit_series: None,
                limit_per_series: None,
            }],
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "existing".to_string(),
                item_type: MediaType::Movie,
                name: "Existing".to_string(),
                path: "/media/existing.mkv".to_string(),
                size: Some(8),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert(master.id.clone(), library.clone());

        let mut application =
            Application::new(&config, "primary", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 1);

        // Existing inventory metadata should preserve selection even if
        // the individual source file has disappeared.
        std::fs::remove_file(&existing_path).unwrap();

        let result = application.refresh_selection();

        assert_ne!(result, super::RefreshSelectionResult::MasterUnavailable);
        assert_eq!(
            application.selected.len(),
            1,
            "inventory metadata should preserve selection when the source file is missing"
        );

        // Simulate both metadata sources being unavailable. The filesystem
        // fallback should recover the size while the source file exists.
        application.master_file_inventory =
            super::MasterFileInventory::new(std::collections::HashMap::new());
        application.library.items[0].size = None;
        std::fs::write(&existing_path, b"existing").unwrap();

        let result = application.refresh_selection();

        assert_ne!(result, super::RefreshSelectionResult::MasterUnavailable);
        assert_eq!(
            application.selected.len(),
            1,
            "filesystem metadata fallback should preserve selection"
        );
        assert_eq!(application.selected[0].path, "/media/existing.mkv");

        // With all metadata sources unavailable, retain the conservative
        // behavior and exclude the item.
        std::fs::remove_file(&existing_path).unwrap();

        let result = application.refresh_selection();

        assert_ne!(result, super::RefreshSelectionResult::MasterUnavailable);
        assert!(
            application.selected.is_empty(),
            "item should be excluded when filesystem metadata fallback also fails"
        );
    }

    #[tokio::test]
    async fn application_new_filters_secondary_view_to_existing_master_files() {
        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let existing_path = master_dir.join("existing.mkv");
        std::fs::write(&existing_path, b"existing").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let primary_view = ViewConfig {
            id: "primary".to_string(),
            mount: temp_dir
                .path()
                .join("mount-primary")
                .to_string_lossy()
                .into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "primary".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: Some(Filter {
                    media_type: Some("movie".to_string()),
                    title: Some("Existing".to_string()),
                    series: None,
                    title_regex: None,
                    series_regex: None,
                }),
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                behind: None,
                ahead: None,
                ids: None,
                seasons: None,
                limit_series: None,
                limit_per_series: None,
            }],
        };

        let secondary_view = ViewConfig {
            id: "secondary".to_string(),
            mount: temp_dir
                .path()
                .join("mount-secondary")
                .to_string_lossy()
                .into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "secondary".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                behind: None,
                ahead: None,
                ids: Some(vec!["existing".to_string(), "missing".to_string()]),
                seasons: None,
                limit_series: None,
                limit_per_series: None,
            }],
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![primary_view, secondary_view],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "existing".to_string(),
                    item_type: MediaType::Movie,
                    name: "Existing".to_string(),
                    path: "/media/existing.mkv".to_string(),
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
                    id: "missing".to_string(),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert(master.id.clone(), library.clone());

        let mut application =
            Application::new(&config, "primary", library.clone(), &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 1);
        assert_eq!(application.selected[0].path, "/media/existing.mkv");

        assert_eq!(application.effective_cache_selections.len(), 1);
        assert_eq!(
            application.effective_cache_selections[0].selected.path,
            "/media/existing.mkv"
        );

        let mut reordered_library = library.clone();
        reordered_library.items.reverse();

        let mut reordered_master_libraries = std::collections::HashMap::new();
        reordered_master_libraries.insert(master.id.clone(), reordered_library.clone());

        let reordered_application = Application::new(
            &config,
            "primary",
            reordered_library,
            &reordered_master_libraries,
        )
        .unwrap();

        assert_eq!(
            application
                .effective_cache_selections
                .iter()
                .map(|selection| (
                    selection.master_id.as_str(),
                    selection.selected.item_id.as_str(),
                    selection.selected.path.as_str(),
                ))
                .collect::<Vec<_>>(),
            reordered_application
                .effective_cache_selections
                .iter()
                .map(|selection| (
                    selection.master_id.as_str(),
                    selection.selected.item_id.as_str(),
                    selection.selected.path.as_str(),
                ))
                .collect::<Vec<_>>()
        );

        let mut lower_priority = application.selected[0].clone();
        lower_priority.priority = 10;
        lower_priority.rule_order = 0;
        lower_priority.item_order = 0;

        let mut higher_priority = application.selected[0].clone();
        higher_priority.priority = 100;
        higher_priority.rule_order = 0;
        higher_priority.item_order = 0;

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "low".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![lower_priority.clone()],
            },
            CacheSelection {
                view_id: "high".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![higher_priority.clone()],
            },
        ]);

        assert_eq!(application.effective_cache_selections.len(), 1);
        assert_eq!(application.effective_cache_selections[0].view_id, "high");
        assert_eq!(
            application.effective_cache_selections[0].selected.priority,
            100
        );

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "high".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![higher_priority],
            },
            CacheSelection {
                view_id: "low".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![lower_priority],
            },
        ]);

        assert_eq!(application.effective_cache_selections.len(), 1);
        assert_eq!(application.effective_cache_selections[0].view_id, "high");
        assert_eq!(
            application.effective_cache_selections[0].selected.priority,
            100
        );

        let mut later_rule = application.selected[0].clone();
        later_rule.priority = 100;
        later_rule.rule_order = 1;
        later_rule.item_order = 0;

        let mut earlier_rule = application.selected[0].clone();
        earlier_rule.priority = 100;
        earlier_rule.rule_order = 0;
        earlier_rule.item_order = 0;

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "later-rule".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![later_rule.clone()],
            },
            CacheSelection {
                view_id: "earlier-rule".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![earlier_rule.clone()],
            },
        ]);

        assert_eq!(
            application.effective_cache_selections[0].view_id,
            "earlier-rule"
        );

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "earlier-rule".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![earlier_rule],
            },
            CacheSelection {
                view_id: "later-rule".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![later_rule],
            },
        ]);

        assert_eq!(
            application.effective_cache_selections[0].view_id,
            "earlier-rule"
        );

        let mut later_item = application.selected[0].clone();
        later_item.priority = 100;
        later_item.rule_order = 0;
        later_item.item_order = 1;

        let mut earlier_item = application.selected[0].clone();
        earlier_item.priority = 100;
        earlier_item.rule_order = 0;
        earlier_item.item_order = 0;

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "later-item".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![later_item.clone()],
            },
            CacheSelection {
                view_id: "earlier-item".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![earlier_item.clone()],
            },
        ]);

        assert_eq!(
            application.effective_cache_selections[0].view_id,
            "earlier-item"
        );

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "earlier-item".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![earlier_item],
            },
            CacheSelection {
                view_id: "later-item".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![later_item],
            },
        ]);

        assert_eq!(
            application.effective_cache_selections[0].view_id,
            "earlier-item"
        );
        // Updating one view must preserve the other views' cache selections.
        let primary_selection = application.selected.clone();

        let mut secondary_selection = application.selected[0].clone();
        secondary_selection.path = "/media/secondary.mkv".to_string();

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "primary".to_string(),
                master_id: "test_master".to_string(),
                selected: primary_selection,
            },
            CacheSelection {
                view_id: "secondary".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![secondary_selection],
            },
        ]);

        let result = application.update_library(library.clone());

        assert_ne!(result, super::RefreshSelectionResult::MasterUnavailable);

        assert_eq!(application.cache_selections.len(), 2);
        assert!(
            application
                .cache_selections
                .iter()
                .any(|selection| selection.view_id == "primary")
        );
        assert!(
            application
                .cache_selections
                .iter()
                .any(|selection| selection.view_id == "secondary")
        );

        assert_eq!(application.effective_cache_selections.len(), 2);
        assert!(
            application
                .effective_cache_selections
                .iter()
                .any(|selection| selection.selected.path == "/media/existing.mkv")
        );
        assert!(
            application
                .effective_cache_selections
                .iter()
                .any(|selection| selection.selected.path == "/media/secondary.mkv")
        );

        // An unavailable master must leave all library and selection state intact.
        let original_library = application.library.clone();
        let original_library_debug = format!("{:?}", application.library);
        let original_selected_debug = format!("{:?}", application.selected);
        let original_cache_selections_debug = format!(
            "{:?}",
            application
                .cache_selections
                .iter()
                .map(|s| (&s.view_id, &s.master_id, &s.selected))
                .collect::<Vec<_>>()
        );
        let original_effective_selections_debug = format!(
            "{:?}",
            application
                .effective_cache_selections
                .iter()
                .map(|s| (&s.view_id, &s.master_id, &s.selected))
                .collect::<Vec<_>>()
        );
        let original_selected = application
            .selected
            .iter()
            .map(|item| (item.item_id.clone(), item.path.clone()))
            .collect::<Vec<_>>();

        let original_cache_selections = application
            .cache_selections
            .iter()
            .map(|selection| {
                (
                    selection.view_id.clone(),
                    selection.master_id.clone(),
                    selection
                        .selected
                        .iter()
                        .map(|item| (item.item_id.clone(), item.path.clone()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();

        let original_effective_selections = application
            .effective_cache_selections
            .iter()
            .map(|selection| {
                (
                    selection.view_id.clone(),
                    selection.master_id.clone(),
                    selection.selected.item_id.clone(),
                    selection.selected.path.clone(),
                )
            })
            .collect::<Vec<_>>();

        std::fs::remove_dir_all(&master_dir).unwrap();

        let replacement_library = MediaLibrary {
            items: Vec::new(),
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let result = application.update_library(replacement_library);

        assert_eq!(result, super::RefreshSelectionResult::MasterUnavailable);

        assert_eq!(
            format!("{:?}", application.library),
            original_library_debug,
            "complete library state must remain unchanged"
        );
        assert_eq!(
            format!("{:?}", application.selected),
            original_selected_debug,
            "complete selected-item state must remain unchanged"
        );
        assert_eq!(
            format!(
                "{:?}",
                application
                    .cache_selections
                    .iter()
                    .map(|s| (&s.view_id, &s.master_id, &s.selected))
                    .collect::<Vec<_>>()
            ),
            original_cache_selections_debug,
            "complete cache-selection state must remain unchanged"
        );
        assert_eq!(
            format!(
                "{:?}",
                application
                    .effective_cache_selections
                    .iter()
                    .map(|s| (&s.view_id, &s.master_id, &s.selected))
                    .collect::<Vec<_>>()
            ),
            original_effective_selections_debug,
            "complete effective-selection state must remain unchanged"
        );

        assert_eq!(
            application
                .library
                .items
                .iter()
                .map(|item| (item.id.clone(), item.path.clone()))
                .collect::<Vec<_>>(),
            original_library
                .items
                .iter()
                .map(|item| (item.id.clone(), item.path.clone()))
                .collect::<Vec<_>>(),
            "library must remain unchanged when the master is unavailable"
        );

        assert_eq!(
            application
                .selected
                .iter()
                .map(|item| (item.item_id.clone(), item.path.clone()))
                .collect::<Vec<_>>(),
            original_selected
        );

        assert_eq!(
            application
                .cache_selections
                .iter()
                .map(|selection| (
                    selection.view_id.clone(),
                    selection.master_id.clone(),
                    selection
                        .selected
                        .iter()
                        .map(|item| (item.item_id.clone(), item.path.clone()))
                        .collect::<Vec<_>>(),
                ))
                .collect::<Vec<_>>(),
            original_cache_selections
        );

        assert_eq!(
            application
                .effective_cache_selections
                .iter()
                .map(|selection| (
                    selection.view_id.clone(),
                    selection.master_id.clone(),
                    selection.selected.item_id.clone(),
                    selection.selected.path.clone(),
                ))
                .collect::<Vec<_>>(),
            original_effective_selections
        );
    }

    #[tokio::test]
    async fn repeated_cache_selection_rebuild_produces_identical_effective_set() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        for (name, contents) in [
            ("one.mkv", b"one".as_slice()),
            ("two.mkv", b"two".as_slice()),
            ("three.mkv", b"three".as_slice()),
        ] {
            std::fs::write(master_dir.join(name), contents).unwrap();
        }

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "test_view".to_string(),
            mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "pinned".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                behind: None,
                ahead: None,
                ids: Some(vec![
                    "one".to_string(),
                    "two".to_string(),
                    "three".to_string(),
                ]),
                seasons: None,
                limit_series: None,
                limit_per_series: None,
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
                    id: "one".to_string(),
                    item_type: MediaType::Movie,
                    name: "One".to_string(),
                    path: "/media/one.mkv".to_string(),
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
                    id: "two".to_string(),
                    item_type: MediaType::Movie,
                    name: "Two".to_string(),
                    path: "/media/two.mkv".to_string(),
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
                    id: "three".to_string(),
                    item_type: MediaType::Movie,
                    name: "Three".to_string(),
                    path: "/media/three.mkv".to_string(),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let mut application =
            Application::new(&config, "test_view", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 3);

        let selected = application.selected.clone();

        let make_selections = || {
            vec![CacheSelection {
                view_id: "test_view".to_string(),
                master_id: "test_master".to_string(),
                selected: selected.clone(),
            }]
        };

        let first: Vec<_> = application
            .effective_cache_selections
            .iter()
            .map(|selection| {
                (
                    selection.master_id.clone(),
                    selection.selected.path.clone(),
                    selection.selected.priority,
                    selection.selected.rule_order,
                    selection.selected.item_order,
                )
            })
            .collect();

        for _ in 0..5 {
            application.rebuild_cache_selections(make_selections());

            let current: Vec<_> = application
                .effective_cache_selections
                .iter()
                .map(|selection| {
                    (
                        selection.master_id.clone(),
                        selection.selected.path.clone(),
                        selection.selected.priority,
                        selection.selected.rule_order,
                        selection.selected.item_order,
                    )
                })
                .collect();

            assert_eq!(current, first);
        }
    }
    #[tokio::test]
    async fn cache_item_recopies_same_size_file_when_modified_time_differs() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let master_file = master_dir.join("existing.mkv");
        std::fs::write(&master_file, b"master").unwrap();

        let master_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::open(&master_file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(master_mtime))
            .unwrap();

        let cache_file = cache_dir
            .join("test_master")
            .join("media")
            .join("existing.mkv");
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached").unwrap();

        let cache_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        std::fs::File::open(&cache_file)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(cache_mtime))
            .unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![Rule {
                    name: "primary".to_string(),
                    rule_type: RuleType::Pinned,
                    priority: 100,
                    filter: Some(Filter {
                        media_type: Some("movie".to_string()),
                        title: Some("Existing".to_string()),
                        series: None,
                        title_regex: None,
                        series_regex: None,
                    }),
                    sort: None,
                    episode_sort: None,
                    series_sort: None,
                    limit: None,
                    behind: None,
                    ahead: None,
                    ids: None,
                    seasons: None,
                    limit_series: None,
                    limit_per_series: None,
                }],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "existing".to_string(),
                item_type: MediaType::Movie,
                name: "Existing".to_string(),
                path: "/media/existing.mkv".to_string(),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert(master.id.clone(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        let selection = application.effective_cache_selections[0].selected.clone();
        let cache_ranks = application.build_cache_rank_map(&application.effective_cache_selections);
        let mut current_cache_size = 6;

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        let (copied_size, _) = application
            .cache_item(
                &master,
                &selection,
                &cache_ranks,
                &mut current_cache_size,
                &io_stats,
            )
            .unwrap();

        assert_eq!(copied_size, 6);
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"master");
        assert_eq!(
            std::fs::metadata(&cache_file).unwrap().modified().unwrap(),
            master_mtime
        );

        let stats = io_stats.lock().unwrap();
        assert_eq!(stats.files_copied, 1);
        assert_eq!(stats.bytes_copied, 6);
    }
    #[tokio::test]
    async fn cache_eviction_preserves_higher_priority_content() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        let low_file = master_dir.join("low.mkv");
        let high_file = master_dir.join("high.mkv");

        std::fs::write(&low_file, b"low--content").unwrap();
        std::fs::write(&high_file, b"high-content").unwrap();

        let low_cache = cache_dir.join("test_master/media/low.mkv");
        std::fs::write(&low_cache, b"low--content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(1),
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: Some(ViewLimits {
                    maximum_size: Some("12B".to_string()),
                    maximum_file_size: None,
                    limit: Some(1),
                }),
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![
                    Rule {
                        name: "low".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 10,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("Low".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    },
                    Rule {
                        name: "high".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("High".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    },
                ],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "high".to_string(),
                    item_type: MediaType::Movie,
                    name: "High".to_string(),
                    path: "/media/high.mkv".to_string(),
                    size: Some(11),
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
                    id: "low".to_string(),
                    item_type: MediaType::Movie,
                    name: "Low".to_string(),
                    path: "/media/low.mkv".to_string(),
                    size: Some(11),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application =
            Application::new(&config, "primary", library.clone(), &master_libraries).unwrap();

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        let high_cache = cache_dir.join("test_master/media/high.mkv");

        assert!(
            high_cache.is_file(),
            "higher-priority file should be cached"
        );

        assert!(
            !low_cache.is_file(),
            "lower-priority file should have been evicted"
        );

        assert_eq!(std::fs::read(&high_cache).unwrap(), b"high-content");
    }

    #[tokio::test]
    async fn cache_population_reuses_eviction_candidates_across_incoming_files() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");
        let cached_dir = cache_dir.join("test_master/media");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&cached_dir).unwrap();

        // Two existing cache entries, neither selected by this view.
        for name in ["old_a", "old_b"] {
            std::fs::write(master_dir.join(format!("{name}.mkv")), name.as_bytes()).unwrap();
            std::fs::write(cached_dir.join(format!("{name}.mkv")), name.as_bytes()).unwrap();
        }

        // Two incoming files that must replace the existing entries.
        for name in ["incoming_a", "incoming_b"] {
            std::fs::write(master_dir.join(format!("{name}.mkv")), name.as_bytes()).unwrap();
        }

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(2),
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let make_rule = |name: &str, priority: i32| Rule {
            name: name.to_string(),
            rule_type: RuleType::Pinned,
            priority,
            filter: Some(Filter {
                media_type: Some("movie".to_string()),
                title: Some(name.to_string()),
                series: None,
                title_regex: None,
                series_regex: None,
            }),
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: None,
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![make_rule("incoming_a", 100), make_rule("incoming_b", 90)],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let make_item = |name: &str| MediaItem {
            id: name.to_string(),
            item_type: MediaType::Movie,
            name: name.to_string(),
            path: format!("/media/{name}.mkv"),
            size: Some(name.len() as u64),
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
        };

        let library = MediaLibrary {
            items: vec![
                make_item("old_a"),
                make_item("old_b"),
                make_item("incoming_a"),
                make_item("incoming_b"),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 2);

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        for name in ["incoming_a", "incoming_b"] {
            assert!(
                cached_dir.join(format!("{name}.mkv")).is_file(),
                "{name} should have been cached"
            );
        }

        for name in ["old_a", "old_b"] {
            assert!(
                !cached_dir.join(format!("{name}.mkv")).exists(),
                "{name} should have been evicted"
            );
        }

        assert_eq!(
            std::fs::read_dir(&cached_dir).unwrap().count(),
            2,
            "cache should contain exactly the two incoming files"
        );
    }

    #[tokio::test]
    async fn independent_tiers_distribute_files_by_priority() {
        use crate::io_stats::{IoStats, SharedIoStats};
        use std::fs;
        use std::path::Path;

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let primary_dir = temp_dir.path().join("primary-cache");
        let secondary_dir = temp_dir.path().join("secondary-cache");
        let primary_files = primary_dir.join("test_master").join("media");
        let secondary_files = secondary_dir.join("test_master").join("media");

        fs::create_dir_all(&master_dir).unwrap();
        fs::create_dir_all(&primary_dir).unwrap();
        fs::create_dir_all(&secondary_dir).unwrap();

        let files = [
            ("high", b"high-content".as_slice()),
            ("medium", b"medium-content".as_slice()),
            ("low", b"low-content".as_slice()),
        ];

        for (name, contents) in files {
            fs::write(master_dir.join(format!("{name}.mkv")), contents).unwrap();
        }

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://localhost:8096".to_string(),
                api_key: "test".to_string(),
                user_id: "test".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_dir.to_string_lossy().into_owned(),
            }],
        };

        let make_cache = |id: &str, path: &Path| CacheConfig {
            id: id.to_string(),
            path: path.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(1),
            }),
            placement: crate::config::CachePlacementPolicy::Independent,
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let caches = vec![
            make_cache("primary_cache", &primary_dir),
            make_cache("secondary_cache", &secondary_dir),
        ];

        let make_rule = |name: &str, priority: i32| Rule {
            name: name.to_string(),
            rule_type: RuleType::Pinned,
            priority,
            filter: Some(Filter {
                media_type: Some("movie".to_string()),
                title: Some(name.to_string()),
                series: None,
                title_regex: None,
                series_regex: None,
            }),
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: None,
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master],
            caches,
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "primary_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: Some(vec![
                    "primary_cache".to_string(),
                    "secondary_cache".to_string(),
                ]),
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![
                    make_rule("high", 100),
                    make_rule("medium", 50),
                    make_rule("low", 10),
                ],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let make_item = |name: &str, size: u64| MediaItem {
            id: name.to_string(),
            item_type: MediaType::Movie,
            name: name.to_string(),
            path: format!("/media/{name}.mkv"),
            size: Some(size),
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
        };

        let library = MediaLibrary {
            items: vec![
                make_item("high", b"high-content".len() as u64),
                make_item("medium", b"medium-content".len() as u64),
                make_item("low", b"low-content".len() as u64),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        let io_stats: SharedIoStats =
            std::sync::Arc::new(std::sync::Mutex::new(IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        assert_eq!(
            fs::read(primary_files.join("high.mkv")).unwrap(),
            b"high-content",
            "primary tier should contain the highest-priority file"
        );
        assert!(
            !primary_files.join("medium.mkv").exists(),
            "primary tier should not contain the medium-priority file"
        );
        assert!(
            !primary_files.join("low.mkv").exists(),
            "primary tier should not contain the lowest-priority file"
        );
        assert!(
            !secondary_files.join("high.mkv").exists(),
            "secondary tier should not duplicate the highest-priority file"
        );
        assert_eq!(
            fs::read(secondary_files.join("medium.mkv")).unwrap(),
            b"medium-content",
            "secondary tier should contain the next-highest-priority file"
        );
        assert!(
            !secondary_files.join("low.mkv").exists(),
            "neither tier should contain the lowest-priority file"
        );
    }

    async fn run_cache_placement_test(independent: bool, allow_duplicates: bool) {
        use crate::app::EffectiveCacheSelection;
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let primary_dir = temp_dir.path().join("primary-cache");
        let secondary_dir = temp_dir.path().join("secondary-cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(primary_dir.join("test_master")).unwrap();
        std::fs::create_dir_all(secondary_dir.join("test_master")).unwrap();

        std::fs::write(master_dir.join("movie.mkv"), b"movie-content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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

        let primary_cache = CacheConfig {
            id: "primary_cache".to_string(),
            path: primary_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: if independent {
                    None
                } else {
                    Some("1B".to_string())
                },
                limit: None,
            }),
            placement: if independent {
                crate::config::CachePlacementPolicy::Independent
            } else {
                crate::config::CachePlacementPolicy::Fallback
            },
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let secondary_cache = CacheConfig {
            id: "secondary_cache".to_string(),
            path: secondary_dir.to_string_lossy().into_owned(),
            limits: None,
            placement: if independent {
                crate::config::CachePlacementPolicy::Independent
            } else {
                crate::config::CachePlacementPolicy::Fallback
            },
            allow_duplicates,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![primary_cache, secondary_cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "primary_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: Some(vec![
                    "primary_cache".to_string(),
                    "secondary_cache".to_string(),
                ]),
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![Rule {
                    name: "pinned_movie".to_string(),
                    rule_type: RuleType::Pinned,
                    priority: 100,
                    filter: Some(Filter {
                        media_type: Some("movie".to_string()),
                        title: Some("Fallback Movie".to_string()),
                        series: None,
                        title_regex: None,
                        series_regex: None,
                    }),
                    sort: None,
                    episode_sort: None,
                    series_sort: None,
                    limit: None,
                    behind: None,
                    ahead: None,
                    ids: None,
                    seasons: None,
                    limit_series: None,
                    limit_per_series: None,
                }],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: true,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "fallback-movie".to_string(),
                item_type: MediaType::Movie,
                name: "Fallback Movie".to_string(),
                path: "/media/movie.mkv".to_string(),
                size: Some(12),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application =
            Application::new(&config, "primary", library.clone(), &master_libraries).unwrap();

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        let primary_selections: Vec<EffectiveCacheSelection> = application
            .selected
            .iter()
            .cloned()
            .map(|selected| EffectiveCacheSelection {
                view_id: "primary".to_string(),
                master_id: "test_master".to_string(),
                selected,
            })
            .collect();

        application
            .populate_cache_tier_with_inventory(
                "primary_cache",
                &primary_selections,
                &io_stats,
                None,
            )
            .unwrap();

        let shared_inventory =
            crate::cache_shared::build_shared_cache_inventory(&config, &[]).unwrap();

        let mut secondary_config = config.clone();
        secondary_config.views[0].cache = "secondary_cache".to_string();
        secondary_config.views[0].cache_tiers = Some(vec!["secondary_cache".to_string()]);

        let secondary_application =
            Application::new(&secondary_config, "primary", library, &master_libraries).unwrap();

        let secondary_selections: Vec<EffectiveCacheSelection> = secondary_application
            .selected
            .iter()
            .cloned()
            .map(|selected| EffectiveCacheSelection {
                view_id: "primary".to_string(),
                master_id: "test_master".to_string(),
                selected,
            })
            .collect();

        secondary_application
            .populate_cache_tier_with_inventory(
                "secondary_cache",
                &secondary_selections,
                &io_stats,
                Some(&shared_inventory),
            )
            .unwrap();

        let primary_file = primary_dir
            .join("test_master")
            .join("media")
            .join("movie.mkv");
        let secondary_file = secondary_dir
            .join("test_master")
            .join("media")
            .join("movie.mkv");

        if independent {
            assert!(
                primary_file.is_file(),
                "primary tier should accept the file"
            );

            assert_eq!(
                secondary_file.is_file(),
                allow_duplicates,
                "secondary placement should follow allow_duplicates"
            );

            assert_eq!(std::fs::read(&primary_file).unwrap(), b"movie-content");

            if allow_duplicates {
                assert_eq!(std::fs::read(&secondary_file).unwrap(), b"movie-content");
            }
        } else {
            assert!(
                !primary_file.is_file(),
                "primary tier should reject the file due to its size limit"
            );
            assert!(
                secondary_file.is_file(),
                "secondary tier should accept the file after primary rejection"
            );
            assert_eq!(std::fs::read(&secondary_file).unwrap(), b"movie-content");
        }
    }

    #[tokio::test]
    async fn single_application_fallback_population_depends_on_tier_order() {
        async fn run(reverse_order: bool) -> bool {
            use std::sync::{Arc, Mutex};

            let temp_dir = tempfile::tempdir().unwrap();
            let master_dir = temp_dir.path().join("master");
            let cache_a_dir = temp_dir.path().join("cache-a");
            let cache_b_dir = temp_dir.path().join("cache-b");

            std::fs::create_dir_all(&master_dir).unwrap();
            std::fs::create_dir_all(cache_a_dir.join("test_master/media")).unwrap();
            std::fs::create_dir_all(cache_b_dir.join("test_master")).unwrap();
            std::fs::write(master_dir.join("movie.mkv"), b"movie-content").unwrap();

            // Simulate a file already stored in physical cache A.
            let cached_a = cache_a_dir.join("test_master/media/movie.mkv");
            std::fs::write(&cached_a, b"movie-content").unwrap();

            let master = MasterConfig {
                exclude: Vec::new(),
                availability: Default::default(),
                id: "test_master".to_string(),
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

            let cache_a = CacheConfig {
                id: "cache_a".to_string(),
                path: cache_a_dir.to_string_lossy().into_owned(),
                limits: None,
                placement: crate::config::CachePlacementPolicy::Fallback,
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            };

            let cache_b = CacheConfig {
                id: "cache_b".to_string(),
                path: cache_b_dir.to_string_lossy().into_owned(),
                limits: None,
                placement: crate::config::CachePlacementPolicy::Fallback,
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            };

            let tier_order = if reverse_order {
                vec!["cache_b".to_string(), "cache_a".to_string()]
            } else {
                vec!["cache_a".to_string(), "cache_b".to_string()]
            };

            let config = Config {
                availability: Default::default(),
                access: crate::config::AccessPolicy::default(),
                masters: vec![master],
                caches: vec![cache_a, cache_b],
                cache_order: Some(tier_order.clone()),
                views: vec![ViewConfig {
                    id: "test_view".to_string(),
                    mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
                    master: "test_master".to_string(),
                    cache: tier_order[0].clone(),
                    access: None,
                    namespace: Default::default(),
                    cache_tiers: Some(tier_order),
                    selection_from: None,
                    limits: None,
                    uid: 1000,
                    gid: 1000,
                    playback_gate: PlaybackGateConfig::default(),
                    rules: vec![Rule {
                        name: "pinned_movie".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("Fallback Movie".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    }],
                }],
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
                library_snapshots: LibrarySnapshotConfig::default(),
                library_retry: Default::default(),
                metrics: Default::default(),
                share_cached_files_across_views: false,
            };

            let library = MediaLibrary {
                items: vec![MediaItem {
                    id: "fallback-movie".to_string(),
                    item_type: MediaType::Movie,
                    name: "Fallback Movie".to_string(),
                    path: "/media/movie.mkv".to_string(),
                    size: Some(12),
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

            let mut master_libraries = std::collections::HashMap::new();
            master_libraries.insert("test_master".to_string(), library.clone());

            let application =
                Application::new(&config, "test_view", library, &master_libraries).unwrap();

            let selections: Vec<crate::app::EffectiveCacheSelection> = application
                .selected
                .iter()
                .cloned()
                .map(|selected| crate::app::EffectiveCacheSelection {
                    view_id: "test_view".to_string(),
                    master_id: "test_master".to_string(),
                    selected,
                })
                .collect();

            let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

            // Deliberately populate the same physical cache B in both runs.
            // No shared inventory: this isolates the tier-order check.
            application
                .populate_cache_tier_with_inventory("cache_b", &selections, &io_stats, None)
                .unwrap();

            cache_b_dir.join("test_master/media/movie.mkv").is_file()
        }

        let a_then_b = run(false).await;
        let b_then_a = run(true).await;

        assert!(
            !a_then_b,
            "A → B should skip B because the file exists in the earlier fallback tier A"
        );
        assert!(
            b_then_a,
            "B → A should allow B to populate because B is the first tier"
        );
        assert_ne!(
            a_then_b, b_then_a,
            "the same physical cache should not silently depend on which tier order its Application uses"
        );
    }

    #[tokio::test]
    async fn populate_cache_falls_back_to_secondary_tier_when_primary_rejects_file() {
        run_cache_placement_test(false, false).await;
    }

    #[tokio::test]
    async fn independent_placement_skips_duplicate_when_disabled() {
        run_cache_placement_test(true, false).await;
    }

    #[tokio::test]
    async fn independent_placement_allows_duplicate_when_enabled() {
        run_cache_placement_test(true, true).await;
    }

    #[tokio::test]
    async fn cache_eviction_preserves_equal_priority_content() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        let existing_file = master_dir.join("existing.mkv");
        let incoming_file = master_dir.join("incoming.mkv");

        std::fs::write(&existing_file, b"existing-content").unwrap();
        std::fs::write(&incoming_file, b"incoming-content").unwrap();

        let existing_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("existing.mkv");
        std::fs::write(&existing_cache, b"existing-content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(1),
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![
                    Rule {
                        name: "existing".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("Existing".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    },
                    Rule {
                        name: "incoming".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("Incoming".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    },
                ],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "existing".to_string(),
                    item_type: MediaType::Movie,
                    name: "Existing".to_string(),
                    path: "/media/existing.mkv".to_string(),
                    size: Some(16),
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
                    id: "incoming".to_string(),
                    item_type: MediaType::Movie,
                    name: "Incoming".to_string(),
                    path: "/media/incoming.mkv".to_string(),
                    size: Some(16),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 2);

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        let incoming_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("incoming.mkv");

        assert!(
            existing_cache.is_file(),
            "existing equal-priority content must be preserved"
        );

        assert_eq!(std::fs::read(&existing_cache).unwrap(), b"existing-content");

        assert!(
            !incoming_cache.is_file(),
            "incoming content must not displace equal-priority cached content"
        );
    }

    #[tokio::test]
    async fn zero_file_limit_rejects_population_then_maintenance_clears_cache() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");
        let secondary_cache_dir = temp_dir.path().join("secondary-cache");
        let master_cache_dir = cache_dir.join("test_master").join("media");
        let secondary_master_cache_dir = secondary_cache_dir.join("test_master").join("media");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&master_cache_dir).unwrap();
        std::fs::create_dir_all(&secondary_master_cache_dir).unwrap();

        let secondary_existing = secondary_master_cache_dir.join("secondary-existing.mkv");
        std::fs::write(&secondary_existing, b"secondary").unwrap();

        std::fs::write(master_dir.join("incoming.mkv"), b"incoming").unwrap();

        let existing_cache = master_cache_dir.join("existing.mkv");
        std::fs::write(&existing_cache, b"existing").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(0),
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let secondary_cache = CacheConfig {
            id: "secondary_cache".to_string(),
            path: secondary_cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(0),
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache, secondary_cache.clone()],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: Some(vec![
                    "test_cache".to_string(),
                    "secondary_cache".to_string(),
                ]),
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![Rule {
                    name: "incoming".to_string(),
                    rule_type: RuleType::Pinned,
                    priority: 100,
                    filter: Some(Filter {
                        media_type: Some("movie".to_string()),
                        title: Some("Incoming".to_string()),
                        series: None,
                        title_regex: None,
                        series_regex: None,
                    }),
                    sort: None,
                    episode_sort: None,
                    series_sort: None,
                    limit: None,
                    behind: None,
                    ahead: None,
                    ids: None,
                    seasons: None,
                    limit_series: None,
                    limit_per_series: None,
                }],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "incoming".to_string(),
                item_type: MediaType::Movie,
                name: "Incoming".to_string(),
                path: "/media/incoming.mkv".to_string(),
                size: Some(8),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        assert_eq!(
            application.selected.len(),
            1,
            "the Incoming rule must select exactly one file"
        );

        // Population must reject a new file without evicting existing content.
        application.populate_cache_once(&io_stats).unwrap();

        assert!(existing_cache.is_file());
        assert_eq!(std::fs::read(&existing_cache).unwrap(), b"existing");
        assert!(
            !master_cache_dir.join("incoming.mkv").exists(),
            "the incoming file must not be cached"
        );

        // Maintenance enforces the configured zero-file limit.
        let (removed_count, _) = application.maintain_cache().unwrap();

        assert_eq!(removed_count, 1);
        assert!(
            !existing_cache.exists(),
            "maintenance must remove existing files when the limit is zero"
        );
        assert_eq!(application.cache_store.file_count().unwrap(), 0);

        let secondary_tier = application
            .cache_tiers
            .iter()
            .find(|tier| tier.config.id == "secondary_cache")
            .unwrap();

        let (secondary_removed, _) = application
            .maintain_cache_for(&secondary_cache, &secondary_tier.store, &[&application])
            .unwrap();

        assert_eq!(secondary_removed, 1);
        assert!(!secondary_existing.exists());
        assert_eq!(secondary_tier.store.file_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn shared_cache_eviction_uses_effective_selection_priority_across_views() {
        use crate::selection::SelectedMedia;
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        std::fs::write(master_dir.join("low.mkv"), b"low-content").unwrap();
        std::fs::write(master_dir.join("high.mkv"), b"high-content").unwrap();

        let low_cache = cache_dir.join("test_master/media/low.mkv");
        std::fs::write(&low_cache, b"low-content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: Some("20B".to_string()),
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "primary".to_string(),
            mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![],
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master],
            caches: vec![cache.clone()],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "low".to_string(),
                    item_type: MediaType::Movie,
                    name: "Low".to_string(),
                    path: "/media/low.mkv".to_string(),
                    size: Some(11),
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
                    id: "high".to_string(),
                    item_type: MediaType::Movie,
                    name: "High".to_string(),
                    path: "/media/high.mkv".to_string(),
                    size: Some(12),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let mut application =
            Application::new(&config, "primary", library.clone(), &master_libraries).unwrap();

        let low = SelectedMedia {
            item_id: "low".to_string(),
            path: "/media/low.mkv".to_string(),
            item_type: MediaType::Movie,
            priority: 10,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["low-view".to_string()],
        };

        let high = SelectedMedia {
            item_id: "high".to_string(),
            path: "/media/high.mkv".to_string(),
            item_type: MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["high-view".to_string()],
        };

        application.rebuild_cache_selections(vec![
            CacheSelection {
                view_id: "low-view".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![low.clone()],
            },
            CacheSelection {
                view_id: "high-view".to_string(),
                master_id: "test_master".to_string(),
                selected: vec![high.clone()],
            },
        ]);

        assert_eq!(application.effective_cache_selections.len(), 2);

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        let high_cache = cache_dir.join("test_master/media/high.mkv");

        assert!(
            high_cache.is_file(),
            "higher priority selection from shared cache views must win"
        );

        assert!(
            !low_cache.is_file(),
            "lower priority selection must be evicted"
        );

        // Test maintenance separately from population: restore both files,
        // then give each application its own selection and combine their ranks.
        std::fs::write(&low_cache, b"low-content").unwrap();

        let mut high_application =
            Application::new(&config, "primary", library.clone(), &master_libraries).unwrap();

        application.rebuild_cache_selections(vec![CacheSelection {
            view_id: "low-view".to_string(),
            master_id: "test_master".to_string(),
            selected: vec![low],
        }]);

        high_application.rebuild_cache_selections(vec![CacheSelection {
            view_id: "high-view".to_string(),
            master_id: "test_master".to_string(),
            selected: vec![high],
        }]);

        assert!(low_cache.is_file());
        assert!(high_cache.is_file());

        let (removed, _) = application
            .maintain_cache_for(
                &cache,
                &application.cache_store,
                &[&application, &high_application],
            )
            .unwrap();

        assert_eq!(removed, 1, "maintenance should evict one file");
        assert!(
            !low_cache.exists(),
            "maintenance must evict the lower-priority file across applications"
        );
        assert!(
            high_cache.is_file(),
            "maintenance must preserve the higher-priority file across applications"
        );
    }
    #[tokio::test]
    async fn cache_replacement_accounts_for_existing_file_size() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        // Existing cached file is 20 bytes, but the master replacement is
        // 25 bytes. The cache also contains 20 bytes of unrelated content.
        std::fs::write(
            master_dir.join("existing.mkv"),
            b"1234567890123456789012345",
        )
        .unwrap();
        std::fs::write(master_dir.join("other.mkv"), b"12345678901234567890").unwrap();

        let existing_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("existing.mkv");
        let other_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("other.mkv");

        std::fs::write(&existing_cache, b"12345678901234567890").unwrap();
        std::fs::write(&other_cache, b"09876543210987654321").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: Some("50B".to_string()),
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(2),
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![Rule {
                    name: "existing".to_string(),
                    rule_type: RuleType::Pinned,
                    priority: 100,
                    filter: Some(Filter {
                        media_type: Some("movie".to_string()),
                        title: Some("Existing".to_string()),
                        series: None,
                        title_regex: None,
                        series_regex: None,
                    }),
                    sort: None,
                    episode_sort: None,
                    series_sort: None,
                    limit: None,
                    behind: None,
                    ahead: None,
                    ids: None,
                    seasons: None,
                    limit_series: None,
                    limit_per_series: None,
                }],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "existing".to_string(),
                item_type: MediaType::Movie,
                name: "Existing".to_string(),
                path: "/media/existing.mkv".to_string(),
                size: Some(25),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        // The physical cache is 40 bytes. Replacing the existing 20-byte
        // file with a 25-byte file should require only 5 additional bytes,
        // so the unrelated cached file must remain.
        let mut current_cache_size = 40;

        let selected = application.selected[0].clone();
        let cache_ranks = application.build_cache_rank_map(&application.effective_cache_selections);

        let result = application.cache_item(
            &master,
            &selected,
            &cache_ranks,
            &mut current_cache_size,
            &io_stats,
        );

        assert!(
            result.is_ok(),
            "replacement should fit after accounting for existing cached file"
        );

        assert_eq!(
            std::fs::read(&existing_cache).unwrap(),
            b"1234567890123456789012345"
        );

        assert_eq!(
            std::fs::read(&other_cache).unwrap(),
            b"09876543210987654321"
        );

        assert_eq!(
            std::fs::read(&other_cache).unwrap(),
            b"09876543210987654321"
        );

        assert_eq!(current_cache_size, 45);
    }
    #[tokio::test]
    async fn cache_item_rejects_file_above_cache_size_limit() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        let existing_file = master_dir.join("existing.mkv");
        let oversized_file = master_dir.join("oversized.mkv");

        std::fs::write(&existing_file, b"existing").unwrap();
        std::fs::write(&oversized_file, b"oversized-file").unwrap();

        let existing_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("existing.mkv");
        std::fs::write(&existing_cache, b"existing").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: Some("10B".to_string()),
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![
                    Rule {
                        name: "existing".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("Existing".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    },
                    Rule {
                        name: "oversized".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: Some(Filter {
                            media_type: Some("movie".to_string()),
                            title: Some("Oversized".to_string()),
                            series: None,
                            title_regex: None,
                            series_regex: None,
                        }),
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: None,
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    },
                ],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "existing".to_string(),
                    item_type: MediaType::Movie,
                    name: "Existing".to_string(),
                    path: "/media/existing.mkv".to_string(),
                    size: Some(8),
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
                    id: "oversized".to_string(),
                    item_type: MediaType::Movie,
                    name: "Oversized".to_string(),
                    path: "/media/oversized.mkv".to_string(),
                    size: Some(13),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 2);

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        let oversized_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("oversized.mkv");

        assert!(
            existing_cache.is_file(),
            "existing valid cache content must remain"
        );

        assert_eq!(std::fs::read(&existing_cache).unwrap(), b"existing");

        assert!(
            !oversized_cache.is_file(),
            "file above maximum_file_size must not be cached"
        );

        let stats = io_stats.lock().unwrap();

        assert_eq!(stats.files_copied, 0);
        assert_eq!(stats.bytes_copied, 0);
    }
    #[tokio::test]
    async fn cache_item_fails_when_master_is_unavailable_and_preserves_existing_cache() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let master_file = master_dir.join("existing.mkv");
        std::fs::write(&master_file, b"master").unwrap();

        let cache_file = cache_dir
            .join("test_master")
            .join("media")
            .join("existing.mkv");
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![Rule {
                    name: "primary".to_string(),
                    rule_type: RuleType::Pinned,
                    priority: 100,
                    filter: Some(Filter {
                        media_type: Some("movie".to_string()),
                        title: Some("Existing".to_string()),
                        series: None,
                        title_regex: None,
                        series_regex: None,
                    }),
                    sort: None,
                    episode_sort: None,
                    series_sort: None,
                    limit: None,
                    behind: None,
                    ahead: None,
                    ids: None,
                    seasons: None,
                    limit_series: None,
                    limit_per_series: None,
                }],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "existing".to_string(),
                item_type: MediaType::Movie,
                name: "Existing".to_string(),
                path: "/media/existing.mkv".to_string(),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert(master.id.clone(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        let selection = application.effective_cache_selections[0].selected.clone();
        let cache_ranks = application.build_cache_rank_map(&application.effective_cache_selections);
        let mut current_cache_size = 6;

        let unavailable_master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: master.id.clone(),
            master_type: master.master_type.clone(),
            jellyfin: master.jellyfin.clone(),
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: temp_dir
                    .path()
                    .join("master-no-longer-available")
                    .to_string_lossy()
                    .into_owned(),
            }],
        };

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        let result = application.cache_item(
            &unavailable_master,
            &selection,
            &cache_ranks,
            &mut current_cache_size,
            &io_stats,
        );

        assert!(result.is_err());

        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached");

        let stats = io_stats.lock().unwrap();
        assert_eq!(stats.files_copied, 0);
        assert_eq!(stats.bytes_copied, 0);
    }

    #[tokio::test]
    async fn cache_reconciliation_preserves_selected_cache_when_master_is_unavailable() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        let master_file = master_dir.join("movie.mkv");
        let cache_file = cache_dir
            .join("test_master")
            .join("media")
            .join("movie.mkv");

        std::fs::write(&master_file, b"master-content").unwrap();
        std::fs::write(&cache_file, b"cached-content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: temp_dir
                    .path()
                    .join("master")
                    .to_string_lossy()
                    .into_owned(),
            }],
        };

        let cache = CacheConfig {
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "test_view".to_string(),
            mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "pinned".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                behind: None,
                ahead: None,
                ids: Some(vec!["movie".to_string()]),
                seasons: None,
                limit_series: None,
                limit_per_series: None,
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
            items: vec![MediaItem {
                id: "movie".to_string(),
                item_type: MediaType::Movie,
                name: "Movie".to_string(),
                path: "/media/movie.mkv".to_string(),
                size: Some(14),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let application =
            Application::new(&config, "test_view", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 1);
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached-content");

        // Simulate the master disappearing after selection has succeeded.
        std::fs::remove_file(&master_file).unwrap();

        let removed = application.remove_stale_cache_files().unwrap();
        assert_eq!(removed, 0);

        assert!(
            cache_file.is_file(),
            "selected cached content must survive master unavailability"
        );

        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached-content");

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        // Population cannot refresh the file without the master, but it must
        // not destroy the existing cached copy.
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached-content");

        let stats = io_stats.lock().unwrap();

        assert_eq!(stats.files_copied, 0);
        assert_eq!(stats.bytes_copied, 0);
    }
    #[tokio::test]
    async fn cache_reconciliation_refreshes_cache_when_master_returns() {
        let temp_dir = tempfile::tempdir().unwrap();

        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        let master_file = master_dir.join("movie.mkv");
        let cache_file = cache_dir
            .join("test_master")
            .join("media")
            .join("movie.mkv");

        std::fs::write(&master_file, b"master-content").unwrap();
        std::fs::write(&cache_file, b"cached-content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: temp_dir
                    .path()
                    .join("master")
                    .to_string_lossy()
                    .into_owned(),
            }],
        };

        let cache = CacheConfig {
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let view = ViewConfig {
            id: "test_view".to_string(),
            mount: temp_dir.path().join("mount").to_string_lossy().into_owned(),
            master: "test_master".to_string(),
            cache: "test_cache".to_string(),
            access: None,
            namespace: Default::default(),
            cache_tiers: None,
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![Rule {
                name: "pinned".to_string(),
                rule_type: RuleType::Pinned,
                priority: 100,
                filter: None,
                sort: None,
                episode_sort: None,
                series_sort: None,
                limit: None,
                behind: None,
                ahead: None,
                ids: Some(vec!["movie".to_string()]),
                seasons: None,
                limit_series: None,
                limit_per_series: None,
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
            items: vec![MediaItem {
                id: "movie".to_string(),
                item_type: MediaType::Movie,
                name: "Movie".to_string(),
                path: "/media/movie.mkv".to_string(),
                size: Some(14),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("test_master".to_string(), library.clone());

        let mut application =
            Application::new(&config, "test_view", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 1);

        // The cache initially contains older content.
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached-content");

        // ---------------------------------------------------------
        // Master disappears.
        // ---------------------------------------------------------

        std::fs::remove_file(&master_file).unwrap();

        let removed = application.remove_stale_cache_files().unwrap();
        assert_eq!(removed, 0);

        // The selected cache entry must survive master unavailability.
        assert!(
            cache_file.is_file(),
            "selected cached content must survive master unavailability"
        );

        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached-content");

        let unavailable_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&unavailable_stats).unwrap();

        // Population cannot refresh without the master, but must preserve
        // the existing cached copy.
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"cached-content");

        {
            let stats = unavailable_stats.lock().unwrap();

            assert_eq!(stats.files_copied, 0);
            assert_eq!(stats.bytes_copied, 0);
        }

        // ---------------------------------------------------------
        // Master returns with changed content.
        // ---------------------------------------------------------

        std::fs::write(&master_file, b"new-master-content").unwrap();

        let recovery_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        // Rebuild the effective cache selection, matching the normal
        // refresh path before stale-file removal and population.
        application.rebuild_cache_selections(vec![CacheSelection {
            view_id: "test_view".to_string(),
            master_id: "test_master".to_string(),
            selected: application.selected.clone(),
        }]);

        let removed = application.remove_stale_cache_files().unwrap();
        assert_eq!(removed, 0);

        application.populate_cache_once(&recovery_stats).unwrap();

        // The returned master must replace the old cached content.
        assert_eq!(std::fs::read(&cache_file).unwrap(), b"new-master-content");

        let stats = recovery_stats.lock().unwrap();

        assert_eq!(stats.files_copied, 1);
        assert_eq!(stats.bytes_copied, b"new-master-content".len() as u64);
    }
    #[tokio::test]
    async fn cache_reconciliation_removes_unselected_and_populates_selected() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();
        let master_dir = temp_dir.path().join("master");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master").join("media")).unwrap();

        std::fs::write(master_dir.join("selected.mkv"), b"selected").unwrap();
        std::fs::write(master_dir.join("removed.mkv"), b"removed").unwrap();

        let removed_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("removed.mkv");
        std::fs::write(&removed_cache, b"removed").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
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
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage:
                crate::config::ReconciliationDeletionLimit::Disabled,
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master.clone()],
            caches: vec![cache],
            views: vec![ViewConfig {
                id: "primary".to_string(),
                mount: temp_dir
                    .path()
                    .join("mount-primary")
                    .to_string_lossy()
                    .into_owned(),
                master: "test_master".to_string(),
                cache: "test_cache".to_string(),
                access: None,
                namespace: Default::default(),
                cache_tiers: None,
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![Rule {
                    name: "primary".to_string(),
                    rule_type: RuleType::Pinned,
                    priority: 100,
                    filter: Some(Filter {
                        media_type: Some("movie".to_string()),
                        title: Some("Selected".to_string()),
                        series: None,
                        title_regex: None,
                        series_regex: None,
                    }),
                    sort: None,
                    episode_sort: None,
                    series_sort: None,
                    limit: None,
                    behind: None,
                    ahead: None,
                    ids: None,
                    seasons: None,
                    limit_series: None,
                    limit_per_series: None,
                }],
            }],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "selected".to_string(),
                    item_type: MediaType::Movie,
                    name: "Selected".to_string(),
                    path: "/media/selected.mkv".to_string(),
                    size: Some(8),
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
                    id: "removed".to_string(),
                    item_type: MediaType::Movie,
                    name: "Removed".to_string(),
                    path: "/media/removed.mkv".to_string(),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert(master.id.clone(), library.clone());

        let application = Application::new(&config, "primary", library, &master_libraries).unwrap();

        assert_eq!(application.selected.len(), 1);
        assert_eq!(application.selected[0].item_id, "selected");

        let removed = application.remove_stale_cache_files().unwrap();
        assert_eq!(removed, 1);
        assert!(!removed_cache.exists());

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        let selected_cache = cache_dir
            .join("test_master")
            .join("media")
            .join("selected.mkv");

        assert!(selected_cache.is_file());
        assert_eq!(std::fs::read(&selected_cache).unwrap(), b"selected");

        let stats = io_stats.lock().unwrap();
        assert_eq!(stats.files_copied, 1);
        assert_eq!(stats.bytes_copied, 8);
    }

    #[tokio::test]
    async fn shared_cache_keeps_identical_paths_separate_across_masters() {
        use std::sync::{Arc, Mutex};

        let temp_dir = tempfile::tempdir().unwrap();

        let master_a_dir = temp_dir.path().join("master-a");
        let master_b_dir = temp_dir.path().join("master-b");
        let cache_dir = temp_dir.path().join("cache");

        std::fs::create_dir_all(&master_a_dir).unwrap();
        std::fs::create_dir_all(&master_b_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        std::fs::write(master_a_dir.join("movie.mkv"), b"master-a-content").unwrap();

        std::fs::write(master_b_dir.join("movie.mkv"), b"master-b-content").unwrap();

        let master_a = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master_a".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: master_a_dir.to_string_lossy().into_owned(),
            }],
        };

        let master_b = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master_b".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: master_b_dir.to_string_lossy().into_owned(),
            }],
        };

        let cache = CacheConfig {
            id: "shared_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let config = Config {
            availability: Default::default(),
            access: crate::config::AccessPolicy::default(),
            masters: vec![master_a.clone(), master_b.clone()],
            caches: vec![cache],
            views: vec![
                ViewConfig {
                    id: "view_a".to_string(),
                    mount: temp_dir
                        .path()
                        .join("mount-a")
                        .to_string_lossy()
                        .into_owned(),
                    master: "master_a".to_string(),
                    cache: "shared_cache".to_string(),
                    access: None,
                    namespace: Default::default(),
                    cache_tiers: None,
                    selection_from: None,
                    limits: None,
                    uid: 1000,
                    gid: 1000,
                    playback_gate: PlaybackGateConfig::default(),
                    rules: vec![Rule {
                        name: "movie-a".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: None,
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: Some(vec!["movie-a".to_string()]),
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    }],
                },
                ViewConfig {
                    id: "view_b".to_string(),
                    mount: temp_dir
                        .path()
                        .join("mount-b")
                        .to_string_lossy()
                        .into_owned(),
                    master: "master_b".to_string(),
                    cache: "shared_cache".to_string(),
                    access: None,
                    namespace: Default::default(),
                    cache_tiers: None,
                    selection_from: None,
                    limits: None,
                    uid: 1000,
                    gid: 1000,
                    playback_gate: PlaybackGateConfig::default(),
                    rules: vec![Rule {
                        name: "movie-b".to_string(),
                        rule_type: RuleType::Pinned,
                        priority: 100,
                        filter: None,
                        sort: None,
                        episode_sort: None,
                        series_sort: None,
                        limit: None,
                        behind: None,
                        ahead: None,
                        ids: Some(vec!["movie-b".to_string()]),
                        seasons: None,
                        limit_series: None,
                        limit_per_series: None,
                    }],
                },
            ],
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
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let library_a = MediaLibrary {
            items: vec![MediaItem {
                id: "movie-a".to_string(),
                item_type: MediaType::Movie,
                name: "Movie A".to_string(),
                path: "/media/movie.mkv".to_string(),
                size: Some(16),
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

        let library_b = MediaLibrary {
            items: vec![MediaItem {
                id: "movie-b".to_string(),
                item_type: MediaType::Movie,
                name: "Movie B".to_string(),
                path: "/media/movie.mkv".to_string(),
                size: Some(16),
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

        let mut master_libraries = std::collections::HashMap::new();
        master_libraries.insert("master_a".to_string(), library_a.clone());
        master_libraries.insert("master_b".to_string(), library_b.clone());

        let application =
            Application::new(&config, "view_a", library_a, &master_libraries).unwrap();

        assert_eq!(application.cache_selections.len(), 2);
        assert_eq!(application.effective_cache_selections.len(), 2);

        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        application.populate_cache_once(&io_stats).unwrap();

        let cache_a = cache_dir.join("master_a").join("media").join("movie.mkv");
        let cache_b = cache_dir.join("master_b").join("media").join("movie.mkv");

        assert!(cache_a.is_file());
        assert!(cache_b.is_file());

        assert_eq!(std::fs::read(cache_a).unwrap(), b"master-a-content");

        assert_eq!(std::fs::read(cache_b).unwrap(), b"master-b-content");
    }

    #[test]
    fn reconciliation_unresolved_selection_aborts_without_deleting_files() {
        use crate::config::ReconciliationDeletionLimit::Disabled;

        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");
        let cached_file = cache_dir
            .join("test_master")
            .join("media")
            .join("movie.mkv");
        std::fs::create_dir_all(cached_file.parent().unwrap()).unwrap();
        std::fs::write(&cached_file, b"cached-content").unwrap();

        let config = crate::config::CacheConfig {
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Disabled,
            role: Default::default(),
            staging: None,
        };
        let store = crate::cache::CacheStore::new(&config);
        let tier = super::CacheTier::new(config.clone(), store.clone()).unwrap();

        let masters = std::collections::HashMap::new();
        let operations = super::CacheOperations {
            masters: &masters,
            cache_tiers: std::slice::from_ref(&tier),
        };
        let selections = vec![super::EffectiveCacheSelection {
            view_id: "test_view".to_string(),
            master_id: "missing_master".to_string(),
            selected: crate::selection::SelectedMedia {
                item_id: "movie".to_string(),
                path: "/media/movie.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 0,
                rule_order: 0,
                item_order: 0,
                selected_by: Vec::new(),
            },
        }];

        let error = operations
            .remove_stale_cache_files_from_store_with_inventory_and_force(
                &config,
                &store,
                &selections,
                None,
                false,
            )
            .expect_err("an unresolved selected master must abort reconciliation");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read(&cached_file).unwrap(),
            b"cached-content",
            "cached content must remain untouched when selection resolution fails"
        );
    }

    #[test]
    fn reconciliation_global_preflight_preserves_earlier_tier_when_later_tier_fails() {
        use crate::config::ReconciliationDeletionLimit::{Disabled, Percentage};

        let temp_dir = tempfile::tempdir().unwrap();

        let first_config = crate::config::CacheConfig {
            id: "first_cache".to_string(),
            path: temp_dir.path().join("first").to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Disabled,
            role: Default::default(),
            staging: None,
        };
        let second_config = crate::config::CacheConfig {
            id: "second_cache".to_string(),
            path: temp_dir
                .path()
                .join("second")
                .to_string_lossy()
                .into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Percentage(50),
            role: Default::default(),
            staging: None,
        };

        let first_store = crate::cache::CacheStore::new(&first_config);
        let second_store = crate::cache::CacheStore::new(&second_config);

        let first_file = first_store.path.join("test_master/media/stale.mkv");
        let second_file = second_store.path.join("test_master/media/stale.mkv");

        std::fs::create_dir_all(first_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(second_file.parent().unwrap()).unwrap();
        std::fs::write(&first_file, b"first-cache-content").unwrap();
        std::fs::write(&second_file, b"second-cache-content").unwrap();

        let first_tier = super::CacheTier::new(first_config.clone(), first_store.clone()).unwrap();
        let second_tier =
            super::CacheTier::new(second_config.clone(), second_store.clone()).unwrap();

        let masters = std::collections::HashMap::new();
        let first_operations = super::CacheOperations {
            masters: &masters,
            cache_tiers: std::slice::from_ref(&first_tier),
        };
        let second_operations = super::CacheOperations {
            masters: &masters,
            cache_tiers: std::slice::from_ref(&second_tier),
        };

        // Simulate the handler's preparation phase: retain the first plan,
        // then abort when the second tier fails its deletion limit.
        let first_candidates = first_operations
            .prepare_stale_cache_reconciliation(&first_config, &first_store, &[], None, false)
            .expect("first tier should pass preflight");

        assert_eq!(first_candidates.len(), 1);
        assert!(first_file.is_file(), "preparation must not evict files");

        let second_error = second_operations
            .prepare_stale_cache_reconciliation(&second_config, &second_store, &[], None, false)
            .expect_err("second tier should exceed its 50% limit");

        assert_eq!(second_error.kind(), std::io::ErrorKind::PermissionDenied);

        // The handler must return here without executing first_candidates.
        assert!(
            first_file.is_file(),
            "an earlier tier must remain untouched when a later tier fails preflight"
        );
        assert!(second_file.is_file());
    }

    #[test]
    fn reconciliation_limit_refusal_does_not_partially_delete_files() {
        use crate::config::ReconciliationDeletionLimit::Percentage;

        let temp_dir = tempfile::tempdir().unwrap();
        let cache_dir = temp_dir.path().join("cache");
        let master_dir = cache_dir.join("test_master").join("media");
        std::fs::create_dir_all(&master_dir).unwrap();

        let first = master_dir.join("first.mkv");
        let second = master_dir.join("second.mkv");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();

        let config = crate::config::CacheConfig {
            id: "test_cache".to_string(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Percentage(50),
            role: Default::default(),
            staging: None,
        };
        let store = crate::cache::CacheStore::new(&config);
        let tier = super::CacheTier::new(config.clone(), store.clone()).unwrap();
        let masters = std::collections::HashMap::new();
        let operations = super::CacheOperations {
            masters: &masters,
            cache_tiers: std::slice::from_ref(&tier),
        };

        let error = operations
            .remove_stale_cache_files_from_store_with_inventory_and_force(
                &config,
                &store,
                &[],
                None,
                false,
            )
            .expect_err("two proposed deletions must exceed the 50% limit");

        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(first.is_file(), "first file must remain after refusal");
        assert!(second.is_file(), "second file must remain after refusal");
    }

    #[test]
    fn reconciliation_deletion_limit_error_is_distinguishable() {
        let deletion_limit_error = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            super::ReconciliationDeletionLimitExceeded {
                message: "deletion limit exceeded".to_string(),
            },
        );

        let unrelated_error = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "unrelated permission error",
        );

        assert!(super::is_reconciliation_deletion_limit_error(
            &deletion_limit_error
        ));
        assert!(!super::is_reconciliation_deletion_limit_error(
            &unrelated_error
        ));
    }

    #[test]
    fn reconciliation_deletion_limit_uses_strict_floor_rounding() {
        use super::reconciliation_deletion_limit_exceeded as exceeded;
        use crate::config::ReconciliationDeletionLimit::Percentage;

        assert_eq!(exceeded(Percentage(50), 1, 1, false), Some(0));
        assert_eq!(exceeded(Percentage(50), 3, 2, false), Some(1));
        assert_eq!(exceeded(Percentage(50), 3, 1, false), None);
        assert_eq!(exceeded(Percentage(50), 4, 3, false), Some(2));
        assert_eq!(exceeded(Percentage(0), 4, 1, false), Some(0));
        assert_eq!(exceeded(Percentage(100), 4, 4, false), None);
        assert_eq!(
            exceeded(
                crate::config::ReconciliationDeletionLimit::Disabled,
                4,
                4,
                false,
            ),
            None
        );
        assert_eq!(exceeded(Percentage(0), 4, 4, true), None);
    }

    #[test]
    fn cache_tier_skip_rule_respects_placement_and_duplicates() {
        use crate::app::should_skip_cache_tier;
        use crate::config::CachePlacementPolicy::{Fallback, Independent};

        assert!(should_skip_cache_tier(Fallback, false, true));
        assert!(should_skip_cache_tier(Fallback, true, true));
        assert!(should_skip_cache_tier(Independent, false, true));
        assert!(!should_skip_cache_tier(Independent, true, true));

        assert!(!should_skip_cache_tier(Fallback, false, false));
        assert!(!should_skip_cache_tier(Independent, false, false));
    }

    #[test]
    fn population_is_not_skipped_without_matching_views() {
        assert!(!super::should_skip_population_for_views(
            crate::config::CachePlacementPolicy::Fallback,
            false,
            std::iter::empty(),
        ));
    }

    #[test]
    fn population_is_not_skipped_when_any_view_needs_the_cache() {
        assert!(!super::should_skip_population_for_views(
            crate::config::CachePlacementPolicy::Fallback,
            false,
            [true, false],
        ));
    }

    #[test]
    fn population_is_skipped_when_all_views_have_earlier_copies() {
        assert!(super::should_skip_population_for_views(
            crate::config::CachePlacementPolicy::Fallback,
            false,
            [true, true],
        ));
    }

    #[test]
    fn independent_placement_with_duplicates_keeps_population_eligible() {
        assert!(!super::should_skip_population_for_views(
            crate::config::CachePlacementPolicy::Independent,
            true,
            [true, true],
        ));
    }

    #[test]
    fn independent_placement_without_duplicates_skips_existing_copies() {
        assert!(super::should_skip_population_for_views(
            crate::config::CachePlacementPolicy::Independent,
            false,
            [true, true],
        ));
    }
}
