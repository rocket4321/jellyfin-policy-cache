use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Default)]
pub struct IoStats {
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub copy_time: Duration,

    pub cache_reads: u64,
    pub cache_read_bytes: u64,
    pub cache_read_time: Duration,

    pub master_reads: u64,
    pub master_read_bytes: u64,
    pub master_read_time: Duration,

    pub active_copies: u64,
    pub active_cache_reads: u64,
    pub active_master_reads: u64,

    pub peak_active_copies: u64,
    pub peak_active_cache_reads: u64,
    pub peak_active_master_reads: u64,

    pub copy_errors: u64,
    pub cache_read_errors: u64,
    pub master_read_errors: u64,
}

pub type SharedIoStats = Arc<Mutex<IoStats>>;

pub(crate) fn lock_stats(stats: &SharedIoStats) -> std::sync::MutexGuard<'_, IoStats> {
    stats.lock().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned I/O statistics mutex");
        poisoned.into_inner()
    })
}

#[derive(Debug, Clone, Copy)]
pub enum ActiveIoKind {
    Copy,
    CacheRead,
    MasterRead,
}

pub struct ActiveIoGuard {
    stats: SharedIoStats,
    kind: ActiveIoKind,
}

impl ActiveIoGuard {
    pub fn new(stats: SharedIoStats, kind: ActiveIoKind) -> Self {
        {
            let mut stats_guard = lock_stats(&stats);

            match kind {
                ActiveIoKind::Copy => stats_guard.active_copies += 1,
                ActiveIoKind::CacheRead => stats_guard.active_cache_reads += 1,
                ActiveIoKind::MasterRead => stats_guard.active_master_reads += 1,
            }

            if stats_guard.active_copies > stats_guard.peak_active_copies {
                stats_guard.peak_active_copies = stats_guard.active_copies;
            }
            if stats_guard.active_cache_reads > stats_guard.peak_active_cache_reads {
                stats_guard.peak_active_cache_reads = stats_guard.active_cache_reads;
            }
            if stats_guard.active_master_reads > stats_guard.peak_active_master_reads {
                stats_guard.peak_active_master_reads = stats_guard.active_master_reads;
            }
        }

        Self { stats, kind }
    }
}

impl Drop for ActiveIoGuard {
    fn drop(&mut self) {
        let mut stats = lock_stats(&self.stats);

        match self.kind {
            ActiveIoKind::Copy => stats.active_copies -= 1,
            ActiveIoKind::CacheRead => stats.active_cache_reads -= 1,
            ActiveIoKind::MasterRead => stats.active_master_reads -= 1,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IoStatsSnapshot {
    pub files_copied: u64,
    pub bytes_copied: u64,
    pub copy_time_ms: u64,

    pub cache_reads: u64,
    pub cache_read_bytes: u64,
    pub cache_read_time_ms: u64,

    pub master_reads: u64,
    pub master_read_bytes: u64,
    pub master_read_time_ms: u64,

    pub copy_throughput_bytes_per_sec: f64,
    pub cache_read_throughput_bytes_per_sec: f64,
    pub master_read_throughput_bytes_per_sec: f64,

    pub peak_active_copies: u64,
    pub peak_active_cache_reads: u64,
    pub peak_active_master_reads: u64,

    pub copy_errors: u64,
    pub cache_read_errors: u64,
    pub master_read_errors: u64,
}

impl IoStats {
    pub fn log(&self) {
        let copy_throughput = if self.copy_time.is_zero() {
            0.0
        } else {
            self.bytes_copied as f64 / self.copy_time.as_secs_f64()
        };

        let cache_read_throughput = if self.cache_read_time.is_zero() {
            0.0
        } else {
            self.cache_read_bytes as f64 / self.cache_read_time.as_secs_f64()
        };

        let master_read_throughput = if self.master_read_time.is_zero() {
            0.0
        } else {
            self.master_read_bytes as f64 / self.master_read_time.as_secs_f64()
        };

        tracing::info!(
            "I/O statistics: copied={} files, {} bytes in {:?} ({:.2} MiB/s, {} errors); \
         cache reads={} ({} bytes, {:?}, {:.2} MiB/s, {} errors); \
         master reads={} ({} bytes, {:?}, {:.2} MiB/s, {} errors); \
         peak active: copies={}, cache reads={}, master reads={}",
            self.files_copied,
            self.bytes_copied,
            self.copy_time,
            copy_throughput / (1024.0 * 1024.0),
            self.copy_errors,
            self.cache_reads,
            self.cache_read_bytes,
            self.cache_read_time,
            cache_read_throughput / (1024.0 * 1024.0),
            self.cache_read_errors,
            self.master_reads,
            self.master_read_bytes,
            self.master_read_time,
            master_read_throughput / (1024.0 * 1024.0),
            self.master_read_errors,
            self.peak_active_copies,
            self.peak_active_cache_reads,
            self.peak_active_master_reads,
        );
    }
    pub fn snapshot(&self) -> IoStatsSnapshot {
        IoStatsSnapshot {
            files_copied: self.files_copied,
            bytes_copied: self.bytes_copied,
            copy_time_ms: self.copy_time.as_millis() as u64,

            cache_reads: self.cache_reads,
            cache_read_bytes: self.cache_read_bytes,
            cache_read_time_ms: self.cache_read_time.as_millis() as u64,

            master_reads: self.master_reads,
            master_read_bytes: self.master_read_bytes,
            master_read_time_ms: self.master_read_time.as_millis() as u64,

            copy_throughput_bytes_per_sec: if self.copy_time.is_zero() {
                0.0
            } else {
                self.bytes_copied as f64 / self.copy_time.as_secs_f64()
            },

            cache_read_throughput_bytes_per_sec: if self.cache_read_time.is_zero() {
                0.0
            } else {
                self.cache_read_bytes as f64 / self.cache_read_time.as_secs_f64()
            },

            master_read_throughput_bytes_per_sec: if self.master_read_time.is_zero() {
                0.0
            } else {
                self.master_read_bytes as f64 / self.master_read_time.as_secs_f64()
            },

            peak_active_copies: self.peak_active_copies,
            peak_active_cache_reads: self.peak_active_cache_reads,
            peak_active_master_reads: self.peak_active_master_reads,

            copy_errors: self.copy_errors,
            cache_read_errors: self.cache_read_errors,
            master_read_errors: self.master_read_errors,
        }
    }
}
