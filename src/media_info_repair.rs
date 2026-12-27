//! Repair of Jellyfin items that were indexed without media information.
//!
//! When Jellyfin indexes a file it cannot read (for example while the master
//! is offline and the reflection holds the read), it still creates the item
//! but cannot probe it, so the item has no runtime or stream information. The
//! first play of such an item makes Jellyfin probe the file before any
//! playback session exists, and the playback gate has no session to match, so
//! the probe times out and playback never starts.
//!
//! While the master is online, JPC finds those items from the library it has
//! just loaded (a Movie or Episode with no runtime) and asks Jellyfin to
//! re-probe exactly those items through its per-item refresh API. Once an
//! item has been probed, later plays from an offline master work normally.

use crate::config::{MasterConfig, MediaInfoRepairConfig};
use crate::jellyfin::{JellyfinApi, MediaItem, MediaLibrary, MediaType};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tracing::{info, warn};

/// An item that is still unprobed after this many repair attempts in this
/// process is skipped, so permanently unreadable files cannot occupy the
/// `max_items` budget forever. A restart clears the memory.
const MAX_ATTEMPTS_PER_ITEM: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepairReport {
    /// Unprobed Movie and Episode items found in the library.
    pub unprobed_before: usize,
    /// Items for which a per-item re-probe request was attempted.
    pub attempted: usize,
    /// Items for which a re-probe request was accepted by Jellyfin.
    pub requested: usize,
    /// Requested items that now have a runtime.
    pub repaired: usize,
    /// Unprobed items remaining after this run.
    pub unprobed_after: usize,
    /// Unprobed items skipped because earlier attempts did not fix them.
    pub skipped_after_retries: usize,
    pub error: Option<String>,
    /// Set when the repair was not attempted because the master was not
    /// available (see `master_gate`).
    pub skipped_reason: Option<String>,
    /// Wall-clock duration of the repair attempt, in milliseconds.
    pub duration_ms: Option<u64>,
    /// True only when requested items remained pending at the deadline.
    pub timed_out: bool,
}

impl RepairReport {
    /// Classify the run by attempted and repaired item counts.
    /// Errors remain diagnostic unless setup failed before any item could
    /// be attempted.
    pub fn outcome(&self) -> &'static str {
        if self.skipped_reason.is_some() {
            "skipped"
        } else if self.attempted == 0 {
            if self.error.is_some() && self.unprobed_before > 0 {
                "failed"
            } else {
                "nothing_to_do"
            }
        } else if self.repaired == self.attempted {
            "succeeded"
        } else if self.repaired > 0 {
            "partial"
        } else {
            "failed"
        }
    }

    pub fn skipped(unprobed: usize, reason: String) -> Self {
        Self {
            unprobed_before: unprobed,
            unprobed_after: unprobed,
            skipped_reason: Some(reason),
            ..Self::default()
        }
    }
}

type AttemptKey = (String, String);

fn attempts() -> &'static Mutex<HashMap<AttemptKey, u32>> {
    static ATTEMPTS: OnceLock<Mutex<HashMap<AttemptKey, u32>>> = OnceLock::new();
    ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_attempts() -> std::sync::MutexGuard<'static, HashMap<AttemptKey, u32>> {
    attempts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
fn attempt_count(master_id: &str, item_id: &str) -> u32 {
    lock_attempts()
        .get(&(master_id.to_string(), item_id.to_string()))
        .copied()
        .unwrap_or(0)
}

fn record_attempt(master_id: &str, item_id: &str) {
    let key = (master_id.to_string(), item_id.to_string());
    let mut attempts = lock_attempts();
    *attempts.entry(key).or_insert(0) += 1;
}

/// A Movie or Episode that Jellyfin knows by path but has no runtime for.
pub fn is_unprobed(item: &MediaItem) -> bool {
    matches!(item.item_type, MediaType::Movie | MediaType::Episode)
        && !item.path.is_empty()
        && item.runtime_ticks.is_none_or(|ticks| ticks <= 0)
}

