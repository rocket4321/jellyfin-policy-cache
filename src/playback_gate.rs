use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

const MAX_PENDING_KEYS_PER_MOUNT: usize = 4;

// Remember recently observed playback items across read-activity windows.
const MAX_EPISODE_REFRESH_ITEM_HISTORY_PER_MASTER: usize = 32;
const EPISODE_REFRESH_ITEM_HISTORY_TTL: std::time::Duration =
    std::time::Duration::from_secs(6 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeferredReadError {
    TimedOut,
    AccessDenied(String),
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for DeferredReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => write!(f, "Timed out waiting for active playback"),
            Self::AccessDenied(message) | Self::Failed(message) => write!(f, "{message}"),
            Self::Cancelled => write!(
                f,
                "Deferred read cancelled because its file handle was released"
            ),
        }
    }
}

impl std::error::Error for DeferredReadError {}

impl From<String> for DeferredReadError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

pub type DeferredReply = Box<
    dyn FnOnce(Result<(Arc<crate::staging::MasterLeaseGuard>, bool, bool), DeferredReadError>)
        + Send
        + 'static,
>;

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct RequestKey {
    master_id: String,
    jellyfin_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlaybackItemObservation {
    pub master_id: String,
    pub item_ids: Vec<String>,
}

struct PendingEntry {
    generation: u64,
    activating: bool,
    waiters: Vec<(u64, DeferredReply)>,
    started_at: Instant,
}

struct MountState {
    closed: bool,
    next_generation: u64,
    pending: HashMap<RequestKey, PendingEntry>,
}

/// One independent admission limit and pending-request table per FUSE mount.
pub struct MountPlaybackGate {
    mount_id: String,
    timeout: Duration,
    coordinator: Weak<PlaybackReadGate>,
    state: Mutex<MountState>,
}

struct PlaybackReadGate {
    configured: AtomicBool,
    armed: AtomicBool,
    timeout: Mutex<Duration>,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    next_waiter: AtomicU64,
    session_poll_apis: Mutex<Arc<Vec<(String, crate::jellyfin::JellyfinApi)>>>,
    episode_refresh_poll_apis: Mutex<Arc<Vec<(String, crate::jellyfin::JellyfinApi)>>>,
    episode_refresh_active_items: Mutex<HashMap<String, HashSet<String>>>,
    episode_refresh_item_history: Mutex<HashMap<String, VecDeque<(String, std::time::Instant)>>>,
    episode_refresh_tx: Mutex<Option<mpsc::UnboundedSender<PlaybackItemObservation>>>,
    session_poll_state: Mutex<SessionPollState>,
    poll_wake: Notify,
    matches_total: AtomicU64,
    timeouts_total: AtomicU64,
    poll_errors_total: AtomicU64,
    mounts: Mutex<HashMap<String, Weak<MountPlaybackGate>>>,
}

static GATE: OnceLock<Arc<PlaybackReadGate>> = OnceLock::new();

struct SessionSnapshot {
    polled_at: Instant,
    active_paths: HashSet<String>,
}

struct SessionPollState {
    activity: HashMap<String, Instant>,
    snapshots: HashMap<String, SessionSnapshot>,
    polling_masters: HashSet<String>,
    idle_timeout: Duration,
    poll_interval: Duration,
}

impl Default for SessionPollState {
    fn default() -> Self {
        Self {
            activity: HashMap::new(),
            snapshots: HashMap::new(),
            polling_masters: HashSet::new(),
            idle_timeout: Duration::from_secs(10),
            poll_interval: Duration::from_secs(5),
        }
    }
}

fn record_relevant_request(state: &mut SessionPollState, master_id: &str) -> bool {
    let was_active = state
        .activity
        .get(master_id)
        .is_some_and(|last_activity| last_activity.elapsed() <= state.idle_timeout);

    state.activity.insert(master_id.to_owned(), Instant::now());

    if !was_active {
        state.snapshots.remove(master_id);
    }

    !was_active
}

fn mark_relevant_request_on(global: &PlaybackReadGate, master_id: &str) {
    let should_wake = {
        let mut state = lock(&global.session_poll_state);
        record_relevant_request(&mut state, master_id)
    };

    if should_wake {
        global.poll_wake.notify_one();
    }
}

pub fn mark_relevant_request(master_id: &str) {
    let global = gate();
    if !global.configured.load(Ordering::Acquire) {
        return;
    }

    let deferred_eligible = lock(&global.session_poll_apis)
        .iter()
        .any(|(id, _)| id == master_id);
    let episode_refresh_eligible = lock(&global.episode_refresh_poll_apis)
        .iter()
        .any(|(id, _)| id == master_id);
    if deferred_eligible || episode_refresh_eligible {
        mark_relevant_request_on(global, master_id);
    }
}

fn has_active_session_in_state(
    state: &SessionPollState,
    master_id: &str,
    jellyfin_path: &Path,
) -> bool {
    let recently_active = state
        .activity
        .get(master_id)
        .is_some_and(|last_activity| last_activity.elapsed() <= state.idle_timeout);
    if !recently_active {
        return false;
    }

    let Some(snapshot) = state.snapshots.get(master_id) else {
        return false;
    };

    snapshot.polled_at.elapsed() <= state.poll_interval.saturating_mul(2)
        && snapshot
            .active_paths
            .contains(&jellyfin_path.to_string_lossy().into_owned())
}

pub fn has_active_session(master_id: &str, jellyfin_path: &Path) -> bool {
    let global = gate();
    let state = lock(&global.session_poll_state);
    has_active_session_in_state(&state, master_id, jellyfin_path)
}

fn active_session_paths(sessions: &[serde_json::Value]) -> HashSet<String> {
    sessions
        .iter()
        .filter_map(|session| {
            let is_playing = session
                .get("PlayState")
                .and_then(|state| state.get("IsPaused"))
                .and_then(serde_json::Value::as_bool)
                == Some(false);
            if !is_playing {
                return None;
            }

            session
                .get("NowPlayingItem")
                .and_then(|item| item.get("Path"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn active_session_item_ids(sessions: &[serde_json::Value]) -> HashSet<String> {
    sessions
        .iter()
        .filter_map(|session| {
            let is_playing = session
                .get("PlayState")
                .and_then(|state| state.get("IsPaused"))
                .and_then(serde_json::Value::as_bool)
                == Some(false);
            if !is_playing {
                return None;
            }

            session
                .get("NowPlayingItem")
                .and_then(|item| item.get("Id"))
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn set_test_active_session(master_id: &str, jellyfin_path: &Path) {
    let global = gate();
    let mut state = lock(&global.session_poll_state);
    state.activity.insert(master_id.to_owned(), Instant::now());
    state.snapshots.insert(
        master_id.to_owned(),
        SessionSnapshot {
            polled_at: Instant::now(),
            active_paths: HashSet::from([jellyfin_path.to_string_lossy().into_owned()]),
        },
    );
}

fn gate() -> &'static Arc<PlaybackReadGate> {
    GATE.get_or_init(|| {
        Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            timeout: Mutex::new(Duration::from_secs(10)),
            runtime: Mutex::new(None),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(SessionPollState::default()),
            session_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        })
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn utc_now() -> String {
    format!("{:.3}", jiff::Timestamp::now())
}

pub enum Admission {
    /// This request has a waiter ID and will be completed asynchronously.
    Queued(u64),
    /// The caller owns the callback again and must continue its ordinary read.
    Bypass(DeferredReply),
    /// The caller owns the callback again and must complete it with an error.
    Closed(DeferredReply),
}

pub fn register_mount(mount_id: &str) -> Arc<MountPlaybackGate> {
    register_mount_on(gate(), mount_id)
}

fn register_mount_on(global: &Arc<PlaybackReadGate>, mount_id: &str) -> Arc<MountPlaybackGate> {
    let timeout = *lock(&global.timeout);
    let mount = Arc::new(MountPlaybackGate {
        mount_id: mount_id.to_owned(),
        timeout,
        coordinator: Arc::downgrade(global),
        state: Mutex::new(MountState {
            closed: false,
            next_generation: 1,
            pending: HashMap::new(),
        }),
    });

    lock(&global.mounts).insert(mount_id.to_owned(), Arc::downgrade(&mount));
    info!(mount_id, "Registered per-mount playback-read gate.");
    mount
}

/// Register a deferred read without blocking the calling FUSE worker.
///
/// Requests for the same master and exact Jellyfin path share one pending key.
/// The limit counts distinct keys, not individual read waiters.
pub fn defer_read(
    mount: &Arc<MountPlaybackGate>,
    master_id: &str,
    jellyfin_path: &Path,
    callback: DeferredReply,
) -> Admission {
    let Some(global) = mount.coordinator.upgrade() else {
        return Admission::Closed(callback);
    };

    defer_read_on(&global, mount, master_id, jellyfin_path, callback)
}

fn defer_read_on(
    global: &Arc<PlaybackReadGate>,
    mount: &Arc<MountPlaybackGate>,
    master_id: &str,
    jellyfin_path: &Path,
    callback: DeferredReply,
) -> Admission {
    if !global.configured.load(Ordering::Acquire) || !global.armed.load(Ordering::Acquire) {
        return Admission::Bypass(callback);
    }

    let Some(runtime) = lock(&global.runtime).clone() else {
        return Admission::Closed(callback);
    };

    let key = RequestKey {
        master_id: master_id.to_owned(),
        jellyfin_path: jellyfin_path.to_string_lossy().into_owned(),
    };
    let waiter_id = global.next_waiter.fetch_add(1, Ordering::Relaxed).max(1);

    let (generation, is_new) = {
        let mut state = lock(&mount.state);

        if state.closed {
            return Admission::Closed(callback);
        }

        if let Some(entry) = state.pending.get_mut(&key) {
            entry.waiters.push((waiter_id, callback));
            (entry.generation, false)
        } else {
            if state.pending.len() >= MAX_PENDING_KEYS_PER_MOUNT {
                return Admission::Bypass(callback);
            }

            let generation = state.next_generation;
            state.next_generation = state.next_generation.wrapping_add(1).max(1);

            state.pending.insert(
                key.clone(),
                PendingEntry {
                    generation,
                    activating: false,
                    waiters: vec![(waiter_id, callback)],
                    started_at: Instant::now(),
                },
            );
            (generation, true)
        }
    };

    if is_new {
        info!(
            mount_id = %mount.mount_id,
            master_id,
            jellyfin_path = %key.jellyfin_path,
            generation,
            "Deferred FUSE read registered with playback gate."
        );

        let mount = Arc::clone(mount);
        runtime.spawn(async move {
            tokio::time::sleep(mount.timeout).await;
            if complete_timeout_request(&mount, &key, generation)
                && let Some(global) = mount.coordinator.upgrade()
            {
                global.timeouts_total.fetch_add(1, Ordering::Relaxed);
            }
        });

        mark_relevant_request_on(global, master_id);
    }

    Admission::Queued(waiter_id)
}

/// Cancel one handle's waiter without cancelling other readers of the same key.
pub fn cancel_waiter(mount: &Arc<MountPlaybackGate>, waiter_id: u64) {
    let mut callback = None;

    {
        let mut state = lock(&mount.state);
        let mut empty_key = None;

        for (key, entry) in &mut state.pending {
            if let Some(index) = entry.waiters.iter().position(|(id, _)| *id == waiter_id) {
                callback = Some(entry.waiters.remove(index).1);
                if entry.waiters.is_empty() {
                    empty_key = Some(key.clone());
                }
                break;
            }
        }

        if let Some(key) = empty_key {
            state.pending.remove(&key);
        }
    }

    if let Some(callback) = callback {
        callback(Err(DeferredReadError::Cancelled));
    }
}

/// Stop admission and complete every pending reply before the mount is unmounted.
pub fn shutdown_mount(mount_id: &str) {
    shutdown_mount_on(gate(), mount_id);
}

fn shutdown_mount_on(global: &PlaybackReadGate, mount_id: &str) {
    let mount = lock(&global.mounts)
        .remove(mount_id)
        .and_then(|weak| weak.upgrade());

    let Some(mount) = mount else {
        return;
    };

    let callbacks = {
        let mut state = lock(&mount.state);
        state.closed = true;

        state
            .pending
            .drain()
            .flat_map(|(_, entry)| entry.waiters.into_iter().map(|(_, callback)| callback))
            .collect::<Vec<_>>()
    };

    for callback in callbacks {
        callback(Err(DeferredReadError::Failed(format!(
            "FUSE mount '{}' is shutting down",
            mount_id
        ))));
    }

    info!(
        mount_id,
        "Playback gate shut down and pending FUSE replies drained."
    );
}

pub fn configure(
    timeout: Duration,
    poll_interval: Duration,
    session_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    episode_refresh_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    episode_refresh_tx: mpsc::UnboundedSender<PlaybackItemObservation>,
    availability_manager: Arc<crate::master_availability::MasterAvailabilityManager>,
    runtime: tokio::runtime::Handle,
) -> Result<(), String> {
    if timeout.is_zero() || timeout > Duration::from_secs(120) {
        return Err(
            "Playback read delay must be greater than zero and no more than 120 seconds".into(),
        );
    }
    if poll_interval.is_zero() || poll_interval > Duration::from_secs(120) {
        return Err(
            "Playback poll interval must be greater than zero and no more than 120 seconds".into(),
        );
    }

    let global = gate();
    if global.configured.swap(true, Ordering::AcqRel) {
        return Err("Playback read gate was configured more than once".into());
    }

    *lock(&global.timeout) = timeout;
    {
        let mut state = lock(&global.session_poll_state);
        state.idle_timeout = timeout;
        state.poll_interval = poll_interval;
        state.activity.clear();
        state.snapshots.clear();
    }
    *lock(&global.runtime) = Some(runtime.clone());
    *lock(&global.session_poll_apis) = Arc::new(session_poll_apis);
    *lock(&global.episode_refresh_poll_apis) = Arc::new(episode_refresh_poll_apis);
    lock(&global.episode_refresh_active_items).clear();
    lock(&global.episode_refresh_item_history).clear();
    *lock(&global.episode_refresh_tx) = Some(episode_refresh_tx);

    let masters = lock(&global.session_poll_apis).len();
    let episode_refresh_masters = lock(&global.episode_refresh_poll_apis).len();
    info!(
        timeout = ?timeout,
        poll_interval = ?poll_interval,
        masters,
        episode_refresh_masters,
        "Jellyfin /Sessions playback coordinator configured."
    );

    runtime.spawn(run_sessions_poller_with_interval(
        Arc::clone(global),
        availability_manager,
        poll_interval,
    ));
    Ok(())
}

/// Replace the API snapshot used by the existing poller after a full reload.
/// In-flight polls retain their previous snapshot.
#[cfg(test)]
fn reload_session_poll_apis_on(
    global: &PlaybackReadGate,
    session_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    episode_refresh_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
) -> Result<(), String> {
    if !global.configured.load(Ordering::Acquire) {
        return Err("Playback read gate has not been configured".into());
    }

    let masters = session_poll_apis.len();
    let episode_refresh_masters = episode_refresh_poll_apis.len();
    *lock(&global.session_poll_apis) = Arc::new(session_poll_apis);
    *lock(&global.episode_refresh_poll_apis) = Arc::new(episode_refresh_poll_apis);
    lock(&global.episode_refresh_active_items).clear();
    lock(&global.episode_refresh_item_history).clear();

    {
        let mut state = lock(&global.session_poll_state);
        state.activity.clear();
        state.snapshots.clear();
    }

    global.poll_wake.notify_one();
    info!(
        masters,
        episode_refresh_masters, "Jellyfin /Sessions poller master configuration reloaded."
    );
    Ok(())
}

/// Replace only the episode-refresh clients after startup mounts are available.
/// Unlike a full reload, this does not reset session polling state.
pub fn replace_episode_refresh_poll_apis(
    episode_refresh_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
) {
    let global = gate();
    debug_assert!(global.configured.load(Ordering::Acquire));
    let episode_refresh_masters = episode_refresh_poll_apis.len();
    *lock(&global.episode_refresh_poll_apis) = Arc::new(episode_refresh_poll_apis);
    lock(&global.episode_refresh_active_items).clear();
    lock(&global.episode_refresh_item_history).clear();
    global.poll_wake.notify_one();
    info!(
        episode_refresh_masters,
        "Playback episode-refresh poller master configuration updated."
    );
}

/// Verify the startup-configured poller exists before a reload applies changes.
pub fn ensure_configured() -> Result<(), String> {
    if gate().configured.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err("Playback read gate has not been configured".into())
    }
}

/// Commit a prepared API snapshot after ensure_configured() succeeded pre-apply.
pub fn replace_session_poll_apis(
    session_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    episode_refresh_poll_apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
) {
    let global = gate();
    debug_assert!(global.configured.load(Ordering::Acquire));
    let masters = session_poll_apis.len();
    let episode_refresh_masters = episode_refresh_poll_apis.len();

    *lock(&global.session_poll_apis) = Arc::new(session_poll_apis);
    *lock(&global.episode_refresh_poll_apis) = Arc::new(episode_refresh_poll_apis);
    lock(&global.episode_refresh_active_items).clear();
    lock(&global.episode_refresh_item_history).clear();

    {
        let mut state = lock(&global.session_poll_state);
        state.activity.clear();
        state.snapshots.clear();
    }

    global.poll_wake.notify_one();
    info!(
        masters,
        episode_refresh_masters, "Jellyfin /Sessions poller master configuration reloaded."
    );
}

pub fn startup_complete() {
    startup_complete_on(gate());
}

fn startup_complete_on(global: &Arc<PlaybackReadGate>) {
    if global.configured.load(Ordering::Acquire) && !global.armed.swap(true, Ordering::AcqRel) {
        info!(
            "Playback-read coordinator armed at startup readiness: {}.",
            utc_now()
        );
    }
}

fn complete_request(
    mount: &MountPlaybackGate,
    key: &RequestKey,
    generation: u64,
    result: Result<(Arc<crate::staging::MasterLeaseGuard>, bool, bool), DeferredReadError>,
) -> bool {
    let callbacks = {
        let mut state = lock(&mount.state);

        let matches = state
            .pending
            .get(key)
            .is_some_and(|entry| entry.generation == generation);

        if !matches {
            return false;
        }

        state
            .pending
            .remove(key)
            .map(|entry| {
                entry
                    .waiters
                    .into_iter()
                    .map(|(_, callback)| callback)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    for callback in callbacks {
        callback(result.clone());
    }
    true
}

/// Complete a gate timeout only while the request is still waiting for
/// a matching playback session. Once activation starts, its readiness
/// timeout governs the operation instead of the original gate timeout.
fn complete_timeout_request(mount: &MountPlaybackGate, key: &RequestKey, generation: u64) -> bool {
    let callbacks = {
        let mut state = lock(&mount.state);

        let Some(entry) = state.pending.get(key) else {
            return false;
        };

        if entry.generation != generation || entry.activating {
            return false;
        }

        state
            .pending
            .remove(key)
            .map(|entry| {
                entry
                    .waiters
                    .into_iter()
                    .map(|(_, callback)| callback)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    for callback in callbacks {
        callback(Err(DeferredReadError::TimedOut));
    }

    true
}

fn session_matches_requested_path(session: &serde_json::Value, requested_path: &str) -> bool {
    let Some(item) = session.get("NowPlayingItem") else {
        return false;
    };
    let Some(path) = item.get("Path").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let is_paused = session
        .get("PlayState")
        .and_then(|state| state.get("IsPaused"))
        .and_then(serde_json::Value::as_bool);

    path == requested_path && is_paused == Some(false)
}

fn matching_request_keys(
    master_id: &str,
    requests: &[(RequestKey, u64)],
    sessions: &[serde_json::Value],
) -> Vec<(RequestKey, u64)> {
    requests
        .iter()
        .filter(|(key, _)| {
            key.master_id == master_id
                && sessions
                    .iter()
                    .any(|session| session_matches_requested_path(session, &key.jellyfin_path))
        })
        .cloned()
        .collect()
}

fn mount_snapshot(global: &PlaybackReadGate) -> Vec<Arc<MountPlaybackGate>> {
    let mut mounts = lock(&global.mounts);
    let mut live = Vec::new();

    mounts.retain(|_, weak| {
        if let Some(mount) = weak.upgrade() {
            live.push(mount);
            true
        } else {
            false
        }
    });

    live
}

/// Aggregate playback-gate metrics across all currently registered mounts.
pub fn metrics_snapshot() -> crate::status::PlaybackGateMetrics {
    let global = gate();
    let mounts = mount_snapshot(global);
    let mut pending = 0usize;
    let mut oldest_wait_seconds = 0.0f64;

    for mount in mounts {
        let state = lock(&mount.state);
        pending += state.pending.len();
        for entry in state.pending.values() {
            oldest_wait_seconds = oldest_wait_seconds.max(entry.started_at.elapsed().as_secs_f64());
        }
    }

    crate::status::PlaybackGateMetrics {
        pending,
        oldest_wait_seconds,
        matches_total: global.matches_total.load(Ordering::Relaxed),
        timeouts_total: global.timeouts_total.load(Ordering::Relaxed),
        poll_errors_total: global.poll_errors_total.load(Ordering::Relaxed),
    }
}

async fn run_sessions_poller_with_interval(
    global: Arc<PlaybackReadGate>,
    availability_manager: Arc<crate::master_availability::MasterAvailabilityManager>,
    poll_interval: Duration,
) {
    let initial_apis = Arc::clone(&lock(&global.session_poll_apis));
    info!(
        interval = ?poll_interval,
        masters = initial_apis.len(),
        "Jellyfin /Sessions deferred playback-read poller started."
    );

    let mut interval = tokio::time::interval(poll_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = global.poll_wake.notified() => {}
        }

        if !global.armed.load(Ordering::Acquire) {
            continue;
        }

        poll_sessions_once(&global, &availability_manager).await;
    }
}

/// Poll each master once per cycle, sharing its session response across mounts.
fn update_episode_refresh_items(
    master_id: &str,
    current_items: HashSet<String>,
    active_items: &mut HashMap<String, HashSet<String>>,
    item_history: &mut HashMap<String, VecDeque<(String, std::time::Instant)>>,
    now: std::time::Instant,
) -> Vec<String> {
    if current_items.is_empty() {
        active_items.remove(master_id);
        item_history.remove(master_id);
        return Vec::new();
    }

    let previous = active_items
        .insert(master_id.to_owned(), current_items.clone())
        .unwrap_or_default();

    let history = item_history.entry(master_id.to_owned()).or_default();
    history.retain(|(_, last_seen)| {
        now.saturating_duration_since(*last_seen) < EPISODE_REFRESH_ITEM_HISTORY_TTL
    });

    let mut newly_active = Vec::new();
    let mut ordered_items: Vec<_> = current_items.into_iter().collect();
    ordered_items.sort();

    for item_id in ordered_items {
        if let Some(index) = history.iter().position(|(known, _)| known == &item_id) {
            history[index].1 = now;
            continue;
        }

        history.push_back((item_id.clone(), now));
        if history.len() > MAX_EPISODE_REFRESH_ITEM_HISTORY_PER_MASTER {
            history.pop_front();
        }

        if !previous.contains(&item_id) {
            newly_active.push(item_id);
        }
    }

    newly_active
}

async fn poll_sessions_once(
    global: &Arc<PlaybackReadGate>,
    availability_manager: &Arc<crate::master_availability::MasterAvailabilityManager>,
) {
    if !global.armed.load(Ordering::Acquire) {
        return;
    }

    // Snapshot APIs and mounts; never hold coordinator or mount locks across HTTP awaits.
    let session_poll_apis = Arc::clone(&lock(&global.session_poll_apis));
    let episode_refresh_poll_apis = Arc::clone(&lock(&global.episode_refresh_poll_apis));
    let deferred_master_ids: HashSet<&str> = session_poll_apis
        .iter()
        .map(|(master_id, _)| master_id.as_str())
        .collect();
    let episode_refresh_master_ids: HashSet<&str> = episode_refresh_poll_apis
        .iter()
        .map(|(master_id, _)| master_id.as_str())
        .collect();

    let mut poll_apis: HashMap<&str, &crate::jellyfin::JellyfinApi> = HashMap::new();
    for (master_id, api) in session_poll_apis.iter() {
        poll_apis.insert(master_id.as_str(), api);
    }
    for (master_id, api) in episode_refresh_poll_apis.iter() {
        poll_apis.entry(master_id.as_str()).or_insert(api);
    }

    let mounts = mount_snapshot(global);

    // Each master maps to the mounts that currently have eligible requests for it.
    type MountRequests = Vec<(Arc<MountPlaybackGate>, Vec<(RequestKey, u64)>)>;
    let mut requests_by_master: HashMap<String, MountRequests> = HashMap::new();

    for mount in mounts {
        let requests = {
            let state = lock(&mount.state);

            if state.closed {
                continue;
            }

            state
                .pending
                .iter()
                .filter(|(_, entry)| !entry.activating)
                .map(|(key, entry)| (key.clone(), entry.generation))
                .collect::<Vec<_>>()
        };

        let mut mount_requests: HashMap<String, Vec<(RequestKey, u64)>> = HashMap::new();
        for (key, generation) in requests {
            mount_requests
                .entry(key.master_id.clone())
                .or_default()
                .push((key, generation));
        }

        for (master_id, master_requests) in mount_requests {
            requests_by_master
                .entry(master_id)
                .or_default()
                .push((Arc::clone(&mount), master_requests));
        }
    }

    for (master_id, api) in poll_apis {
        let deferred_enabled = deferred_master_ids.contains(master_id);
        let episode_refresh_enabled = episode_refresh_master_ids.contains(master_id);

        // Both deferred matching and episode observation require recent
        // relevant reflection-read activity. Keep deferred snapshots scoped
        // to deferred polling; observer-only masters must not create them.
        let (recently_active, polling_started, polling_stopped) = {
            let mut state = lock(&global.session_poll_state);
            match state.activity.get(master_id).copied() {
                Some(last_activity) if last_activity.elapsed() <= state.idle_timeout => {
                    let started = state.polling_masters.insert(master_id.to_owned());
                    (true, started, false)
                }
                Some(_) => {
                    state.activity.remove(master_id);
                    if deferred_enabled {
                        state.snapshots.remove(master_id);
                    }
                    let stopped = state.polling_masters.remove(master_id);
                    (false, false, stopped)
                }
                None => {
                    if deferred_enabled {
                        state.snapshots.remove(master_id);
                    }
                    let stopped = state.polling_masters.remove(master_id);
                    (false, false, stopped)
                }
            }
        };

        if polling_started {
            info!(
                master_id,
                "Jellyfin /Sessions polling started after relevant read activity."
            );
        }
        if polling_stopped {
            info!(
                master_id,
                reason = "read_activity_idle_timeout",
                "Jellyfin /Sessions polling stopped."
            );
        }

        if !recently_active {
            if episode_refresh_enabled {
                lock(&global.episode_refresh_active_items).remove(master_id);
            }
            continue;
        }

        let master_mount_requests = if deferred_enabled {
            requests_by_master.remove(master_id).unwrap_or_default()
        } else {
            Vec::new()
        };

        let payload = match api.load_sessions().await {
            Ok(payload) => payload,
            Err(error) => {
                global.poll_errors_total.fetch_add(1, Ordering::Relaxed);
                if deferred_enabled {
                    lock(&global.session_poll_state).snapshots.remove(master_id);
                }
                warn!(
                    master_id,
                    mounts = master_mount_requests.len(),
                    error = %error,
                    "Jellyfin /Sessions poll failed; deferred reads remain pending until timeout."
                );
                continue;
            }
        };

        let sessions = payload.as_array().map(Vec::as_slice).unwrap_or(&[]);

        // Feed the same successful response to the independent episode
        // observer. Recent-item history survives idle windows, preventing
        // continuous playback from looking new when polling resumes. An empty
        // successful response clears history because playback has stopped.
        if episode_refresh_enabled {
            let current_items = active_session_item_ids(sessions);
            let mut active = lock(&global.episode_refresh_active_items);
            let mut history = lock(&global.episode_refresh_item_history);
            let newly_active = update_episode_refresh_items(
                master_id,
                current_items,
                &mut active,
                &mut history,
                std::time::Instant::now(),
            );
            drop(history);
            drop(active);

            if !newly_active.is_empty() {
                let sender = lock(&global.episode_refresh_tx).clone();
                if let Some(sender) = sender {
                    let _ = sender.send(PlaybackItemObservation {
                        master_id: master_id.to_owned(),
                        item_ids: newly_active,
                    });
                }
            }
        }

        // The original deferred-read snapshot path remains independent.
        if deferred_enabled {
            let active_paths = active_session_paths(sessions);
            let mut state = lock(&global.session_poll_state);
            let still_active = state
                .activity
                .get(master_id)
                .is_some_and(|last| last.elapsed() <= state.idle_timeout);
            if still_active {
                state.snapshots.insert(
                    master_id.to_owned(),
                    SessionSnapshot {
                        polled_at: Instant::now(),
                        active_paths,
                    },
                );
            } else {
                state.activity.remove(master_id);
                state.snapshots.remove(master_id);
            }
        }

        if master_mount_requests.is_empty() {
            continue;
        }

        // Distribute the one master response to every mount with pending requests.
        for (mount, master_requests) in master_mount_requests {
            let matched = matching_request_keys(master_id, &master_requests, sessions);

            for (key, generation) in matched {
                let should_activate = {
                    let mut state = lock(&mount.state);

                    match state.pending.get_mut(&key) {
                        Some(entry) if entry.generation == generation && !entry.activating => {
                            entry.activating = true;
                            true
                        }
                        _ => false,
                    }
                };

                if !should_activate {
                    continue;
                }
                global.matches_total.fetch_add(1, Ordering::Relaxed);

                let activation_result = async {
                    if !availability_manager.playback_match_activation_enabled(master_id)? {
                        return Err(DeferredReadError::AccessDenied(format!(
                            "Playback-triggered activation is disabled for master '{}'",
                            master_id
                        )));
                    }

                    if availability_manager.is_manual_offline(master_id).await? {
                        return Err(DeferredReadError::AccessDenied(format!(
                            "Master '{}' is manually offline; playback cannot activate it",
                            master_id
                        )));
                    }

                    let runtime = lock(&global.runtime)
                        .clone()
                        .ok_or_else(|| "Playback-read gate runtime is unavailable".to_string())?;

                    let was_woken = availability_manager
                        .ensure_online_and_acquire_lease_with_activation(master_id, false)
                        .await?;

                    Ok((
                        Arc::new(crate::staging::MasterLeaseGuard::new(
                            Arc::clone(availability_manager),
                            runtime,
                            master_id.to_owned(),
                        )),
                        was_woken,
                        true,
                    ))
                }
                .await;

                if let Err(error) = &activation_result {
                    warn!(
                        mount_id = %mount.mount_id,
                        master_id,
                        jellyfin_path = %key.jellyfin_path,
                        error = %error,
                        "Playback matched, but master activation failed."
                    );
                }

                complete_request(&mount, &key, generation, activation_result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_poll_state() -> SessionPollState {
        SessionPollState {
            activity: HashMap::new(),
            snapshots: HashMap::new(),
            polling_masters: HashSet::new(),
            idle_timeout: Duration::from_secs(10),
            poll_interval: Duration::from_secs(5),
        }
    }

    fn test_gate(
        runtime: tokio::runtime::Handle,
        timeout: Duration,
        apis: Vec<(String, crate::jellyfin::JellyfinApi)>,
    ) -> Arc<PlaybackReadGate> {
        Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(true),
            armed: AtomicBool::new(true),
            timeout: Mutex::new(timeout),
            runtime: Mutex::new(Some(runtime)),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(test_poll_state()),
            session_poll_apis: Mutex::new(Arc::new(apis)),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        })
    }

    fn seed_active_snapshot(state: &mut SessionPollState, master_id: &str, path: &str) {
        let now = Instant::now();
        state.activity.insert(master_id.to_owned(), now);
        state.snapshots.insert(
            master_id.to_owned(),
            SessionSnapshot {
                polled_at: now,
                active_paths: HashSet::from([path.to_owned()]),
            },
        );
    }

    #[test]
    fn active_session_requires_a_fresh_matching_snapshot() {
        let mut state = test_poll_state();
        let path = Path::new("/media/movie.mkv");
        seed_active_snapshot(&mut state, "master-a", path.to_str().unwrap());

        assert!(has_active_session_in_state(&state, "master-a", path));
        assert!(!has_active_session_in_state(
            &state,
            "master-a",
            Path::new("/media/other.mkv")
        ));
    }

    #[test]
    fn active_session_rejects_expired_activity() {
        let mut state = test_poll_state();
        let path = "/media/movie.mkv";
        let expired = Instant::now()
            .checked_sub(state.idle_timeout + Duration::from_secs(1))
            .unwrap();

        state.activity.insert("master-a".into(), expired);
        state.snapshots.insert(
            "master-a".into(),
            SessionSnapshot {
                polled_at: Instant::now(),
                active_paths: HashSet::from([path.into()]),
            },
        );

        assert!(!has_active_session_in_state(
            &state,
            "master-a",
            Path::new(path)
        ));
    }

    #[test]
    fn active_session_rejects_expired_snapshot() {
        let mut state = test_poll_state();
        let path = "/media/movie.mkv";
        let old_poll = Instant::now()
            .checked_sub(state.poll_interval.saturating_mul(2) + Duration::from_secs(1))
            .unwrap();

        state.activity.insert("master-a".into(), Instant::now());
        state.snapshots.insert(
            "master-a".into(),
            SessionSnapshot {
                polled_at: old_poll,
                active_paths: HashSet::from([path.into()]),
            },
        );

        assert!(!has_active_session_in_state(
            &state,
            "master-a",
            Path::new(path)
        ));
    }

    #[test]
    fn active_session_state_is_isolated_between_masters() {
        let mut state = test_poll_state();
        let path = Path::new("/media/movie.mkv");
        seed_active_snapshot(&mut state, "master-a", path.to_str().unwrap());

        assert!(has_active_session_in_state(&state, "master-a", path));
        assert!(!has_active_session_in_state(&state, "master-b", path));
    }

    #[tokio::test]
    async fn failed_session_poll_keeps_deferred_waiters_pending_until_timeout() {
        let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
            url: "http://127.0.0.1:0".into(),
            api_key: "pending-failure-test".into(),
            user_id: "pending-failure-test".into(),
            request_timeout: Some("1s".into()),
        })
        .unwrap();

        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(10),
            vec![("master".into(), api)],
        );
        let mount = register_mount_on(&global, "failed-poll-pending-test");
        let (tx, mut rx) = tokio::sync::oneshot::channel();

        assert!(matches!(
            defer_read_on(
                &global,
                &mount,
                "master",
                Path::new("/media/pending.mkv"),
                Box::new(move |result| {
                    let _ = tx.send(result);
                }),
            ),
            Admission::Queued(_)
        ));

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig::default(),
        ));
        poll_sessions_once(&global, &manager).await;

        assert_eq!(global.poll_errors_total.load(Ordering::Relaxed), 1);
        assert_eq!(lock(&mount.state).pending.len(), 1);
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "a failed poll must not complete the deferred reply"
        );
    }

    #[tokio::test]
    async fn timeout_completes_all_coalesced_waiters_once() {
        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(30),
            Vec::new(),
        );
        let mount = register_mount_on(&global, "coalesced-timeout-test");
        let path = Path::new("/media/coalesced.mkv");
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();

        let first = defer_read_on(
            &global,
            &mount,
            "master",
            path,
            Box::new(move |result| {
                let _ = tx1.send(result);
            }),
        );
        let second = defer_read_on(
            &global,
            &mount,
            "master",
            path,
            Box::new(move |result| {
                let _ = tx2.send(result);
            }),
        );
        assert!(matches!(first, Admission::Queued(_)));
        assert!(matches!(second, Admission::Queued(_)));

        let key = RequestKey {
            master_id: "master".into(),
            jellyfin_path: path.to_string_lossy().into_owned(),
        };
        let generation = lock(&mount.state).pending[&key].generation;

        assert!(complete_timeout_request(&mount, &key, generation));
        assert!(lock(&mount.state).pending.is_empty());
        assert!(matches!(
            rx1.try_recv(),
            Ok(Err(DeferredReadError::TimedOut))
        ));
        assert!(matches!(
            rx2.try_recv(),
            Ok(Err(DeferredReadError::TimedOut))
        ));
        assert!(!complete_timeout_request(&mount, &key, generation));
    }

    #[tokio::test]
    async fn cancelling_one_coalesced_waiter_preserves_the_other() {
        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(30),
            Vec::new(),
        );
        let mount = register_mount_on(&global, "individual-cancel-test");
        let path = Path::new("/media/cancel.mkv");
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();

        let first = defer_read_on(
            &global,
            &mount,
            "master",
            path,
            Box::new(move |result| {
                let _ = tx1.send(result);
            }),
        );
        let second = defer_read_on(
            &global,
            &mount,
            "master",
            path,
            Box::new(move |result| {
                let _ = tx2.send(result);
            }),
        );

        let Admission::Queued(first_id) = first else {
            panic!("first waiter should be queued");
        };
        let Admission::Queued(second_id) = second else {
            panic!("second waiter should be queued");
        };

        cancel_waiter(&mount, first_id);

        assert!(matches!(
            rx1.try_recv(),
            Ok(Err(DeferredReadError::Cancelled))
        ));
        assert!(matches!(
            rx2.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        let key = RequestKey {
            master_id: "master".into(),
            jellyfin_path: path.to_string_lossy().into_owned(),
        };
        let state = lock(&mount.state);
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[&key].waiters.len(), 1);
        assert_eq!(state.pending[&key].waiters[0].0, second_id);
        let generation = state.pending[&key].generation;
        drop(state);

        assert!(complete_request(
            &mount,
            &key,
            generation,
            Err(DeferredReadError::Failed(
                "synthetic activation failure".into()
            )),
        ));
        assert!(lock(&mount.state).pending.is_empty());
        assert!(matches!(
            rx2.try_recv(),
            Ok(Err(DeferredReadError::Failed(message)))
                if message == "synthetic activation failure"
        ));
    }

    #[tokio::test]
    async fn cancelling_last_waiter_removes_request_and_defeats_late_timeout() {
        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(30),
            Vec::new(),
        );
        let mount = register_mount_on(&global, "last-waiter-cancel-test");
        let path = Path::new("/media/last-cancel.mkv");
        let (tx, mut rx) = tokio::sync::oneshot::channel();

        let admission = defer_read_on(
            &global,
            &mount,
            "master",
            path,
            Box::new(move |result| {
                let _ = tx.send(result);
            }),
        );
        let Admission::Queued(waiter_id) = admission else {
            panic!("waiter should be queued");
        };

        let key = RequestKey {
            master_id: "master".into(),
            jellyfin_path: path.to_string_lossy().into_owned(),
        };
        let generation = lock(&mount.state).pending[&key].generation;

        cancel_waiter(&mount, waiter_id);

        assert!(lock(&mount.state).pending.is_empty());
        assert!(matches!(
            rx.try_recv(),
            Ok(Err(DeferredReadError::Cancelled))
        ));
        assert!(
            !complete_timeout_request(&mount, &key, generation),
            "a timeout arriving after cancellation must not complete the request"
        );
    }

    #[tokio::test]
    async fn activation_failure_completes_all_coalesced_waiters() {
        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(30),
            Vec::new(),
        );
        let mount = register_mount_on(&global, "activation-failure-fanout-test");
        let path = Path::new("/media/activation-failure.mkv");
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();

        for tx in [tx1, tx2] {
            let admission = defer_read_on(
                &global,
                &mount,
                "master",
                path,
                Box::new(move |result| {
                    let _ = tx.send(result);
                }),
            );
            assert!(matches!(admission, Admission::Queued(_)));
        }

        let key = RequestKey {
            master_id: "master".into(),
            jellyfin_path: path.to_string_lossy().into_owned(),
        };
        let generation = lock(&mount.state).pending[&key].generation;

        assert!(complete_request(
            &mount,
            &key,
            generation,
            Err(DeferredReadError::Failed("synthetic wake failure".into())),
        ));

        assert!(lock(&mount.state).pending.is_empty());
        for result in [rx1.try_recv(), rx2.try_recv()] {
            assert!(matches!(
                result,
                Ok(Err(DeferredReadError::Failed(message)))
                    if message == "synthetic wake failure"
            ));
        }
        assert!(
            !complete_request(
                &mount,
                &key,
                generation,
                Err(DeferredReadError::Failed("late completion".into())),
            ),
            "a late activation result must not complete the request twice"
        );
    }

    #[tokio::test]
    async fn shutdown_drains_waiters_and_rejects_new_admissions() {
        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(30),
            Vec::new(),
        );
        let mount = register_mount_on(&global, "shutdown-drain-test");
        let path = Path::new("/media/shutdown.mkv");
        let (tx1, mut rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();

        assert!(matches!(
            defer_read_on(
                &global,
                &mount,
                "master",
                path,
                Box::new(move |result| {
                    let _ = tx1.send(result);
                }),
            ),
            Admission::Queued(_)
        ));
        assert!(matches!(
            defer_read_on(
                &global,
                &mount,
                "master",
                path,
                Box::new(move |result| {
                    let _ = tx2.send(result);
                }),
            ),
            Admission::Queued(_)
        ));

        shutdown_mount_on(&global, "shutdown-drain-test");

        assert!(lock(&mount.state).closed);
        assert!(lock(&mount.state).pending.is_empty());

        for result in [rx1.try_recv(), rx2.try_recv()] {
            assert!(matches!(
                result,
                Ok(Err(DeferredReadError::Failed(message)))
                    if message.contains("shutting down")
            ));
        }

        let (tx3, mut rx3) = tokio::sync::oneshot::channel();
        match defer_read_on(
            &global,
            &mount,
            "master",
            path,
            Box::new(move |result| {
                let _ = tx3.send(result);
            }),
        ) {
            Admission::Closed(callback) => {
                callback(Err(DeferredReadError::Failed("mount is closed".into())));
            }
            _ => panic!("a shut-down mount must reject new admissions"),
        }
        assert!(matches!(
            rx3.try_recv(),
            Ok(Err(DeferredReadError::Failed(message))) if message == "mount is closed"
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_session_poll_invalidates_snapshot_and_successful_retry_restores_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let path = "/media/movie.mkv";
        let fail_requests = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let server_fail_requests = Arc::clone(&fail_requests);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let fail_requests = Arc::clone(&server_fail_requests);

                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];

                    loop {
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let failing = fail_requests.load(Ordering::Acquire);
                    let (status, body) = if failing {
                        ("500 Internal Server Error", b"synthetic failure".to_vec())
                    } else {
                        (
                            "200 OK",
                            serde_json::to_vec(&vec![session(path, false)]).unwrap(),
                        )
                    };
                    let headers = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );

                    if stream.write_all(headers.as_bytes()).await.is_ok() {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });

        let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
            url: format!("http://{address}"),
            api_key: "poll-retry-test".into(),
            user_id: "poll-retry-test".into(),
            request_timeout: Some("2s".into()),
        })
        .unwrap();

        let runtime = tokio::runtime::Handle::current();
        let global = Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(true),
            armed: AtomicBool::new(true),
            timeout: Mutex::new(Duration::from_secs(2)),
            runtime: Mutex::new(Some(runtime)),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(test_poll_state()),
            session_poll_apis: Mutex::new(Arc::new(vec![("master".into(), api)])),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        });

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig::default(),
        ));

        {
            let mut state = lock(&global.session_poll_state);
            seed_active_snapshot(&mut state, "master", path);
        }

        assert!(has_active_session_in_state(
            &lock(&global.session_poll_state),
            "master",
            Path::new(path)
        ));

        poll_sessions_once(&global, &manager).await;

        assert_eq!(
            global.poll_errors_total.load(Ordering::Relaxed),
            1,
            "the failed HTTP poll should increment the poll error counter"
        );
        assert!(
            !has_active_session_in_state(
                &lock(&global.session_poll_state),
                "master",
                Path::new(path)
            ),
            "a failed poll must invalidate the previously valid snapshot"
        );

        fail_requests.store(false, Ordering::Release);
        poll_sessions_once(&global, &manager).await;

        assert_eq!(
            global.poll_errors_total.load(Ordering::Relaxed),
            1,
            "a successful retry must not increment the error counter"
        );
        assert!(
            has_active_session_in_state(
                &lock(&global.session_poll_state),
                "master",
                Path::new(path)
            ),
            "a successful retry with a matching unpaused session must restore authorization"
        );

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn episode_observer_emits_only_new_active_item_edges_and_polls_master_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_request_count = Arc::clone(&request_count);
        let (sessions_tx, sessions_rx) =
            tokio::sync::watch::channel(Vec::<serde_json::Value>::new());

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let mut sessions = sessions_rx.clone();
                let request_count = Arc::clone(&server_request_count);

                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];

                    loop {
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }

                        request.extend_from_slice(&buffer[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    request_count.fetch_add(1, Ordering::Relaxed);
                    let body = serde_json::to_vec(&sessions.borrow_and_update().clone())
                        .expect("sessions should serialize");
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );

                    if stream.write_all(headers.as_bytes()).await.is_ok() {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });

        let make_api = || {
            crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
                url: format!("http://{address}"),
                api_key: "episode-observer-test".into(),
                user_id: "episode-observer-test".into(),
                request_timeout: Some("2s".into()),
            })
            .unwrap()
        };

        // Put the same master in both lists. The poller must issue only one
        // request, and the observer must be gated by relevant read activity.
        let global = test_gate(
            tokio::runtime::Handle::current(),
            Duration::from_secs(2),
            vec![("master".into(), make_api())],
        );
        *lock(&global.episode_refresh_poll_apis) = Arc::new(vec![("master".into(), make_api())]);
        let (observation_tx, mut observation_rx) = tokio::sync::mpsc::unbounded_channel();
        *lock(&global.episode_refresh_tx) = Some(observation_tx);

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig::default(),
        ));

        let playing_episode = vec![serde_json::json!({
            "PlayState": { "IsPaused": false },
            "NowPlayingItem": { "Id": "episode-1" }
        })];

        // No relevant reflection read: do not issue a Jellyfin request.
        sessions_tx.send(playing_episode.clone()).unwrap();
        poll_sessions_once(&global, &manager).await;
        assert_eq!(request_count.load(Ordering::Relaxed), 0);
        assert!(matches!(
            observation_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        // A relevant reflection read wakes observation for this master.
        mark_relevant_request_on(&global, "master");
        poll_sessions_once(&global, &manager).await;

        let first = observation_rx
            .try_recv()
            .expect("first active item edge should emit an observation");
        assert_eq!(first.master_id, "master");
        assert_eq!(first.item_ids, vec!["episode-1"]);

        // Still playing: no duplicate observation.
        poll_sessions_once(&global, &manager).await;
        assert!(
            matches!(
                observation_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "repeated active item polls must not emit duplicate observations"
        );

        // A successful empty response resets the edge state.
        sessions_tx.send(Vec::new()).unwrap();
        poll_sessions_once(&global, &manager).await;
        assert!(
            matches!(
                observation_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "an empty session response must not emit an item observation"
        );

        // A later playback of the same item is a new edge.
        sessions_tx.send(playing_episode).unwrap();
        poll_sessions_once(&global, &manager).await;

        let restarted = observation_rx
            .try_recv()
            .expect("restarted playback should emit a fresh observation");
        assert_eq!(restarted.master_id, "master");
        assert_eq!(restarted.item_ids, vec!["episode-1"]);

        // Once read activity expires, the active edge is discarded but
        // recent-item history survives. Resuming the same item is suppressed.
        {
            let mut state = lock(&global.session_poll_state);
            let expired_at = state.idle_timeout + Duration::from_secs(1);
            state
                .activity
                .insert("master".into(), std::time::Instant::now() - expired_at);
        }
        poll_sessions_once(&global, &manager).await;
        assert_eq!(
            request_count.load(Ordering::Relaxed),
            4,
            "an inactive master must not receive another Jellyfin request"
        );
        assert!(
            !lock(&global.episode_refresh_active_items).contains_key("master"),
            "inactivity must clear the remembered observer item edge"
        );

        mark_relevant_request_on(&global, "master");
        poll_sessions_once(&global, &manager).await;
        assert!(
            matches!(
                observation_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "resuming the same item after idle must not emit another observation"
        );

        sessions_tx
            .send(vec![serde_json::json!({
                "PlayState": { "IsPaused": false },
                "NowPlayingItem": { "Id": "episode-2" }
            })])
            .unwrap();
        poll_sessions_once(&global, &manager).await;
        let new_item = observation_rx
            .try_recv()
            .expect("a genuinely new item after idle should emit an observation");
        assert_eq!(new_item.master_id, "master");
        assert_eq!(new_item.item_ids, vec!["episode-2"]);

        assert!(
            lock(&global.session_poll_state)
                .activity
                .contains_key("master"),
            "relevant reflection reads should record activity"
        );
        assert_eq!(
            request_count.load(Ordering::Relaxed),
            6,
            "each active poll cycle should make exactly one request for the shared master"
        );

        server.abort();
    }

    #[test]
    fn repeated_relevant_requests_do_not_rewake_poller() {
        let mut state = test_poll_state();

        assert!(record_relevant_request(&mut state, "master"));
        let first_activity = state.activity["master"];

        assert!(
            !record_relevant_request(&mut state, "master"),
            "requests during the active period must not wake the poller again"
        );
        assert!(state.activity["master"] >= first_activity);
    }

    #[test]
    fn relevant_request_after_idle_wakes_poller_and_clears_old_snapshot() {
        let mut state = test_poll_state();
        let old_activity = Instant::now()
            .checked_sub(Duration::from_secs(11))
            .expect("test activity timestamp should be representable");

        state.activity.insert("master".into(), old_activity);
        state.snapshots.insert(
            "master".into(),
            SessionSnapshot {
                polled_at: old_activity,
                active_paths: HashSet::from(["/media/old.mkv".into()]),
            },
        );

        assert!(
            record_relevant_request(&mut state, "master"),
            "a request after the idle timeout must wake the poller"
        );
        assert!(!state.snapshots.contains_key("master"));
        assert!(state.activity["master"].elapsed() <= state.idle_timeout);
    }

    fn session(path: &str, paused: bool) -> serde_json::Value {
        serde_json::json!({
            "NowPlayingItem": { "Path": path },
            "PlayState": { "IsPaused": paused }
        })
    }

    #[test]
    fn matching_requires_exact_path_and_unpaused_session() {
        let requested = "/media/movies/example.mkv";

        assert!(session_matches_requested_path(
            &session(requested, false),
            requested
        ));
        assert!(!session_matches_requested_path(
            &session("/media/movies/other.mkv", false),
            requested
        ));
        assert!(!session_matches_requested_path(
            &session(requested, true),
            requested
        ));
    }

    #[test]
    fn matching_is_scoped_to_the_requested_master() {
        let key = RequestKey {
            master_id: "master-b".into(),
            jellyfin_path: "/media/movies/example.mkv".into(),
        };

        let matches = matching_request_keys(
            "master-a",
            &[(key, 1)],
            &[session("/media/movies/example.mkv", false)],
        );

        assert!(matches.is_empty());
    }

    #[test]
    fn mount_admission_limit_counts_distinct_keys() {
        let mount = Arc::new(MountPlaybackGate {
            mount_id: "test-mount".into(),
            timeout: Duration::from_secs(10),
            coordinator: Arc::downgrade(gate()),
            state: Mutex::new(MountState {
                closed: false,
                next_generation: 1,
                pending: HashMap::new(),
            }),
        });

        let mut state = lock(&mount.state);

        for index in 0..MAX_PENDING_KEYS_PER_MOUNT {
            let key = RequestKey {
                master_id: "master-a".into(),
                jellyfin_path: format!("/media/{index}.mkv"),
            };

            state.pending.insert(
                key,
                PendingEntry {
                    generation: index as u64 + 1,
                    activating: false,
                    waiters: Vec::new(),
                    started_at: Instant::now(),
                },
            );
        }

        assert_eq!(state.pending.len(), 4);
        assert!(state.pending.len() >= MAX_PENDING_KEYS_PER_MOUNT);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fifth_distinct_request_bypasses_without_disturbing_four_pending_keys() {
        let runtime = tokio::runtime::Handle::current();
        let global = Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(true),
            armed: AtomicBool::new(true),
            timeout: Mutex::new(Duration::from_secs(10)),
            runtime: Mutex::new(Some(runtime)),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(SessionPollState::default()),
            session_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        });
        let mount = register_mount_on(&global, "fifth-request-bypass-test");

        for index in 0..MAX_PENDING_KEYS_PER_MOUNT {
            let admission = defer_read_on(
                &global,
                &mount,
                "fifth-request-bypass-master",
                Path::new(&format!("/media/{index}.mkv")),
                Box::new(|_| {}),
            );
            assert!(
                matches!(admission, Admission::Queued(_)),
                "request {index} should be admitted"
            );
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(20), global.poll_wake.notified())
                .await
                .is_ok(),
            "the first request must wake the poller"
        );

        let coalesced = defer_read_on(
            &global,
            &mount,
            "fifth-request-bypass-master",
            Path::new("/media/0.mkv"),
            Box::new(|_| {}),
        );
        assert!(
            matches!(coalesced, Admission::Queued(_)),
            "a waiter for an existing key should coalesce"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), global.poll_wake.notified())
                .await
                .is_err(),
            "a coalesced waiter must not wake the poller again"
        );

        let (bypass_tx, bypass_rx) = tokio::sync::oneshot::channel();
        let fifth = defer_read_on(
            &global,
            &mount,
            "fifth-request-bypass-master",
            Path::new("/media/fifth.mkv"),
            Box::new(move |result| {
                let _ = bypass_tx.send(result);
            }),
        );

        match fifth {
            Admission::Bypass(callback) => callback(Err(DeferredReadError::Failed(
                "synthetic bypass completion".to_owned(),
            ))),
            Admission::Queued(_) => panic!("fifth distinct request must bypass the gate"),
            Admission::Closed(_) => panic!("open mount must not reject the fifth request"),
        }

        assert!(
            matches!(
                bypass_rx.await.unwrap(),
                Err(DeferredReadError::Failed(error))
                    if error == "synthetic bypass completion"
            ),
            "bypass callback must receive its completion result"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), global.poll_wake.notified())
                .await
                .is_err(),
            "a bypassed fifth request must not wake the poller"
        );
        assert_eq!(
            lock(&mount.state).pending.len(),
            MAX_PENDING_KEYS_PER_MOUNT,
            "bypass must leave the four admitted requests pending"
        );
    }

    #[test]
    fn same_master_and_path_form_the_same_coalescing_key() {
        let first = RequestKey {
            master_id: "master-a".into(),
            jellyfin_path: "/media/movie.mkv".into(),
        };
        let second = RequestKey {
            master_id: "master-a".into(),
            jellyfin_path: "/media/movie.mkv".into(),
        };

        assert_eq!(first, second);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sessions_are_polled_once_for_multiple_mounts_on_the_same_master() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let sessions = Arc::new(tokio::sync::RwLock::new(vec![
            session("/media/Movies/First/movie.mkv", false),
            session("/media/Movies/Second/movie.mkv", false),
        ]));
        let request_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_sessions = Arc::clone(&sessions);
        let server_request_count = Arc::clone(&request_count);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let sessions = Arc::clone(&server_sessions);
                let request_count = Arc::clone(&server_request_count);

                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];

                    loop {
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    request_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                    let body = {
                        let current = sessions.read().await;
                        serde_json::to_vec(&*current).unwrap()
                    };
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );

                    if stream.write_all(headers.as_bytes()).await.is_ok() {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });

        let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
            url: format!("http://{address}"),
            api_key: "integration-test".into(),
            user_id: "integration-test".into(),
            request_timeout: Some("2s".into()),
        })
        .unwrap();

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig {
                enabled: true,
                ..Default::default()
            },
        ));
        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: Vec::new(),
                ..Default::default()
            },
            Vec::new(),
        );

        let runtime = tokio::runtime::Handle::current();
        let global = Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(true),
            armed: AtomicBool::new(true),
            timeout: Mutex::new(Duration::from_secs(2)),
            runtime: Mutex::new(Some(runtime)),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(SessionPollState::default()),
            session_poll_apis: Mutex::new(Arc::new(vec![("master".into(), api)])),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        });

        let first_mount = register_mount_on(&global, "dedup-first");
        let second_mount = register_mount_on(&global, "dedup-second");

        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let first_callback: DeferredReply = Box::new(move |result| {
            let _ = first_tx.send(result.map(|_| ()));
        });
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        let second_callback: DeferredReply = Box::new(move |result| {
            let _ = second_tx.send(result.map(|_| ()));
        });

        assert!(matches!(
            defer_read_on(
                &global,
                &first_mount,
                "master",
                Path::new("/media/Movies/First/movie.mkv"),
                first_callback,
            ),
            Admission::Queued(_)
        ));
        assert!(matches!(
            defer_read_on(
                &global,
                &second_mount,
                "master",
                Path::new("/media/Movies/Second/movie.mkv"),
                second_callback,
            ),
            Admission::Queued(_)
        ));

        poll_sessions_once(&global, &manager).await;

        assert_eq!(
            request_count.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "two mounts sharing a master must cause only one /Sessions request"
        );
        assert_eq!(
            global
                .matches_total
                .load(std::sync::atomic::Ordering::Relaxed),
            2
        );

        assert!(matches!(
            first_rx.await.unwrap(),
            Err(DeferredReadError::AccessDenied(_))
        ));
        assert!(matches!(
            second_rx.await.unwrap(),
            Err(DeferredReadError::AccessDenied(_))
        ));

        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deferred_read_completes_after_matching_unpaused_session_activates_master() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = tempfile::tempdir().unwrap();
        let ready_dir = root.path().join("master-ready");
        let media_file = root.path().join("movie.mkv");
        let expected_contents = b"deferred playback read contents".to_vec();
        std::fs::write(&media_file, &expected_contents).unwrap();

        let sessions = Arc::new(tokio::sync::RwLock::new(vec![session(
            "/media/Movies/Test/movie.mkv",
            true,
        )]));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_sessions = Arc::clone(&sessions);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let sessions = Arc::clone(&server_sessions);

                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];

                    loop {
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let body = {
                        let current = sessions.read().await;
                        serde_json::to_vec(&*current).unwrap()
                    };
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        body.len()
                    );

                    if stream.write_all(headers.as_bytes()).await.is_ok() {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });

        let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
            url: format!("http://{address}"),
            api_key: "integration-test".into(),
            user_id: "integration-test".into(),
            request_timeout: Some("2s".into()),
        })
        .unwrap();

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig {
                enabled: true,
                readiness: crate::config::ReadinessConfig {
                    timeout: "2s".into(),
                    poll_interval: "10ms".into(),
                    filesystem: crate::config::FilesystemReadinessConfig {
                        enabled: false,
                        verify_source: true,
                        require_readable: true,
                    },
                    command: Some(crate::config::CommandSpec {
                        program: "test".into(),
                        args: vec!["-d".into(), ready_dir.to_string_lossy().into_owned()],
                    }),
                },
                ..Default::default()
            },
        ));

        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::PlaybackMatch],
                deactivation: Vec::new(),
                wake: Some(crate::config::LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: "sh".into(),
                        args: vec![
                            "-c".into(),
                            format!("sleep 0.4; mkdir -p '{}'", ready_dir.display()),
                        ],
                    },
                    timeout: "2s".into(),
                    automatic: crate::config::AutomaticCommandPolicy::Always,
                    manual: crate::config::ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                shutdown: None,
            },
            vec![ready_dir.clone()],
        );

        let runtime = tokio::runtime::Handle::current();
        let global = Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(true),
            armed: AtomicBool::new(true),
            timeout: Mutex::new(Duration::from_millis(100)),
            runtime: Mutex::new(Some(runtime.clone())),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(SessionPollState::default()),
            session_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        });

        *lock(&global.session_poll_apis) = Arc::new(vec![("master".into(), api)]);
        let mount = register_mount_on(&global, "deferred-read-integration");
        let poller = tokio::spawn(run_sessions_poller_with_interval(
            Arc::clone(&global),
            Arc::clone(&manager),
            Duration::from_millis(10),
        ));

        let initial_media_file = media_file.clone();
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
        let callback_runtime = runtime.clone();
        let callback: DeferredReply = Box::new(move |activation_result| {
            callback_runtime.spawn_blocking(move || {
                let result = activation_result.map(|(lease, was_woken, _playback_authorized)| {
                    let read_result =
                        std::fs::read(&initial_media_file).map_err(|error| error.to_string());
                    (was_woken, (read_result, lease))
                });
                let _ = reply_tx.send(result);
            });
        });

        assert!(matches!(
            defer_read_on(
                &global,
                &mount,
                "master",
                Path::new("/media/Movies/Test/movie.mkv"),
                callback,
            ),
            Admission::Queued(_)
        ));

        // A matching path is insufficient while Jellyfin reports paused playback.
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut reply_rx)
                .await
                .is_err(),
            "paused playback must not complete the deferred read"
        );
        assert!(!ready_dir.exists());

        // The exact same path, now actively playing, authorizes activation.
        *sessions.write().await = vec![session("/media/Movies/Test/movie.mkv", false)];

        // Activation has started, so the original gate timeout must not
        // complete the request while the master's wake command is running.
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut reply_rx)
                .await
                .is_err(),
            "deferred read completed before delayed master activation"
        );

        {
            let state = lock(&mount.state);
            let entry = state
                .pending
                .values()
                .next()
                .expect("activating deferred request disappeared from pending state");
            assert!(entry.activating, "matching request must be activating");
        }
        assert_eq!(
            global.timeouts_total.load(Ordering::Relaxed),
            0,
            "activation must not count as a gate timeout"
        );

        let (was_woken, (read_result, lease)) =
            tokio::time::timeout(Duration::from_secs(3), reply_rx)
                .await
                .expect("deferred read did not complete after matching playback")
                .expect("deferred-read callback was dropped")
                .expect("deferred master activation failed");

        assert!(
            was_woken,
            "matching playback should have activated the master"
        );
        let actual_contents = read_result.expect("deferred master file read failed");

        assert_eq!(actual_contents, expected_contents);
        assert!(ready_dir.is_dir());
        assert_eq!(
            manager.active_leases("master").await.unwrap(),
            1,
            "the transferred lease must remain held after the deferred read callback"
        );
        assert!(lock(&mount.state).pending.is_empty());

        drop(lease);
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if manager.active_leases("master").await.unwrap() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("transferred master lease was not released after its final reference dropped");

        // Simulate a full reload adding a master after the poller has started.
        // Remove the original readiness marker so the new master's wake command
        // must run before its deferred read can complete.
        std::fs::remove_dir_all(&ready_dir).unwrap();
        manager.register_master(
            "master-added-after-startup",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::PlaybackMatch],
                deactivation: Vec::new(),
                wake: Some(crate::config::LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: "mkdir".into(),
                        args: vec!["-p".into(), ready_dir.to_string_lossy().into_owned()],
                    },
                    timeout: "2s".into(),
                    automatic: crate::config::AutomaticCommandPolicy::Always,
                    manual: crate::config::ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                shutdown: None,
            },
            vec![ready_dir.clone()],
        );

        let added_api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
            url: format!("http://{address}"),
            api_key: "integration-test".into(),
            user_id: "integration-test".into(),
            request_timeout: Some("2s".into()),
        })
        .unwrap();

        reload_session_poll_apis_on(
            &global,
            vec![("master-added-after-startup".into(), added_api)],
            Vec::new(),
        )
        .expect("poller API snapshot reload failed");

        let added_media_file = media_file.clone();
        let (added_reply_tx, added_reply_rx) = tokio::sync::oneshot::channel();
        let callback_runtime = runtime.clone();
        let callback: DeferredReply = Box::new(move |activation_result| {
            callback_runtime.spawn_blocking(move || {
                let result = activation_result
                    .map_err(|error| error.to_string())
                    .and_then(|(lease, _was_woken, _playback_authorized)| {
                        let read_result =
                            std::fs::read(&added_media_file).map_err(|error| error.to_string());
                        drop(lease);
                        read_result
                    });
                let _ = added_reply_tx.send(result);
            });
        });

        assert!(matches!(
            defer_read_on(
                &global,
                &mount,
                "master-added-after-startup",
                Path::new("/media/Movies/Test/movie.mkv"),
                callback,
            ),
            Admission::Queued(_)
        ));

        let added_contents = tokio::time::timeout(Duration::from_secs(3), added_reply_rx)
            .await
            .expect("newly added master was not polled")
            .expect("new-master deferred-read callback was dropped")
            .expect("new-master deferred read failed");

        assert_eq!(added_contents, expected_contents);
        assert!(ready_dir.is_dir());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let active_leases = manager
                    .active_leases("master-added-after-startup")
                    .await
                    .unwrap();

                if active_leases == 0 {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("master lease was not released after deferred-read callback completed");

        assert!(lock(&mount.state).pending.is_empty());

        poller.abort();
        server.abort();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let active_leases = manager
                    .active_leases("master-added-after-startup")
                    .await
                    .unwrap();

                if active_leases == 0 {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("master lease was not released after deferred-read callback completed");

        assert!(lock(&mount.state).pending.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mounted_fuse_read_is_deferred_without_blocking_other_operations() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = tempfile::tempdir().unwrap();
        let mount_root = root.path().join("mount");
        let master_root = root.path().join("master");
        let cache_root = root.path().join("cache");
        let staging_root = root.path().join("staging");
        let ready_dir = root.path().join("master-ready");
        let media_relative = Path::new("Movies/Test/movie.mkv");
        let master_file = master_root.join(media_relative);
        let expected_contents = b"mounted deferred playback read".to_vec();
        let cached_contents = b"independent cached playback read".to_vec();
        let cached_relative = Path::new("Movies/Test/cached.mkv");
        let cached_master_file = master_root.join(cached_relative);

        std::fs::create_dir_all(&mount_root).unwrap();
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::write(&master_file, &expected_contents).unwrap();
        std::fs::write(&cached_master_file, &cached_contents).unwrap();

        let master = crate::config::MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "mounted-test-master".into(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://127.0.0.1".into(),
                api_key: "mounted-test".into(),
                user_id: "mounted-test".into(),
                request_timeout: Some("2s".into()),
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".into(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();
        std::fs::remove_file(&master_file).unwrap();
        std::fs::remove_file(&cached_master_file).unwrap();

        let wake_script = root.path().join("wake-master.sh");
        std::fs::write(
            &wake_script,
            format!(
                "#!/bin/sh
mkdir -p '{}'
printf '%s' 'mounted deferred playback read' > '{}'
",
                ready_dir.display(),
                master_file.display(),
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&wake_script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&wake_script, permissions).unwrap();

        let sessions = Arc::new(tokio::sync::RwLock::new(vec![session(
            "/media/Movies/Test/movie.mkv",
            true,
        )]));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_sessions = Arc::clone(&sessions);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let sessions = Arc::clone(&server_sessions);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    loop {
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let body = {
                        let current = sessions.read().await;
                        serde_json::to_vec(&*current).unwrap()
                    };
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    if stream.write_all(headers.as_bytes()).await.is_ok() {
                        let _ = stream.write_all(&body).await;
                    }
                });
            }
        });

        let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
            url: format!("http://{address}"),
            api_key: "mounted-test".into(),
            user_id: "mounted-test".into(),
            request_timeout: Some("2s".into()),
        })
        .unwrap();

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig {
                enabled: true,
                readiness: crate::config::ReadinessConfig {
                    timeout: "2s".into(),
                    poll_interval: "10ms".into(),
                    filesystem: crate::config::FilesystemReadinessConfig {
                        enabled: false,
                        verify_source: true,
                        require_readable: true,
                    },
                    command: Some(crate::config::CommandSpec {
                        program: "test".into(),
                        args: vec!["-d".into(), ready_dir.to_string_lossy().into_owned()],
                    }),
                },
                ..Default::default()
            },
        ));

        manager.register_master(
            "mounted-test-master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::PlaybackMatch],
                wake: Some(crate::config::LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: wake_script.to_string_lossy().into_owned(),
                        args: Vec::new(),
                    },
                    timeout: "2s".into(),
                    automatic: crate::config::AutomaticCommandPolicy::Always,
                    manual: crate::config::ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..Default::default()
            },
            vec![ready_dir.clone()],
        );

        let runtime = tokio::runtime::Handle::current();
        let global = Arc::new(PlaybackReadGate {
            configured: AtomicBool::new(true),
            armed: AtomicBool::new(true),
            timeout: Mutex::new(Duration::from_secs(5)),
            runtime: Mutex::new(Some(runtime.clone())),
            next_waiter: AtomicU64::new(1),
            session_poll_state: Mutex::new(SessionPollState::default()),
            session_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_poll_apis: Mutex::new(Arc::new(Vec::new())),
            episode_refresh_active_items: Mutex::new(HashMap::new()),
            episode_refresh_item_history: Mutex::new(HashMap::new()),
            episode_refresh_tx: Mutex::new(None),
            poll_wake: Notify::new(),
            matches_total: AtomicU64::new(0),
            timeouts_total: AtomicU64::new(0),
            poll_errors_total: AtomicU64::new(0),
            mounts: Mutex::new(HashMap::new()),
        });

        *lock(&global.session_poll_apis) = Arc::new(vec![("mounted-test-master".into(), api)]);
        let mount_gate = register_mount_on(&global, "mounted-deferred-read-test");
        let poller = tokio::spawn(run_sessions_poller_with_interval(
            Arc::clone(&global),
            Arc::clone(&manager),
            Duration::from_millis(10),
        ));

        let cache_config = crate::config::CacheConfig {
            id: "mounted-test-cache".into(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };
        let cache = crate::cache::CacheStore::new(&cache_config);
        let cached_cache_relative = master
            .cache_relative_path(Path::new("/media/Movies/Test/cached.mkv"))
            .unwrap();
        let cached_cache_path = cache.path_for(&master.id, &cached_cache_relative);
        std::fs::create_dir_all(cached_cache_path.parent().unwrap()).unwrap();
        std::fs::write(&cached_cache_path, &cached_contents).unwrap();

        let staging_config = crate::config::CacheConfig {
            id: "mounted-test-staging".into(),
            path: staging_root.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: true,
            max_reconciliation_deletion_percentage: Default::default(),
            role: crate::config::CacheRole::Staging,
            staging: Some(crate::config::StagingConfig::default()),
        };
        let staging = crate::staging::StagingCache::new(
            &staging_config,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();

        let selected = vec![
            crate::selection::SelectedMedia {
                item_id: "mounted-test-item".into(),
                path: "/media/Movies/Test/movie.mkv".into(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["mounted-test".into()],
            },
            crate::selection::SelectedMedia {
                item_id: "mounted-test-cached-item".into(),
                path: "/media/Movies/Test/cached.mkv".into(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 1,
                selected_by: vec!["mounted-test".into()],
            },
        ];
        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem = crate::filesystem::ViewFilesystem::new_with_cache_stores(
            &master,
            cache.clone(),
            vec![cache],
            &selected,
            crate::filesystem::ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: u64::MAX,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );
        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.clone());
        filesystem.set_staging(Some(staging));
        filesystem.set_mount_playback_gate(Arc::clone(&mount_gate));

        let mut mount_config = fuser::Config::default();
        mount_config.n_threads = Some(4);
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jpc-mounted-deferred-playback-test".into(),
        ));

        let session_handle = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let virtual_file = mount_root.join(media_relative);
        let read_path = virtual_file.clone();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = std::fs::read(read_path);
            let _ = read_tx.send(result);
        });

        // Wait until the actual FUSE read callback has registered its deferred reply.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while lock(&mount_gate.state).pending.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !lock(&mount_gate.state).pending.is_empty(),
            "mounted FUSE read never entered the playback gate"
        );
        assert!(
            !ready_dir.exists(),
            "paused playback must not activate the master"
        );
        assert!(
            read_rx.try_recv().is_err(),
            "read must remain pending while Jellyfin reports paused playback"
        );

        // These requests must still complete while the uncached read is deferred.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            expected_contents.len() as u64
        );
        let directory = mount_root.join("Movies/Test");
        assert!(
            std::fs::read_dir(&directory)
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == "movie.mkv")
        );

        // A genuine policy-cache hit must complete while the other file is
        // still waiting for playback authorization.
        let cached_virtual_file = mount_root.join(cached_relative);
        assert_eq!(
            std::fs::read(&cached_virtual_file).unwrap(),
            cached_contents
        );
        assert_eq!(
            lock(&mount_gate.state).pending.len(),
            1,
            "cached read must not register another playback-gate request"
        );

        // The same exact Jellyfin path, now actively playing, authorizes activation.
        *sessions.write().await = vec![session("/media/Movies/Test/movie.mkv", false)];

        let actual =
            tokio::task::spawn_blocking(move || read_rx.recv_timeout(Duration::from_secs(4)))
                .await
                .unwrap()
                .expect("mounted FUSE read did not complete after playback started")
                .expect("mounted FUSE read callback disconnected");

        assert_eq!(actual, expected_contents);
        reader.join().unwrap();
        assert!(ready_dir.is_dir());
        assert!(lock(&mount_gate.state).pending.is_empty());
        let lease_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let active = manager.active_leases("mounted-test-master").await.unwrap();
            if active == 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < lease_deadline,
                "master handle lease was not released after the FUSE file was closed; active leases: {}",
                active
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        session_handle.umount_and_join().unwrap();
        poller.abort();
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires a provisioned live Jellyfin server and /dev/fuse"]
    async fn live_jellyfin_mounted_fuse_read_tracks_real_session_transitions()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use std::os::unix::fs::PermissionsExt;

        let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("tests/jellyfin/.data"));
        let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions =
            crate::jellyfin_test_support::selected_versions(selected_version.as_deref())?;

        for version in versions {
            eprintln!("Testing mounted FUSE playback read against Jellyfin {version}");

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
                .json(&serde_json::json!({"Username": username, "Pw": password}))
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
                    ("IncludeItemTypes", "Movie"),
                    ("Fields", "Path,MediaSources"),
                    ("Limit", "100"),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;

            let movie = items["Items"]
                .as_array()
                .and_then(|items| {
                    items.iter().find(|item| {
                        item["Path"]
                            .as_str()
                            .is_some_and(|path| path.ends_with("JPC Test Movie (2020).mp4"))
                    })
                })
                .ok_or("JPC test movie missing")?;
            let item_id = movie["Id"].as_str().ok_or("movie ID missing")?;
            let jellyfin_path = movie["Path"].as_str().ok_or("movie path missing")?;
            let source_id = movie["MediaSources"][0]["Id"]
                .as_str()
                .ok_or("movie media source ID missing")?;
            let relative = Path::new(
                jellyfin_path
                    .strip_prefix("/media/")
                    .ok_or("Jellyfin movie path is not below /media")?,
            );
            let play_session_id = format!(
                "jpc-mounted-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );

            let report = |endpoint: &'static str, paused: bool| {
                let client = client.clone();
                let url = format!("{base}{endpoint}");
                let authorization = format!("{client_header}, Token=\"{user_token}\"");
                let item_id = item_id.to_owned();
                let source_id = source_id.to_owned();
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

            let read_sessions = || {
                let client = client.clone();
                let url = format!("{base}/Sessions");
                let authorization = format!("MediaBrowser Token=\"{api_key}\"");
                async move {
                    let payload: serde_json::Value = client
                        .get(url)
                        .header("Authorization", authorization)
                        .send()
                        .await?
                        .error_for_status()?
                        .json()
                        .await?;
                    Ok::<serde_json::Value, reqwest::Error>(payload)
                }
            };

            let root = tempfile::tempdir()?;
            let mount_root = root.path().join("mount");
            let master_root = root.path().join("master");
            let cache_root = root.path().join("cache");
            let staging_root = root.path().join("staging");
            let ready_dir = root.path().join("master-ready");
            let master_file = master_root.join(relative);
            let fixture = data_dir.join("media").join(relative);
            let expected_contents = std::fs::read(&fixture)?;

            std::fs::create_dir_all(&mount_root)?;
            std::fs::create_dir_all(master_file.parent().ok_or("master parent missing")?)?;
            std::fs::create_dir_all(&cache_root)?;
            std::fs::copy(&fixture, &master_file)?;

            let master = crate::config::MasterConfig {
                exclude: Vec::new(),
                availability: Default::default(),
                id: "live-mounted-master".into(),
                master_type: crate::config::MasterType::Jellyfin,
                jellyfin: crate::config::JellyfinConfig {
                    url: base.into(),
                    api_key: api_key.into(),
                    user_id: user_id.into(),
                    request_timeout: Some("15s".into()),
                },
                path_mappings: vec![crate::config::PathMapping {
                    jellyfin: "/media".into(),
                    local: master_root.to_string_lossy().into_owned(),
                }],
            };
            let snapshot = crate::namespace_snapshot::scan(&master)?;
            std::fs::remove_file(&master_file)?;

            let wake_script = root.path().join("wake-master.sh");
            std::fs::write(
                &wake_script,
                format!(
                    "#!/bin/sh\nset -eu\nmkdir -p '{}' '{}'\ncp '{}' '{}'\n",
                    ready_dir.display(),
                    master_file.parent().unwrap().display(),
                    fixture.display(),
                    master_file.display(),
                ),
            )?;
            let mut permissions = std::fs::metadata(&wake_script)?.permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&wake_script, permissions)?;

            let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
                url: base.into(),
                api_key: api_key.into(),
                user_id: user_id.into(),
                request_timeout: Some("15s".into()),
            })?;
            let global = test_gate(
                tokio::runtime::Handle::current(),
                Duration::from_secs(45),
                vec![("live-mounted-master".into(), api)],
            );
            {
                let mut state = lock(&global.session_poll_state);
                state.idle_timeout = Duration::from_secs(60);
                state.poll_interval = Duration::from_millis(100);
            }
            let mount_gate = register_mount_on(&global, &format!("live-mounted-{version}"));

            let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
                crate::config::AvailabilityConfig {
                    enabled: true,
                    readiness: crate::config::ReadinessConfig {
                        timeout: "5s".into(),
                        poll_interval: "20ms".into(),
                        filesystem: crate::config::FilesystemReadinessConfig {
                            enabled: false,
                            ..Default::default()
                        },
                        command: Some(crate::config::CommandSpec {
                            program: "test".into(),
                            args: vec!["-d".into(), ready_dir.to_string_lossy().into_owned()],
                        }),
                    },
                    ..Default::default()
                },
            ));
            manager.register_master(
                "live-mounted-master",
                crate::config::MasterAvailabilityConfig {
                    enabled: true,
                    activation: vec![crate::config::ActivationTrigger::PlaybackMatch],
                    wake: Some(crate::config::LifecycleCommandConfig {
                        command: crate::config::CommandSpec {
                            program: wake_script.to_string_lossy().into_owned(),
                            args: Vec::new(),
                        },
                        timeout: "5s".into(),
                        automatic: crate::config::AutomaticCommandPolicy::Always,
                        manual: crate::config::ManualCommandPolicy::Enabled,
                        verify_command: None,
                        idle_delay: None,
                    }),
                    ..Default::default()
                },
                vec![ready_dir.clone()],
            );

            let poller = tokio::spawn(run_sessions_poller_with_interval(
                Arc::clone(&global),
                Arc::clone(&manager),
                Duration::from_millis(100),
            ));

            let cache_config = crate::config::CacheConfig {
                id: "live-mounted-cache".into(),
                path: cache_root.to_string_lossy().into_owned(),
                limits: None,
                placement: Default::default(),
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            };
            let cache = crate::cache::CacheStore::new(&cache_config);

            let staging_config = crate::config::CacheConfig {
                id: "live-mounted-staging".into(),
                path: staging_root.to_string_lossy().into_owned(),
                limits: None,
                placement: Default::default(),
                allow_duplicates: true,
                max_reconciliation_deletion_percentage: Default::default(),
                role: crate::config::CacheRole::Staging,
                staging: Some(crate::config::StagingConfig::default()),
            };
            let staging = crate::staging::StagingCache::new(
                &staging_config,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )?;

            let selected = vec![crate::selection::SelectedMedia {
                item_id: item_id.into(),
                path: jellyfin_path.into(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["live-mounted-test".into()],
            }];
            let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
            let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));
            let mut filesystem = crate::filesystem::ViewFilesystem::new_with_cache_stores(
                &master,
                cache.clone(),
                vec![cache],
                &selected,
                crate::filesystem::ViewFilesystemOptions {
                    read_refresh_tx,
                    read_completion_threshold: u64::MAX,
                    io_stats,
                    uid: 1000,
                    gid: 1000,
                },
            );
            filesystem.reload_master_namespace(&snapshot)?;
            let runtime = tokio::runtime::Handle::current();
            filesystem.set_availability_manager(Arc::clone(&manager), runtime);
            filesystem.set_staging(Some(Arc::clone(&staging)));
            filesystem.set_mount_playback_gate(Arc::clone(&mount_gate));

            let mut mount_config = fuser::Config::default();
            mount_config.n_threads = Some(4);
            mount_config.mount_options.push(fuser::MountOption::RO);
            mount_config.mount_options.push(fuser::MountOption::FSName(
                "jpc-live-mounted-playback-test".into(),
            ));
            let session_handle = fuser::spawn_mount(filesystem, &mount_root, &mount_config)?;

            // Ensure any previous session for this test item is stopped.
            report("/Sessions/Playing/Stopped", false).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let sessions = read_sessions().await?;
                let still_playing = sessions.as_array().is_some_and(|sessions| {
                    sessions.iter().any(|session| {
                        session
                            .get("NowPlayingItem")
                            .and_then(|item| item.get("Path"))
                            .and_then(serde_json::Value::as_str)
                            == Some(jellyfin_path)
                    })
                });
                if !still_playing {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "old playback session did not stop"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            let virtual_file = mount_root.join(relative);
            let read_path = virtual_file.clone();
            let (read_tx, read_rx) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let result = std::fs::read(read_path);
                let _ = read_tx.send(result);
            });

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while lock(&mount_gate.state).pending.is_empty() && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !lock(&mount_gate.state).pending.is_empty(),
                "mounted read did not enter the playback gate"
            );
            assert!(
                read_rx.try_recv().is_err(),
                "read completed without an active playback session"
            );
            assert!(
                !ready_dir.exists(),
                "master must not activate without playback"
            );

            report("/Sessions/Playing", true).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let sessions = read_sessions().await?;
                let paused = sessions.as_array().is_some_and(|sessions| {
                    sessions.iter().any(|session| {
                        session
                            .get("NowPlayingItem")
                            .and_then(|item| item.get("Path"))
                            .and_then(serde_json::Value::as_str)
                            == Some(jellyfin_path)
                            && session
                                .get("PlayState")
                                .and_then(|state| state.get("IsPaused"))
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                    })
                });
                poll_sessions_once(&global, &manager).await;
                if paused {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "paused Jellyfin session did not appear"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            assert_eq!(
                lock(&mount_gate.state).pending.len(),
                1,
                "paused playback must leave the mounted read pending"
            );
            assert!(
                read_rx.try_recv().is_err(),
                "paused playback must not complete the mounted read"
            );
            assert!(
                !ready_dir.exists(),
                "paused playback must not activate the master"
            );

            report("/Sessions/Playing/Progress", false).await?;
            let actual =
                tokio::task::spawn_blocking(move || read_rx.recv_timeout(Duration::from_secs(20)))
                    .await?
                    .map_err(|error| format!("mounted read did not complete: {error}"))??;
            assert_eq!(actual, expected_contents);
            reader.join().map_err(|_| "FUSE reader thread panicked")?;
            assert!(ready_dir.is_dir(), "master wake command did not run");

            let cache_relative = master
                .cache_relative_path(Path::new(jellyfin_path))
                .ok_or("could not map Jellyfin path to cache-relative path")?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let staged_path = loop {
                if let Some(path) = staging.lookup(&master.id, &cache_relative) {
                    break path;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "authorized FUSE read did not populate the staging cache"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert_eq!(std::fs::read(staged_path)?, expected_contents);
            assert!(lock(&mount_gate.state).pending.is_empty());

            let lease_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if manager.active_leases("live-mounted-master").await? == 0 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < lease_deadline,
                    "master lease was not released after the FUSE read"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            report("/Sessions/Playing/Stopped", false).await?;
            session_handle.umount_and_join()?;
            shutdown_mount_on(&global, &mount_gate.mount_id);
            poller.abort();

            eprintln!(
                "  real Jellyfin paused -> playing -> FUSE read -> staging copy: PASS ({version})"
            );
        }

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires a provisioned live Jellyfin integration-test server"]
    async fn live_jellyfin_playback_gate_tracks_real_session_transitions()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("tests/jellyfin/.data"));
        let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions =
            crate::jellyfin_test_support::selected_versions(selected_version.as_deref())?;

        for version in versions {
            eprintln!("Testing live playback gate against Jellyfin {version}");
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
                .json(&serde_json::json!({"Username": username, "Pw": password}))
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
                    ("IncludeItemTypes", "Movie"),
                    ("Fields", "Path,MediaSources"),
                    ("Limit", "100"),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let movie = items["Items"]
                .as_array()
                .and_then(|items| {
                    items.iter().find(|item| {
                        item["Path"]
                            .as_str()
                            .is_some_and(|path| path.ends_with("JPC Test Movie (2020).mp4"))
                    })
                })
                .ok_or("JPC test movie missing")?;
            let item_id = movie["Id"].as_str().ok_or("movie ID missing")?;
            let path = movie["Path"].as_str().ok_or("movie path missing")?;
            let source_id = movie["MediaSources"][0]["Id"]
                .as_str()
                .ok_or("movie media source ID missing")?;
            let play_session_id = format!(
                "jpc-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );
            let report = |endpoint: &'static str, paused: bool| {
                let client = client.clone();
                let url = format!("{base}{endpoint}");
                let authorization = format!("{client_header}, Token=\"{user_token}\"");
                let item_id = item_id.to_owned();
                let source_id = source_id.to_owned();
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

            let api = crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
                url: base.to_owned(),
                api_key: api_key.to_owned(),
                user_id: user_id.to_owned(),
                request_timeout: Some("15s".into()),
            })?;
            let global = test_gate(
                tokio::runtime::Handle::current(),
                Duration::from_secs(45),
                vec![("live-master".into(), api)],
            );

            let episode_refresh_api =
                crate::jellyfin::JellyfinApi::new(&crate::config::JellyfinConfig {
                    url: base.to_owned(),
                    api_key: api_key.to_owned(),
                    user_id: user_id.to_owned(),
                    request_timeout: Some("15s".into()),
                })?;
            let (playback_item_tx, mut playback_item_rx) = tokio::sync::mpsc::unbounded_channel();

            *lock(&global.episode_refresh_poll_apis) =
                Arc::new(vec![("live-master".into(), episode_refresh_api)]);
            *lock(&global.episode_refresh_tx) = Some(playback_item_tx);

            {
                let mut state = lock(&global.session_poll_state);
                state.idle_timeout = Duration::from_secs(60);
                state.poll_interval = Duration::from_secs(2);
            }
            let mount = register_mount_on(&global, &format!("live-{version}"));
            let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
                crate::config::AvailabilityConfig {
                    enabled: true,
                    readiness: crate::config::ReadinessConfig {
                        filesystem: crate::config::FilesystemReadinessConfig {
                            enabled: false,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ));
            manager.register_master(
                "live-master",
                crate::config::MasterAvailabilityConfig {
                    enabled: true,
                    activation: vec![crate::config::ActivationTrigger::PlaybackMatch],
                    ..Default::default()
                },
                Vec::new(),
            );

            let make_waiter = || {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let callback: DeferredReply = Box::new(move |result| {
                    let _ = tx.send(result);
                });
                (callback, rx)
            };
            let (callback, receiver) = make_waiter();
            assert!(matches!(
                defer_read_on(&global, &mount, "live-master", Path::new(path), callback),
                Admission::Queued(_)
            ));

            // No session: the read remains pending.
            poll_sessions_once(&global, &manager).await;
            assert_eq!(lock(&mount.state).pending.len(), 1);
            assert!(!has_active_session_in_state(
                &lock(&global.session_poll_state),
                "live-master",
                Path::new(path)
            ));

            report("/Sessions/Playing", true).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                poll_sessions_once(&global, &manager).await;
                let payload: serde_json::Value = client
                    .get(format!("{base}/Sessions"))
                    .header("Authorization", format!("MediaBrowser Token=\"{api_key}\""))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                if payload.as_array().is_some_and(|sessions| {
                    sessions.iter().any(|session| {
                        session
                            .get("NowPlayingItem")
                            .and_then(|item| item.get("Path"))
                            .and_then(serde_json::Value::as_str)
                            == Some(path)
                            && session
                                .get("PlayState")
                                .and_then(|state| state.get("IsPaused"))
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                    })
                }) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "paused session did not appear"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            poll_sessions_once(&global, &manager).await;
            assert_eq!(
                lock(&mount.state).pending.len(),
                1,
                "paused playback must not release the read"
            );
            assert!(!has_active_session_in_state(
                &lock(&global.session_poll_state),
                "live-master",
                Path::new(path)
            ));
            assert!(
                playback_item_rx.try_recv().is_err(),
                "paused playback must not emit an episode observation"
            );

            let (wrong_callback, mut wrong_receiver) = make_waiter();
            let wrong_path = format!("{path}.wrong-path");
            assert!(matches!(
                defer_read_on(
                    &global,
                    &mount,
                    "live-master",
                    Path::new(&wrong_path),
                    wrong_callback
                ),
                Admission::Queued(_)
            ));

            report("/Sessions/Playing/Progress", false).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                poll_sessions_once(&global, &manager).await;
                if !lock(&mount.state).pending.contains_key(&RequestKey {
                    master_id: "live-master".into(),
                    jellyfin_path: path.to_owned(),
                }) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "unpaused session did not release matching read"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let result = receiver
                .await?
                .map_err(|error| format!("deferred read failed: {error}"))?;
            drop(result);
            assert_eq!(
                lock(&mount.state).pending.len(),
                1,
                "a different path must remain pending"
            );
            assert!(wrong_receiver.try_recv().is_err());

            let observation = playback_item_rx
                .try_recv()
                .expect("resumed playback must emit an episode observation");
            assert_eq!(observation.master_id, "live-master");
            assert_eq!(observation.item_ids, vec![item_id.to_owned()]);

            poll_sessions_once(&global, &manager).await;
            assert!(
                playback_item_rx.try_recv().is_err(),
                "continued playback must not emit a duplicate observation"
            );

            report("/Sessions/Playing/Stopped", false).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let payload: serde_json::Value = client
                    .get(format!("{base}/Sessions"))
                    .header("Authorization", format!("MediaBrowser Token=\"{api_key}\""))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                if payload.as_array().is_some_and(|sessions| {
                    !sessions.iter().any(|session| {
                        session
                            .get("NowPlayingItem")
                            .and_then(|item| item.get("Path"))
                            .and_then(serde_json::Value::as_str)
                            == Some(path)
                    })
                }) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "stopped session remained visible"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            poll_sessions_once(&global, &manager).await;
            assert!(
                playback_item_rx.try_recv().is_err(),
                "stopped playback must not emit an episode observation"
            );

            let (stopped_callback, mut stopped_receiver) = make_waiter();
            assert!(matches!(
                defer_read_on(
                    &global,
                    &mount,
                    "live-master",
                    Path::new(path),
                    stopped_callback
                ),
                Admission::Queued(_)
            ));
            poll_sessions_once(&global, &manager).await;
            assert_eq!(
                lock(&mount.state).pending.len(),
                2,
                "stopped playback must not release a new read"
            );
            assert!(stopped_receiver.try_recv().is_err());

            report("/Sessions/Playing", false).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                poll_sessions_once(&global, &manager).await;

                if let Ok(observation) = playback_item_rx.try_recv() {
                    assert_eq!(observation.master_id, "live-master");
                    assert_eq!(observation.item_ids, vec![item_id.to_owned()]);
                    break;
                }

                assert!(
                    tokio::time::Instant::now() < deadline,
                    "restarted playback did not emit a new episode observation"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            report("/Sessions/Playing/Stopped", false).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                poll_sessions_once(&global, &manager).await;
                let active = lock(&global.episode_refresh_active_items)
                    .get("live-master")
                    .is_some_and(|items| !items.is_empty());

                if !active {
                    break;
                }

                assert!(
                    tokio::time::Instant::now() < deadline,
                    "final stopped session did not clear observer state"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }

            shutdown_mount_on(&global, &mount.mount_id);
            drop(wrong_receiver);
            drop(stopped_receiver);
            eprintln!(
                "  deferred reads and episode observer: paused / playing / duplicate suppression / stop / restart: PASS"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod episode_refresh_item_history_tests {
    use super::*;

    #[test]
    fn item_history_survives_idle_but_empty_sessions_reset_it() {
        let mut active = HashMap::new();
        let mut history = HashMap::new();
        let now = std::time::Instant::now();

        let first = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            now,
        );
        assert_eq!(first, ["episode-1"]);

        active.remove("master");
        let resumed = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            now,
        );
        assert!(resumed.is_empty());

        update_episode_refresh_items("master", HashSet::new(), &mut active, &mut history, now);
        let restarted = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            now,
        );
        assert_eq!(restarted, ["episode-1"]);
    }

    #[test]
    fn item_history_expires_after_ttl_without_empty_session_response() {
        let mut active = HashMap::new();
        let mut history = HashMap::new();
        let first_seen = std::time::Instant::now();

        let first = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            first_seen,
        );
        assert_eq!(first, ["episode-1"]);

        // A successful observation just before expiry refreshes the TTL.
        active.remove("master");
        let observed_again =
            first_seen + EPISODE_REFRESH_ITEM_HISTORY_TTL - std::time::Duration::from_secs(1);
        let suppressed = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            observed_again,
        );
        assert!(suppressed.is_empty());

        // The item becomes eligible after six hours without another observation.
        active.remove("master");
        let after_expiry = observed_again + EPISODE_REFRESH_ITEM_HISTORY_TTL;
        let replay = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            after_expiry,
        );
        assert_eq!(replay, ["episode-1"]);
    }

    #[test]
    fn item_history_is_bounded_and_evicts_oldest_items() {
        let mut active = HashMap::new();
        let mut history = HashMap::new();
        let now = std::time::Instant::now();

        for index in 0..=MAX_EPISODE_REFRESH_ITEM_HISTORY_PER_MASTER {
            let item_id = format!("episode-{index}");
            let emitted = update_episode_refresh_items(
                "master",
                HashSet::from([item_id.clone()]),
                &mut active,
                &mut history,
                now,
            );
            assert_eq!(emitted, [item_id]);
        }

        let remembered = history.get("master").unwrap();
        assert_eq!(
            remembered.len(),
            MAX_EPISODE_REFRESH_ITEM_HISTORY_PER_MASTER
        );
        assert_eq!(
            remembered.front().map(|(id, _)| id.as_str()),
            Some("episode-1")
        );

        let evicted = update_episode_refresh_items(
            "master",
            HashSet::from(["episode-0".to_owned()]),
            &mut active,
            &mut history,
            now,
        );
        assert_eq!(evicted, ["episode-0"]);
    }

    #[test]
    fn item_history_is_isolated_per_master() {
        let mut active = HashMap::new();
        let mut history = HashMap::new();
        let now = std::time::Instant::now();

        update_episode_refresh_items(
            "master-a",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            now,
        );
        let other_master = update_episode_refresh_items(
            "master-b",
            HashSet::from(["episode-1".to_owned()]),
            &mut active,
            &mut history,
            now,
        );
        assert_eq!(other_master, ["episode-1"]);
    }
}
