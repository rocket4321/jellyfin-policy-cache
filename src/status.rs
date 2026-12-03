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
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PlaybackGateMetrics {
    pub pending: usize,
    pub oldest_wait_seconds: f64,
    pub matches_total: u64,
    pub timeouts_total: u64,
    pub poll_errors_total: u64,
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
        });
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
            io_stats: self
                .io_stats
                .lock()
                .expect("I/O stats mutex poisoned")
                .snapshot(),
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
}
