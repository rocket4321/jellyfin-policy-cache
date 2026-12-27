use crate::{cache, master_availability, status};
use std::{
    collections::HashMap,
    fmt::Write as FmtWrite,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
};
use tracing::{debug, error, info, warn};

const MAX_HTTP_REQUEST_BYTES: usize = 8192;
const MAX_HTTP_CONNECTIONS: usize = 32;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct Ipv4Subnet {
    network: u32,
    mask: u32,
}

impl Ipv4Subnet {
    fn contains(self, address: IpAddr) -> bool {
        match address {
            IpAddr::V4(address) => u32::from(address) & self.mask == self.network,
            IpAddr::V6(_) => false,
        }
    }
}

pub fn parse_ipv4_subnet(value: &str) -> Result<Ipv4Subnet, String> {
    let (address, prefix) = value
        .split_once('/')
        .ok_or_else(|| format!("Invalid IPv4 subnet '{value}': expected address/prefix"))?;

    let address: Ipv4Addr = address
        .parse()
        .map_err(|_| format!("Invalid IPv4 address in subnet '{value}'"))?;
    let prefix: u8 = prefix
        .parse()
        .map_err(|_| format!("Invalid prefix length in subnet '{value}'"))?;

    if prefix > 32 {
        return Err(format!(
            "Invalid IPv4 subnet '{value}': prefix length must be between 0 and 32"
        ));
    }

    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };

    Ok(Ipv4Subnet {
        network: u32::from(address) & mask,
        mask,
    })
}

pub fn load_token_file(path: &std::path::Path) -> Result<Arc<str>, String> {
    let contents = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "failed to read HTTP metrics token file '{}': {error}",
            path.display()
        )
    })?;

    // Permit the conventional trailing newline, but not whitespace in the token.
    let token = contents.trim_end_matches(['\r', '\n']);

    if token.is_empty() || !token.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(format!(
            "HTTP metrics token file '{}' must contain one non-empty printable ASCII token without whitespace",
            path.display()
        ));
    }

    Ok(Arc::<str>::from(token))
}
fn constant_time_token_eq(expected: &str, supplied: &str) -> bool {
    let expected = expected.as_bytes();
    let supplied = supplied.as_bytes();

    let mut difference = expected.len() ^ supplied.len();

    for index in 0..expected.len().max(supplied.len()) {
        let left = expected.get(index).copied().unwrap_or(0);
        let right = supplied.get(index).copied().unwrap_or(0);

        difference |= usize::from(left ^ right);
    }

    difference == 0
}

#[derive(Default)]
struct CacheStatValues {
    size: Option<u64>,
    file_count: Option<usize>,
    size_last_success: Option<i64>,
    file_count_last_success: Option<i64>,
}

#[derive(Default)]
struct CacheStatsState {
    stats: HashMap<String, CacheStatValues>,
    errors: HashMap<String, (u64, u64)>,
    updated_at: Option<Instant>,
}

pub struct StatusSnapshotProvider {
    status: Arc<Mutex<status::RuntimeStatus>>,
    cache_stores: tokio::sync::RwLock<HashMap<String, cache::CacheStore>>,
    availability: Arc<master_availability::MasterAvailabilityManager>,
    cache_stats: Mutex<CacheStatsState>,
    cache_stats_ttl: Duration,
}

impl StatusSnapshotProvider {
    pub fn new_with_cache_stats_ttl(
        status: Arc<Mutex<status::RuntimeStatus>>,
        cache_stores: HashMap<String, cache::CacheStore>,
        availability: Arc<master_availability::MasterAvailabilityManager>,
        cache_stats_ttl: Duration,
    ) -> Self {
        Self {
            status,
            cache_stores: tokio::sync::RwLock::new(cache_stores),
            availability,
            cache_stats: Mutex::new(CacheStatsState::default()),
            cache_stats_ttl,
        }
    }
    pub async fn update_cache_stores(&self, cache_stores: HashMap<String, cache::CacheStore>) {
        // Keep the same lock order as snapshot(): cache_stats, then cache_stores.
        let mut cache_stats = self.cache_stats.lock().await;
        let mut stores = self.cache_stores.write().await;

        *stores = cache_stores;
        *cache_stats = CacheStatsState::default();
    }
    pub async fn snapshot(&self) -> status::StatusSnapshot {
        let mut cache_stats = self.cache_stats.lock().await;

        let stats_expired = cache_stats
            .updated_at
            .is_none_or(|updated| updated.elapsed() >= self.cache_stats_ttl);

        if stats_expired {
            let stores: Vec<_> = self
                .cache_stores
                .read()
                .await
                .iter()
                .map(|(id, store)| (id.clone(), store.clone()))
                .collect();

            match tokio::task::spawn_blocking(move || {
                stores
                    .into_iter()
                    .map(|(id, store)| (id, store.size_and_file_count()))
                    .collect::<Vec<_>>()
            })
            .await
            {
                Ok(results) => {
                    let measured_at = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()
                        .and_then(|duration| i64::try_from(duration.as_secs()).ok());

                    for (id, result) in results {
                        match result {
                            Ok((size, file_count)) => {
                                let values = cache_stats.stats.entry(id).or_default();
                                values.size = Some(size);
                                values.file_count = Some(file_count);
                                if let Some(timestamp) = measured_at {
                                    values.size_last_success = Some(timestamp);
                                    values.file_count_last_success = Some(timestamp);
                                }
                            }
                            Err(error) => {
                                let errors = cache_stats.errors.entry(id.clone()).or_default();
                                errors.0 = errors.0.saturating_add(1);
                                errors.1 = errors.1.saturating_add(1);
                                warn!(
                                    cache = %id,
                                    %error,
                                    "Failed to read cache statistics"
                                );
                            }
                        }
                    }

                    // Individual scan failures are counted and retried
                    // on the next normal cache-stat refresh.
                    cache_stats.updated_at = Some(Instant::now());
                }
                Err(error) => {
                    warn!("Cache statistics task failed: {error}");
                }
            }
        }

        let stats = cache_stats
            .stats
            .iter()
            .map(|(id, values)| (id.clone(), (values.size, values.file_count)))
            .collect::<HashMap<_, _>>();
        let last_success = cache_stats
            .stats
            .iter()
            .map(|(id, values)| {
                (
                    id.clone(),
                    (values.size_last_success, values.file_count_last_success),
                )
            })
            .collect::<HashMap<_, _>>();
        let errors = cache_stats.errors.clone();
        drop(cache_stats);

        let availability_statuses = self.availability.statuses().await;
        let mut status_guard = self.status.lock().await;

        for item in &availability_statuses {
            if let Some(master) = status_guard
                .masters
                .iter_mut()
                .find(|master| master.id == item.id)
            {
                master.availability_state = item.state.clone();
                master.manual_offline = item.manual_offline;
                master.orchestrator_started = item.orchestrator_started;
                master.last_transition_at = item.last_transition_at;
                master.last_detected_online = item.last_detected_online;
                master.last_detected_at = item.last_detected_at;
                master.idle_seconds = item.idle_seconds;
                master.idle_deactivations = item.idle_deactivations;
            }
        }

        for cache in &mut status_guard.caches {
            if let Some((size, file_count)) = stats.get(&cache.id) {
                if let Some(size) = size {
                    cache.size = *size;
                }
                if let Some(file_count) = file_count {
                    cache.file_count = *file_count;
                }
            }
        }

        let mut snapshot = status_guard.snapshot();
        snapshot.cache_stats_errors = errors;
        snapshot.cache_stats_last_success = last_success;

        snapshot.playback_gate = crate::playback_gate::metrics_snapshot();

        // Staging caches keep their own counters; master idle time comes from
        // the availability manager.
        snapshot.staging_caches = crate::staging::registry().snapshots();

        for cache in &mut snapshot.staging_caches {
            for master in &mut cache.masters {
                if let Some(item) = availability_statuses
                    .iter()
                    .find(|item| item.id == master.id)
                {
                    master.idle_seconds = item.idle_seconds;
                    master.idle_deactivations = item.idle_deactivations;
                }
            }
        }

        snapshot
    }
}