/// Unprobed items managed by this master, newest first, so freshly added
/// content is repaired before old leftovers.
pub fn unprobed_items<'a>(master: &MasterConfig, library: &'a MediaLibrary) -> Vec<&'a MediaItem> {
    let mut items: Vec<&MediaItem> = library
        .items
        .iter()
        .filter(|item| {
            if !is_unprobed(item) {
                return false;
            }

            let jellyfin_path = std::path::Path::new(&item.path);
            if master
                .resolve_local_path_with_mapping(jellyfin_path)
                .is_none()
            {
                return false;
            }

            master
                .relative_path(jellyfin_path)
                .is_some_and(|relative_path| !master.is_excluded_path(&relative_path))
        })
        .collect();
    items.sort_by(|a, b| {
        b.date_created
            .cmp(&a.date_created)
            .then_with(|| a.path.cmp(&b.path))
    });
    items
}

/// Re-probes up to `config.max_items` unprobed items of `library` and waits
/// until they have a runtime or `config.timeout` passes. The caller must hold
/// the master online for the duration.
pub async fn repair_unprobed(
    master: &MasterConfig,
    config: &MediaInfoRepairConfig,
    library: &MediaLibrary,
) -> RepairReport {
    let started_at = Instant::now();
    let candidates = unprobed_items(master, library);
    let mut report = RepairReport {
        unprobed_before: candidates.len(),
        unprobed_after: candidates.len(),
        ..RepairReport::default()
    };
    if candidates.is_empty() {
        return finish_report(report, started_at);
    }

    let (timeout, poll_interval) =
        match (config.timeout_duration(), config.poll_interval_duration()) {
            (Ok(timeout), Ok(poll_interval)) => (timeout, poll_interval),
            (Err(error), _) | (_, Err(error)) => {
                report.error = Some(error);
                return finish_report(report, started_at);
            }
        };

    let batch: Vec<(String, String)> = {
        let attempts = lock_attempts();
        let (eligible, exhausted): (Vec<&&MediaItem>, Vec<&&MediaItem>) =
            candidates.iter().partition(|item| {
                attempts
                    .get(&(master.id.clone(), item.id.clone()))
                    .copied()
                    .unwrap_or(0)
                    < MAX_ATTEMPTS_PER_ITEM
            });
        report.skipped_after_retries = exhausted.len();
        eligible
            .into_iter()
            .take(config.max_items)
            .map(|item| (item.id.clone(), item.path.clone()))
            .collect()
    };
    if batch.is_empty() {
        return finish_report(report, started_at);
    }

    let api = match JellyfinApi::new(&master.jellyfin) {
        Ok(api) => api,
        Err(error) => {
            report.error = Some(error.to_string());
            return finish_report(report, started_at);
        }
    };

    info!(
        master = %master.id,
        unprobed = report.unprobed_before,
        batch = batch.len(),
        "Asking Jellyfin to re-probe items that have no media information."
    );

    let mut requested: Vec<String> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    for (id, path) in &batch {
        report.attempted += 1;
        match api.refresh_item_media_info(id).await {
            Ok(()) => requested.push(id.clone()),
            Err(error) => {
                rejected.push(id.clone());
                warn!(master = %master.id, %error, path = %path, "Media-info refresh request failed.");
                report
                    .error
                    .get_or_insert_with(|| format!("refresh request failed for '{path}': {error}"));
            }
        }
    }
    report.requested = requested.len();

    // A rejected request still consumes an attempt. Count it even when no
    // requests were accepted and there is consequently nothing to poll.
    for id in &rejected {
        record_attempt(&master.id, id);
    }

    if requested.is_empty() {
        return finish_report(report, started_at);
    }

    let mut pending: HashSet<String> = requested.iter().cloned().collect();
    let deadline = Instant::now() + timeout;
    loop {
        tokio::time::sleep(poll_interval).await;

        let ids: Vec<String> = pending.iter().cloned().collect();
        match api.load_item_runtimes(&ids).await {
            Ok(runtimes) => {
                for (id, runtime) in runtimes {
                    if runtime.is_some_and(|ticks| ticks > 0) {
                        pending.remove(&id);
                    }
                }
            }
            Err(error) => {
                warn!(master = %master.id, %error, "Could not check media-info repair progress.");
                report
                    .error
                    .get_or_insert_with(|| format!("progress check failed: {error}"));
            }
        }

        if pending.is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            report.timed_out = true;
            break;
        }
    }

    {
        let mut attempts = lock_attempts();
        for id in &requested {
            let key = (master.id.clone(), id.clone());
            if pending.contains(id) {
                *attempts.entry(key).or_insert(0) += 1;
            } else {
                attempts.remove(&key);
            }
        }
    }

    report.repaired = requested.len() - pending.len();
    report.unprobed_after = report.unprobed_before.saturating_sub(report.repaired);
    if !pending.is_empty() && report.error.is_none() {
        report.error = Some(format!(
            "{} of {} re-probed items still have no media information after {:?}",
            pending.len(),
            requested.len(),
            timeout
        ));
    }

    info!(
        master = %master.id,
        requested = report.requested,
        repaired = report.repaired,
        remaining = report.unprobed_after,
        "Media-info repair finished."
    );
    finish_report(report, started_at)
}

