//! Staging caches.
//!
//! A staging cache holds files copied on demand while a master is being read.
//! When an uncached file is opened from the master, a background copy is made
//! from the *same open descriptor* the reader uses. When the copy completes,
//! every open handle for that file is switched to the staged copy without the
//! reader noticing (reads are positional, so no seek state moves), and the
//! master leases those handles held are released. If the master has an idle
//! deactivation delay configured, it can then be shut down.
//!
//! Staged files are evicted by least-recent read access, are never touched by
//! selection-based reconciliation, and are promoted into a policy cache when a
//! rule later selects them (see `StagingCache::try_promote`).
//!
//! Locking order: `StagingCache::inner` before `CopyJob::handles`. No lock is
//! held while a file is copied.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tracing::{debug, error, info, warn};

use crate::cache::{CacheStore, modified_times_match, modified_times_match_timestamp};
use crate::config::{
    CacheConfig, Config, ParsedCacheLimits, ParsedStagingConfig, StagingCloseAction,
};
use crate::io_stats::SharedIoStats;
use crate::master_availability::MasterAvailabilityManager;

const COPY_CHUNK_BYTES: usize = 1024 * 1024;
const ACCESS_TIME_PERSIST_INTERVAL: Duration = Duration::from_secs(60);

/// `(master id, cache-relative path)`
pub type StagingKey = (String, PathBuf);

fn lock<'a, T>(mutex: &'a Mutex<T>, name: &'static str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        error!("Recovering poisoned mutex: {name}");
        poisoned.into_inner()
    })
}

// ---------------------------------------------------------------------------
// Master lease guard
// ---------------------------------------------------------------------------

/// Holds one master file lease and releases it when dropped.
///
/// `release_blocking` releases immediately from a non-async thread (the FUSE
/// `release` callback). Dropping without it releases on the runtime, so a lease
/// can never leak when the last reference is dropped from any thread.
pub struct MasterLeaseGuard {
    manager: Arc<MasterAvailabilityManager>,
    runtime: tokio::runtime::Handle,
    master_id: String,
    released: AtomicBool,
}

impl MasterLeaseGuard {
    pub fn new(
        manager: Arc<MasterAvailabilityManager>,
        runtime: tokio::runtime::Handle,
        master_id: String,
    ) -> Self {
        Self {
            manager,
            runtime,
            master_id,
            released: AtomicBool::new(false),
        }
    }

    /// Release now. Must not be called from inside an async runtime thread.
    pub fn release_blocking(self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }

        if let Err(error) = self
            .runtime
            .block_on(self.manager.release_lease(&self.master_id))
        {
            error!(
                "Could not release master lease for '{}': {}",
                self.master_id, error
            );
        }
    }
}

impl Drop for MasterLeaseGuard {
    fn drop(&mut self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }

        let manager = Arc::clone(&self.manager);
        let master_id = self.master_id.clone();

        self.runtime.spawn(async move {
            if let Err(error) = manager.release_lease(&master_id).await {
                error!(
                    "Could not release master lease for '{}': {}",
                    master_id, error
                );
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Open-handle backing
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct BackingState {
    file: Arc<File>,
    source: &'static str,
    lease: Option<Arc<MasterLeaseGuard>>,
    staged: Option<Arc<StagedOpenGuard>>,
}

/// What a reader sees for one read. Holding it keeps the lease (and staged
/// file open-count) alive until the read finishes, so a hot swap can never
/// let the master be deactivated under an in-flight read.
pub struct ReadView {
    pub file: Arc<File>,
    pub source: &'static str,
    _lease: Option<Arc<MasterLeaseGuard>>,
    _staged: Option<Arc<StagedOpenGuard>>,
}

/// The swappable content source of one FUSE file handle.
pub struct HandleBacking {
    state: RwLock<BackingState>,
    ticket: Mutex<Option<JobTicket>>,
    authorized: AtomicBool,
    last_authorization_check: Mutex<Option<Instant>>,
    last_staging_attempt: Mutex<Option<Instant>>,
    last_relevant_request: Mutex<Option<Instant>>,
}

impl HandleBacking {
    pub fn new(
        file: Arc<File>,
        source: &'static str,
        lease: Option<MasterLeaseGuard>,
        staged: Option<StagedOpenGuard>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(BackingState {
                file,
                source,
                lease: lease.map(Arc::new),
                staged: staged.map(Arc::new),
            }),
            ticket: Mutex::new(None),
            authorized: AtomicBool::new(false),
            last_authorization_check: Mutex::new(None),
            last_staging_attempt: Mutex::new(None),
            last_relevant_request: Mutex::new(None),
        })
    }

    /// Construct a backing that shares an existing master lease.
    ///
    /// Deferred playback opens use this so the deferred handle, backing, and
    /// in-flight read views all keep the same lease alive.
    pub fn new_with_shared_lease(
        file: Arc<File>,
        source: &'static str,
        lease: Option<Arc<MasterLeaseGuard>>,
        staged: Option<StagedOpenGuard>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(BackingState {
                file,
                source,
                lease,
                staged: staged.map(Arc::new),
            }),
            ticket: Mutex::new(None),
            authorized: AtomicBool::new(false),
            last_authorization_check: Mutex::new(None),
            last_staging_attempt: Mutex::new(None),
            last_relevant_request: Mutex::new(None),
        })
    }