pub fn validate_metrics_path(path: &str) -> Result<(), String> {
    let valid = path.starts_with('/')
        && path != "/"
        && !path.ends_with('/')
        && !path.contains("//")
        && !path.contains(['?', '#'])
        && !path.chars().any(char::is_whitespace)
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .skip(1)
            .all(|part| !part.is_empty() && part != "." && part != "..");

    if valid {
        Ok(())
    } else {
        Err(format!(
            "Invalid HTTP metrics path '{path}': expected an absolute URL path without a trailing slash, query, fragment, whitespace, or dot segments"
        ))
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}

fn sample(
    output: &mut String,
    name: &str,
    labels: &[(&str, String)],
    value: impl std::fmt::Display,
) {
    let _ = write!(output, "{name}");
    if !labels.is_empty() {
        output.push('{');
        for (index, (key, value)) in labels.iter().enumerate() {
            if index != 0 {
                output.push(',');
            }
            let _ = write!(output, "{key}=\"{}\"", escape_label(value));
        }
        output.push('}');
    }
    let _ = writeln!(output, " {value}");
}

fn family(output: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(output, "# HELP {name} {help}");
    let _ = writeln!(output, "# TYPE {name} {kind}");
}

pub fn render_prometheus(snapshot: &status::StatusSnapshot) -> String {
    let mut output = String::with_capacity(8192);

    family(
        &mut output,
        "jpc_build_info",
        "gauge",
        "Build information; the version label identifies this build.",
    );
    sample(
        &mut output,
        "jpc_build_info",
        &[("version", env!("CARGO_PKG_VERSION").to_string())],
        1,
    );

    family(
        &mut output,
        "jpc_process_up",
        "gauge",
        "Whether the process is running.",
    );
    sample(
        &mut output,
        "jpc_process_up",
        &[],
        u8::from(matches!(snapshot.state, status::ProcessState::Running)),
    );

    family(
        &mut output,
        "jpc_process_state",
        "gauge",
        "Current process state; one state is 1.",
    );
    let active_state = match snapshot.state {
        status::ProcessState::Starting => "starting",
        status::ProcessState::Loading => "loading",
        status::ProcessState::Running => "running",
        status::ProcessState::Stopping => "stopping",
    };

    for state in ["starting", "loading", "running", "stopping"] {
        sample(
            &mut output,
            "jpc_process_state",
            &[("state", state.to_string())],
            u8::from(state == active_state),
        );
    }

    family(&mut output, "jpc_process_pid", "gauge", "Process ID.");
    sample(&mut output, "jpc_process_pid", &[], snapshot.pid);

    family(
        &mut output,
        "jpc_process_start_time_seconds",
        "gauge",
        "Process start time as Unix time.",
    );
    sample(
        &mut output,
        "jpc_process_start_time_seconds",
        &[],
        snapshot.started_at.timestamp().as_second(),
    );

    family(
        &mut output,
        "jpc_process_uptime_seconds",
        "gauge",
        "Process uptime in seconds.",
    );
    sample(
        &mut output,
        "jpc_process_uptime_seconds",
        &[],
        jiff::ZonedDateTime::now()
            .duration_since(&snapshot.started_at)
            .as_secs()
            .max(0),
    );

    family(
        &mut output,
        "jpc_view_mounted",
        "gauge",
        "Whether a view is mounted.",
    );
    family(
        &mut output,
        "jpc_view_selected_files",
        "gauge",
        "Number of files selected for a view.",
    );
    family(
        &mut output,
        "jpc_view_cached_files",
        "gauge",
        "Number of selected files currently cached for a view.",
    );
    family(
        &mut output,
        "jpc_view_actual_files",
        "gauge",
        "Actual number of files exposed by a view.",
    );

    for view in &snapshot.views {
        let labels = [("view", view.id.clone())];
        sample(
            &mut output,
            "jpc_view_mounted",
            &labels,
            u8::from(view.mounted),
        );
        sample(
            &mut output,
            "jpc_view_selected_files",
            &labels,
            view.selected_count,
        );
        sample(
            &mut output,
            "jpc_view_cached_files",
            &labels,
            view.cached_count,
        );
        sample(
            &mut output,
            "jpc_view_actual_files",
            &labels,
            view.actual_count,
        );
    }

    family(
        &mut output,
        "jpc_cache_size_bytes",
        "gauge",
        "Total cache size in bytes.",
    );
    family(
        &mut output,
        "jpc_cache_files",
        "gauge",
        "Number of files in a cache.",
    );
    for cache in &snapshot.caches {
        let labels = [("cache", cache.id.clone())];
        sample(&mut output, "jpc_cache_size_bytes", &labels, cache.size);
        sample(&mut output, "jpc_cache_files", &labels, cache.file_count);
    }

    family(
        &mut output,
        "jpc_cache_stats_last_success_timestamp_seconds",
        "gauge",
        "Unix timestamp of the last successful cache-stat measurement.",
    );

    for (cache_id, (size_at, file_count_at)) in &snapshot.cache_stats_last_success {
        if let Some(timestamp) = size_at {
            sample(
                &mut output,
                "jpc_cache_stats_last_success_timestamp_seconds",
                &[("cache", cache_id.clone()), ("stat", "size".to_string())],
                timestamp,
            );
        }

        if let Some(timestamp) = file_count_at {
            sample(
                &mut output,
                "jpc_cache_stats_last_success_timestamp_seconds",
                &[
                    ("cache", cache_id.clone()),
                    ("stat", "file_count".to_string()),
                ],
                timestamp,
            );
        }
    }

    family(
        &mut output,
        "jpc_namespace_scan_success",
        "gauge",
        "Whether the latest namespace scan for the target succeeded (1) or failed (0).",
    );
    family(
        &mut output,
        "jpc_namespace_scan_entries",
        "gauge",
        "Number of entries discovered in the latest namespace scan.",
    );
    family(
        &mut output,
        "jpc_namespace_scan_last_completed_timestamp_seconds",
        "gauge",
        "Unix timestamp when the latest namespace scan completed.",
    );
    family(
        &mut output,
        "jpc_namespace_scan_skipped_entries",
        "gauge",
        "Number of intentionally skipped entries in the latest namespace scan.",
    );
    family(
        &mut output,
        "jpc_namespace_scan_directory_cycles",
        "gauge",
        "Number of directory symlink cycles in the latest namespace scan.",
    );
    family(
        &mut output,
        "jpc_master_availability",
        "gauge",
        "Master availability state; one state is 1.",
    );
    family(
        &mut output,
        "jpc_master_manual_offline",
        "gauge",
        "Whether a master is manually marked offline.",
    );
    family(
        &mut output,
        "jpc_master_orchestrator_started",
        "gauge",
        "Whether the master orchestrator has started.",
    );
    family(
        &mut output,
        "jpc_master_idle_seconds",
        "gauge",
        "Seconds since the master last had an active file lease; absent while leases are held.",
    );
    family(
        &mut output,
        "jpc_master_idle_deactivations_total",
        "counter",
        "Masters deactivated automatically after being idle.",
    );
    family(
        &mut output,
        "jpc_reconciliation_blocked_by_deletion_limit",
        "gauge",
        "Whether the latest cache reconciliation attempt was blocked by its deletion limit.",
    );
    sample(
        &mut output,
        "jpc_reconciliation_blocked_by_deletion_limit",
        &[],
        u8::from(snapshot.reconciliation_blocked_by_deletion_limit),
    );
    for scan in &snapshot.namespace_scans {
        let labels = [("target", scan.target.clone())];
        sample(
            &mut output,
            "jpc_namespace_scan_success",
            &labels,
            u8::from(scan.outcome == "success"),
        );
        sample(
            &mut output,
            "jpc_namespace_scan_entries",
            &labels,
            scan.entries_discovered,
        );
        sample(
            &mut output,
            "jpc_namespace_scan_last_completed_timestamp_seconds",
            &labels,
            scan.completed_at.as_second(),
        );
        sample(
            &mut output,
            "jpc_namespace_scan_skipped_entries",
            &labels,
            scan.skipped_entries,
        );
        sample(
            &mut output,
            "jpc_namespace_scan_directory_cycles",
            &labels,
            scan.directory_cycles,
        );
    }

    for master in &snapshot.masters {
        for state in [
            "unknown",
            "available",
            "unavailable",
            "manual_offline",
            "starting",
            "shutting_down",
            "shutdown_failed",
            "shutdown_unconfirmed",
        ] {
            let labels = [("master", master.id.clone()), ("state", state.to_string())];
            sample(
                &mut output,
                "jpc_master_availability",
                &labels,
                u8::from(master.availability_state == state),
            );
        }
        let labels = [("master", master.id.clone())];
        sample(
            &mut output,
            "jpc_master_manual_offline",
            &labels,
            u8::from(master.manual_offline),
        );
        sample(
            &mut output,
            "jpc_master_orchestrator_started",
            &labels,
            u8::from(master.orchestrator_started),
        );
        if let Some(idle_seconds) = master.idle_seconds {
            sample(
                &mut output,
                "jpc_master_idle_seconds",
                &labels,
                idle_seconds,
            );
        }
        sample(
            &mut output,
            "jpc_master_idle_deactivations_total",
            &labels,
            master.idle_deactivations,
        );
    }

    for (name, kind, help) in [
        (
            "jpc_staging_copies_started_total",
            "counter",
            "Demand copies started into a staging cache.",
        ),
        (
            "jpc_staging_copies_completed_total",
            "counter",
            "Demand copies completed.",
        ),
        (
            "jpc_staging_copies_failed_total",
            "counter",
            "Demand copies that failed.",
        ),
        (
            "jpc_staging_copies_cancelled_total",
            "counter",
            "Demand copies cancelled before completion.",
        ),
        (
            "jpc_staging_copies_skipped_total",
            "counter",
            "Demand copies not started (no space, too large, busy, or backing off).",
        ),
        (
            "jpc_staging_copies_in_progress",
            "gauge",
            "Demand copies currently running.",
        ),
        (
            "jpc_staging_handles_swapped_total",
            "counter",
            "Open file handles switched from the master to a staged copy.",
        ),
        (
            "jpc_staging_bytes_copied_total",
            "counter",
            "Bytes copied into the staging cache.",
        ),
        (
            "jpc_staging_evictions_total",
            "counter",
            "Staged files evicted by least-recent read access.",
        ),
        (
            "jpc_staging_promotions_total",
            "counter",
            "Staged files promoted into a policy cache.",
        ),
        (
            "jpc_staging_files",
            "gauge",
            "Files currently held in the staging cache.",
        ),
        (
            "jpc_staging_bytes",
            "gauge",
            "Bytes currently held in the staging cache.",
        ),
        (
            "jpc_staging_master_idle_seconds",
            "gauge",
            "Seconds a master served by the staging cache has had no active file lease.",
        ),
    ] {
        family(&mut output, name, kind, help);
    }

    for cache in &snapshot.staging_caches {
        let labels = [("cache", cache.id.clone())];

        sample(
            &mut output,
            "jpc_staging_copies_started_total",
            &labels,
            cache.copies_started,
        );
        sample(
            &mut output,
            "jpc_staging_copies_completed_total",
            &labels,
            cache.copies_completed,
        );
        sample(
            &mut output,
            "jpc_staging_copies_failed_total",
            &labels,
            cache.copies_failed,
        );
        sample(
            &mut output,
            "jpc_staging_copies_cancelled_total",
            &labels,
            cache.copies_cancelled,
        );
        sample(
            &mut output,
            "jpc_staging_copies_skipped_total",
            &labels,
            cache.copies_skipped,
        );
        sample(
            &mut output,
            "jpc_staging_copies_in_progress",
            &labels,
            cache.copies_in_progress,
        );
        sample(
            &mut output,
            "jpc_staging_handles_swapped_total",
            &labels,
            cache.handles_swapped,
        );
        sample(
            &mut output,
            "jpc_staging_bytes_copied_total",
            &labels,
            cache.bytes_copied,
        );
        sample(
            &mut output,
            "jpc_staging_evictions_total",
            &labels,
            cache.evictions,
        );
        sample(
            &mut output,
            "jpc_staging_promotions_total",
            &labels,
            cache.promotions,
        );
        sample(
            &mut output,
            "jpc_staging_files",
            &labels,
            cache.staged_files,
        );
        sample(
            &mut output,
            "jpc_staging_bytes",
            &labels,
            cache.staged_bytes,
        );

        for master in &cache.masters {
            if let Some(idle_seconds) = master.idle_seconds {
                let labels = [("cache", cache.id.clone()), ("master", master.id.clone())];
                sample(
                    &mut output,
                    "jpc_staging_master_idle_seconds",
                    &labels,
                    idle_seconds,
                );
            }
        }
    }

    let io = &snapshot.io_stats;
    let counters = [
        ("jpc_files_copied_total", "Files copied.", io.files_copied),
        ("jpc_bytes_copied_total", "Bytes copied.", io.bytes_copied),
        (
            "jpc_cache_reads_total",
            "Cache read operations.",
            io.cache_reads,
        ),
        (
            "jpc_cache_read_bytes_total",
            "Bytes read from cache.",
            io.cache_read_bytes,
        ),
        (
            "jpc_master_reads_total",
            "Master read operations.",
            io.master_reads,
        ),
        (
            "jpc_master_read_bytes_total",
            "Bytes read from masters.",
            io.master_read_bytes,
        ),
        ("jpc_copy_errors_total", "Copy errors.", io.copy_errors),
        (
            "jpc_cache_read_errors_total",
            "Cache read errors.",
            io.cache_read_errors,
        ),
        (
            "jpc_master_read_errors_total",
            "Master read errors.",
            io.master_read_errors,
        ),
    ];
    for (name, help, value) in counters {
        family(&mut output, name, "counter", help);
        sample(&mut output, name, &[], value);
    }

    let time_counters = [
        (
            "jpc_copy_time_seconds_total",
            "Time spent copying in seconds.",
            io.copy_time_ms,
        ),
        (
            "jpc_cache_read_time_seconds_total",
            "Time spent reading cache in seconds.",
            io.cache_read_time_ms,
        ),
        (
            "jpc_master_read_time_seconds_total",
            "Time spent reading masters in seconds.",
            io.master_read_time_ms,
        ),
    ];

    for (name, help, milliseconds) in time_counters {
        family(&mut output, name, "counter", help);
        sample(&mut output, name, &[], milliseconds as f64 / 1000.0);
    }

    let gauges = [
        (
            "jpc_copy_throughput_bytes_per_second",
            "Copy throughput in bytes per second.",
            io.copy_throughput_bytes_per_sec,
        ),
        (
            "jpc_cache_read_throughput_bytes_per_second",
            "Cache read throughput in bytes per second.",
            io.cache_read_throughput_bytes_per_sec,
        ),
        (
            "jpc_master_read_throughput_bytes_per_second",
            "Master read throughput in bytes per second.",
            io.master_read_throughput_bytes_per_sec,
        ),
        (
            "jpc_process_lifetime_peak_active_copies",
            "Maximum concurrent copy operations since process start.",
            io.peak_active_copies as f64,
        ),
        (
            "jpc_process_lifetime_peak_active_cache_reads",
            "Maximum concurrent cache read operations since process start.",
            io.peak_active_cache_reads as f64,
        ),
        (
            "jpc_process_lifetime_peak_active_master_reads",
            "Maximum concurrent master read operations since process start.",
            io.peak_active_master_reads as f64,
        ),
    ];
    for (name, help, value) in gauges {
        family(&mut output, name, "gauge", help);
        sample(&mut output, name, &[], value);
    }

    family(
        &mut output,
        "jpc_cache_validation_files",
        "gauge",
        "Cache validation file counts by result.",
    );
    family(
        &mut output,
        "jpc_cache_validation_last_attempt_timestamp_seconds",
        "gauge",
        "Unix timestamp of the last cache validation attempt.",
    );
    for (cache_id, validation) in &snapshot.cache_validations {
        let values = [
            ("checked", validation.files_checked),
            ("valid", validation.valid_files),
            ("invalid", validation.invalid_files),
            ("missing", validation.missing_files),
            ("size_mismatch", validation.size_mismatches),
            ("modified_mismatch", validation.modified_mismatches),
            ("unreadable", validation.unreadable_files),
            ("permission_error", validation.permission_errors),
        ];
        for (result, value) in values {
            sample(
                &mut output,
                "jpc_cache_validation_files",
                &[("cache", cache_id.clone()), ("result", result.to_string())],
                value,
            );
        }
        if let Some(at) = validation.last_attempt_at {
            sample(
                &mut output,
                "jpc_cache_validation_last_attempt_timestamp_seconds",
                &[("cache", cache_id.clone())],
                at.as_second(),
            );
        }
    }

    family(
        &mut output,
        "jpc_cache_stats_errors_total",
        "counter",
        "Cache-stat measurement errors since process start.",
    );
    for (cache_id, (size_errors, file_count_errors)) in &snapshot.cache_stats_errors {
        sample(
            &mut output,
            "jpc_cache_stats_errors_total",
            &[("cache", cache_id.clone()), ("stat", "size".to_string())],
            size_errors,
        );
        sample(
            &mut output,
            "jpc_cache_stats_errors_total",
            &[
                ("cache", cache_id.clone()),
                ("stat", "file_count".to_string()),
            ],
            file_count_errors,
        );
    }

    family(
        &mut output,
        "jpc_playback_gate_pending",
        "gauge",
        "Distinct playback-gated file requests currently pending across mounts.",
    );
    sample(
        &mut output,
        "jpc_playback_gate_pending",
        &[],
        snapshot.playback_gate.pending,
    );

    family(
        &mut output,
        "jpc_playback_gate_max_pending",
        "gauge",
        "Configured aggregate maximum number of pending playback-gated requests across mounts.",
    );
    sample(
        &mut output,
        "jpc_playback_gate_max_pending",
        &[],
        snapshot.playback_gate.max_pending,
    );

    family(
        &mut output,
        "jpc_playback_gate_oldest_wait_seconds",
        "gauge",
        "Age of the oldest currently pending playback-gated request.",
    );
    sample(
        &mut output,
        "jpc_playback_gate_oldest_wait_seconds",
        &[],
        snapshot.playback_gate.oldest_wait_seconds,
    );

    for (name, help, value) in [
        (
            "jpc_playback_gate_matches_total",
            "Playback-gated requests matched to active Jellyfin sessions.",
            snapshot.playback_gate.matches_total,
        ),
        (
            "jpc_playback_gate_timeouts_total",
            "Playback-gated requests completed because their wait timed out.",
            snapshot.playback_gate.timeouts_total,
        ),
        (
            "jpc_playback_gate_poll_errors_total",
            "Failed Jellyfin session-poll calls made by the playback gate.",
            snapshot.playback_gate.poll_errors_total,
        ),
        (
            "jpc_playback_gate_capacity_evictions_total",
            "Pending playback-gated requests evicted to admit newer requests.",
            snapshot.playback_gate.capacity_evictions_total,
        ),
        (
            "jpc_playback_gate_capacity_bypasses_total",
            "Playback-gated requests bypassed because all pending entries were activating.",
            snapshot.playback_gate.capacity_bypasses_total,
        ),
    ] {
        family(&mut output, name, "counter", help);
        sample(&mut output, name, &[], value);
    }

    output
}

pub async fn run_http_server(
    listener: TcpListener,
    metrics_path: String,
    provider: Arc<StatusSnapshotProvider>,
    allowed_subnet: Ipv4Subnet,
    token: Option<Arc<str>>,
) {
    let address: SocketAddr = match listener.local_addr() {
        Ok(address) => address,
        Err(error) => {
            error!("Failed to get HTTP metrics listener address: {error}");
            return;
        }
    };

    info!("HTTP metrics server listening at http://{address}{metrics_path}");

    let connection_limit = Arc::new(Semaphore::new(MAX_HTTP_CONNECTIONS));

    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let permit = match Arc::clone(&connection_limit).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        debug!(
                            "Dropping HTTP metrics connection from {peer}: connection limit reached"
                        );
                        drop(stream);
                        continue;
                    }
                };

                let path = metrics_path.clone();
                let provider = Arc::clone(&provider);
                let token = token.clone();

                tokio::spawn(async move {
                    let _permit = permit;

                    if let Err(error) = handle_http_connection(
                        stream,
                        &path,
                        provider,
                        peer.ip(),
                        allowed_subnet,
                        token.as_deref(),
                    )
                    .await
                    {
                        debug!("HTTP metrics connection from {peer} failed: {error}");
                    }
                });
            }
            Err(error) => {
                error!("HTTP metrics accept failed: {error}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn handle_http_connection(
    mut stream: TcpStream,
    metrics_path: &str,
    provider: Arc<StatusSnapshotProvider>,
    peer_ip: IpAddr,
    allowed_subnet: Ipv4Subnet,
    token: Option<&str>,
) -> std::io::Result<()> {
    // Keep the existing IPv4 subnet restriction.
    if !allowed_subnet.contains(peer_ip) {
        return write_http_response(
            &mut stream,
            "403 Forbidden",
            "text/plain; charset=utf-8",
            "Forbidden\n",
        )
        .await;
    }

    let request = tokio::time::timeout(HTTP_IO_TIMEOUT, async {
        let mut request = Vec::with_capacity(512);
        let mut chunk = [0u8; 512];

        loop {
            let count = stream.read(&mut chunk).await?;

            if count == 0 {
                break;
            }

            request.extend_from_slice(&chunk[..count]);

            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }

            if request.len() > MAX_HTTP_REQUEST_BYTES {
                break;
            }
        }

        Ok::<_, std::io::Error>(request)
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP request timed out"))??;

    let request_text = String::from_utf8_lossy(&request);

    // Authenticate before checking the method/path or rendering metrics.
    if let Some(expected_token) = token {
        let authorization_headers: Vec<&str> = request_text
            .split("\r\n")
            .skip(1)
            .take_while(|line| !line.is_empty())
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;

                if name.trim().eq_ignore_ascii_case("authorization") {
                    Some(value.trim())
                } else {
                    None
                }
            })
            .collect();

        let authenticated = if authorization_headers.len() == 1 {
            authorization_headers[0]
                .split_once(' ')
                .is_some_and(|(scheme, supplied)| {
                    scheme.eq_ignore_ascii_case("Bearer")
                        && constant_time_token_eq(expected_token, supplied.trim_start_matches(' '))
                })
        } else {
            false
        };

        if !authenticated {
            return write_http_response_with_headers(
                &mut stream,
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                &[("WWW-Authenticate", "Bearer")],
                "Unauthorized\n",
            )
            .await;
        }
    }

    let request_line = request_text.lines().next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or_default();

    let (status_line, content_type, body) = if request.len() > MAX_HTTP_REQUEST_BYTES
        || !request_text.contains("\r\n\r\n")
        || (version != "HTTP/1.1" && version != "HTTP/1.0")
    {
        (
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "Bad Request\n".to_string(),
        )
    } else if method != "GET" {
        (
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "Method Not Allowed\n".to_string(),
        )
    } else if target != metrics_path {
        (
            "404 Not Found",
            "text/plain; charset=utf-8",
            "Not Found\n".to_string(),
        )
    } else {
        let snapshot = provider.snapshot().await;

        (
            "200 OK",
            "text/plain; version=0.0.4; charset=utf-8",
            render_prometheus(&snapshot),
        )
    };

    write_http_response(&mut stream, status_line, content_type, &body).await
}