fn finish_report(mut report: RepairReport, started_at: Instant) -> RepairReport {
    report.duration_ms = Some(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX));
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(
        id: &str,
        kind: MediaType,
        path: &str,
        runtime: Option<i64>,
        created: &str,
    ) -> MediaItem {
        MediaItem {
            id: id.to_string(),
            item_type: kind,
            name: id.to_string(),
            path: path.to_string(),
            size: None,
            date_created: Some(created.parse().expect("timestamp")),
            date_last_content_added: None,
            premiere_date: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            runtime_ticks: runtime,
            played: false,
            play_count: 0,
        }
    }

    #[test]
    fn unprobed_means_a_movie_or_episode_with_a_path_and_no_runtime() {
        let created = "2026-01-01T00:00:00Z";
        assert!(is_unprobed(&item(
            "a",
            MediaType::Episode,
            "/m/a.mkv",
            None,
            created
        )));
        assert!(is_unprobed(&item(
            "b",
            MediaType::Movie,
            "/m/b.mkv",
            Some(0),
            created
        )));
        assert!(!is_unprobed(&item(
            "c",
            MediaType::Movie,
            "/m/c.mkv",
            Some(1),
            created
        )));
        assert!(!is_unprobed(&item(
            "d",
            MediaType::Series,
            "/m/d",
            None,
            created
        )));
        assert!(!is_unprobed(&item(
            "e",
            MediaType::Episode,
            "",
            None,
            created
        )));
    }

    #[test]
    fn unprobed_items_are_newest_first() {
        let master: MasterConfig = serde_yaml::from_str(
            r#"
id: test-master
type: jellyfin
jellyfin:
  url: "http://127.0.0.1:8096"
  api_key: test
  user_id: test
path_mappings:
  - jellyfin: /m
    local: /mnt/media
"#,
        )
        .expect("master config");

        let library = MediaLibrary {
            items: vec![
                item(
                    "old",
                    MediaType::Episode,
                    "/m/old.mkv",
                    None,
                    "2026-01-01T00:00:00Z",
                ),
                item(
                    "ok",
                    MediaType::Episode,
                    "/m/ok.mkv",
                    Some(5),
                    "2026-03-01T00:00:00Z",
                ),
                item(
                    "new",
                    MediaType::Episode,
                    "/m/new.mkv",
                    None,
                    "2026-02-01T00:00:00Z",
                ),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };
        let ids: Vec<&str> = unprobed_items(&master, &library)
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(ids, ["new", "old"]);
    }

    #[test]
    fn unprobed_items_only_include_mapped_non_excluded_paths() {
        let master: MasterConfig = serde_yaml::from_str(
            r#"
id: scope-test-master
type: jellyfin
jellyfin:
  url: "http://127.0.0.1:8096"
  api_key: test
  user_id: test
path_mappings:
  - jellyfin: /media
    local: /mnt/media
exclude:
  - ignored
"#,
        )
        .expect("master config");

        let created = "2026-01-01T00:00:00Z";
        let library = MediaLibrary {
            items: vec![
                item(
                    "managed",
                    MediaType::Movie,
                    "/media/movies/managed.mkv",
                    None,
                    created,
                ),
                item(
                    "unmapped",
                    MediaType::Episode,
                    "/exfat2/tv/unmapped.mkv",
                    None,
                    created,
                ),
                item(
                    "excluded-directory",
                    MediaType::Movie,
                    "/media/ignored/movie.mkv",
                    None,
                    created,
                ),
                item(
                    "excluded-descendant",
                    MediaType::Episode,
                    "/media/ignored/nested/episode.mkv",
                    None,
                    created,
                ),
                item(
                    "similar-name-not-excluded",
                    MediaType::Movie,
                    "/media/ignored-media/movie.mkv",
                    None,
                    created,
                ),
                item(
                    "probed",
                    MediaType::Movie,
                    "/media/movies/probed.mkv",
                    Some(1),
                    created,
                ),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let ids: Vec<&str> = unprobed_items(&master, &library)
            .iter()
            .map(|item| item.id.as_str())
            .collect();

        let mut ids = ids;
        let mut expected = vec!["managed", "similar-name-not-excluded"];
        ids.sort_unstable();
        expected.sort_unstable();

        assert_eq!(ids, expected);
    }

    #[test]
    fn retry_attempts_are_scoped_to_master_and_item() {
        let item_id = "retry-scope-regression-item";
        let master_a = "retry-scope-regression-master-a";
        let master_b = "retry-scope-regression-master-b";

        record_attempt(master_a, item_id);

        assert_eq!(attempt_count(master_a, item_id), 1);
        assert_eq!(attempt_count(master_b, item_id), 0);
    }

    #[test]
    fn three_failed_requests_exhaust_the_retry_budget() {
        let master_id = "rejected-request-regression-master";
        let item_id = "rejected-request-regression-item";

        for expected in 1..=MAX_ATTEMPTS_PER_ITEM {
            record_attempt(master_id, item_id);
            assert_eq!(attempt_count(master_id, item_id), expected);
        }

        assert!(attempt_count(master_id, item_id) >= MAX_ATTEMPTS_PER_ITEM);
    }

    #[test]
    fn repair_config_validation() {
        assert!(MediaInfoRepairConfig::default().validate().is_ok());
        assert!(
            MediaInfoRepairConfig {
                max_items: 0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            MediaInfoRepairConfig {
                timeout: "0s".into(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            MediaInfoRepairConfig {
                poll_interval: "soon".into(),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn status_records_count_based_outcomes_and_preserves_errors() {
        let mut status = crate::status::MediaInfoRepairStatus::default();
        let mut report = RepairReport {
            unprobed_before: 10,
            attempted: 10,
            requested: 10,
            repaired: 10,
            unprobed_after: 0,
            ..RepairReport::default()
        };

        status.record(&report);
        assert_eq!(status.last_outcome.as_deref(), Some("succeeded"));
        assert_eq!(status.last_attempted, 10);
        assert_eq!(status.last_requested, 10);
        assert_eq!(status.unprobed_items, Some(0));

        // A transient progress-check error must not override full success.
        report.error = Some("progress check failed".to_string());
        status.record(&report);
        assert_eq!(status.last_outcome.as_deref(), Some("succeeded"));
        assert_eq!(status.last_error.as_deref(), Some("progress check failed"));

        // One rejected request makes 49/50 repaired a partial result.
        report.attempted = 50;
        report.requested = 49;
        report.repaired = 49;
        report.unprobed_after = 1;
        report.error = Some("one refresh request failed".to_string());
        status.record(&report);
        assert_eq!(status.last_outcome.as_deref(), Some("partial"));
        assert_eq!(status.last_attempted, 50);
        assert_eq!(status.last_requested, 49);
        assert_eq!(
            status.last_error.as_deref(),
            Some("one refresh request failed")
        );

        report.repaired = 4;
        report.unprobed_after = 46;
        status.record(&report);
        assert_eq!(status.last_outcome.as_deref(), Some("partial"));

        report.repaired = 0;
        status.record(&report);
        assert_eq!(status.last_outcome.as_deref(), Some("failed"));

        // A timeout is diagnostic; the outcome still reflects the counts.
        report.repaired = 4;
        report.timed_out = true;
        status.record(&report);
        assert_eq!(status.last_outcome.as_deref(), Some("partial"));
        assert_eq!(status.last_timed_out, Some(true));

        let nothing = RepairReport::default();
        status.record(&nothing);
        assert_eq!(status.last_outcome.as_deref(), Some("nothing_to_do"));

        let setup_failure = RepairReport {
            unprobed_before: 3,
            error: Some("invalid timeout".to_string()),
            ..RepairReport::default()
        };
        status.record(&setup_failure);
        assert_eq!(status.last_outcome.as_deref(), Some("failed"));

        let skipped = RepairReport::skipped(3, "master unavailable".to_string());
        status.record(&skipped);
        assert_eq!(status.last_outcome.as_deref(), Some("skipped"));
    }
}
