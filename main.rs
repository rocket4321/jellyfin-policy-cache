mod app;
mod cache;
mod cache_shared;
mod config;
mod filesystem;
mod history;
mod io_stats;
mod jellyfin;
#[cfg(test)]
mod jellyfin_test_support;
mod library_snapshot;
mod log_control;
mod master_availability;
mod master_gate;
mod media_info_repair;
mod metrics;
mod mount_check;
mod namespace_snapshot;
mod playback_gate;
mod runtime;
mod selection;
mod staging;
mod status;
mod task_lockout;

use clap::Parser;
use config::Config;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::sync::{Mutex, mpsc};
use tracing::{debug, error, info, warn};

#[derive(Debug, Parser)]
#[command(name = "jellyfin-policy-cache", version)]
struct Args {
    /// Configuration YAML path.
    #[arg(long, default_value = "config.yaml")]
    config: std::path::PathBuf,

    /// Optional log file path.
    #[arg(long)]
    log_file: Option<std::path::PathBuf>,

    /// Log level.
    #[arg(long, default_value = "info")]
    log_level: String,

    /// TCP address for the optional HTTP metrics server. Omit to disable HTTP.
    #[arg(long, requires = "http_allowed_subnet")]
    http_listen: Option<std::net::SocketAddr>,

    /// HTTP path for Prometheus metrics.
    #[arg(long, default_value = "/metrics")]
    http_metrics_path: String,

    /// IPv4 subnet allowed to access the HTTP metrics server (CIDR notation).
    #[arg(long, requires = "http_listen")]
    http_allowed_subnet: Option<String>,

    /// Unix socket for runtime status.
    #[arg(long, default_value = "/tmp/jellyfin-policy-cache/status.sock")]
    status_socket: std::path::PathBuf,

    /// Skip the initial refresh and cache population at startup.
    #[arg(long)]
    no_startup_refresh: bool,

    /// Automatically remove an existing stale Jellyfin Policy Cache FUSE
    /// mount occupying a configured view mountpoint before startup.
    #[arg(long)]
    auto_unmount_stale: bool,

    /// Optional file containing the process ID.
    #[arg(long)]
    pid_file: Option<std::path::PathBuf>,

    /// Maximum time a deferred FUSE read waits for a matching active Jellyfin session (e.g. 500ms, 10s, 2m).
    /// Must be greater than zero and no more than 120 seconds. Defaults to 10 seconds.
    #[arg(long, default_value = "10s", value_parser = parse_playback_read_delay)]
    playback_read_delay: std::time::Duration,

    /// Fallback interval for checking pending Jellyfin playback sessions.
    /// New deferred reads wake the poller immediately. Must be positive and no more than 120 seconds.
    #[arg(long, default_value = "5s", value_parser = parse_playback_poll_interval)]
    playback_poll_interval: std::time::Duration,
}

fn parse_playback_read_delay(value: &str) -> Result<std::time::Duration, String> {
    const MAX_DELAY_MS: u64 = 120_000;

    let (number, multiplier) = if let Some(value) = value.strip_suffix("ms") {
        (value, 1u64)
    } else if let Some(value) = value.strip_suffix('s') {
        (value, 1_000)
    } else if let Some(value) = value.strip_suffix('m') {
        (value, 60_000)
    } else {
        (value, 1_000)
    };

    let number: u64 = number.parse().map_err(|_| {
        "invalid playback read delay; use a positive duration such as 500ms, 10s, or 2m".to_string()
    })?;

    let milliseconds = number
        .checked_mul(multiplier)
        .ok_or_else(|| "playback read delay is too large; maximum is 120s".to_string())?;

    if milliseconds == 0 {
        return Err("playback read delay must be greater than zero".to_string());
    }

    if milliseconds > MAX_DELAY_MS {
        return Err("playback read delay cannot exceed 120 seconds".to_string());
    }

    Ok(std::time::Duration::from_millis(milliseconds))
}

#[cfg(test)]
mod playback_read_delay_tests {
    use super::parse_playback_read_delay;
    use std::time::Duration;

    #[test]
    fn accepts_positive_delays_up_to_120_seconds() {
        assert_eq!(
            parse_playback_read_delay("1ms").unwrap(),
            Duration::from_millis(1)
        );
        assert_eq!(
            parse_playback_read_delay("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(
            parse_playback_read_delay("10").unwrap(),
            Duration::from_secs(10)
        );
        assert_eq!(
            parse_playback_read_delay("10s").unwrap(),
            Duration::from_secs(10)
        );
        assert_eq!(
            parse_playback_read_delay("2m").unwrap(),
            Duration::from_secs(120)
        );
        assert_eq!(
            parse_playback_read_delay("120000ms").unwrap(),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn rejects_zero_and_indefinite_delays() {
        for value in ["0", "0ms", "0s", "0m"] {
            assert!(
                parse_playback_read_delay(value).is_err(),
                "accepted {value}"
            );
        }
    }

    #[test]
    fn rejects_delays_longer_than_120_seconds() {
        for value in ["120001ms", "121s", "3m", "1h"] {
            assert!(
                parse_playback_read_delay(value).is_err(),
                "accepted {value}"
            );
        }
    }

    #[test]
    fn rejects_invalid_and_overflowing_values() {
        for value in ["", "abc", "-1s", "1.5s", "1h", "18446744073709551615m"] {
            assert!(
                parse_playback_read_delay(value).is_err(),
                "accepted {value}"
            );
        }
    }
}

fn parse_playback_poll_interval(value: &str) -> Result<std::time::Duration, String> {
    const MAX_INTERVAL_MS: u64 = 120_000;

    let (number, multiplier) = if let Some(value) = value.strip_suffix("ms") {
        (value, 1u64)
    } else if let Some(value) = value.strip_suffix('s') {
        (value, 1_000)
    } else if let Some(value) = value.strip_suffix('m') {
        (value, 60_000)
    } else {
        (value, 1_000)
    };

    let number: u64 = number.parse().map_err(|_| {
        "invalid playback poll interval; use a positive duration such as 500ms, 5s, or 2m"
            .to_string()
    })?;

    let milliseconds = number
        .checked_mul(multiplier)
        .ok_or_else(|| "playback poll interval is too large; maximum is 120s".to_string())?;

    if milliseconds == 0 {
        return Err("playback poll interval must be greater than zero".to_string());
    }

    if milliseconds > MAX_INTERVAL_MS {
        return Err("playback poll interval cannot exceed 120 seconds".to_string());
    }

    Ok(std::time::Duration::from_millis(milliseconds))
}

#[cfg(test)]
mod playback_poll_interval_tests {
    use super::parse_playback_poll_interval;
    use std::time::Duration;

    #[test]
    fn accepts_positive_intervals_up_to_120_seconds() {
        assert_eq!(
            parse_playback_poll_interval("1ms").unwrap(),
            Duration::from_millis(1)
        );
        assert_eq!(
            parse_playback_poll_interval("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(
            parse_playback_poll_interval("5").unwrap(),
            Duration::from_secs(5)
        );
        assert_eq!(
            parse_playback_poll_interval("5s").unwrap(),
            Duration::from_secs(5)
        );
        assert_eq!(
            parse_playback_poll_interval("2m").unwrap(),
            Duration::from_secs(120)
        );
        assert_eq!(
            parse_playback_poll_interval("120000ms").unwrap(),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn rejects_zero_intervals() {
        for value in ["0", "0ms", "0s", "0m"] {
            assert!(
                parse_playback_poll_interval(value).is_err(),
                "accepted {value}"
            );
        }
    }

    #[test]
    fn rejects_intervals_longer_than_120_seconds() {
        for value in ["120001ms", "121s", "3m", "1h"] {
            assert!(
                parse_playback_poll_interval(value).is_err(),
                "accepted {value}"
            );
        }
    }

    #[test]
    fn rejects_invalid_and_overflowing_values() {
        for value in ["", "abc", "-1s", "1.5s", "18446744073709551615m"] {
            assert!(
                parse_playback_poll_interval(value).is_err(),
                "accepted {value}"
            );
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum RefreshOrigin {
    Manual,
    Scheduled,
    ReadActivity,
}

enum RefreshRequest {
    CacheReconcile { force: bool },
    Manual { force: bool, origin: RefreshOrigin },
    PlaybackEpisodeThreshold { master_ids: Vec<String> },
    MaintainCache,
    ReloadWhatIf { config_path: std::path::PathBuf },
    ReloadFull { apply: bool, force: bool },
    RefreshReflections { id: Option<String>, force: bool },
    ValidateCache,
}

struct LibrarySnapshotRefresh {
    master_id: String,
    library: jellyfin::MediaLibrary,
    started_at: std::time::Instant,
    operation: Option<history::Operation>,
}

struct AutoRefreshRequest {
    master: config::MasterConfig,
    snapshot_config: config::LibrarySnapshotConfig,
    retry_config: config::LibraryRetryConfig,
    jellyfin_library_scan_config: config::JellyfinLibraryScanConfig,
    lease: staging::MasterLeaseGuard,
    retry_token: Arc<()>,
}

enum AutoRefreshRetryRecord {
    MasterUnavailable { failed_at: std::time::Instant },
    AutoRefreshFailed { failed_at: std::time::Instant },
    AutoRefreshSucceeded,
}

#[derive(Default)]
struct AutoRefreshRetryState {
    records: HashMap<String, AutoRefreshRetryRecord>,
    in_progress: HashMap<String, Arc<()>>,
}

fn auto_refresh_retry_eligible(
    record: Option<&AutoRefreshRetryRecord>,
    now: std::time::Instant,
    retry_interval: std::time::Duration,
) -> bool {
    match record {
        Some(AutoRefreshRetryRecord::MasterUnavailable { failed_at })
        | Some(AutoRefreshRetryRecord::AutoRefreshFailed { failed_at }) => {
            now.saturating_duration_since(*failed_at) >= retry_interval
        }
        Some(AutoRefreshRetryRecord::AutoRefreshSucceeded) | None => false,
    }
}

fn prune_auto_refresh_retry_records(
    state: &mut AutoRefreshRetryState,
    configured_master_ids: &HashSet<String>,
) {
    state
        .records
        .retain(|master_id, _| configured_master_ids.contains(master_id));
    state
        .in_progress
        .retain(|master_id, _| configured_master_ids.contains(master_id));
}

fn remove_auto_refresh_in_progress(
    state: &mut AutoRefreshRetryState,
    master_id: &str,
    retry_token: &Arc<()>,
) -> bool {
    let is_current = state
        .in_progress
        .get(master_id)
        .is_some_and(|current| Arc::ptr_eq(current, retry_token));

    if is_current {
        state.in_progress.remove(master_id);
    }

    is_current
}

fn record_master_unavailable_if_unset(
    state: &mut AutoRefreshRetryState,
    master_id: &str,
    failed_at: std::time::Instant,
) {
    state
        .records
        .entry(master_id.to_string())
        .or_insert(AutoRefreshRetryRecord::MasterUnavailable { failed_at });
}

fn clear_auto_refresh_retry_after_periodic_success(
    state: &mut AutoRefreshRetryState,
    master_id: &str,
) {
    state.records.remove(master_id);
}

fn record_auto_refresh_succeeded(state: &mut AutoRefreshRetryState, master_id: &str) {
    state.records.insert(
        master_id.to_string(),
        AutoRefreshRetryRecord::AutoRefreshSucceeded,
    );
}

struct RefreshState {
    active_since: Option<std::time::Instant>,
    last_completed: Option<std::time::Instant>,
    lockout: std::time::Duration,
    next_scheduled_refresh: Option<std::time::SystemTime>,
}

impl RefreshState {
    fn active_for(&self) -> Option<std::time::Duration> {
        self.active_since.map(|started| started.elapsed())
    }

    fn lockout_remaining(&self) -> Option<std::time::Duration> {
        self.last_completed.and_then(|completed| {
            let elapsed = completed.elapsed();

            self.lockout
                .checked_sub(elapsed)
                .filter(|remaining| !remaining.is_zero())
        })
    }
}

fn init_logging(
    log_file: Option<&std::path::Path>,
    log_level: &str,
) -> Result<Arc<log_control::LogControl>, Box<dyn std::error::Error>> {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{Layer, reload};

    let level: tracing::level_filters::LevelFilter = log_level
        .parse()
        .map_err(|error| format!("invalid --log-level '{log_level}': {error}"))?;

    // Each sink has its own reloadable level filter so the status socket can
    // change either one while the process runs.
    let (console_filter, console_handle) = reload::Layer::new(log_control::app_targets(level));
    let console_layer = tracing_subscriber::fmt::layer()
        .without_time()
        .with_target(false)
        .with_level(false)
        .with_writer(std::io::stderr)
        .with_filter(console_filter);

    let mut file_setter: Option<log_control::LevelSetter> = None;
    let file_layer = match log_file {
        Some(path) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            let (file_filter, file_handle) = reload::Layer::new(log_control::app_targets(level));
            file_setter = Some(Box::new(move |new_level| {
                file_handle
                    .reload(log_control::app_targets(new_level))
                    .map_err(|error| error.to_string())
            }));
            Some(
                tracing_subscriber::fmt::layer()
                    .with_writer(file)
                    .with_filter(file_filter),
            )
        }
        None => None,
    };

    tracing_subscriber::registry()
        .with(console_layer)
        .with(file_layer)
        .init();

    let console_setter: log_control::LevelSetter = Box::new(move |new_level| {
        console_handle
            .reload(log_control::app_targets(new_level))
            .map_err(|error| error.to_string())
    });

    Ok(Arc::new(log_control::LogControl::new(
        console_setter,
        level,
        file_setter,
        level,
    )))
}
fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid() has no preconditions and does not dereference pointers.
    unsafe { libc::geteuid() }
}
pub(crate) fn format_duration(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();

    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

fn scheduled_refresh_system_time(interval: std::time::Duration) -> Option<std::time::SystemTime> {
    if interval.is_zero() {
        None
    } else {
        Some(std::time::SystemTime::now() + interval)
    }
}

fn refresh_schedule_status(state: &RefreshState) -> serde_json::Map<String, serde_json::Value> {
    let mut result = serde_json::Map::new();

    result.insert(
        "automatic_refresh_enabled".to_string(),
        serde_json::Value::Bool(state.next_scheduled_refresh.is_some()),
    );

    let (scheduled_utc, remaining) = match state.next_scheduled_refresh {
        Some(deadline) => {
            let timestamp = jiff::Timestamp::try_from(deadline)
                .ok()
                .map(|timestamp| format!("{timestamp:.0}"));
            let remaining = deadline
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default();

            (
                timestamp.map_or(serde_json::Value::Null, serde_json::Value::String),
                serde_json::Value::String(format_duration(remaining)),
            )
        }
        None => (serde_json::Value::Null, serde_json::Value::Null),
    };

    result.insert("next_scheduled_refresh_utc".to_string(), scheduled_utc);
    result.insert("next_scheduled_refresh_in".to_string(), remaining);

    result
}

struct StatusServerContext {
    provider: Arc<metrics::StatusSnapshotProvider>,
    socket_path: std::path::PathBuf,
    config_path: Arc<std::path::PathBuf>,
    refresh_tx: mpsc::Sender<RefreshRequest>,
    manual_refresh_notify_tx: tokio::sync::watch::Sender<u64>,
    refresh_state: Arc<Mutex<RefreshState>>,
    availability: Arc<master_availability::MasterAvailabilityManager>,
    log_control: Option<Arc<log_control::LogControl>>,
}

async fn run_status_server(listener: tokio::net::UnixListener, context: StatusServerContext) {
    let StatusServerContext {
        provider,
        socket_path,
        config_path,
        refresh_tx,
        manual_refresh_notify_tx,
        refresh_state,
        availability,
        log_control,
    } = context;

    use tokio::io::AsyncWriteExt;

    const STATUS_SOCKET_HELP: &str = "\
Status socket commands:
  help                 Show this command list
  status               Return runtime status as JSON
  refresh              Request a manual refresh
  refresh force        Bypass refresh lockout; force policy namespace reload
  refresh reflection(s)
  refresh reflection(s) force
  refresh reflection(s) <id>
  refresh reflection(s) <id> force
  validate cache       Validate cached files
  evict                Run cache eviction maintenance
  cache reconcile      Reconcile active cache selections (configured deletion limit)
  cache reconcile force Force cache reconciliation
  reload what-if       Preview reload using the startup --config path
  reload what-if PATH  Preview reload using a specified config
  reload full          Apply a full reload
  reload full force    Apply a forced full reload
  history [key=value]  Recent operations: format= count= event= status= trigger= since=
  availability status  Show master availability states
  master wake <id>     Run wake action and verify readiness
  master online <id>   Test readiness; mark online if ready
  master offline <id>  Mark a master manually offline
  master shutdown <id> Run shutdown action and verify offline state
  log level            Show the console and file log levels
  log level <level> [console|file|all] [duration]
                       Change a log level at runtime; duration reverts it
  log level reset [console|file|all]
                       Return to the startup level

Commands are newline-terminated; each connection handles one request.
";

    info!("Status socket listening at {}.", socket_path.display());

    const MAX_CONNECTIONS: usize = 32;
    let mut connections = tokio::task::JoinSet::new();

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(connection) => connection,
            Err(error) => {
                error!("Status socket accept failed: {error}");
                continue;
            }
        };

        // Each connection has its own task, so that a slow command (such as
        // `master wake`) does not delay `status`, `history` or anything else.
        while connections.try_join_next().is_some() {}
        if connections.len() >= MAX_CONNECTIONS {
            connections.join_next().await;
        }

        let provider = Arc::clone(&provider);
        let config_path = Arc::clone(&config_path);
        let refresh_tx = refresh_tx.clone();
        let manual_refresh_notify_tx = manual_refresh_notify_tx.clone();
        let refresh_state = Arc::clone(&refresh_state);
        let availability = Arc::clone(&availability);
        let log_control = log_control.clone();

        connections.spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);

            const MAX_REQUEST_BYTES: usize = 1024;
            const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

            let mut request_bytes = Vec::with_capacity(256);
            let mut chunk = [0u8; 256];

            let read_result = tokio::time::timeout(REQUEST_TIMEOUT, async {
                loop {
                    let count = reader.read(&mut chunk).await?;

                    if count == 0 {
                        // Preserve support for a final request terminated by EOF.
                        return Ok::<(), std::io::Error>(());
                    }

                    // This connection carries one request, so bytes after its
                    // first newline do not need to be retained.
                    let newline = chunk[..count].iter().position(|&byte| byte == b'\n');
                    let used = newline.map_or(count, |index| index + 1);

                    if request_bytes.len() + used > MAX_REQUEST_BYTES {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "status socket request exceeds 1024 bytes",
                        ));
                    }

                    request_bytes.extend_from_slice(&chunk[..used]);

                    if newline.is_some() {
                        return Ok(());
                    }
                }
            })
            .await;

            match read_result {
                Err(_) => {
                    debug!("Status socket request timed out.");
                    return;
                }
                Ok(Err(error)) => {
                    debug!("Invalid status socket request: {error}");
                    return;
                }
                Ok(Ok(())) => {}
            }

            let request = match std::str::from_utf8(&request_bytes) {
                Ok(request) => request.trim(),
                Err(error) => {
                    debug!("Status socket request is not valid UTF-8: {error}");
                    return;
                }
            };

            if let Some(parsed) = log_control::parse_log_command(request) {
                let response = match (parsed, log_control.as_ref()) {
                    (Err(message), _) => format!("{message}\n"),
                    (Ok(_), None) => "log control is not available\n".to_string(),
                    (Ok(command), Some(control)) => control.execute(command),
                };
                if let Err(error) = writer.write_all(response.as_bytes()).await {
                    debug!("Failed to send log level response: {error}");
                }
                return;
            }

            if let Some(parsed) = history::parse_command(request) {
                let response = match parsed {
                    Ok(query) => history::global().respond(&query),
                    Err(message) => format!("{message}\n"),
                };
                if let Err(error) = writer.write_all(response.as_bytes()).await {
                    debug!("Failed to send history response: {error}");
                }
                return;
            }

            if request == "help" {
                if let Err(error) = writer.write_all(STATUS_SOCKET_HELP.as_bytes()).await {
                    debug!("Failed to send status socket help: {error}");
                }

                return;
            }

            if let Some(rest) = request.strip_prefix("refresh ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();

                if matches!(parts.first(), Some(&"reflection") | Some(&"reflections")) {
                    let args = &parts[1..];
                    let parsed = match args {
                        [] => Some((None, false)),
                        ["force"] => Some((None, true)),
                        [id] if *id != "force" => Some((Some((*id).to_string()), false)),
                        [id, "force"] if *id != "force" => Some((Some((*id).to_string()), true)),
                        _ => None,
                    };

                    let Some((id, force)) = parsed else {
                        if let Err(error) = writer
                            .write_all(b"usage: refresh reflection(s) [<id> [force] | force]\n")
                            .await
                        {
                            debug!("Failed to send reflection refresh usage: {error}");
                        }
                        return;
                    };

                    if refresh_tx
                        .try_send(RefreshRequest::RefreshReflections {
                            id: id.clone(),
                            force,
                        })
                        .is_err()
                    {
                        history::global().record_skipped(
                            history::Event::Refresh,
                            history::Trigger::Socket,
                            "request queue is full",
                        );
                        if let Err(error) = writer
                            .write_all(b"reflection refresh request queue is full\n")
                            .await
                        {
                            debug!("Failed to send reflection refresh queue response: {error}");
                        }
                        return;
                    }

                    let response = match (id.as_deref(), force) {
                        (None, false) => b"reflection refresh accepted\n".as_slice(),
                        (None, true) => b"reflection full scan accepted\n".as_slice(),
                        (Some(_), false) => b"single reflection refresh accepted\n".as_slice(),
                        (Some(_), true) => b"single reflection full scan accepted\n".as_slice(),
                    };
                    if let Err(error) = writer.write_all(response).await {
                        debug!("Failed to send reflection refresh response: {error}");
                    }
                    return;
                }
            }

            let force = request == "refresh force";
            if request == "refresh" || force {
                let mut state = refresh_state.lock().await;

                if let Some(active_for) = state.active_for() {
                    let message = format!(
                        "refresh request ignored: refresh is already active (running for {})\n",
                        format_duration(active_for)
                    );

                    history::global().record_skipped(
                        history::Event::Refresh,
                        history::Trigger::Socket,
                        "refresh already active",
                    );

                    if let Err(error) = writer.write_all(message.as_bytes()).await {
                        debug!("Failed to send refresh response: {error}");
                    }

                    return;
                }

                if !force && let Some(remaining) = state.lockout_remaining() {
                    let message = format!(
                        "refresh request ignored: refresh lockout active ({} remaining)\n",
                        format_duration(remaining)
                    );

                    history::global().record_skipped(
                        history::Event::Refresh,
                        history::Trigger::Socket,
                        "refresh lockout active",
                    );

                    if let Err(error) = writer.write_all(message.as_bytes()).await {
                        debug!("Failed to send refresh response: {error}");
                    }

                    return;
                }

                state.active_since = Some(std::time::Instant::now());

                drop(state);

                info!("Manual refresh request received from socket.");

                if refresh_tx
                    .try_send(RefreshRequest::Manual {
                        force,
                        origin: RefreshOrigin::Manual,
                    })
                    .is_err()
                {
                    let mut state = refresh_state.lock().await;
                    state.active_since = None;

                    history::global().record_skipped(
                        history::Event::Refresh,
                        history::Trigger::Socket,
                        "request queue is full",
                    );
                    if let Err(error) = writer.write_all(b"refresh request queue is full\n").await {
                        debug!("Failed to send refresh response: {error}");
                    }

                    return;
                }

                manual_refresh_notify_tx.send_modify(|generation| {
                    *generation = generation.wrapping_add(1);
                });

                if let Err(error) = writer.write_all(b"refresh accepted\n").await {
                    debug!("Failed to send refresh response: {error}");
                }

                return;
            }
            if request == "availability status" {
                let mut response = String::new();
                for item in availability.statuses().await {
                    response.push_str(&format!(
                        "{} state={} manual_offline={} orchestrator_started={} last_transition={:?}\n",
                        item.id,
                        item.state,
                        item.manual_offline,
                        item.orchestrator_started,
                        item.last_transition_at
                    ));
                }
                if response.is_empty() {
                    response.push_str("no masters registered\n");
                }
                let _ = writer.write_all(response.as_bytes()).await;
                return;
            }

            if let Some(id) = request.strip_prefix("master wake ") {
                let result = availability.ensure_online(id.trim(), true).await;
                let response = match result {
                    Ok(()) => format!("master '{}' is ready\n", id.trim()),
                    Err(error) => {
                        warn!("Manual wake failed for master '{}': {}", id.trim(), error);
                        format!("master wake failed: {error}\n")
                    }
                };
                let _ = writer.write_all(response.as_bytes()).await;
                return;
            }

            if let Some(id) = request.strip_prefix("master online ") {
                let result = availability.set_manual_online(id.trim()).await;
                let response = match result {
                    Ok(()) => format!("master '{}' is online (mount test passed)\n", id.trim()),
                    Err(error) => {
                        warn!(
                            "Manual online test failed for master '{}': {}",
                            id.trim(),
                            error
                        );
                        format!("master online failed; master remains offline: {error}\n")
                    }
                };
                let _ = writer.write_all(response.as_bytes()).await;
                return;
            }

            if let Some(id) = request.strip_prefix("master offline ") {
                let id = id.trim();
                let response = match availability.set_manual_offline(id).await {
                    Ok(()) => format!("master '{}' marked manually offline\n", id),
                    Err(error) => format!("master offline failed: {error}\n"),
                };
                let _ = writer.write_all(response.as_bytes()).await;
                return;
            }

            if let Some(id) = request.strip_prefix("master shutdown ") {
                let id = id.trim();
                let response = match availability.shutdown_master(id, true).await {
                    Ok(()) => format!("master '{}' shut down and confirmed offline\n", id),
                    Err(error) => format!("master shutdown failed: {error}\n"),
                };
                let _ = writer.write_all(response.as_bytes()).await;
                return;
            }

            if request == "validate cache" {
                info!("Manual cache validation request received from socket.");

                if refresh_tx.try_send(RefreshRequest::ValidateCache).is_err() {
                    history::global().record_skipped(
                        history::Event::Validate,
                        history::Trigger::Socket,
                        "request queue is full",
                    );
                    if let Err(error) = writer
                        .write_all(b"cache validation request queue is full\n")
                        .await
                    {
                        debug!("Failed to send cache validation response: {error}");
                    }

                    return;
                }

                if let Err(error) = writer.write_all(b"cache validation accepted\n").await {
                    debug!("Failed to send cache validation response: {error}");
                }

                return;
            }
            if request == "evict" {
                info!("Manual cache eviction maintenance request received from socket.");

                if refresh_tx.try_send(RefreshRequest::MaintainCache).is_err() {
                    if let Err(error) = writer
                        .write_all(b"cache eviction maintenance request queue is full\n")
                        .await
                    {
                        debug!("Failed to send cache eviction maintenance response: {error}");
                    }

                    return;
                }

                if let Err(error) = writer
                    .write_all(b"cache eviction maintenance accepted\n")
                    .await
                {
                    debug!("Failed to send cache eviction maintenance response: {error}");
                }

                return;
            }
            if let Some(force) = parse_cache_reconcile_command(request) {
                info!("Manual cache reconciliation requested (force={force}).");

                if refresh_tx
                    .try_send(RefreshRequest::CacheReconcile { force })
                    .is_err()
                {
                    history::global().record_skipped(
                        history::Event::Reconcile,
                        history::Trigger::Socket,
                        "request queue is full",
                    );
                    let _ = writer
                        .write_all(b"cache reconciliation request queue is full\n")
                        .await;
                    return;
                }

                let response = if force {
                    b"cache reconciliation force accepted\n".as_slice()
                } else {
                    b"cache reconciliation accepted\n".as_slice()
                };

                if let Err(error) = writer.write_all(response).await {
                    debug!("Failed to send cache reconciliation response: {error}");
                }
                return;
            }

            if let Some(config_path) = parse_reload_what_if_command(request, config_path.as_path()) {
                info!(
                    "Manual reload what-if request received: {}",
                    config_path.display()
                );

                if refresh_tx
                    .try_send(RefreshRequest::ReloadWhatIf { config_path })
                    .is_err()
                {
                    history::global().record_skipped(
                        history::Event::Reload,
                        history::Trigger::Socket,
                        "request queue is full",
                    );
                    if let Err(error) = writer
                        .write_all(b"reload what-if request queue is full\n")
                        .await
                    {
                        debug!("Failed to send reload response: {error}");
                    }

                    return;
                }

                if let Err(error) = writer.write_all(b"reload what-if accepted\n").await {
                    debug!("Failed to send reload response: {error}");
                }

                return;
            }

            if request == "reload full" || request == "reload full force" {
                let force = request == "reload full force";

                if force {
                    warn!("FORCED full reload requested; incomplete master inventories may be used.");
                }

                info!("Manual full reload request received from socket.");

                if refresh_tx
                    .try_send(RefreshRequest::ReloadFull { apply: true, force })
                    .is_err()
                {
                    history::global().record_skipped(
                        history::Event::Reload,
                        history::Trigger::Socket,
                        "request queue is full",
                    );
                    if let Err(error) = writer
                        .write_all(b"reload full request queue is full\n")
                        .await
                    {
                        debug!("Failed to send reload response: {error}");
                    }

                    return;
                }

                let response = if force {
                    b"reload full force accepted\n".as_slice()
                } else {
                    b"reload full accepted\n".as_slice()
                };

                if let Err(error) = writer.write_all(response).await {
                    debug!("Failed to send reload response: {error}");
                }

                return;
            }

            if request != "status" {
                let response = format!("unknown command: {request}\n\n{STATUS_SOCKET_HELP}");

                if let Err(error) = writer.write_all(response.as_bytes()).await {
                    debug!("Failed to send invalid-command response: {error}");
                }

                return;
            }

            let snapshot = provider.snapshot().await;

            let mut response = match serde_json::to_value(&snapshot) {
                Ok(serde_json::Value::Object(response)) => response,
                Ok(_) => {
                    error!("Runtime status did not serialize to a JSON object.");
                    return;
                }
                Err(error) => {
                    error!("Failed to serialize runtime status: {error}");
                    return;
                }
            };

            let schedule_status = {
                let state = refresh_state.lock().await;
                refresh_schedule_status(&state)
            };
            response.extend(schedule_status);

            if let Some(control) = log_control.as_ref() {
                response.insert("logging".to_string(), control.status_json());
            }

            let response = match serde_json::to_vec(&response) {
                Ok(response) => response,
                Err(error) => {
                    error!("Failed to serialize runtime status: {error}");
                    return;
                }
            };

            if let Err(error) = writer.write_all(&response).await {
                debug!("Failed to send runtime status: {error}");
            }
        });
    }
}

struct BackgroundReflectionRefreshRequest {
    master_id: String,
    already_leased: bool,
    reply: tokio::sync::oneshot::Sender<Vec<String>>,
}

struct LibrarySnapshotTask {
    snapshot_config: config::LibrarySnapshotConfig,
    retry_config: config::LibraryRetryConfig,
    jellyfin_library_scan_config: config::JellyfinLibraryScanConfig,
    masters: Vec<config::MasterConfig>,
    availability_manager: Arc<master_availability::MasterAvailabilityManager>,
    task_lockout_manager: Arc<task_lockout::TaskLockoutManager>,
    availability_enabled: bool,
    status: Arc<Mutex<status::RuntimeStatus>>,
    retry_state: Arc<std::sync::Mutex<AutoRefreshRetryState>>,
    refresh_tx: mpsc::Sender<LibrarySnapshotRefresh>,
    reflection_refresh_tx: mpsc::Sender<BackgroundReflectionRefreshRequest>,
}

#[derive(Debug, Clone, Copy)]
enum JellyfinLibraryScanTrigger {
    Manual,
    Automatic,
    Snapshot,
    StagingCopy,
}

struct LibrarySnapshotContext<'a> {
    snapshot_config: &'a config::LibrarySnapshotConfig,
    retry_config: &'a config::LibraryRetryConfig,
    jellyfin_library_scan_config: &'a config::JellyfinLibraryScanConfig,
    availability_manager: &'a Arc<master_availability::MasterAvailabilityManager>,
    task_lockout_manager: &'a Arc<task_lockout::TaskLockoutManager>,
    availability_enabled: bool,
    status: &'a Arc<Mutex<status::RuntimeStatus>>,
    refresh_tx: &'a mpsc::Sender<LibrarySnapshotRefresh>,
    reflection_refresh_tx: &'a mpsc::Sender<BackgroundReflectionRefreshRequest>,
}

async fn run_library_snapshot_task(
    task: LibrarySnapshotTask,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    let LibrarySnapshotTask {
        snapshot_config,
        retry_config,
        jellyfin_library_scan_config,
        masters,
        availability_manager,
        task_lockout_manager,
        availability_enabled,
        status,
        retry_state,
        refresh_tx,
        reflection_refresh_tx,
    } = task;

    let context = LibrarySnapshotContext {
        snapshot_config: &snapshot_config,
        retry_config: &retry_config,
        jellyfin_library_scan_config: &jellyfin_library_scan_config,
        availability_manager: &availability_manager,
        task_lockout_manager: &task_lockout_manager,
        availability_enabled,
        status: &status,
        refresh_tx: &refresh_tx,
        reflection_refresh_tx: &reflection_refresh_tx,
    };
    if !snapshot_config.enabled {
        info!("Library snapshot background refresh disabled.");
        return;
    }

    let interval = snapshot_config
        .refresh_interval_duration()
        .expect("library snapshot refresh interval was validated");

    info!(
        "Library snapshot background refresh enabled; interval: {:?}.",
        interval
    );

    let mut interval_timer = tokio::time::interval(interval);

    loop {
        tokio::select! {
            _ = interval_timer.tick() => {
                if !refresh_library_snapshots(
                    &context,
                    &masters,
                    &retry_state,
                    &mut shutdown_rx,
                )
                .await
                {
                    return;
                }
            }
            result = shutdown_rx.changed() => {
                match result {
                    Ok(()) if *shutdown_rx.borrow() => {
                        info!("Library snapshot background refresh stopping.");
                    }
                    Ok(()) => {}
                    Err(_) => {
                        info!("Library snapshot shutdown channel closed; stopping background refresh.");
                    }
                }
                return;
            }
        }
    }
}

enum MasterSnapshotRefreshOutcome {
    Succeeded,
    Failed,
    MasterUnavailable,
    Stop,
}
fn configure_filesystem_auto_refresh(
    filesystem: &filesystem::ViewFilesystem,
    config: &Config,
    master_id: &str,
    request_tx: &mpsc::UnboundedSender<AutoRefreshRequest>,
    retry_state: &Arc<std::sync::Mutex<AutoRefreshRetryState>>,
) {
    let callback = if config.availability.auto_refresh_after_staging_copy {
        config
            .masters
            .iter()
            .find(|master| master.id == master_id)
            .and_then(|master| {
                make_auto_refresh_callback(
                    master,
                    &config.library_snapshots,
                    &config.library_retry,
                    &config.refresh.jellyfin_library_scan,
                    config.availability.enabled,
                    request_tx.clone(),
                    Arc::clone(retry_state),
                )
            })
    } else {
        None
    };

    filesystem.set_auto_refresh_callback(callback);
}

fn make_auto_refresh_callback(
    master: &config::MasterConfig,
    snapshot_config: &config::LibrarySnapshotConfig,
    retry_config: &config::LibraryRetryConfig,
    jellyfin_library_scan_config: &config::JellyfinLibraryScanConfig,
    availability_enabled: bool,
    request_tx: mpsc::UnboundedSender<AutoRefreshRequest>,
    retry_state: Arc<std::sync::Mutex<AutoRefreshRetryState>>,
) -> Option<staging::AutoRefreshCallback> {
    let retry_interval = snapshot_config.refresh_interval_duration().ok()?;

    if !snapshot_config.enabled || !availability_enabled || !master.availability.enabled {
        return None;
    }

    let master = master.clone();
    let snapshot_config = snapshot_config.clone();
    let retry_config = retry_config.clone();
    let jellyfin_library_scan_config = jellyfin_library_scan_config.clone();

    Some(Arc::new(move |lease| {
        let Some(lease) = lease else {
            return;
        };

        let retry_token = Arc::new(());
        let should_queue = {
            let mut state = retry_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let eligible = auto_refresh_retry_eligible(
                state.records.get(&master.id),
                std::time::Instant::now(),
                retry_interval,
            );

            if eligible && !state.in_progress.contains_key(&master.id) {
                state
                    .in_progress
                    .insert(master.id.clone(), Arc::clone(&retry_token));
                true
            } else {
                false
            }
        };

        if !should_queue {
            return;
        }

        let request = AutoRefreshRequest {
            master: master.clone(),
            snapshot_config: snapshot_config.clone(),
            retry_config: retry_config.clone(),
            jellyfin_library_scan_config: jellyfin_library_scan_config.clone(),
            lease,
            retry_token: Arc::clone(&retry_token),
        };

        if request_tx.send(request).is_err() {
            let mut state = retry_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            remove_auto_refresh_in_progress(&mut state, &master.id, &retry_token);
            warn!(
                master = %master.id,
                "Could not queue automatic snapshot retry; request worker stopped."
            );
        } else {
            info!(
                master = %master.id,
                "Queued automatic snapshot retry after successful staging copy."
            );
        }
    }))
}

struct AutoRefreshTaskContext {
    reflection_refresh_tx: mpsc::Sender<BackgroundReflectionRefreshRequest>,
    availability_manager: Arc<master_availability::MasterAvailabilityManager>,
    task_lockout_manager: Arc<task_lockout::TaskLockoutManager>,
    availability_enabled: bool,
    status: Arc<Mutex<status::RuntimeStatus>>,
}

async fn run_auto_refresh_task(
    mut request_rx: mpsc::UnboundedReceiver<AutoRefreshRequest>,
    refresh_tx: mpsc::Sender<LibrarySnapshotRefresh>,
    context: AutoRefreshTaskContext,
    retry_state: Arc<std::sync::Mutex<AutoRefreshRetryState>>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let request = tokio::select! {
            result = shutdown_rx.changed() => {
                match result {
                    Ok(()) => info!("Automatic snapshot refresh worker stopping."),
                    Err(_) => info!("Automatic snapshot refresh shutdown channel closed."),
                }
                break;
            }
            request = request_rx.recv() => match request {
                Some(request) => request,
                None => break,
            }
        };

        let master_id = request.master.id.clone();

        let context = LibrarySnapshotContext {
            snapshot_config: &request.snapshot_config,
            retry_config: &request.retry_config,
            jellyfin_library_scan_config: &request.jellyfin_library_scan_config,
            availability_manager: &context.availability_manager,
            task_lockout_manager: &context.task_lockout_manager,
            availability_enabled: context.availability_enabled,
            status: &context.status,
            refresh_tx: &refresh_tx,
            reflection_refresh_tx: &context.reflection_refresh_tx,
        };

        let operation =
            history::global().begin(history::Event::Snapshot, history::Trigger::StagingCopy);
        let outcome = operation
            .run(refresh_one_master_snapshot(
                &context,
                &request.master,
                Some(request.lease),
                JellyfinLibraryScanTrigger::StagingCopy,
                &mut shutdown_rx,
            ))
            .await;
        if !matches!(outcome, MasterSnapshotRefreshOutcome::Stop) {
            operation.complete();
        }
        drop(operation);

        let mut state = retry_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if !remove_auto_refresh_in_progress(&mut state, &master_id, &request.retry_token) {
            info!(
                master = %master_id,
                "Discarding automatic snapshot refresh result because its request is no longer current."
            );
            continue;
        }

        match outcome {
            MasterSnapshotRefreshOutcome::Succeeded => {
                record_auto_refresh_succeeded(&mut state, &master_id);
                info!(
                    master = %master_id,
                    "Automatic snapshot refresh succeeded; further automatic retries are suppressed until a subsequent periodic snapshot refresh succeeds."
                );
            }
            MasterSnapshotRefreshOutcome::Failed => {
                state.records.insert(
                    master_id.clone(),
                    AutoRefreshRetryRecord::AutoRefreshFailed {
                        failed_at: std::time::Instant::now(),
                    },
                );
                warn!(
                    master = %master_id,
                    "Automatic snapshot refresh failed; retry eligibility begins after the configured snapshot interval."
                );
            }
            MasterSnapshotRefreshOutcome::MasterUnavailable => {
                state.records.insert(
                    master_id.clone(),
                    AutoRefreshRetryRecord::MasterUnavailable {
                        failed_at: std::time::Instant::now(),
                    },
                );
                warn!(
                    master = %master_id,
                    "Master became unavailable during automatic snapshot refresh."
                );
            }
            MasterSnapshotRefreshOutcome::Stop => {
                // Shutdown or a stopped result receiver is not a refresh failure.
                info!(
                    master = %master_id,
                    "Automatic snapshot refresh stopped without recording a failure."
                );
                break;
            }
        }
    }
}

async fn refresh_library_snapshots(
    context: &LibrarySnapshotContext<'_>,
    masters: &[config::MasterConfig],
    retry_state: &Arc<std::sync::Mutex<AutoRefreshRetryState>>,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    info!("Library snapshot background refresh started.");

    let mut failure_count = 0usize;

    for master in masters {
        let operation =
            history::global().begin(history::Event::Snapshot, history::Trigger::Schedule);
        let outcome = operation
            .run(refresh_one_master_snapshot(
                context,
                master,
                None,
                JellyfinLibraryScanTrigger::Snapshot,
                shutdown_rx,
            ))
            .await;
        if !matches!(outcome, MasterSnapshotRefreshOutcome::Stop) {
            operation.complete();
        }
        drop(operation);

        {
            let mut state = retry_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            match outcome {
                MasterSnapshotRefreshOutcome::MasterUnavailable => {
                    record_master_unavailable_if_unset(
                        &mut state,
                        &master.id,
                        std::time::Instant::now(),
                    );
                    failure_count += 1;
                }
                MasterSnapshotRefreshOutcome::Succeeded => {
                    clear_auto_refresh_retry_after_periodic_success(&mut state, &master.id);
                }
                MasterSnapshotRefreshOutcome::Failed => {
                    failure_count += 1;
                }
                MasterSnapshotRefreshOutcome::Stop => return false,
            }
        }
    }

    if failure_count == 0 {
        info!("Library snapshot background refresh completed successfully.");
    } else {
        warn!(
            "Library snapshot background refresh completed with {} failure{}; previous snapshots retained for failed master{}.",
            failure_count,
            if failure_count == 1 { "" } else { "s" },
            if failure_count == 1 { "" } else { "s" },
        );
    }

    true
}

async fn wait_for_shutdown_requested(shutdown_requested: &AtomicBool) {
    while !shutdown_requested.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Loads the latest execution records published by Jellyfin.
/// Callers treat errors as best-effort so unavailable masters do not block
/// startup, reload, or local refresh operations.
async fn refresh_jellyfin_task_history(
    master: &config::MasterConfig,
    scan_config: &config::JellyfinLibraryScanConfig,
    status: &Arc<Mutex<status::RuntimeStatus>>,
) -> Result<(), String> {
    const HISTORY_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

    match tokio::time::timeout(HISTORY_REFRESH_TIMEOUT, async {
        let api = jellyfin::JellyfinApi::new(&master.jellyfin)
            .map_err(|error| format!("Cannot initialize Jellyfin API client: {error}"))?;
        let tasks = api.scheduled_tasks().await?;
        let scan_selector = jellyfin::TaskSelector::Key("RefreshLibrary".to_string());

        let mut guard = status.lock().await;
        let Some(master_status) = guard.masters.iter_mut().find(|entry| entry.id == master.id)
        else {
            return Ok(());
        };

        if let Some(task) = tasks.iter().find(|task| scan_selector.matches(task)) {
            let result = task.last_execution_result.as_ref();
            master_status
                .jellyfin_library_scan
                .jellyfin_last_duration_ms =
                result.and_then(jellyfin::ScheduledTaskExecutionResult::duration_ms);
            master_status.jellyfin_library_scan.jellyfin_last_outcome =
                result.and_then(|entry| entry.status.clone());
            master_status.jellyfin_library_scan.jellyfin_last_error =
                result.and_then(jellyfin_execution_error);
        }

        for configured in &scan_config.followup_tasks {
            let Ok(selector) = configured.selector() else {
                continue;
            };
            let Some(task) = tasks.iter().find(|task| selector.matches(task)) else {
                continue;
            };
            let result = task.last_execution_result.as_ref();

            if let Some(entry) = master_status
                .jellyfin_followup_tasks
                .iter_mut()
                .find(|entry| entry.task == configured.describe())
            {
                entry.jellyfin_last_duration_ms =
                    result.and_then(jellyfin::ScheduledTaskExecutionResult::duration_ms);
                entry.jellyfin_last_outcome = result.and_then(|result| result.status.clone());
                entry.jellyfin_last_error = result.and_then(jellyfin_execution_error);
            }
        }

        Ok(())
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(format!(
            "Timed out after {} refreshing Jellyfin scheduled-task history.",
            format_duration(HISTORY_REFRESH_TIMEOUT)
        )),
    }
}

fn jellyfin_execution_error(result: &jellyfin::ScheduledTaskExecutionResult) -> Option<String> {
    result
        .long_error_message
        .as_deref()
        .filter(|message| !message.trim().is_empty())
        .or(result.error_message.as_deref())
        .filter(|message| !message.trim().is_empty())
        .map(str::to_string)
}

async fn run_jellyfin_library_scan(
    master: &config::MasterConfig,
    refresh_config: &config::JellyfinLibraryScanConfig,
) -> Result<(), String> {
    let poll_interval = refresh_config
        .poll_interval_duration()
        .map_err(|error| format!("Invalid Jellyfin library scan poll interval: {error}"))?;
    let timeout = refresh_config
        .timeout_duration()
        .map_err(|error| format!("Invalid Jellyfin library scan timeout: {error}"))?;

    let api = jellyfin::JellyfinApi::new(&master.jellyfin)
        .map_err(|error| format!("Cannot initialize Jellyfin API client: {error}"))?;

    match tokio::time::timeout(timeout, api.wait_for_library_scan(poll_interval)).await {
        Ok(result) => result,
        Err(_) => Err(format!(
            "Timed out after {} waiting for Jellyfin library scan task (RefreshLibrary).",
            format_duration(timeout)
        )),
    }
}

enum FollowupTasksResult {
    Completed,
    /// A task that must not be skipped failed; later tasks were skipped.
    Stopped,
    Interrupted,
}

async fn record_followup_task(
    status: &Arc<Mutex<status::RuntimeStatus>>,
    master_id: &str,
    task: &str,
    apply: impl FnOnce(&mut status::FollowupTaskStatus),
) {
    let mut guard = status.lock().await;
    if let Some(entry) = guard
        .masters
        .iter_mut()
        .find(|item| item.id == master_id)
        .and_then(|master_status| master_status.followup_task_mut(task))
    {
        apply(entry);
    }
}

/// Runs the configured follow-up Jellyfin tasks in order. The caller must have
/// established that a Jellyfin library scan just succeeded. Each task checks
/// the master's availability when it starts (`require_master`, `wake_master`)
/// and is skipped, without ending the chain, when the master is not available.
/// A lease taken for a task is held until the chain ends so idle shutdown
/// cannot interrupt a later task. A failed task stops the chain unless that
/// task has `continue_on_failure`. Failures never fail the JPC refresh.
async fn run_jellyfin_followup_tasks(
    master: &config::MasterConfig,
    scan_config: &config::JellyfinLibraryScanConfig,
    status: &Arc<Mutex<status::RuntimeStatus>>,
    availability_manager: &Arc<master_availability::MasterAvailabilityManager>,
    task_lockout_manager: &Arc<task_lockout::TaskLockoutManager>,
    availability_enabled: bool,
    shutdown: impl std::future::Future<Output = ()>,
) -> FollowupTasksResult {
    tokio::pin!(shutdown);

    let poll_interval = match scan_config.poll_interval_duration() {
        Ok(interval) => interval,
        Err(error) => {
            let reason =
                format!("Follow-up task runner could not start: invalid poll interval: {error}");
            skip_followup_tasks(status, &master.id, &scan_config.followup_tasks, &reason).await;
            warn!(master = %master.id, %error, "Skipping Jellyfin follow-up tasks.");
            return FollowupTasksResult::Stopped;
        }
    };
    let api = match jellyfin::JellyfinApi::new(&master.jellyfin) {
        Ok(api) => api,
        Err(error) => {
            let reason = format!(
                "Follow-up task runner could not start: invalid Jellyfin API configuration: {error}"
            );
            skip_followup_tasks(status, &master.id, &scan_config.followup_tasks, &reason).await;
            warn!(master = %master.id, %error, "Skipping Jellyfin follow-up tasks.");
            return FollowupTasksResult::Stopped;
        }
    };

    let tasks = &scan_config.followup_tasks;
    let mut leases = Vec::new();
    for (index, task) in tasks.iter().enumerate() {
        let description = task.describe();
        let (selector, timeout) = match (task.selector(), task.timeout_duration()) {
            (Ok(selector), Ok(timeout)) => (selector, timeout),
            (Err(error), _) | (_, Err(error)) => {
                record_followup_task(status, &master.id, &description, |entry| {
                    entry.begin();
                    entry.finish("failed", Some(error.clone()));
                })
                .await;
                if !task.continue_on_failure {
                    skip_followup_tasks(
                        status,
                        &master.id,
                        &tasks[index + 1..],
                        "An earlier follow-up task failed.",
                    )
                    .await;
                    return FollowupTasksResult::Stopped;
                }
                continue;
            }
        };

        let lockout = match task.min_interval_duration() {
            Ok(lockout) => lockout,
            Err(error) => {
                record_followup_task(status, &master.id, &description, |entry| {
                    entry.finish(
                        "failed",
                        Some(format!("Invalid min_interval duration: {error}")),
                    );
                })
                .await;
                if !task.continue_on_failure {
                    skip_followup_tasks(
                        status,
                        &master.id,
                        &tasks[index + 1..],
                        "An earlier follow-up task failed.",
                    )
                    .await;
                    return FollowupTasksResult::Stopped;
                }
                continue;
            }
        };

        let mut lockout_claim =
            match task_lockout_manager.try_claim(&master.id, &description, lockout) {
                Ok(claim) => claim,
                Err(crate::task_lockout::TaskLockoutBlock::AlreadyRunning) => {
                    let reason = "Task is already running.".to_string();
                    debug!(
                        master = %master.id,
                        task = %description,
                        "Skipping Jellyfin follow-up task because it is already running."
                    );
                    record_followup_task(status, &master.id, &description, |entry| {
                        entry.finish("skipped", Some(reason.clone()));
                    })
                    .await;
                    continue;
                }
                Err(crate::task_lockout::TaskLockoutBlock::LockedOut(remaining)) => {
                    let reason = format!(
                        "Task interval active for another {}.",
                        format_duration(remaining)
                    );
                    debug!(
                        master = %master.id,
                        task = %description,
                        remaining = %format_duration(remaining),
                        "Skipping Jellyfin follow-up task because its minimum interval is active."
                    );
                    record_followup_task(status, &master.id, &description, |entry| {
                        entry.finish("skipped", Some(reason.clone()));
                    })
                    .await;
                    continue;
                }
            };

        let requirement = master_gate::MasterRequirement {
            require_master: task.require_master,
            wake_master: task.wake_master,
        };
        let operation = format!("follow-up task ({description})");
        match master_gate::acquire_master_for_operation(
            availability_manager,
            availability_enabled,
            master,
            &operation,
            requirement,
        )
        .await
        {
            Ok(Some(lease)) => leases.push(lease),
            Ok(None) => {}
            Err(reason) => {
                debug!(
                    master = %master.id,
                    task = %description,
                    %reason,
                    "Skipping Jellyfin follow-up task because the master is unavailable."
                );
                record_followup_task(status, &master.id, &description, |entry| {
                    entry.finish("skipped", Some(reason.clone()));
                })
                .await;
                continue;
            }
        }

        record_followup_task(status, &master.id, &description, |entry| entry.begin()).await;
        info!(master = %master.id, task = %description, "Running Jellyfin follow-up task.");

        let label = format!("Jellyfin task ({description})");
        let started = std::time::Instant::now();
        lockout_claim.mark_attempted();
        let outcome = tokio::select! {
            result = tokio::time::timeout(
                timeout,
                api.wait_for_scheduled_task_result(&selector, &label, poll_interval),
            ) => Some(result),
            _ = &mut shutdown => None,
        };
        let duration = started.elapsed();
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);

        let (outcome_name, failure, timed_out) = match outcome {
            None => (
                "interrupted",
                Some("Shutdown requested.".to_string()),
                false,
            ),
            Some(Ok(Ok(_execution))) => ("succeeded", None, false),
            Some(Ok(Err(error))) => ("failed", Some(error), false),
            Some(Err(_)) => (
                "failed",
                Some(format!(
                    "Timed out after {} waiting for {label}.",
                    format_duration(timeout)
                )),
                true,
            ),
        };

        record_followup_task(status, &master.id, &description, |entry| {
            entry.finish(outcome_name, failure.clone());
            entry.last_duration_ms = Some(duration_ms);
            entry.last_timed_out = Some(timed_out);
        })
        .await;

        if let Err(error) = refresh_jellyfin_task_history(master, scan_config, status).await {
            debug!(master = %master.id, task = %description, %error,
                "Could not refresh Jellyfin scheduled-task history after follow-up execution.");
        }

        match outcome_name {
            "succeeded" => info!(
                master = %master.id,
                task = %description,
                duration_ms,
                timed_out,
                "Jellyfin follow-up task completed."
            ),
            "interrupted" => {
                warn!(
                    master = %master.id,
                    task = %description,
                    duration_ms,
                    timed_out,
                    "Jellyfin follow-up task interrupted by shutdown."
                );
                return FollowupTasksResult::Interrupted;
            }
            _ => {
                let error = failure.as_deref().unwrap_or("Unknown task failure");
                warn!(
                    master = %master.id,
                    task = %description,
                    %error,
                    duration_ms,
                    timed_out,
                    "Jellyfin follow-up task failed."
                );
                if !task.continue_on_failure {
                    skip_followup_tasks(
                        status,
                        &master.id,
                        &tasks[index + 1..],
                        "An earlier follow-up task failed.",
                    )
                    .await;
                    return FollowupTasksResult::Stopped;
                }
            }
        }
    }

    FollowupTasksResult::Completed
}

async fn skip_followup_tasks(
    status: &Arc<Mutex<status::RuntimeStatus>>,
    master_id: &str,
    skipped: &[config::JellyfinFollowupTaskConfig],
    reason: &str,
) {
    for task in skipped {
        let description = task.describe();
        debug!(
            master = %master_id,
            task = %description,
            %reason,
            "Skipping Jellyfin follow-up task."
        );
        record_followup_task(status, master_id, &description, |entry| {
            entry.finish("skipped", Some(reason.to_string()));
        })
        .await;
    }
}

async fn mark_master_snapshot_refresh_interrupted(
    status: &Arc<Mutex<status::RuntimeStatus>>,
    master_id: &str,
    message: &str,
) {
    let mut guard = status.lock().await;
    if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master_id) {
        for dataset in [
            &mut master_status.jellyfin_library_snapshot,
            &mut master_status.master_metadata_snapshot,
        ] {
            dataset.last_attempt_at = Some(jiff::Timestamp::now());
            dataset.last_attempt_outcome = Some("interrupted".to_string());
            dataset.last_attempt_message = Some(message.to_string());
        }
    }
}

async fn refresh_one_master_snapshot(
    context: &LibrarySnapshotContext<'_>,
    master: &config::MasterConfig,
    supplied_lease: Option<staging::MasterLeaseGuard>,
    trigger: JellyfinLibraryScanTrigger,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> MasterSnapshotRefreshOutcome {
    let LibrarySnapshotContext {
        snapshot_config,
        retry_config,
        jellyfin_library_scan_config,
        availability_manager,
        task_lockout_manager,
        availability_enabled,
        status,
        refresh_tx,
        reflection_refresh_tx,
    } = context;
    if *shutdown_rx.borrow() {
        info!("Library snapshot background refresh stopping.");
        return MasterSnapshotRefreshOutcome::Stop;
    }

    let start = std::time::Instant::now();
    history::set_target(&master.id);

    {
        let mut guard = status.lock().await;
        if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id) {
            for dataset in [
                &mut master_status.jellyfin_library_snapshot,
                &mut master_status.master_metadata_snapshot,
            ] {
                dataset.last_attempt_at = Some(jiff::Timestamp::now());
                dataset.last_attempt_outcome = Some("running".to_string());
                dataset.last_attempt_message = None;
            }
        }
    }

    let activation = &jellyfin_library_scan_config.activation;
    let scan_lockout = jellyfin_library_scan_config
        .min_interval_duration()
        .unwrap_or_default();
    let operator_offline = availability_manager.is_operator_offline(&master.id).await;
    let snapshot_scan_eligible = !operator_offline
        && jellyfin_library_scan_config.enabled
        && matches!(trigger, JellyfinLibraryScanTrigger::Snapshot)
        && (activation.contains(&config::JellyfinLibraryScanActivation::Always)
            || activation.contains(&config::JellyfinLibraryScanActivation::Snapshot));

    let mut scan_claim = None;
    let mut scan_claim_block = None;
    if snapshot_scan_eligible {
        match task_lockout_manager.try_claim(&master.id, "RefreshLibrary", scan_lockout) {
            Ok(claim) => scan_claim = Some(claim),
            Err(block) => scan_claim_block = Some(block),
        }
    }

    let activate_for_snapshot = snapshot_scan_eligible && scan_claim.is_some();

    // A periodic Jellyfin refresh explicitly activated by `always` or
    // `snapshot` may bring the master online. Other background scans retain
    // their non-waking behavior.
    let mut scan_master_inventory = true;
    let mut master_was_online = supplied_lease.is_some();
    let mut master_lease = supplied_lease;
    let mut master_unavailable = false;

    // A supplied staging-copy lease is already held and must be reused.
    let lifecycle_trigger = match trigger {
        JellyfinLibraryScanTrigger::Manual => config::MasterTrigger::ManualRefresh,
        JellyfinLibraryScanTrigger::Automatic => config::MasterTrigger::ReadActivity,
        JellyfinLibraryScanTrigger::Snapshot => config::MasterTrigger::PeriodicSnapshot,
        JellyfinLibraryScanTrigger::StagingCopy => config::MasterTrigger::StagingCopy,
    };
    if operator_offline {
        scan_master_inventory = false;
        master_unavailable = true;
        info!(
            master = %master.id,
            "Skipping master inventory refresh because the master is manually offline."
        );
    } else if master_lease.is_none() && *availability_enabled && master.availability.enabled {
        let lease_result = if activate_for_snapshot {
            availability_manager
                .ensure_online_and_acquire_lease_with_trigger(&master.id, false, lifecycle_trigger)
                .await
                .map(|_| true)
        } else {
            availability_manager
                .try_acquire_lease_if_online_with_trigger(&master.id, lifecycle_trigger)
                .await
        };

        match lease_result {
            Ok(true) => {
                master_was_online = true;
                master_lease = Some(staging::MasterLeaseGuard::new(
                    Arc::clone(availability_manager),
                    tokio::runtime::Handle::current(),
                    master.id.clone(),
                ));
            }
            Ok(false) => {
                scan_master_inventory = false;
                master_unavailable = true;
                info!(
                    master = %master.id,
                    "Skipping master inventory refresh because the master is offline."
                );
            }
            Err(error) => {
                scan_master_inventory = false;
                master_unavailable = true;
                warn!(
                    master = %master.id,
                    %error,
                    "Could not acquire master lease; skipping inventory refresh."
                );
            }
        }
    }

    // Without availability orchestration, retain the pre-existing direct
    // refresh behavior. There is no lifecycle manager to wake or lease it.
    if !*availability_enabled || !master.availability.enabled {
        master_was_online = true;
    }
    if operator_offline {
        master_was_online = false;
    }

    let should_scan_jellyfin = jellyfin_library_scan_config.enabled
        && master_was_online
        && (activation.contains(&config::JellyfinLibraryScanActivation::Always)
            || (activation.contains(&config::JellyfinLibraryScanActivation::MasterAlreadyOnline))
            || match trigger {
                JellyfinLibraryScanTrigger::Snapshot => {
                    activation.contains(&config::JellyfinLibraryScanActivation::Snapshot)
                }
                JellyfinLibraryScanTrigger::StagingCopy => {
                    activation.contains(&config::JellyfinLibraryScanActivation::StagingCopy)
                }
                JellyfinLibraryScanTrigger::Manual | JellyfinLibraryScanTrigger::Automatic => false,
            });

    // Retain a snapshot claim across the wake/lease operation. Other
    // activation paths claim once the master is known to be online.
    if should_scan_jellyfin && scan_claim.is_none() && scan_claim_block.is_none() {
        match task_lockout_manager.try_claim(&master.id, "RefreshLibrary", scan_lockout) {
            Ok(claim) => scan_claim = Some(claim),
            Err(block) => scan_claim_block = Some(block),
        }
    }
    let run_jellyfin_scan = should_scan_jellyfin && scan_claim.is_some();
    let mut followup_skip_reason = if !should_scan_jellyfin {
        Some("Jellyfin library scan was not activated for this refresh.".to_string())
    } else {
        scan_claim_block.as_ref().map(|block| match block {
            crate::task_lockout::TaskLockoutBlock::AlreadyRunning => {
                "RefreshLibrary is already running.".to_string()
            }
            crate::task_lockout::TaskLockoutBlock::LockedOut(remaining) => format!(
                "Skipped because RefreshLibrary is locked out for another {}.",
                format_duration(*remaining)
            ),
        })
    };

    {
        let mut guard = status.lock().await;
        if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id) {
            master_status
                .jellyfin_library_scan
                .set_applicable(should_scan_jellyfin);
            if let Some(block) = scan_claim_block {
                let reason = match block {
                    crate::task_lockout::TaskLockoutBlock::AlreadyRunning => {
                        "RefreshLibrary is already running.".to_string()
                    }
                    crate::task_lockout::TaskLockoutBlock::LockedOut(remaining) => format!(
                        "Skipped because RefreshLibrary is locked out for another {}.",
                        format_duration(remaining)
                    ),
                };
                debug!(master = %master.id, reason = %reason,
                    "Skipping Jellyfin library scan (RefreshLibrary) because its claim was refused.");
                master_status.jellyfin_library_scan.finish_skipped(reason);
            } else if should_scan_jellyfin {
                master_status.jellyfin_library_scan.begin_attempt();
            }
        }
    }

    let mut jellyfin_scan_succeeded = false;
    if run_jellyfin_scan {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let request = BackgroundReflectionRefreshRequest {
            master_id: master.id.clone(),
            already_leased: master_lease.is_some(),
            reply: reply_tx,
        };

        if reflection_refresh_tx.send(request).await.is_err() {
            let error =
                "Main runtime stopped before the master reflection could be refreshed.".to_string();
            history::failed(&error);
            let mut guard = status.lock().await;
            if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id)
            {
                master_status
                    .jellyfin_library_scan
                    .finish_skipped(error.clone());
                master_status.jellyfin_library_snapshot.last_attempt_outcome =
                    Some("failed".to_string());
                master_status.jellyfin_library_snapshot.last_attempt_message = Some(error.clone());
                master_status.master_metadata_snapshot.last_attempt_outcome =
                    Some("skipped".to_string());
                master_status.master_metadata_snapshot.last_attempt_message = Some(
                    "Skipped because the reflection refresh request could not be serviced."
                        .to_string(),
                );
            }
            drop(guard);
            skip_followup_tasks(
                status,
                &master.id,
                &jellyfin_library_scan_config.followup_tasks,
                "Master reflection refresh request could not be serviced; Jellyfin follow-up tasks were not run.",
            )
            .await;
            debug!(master = %master.id, %error, "Skipping Jellyfin library scan (RefreshLibrary).");
            return MasterSnapshotRefreshOutcome::Failed;
        }

        let reflection_result = tokio::select! {
            result = reply_rx => Some(result),
            result = shutdown_rx.changed() => {
                match result {
                    Ok(()) => info!("Library snapshot background refresh stopping during reflection refresh."),
                    Err(_) => info!("Library snapshot shutdown channel closed during reflection refresh."),
                }
                None
            }
        };

        let Some(reflection_result) = reflection_result else {
            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    master_status.jellyfin_library_scan.finish_interrupted(
                        "Shutdown requested during master reflection refresh.".to_string(),
                    );
                }
            }
            mark_master_snapshot_refresh_interrupted(
                status,
                &master.id,
                "Shutdown requested during master reflection refresh.",
            )
            .await;
            return MasterSnapshotRefreshOutcome::Stop;
        };

        let reflection_failures = match reflection_result {
            Ok(failures) => failures,
            Err(_) => vec!["Main runtime dropped the reflection refresh response.".to_string()],
        };

        if !reflection_failures.is_empty() {
            let error = format!(
                "Master reflection refresh failed; Jellyfin library scan (RefreshLibrary) was not started: {}",
                reflection_failures.join("; ")
            );
            history::failed(&error);
            let now = jiff::Timestamp::now();
            let mut guard = status.lock().await;
            if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id)
            {
                master_status
                    .jellyfin_library_scan
                    .finish_skipped(error.clone());
                master_status.jellyfin_library_snapshot.last_attempt_at = Some(now);
                master_status.jellyfin_library_snapshot.last_attempt_outcome =
                    Some("failed".to_string());
                master_status.jellyfin_library_snapshot.last_attempt_message = Some(error.clone());
                master_status.master_metadata_snapshot.last_attempt_at = Some(now);
                master_status.master_metadata_snapshot.last_attempt_outcome =
                    Some("skipped".to_string());
                master_status.master_metadata_snapshot.last_attempt_message =
                    Some("Skipped because the master reflection refresh failed.".to_string());
            }
            drop(guard);
            skip_followup_tasks(
                status,
                &master.id,
                &jellyfin_library_scan_config.followup_tasks,
                &error,
            )
            .await;
            debug!(master = %master.id, %error, "Skipping Jellyfin library scan (RefreshLibrary).");
            return MasterSnapshotRefreshOutcome::Failed;
        }

        let Some(claim) = scan_claim.as_mut() else {
            let reason = "Jellyfin library scan claim was unexpectedly unavailable.".to_string();
            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    master_status
                        .jellyfin_library_scan
                        .finish_skipped(reason.clone());
                }
            }
            skip_followup_tasks(
                status,
                &master.id,
                &jellyfin_library_scan_config.followup_tasks,
                &reason,
            )
            .await;
            history::failed(&reason);
            error!(master = %master.id, %reason,
                "Cannot run Jellyfin library scan without its exclusive claim.");
            return MasterSnapshotRefreshOutcome::Failed;
        };
        claim.mark_attempted();

        let scan_started = std::time::Instant::now();
        let scan_result = tokio::select! {
            result = run_jellyfin_library_scan(master, jellyfin_library_scan_config) => Some(result),
            result = shutdown_rx.changed() => {
                match result {
                    Ok(()) => info!("Library snapshot background refresh stopping during Jellyfin library scan."),
                    Err(_) => info!("Library snapshot shutdown channel closed during Jellyfin library scan."),
                }
                None
            }
        };

        let Some(scan_result) = scan_result else {
            let elapsed = scan_started.elapsed();
            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    let scan_status = &mut master_status.jellyfin_library_scan;
                    scan_status.last_duration_ms =
                        Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
                    scan_status.last_timed_out = Some(false);
                    scan_status.finish_interrupted(
                        "Shutdown requested during Jellyfin library scan.".to_string(),
                    );
                }
            }
            warn!(master = %master.id, duration = %format_duration(elapsed),
                "Jellyfin library scan interrupted during shutdown.");
            mark_master_snapshot_refresh_interrupted(
                status,
                &master.id,
                "Shutdown requested during Jellyfin library scan.",
            )
            .await;
            return MasterSnapshotRefreshOutcome::Stop;
        };

        let scan_elapsed = scan_started.elapsed();

        if let Err(error) =
            refresh_jellyfin_task_history(master, jellyfin_library_scan_config, status).await
        {
            debug!(master = %master.id, %error,
                "Could not refresh Jellyfin scheduled-task history after library scan.");
        }

        let scan_timed_out = scan_result
            .as_ref()
            .err()
            .is_some_and(|error| error.starts_with("Timed out after"));
        info!(
            master = %master.id,
            status = if scan_result.is_ok() { "succeeded" } else if scan_timed_out { "timed_out" } else { "failed" },
            timed_out = scan_timed_out,
            duration = %format_duration(scan_elapsed),
            "Jellyfin library scan (RefreshLibrary) completed."
        );

        if let Err(error) = scan_result {
            followup_skip_reason = Some(format!("Jellyfin library scan failed: {error}"));
            let now = jiff::Timestamp::now();
            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    let library_status = &mut master_status.jellyfin_library_snapshot;
                    library_status.last_attempt_at = Some(now);
                    library_status.last_attempt_outcome = Some("failed".to_string());
                    library_status.last_attempt_message = Some(error.clone());

                    master_status.jellyfin_library_scan.last_duration_ms =
                        Some(u64::try_from(scan_elapsed.as_millis()).unwrap_or(u64::MAX));
                    master_status.jellyfin_library_scan.last_timed_out = Some(scan_timed_out);
                    master_status
                        .jellyfin_library_scan
                        .finish_failure(error.clone());

                    let metadata_status = &mut master_status.master_metadata_snapshot;
                    metadata_status.last_attempt_at = Some(now);
                    metadata_status.last_attempt_outcome = Some("skipped".to_string());
                    metadata_status.last_attempt_message =
                        Some("Skipped because the Jellyfin library scan task failed.".to_string());
                }
            }

            if !jellyfin_library_scan_config.continue_on_failure {
                if !jellyfin_library_scan_config.followup_tasks.is_empty() {
                    let reason = followup_skip_reason
                        .as_deref()
                        .unwrap_or("Jellyfin library scan failed.");
                    skip_followup_tasks(
                        status,
                        &master.id,
                        &jellyfin_library_scan_config.followup_tasks,
                        reason,
                    )
                    .await;
                }
                history::failed(&format!("Jellyfin library scan failed: {error}"));
                warn!(
                    master = %master.id,
                    %error,
                    "Jellyfin library scan failed; skipping JPC snapshot refresh."
                );
                return MasterSnapshotRefreshOutcome::Failed;
            }

            warn!(
                master = %master.id,
                %error,
                "Jellyfin library scan failed; continuing with JPC snapshot refresh as configured."
            );
        } else {
            let mut guard = status.lock().await;
            if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id)
            {
                master_status.jellyfin_library_scan.last_duration_ms =
                    Some(u64::try_from(scan_elapsed.as_millis()).unwrap_or(u64::MAX));
                master_status.jellyfin_library_scan.last_timed_out = Some(false);
                master_status.jellyfin_library_scan.finish_success();
            }
            jellyfin_scan_succeeded = true;
        }
    }
    drop(scan_claim.take());

    // Synchronous marker lets the shutdown branch detect whether the
    // nested media-info repair was interrupted when this future was dropped.
    let repair_started_at = std::sync::Mutex::new(None);

    let refresh_result = tokio::select! {
        result = app::refresh_master_library_snapshot(
            master,
            snapshot_config,
            retry_config,
            scan_master_inventory,
            master_lease,
            app::MediaInfoRepairContext {
                media_info_repair: &jellyfin_library_scan_config.media_info_repair,
                availability_manager,
                task_lockout_manager,
                repair_started_at: &repair_started_at,
                status,
                availability_enabled: *availability_enabled,
            },
        ) => Some(result),

        result = shutdown_rx.changed() => {
            match result {
                Ok(()) => info!("Library snapshot background refresh stopping."),
                Err(_) => info!("Library snapshot shutdown channel closed; stopping background refresh."),
            }

            let repair_started = repair_started_at
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();

            if let Some(started_at) = repair_started {
                app::record_media_info_repair_interrupted(master, status, started_at).await;
            }

            None
        }
    };

    let Some(refresh_result) = refresh_result else {
        mark_master_snapshot_refresh_interrupted(
            status,
            &master.id,
            "Shutdown requested during JPC library snapshot refresh.",
        )
        .await;
        return MasterSnapshotRefreshOutcome::Stop;
    };

    // Follow-up Jellyfin tasks run after a successful scan and the library
    // refresh (including media-info repair). Each task checks the master's
    // availability when it starts, according to its own settings.
    if jellyfin_scan_succeeded
        && refresh_result.is_ok()
        && !jellyfin_library_scan_config.followup_tasks.is_empty()
    {
        // An interruption needs no special handling here: the refresh has
        // already completed, and the caller checks for shutdown next.
        run_jellyfin_followup_tasks(
            master,
            jellyfin_library_scan_config,
            status,
            availability_manager,
            task_lockout_manager,
            *availability_enabled,
            async {
                let _ = shutdown_rx.changed().await;
            },
        )
        .await;
    } else if !jellyfin_library_scan_config.followup_tasks.is_empty() {
        let reason = followup_skip_reason
            .clone()
            .unwrap_or_else(|| match &refresh_result {
                Err(error) => format!("JPC library snapshot refresh failed: {error}"),
                Ok(_) => "Jellyfin library scan did not complete successfully.".to_string(),
            });
        skip_followup_tasks(
            status,
            &master.id,
            &jellyfin_library_scan_config.followup_tasks,
            &reason,
        )
        .await;
    }

    match refresh_result {
        Ok(result) => {
            let now = jiff::Timestamp::now();
            let mut failed = false;

            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    let library_status = &mut master_status.jellyfin_library_snapshot;

                    library_status.last_attempt_outcome = Some(
                        if result.library_snapshot_saved {
                            "success"
                        } else {
                            "failed"
                        }
                        .to_string(),
                    );
                    library_status.last_attempt_message = result.library_snapshot_error.clone();

                    if result.library_snapshot_saved {
                        library_status.last_successful_save_at = Some(now);
                    } else {
                        failed = true;
                    }

                    let metadata_status = &mut master_status.master_metadata_snapshot;

                    metadata_status.last_attempt_outcome = Some(
                        if result.master_metadata_saved {
                            "success"
                        } else if result.master_metadata_skipped {
                            "skipped"
                        } else {
                            "failed"
                        }
                        .to_string(),
                    );
                    metadata_status.last_attempt_message =
                        result.master_metadata_error.clone().or_else(|| {
                            result.master_metadata_skipped.then(|| {
                                "Skipped because no non-waking master lease was available; previous metadata retained."
                                    .to_string()
                            })
                        });

                    if result.master_metadata_saved {
                        metadata_status.last_successful_save_at = Some(now);
                    } else if !result.master_metadata_skipped {
                        failed = true;
                    }
                }
            }

            if failed {
                let reason = [
                    &result.library_snapshot_error,
                    &result.master_metadata_error,
                ]
                .into_iter()
                .flatten()
                .map(|error| error.to_string())
                .collect::<Vec<_>>()
                .join("; ");
                let reason = format!("snapshot save failed: {reason}");
                if result.library_snapshot_saved || result.master_metadata_saved {
                    history::problem(&reason);
                } else {
                    history::failed(&reason);
                }
            } else if master_unavailable {
                history::note("master offline; inventory not refreshed");
            }

            info!(
                "Library refresh for master '{}' completed after {:.1} seconds ({} items).",
                master.id,
                start.elapsed().as_secs_f64(),
                result.library.items.len()
            );

            let refresh = LibrarySnapshotRefresh {
                master_id: master.id.clone(),
                library: result.library,
                started_at: start,
                operation: history::current(),
            };
            history::expect_apply();

            let send_result = tokio::select! {
                result = refresh_tx.send(refresh) => Some(result),
                result = shutdown_rx.changed() => {
                    match result {
                        Ok(()) => info!("Library snapshot background refresh stopping."),
                        Err(_) => info!("Library snapshot shutdown channel closed; stopping background refresh."),
                    }
                    None
                }
            };

            match send_result {
                Some(Ok(())) => {}
                Some(Err(_)) => {
                    info!("Library snapshot refresh receiver stopped.");
                    return MasterSnapshotRefreshOutcome::Stop;
                }
                None => return MasterSnapshotRefreshOutcome::Stop,
            }

            if failed {
                MasterSnapshotRefreshOutcome::Failed
            } else if master_unavailable {
                MasterSnapshotRefreshOutcome::MasterUnavailable
            } else {
                MasterSnapshotRefreshOutcome::Succeeded
            }
        }
        Err(error) => {
            history::failed(&error.to_string());
            let now = jiff::Timestamp::now();

            {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    let library_status = &mut master_status.jellyfin_library_snapshot;

                    library_status.last_attempt_at = Some(now);
                    library_status.last_attempt_outcome = Some("failed".to_string());
                    library_status.last_attempt_message = Some(error.to_string());

                    let metadata_status = &mut master_status.master_metadata_snapshot;

                    metadata_status.last_attempt_at = Some(now);
                    metadata_status.last_attempt_outcome = Some("skipped".to_string());
                    metadata_status.last_attempt_message =
                        Some("Skipped because the Jellyfin library scan failed.".to_string());
                }
            }

            warn!(
                "Library refresh for master '{}' failed; previous snapshots retained: {error}",
                master.id
            );

            MasterSnapshotRefreshOutcome::Failed
        }
    }
}

fn unmount_sessions(sessions: &mut Vec<(String, fuser::BackgroundSession)>) {
    while let Some((view_id, session)) = sessions.pop() {
        info!("Unmounting view '{}' before process exit.", view_id);
        crate::playback_gate::shutdown_mount(&view_id);

        if let Err(error) = session.umount_and_join() {
            error!(
                "Failed to unmount view '{}' during process cleanup: {error}",
                view_id
            );
        }
    }
}

struct OwnedPathGuard {
    path: std::path::PathBuf,
    device: u64,
    inode: u64,
    description: &'static str,
}

impl OwnedPathGuard {
    fn from_metadata(
        path: &std::path::Path,
        metadata: &std::fs::Metadata,
        description: &'static str,
    ) -> Self {
        use std::os::unix::fs::MetadataExt;

        Self {
            path: path.to_path_buf(),
            device: metadata.dev(),
            inode: metadata.ino(),
            description,
        }
    }
}

impl Drop for OwnedPathGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;

        match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.dev() == self.device && metadata.ino() == self.inode => {
                match std::fs::remove_file(&self.path) {
                    Ok(()) => info!(
                        "{} removed from '{}'.",
                        self.description,
                        self.path.display()
                    ),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => warn!(
                        "Failed to remove owned {} '{}': {error}",
                        self.description,
                        self.path.display()
                    ),
                }
            }
            Ok(_) => warn!(
                "Not removing '{}': it no longer identifies this process's {}.",
                self.path.display(),
                self.description
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => warn!(
                "Cannot verify ownership of {} '{}': {error}",
                self.description,
                self.path.display()
            ),
        }
    }
}
fn remove_stale_pid_file(path: &std::path::Path) -> Result<bool, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(true);
        }
        Err(error) => {
            return Err(format!(
                "failed to inspect existing PID file '{}': {error}",
                path.display()
            ));
        }
    };

    let metadata = file.metadata().map_err(|error| {
        format!(
            "failed to inspect existing PID file '{}': {error}",
            path.display()
        )
    })?;

    let uid = effective_uid();
    if !metadata.is_file() || metadata.uid() != uid {
        return Err(format!(
            "existing PID file '{}' is not a regular file owned by the current UID",
            path.display()
        ));
    }

    let mut contents = String::new();
    file.by_ref()
        .take(64)
        .read_to_string(&mut contents)
        .map_err(|error| {
            format!(
                "failed to read existing PID file '{}': {error}",
                path.display()
            )
        })?;

    let pid = contents.trim().parse::<libc::pid_t>().map_err(|_| {
        format!(
            "existing PID file '{}' does not contain a valid PID; refusing to remove it",
            path.display()
        )
    })?;

    if pid <= 0 {
        return Err(format!(
            "existing PID file '{}' contains an invalid PID; refusing to remove it",
            path.display()
        ));
    }

    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(false);
    }

    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => {}
        Some(libc::EPERM) => return Ok(false),
        _ => {
            return Err(format!(
                "failed to check whether PID {pid} is alive: {error}"
            ));
        }
    }

    // Do not remove a replacement file that appeared after we opened the original.
    let current = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(true);
        }
        Err(error) => {
            return Err(format!(
                "failed to verify existing PID file '{}': {error}",
                path.display()
            ));
        }
    };

    if current.dev() != metadata.dev() || current.ino() != metadata.ino() {
        return Ok(false);
    }

    match std::fs::remove_file(path) {
        Ok(()) => {
            warn!(
                "Removed stale PID file '{}' (PID {pid} is not running).",
                path.display()
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!(
            "failed to remove stale PID file '{}': {error}",
            path.display()
        )),
    }
}

fn create_pid_file(path: &std::path::Path) -> Result<OwnedPathGuard, String> {
    use std::io::Write;

    let pid = std::process::id();
    let open_options = || {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        options
    };

    let mut file = match open_options().open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match remove_stale_pid_file(path)? {
                true => open_options().open(path).map_err(|error| {
                    format!("failed to create PID file '{}': {error}", path.display())
                })?,
                false => {
                    return Err(format!(
                        "PID file '{}' already exists and its process appears to be running",
                        path.display()
                    ));
                }
            }
        }
        Err(error) => {
            return Err(format!(
                "failed to create PID file '{}': {error}",
                path.display()
            ));
        }
    };

    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            drop(file);
            return Err(format!(
                "failed to inspect newly created PID file '{}': {error}; ownership cannot be verified for cleanup",
                path.display()
            ));
        }
    };
    let guard = OwnedPathGuard::from_metadata(path, &metadata, "PID file");

    if let Err(error) = writeln!(file, "{pid}") {
        drop(guard);
        return Err(format!(
            "failed to write PID file '{}': {error}",
            path.display()
        ));
    }

    info!("PID file created at '{}'.", path.display());
    Ok(guard)
}

const DEFAULT_STATUS_SOCKET_PATH: &str = "/tmp/jellyfin-policy-cache/status.sock";

fn prepare_private_status_socket_directory(path: &std::path::Path) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!(
                "failed to create status socket directory '{}': {error}",
                path.display()
            ));
        }
    }

    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| {
            format!(
                "failed to securely open status socket directory '{}': {error}",
                path.display()
            )
        })?;

    let metadata = directory.metadata().map_err(|error| {
        format!(
            "failed to inspect status socket directory '{}': {error}",
            path.display()
        )
    })?;
    let uid = effective_uid();

    if !metadata.is_dir() || metadata.uid() != uid {
        return Err(format!(
            "status socket directory '{}' must be a directory owned by current UID {}",
            path.display(),
            uid
        ));
    }

    if unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
        return Err(format!(
            "failed to restrict status socket directory '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }

    let metadata = directory.metadata().map_err(|error| {
        format!(
            "failed to verify status socket directory '{}': {error}",
            path.display()
        )
    })?;
    if metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(format!(
            "status socket directory '{}' did not retain expected owner and mode 0700",
            path.display()
        ));
    }
    Ok(())
}

fn status_socket_parent_is_private(path: &std::path::Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));

    let metadata = std::fs::metadata(parent)?;
    let uid = effective_uid();

    Ok(metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o777 == 0o700)
}

fn inspect_status_socket(path: &std::path::Path) -> Result<(bool, u64, u64), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("status socket path '{}' is in use: {error}", path.display()))?;

    if metadata.uid() != effective_uid() {
        return Err(format!(
            "status socket path '{}' is owned by UID {}, not the current process",
            path.display(),
            metadata.uid()
        ));
    }

    Ok((
        metadata.file_type().is_socket(),
        metadata.dev(),
        metadata.ino(),
    ))
}

fn remove_stale_status_socket(
    path: &std::path::Path,
    previous_device: u64,
    previous_inode: u64,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;

    let current = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot recheck stale status socket '{}': {error}",
            path.display()
        )
    })?;

    use std::os::unix::fs::FileTypeExt;

    if !current.file_type().is_socket() || current.uid() != effective_uid() {
        return Err(format!(
            "status socket path '{}' is no longer a socket owned by this process",
            path.display()
        ));
    }

    if current.dev() != previous_device || current.ino() != previous_inode {
        return Err(format!(
            "status socket path '{}' changed while checking whether it was stale",
            path.display()
        ));
    }

    std::fs::remove_file(path).map_err(|error| {
        format!(
            "failed to remove stale status socket '{}': {error}",
            path.display()
        )
    })
}

fn inspect_bound_status_socket(path: &std::path::Path) -> Result<std::fs::Metadata, String> {
    std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "failed to inspect newly created status socket '{}': {error}",
            path.display()
        )
    })
}

fn set_status_socket_permissions(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

async fn bind_status_socket(
    path: &std::path::Path,
) -> Result<(tokio::net::UnixListener, OwnedPathGuard), String> {
    if path == std::path::Path::new(DEFAULT_STATUS_SOCKET_PATH) {
        let directory = path
            .parent()
            .ok_or_else(|| "default status socket path has no parent directory".to_string())?
            .to_path_buf();

        tokio::task::spawn_blocking(move || prepare_private_status_socket_directory(&directory))
            .await
            .map_err(|error| format!("status socket directory task failed: {error}"))??;
    } else {
        let inspect_path = path.to_path_buf();
        match tokio::task::spawn_blocking(move || status_socket_parent_is_private(&inspect_path))
            .await
        {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                tracing::warn!(
                    "NOTICE: Parent directory of custom status socket '{}' is not private \
                     (expected ownership by the current UID and mode 0700); \
                     the socket may briefly be accessible before permissions are restricted",
                    path.display()
                );
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    "could not inspect parent directory of custom status socket '{}': {}; \
                     the socket may briefly be accessible before permissions are restricted",
                    path.display(),
                    error
                );
            }
            Err(error) => {
                tracing::warn!(
                    "status socket parent-directory inspection task failed for '{}': {}; \
                     the socket may briefly be accessible before permissions are restricted",
                    path.display(),
                    error
                );
            }
        }
    }

    let listener = match tokio::net::UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(bind_error) if bind_error.kind() == std::io::ErrorKind::AddrInUse => {
            let inspect_path = path.to_path_buf();
            let (is_socket, previous_device, previous_inode) =
                tokio::task::spawn_blocking(move || inspect_status_socket(&inspect_path))
                    .await
                    .map_err(|error| format!("status socket inspection task failed: {error}"))??;

            if !is_socket {
                return Err(format!(
                    "status socket path '{}' already exists and is not a Unix socket",
                    path.display()
                ));
            }

            match tokio::net::UnixStream::connect(path).await {
                Ok(_connection) => {
                    return Err(format!(
                        "status socket '{}' is already served by another process",
                        path.display()
                    ));
                }
                Err(connect_error)
                    if connect_error.kind() == std::io::ErrorKind::ConnectionRefused =>
                {
                    let remove_path = path.to_path_buf();
                    tokio::task::spawn_blocking(move || {
                        remove_stale_status_socket(&remove_path, previous_device, previous_inode)
                    })
                    .await
                    .map_err(|error| format!("stale socket cleanup task failed: {error}"))??;

                    tokio::net::UnixListener::bind(path).map_err(|error| {
                        format!(
                            "failed to create status socket '{}': {error}",
                            path.display()
                        )
                    })?
                }
                Err(connect_error) => {
                    return Err(format!(
                        "cannot determine whether status socket '{}' is active: {connect_error}",
                        path.display()
                    ));
                }
            }
        }
        Err(error) => {
            return Err(format!(
                "failed to create status socket '{}': {error}",
                path.display()
            ));
        }
    };

    let inspect_path = path.to_path_buf();
    let metadata = tokio::task::spawn_blocking(move || inspect_bound_status_socket(&inspect_path))
        .await
        .map_err(|error| format!("bound socket inspection task failed: {error}"))??;

    let guard = OwnedPathGuard::from_metadata(path, &metadata, "status socket");

    let permissions_path = path.to_path_buf();
    let permissions_result =
        tokio::task::spawn_blocking(move || set_status_socket_permissions(&permissions_path))
            .await
            .map_err(|error| format!("socket permissions task failed: {error}"))?;

    if let Err(error) = permissions_result {
        drop(listener);
        drop(guard);
        return Err(format!(
            "failed to set permissions on status socket '{}': {error}",
            path.display()
        ));
    }

    Ok((listener, guard))
}

#[derive(Default)]
struct SessionGuard {
    sessions: Vec<(String, fuser::BackgroundSession)>,
}

impl std::ops::Deref for SessionGuard {
    type Target = Vec<(String, fuser::BackgroundSession)>;

    fn deref(&self) -> &Self::Target {
        &self.sessions
    }
}

impl std::ops::DerefMut for SessionGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sessions
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        unmount_sessions(&mut self.sessions);
    }
}

struct AbortOnDrop<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
}

impl<T> AbortOnDrop<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    async fn abort_and_wait(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

async fn mark_shutdown(
    status: &Arc<Mutex<status::RuntimeStatus>>,
    snapshot_shutdown_tx: &tokio::sync::watch::Sender<bool>,
) {
    {
        let mut status_guard = status.lock().await;
        status_guard.state = status::ProcessState::Stopping;
    }

    let _ = snapshot_shutdown_tx.send(true);
}

fn log_shared_cache_inventory(
    config: &Config,
    runtime_views: &[runtime::RuntimeView],
    operation: &str,
) {
    if !config.share_cached_files_across_views {
        return;
    }

    match cache_shared::build_shared_cache_inventory(config, runtime_views) {
        Ok(inventory) => {
            info!(
                "Shared cache inventory before {operation}: {} physical copies, {} bytes.",
                inventory.physical_copy_count(),
                inventory.physical_bytes(),
            );
        }
        Err(error) => {
            warn!("Shared cache inventory failed before {operation}: {error}");
        }
    }
}

#[derive(Clone)]
struct CacheReconciliationView {
    view_id: String,
    master_id: String,
    selected: Vec<selection::SelectedMedia>,
    effective_cache_selections: Vec<app::EffectiveCacheSelection>,
    cache_tiers: Vec<app::CacheTier>,
}

struct CacheReconciliationSnapshot {
    config: Config,
    masters: HashMap<String, config::MasterConfig>,
    views: Vec<CacheReconciliationView>,
    failed_master_ids: HashSet<String>,
    failed_local_master_ids: HashSet<String>,
    master_inventories: app::MasterFileInventories,
}

fn build_cache_reconciliation_snapshot(
    config: &Config,
    runtime_views: &[runtime::RuntimeView],
    failed_master_ids: &HashSet<String>,
    failed_local_master_ids: &HashSet<String>,
) -> CacheReconciliationSnapshot {
    let mut masters = HashMap::new();
    let mut master_inventories: app::MasterFileInventories = HashMap::new();
    let mut views = Vec::with_capacity(runtime_views.len());

    for runtime_view in runtime_views {
        let application = &runtime_view.application;

        master_inventories
            .entry(application.master.id.clone())
            .or_insert_with(|| application.master_file_inventory.clone());

        for (id, master) in &application.masters {
            masters.entry(id.clone()).or_insert_with(|| master.clone());
        }

        views.push(CacheReconciliationView {
            view_id: application.view.id.clone(),
            master_id: application.master.id.clone(),
            selected: application.selected.clone(),
            effective_cache_selections: application.effective_cache_selections.clone(),
            cache_tiers: application.cache_tiers.clone(),
        });
    }

    CacheReconciliationSnapshot {
        config: config.clone(),
        masters,
        views,
        failed_master_ids: failed_master_ids.clone(),
        failed_local_master_ids: failed_local_master_ids.clone(),
        master_inventories,
    }
}

fn reconcile_and_populate_caches_from_snapshot(
    snapshot: &CacheReconciliationSnapshot,
    io_stats: &io_stats::SharedIoStats,
    shutdown_requested: &AtomicBool,
    population_allowed_master_ids: Option<&HashSet<String>>,
) -> Vec<String> {
    let mut reconciliation_errors = Vec::new();

    // Staging caches are maintained independently of selection rules: stale
    // copies are removed and least-recently-read files evicted to meet limits.
    // Masters that failed to load are skipped, so nothing is deleted on
    // missing information.
    let mut staging_skipped_masters = snapshot.failed_master_ids.clone();
    staging_skipped_masters.extend(snapshot.failed_local_master_ids.iter().cloned());
    reconciliation_errors.extend(staging::registry().maintain_all(
        &snapshot.master_inventories,
        &staging_skipped_masters,
        false,
    ));

    let all_effective_selections = snapshot
        .views
        .iter()
        .flat_map(|view| view.effective_cache_selections.iter().cloned())
        .collect::<Vec<_>>();

    let mut shared_inventory = if snapshot.config.share_cached_files_across_views {
        match cache_shared::build_shared_cache_inventory_from_selections(
            &snapshot.config,
            &all_effective_selections,
        ) {
            Ok(inventory) => {
                info!(
                    "Shared cache inventory before reconciliation: {} physical copies, {} bytes.",
                    inventory.physical_copy_count(),
                    inventory.physical_bytes(),
                );
                Some(inventory)
            }
            Err(error) => {
                let message = format!(
                    "Shared cache inventory failed; skipping cache reconciliation: {error}"
                );
                error!("{message}");
                return vec![message];
            }
        }
    } else {
        None
    };

    for cache in snapshot
        .config
        .caches
        .iter()
        .filter(|cache| !cache.is_staging())
    {
        if shutdown_requested.load(Ordering::Relaxed) {
            info!("Stopping cache reconciliation because shutdown was requested.");
            return reconciliation_errors;
        }

        let dependent_views = snapshot
            .views
            .iter()
            .filter(|view| {
                view.cache_tiers
                    .iter()
                    .any(|tier| tier.config.id == cache.id)
            })
            .collect::<Vec<_>>();

        if dependent_views.iter().any(|view| {
            snapshot.failed_master_ids.contains(&view.master_id)
                || snapshot.failed_local_master_ids.contains(&view.master_id)
        }) {
            info!(
                "Skipping cache '{}' refresh because one or more dependent masters failed to refresh.",
                cache.id
            );
            continue;
        }

        let Some(view) = dependent_views.first() else {
            continue;
        };

        let Some(tier) = view
            .cache_tiers
            .iter()
            .find(|tier| tier.config.id == cache.id)
        else {
            continue;
        };

        let cache_selections = dependent_views
            .iter()
            .map(|view| app::CacheSelection {
                view_id: view.view_id.clone(),
                master_id: view.master_id.clone(),
                selected: view.selected.clone(),
            })
            .collect::<Vec<_>>();

        let effective_selections = app::Application::effective_selections_from(&cache_selections);

        let placement_views = dependent_views
            .iter()
            .map(|view| app::CachePlacementView {
                master_id: &view.master_id,
                selected: &view.selected,
                cache_tiers: &view.cache_tiers,
            })
            .collect::<Vec<_>>();

        let mut population_selections = app::cache_population_selections(
            &effective_selections,
            &snapshot.masters,
            &placement_views,
            cache,
        );
        if let Some(allowed_master_ids) = population_allowed_master_ids {
            population_selections
                .retain(|selection| allowed_master_ids.contains(&selection.master_id));
        }

        let tier_store = tier.store.clone();
        let operations = app::CacheOperations {
            masters: &snapshot.masters,
            cache_tiers: &view.cache_tiers,
        };

        if shutdown_requested.load(Ordering::Relaxed) {
            info!("Stopping cache reconciliation because shutdown was requested.");
            return reconciliation_errors;
        }

        if let Err(error) = operations.remove_stale_cache_files_from_store_with_inventory(
            &tier_store,
            &effective_selections,
            shared_inventory.as_ref(),
        ) {
            let message = format!("Cache reconciliation failed for '{}': {error}", cache.id);
            error!("{message}");
            reconciliation_errors.push(message);
        }

        if let Err(error) = operations
            .populate_cache_tier_with_inventory_cancellable_with_placement(
                &cache.id,
                &population_selections,
                io_stats,
                shared_inventory.as_ref(),
                Some(shutdown_requested),
                false,
            )
        {
            let message = format!("Cache population failed for '{}': {error}", cache.id);
            error!("{message}");
            reconciliation_errors.push(message);
        }

        // Refresh only this physical root so subsequent caches see the
        // removals and copies made during this iteration.
        if let Some(inventory) = shared_inventory.as_mut()
            && let Err(error) = inventory.refresh_cache_root(&snapshot.config, &cache.id)
        {
            let message = format!(
                "Unable to refresh shared-cache inventory for '{}'; \
                         stopping reconciliation to avoid stale placement decisions: {error}",
                cache.id
            );
            error!("{message}");
            reconciliation_errors.push(message);
            return reconciliation_errors;
        }
    }
    reconciliation_errors
}

#[cfg(test)]
fn reconcile_and_populate_caches(
    config: &Config,
    runtime_views: &[runtime::RuntimeView],
    failed_master_ids: &HashSet<String>,
    failed_local_master_ids: &HashSet<String>,
    io_stats: &io_stats::SharedIoStats,
    shutdown_requested: &AtomicBool,
) {
    let snapshot = build_cache_reconciliation_snapshot(
        config,
        runtime_views,
        failed_master_ids,
        failed_local_master_ids,
    );
    let _ =
        reconcile_and_populate_caches_from_snapshot(&snapshot, io_stats, shutdown_requested, None);
}

async fn acquire_cache_population_leases(
    availability_enabled: bool,
    masters: &std::collections::HashMap<String, config::MasterConfig>,
    master_ids: impl IntoIterator<Item = String>,
    availability_manager: &Arc<master_availability::MasterAvailabilityManager>,
) -> (HashSet<String>, Vec<staging::MasterLeaseGuard>, Vec<String>) {
    let runtime = tokio::runtime::Handle::current();
    let mut allowed_master_ids = HashSet::new();
    let mut seen_master_ids = HashSet::new();
    let mut lease_guards = Vec::new();
    let mut errors = Vec::new();

    for master_id in master_ids {
        if !seen_master_ids.insert(master_id.clone()) {
            continue;
        }

        let Some(master) = masters.get(&master_id) else {
            let message = format!(
                "Cannot determine availability policy for master '{}' during cache population.",
                master_id
            );
            error!("{message}");
            errors.push(message);
            continue;
        };

        if availability_manager.is_operator_offline(&master_id).await {
            info!("Skipping cache population for master '{master_id}': it is manually offline.");
            continue;
        }

        if !availability_enabled || !master.availability.enabled {
            allowed_master_ids.insert(master_id);
            continue;
        }

        match availability_manager
            .try_acquire_lease_if_online(&master_id)
            .await
        {
            Ok(true) => {
                allowed_master_ids.insert(master_id.clone());
                lease_guards.push(staging::MasterLeaseGuard::new(
                    Arc::clone(availability_manager),
                    runtime.clone(),
                    master_id,
                ));
            }
            Ok(false) => {
                info!(
                    "Skipping cache population for master '{}' because it is offline.",
                    master_id
                );
            }
            Err(error) => {
                let message = format!(
                    "Could not acquire master lease for cache population on '{}': {error}",
                    master_id
                );
                error!("{message}");
                errors.push(message);
            }
        }
    }

    (allowed_master_ids, lease_guards, errors)
}

async fn reconcile_and_populate_caches_blocking(
    config: &Config,
    runtime_views: &[runtime::RuntimeView],
    failed_master_ids: &HashSet<String>,
    failed_local_master_ids: &HashSet<String>,
    io_stats: &io_stats::SharedIoStats,
    shutdown_requested: &Arc<AtomicBool>,
    availability_manager: &Arc<master_availability::MasterAvailabilityManager>,
) -> Result<Vec<String>, String> {
    let snapshot = build_cache_reconciliation_snapshot(
        config,
        runtime_views,
        failed_master_ids,
        failed_local_master_ids,
    );

    let (population_allowed_master_ids, lease_guards, mut lease_errors) =
        acquire_cache_population_leases(
            snapshot.config.availability.enabled,
            &snapshot.masters,
            snapshot.views.iter().map(|view| view.master_id.clone()),
            availability_manager,
        )
        .await;

    let io_stats = io_stats.clone();
    let shutdown_requested = Arc::clone(shutdown_requested);
    let history_operation = history::current();

    let worker_errors = tokio::task::spawn_blocking(move || {
        // Keep leases alive until blocking filesystem work has actually ended,
        // even if the async caller is cancelled.
        let _lease_guards = lease_guards;
        history::run_blocking(history_operation, || {
            reconcile_and_populate_caches_from_snapshot(
                &snapshot,
                &io_stats,
                &shutdown_requested,
                Some(&population_allowed_master_ids),
            )
        })
    })
    .await
    .map_err(|error| format!("Cache reconciliation blocking task failed: {error}"))?;

    lease_errors.extend(worker_errors);
    Ok(lease_errors)
}

struct RuntimeReflection {
    config: config::ReflectionConfig,
    filesystem: filesystem::ViewFilesystem,
    active_entries: Vec<namespace_snapshot::NamespaceEntry>,
    active_structure: Vec<namespace_snapshot::ReflectionStructureEntry>,
}

fn relink_reflection_staging_caches(
    reflections: &mut [RuntimeReflection],
    blocked_reflection_ids: &std::collections::HashSet<String>,
    registry: &staging::StagingRegistry,
) -> Vec<String> {
    let mut errors = Vec::new();

    for reflection in reflections {
        if blocked_reflection_ids.contains(&reflection.config.id) {
            continue;
        }

        let staging_cache = match reflection.config.staging_cache.as_deref() {
            Some(cache_id) => match registry.get(cache_id) {
                Some(cache) => Some(cache),
                None => {
                    errors.push(format!(
                        "Reflection '{}' staging cache '{}' is not initialized;                          retaining its existing staging-cache attachment",
                        reflection.config.id, cache_id
                    ));
                    continue;
                }
            },
            None => None,
        };

        reflection.filesystem.set_staging(staging_cache);
    }

    errors
}

fn reflection_reconciliation_ids(
    active: &[(&config::ReflectionConfig, config::AccessPolicy)],
    configured: &[config::ReflectionConfig],
    global_access: &config::AccessPolicy,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let removed = active
        .iter()
        .filter(|(active, _)| !configured.iter().any(|new| new.id == active.id))
        .map(|(active, _)| active.id.clone())
        .collect();

    let changed = active
        .iter()
        .filter_map(|(active, applied_access)| {
            configured
                .iter()
                .find(|new| new.id == active.id)
                .filter(|new| {
                    new.mount != active.mount
                        || new.master != active.master
                        || new.root != active.root
                        || new.subpaths != active.subpaths
                        || new.staging_cache != active.staging_cache
                        || new.access.as_ref().unwrap_or(global_access) != applied_access
                })
                .map(|_| active.id.clone())
        })
        .collect();

    (removed, changed)
}

fn reflection_structure_from_entries(
    entries: &[namespace_snapshot::NamespaceEntry],
) -> Vec<namespace_snapshot::ReflectionStructureEntry> {
    let mut structure: Vec<_> = entries
        .iter()
        .map(|entry| namespace_snapshot::ReflectionStructureEntry {
            path: entry.path.clone(),
            kind: entry.kind,
        })
        .collect();
    structure.sort_by(|a, b| a.path.cmp(&b.path));
    structure
}

fn validate_reflection_replacement(
    config: &Config,
    reflection: &config::ReflectionConfig,
    registry: &status::NamespaceScanRegistry,
) -> Result<(), String> {
    let master = config
        .masters
        .iter()
        .find(|master| master.id == reflection.master)
        .ok_or_else(|| {
            format!(
                "Reflection '{}' references missing master '{}'",
                reflection.id, reflection.master
            )
        })?;

    let snapshot_dir = Path::new(&config.library_snapshots.path);
    let snapshot = match namespace_snapshot::validate_mapping_mounts(master).and_then(|()| {
        namespace_snapshot::scan_reflection_with_log(
            master,
            Path::new(&reflection.root),
            &reflection.subpaths,
            &format!("reflection:{}", reflection.id),
            snapshot_dir,
            registry,
        )
    }) {
        Ok(snapshot) => snapshot,
        Err(scan_error) => namespace_snapshot::load_reflection(
            snapshot_dir,
            &reflection.id,
            master,
            Path::new(&reflection.root),
            &reflection.subpaths,
        )
        .map_err(|error| {
            format!(
                "Reflection '{}': scan failed ({scan_error}); snapshot load failed ({error})",
                reflection.id
            )
        })?,
    };

    let jellyfin_root = master
        .resolve_jellyfin_path(Path::new(&reflection.root))
        .ok_or_else(|| {
            format!(
                "Reflection '{}' root does not match a master path mapping",
                reflection.id
            )
        })?;

    namespace_snapshot::filter_reflection(
        &snapshot,
        &jellyfin_root.to_string_lossy(),
        &reflection.subpaths,
    )
    .map_err(|error| format!("Cannot filter reflection '{}': {error}", reflection.id))?;

    Ok(())
}

fn prepare_reflection_mount(
    config: &Config,
    reflection: &config::ReflectionConfig,
    registry: &status::NamespaceScanRegistry,
    mut master_files: Option<
        std::sync::Arc<HashMap<String, crate::library_snapshot::MasterFileMetadata>>,
    >,
) -> Result<(namespace_snapshot::NamespaceSnapshot, std::path::PathBuf), String> {
    let master = config
        .masters
        .iter()
        .find(|master| master.id == reflection.master)
        .ok_or_else(|| {
            format!(
                "Reflection '{}' references missing master '{}'",
                reflection.id, reflection.master
            )
        })?;

    let snapshot_dir = Path::new(&config.library_snapshots.path);
    let snapshot = match namespace_snapshot::validate_mapping_mounts(master).and_then(|()| {
        namespace_snapshot::scan_reflection_with_log(
            master,
            Path::new(&reflection.root),
            &reflection.subpaths,
            &format!("reflection:{}", reflection.id),
            snapshot_dir,
            registry,
        )
    }) {
        Ok(snapshot) => {
            if let Err(error) = namespace_snapshot::save_reflection(
                snapshot_dir,
                &reflection.id,
                master,
                Path::new(&reflection.root),
                &reflection.subpaths,
                &snapshot,
            ) {
                warn!(
                    "Could not save reflection snapshot '{}': {error}",
                    reflection.id
                );
            }
            snapshot
        }
        Err(scan_error) => {
            warn!(
                "Reflection '{}' scan failed ({scan_error}); trying its saved snapshot.",
                reflection.id
            );
            namespace_snapshot::load_reflection(
                snapshot_dir,
                &reflection.id,
                master,
                Path::new(&reflection.root),
                &reflection.subpaths,
            )
            .map_err(|error| {
                format!(
                    "Reflection '{}': scan failed ({scan_error}); snapshot load failed ({error})",
                    reflection.id
                )
            })?
        }
    };

    let jellyfin_root = master
        .resolve_jellyfin_path(Path::new(&reflection.root))
        .ok_or_else(|| {
            format!(
                "Reflection '{}' root does not match a master path mapping",
                reflection.id
            )
        })?;

    let mut filtered = namespace_snapshot::filter_reflection(
        &snapshot,
        &jellyfin_root.to_string_lossy(),
        &reflection.subpaths,
    )
    .map_err(|error| format!("Cannot filter reflection '{}': {error}", reflection.id))?;

    if master_files.is_none() && config.library_snapshots.enabled {
        match library_snapshot::load_with_metadata(snapshot_dir, &reflection.master) {
            Ok((_, _, saved_master_files)) => {
                master_files = Some(std::sync::Arc::new(saved_master_files));
            }
            Err(error) => {
                debug!(
                    "No saved master-file inventory available for reflection master '{}': {error}",
                    reflection.master
                );
            }
        }
    }

    if let Some(master_files) = master_files {
        let enriched = namespace_snapshot::enrich_reflection_sizes(&mut filtered, &master_files);

        if enriched > 0 {
            info!(
                "Restored sizes for {} reflection files from master '{}' inventory.",
                enriched, reflection.master
            );
        }
    } else {
        warn!(
            "No master-file inventory available to restore reflection sizes for master '{}'.",
            reflection.master
        );
    }

    Ok((filtered, jellyfin_root))
}

struct ReflectionMountServices<'a> {
    read_refresh_tx: &'a tokio::sync::watch::Sender<Option<std::time::Instant>>,
    io_stats: &'a io_stats::SharedIoStats,
    scan_registry: status::NamespaceScanRegistry,
    availability_manager: Arc<master_availability::MasterAvailabilityManager>,
    auto_refresh_request_tx: &'a mpsc::UnboundedSender<AutoRefreshRequest>,
    auto_refresh_retry_state: &'a Arc<std::sync::Mutex<AutoRefreshRetryState>>,
}

async fn mount_reflection(
    config: &Config,
    reflection: &config::ReflectionConfig,
    runtime_views: &[runtime::RuntimeView],
    services: ReflectionMountServices<'_>,
) -> Result<(RuntimeReflection, fuser::BackgroundSession), String> {
    let ReflectionMountServices {
        read_refresh_tx,
        io_stats,
        scan_registry,
        availability_manager,
        auto_refresh_request_tx,
        auto_refresh_retry_state,
    } = services;
    let master_files = runtime_views
        .iter()
        .find(|view| view.application.master.id == reflection.master)
        .map(|view| view.application.master_file_inventory.clone());

    let config_for_scan = config.clone();
    let reflection_for_scan = reflection.clone();
    let registry_for_scan = scan_registry.clone();
    let (filtered, jellyfin_root) = tokio::task::spawn_blocking(move || {
        prepare_reflection_mount(
            &config_for_scan,
            &reflection_for_scan,
            &registry_for_scan,
            master_files.map(|inventory| inventory.files.clone()),
        )
    })
    .await
    .map_err(|error| {
        format!(
            "Reflection '{}' blocking preparation task failed: {error}",
            reflection.id
        )
    })??;

    let master = config
        .masters
        .iter()
        .find(|master| master.id == reflection.master)
        .ok_or_else(|| {
            format!(
                "Reflection '{}' references missing master '{}'",
                reflection.id, reflection.master
            )
        })?;

    let cache_stores: Vec<cache::CacheStore> =
        config.caches.iter().map(cache::CacheStore::new).collect();
    let threshold = config
        .refresh
        .read_completion_threshold()
        .map_err(|error| format!("Invalid read completion threshold: {error}"))?;

    let mut filesystem = filesystem::ViewFilesystem::new_with_optional_cache_stores(
        master,
        cache_stores.first().cloned(),
        cache_stores.clone(),
        &[],
        filesystem::ViewFilesystemOptions {
            read_refresh_tx: read_refresh_tx.clone(),
            read_completion_threshold: threshold,
            io_stats: io_stats.clone(),
            uid: 1000,
            gid: 1000,
        },
    );
    filesystem.set_availability_manager(availability_manager, tokio::runtime::Handle::current());
    filesystem.set_read_trigger_enabled(config.refresh.read_trigger_enabled());
    configure_filesystem_auto_refresh(
        &filesystem,
        config,
        &reflection.master,
        auto_refresh_request_tx,
        auto_refresh_retry_state,
    );

    if let Some(cache_id) = reflection.staging_cache.as_deref() {
        let staging_cache = staging::registry().get(cache_id).ok_or_else(|| {
            format!(
                "Reflection '{}' staging cache '{}' is not initialized",
                reflection.id, cache_id
            )
        })?;
        filesystem.set_staging(Some(staging_cache));
    }

    filesystem
        .reload_reflection_namespace(&filtered, &jellyfin_root)
        .map_err(|error| {
            format!(
                "Cannot apply namespace for reflection '{}': {error}",
                reflection.id
            )
        })?;

    info!(
        "Mounting reflection '{}' at {}",
        reflection.id, reflection.mount
    );
    let (filesystem_handle, session) = runtime::mount_view_blocking(
        reflection.id.clone(),
        std::path::PathBuf::from(&reflection.mount),
        filesystem,
        config.effective_reflection_access(reflection).clone(),
    )
    .await
    .map_err(|error| {
        format!(
            "Failed to mount reflection '{}' at '{}': {error}",
            reflection.id, reflection.mount
        )
    })?;

    let runtime_reflection = RuntimeReflection {
        config: reflection.clone(),
        filesystem: filesystem_handle,
        active_entries: filtered.entries.clone(),
        active_structure: reflection_structure_from_entries(&filtered.entries),
    };

    Ok((runtime_reflection, session))
}

enum ReflectionRefreshPreparation {
    StructureUnchanged {
        entry_count: usize,
    },
    Ready {
        filtered: namespace_snapshot::NamespaceSnapshot,
        jellyfin_root: std::path::PathBuf,
        fresh_scan_succeeded: bool,
    },
    Failed(String),
}

fn prepare_reflection_refresh(
    config: &Config,
    reflection: &config::ReflectionConfig,
    registry: &status::NamespaceScanRegistry,
    active_structure: &[namespace_snapshot::ReflectionStructureEntry],
    mut master_files: Option<
        std::sync::Arc<HashMap<String, crate::library_snapshot::MasterFileMetadata>>,
    >,
    force: bool,
    fresh_scan_allowed: bool,
) -> ReflectionRefreshPreparation {
    let Some(master) = config
        .masters
        .iter()
        .find(|master| master.id == reflection.master)
    else {
        return ReflectionRefreshPreparation::Failed(format!(
            "Reflection '{}': master '{}' is missing",
            reflection.id, reflection.master
        ));
    };

    let snapshot_dir = Path::new(&config.library_snapshots.path);

    let (snapshot, fresh_scan_succeeded) = if fresh_scan_allowed {
        if !force {
            match namespace_snapshot::validate_mapping_mounts(master).and_then(|()| {
                namespace_snapshot::scan_reflection_structure_with_log(
                    master,
                    Path::new(&reflection.root),
                    &reflection.subpaths,
                    &format!("reflection:{}", reflection.id),
                    snapshot_dir,
                    registry,
                )
            }) {
                Ok(structure) if structure == active_structure => {
                    info!(
                        "Reflection '{}' structure unchanged ({} entries); skipping full scan.",
                        reflection.id,
                        structure.len()
                    );
                    return ReflectionRefreshPreparation::StructureUnchanged {
                        entry_count: structure.len(),
                    };
                }
                Ok(structure) => info!(
                    "Reflection '{}' structure changed ({} entries); running full scan.",
                    reflection.id,
                    structure.len()
                ),
                Err(error) => warn!(
                    "Reflection '{}' structure pre-scan failed; falling back to full scan: {error}",
                    reflection.id
                ),
            }
        } else {
            info!("Reflection '{}' forced full scan requested.", reflection.id);
        }

        let mut fresh_scan_succeeded = false;
        let snapshot = match namespace_snapshot::validate_mapping_mounts(master) {
            Ok(()) => match namespace_snapshot::scan_reflection_with_log(
                master,
                Path::new(&reflection.root),
                &reflection.subpaths,
                &format!("reflection:{}", reflection.id),
                snapshot_dir,
                registry,
            ) {
                Ok(snapshot) => {
                    fresh_scan_succeeded = true;
                    if let Err(error) = namespace_snapshot::save_reflection(
                        snapshot_dir,
                        &reflection.id,
                        master,
                        Path::new(&reflection.root),
                        &reflection.subpaths,
                        &snapshot,
                    ) {
                        warn!(
                            "Could not save reflection snapshot '{}': {error}",
                            reflection.id
                        );
                    }
                    Some(snapshot)
                }
                Err(error) => {
                    warn!(
                        "Reflection '{}' scan failed; trying saved snapshot: {error}",
                        reflection.id
                    );
                    None
                }
            },
            Err(error) => {
                warn!(
                    "Reflection '{}' master is unavailable; trying saved snapshot: {error}",
                    reflection.id
                );
                None
            }
        };

        (snapshot, fresh_scan_succeeded)
    } else {
        info!(
            "Reflection '{}': master is offline; using saved namespace snapshot.",
            reflection.id
        );
        (None, false)
    };

    let snapshot = match snapshot {
        Some(snapshot) => snapshot,
        None => match namespace_snapshot::load_reflection(
            snapshot_dir,
            &reflection.id,
            master,
            Path::new(&reflection.root),
            &reflection.subpaths,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let message = format!(
                    "Reflection '{}': fresh scan and snapshot fallback failed: {error}",
                    reflection.id
                );
                warn!(
                    "Cannot refresh reflection '{}'; preserving active namespace: {error}",
                    reflection.id
                );
                return ReflectionRefreshPreparation::Failed(message);
            }
        },
    };

    let Some(jellyfin_root) = master.resolve_jellyfin_path(Path::new(&reflection.root)) else {
        warn!(
            "Reflection '{}' root no longer matches a master path mapping; \
             preserving active namespace.",
            reflection.id
        );
        return ReflectionRefreshPreparation::Failed(format!(
            "Reflection '{}': root no longer matches a master path mapping",
            reflection.id
        ));
    };

    let mut filtered = match namespace_snapshot::filter_reflection(
        &snapshot,
        &jellyfin_root.to_string_lossy(),
        &reflection.subpaths,
    ) {
        Ok(filtered) => filtered,
        Err(error) => {
            warn!(
                "Cannot filter refreshed namespace for reflection '{}'; \
                 preserving active namespace: {error}",
                reflection.id
            );
            return ReflectionRefreshPreparation::Failed(format!(
                "Reflection '{}': namespace filtering failed: {error}",
                reflection.id
            ));
        }
    };

    if master_files.is_none() && config.library_snapshots.enabled {
        match crate::library_snapshot::load_with_metadata(snapshot_dir, &reflection.master) {
            Ok((_, _, saved_master_files)) => {
                master_files = Some(std::sync::Arc::new(saved_master_files));
            }
            Err(error) => debug!(
                "No saved master-file inventory available for reflection master '{}': {error}",
                reflection.master
            ),
        }
    }

    if let Some(master_files) = master_files {
        let enriched = namespace_snapshot::enrich_reflection_sizes(&mut filtered, &master_files);

        if enriched > 0 {
            info!(
                "Restored sizes for {} reflection files from master '{}' inventory.",
                enriched, reflection.master
            );
        }
    }

    ReflectionRefreshPreparation::Ready {
        filtered,
        jellyfin_root,
        fresh_scan_succeeded,
    }
}

struct ReflectionRefreshContext<'a> {
    config: &'a Config,
    runtime_views: &'a [runtime::RuntimeView],
    registry: &'a status::NamespaceScanRegistry,
    availability_manager: &'a Arc<master_availability::MasterAvailabilityManager>,
}

struct ReflectionRefreshFailure {
    master_id: String,
    message: String,
}

async fn refresh_reflection_namespaces(
    context: &ReflectionRefreshContext<'_>,
    reflections: &mut [RuntimeReflection],
    only_master: Option<&str>,
    only_reflection: Option<&str>,
    force: bool,
    already_leased_master_ids: HashSet<String>,
) -> Vec<ReflectionRefreshFailure> {
    let config = context.config;
    let runtime_views = context.runtime_views;
    let registry = context.registry;
    let availability_manager = context.availability_manager;

    let mut failures = Vec::new();
    let only_master = only_master.map(str::to_owned);
    let only_reflection = only_reflection.map(str::to_owned);

    for runtime_reflection in reflections.iter_mut() {
        let reflection = runtime_reflection.config.clone();

        if only_master
            .as_deref()
            .is_some_and(|id| id != reflection.master)
            || only_reflection
                .as_deref()
                .is_some_and(|id| id != reflection.id)
        {
            continue;
        }

        if availability_manager
            .is_operator_offline(&reflection.master)
            .await
        {
            info!(
                "Skipping refresh of reflection '{}': master '{}' is manually offline.",
                reflection.id, reflection.master
            );
            history::note(&format!("{} manually offline", reflection.master));
            continue;
        }

        let active_structure = runtime_reflection.active_structure.clone();
        let active_entries = runtime_reflection.active_entries.clone();
        let master_files = runtime_views
            .iter()
            .find(|view| view.application.master.id == reflection.master)
            .map(|view| view.application.master_file_inventory.clone());
        let master_config = config
            .masters
            .iter()
            .find(|master| master.id == reflection.master);

        let mut master_lease = None;
        let fresh_scan_allowed = if already_leased_master_ids.contains(&reflection.master) {
            true
        } else {
            match master_config {
                Some(master) if config.availability.enabled && master.availability.enabled => {
                    match availability_manager
                        .try_acquire_lease_if_online(&master.id)
                        .await
                    {
                        Ok(true) => {
                            master_lease = Some(staging::MasterLeaseGuard::new(
                                Arc::clone(availability_manager),
                                tokio::runtime::Handle::current(),
                                master.id.clone(),
                            ));
                            true
                        }
                        Ok(false) => false,
                        Err(error) => {
                            warn!(
                                "Reflection '{}': could not acquire non-waking master lease: {error}",
                                reflection.id
                            );
                            false
                        }
                    }
                }
                Some(_) => true,
                None => false,
            }
        };

        let reflection_master_id = reflection.master.clone();
        let config = config.clone();
        let scan_registry = registry.clone();

        let preparation = match tokio::task::spawn_blocking(move || {
            let _master_lease = master_lease;
            prepare_reflection_refresh(
                &config,
                &reflection,
                &scan_registry,
                &active_structure,
                master_files.map(|inventory| inventory.files.clone()),
                force,
                fresh_scan_allowed,
            )
        })
        .await
        {
            Ok(preparation) => preparation,
            Err(error) => {
                let message = format!(
                    "Reflection '{}': blocking refresh task failed: {error}",
                    runtime_reflection.config.id
                );
                warn!("{message}");
                failures.push(ReflectionRefreshFailure {
                    master_id: reflection_master_id.clone(),
                    message,
                });
                continue;
            }
        };

        match preparation {
            ReflectionRefreshPreparation::StructureUnchanged { entry_count } => {
                info!(
                    "Reflection '{}' namespace structure remains unchanged ({} entries).",
                    runtime_reflection.config.id, entry_count
                );
            }
            ReflectionRefreshPreparation::Failed(message) => {
                failures.push(ReflectionRefreshFailure {
                    master_id: reflection_master_id.clone(),
                    message,
                });
            }
            ReflectionRefreshPreparation::Ready {
                filtered,
                jellyfin_root,
                fresh_scan_succeeded,
            } => {
                if !force && filtered.entries == active_entries {
                    if fresh_scan_succeeded {
                        runtime_reflection.active_structure =
                            reflection_structure_from_entries(&filtered.entries);
                    }
                    info!(
                        "Reflection '{}' namespace unchanged ({} entries); skipping reload.",
                        runtime_reflection.config.id,
                        filtered.entries.len()
                    );
                    continue;
                }

                let filesystem = runtime_reflection.filesystem.clone();
                let reload = tokio::task::spawn_blocking(move || {
                    let result = filesystem.reload_reflection_namespace(&filtered, &jellyfin_root);
                    (filtered, result)
                })
                .await;

                match reload {
                    Ok((filtered, Ok(()))) => {
                        runtime_reflection.active_entries = filtered.entries.clone();
                        runtime_reflection.active_structure =
                            reflection_structure_from_entries(&filtered.entries);
                        info!(
                            "Refreshed reflection '{}' ({} entries changed).",
                            runtime_reflection.config.id,
                            filtered.entries.len()
                        );
                    }
                    Ok((_, Err(error))) => {
                        warn!(
                            "Could not refresh reflection '{}'; preserving active namespace: {error}",
                            runtime_reflection.config.id
                        );
                        failures.push(ReflectionRefreshFailure {
                            master_id: reflection_master_id.clone(),
                            message: format!(
                                "Reflection '{}': namespace reload failed: {error}",
                                runtime_reflection.config.id
                            ),
                        });
                    }
                    Err(error) => {
                        let message = format!(
                            "Reflection '{}': namespace reload task failed: {error}",
                            runtime_reflection.config.id
                        );
                        warn!("{message}");
                        failures.push(ReflectionRefreshFailure {
                            master_id: reflection_master_id.clone(),
                            message,
                        });
                    }
                }
            }
        }
    }

    failures
}
fn append_reconciliation_errors(
    refresh_failures: &mut Vec<String>,
    reconciliation_errors: &[String],
) {
    refresh_failures.extend(reconciliation_errors.iter().cloned());
}
fn determine_refresh_outcome(failures: &[String]) -> status::RefreshOutcome {
    if failures.is_empty() {
        status::RefreshOutcome::Succeeded
    } else {
        status::RefreshOutcome::PartialFailure
    }
}

fn resolve_master_namespace_snapshot(
    master: &config::MasterConfig,
    snapshots_enabled: bool,
    snapshot_dir: &Path,
    registry: &status::NamespaceScanRegistry,
) -> Result<namespace_snapshot::NamespaceSnapshot, String> {
    let scanned = namespace_snapshot::validate_mapping_mounts(master)
        .and_then(|()| namespace_snapshot::scan_with_log(master, snapshot_dir, registry));

    match scanned {
        Ok(snapshot) => {
            if snapshots_enabled
                && let Err(error) = namespace_snapshot::save_master(snapshot_dir, master, &snapshot)
            {
                warn!(
                    "Could not persist namespace snapshot for master '{}': {error}",
                    master.id
                );
            }
            Ok(snapshot)
        }
        Err(scan_error) if snapshots_enabled => {
            namespace_snapshot::load_master(snapshot_dir, master).map_err(|snapshot_error| {
                format!(
                    "Master scan failed ({scan_error}); snapshot load failed ({snapshot_error})"
                )
            })
        }
        Err(scan_error) => Err(format!(
            "Master scan failed and snapshots are disabled: {scan_error}"
        )),
    }
}

fn load_or_refresh_master_namespace(
    filesystem: &filesystem::ViewFilesystem,
    master: &config::MasterConfig,
    snapshots_enabled: bool,
    snapshot_dir: &Path,
    registry: &status::NamespaceScanRegistry,
) -> Result<(), String> {
    let snapshot =
        resolve_master_namespace_snapshot(master, snapshots_enabled, snapshot_dir, registry)?;
    filesystem.reload_master_namespace(&snapshot)
}
fn load_saved_master_namespace(
    filesystem: &filesystem::ViewFilesystem,
    master: &config::MasterConfig,
    snapshots_enabled: bool,
    snapshot_dir: &Path,
) -> Result<(), String> {
    if !snapshots_enabled {
        return Err("library snapshots are disabled".to_string());
    }

    let snapshot = namespace_snapshot::load_master(snapshot_dir, master)
        .map_err(|error| format!("Could not load saved namespace snapshot: {error}"))?;

    filesystem.reload_master_namespace(&snapshot)
}

struct ViewFilesystemBuildContext<'a> {
    read_refresh_tx: tokio::sync::watch::Sender<Option<std::time::Instant>>,
    read_completion_threshold: u64,
    io_stats: io_stats::SharedIoStats,
    snapshots_enabled: bool,
    snapshot_dir: &'a Path,
    registry: status::NamespaceScanRegistry,
    availability_enabled: bool,
    availability_manager: Arc<master_availability::MasterAvailabilityManager>,
}

async fn build_view_filesystem_blocking(
    application: app::Application,
    context: ViewFilesystemBuildContext<'_>,
) -> Result<(app::Application, filesystem::ViewFilesystem), String> {
    let ViewFilesystemBuildContext {
        read_refresh_tx,
        read_completion_threshold,
        io_stats,
        snapshots_enabled,
        snapshot_dir,
        registry,
        availability_enabled,
        availability_manager,
    } = context;
    let needs_master_scan = application.view.namespace == config::NamespaceMode::AllMaster;

    // Initial AllMaster namespace scans must participate in master idle leases.
    // If orchestration is disabled, preserve the existing scan behavior.
    let (fresh_scan_allowed, master_lease) = if needs_master_scan
        && availability_enabled
        && application.master.availability.enabled
    {
        match availability_manager
            .try_acquire_lease_if_online(&application.master.id)
            .await
        {
            Ok(true) => (
                true,
                Some(staging::MasterLeaseGuard::new(
                    Arc::clone(&availability_manager),
                    tokio::runtime::Handle::current(),
                    application.master.id.clone(),
                )),
            ),
            Ok(false) => {
                warn!(
                    "Master '{}' is offline; loading its saved namespace snapshot.",
                    application.master.id
                );
                (false, None)
            }
            Err(error) => {
                warn!(
                    "Could not acquire initial namespace scan lease for master '{}': {error};                          loading its saved namespace snapshot.",
                    application.master.id
                );
                (false, None)
            }
        }
    } else {
        (true, None)
    };

    let snapshot_dir = snapshot_dir.to_path_buf();
    let runtime_handle = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        // Keep the lease in this blocking worker for the full duration of any
        // initial namespace scan, even if the async caller is cancelled.
        let _master_lease = master_lease;

        let mut filesystem = filesystem::ViewFilesystem::new_with_cache_stores(
            &application.master,
            application.cache_store.clone(),
            application.cache_stores.clone(),
            &application.selected,
            filesystem::ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold,
                io_stats,
                uid: application.view.uid,
                gid: application.view.gid,
            },
        );

        // Views take master file leases and can activate an unavailable
        // master on a read miss, exactly as reflections do.
        filesystem.set_availability_manager(availability_manager, runtime_handle);
        filesystem.set_staging(staging::registry().staging_for_view(&application.view.id));

        if application.view.namespace == config::NamespaceMode::AllMaster {
            if fresh_scan_allowed {
                load_or_refresh_master_namespace(
                    &filesystem,
                    &application.master,
                    snapshots_enabled,
                    &snapshot_dir,
                    &registry,
                )?;
            } else {
                load_saved_master_namespace(
                    &filesystem,
                    &application.master,
                    snapshots_enabled,
                    &snapshot_dir,
                )?;
            }
        }

        Ok((application, filesystem))
    })
    .await
    .map_err(|error| format!("View filesystem construction task failed: {error}"))?
}

async fn load_or_refresh_master_namespace_blocking(
    filesystem: &filesystem::ViewFilesystem,
    master: &config::MasterConfig,
    snapshots_enabled: bool,
    snapshot_dir: &Path,
    registry: status::NamespaceScanRegistry,
) -> Result<(), String> {
    let filesystem = filesystem.clone();
    let master = master.clone();
    let snapshot_dir = snapshot_dir.to_path_buf();

    tokio::task::spawn_blocking(move || {
        load_or_refresh_master_namespace(
            &filesystem,
            &master,
            snapshots_enabled,
            &snapshot_dir,
            &registry,
        )
    })
    .await
    .map_err(|error| format!("Master namespace refresh task failed: {error}"))?
}

async fn load_saved_master_namespace_blocking(
    filesystem: &filesystem::ViewFilesystem,
    master: &config::MasterConfig,
    snapshots_enabled: bool,
    snapshot_dir: &Path,
) -> Result<(), String> {
    let filesystem = filesystem.clone();
    let master = master.clone();
    let snapshot_dir = snapshot_dir.to_path_buf();

    tokio::task::spawn_blocking(move || {
        load_saved_master_namespace(&filesystem, &master, snapshots_enabled, &snapshot_dir)
    })
    .await
    .map_err(|error| format!("Saved master namespace task failed: {error}"))?
}

async fn reload_policy_namespace_blocking(
    filesystem: &filesystem::ViewFilesystem,
    selected: &[crate::selection::SelectedMedia],
) -> Result<(), String> {
    let filesystem = filesystem.clone();
    let selected = selected.to_vec();

    tokio::task::spawn_blocking(move || filesystem.reload_namespace(&selected))
        .await
        .map_err(|error| format!("Policy namespace reload task failed: {error}"))
}

#[cfg(test)]
mod operation_lease_guard_tests {
    use super::*;
    use crate::config::{
        ActivationTrigger, AvailabilityConfig, JellyfinConfig, MasterAvailabilityConfig,
        MasterConfig, MasterType,
    };
    use crate::master_availability::MasterAvailabilityManager;
    use std::sync::Arc;
    use std::time::Duration;

    fn test_master(triggers: Vec<ActivationTrigger>) -> MasterConfig {
        MasterConfig {
            id: "test".into(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".into(),
                api_key: "test".into(),
                user_id: "test".into(),
                request_timeout: None,
            },
            path_mappings: vec![],
            exclude: Vec::new(),
            availability: MasterAvailabilityConfig {
                activation: triggers,
                ..Default::default()
            },
        }
    }

    fn test_manager(enabled: bool) -> Arc<MasterAvailabilityManager> {
        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled,
            ..Default::default()
        }));
        manager.register_master("test", MasterAvailabilityConfig::default(), vec![]);
        manager
    }

    fn test_manager_with_master_config(
        enabled: bool,
        master_config: MasterAvailabilityConfig,
    ) -> Arc<MasterAvailabilityManager> {
        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled,
            readiness: crate::config::ReadinessConfig {
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        }));
        manager.register_master("test", master_config, vec![]);
        manager
    }

    #[test]
    fn playback_episode_refresh_threshold_includes_zero_unless_disabled() {
        assert!(playback_episode_refresh_threshold_reached(Some(0), 3));
        assert!(playback_episode_refresh_threshold_reached(Some(1), 3));
        assert!(playback_episode_refresh_threshold_reached(Some(3), 3));
        assert!(!playback_episode_refresh_threshold_reached(Some(4), 3));
        assert!(!playback_episode_refresh_threshold_reached(None, 3));
        assert!(!playback_episode_refresh_threshold_reached(Some(0), 0));
        assert!(!playback_episode_refresh_threshold_reached(Some(1), 0));
    }

    #[test]
    fn before_operation_gate_matches_only_before_operation_policy() {
        assert!(requires_before_operation_activation(&[
            ActivationTrigger::BeforeOperation
        ]));
        assert!(!requires_before_operation_activation(&[]));
        assert!(!requires_before_operation_activation(&[
            ActivationTrigger::OnReadMiss
        ]));
        assert!(!requires_before_operation_activation(&[
            ActivationTrigger::PlaybackMatch
        ]));
        assert!(requires_before_operation_activation(&[
            ActivationTrigger::OnReadMiss,
            ActivationTrigger::BeforeOperation,
        ]));
    }

    #[test]
    fn tracking_same_master_twice_keeps_one_guard_entry() {
        let manager = test_manager(true);
        let mut guard = OperationLeaseGuard::new(&manager);

        guard.track_acquired("test".into());
        guard.track_acquired("test".into());

        assert_eq!(guard.master_ids, vec!["test".to_string()]);
    }

    #[tokio::test]
    async fn non_before_operation_policies_do_not_acquire_leases() {
        for triggers in [
            Vec::new(),
            vec![ActivationTrigger::OnReadMiss],
            vec![ActivationTrigger::PlaybackMatch],
        ] {
            let manager = test_manager(false);
            let mut guard = OperationLeaseGuard::new(&manager);

            guard
                .acquire_before_operation(&test_master(triggers))
                .await
                .unwrap();

            assert_eq!(manager.active_leases("test").await.unwrap(), 0);
            assert!(guard.master_ids.is_empty());
        }
    }

    #[tokio::test]
    async fn episode_threshold_activation_acquires_and_tracks_lease() {
        let manager = test_manager_with_master_config(
            true,
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::EpisodeRefreshThreshold],
                ..Default::default()
            },
        );
        let mut guard = OperationLeaseGuard::new(&manager);

        guard
            .acquire_episode_refresh_threshold(&test_master(vec![
                ActivationTrigger::EpisodeRefreshThreshold,
            ]))
            .await
            .unwrap();

        assert_eq!(manager.active_leases("test").await.unwrap(), 1);
        assert_eq!(guard.master_ids, vec!["test".to_string()]);

        guard.release_all().await;
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn episode_threshold_activation_requires_registered_opt_in() {
        let manager = test_manager_with_master_config(
            true,
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::PlaybackMatch],
                ..Default::default()
            },
        );
        let mut guard = OperationLeaseGuard::new(&manager);

        guard
            .acquire_episode_refresh_threshold(&test_master(vec![
                ActivationTrigger::EpisodeRefreshThreshold,
            ]))
            .await
            .unwrap();

        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
        assert!(guard.master_ids.is_empty());
    }

    #[tokio::test]
    async fn episode_threshold_activation_does_not_duplicate_existing_lease() {
        let manager = test_manager_with_master_config(
            true,
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::EpisodeRefreshThreshold],
                ..Default::default()
            },
        );
        let mut guard = OperationLeaseGuard::new(&manager);
        let master = test_master(vec![ActivationTrigger::EpisodeRefreshThreshold]);

        guard
            .acquire_episode_refresh_threshold(&master)
            .await
            .unwrap();
        guard
            .acquire_episode_refresh_threshold(&master)
            .await
            .unwrap();

        assert_eq!(manager.active_leases("test").await.unwrap(), 1);
        assert_eq!(guard.master_ids, vec!["test".to_string()]);

        guard.release_all().await;
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn failed_before_operation_activation_does_not_record_lease() {
        let manager = test_manager(false);
        let mut guard = OperationLeaseGuard::new(&manager);

        let error = guard
            .acquire_before_operation(&test_master(vec![ActivationTrigger::BeforeOperation]))
            .await
            .unwrap_err();

        assert!(!error.is_empty());
        assert!(guard.master_ids.is_empty());
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn release_all_releases_lease_and_is_idempotent() {
        let manager = test_manager(true);
        manager.acquire_lease("test").await.unwrap();

        let mut guard = OperationLeaseGuard::new(&manager);
        guard.track_acquired("test".into());
        guard.release_all().await;
        guard.release_all().await;

        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
        assert!(guard.master_ids.is_empty());
    }

    #[tokio::test]
    async fn guard_lease_blocks_shutdown_until_released() {
        let manager = test_manager(true);
        let mut config = MasterAvailabilityConfig {
            enabled: true,
            shutdown: Some(crate::config::LifecycleCommandConfig {
                command: crate::config::CommandSpec {
                    program: "true".into(),
                    args: vec![],
                },
                timeout: "1s".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        config.activation = Vec::new();
        manager.register_master("test", config, vec![]);

        let mut guard = OperationLeaseGuard::new(&manager);
        manager.acquire_lease("test").await.unwrap();
        guard.track_acquired("test".into());

        let error = manager.shutdown_master("test", true).await.unwrap_err();
        assert!(error.contains("active file lease"));
        assert_eq!(manager.active_leases("test").await.unwrap(), 1);

        guard.release_all().await;
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);

        manager.shutdown_master("test", true).await.unwrap();
    }

    #[tokio::test]
    async fn dropping_guard_schedules_lease_release() {
        let manager = test_manager(true);
        manager.acquire_lease("test").await.unwrap();

        {
            let mut guard = OperationLeaseGuard::new(&manager);
            guard.track_acquired("test".into());
            assert_eq!(manager.active_leases("test").await.unwrap(), 1);
        }

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if manager.active_leases("test").await.unwrap() == 0 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop-triggered lease cleanup did not complete");
    }
}

fn requires_before_operation_activation(triggers: &[config::ActivationTrigger]) -> bool {
    triggers.contains(&config::ActivationTrigger::BeforeOperation)
}

struct OperationLeaseGuard {
    manager: Arc<master_availability::MasterAvailabilityManager>,
    master_ids: Vec<String>,
}

impl OperationLeaseGuard {
    fn new(manager: &Arc<master_availability::MasterAvailabilityManager>) -> Self {
        Self {
            manager: Arc::clone(manager),
            master_ids: Vec::new(),
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.master_ids.iter().any(|master_id| master_id == id)
    }

    fn track_acquired(&mut self, id: String) {
        if !self.contains(&id) {
            self.master_ids.push(id);
        }
    }

    async fn acquire_for_trigger(
        &mut self,
        master: &config::MasterConfig,
        trigger: config::MasterTrigger,
    ) -> Result<(), String> {
        if self.contains(&master.id) || !master.availability.activation.contains(&trigger) {
            return Ok(());
        }
        self.manager
            .ensure_online_and_acquire_lease_with_trigger(&master.id, false, trigger)
            .await?;
        self.track_acquired(master.id.clone());
        Ok(())
    }

    async fn acquire_before_operation(
        &mut self,
        master: &config::MasterConfig,
    ) -> Result<(), String> {
        if !requires_before_operation_activation(&master.availability.activation)
            || self.contains(&master.id)
        {
            return Ok(());
        }

        self.manager
            .ensure_online_and_acquire_lease_with_trigger(
                &master.id,
                false,
                config::MasterTrigger::BeforeOperation,
            )
            .await?;
        self.track_acquired(master.id.clone());
        Ok(())
    }

    async fn acquire_episode_refresh_threshold(
        &mut self,
        master: &config::MasterConfig,
    ) -> Result<(), String> {
        if self.contains(&master.id)
            || !self
                .manager
                .episode_refresh_threshold_activation_enabled(&master.id)?
        {
            return Ok(());
        }

        self.manager
            .ensure_online_and_acquire_lease_with_trigger(
                &master.id,
                false,
                config::MasterTrigger::EpisodeRefreshThreshold,
            )
            .await?;
        self.track_acquired(master.id.clone());
        Ok(())
    }

    async fn release_all(&mut self) {
        let ids = std::mem::take(&mut self.master_ids);
        for id in ids {
            if let Err(error) = self.manager.release_lease(&id).await {
                error!("Could not release operation lease for master '{id}': {error}");
            }
        }
    }
}

impl Drop for OperationLeaseGuard {
    fn drop(&mut self) {
        let ids = std::mem::take(&mut self.master_ids);
        if ids.is_empty() {
            return;
        }

        let manager = Arc::clone(&self.manager);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                for id in ids {
                    if let Err(error) = manager.release_lease(&id).await {
                        error!(
                            "Could not release cancelled operation lease for master '{id}': {error}"
                        );
                    }
                }
            });
        } else {
            // A live Tokio runtime is required to release async manager leases.
            error!(
                "Cannot release operation leases without a Tokio runtime: {}",
                ids.join(", ")
            );
        }
    }
}

struct ManualRefreshContext<'a> {
    config: &'a Config,
    activation_trigger: config::MasterTrigger,
    refresh_state: &'a Arc<Mutex<RefreshState>>,
    status: &'a Arc<Mutex<status::RuntimeStatus>>,
    io_stats: &'a io_stats::SharedIoStats,
    shutdown_requested: &'a Arc<AtomicBool>,
    availability_manager: &'a Arc<master_availability::MasterAvailabilityManager>,
    task_lockout_manager: &'a Arc<task_lockout::TaskLockoutManager>,
    episode_threshold_master_ids: &'a [String],
}

async fn handle_manual_refresh(
    context: ManualRefreshContext<'_>,
    runtime_views: &mut [runtime::RuntimeView],
    runtime_reflections: &mut [RuntimeReflection],
    force: bool,
    jellyfin_trigger: JellyfinLibraryScanTrigger,
) -> bool {
    let ManualRefreshContext {
        config,
        activation_trigger,
        refresh_state,
        status,
        io_stats,
        shutdown_requested,
        availability_manager,
        task_lockout_manager,
        episode_threshold_master_ids,
    } = context;
    info!(
        "{} refresh requested.",
        if force { "Forced" } else { "Manual" }
    );

    {
        let mut status_guard = status.lock().await;
        status_guard.begin_refresh();
    }
    let scan_registry = status.lock().await.namespace_scan_registry();

    let mut refresh_failures = Vec::new();
    let mut refreshed_libraries = HashMap::new();

    let mut operation_leases = OperationLeaseGuard::new(availability_manager);
    let mut activation_failed_master_ids: HashSet<String> = HashSet::new();
    let mut master_already_online_ids: HashSet<String> = HashSet::new();

    let jellyfin_scan_config = &config.refresh.jellyfin_library_scan;

    // A refresh neither wakes, reads nor releases a master that an operator
    // holds offline. That is a skip, not a failure.
    let mut offline_master_ids: Vec<String> = Vec::new();
    for master in &config.masters {
        if !availability_manager.is_operator_offline(&master.id).await {
            continue;
        }

        let reason = format!("Master '{}' is manually offline.", master.id);
        info!(master = %master.id, "Skipping refresh: the master is manually offline.");
        history::part_skipped(&reason);
        if jellyfin_scan_config.enabled {
            if let Some(master_status) = status
                .lock()
                .await
                .masters
                .iter_mut()
                .find(|item| item.id == master.id)
            {
                master_status
                    .jellyfin_library_scan
                    .finish_skipped(reason.clone());
            }
            skip_followup_tasks(
                status,
                &master.id,
                &jellyfin_scan_config.followup_tasks,
                &reason,
            )
            .await;
        }
        offline_master_ids.push(master.id.clone());
    }

    if jellyfin_scan_config.enabled
        && jellyfin_scan_config
            .activation
            .contains(&config::JellyfinLibraryScanActivation::MasterAlreadyOnline)
    {
        for master in &config.masters {
            match availability_manager
                .is_online_without_waking_with_trigger(&master.id, activation_trigger)
                .await
            {
                Ok(true) => {
                    master_already_online_ids.insert(master.id.clone());
                }
                Ok(false) => {}
                Err(error) => {
                    debug!(
                        master = %master.id,
                        %error,
                        "Could not establish master-already-online Jellyfin library scan activation."
                    );
                }
            }
        }
    }

    for master_id in episode_threshold_master_ids {
        if offline_master_ids.contains(master_id) {
            continue;
        }

        let Some(master) = config.masters.iter().find(|master| &master.id == master_id) else {
            warn!("Skipping episode-threshold activation for unknown master '{master_id}'.");
            continue;
        };

        match operation_leases
            .acquire_episode_refresh_threshold(master)
            .await
        {
            Ok(()) => {}
            Err(error) => {
                error!(
                    "Could not activate master '{}' for episode-threshold refresh: {error}",
                    master.id
                );
                refresh_failures.push(format!(
                    "Master '{}': episode-threshold activation failed: {error}",
                    master.id
                ));
                activation_failed_master_ids.insert(master.id.clone());
            }
        }
    }

    for master in &config.masters {
        if activation_failed_master_ids.contains(&master.id)
            || offline_master_ids.contains(&master.id)
        {
            continue;
        }

        if activation_trigger != config::MasterTrigger::EpisodeRefreshThreshold
            && master.availability.activation.contains(&activation_trigger)
        {
            match operation_leases
                .acquire_for_trigger(master, activation_trigger)
                .await
            {
                Ok(()) => {}
                Err(error) => {
                    error!(
                        "Could not activate master '{}' for manual refresh: {error}",
                        master.id
                    );
                    refresh_failures.push(format!(
                        "Master '{}': activation failed: {error}",
                        master.id
                    ));
                    activation_failed_master_ids.insert(master.id.clone());
                }
            }
        }
    }

    let reflection_failures = refresh_reflection_namespaces(
        &ReflectionRefreshContext {
            config,
            runtime_views,
            registry: &scan_registry,
            availability_manager,
        },
        runtime_reflections,
        None,
        None,
        force,
        operation_leases.master_ids.iter().cloned().collect(),
    )
    .await;

    let reflection_failed_master_ids: HashSet<String> = reflection_failures
        .iter()
        .map(|failure| failure.master_id.clone())
        .collect();

    refresh_failures.extend(
        reflection_failures
            .into_iter()
            .map(|failure| failure.message),
    );

    for master in &config.masters {
        if activation_failed_master_ids.contains(&master.id)
            || offline_master_ids.contains(&master.id)
        {
            continue;
        }

        if shutdown_requested.load(Ordering::Relaxed) {
            info!("Stopping manual refresh because shutdown was requested.");

            {
                let mut status_guard = status.lock().await;
                status_guard.finish_refresh(
                    status::RefreshOutcome::Interrupted,
                    Some("Shutdown requested during refresh.".to_string()),
                );
            }

            {
                let mut refresh_guard = refresh_state.lock().await;
                refresh_guard.last_completed = Some(std::time::Instant::now());
                refresh_guard.active_since = None;
            }

            operation_leases.release_all().await;
            return false;
        }

        let should_scan_jellyfin = jellyfin_scan_config.enabled
            && (jellyfin_scan_config
                .activation
                .contains(&config::JellyfinLibraryScanActivation::Always)
                || (matches!(jellyfin_trigger, JellyfinLibraryScanTrigger::Manual)
                    && jellyfin_scan_config
                        .activation
                        .contains(&config::JellyfinLibraryScanActivation::Manual))
                || (matches!(jellyfin_trigger, JellyfinLibraryScanTrigger::Automatic)
                    && jellyfin_scan_config
                        .activation
                        .contains(&config::JellyfinLibraryScanActivation::Automatic))
                || master_already_online_ids.contains(&master.id));

        if config.masters.len() > 1 {
            history::set_step_target(&master.id);
        }

        let reflection_refresh_failed = reflection_failed_master_ids.contains(&master.id);
        let scan_lockout = jellyfin_scan_config
            .min_interval_duration()
            .unwrap_or_default();
        let mut scan_claim = None;
        let mut scan_claim_block = None;

        if should_scan_jellyfin && !reflection_refresh_failed {
            match task_lockout_manager.try_claim(&master.id, "RefreshLibrary", scan_lockout) {
                Ok(claim) => scan_claim = Some(claim),
                Err(block) => scan_claim_block = Some(block),
            }
        }

        let run_jellyfin_scan =
            should_scan_jellyfin && !reflection_refresh_failed && scan_claim.is_some();
        let mut followup_skip_reason = if !should_scan_jellyfin {
            Some("Jellyfin library scan was not activated for this refresh.".to_string())
        } else if reflection_refresh_failed {
            Some(
                "Master reflection refresh failed; Jellyfin library scan (RefreshLibrary) was not started."
                    .to_string(),
            )
        } else {
            scan_claim_block.as_ref().map(|block| match block {
                crate::task_lockout::TaskLockoutBlock::AlreadyRunning => {
                    "RefreshLibrary is already running.".to_string()
                }
                crate::task_lockout::TaskLockoutBlock::LockedOut(remaining) => format!(
                    "Skipped because RefreshLibrary is locked out for another {}.",
                    format_duration(*remaining)
                ),
            })
        };

        if should_scan_jellyfin && reflection_refresh_failed {
            warn!(
                master = %master.id,
                "Skipping Jellyfin library scan (RefreshLibrary) because the master reflection refresh failed."
            );
        }

        {
            let mut guard = status.lock().await;
            if let Some(master_status) = guard.masters.iter_mut().find(|item| item.id == master.id)
            {
                master_status
                    .jellyfin_library_scan
                    .set_applicable(should_scan_jellyfin);

                if should_scan_jellyfin && reflection_refresh_failed {
                    master_status.jellyfin_library_scan.finish_skipped(
                        "Master reflection refresh failed; Jellyfin library scan (RefreshLibrary) was not started."
                            .to_string(),
                    );
                } else if let Some(block) = scan_claim_block {
                    let reason = match block {
                        crate::task_lockout::TaskLockoutBlock::AlreadyRunning => {
                            "RefreshLibrary is already running.".to_string()
                        }
                        crate::task_lockout::TaskLockoutBlock::LockedOut(remaining) => format!(
                            "Skipped because RefreshLibrary is locked out for another {}.",
                            format_duration(remaining)
                        ),
                    };
                    debug!(master = %master.id, reason = %reason,
                        "Skipping Jellyfin library scan (RefreshLibrary) because its claim was refused.");
                    master_status.jellyfin_library_scan.finish_skipped(reason);
                } else if should_scan_jellyfin {
                    master_status.jellyfin_library_scan.begin_attempt();
                }
            }
        }

        let mut jellyfin_scan_succeeded = false;
        if run_jellyfin_scan {
            let Some(claim) = scan_claim.as_mut() else {
                let reason =
                    "Jellyfin library scan claim was unexpectedly unavailable.".to_string();
                {
                    let mut guard = status.lock().await;
                    if let Some(master_status) =
                        guard.masters.iter_mut().find(|item| item.id == master.id)
                    {
                        master_status
                            .jellyfin_library_scan
                            .finish_skipped(reason.clone());
                    }
                }
                followup_skip_reason = Some(reason.clone());
                skip_followup_tasks(
                    status,
                    &master.id,
                    &jellyfin_scan_config.followup_tasks,
                    &reason,
                )
                .await;
                error!(master = %master.id, %reason,
                    "Cannot run Jellyfin library scan without its exclusive claim; skipping this master.");
                refresh_failures.push(format!("Master '{}': {reason}", master.id));
                drop(scan_claim.take());
                continue;
            };
            claim.mark_attempted();

            let scan_started = std::time::Instant::now();
            let scan_result = tokio::select! {
                result = run_jellyfin_library_scan(master, jellyfin_scan_config) => Some(result),
                _ = wait_for_shutdown_requested(shutdown_requested) => None,
            };

            let Some(scan_result) = scan_result else {
                let elapsed = scan_started.elapsed();
                {
                    let mut guard = status.lock().await;
                    if let Some(master_status) =
                        guard.masters.iter_mut().find(|item| item.id == master.id)
                    {
                        let scan_status = &mut master_status.jellyfin_library_scan;
                        scan_status.last_duration_ms =
                            Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
                        scan_status.last_timed_out = Some(false);
                        scan_status.finish_interrupted(
                            "Shutdown requested during Jellyfin library scan.".to_string(),
                        );
                    }
                }
                warn!(master = %master.id, duration = %format_duration(elapsed),
                    "Jellyfin library scan interrupted during shutdown.");
                info!(
                    "Stopping refresh because shutdown was requested during Jellyfin library scan."
                );
                {
                    let mut status_guard = status.lock().await;
                    status_guard.finish_refresh(
                        status::RefreshOutcome::Interrupted,
                        Some("Shutdown requested during Jellyfin library scan.".to_string()),
                    );
                }
                {
                    let mut refresh_guard = refresh_state.lock().await;
                    refresh_guard.last_completed = Some(std::time::Instant::now());
                    refresh_guard.active_since = None;
                }
                operation_leases.release_all().await;
                return false;
            };

            let scan_elapsed = scan_started.elapsed();
            let scan_timed_out = scan_result
                .as_ref()
                .err()
                .is_some_and(|error| error.starts_with("Timed out after"));
            info!(
                master = %master.id,
                status = if scan_result.is_ok() { "succeeded" } else if scan_timed_out { "timed_out" } else { "failed" },
                timed_out = scan_timed_out,
                duration = %format_duration(scan_elapsed),
                "Jellyfin library scan (RefreshLibrary) completed."
            );

            if let Err(error) = scan_result {
                followup_skip_reason = Some(format!("Jellyfin library scan failed: {error}"));
                {
                    let mut guard = status.lock().await;
                    if let Some(master_status) =
                        guard.masters.iter_mut().find(|item| item.id == master.id)
                    {
                        master_status.jellyfin_library_scan.last_duration_ms =
                            Some(u64::try_from(scan_elapsed.as_millis()).unwrap_or(u64::MAX));
                        master_status.jellyfin_library_scan.last_timed_out = Some(scan_timed_out);
                        master_status
                            .jellyfin_library_scan
                            .finish_failure(error.clone());
                    }
                }
                if jellyfin_scan_config.continue_on_failure {
                    warn!(
                        master = %master.id,
                        %error,
                        "Jellyfin library scan failed; continuing with JPC refresh as configured."
                    );
                } else {
                    if !jellyfin_scan_config.followup_tasks.is_empty() {
                        let reason = followup_skip_reason
                            .as_deref()
                            .unwrap_or("Jellyfin library scan failed.");
                        skip_followup_tasks(
                            status,
                            &master.id,
                            &jellyfin_scan_config.followup_tasks,
                            reason,
                        )
                        .await;
                    }
                    error!(
                        master = %master.id,
                        %error,
                        "Jellyfin library scan failed; skipping JPC refresh for this master."
                    );
                    refresh_failures.push(format!(
                        "Master '{}': Jellyfin library scan failed: {error}",
                        master.id
                    ));
                    continue;
                }
            } else {
                let mut guard = status.lock().await;
                if let Some(master_status) =
                    guard.masters.iter_mut().find(|item| item.id == master.id)
                {
                    master_status.jellyfin_library_scan.last_duration_ms =
                        Some(u64::try_from(scan_elapsed.as_millis()).unwrap_or(u64::MAX));
                    master_status.jellyfin_library_scan.last_timed_out = Some(false);
                    master_status.jellyfin_library_scan.finish_success();
                }
                jellyfin_scan_succeeded = true;
            }
        }
        drop(scan_claim.take());

        let library_start = std::time::Instant::now();

        match app::load_master_library_with_retry(master, &config.library_retry).await {
            Ok(mut library) => {
                let repair_config = &jellyfin_scan_config.media_info_repair;
                if repair_config.enabled {
                    let repair_started_at = std::sync::Mutex::new(None);
                    app::repair_master_media_info(
                        master,
                        &mut library,
                        &config.library_retry,
                        app::MediaInfoRepairContext {
                            media_info_repair: repair_config,
                            availability_manager,
                            task_lockout_manager,
                            repair_started_at: &repair_started_at,
                            status,
                            availability_enabled: config.availability.enabled,
                        },
                        wait_for_shutdown_requested(shutdown_requested),
                    )
                    .await;
                }

                if jellyfin_scan_succeeded && !jellyfin_scan_config.followup_tasks.is_empty() {
                    let result = run_jellyfin_followup_tasks(
                        master,
                        jellyfin_scan_config,
                        status,
                        availability_manager,
                        task_lockout_manager,
                        config.availability.enabled,
                        wait_for_shutdown_requested(shutdown_requested),
                    )
                    .await;
                    if matches!(result, FollowupTasksResult::Interrupted) {
                        warn!(master = %master.id, "Jellyfin follow-up tasks interrupted by shutdown.");
                    }
                } else if !jellyfin_scan_config.followup_tasks.is_empty() {
                    let reason = followup_skip_reason
                        .as_deref()
                        .unwrap_or("Jellyfin library scan did not complete successfully.");
                    skip_followup_tasks(
                        status,
                        &master.id,
                        &jellyfin_scan_config.followup_tasks,
                        reason,
                    )
                    .await;
                }

                info!(
                    "Jellyfin master '{}' refreshed in {:?} ({} items)",
                    master.id,
                    library_start.elapsed(),
                    library.items.len()
                );

                refreshed_libraries.insert(master.id.clone(), library);
            }
            Err(error) => {
                if !jellyfin_scan_config.followup_tasks.is_empty() {
                    let reason = followup_skip_reason
                        .clone()
                        .unwrap_or_else(|| format!("Jellyfin library load failed: {error}"));
                    skip_followup_tasks(
                        status,
                        &master.id,
                        &jellyfin_scan_config.followup_tasks,
                        &reason,
                    )
                    .await;
                }
                error!("Failed to refresh Jellyfin master '{}': {error}", master.id);
                refresh_failures.push(format!("Master '{}': {error}", master.id));
            }
        }
    }

    let mut failed_local_master_ids: HashSet<String> = HashSet::new();

    for runtime_view in runtime_views.iter_mut() {
        let master_id = runtime_view.application.master.id.clone();

        let Some(library) = refreshed_libraries.get(&master_id) else {
            if offline_master_ids.contains(&master_id) {
                continue;
            }
            error!(
                "Skipping refresh for view '{}': master '{}' was not refreshed",
                runtime_view.application.view.id, master_id
            );
            continue;
        };

        info!("Refreshing view '{}'.", runtime_view.application.view.id);

        match runtime_view.update_library_async(library.clone()).await {
            app::RefreshSelectionResult::Changed => {
                info!(
                    "View '{}' selection changed; reloading FUSE namespace.",
                    runtime_view.application.view.id
                );

                if runtime_view.application.view.namespace == config::NamespaceMode::AllMaster {
                    if let Err(error) = load_or_refresh_master_namespace_blocking(
                        &runtime_view.filesystem,
                        &runtime_view.application.master,
                        config.library_snapshots.enabled,
                        Path::new(&config.library_snapshots.path),
                        scan_registry.clone(),
                    )
                    .await
                    {
                        let message = format!(
                            "Cannot refresh all-master namespace for view '{}': {error}",
                            runtime_view.application.view.id
                        );
                        error!("{message}");
                        refresh_failures.push(message);
                    }
                } else {
                    if let Err(error) = reload_policy_namespace_blocking(
                        &runtime_view.filesystem,
                        &runtime_view.application.selected,
                    )
                    .await
                    {
                        let message = format!(
                            "Cannot reload policy namespace for view '{}': {error}",
                            runtime_view.application.view.id
                        );
                        error!("{message}");
                        refresh_failures.push(message);
                    }
                }

                true
            }

            app::RefreshSelectionResult::Unchanged => {
                debug!(
                    "View '{}' selection unchanged.",
                    runtime_view.application.view.id
                );

                if runtime_view.application.view.namespace == config::NamespaceMode::AllMaster {
                    if let Err(error) = load_or_refresh_master_namespace_blocking(
                        &runtime_view.filesystem,
                        &runtime_view.application.master,
                        config.library_snapshots.enabled,
                        Path::new(&config.library_snapshots.path),
                        scan_registry.clone(),
                    )
                    .await
                    {
                        let message = format!(
                            "Could not refresh all-master namespace for view '{}': {error}",
                            runtime_view.application.view.id
                        );
                        warn!("{message}");
                        refresh_failures.push(message);
                    }
                } else if force {
                    info!(
                        "Forced refresh: reloading unchanged policy namespace for view '{}'.",
                        runtime_view.application.view.id
                    );

                    if let Err(error) = reload_policy_namespace_blocking(
                        &runtime_view.filesystem,
                        &runtime_view.application.selected,
                    )
                    .await
                    {
                        let message = format!(
                            "Could not reload policy namespace for view '{}': {error}",
                            runtime_view.application.view.id
                        );
                        error!("{message}");
                        refresh_failures.push(message);
                    }
                }

                true
            }

            app::RefreshSelectionResult::MasterUnavailable => {
                failed_local_master_ids.insert(master_id.clone());
                false
            }
        };
    }

    let failed_master_ids = config
        .masters
        .iter()
        .filter(|master| !refreshed_libraries.contains_key(&master.id))
        .map(|master| master.id.clone())
        .collect::<HashSet<_>>();

    for master_id in &failed_local_master_ids {
        refresh_failures.push(format!("Local media unavailable for master '{master_id}'"));
    }

    // Pass 1: refresh each successful view's own selections without
    // overwriting another view's selection state.
    for view in runtime_views.iter_mut() {
        let master_id = &view.application.master.id;
        if failed_master_ids.contains(master_id) || failed_local_master_ids.contains(master_id) {
            continue;
        }

        view.application
            .rebuild_cache_selections(vec![app::CacheSelection {
                view_id: view.application.view.id.clone(),
                master_id: master_id.clone(),
                selected: view.application.selected.clone(),
            }]);
    }

    // Shared inventory is rebuilt per cache below because reconciliation
    // modifies the physical cache filesystem.

    {
        let mut status_guard = status.lock().await;
        status_guard.reconciliation_error = None;
    }

    match reconcile_and_populate_caches_blocking(
        config,
        runtime_views,
        &failed_master_ids,
        &failed_local_master_ids,
        io_stats,
        shutdown_requested,
        availability_manager,
    )
    .await
    {
        Ok(errors) => {
            append_reconciliation_errors(&mut refresh_failures, &errors);

            let mut status_guard = status.lock().await;
            status_guard.reconciliation_error = (!errors.is_empty()).then(|| errors.join("; "));
        }
        Err(error) => {
            error!("Cache reconciliation task failed: {error}");
            refresh_failures.push(format!("Cache reconciliation task failed: {error}"));

            let mut status_guard = status.lock().await;
            status_guard.reconciliation_error = Some(error);
        }
    }

    if shutdown_requested.load(Ordering::Relaxed) {
        info!("Manual refresh stopped during shutdown.");

        {
            let mut status_guard = status.lock().await;
            status_guard.finish_refresh(
                status::RefreshOutcome::Interrupted,
                Some("Shutdown requested during refresh.".to_string()),
            );
        }

        {
            let mut refresh_guard = refresh_state.lock().await;
            refresh_guard.last_completed = Some(std::time::Instant::now());
            refresh_guard.active_since = None;
        }

        operation_leases.release_all().await;
        return false;
    }

    let reports =
        mount_check::check_all(runtime_views, mount_check::CheckProfile::post_refresh()).await;

    {
        let mut status_guard = status.lock().await;

        for report in &reports {
            report.log("post-refresh");
            status_guard.update_view_mount_check(report);
        }
    }

    if force {
        history::note("forced");
    }
    if refreshed_libraries.is_empty() && !refresh_failures.is_empty() {
        history::failed(&refresh_failures.join("; "));
    }

    let outcome = determine_refresh_outcome(&refresh_failures);

    if !offline_master_ids.is_empty() && !refreshed_libraries.is_empty() {
        history::succeeded();
    }

    let message = refresh_failures
        .iter()
        .cloned()
        .chain(
            offline_master_ids
                .iter()
                .map(|id| format!("Master '{id}' skipped: manually offline")),
        )
        .collect::<Vec<_>>()
        .join("; ");
    let message = (!message.is_empty()).then_some(message);

    {
        let mut status_guard = status.lock().await;
        status_guard.finish_refresh(outcome, message);
    }

    match outcome {
        status::RefreshOutcome::Succeeded => info!("Refresh completed successfully."),
        status::RefreshOutcome::PartialFailure => {
            error!(
                "Refresh completed with failures: {}",
                refresh_failures.join("; ")
            );
        }
        _ => unreachable!("refresh outcome was selected above"),
    }

    {
        let mut state = refresh_state.lock().await;
        state.last_completed = Some(std::time::Instant::now());
        state.active_since = None;
    }

    operation_leases.release_all().await;
    refresh_failures.is_empty()
}
async fn handle_validate_cache(
    runtime_views: &[runtime::RuntimeView],
    status: &Arc<Mutex<status::RuntimeStatus>>,
    availability_manager: &Arc<master_availability::MasterAvailabilityManager>,
) {
    info!("Cache validation requested.");

    let mut validated_caches = HashSet::new();
    let mut operation_leases = OperationLeaseGuard::new(availability_manager);
    let mut activation_failed_master_ids: HashSet<String> = HashSet::new();

    for runtime_view in runtime_views {
        let cache_id = runtime_view.application.cache.id.clone();

        if !validated_caches.insert(cache_id.clone()) {
            continue;
        }

        let master = &runtime_view.application.master;

        if requires_before_operation_activation(&master.availability.activation)
            && !operation_leases.contains(&master.id)
            && !activation_failed_master_ids.contains(&master.id)
        {
            match operation_leases.acquire_before_operation(master).await {
                Ok(()) => {}
                Err(error) => {
                    activation_failed_master_ids.insert(master.id.clone());
                    error!(
                        "Could not activate master '{}' for cache validation: {error}",
                        master.id
                    );
                    status.lock().await.record_cache_validation_attempt(
                        &cache_id,
                        "failed",
                        Some(format!("Master activation failed: {error}")),
                    );
                    continue;
                }
            }
        } else if activation_failed_master_ids.contains(&master.id) {
            status.lock().await.record_cache_validation_attempt(
                &cache_id,
                "failed",
                Some(format!(
                    "Master '{}' activation previously failed",
                    master.id
                )),
            );
            continue;
        }

        let master_for_availability = master.clone();
        let local_media_available = match tokio::task::spawn_blocking(move || {
            master_for_availability.is_local_media_available()
        })
        .await
        {
            Ok(available) => available,
            Err(error) => {
                error!(
                    "Local media availability check failed for master '{}': {error}",
                    master.id
                );
                false
            }
        };

        if !local_media_available {
            warn!(
                "Skipping cache validation for '{}': master '{}' local media is unavailable.",
                cache_id, master.id
            );
            status.lock().await.record_cache_validation_attempt(
                &cache_id,
                "skipped",
                Some(format!("Master '{}' local media is unavailable", master.id)),
            );
            continue;
        }

        let master_for_validation = master.clone();
        let library_for_validation = runtime_view.application.library.clone();
        let cache_store_for_validation = runtime_view.application.cache_store.clone();

        let validation_result = tokio::task::spawn_blocking(move || {
            let master_files = crate::library_snapshot::build_master_file_inventory(
                &master_for_validation,
                &library_for_validation,
            )
            .map_err(|error| (true, error.to_string()))?;

            cache_store_for_validation
                .validate(&master_for_validation, &master_files)
                .map_err(|error| (false, error.to_string()))
        })
        .await;

        match validation_result {
            Ok(Ok(report)) => {
                let mut status_guard = status.lock().await;
                status_guard.update_cache_validation(&cache_id, &report);
            }

            Ok(Err((true, error))) => {
                error!(
                    "Cache validation inventory failed for master '{}': {error}",
                    master.id
                );
                status.lock().await.record_cache_validation_attempt(
                    &cache_id,
                    "failed",
                    Some(error.to_string()),
                );
            }

            Ok(Err((false, error))) => {
                status.lock().await.record_cache_validation_attempt(
                    &cache_id,
                    "failed",
                    Some(error.to_string()),
                );
                error!("Cache validation failed for '{}': {error}", cache_id);
            }

            Err(error) => {
                let message = format!("Cache validation task failed: {error}");
                status.lock().await.record_cache_validation_attempt(
                    &cache_id,
                    "failed",
                    Some(message.clone()),
                );
                error!("Cache validation failed for '{}': {message}", cache_id);
            }
        }
    }

    operation_leases.release_all().await;
}
#[cfg(test)]
fn handle_maintain_cache(config: &Config, runtime_views: &[runtime::RuntimeView]) {
    info!("Cache maintenance requested.");
    log_shared_cache_inventory(config, runtime_views, "cache maintenance");

    let all_selections = runtime_views
        .iter()
        .flat_map(|view| view.application.effective_cache_selections.iter().cloned())
        .collect::<Vec<_>>();

    for cache in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let mut cache_tier = None;
        let mut rank_sources = Vec::new();

        for runtime_view in runtime_views {
            if let Some(tier) = runtime_view
                .application
                .cache_tiers
                .iter()
                .find(|tier| tier.config.id == cache.id)
            {
                if cache_tier.is_none() {
                    cache_tier = Some(tier.clone());
                }

                rank_sources.push(app::CacheRankSource {
                    masters: runtime_view.application.masters.clone(),
                    selections: runtime_view.application.effective_cache_selections.clone(),
                });
            }
        }

        let Some(tier) = cache_tier else {
            continue;
        };

        let inventory = if config.share_cached_files_across_views {
            match cache_shared::build_shared_cache_inventory_from_selections(
                config,
                &all_selections,
            ) {
                Ok(inventory) => Some(inventory),
                Err(error) => {
                    error!(
                        "Cache maintenance aborted for '{}': shared inventory failed: {}",
                        cache.id, error
                    );
                    continue;
                }
            }
        } else {
            None
        };

        if let Err(error) =
            app::maintain_cache_for_rank_sources(&tier, &rank_sources, inventory.as_ref())
        {
            error!("Cache maintenance failed for '{}': {error}", cache.id);
        }
    }
}

async fn handle_maintain_cache_blocking(config: &Config, runtime_views: &[runtime::RuntimeView]) {
    info!("Cache maintenance requested.");
    log_shared_cache_inventory(config, runtime_views, "cache maintenance");

    let all_selections = runtime_views
        .iter()
        .flat_map(|view| view.application.effective_cache_selections.iter().cloned())
        .collect::<Vec<_>>();

    let worker_config = config.clone();
    let mut plans = Vec::new();

    for cache in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let mut cache_tier = None;
        let mut rank_sources = Vec::new();

        for runtime_view in runtime_views {
            if let Some(tier) = runtime_view
                .application
                .cache_tiers
                .iter()
                .find(|tier| tier.config.id == cache.id)
            {
                if cache_tier.is_none() {
                    cache_tier = Some(tier.clone());
                }

                rank_sources.push(app::CacheRankSource {
                    masters: runtime_view.application.masters.clone(),
                    selections: runtime_view.application.effective_cache_selections.clone(),
                });
            }
        }

        if let Some(tier) = cache_tier
            && !rank_sources.is_empty()
        {
            plans.push((tier, rank_sources));
        }
    }

    let result = tokio::task::spawn_blocking(move || {
        for (tier, rank_sources) in plans {
            let inventory = if worker_config.share_cached_files_across_views {
                match cache_shared::build_shared_cache_inventory_from_selections(
                    &worker_config,
                    &all_selections,
                ) {
                    Ok(inventory) => Some(inventory),
                    Err(error) => {
                        error!(
                            "Cache maintenance aborted for '{}': shared inventory failed: {}",
                            tier.config.id, error
                        );
                        continue;
                    }
                }
            } else {
                None
            };

            if let Err(error) =
                app::maintain_cache_for_rank_sources(&tier, &rank_sources, inventory.as_ref())
            {
                error!("Cache maintenance failed for '{}': {error}", tier.config.id);
            }
        }
    })
    .await;

    if let Err(error) = result {
        error!("Cache maintenance worker failed: {error}");
    }
}

fn parse_cache_reconcile_command(request: &str) -> Option<bool> {
    match request {
        "cache reconcile" => Some(false),
        "cache reconcile force" => Some(true),
        _ => None,
    }
}

fn parse_reload_what_if_command(
    request: &str,
    default_config_path: &Path,
) -> Option<std::path::PathBuf> {
    let suffix = request.strip_prefix("reload what-if")?;

    if !suffix.is_empty() && !suffix.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }

    let config_path = suffix.trim();

    Some(if config_path.is_empty() {
        default_config_path.to_path_buf()
    } else {
        std::path::PathBuf::from(config_path)
    })
}

async fn handle_cache_reconcile(
    config: &Config,
    runtime_views: &[runtime::RuntimeView],
    force: bool,
    status: &Arc<Mutex<status::RuntimeStatus>>,
) {
    info!("Cache reconciliation requested (force={force}).");

    {
        let mut status = status.lock().await;
        status.reconciliation_blocked_by_deletion_limit = false;
        status.reconciliation_error = None;
    }

    // Snapshot the active runtime state without moving RuntimeView/FUSE objects.
    let config = config.clone();
    let mut plans = Vec::new();
    let mut all_active_selections = Vec::new();

    for runtime_view in runtime_views {
        all_active_selections.extend(
            runtime_view
                .application
                .effective_cache_selections
                .iter()
                .cloned(),
        );
    }

    for cache_config in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let matching_views: Vec<_> = runtime_views
            .iter()
            .filter(|runtime_view| {
                runtime_view
                    .application
                    .cache_tiers
                    .iter()
                    .any(|tier| tier.config.id == cache_config.id)
            })
            .collect();

        if matching_views.is_empty() {
            continue;
        }

        let Some(tier) = matching_views
            .iter()
            .find_map(|runtime_view| {
                runtime_view
                    .application
                    .cache_tiers
                    .iter()
                    .find(|tier| tier.config.id == cache_config.id)
            })
            .cloned()
        else {
            continue;
        };

        let mut masters = std::collections::HashMap::new();
        let mut cache_selections = Vec::new();

        for runtime_view in &matching_views {
            let application = &runtime_view.application;

            for (id, master) in &application.masters {
                masters.entry(id.clone()).or_insert_with(|| master.clone());
            }

            cache_selections.extend(application.cache_selections.iter().cloned());
        }

        let selections = app::Application::effective_selections_from(&cache_selections);

        plans.push((tier, masters, selections));
    }

    if plans.is_empty() {
        history::skipped("no active cache tiers");
        info!("Cache reconciliation skipped: no active cache tiers were found.");
        return;
    }

    let result = tokio::task::spawn_blocking(move || {
        // Validate every active cache root before allowing any deletion.
        let mut physical_roots =
            std::collections::HashMap::<cache_shared::PhysicalCacheRoot, String>::new();

        for (tier, _, _) in &plans {
            let root =
                cache_shared::PhysicalCacheRoot::resolve(&tier.store.path).map_err(|error| {
                    (
                        format!(
                            "cannot resolve cache root '{}': {error}",
                            tier.store.path.display()
                        ),
                        false,
                    )
                })?;

            if let Some(existing_id) = physical_roots.get(&root) {
                if existing_id != &tier.config.id {
                    return Err((
                        format!(
                            "cache IDs '{}' and '{}' refer to the same physical cache root",
                            existing_id, tier.config.id
                        ),
                        false,
                    ));
                }
            } else {
                physical_roots.insert(root, tier.config.id.clone());
            }
        }

        let shared_inventory = if config.share_cached_files_across_views {
            Some(
                cache_shared::build_shared_cache_inventory_from_selections(
                    &config,
                    &all_active_selections,
                )
                .map_err(|error| (format!("shared-cache inventory failed: {error}"), false))?,
            )
        } else {
            None
        };

        // Phase one: prepare every tier. No cache files are removed here.
        let mut prepared = Vec::with_capacity(plans.len());

        for (tier, masters, selections) in plans {
            let cache_id = tier.config.id.clone();
            let operations = app::CacheOperations {
                masters: &masters,
                cache_tiers: std::slice::from_ref(&tier),
            };

            match operations.prepare_stale_cache_reconciliation(
                &tier.config,
                &tier.store,
                &selections,
                shared_inventory.as_ref(),
                force,
            ) {
                Ok(candidates) => {
                    info!(
                        "Cache reconciliation preflight passed for '{}': {} candidate(s).",
                        cache_id,
                        candidates.len()
                    );
                    prepared.push((cache_id, tier.store.clone(), candidates));
                }
                Err(error) => {
                    let deletion_limit_exceeded =
                        app::is_reconciliation_deletion_limit_error(&error);

                    return Err((
                        format!("preflight failed for cache '{}': {error}", cache_id),
                        deletion_limit_exceeded,
                    ));
                }
            }
        }

        // Phase two: all tiers passed preflight; eviction may now begin.
        let mut total_removed = 0;
        let mut execution_errors = Vec::new();

        for (cache_id, store, candidates) in prepared {
            let (removed, errors) =
                app::CacheOperations::execute_stale_cache_reconciliation(&store, candidates);

            total_removed += removed;

            if errors.is_empty() {
                info!(
                    "Cache reconciliation completed for '{}': removed {} stale file(s).",
                    cache_id, removed
                );
            } else {
                execution_errors.push(format!(
                    "cache '{}': {} file(s) removed; {} eviction error(s): {}",
                    cache_id,
                    removed,
                    errors.len(),
                    errors.join("; ")
                ));
            }
        }

        if execution_errors.is_empty() {
            info!(
                "Cache reconciliation completed successfully: {} file(s) removed across all tiers.",
                total_removed
            );
            Ok(())
        } else {
            Err((
                format!(
                    "execution incomplete: {} file(s) removed before/while errors occurred; {}",
                    total_removed,
                    execution_errors.join(" | ")
                ),
                false,
            ))
        }
    })
    .await;

    if force {
        history::note("forced");
    }
    match &result {
        Ok(Ok(())) => {}
        Ok(Err((error, true))) => history::rejected(error),
        Ok(Err((error, false))) if error.starts_with("execution incomplete") => {
            history::problem(error);
        }
        Ok(Err((error, false))) => history::failed(error),
        Err(error) => history::failed(&format!("Blocking task failed: {error}")),
    }

    let deletion_limit_exceeded = matches!(&result, Ok(Err((_, true))));

    {
        let mut status_guard = status.lock().await;
        status_guard.reconciliation_blocked_by_deletion_limit = deletion_limit_exceeded;

        match &result {
            Ok(Ok(())) => {}
            Ok(Err((error, _))) => {
                status_guard.reconciliation_error = Some(error.clone());
            }
            Err(error) => {
                status_guard.reconciliation_error = Some(format!("Blocking task failed: {error}"));
            }
        }
    }

    match result {
        Ok(Ok(())) => {}
        Ok(Err((error, _))) => error!("Cache reconciliation failed: {error}"),
        Err(error) => error!("Cache reconciliation blocking task failed: {error}"),
    }
}

async fn handle_reload_what_if(
    config_path: std::path::PathBuf,
    runtime_views: &[runtime::RuntimeView],
) {
    info!(
        "Reload what-if requested using '{}'.",
        config_path.display()
    );

    history::note("what-if preview");

    let config = match runtime::load_reload_config_blocking(&config_path).await {
        Ok(config) => config,
        Err(error) => {
            history::rejected(&format!("configuration invalid: {error}"));
            error!("What-if configuration failed validation: {error}");
            return;
        }
    };

    info!("What-if configuration loaded and validated successfully.");

    let mut master_libraries = std::collections::HashMap::new();
    let mut master_file_inventories = std::collections::HashMap::new();

    for master in &config.masters {
        info!("Loading what-if library for master '{}'.", master.id);

        match app::load_master_library_with_source(
            master,
            &config.library_snapshots,
            &config.library_retry,
        )
        .await
        {
            Ok((library, source)) => {
                let (library, master_files) = match source {
                    app::LibrarySource::Live => {
                        let master_for_inventory = master.clone();
                        let snapshots_enabled = config.library_snapshots.enabled;
                        let snapshot_path = config.library_snapshots.path.clone();

                        match tokio::task::spawn_blocking(move || {
                            let snapshot_files = if snapshots_enabled {
                                match crate::library_snapshot::load_with_metadata(
                                    std::path::Path::new(&snapshot_path),
                                    &master_for_inventory.id,
                                ) {
                                    Ok((_library, metadata, master_files)) => {
                                        info!(
                                            "Using saved master-file metadata for what-if reload \\
                                             of master '{}' ({} files, snapshot saved at {:?}).",
                                            master_for_inventory.id,
                                            master_files.len(),
                                            metadata.master_metadata_saved_at
                                        );
                                        Some(master_files)
                                    }
                                    Err(error) => {
                                        debug!(
                                            "No usable saved master-file metadata for what-if master '{}': {error}",
                                            master_for_inventory.id
                                        );
                                        None
                                    }
                                }
                            } else {
                                None
                            };

                            let master_files = match snapshot_files {
                                Some(master_files) => master_files,
                                None => crate::library_snapshot::build_master_file_inventory_skipping_missing(
                                    &master_for_inventory,
                                    &library,
                                )
                                .map_err(|error| error.to_string())?,
                            };

                            Ok::<_, String>((library, master_files))
                        })
                        .await
                        {
                            Ok(Ok(result)) => result,
                            Ok(Err(error)) => {
                                error!(
                                    "What-if master file inventory failed for '{}': {error}",
                                    master.id
                                );
                                master_libraries.clear();
                                master_file_inventories.clear();
                                break;
                            }
                            Err(error) => {
                                error!(
                                    "What-if master file inventory task failed for '{}': {error}",
                                    master.id
                                );
                                master_libraries.clear();
                                master_file_inventories.clear();
                                break;
                            }
                        }
                    }
                    app::LibrarySource::Snapshot { master_files, .. } => (library, master_files),
                };

                master_file_inventories.insert(
                    master.id.clone(),
                    app::MasterFileInventory::new(master_files),
                );
                master_libraries.insert(master.id.clone(), library);
            }

            Err(error) => {
                error!(
                    "What-if library load failed for master '{}': {error}",
                    master.id
                );
                master_libraries.clear();
                master_file_inventories.clear();
                break;
            }
        }
    }

    if master_libraries.len() != config.masters.len() {
        history::failed("evaluation aborted: not every master library loaded");
        error!("What-if evaluation aborted; no runtime changes were made.");
        return;
    }

    let current_views = runtime::summarize_current_views(runtime_views);
    let config_for_evaluation = config.clone();
    let libraries_for_evaluation = master_libraries.clone();
    let inventories_for_evaluation = master_file_inventories.clone();

    let evaluation = match tokio::task::spawn_blocking(move || {
        runtime::evaluate_reload(
            runtime::ReloadOperation::WhatIf,
            &config_for_evaluation,
            &libraries_for_evaluation,
            &inventories_for_evaluation,
            &current_views,
        )
    })
    .await
    {
        Ok(evaluation) => evaluation,
        Err(error) => {
            history::failed(&format!("evaluation task failed: {error}"));
            error!("What-if evaluation blocking task failed: {error}");
            return;
        }
    };

    let view_summaries = evaluation.view_summaries;
    let cache_summaries = evaluation.cache_summaries;
    let cache_file_diffs = evaluation.cache_file_diffs;

    let format_size = |bytes: u64| -> String {
        const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];

        let mut value = bytes as f64;
        let mut unit = 0usize;

        while value >= 1024.0 && unit < UNITS.len() - 1 {
            value /= 1024.0;
            unit += 1;
        }

        if unit == 0 {
            format!("{} {}", bytes, UNITS[unit])
        } else {
            format!("{:.2} {}", value, UNITS[unit])
        }
    };

    info!("What-if reload summary:");
    info!("");

    for summary in &view_summaries {
        info!("  {}", summary.view_id);
        info!(
            "    Proposed: {} files, {}",
            summary.proposed_files,
            format_size(summary.proposed_size)
        );

        match (summary.current_files, summary.current_size) {
            (Some(current_files), Some(current_size)) => {
                info!(
                    "    Current:  {} files, {}",
                    current_files,
                    format_size(current_size)
                );

                let file_change = summary.proposed_files as i64 - current_files as i64;

                let size_change = if summary.proposed_size >= current_size {
                    format!("+{}", format_size(summary.proposed_size - current_size))
                } else {
                    format!("-{}", format_size(current_size - summary.proposed_size))
                };

                let file_change_text = if file_change > 0 {
                    format!("+{}", file_change)
                } else {
                    file_change.to_string()
                };

                if file_change == 0 && summary.proposed_size == current_size {
                    info!("    Change:   no change");
                } else {
                    info!("    Change:   {} files, {}", file_change_text, size_change);
                }
            }

            (None, None) => {
                info!("    Current:  new view");
                info!(
                    "    Change:   +{} files, +{}",
                    summary.proposed_files,
                    format_size(summary.proposed_size)
                );
            }

            _ => {
                info!("    Current:  unavailable");
                info!("    Change:   unavailable");
            }
        }

        info!("");
    }

    info!("Caches:");
    info!("");

    for summary in &cache_summaries {
        info!("  {}", summary.cache_id);
        info!(
            "    Proposed: {} files, {}",
            summary.proposed_files,
            format_size(summary.proposed_size)
        );
        info!(
            "    Current:  {} files, {}",
            summary.current_files,
            format_size(summary.current_size)
        );

        let file_change = summary.proposed_files as i64 - summary.current_files as i64;

        let size_change = if summary.proposed_size >= summary.current_size {
            format!(
                "+{}",
                format_size(summary.proposed_size - summary.current_size)
            )
        } else {
            format!(
                "-{}",
                format_size(summary.current_size - summary.proposed_size)
            )
        };

        let file_change_text = if file_change > 0 {
            format!("+{}", file_change)
        } else {
            file_change.to_string()
        };

        if file_change == 0 && summary.proposed_size == summary.current_size {
            info!("    Change:   no change");
        } else {
            info!("    Change:   {} files, {}", file_change_text, size_change);
        }

        if let Some(diff) = cache_file_diffs
            .iter()
            .find(|diff| diff.cache_id == summary.cache_id)
        {
            info!(
                "    Files:    {} added, {} refreshed, {} removed, {} unchanged",
                diff.added.len(),
                diff.refreshed.len(),
                diff.removed.len(),
                diff.unchanged
            );
        }

        info!("");
    }

    info!("What-if evaluation complete. No runtime changes were made.");
}
struct FullReloadContext<'a> {
    status: &'a Arc<Mutex<status::RuntimeStatus>>,
    read_refresh_tx: &'a tokio::sync::watch::Sender<Option<std::time::Instant>>,
    io_stats: &'a io_stats::SharedIoStats,
    availability_manager: &'a Arc<master_availability::MasterAvailabilityManager>,
    auto_refresh_request_tx: &'a mpsc::UnboundedSender<AutoRefreshRequest>,
    auto_refresh_retry_state: &'a Arc<std::sync::Mutex<AutoRefreshRetryState>>,
}

async fn handle_reload_full(
    apply: bool,
    force: bool,
    config_path: &Path,
    runtime_views: &mut Vec<runtime::RuntimeView>,
    runtime_reflections: &mut Vec<RuntimeReflection>,
    sessions: &mut Vec<(String, fuser::BackgroundSession)>,
    context: FullReloadContext<'_>,
) -> Result<
    Option<(
        config::Config,
        Vec<(String, crate::jellyfin::JellyfinApi)>,
        Vec<(String, crate::jellyfin::JellyfinApi)>,
    )>,
    String,
> {
    let FullReloadContext {
        status,
        read_refresh_tx,
        io_stats,
        availability_manager,
        auto_refresh_request_tx,
        auto_refresh_retry_state,
    } = context;
    if force {
        history::note("forced");
        warn!("Full reload running with FORCE enabled.");
    } else {
        info!("Full reload requested.");
    }
    {
        let mut status_guard = status.lock().await;
        status_guard.full_reload_error = None;
    }
    let scan_registry = status.lock().await.namespace_scan_registry();

    match runtime::reload_full(config_path, runtime_views, apply, force).await {
        Ok(result) => {
            info!(
                "Full reload complete: {} views, {} caches.",
                result.evaluation.view_summaries.len(),
                result.evaluation.cache_summaries.len()
            );
            let mut reload_errors = result.apply_errors.clone();

            if apply {
                for view in runtime_views.iter() {
                    configure_filesystem_auto_refresh(
                        &view.filesystem,
                        &result.config,
                        &view.application.master.id,
                        auto_refresh_request_tx,
                        auto_refresh_retry_state,
                    );
                }

                for reflection in runtime_reflections.iter() {
                    configure_filesystem_auto_refresh(
                        &reflection.filesystem,
                        &result.config,
                        &reflection.config.master,
                        auto_refresh_request_tx,
                        auto_refresh_retry_state,
                    );
                }
                let active_reflection_configs: Vec<(
                    &config::ReflectionConfig,
                    config::AccessPolicy,
                )> = runtime_reflections
                    .iter()
                    .map(|r| (&r.config, r.filesystem.access_policy()))
                    .collect();

                let (removed_reflection_ids, changed_ids) = reflection_reconciliation_ids(
                    &active_reflection_configs,
                    &result.config.reflections,
                    &result.config.access,
                );

                let mut blocked_reflection_ids = std::collections::HashSet::new();

                for reflection in &result.config.reflections {
                    let active_unchanged = !changed_ids.contains(&reflection.id)
                        && runtime_reflections
                            .iter()
                            .any(|active| active.config.id == reflection.id);

                    if active_unchanged {
                        continue;
                    }

                    let validation_config = result.config.clone();
                    let validation_reflection = reflection.clone();
                    let validation_registry = scan_registry.clone();

                    let validation_result = tokio::task::spawn_blocking(move || {
                        validate_reflection_replacement(
                            &validation_config,
                            &validation_reflection,
                            &validation_registry,
                        )
                    })
                    .await;

                    let failure = match validation_result {
                        Ok(Ok(())) => continue,
                        Ok(Err(error)) => {
                            format!("Reflection '{}' validation failed: {error}", reflection.id)
                        }
                        Err(error) => format!(
                            "Reflection '{}' validation task failed: {error}",
                            reflection.id
                        ),
                    };

                    error!("{failure}");
                    reload_errors.push(failure);
                    blocked_reflection_ids.insert(reflection.id.clone());
                }

                let changed_reflection_ids: std::collections::HashSet<String> = changed_ids
                    .difference(&blocked_reflection_ids)
                    .cloned()
                    .collect();

                if !removed_reflection_ids.is_empty() {
                    let mut retained = Vec::with_capacity(sessions.len());
                    let mut unmount_error: Option<(String, String)> = None;

                    for (id, session) in sessions.drain(..) {
                        if removed_reflection_ids.contains(&id) {
                            info!("Unmounting removed reflection '{}'.", id);
                            crate::playback_gate::shutdown_mount(&id);

                            if let Err(error) = session.umount_and_join() {
                                error!("Failed to unmount removed reflection '{}': {error}", id);
                                unmount_error.get_or_insert_with(|| (id, error.to_string()));
                            }
                        } else {
                            retained.push((id, session));
                        }
                    }

                    *sessions = retained;

                    if let Some((id, unmount_message)) = unmount_error {
                        let message = format!(
                            "Cannot safely complete full reload after failing to unmount removed reflection '{}': {}",
                            id, unmount_message
                        );
                        error!("{message}");

                        let mut status_guard = status.lock().await;
                        status_guard.full_reload_error = Some(message.clone());

                        return Err(message);
                    }

                    runtime_reflections.retain(|r| !removed_reflection_ids.contains(&r.config.id));

                    {
                        let mut status_guard = status.lock().await;
                        for id in &removed_reflection_ids {
                            status_guard.remove_reflection(id);
                        }
                    }
                }

                if !changed_reflection_ids.is_empty() {
                    let mut retained = Vec::with_capacity(sessions.len());
                    let mut unmount_error: Option<(String, String)> = None;

                    for (id, session) in sessions.drain(..) {
                        if changed_reflection_ids.contains(&id) {
                            info!("Unmounting changed reflection '{}'.", id);
                            crate::playback_gate::shutdown_mount(&id);

                            if let Err(error) = session.umount_and_join() {
                                error!("Failed to unmount reflection '{}': {error}", id);
                                unmount_error.get_or_insert_with(|| (id, error.to_string()));
                            }
                        } else {
                            retained.push((id, session));
                        }
                    }

                    *sessions = retained;

                    if let Some((id, unmount_message)) = unmount_error {
                        let message = format!(
                            "Cannot safely complete full reload after failing to unmount changed reflection '{}': {}",
                            id, unmount_message
                        );
                        error!("{message}");

                        let mut status_guard = status.lock().await;
                        status_guard.full_reload_error = Some(message.clone());

                        return Err(message);
                    }

                    runtime_reflections.retain(|r| !changed_reflection_ids.contains(&r.config.id));
                    {
                        let mut status_guard = status.lock().await;
                        for id in &changed_reflection_ids {
                            status_guard.remove_reflection(id);
                        }
                    }
                }

                // The staging registry may have replaced a cache object when
                // its configured path changed. Relink unchanged reflections
                // before refreshing their namespaces.
                reload_errors.extend(relink_reflection_staging_caches(
                    runtime_reflections,
                    &blocked_reflection_ids,
                    staging::registry(),
                ));

                // Refresh unchanged reflections, then mount new and changed ones.
                reload_errors.extend(
                    refresh_reflection_namespaces(
                        &ReflectionRefreshContext {
                            config: &result.config,
                            runtime_views,
                            registry: &scan_registry,
                            availability_manager,
                        },
                        runtime_reflections,
                        None,
                        None,
                        force,
                        HashSet::new(),
                    )
                    .await
                    .into_iter()
                    .map(|failure| failure.message),
                );

                for reflection in &result.config.reflections {
                    if blocked_reflection_ids.contains(&reflection.id) {
                        continue;
                    }

                    if runtime_reflections
                        .iter()
                        .any(|r| r.config.id == reflection.id)
                    {
                        continue;
                    }

                    match mount_reflection(
                        &result.config,
                        reflection,
                        runtime_views,
                        ReflectionMountServices {
                            read_refresh_tx,
                            io_stats,
                            scan_registry: scan_registry.clone(),
                            availability_manager: std::sync::Arc::clone(availability_manager),
                            auto_refresh_request_tx,
                            auto_refresh_retry_state,
                        },
                    )
                    .await
                    {
                        Ok((runtime_reflection, session)) => {
                            let id = reflection.id.clone();

                            runtime_reflections.push(runtime_reflection);

                            {
                                let mut status_guard = status.lock().await;
                                status_guard.add_reflection(
                                    &reflection.id,
                                    &reflection.mount,
                                    &reflection.master,
                                );
                            }

                            sessions.push((id, session));
                        }
                        Err(error) => {
                            let message =
                                format!("Full reload could not mount reflection: {error}");
                            error!("{message}");
                            reload_errors.push(message);
                        }
                    }
                }

                let topology_ids: std::collections::HashSet<String> = result
                    .topology_applications
                    .iter()
                    .map(|application| application.view.id.clone())
                    .collect();

                let configured_ids: std::collections::HashSet<String> =
                    result.configured_view_ids.iter().cloned().collect();

                // Unmount views that were removed from configuration or whose
                // mountpoint must change. Reflection sessions are reconciled
                // separately above and must not be handled as views here.
                let reflection_ids: std::collections::HashSet<String> = runtime_reflections
                    .iter()
                    .map(|reflection| reflection.config.id.clone())
                    .collect();

                let mut retained_sessions = Vec::with_capacity(sessions.len());
                let mut unmount_error: Option<(String, String)> = None;

                for (view_id, session) in sessions.drain(..) {
                    if reflection_ids.contains(&view_id) {
                        retained_sessions.push((view_id, session));
                    } else if !configured_ids.contains(&view_id) || topology_ids.contains(&view_id)
                    {
                        info!("Unmounting view '{}' for full reload.", view_id);
                        crate::playback_gate::shutdown_mount(&view_id);

                        if let Err(error) = session.umount_and_join() {
                            error!(
                                "Failed to unmount view '{}' during full reload: {error}",
                                view_id
                            );
                            unmount_error.get_or_insert_with(|| (view_id, error.to_string()));
                        }
                    } else {
                        retained_sessions.push((view_id, session));
                    }
                }

                *sessions = retained_sessions;

                if let Some((view_id, unmount_message)) = unmount_error {
                    let message = format!(
                        "Cannot safely complete full reload: view '{}' failed to unmount: {}",
                        view_id, unmount_message
                    );
                    error!("{message}");

                    let mut status_guard = status.lock().await;
                    status_guard.full_reload_error = Some(message.clone());

                    return Err(message);
                }

                // Remove runtime views that disappeared or are being remounted.
                runtime_views.retain(|runtime_view| {
                    let view_id = &runtime_view.application.view.id;

                    configured_ids.contains(view_id) && !topology_ids.contains(view_id)
                });

                // Mount new views and views whose mountpoint changed.
                for application in result.topology_applications {
                    let view_id = application.view.id.clone();

                    let (application, filesystem) = match build_view_filesystem_blocking(
                        application,
                        ViewFilesystemBuildContext {
                            read_refresh_tx: read_refresh_tx.clone(),
                            read_completion_threshold: result.read_completion_threshold,
                            io_stats: io_stats.clone(),
                            snapshots_enabled: result.config.library_snapshots.enabled,
                            snapshot_dir: Path::new(&result.config.library_snapshots.path),
                            registry: scan_registry.clone(),
                            availability_enabled: result.config.availability.enabled,
                            availability_manager: Arc::clone(availability_manager),
                        },
                    )
                    .await
                    {
                        Ok(value) => value,
                        Err(error) => {
                            let message = format!(
                                "Cannot initialize filesystem for reloaded view '{}': {error}",
                                view_id
                            );
                            error!("{message}");
                            reload_errors.push(message);
                            continue;
                        }
                    };

                    let mount_path = Path::new(&application.view.mount);

                    filesystem
                        .set_read_trigger_enabled(result.config.refresh.read_trigger_enabled());

                    configure_filesystem_auto_refresh(
                        &filesystem,
                        &result.config,
                        &application.master.id,
                        auto_refresh_request_tx,
                        auto_refresh_retry_state,
                    );

                    info!(
                        "Mounting reloaded virtual filesystem for view '{}' at {}.",
                        view_id, application.view.mount
                    );

                    let (filesystem_handle, session) =
                        match runtime::mount_view_blocking_with_max_pending(
                            view_id.clone(),
                            mount_path.to_path_buf(),
                            filesystem.clone(),
                            result
                                .config
                                .effective_view_access(&application.view)
                                .clone(),
                            application.view.playback_gate.max_pending,
                        )
                        .await
                        {
                            Ok(value) => value,
                            Err(error) => {
                                let message = format!(
                                    "Failed to mount reloaded view '{}' at '{}': {error}",
                                    view_id, application.view.mount
                                );
                                error!("{message}");
                                reload_errors.push(message);
                                continue;
                            }
                        };

                    runtime_views.push(runtime::RuntimeView::new(application, filesystem_handle));

                    sessions.push((view_id, session));
                }

                // Reconcile each physical cache against selections from
                // every runtime view that uses it as a tier.
                let cache_ids: std::collections::HashSet<String> = runtime_views
                    .iter()
                    .flat_map(|runtime_view| {
                        runtime_view
                            .application
                            .cache_tiers
                            .iter()
                            .map(|tier| tier.config.id.clone())
                    })
                    .collect();

                {
                    let mut status_guard = status.lock().await;
                    status_guard.reconciliation_error = None;
                }

                let mut reconciliation_errors = Vec::new();

                for cache_id in cache_ids {
                    let dependent_views = runtime_views
                        .iter()
                        .filter(|runtime_view| {
                            runtime_view
                                .application
                                .cache_tiers
                                .iter()
                                .any(|tier| tier.config.id == cache_id)
                        })
                        .collect::<Vec<_>>();

                    let Some(runtime_view) = dependent_views.first() else {
                        continue;
                    };

                    let Some(tier) = runtime_view
                        .application
                        .cache_tiers
                        .iter()
                        .find(|tier| tier.config.id == cache_id)
                    else {
                        continue;
                    };

                    let selections = dependent_views
                        .iter()
                        .map(|runtime_view| app::CacheSelection {
                            view_id: runtime_view.application.view.id.clone(),
                            master_id: runtime_view.application.master.id.clone(),
                            selected: runtime_view.application.selected.clone(),
                        })
                        .collect::<Vec<_>>();

                    let effective_selections =
                        app::Application::effective_selections_from(&selections);
                    let tier_store = tier.store.clone();

                    if result.share_cached_files_across_views {
                        warn!(
                            "Cache reconciliation and population skipped for '{}': \
                             shared-cache safeguards are not yet complete.",
                            cache_id
                        );
                        continue;
                    }

                    let placement_views = dependent_views
                        .iter()
                        .map(|runtime_view| app::CachePlacementView {
                            master_id: &runtime_view.application.master.id,
                            selected: &runtime_view.application.selected,
                            cache_tiers: &runtime_view.application.cache_tiers,
                        })
                        .collect::<Vec<_>>();

                    let masters = runtime_view.application.masters.clone();

                    let mut population_selections = app::cache_population_selections(
                        &effective_selections,
                        &masters,
                        &placement_views,
                        &tier.config,
                    );
                    let (population_allowed_master_ids, lease_guards, lease_errors) =
                        acquire_cache_population_leases(
                            result.config.availability.enabled,
                            &masters,
                            dependent_views
                                .iter()
                                .map(|runtime_view| runtime_view.application.master.id.clone()),
                            availability_manager,
                        )
                        .await;

                    population_selections.retain(|selection| {
                        population_allowed_master_ids.contains(&selection.master_id)
                    });

                    for message in lease_errors {
                        reconciliation_errors.push(message.clone());
                        reload_errors.push(message);
                    }

                    let cache_tiers = runtime_view.application.cache_tiers.clone();
                    let cache_id_for_worker = cache_id.clone();
                    let worker_io_stats = io_stats.clone();

                    let history_operation = history::current();
                    let worker_result = tokio::task::spawn_blocking(move || {
                        // Keep leases until this blocking worker has finished.
                        let _lease_guards = lease_guards;
                        let operations = app::CacheOperations {
                            masters: &masters,
                            cache_tiers: &cache_tiers,
                        };

                        let mut worker_errors = Vec::new();

                        if let Err(error) = operations
                            .remove_stale_cache_files_from_store_with_inventory(
                                &tier_store,
                                &effective_selections,
                                None,
                            )
                        {
                            let message = format!(
                                "Cache reconciliation failed for '{}': {error}",
                                cache_id_for_worker
                            );
                            error!("{message}");
                            worker_errors.push(message);
                        }

                        if let Err(error) = history::run_blocking(history_operation, || {
                            operations
                                .populate_cache_tier_with_inventory_cancellable_with_placement(
                                    &cache_id_for_worker,
                                    &population_selections,
                                    &worker_io_stats,
                                    None,
                                    None,
                                    false,
                                )
                        }) {
                            let message = format!(
                                "Cache population failed for '{}': {error}",
                                cache_id_for_worker
                            );
                            error!("{message}");
                            worker_errors.push(message);
                        }

                        worker_errors
                    })
                    .await;

                    match worker_result {
                        Ok(worker_errors) => {
                            for message in worker_errors {
                                reconciliation_errors.push(message.clone());
                                reload_errors.push(message);
                            }
                        }
                        Err(error) => {
                            let message = format!(
                                "Cache reconciliation/population task failed for '{}': {error}",
                                cache_id
                            );
                            error!("{message}");
                            reconciliation_errors.push(message.clone());
                            reload_errors.push(message);
                        }
                    }
                }

                {
                    let mut status_guard = status.lock().await;
                    status_guard.reconciliation_error = (!reconciliation_errors.is_empty())
                        .then(|| reconciliation_errors.join("; "));
                }

                // Reconcile the status representation with the actual runtime.
                {
                    let mut status_guard = status.lock().await;

                    status_guard
                        .views
                        .retain(|view| configured_ids.contains(&view.id));

                    for view_status in &mut status_guard.views {
                        view_status.mounted = false;
                    }

                    for configured_view in &result.config.views {
                        if !status_guard
                            .views
                            .iter()
                            .any(|view_status| view_status.id == configured_view.id)
                        {
                            status_guard.add_view(
                                &configured_view.id,
                                &configured_view.mount,
                                &configured_view.master,
                                &configured_view.cache,
                            );
                        }
                    }

                    for runtime_view in &*runtime_views {
                        let application = &runtime_view.application;
                        let selected_count = application.selected.len();
                        let cached_count = application.verified_cached_count();
                        let actual_count = runtime_view.filesystem.namespace_file_count();

                        if let Some(view_status) = status_guard
                            .views
                            .iter_mut()
                            .find(|view| view.id == application.view.id)
                        {
                            view_status.mount = application.view.mount.clone();
                            view_status.master = application.master.id.clone();
                            view_status.cache = application.cache.id.clone();
                            view_status.mounted = true;
                            view_status.selected_count = selected_count;
                            view_status.cached_count = cached_count;
                            view_status.actual_count = actual_count;
                        } else {
                            status_guard.add_view(
                                &application.view.id,
                                &application.view.mount,
                                &application.master.id,
                                &application.cache.id,
                            );

                            if let Some(view_status) = status_guard
                                .views
                                .iter_mut()
                                .find(|view| view.id == application.view.id)
                            {
                                view_status.mounted = true;
                                view_status.selected_count = selected_count;
                                view_status.cached_count = cached_count;
                                view_status.actual_count = actual_count;
                            }
                        }
                    }

                    let mut active_scan_targets: HashSet<String> = result
                        .config
                        .masters
                        .iter()
                        .map(|master| master.id.clone())
                        .collect();
                    active_scan_targets.extend(
                        runtime_reflections
                            .iter()
                            .map(|reflection| format!("reflection:{}", reflection.config.id)),
                    );
                    status_guard.retain_namespace_scans(&active_scan_targets);
                }

                info!(
                    "Full reload applied: {} runtime views, {} mounted sessions.",
                    runtime_views.len(),
                    sessions.len()
                );

                staging::registry().prune_expired_failures_all();
            } else {
                info!("Full reload completed as what-if; no runtime changes were made.");
            }

            let reports =
                mount_check::check_all(runtime_views, mount_check::CheckProfile::post_refresh())
                    .await;

            {
                let mut status_guard = status.lock().await;

                for report in &reports {
                    report.log("post-refresh");
                    status_guard.update_view_mount_check(report);
                }
            }

            {
                let mut status_guard = status.lock().await;
                if !reload_errors.is_empty() {
                    history::problem(&reload_errors.join("; "));
                }
                status_guard.full_reload_error =
                    (!reload_errors.is_empty()).then(|| reload_errors.join("; "));
            }

            if apply {
                let mounted_master_ids: std::collections::HashSet<String> = runtime_views
                    .iter()
                    .map(|view| view.application.master.id.clone())
                    .collect();
                let episode_refresh_poll_apis =
                    build_playback_episode_refresh_poll_apis(&result.config, &mounted_master_ids)?;
                Ok(Some((
                    result.config,
                    result.session_poll_apis,
                    episode_refresh_poll_apis,
                )))
            } else {
                Ok(None)
            }
        }

        Err(error) => {
            let message =
                format!("Full reload failed before runtime changes were applied: {error}");
            error!("{message}");
            history::rejected(&message);

            let mut status_guard = status.lock().await;
            status_guard.full_reload_error = Some(message);

            Ok(None)
        }
    }
}

async fn handle_refresh_reflections_request(
    id: Option<String>,
    force: bool,
    config: &Config,
    runtime_views: &[runtime::RuntimeView],
    runtime_reflections: &mut [RuntimeReflection],
    status: &Arc<Mutex<status::RuntimeStatus>>,
    availability_manager: &Arc<master_availability::MasterAvailabilityManager>,
) -> bool {
    let only_reflection = id.as_deref();

    if let Some(id) = only_reflection
        && !runtime_reflections
            .iter()
            .any(|reflection| reflection.config.id == id)
    {
        warn!(
            "Reflection refresh requested for unknown reflection '{}'.",
            id
        );
        history::rejected(&format!("unknown reflection '{id}'"));
        return false;
    }

    history::note(&match only_reflection {
        Some(id) => format!("reflection {id}"),
        None => "all reflections".to_string(),
    });
    if force {
        history::note("forced");
    }

    let scan_registry = { status.lock().await.namespace_scan_registry() };

    let failures = refresh_reflection_namespaces(
        &ReflectionRefreshContext {
            config,
            runtime_views,
            registry: &scan_registry,
            availability_manager,
        },
        runtime_reflections,
        None,
        only_reflection,
        force,
        HashSet::new(),
    )
    .await;

    for failure in failures {
        if only_reflection.is_some() {
            history::failed(&failure.message);
        } else {
            history::problem(&failure.message);
        }
    }

    staging::registry().prune_expired_failures_all();

    true
}

fn build_session_poll_apis(
    config: &Config,
) -> Result<Vec<(String, crate::jellyfin::JellyfinApi)>, String> {
    if !config.availability.enabled {
        return Ok(Vec::new());
    }

    config
        .masters
        .iter()
        .filter(|master| {
            master.availability.enabled
                && master
                    .availability
                    .activation
                    .contains(&config::ActivationTrigger::PlaybackMatch)
                && config.reflections.iter().any(|reflection| {
                    reflection.master == master.id && reflection.staging_cache.is_some()
                })
        })
        .map(|master| {
            crate::jellyfin::JellyfinApi::new(&master.jellyfin)
                .map(|api| (master.id.clone(), api))
                .map_err(|error| {
                    format!(
                        "Cannot initialize Jellyfin /Sessions poller for master '{}': {error}",
                        master.id
                    )
                })
        })
        .collect()
}

fn build_playback_episode_refresh_poll_apis(
    config: &Config,
    mounted_master_ids: &std::collections::HashSet<String>,
) -> Result<Vec<(String, crate::jellyfin::JellyfinApi)>, String> {
    if config.refresh.playback_episode_refresh_threshold == 0 {
        return Ok(Vec::new());
    }

    config
        .masters
        .iter()
        .filter(|master| mounted_master_ids.contains(&master.id))
        .map(|master| {
            crate::jellyfin::JellyfinApi::new(&master.jellyfin)
                .map(|api| (master.id.clone(), api))
                .map_err(|error| {
                    format!(
                        "Cannot initialize Jellyfin playback episode refresh observer for master '{}': {error}",
                        master.id
                    )
                })
        })
        .collect()
}

#[cfg(test)]
mod session_poll_api_tests {
    use super::*;

    fn test_config() -> Config {
        serde_yaml::from_str(
            r#"
availability:
  enabled: true
masters:
  - id: playback
    type: jellyfin
    jellyfin: &jellyfin
      url: http://127.0.0.1:8096
      api_key: test
      user_id: test
    availability:
      enabled: true
      activation: [playback_match]
  - id: on-read-miss
    type: jellyfin
    jellyfin: *jellyfin
    availability:
      enabled: true
      activation: [on_read_miss]
  - id: before-operation
    type: jellyfin
    jellyfin: *jellyfin
    availability:
      enabled: true
      activation: [before_operation]
  - id: disabled
    type: jellyfin
    jellyfin: *jellyfin
    availability:
      enabled: false
      activation: [playback_match]
  - id: no-staging
    type: jellyfin
    jellyfin: *jellyfin
    availability:
      enabled: true
      activation: [playback_match]
caches: []
views: []
refresh: {}
reflections:
  - id: playback-reflection
    mount: /mnt/playback
    master: playback
    root: /media
    staging_cache: stage
  - id: on-read-miss-reflection
    mount: /mnt/on-read-miss
    master: on-read-miss
    root: /media
    staging_cache: stage
  - id: before-operation-reflection
    mount: /mnt/before-operation
    master: before-operation
    root: /media
    staging_cache: stage
  - id: disabled-reflection
    mount: /mnt/disabled
    master: disabled
    root: /media
    staging_cache: stage
"#,
        )
        .unwrap()
    }

    #[test]
    fn session_poll_apis_require_playback_match_and_staging() {
        let mut config = test_config();

        let poll_apis = build_session_poll_apis(&config).unwrap();
        let master_ids: Vec<_> = poll_apis
            .iter()
            .map(|(master_id, _)| master_id.as_str())
            .collect();

        assert_eq!(master_ids, ["playback"]);

        config.availability.enabled = false;
        assert!(build_session_poll_apis(&config).unwrap().is_empty());
    }

    #[test]
    fn playback_episode_refresh_poll_apis_are_disabled_at_zero_threshold() {
        let config = test_config();

        assert!(
            build_playback_episode_refresh_poll_apis(&config, &std::collections::HashSet::new(),)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn playback_episode_refresh_poll_apis_are_empty_when_no_masters_are_mounted() {
        let mut config = test_config();
        config.refresh.playback_episode_refresh_threshold = 1;
        let mounted_master_ids = std::collections::HashSet::new();

        assert!(
            build_playback_episode_refresh_poll_apis(&config, &mounted_master_ids)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn playback_episode_refresh_poll_apis_include_only_mounted_masters() {
        let mut config = test_config();
        config.refresh.playback_episode_refresh_threshold = 1;
        let mounted_master_ids =
            std::collections::HashSet::from(["playback".to_owned(), "on-read-miss".to_owned()]);

        let poll_apis =
            build_playback_episode_refresh_poll_apis(&config, &mounted_master_ids).unwrap();
        let master_ids: Vec<_> = poll_apis
            .iter()
            .map(|(master_id, _)| master_id.as_str())
            .collect();

        assert_eq!(master_ids, ["playback", "on-read-miss"]);
    }
}

struct ReloadAdoptionContext<'a> {
    config: &'a mut Config,
    snapshot_provider: &'a Arc<metrics::StatusSnapshotProvider>,
    availability_manager: &'a Arc<master_availability::MasterAvailabilityManager>,
    task_lockout_manager: &'a Arc<task_lockout::TaskLockoutManager>,
    refresh_state: &'a Arc<Mutex<RefreshState>>,
    refresh_interval: &'a mut std::time::Duration,
    read_delay: &'a mut std::time::Duration,
    refresh_deadline: &'a mut Option<tokio::time::Instant>,
    read_refresh_deadline: &'a mut Option<tokio::time::Instant>,
    snapshot_shutdown_tx: &'a mut tokio::sync::watch::Sender<bool>,
    snapshot_task: &'a mut tokio::task::JoinHandle<()>,
    snapshot_refresh_rx: &'a mut mpsc::Receiver<LibrarySnapshotRefresh>,
    snapshot_refresh_tx: &'a mpsc::Sender<LibrarySnapshotRefresh>,
    reflection_refresh_tx: &'a mpsc::Sender<BackgroundReflectionRefreshRequest>,
    status: &'a Arc<Mutex<status::RuntimeStatus>>,
    auto_refresh_retry_state: &'a Arc<std::sync::Mutex<AutoRefreshRetryState>>,
}

async fn adopt_reloaded_configuration(
    new_config: Config,
    session_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    episode_refresh_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    context: ReloadAdoptionContext<'_>,
) -> Result<(), String> {
    let ReloadAdoptionContext {
        config,
        snapshot_provider,
        availability_manager,
        task_lockout_manager,
        refresh_state,
        refresh_interval,
        read_delay,
        refresh_deadline,
        read_refresh_deadline,
        snapshot_shutdown_tx,
        snapshot_task,
        snapshot_refresh_rx,
        snapshot_refresh_tx,
        reflection_refresh_tx,
        status,
        auto_refresh_retry_state,
    } = context;
    // Stop the old snapshot task before changing its configuration.
    let _ = snapshot_shutdown_tx.send(true);

    if let Err(error) = (&mut *snapshot_task).await {
        warn!("Previous library snapshot task ended with an error: {error}");
    }

    // Discard any results queued by the old task.
    while snapshot_refresh_rx.try_recv().is_ok() {}

    let cache_stores = new_config
        .caches
        .iter()
        .map(|cache| (cache.id.clone(), cache::CacheStore::new(cache)))
        .collect();

    snapshot_provider.update_cache_stores(cache_stores).await;

    let availability_masters = new_config
        .masters
        .iter()
        .map(|master| {
            let paths = master
                .path_mappings
                .iter()
                .map(|mapping| std::path::PathBuf::from(&mapping.local))
                .collect();

            (master.id.clone(), master.availability.clone(), paths)
        })
        .collect();

    availability_manager
        .replace_configuration(new_config.availability.clone(), availability_masters);

    // Publish the replacement API snapshot to the existing poller.
    playback_gate::replace_session_poll_apis(session_poll_apis, episode_refresh_poll_apis);

    // Adopt the new configuration for subsequent event-loop work.
    *config = new_config;

    status
        .lock()
        .await
        .update_jellyfin_library_scan_config(&config.refresh.jellyfin_library_scan);

    for master in &config.masters {
        if let Err(error) =
            refresh_jellyfin_task_history(master, &config.refresh.jellyfin_library_scan, status)
                .await
        {
            warn!(master = %master.id, %error,
                "Could not refresh Jellyfin scheduled-task history after configuration reload.");
        }
    }

    {
        let mut retry_state = auto_refresh_retry_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let configured_master_ids: HashSet<String> = config
            .masters
            .iter()
            .map(|master| master.id.clone())
            .collect();
        prune_auto_refresh_retry_records(&mut retry_state, &configured_master_ids);
    }

    let lockout = config
        .refresh
        .lockout_duration()
        .expect("reloaded refresh lockout duration was validated");

    *refresh_interval = config
        .refresh
        .interval_duration()
        .expect("reloaded refresh interval was validated");

    *read_delay = config
        .refresh
        .read_delay_duration()
        .expect("reloaded refresh read delay was validated");

    {
        let mut state = refresh_state.lock().await;
        state.lockout = lockout;
        state.next_scheduled_refresh = scheduled_refresh_system_time(*refresh_interval);
    }

    *refresh_deadline = if refresh_interval.is_zero() {
        None
    } else {
        Some(tokio::time::Instant::now() + *refresh_interval)
    };

    *read_refresh_deadline = None;

    // Start the snapshot task with the reloaded settings.
    let (new_shutdown_tx, new_shutdown_rx) = tokio::sync::watch::channel(false);
    *snapshot_shutdown_tx = new_shutdown_tx;

    *snapshot_task = tokio::spawn(run_library_snapshot_task(
        LibrarySnapshotTask {
            snapshot_config: config.library_snapshots.clone(),
            retry_config: config.library_retry.clone(),
            jellyfin_library_scan_config: config.refresh.jellyfin_library_scan.clone(),
            masters: config.masters.clone(),
            availability_manager: Arc::clone(availability_manager),
            task_lockout_manager: Arc::clone(task_lockout_manager),
            availability_enabled: config.availability.enabled,
            status: status.clone(),
            retry_state: Arc::clone(auto_refresh_retry_state),
            refresh_tx: snapshot_refresh_tx.clone(),
            reflection_refresh_tx: reflection_refresh_tx.clone(),
        },
        new_shutdown_rx,
    ));

    info!("Full reload configuration adopted.");
    Ok(())
}

fn playback_episode_refresh_threshold_reached(remaining: Option<usize>, threshold: usize) -> bool {
    threshold > 0 && remaining.is_some_and(|count| count <= threshold)
}

/// Playback items, by master, that reached the episode threshold and have not
/// been queued for a refresh yet.
type PendingPlaybackRefresh =
    std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;

fn playback_view_selections<'a>(
    runtime_views: &'a [runtime::RuntimeView],
    master_id: &str,
) -> Vec<selection::ViewSelection<'a>> {
    runtime_views
        .iter()
        .filter(|view| view.application.master.id == master_id)
        .map(|view| selection::ViewSelection {
            library: &view.application.library,
            index: &view.library_index,
            selected: &view.application.selected,
        })
        .collect()
}

fn playback_item_needs_refresh(
    runtime_views: &[runtime::RuntimeView],
    master_id: &str,
    item_id: &str,
    threshold: usize,
) -> bool {
    let views = playback_view_selections(runtime_views, master_id);
    playback_episode_refresh_threshold_reached(
        selection::consecutive_selected_episodes(&views, item_id),
        threshold,
    )
}

async fn try_queue_playback_episode_refresh(
    pending: &mut PendingPlaybackRefresh,
    retry_deadline: &mut Option<tokio::time::Instant>,
    refresh_state: &Arc<Mutex<RefreshState>>,
    refresh_tx: &mpsc::Sender<RefreshRequest>,
    still_needed: impl Fn(&str, &str) -> bool,
) {
    if pending.is_empty() {
        *retry_deadline = None;
        return;
    }

    let retry_after = {
        let state = refresh_state.lock().await;

        if state.active_since.is_some() {
            Some(std::time::Duration::from_secs(1))
        } else {
            state.lockout_remaining()
        }
    };

    if let Some(delay) = retry_after {
        *retry_deadline = Some(tokio::time::Instant::now() + delay);
        return;
    }

    // Selections may have changed while the request waited.
    pending.retain(|master_id, item_ids| {
        item_ids.retain(|item_id| {
            let needed = still_needed(master_id, item_id);
            if !needed {
                info!(
                    master_id = %master_id,
                    item_id = %item_id,
                    "Dropped playback refresh request: the current selections no longer need it."
                );
            }
            needed
        });
        !item_ids.is_empty()
    });
    if pending.is_empty() {
        *retry_deadline = None;
        return;
    }

    let master_ids: Vec<String> = pending.keys().cloned().collect();
    let master_count = master_ids.len();

    match refresh_tx.try_send(RefreshRequest::PlaybackEpisodeThreshold { master_ids }) {
        Ok(()) => {
            refresh_state.lock().await.active_since = Some(std::time::Instant::now());
            pending.clear();
            *retry_deadline = None;
            info!(
                "Queued whole-application refresh after playback episode threshold was reached for {master_count} master(s)."
            );
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            *retry_deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
            debug!(
                "Playback-triggered refresh remains pending because the refresh request queue is full."
            );
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            pending.clear();
            *retry_deadline = None;
            warn!(
                "Playback-triggered refresh could not be queued because the refresh channel is closed."
            );
        }
    }
}

async fn handle_periodic_refresh_deadline(
    refresh_state: &Arc<Mutex<RefreshState>>,
    refresh_tx: &mpsc::Sender<RefreshRequest>,
    refresh_deadline: &mut Option<tokio::time::Instant>,
    refresh_interval: std::time::Duration,
) {
    if let Some(deadline) = refresh_deadline {
        *deadline = tokio::time::Instant::now() + refresh_interval;
    }

    let mut state = refresh_state.lock().await;
    state.next_scheduled_refresh = scheduled_refresh_system_time(refresh_interval);

    if state.active_since.is_some() {
        debug!("Periodic refresh skipped: refresh is already active.");
    } else if state.lockout_remaining().is_some() {
        debug!("Periodic refresh skipped: refresh lockout is active.");
    } else {
        state.active_since = Some(std::time::Instant::now());
        drop(state);

        if refresh_tx
            .try_send(RefreshRequest::Manual {
                force: false,
                origin: RefreshOrigin::Scheduled,
            })
            .is_err()
        {
            let mut state = refresh_state.lock().await;
            state.active_since = None;

            debug!("Periodic refresh request queue is full.");
        } else {
            info!("Periodic refresh requested.");
        }
    }
}

async fn handle_read_refresh_deadline(
    refresh_state: &Arc<Mutex<RefreshState>>,
    refresh_tx: &mpsc::Sender<RefreshRequest>,
    refresh_deadline: &mut Option<tokio::time::Instant>,
    read_refresh_deadline: &mut Option<tokio::time::Instant>,
    refresh_interval: std::time::Duration,
) {
    *read_refresh_deadline = None;

    let mut state = refresh_state.lock().await;

    if let Some(active_for) = state.active_for() {
        debug!(
            "Automatic refresh delayed: refresh is already active (running for {}).",
            format_duration(active_for)
        );

        *read_refresh_deadline = Some(tokio::time::Instant::now() + active_for);
    } else if let Some(remaining) = state.lockout_remaining() {
        debug!(
            "Automatic refresh delayed: refresh lockout active ({} remaining).",
            format_duration(remaining)
        );

        *read_refresh_deadline = Some(tokio::time::Instant::now() + remaining);
    } else {
        state.active_since = Some(std::time::Instant::now());

        if refresh_deadline.is_some() {
            state.next_scheduled_refresh = scheduled_refresh_system_time(refresh_interval);
        }

        drop(state);

        if let Some(deadline) = refresh_deadline {
            *deadline = tokio::time::Instant::now() + refresh_interval;
        }

        if refresh_tx
            .try_send(RefreshRequest::Manual {
                force: false,
                origin: RefreshOrigin::ReadActivity,
            })
            .is_err()
        {
            let mut state = refresh_state.lock().await;
            state.active_since = None;

            debug!("Automatic refresh request queue is full.");
        } else {
            info!("Automatic refresh requested after completed read.");
        }
    }
}

async fn handle_read_refresh_notification(
    read_refresh_rx: &mut tokio::sync::watch::Receiver<Option<std::time::Instant>>,
    refresh_state: &Arc<Mutex<RefreshState>>,
    read_delay: std::time::Duration,
    refresh_deadline: &mut Option<tokio::time::Instant>,
    read_refresh_deadline: &mut Option<tokio::time::Instant>,
    refresh_interval: std::time::Duration,
) {
    let Some(read_at) = *read_refresh_rx.borrow_and_update() else {
        return;
    };

    if read_delay.is_zero() {
        debug!("Read completed; automatic refresh is disabled.");
        return;
    }

    let mut state = refresh_state.lock().await;

    let read_during_refresh = state
        .active_since
        .map(|started| started <= read_at)
        .unwrap_or(false)
        || state
            .last_completed
            .map(|completed| completed >= read_at)
            .unwrap_or(false);

    if read_during_refresh {
        debug!("Read completed during refresh; automatic refresh ignored.");
    } else if read_refresh_deadline.is_some() {
        debug!("Read completed; automatic refresh is already scheduled.");
    } else {
        let deadline = tokio::time::Instant::now() + read_delay;
        *read_refresh_deadline = Some(deadline);

        if let Some(deadline) = refresh_deadline {
            *deadline = tokio::time::Instant::now() + refresh_interval;
            state.next_scheduled_refresh = scheduled_refresh_system_time(refresh_interval);
        }

        debug!(
            "Read completed; automatic refresh scheduled in {}.",
            format_duration(read_delay)
        );
    }
}

struct SnapshotRefreshContext<'a> {
    config: &'a Config,
    status: &'a Arc<Mutex<status::RuntimeStatus>>,
    io_stats: &'a io_stats::SharedIoStats,
    shutdown_requested: &'a Arc<AtomicBool>,
    availability_manager: &'a Arc<master_availability::MasterAvailabilityManager>,
}

async fn handle_snapshot_refresh(
    mut snapshot_refresh: LibrarySnapshotRefresh,
    context: SnapshotRefreshContext<'_>,
    runtime_views: &mut [runtime::RuntimeView],
    runtime_reflections: &mut [RuntimeReflection],
) {
    let operation = snapshot_refresh.operation.take();
    let shutdown_requested = context.shutdown_requested;
    history::run_in(operation, async {
        apply_snapshot_refresh(
            snapshot_refresh,
            context,
            runtime_views,
            runtime_reflections,
        )
        .await;
        if !shutdown_requested.load(Ordering::Relaxed) {
            history::applied();
        }
    })
    .await;
}

async fn apply_snapshot_refresh(
    snapshot_refresh: LibrarySnapshotRefresh,
    context: SnapshotRefreshContext<'_>,
    runtime_views: &mut [runtime::RuntimeView],
    _runtime_reflections: &mut [RuntimeReflection],
) {
    let SnapshotRefreshContext {
        config,
        status,
        io_stats,
        shutdown_requested,
        availability_manager,
    } = context;
    if shutdown_requested.load(Ordering::Relaxed) {
        info!(
            "Discarding snapshot refresh for master '{}' because shutdown was requested.",
            snapshot_refresh.master_id
        );
        return;
    }

    info!(
        "Applying refreshed library for master '{}'.",
        snapshot_refresh.master_id
    );

    let mut applied = false;
    let mut master_unavailable = false;
    let mut total_selected = 0;
    let mut updated_views = 0;
    let scan_registry = status.lock().await.namespace_scan_registry();

    for runtime_view in runtime_views.iter_mut() {
        if runtime_view.application.master.id != snapshot_refresh.master_id {
            continue;
        }

        match runtime_view
            .update_library_async(snapshot_refresh.library.clone())
            .await
        {
            app::RefreshSelectionResult::MasterUnavailable => {
                master_unavailable = true;
                if runtime_view.application.view.namespace == config::NamespaceMode::AllMaster {
                    if let Err(error) = load_or_refresh_master_namespace_blocking(
                        &runtime_view.filesystem,
                        &runtime_view.application.master,
                        config.library_snapshots.enabled,
                        Path::new(&config.library_snapshots.path),
                        scan_registry.clone(),
                    )
                    .await
                    {
                        warn!(
                            "Master '{}' unavailable; retaining current namespace for view '{}': {error}",
                            runtime_view.application.master.id, runtime_view.application.view.id
                        );
                    }
                } else {
                    warn!(
                        "Master '{}' is unavailable; retaining the current policy-selected namespace for view '{}'.",
                        runtime_view.application.master.id, runtime_view.application.view.id
                    );
                }
                continue;
            }
            app::RefreshSelectionResult::Changed | app::RefreshSelectionResult::Unchanged => {}
        }

        let selected = runtime_view.application.selected.clone();

        runtime_view
            .filesystem
            .reload_master(&runtime_view.application.master);

        if runtime_view.application.view.namespace == config::NamespaceMode::AllMaster {
            if let Err(error) = load_saved_master_namespace_blocking(
                &runtime_view.filesystem,
                &runtime_view.application.master,
                config.library_snapshots.enabled,
                Path::new(&config.library_snapshots.path),
            )
            .await
            {
                warn!(
                    "Master '{}' unavailable; retaining current namespace for view '{}': {error}",
                    runtime_view.application.master.id, runtime_view.application.view.id
                );
            }
        } else {
            if let Err(error) =
                reload_policy_namespace_blocking(&runtime_view.filesystem, &selected).await
            {
                warn!(
                    "Could not reload policy namespace for view '{}': {error}",
                    runtime_view.application.view.id
                );
            }
        }

        info!(
            "Applied refreshed library to view '{}': {} selected files.",
            runtime_view.application.view.id,
            selected.len()
        );

        total_selected += selected.len();
        updated_views += 1;
        applied = true;
    }

    if master_unavailable {
        history::problem("local media unavailable; cache reconciliation skipped");
        warn!(
            "Snapshot refresh for master '{}' was not fully applied because its local media is unavailable; cache reconciliation skipped.",
            snapshot_refresh.master_id
        );
        return;
    }

    if !applied {
        warn!(
            "Refreshed library for master '{}' has no matching runtime view.",
            snapshot_refresh.master_id
        );
        return;
    }

    if shutdown_requested.load(Ordering::Relaxed) {
        info!(
            "Skipping cache reconciliation for master '{}' because shutdown was requested.",
            snapshot_refresh.master_id
        );
        return;
    }

    // Reconcile once across all views so shared-cache placement and
    // duplicate handling see the complete current selection set.
    {
        let mut status_guard = status.lock().await;
        status_guard.reconciliation_error = None;
    }

    match reconcile_and_populate_caches_blocking(
        config,
        runtime_views,
        &HashSet::new(),
        &HashSet::new(),
        io_stats,
        shutdown_requested,
        availability_manager,
    )
    .await
    {
        Ok(errors) => {
            let mut status_guard = status.lock().await;
            for error in &errors {
                history::problem(error);
            }
            status_guard.reconciliation_error = (!errors.is_empty()).then(|| errors.join("; "));
        }
        Err(error) => {
            error!("Snapshot cache reconciliation task failed: {error}");
            let mut status_guard = status.lock().await;
            history::problem(&error);
            status_guard.reconciliation_error = Some(error);
        }
    }

    {
        let mut status_guard = status.lock().await;

        for master_status in &mut status_guard.masters {
            if master_status.id == snapshot_refresh.master_id {
                master_status.library_source = "live".to_string();
            }
        }
    }

    if shutdown_requested.load(Ordering::Relaxed) {
        info!(
            "Snapshot refresh for master '{}' applied, but cache reconciliation was interrupted by shutdown.",
            snapshot_refresh.master_id
        );
        return;
    }

    info!(
        "Snapshot refresh complete for master '{}': {} library items, {} selected files across {} views, elapsed {:.1}s.",
        snapshot_refresh.master_id,
        snapshot_refresh.library.items.len(),
        total_selected,
        updated_views,
        snapshot_refresh.started_at.elapsed().as_secs_f64()
    );
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let args = Args::parse();
    let http_allowed_subnet = if args.http_listen.is_some() {
        metrics::validate_metrics_path(&args.http_metrics_path)?;
        let subnet = args.http_allowed_subnet.as_deref().ok_or_else(|| {
            "--http-allowed-subnet is required when --http-listen is set".to_string()
        })?;
        Some(metrics::parse_ipv4_subnet(subnet)?)
    } else {
        None
    };
    let log_control = init_logging(args.log_file.as_deref(), &args.log_level)
        .map_err(|error| format!("Failed to initialize logging: {error}"))?;

    let startup_operation =
        history::global().begin(history::Event::Startup, history::Trigger::Startup);

    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let (shutdown_signal_tx, mut shutdown_signal_rx) = tokio::sync::watch::channel(false);
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| format!("Failed to install SIGTERM handler: {error}"))?;

    let signal_flag = Arc::clone(&shutdown_requested);
    let signal_task = tokio::spawn(async move {
        let signal_result = tokio::select! {
            result = tokio::signal::ctrl_c() => result.map(|()| "Ctrl-C"),
            _ = sigterm.recv() => Ok("SIGTERM"),
        };

        match signal_result {
            Ok(signal_name) => info!("Shutdown requested by {signal_name}."),
            Err(error) => error!("Failed while waiting for shutdown signal: {error}"),
        }

        signal_flag.store(true, Ordering::SeqCst);
        let _ = shutdown_signal_tx.send(true);
    });

    let io_stats = std::sync::Arc::new(std::sync::Mutex::new(io_stats::IoStats::default()));

    let status = Arc::new(Mutex::new(status::RuntimeStatus::new(io_stats.clone())));

    info!("Jellyfin Policy Cache {}", env!("CARGO_PKG_VERSION"));

    tokio::task::spawn_blocking(runtime::check_fuse_requirements)
        .await
        .map_err(|error| format!("FUSE prerequisite check task failed: {error}"))?
        .map_err(|error| {
            error!("FUSE prerequisite check failed: {error}");
            format!("FUSE prerequisite check failed: {error}")
        })?;

    {
        let mut status_guard = status.lock().await;

        info!("PID: {}", status_guard.pid);
        info!(
            "Started: {}",
            status_guard.started_at.strftime("%Y-%m-%d %H:%M:%S")
        );

        status_guard.state = status::ProcessState::Loading;
    }

    info!("Loading configuration...");
    let config_path = Arc::new(args.config.clone());
    let config_path_for_load = Arc::clone(&config_path);
    let check_mounts = !args.auto_unmount_stale;
    let config_result = tokio::task::spawn_blocking(move || {
        Config::load_from_file_with_mount_checks(config_path_for_load.as_path(), check_mounts)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Configuration loading task failed: {error}"))?;

    let mut config = match config_result {
        Ok(config) => config,
        Err(error) => {
            error!("Configuration error: {error}");
            return Err(format!("Configuration error: {error}"));
        }
    };
    info!("Configuration loaded.");

    runtime::validate_config_allow_other_prerequisite(&config).map_err(|error| {
        error!("FUSE allow_other preflight failed: {error}");
        format!("FUSE allow_other preflight failed: {error}")
    })?;

    // Load the HTTP metrics bearer token once at startup.
    // Token changes require a process restart; configuration reloads do not affect it.
    let http_token = if args.http_listen.is_some() {
        match config.metrics.token_file.as_ref() {
            Some(token_path) => {
                let token_path = if token_path.is_absolute() {
                    token_path.clone()
                } else {
                    args.config
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(token_path)
                };

                let token =
                    tokio::task::spawn_blocking(move || metrics::load_token_file(&token_path))
                        .await
                        .map_err(|error| {
                            format!("HTTP metrics token loading task failed: {error}")
                        })??;

                info!("HTTP metrics bearer-token authentication enabled.");
                Some(token)
            }
            None => {
                info!("HTTP metrics bearer-token authentication disabled.");
                None
            }
        }
    } else {
        None
    };

    if args.auto_unmount_stale {
        for view in &config.views {
            let mount_path = Path::new(&view.mount);

            let mount_path = mount_path.to_path_buf();
            let view_id = view.id.clone();
            let unmount_result = tokio::task::spawn_blocking(move || {
                mount_check::auto_unmount_stale(&mount_path, &view_id)
            })
            .await
            .map_err(|error| {
                format!(
                    "Automatic stale-mount removal task failed for view '{}': {error}",
                    view.id
                )
            })?;

            match unmount_result {
                Ok(()) => {}
                Err(error) => {
                    error!(
                        "Automatic stale-mount removal failed for view '{}' at '{}': {}",
                        view.id, view.mount, error
                    );
                    match runtime::discover_fuse_helper() {
                        Some(helper) => {
                            error!(
                                "If this is a stale FUSE mount, remove it manually with: {} -uz {}",
                                helper.display(),
                                view.mount
                            );
                        }
                        None => {
                            error!(
                                "No usable FUSE unmount helper was found. Install a compatible FUSE helper or configure FUSERMOUNT_PATH."
                            );
                        }
                    }

                    return Err(format!(
                        "Automatic stale-mount removal failed for view '{}' at '{}': {}",
                        view.id, view.mount, error
                    ));
                }
            }
        }

        for reflection in &config.reflections {
            let mount_path = Path::new(&reflection.mount).to_path_buf();
            let reflection_id = reflection.id.clone();

            let unmount_result = tokio::task::spawn_blocking(move || {
                mount_check::auto_unmount_stale(&mount_path, &reflection_id)
            })
            .await
            .map_err(|error| {
                format!(
                    "Automatic stale-mount removal task failed for reflection '{}': {error}",
                    reflection.id
                )
            })?;

            match unmount_result {
                Ok(()) => {}
                Err(error) => {
                    error!(
                        "Automatic stale-mount removal failed for reflection '{}' at '{}': {}",
                        reflection.id, reflection.mount, error
                    );
                    match runtime::discover_fuse_helper() {
                        Some(helper) => {
                            error!(
                                "If this is a stale FUSE mount, remove it manually with: {} -uz {}",
                                helper.display(),
                                reflection.mount
                            );
                        }
                        None => {
                            error!(
                                "No usable FUSE unmount helper was found. Install a compatible FUSE helper or configure FUSERMOUNT_PATH."
                            );
                        }
                    }

                    return Err(format!(
                        "Automatic stale-mount removal failed for reflection '{}' at '{}': {}",
                        reflection.id, reflection.mount, error
                    ));
                }
            }
        }

        let config_for_validation = config.clone();
        let validation_result = tokio::task::spawn_blocking(move || {
            config_for_validation
                .validate()
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| format!("Post-unmount configuration validation task failed: {error}"))?;

        if let Err(error) = validation_result {
            error!("Configuration validation failed after stale-mount removal: {error}");
            return Err(format!(
                "Configuration validation failed after stale-mount removal: {error}"
            ));
        }
    }

    // Keep ownership of the PID file until normal shutdown or error return.
    let _pid_file_guard = match args.pid_file.as_deref() {
        Some(pid_file) => {
            let pid_file = pid_file.to_path_buf();
            let result = tokio::task::spawn_blocking(move || create_pid_file(&pid_file))
                .await
                .map_err(|error| format!("PID file creation task failed: {error}"))?;

            Some(result.map_err(|error| {
                error!("{error}");
                error
            })?)
        }
        None => None,
    };

    let cache_stores: std::collections::HashMap<String, cache::CacheStore> = config
        .caches
        .iter()
        .map(|cache| (cache.id.clone(), cache::CacheStore::new(cache)))
        .collect();

    // Cleanup any zombie temp files from previously failed copy operations in all cache(s)
    for (cache_id, store) in &cache_stores {
        let cleanup_store = store.clone();
        let cleanup_result =
            tokio::task::spawn_blocking(move || cleanup_store.cleanup_temporary_copies())
                .await
                .map_err(|error| {
                    error!(
                        cache_id,
                        cache_path = %store.path.display(),
                        %error,
                        "Cache cleanup task failed; aborting startup"
                    );
                    format!(
                        "Failed to clean abandoned temporary copies for cache '{}': {error}",
                        cache_id
                    )
                })?;

        match cleanup_result {
            Ok(0) => {
                debug!(
                    cache_id,
                    cache_path = %store.path.display(),
                    "No abandoned temporary cache copies found"
                );
            }
            Ok(removed) => {
                info!(
                    cache_id,
                    cache_path = %store.path.display(),
                    removed,
                    "Removed abandoned temporary cache copies"
                );
            }
            Err(error) => {
                error!(
                    cache_id,
                    cache_path = %store.path.display(),
                    %error,
                    "Failed to clean abandoned temporary cache copies; aborting startup"
                );
                return Err(format!(
                    "Failed to clean abandoned temporary copies for cache '{}': {error}",
                    cache_id
                ));
            }
        }
    }

    {
        let mut status_guard = status.lock().await;

        for cache in &config.caches {
            status_guard.add_cache(&cache.id, &cache.path);
        }
    }

    // Validate effective cache write access before starting runtime work.
    for (cache_id, store) in &cache_stores {
        let validation_store = store.clone();
        let validation_result =
            tokio::task::spawn_blocking(move || validation_store.validate_write_access())
                .await
                .map_err(|error| {
                    error!(
                        cache_id,
                        cache_path = %store.path.display(),
                        %error,
                        "Cache write-access validation task failed; aborting startup"
                    );
                    format!(
                        "Cache write-access validation task failed for '{}': {error}",
                        cache_id
                    )
                })?;

        if let Err(error) = validation_result {
            error!(
                cache_id,
                cache_path = %store.path.display(),
                %error,
                "Cache write-access validation failed; aborting startup"
            );

            return Err(format!(
                "Cache write-access validation failed for '{}': {error}",
                cache_id
            ));
        }
    }

    let (refresh_tx, mut refresh_rx) = mpsc::channel::<RefreshRequest>(1);
    let (read_refresh_tx, mut read_refresh_rx) =
        tokio::sync::watch::channel::<Option<std::time::Instant>>(None);
    let (manual_refresh_notify_tx, manual_refresh_notify_rx) =
        tokio::sync::watch::channel::<u64>(0);
    let lockout = config
        .refresh
        .lockout_duration()
        .expect("refresh lockout duration was validated");
    let mut refresh_interval = config
        .refresh
        .interval_duration()
        .expect("refresh interval duration was validated");

    let refresh_state = Arc::new(Mutex::new(RefreshState {
        active_since: None,
        last_completed: None,
        lockout,
        next_scheduled_refresh: None,
    }));

    staging::registry()
        .apply_config(&config)
        .map_err(|error| format!("Cannot initialize staging caches: {error}"))?;

    let availability_manager = Arc::new(master_availability::MasterAvailabilityManager::new(
        config.availability.clone(),
    ));
    let task_lockout_manager = Arc::new(task_lockout::TaskLockoutManager::default());
    for master in &config.masters {
        let paths = master
            .path_mappings
            .iter()
            .map(|mapping| std::path::PathBuf::from(&mapping.local))
            .collect();
        availability_manager.register_master(master.id.clone(), master.availability.clone(), paths);
    }

    let session_poll_apis = build_session_poll_apis(&config)?;
    let (playback_item_tx, mut playback_item_rx) = mpsc::unbounded_channel();

    playback_gate::configure(
        args.playback_read_delay,
        args.playback_poll_interval,
        session_poll_apis,
        Vec::new(),
        playback_item_tx,
        Arc::clone(&availability_manager),
        tokio::runtime::Handle::current(),
    )?;

    let (status_listener, _status_socket_guard) = bind_status_socket(&args.status_socket).await?;
    let http_listener =
        match args.http_listen {
            Some(address) => Some(tokio::net::TcpListener::bind(address).await.map_err(
                |error| format!("Failed to bind HTTP metrics listener at {address}: {error}"),
            )?),
            None => None,
        };

    let snapshot_provider = Arc::new(metrics::StatusSnapshotProvider::new_with_cache_stats_ttl(
        Arc::clone(&status),
        cache_stores.clone(),
        Arc::clone(&availability_manager),
        config.metrics.cache_stats_ttl_duration()?,
    ));

    let mut status_server = AbortOnDrop::new(tokio::spawn(run_status_server(
        status_listener,
        StatusServerContext {
            provider: Arc::clone(&snapshot_provider),
            socket_path: args.status_socket.clone(),
            config_path: Arc::clone(&config_path),
            refresh_tx: refresh_tx.clone(),
            manual_refresh_notify_tx: manual_refresh_notify_tx.clone(),
            refresh_state: Arc::clone(&refresh_state),
            availability: Arc::clone(&availability_manager),
            log_control: Some(Arc::clone(&log_control)),
        },
    )));

    let mut http_server = http_listener.map(|listener| {
        let allowed_subnet =
            http_allowed_subnet.expect("HTTP listener requires an allowed client subnet");

        AbortOnDrop::new(tokio::spawn(metrics::run_http_server(
            listener,
            args.http_metrics_path.clone(),
            Arc::clone(&snapshot_provider),
            allowed_subnet,
            http_token.clone(),
        )))
    });

    let mut master_libraries = HashMap::new();
    let mut master_file_snapshots: HashMap<String, app::MasterFileInventory> = HashMap::new();

    for master in &config.masters {
        info!("Loading Jellyfin master '{}':", master.id);

        let library_start = std::time::Instant::now();

        let (library, library_source) = app::load_master_library_with_source(
            master,
            &config.library_snapshots,
            &config.library_retry,
        )
        .await
        .map_err(|error| {
            error!("Failed to load master '{}': {error}", master.id);
            format!("Failed to load master '{}': {error}", master.id)
        })?;
        let (library_source_name, library_snapshot_saved_at, master_metadata_saved_at) =
            match &library_source {
                app::LibrarySource::Live => ("live", None, None),
                app::LibrarySource::Snapshot {
                    library_saved_at,
                    master_metadata_saved_at,
                    ..
                } => (
                    "snapshot",
                    Some(*library_saved_at),
                    *master_metadata_saved_at,
                ),
            };

        // Recover saved timestamps and master-file metadata with one snapshot
        // read, off the Tokio worker thread. Do not access the master filesystem.
        let snapshot_data = if matches!(&library_source, app::LibrarySource::Live)
            && config.library_snapshots.enabled
        {
            let snapshot_path = std::path::PathBuf::from(&config.library_snapshots.path);
            let snapshot_master_id = master.id.clone();
            tokio::task::spawn_blocking(move || {
                library_snapshot::load_with_metadata(&snapshot_path, &snapshot_master_id)
                    .ok()
                    .map(|(_, metadata, master_files)| (metadata, master_files))
            })
            .await
            .map_err(|error| {
                format!(
                    "Failed to load snapshot metadata for master '{}': {error}",
                    master.id
                )
            })?
        } else {
            None
        };

        let (snapshot_library_saved_at, snapshot_master_metadata_saved_at) = snapshot_data
            .as_ref()
            .map(|(metadata, _)| {
                (
                    Some(metadata.library_saved_at),
                    metadata.master_metadata_saved_at,
                )
            })
            .unwrap_or((None, None));

        let library_saved_at = library_snapshot_saved_at.or(snapshot_library_saved_at);
        let master_metadata_saved_at =
            master_metadata_saved_at.or(snapshot_master_metadata_saved_at);

        {
            let mut status_guard = status.lock().await;
            status_guard.add_master(
                &master.id,
                library_source_name,
                library_saved_at,
                master_metadata_saved_at,
            );
            status_guard.update_jellyfin_library_scan_config(&config.refresh.jellyfin_library_scan);
        }

        if let Err(error) =
            refresh_jellyfin_task_history(master, &config.refresh.jellyfin_library_scan, &status)
                .await
        {
            warn!(master = %master.id, %error,
                "Could not load Jellyfin scheduled-task history at startup.");
        }

        match &library_source {
            app::LibrarySource::Live => {
                info!("Jellyfin master '{}' loaded from live server.", master.id);
            }
            app::LibrarySource::Snapshot {
                library_saved_at, ..
            } => {
                info!(
                    "Jellyfin master '{}' loaded from library snapshot saved at {}.",
                    master.id, library_saved_at
                );
            }
        }

        info!(
            "Jellyfin master '{}' loaded in {:?} ({} items)",
            master.id,
            library_start.elapsed(),
            library.items.len()
        );

        match &library_source {
            app::LibrarySource::Snapshot { master_files, .. } => {
                master_file_snapshots.insert(
                    master.id.clone(),
                    app::MasterFileInventory::new(master_files.clone()),
                );
            }
            app::LibrarySource::Live => {
                if let Some((_, master_files)) = snapshot_data {
                    master_file_snapshots.insert(
                        master.id.clone(),
                        app::MasterFileInventory::new(master_files),
                    );
                }
            }
        }
        master_libraries.insert(master.id.clone(), library);
    }

    let mut sessions = SessionGuard::default();
    let mut runtime_views: Vec<runtime::RuntimeView> = Vec::new();
    let mut runtime_reflections: Vec<RuntimeReflection> = Vec::new();
    let mut populated_caches = HashSet::new();

    let auto_refresh_retry_state =
        Arc::new(std::sync::Mutex::new(AutoRefreshRetryState::default()));
    let (auto_refresh_request_tx, auto_refresh_request_rx) =
        mpsc::unbounded_channel::<AutoRefreshRequest>();
    let (auto_refresh_refresh_tx, mut auto_refresh_refresh_rx) =
        mpsc::channel::<LibrarySnapshotRefresh>(8);
    let (auto_refresh_shutdown_tx, auto_refresh_shutdown_rx) = tokio::sync::watch::channel(false);

    for view in &config.views {
        info!("Initializing view '{}'", view.id);

        {
            let mut status_guard = status.lock().await;

            status_guard.add_view(
                &view.id,
                &view.mount,
                &view.master,
                config.primary_cache_id(view),
            );
        }

        let library = master_libraries.get(&view.master).cloned().ok_or_else(|| {
            let message = format!("Loaded library not found for master '{}'", view.master);
            error!("{message}");
            message
        })?;

        let config_for_application = config.clone();
        let libraries_for_application = master_libraries.clone();
        let view_id_for_application = view.id.clone();

        let mut application = tokio::task::spawn_blocking(move || {
            app::Application::new(
                &config_for_application,
                &view_id_for_application,
                library,
                &libraries_for_application,
            )
        })
        .await
        .map_err(|error| {
            format!(
                "Application initialization task failed for view '{}': {error}",
                view.id
            )
        })?
        .map_err(|error| {
            error!(
                "Application initialization failed for view '{}': {error}",
                view.id
            );
            format!(
                "Application initialization failed for view '{}': {error}",
                view.id
            )
        })?;

        // Use saved metadata here; any live master inventory scan below is
        // performed only after acquiring the startup master lease.
        let saved_master_files = master_file_snapshots.get(&application.master.id).cloned();
        if let Some(master_files) = saved_master_files {
            info!(
                "Using saved master-file metadata for cache verification in view '{}'.",
                view.id
            );
            application.master_file_inventory = master_files;
        } else {
            warn!(
                "No saved master-file metadata is available for view '{}'; \\
                 live inventory will be resolved under the startup master lease.",
                view.id
            );
        }

        application.log_selection_summary();
        application.log_cache_summary();

        // Startup cache validation and population are handled once per physical cache.
        if populated_caches.insert(application.cache.id.clone()) {
            info!(
                "Validating cache '{}' before startup population.",
                application.cache.id
            );

            let (scan_master_inventory, startup_lease) = if config.availability.enabled
                && application.master.availability.enabled
            {
                match availability_manager
                    .try_acquire_lease_if_online(&application.master.id)
                    .await
                {
                    Ok(true) => (
                        true,
                        Some(staging::MasterLeaseGuard::new(
                            Arc::clone(&availability_manager),
                            tokio::runtime::Handle::current(),
                            application.master.id.clone(),
                        )),
                    ),
                    Ok(false) => {
                        if config.availability.auto_refresh_after_staging_copy
                            && config.library_snapshots.enabled
                        {
                            let mut retry_state = auto_refresh_retry_state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);

                            record_master_unavailable_if_unset(
                                &mut retry_state,
                                &application.master.id,
                                std::time::Instant::now(),
                            );
                        }
                        history::run_blocking(Some(startup_operation.clone()), || {
                            history::note("master offline; cache population skipped");
                        });
                        warn!(
                            "Master '{}' is offline; startup will use saved inventory                                  where available and skip cache population.",
                            application.master.id
                        );
                        (false, None)
                    }
                    Err(error) => {
                        return Err(format!(
                            "Could not acquire startup master lease for '{}': {error}",
                            application.master.id
                        ));
                    }
                }
            } else {
                (true, None)
            };

            let master_for_validation = application.master.clone();
            let library_for_validation = application.library.clone();
            let snapshots_enabled = config.library_snapshots.enabled;
            let master_id_for_validation = application.master.id.clone();
            let saved_master_files = master_file_snapshots
                .get(&master_id_for_validation)
                .cloned();

            let (master_files, startup_lease) = tokio::task::spawn_blocking(move || {
                let master_files = if scan_master_inventory {
                    match crate::library_snapshot::build_master_file_inventory_skipping_missing(
                        &master_for_validation,
                        &library_for_validation,
                    ) {
                        Ok(master_files) => Some(app::MasterFileInventory::new(master_files)),
                        Err(inventory_error) => {
                            warn!(
                                "Live cache inventory failed for master '{}': {inventory_error}",
                                master_id_for_validation
                            );

                            if let Some(snapshot_files) = saved_master_files.clone() {
                                let snapshot_inventory = snapshot_files;
                                if library_for_validation.items.iter().all(|item| {
                                    snapshot_inventory.path_index.contains_item(
                                        &item.item_type,
                                        &item.path,
                                        snapshot_inventory.files.as_ref(),
                                    )
                                }) {
                                    warn!(
                                        "Using saved cache inventory for master '{}'.",
                                        master_id_for_validation
                                    );
                                    Some(snapshot_inventory)
                                } else {
                                    warn!(
                                        "Saved cache inventory for master '{}' is incomplete; \
                                         skipping cache validation and startup population.",
                                        master_id_for_validation
                                    );
                                    None
                                }
                            } else if !snapshots_enabled {
                                warn!(
                                    "Library snapshots are disabled; skipping cache validation \
                                     and startup population for master '{}'.",
                                    master_id_for_validation
                                );
                                None
                            } else {
                                warn!(
                                    "No saved cache inventory is available for master '{}'; \
                                     skipping cache validation and startup population.",
                                    master_id_for_validation
                                );
                                None
                            }
                        }
                    }
                } else if let Some(snapshot_files) = saved_master_files {
                    let snapshot_inventory = snapshot_files;
                    if library_for_validation.items.iter().all(|item| {
                        snapshot_inventory.path_index.contains_item(
                            &item.item_type,
                            &item.path,
                            snapshot_inventory.files.as_ref(),
                        )
                    }) {
                        warn!(
                            "Using saved cache inventory for offline master '{}'.",
                            master_id_for_validation
                        );
                        Some(snapshot_inventory)
                    } else {
                        warn!(
                            "Saved cache inventory for offline master '{}' is incomplete; \
                             skipping cache validation and startup population.",
                            master_id_for_validation
                        );
                        None
                    }
                } else {
                    warn!(
                        "No saved cache inventory is available for offline master '{}'; \
                         skipping cache validation and startup population.",
                        master_id_for_validation
                    );
                    None
                };

                (master_files, startup_lease)
            })
            .await
            .map_err(|error| {
                format!(
                    "Cache inventory task failed for master '{}': {error}",
                    application.master.id
                )
            })?;

            if let Some(master_files) = master_files {
                let cache_store_for_validation = application.cache_store.clone();
                let master_for_validation = application.master.clone();
                let cache_id_for_validation = application.cache.id.clone();

                let (validation_result, startup_lease) = tokio::task::spawn_blocking(move || {
                    let result =
                        cache_store_for_validation.validate(&master_for_validation, &master_files);
                    (result, startup_lease)
                })
                .await
                .map_err(|error| {
                    format!(
                        "Cache validation task failed for '{}': {error}",
                        application.cache.id
                    )
                })?;

                let validation_report = validation_result.map_err(|error| {
                    error!(
                        "Cache validation failed for '{}': {error}",
                        cache_id_for_validation
                    );
                    format!(
                        "Cache validation failed for '{}': {error}",
                        cache_id_for_validation
                    )
                })?;

                {
                    let mut status_guard = status.lock().await;
                    status_guard.update_cache_validation(&application.cache.id, &validation_report);
                }

                let local_media_available = if !args.no_startup_refresh
                    && scan_master_inventory
                    && !config.share_cached_files_across_views
                {
                    let master_for_availability = application.master.clone();
                    tokio::task::spawn_blocking(move || {
                        master_for_availability.is_local_media_available()
                    })
                    .await
                    .map_err(|error| {
                        format!(
                            "Local media availability check failed for master '{}': {error}",
                            application.master.id
                        )
                    })?
                } else {
                    true
                };

                if args.no_startup_refresh {
                    info!(
                        "Skipping startup cache population for '{}'.",
                        application.cache.id
                    );
                } else if !scan_master_inventory {
                    warn!(
                        "Skipping startup cache population for '{}': master '{}' \
                         is offline and no startup lease was acquired.",
                        application.cache.id, application.master.id
                    );
                } else if !local_media_available {
                    warn!(
                        "Skipping startup cache population for '{}': master '{}' \
                         local media is unavailable.",
                        application.cache.id, application.master.id
                    );
                } else if config.share_cached_files_across_views {
                    warn!(
                        "Skipping startup cache population for '{}': shared-cache \
                         safeguards are not yet complete.",
                        application.cache.id
                    );
                } else {
                    info!(
                        "Initiating cache population for '{}':",
                        application.cache.id
                    );
                    let population_cache_id = application.cache.id.clone();
                    let population_io_stats = io_stats.clone();
                    let population_shutdown = Arc::clone(&shutdown_requested);
                    let population_lease = startup_lease;
                    let history_operation = startup_operation.clone();

                    let (returned_application, population_result) =
                        tokio::task::spawn_blocking(move || {
                            let _population_lease = population_lease;
                            let result = history::run_blocking(Some(history_operation), || {
                                application.populate_cache_once_cancellable(
                                    &population_io_stats,
                                    Some(&population_shutdown),
                                )
                            });
                            (application, result)
                        })
                        .await
                        .map_err(|error| {
                            format!(
                                "Startup cache population task failed for '{}': {error}",
                                population_cache_id
                            )
                        })?;

                    application = returned_application;

                    if let Err(error) = population_result {
                        if error.kind() == std::io::ErrorKind::Interrupted
                            && shutdown_requested.load(Ordering::Relaxed)
                        {
                            info!("Startup cache population cancelled for shutdown.");
                            return Ok(());
                        }
                        error!(
                            "Cache population failed for '{}': {error}",
                            application.cache.id
                        );
                        return Err(format!(
                            "Cache population failed for '{}': {error}",
                            application.cache.id
                        ));
                    }
                }
            }
        }

        let read_completion_threshold = config
            .refresh
            .read_completion_threshold()
            .expect("refresh read completion threshold was validated");

        let scan_registry = { status.lock().await.namespace_scan_registry() };

        let (application, filesystem) = build_view_filesystem_blocking(
            application,
            ViewFilesystemBuildContext {
                read_refresh_tx: read_refresh_tx.clone(),
                read_completion_threshold,
                io_stats: io_stats.clone(),
                snapshots_enabled: config.library_snapshots.enabled,
                snapshot_dir: Path::new(&config.library_snapshots.path),
                registry: scan_registry,
                availability_enabled: config.availability.enabled,
                availability_manager: Arc::clone(&availability_manager),
            },
        )
        .await
        .map_err(|error| {
            error!(
                "Cannot initialize filesystem for view '{}': {error}",
                view.id
            );
            format!(
                "Cannot initialize filesystem for view '{}': {error}",
                view.id
            )
        })?;

        filesystem.set_read_trigger_enabled(config.refresh.read_trigger_enabled());

        info!("Virtual filesystem ready for view '{}'.", view.id);
        info!("Mounting virtual filesystem at {}", application.view.mount);

        configure_filesystem_auto_refresh(
            &filesystem,
            &config,
            &application.master.id,
            &auto_refresh_request_tx,
            &auto_refresh_retry_state,
        );

        let mount_path = Path::new(&application.view.mount);

        let (filesystem_handle, session) = runtime::mount_view_blocking_with_max_pending(
            view.id.clone(),
            mount_path.to_path_buf(),
            filesystem.clone(),
            config.effective_view_access(&application.view).clone(),
            application.view.playback_gate.max_pending,
        )
        .await
        .map_err(|error| {
            error!(
                "Failed to mount view '{}' at '{}': {error}",
                view.id, application.view.mount
            );
            format!(
                "Failed to mount view '{}' at '{}': {error}",
                view.id, application.view.mount
            )
        })?;

        {
            let mut status_guard = status.lock().await;

            if let Some(view_status) = status_guard
                .views
                .iter_mut()
                .find(|item| item.id == view.id)
            {
                view_status.mounted = true;
            }
        }

        info!("View '{}' mounted at {}.", view.id, application.view.mount);
        runtime_views.push(runtime::RuntimeView::new(application, filesystem_handle));

        {
            let runtime_view = runtime_views.last().expect("runtime view was just added");
            let selected_count = runtime_view.application.selected.len();
            let cached_count = runtime_view.application.verified_cached_count();
            let actual_count = runtime_view.filesystem.namespace_file_count();

            let mut status_guard = status.lock().await;
            status_guard.update_view_stats(&view.id, selected_count, cached_count, actual_count);
        }

        sessions.push((view.id.clone(), session));
    }

    let mounted_master_ids: std::collections::HashSet<String> = runtime_views
        .iter()
        .map(|view| view.application.master.id.clone())
        .collect();
    let episode_refresh_poll_apis =
        build_playback_episode_refresh_poll_apis(&config, &mounted_master_ids)?;
    playback_gate::replace_episode_refresh_poll_apis(episode_refresh_poll_apis);

    // Mount full-namespace reflections independently of policy views.
    for reflection in &config.reflections {
        let scan_registry = { status.lock().await.namespace_scan_registry() };
        match mount_reflection(
            &config,
            reflection,
            &runtime_views,
            ReflectionMountServices {
                read_refresh_tx: &read_refresh_tx,
                io_stats: &io_stats,
                scan_registry,
                availability_manager: std::sync::Arc::clone(&availability_manager),
                auto_refresh_request_tx: &auto_refresh_request_tx,
                auto_refresh_retry_state: &auto_refresh_retry_state,
            },
        )
        .await
        {
            Ok((runtime_reflection, session)) => {
                info!(
                    "Reflection '{}' mounted at {}.",
                    reflection.id, reflection.mount
                );

                runtime_reflections.push(runtime_reflection);

                {
                    let mut status_guard = status.lock().await;
                    status_guard.add_reflection(
                        &reflection.id,
                        &reflection.mount,
                        &reflection.master,
                    );
                }

                sessions.push((reflection.id.clone(), session));
            }
            Err(error) => {
                error!("Failed to mount reflection: {error}");
            }
        }
    }

    {
        let reports =
            mount_check::check_all(&runtime_views, mount_check::CheckProfile::startup()).await;

        let mut fatal = false;

        {
            let mut status_guard = status.lock().await;

            for report in &reports {
                report.log("startup");
                status_guard.update_view_mount_check(report);
                fatal |= report.is_fatal();
            }
        }

        if fatal {
            error!("Mount validation failed; startup cannot continue.");
            return Err("Mount validation failed; startup cannot continue.".to_string());
        }
    }
    {
        let mut status_guard = status.lock().await;
        status_guard.state = status::ProcessState::Running;
    }
    startup_operation.complete();
    drop(startup_operation);

    let status_snapshot = {
        let status_guard = status.lock().await;
        status_guard.snapshot()
    };

    crate::io_stats::lock_stats(&io_stats).log();

    debug!("Runtime status: {:?}", status_snapshot);

    let systemd_managed = std::env::var_os("NOTIFY_SOCKET").is_some();

    match sd_notify::notify(&[
        sd_notify::NotifyState::Status("All virtual filesystems mounted"),
        sd_notify::NotifyState::Ready,
    ]) {
        Ok(_) => {
            debug!("Sent systemd readiness notification");
        }
        Err(error) if systemd_managed => {
            error!("Failed to notify systemd that startup is complete: {error}");

            return Err(format!(
                "Failed to notify systemd that startup is complete: {error}"
            ));
        }
        Err(error) => {
            debug!("Systemd readiness notification unavailable: {error}");
        }
    }

    playback_gate::startup_complete();

    info!(
        "Jellyfin Policy Cache {} — all {} virtual filesystems mounted. Uptime: {}. Press Ctrl-C to stop.",
        env!("CARGO_PKG_VERSION"),
        sessions.len(),
        {
            let status_guard = status.lock().await;
            status_guard.uptime()
        }
    );

    let (mut snapshot_shutdown_tx, snapshot_shutdown_rx) = tokio::sync::watch::channel(false);

    let (snapshot_refresh_tx, mut snapshot_refresh_rx) = mpsc::channel::<LibrarySnapshotRefresh>(8);
    let (reflection_refresh_tx, mut reflection_refresh_rx) =
        mpsc::channel::<BackgroundReflectionRefreshRequest>(8);

    let mut snapshot_task = tokio::spawn(run_library_snapshot_task(
        LibrarySnapshotTask {
            snapshot_config: config.library_snapshots.clone(),
            retry_config: config.library_retry.clone(),
            jellyfin_library_scan_config: config.refresh.jellyfin_library_scan.clone(),
            masters: config.masters.clone(),
            availability_manager: Arc::clone(&availability_manager),
            task_lockout_manager: Arc::clone(&task_lockout_manager),
            availability_enabled: config.availability.enabled,
            status: status.clone(),
            retry_state: Arc::clone(&auto_refresh_retry_state),
            refresh_tx: snapshot_refresh_tx.clone(),
            reflection_refresh_tx: reflection_refresh_tx.clone(),
        },
        snapshot_shutdown_rx,
    ));

    let auto_refresh_task = tokio::spawn(run_auto_refresh_task(
        auto_refresh_request_rx,
        auto_refresh_refresh_tx,
        AutoRefreshTaskContext {
            reflection_refresh_tx: reflection_refresh_tx.clone(),
            availability_manager: Arc::clone(&availability_manager),
            task_lockout_manager: Arc::clone(&task_lockout_manager),
            availability_enabled: config.availability.enabled,
            status: status.clone(),
        },
        Arc::clone(&auto_refresh_retry_state),
        auto_refresh_shutdown_rx,
    ));

    let mut refresh_deadline = if refresh_interval.is_zero() {
        None
    } else {
        Some(tokio::time::Instant::now() + refresh_interval)
    };

    {
        let mut state = refresh_state.lock().await;
        state.next_scheduled_refresh = scheduled_refresh_system_time(refresh_interval);
    }

    let mut read_delay = config
        .refresh
        .read_delay_duration()
        .expect("refresh read delay was validated");

    let mut read_refresh_deadline: Option<tokio::time::Instant> = None;
    let mut playback_refresh_pending = PendingPlaybackRefresh::new();
    let mut playback_refresh_deadline: Option<tokio::time::Instant> = None;

    let mut fatal_error: Option<String> = None;

    // Deactivate masters that have had no file leases for their configured
    // `shutdown.idle_delay`. Wait for an ongoing refresh attempt to finish
    // before checking for idle masters, because refreshes for masters that do
    // not use `before_operation` activation hold no lease.
    let _idle_supervisor = {
        let manager = Arc::clone(&availability_manager);
        let status = Arc::clone(&status);
        let mut manual_refresh_notify_rx = manual_refresh_notify_rx;

        AbortOnDrop::new(tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                interval.tick().await;

                match wait_for_refresh_completion(&status, &mut manual_refresh_notify_rx).await {
                    RefreshWaitResult::RefreshFinished => {}
                    RefreshWaitResult::ManualRefreshRequested => continue,
                }

                for (master_id, result) in manager.deactivate_idle_masters().await {
                    match result {
                        Ok(()) => info!("Master '{master_id}' deactivated after being idle."),
                        Err(error) => {
                            warn!("Idle deactivation of master '{master_id}' failed: {error}")
                        }
                    }
                }
            }
        }))
    };

    let _after_operation_supervisor = {
        let manager = Arc::clone(&availability_manager);

        AbortOnDrop::new(tokio::spawn(async move {
            loop {
                manager.wait_for_after_operation_notification().await;

                for (master_id, result) in manager.deactivate_after_operation_masters().await {
                    match result {
                        Ok(()) => {
                            info!("Master '{master_id}' deactivated after its final operation.")
                        }
                        Err(error) => warn!(
                            "After-operation deactivation of master '{master_id}' failed: {error}"
                        ),
                    }
                }
            }
        }))
    };

    loop {
        tokio::select! {

                         Some(request) = reflection_refresh_rx.recv() => {
                             let registry = status.lock().await.namespace_scan_registry();
                             let already_leased_master_ids = if request.already_leased {
                                 HashSet::from([request.master_id.clone()])
                             } else {
                                 HashSet::new()
                             };
                             let failures = refresh_reflection_namespaces(
                                 &ReflectionRefreshContext {
                                     config: &config,
                                     runtime_views: &runtime_views,
                                     registry: &registry,
                                     availability_manager: &availability_manager,
                                 },
                                 &mut runtime_reflections,
                                 Some(&request.master_id),
                                 None,
                                 false,
                                 already_leased_master_ids,
                             )
                             .await;
                             let _ = request.reply.send(
                                 failures
                                     .into_iter()
                                     .map(|failure| failure.message)
                                     .collect(),
                             );
                         }

                         Some(snapshot_refresh) = snapshot_refresh_rx.recv() => {
                             handle_snapshot_refresh(
                                snapshot_refresh,
                                SnapshotRefreshContext {
                                    config: &config,
                                    status: &status,
                                    io_stats: &io_stats,
                                    shutdown_requested: &shutdown_requested,
                                    availability_manager: &availability_manager,
                                },
                                &mut runtime_views,
                                &mut runtime_reflections,
                            ).await;
                         }
                        Some(auto_refresh) = auto_refresh_refresh_rx.recv() => {
                            handle_snapshot_refresh(
                                auto_refresh,
                                SnapshotRefreshContext {
                                    config: &config,
                                    status: &status,
                                    io_stats: &io_stats,
                                    shutdown_requested: &shutdown_requested,
                                    availability_manager: &availability_manager,
                                },
                                &mut runtime_views,
                                &mut runtime_reflections,
                            ).await;
                }
                        _ = shutdown_signal_rx.changed() => {
                             info!("Shutdown requested.");
                             mark_shutdown(&status, &snapshot_shutdown_tx).await;
                             break;
                         }

                         _ = async {
                             if let Some(deadline) = refresh_deadline {
                                 tokio::time::sleep_until(deadline).await;
                             } else {
                                 std::future::pending::<()>().await;
                             }
                         } => {
                             handle_periodic_refresh_deadline(
                                 &refresh_state,
                                 &refresh_tx,
                                 &mut refresh_deadline,
                                 refresh_interval,
                             )
                             .await;
                         }

                         _ = async {
                             match read_refresh_deadline {
                                 Some(deadline) => tokio::time::sleep_until(deadline).await,
                                 None => std::future::pending::<()>().await,
                             }
                         } => {
                             handle_read_refresh_deadline(
                                 &refresh_state,
                                 &refresh_tx,
                                 &mut refresh_deadline,
                                 &mut read_refresh_deadline,
                                 refresh_interval,
                             )
                             .await;
                         }

                         _ = async {
                             match playback_refresh_deadline {
                                 Some(deadline) => tokio::time::sleep_until(deadline).await,
                                 None => std::future::pending::<()>().await,
                             }
                         } => {
                             playback_refresh_deadline = None;

                             if config.refresh.playback_episode_refresh_threshold == 0 {
                                 playback_refresh_pending.clear();
                             } else {
                                 try_queue_playback_episode_refresh(
                                     &mut playback_refresh_pending,
                                     &mut playback_refresh_deadline,
                                     &refresh_state,
                                     &refresh_tx,
                                     |master_id, item_id| {
                                        playback_item_needs_refresh(
                                            &runtime_views,
                                            master_id,
                                            item_id,
                                            config.refresh.playback_episode_refresh_threshold as usize,
                                        )
                                    },
                                 )
                                 .await;
                             }
                         }

                         Ok(()) = read_refresh_rx.changed() => {
                             handle_read_refresh_notification(
                                 &mut read_refresh_rx,
                                 &refresh_state,
                                 read_delay,
                                 &mut refresh_deadline,
                                 &mut read_refresh_deadline,
                                 refresh_interval,
                             )
                             .await;
                         }

                         Some(observation) = playback_item_rx.recv() => {
                             let threshold =
                                 config.refresh.playback_episode_refresh_threshold as usize;

                             debug!(
                                 master_id = %observation.master_id,
                                 item_ids = ?observation.item_ids,
                                 threshold,
                                 "Playback episode refresh observation received by refresh coordinator."
                             );

                             if threshold == 0 {
                                 playback_refresh_pending.clear();
                                 playback_refresh_deadline = None;
                             } else {
                                 // A master can be exposed through more than one
                                 // runtime view. Count once over all of their
                                 // current selections.
                                 let view_selections = playback_view_selections(
                                     &runtime_views,
                                     &observation.master_id,
                                 );

                                 for item_id in &observation.item_ids {
                                     let remaining = selection::consecutive_selected_episodes(
                                         &view_selections,
                                         item_id,
                                     );
                                     let threshold_reached =
                                         playback_episode_refresh_threshold_reached(remaining, threshold);

                                     debug!(
                                         master_id = %observation.master_id,
                                         item_id = %item_id,
                                         view_count = view_selections.len(),
                                         consecutive_selected_episodes = ?remaining,
                                         threshold,
                                         threshold_reached,
                                         "Playback episode refresh observation."
                                     );

                                     if threshold_reached {
                                         match availability_manager
                                             .episode_refresh_threshold_activation_enabled(
                                                 &observation.master_id,
                                             )
                                         {
                                             Ok(true) => {
                                                 playback_refresh_pending
                                                    .entry(observation.master_id.clone())
                                                    .or_default()
                                                    .insert(item_id.clone());
                                             }
                                             Ok(false) => {}
                                             Err(error) => warn!(
                                                 "Could not check episode-threshold activation for master '{}': {error}",
                                                 observation.master_id
                                             ),
                                         }
                                     }
                                 }

                                 try_queue_playback_episode_refresh(
                                     &mut playback_refresh_pending,
                                     &mut playback_refresh_deadline,
                                     &refresh_state,
                                     &refresh_tx,
                                     |master_id, item_id| {
                                        playback_item_needs_refresh(
                                            &runtime_views,
                                            master_id,
                                            item_id,
                                            config.refresh.playback_episode_refresh_threshold as usize,
                                        )
                                    },
                                 )
                                 .await;
                             }
                         }

                         Some(request) = refresh_rx.recv() => {
                             if matches!(&request, RefreshRequest::Manual { .. }) {
                                 // A dequeued manual refresh satisfies any pending playback trigger.
                                 playback_refresh_pending.clear();
                                 playback_refresh_deadline = None;
                                 while playback_item_rx.try_recv().is_ok() {}
                             } else if matches!(
                                 &request,
                                 RefreshRequest::ReloadFull { apply: true, .. }
                             ) {
                                 // Preserve pending playback work until configuration adoption succeeds.
                             } else if config.refresh.playback_episode_refresh_threshold > 0 {
                                 // The received request freed the capacity-one queue slot.
                                 try_queue_playback_episode_refresh(
                                     &mut playback_refresh_pending,
                                     &mut playback_refresh_deadline,
                                     &refresh_state,
                                     &refresh_tx,
                                     |master_id, item_id| {
                                        playback_item_needs_refresh(
                                            &runtime_views,
                                            master_id,
                                            item_id,
                                            config.refresh.playback_episode_refresh_threshold as usize,
                                        )
                                    },
                                 )
                                 .await;
                             } else {
                                 playback_refresh_pending.clear();
                                 playback_refresh_deadline = None;
                             }

                             let episode_threshold_master_ids = match &request {
                                 RefreshRequest::PlaybackEpisodeThreshold { master_ids } => {
                                     master_ids.clone()
                                 }
                                 _ => Vec::new(),
                             };
                             let force = match &request {
                                 RefreshRequest::Manual { force, .. } => *force,
                                 _ => false,
                             };

                             match request {
                                  RefreshRequest::CacheReconcile { force } => {
                                      let operation = history::global()
            .begin(history::Event::Reconcile, history::Trigger::Socket);
        operation.run(handle_cache_reconcile(
                                          &config,
                                          &runtime_views,
                                          force,
                                          &status,
                                      )).await;
        operation.complete();
                                  }
                                  RefreshRequest::Manual { .. }
                                  | RefreshRequest::PlaybackEpisodeThreshold { .. } => {
                                      let origin = match &request {
                                          RefreshRequest::Manual { origin, .. } => *origin,
                                          RefreshRequest::PlaybackEpisodeThreshold { .. } => RefreshOrigin::ReadActivity,
                                          _ => unreachable!("refresh request arm is exhaustive"),
                                      };
                                      let history_trigger = match (&request, origin) {
                                          (RefreshRequest::PlaybackEpisodeThreshold { .. }, _) => history::Trigger::Playback,
                                          (_, RefreshOrigin::Manual) => history::Trigger::Socket,
                                          (_, RefreshOrigin::Scheduled) => history::Trigger::Schedule,
                                          (_, RefreshOrigin::ReadActivity) => history::Trigger::ReadActivity,
                                      };
                                      let activation_trigger = match (&request, origin) {
                                          (RefreshRequest::PlaybackEpisodeThreshold { .. }, _) => config::MasterTrigger::EpisodeRefreshThreshold,
                                          (_, RefreshOrigin::Manual) => config::MasterTrigger::ManualRefresh,
                                          (_, RefreshOrigin::Scheduled) => config::MasterTrigger::PeriodicSnapshot,
                                          (_, RefreshOrigin::ReadActivity) => config::MasterTrigger::ReadActivity,
                                      };
                                      let operation = history::global()
                                          .begin(history::Event::Refresh, history_trigger);
                                      let succeeded = operation.run(handle_manual_refresh(
                                          ManualRefreshContext {
                                              config: &config,
                                              activation_trigger,
                                              refresh_state: &refresh_state,
                                              status: &status,
                                              io_stats: &io_stats,
                                              shutdown_requested: &shutdown_requested,
                                              availability_manager: &availability_manager,
                                              task_lockout_manager: &task_lockout_manager,
                                              episode_threshold_master_ids: &episode_threshold_master_ids,
                                          },
                                          &mut runtime_views,
                                          &mut runtime_reflections,
                                          force,
                                          match origin {
                                              RefreshOrigin::Manual => JellyfinLibraryScanTrigger::Manual,
                                              RefreshOrigin::Scheduled | RefreshOrigin::ReadActivity => {
                                                  JellyfinLibraryScanTrigger::Automatic
                                              }
                                          },
                                      )).await;
                                      operation.complete();

                                      if succeeded {
                                          refresh_deadline = if refresh_interval.is_zero() {
                                              None
                                          } else {
                                              Some(tokio::time::Instant::now() + refresh_interval)
                                          };

                                          let mut state = refresh_state.lock().await;
                                          state.next_scheduled_refresh =
                                              scheduled_refresh_system_time(refresh_interval);
                                      }
                                  }
                                  RefreshRequest::RefreshReflections { id, force } => {
                                      let operation = history::global()
                                          .begin(history::Event::Refresh, history::Trigger::Socket);
                                      let handled = operation.run(handle_refresh_reflections_request(
                                          id,
                                          force,
                                          &config,
                                          &runtime_views,
                                          &mut runtime_reflections,
                                          &status,
                                          &availability_manager,
                                      ))
                                      .await;
                                      operation.complete();
                                      if !handled {
                                          continue;
                                      }
                                  }
                                  RefreshRequest::ValidateCache => {
                                     let operation = history::global()
            .begin(history::Event::Validate, history::Trigger::Socket);
        operation.run(handle_validate_cache(
                                         &runtime_views,
                                         &status,
                                         &availability_manager,
                                     )).await;
        operation.complete();
                                 }
                                     RefreshRequest::MaintainCache => {
                             handle_maintain_cache_blocking(&config, &runtime_views).await;
                         }
                                                                                                                                                                                                                                 RefreshRequest::ReloadWhatIf { config_path } => {
                         let operation = history::global()
                             .begin(history::Event::Reload, history::Trigger::Socket);
                         operation.run(handle_reload_what_if(config_path, &runtime_views)).await;
                         operation.complete();
                         }
                                   RefreshRequest::ReloadFull { apply, force } => {
                             let operation = history::global()
                                 .begin(history::Event::Reload, history::Trigger::Socket);
                             let reload_result = operation.run(handle_reload_full(
                                 apply,
                                 force,
                                 config_path.as_path(),
                                 &mut runtime_views,
                                 &mut runtime_reflections,
                                 &mut sessions,
                                 FullReloadContext {
                                     status: &status,
                                     read_refresh_tx: &read_refresh_tx,
                                     io_stats: &io_stats,
                                     availability_manager: &availability_manager,
                                     auto_refresh_request_tx: &auto_refresh_request_tx,
                                     auto_refresh_retry_state: &auto_refresh_retry_state,
                                 },
                             )).await;
                             operation.complete();
                             drop(operation);
                             match reload_result
                             {
                                                          Ok(Some((new_config, session_poll_apis, episode_refresh_poll_apis))) => {
                                     if let Err(error) = adopt_reloaded_configuration(
                                         new_config,
                                         session_poll_apis,
                                         episode_refresh_poll_apis,
                                         ReloadAdoptionContext {
                                             config: &mut config,
                                             snapshot_provider: &snapshot_provider,
                                             availability_manager: &availability_manager,
                                             task_lockout_manager: &task_lockout_manager,
                                             refresh_state: &refresh_state,
                                             refresh_interval: &mut refresh_interval,
                                             read_delay: &mut read_delay,
                                             refresh_deadline: &mut refresh_deadline,
                                             read_refresh_deadline: &mut read_refresh_deadline,
                                             snapshot_shutdown_tx: &mut snapshot_shutdown_tx,
                                             snapshot_task: &mut snapshot_task,
                                             snapshot_refresh_rx: &mut snapshot_refresh_rx,
                                             snapshot_refresh_tx: &snapshot_refresh_tx,
                                             reflection_refresh_tx: &reflection_refresh_tx,
                                             status: &status,
                                             auto_refresh_retry_state: &auto_refresh_retry_state,
                                         },
                                     )
                                     .await
                                     {
                                         error!("Fatal full reload failure: {error}");
                                         fatal_error = Some(error);
                                         break;
                                     }

                                     // The new runtime configuration is active. Discard
                                     // pending work and observations from the old one.
                                     playback_refresh_pending.clear();
                                     playback_refresh_deadline = None;
                                     while playback_item_rx.try_recv().is_ok() {}
                                 }
                                 Ok(None) => {}
                                 Err(error) => {
                                     error!("Fatal full reload failure: {error}");
                                     fatal_error = Some(error);
                                     break;
                                 }
                             }
                         }
                                                                                                                                                                                                                                                                 }
                                                                                                                                                                                                                                                             }
                                                                                                                                                                                                                                                         }
    }

    shutdown_requested.store(true, Ordering::SeqCst);
    staging::registry().request_shutdown();
    let _ = auto_refresh_shutdown_tx.send(true);
    mark_shutdown(&status, &snapshot_shutdown_tx).await;

    if let Err(error) = snapshot_task.await {
        error!("Library snapshot background task failed: {error}");
    }

    if let Err(error) = auto_refresh_task.await {
        error!("Auto-refresh background task failed: {error}");
    }

    signal_task.abort();
    let _ = signal_task.await;

    if let Some(server) = &mut http_server {
        server.abort_and_wait().await;
    }
    status_server.abort_and_wait().await;

    unmount_sessions(&mut sessions);
    info!("All virtual filesystems unmounted.");

    match fatal_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshWaitResult {
    RefreshFinished,
    ManualRefreshRequested,
}

async fn wait_for_refresh_completion(
    status: &Mutex<status::RuntimeStatus>,
    manual_refresh_notify_rx: &mut tokio::sync::watch::Receiver<u64>,
) -> RefreshWaitResult {
    let log_interval = std::time::Duration::from_secs(5 * 60);
    let mut next_log = tokio::time::Instant::now() + log_interval;
    let mut notifications_open = true;

    loop {
        let refresh_running = {
            let guard = status.lock().await;
            guard
                .refresh
                .as_ref()
                .is_some_and(|refresh| matches!(refresh.outcome, status::RefreshOutcome::Running))
        };

        if !refresh_running {
            return RefreshWaitResult::RefreshFinished;
        }

        tokio::select! {
            changed = manual_refresh_notify_rx.changed(), if notifications_open => {
                match changed {
                    Ok(()) => {
                        info!("Accepted manual refresh command received; skipping this idle-deactivation attempt.");
                        return RefreshWaitResult::ManualRefreshRequested;
                    }
                    Err(_) => notifications_open = false,
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            _ = tokio::time::sleep_until(next_log) => {
                info!("Refresh is still running; idle master deactivation remains deferred.");
                next_log = tokio::time::Instant::now() + log_interval;
            }
        }
    }
}

#[cfg(test)]
mod idle_supervisor_tests {
    use super::*;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn idle_supervisor_waits_for_refresh_attempt_to_finish() {
        let io_stats: crate::io_stats::SharedIoStats = Default::default();
        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(io_stats)));
        let (_notify_tx, mut notify_rx) = tokio::sync::watch::channel(0u64);

        status.lock().await.begin_refresh();

        let waiting_status = Arc::clone(&status);
        let mut waiter = tokio::spawn(async move {
            wait_for_refresh_completion(&waiting_status, &mut notify_rx).await
        });

        assert!(
            timeout(Duration::from_millis(50), &mut waiter)
                .await
                .is_err(),
            "idle supervisor must remain waiting while refresh is running"
        );

        status.lock().await.finish_refresh(
            status::RefreshOutcome::Succeeded,
            Some("test completion".into()),
        );

        assert_eq!(
            timeout(Duration::from_secs(2), &mut waiter)
                .await
                .expect("idle supervisor did not resume after refresh finished")
                .expect("idle supervisor wait task panicked"),
            RefreshWaitResult::RefreshFinished
        );
    }

    #[tokio::test]
    async fn manual_refresh_notification_interrupts_idle_wait_without_cancelling_refresh() {
        let io_stats: crate::io_stats::SharedIoStats = Default::default();
        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(io_stats)));
        let (notify_tx, mut notify_rx) = tokio::sync::watch::channel(0u64);

        status.lock().await.begin_refresh();

        let waiting_status = Arc::clone(&status);
        let waiter = tokio::spawn(async move {
            wait_for_refresh_completion(&waiting_status, &mut notify_rx).await
        });

        notify_tx.send_modify(|generation| *generation += 1);

        assert_eq!(
            timeout(Duration::from_secs(1), waiter)
                .await
                .expect("manual notification did not interrupt idle wait")
                .expect("idle supervisor wait task panicked"),
            RefreshWaitResult::ManualRefreshRequested
        );

        let guard = status.lock().await;
        assert!(
            guard
                .refresh
                .as_ref()
                .is_some_and(|refresh| matches!(refresh.outcome, status::RefreshOutcome::Running)),
            "manual notification must not cancel the active refresh"
        );
    }
}

#[cfg(test)]
mod auto_refresh_retry_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn no_previous_attempt_is_not_eligible() {
        assert!(!auto_refresh_retry_eligible(
            None,
            Instant::now(),
            Duration::from_secs(60),
        ));
    }

    #[test]
    fn master_unavailable_is_suppressed_before_interval() {
        let now = Instant::now();
        let record = AutoRefreshRetryRecord::MasterUnavailable {
            failed_at: now - Duration::from_secs(59),
        };

        assert!(!auto_refresh_retry_eligible(
            Some(&record),
            now,
            Duration::from_secs(60),
        ));
    }

    #[test]
    fn master_unavailable_is_eligible_after_interval() {
        let now = Instant::now();
        let record = AutoRefreshRetryRecord::MasterUnavailable {
            failed_at: now - Duration::from_secs(60),
        };

        assert!(auto_refresh_retry_eligible(
            Some(&record),
            now,
            Duration::from_secs(60),
        ));
    }

    #[test]
    fn failed_auto_refresh_is_eligible_after_interval() {
        let now = Instant::now();
        let record = AutoRefreshRetryRecord::AutoRefreshFailed {
            failed_at: now - Duration::from_secs(60),
        };

        assert!(auto_refresh_retry_eligible(
            Some(&record),
            now,
            Duration::from_secs(60),
        ));
    }

    #[test]
    fn successful_auto_refresh_is_never_eligible_again() {
        let now = Instant::now();
        let record = AutoRefreshRetryRecord::AutoRefreshSucceeded;

        assert!(!auto_refresh_retry_eligible(
            Some(&record),
            now + Duration::from_secs(86_400),
            Duration::from_secs(60),
        ));
    }

    #[test]
    fn periodic_success_allows_auto_refresh_after_a_later_outage() {
        let master_id = "master";
        let retry_interval = Duration::from_secs(60);
        let first_outage = Instant::now();
        let mut state = AutoRefreshRetryState::default();

        // First outage establishes the initial retry window.
        record_master_unavailable_if_unset(&mut state, master_id, first_outage);
        let first_retry_time = first_outage + retry_interval;
        assert!(auto_refresh_retry_eligible(
            state.records.get(master_id),
            first_retry_time,
            retry_interval,
        ));

        // A successful auto-refresh suppresses further automatic retries.
        record_auto_refresh_succeeded(&mut state, master_id);
        assert!(!auto_refresh_retry_eligible(
            state.records.get(master_id),
            first_retry_time + Duration::from_secs(86_400),
            retry_interval,
        ));

        // A successful periodic refresh clears that suppression.
        clear_auto_refresh_retry_after_periodic_success(&mut state, master_id);
        assert!(!state.records.contains_key(master_id));
        assert!(!auto_refresh_retry_eligible(
            state.records.get(master_id),
            first_retry_time + Duration::from_secs(86_400),
            retry_interval,
        ));

        // A later outage establishes a fresh retry window.
        let second_outage = first_retry_time + Duration::from_secs(86_400);
        record_master_unavailable_if_unset(&mut state, master_id, second_outage);
        assert!(!auto_refresh_retry_eligible(
            state.records.get(master_id),
            second_outage + retry_interval - Duration::from_secs(1),
            retry_interval,
        ));
        assert!(auto_refresh_retry_eligible(
            state.records.get(master_id),
            second_outage + retry_interval,
            retry_interval,
        ));
    }
}

#[cfg(test)]
mod maintenance_dispatcher_tests {
    use super::*;
    use crate::config::PlaybackGateConfig;
    #[test]
    fn reload_what_if_command_accepts_default_config_path() {
        let default_path = Path::new("/etc/jpc/config.yaml");

        assert_eq!(
            parse_reload_what_if_command("reload what-if", default_path),
            Some(default_path.to_path_buf())
        );
        assert_eq!(
            parse_reload_what_if_command("reload what-if   ", default_path),
            Some(default_path.to_path_buf())
        );
    }

    #[test]
    fn reload_what_if_command_accepts_separated_custom_path() {
        let default_path = Path::new("/etc/jpc/config.yaml");

        assert_eq!(
            parse_reload_what_if_command("reload what-if /tmp/test.yaml", default_path),
            Some(std::path::PathBuf::from("/tmp/test.yaml"))
        );
        assert_eq!(
            parse_reload_what_if_command("reload what-if\t/tmp/test.yaml", default_path),
            Some(std::path::PathBuf::from("/tmp/test.yaml"))
        );
    }

    #[test]
    fn reload_what_if_command_rejects_missing_word_boundary() {
        let default_path = Path::new("/etc/jpc/config.yaml");

        assert_eq!(
            parse_reload_what_if_command("reload what-iffoo", default_path),
            None
        );
        assert_eq!(
            parse_reload_what_if_command("reload what-iffoo /tmp/test.yaml", default_path),
            None
        );
    }

    #[test]
    fn reload_what_if_command_rejects_unrelated_commands() {
        let default_path = Path::new("/etc/jpc/config.yaml");

        assert_eq!(
            parse_reload_what_if_command("reload full", default_path),
            None
        );
        assert_eq!(parse_reload_what_if_command("reload", default_path), None);
    }

    #[test]
    fn cache_reconcile_command_is_separate_from_reload_force() {
        assert_eq!(
            parse_cache_reconcile_command("cache reconcile"),
            Some(false)
        );
        assert_eq!(
            parse_cache_reconcile_command("cache reconcile force"),
            Some(true)
        );
        assert_eq!(parse_cache_reconcile_command("reload full force"), None);
        assert_eq!(parse_cache_reconcile_command("cache reconcile now"), None);
    }

    #[test]
    fn refresh_outcome_succeeds_without_failures() {
        assert!(matches!(
            determine_refresh_outcome(&[]),
            status::RefreshOutcome::Succeeded
        ));
    }

    #[test]
    fn refresh_outcome_is_partial_failure_when_failures_exist() {
        let failures = vec!["Reflection 'movies': snapshot fallback failed".to_string()];

        assert!(matches!(
            determine_refresh_outcome(&failures),
            status::RefreshOutcome::PartialFailure
        ));
    }

    #[test]
    fn cache_reconciliation_errors_make_refresh_partial_failure() {
        let reconciliation_errors = vec![
            "Cache reconciliation failed for 'cache_ssd': permission denied".to_string(),
            "Cache population failed for 'cache_ssd': I/O error".to_string(),
        ];

        let mut refresh_failures = Vec::new();

        append_reconciliation_errors(&mut refresh_failures, &reconciliation_errors);

        assert_eq!(refresh_failures, reconciliation_errors);
        assert!(matches!(
            determine_refresh_outcome(&refresh_failures),
            status::RefreshOutcome::PartialFailure
        ));
    }
    #[test]
    fn empty_cache_reconciliation_errors_preserve_refresh_success() {
        let mut refresh_failures = Vec::new();

        append_reconciliation_errors(&mut refresh_failures, &[]);

        assert!(matches!(
            determine_refresh_outcome(&refresh_failures),
            status::RefreshOutcome::Succeeded
        ));
    }

    #[tokio::test]
    async fn dispatcher_aggregates_priority_across_runtime_views() {
        use crate::app::{Application, CacheSelection};
        use crate::config::{
            CacheConfig, CacheLimits, Config, JellyfinConfig, LibrarySnapshotConfig, MasterConfig,
            MasterType, PathMapping, RefreshConfig, ViewConfig,
        };
        use crate::jellyfin::{MediaItem, MediaLibrary, MediaType};
        use crate::selection::SelectedMedia;
        use std::sync::{Arc, Mutex};

        let temp = tempfile::tempdir().unwrap();
        let master_dir = temp.path().join("master");
        let cache_dir = temp.path().join("cache");
        std::fs::create_dir_all(&master_dir).unwrap();
        std::fs::create_dir_all(cache_dir.join("test_master")).unwrap();

        std::fs::write(master_dir.join("low.mkv"), b"low-content").unwrap();
        std::fs::write(master_dir.join("high.mkv"), b"high-content").unwrap();

        let low_cache = cache_dir.join("test_master/media/low.mkv");
        let high_cache = cache_dir.join("test_master/media/high.mkv");
        std::fs::create_dir_all(cache_dir.join("test_master/media")).unwrap();
        std::fs::write(&low_cache, b"low-content").unwrap();
        std::fs::write(&high_cache, b"high-content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".into(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".into(),
                api_key: "test".into(),
                user_id: "test-user".into(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".into(),
                local: master_dir.to_string_lossy().into_owned(),
            }],
        };

        let shared_cache = CacheConfig {
            id: "shared".into(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: Some(CacheLimits {
                maximum_size: Some("20B".into()),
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

        let primary_cache = CacheConfig {
            id: "primary".into(),
            path: temp.path().join("primary").to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let low_view = ViewConfig {
            id: "low-view".into(),
            mount: temp.path().join("mount-low").to_string_lossy().into_owned(),
            master: "test_master".into(),
            cache: "primary".into(),
            access: None,
            namespace: Default::default(),
            cache_tiers: Some(vec!["primary".into(), "shared".into()]),
            selection_from: None,
            limits: None,
            uid: 1000,
            gid: 1000,
            playback_gate: PlaybackGateConfig::default(),
            rules: vec![],
        };

        let high_view = ViewConfig {
            id: "high-view".into(),
            mount: temp
                .path()
                .join("mount-high")
                .to_string_lossy()
                .into_owned(),
            master: "test_master".into(),
            cache: "primary".into(),
            access: None,
            namespace: Default::default(),
            cache_tiers: Some(vec!["primary".into(), "shared".into()]),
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
            masters: vec![master.clone()],
            caches: vec![primary_cache, shared_cache],
            views: vec![low_view, high_view],
            reflections: Vec::new(),
            refresh: RefreshConfig {
                read_trigger: crate::config::ReadTrigger::Disabled,
                playback_episode_refresh_threshold: 0,
                jellyfin_library_scan: Default::default(),
                interval: "1h".into(),
                lockout: "1m".into(),
                read_delay: "0s".into(),
                read_completion_threshold: "0".into(),
            },
            library_snapshots: LibrarySnapshotConfig::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
            share_cached_files_across_views: false,
            cache_order: None,
        };

        let item = |id: &str, name: &str, path: &str, size| MediaItem {
            id: id.into(),
            item_type: MediaType::Movie,
            name: name.into(),
            path: path.into(),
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
                item("low", "Low", "/media/low.mkv", 11),
                item("high", "High", "/media/high.mkv", 12),
            ],
            next_up: vec![],
            currently_watching: Vec::new(),
        };

        let master_libraries = HashMap::from([("test_master".into(), library.clone())]);

        let mut low_app =
            Application::new(&config, "low-view", library.clone(), &master_libraries).unwrap();
        let mut high_app =
            Application::new(&config, "high-view", library.clone(), &master_libraries).unwrap();

        low_app.rebuild_cache_selections(vec![CacheSelection {
            view_id: "low-view".into(),
            master_id: "test_master".into(),
            selected: vec![SelectedMedia {
                item_id: "low".into(),
                path: "/media/low.mkv".into(),
                item_type: MediaType::Movie,
                priority: 10,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["low-view".into()],
            }],
        }]);

        high_app.rebuild_cache_selections(vec![CacheSelection {
            view_id: "high-view".into(),
            master_id: "test_master".into(),
            selected: vec![SelectedMedia {
                item_id: "high".into(),
                path: "/media/high.mkv".into(),
                item_type: MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["high-view".into()],
            }],
        }]);

        let (low_tx, _) = tokio::sync::watch::channel(None);
        let (high_tx, _) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        let low_fs = filesystem::ViewFilesystem::new_with_cache_stores(
            &master,
            low_app.cache_store.clone(),
            low_app.cache_stores.clone(),
            &low_app.selected,
            filesystem::ViewFilesystemOptions {
                read_refresh_tx: low_tx,
                read_completion_threshold: 0,
                io_stats: io_stats.clone(),
                uid: 1000,
                gid: 1000,
            },
        );
        let high_fs = filesystem::ViewFilesystem::new_with_cache_stores(
            &master,
            high_app.cache_store.clone(),
            high_app.cache_stores.clone(),
            &high_app.selected,
            filesystem::ViewFilesystemOptions {
                read_refresh_tx: high_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );

        let runtime_views = vec![
            runtime::RuntimeView::new(low_app, low_fs),
            runtime::RuntimeView::new(high_app, high_fs),
        ];

        handle_maintain_cache(&config, &runtime_views);

        assert!(
            !low_cache.exists(),
            "dispatcher must evict the lower-priority file across views"
        );
        assert!(
            high_cache.is_file(),
            "dispatcher must preserve the higher-priority file across views"
        );
    }

    #[tokio::test]
    async fn refresh_population_is_independent_of_runtime_view_order() {
        async fn run(reverse_views: bool) -> bool {
            use crate::app::Application;
            use crate::config::{
                CacheConfig, CachePlacementPolicy, Config, JellyfinConfig, LibrarySnapshotConfig,
                MasterConfig, MasterType, PathMapping, RefreshConfig, ViewConfig,
            };
            use crate::jellyfin::{MediaItem, MediaLibrary, MediaType};
            use crate::selection::SelectedMedia;
            use std::collections::HashMap;
            use std::sync::{Arc, Mutex};

            let temp = tempfile::tempdir().unwrap();
            let master_dir = temp.path().join("master");
            let cache_a_dir = temp.path().join("cache_a");
            let cache_b_dir = temp.path().join("cache_b");

            std::fs::create_dir_all(&master_dir).unwrap();
            std::fs::create_dir_all(&cache_a_dir).unwrap();
            std::fs::create_dir_all(&cache_b_dir).unwrap();

            std::fs::write(master_dir.join("movie.mkv"), b"movie-content").unwrap();

            let cache_a_file = cache_a_dir.join("test_master/media/movie.mkv");
            let cache_b_file = cache_b_dir.join("test_master/media/movie.mkv");

            // Start with the file already present in cache A.
            std::fs::create_dir_all(cache_a_file.parent().unwrap()).unwrap();
            std::fs::write(&cache_a_file, b"movie-content").unwrap();

            let master = MasterConfig {
                exclude: Vec::new(),
                availability: Default::default(),
                id: "test_master".into(),
                master_type: MasterType::Jellyfin,
                jellyfin: JellyfinConfig {
                    url: "http://127.0.0.1:1".into(),
                    api_key: "test".into(),
                    user_id: "test-user".into(),
                    request_timeout: None,
                },
                path_mappings: vec![PathMapping {
                    jellyfin: "/media".into(),
                    local: master_dir.to_string_lossy().into_owned(),
                }],
            };

            let cache = |id: &str, path: &std::path::Path| CacheConfig {
                id: id.into(),
                path: path.to_string_lossy().into_owned(),
                limits: None,
                placement: CachePlacementPolicy::Fallback,
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            };

            let view_a_first = ViewConfig {
                id: "view_a_first".into(),
                mount: temp.path().join("mount_a").to_string_lossy().into_owned(),
                master: "test_master".into(),
                cache: "cache_a".into(),
                access: None,
                namespace: Default::default(),
                cache_tiers: Some(vec!["cache_a".into(), "cache_b".into()]),
                selection_from: None,
                limits: None,
                uid: 1000,
                gid: 1000,
                playback_gate: PlaybackGateConfig::default(),
                rules: vec![],
            };

            let view_b_first = ViewConfig {
                id: "view_b_first".into(),
                mount: temp.path().join("mount_b").to_string_lossy().into_owned(),
                master: "test_master".into(),
                cache: "cache_b".into(),
                access: None,
                namespace: Default::default(),
                cache_tiers: Some(vec!["cache_b".into(), "cache_a".into()]),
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
                masters: vec![master.clone()],
                caches: vec![
                    cache("cache_a", &cache_a_dir),
                    cache("cache_b", &cache_b_dir),
                ],
                views: vec![view_a_first.clone(), view_b_first.clone()],
                reflections: Vec::new(),
                refresh: RefreshConfig {
                    read_trigger: crate::config::ReadTrigger::Disabled,
                    playback_episode_refresh_threshold: 0,
                    jellyfin_library_scan: Default::default(),
                    interval: "1h".into(),
                    lockout: "1m".into(),
                    read_delay: "0s".into(),
                    read_completion_threshold: "0".into(),
                },
                library_snapshots: LibrarySnapshotConfig::default(),
                library_retry: Default::default(),
                metrics: Default::default(),
                share_cached_files_across_views: false,
                cache_order: None,
            };

            let item = MediaItem {
                id: "movie".into(),
                item_type: MediaType::Movie,
                name: "Movie".into(),
                path: "/media/movie.mkv".into(),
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
            };

            let library = MediaLibrary {
                items: vec![item],
                next_up: vec![],
                currently_watching: Vec::new(),
            };

            let master_libraries = HashMap::from([("test_master".into(), library.clone())]);

            let mut app_a =
                Application::new(&config, "view_a_first", library.clone(), &master_libraries)
                    .unwrap();

            let mut app_b =
                Application::new(&config, "view_b_first", library.clone(), &master_libraries)
                    .unwrap();

            let selected = SelectedMedia {
                item_id: "movie".into(),
                path: "/media/movie.mkv".into(),
                item_type: MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".into()],
            };

            app_a.selected = vec![selected.clone()];
            app_b.selected = vec![selected];

            let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

            let (tx_a, _) = tokio::sync::watch::channel(None);
            let (tx_b, _) = tokio::sync::watch::channel(None);

            let fs_a = filesystem::ViewFilesystem::new_with_cache_stores(
                &master,
                app_a.cache_store.clone(),
                app_a.cache_stores.clone(),
                &app_a.selected,
                filesystem::ViewFilesystemOptions {
                    read_refresh_tx: tx_a,
                    read_completion_threshold: 0,
                    io_stats: io_stats.clone(),
                    uid: 1000,
                    gid: 1000,
                },
            );

            let fs_b = filesystem::ViewFilesystem::new_with_cache_stores(
                &master,
                app_b.cache_store.clone(),
                app_b.cache_stores.clone(),
                &app_b.selected,
                filesystem::ViewFilesystemOptions {
                    read_refresh_tx: tx_b,
                    read_completion_threshold: 0,
                    io_stats: io_stats.clone(),
                    uid: 1000,
                    gid: 1000,
                },
            );

            let view_a = runtime::RuntimeView::new(app_a, fs_a);

            let view_b = runtime::RuntimeView::new(app_b, fs_b);

            let runtime_views = if reverse_views {
                vec![view_b, view_a]
            } else {
                vec![view_a, view_b]
            };

            let shutdown_requested = AtomicBool::new(false);

            reconcile_and_populate_caches(
                &config,
                &runtime_views,
                &std::collections::HashSet::new(),
                &std::collections::HashSet::new(),
                &io_stats,
                &shutdown_requested,
            );

            cache_b_file.is_file()
        }

        let cache_b_with_a_first = run(false).await;
        let cache_b_with_b_first = run(true).await;

        assert_eq!(
            cache_b_with_a_first, cache_b_with_b_first,
            "refresh results must not change when runtime-view order is reversed"
        );
    }

    #[cfg(test)]
    mod reflection_reconciliation_tests {
        use super::*;

        fn reflection(
            id: &str,
            mount: &str,
            master: &str,
            root: &str,
            subpaths: &[&str],
        ) -> config::ReflectionConfig {
            config::ReflectionConfig {
                id: id.to_string(),
                mount: mount.to_string(),
                master: master.to_string(),
                root: root.to_string(),
                access: None,
                subpaths: subpaths.iter().map(|s| s.to_string()).collect(),
                staging_cache: None,
            }
        }

        #[test]
        fn classifies_removed_changed_and_unchanged_reflections() {
            let unchanged = reflection("unchanged", "/mnt/a", "master1", "/media", &["Movies"]);
            let changed = reflection("changed", "/mnt/b", "master1", "/media", &["Movies"]);
            let removed = reflection("removed", "/mnt/c", "master1", "/media", &[]);

            let active = [
                (&unchanged, config::AccessPolicy::default()),
                (&changed, config::AccessPolicy::default()),
                (&removed, config::AccessPolicy::default()),
            ];
            let configured = vec![
                unchanged.clone(),
                reflection("changed", "/mnt/new", "master1", "/media", &["Movies"]),
                reflection("added", "/mnt/d", "master1", "/media", &[]),
            ];
            let global_access = config::AccessPolicy::default();

            let (removed_ids, changed_ids) =
                reflection_reconciliation_ids(&active, &configured, &global_access);

            assert_eq!(removed_ids, ["removed".to_string()].into_iter().collect());
            assert_eq!(changed_ids, ["changed".to_string()].into_iter().collect());
        }
        #[test]
        fn detects_changes_to_each_mount_affecting_field() {
            let original = reflection("test", "/mnt/original", "master1", "/media", &["Movies"]);

            let variants = [
                reflection("test", "/mnt/changed", "master1", "/media", &["Movies"]),
                reflection("test", "/mnt/original", "master2", "/media", &["Movies"]),
                reflection("test", "/mnt/original", "master1", "/videos", &["Movies"]),
                reflection("test", "/mnt/original", "master1", "/media", &["TV"]),
            ];

            for changed in variants {
                let active = [(&original, config::AccessPolicy::default())];
                let configured = vec![changed];
                let global_access = config::AccessPolicy::default();

                let (removed_ids, changed_ids) =
                    reflection_reconciliation_ids(&active, &configured, &global_access);

                assert!(removed_ids.is_empty());
                assert_eq!(changed_ids, ["test".to_string()].into_iter().collect());
            }
        }
        #[test]
        fn detects_staging_cache_addition_change_and_removal() {
            for (active_cache, configured_cache) in [
                (None, Some("stage-a")),
                (Some("stage-a"), Some("stage-b")),
                (Some("stage-a"), None),
            ] {
                let mut original = reflection("test", "/mnt/test", "master1", "/media", &[]);
                original.staging_cache = active_cache.map(str::to_string);

                let mut configured_reflection = original.clone();
                configured_reflection.staging_cache = configured_cache.map(str::to_string);

                let active = [(&original, config::AccessPolicy::default())];
                let configured = vec![configured_reflection];

                let (removed, changed) = reflection_reconciliation_ids(
                    &active,
                    &configured,
                    &config::AccessPolicy::default(),
                );

                assert!(removed.is_empty());
                assert_eq!(
                    changed,
                    ["test".to_string()].into_iter().collect(),
                    "staging-cache association change must trigger reflection reconciliation"
                );
            }
        }

        #[test]
        fn same_id_staging_path_replacement_relinks_existing_reflection() {
            use std::sync::Arc;

            let master_dir = tempfile::tempdir().unwrap();
            let first_staging_dir = tempfile::tempdir().unwrap();
            let replacement_staging_dir = tempfile::tempdir().unwrap();

            let make_config = |staging_path: &std::path::Path| {
                let refresh: config::RefreshConfig = serde_yaml::from_str("{}").unwrap();

                config::Config {
                    masters: Vec::new(),
                    caches: vec![config::CacheConfig {
                        id: "reflection-stage".to_string(),
                        path: staging_path.to_string_lossy().into_owned(),
                        limits: None,
                        placement: Default::default(),
                        allow_duplicates: true,
                        max_reconciliation_deletion_percentage: Default::default(),
                        role: config::CacheRole::Staging,
                        staging: Some(config::StagingConfig::default()),
                    }],
                    cache_order: None,
                    views: Vec::new(),
                    refresh,
                    access: Default::default(),
                    availability: Default::default(),
                    reflections: vec![config::ReflectionConfig {
                        id: "reflection".to_string(),
                        mount: "/tmp/reflection-test".to_string(),
                        master: "master".to_string(),
                        root: "/media".to_string(),
                        access: None,
                        subpaths: Vec::new(),
                        staging_cache: Some("reflection-stage".to_string()),
                    }],
                    share_cached_files_across_views: false,
                    library_snapshots: Default::default(),
                    library_retry: Default::default(),
                    metrics: Default::default(),
                }
            };

            let registry = staging::StagingRegistry::new_for_test();

            let first_config = make_config(first_staging_dir.path());
            registry.apply_config(&first_config).unwrap();
            let original_cache = registry.get("reflection-stage").unwrap();

            let master = config::MasterConfig {
                exclude: Vec::new(),
                availability: Default::default(),
                id: "master".to_string(),
                master_type: config::MasterType::Jellyfin,
                jellyfin: config::JellyfinConfig {
                    url: "http://example".to_string(),
                    api_key: "test".to_string(),
                    user_id: "test-user".to_string(),
                    request_timeout: None,
                },
                path_mappings: vec![config::PathMapping {
                    jellyfin: "/media".to_string(),
                    local: master_dir.path().to_string_lossy().into_owned(),
                }],
            };

            let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
            let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

            let filesystem = filesystem::ViewFilesystem::new_with_optional_cache_stores(
                &master,
                None,
                Vec::new(),
                &[],
                filesystem::ViewFilesystemOptions {
                    read_refresh_tx,
                    read_completion_threshold: 0,
                    io_stats,
                    uid: 1000,
                    gid: 1000,
                },
            );
            filesystem.set_staging(Some(Arc::clone(&original_cache)));

            let mut runtime_reflections = vec![RuntimeReflection {
                config: first_config.reflections[0].clone(),
                filesystem,
                active_entries: Vec::new(),
                active_structure: Vec::new(),
            }];

            let replacement_config = make_config(replacement_staging_dir.path());
            registry.apply_config(&replacement_config).unwrap();
            let replacement_cache = registry.get("reflection-stage").unwrap();

            assert!(
                !Arc::ptr_eq(&original_cache, &replacement_cache),
                "changing a staging cache path must create a replacement cache object"
            );

            let errors = relink_reflection_staging_caches(
                &mut runtime_reflections,
                &std::collections::HashSet::new(),
                &registry,
            );

            assert!(errors.is_empty(), "relinking should succeed: {errors:?}");

            let attached_cache = runtime_reflections[0]
                .filesystem
                .staging_cache_for_test()
                .expect("existing reflection should retain a staging-cache attachment");

            assert!(
                Arc::ptr_eq(&attached_cache, &replacement_cache),
                "existing reflection must attach the replacement cache object"
            );
            assert!(
                !Arc::ptr_eq(&attached_cache, &original_cache),
                "existing reflection must not retain the old cache object"
            );
        }

        #[test]
        fn detects_effective_access_changes_but_preserves_explicit_overrides() {
            let defaulted = reflection("defaulted", "/mnt/a", "master1", "/media", &[]);
            let overridden = reflection("overridden", "/mnt/b", "master1", "/media", &[]);

            // Simulate reflections currently mounted with the previous global policy.
            let previous_access = config::AccessPolicy::Preset(config::AccessPreset::Owner);
            let active = [
                (&defaulted, previous_access.clone()),
                (
                    &overridden,
                    config::AccessPolicy::Preset(config::AccessPreset::All),
                ),
            ];

            // The defaulted reflection inherits the new global policy.
            // The overridden reflection explicitly retains All.
            let mut configured_override = overridden.clone();
            configured_override.access =
                Some(config::AccessPolicy::Preset(config::AccessPreset::All));

            let configured = vec![defaulted.clone(), configured_override.clone()];
            let global_access = config::AccessPolicy::default();

            let (removed, changed) =
                reflection_reconciliation_ids(&active, &configured, &global_access);

            assert!(removed.is_empty());
            assert_eq!(changed, ["defaulted".to_string()].into_iter().collect());

            // Changing the explicit override must also trigger reconciliation.
            configured_override.access = Some(previous_access);
            let configured = vec![defaulted.clone(), configured_override];

            let (_, changed) = reflection_reconciliation_ids(&active, &configured, &global_access);

            assert_eq!(
                changed,
                ["defaulted".to_string(), "overridden".to_string()]
                    .into_iter()
                    .collect()
            );
        }
    }
}

#[cfg(test)]
mod status_socket_regression_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    #[test]
    fn private_status_socket_directory_is_created_with_mode_0700() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private-status");
        prepare_private_status_socket_directory(&path).unwrap();

        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), effective_uid());
        assert_eq!(metadata.mode() & 0o777, 0o700);
    }

    #[test]
    fn private_status_socket_directory_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("private-status");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(prepare_private_status_socket_directory(&link).is_err());
    }

    #[tokio::test]
    async fn second_bind_does_not_unlink_an_active_status_socket() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("status.sock");
        let (listener, guard) = bind_status_socket(&socket_path).await.unwrap();
        let before = std::fs::symlink_metadata(&socket_path).unwrap();

        let error = match bind_status_socket(&socket_path).await {
            Ok((listener, guard)) => {
                drop(listener);
                drop(guard);
                panic!("second bind unexpectedly succeeded");
            }
            Err(error) => error,
        };
        let after = std::fs::symlink_metadata(&socket_path).unwrap();

        assert!(error.contains("already served by another process"));
        assert_eq!(before.dev(), after.dev());
        assert_eq!(before.ino(), after.ino());

        drop(listener);
        drop(guard);
    }

    #[test]
    fn pid_file_creation_does_not_overwrite_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jpc.pid");
        std::fs::write(&path, "another process\n").unwrap();

        assert!(create_pid_file(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "another process\n");
    }

    #[test]
    fn pid_file_guard_removes_its_file_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jpc.pid");

        let guard = create_pid_file(&path).unwrap();
        assert!(path.is_file());
        drop(guard);

        assert!(!path.exists());
    }

    #[tokio::test]
    async fn bind_does_not_remove_an_existing_non_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("status.sock");
        std::fs::write(&socket_path, "keep this file").unwrap();

        assert!(bind_status_socket(&socket_path).await.is_err());
        assert_eq!(
            std::fs::read_to_string(&socket_path).unwrap(),
            "keep this file"
        );
    }

    #[test]
    fn pid_file_guard_removes_only_the_file_it_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jpc.pid");
        let moved_path = dir.path().join("original.pid");

        let guard = create_pid_file(&path).unwrap();
        assert!(path.is_file());

        std::fs::rename(&path, &moved_path).unwrap();
        std::fs::write(&path, "replacement\n").unwrap();
        drop(guard);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement\n");
        assert!(moved_path.is_file());
    }

    #[tokio::test]
    async fn bind_replaces_a_stale_status_socket() {
        use std::os::unix::fs::FileTypeExt;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("status.sock");

        let stale = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        drop(stale);

        let (listener, guard) = bind_status_socket(&socket_path).await.unwrap();
        assert!(
            std::fs::symlink_metadata(&socket_path)
                .unwrap()
                .file_type()
                .is_socket()
        );

        drop(listener);
        drop(guard);
        assert!(!socket_path.exists());
    }

    fn pending_refresh(master_ids: &[&str]) -> PendingPlaybackRefresh {
        master_ids
            .iter()
            .map(|id| (id.to_string(), ["episode".to_string()].into()))
            .collect()
    }

    #[tokio::test]
    async fn playback_episode_refresh_drops_requests_no_longer_needed() {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let mut pending = pending_refresh(&["master-a", "master-b"]);
        let mut retry_deadline = None;

        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |master_id, _| master_id == "master-b",
        )
        .await;

        match refresh_rx.try_recv() {
            Ok(RefreshRequest::PlaybackEpisodeThreshold { master_ids }) => {
                assert_eq!(master_ids, vec!["master-b"]);
            }
            _ => panic!("expected a refresh for master-b only"),
        }

        refresh_state.lock().await.active_since = None;
        pending = pending_refresh(&["master-a"]);
        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |_, _| false,
        )
        .await;

        assert!(pending.is_empty());
        assert!(retry_deadline.is_none());
        assert!(refresh_state.lock().await.active_since.is_none());
        assert!(refresh_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn playback_episode_refresh_success_clears_pending_and_marks_active() {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let mut pending = pending_refresh(&["master-a"]);
        let mut retry_deadline = None;

        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |_, _| true,
        )
        .await;

        assert!(pending.is_empty());
        assert!(retry_deadline.is_none());
        assert!(refresh_state.lock().await.active_since.is_some());
        match refresh_rx.recv().await {
            Some(RefreshRequest::PlaybackEpisodeThreshold { master_ids }) => {
                assert_eq!(master_ids, vec!["master-a"]);
            }
            _ => panic!("unexpected refresh request"),
        }
    }

    #[tokio::test]
    async fn playback_episode_refresh_full_queue_retains_pending_and_retries() {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        refresh_tx.try_send(RefreshRequest::MaintainCache).unwrap();

        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let mut pending = pending_refresh(&["master-a"]);
        let mut retry_deadline = None;

        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |_, _| true,
        )
        .await;

        assert_eq!(pending, pending_refresh(&["master-a"]));
        let deadline = retry_deadline.expect("full queue should schedule a retry");
        assert!(deadline > tokio::time::Instant::now());
        assert!(refresh_state.lock().await.active_since.is_none());
        assert!(matches!(
            refresh_rx.recv().await,
            Some(RefreshRequest::MaintainCache)
        ));
    }

    #[tokio::test]
    async fn playback_episode_refresh_active_refresh_retains_pending_and_retries() {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: Some(std::time::Instant::now()),
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let mut pending = pending_refresh(&["master-a"]);
        let mut retry_deadline = None;

        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |_, _| true,
        )
        .await;

        assert_eq!(pending, pending_refresh(&["master-a"]));
        let deadline = retry_deadline.expect("active refresh should schedule a retry");
        assert!(deadline > tokio::time::Instant::now());
        assert!(refresh_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn playback_episode_refresh_lockout_retains_pending_until_retry() {
        let (refresh_tx, mut refresh_rx) = mpsc::channel(1);
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: Some(std::time::Instant::now()),
            lockout: Duration::from_secs(30),
            next_scheduled_refresh: None,
        }));
        let mut pending = pending_refresh(&["master-a"]);
        let mut retry_deadline = None;

        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |_, _| true,
        )
        .await;

        assert_eq!(pending, pending_refresh(&["master-a"]));
        let deadline = retry_deadline.expect("active lockout should schedule a retry");
        assert!(deadline > tokio::time::Instant::now());
        assert!(refresh_state.lock().await.active_since.is_none());
        assert!(refresh_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn playback_episode_refresh_closed_queue_clears_pending() {
        let (refresh_tx, refresh_rx) = mpsc::channel(1);
        drop(refresh_rx);

        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let mut pending = pending_refresh(&["master-a"]);
        let mut retry_deadline = None;

        try_queue_playback_episode_refresh(
            &mut pending,
            &mut retry_deadline,
            &refresh_state,
            &refresh_tx,
            |_, _| true,
        )
        .await;

        assert!(pending.is_empty());
        assert!(retry_deadline.is_none());
        assert!(refresh_state.lock().await.active_since.is_none());
    }

    #[tokio::test]
    async fn availability_status_empty_response_has_real_newline() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("status.sock");

        let io_stats: crate::io_stats::SharedIoStats = Default::default();
        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(io_stats)));
        let (refresh_tx, _refresh_rx) = mpsc::channel(1);
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let availability = Arc::new(master_availability::MasterAvailabilityManager::new(
            config::AvailabilityConfig::default(),
        ));

        let (listener, socket_guard) = bind_status_socket(&socket_path).await.unwrap();
        let provider = Arc::new(metrics::StatusSnapshotProvider::new_with_cache_stats_ttl(
            status,
            HashMap::new(),
            Arc::clone(&availability),
            std::time::Duration::from_secs(5),
        ));
        let (manual_refresh_notify_tx, _manual_refresh_notify_rx) =
            tokio::sync::watch::channel::<u64>(0);
        let server = tokio::spawn(run_status_server(
            listener,
            StatusServerContext {
                provider,
                socket_path: socket_path.clone(),
                config_path: Arc::new(std::path::PathBuf::from("config.yaml")),
                refresh_tx,
                manual_refresh_notify_tx,
                refresh_state,
                availability,
                log_control: None,
            },
        ));

        let mut stream = {
            let mut connected = None;
            for _ in 0..100 {
                match UnixStream::connect(&socket_path).await {
                    Ok(stream) => {
                        connected = Some(stream);
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
            connected.expect("status socket did not become available")
        };

        stream.write_all(b"availability status\n").await.unwrap();

        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        server.abort();
        let _ = server.await;
        drop(socket_guard);

        assert_eq!(response, b"no masters registered\n");
        assert!(!response.windows(2).any(|window| window == b"\n"));
    }

    #[test]
    fn refresh_schedule_status_reports_enabled_schedule_in_utc() {
        let deadline = std::time::SystemTime::now() + Duration::from_secs(2 * 3600 + 15 * 60 + 30);
        let state = RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: Some(deadline),
        };

        let status = refresh_schedule_status(&state);

        assert_eq!(status["automatic_refresh_enabled"], true);
        assert_eq!(
            status["next_scheduled_refresh_utc"],
            format!("{:.0}", jiff::Timestamp::try_from(deadline).unwrap())
        );
        assert_eq!(status["next_scheduled_refresh_in"], "2h 15m");
    }

    #[test]
    fn refresh_schedule_status_reports_disabled_schedule_as_null() {
        let state = RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        };

        let status = refresh_schedule_status(&state);

        assert_eq!(status["automatic_refresh_enabled"], false);
        assert!(status["next_scheduled_refresh_utc"].is_null());
        assert!(status["next_scheduled_refresh_in"].is_null());
    }

    #[test]
    fn custom_status_socket_parent_warning_does_not_change_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        let socket_path = directory.path().join("status.sock");

        assert!(!status_socket_parent_is_private(&socket_path).unwrap());

        let metadata = std::fs::metadata(directory.path()).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o755);
    }

    #[cfg(test)]
    mod master_namespace_resolution_tests {
        use super::*;
        use crate::config::{JellyfinConfig, MasterConfig, MasterType, PathMapping};

        fn test_master(root: &Path) -> MasterConfig {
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
        fn fresh_master_scan_persists_snapshot() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("master");
            std::fs::create_dir_all(root.join("Movies")).unwrap();
            std::fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

            let master = test_master(&root);
            let snapshot_dir = temp.path().join("snapshots");

            // Test scanning and persistence independently of mount validation.
            let snapshot = namespace_snapshot::scan(&master).unwrap();
            namespace_snapshot::save_master(&snapshot_dir, &master, &snapshot).unwrap();

            assert!(
                snapshot
                    .entries
                    .iter()
                    .any(|entry| { entry.path == "/media/Movies/movie.mkv" })
            );

            let loaded = namespace_snapshot::load_master(&snapshot_dir, &master).unwrap();
            assert_eq!(loaded.entries, snapshot.entries);
        }

        #[test]
        fn failed_master_scan_falls_back_to_saved_snapshot() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("master");
            std::fs::create_dir_all(root.join("Movies")).unwrap();
            std::fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

            let master = test_master(&root);
            let snapshot_dir = temp.path().join("snapshots");
            let saved = namespace_snapshot::scan(&master).unwrap();
            namespace_snapshot::save_master(&snapshot_dir, &master, &saved).unwrap();

            // Force mapping validation to fail by making the root unavailable.
            std::fs::remove_dir_all(&root).unwrap();

            let registry = status::new_namespace_scan_registry();
            let loaded =
                resolve_master_namespace_snapshot(&master, true, &snapshot_dir, &registry).unwrap();

            assert_eq!(loaded.entries, saved.entries);
        }

        #[test]
        fn saved_snapshot_restores_filesystem_namespace_when_master_is_unavailable() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("master");
            std::fs::create_dir_all(root.join("Movies")).unwrap();
            std::fs::write(root.join("Movies/movie.mkv"), b"movie").unwrap();

            let master = test_master(&root);
            let snapshot_dir = temp.path().join("snapshots");
            let saved = namespace_snapshot::scan(&master).unwrap();
            namespace_snapshot::save_master(&snapshot_dir, &master, &saved).unwrap();

            // Remove the master root to simulate its unavailability.
            std::fs::remove_dir_all(&root).unwrap();

            let cache_root = temp.path().join("cache");
            std::fs::create_dir_all(&cache_root).unwrap();
            let cache = crate::cache::CacheStore::new(&crate::config::CacheConfig {
                id: "test_cache".to_string(),
                path: cache_root.to_string_lossy().into_owned(),
                limits: None,
                placement: Default::default(),
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            });

            let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
            let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));
            let filesystem = filesystem::ViewFilesystem::new(
                &master,
                cache,
                &[],
                read_refresh_tx,
                u64::MAX,
                io_stats,
            );

            load_saved_master_namespace(&filesystem, &master, true, &snapshot_dir).unwrap();

            assert!(
                load_saved_master_namespace(&filesystem, &master, true, &snapshot_dir,).is_ok()
            );
        }

        #[test]
        fn failed_scan_without_snapshot_returns_error() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("missing-master");
            let master = test_master(&root);

            let registry = status::new_namespace_scan_registry();
            let error = resolve_master_namespace_snapshot(
                &master,
                false,
                &temp.path().join("snapshots"),
                &registry,
            )
            .unwrap_err();

            assert!(error.contains("Master scan failed and snapshots are disabled"));
        }
    }

    #[test]
    fn pid_file_creation_removes_a_stale_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jpc.pid");

        std::fs::write(&path, format!("{}\n", libc::pid_t::MAX)).unwrap();

        let guard = create_pid_file(&path).unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );

        drop(guard);
        assert!(!path.exists());
    }

    #[test]
    fn pid_file_creation_preserves_a_file_for_a_running_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jpc.pid");

        std::fs::write(&path, format!("{}\n", std::process::id())).unwrap();

        assert!(create_pid_file(&path).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
    }
    #[test]
    fn retry_records_for_removed_masters_are_pruned() {
        let mut state = AutoRefreshRetryState::default();
        state.records.insert(
            "retained".to_string(),
            AutoRefreshRetryRecord::AutoRefreshSucceeded,
        );
        state.records.insert(
            "removed".to_string(),
            AutoRefreshRetryRecord::MasterUnavailable {
                failed_at: std::time::Instant::now(),
            },
        );

        let retained_token = Arc::new(());
        state
            .in_progress
            .insert("retained".to_string(), Arc::clone(&retained_token));
        state
            .in_progress
            .insert("removed".to_string(), Arc::new(()));

        let configured_master_ids = HashSet::from(["retained".to_string()]);

        prune_auto_refresh_retry_records(&mut state, &configured_master_ids);

        assert!(state.records.contains_key("retained"));
        assert!(!state.records.contains_key("removed"));
        assert!(
            state
                .in_progress
                .get("retained")
                .is_some_and(|token| Arc::ptr_eq(token, &retained_token))
        );
        assert!(!state.in_progress.contains_key("removed"));
    }

    #[test]
    fn repeated_master_unavailable_does_not_reset_retry_window() {
        let master_id = "master";
        let first_failure = std::time::Instant::now();
        let repeated_failure = first_failure + Duration::from_secs(30);
        let retry_interval = Duration::from_secs(60);
        let mut state = AutoRefreshRetryState::default();

        record_master_unavailable_if_unset(&mut state, master_id, first_failure);
        record_master_unavailable_if_unset(&mut state, master_id, repeated_failure);

        let Some(AutoRefreshRetryRecord::MasterUnavailable { failed_at }) =
            state.records.get(master_id)
        else {
            panic!("expected a master-unavailable retry record");
        };

        assert_eq!(*failed_at, first_failure);
        assert!(auto_refresh_retry_eligible(
            state.records.get(master_id),
            first_failure + retry_interval,
            retry_interval,
        ));
    }

    #[test]
    fn stale_auto_refresh_completion_does_not_remove_new_request() {
        let mut state = AutoRefreshRetryState::default();
        let old_token = Arc::new(());
        let new_token = Arc::new(());

        state
            .in_progress
            .insert("master".to_string(), Arc::clone(&new_token));

        assert!(!remove_auto_refresh_in_progress(
            &mut state, "master", &old_token,
        ));
        assert!(
            state
                .in_progress
                .get("master")
                .is_some_and(|token| Arc::ptr_eq(token, &new_token))
        );

        assert!(remove_auto_refresh_in_progress(
            &mut state, "master", &new_token,
        ));
        assert!(!state.in_progress.contains_key("master"));
    }

    #[test]
    fn periodic_success_clears_master_unavailable_record() {
        let mut state = AutoRefreshRetryState::default();
        state.records.insert(
            "master".to_string(),
            AutoRefreshRetryRecord::MasterUnavailable {
                failed_at: std::time::Instant::now(),
            },
        );

        clear_auto_refresh_retry_after_periodic_success(&mut state, "master");

        assert!(!state.records.contains_key("master"));
    }

    #[test]
    fn periodic_success_clears_auto_refresh_failed_record() {
        let mut state = AutoRefreshRetryState::default();
        state.records.insert(
            "master".to_string(),
            AutoRefreshRetryRecord::AutoRefreshFailed {
                failed_at: std::time::Instant::now(),
            },
        );

        clear_auto_refresh_retry_after_periodic_success(&mut state, "master");

        assert!(!state.records.contains_key("master"));
    }

    #[test]
    fn periodic_success_clears_auto_refresh_succeeded_record() {
        let mut state = AutoRefreshRetryState::default();
        state.records.insert(
            "master".to_string(),
            AutoRefreshRetryRecord::AutoRefreshSucceeded,
        );

        clear_auto_refresh_retry_after_periodic_success(&mut state, "master");

        assert!(!state.records.contains_key("master"));
    }
}

#[cfg(test)]
mod duration_helper_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn format_duration_handles_seconds_and_minutes() {
        assert_eq!(format_duration(Duration::ZERO), "0s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
        assert_eq!(format_duration(Duration::from_secs(60)), "1m 0s");
        assert_eq!(format_duration(Duration::from_secs(3599)), "59m 59s");
    }

    #[test]
    fn format_duration_handles_hours_and_discards_seconds() {
        assert_eq!(format_duration(Duration::from_secs(3600)), "1h 0m");
        assert_eq!(format_duration(Duration::from_secs(3661)), "1h 1m");
        assert_eq!(format_duration(Duration::from_secs(90061)), "25h 1m");
    }

    #[test]
    fn scheduled_refresh_system_time_returns_none_for_zero_interval() {
        assert!(scheduled_refresh_system_time(Duration::ZERO).is_none());
    }

    #[test]
    fn scheduled_refresh_system_time_adds_requested_interval() {
        let interval = Duration::from_secs(300);
        let before = SystemTime::now();

        let deadline = scheduled_refresh_system_time(interval).unwrap();

        let after = SystemTime::now();
        assert!(deadline.duration_since(before).unwrap() >= interval);
        assert!(deadline.duration_since(after).unwrap() <= interval);
    }
}

#[cfg(test)]
mod auto_refresh_deactivation_integration_tests {
    use super::*;
    use crate::config::{
        ActivationTrigger, AvailabilityConfig, CommandSpec, DeactivationTrigger, JellyfinConfig,
        LibraryRetryConfig, LibrarySnapshotConfig, LifecycleCommandConfig,
        MasterAvailabilityConfig, MasterConfig, MasterType, PathMapping, ReadinessConfig,
    };
    use crate::master_availability::MasterAvailabilityManager;
    use crate::status::{MasterStatus, SnapshotDatasetStatus};
    use std::time::Duration;

    #[derive(Clone, Copy)]
    enum DeactivationMode {
        AfterOperation,
        Idle,
        Both,
    }

    async fn run_lifecycle_case(
        version: &str,
        credentials: &serde_json::Value,
        refresh_should_fail: bool,
        mode: DeactivationMode,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let temporary = tempfile::tempdir()?;
        let ready_path = temporary.path().join("master-ready");
        let snapshot_path = temporary.path().join("snapshots");
        let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("tests/jellyfin/.data"));
        let mut api_key = credentials["api_key"]
            .as_str()
            .ok_or("API key missing")?
            .to_owned();
        if refresh_should_fail {
            api_key.push_str("-invalid");
        }

        let mut deactivation = Vec::new();
        if matches!(
            mode,
            DeactivationMode::AfterOperation | DeactivationMode::Both
        ) {
            deactivation.push(DeactivationTrigger::AfterOperation);
        }
        if matches!(mode, DeactivationMode::Idle | DeactivationMode::Both) {
            deactivation.push(DeactivationTrigger::Idle);
        }
        let idle_delay = matches!(mode, DeactivationMode::Idle).then(|| "10ms".to_owned());
        let command = |program: &str, args: Vec<String>| CommandSpec {
            program: program.to_owned(),
            args,
        };
        let lifecycle =
            |program: &str, args: Vec<String>, idle_delay: Option<String>| LifecycleCommandConfig {
                command: command(program, args),
                timeout: "2s".into(),
                automatic: crate::config::AutomaticCommandPolicy::WhenTriggered,
                manual: crate::config::ManualCommandPolicy::Disabled,
                idle_delay,
                ..Default::default()
            };
        let availability = MasterAvailabilityConfig {
            enabled: true,
            activation: vec![ActivationTrigger::BeforeOperation],
            deactivation,
            wake: Some(lifecycle(
                "/bin/mkdir",
                vec![ready_path.display().to_string()],
                None,
            )),
            shutdown: Some(lifecycle(
                "/bin/rmdir",
                vec![ready_path.display().to_string()],
                idle_delay,
            )),
        };
        let master = MasterConfig {
            id: "auto-refresh-live".into(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: credentials["url"].as_str().ok_or("URL missing")?.to_owned(),
                api_key,
                user_id: credentials["user_id"]
                    .as_str()
                    .ok_or("user ID missing")?
                    .to_owned(),
                request_timeout: Some("15s".into()),
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".into(),
                local: data_dir.join("media").display().to_string(),
            }],
            exclude: Vec::new(),
            availability: availability.clone(),
        };
        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "5ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(command(
                    "/usr/bin/test",
                    vec!["-e".into(), ready_path.display().to_string()],
                )),
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "2s".into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        manager.register_master("auto-refresh-live", availability, vec![ready_path.clone()]);
        manager
            .ensure_online_and_acquire_lease("auto-refresh-live", false)
            .await?;

        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(Arc::new(
            std::sync::Mutex::new(io_stats::IoStats::default()),
        ))));
        status.lock().await.masters.push(MasterStatus {
            id: "auto-refresh-live".into(),
            library_source: "live".into(),
            library_snapshot_saved_at: None,
            availability_state: "available".into(),
            manual_offline: false,
            orchestrator_started: true,
            last_transition_at: None,
            last_detected_online: Some(true),
            last_detected_at: None,
            idle_seconds: None,
            idle_deactivations: 0,
            jellyfin_library_snapshot: SnapshotDatasetStatus::new(None),
            master_metadata_snapshot: SnapshotDatasetStatus::new(None),
            jellyfin_library_scan: status::JellyfinLibraryScanStatus::default(),
            media_info_repair: status::MediaInfoRepairStatus::default(),
            jellyfin_followup_tasks: Vec::new(),
        });

        let snapshot_config = LibrarySnapshotConfig {
            enabled: true,
            path: snapshot_path.display().to_string(),
            refresh_interval: "5m".into(),
        };
        let retry_config = LibraryRetryConfig {
            initial_delay: "10ms".into(),
            max_delay: "10ms".into(),
            multiplier: 2.0,
            max_attempts: 1,
            timeout: "15s".into(),
        };
        let retry_interval = snapshot_config
            .refresh_interval_duration()
            .map_err(std::io::Error::other)?;
        let retry_state = Arc::new(std::sync::Mutex::new(AutoRefreshRetryState::default()));
        // This feature is failure recovery, not an initial refresh. Model a
        // previously confirmed offline master whose retry interval has elapsed.
        record_master_unavailable_if_unset(
            &mut retry_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            &master.id,
            std::time::Instant::now() - retry_interval,
        );
        assert!(auto_refresh_retry_eligible(
            retry_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .records
                .get(&master.id),
            std::time::Instant::now(),
            retry_interval,
        ));
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let (refresh_tx, mut refresh_rx) = mpsc::channel(2);
        let (reflection_refresh_tx, _reflection_refresh_rx) = mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let callback = make_auto_refresh_callback(
            &master,
            &snapshot_config,
            &retry_config,
            &config::JellyfinLibraryScanConfig::default(),
            true,
            request_tx,
            Arc::clone(&retry_state),
        )
        .ok_or("automatic refresh callback was not configured")?;
        callback(Some(staging::MasterLeaseGuard::new(
            Arc::clone(&manager),
            tokio::runtime::Handle::current(),
            master.id.clone(),
        )));

        let worker = tokio::spawn(run_auto_refresh_task(
            request_rx,
            refresh_tx,
            AutoRefreshTaskContext {
                reflection_refresh_tx,
                availability_manager: Arc::clone(&manager),
                task_lockout_manager: Arc::new(task_lockout::TaskLockoutManager::default()),
                availability_enabled: true,
                status: Arc::clone(&status),
            },
            Arc::clone(&retry_state),
            shutdown_rx,
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        let outcome = loop {
            let state = status.lock().await;
            let outcome = state
                .masters
                .iter()
                .find(|item| item.id == master.id)
                .and_then(|item| item.jellyfin_library_snapshot.last_attempt_outcome.clone());
            drop(state);
            if outcome.as_deref().is_some_and(|value| value != "running") {
                break outcome.unwrap();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "automatic refresh did not finish"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        if refresh_should_fail {
            assert_eq!(outcome, "failed", "invalid API key should fail refresh");
            let state = status.lock().await;
            let master_status = state
                .masters
                .iter()
                .find(|item| item.id == master.id)
                .unwrap();
            assert_eq!(
                master_status
                    .master_metadata_snapshot
                    .last_attempt_outcome
                    .as_deref(),
                Some("skipped")
            );
            assert!(
                refresh_rx.try_recv().is_err(),
                "failed refresh must not queue a snapshot"
            );
        } else {
            assert_eq!(
                outcome, "success",
                "valid Jellyfin refresh should save snapshots"
            );
            let state = status.lock().await;
            let master_status = state
                .masters
                .iter()
                .find(|item| item.id == master.id)
                .unwrap();
            assert_eq!(
                master_status
                    .master_metadata_snapshot
                    .last_attempt_outcome
                    .as_deref(),
                Some("success"),
                "the local fixture inventory must also be snapshotted"
            );
            drop(state);
            let refresh = tokio::time::timeout(Duration::from_secs(2), refresh_rx.recv())
                .await?
                .ok_or("successful refresh did not enqueue its snapshot")?;
            assert_eq!(refresh.master_id, master.id);
        }
        let lease_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while manager.active_leases(&master.id).await? != 0 {
            assert!(
                tokio::time::Instant::now() < lease_deadline,
                "automatic refresh did not release its master lease"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let (deactivation_result, deactivation_worker) = match mode {
            DeactivationMode::AfterOperation | DeactivationMode::Both => {
                let worker_manager = Arc::clone(&manager);
                let task = tokio::spawn(async move {
                    worker_manager.wait_for_after_operation_notification().await;
                    worker_manager.deactivate_after_operation_masters().await
                });
                (None, Some(task))
            }
            DeactivationMode::Idle => {
                tokio::time::sleep(Duration::from_millis(30)).await;
                (Some(manager.deactivate_idle_masters().await), None)
            }
        };

        if let Some(task) = deactivation_worker {
            let results = tokio::time::timeout(Duration::from_secs(3), task).await??;
            assert_eq!(
                results.len(),
                1,
                "final lease release should request one shutdown"
            );
            assert!(results[0].1.is_ok(), "shutdown failed: {:?}", results[0].1);
        }
        if let Some(results) = deactivation_result {
            assert_eq!(results.len(), 1, "idle delay should permit one shutdown");
            assert!(results[0].1.is_ok(), "shutdown failed: {:?}", results[0].1);
        }
        assert!(!ready_path.exists(), "master shutdown command did not run");
        let statuses = manager.statuses().await;
        assert_eq!(statuses[0].idle_deactivations, 1);

        shutdown_tx.send(true)?;
        tokio::time::timeout(Duration::from_secs(2), worker).await??;
        eprintln!(
            "  auto-refresh {} / {:?} / deactivation: PASS ({version})",
            if refresh_should_fail {
                "failure"
            } else {
                "success"
            },
            match mode {
                DeactivationMode::AfterOperation => "after-operation",
                DeactivationMode::Idle => "idle",
                DeactivationMode::Both => "both",
            }
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires a provisioned live Jellyfin integration-test server"]
    async fn live_jellyfin_auto_refresh_deactivation_lifecycle()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("tests/jellyfin/.data"));
        let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions =
            crate::jellyfin_test_support::selected_versions(selected_version.as_deref())?;

        for version in versions {
            let credentials: serde_json::Value = serde_json::from_slice(&std::fs::read(
                data_dir.join(format!("credentials-{version}.json")),
            )?)?;
            for (fail, mode) in [
                (false, DeactivationMode::AfterOperation),
                (true, DeactivationMode::AfterOperation),
                (false, DeactivationMode::Idle),
                (false, DeactivationMode::Both),
            ] {
                run_lifecycle_case(&version, &credentials, fail, mode).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod live_playback_episode_refresh_integration_tests {
    use super::*;
    use crate::config::{
        ActivationTrigger, AvailabilityConfig, FilesystemReadinessConfig, JellyfinConfig,
        LibraryRetryConfig, MasterAvailabilityConfig, MasterConfig, MasterType, PathMapping,
        ReadinessConfig, RefreshConfig,
    };
    use crate::jellyfin::MediaType;
    use crate::master_availability::MasterAvailabilityManager;
    use crate::playback_gate::{Admission, LivePlaybackPollerHarness};
    use crate::selection::{
        MediaLibraryIndex, SelectedMedia, ViewSelection, consecutive_selected_episodes,
    };
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires provisioned Jellyfin fixtures and live integration-test server"]
    async fn live_playback_episode_threshold_triggers_all_master_refresh()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("tests/jellyfin/.data"));

        let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions =
            crate::jellyfin_test_support::selected_versions(selected_version.as_deref())?;

        for version in versions {
            eprintln!("Testing live playback episode refresh against Jellyfin {version}");

            let credentials: serde_json::Value = serde_json::from_slice(&std::fs::read(
                data_dir.join(format!("credentials-{version}.json")),
            )?)?;

            let base = credentials["url"]
                .as_str()
                .ok_or("credential URL missing")?;
            let api_key = credentials["api_key"].as_str().ok_or("API key missing")?;
            let user_id = credentials["user_id"].as_str().ok_or("user ID missing")?;
            let username = credentials["username"].as_str().ok_or("username missing")?;
            let password = credentials["password"].as_str().ok_or("password missing")?;

            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()?;

            let client_header = concat!(
                "MediaBrowser Client=\"JPC Integration Tests\", ",
                "Device=\"Local Test\", DeviceId=\"jpc-integration-tests\", ",
                "Version=\"0.1.0\""
            );

            let auth: serde_json::Value = client
                .post(format!("{base}/Users/AuthenticateByName"))
                .header("Authorization", client_header)
                .json(&serde_json::json!({
                    "Username": username,
                    "Pw": password
                }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;

            let user_token = auth["AccessToken"].as_str().ok_or("AccessToken missing")?;

            let items: serde_json::Value = client
                .get(format!("{base}/Items"))
                .header("Authorization", format!("MediaBrowser Token=\"{api_key}\""))
                .query(&[
                    ("UserId", user_id),
                    ("Recursive", "true"),
                    ("IncludeItemTypes", "Episode"),
                    (
                        "Fields",
                        "Path,MediaSources,SeriesId,SeriesName,ParentIndexNumber,IndexNumber",
                    ),
                    ("Limit", "100"),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;

            let episode_items = items["Items"]
                .as_array()
                .ok_or("Jellyfin episode Items array missing")?;

            let find_episode = |suffix: &str| {
                episode_items.iter().find(|item| {
                    item["Path"]
                        .as_str()
                        .is_some_and(|path| path.ends_with(suffix))
                })
            };

            let episode_one =
                find_episode("JPC Test Series S01E01.mp4").ok_or("JPC test episode E01 missing")?;

            let episode_two =
                find_episode("JPC Test Series S01E02.mp4").ok_or("JPC test episode E02 missing")?;

            let episode_id = episode_two["Id"]
                .as_str()
                .ok_or("E02 item ID missing")?
                .to_owned();

            let episode_path = episode_two["Path"]
                .as_str()
                .ok_or("E02 path missing")?
                .to_owned();

            let source_id = episode_two["MediaSources"][0]["Id"]
                .as_str()
                .ok_or("E02 media source ID missing")?
                .to_owned();

            let episode_one_id = episode_one["Id"].as_str().ok_or("E01 item ID missing")?;

            let play_session_id = format!(
                "jpc-episode-refresh-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );

            let report = |endpoint: &'static str, paused: bool| {
                let client = client.clone();
                let url = format!("{base}{endpoint}");
                let authorization = format!("{client_header}, Token=\"{user_token}\"");
                let item_id = episode_id.clone();
                let source_id = source_id.clone();
                let play_session_id = play_session_id.clone();

                async move {
                    client
                        .post(url)
                        .header("Authorization", authorization)
                        .json(&serde_json::json!({
                            "ItemId": item_id,
                            "MediaSourceId": source_id,
                            "PlaySessionId": play_session_id,
                            "PlayMethod": "DirectPlay",
                            "CanSeek": true,
                            "IsPaused": paused,
                            "IsMuted": false,
                            "PositionTicks": 10_000_000
                        }))
                        .send()
                        .await?
                        .error_for_status()?;

                    Ok::<(), reqwest::Error>(())
                }
            };

            let jellyfin_config = JellyfinConfig {
                url: base.to_owned(),
                api_key: api_key.to_owned(),
                user_id: user_id.to_owned(),
                request_timeout: Some("15s".into()),
            };

            let trigger_master_id = "live-episode-threshold";
            let second_master_id = "live-episode-threshold-second";

            let master_availability = MasterAvailabilityConfig {
                enabled: true,
                activation: vec![
                    ActivationTrigger::PlaybackMatch,
                    ActivationTrigger::EpisodeRefreshThreshold,
                ],
                ..Default::default()
            };

            let make_master = |id: &str| MasterConfig {
                id: id.to_owned(),
                master_type: MasterType::Jellyfin,
                jellyfin: jellyfin_config.clone(),
                path_mappings: vec![PathMapping {
                    jellyfin: "/media".into(),
                    local: data_dir.join("media").display().to_string(),
                }],
                exclude: Vec::new(),
                availability: master_availability.clone(),
            };

            let trigger_master = make_master(trigger_master_id);
            let second_master = make_master(second_master_id);

            let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
                enabled: true,
                readiness: ReadinessConfig {
                    filesystem: FilesystemReadinessConfig {
                        enabled: false,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            }));

            manager.register_master(trigger_master_id, master_availability.clone(), Vec::new());
            manager.register_master(second_master_id, master_availability, Vec::new());

            // Load the actual Jellyfin inventory and build the same indexed
            // episode selection used by the production threshold calculation.
            let library_api = crate::jellyfin::JellyfinApi::new(&jellyfin_config)?;
            let library = library_api.load_library().await?;

            let selected: Vec<SelectedMedia> = library
                .items
                .iter()
                .filter(|item| matches!(item.item_type, MediaType::Episode))
                .map(|item| SelectedMedia {
                    item_id: item.id.clone(),
                    path: item.path.clone(),
                    item_type: item.item_type.clone(),
                    priority: 100,
                    rule_order: 0,
                    item_order: 0,
                    selected_by: vec!["live-episode-refresh-test".into()],
                })
                .collect();

            let library_index = MediaLibraryIndex::new(&library);
            let views = [ViewSelection {
                library: &library,
                index: &library_index,
                selected: &selected,
            }];

            let remaining_e01 = consecutive_selected_episodes(&views, episode_one_id);
            let remaining_e02 = consecutive_selected_episodes(&views, &episode_id);

            assert_eq!(
                remaining_e01,
                Some(2),
                "E01 should have two selected episodes remaining"
            );
            assert_eq!(
                remaining_e02,
                Some(1),
                "E02 should have one selected episode remaining"
            );

            let threshold = 1usize;
            assert!(
                !playback_episode_refresh_threshold_reached(remaining_e01, threshold),
                "E01 must remain above the refresh threshold"
            );
            assert!(
                playback_episode_refresh_threshold_reached(remaining_e02, threshold),
                "E02 must reach the refresh threshold"
            );
            assert!(
                !playback_episode_refresh_threshold_reached(None, threshold),
                "unknown episode history must not trigger refresh"
            );
            assert!(
                !playback_episode_refresh_threshold_reached(Some(1), 0),
                "a zero threshold must disable episode refresh"
            );

            // Start the real background /Sessions poller. Queue one exact
            // reflection path and one deliberately incorrect path.
            let session_api = crate::jellyfin::JellyfinApi::new(&jellyfin_config)?;
            let episode_refresh_api = crate::jellyfin::JellyfinApi::new(&jellyfin_config)?;

            let mut harness = LivePlaybackPollerHarness::start(
                trigger_master_id,
                session_api,
                episode_refresh_api,
                Arc::clone(&manager),
                Duration::from_secs(45),
                Duration::from_millis(200),
            );

            let (exact_admission, mut exact_receiver) = harness.defer_reflection_read_with_result(
                trigger_master_id,
                std::path::Path::new(&episode_path),
            );

            let exact_waiter = match exact_admission {
                Admission::Queued(id) => id,
                _ => {
                    panic!("expected exact reflection read to queue; got non-queued admission")
                }
            };

            let wrong_path = format!("{episode_path}.wrong");
            let (wrong_admission, mut wrong_receiver) = harness.defer_reflection_read_with_result(
                trigger_master_id,
                std::path::Path::new(&wrong_path),
            );

            let wrong_waiter = match wrong_admission {
                Admission::Queued(id) => id,
                _ => {
                    panic!("expected wrong-path reflection read to queue; got non-queued admission")
                }
            };

            report("/Sessions/Playing", true).await?;

            assert!(
                tokio::time::timeout(Duration::from_millis(1500), &mut exact_receiver)
                    .await
                    .is_err(),
                "paused playback must not release the exact reflection read"
            );

            assert!(
                tokio::time::timeout(Duration::from_millis(200), &mut wrong_receiver)
                    .await
                    .is_err(),
                "wrong-path reflection read must remain pending"
            );

            report("/Sessions/Playing/Progress", false).await?;

            let resolved = tokio::time::timeout(Duration::from_secs(12), &mut exact_receiver)
                .await
                .expect("matching active playback did not release deferred read")
                .expect("deferred-read result channel closed");

            let (lease, _, _) =
                resolved.unwrap_or_else(|error| panic!("matching playback read failed: {error}"));
            drop(lease);

            let observation = harness
                .next_observation(Duration::from_secs(12))
                .await
                .expect("episode playback observation was not emitted");

            assert_eq!(observation.master_id, trigger_master_id);
            assert!(
                observation.item_ids.iter().any(|id| id == &episode_id),
                "poller observation did not contain the playing E02 item"
            );

            assert!(
                tokio::time::timeout(Duration::from_millis(200), &mut wrong_receiver)
                    .await
                    .is_err(),
                "wrong-path reflection read must not be released by E02 playback"
            );

            harness.cancel_waiter(wrong_waiter);
            drop(wrong_receiver);
            let _ = exact_waiter;

            // Derive the refresh decision from the item actually observed by
            // the background poller, not from a fabricated playback event.
            let observed_episode_id = observation
                .item_ids
                .iter()
                .find(|id| *id == &episode_id)
                .expect("observed episode ID missing");

            let observed_remaining = consecutive_selected_episodes(&views, observed_episode_id);

            assert!(
                playback_episode_refresh_threshold_reached(observed_remaining, threshold),
                "observed episode did not qualify for threshold refresh"
            );

            report("/Sessions/Playing/Stopped", false).await?;

            // Run the real manual refresh handler. It loads every configured
            // master, rather than using a mock refresh callback.
            let config = Config {
                masters: vec![trigger_master, second_master],
                caches: Vec::new(),
                cache_order: None,
                views: Vec::new(),
                refresh: RefreshConfig {
                    playback_episode_refresh_threshold: threshold as u32,
                    ..Default::default()
                },
                access: crate::config::AccessPolicy::default(),
                availability: AvailabilityConfig {
                    enabled: true,
                    readiness: ReadinessConfig {
                        filesystem: FilesystemReadinessConfig {
                            enabled: false,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
                reflections: Vec::new(),
                share_cached_files_across_views: false,
                library_snapshots: crate::config::LibrarySnapshotConfig::default(),
                library_retry: LibraryRetryConfig {
                    initial_delay: "10ms".into(),
                    max_delay: "10ms".into(),
                    multiplier: 2.0,
                    max_attempts: 1,
                    timeout: "15s".into(),
                },
                metrics: crate::config::MetricsConfig::default(),
            };

            let refresh_state = Arc::new(Mutex::new(RefreshState {
                active_since: None,
                last_completed: None,
                lockout: Duration::ZERO,
                next_scheduled_refresh: None,
            }));

            let io_stats = Arc::new(std::sync::Mutex::new(io_stats::IoStats::default()));

            let status = Arc::new(Mutex::new(status::RuntimeStatus::new(Arc::clone(
                &io_stats,
            ))));

            let shutdown_requested = Arc::new(AtomicBool::new(false));
            let episode_threshold_master_ids = vec![trigger_master_id.to_owned()];

            let mut runtime_views: Vec<runtime::RuntimeView> = Vec::new();
            let mut runtime_reflections: Vec<RuntimeReflection> = Vec::new();

            let refreshed = handle_manual_refresh(
                ManualRefreshContext {
                    config: &config,
                    activation_trigger: config::MasterTrigger::EpisodeRefreshThreshold,
                    refresh_state: &refresh_state,
                    status: &status,
                    io_stats: &io_stats,
                    shutdown_requested: &shutdown_requested,
                    availability_manager: &manager,
                    task_lockout_manager: &Arc::new(task_lockout::TaskLockoutManager::default()),
                    episode_threshold_master_ids: &episode_threshold_master_ids,
                },
                &mut runtime_views,
                &mut runtime_reflections,
                false,
                JellyfinLibraryScanTrigger::Automatic,
            )
            .await;

            assert!(
                refreshed,
                "application-wide refresh failed for one or more masters"
            );

            let status_guard = status.lock().await;
            assert!(
                matches!(
                    status_guard
                        .refresh
                        .as_ref()
                        .map(|refresh| &refresh.outcome),
                    Some(status::RefreshOutcome::Succeeded)
                ),
                "application-wide refresh did not report success"
            );
            drop(status_guard);

            eprintln!(
                "  background poller -> exact E02 match -> threshold -> all-master refresh: PASS ({version})"
            );
        }

        Ok(())
    }
}

#[cfg(test)]
mod jellyfin_task_history_tests {
    use super::*;
    use crate::config::{JellyfinConfig, JellyfinLibraryScanConfig, MasterConfig, MasterType};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn refresh_jellyfin_task_history_times_out_when_scheduled_tasks_stall() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        // Accept the scheduled-task request but never send an HTTP response.
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });

        let master = MasterConfig {
            id: "timeout_test_master".to_string(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: format!("http://{address}"),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: Vec::new(),
            exclude: Vec::new(),
            availability: Default::default(),
        };

        let scan_config = JellyfinLibraryScanConfig {
            enabled: false,
            activation: Vec::new(),
            poll_interval: String::new(),
            timeout: String::new(),
            min_interval: String::new(),
            continue_on_failure: false,
            media_info_repair: Default::default(),
            followup_tasks: Vec::new(),
        };

        let io_stats: crate::io_stats::SharedIoStats = Default::default();
        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(io_stats)));

        let result = tokio::time::timeout(
            Duration::from_secs(6),
            refresh_jellyfin_task_history(&master, &scan_config, &status),
        )
        .await;

        server.abort();

        let error = match result {
            Ok(Err(error)) => error,
            Ok(Ok(())) => panic!("stalled scheduled-task request unexpectedly succeeded"),
            Err(_) => panic!("task-history refresh exceeded the 6-second test guard"),
        };

        assert!(
            error.contains("Timed out after 3s refreshing Jellyfin scheduled-task history."),
            "unexpected timeout error: {error}"
        );
    }
}

#[cfg(test)]
mod manual_offline_and_socket_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    fn command(program: &str, args: &[&str]) -> config::CommandSpec {
        config::CommandSpec {
            program: program.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    /// A master that is ready only once `marker` exists, and whose wake
    /// command waits `delay_seconds` before creating it.
    fn manager_with_master(
        marker: &std::path::Path,
        delay_seconds: u32,
    ) -> (
        Arc<master_availability::MasterAvailabilityManager>,
        config::AvailabilityConfig,
        config::MasterAvailabilityConfig,
    ) {
        let marker = marker.to_string_lossy().into_owned();
        let global = config::AvailabilityConfig {
            enabled: true,
            readiness: config::ReadinessConfig {
                timeout: "1s".into(),
                poll_interval: "10ms".into(),
                filesystem: config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(command("test", &["-f", &marker])),
            },
            ..Default::default()
        };
        let script = format!("sleep {delay_seconds}; touch '{marker}'");
        let master = config::MasterAvailabilityConfig {
            enabled: true,
            wake: Some(config::LifecycleCommandConfig {
                command: command("sh", &["-c", &script]),
                timeout: "20s".into(),
                automatic: config::AutomaticCommandPolicy::WhenTriggered,
                manual: config::ManualCommandPolicy::Enabled,
                verify_command: None,
                idle_delay: None,
            }),
            ..Default::default()
        };
        let manager = Arc::new(master_availability::MasterAvailabilityManager::new(
            global.clone(),
        ));
        manager.register_master("m", master.clone(), Vec::new());
        (manager, global, master)
    }

    async fn send(path: &std::path::Path, request: &str) -> String {
        for _ in 0..100 {
            if let Ok(mut stream) = UnixStream::connect(path).await {
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).await.unwrap();
                return response;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("status socket did not become available");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn status_socket_answers_while_a_master_wake_runs() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("status.sock");
        let (availability, _, _) = manager_with_master(&dir.path().join("ready"), 3);
        let io_stats: crate::io_stats::SharedIoStats = Default::default();
        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(io_stats)));
        let (refresh_tx, _refresh_rx) = mpsc::channel(1);
        let (manual_refresh_notify_tx, _notify_rx) = tokio::sync::watch::channel::<u64>(0);
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let (listener, _socket_guard) = bind_status_socket(&socket_path).await.unwrap();
        let provider = Arc::new(metrics::StatusSnapshotProvider::new_with_cache_stats_ttl(
            status,
            HashMap::new(),
            Arc::clone(&availability),
            Duration::from_secs(5),
        ));
        let server = tokio::spawn(run_status_server(
            listener,
            StatusServerContext {
                provider,
                socket_path: socket_path.clone(),
                config_path: Arc::new(std::path::PathBuf::from("config.yaml")),
                refresh_tx,
                manual_refresh_notify_tx,
                refresh_state,
                availability,
                log_control: None,
            },
        ));

        let wake_path = socket_path.clone();
        let wake = tokio::spawn(async move { send(&wake_path, "master wake m\n").await });
        tokio::time::sleep(Duration::from_millis(300)).await;

        for request in ["status\n", "history\n", "availability status\n", "help\n"] {
            let response =
                tokio::time::timeout(Duration::from_secs(1), send(&socket_path, request))
                    .await
                    .unwrap_or_else(|_| panic!("{request:?} was blocked by the wake"));
            assert!(!response.is_empty());
        }
        assert!(!wake.is_finished());
        assert_eq!(wake.await.unwrap(), "master 'm' is ready\n");
        server.abort();
    }

    #[tokio::test]
    async fn manual_refresh_leaves_an_offline_master_alone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ready");
        let (manager, availability, master_availability) = manager_with_master(&marker, 0);
        manager.set_manual_offline("m").await.unwrap();

        // The server is unreachable, so any attempt to load it would fail.
        let mut master: config::MasterConfig = serde_yaml::from_str(
            "id: m\ntype: jellyfin\njellyfin: {url: 'http://127.0.0.1:1', api_key: k, user_id: u}\n",
        )
        .unwrap();
        master.availability = master_availability;
        let config = Config {
            masters: vec![master],
            caches: Vec::new(),
            cache_order: None,
            views: Vec::new(),
            refresh: Default::default(),
            access: Default::default(),
            availability,
            reflections: Vec::new(),
            share_cached_files_across_views: false,
            library_snapshots: Default::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
        };
        let refresh_state = Arc::new(Mutex::new(RefreshState {
            active_since: None,
            last_completed: None,
            lockout: Duration::ZERO,
            next_scheduled_refresh: None,
        }));
        let io_stats: crate::io_stats::SharedIoStats = Default::default();
        let status = Arc::new(Mutex::new(status::RuntimeStatus::new(Arc::clone(
            &io_stats,
        ))));

        let refreshed = handle_manual_refresh(
            ManualRefreshContext {
                config: &config,
                activation_trigger: config::MasterTrigger::ManualRefresh,
                refresh_state: &refresh_state,
                status: &status,
                io_stats: &io_stats,
                shutdown_requested: &Arc::new(AtomicBool::new(false)),
                availability_manager: &manager,
                task_lockout_manager: &Arc::new(task_lockout::TaskLockoutManager::default()),
                episode_threshold_master_ids: &["m".to_string()],
            },
            &mut [],
            &mut [],
            false,
            JellyfinLibraryScanTrigger::Manual,
        )
        .await;

        assert!(refreshed);
        assert!(!marker.exists(), "refresh ran the wake command");
        assert!(manager.statuses().await[0].manual_offline);
        let status = status.lock().await;
        let refresh = status.refresh.as_ref().unwrap();
        assert!(matches!(refresh.outcome, status::RefreshOutcome::Succeeded));
        assert_eq!(
            refresh.message.as_deref(),
            Some("Master 'm' skipped: manually offline")
        );
    }

    #[tokio::test]
    async fn cache_population_skips_offline_master_without_orchestration() {
        let dir = tempfile::tempdir().unwrap();
        let (manager, _, _) = manager_with_master(&dir.path().join("ready"), 0);
        manager.set_manual_offline("m").await.unwrap();
        let master: config::MasterConfig = serde_yaml::from_str(
            "id: m\ntype: jellyfin\njellyfin: {url: 'http://127.0.0.1:1', api_key: k, user_id: u}\n",
        )
        .unwrap();
        let masters = HashMap::from([("m".to_string(), master)]);

        let (allowed, _leases, errors) =
            acquire_cache_population_leases(false, &masters, ["m".to_string()], &manager).await;

        assert!(allowed.is_empty());
        assert!(errors.is_empty());
    }
}