async fn write_http_response(
    stream: &mut TcpStream,
    status_line: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    write_http_response_with_headers(stream, status_line, content_type, &[], body).await
}

async fn write_http_response_with_headers(
    stream: &mut TcpStream,
    status_line: &str,
    content_type: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<()> {
    let additional_headers = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect::<String>();

    let response = format!(
        "HTTP/1.1 {status_line}\r\n\
         {additional_headers}\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );

    tokio::time::timeout(HTTP_IO_TIMEOUT, async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    })
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "HTTP response write or shutdown timed out",
        )
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_status_snapshot(
        state: status::ProcessState,
        availability_state: &str,
    ) -> status::StatusSnapshot {
        status::StatusSnapshot {
            pid: 1234,
            started_at: jiff::ZonedDateTime::now(),
            state,
            uptime: "1 hour".to_string(),
            views: Vec::new(),
            reflections: Vec::new(),
            caches: vec![status::CacheStatus {
                id: "cache-a".to_string(),
                path: "/cache-a".to_string(),
                size: 1024,
                file_count: 5,
            }],
            staging_caches: Vec::new(),
            playback_gate: status::PlaybackGateMetrics {
                pending: 2,
                max_pending: 8,
                oldest_wait_seconds: 3.5,
                matches_total: 7,
                timeouts_total: 4,
                poll_errors_total: 5,
                capacity_evictions_total: 9,
                capacity_bypasses_total: 10,
            },
            masters: vec![status::MasterStatus {
                id: "master-a".to_string(),
                library_source: "live".to_string(),
                library_snapshot_saved_at: None,
                availability_state: availability_state.to_string(),
                manual_offline: false,
                orchestrator_started: true,
                last_transition_at: None,
                last_detected_online: Some(true),
                last_detected_at: None,
                idle_seconds: None,
                idle_deactivations: 0,
                jellyfin_library_snapshot: status::SnapshotDatasetStatus::new(None),
                master_metadata_snapshot: status::SnapshotDatasetStatus::new(None),
                jellyfin_library_scan: status::JellyfinLibraryScanStatus::default(),
                media_info_repair: status::MediaInfoRepairStatus::default(),
                jellyfin_followup_tasks: Vec::new(),
            }],
            io_stats: crate::io_stats::IoStatsSnapshot {
                copy_time_ms: 1500,
                cache_read_time_ms: 250,
                master_read_time_ms: 3750,
                peak_active_copies: 3,
                peak_active_cache_reads: 4,
                peak_active_master_reads: 5,
                ..Default::default()
            },
            cache_validations: std::collections::HashMap::new(),
            refresh: None,
            namespace_scans: vec![status::NamespaceScanStatus {
                target: "master-a".to_string(),
                completed_at: jiff::Timestamp::from_second(1_700_000_200).unwrap(),
                outcome: "success".to_string(),
                entries_discovered: 12,
                skipped_entries: 3,
                directory_cycles: 1,
                error: None,
            }],
            reconciliation_blocked_by_deletion_limit: false,
            cache_stats_errors: std::collections::HashMap::from([("cache-a".to_string(), (2, 3))]),
            cache_stats_last_success: std::collections::HashMap::from([(
                "cache-a".to_string(),
                (Some(1_700_000_000), Some(1_700_000_100)),
            )]),
            reconciliation_error: None,
            full_reload_error: None,
        }
    }

    #[test]
    fn status_snapshot_serializes_playback_gate_metrics() {
        let snapshot = test_status_snapshot(status::ProcessState::Running, "available");
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["playback_gate"]["pending"], 2);
        assert_eq!(json["playback_gate"]["oldest_wait_seconds"], 3.5);
        assert_eq!(json["playback_gate"]["matches_total"], 7);
        assert_eq!(json["playback_gate"]["timeouts_total"], 4);
        assert_eq!(json["playback_gate"]["poll_errors_total"], 5);
    }

    #[test]
    fn prometheus_renderer_emits_all_process_states_consistently() {
        let states = [
            (status::ProcessState::Starting, "starting"),
            (status::ProcessState::Loading, "loading"),
            (status::ProcessState::Running, "running"),
            (status::ProcessState::Stopping, "stopping"),
        ];

        for (active_state, expected_state) in states {
            let output = render_prometheus(&test_status_snapshot(active_state, "available"));

            for (_, state) in states {
                let expected_value = u8::from(state == expected_state);
                let expected = format!("jpc_process_state{{state=\"{state}\"}} {expected_value}");

                assert!(
                    output.contains(&expected),
                    "missing {expected:?} for active state {expected_state:?}"
                );
            }

            assert!(output.contains(&format!(
                "jpc_process_up {}",
                u8::from(matches!(active_state, status::ProcessState::Running))
            )));
        }
    }

    #[test]
    fn prometheus_renderer_emits_all_master_availability_states() {
        let states = [
            "unknown",
            "available",
            "unavailable",
            "manual_offline",
            "starting",
            "shutting_down",
            "shutdown_failed",
            "shutdown_unconfirmed",
        ];

        for active_state in states {
            let output = render_prometheus(&test_status_snapshot(
                status::ProcessState::Running,
                active_state,
            ));

            for state in states {
                let expected_value = u8::from(state == active_state);
                let expected = format!(
                    "jpc_master_availability{{master=\"master-a\",state=\"{state}\"}} {expected_value}"
                );

                assert!(
                    output.contains(&expected),
                    "missing {expected:?} for active master state {active_state:?}"
                );
            }
        }
    }

    #[test]
    fn prometheus_renderer_emits_build_time_peak_and_cache_error_metrics() {
        let output = render_prometheus(&test_status_snapshot(
            status::ProcessState::Running,
            "available",
        ));

        let expected_samples = [
            format!(
                "jpc_build_info{{version=\"{}\"}} 1",
                env!("CARGO_PKG_VERSION")
            ),
            "jpc_copy_time_seconds_total 1.5".to_string(),
            "jpc_cache_read_time_seconds_total 0.25".to_string(),
            "jpc_master_read_time_seconds_total 3.75".to_string(),
            "jpc_process_lifetime_peak_active_copies 3".to_string(),
            "jpc_process_lifetime_peak_active_cache_reads 4".to_string(),
            "jpc_process_lifetime_peak_active_master_reads 5".to_string(),
            "jpc_cache_stats_errors_total{cache=\"cache-a\",stat=\"size\"} 2".to_string(),
            "jpc_cache_stats_errors_total{cache=\"cache-a\",stat=\"file_count\"} 3".to_string(),
            "jpc_reconciliation_blocked_by_deletion_limit 0".to_string(),
            "jpc_namespace_scan_success{target=\"master-a\"} 1".to_string(),
            "jpc_namespace_scan_entries{target=\"master-a\"} 12".to_string(),
            "jpc_namespace_scan_last_completed_timestamp_seconds{target=\"master-a\"} 1700000200".to_string(),
            "jpc_namespace_scan_skipped_entries{target=\"master-a\"} 3".to_string(),
            "jpc_namespace_scan_directory_cycles{target=\"master-a\"} 1".to_string(),
            "jpc_playback_gate_pending 2".to_string(),
            "jpc_playback_gate_max_pending 8".to_string(),
            "jpc_playback_gate_oldest_wait_seconds 3.5".to_string(),
            "jpc_playback_gate_matches_total 7".to_string(),
            "jpc_playback_gate_timeouts_total 4".to_string(),
            "jpc_playback_gate_poll_errors_total 5".to_string(),
            "jpc_playback_gate_capacity_evictions_total 9".to_string(),
            "jpc_playback_gate_capacity_bypasses_total 10".to_string(),
            "jpc_cache_stats_last_success_timestamp_seconds{cache=\"cache-a\",stat=\"size\"} 1700000000".to_string(),
            "jpc_cache_stats_last_success_timestamp_seconds{cache=\"cache-a\",stat=\"file_count\"} 1700000100".to_string(),
        ];

        for expected in expected_samples {
            assert!(
                output.contains(&expected),
                "missing Prometheus sample {expected:?}"
            );
        }

        let mut blocked_snapshot = test_status_snapshot(status::ProcessState::Running, "available");
        blocked_snapshot.reconciliation_blocked_by_deletion_limit = true;

        let blocked_output = render_prometheus(&blocked_snapshot);
        assert!(blocked_output.contains("jpc_reconciliation_blocked_by_deletion_limit 1"));
    }

    #[test]
    fn metrics_path_validation_accepts_nested_absolute_path() {
        assert!(validate_metrics_path("/metrics").is_ok());
        assert!(validate_metrics_path("/internal/prometheus").is_ok());
    }

    #[test]
    fn metrics_path_validation_rejects_unsafe_or_ambiguous_paths() {
        for path in [
            "",
            "/",
            "metrics",
            "/metrics/",
            "/metrics?format=text",
            "/metrics#fragment",
            "/metrics//raw",
            "/metrics/../admin",
            "/metrics/./raw",
            "/metrics raw",
        ] {
            assert!(validate_metrics_path(path).is_err(), "accepted {path:?}");
        }
    }

    #[test]
    fn ipv4_subnet_parser_normalizes_network_addresses() {
        let subnet = parse_ipv4_subnet("192.168.23.45/16").unwrap();
        assert!(subnet.contains("192.168.0.1".parse().unwrap()));
        assert!(subnet.contains("192.168.255.254".parse().unwrap()));
        assert!(!subnet.contains("192.169.0.1".parse().unwrap()));
        assert!(!subnet.contains("172.23.0.1".parse().unwrap()));
        assert!(!subnet.contains("::1".parse().unwrap()));
    }

    #[test]
    fn ipv4_subnet_parser_rejects_invalid_values() {
        for value in [
            "192.168.0.0",
            "192.168.0.0/33",
            "192.168.0.0/-1",
            "192.168.0.0/abc",
            "2001:db8::/32",
            "not-a-subnet",
        ] {
            assert!(parse_ipv4_subnet(value).is_err(), "accepted {value:?}");
        }
    }

    async fn send_http_request(method: &str, target: &str, allowed_subnet: Ipv4Subnet) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(Default::default())));
        let availability = Arc::new(master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig::default(),
        ));
        let provider = Arc::new(StatusSnapshotProvider::new_with_cache_stats_ttl(
            status,
            HashMap::new(),
            availability,
            Duration::from_secs(5),
        ));

        let server = tokio::spawn(run_http_server(
            listener,
            "/metrics".to_string(),
            provider,
            allowed_subnet,
            None,
        ));

        let response = async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let request = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();

            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            String::from_utf8(response).unwrap()
        }
        .await;

        server.abort();
        let _ = server.await;
        response
    }

    async fn send_authenticated_http_request(
        method: &str,
        target: &str,
        token: Option<&str>,
        authorization_headers: &[&str],
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(Default::default())));
        let availability = Arc::new(master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig::default(),
        ));
        let provider = Arc::new(StatusSnapshotProvider::new_with_cache_stats_ttl(
            status,
            HashMap::new(),
            availability,
            Duration::from_secs(5),
        ));

        let server = tokio::spawn(run_http_server(
            listener,
            "/metrics".to_string(),
            provider,
            parse_ipv4_subnet("127.0.0.1/32").unwrap(),
            token.map(Arc::<str>::from),
        ));

        let response = async {
            let mut stream = TcpStream::connect(address).await.unwrap();

            let headers = authorization_headers
                .iter()
                .map(|value| format!("Authorization: {value}\r\n"))
                .collect::<String>();

            let request = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");

            stream.write_all(request.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();

            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            String::from_utf8(response).unwrap()
        }
        .await;

        server.abort();
        let _ = server.await;
        response
    }

    #[tokio::test]
    async fn http_metrics_get_returns_prometheus_metrics() {
        let response = send_http_request(
            "GET",
            "/metrics",
            parse_ipv4_subnet("127.0.0.1/32").unwrap(),
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8"));
        assert!(response.contains("# HELP jpc_process_up "));
        assert!(response.contains("jpc_process_up "));
    }

    #[tokio::test]
    async fn http_metrics_unknown_path_returns_not_found() {
        let response = send_http_request(
            "GET",
            "/not-metrics",
            parse_ipv4_subnet("127.0.0.1/32").unwrap(),
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(response.ends_with("Not Found\n"));
    }

    #[tokio::test]
    async fn http_metrics_rejects_client_outside_allowed_subnet() {
        let response = send_http_request(
            "GET",
            "/metrics",
            parse_ipv4_subnet("192.168.0.0/16").unwrap(),
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 403 Forbidden\r\n"));
        assert!(response.ends_with("Forbidden\n"));
    }

    #[tokio::test]
    async fn http_metrics_non_get_method_returns_method_not_allowed() {
        let response = send_http_request(
            "POST",
            "/metrics",
            parse_ipv4_subnet("127.0.0.1/32").unwrap(),
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        assert!(response.ends_with("Method Not Allowed\n"));
    }

    #[tokio::test]
    async fn http_metrics_requires_bearer_token_when_configured() {
        let response =
            send_authenticated_http_request("GET", "/metrics", Some("test-token"), &[]).await;

        assert!(response.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(response.ends_with("Unauthorized\n"));
        assert!(response.contains("WWW-Authenticate: Bearer\r\n"));
    }

    #[tokio::test]
    async fn http_metrics_rejects_invalid_bearer_token() {
        let response = send_authenticated_http_request(
            "GET",
            "/metrics",
            Some("test-token"),
            &["Bearer wrong-token"],
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(response.contains("WWW-Authenticate: Bearer\r\n"));
    }

    #[tokio::test]
    async fn http_metrics_rejects_duplicate_authorization_headers() {
        let response = send_authenticated_http_request(
            "GET",
            "/metrics",
            Some("test-token"),
            &["Bearer test-token", "Bearer test-token"],
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 401 Unauthorized\r\n"));
        assert!(response.contains("WWW-Authenticate: Bearer\r\n"));
    }

    #[tokio::test]
    async fn http_metrics_accepts_mixed_case_bearer_scheme() {
        let response = send_authenticated_http_request(
            "GET",
            "/metrics",
            Some("test-token"),
            &["bEaReR test-token"],
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    }

    #[tokio::test]
    async fn http_metrics_accepts_valid_bearer_token() {
        let response = send_authenticated_http_request(
            "GET",
            "/metrics",
            Some("test-token"),
            &["Bearer test-token"],
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.contains("jpc_process_up "));
    }

    #[test]
    fn label_escaping_handles_prometheus_special_characters() {
        assert_eq!(escape_label("a\\b\n\"c"), "a\\\\b\\n\\\"c");
    }

    #[test]
    fn constant_time_token_comparison_matches_only_identical_tokens() {
        assert!(constant_time_token_eq("secret-token", "secret-token"));
        assert!(!constant_time_token_eq("secret-token", "secret-tokeN"));
        assert!(!constant_time_token_eq(
            "secret-token",
            "secret-token-extra"
        ));
        assert!(!constant_time_token_eq("secret-token", "secret"));
        assert!(!constant_time_token_eq("", "secret"));
    }

    #[test]
    fn token_file_loader_accepts_token_with_trailing_newline() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metrics.token");
        std::fs::write(&path, "secret-token\r\n").unwrap();

        assert_eq!(&*load_token_file(&path).unwrap(), "secret-token");
    }

    #[test]
    fn token_file_loader_rejects_empty_or_whitespace_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metrics.token");

        for contents in [
            "",
            "\n",
            " ",
            "secret token",
            "secret\ttoken",
            "secret\nother",
        ] {
            std::fs::write(&path, contents).unwrap();
            assert!(
                load_token_file(&path).is_err(),
                "accepted invalid token contents {contents:?}"
            );
        }
    }

    #[test]
    fn token_file_loader_rejects_non_ascii_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("metrics.token");
        std::fs::write(&path, "sécret-token").unwrap();

        assert!(load_token_file(&path).is_err());
    }

    #[test]
    fn token_file_loader_reports_missing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.token");

        assert!(load_token_file(&path).is_err());
    }
}
