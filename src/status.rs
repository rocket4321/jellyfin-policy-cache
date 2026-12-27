use jiff::{Timestamp, ZonedDateTime};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize)]
pub struct NamespaceScanStatus {
    pub target: String,
    pub completed_at: Timestamp,
    pub outcome: String,
    pub entries_discovered: usize,
    pub skipped_entries: usize,
    pub directory_cycles: usize,
    pub error: Option<String>,
}

pub type NamespaceScanRegistry = Arc<Mutex<HashMap<String, NamespaceScanStatus>>>;

pub fn new_namespace_scan_registry() -> NamespaceScanRegistry {
    Arc::new(Mutex::new(HashMap::new()))
}

pub fn record_namespace_scan(
    registry: &NamespaceScanRegistry,
    target: &str,
    outcome: &str,
    entries_discovered: usize,
    skipped_entries: usize,
    directory_cycles: usize,
    error: Option<String>,
) {
    let status = NamespaceScanStatus {
        target: target.to_string(),
        completed_at: Timestamp::now(),
        outcome: outcome.to_string(),
        entries_discovered,
        skipped_entries,
        directory_cycles,
        error,
    };
    if let Ok(mut scans) = registry.lock() {
        scans.insert(target.to_string(), status);
    }
}

fn namespace_scan_statuses(registry: &NamespaceScanRegistry) -> Vec<NamespaceScanStatus> {
    let Ok(scans) = registry.lock() else {
        return Vec::new();
    };
    let mut result: Vec<_> = scans.values().cloned().collect();
    result.sort_by(|a, b| a.target.cmp(&b.target));
    result
}