    pub fn current(&self) -> ReadView {
        let state = self
            .state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        ReadView {
            file: Arc::clone(&state.file),
            source: state.source,
            _lease: state.lease.clone(),
            _staged: state.staged.clone(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn source(&self) -> &'static str {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .source
    }

    pub fn set_ticket(&self, ticket: JobTicket) {
        *lock(&self.ticket, "HandleBacking.ticket") = Some(ticket);
    }

    /// Whether this handle has already passed playback authorization.
    pub fn is_authorized(&self) -> bool {
        self.authorized.load(Ordering::Acquire)
    }

    /// Begin an authorization check, throttled independently for this handle.
    pub fn try_begin_authorization_check(&self) -> bool {
        self.try_begin_authorization_check_at(Instant::now())
    }

    fn try_begin_authorization_check_at(&self, now: Instant) -> bool {
        if self.authorized.load(Ordering::Acquire) {
            return false;
        }

        const RECHECK_INTERVAL: Duration = Duration::from_secs(1);
        let mut last = lock(
            &self.last_authorization_check,
            "HandleBacking.last_authorization_check",
        );

        if self.authorized.load(Ordering::Acquire) {
            return false;
        }

        if last.is_some_and(|previous| now.duration_since(previous) < RECHECK_INTERVAL) {
            return false;
        }

        *last = Some(now);
        true
    }

    /// Cache successful authorization for the lifetime of this handle.
    /// Begin a staging attempt, throttled independently for this handle.
    ///
    /// Unlike playback authorization, staging may need to be retried after
    /// a skipped attempt. Limit those retries to one per second per handle.
    pub fn try_begin_staging_attempt(&self) -> bool {
        self.try_begin_staging_attempt_at(Instant::now())
    }

    fn try_begin_staging_attempt_at(&self, now: Instant) -> bool {
        const RETRY_INTERVAL: Duration = Duration::from_secs(1);
        let mut last = lock(
            &self.last_staging_attempt,
            "HandleBacking.last_staging_attempt",
        );

        if last.is_some_and(|previous| now.duration_since(previous) < RETRY_INTERVAL) {
            return false;
        }

        *last = Some(now);
        true
    }

    /// Begin recording relevant read activity, throttled independently
    /// from authorization and staging attempts.
    pub fn try_begin_relevant_request(&self) -> bool {
        self.try_begin_relevant_request_at(Instant::now())
    }

    fn try_begin_relevant_request_at(&self, now: Instant) -> bool {
        const RELEVANT_REQUEST_INTERVAL: Duration = Duration::from_secs(1);
        let mut last = lock(
            &self.last_relevant_request,
            "HandleBacking.last_relevant_request",
        );

        if last.is_some_and(|previous| now.duration_since(previous) < RELEVANT_REQUEST_INTERVAL) {
            return false;
        }

        *last = Some(now);
        true
    }

    pub fn mark_authorized(&self) {
        self.authorized.store(true, Ordering::Release);
    }

    /// Whether this handle is already registered with a staging copy.
    pub fn has_ticket(&self) -> bool {
        lock(&self.ticket, "HandleBacking.ticket").is_some()
    }

    /// Clear this handle's ticket only if it still belongs to the given job.
    fn clear_ticket_for(&self, job: &Arc<CopyJob>) {
        let ticket = {
            let mut current = lock(&self.ticket, "HandleBacking.ticket");
            if current
                .as_ref()
                .is_some_and(|ticket| Arc::ptr_eq(&ticket.job, job))
            {
                current.take()
            } else {
                None
            }
        };
        drop(ticket);
    }

    /// Switch this handle to a staged copy and drop its master lease.
    fn swap_to(&self, file: Arc<File>, staged: StagedOpenGuard) {
        let previous = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            std::mem::replace(
                &mut *state,
                BackingState {
                    file,
                    source: "cache",
                    lease: None,
                    staged: Some(Arc::new(staged)),
                },
            )
        };

        // Dropped outside the lock. In-flight reads that cloned the previous
        // lease keep it alive until they complete.
        drop(previous);

        let ticket = lock(&self.ticket, "HandleBacking.ticket").take();
        drop(ticket);
    }

    /// Release the master lease synchronously when no read still shares it.
    /// Called from the FUSE `release` callback.
    pub fn release_now(&self) {
        let lease = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.lease.take()
        };

        if let Some(lease) = lease {
            match Arc::try_unwrap(lease) {
                Ok(guard) => guard.release_blocking(),
                Err(shared) => drop(shared),
            }
        }

        let ticket = lock(&self.ticket, "HandleBacking.ticket").take();
        drop(ticket);
    }
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StagingStats {
    started: AtomicU64,
    completed: AtomicU64,
    failed: AtomicU64,
    cancelled: AtomicU64,
    skipped: AtomicU64,
    handles_swapped: AtomicU64,
    bytes_copied: AtomicU64,
    evictions: AtomicU64,
    promotions: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StagingMasterStatus {
    pub id: String,
    pub idle_seconds: Option<u64>,
    pub idle_deactivations: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StagingCacheSnapshot {
    pub id: String,
    pub path: String,
    pub copies_started: u64,
    pub copies_completed: u64,
    pub copies_failed: u64,
    pub copies_cancelled: u64,
    pub copies_skipped: u64,
    pub copies_in_progress: usize,
    pub handles_swapped: u64,
    pub bytes_copied: u64,
    pub evictions: u64,
    pub promotions: u64,
    pub staged_files: usize,
    pub staged_bytes: u64,
    pub last_error: Option<String>,
    pub masters: Vec<StagingMasterStatus>,
}

// ---------------------------------------------------------------------------
// Staging cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Backoff,
    Busy,
    TooLarge,
    NoSpace,
    ThreadSpawn,
    Lease,
}

pub enum StartOutcome {
    /// A new background copy was started and the handle attached to it.
    Started,
    /// An existing copy for the same file was joined.
    Attached,
    /// No copy; the handle keeps reading from the master.
    Skipped(SkipReason),
}

struct IndexEntry {
    size: u64,
    modified: SystemTime,
    last_access: SystemTime,
    open_count: usize,
    atime_persisted_at: Instant,
}

#[derive(Default)]
struct StagingInner {
    index: HashMap<StagingKey, IndexEntry>,
    total_bytes: u64,
    jobs: HashMap<StagingKey, Arc<CopyJob>>,
    reserved_bytes: u64,
    failures: HashMap<StagingKey, Instant>,
    last_error: Option<String>,
}

struct StagingSettings {
    limits: ParsedCacheLimits,
    staging: ParsedStagingConfig,
    deletion_limit: crate::config::ReconciliationDeletionLimit,
}

pub type AutoRefreshCallback = Arc<dyn Fn(Option<MasterLeaseGuard>) + Send + Sync>;

struct CopyJob {
    key: StagingKey,
    size: u64,
    handles: Mutex<Vec<Weak<HandleBacking>>>,
    attached: AtomicUsize,
    cancel: AtomicBool,
    auto_refresh: Mutex<Option<AutoRefreshCallback>>,
}

/// Keeps a handle registered with a running copy. Dropping it (handle
/// released, or swapped) deregisters the handle; with
/// `on_all_handles_closed: cancel` the last deregistration cancels the copy.
pub struct JobTicket {
    job: Arc<CopyJob>,
    cache: Arc<StagingCache>,
}

impl Drop for JobTicket {
    fn drop(&mut self) {
        let previous = self.job.attached.fetch_sub(1, Ordering::SeqCst);

        if previous == 1
            && self.cache.settings().staging.on_all_handles_closed == StagingCloseAction::Cancel
        {
            self.job.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// Counts an open handle on a staged file so LRU eviction skips it; updates
/// last access when dropped.
pub struct StagedOpenGuard {
    cache: Arc<StagingCache>,
    key: StagingKey,
}

impl StagedOpenGuard {
    /// Guard for a handle whose open count the caller already incremented.
    fn counted(cache: Arc<StagingCache>, key: StagingKey) -> Self {
        Self { cache, key }
    }
}

impl Drop for StagedOpenGuard {
    fn drop(&mut self) {
        self.cache.note_closed(&self.key);
    }
}

pub struct CopyRequest {
    pub master_id: String,
    pub relative_path: PathBuf,
    /// Descriptor the reader uses; the copier reads from it with `read_at`.
    pub source: Arc<File>,
    pub size: u64,
    pub modified: SystemTime,
    pub backing: Arc<HandleBacking>,
    pub io_stats: SharedIoStats,
    pub auto_refresh: Option<AutoRefreshCallback>,
}

pub struct StagingCache {
    id: String,
    store: CacheStore,
    settings: RwLock<StagingSettings>,
    inner: Mutex<StagingInner>,
    stats: StagingStats,
    rate_next: Mutex<Instant>,
    served_masters: Mutex<HashSet<String>>,
    shutdown: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromoteOutcome {
    NotStaged,
    Moved,
    Copied,
}

impl StagingCache {
    /// Remove failure records whose staging retry backoff has expired.
    pub fn prune_expired_failures(&self) -> usize {
        let failure_backoff = self.settings().staging.failure_backoff;
        let mut inner = lock(&self.inner, "StagingCache.inner");
        let previous = inner.failures.len();
        inner
            .failures
            .retain(|_, failed_at| failed_at.elapsed() < failure_backoff);
        previous - inner.failures.len()
    }

    pub fn new(config: &CacheConfig, shutdown: Arc<AtomicBool>) -> Result<Arc<Self>, String> {
        let settings = Self::parse_settings(config)?;
        let store = CacheStore::new(config);

        store
            .ensure_exists()
            .map_err(|error| format!("cannot create staging cache '{}': {error}", config.id))?;

        match store.cleanup_temporary_copies() {
            Ok(0) => {}
            Ok(removed) => info!(
                "Removed {removed} abandoned temporary copy file(s) from staging cache '{}'.",
                config.id
            ),
            Err(error) => warn!(
                "Could not clean temporary files in staging cache '{}': {error}",
                config.id
            ),
        }

        let cache = Arc::new(Self {
            id: config.id.clone(),
            store,
            settings: RwLock::new(settings),
            inner: Mutex::new(StagingInner::default()),
            stats: StagingStats::default(),
            rate_next: Mutex::new(Instant::now()),
            served_masters: Mutex::new(HashSet::new()),
            shutdown,
        });

        if let Err(error) = cache.rescan() {
            warn!("Could not scan staging cache '{}': {error}", cache.id);
        }

        Ok(cache)
    }

    fn parse_settings(config: &CacheConfig) -> Result<StagingSettings, String> {
        let limits = match &config.limits {
            Some(limits) => ParsedCacheLimits::try_from(limits)?,
            None => ParsedCacheLimits::default(),
        };

        Ok(StagingSettings {
            limits,
            staging: config.staging_settings()?,
            deletion_limit: config.max_reconciliation_deletion_percentage,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.store.path
    }

    fn settings(&self) -> std::sync::RwLockReadGuard<'_, StagingSettings> {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Apply changed limits and copy settings without recreating the cache.
    pub fn update_config(&self, config: &CacheConfig) -> Result<(), String> {
        let settings = Self::parse_settings(config)?;
        *self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings;
        Ok(())
    }

    pub fn set_served_masters(&self, masters: HashSet<String>) {
        *lock(&self.served_masters, "StagingCache.served_masters") = masters;
    }

    /// Path of a staged copy, if one exists on disk.
    pub fn lookup(&self, master_id: &str, relative_path: &Path) -> Option<PathBuf> {
        self.store
            .contains(master_id, relative_path)
            .then(|| self.store.path_for(master_id, relative_path))
    }

    /// Rebuild the in-memory index from disk, keeping open counts and access
    /// times of files that are still present.
    pub fn rescan(&self) -> std::io::Result<()> {
        let files = self.store.cached_files()?;
        let mut inner = lock(&self.inner, "StagingCache.inner");
        let mut index = HashMap::with_capacity(files.len());
        let mut total = 0u64;

        for file in files {
            let key = (file.master_id.clone(), file.relative_path.clone());
            let path = self.store.path_for(&file.master_id, &file.relative_path);

            let (open_count, last_access) = match inner.index.get(&key) {
                Some(existing) => (existing.open_count, existing.last_access),
                None => (
                    0,
                    std::fs::metadata(&path)
                        .and_then(|metadata| metadata.accessed())
                        .unwrap_or(file.modified),
                ),
            };

            total = total.saturating_add(file.size);
            index.insert(
                key,
                IndexEntry {
                    size: file.size,
                    modified: file.modified,
                    last_access,
                    open_count,
                    atime_persisted_at: Instant::now(),
                },
            );
        }

        inner.index = index;
        inner.total_bytes = total;
        Ok(())
    }

    /// Mark a staged file as opened for reading. Returns `None` when no staged
    /// copy exists.
    pub fn open_staged(
        self: &Arc<Self>,
        master_id: &str,
        relative_path: &Path,
    ) -> Option<StagedOpenGuard> {
        let key = (master_id.to_string(), relative_path.to_path_buf());
        let path = self.store.path_for(master_id, relative_path);
        let mut inner = lock(&self.inner, "StagingCache.inner");

        if !inner.index.contains_key(&key) {
            // Present on disk but not indexed (for example copied by another
            // process lifetime): index it now.
            let metadata = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
            let size = metadata.len();

            inner.total_bytes = inner.total_bytes.saturating_add(size);
            inner.index.insert(
                key.clone(),
                IndexEntry {
                    size,
                    modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                    last_access: SystemTime::now(),
                    open_count: 0,
                    // Due immediately: persist the access time on first open.
                    atime_persisted_at: Instant::now()
                        .checked_sub(ACCESS_TIME_PERSIST_INTERVAL)
                        .unwrap_or_else(Instant::now),
                },
            );
        }

        let entry = inner.index.get_mut(&key)?;
        entry.open_count += 1;
        Self::touch_entry(&path, entry);

        Some(StagedOpenGuard {
            cache: Arc::clone(self),
            key,
        })
    }

    fn note_closed(&self, key: &StagingKey) {
        let path = self.store.path_for(&key.0, &key.1);
        let mut inner = lock(&self.inner, "StagingCache.inner");

        if let Some(entry) = inner.index.get_mut(key) {
            entry.open_count = entry.open_count.saturating_sub(1);
            Self::touch_entry(&path, entry);
        }
    }

    /// Record a read access. The persisted access time is refreshed at most
    /// once per interval; mtime is never changed because it is the validity
    /// marker for the staged copy.
    fn touch_entry(path: &Path, entry: &mut IndexEntry) {
        let now = SystemTime::now();
        entry.last_access = now;

        if entry.atime_persisted_at.elapsed() >= ACCESS_TIME_PERSIST_INTERVAL {
            entry.atime_persisted_at = Instant::now();

            if let Err(error) = std::fs::File::open(path)
                .and_then(|file| file.set_times(std::fs::FileTimes::new().set_accessed(now)))
            {
                debug!(
                    "Could not persist access time for {}: {error}",
                    path.display()
                );
            }
        }
    }

    // ----- demand copy ------------------------------------------------------

    /// Start (or join) a background copy of an uncached file that is being
    /// read from the master.
    ///
    /// `acquire_lease` is called only when a new copy actually starts; the
    /// copy holds that lease until it finishes so the master stays up.
    pub fn start_or_attach(
        self: &Arc<Self>,
        request: CopyRequest,
        acquire_lease: &dyn Fn() -> Result<Option<MasterLeaseGuard>, String>,
    ) -> StartOutcome {
        let key = (request.master_id.clone(), request.relative_path.clone());
        let mut inner = lock(&self.inner, "StagingCache.inner");

        if let Some(job) = inner.jobs.get(&key).cloned() {
            if job.cancel.load(Ordering::SeqCst) {
                return self.skip(SkipReason::Busy);
            }

            let newly_attached = {
                let mut handles = lock(&job.handles, "CopyJob.handles");
                let backing = Arc::downgrade(&request.backing);
                if handles.iter().any(|existing| existing.ptr_eq(&backing)) {
                    false
                } else {
                    handles.push(backing);
                    true
                }
            };

            if newly_attached {
                job.attached.fetch_add(1, Ordering::SeqCst);
                request.backing.set_ticket(JobTicket {
                    job: Arc::clone(&job),
                    cache: Arc::clone(self),
                });
            }

            if let Some(callback) = request.auto_refresh {
                let mut auto_refresh = lock(&job.auto_refresh, "CopyJob.auto_refresh");
                if auto_refresh.is_none() {
                    *auto_refresh = Some(callback);
                }
            }

            return StartOutcome::Attached;
        }

        let settings = self.settings();
        let (limits, staging) = (settings.limits.clone(), settings.staging);
        drop(settings);

        if let Some(failed_at) = inner.failures.get(&key)
            && failed_at.elapsed() < staging.failure_backoff
        {
            return self.skip(SkipReason::Backoff);
        }

        if inner.jobs.len() >= staging.max_concurrent_copies {
            return self.skip(SkipReason::Busy);
        }

        // A stale staged copy of this file is replaced by the new copy.
        if inner.index.contains_key(&key) {
            self.evict_locked(&mut inner, &key);
        }

        if let Err(reason) = self.make_room_locked(&mut inner, request.size, &limits) {
            return self.skip(reason);
        }

        // Register the job before taking the master lease. The lease can wait
        // for a master activation, and no lock may be held while it does.
        let job = Arc::new(CopyJob {
            key: key.clone(),
            size: request.size,
            handles: Mutex::new(vec![Arc::downgrade(&request.backing)]),
            attached: AtomicUsize::new(1),
            cancel: AtomicBool::new(false),
            auto_refresh: Mutex::new(request.auto_refresh),
        });

        request.backing.set_ticket(JobTicket {
            job: Arc::clone(&job),
            cache: Arc::clone(self),
        });

        inner.reserved_bytes = inner.reserved_bytes.saturating_add(request.size);
        inner.jobs.insert(key.clone(), Arc::clone(&job));
        self.stats.started.fetch_add(1, Ordering::Relaxed);
        drop(inner);

        let lease = match acquire_lease() {
            Ok(lease) => lease,
            Err(error) => {
                warn!(
                    "Not staging '{}': could not take a master lease: {error}",
                    key.1.display()
                );
                self.finish_unsuccessful(&job, None);
                self.stats.started.fetch_sub(1, Ordering::Relaxed);
                return self.skip(SkipReason::Lease);
            }
        };

        let cache = Arc::clone(self);
        let thread_job = Arc::clone(&job);
        let source = request.source;
        let modified = request.modified;
        let io_stats = request.io_stats;
        let name = format!("jpc-stage-{}", self.id);

        let spawn = std::thread::Builder::new().name(name).spawn(move || {
            cache.run_copy(thread_job, source, modified, lease, io_stats);
        });

        if let Err(error) = spawn {
            error!("Could not start staging copy thread: {error}");
            self.finish_unsuccessful(&job, None);
            self.stats.started.fetch_sub(1, Ordering::Relaxed);
            return self.skip(SkipReason::ThreadSpawn);
        }

        StartOutcome::Started
    }

    fn skip(&self, reason: SkipReason) -> StartOutcome {
        self.stats.skipped.fetch_add(1, Ordering::Relaxed);
        debug!("Staging copy skipped in '{}': {reason:?}", self.id);
        StartOutcome::Skipped(reason)
    }

    fn should_cancel(&self, job: &CopyJob) -> bool {
        job.cancel.load(Ordering::SeqCst) || self.shutdown.load(Ordering::Relaxed)
    }

    fn throttle(&self, bytes: u64) {
        let Some(limit) = self.settings().staging.copy_rate_limit else {
            return;
        };

        let duration = Duration::from_secs_f64(bytes as f64 / limit as f64);

        let wait = {
            let mut next = lock(&self.rate_next, "StagingCache.rate_next");
            let now = Instant::now();
            let start = (*next).max(now);
            *next = start + duration;
            start.saturating_duration_since(now)
        };

        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }

    fn run_copy(
        self: Arc<Self>,
        job: Arc<CopyJob>,
        source: Arc<File>,
        modified: SystemTime,
        mut lease: Option<MasterLeaseGuard>,
        io_stats: SharedIoStats,
    ) {
        let started = Instant::now();
        let result = self.copy_to_staging(&job, &source, modified);
        let elapsed = started.elapsed();

        match result {
            Ok(file) => {
                self.finish_success(&job, file, modified);
                let callback = lock(&job.auto_refresh, "CopyJob.auto_refresh").take();
                if let Some(callback) = callback {
                    callback(lease.take());
                }
                self.stats.completed.fetch_add(1, Ordering::Relaxed);
                self.stats
                    .bytes_copied
                    .fetch_add(job.size, Ordering::Relaxed);

                let mut stats = crate::io_stats::lock_stats(&io_stats);
                stats.files_copied += 1;
                stats.bytes_copied += job.size;
                stats.copy_time += elapsed;

                info!(
                    "Staged '{}' ({} bytes) in {:?}.",
                    job.key.1.display(),
                    job.size,
                    elapsed
                );
            }
            Err(CopyError::Cancelled) => {
                self.finish_unsuccessful(&job, None);
                self.stats.cancelled.fetch_add(1, Ordering::Relaxed);
                info!("Staging copy of '{}' cancelled.", job.key.1.display());
            }
            Err(CopyError::Failed(message)) => {
                warn!(
                    "Staging copy of '{}' failed: {message}",
                    job.key.1.display()
                );
                self.finish_unsuccessful(&job, Some(message));
                self.stats.failed.fetch_add(1, Ordering::Relaxed);
                crate::io_stats::lock_stats(&io_stats).copy_errors += 1;
            }
        }

        // The copy's own master lease ends here, after any hot swap.
        drop(lease);
    }

    fn copy_to_staging(
        &self,
        job: &CopyJob,
        source: &File,
        modified: SystemTime,
    ) -> Result<Arc<File>, CopyError> {
        let (master_id, relative) = (&job.key.0, &job.key.1);
        let destination = self.store.path_for(master_id, relative);

        self.store
            .ensure_parent(master_id, relative)
            .map_err(CopyError::io)?;

        let (temporary, mut writer) =
            crate::cache::create_temporary_copy(&destination).map_err(CopyError::io)?;

        let result = (|| -> Result<(), CopyError> {
            let mut buffer = vec![0u8; COPY_CHUNK_BYTES];
            let mut offset = 0u64;

            while offset < job.size {
                if self.should_cancel(job) {
                    return Err(CopyError::Cancelled);
                }

                let wanted = (job.size - offset).min(COPY_CHUNK_BYTES as u64) as usize;

                let read = match source.read_at(&mut buffer[..wanted], offset) {
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(CopyError::io(error)),
                };

                if read == 0 {
                    return Err(CopyError::Failed(
                        "master file ended before the expected size".to_string(),
                    ));
                }

                writer.write_all(&buffer[..read]).map_err(CopyError::io)?;
                offset += read as u64;
                self.throttle(read as u64);
            }

            // The reader's descriptor must still describe the same content.
            let after = source.metadata().map_err(CopyError::io)?;

            if after.len() != job.size
                || !after
                    .modified()
                    .is_ok_and(|actual| modified_times_match(actual, modified))
            {
                return Err(CopyError::Failed(
                    "master file changed while it was being copied".to_string(),
                ));
            }

            writer.sync_all().map_err(CopyError::io)?;
            drop(writer);

            std::fs::File::open(&temporary)
                .and_then(|file| file.set_times(std::fs::FileTimes::new().set_modified(modified)))
                .map_err(CopyError::io)?;

            if self.should_cancel(job) {
                return Err(CopyError::Cancelled);
            }

            std::fs::rename(&temporary, &destination).map_err(CopyError::io)?;

            // The rename already made the copy visible; a failed directory
            // sync only weakens durability and must not fail the copy.
            let parent = destination.parent().unwrap_or_else(|| Path::new("."));
            if let Err(error) = File::open(parent).and_then(|directory| directory.sync_all()) {
                debug!(
                    "Could not sync directory {} after staging: {error}",
                    parent.display()
                );
            }

            Ok(())
        })();

        if let Err(error) = result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }

        File::open(&destination)
            .map(Arc::new)
            .map_err(CopyError::io)
    }

    fn finish_success(self: &Arc<Self>, job: &Arc<CopyJob>, file: Arc<File>, modified: SystemTime) {
        let handles: Vec<Arc<HandleBacking>> = {
            let mut inner = lock(&self.inner, "StagingCache.inner");

            let handles: Vec<Arc<HandleBacking>> = lock(&job.handles, "CopyJob.handles")
                .drain(..)
                .filter_map(|weak| weak.upgrade())
                .collect();

            inner.jobs.remove(&job.key);
            inner.reserved_bytes = inner.reserved_bytes.saturating_sub(job.size);
            inner.failures.remove(&job.key);

            if let Some(previous) = inner.index.remove(&job.key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(previous.size);
            }

            inner.total_bytes = inner.total_bytes.saturating_add(job.size);
            inner.index.insert(
                job.key.clone(),
                IndexEntry {
                    size: job.size,
                    modified,
                    last_access: SystemTime::now(),
                    open_count: handles.len(),
                    atime_persisted_at: Instant::now(),
                },
            );

            handles
        };

        for handle in &handles {
            handle.swap_to(
                Arc::clone(&file),
                StagedOpenGuard::counted(Arc::clone(self), job.key.clone()),
            );
            self.stats.handles_swapped.fetch_add(1, Ordering::Relaxed);
        }

        if !handles.is_empty() {
            info!(
                "Switched {} open handle(s) for '{}' from the master to staging cache '{}'.",
                handles.len(),
                job.key.1.display(),
                self.id
            );
        }
    }

    fn finish_unsuccessful(&self, job: &Arc<CopyJob>, failure: Option<String>) {
        let handles = {
            let mut inner = lock(&self.inner, "StagingCache.inner");

            inner.jobs.remove(&job.key);
            inner.reserved_bytes = inner.reserved_bytes.saturating_sub(job.size);

            let handles = lock(&job.handles, "CopyJob.handles")
                .drain(..)
                .filter_map(|weak| weak.upgrade())
                .collect::<Vec<_>>();

            if let Some(message) = failure {
                inner.failures.insert(job.key.clone(), Instant::now());
                inner.last_error = Some(format!("{}: {message}", job.key.1.display()));
            }

            handles
        };

        for handle in handles {
            handle.clear_ticket_for(job);
        }
    }

    // ----- eviction ---------------------------------------------------------

    fn evict_locked(&self, inner: &mut StagingInner, key: &StagingKey) {
        if let Some(entry) = inner.index.remove(key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(entry.size);
        }

        match self.store.evict(&key.0, &key.1) {
            Ok(()) => {
                self.stats.evictions.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(
                    "Could not evict '{}' from staging cache '{}': {error}",
                    key.1.display(),
                    self.id
                );
            }
        }
    }

    fn least_recently_used(inner: &StagingInner) -> Option<StagingKey> {
        inner
            .index
            .iter()
            .filter(|(key, entry)| entry.open_count == 0 && !inner.jobs.contains_key(*key))
            .min_by_key(|(_, entry)| entry.last_access)
            .map(|(key, _)| key.clone())
    }

    fn over_limits(
        &self,
        inner: &StagingInner,
        limits: &ParsedCacheLimits,
        incoming_bytes: u64,
        incoming_files: usize,
    ) -> bool {
        let files = inner.index.len() + inner.jobs.len() + incoming_files;
        let used = inner
            .total_bytes
            .saturating_add(inner.reserved_bytes)
            .saturating_add(incoming_bytes);

        if limits.limit.is_some_and(|limit| files > limit) {
            return true;
        }

        if limits.maximum_size.is_some_and(|maximum| used > maximum) {
            return true;
        }

        if let Some(minimum_free) = limits.minimum_free_space
            && let Ok(free) = self.store.filesystem_free_space()
            && free.saturating_sub(inner.reserved_bytes)
                < minimum_free.saturating_add(incoming_bytes)
        {
            return true;
        }

        false
    }

    fn make_room_locked(
        &self,
        inner: &mut StagingInner,
        size: u64,
        limits: &ParsedCacheLimits,
    ) -> Result<(), SkipReason> {
        if limits
            .maximum_file_size
            .is_some_and(|maximum| size > maximum)
            || limits.maximum_size.is_some_and(|maximum| size > maximum)
        {
            return Err(SkipReason::TooLarge);
        }

        if limits.limit == Some(0) {
            return Err(SkipReason::NoSpace);
        }

        while self.over_limits(inner, limits, size, 1) {
            let Some(victim) = Self::least_recently_used(inner) else {
                return Err(SkipReason::NoSpace);
            };

            self.evict_locked(inner, &victim);
        }

        Ok(())
    }

    /// Evict least-recently-read files until the cache is within its limits.
    /// Files with open handles and files being copied are never evicted.
    pub fn enforce_limits(&self) -> usize {
        let limits = self.settings().limits.clone();
        let mut inner = lock(&self.inner, "StagingCache.inner");
        let mut evicted = 0usize;

        while self.over_limits(&inner, &limits, 0, 0) {
            let Some(victim) = Self::least_recently_used(&inner) else {
                break;
            };

            self.evict_locked(&mut inner, &victim);
            evicted += 1;
        }

        evicted
    }

    // ----- maintenance ------------------------------------------------------

    /// Reconcile the staging cache: refresh the index, remove staged copies
    /// that no longer match the master inventory (subject to the cache's
    /// deletion-percentage limit), then enforce size and count limits.
    ///
    /// Copies of masters that failed to load, or that are absent from the
    /// inventory, are left alone: nothing is deleted on missing information.
    pub fn maintain(
        &self,
        inventories: &crate::app::MasterFileInventories,
        skipped_masters: &HashSet<String>,
        force: bool,
    ) -> Result<usize, String> {
        self.prune_expired_failures();

        self.rescan()
            .map_err(|error| format!("staging cache '{}' scan failed: {error}", self.id))?;

        let deletion_limit = self.settings().deletion_limit;
        let mut stale: Vec<StagingKey> = Vec::new();
        let initial_count;

        {
            let inner = lock(&self.inner, "StagingCache.inner");
            initial_count = inner.index.len();

            for (key, entry) in &inner.index {
                if entry.open_count > 0 || inner.jobs.contains_key(key) {
                    continue;
                }

                if skipped_masters.contains(&key.0) {
                    continue;
                }

                let Some(inventory) = inventories.get(&key.0) else {
                    continue;
                };

                let jellyfin_path = Path::new("/").join(&key.1).to_string_lossy().into_owned();

                let Some(expected) = inventory.get(&jellyfin_path) else {
                    continue;
                };

                if entry.size != expected.size
                    || !modified_times_match_timestamp(entry.modified, expected.modified)
                {
                    stale.push(key.clone());
                }
            }
        }

        if let Some(allowed) = crate::app::reconciliation_deletion_limit_exceeded(
            deletion_limit,
            initial_count,
            stale.len(),
            force,
        ) {
            let message = format!(
                "staging cache '{}': refusing to remove {} stale file(s); the limit allows {allowed}",
                self.id,
                stale.len()
            );
            lock(&self.inner, "StagingCache.inner").last_error = Some(message.clone());
            return Err(message);
        }

        let mut removed = 0usize;

        {
            let mut inner = lock(&self.inner, "StagingCache.inner");

            for key in &stale {
                if inner
                    .index
                    .get(key)
                    .is_some_and(|entry| entry.open_count == 0)
                    && !inner.jobs.contains_key(key)
                {
                    self.evict_locked(&mut inner, key);
                    removed += 1;
                }
            }
        }

        removed += self.enforce_limits();
        Ok(removed)
    }

    // ----- promotion --------------------------------------------------------

    /// Move (same filesystem) or copy-then-delete a staged file into a policy
    /// cache when a rule has selected it. The staged copy must match the
    /// master's size and modification time. Admission to the destination
    /// (limits, eviction) is the caller's responsibility.
    #[allow(clippy::too_many_arguments)]
    pub fn try_promote(
        &self,
        destination: &CacheStore,
        master_id: &str,
        relative_path: &Path,
        size: u64,
        modified: SystemTime,
        io_stats: &SharedIoStats,
        shutdown_requested: Option<&AtomicBool>,
    ) -> std::io::Result<PromoteOutcome> {
        let key = (master_id.to_string(), relative_path.to_path_buf());

        {
            let inner = lock(&self.inner, "StagingCache.inner");

            if inner.jobs.contains_key(&key) {
                return Ok(PromoteOutcome::NotStaged);
            }
        }

        let staged_path = self.store.path_for(master_id, relative_path);

        let metadata = match std::fs::metadata(&staged_path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return Ok(PromoteOutcome::NotStaged),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PromoteOutcome::NotStaged);
            }
            Err(error) => return Err(error),
        };

        if metadata.len() != size || !modified_times_match(metadata.modified()?, modified) {
            return Ok(PromoteOutcome::NotStaged);
        }

        destination.ensure_parent(master_id, relative_path)?;
        let destination_path = destination.path_for(master_id, relative_path);

        let outcome = match std::fs::rename(&staged_path, &destination_path) {
            Ok(()) => {
                let parent = destination_path.parent().unwrap_or_else(|| Path::new("."));
                File::open(parent)?.sync_all()?;
                PromoteOutcome::Moved
            }
            Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
                destination.copy_in_cancellable(
                    master_id,
                    &staged_path,
                    relative_path,
                    io_stats,
                    shutdown_requested,
                )?;
                PromoteOutcome::Copied
            }
            Err(error) => return Err(error),
        };

        {
            let mut inner = lock(&self.inner, "StagingCache.inner");

            if let Some(entry) = inner.index.remove(&key) {
                inner.total_bytes = inner.total_bytes.saturating_sub(entry.size);
            }
        }

        if outcome == PromoteOutcome::Copied {
            match self.store.evict(master_id, relative_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => warn!(
                    "Promoted '{}' but could not remove it from staging cache '{}': {error}",
                    relative_path.display(),
                    self.id
                ),
            }
        } else if let Some(parent) = staged_path.parent() {
            crate::cache::prune_empty_parent_directories(&self.store.path, parent);
        }

        self.stats.promotions.fetch_add(1, Ordering::Relaxed);
        info!(
            "Promoted '{}' from staging cache '{}' to its policy cache ({:?}).",
            relative_path.display(),
            self.id,
            outcome
        );

        Ok(outcome)
    }

    // ----- observability ----------------------------------------------------

    pub fn snapshot(&self) -> StagingCacheSnapshot {
        let inner = lock(&self.inner, "StagingCache.inner");
        let mut masters: Vec<String> = lock(&self.served_masters, "StagingCache.served_masters")
            .iter()
            .cloned()
            .collect();
        masters.sort();

        StagingCacheSnapshot {
            id: self.id.clone(),
            path: self.store.path.display().to_string(),
            copies_started: self.stats.started.load(Ordering::Relaxed),
            copies_completed: self.stats.completed.load(Ordering::Relaxed),
            copies_failed: self.stats.failed.load(Ordering::Relaxed),
            copies_cancelled: self.stats.cancelled.load(Ordering::Relaxed),
            copies_skipped: self.stats.skipped.load(Ordering::Relaxed),
            copies_in_progress: inner.jobs.len(),
            handles_swapped: self.stats.handles_swapped.load(Ordering::Relaxed),
            bytes_copied: self.stats.bytes_copied.load(Ordering::Relaxed),
            evictions: self.stats.evictions.load(Ordering::Relaxed),
            promotions: self.stats.promotions.load(Ordering::Relaxed),
            staged_files: inner.index.len(),
            staged_bytes: inner.total_bytes,
            last_error: inner.last_error.clone(),
            masters: masters
                .into_iter()
                .map(|id| StagingMasterStatus {
                    id,
                    idle_seconds: None,
                    idle_deactivations: 0,
                })
                .collect(),
        }
    }
}

enum CopyError {
    Cancelled,
    Failed(String),
}

impl CopyError {
    fn io(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Process-wide set of staging caches, rebuilt from configuration on startup
/// and on every reload. A registry is used so that filesystem views,
/// reconciliation, status, and metrics all see the same cache objects.
pub struct StagingRegistry {
    caches: Mutex<HashMap<String, Arc<StagingCache>>>,
    view_map: Mutex<HashMap<String, String>>,
    policy_links: Mutex<HashMap<String, Vec<String>>>,
    shutdown: Arc<AtomicBool>,
}

static REGISTRY: OnceLock<StagingRegistry> = OnceLock::new();

pub fn registry() -> &'static StagingRegistry {
    REGISTRY.get_or_init(|| StagingRegistry {
        caches: Mutex::new(HashMap::new()),
        view_map: Mutex::new(HashMap::new()),
        policy_links: Mutex::new(HashMap::new()),
        shutdown: Arc::new(AtomicBool::new(false)),
    })
}

impl StagingRegistry {
    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        Self {
            caches: Mutex::new(HashMap::new()),
            view_map: Mutex::new(HashMap::new()),
            policy_links: Mutex::new(HashMap::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Cancel running copies; called when the process is shutting down.
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// Create, update, or remove staging caches and view links to match the
    /// configuration. A changed `path` creates a new cache object; the old one
    /// finishes its in-flight work and is dropped when its handles close.
    pub fn apply_config(&self, config: &Config) -> Result<(), String> {
        let mut caches = lock(&self.caches, "StagingRegistry.caches");
        let mut kept: HashMap<String, Arc<StagingCache>> = HashMap::new();

        for cache_config in config.caches.iter().filter(|cache| cache.is_staging()) {
            let reusable = caches
                .get(&cache_config.id)
                .filter(|existing| existing.path() == Path::new(&cache_config.path))
                .cloned();

            let cache = match reusable {
                Some(existing) => {
                    existing.update_config(cache_config)?;
                    existing
                }
                None => StagingCache::new(cache_config, Arc::clone(&self.shutdown))?,
            };

            kept.insert(cache_config.id.clone(), cache);
        }

        for (id, removed) in caches.iter() {
            if !kept.contains_key(id) {
                info!("Staging cache '{id}' was removed from the configuration.");
                // New copies stop; running ones finish or cancel on their own.
                removed.set_served_masters(HashSet::new());
            }
        }

        let mut view_map = HashMap::new();
        let mut links: HashMap<String, Vec<String>> = HashMap::new();
        let mut served: HashMap<String, HashSet<String>> = HashMap::new();

        for view in &config.views {
            let Some(staging_id) = config.view_staging_cache_id(view) else {
                continue;
            };

            view_map.insert(view.id.clone(), staging_id.to_string());
            served
                .entry(staging_id.to_string())
                .or_default()
                .insert(view.master.clone());

            for policy_id in config.effective_cache_tier_ids(view) {
                let entry = links.entry(policy_id.to_string()).or_default();

                if !entry.iter().any(|existing| existing == staging_id) {
                    entry.push(staging_id.to_string());
                }
            }
        }

        // Reflections may serve staging caches, but never create policy-cache links.
        for reflection in &config.reflections {
            let Some(staging_id) = reflection.staging_cache.as_deref() else {
                continue;
            };

            served
                .entry(staging_id.to_string())
                .or_default()
                .insert(reflection.master.clone());
        }

        for (id, cache) in &kept {
            cache.set_served_masters(served.remove(id).unwrap_or_default());
        }

        *caches = kept;
        *lock(&self.view_map, "StagingRegistry.view_map") = view_map;
        *lock(&self.policy_links, "StagingRegistry.policy_links") = links;
        Ok(())
    }

    pub fn get(&self, cache_id: &str) -> Option<Arc<StagingCache>> {
        lock(&self.caches, "StagingRegistry.caches")
            .get(cache_id)
            .cloned()
    }

    pub fn staging_for_view(&self, view_id: &str) -> Option<Arc<StagingCache>> {
        let cache_id = lock(&self.view_map, "StagingRegistry.view_map")
            .get(view_id)
            .cloned()?;

        self.get(&cache_id)
    }

    /// Staging caches whose views read from the given policy cache.
    pub fn staging_for_policy_cache(&self, policy_cache_id: &str) -> Vec<Arc<StagingCache>> {
        let ids = lock(&self.policy_links, "StagingRegistry.policy_links")
            .get(policy_cache_id)
            .cloned()
            .unwrap_or_default();

        ids.iter().filter_map(|id| self.get(id)).collect()
    }

    pub fn snapshots(&self) -> Vec<StagingCacheSnapshot> {
        let mut snapshots: Vec<StagingCacheSnapshot> = lock(&self.caches, "StagingRegistry.caches")
            .values()
            .map(|cache| cache.snapshot())
            .collect();

        snapshots.sort_by(|left, right| left.id.cmp(&right.id));
        snapshots
    }

    /// Prune expired copy-failure records in every registered staging cache.
    pub fn prune_expired_failures_all(&self) -> usize {
        let caches: Vec<Arc<StagingCache>> = lock(&self.caches, "StagingRegistry.caches")
            .values()
            .cloned()
            .collect();

        caches
            .iter()
            .map(|cache| cache.prune_expired_failures())
            .sum()
    }

    /// Run maintenance on every staging cache. Returns error messages.
    pub fn maintain_all(
        &self,
        inventories: &crate::app::MasterFileInventories,
        skipped_masters: &HashSet<String>,
        force: bool,
    ) -> Vec<String> {
        let caches: Vec<Arc<StagingCache>> = lock(&self.caches, "StagingRegistry.caches")
            .values()
            .cloned()
            .collect();

        let mut errors = Vec::new();

        for cache in caches {
            match cache.maintain(inventories, skipped_masters, force) {
                Ok(0) => {}
                Ok(removed) => info!(
                    "Staging cache '{}' maintenance removed {removed} file(s).",
                    cache.id()
                ),
                Err(error) => {
                    error!("{error}");
                    errors.push(error);
                }
            }
        }

        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CacheLimits, CacheRole, StagingConfig};

    fn staging_config(
        id: &str,
        path: &Path,
        limits: Option<CacheLimits>,
        staging: StagingConfig,
    ) -> CacheConfig {
        CacheConfig {
            id: id.to_string(),
            path: path.to_string_lossy().into_owned(),
            limits,
            placement: Default::default(),
            allow_duplicates: true,
            max_reconciliation_deletion_percentage: Default::default(),
            role: CacheRole::Staging,
            staging: Some(staging),
        }
    }

    fn new_cache(config: &CacheConfig) -> Arc<StagingCache> {
        StagingCache::new(config, Arc::new(AtomicBool::new(false))).unwrap()
    }

    fn io_stats() -> SharedIoStats {
        Arc::new(Mutex::new(crate::io_stats::IoStats::default()))
    }

    fn no_lease() -> Result<Option<MasterLeaseGuard>, String> {
        Ok(None)
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("condition was not met in time");
    }

    fn master_file(dir: &Path, name: &str, content: &[u8]) -> (Arc<File>, SystemTime) {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        let file = File::open(&path).unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        (Arc::new(file), modified)
    }

    fn request(
        master: &str,
        relative: &str,
        file: &Arc<File>,
        size: u64,
        modified: SystemTime,
        backing: &Arc<HandleBacking>,
    ) -> CopyRequest {
        CopyRequest {
            master_id: master.to_string(),
            relative_path: PathBuf::from(relative),
            source: Arc::clone(file),
            size,
            modified,
            backing: Arc::clone(backing),
            io_stats: io_stats(),
            auto_refresh: None,
        }
    }

    #[test]
    fn authorization_checks_are_throttled_per_backing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authorization-test");
        std::fs::write(&path, b"test").unwrap();
        let file = Arc::new(File::open(path).unwrap());
        let first = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let second = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let start = Instant::now();

        assert!(first.try_begin_authorization_check_at(start));
        assert!(!first.try_begin_authorization_check_at(start + Duration::from_millis(999)));
        assert!(second.try_begin_authorization_check_at(start));
        assert!(first.try_begin_authorization_check_at(start + Duration::from_secs(1)));
    }

    #[test]
    fn successful_authorization_skips_all_future_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authorization-test");
        std::fs::write(&path, b"test").unwrap();
        let file = Arc::new(File::open(path).unwrap());
        let backing = HandleBacking::new(file, "master", None, None);

        assert!(backing.try_begin_authorization_check());
        backing.mark_authorized();

        assert!(backing.is_authorized());
        assert!(!backing.try_begin_authorization_check());
        assert!(
            !backing.try_begin_authorization_check_at(Instant::now() + Duration::from_secs(10))
        );
    }

    #[test]
    fn copy_swaps_open_handle_to_staged_file() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let content = vec![7u8; 3 * COPY_CHUNK_BYTES + 123];
        let (file, modified) = master_file(master_dir.path(), "movie.mkv", &content);
        let config = staging_config("stage", cache_dir.path(), None, StagingConfig::default());
        let cache = new_cache(&config);

        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);

        let outcome = cache.start_or_attach(
            request(
                "m",
                "movie.mkv",
                &file,
                content.len() as u64,
                modified,
                &backing,
            ),
            &no_lease,
        );
        assert!(matches!(outcome, StartOutcome::Started));

        wait_until(|| backing.source() == "cache");

        let view = backing.current();
        let mut buffer = vec![0u8; 16];
        view.file.read_at(&mut buffer, 5).unwrap();
        assert_eq!(buffer, vec![7u8; 16]);
        assert_eq!(view.source, "cache");

        let staged = cache_dir.path().join("m").join("movie.mkv");
        assert_eq!(std::fs::read(&staged).unwrap(), content);

        let snapshot = cache.snapshot();
        assert_eq!(snapshot.copies_completed, 1);
        assert_eq!(snapshot.handles_swapped, 1);
        assert_eq!(snapshot.copies_in_progress, 0);
        assert_eq!(snapshot.staged_files, 1);
    }

    #[test]
    fn read_view_keeps_master_lease_until_view_is_dropped_after_swap() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let ready_dir = tempfile::tempdir().unwrap();

        let content = vec![7u8; 3 * COPY_CHUNK_BYTES + 123];
        let (file, modified) = master_file(master_dir.path(), "movie.mkv", &content);

        let manager = Arc::new(MasterAvailabilityManager::new(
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
                        args: vec!["-d".into(), ready_dir.path().to_string_lossy().into_owned()],
                    }),
                },
                ..Default::default()
            },
        ));

        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::BeforeOperation],
                ..Default::default()
            },
            vec![ready_dir.path().to_path_buf()],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime
            .block_on(manager.ensure_online_and_acquire_lease("master", false))
            .unwrap();

        let lease = Arc::new(MasterLeaseGuard::new(
            Arc::clone(&manager),
            runtime.handle().clone(),
            "master".into(),
        ));

        let backing = HandleBacking::new_with_shared_lease(
            Arc::clone(&file),
            "master",
            Some(Arc::clone(&lease)),
            None,
        );

        // Simulate a read that has already resolved its backing.
        let in_flight_view = backing.current();
        assert_eq!(in_flight_view.source, "master");

        // Releasing the handle must not release a lease still held by a read.
        backing.release_now();
        drop(lease);
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1,
            "the in-flight read view must retain the master lease after handle release"
        );
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1
        );

        let config = staging_config("stage", cache_dir.path(), None, StagingConfig::default());
        let cache = new_cache(&config);

        let _outcome = cache.start_or_attach(
            request(
                "master",
                "movie.mkv",
                &file,
                content.len() as u64,
                modified,
                &backing,
            ),
            &no_lease,
        );

        // Wait for the background copy to replace the handle backing.
        wait_until(|| backing.source() == "cache");

        // The handle now points to cache, but the in-flight view still owns
        // the original master descriptor and its lease.
        assert_eq!(backing.source(), "cache");
        assert_eq!(in_flight_view.source, "master");
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1
        );

        let mut master_read = vec![0u8; content.len()];
        let bytes_read = in_flight_view.file.read_at(&mut master_read, 0).unwrap();
        assert_eq!(bytes_read, content.len());
        assert_eq!(master_read, content);

        // A new read resolves the staged cache backing.
        let cache_view = backing.current();
        assert_eq!(cache_view.source, "cache");

        let mut cache_read = vec![0u8; content.len()];
        let bytes_read = cache_view.file.read_at(&mut cache_read, 0).unwrap();
        assert_eq!(bytes_read, content.len());
        assert_eq!(cache_read, content);

        // Once the old read view finishes, its lease can be released.
        drop(in_flight_view);

        wait_until(|| runtime.block_on(manager.active_leases("master")).unwrap() == 0);
    }

    #[test]
    fn second_open_attaches_to_running_copy() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let content = vec![1u8; 4 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "a.mkv", &content);
        // Slow the copy so the second open arrives while it is running.
        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("8MiB".to_string()),
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);
        let first = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let second = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let size = content.len() as u64;

        assert!(matches!(
            cache.start_or_attach(
                request("m", "a.mkv", &file, size, modified, &first),
                &no_lease
            ),
            StartOutcome::Started
        ));
        assert!(matches!(
            cache.start_or_attach(
                request("m", "a.mkv", &file, size, modified, &second),
                &no_lease
            ),
            StartOutcome::Attached
        ));

        wait_until(|| first.source() == "cache" && second.source() == "cache");
        assert_eq!(cache.snapshot().copies_started, 1);
        assert_eq!(cache.snapshot().handles_swapped, 2);
    }
    #[test]
    fn repeated_attachment_of_same_backing_registers_and_swaps_once() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let content = vec![5u8; 2 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "repeat.mkv", &content);
        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("1MiB".to_string()),
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);
        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let size = content.len() as u64;

        assert!(matches!(
            cache.start_or_attach(
                request("m", "repeat.mkv", &file, size, modified, &backing),
                &no_lease
            ),
            StartOutcome::Started
        ));

        for _ in 0..10 {
            assert!(matches!(
                cache.start_or_attach(
                    request("m", "repeat.mkv", &file, size, modified, &backing),
                    &no_lease
                ),
                StartOutcome::Attached
            ));
        }

        {
            let inner = lock(&cache.inner, "test StagingCache.inner");
            let job = inner
                .jobs
                .get(&("m".to_string(), PathBuf::from("repeat.mkv")))
                .expect("copy job should still be running");
            assert_eq!(job.attached.load(Ordering::SeqCst), 1);
            assert_eq!(lock(&job.handles, "test CopyJob.handles").len(), 1);
        }

        wait_until(|| backing.source() == "cache");
        assert_eq!(cache.snapshot().handles_swapped, 1);
    }

    #[test]
    fn eligible_attached_request_triggers_auto_refresh_after_copy_with_original_lease() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let ready_dir = tempfile::tempdir().unwrap();

        let content = vec![1u8; 8 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "a.mkv", &content);

        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("8MiB".to_string()),
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);

        let manager = Arc::new(MasterAvailabilityManager::new(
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
                        args: vec!["-d".into(), ready_dir.path().to_string_lossy().into_owned()],
                    }),
                },
                ..Default::default()
            },
        ));

        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::BeforeOperation],
                ..Default::default()
            },
            vec![ready_dir.path().to_path_buf()],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime
            .block_on(manager.ensure_online_and_acquire_lease("master", false))
            .unwrap();

        let first = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let second = HandleBacking::new(Arc::clone(&file), "master", None, None);

        let lease_manager = Arc::clone(&manager);
        let runtime_handle = runtime.handle().clone();

        // The copy acquires and owns the original master lease.
        let acquire_lease = || {
            Ok(Some(MasterLeaseGuard::new(
                Arc::clone(&lease_manager),
                runtime_handle.clone(),
                "master".into(),
            )))
        };

        assert!(matches!(
            cache.start_or_attach(
                request(
                    "master",
                    "a.mkv",
                    &file,
                    content.len() as u64,
                    modified,
                    &first,
                ),
                &acquire_lease,
            ),
            StartOutcome::Started
        ));

        let staged_path = cache_dir.path().join("master").join("a.mkv");
        let (callback_tx, callback_rx) = std::sync::mpsc::channel();
        let callback_count = Arc::new(AtomicUsize::new(0));

        let callback_count_for_callback = Arc::clone(&callback_count);
        let callback: AutoRefreshCallback = Arc::new(move |lease| {
            callback_count_for_callback.fetch_add(1, Ordering::SeqCst);

            let published = staged_path.is_file();
            let master_id = lease.as_ref().map(|lease| lease.master_id.clone());

            callback_tx.send((published, master_id, lease)).unwrap();
        });

        // This request joins the existing normal copy and supplies the callback.
        let mut eligible_request = request(
            "master",
            "a.mkv",
            &file,
            content.len() as u64,
            modified,
            &second,
        );
        eligible_request.auto_refresh = Some(callback);

        assert!(matches!(
            cache.start_or_attach(eligible_request, &no_lease),
            StartOutcome::Attached
        ));

        let (published, master_id, received_lease) = callback_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("auto-refresh callback was not invoked");

        assert!(published, "callback ran before staged file publication");
        assert_eq!(master_id.as_deref(), Some("master"));
        assert!(received_lease.is_some());
        assert_eq!(callback_count.load(Ordering::SeqCst), 1);

        wait_until(|| cache.snapshot().copies_completed == 1);
        assert_eq!(callback_count.load(Ordering::SeqCst), 1);
        assert_eq!(cache.snapshot().copies_started, 1);
        assert_eq!(cache.snapshot().handles_swapped, 2);

        // The callback owns the original lease until it finishes with it.
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1
        );
        drop(received_lease);

        wait_until(|| runtime.block_on(manager.active_leases("master")).unwrap() == 0);
    }
    #[test]
    fn releasing_last_handle_cancels_active_copy_and_cleans_up() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let ready_dir = tempfile::tempdir().unwrap();
        let content = vec![6u8; 4 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "cancel.mkv", &content);

        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("1MiB".to_string()),
                on_all_handles_closed: StagingCloseAction::Cancel,
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);
        let manager = Arc::new(MasterAvailabilityManager::new(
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
                        args: vec!["-d".into(), ready_dir.path().to_string_lossy().into_owned()],
                    }),
                },
                ..Default::default()
            },
        ));
        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::BeforeOperation],
                ..Default::default()
            },
            vec![ready_dir.path().to_path_buf()],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(manager.ensure_online_and_acquire_lease("master", false))
            .unwrap();

        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let lease_manager = Arc::clone(&manager);
        let runtime_handle = runtime.handle().clone();
        let acquire_lease = || {
            Ok(Some(MasterLeaseGuard::new(
                Arc::clone(&lease_manager),
                runtime_handle.clone(),
                "master".into(),
            )))
        };

        let size = content.len() as u64;
        assert!(matches!(
            cache.start_or_attach(
                request("master", "cancel.mkv", &file, size, modified, &backing),
                &acquire_lease,
            ),
            StartOutcome::Started
        ));

        let master_cache_dir = cache_dir.path().join("master");
        wait_until(|| {
            std::fs::read_dir(&master_cache_dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|entry| {
                    entry.file_name().to_string_lossy().ends_with(".jpcopy")
                        && entry
                            .metadata()
                            .is_ok_and(|metadata| metadata.len() >= COPY_CHUNK_BYTES as u64)
                })
        });

        assert_eq!(cache.snapshot().copies_in_progress, 1);
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1,
            "the active copy must hold its master lease"
        );

        // Releasing the only attached handle must cancel the active copy.
        backing.release_now();
        drop(backing);

        wait_until(|| cache.snapshot().copies_cancelled == 1);
        wait_until(|| runtime.block_on(manager.active_leases("master")).unwrap() == 0);

        let snapshot = cache.snapshot();
        assert_eq!(snapshot.copies_started, 1);
        assert_eq!(snapshot.copies_cancelled, 1);
        assert_eq!(snapshot.copies_completed, 0);
        assert_eq!(snapshot.copies_failed, 0);
        assert_eq!(snapshot.copies_in_progress, 0);
        assert_eq!(snapshot.handles_swapped, 0);
        assert_eq!(snapshot.bytes_copied, 0);
        assert_eq!(snapshot.staged_files, 0);
        assert_eq!(snapshot.staged_bytes, 0);
        assert_eq!(snapshot.last_error, None);

        assert!(
            !master_cache_dir.join("cancel.mkv").exists(),
            "cancelled copy must not publish its destination"
        );
        assert!(
            !std::fs::read_dir(&master_cache_dir)
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".jpcopy")),
            "cancelled copy must remove its temporary file"
        );

        let inner = lock(&cache.inner, "test StagingCache.inner");
        assert_eq!(inner.reserved_bytes, 0);
        assert!(inner.jobs.is_empty());
    }

    #[test]
    fn closing_all_handles_cancels_when_configured() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let content = vec![2u8; 8 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "b.mkv", &content);
        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("2MiB".to_string()),
                on_all_handles_closed: StagingCloseAction::Cancel,
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);
        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);

        assert!(matches!(
            cache.start_or_attach(
                request(
                    "m",
                    "b.mkv",
                    &file,
                    content.len() as u64,
                    modified,
                    &backing
                ),
                &no_lease
            ),
            StartOutcome::Started
        ));

        backing.release_now();
        drop(backing);

        wait_until(|| cache.snapshot().copies_cancelled == 1);
        assert_eq!(cache.snapshot().staged_files, 0);
        assert!(!cache_dir.path().join("m").join("b.mkv").exists());
    }

    #[test]
    fn releasing_initiating_handle_does_not_cancel_copy_with_attached_reader() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let ready_dir = tempfile::tempdir().unwrap();
        let content = vec![4u8; 4 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "held.mkv", &content);

        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("1MiB".to_string()),
                on_all_handles_closed: StagingCloseAction::Cancel,
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);
        let manager = Arc::new(MasterAvailabilityManager::new(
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
                        args: vec!["-d".into(), ready_dir.path().to_string_lossy().into_owned()],
                    }),
                },
                ..Default::default()
            },
        ));
        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::BeforeOperation],
                ..Default::default()
            },
            vec![ready_dir.path().to_path_buf()],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(manager.ensure_online_and_acquire_lease("master", false))
            .unwrap();

        let first = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let second = HandleBacking::new(Arc::clone(&file), "master", None, None);
        let lease_manager = Arc::clone(&manager);
        let runtime_handle = runtime.handle().clone();
        let acquire_lease = || {
            Ok(Some(MasterLeaseGuard::new(
                Arc::clone(&lease_manager),
                runtime_handle.clone(),
                "master".into(),
            )))
        };

        let size = content.len() as u64;
        assert!(matches!(
            cache.start_or_attach(
                request("master", "held.mkv", &file, size, modified, &first),
                &acquire_lease,
            ),
            StartOutcome::Started
        ));
        assert!(matches!(
            cache.start_or_attach(
                request("master", "held.mkv", &file, size, modified, &second),
                &no_lease,
            ),
            StartOutcome::Attached
        ));

        assert_eq!(cache.snapshot().copies_in_progress, 1);
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1,
            "the staging worker must hold its master lease"
        );

        // Releasing the initiating handle leaves the second handle attached.
        first.release_now();
        drop(first);

        assert_eq!(
            cache.snapshot().copies_in_progress,
            1,
            "the remaining attached handle must keep the copy running"
        );
        assert_eq!(
            cache.snapshot().copies_cancelled,
            0,
            "releasing one of two handles must not cancel the copy"
        );
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1,
            "the worker lease must survive release of the initiating handle"
        );

        wait_until(|| second.source() == "cache");
        wait_until(|| runtime.block_on(manager.active_leases("master")).unwrap() == 0);

        let snapshot = cache.snapshot();
        assert_eq!(snapshot.copies_started, 1);
        assert_eq!(snapshot.copies_completed, 1);
        assert_eq!(snapshot.copies_cancelled, 0);
        assert_eq!(snapshot.copies_failed, 0);
        assert_eq!(snapshot.copies_in_progress, 0);
        assert_eq!(snapshot.handles_swapped, 1);
        assert_eq!(snapshot.bytes_copied, size);
        assert_eq!(
            std::fs::read(cache_dir.path().join("master").join("held.mkv")).unwrap(),
            content
        );

        second.release_now();
    }

    #[test]
    fn closing_all_handles_finishes_by_default() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let content = vec![3u8; 2 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "c.mkv", &content);
        let config = staging_config("stage", cache_dir.path(), None, StagingConfig::default());
        let cache = new_cache(&config);
        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);

        cache.start_or_attach(
            request(
                "m",
                "c.mkv",
                &file,
                content.len() as u64,
                modified,
                &backing,
            ),
            &no_lease,
        );
        backing.release_now();
        drop(backing);

        wait_until(|| cache.snapshot().copies_completed == 1);
        assert!(cache_dir.path().join("m").join("c.mkv").is_file());
    }

    #[test]
    fn partial_staging_copy_failure_cleans_up_all_state() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();

        let content = vec![7u8; 3 * COPY_CHUNK_BYTES];
        let (file, modified) = master_file(master_dir.path(), "partial.mkv", &content);
        let source_path = master_dir.path().join("partial.mkv");

        let config = staging_config(
            "stage",
            cache_dir.path(),
            None,
            StagingConfig {
                copy_rate_limit: Some("1MiB".to_string()),
                ..StagingConfig::default()
            },
        );
        let cache = new_cache(&config);
        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);

        assert!(matches!(
            cache.start_or_attach(
                request(
                    "m",
                    "partial.mkv",
                    &file,
                    content.len() as u64,
                    modified,
                    &backing,
                ),
                &no_lease,
            ),
            StartOutcome::Started
        ));

        let temporary_directory = cache_dir.path().join("m");

        // Wait until the first complete chunk has reached the temporary file.
        // The staging directory is created lazily when the copy starts.
        wait_until(|| {
            std::fs::read_dir(&temporary_directory)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with(".partial.mkv.")
                        && name.ends_with(".jpcopy")
                        && entry
                            .metadata()
                            .is_ok_and(|metadata| metadata.len() >= COPY_CHUNK_BYTES as u64)
                })
        });

        // The copier is throttled after writing that chunk. Shorten the
        // already-open source so its next read returns EOF unexpectedly.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&source_path)
            .unwrap()
            .set_len(COPY_CHUNK_BYTES as u64)
            .unwrap();

        wait_until(|| cache.snapshot().copies_failed == 1);

        let destination = cache_dir.path().join("m").join("partial.mkv");
        assert!(!destination.exists(), "failed copy must not be published");

        let remaining_temporary_files: Vec<_> = std::fs::read_dir(&temporary_directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(".partial.mkv.") && name.ends_with(".jpcopy")
            })
            .collect();

        assert!(
            remaining_temporary_files.is_empty(),
            "failed copy must remove its partial temporary file"
        );

        assert_eq!(backing.source(), "master");
        assert!(!backing.has_ticket());

        let snapshot = cache.snapshot();
        assert_eq!(snapshot.copies_started, 1);
        assert_eq!(snapshot.copies_failed, 1);
        assert_eq!(snapshot.copies_completed, 0);
        assert_eq!(snapshot.copies_cancelled, 0);
        assert_eq!(snapshot.copies_in_progress, 0);
        assert_eq!(snapshot.bytes_copied, 0);
        assert_eq!(snapshot.staged_files, 0);
        assert_eq!(snapshot.staged_bytes, 0);
        assert!(
            snapshot.last_error.as_deref().is_some_and(|error| {
                error.contains("master file ended before the expected size")
            }),
            "expected unexpected-EOF failure, got {:?}",
            snapshot.last_error
        );

        let inner = lock(&cache.inner, "test StagingCache.inner");
        assert_eq!(inner.reserved_bytes, 0);
        assert!(inner.jobs.is_empty());
    }

    #[test]
    fn source_change_during_copy_fails_and_backs_off() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let (file, modified) = master_file(master_dir.path(), "d.mkv", b"abcdef");
        let config = staging_config("stage", cache_dir.path(), None, StagingConfig::default());
        let cache = new_cache(&config);
        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);

        // The recorded size disagrees with the file, as if it changed.
        cache.start_or_attach(
            request("m", "d.mkv", &file, 4, modified, &backing),
            &no_lease,
        );
        wait_until(|| cache.snapshot().copies_failed == 1);

        assert!(matches!(
            cache.start_or_attach(
                request("m", "d.mkv", &file, 4, modified, &backing),
                &no_lease
            ),
            StartOutcome::Skipped(SkipReason::Backoff)
        ));
        assert_eq!(backing.source(), "master");
    }

    #[test]
    fn least_recently_read_file_is_evicted_first() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let config = staging_config(
            "stage",
            cache_dir.path(),
            Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(2),
            }),
            StagingConfig::default(),
        );
        let cache = new_cache(&config);

        for name in ["one.mkv", "two.mkv", "three.mkv"] {
            let (file, modified) = master_file(master_dir.path(), name, b"data");
            let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);
            cache.start_or_attach(request("m", name, &file, 4, modified, &backing), &no_lease);
            wait_until(|| backing.source() == "cache");
            drop(backing);
            std::thread::sleep(Duration::from_millis(20));
        }

        // `one.mkv` was the least recently used and made room for `three.mkv`.
        assert!(!cache_dir.path().join("m").join("one.mkv").exists());
        assert!(cache_dir.path().join("m").join("two.mkv").exists());
        assert!(cache_dir.path().join("m").join("three.mkv").exists());
        assert_eq!(cache.snapshot().evictions, 1);
    }

    #[test]
    fn open_staged_file_is_not_evicted() {
        let cache_dir = tempfile::tempdir().unwrap();
        let config = staging_config(
            "stage",
            cache_dir.path(),
            Some(CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: Some(0),
            }),
            StagingConfig::default(),
        );
        std::fs::create_dir_all(cache_dir.path().join("m")).unwrap();
        std::fs::write(cache_dir.path().join("m").join("held.mkv"), b"held").unwrap();
        let cache = new_cache(&config);

        let guard = cache.open_staged("m", Path::new("held.mkv")).unwrap();
        assert_eq!(cache.enforce_limits(), 0);
        drop(guard);
        assert_eq!(cache.snapshot().staged_files, 1);
    }

    #[test]
    fn oversized_file_is_skipped() {
        let master_dir = tempfile::tempdir().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let (file, modified) = master_file(master_dir.path(), "big.mkv", &[0u8; 64]);
        let config = staging_config(
            "stage",
            cache_dir.path(),
            Some(CacheLimits {
                maximum_size: Some("10B".to_string()),
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),
            StagingConfig::default(),
        );
        let cache = new_cache(&config);
        let backing = HandleBacking::new(Arc::clone(&file), "master", None, None);

        assert!(matches!(
            cache.start_or_attach(
                request("m", "big.mkv", &file, 64, modified, &backing),
                &no_lease
            ),
            StartOutcome::Skipped(SkipReason::TooLarge)
        ));
        assert_eq!(cache.snapshot().copies_skipped, 1);
    }

    #[test]
    fn promotion_moves_valid_staged_file_into_policy_cache() {
        let stage_dir = tempfile::tempdir().unwrap();
        let policy_dir = tempfile::tempdir().unwrap();
        let config = staging_config("stage", stage_dir.path(), None, StagingConfig::default());
        std::fs::create_dir_all(stage_dir.path().join("m").join("shows")).unwrap();
        let staged = stage_dir.path().join("m").join("shows").join("e1.mkv");
        std::fs::write(&staged, b"episode").unwrap();
        let modified = std::fs::metadata(&staged).unwrap().modified().unwrap();
        let cache = new_cache(&config);

        let policy = CacheStore {
            path: policy_dir.path().to_path_buf(),
        };

        let outcome = cache
            .try_promote(
                &policy,
                "m",
                Path::new("shows/e1.mkv"),
                7,
                modified,
                &io_stats(),
                None,
            )
            .unwrap();

        assert_eq!(outcome, PromoteOutcome::Moved);
        assert!(!staged.exists());
        assert!(!stage_dir.path().join("m").join("shows").exists());
        assert_eq!(
            std::fs::read(policy_dir.path().join("m").join("shows").join("e1.mkv")).unwrap(),
            b"episode"
        );
        assert_eq!(cache.snapshot().promotions, 1);
        assert_eq!(cache.snapshot().staged_files, 0);
    }

    #[test]
    fn promotion_ignores_staged_file_that_does_not_match_master() {
        let stage_dir = tempfile::tempdir().unwrap();
        let policy_dir = tempfile::tempdir().unwrap();
        let config = staging_config("stage", stage_dir.path(), None, StagingConfig::default());
        std::fs::create_dir_all(stage_dir.path().join("m")).unwrap();
        let staged = stage_dir.path().join("m").join("x.mkv");
        std::fs::write(&staged, b"old").unwrap();
        let modified = std::fs::metadata(&staged).unwrap().modified().unwrap();
        let cache = new_cache(&config);
        let policy = CacheStore {
            path: policy_dir.path().to_path_buf(),
        };

        let outcome = cache
            .try_promote(
                &policy,
                "m",
                Path::new("x.mkv"),
                999,
                modified,
                &io_stats(),
                None,
            )
            .unwrap();

        assert_eq!(outcome, PromoteOutcome::NotStaged);
        assert!(staged.exists());
    }

    #[test]
    fn prune_expired_failures_removes_expired_and_preserves_recent_ones() {
        let stage_dir = tempfile::tempdir().unwrap();
        let staging = StagingConfig {
            failure_backoff: "10s".into(),
            ..StagingConfig::default()
        };
        let config = staging_config("stage", stage_dir.path(), None, staging);
        let cache = new_cache(&config);

        let expired_key = ("m".to_string(), PathBuf::from("expired.mkv"));
        let recent_key = ("m".to_string(), PathBuf::from("recent.mkv"));

        {
            let mut inner = lock(&cache.inner, "StagingCache.inner");
            inner.failures.insert(
                expired_key.clone(),
                Instant::now() - Duration::from_secs(20),
            );
            inner.failures.insert(recent_key.clone(), Instant::now());
        }

        assert_eq!(cache.prune_expired_failures(), 1);

        let inner = lock(&cache.inner, "StagingCache.inner");
        assert!(!inner.failures.contains_key(&expired_key));
        assert!(inner.failures.contains_key(&recent_key));
    }

    #[test]
    fn maintenance_removes_stale_copies_within_deletion_limit() {
        let stage_dir = tempfile::tempdir().unwrap();
        let config = staging_config("stage", stage_dir.path(), None, StagingConfig::default());
        std::fs::create_dir_all(stage_dir.path().join("m")).unwrap();
        let keep = stage_dir.path().join("m").join("keep.mkv");
        let stale = stage_dir.path().join("m").join("stale.mkv");
        std::fs::write(&keep, b"same").unwrap();
        std::fs::write(&stale, b"old!").unwrap();
        let keep_modified = std::fs::metadata(&keep).unwrap().modified().unwrap();
        let cache = new_cache(&config);

        let mut inventory = HashMap::new();
        inventory.insert(
            "/keep.mkv".to_string(),
            crate::library_snapshot::MasterFileMetadata {
                size: 4,
                modified: jiff::Timestamp::try_from(keep_modified).unwrap(),
            },
        );
        inventory.insert(
            "/stale.mkv".to_string(),
            crate::library_snapshot::MasterFileMetadata {
                size: 9999,
                modified: jiff::Timestamp::try_from(keep_modified).unwrap(),
            },
        );

        let mut inventories = HashMap::new();
        inventories.insert(
            "m".to_string(),
            crate::app::MasterFileInventory::new(inventory),
        );

        // The default limit is 50%: removing 1 of 2 files is allowed.
        let removed = cache
            .maintain(&inventories, &HashSet::new(), false)
            .unwrap();

        assert_eq!(removed, 1);
        assert!(keep.exists());
        assert!(!stale.exists());
    }

    #[test]
    fn reflection_staging_cache_serves_master_without_policy_link() {
        let cache_dir = tempfile::tempdir().unwrap();
        let staging = staging_config(
            "reflection-stage",
            cache_dir.path(),
            None,
            StagingConfig::default(),
        );

        let refresh: crate::config::RefreshConfig = serde_yaml::from_str("{}").unwrap();

        let config = crate::config::Config {
            masters: Vec::new(),
            caches: vec![staging],
            cache_order: None,
            views: Vec::new(),
            refresh,
            access: Default::default(),
            availability: Default::default(),
            reflections: vec![crate::config::ReflectionConfig {
                id: "reflection".to_string(),
                mount: "/tmp/reflection".to_string(),
                master: "master-a".to_string(),
                root: "/media".to_string(),
                access: None,
                subpaths: Vec::new(),
                staging_cache: Some("reflection-stage".to_string()),
            }],
            share_cached_files_across_views: false,
            library_snapshots: Default::default(),
            library_retry: Default::default(),
            metrics: Default::default(),
        };

        let registry = StagingRegistry {
            caches: Mutex::new(HashMap::new()),
            view_map: Mutex::new(HashMap::new()),
            policy_links: Mutex::new(HashMap::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
        };

        registry.apply_config(&config).unwrap();

        let cache = registry.get("reflection-stage").unwrap();
        assert!(
            lock(&cache.served_masters, "test.served_masters").contains("master-a"),
            "reflection master should be registered on its staging cache"
        );
        assert!(
            registry
                .staging_for_policy_cache("some-policy-cache")
                .is_empty(),
            "reflection staging must not create a policy-cache link"
        );
    }
}

#[cfg(test)]
mod staging_attempt_throttle_tests {
    use super::*;

    #[test]
    fn staging_attempt_throttle_applies_after_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("staging-throttle-test");
        std::fs::write(&path, b"test").unwrap();
        let file = Arc::new(File::open(path).unwrap());
        let backing = HandleBacking::new(file, "master", None, None);
        let start = Instant::now();

        assert!(backing.try_begin_staging_attempt_at(start));
        backing.mark_authorized();
        assert!(backing.is_authorized());

        assert!(
            !backing.try_begin_staging_attempt_at(start + Duration::from_millis(999)),
            "authorization must not bypass staging-attempt throttling"
        );
        assert!(backing.try_begin_staging_attempt_at(start + Duration::from_secs(1)));
        assert!(!backing.try_begin_staging_attempt_at(start + Duration::from_millis(1999)));
        assert!(backing.try_begin_staging_attempt_at(start + Duration::from_secs(2)));
    }

    #[test]
    fn relevant_request_throttle_is_independent_and_one_second() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relevant-request-throttle-test");
        std::fs::write(&path, b"test").unwrap();
        let file = Arc::new(File::open(path).unwrap());
        let backing = HandleBacking::new(file, "master", None, None);
        let start = Instant::now();

        assert!(backing.try_begin_relevant_request_at(start));
        assert!(
            !backing.try_begin_relevant_request_at(start + Duration::from_millis(999)),
            "relevant activity should be throttled per handle"
        );
        assert!(backing.try_begin_relevant_request_at(start + Duration::from_secs(1)));

        // Activity recording must not consume the staging-attempt throttle.
        assert!(backing.try_begin_staging_attempt_at(start));
    }
}