#[derive(Debug, Clone, Copy, Serialize)]
pub enum ProcessState {
    Starting,
    Loading,
    Running,
    Stopping,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MountCheckState {
    Passed,
    Warning,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct MountCheckFindingStatus {
    pub check: String,
    pub severity: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MountCheckStatus {
    pub state: MountCheckState,
    pub checked_at: Timestamp,
    pub checks_run: usize,
    pub elapsed_ms: u64,
    pub findings: Vec<MountCheckFindingStatus>,
}

pub struct RuntimeStatus {
    pub pid: u32,
    pub started_at: ZonedDateTime,
    pub state: ProcessState,
    pub views: Vec<ViewStatus>,
    pub reflections: Vec<ReflectionStatus>,
    pub caches: Vec<CacheStatus>,
    pub masters: Vec<MasterStatus>,
    pub io_stats: crate::io_stats::SharedIoStats,
    pub cache_validations: std::collections::HashMap<String, CacheValidationStatus>,
    pub refresh: Option<RefreshStatus>,
    pub reconciliation_blocked_by_deletion_limit: bool,
    pub reconciliation_error: Option<String>,
    pub full_reload_error: Option<String>,
    namespace_scans: NamespaceScanRegistry,
}

#[derive(Debug, Clone, Serialize)]
pub struct ViewStatus {
    pub id: String,
    pub mount: String,
    pub master: String,
    pub cache: String,
    pub mounted: bool,
    pub selected_count: usize,
    pub cached_count: usize,
    pub actual_count: usize,
    pub mount_check: Option<MountCheckStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReflectionStatus {
    pub id: String,
    pub mount: String,
    pub master: String,
    pub mounted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheStatus {
    pub id: String,
    pub path: String,
    pub size: u64,
    pub file_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheValidationStatus {
    pub checked_at: Option<Timestamp>,
    pub files_checked: usize,
    pub valid_files: usize,
    pub invalid_files: usize,
    pub missing_files: usize,
    pub size_mismatches: usize,
    pub modified_mismatches: usize,
    pub unreadable_files: usize,
    pub permission_errors: usize,
    pub last_attempt_at: Option<Timestamp>,
    pub last_attempt_outcome: Option<String>,
    pub last_attempt_message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotDatasetStatus {
    pub last_attempt_at: Option<Timestamp>,
    pub last_attempt_outcome: Option<String>,
    pub last_attempt_message: Option<String>,
    pub last_successful_save_at: Option<Timestamp>,
}

impl SnapshotDatasetStatus {
    pub fn new(last_successful_save_at: Option<Timestamp>) -> Self {
        Self {
            last_attempt_at: None,
            last_attempt_outcome: None,
            last_attempt_message: None,
            last_successful_save_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JellyfinLibraryScanStatus {
    pub enabled: bool,
    pub activation: Vec<String>,
    pub poll_interval: String,
    pub timeout: String,
    pub min_interval: String,
    pub continue_on_failure: bool,
    pub last_duration_ms: Option<u64>,
    pub last_timed_out: Option<bool>,
    /// Duration of Jellyfin's latest published execution result.
    pub jellyfin_last_duration_ms: Option<u64>,
    pub jellyfin_last_outcome: Option<String>,
    pub jellyfin_last_error: Option<String>,
    pub applicable: Option<bool>,
    pub in_progress: bool,
    pub started_at: Option<Timestamp>,
    pub last_attempt_at: Option<Timestamp>,
    pub last_outcome: Option<String>,
    pub last_error: Option<String>,
    pub last_completed_at: Option<Timestamp>,
    pub last_success_at: Option<Timestamp>,
}

impl Default for JellyfinLibraryScanStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            activation: Vec::new(),
            poll_interval: "5s".to_string(),
            timeout: "10m".to_string(),
            min_interval: "0".to_string(),
            continue_on_failure: false,
            last_duration_ms: None,
            last_timed_out: None,
            jellyfin_last_duration_ms: None,
            jellyfin_last_outcome: None,
            jellyfin_last_error: None,
            applicable: None,
            in_progress: false,
            started_at: None,
            last_attempt_at: None,
            last_outcome: None,
            last_error: None,
            last_completed_at: None,
            last_success_at: None,
        }
    }
}

impl JellyfinLibraryScanStatus {
    pub fn update_config(&mut self, config: &crate::config::JellyfinLibraryScanConfig) {
        self.enabled = config.enabled;
        self.activation = config
            .activation
            .iter()
            .map(|activation| {
                match activation {
                    crate::config::JellyfinLibraryScanActivation::Manual => "manual",
                    crate::config::JellyfinLibraryScanActivation::Automatic => "automatic",
                    crate::config::JellyfinLibraryScanActivation::Snapshot => "snapshot",
                    crate::config::JellyfinLibraryScanActivation::StagingCopy => "staging_copy",
                    crate::config::JellyfinLibraryScanActivation::MasterAlreadyOnline => {
                        "master_already_online"
                    }
                    crate::config::JellyfinLibraryScanActivation::Always => "always",
                }
                .to_string()
            })
            .collect();
        self.poll_interval = config.poll_interval.clone();
        self.timeout = config.timeout.clone();
        self.min_interval = config.min_interval.clone();
        self.continue_on_failure = config.continue_on_failure;
    }

    pub fn set_applicable(&mut self, applicable: bool) {
        self.applicable = Some(applicable);
    }

    pub fn begin_attempt(&mut self) {
        crate::history::step_started("jellyfin library scan");
        let now = Timestamp::now();
        self.in_progress = true;
        self.started_at = Some(now);
        self.last_attempt_at = Some(now);
        self.last_outcome = Some("running".to_string());
        self.last_error = None;
    }

    pub fn finish_success(&mut self) {
        crate::history::step_finished("jellyfin library scan", "succeeded", None);
        let now = Timestamp::now();
        self.in_progress = false;
        self.last_outcome = Some("succeeded".to_string());
        self.last_error = None;
        self.last_completed_at = Some(now);
        self.last_success_at = Some(now);
    }

    pub fn finish_failure(&mut self, error: String) {
        crate::history::step_finished("jellyfin library scan", "failed", Some(&error));
        self.in_progress = false;
        self.last_outcome = Some("failed".to_string());
        self.last_error = Some(error);
        self.last_completed_at = Some(Timestamp::now());
    }

    pub fn finish_skipped(&mut self, reason: String) {
        crate::history::step_finished("jellyfin library scan", "skipped", Some(&reason));
        self.in_progress = false;
        self.last_attempt_at = Some(Timestamp::now());
        self.last_outcome = Some("skipped".to_string());
        self.last_error = Some(reason);
    }

    pub fn finish_interrupted(&mut self, error: String) {
        crate::history::step_finished("jellyfin library scan", "interrupted", Some(&error));
        self.in_progress = false;
        self.last_outcome = Some("interrupted".to_string());
        self.last_error = Some(error);
        self.last_completed_at = Some(Timestamp::now());
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MasterStatus {
    pub id: String,
    pub library_source: String,
    pub library_snapshot_saved_at: Option<Timestamp>,
    pub availability_state: String,
    pub manual_offline: bool,
    pub orchestrator_started: bool,
    pub last_transition_at: Option<Timestamp>,
    pub last_detected_online: Option<bool>,
    pub last_detected_at: Option<Timestamp>,
    /// Seconds since the master last had an active file lease; absent while
    /// leases are held.
    pub idle_seconds: Option<u64>,
    /// Automatic idle deactivations since this process started.
    pub idle_deactivations: u64,
    pub jellyfin_library_snapshot: SnapshotDatasetStatus,
    pub master_metadata_snapshot: SnapshotDatasetStatus,
    pub jellyfin_library_scan: JellyfinLibraryScanStatus,
    pub media_info_repair: MediaInfoRepairStatus,
    pub jellyfin_followup_tasks: Vec<FollowupTaskStatus>,
}

/// Status of one configured follow-up Jellyfin task.
#[derive(Debug, Clone, Serialize)]
pub struct FollowupTaskStatus {
    /// `key <Key>` or `id <Id>`.
    pub task: String,
    pub timeout: String,
    pub min_interval: String,
    pub continue_on_failure: bool,
    pub require_master: bool,
    pub last_duration_ms: Option<u64>,
    pub last_timed_out: Option<bool>,
    /// Duration of Jellyfin's latest published execution result.
    pub jellyfin_last_duration_ms: Option<u64>,
    pub jellyfin_last_outcome: Option<String>,
    pub jellyfin_last_error: Option<String>,
    pub wake_master: bool,
    pub last_attempt_at: Option<Timestamp>,
    pub last_completed_at: Option<Timestamp>,
    /// `running`, `succeeded`, `failed`, `skipped` or `interrupted`.
    pub last_outcome: Option<String>,
    pub last_error: Option<String>,
}

impl FollowupTaskStatus {
    fn new(config: &crate::config::JellyfinFollowupTaskConfig) -> Self {
        Self {
            task: config.describe(),
            timeout: config.timeout.clone(),
            min_interval: config.min_interval.clone(),
            continue_on_failure: config.continue_on_failure,
            require_master: config.require_master,
            wake_master: config.wake_master,
            last_duration_ms: None,
            last_timed_out: None,
            jellyfin_last_duration_ms: None,
            jellyfin_last_outcome: None,
            jellyfin_last_error: None,
            last_attempt_at: None,
            last_completed_at: None,
            last_outcome: None,
            last_error: None,
        }
    }

    pub fn begin(&mut self) {
        crate::history::step_started(&format!("jellyfin task {}", self.task));
        self.last_attempt_at = Some(Timestamp::now());
        self.last_completed_at = None;
        self.last_outcome = Some("running".to_string());
        self.last_error = None;
    }

    pub fn finish(&mut self, outcome: &str, error: Option<String>) {
        crate::history::step_finished(
            &format!("jellyfin task {}", self.task),
            outcome,
            error.as_deref(),
        );
        if outcome != "skipped" {
            self.last_completed_at = Some(Timestamp::now());
        } else {
            self.last_attempt_at = Some(Timestamp::now());
        }
        self.last_outcome = Some(outcome.to_string());
        self.last_error = error;
    }
}

impl MasterStatus {
    /// Aligns the follow-up task list with the configuration, keeping the
    /// results of tasks that are still configured.
    pub fn sync_followup_tasks(
        &mut self,
        configured: &[crate::config::JellyfinFollowupTaskConfig],
    ) {
        let mut synced = Vec::with_capacity(configured.len());
        for config in configured {
            let mut entry = FollowupTaskStatus::new(config);
            if let Some(existing) = self
                .jellyfin_followup_tasks
                .iter()
                .find(|existing| existing.task == entry.task)
            {
                entry.last_attempt_at = existing.last_attempt_at;
                entry.last_completed_at = existing.last_completed_at;
                entry.last_duration_ms = existing.last_duration_ms;
                entry.last_timed_out = existing.last_timed_out;
                entry.jellyfin_last_duration_ms = existing.jellyfin_last_duration_ms;
                entry.jellyfin_last_outcome = existing.jellyfin_last_outcome.clone();
                entry.jellyfin_last_error = existing.jellyfin_last_error.clone();
                entry.last_outcome = existing.last_outcome.clone();
                entry.last_error = existing.last_error.clone();
            }
            synced.push(entry);
        }
        self.jellyfin_followup_tasks = synced;
    }

    pub fn followup_task_mut(&mut self, task: &str) -> Option<&mut FollowupTaskStatus> {
        self.jellyfin_followup_tasks
            .iter_mut()
            .find(|entry| entry.task == task)
    }
}

/// Status of re-probing Jellyfin items that have no media information.
#[derive(Debug, Clone, Serialize)]
pub struct MediaInfoRepairStatus {
    pub enabled: bool,
    pub max_items: usize,
    pub require_master: bool,
    pub wake_master: bool,
    pub min_interval: String,
    pub last_duration_ms: Option<u64>,
    pub last_timed_out: Option<bool>,
    /// Unprobed items left after the latest run; `None` until one has run.
    pub unprobed_items: Option<usize>,
    pub last_attempt_at: Option<Timestamp>,
    /// `nothing_to_do`, `succeeded`, `partial`, `failed`, `skipped` or
    /// `interrupted`. Timeout and request errors are reported separately.
    pub last_outcome: Option<String>,
    pub last_attempted: usize,
    pub last_requested: usize,
    pub last_repaired: usize,
    /// Unprobed items skipped because earlier attempts did not fix them.
    pub skipped_after_retries: usize,
    pub last_error: Option<String>,
}

impl Default for MediaInfoRepairStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            max_items: 0,
            require_master: false,
            wake_master: false,
            min_interval: "0".to_string(),
            last_duration_ms: None,
            last_timed_out: None,
            unprobed_items: None,
            last_attempt_at: None,
            last_outcome: None,
            last_attempted: 0,
            last_requested: 0,
            last_repaired: 0,
            skipped_after_retries: 0,
            last_error: None,
        }
    }
}

impl MediaInfoRepairStatus {
    pub fn update_config(&mut self, config: &crate::config::MediaInfoRepairConfig) {
        self.enabled = config.enabled;
        self.max_items = config.max_items;
        self.require_master = config.require_master;
        self.wake_master = config.wake_master;
        self.min_interval = config.min_interval.clone();
    }

    pub fn record(&mut self, report: &crate::media_info_repair::RepairReport) {
        let outcome = match report.outcome() {
            "nothing_to_do" => "succeeded",
            outcome => outcome,
        };
        crate::history::step_finished(
            "media-info repair",
            outcome,
            report.skipped_reason.as_deref().or(report.error.as_deref()),
        );
        self.last_attempt_at = Some(Timestamp::now());
        self.last_duration_ms = report.duration_ms;
        self.last_timed_out = Some(report.timed_out);
        self.unprobed_items = Some(report.unprobed_after);
        self.last_attempted = report.attempted;
        self.last_requested = report.requested;
        self.last_repaired = report.repaired;
        self.skipped_after_retries = report.skipped_after_retries;
        self.last_error = report
            .skipped_reason
            .clone()
            .or_else(|| report.error.clone());
        self.last_outcome = Some(report.outcome().to_string());
    }

    pub fn record_interrupted(&mut self, duration_ms: u64, reason: String) {
        crate::history::step_finished("media-info repair", "interrupted", Some(&reason));
        self.last_attempt_at = Some(Timestamp::now());
        self.last_duration_ms = Some(duration_ms);
        self.last_timed_out = Some(false);
        self.last_outcome = Some("interrupted".to_string());
        self.last_error = Some(reason);
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PlaybackGateMetrics {
    pub pending: usize,
    pub max_pending: usize,
    pub oldest_wait_seconds: f64,
    pub matches_total: u64,
    pub timeouts_total: u64,
    pub poll_errors_total: u64,
    pub capacity_evictions_total: u64,
    pub capacity_bypasses_total: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusSnapshot {
    pub namespace_scans: Vec<NamespaceScanStatus>,
    pub pid: u32,
    pub started_at: ZonedDateTime,
    pub state: ProcessState,
    pub uptime: String,
    pub views: Vec<ViewStatus>,
    pub reflections: Vec<ReflectionStatus>,
    pub caches: Vec<CacheStatus>,
    pub staging_caches: Vec<crate::staging::StagingCacheSnapshot>,
    pub playback_gate: PlaybackGateMetrics,
    pub masters: Vec<MasterStatus>,
    pub io_stats: crate::io_stats::IoStatsSnapshot,
    pub cache_validations: std::collections::HashMap<String, CacheValidationStatus>,
    pub refresh: Option<RefreshStatus>,
    pub reconciliation_error: Option<String>,
    pub full_reload_error: Option<String>,

    #[serde(skip)]
    pub cache_stats_errors: std::collections::HashMap<String, (u64, u64)>,

    #[serde(skip)]
    pub reconciliation_blocked_by_deletion_limit: bool,

    #[serde(skip)]
    pub cache_stats_last_success: std::collections::HashMap<String, (Option<i64>, Option<i64>)>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshOutcome {
    Running,
    Succeeded,
    PartialFailure,
    Interrupted,
}

#[derive(Debug, Clone, Serialize)]
pub struct RefreshStatus {
    pub last_attempt_at: Timestamp,
    pub last_completed_at: Option<Timestamp>,
    pub last_success_at: Option<Timestamp>,
    pub outcome: RefreshOutcome,
    pub message: Option<String>,
}

impl RuntimeStatus {
    pub fn new(io_stats: crate::io_stats::SharedIoStats) -> Self {
        Self {
            pid: std::process::id(),
            started_at: ZonedDateTime::now(),
            state: ProcessState::Starting,
            views: Vec::new(),
            reflections: Vec::new(),
            caches: Vec::new(),
            masters: Vec::new(),
            io_stats,
            cache_validations: std::collections::HashMap::new(),
            refresh: None,
            reconciliation_blocked_by_deletion_limit: false,
            reconciliation_error: None,
            full_reload_error: None,
            namespace_scans: new_namespace_scan_registry(),
        }
    }

    pub fn namespace_scan_registry(&self) -> NamespaceScanRegistry {
        Arc::clone(&self.namespace_scans)
    }

    pub fn retain_namespace_scans(&self, active_targets: &std::collections::HashSet<String>) {
        if let Ok(mut scans) = self.namespace_scans.lock() {
            scans.retain(|target, _| active_targets.contains(target));
        }
    }
    pub fn record_cache_validation_attempt(
        &mut self,
        cache_id: &str,
        outcome: &str,
        message: Option<String>,
    ) {
        let reason = format!(
            "cache {cache_id}: {}",
            message.as_deref().unwrap_or(outcome)
        );
        if outcome == "skipped" {
            crate::history::part_skipped(&reason);
        } else {
            crate::history::part_failed(&reason);
        }
        let status = self
            .cache_validations
            .entry(cache_id.to_string())
            .or_insert_with(|| CacheValidationStatus {
                checked_at: None,
                files_checked: 0,
                valid_files: 0,
                invalid_files: 0,
                missing_files: 0,
                size_mismatches: 0,
                modified_mismatches: 0,
                unreadable_files: 0,
                permission_errors: 0,
                last_attempt_at: None,
                last_attempt_outcome: None,
                last_attempt_message: None,
            });

        status.last_attempt_at = Some(Timestamp::now());
        status.last_attempt_outcome = Some(outcome.to_string());
        status.last_attempt_message = message;
    }
    pub fn update_cache_validation(
        &mut self,
        cache_id: &str,
        report: &crate::cache::CacheValidationReport,
    ) {
        crate::history::succeeded();
        if report.invalid_files > 0 {
            crate::history::note(&format!(
                "cache {cache_id}: {} invalid file(s)",
                report.invalid_files
            ));
        }
        self.cache_validations.insert(
            cache_id.to_string(),
            CacheValidationStatus {
                checked_at: report.checked_at,
                files_checked: report.files_checked,
                valid_files: report.valid_files,
                invalid_files: report.invalid_files,
                missing_files: report.missing_files,
                size_mismatches: report.size_mismatches,
                modified_mismatches: report.modified_mismatches,
                unreadable_files: report.unreadable_files,
                permission_errors: report.permission_errors,
                last_attempt_at: Some(Timestamp::now()),
                last_attempt_outcome: Some("succeeded".to_string()),
                last_attempt_message: None,
            },
        );
    }

    pub fn add_cache(&mut self, id: &str, path: &str) {
        self.caches.push(CacheStatus {
            id: id.to_string(),
            path: path.to_string(),
            size: 0,
            file_count: 0,
        });
    }

    pub fn add_master(
        &mut self,
        id: &str,
        library_source: &str,
        library_snapshot_saved_at: Option<Timestamp>,
        master_metadata_saved_at: Option<Timestamp>,
    ) {
        self.masters.push(MasterStatus {
            id: id.to_string(),
            library_source: library_source.to_string(),
            library_snapshot_saved_at,
            availability_state: "unknown".to_string(),
            manual_offline: false,
            last_transition_at: None,
            orchestrator_started: false,
            last_detected_online: None,
            last_detected_at: None,
            idle_seconds: None,
            idle_deactivations: 0,
            jellyfin_library_snapshot: SnapshotDatasetStatus::new(library_snapshot_saved_at),
            master_metadata_snapshot: SnapshotDatasetStatus::new(master_metadata_saved_at),
            jellyfin_library_scan: JellyfinLibraryScanStatus::default(),
            media_info_repair: MediaInfoRepairStatus::default(),
            jellyfin_followup_tasks: Vec::new(),
        });
    }

    pub fn update_jellyfin_library_scan_config(
        &mut self,
        config: &crate::config::JellyfinLibraryScanConfig,
    ) {
        for master in &mut self.masters {
            master.jellyfin_library_scan.update_config(config);
            master
                .media_info_repair
                .update_config(&config.media_info_repair);
            master.sync_followup_tasks(&config.followup_tasks);
        }
    }

    pub fn snapshot(&self) -> StatusSnapshot {
        StatusSnapshot {
            pid: self.pid,
            started_at: self.started_at.clone(),
            state: self.state,
            uptime: self.uptime(),
            views: self.views.clone(),
            reflections: self.reflections.clone(),
            caches: self.caches.clone(),
            staging_caches: Vec::new(),
            playback_gate: PlaybackGateMetrics::default(),
            cache_validations: self.cache_validations.clone(),
            masters: self.masters.clone(),
            io_stats: crate::io_stats::lock_stats(&self.io_stats).snapshot(),
            refresh: self.refresh.clone(),
            namespace_scans: namespace_scan_statuses(&self.namespace_scans),
            cache_stats_errors: std::collections::HashMap::new(),
            reconciliation_blocked_by_deletion_limit: self.reconciliation_blocked_by_deletion_limit,
            cache_stats_last_success: std::collections::HashMap::new(),
            reconciliation_error: self.reconciliation_error.clone(),
            full_reload_error: self.full_reload_error.clone(),
        }
    }

    pub fn add_view(&mut self, id: &str, mount: &str, master: &str, cache: &str) {
        self.views.push(ViewStatus {
            id: id.to_string(),
            mount: mount.to_string(),
            master: master.to_string(),
            cache: cache.to_string(),
            mounted: false,
            selected_count: 0,
            cached_count: 0,
            actual_count: 0,
            mount_check: None,
        });
    }

    pub fn add_reflection(&mut self, id: &str, mount: &str, master: &str) {
        if let Some(reflection) = self.reflections.iter_mut().find(|item| item.id == id) {
            reflection.mount = mount.to_string();
            reflection.master = master.to_string();
            reflection.mounted = true;
            return;
        }

        self.reflections.push(ReflectionStatus {
            id: id.to_string(),
            mount: mount.to_string(),
            master: master.to_string(),
            mounted: true,
        });
    }

    pub fn remove_reflection(&mut self, id: &str) {
        self.reflections.retain(|item| item.id != id);
    }

    pub fn update_view_stats(
        &mut self,
        id: &str,
        selected_count: usize,
        cached_count: usize,
        actual_count: usize,
    ) {
        if let Some(view) = self.views.iter_mut().find(|view| view.id == id) {
            view.selected_count = selected_count;
            view.cached_count = cached_count;
            view.actual_count = actual_count;
        }
    }

    pub fn update_view_mount_check(&mut self, report: &crate::mount_check::MountCheckReport) {
        let state = if report.is_fatal() {
            MountCheckState::Failed
        } else if report.findings.is_empty() {
            MountCheckState::Passed
        } else {
            MountCheckState::Warning
        };

        let findings = report
            .findings
            .iter()
            .map(|finding| MountCheckFindingStatus {
                check: finding.check.to_string(),
                severity: match finding.severity {
                    crate::mount_check::Severity::Warn => "warn".to_string(),
                    crate::mount_check::Severity::Fatal => "fatal".to_string(),
                },
                detail: finding.detail.clone(),
            })
            .collect();

        if let Some(view) = self.views.iter_mut().find(|view| view.id == report.view_id) {
            view.mount_check = Some(MountCheckStatus {
                state,
                checked_at: Timestamp::now(),
                checks_run: report.checks_run,
                elapsed_ms: report.elapsed.as_millis() as u64,
                findings,
            });
        }
    }

    pub fn uptime_seconds(&self) -> u64 {
        ZonedDateTime::now()
            .duration_since(&self.started_at)
            .as_secs()
            .max(0) as u64
    }

    pub fn uptime(&self) -> String {
        let seconds = self.uptime_seconds();

        let days = seconds / 86_400;
        let hours = (seconds % 86_400) / 3_600;
        let minutes = (seconds % 3_600) / 60;
        let seconds = seconds % 60;

        if days > 0 {
            format!("{days}d {hours}h {minutes}m {seconds}s")
        } else if hours > 0 {
            format!("{hours}h {minutes}m {seconds}s")
        } else if minutes > 0 {
            format!("{minutes}m {seconds}s")
        } else {
            format!("{seconds}s")
        }
    }

    pub fn begin_refresh(&mut self) {
        let last_success_at = self
            .refresh
            .as_ref()
            .and_then(|refresh| refresh.last_success_at);

        self.refresh = Some(RefreshStatus {
            last_attempt_at: Timestamp::now(),
            last_completed_at: None,
            last_success_at,
            outcome: RefreshOutcome::Running,
            message: None,
        });
    }

    pub fn finish_refresh(&mut self, outcome: RefreshOutcome, message: Option<String>) {
        match outcome {
            RefreshOutcome::PartialFailure => {
                crate::history::problem(message.as_deref().unwrap_or("partial failure"));
            }
            RefreshOutcome::Interrupted => {
                crate::history::cancelled(message.as_deref().unwrap_or("interrupted"));
            }
            _ => {}
        }
        let now = Timestamp::now();
        let refresh = self.refresh.get_or_insert(RefreshStatus {
            last_attempt_at: now,
            last_completed_at: None,
            last_success_at: None,
            outcome: RefreshOutcome::Running,
            message: None,
        });

        refresh.last_completed_at = Some(now);
        refresh.outcome = outcome;
        refresh.message = message;

        if matches!(outcome, RefreshOutcome::Succeeded) {
            refresh.last_success_at = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn runtime_status() -> RuntimeStatus {
        RuntimeStatus::new(Arc::new(Mutex::new(crate::io_stats::IoStats::default())))
    }

    #[test]
    fn namespace_scans_are_sorted_and_replaced_by_target() {
        let registry = new_namespace_scan_registry();

        record_namespace_scan(
            &registry,
            "z-target",
            "failed",
            1,
            2,
            3,
            Some("error".into()),
        );
        record_namespace_scan(&registry, "a-target", "succeeded", 10, 0, 0, None);
        record_namespace_scan(&registry, "z-target", "succeeded", 20, 1, 0, None);

        let scans = namespace_scan_statuses(&registry);
        assert_eq!(scans.len(), 2);
        assert_eq!(scans[0].target, "a-target");
        assert_eq!(scans[1].target, "z-target");
        assert_eq!(scans[1].outcome, "succeeded");
        assert_eq!(scans[1].entries_discovered, 20);
        assert_eq!(scans[1].skipped_entries, 1);
        assert_eq!(scans[1].error, None);
    }

    #[test]
    fn retain_namespace_scans_removes_inactive_targets() {
        let status = runtime_status();
        let registry = status.namespace_scan_registry();

        record_namespace_scan(&registry, "active", "succeeded", 1, 0, 0, None);
        record_namespace_scan(&registry, "removed", "failed", 2, 0, 0, None);

        status.retain_namespace_scans(&HashSet::from(["active".to_string()]));

        let scans = namespace_scan_statuses(&registry);
        assert_eq!(scans.len(), 1);
        assert_eq!(scans[0].target, "active");
    }

    #[test]
    fn snapshot_dataset_preserves_success_time_and_clears_attempt_fields() {
        let saved_at = Timestamp::now();
        let dataset = SnapshotDatasetStatus::new(Some(saved_at));

        assert_eq!(dataset.last_successful_save_at, Some(saved_at));
        assert_eq!(dataset.last_attempt_at, None);
        assert_eq!(dataset.last_attempt_outcome, None);
        assert_eq!(dataset.last_attempt_message, None);

        let empty = SnapshotDatasetStatus::new(None);
        assert_eq!(empty.last_successful_save_at, None);
    }

    #[test]
    fn cache_validation_attempt_records_outcome_without_resetting_counts() {
        let mut status = runtime_status();
        status.cache_validations.insert(
            "cache-a".into(),
            CacheValidationStatus {
                checked_at: None,
                files_checked: 12,
                valid_files: 10,
                invalid_files: 2,
                missing_files: 1,
                size_mismatches: 1,
                modified_mismatches: 0,
                unreadable_files: 0,
                permission_errors: 0,
                last_attempt_at: None,
                last_attempt_outcome: None,
                last_attempt_message: None,
            },
        );

        status.record_cache_validation_attempt(
            "cache-a",
            "failed",
            Some("validation error".into()),
        );

        let validation = &status.cache_validations["cache-a"];
        assert_eq!(validation.files_checked, 12);
        assert_eq!(validation.valid_files, 10);
        assert_eq!(validation.invalid_files, 2);
        assert_eq!(validation.last_attempt_outcome.as_deref(), Some("failed"));
        assert_eq!(
            validation.last_attempt_message.as_deref(),
            Some("validation error")
        );
        assert!(validation.last_attempt_at.is_some());
    }

    #[test]
    fn refresh_success_time_survives_later_failed_attempts() {
        let mut status = runtime_status();

        status.begin_refresh();
        assert!(matches!(
            status.refresh.as_ref().unwrap().outcome,
            RefreshOutcome::Running
        ));
        assert!(status.refresh.as_ref().unwrap().last_completed_at.is_none());

        status.finish_refresh(RefreshOutcome::Succeeded, None);
        let successful_at = status.refresh.as_ref().unwrap().last_success_at;
        assert!(successful_at.is_some());

        for outcome in [RefreshOutcome::PartialFailure, RefreshOutcome::Interrupted] {
            status.begin_refresh();
            let refresh = status.refresh.as_ref().unwrap();
            assert_eq!(refresh.last_success_at, successful_at);
            assert!(refresh.last_completed_at.is_none());

            status.finish_refresh(outcome, Some("not fully successful".into()));
            let refresh = status.refresh.as_ref().unwrap();
            assert_eq!(refresh.last_success_at, successful_at);
            assert!(refresh.last_completed_at.is_some());
            assert_eq!(refresh.message.as_deref(), Some("not fully successful"));
        }
    }

    #[test]
    fn reflection_updates_existing_entry_and_remove_is_idempotent() {
        let mut status = runtime_status();

        status.add_reflection("reflection-a", "/old", "master-old");
        status.add_reflection("reflection-a", "/new", "master-new");

        assert_eq!(status.reflections.len(), 1);
        assert_eq!(status.reflections[0].mount, "/new");
        assert_eq!(status.reflections[0].master, "master-new");
        assert!(status.reflections[0].mounted);

        status.remove_reflection("reflection-a");
        status.remove_reflection("reflection-a");
        assert!(status.reflections.is_empty());
    }

    #[test]
    fn view_stats_update_only_matching_view() {
        let mut status = runtime_status();
        status.add_view("view-a", "/mount", "master", "cache");

        status.update_view_stats("missing", 99, 99, 99);
        assert_eq!(status.views[0].selected_count, 0);

        status.update_view_stats("view-a", 10, 7, 12);
        assert_eq!(status.views[0].selected_count, 10);
        assert_eq!(status.views[0].cached_count, 7);
        assert_eq!(status.views[0].actual_count, 12);
    }

    #[test]
    fn status_serialization_uses_expected_enum_names_and_skips_internal_maps() {
        let mut status = runtime_status();
        status.state = ProcessState::Running;
        status.reconciliation_blocked_by_deletion_limit = true;

        let snapshot = status.snapshot();
        let value = serde_json::to_value(snapshot).unwrap();

        assert_eq!(value["state"], "Running");
        assert!(
            value
                .get("reconciliation_blocked_by_deletion_limit")
                .is_none()
        );
        assert!(value.get("cache_stats_errors").is_none());
        assert!(value.get("cache_stats_last_success").is_none());

        assert_eq!(
            serde_json::to_value(RefreshOutcome::PartialFailure).unwrap(),
            "partial_failure"
        );
        assert_eq!(
            serde_json::to_value(MountCheckState::Warning).unwrap(),
            "warning"
        );
    }

    #[test]
    fn jellyfin_library_scan_status_tracks_config_and_lifecycle() {
        let mut status = runtime_status();
        status.add_master("master-a", "jellyfin", None, None);
        let config = crate::config::JellyfinLibraryScanConfig {
            enabled: true,
            activation: vec![
                crate::config::JellyfinLibraryScanActivation::Snapshot,
                crate::config::JellyfinLibraryScanActivation::MasterAlreadyOnline,
            ],
            poll_interval: "7s".to_string(),
            timeout: "12m".to_string(),
            continue_on_failure: true,
            media_info_repair: Default::default(),
            followup_tasks: Vec::new(),
            min_interval: "0".to_string(),
        };
        status.update_jellyfin_library_scan_config(&config);

        let refresh = &status.masters[0].jellyfin_library_scan;
        assert!(refresh.enabled);
        assert_eq!(refresh.activation, ["snapshot", "master_already_online"]);
        assert_eq!(refresh.poll_interval, "7s");
        assert_eq!(refresh.timeout, "12m");
        assert_eq!(refresh.min_interval, "0");
        assert!(refresh.continue_on_failure);
        assert_eq!(refresh.applicable, None);

        status.masters[0].jellyfin_library_scan.set_applicable(true);
        status.masters[0].jellyfin_library_scan.begin_attempt();
        assert!(status.masters[0].jellyfin_library_scan.in_progress);
        assert_eq!(
            status.masters[0]
                .jellyfin_library_scan
                .last_outcome
                .as_deref(),
            Some("running")
        );
        status.masters[0]
            .jellyfin_library_scan
            .finish_failure("scan failed".into());
        {
            let refresh = &status.masters[0].jellyfin_library_scan;
            assert!(!refresh.in_progress);
            assert_eq!(refresh.last_outcome.as_deref(), Some("failed"));
            assert_eq!(refresh.last_error.as_deref(), Some("scan failed"));
            assert!(refresh.last_completed_at.is_some());
            assert_eq!(refresh.last_success_at, None);
        }

        status.masters[0].jellyfin_library_scan.begin_attempt();
        status.masters[0].jellyfin_library_scan.finish_success();
        let successful_at = status.masters[0].jellyfin_library_scan.last_success_at;
        let completed_at = status.masters[0].jellyfin_library_scan.last_completed_at;
        assert!(successful_at.is_some());
        assert!(completed_at.is_some());

        status.masters[0].jellyfin_library_scan.begin_attempt();
        status.masters[0]
            .jellyfin_library_scan
            .finish_interrupted("shutdown".into());
        let refresh = &status.masters[0].jellyfin_library_scan;
        assert_eq!(refresh.last_outcome.as_deref(), Some("interrupted"));
        assert_eq!(refresh.last_success_at, successful_at);
        assert!(
            refresh.last_completed_at > completed_at,
            "interrupted attempt should update completion time"
        );
        assert_eq!(refresh.last_error.as_deref(), Some("shutdown"));
    }
}
