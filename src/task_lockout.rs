use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

type TaskLockoutKey = (String, String);

#[derive(Default)]
struct TaskLockoutEntry {
    completed: Option<Instant>,
    active: bool,
}

/// In-memory lockouts and atomic execution claims for Jellyfin tasks.
///
/// The manager is shared across workers and survives configuration reloads.
#[derive(Default)]
pub(crate) struct TaskLockoutManager {
    entries: Mutex<HashMap<TaskLockoutKey, TaskLockoutEntry>>,
}

/// Why an execution claim could not be acquired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskLockoutBlock {
    AlreadyRunning,
    LockedOut(Duration),
}

/// An exclusive claim for one master/action pair.
///
/// The claim starts a lockout only if `mark_attempted` was called before it
/// is dropped. This makes gate refusals and other pre-execution skips free.
pub(crate) struct TaskLockoutClaim<'a> {
    manager: &'a TaskLockoutManager,
    key: TaskLockoutKey,
    lockout: Duration,
    attempted: bool,
}

impl TaskLockoutClaim<'_> {
    /// Marks the point at which the operation actually begins.
    pub(crate) fn mark_attempted(&mut self) {
        self.attempted = true;
    }
}

impl Drop for TaskLockoutClaim<'_> {
    fn drop(&mut self) {
        let mut entries = self
            .manager
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let remove_entry = if let Some(entry) = entries.get_mut(&self.key) {
            entry.active = false;

            if self.attempted {
                if self.lockout.is_zero() {
                    entry.completed = None;
                    true
                } else {
                    entry.completed = Some(Instant::now());
                    false
                }
            } else {
                entry.completed.is_none()
            }
        } else {
            false
        };

        if remove_entry {
            entries.remove(&self.key);
        }
    }
}

impl TaskLockoutManager {
    /// Atomically checks the lockout and claims exclusive execution.
    ///
    /// An active claim blocks another caller even when `lockout` is zero.
    pub(crate) fn try_claim(
        &self,
        master_id: &str,
        action: &str,
        lockout: Duration,
    ) -> Result<TaskLockoutClaim<'_>, TaskLockoutBlock> {
        let key = (master_id.to_owned(), action.to_owned());
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let entry = entries.entry(key.clone()).or_default();

        if entry.active {
            return Err(TaskLockoutBlock::AlreadyRunning);
        }

        if let Some(completed) = entry.completed {
            let elapsed = completed.elapsed();
            if elapsed < lockout {
                return Err(TaskLockoutBlock::LockedOut(lockout - elapsed));
            }

            entry.completed = None;
        }

        entry.active = true;

        Ok(TaskLockoutClaim {
            manager: self,
            key,
            lockout,
            attempted: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };
    use std::thread;

    #[test]
    fn active_claim_blocks_another_claim_even_without_lockout() {
        let manager = TaskLockoutManager::default();
        let claim = manager.try_claim("master", "RefreshLibrary", Duration::ZERO);
        assert!(claim.is_ok());

        assert_eq!(
            manager
                .try_claim("master", "RefreshLibrary", Duration::ZERO)
                .err(),
            Some(TaskLockoutBlock::AlreadyRunning)
        );

        drop(claim);
    }

    #[test]
    fn dropping_unattempted_claim_does_not_start_lockout() {
        let manager = TaskLockoutManager::default();

        let claim = manager
            .try_claim("master", "RefreshLibrary", Duration::from_secs(60))
            .unwrap();
        drop(claim);

        assert!(
            manager
                .try_claim("master", "RefreshLibrary", Duration::from_secs(60))
                .is_ok()
        );
    }

    #[test]
    fn dropping_attempted_claim_starts_lockout() {
        let manager = TaskLockoutManager::default();

        let mut claim = manager
            .try_claim("master", "RefreshLibrary", Duration::from_secs(60))
            .unwrap();
        claim.mark_attempted();
        drop(claim);

        match manager.try_claim("master", "RefreshLibrary", Duration::from_secs(60)) {
            Err(TaskLockoutBlock::LockedOut(remaining)) => {
                assert!(!remaining.is_zero());
                assert!(remaining <= Duration::from_secs(60));
            }
            Ok(_) => panic!("Expected active lockout, but a second claim succeeded."),
            Err(other) => panic!("Expected active lockout, got {other:?}"),
        }
    }

    #[test]
    fn zero_duration_attempt_removes_its_entry() {
        let manager = TaskLockoutManager::default();

        let mut claim = manager
            .try_claim("master", "RefreshLibrary", Duration::ZERO)
            .unwrap();
        claim.mark_attempted();
        drop(claim);

        assert!(manager.entries.lock().unwrap().is_empty());
        assert!(
            manager
                .try_claim("master", "RefreshLibrary", Duration::ZERO)
                .is_ok()
        );
    }

    #[test]
    fn expired_lockout_is_cleared_when_key_is_claimed_again() {
        let manager = TaskLockoutManager::default();
        let key = ("master".to_string(), "RefreshLibrary".to_string());

        manager.entries.lock().unwrap().insert(
            key,
            TaskLockoutEntry {
                completed: Some(Instant::now() - Duration::from_secs(10)),
                active: false,
            },
        );

        let claim = manager
            .try_claim("master", "RefreshLibrary", Duration::from_secs(1))
            .unwrap();

        let entries = manager.entries.lock().unwrap();
        let entry = entries
            .get(&("master".to_string(), "RefreshLibrary".to_string()))
            .expect("active claim should retain its entry");
        assert!(entry.active);
        assert_eq!(entry.completed, None);
        drop(entries);
        drop(claim);
    }

    #[test]
    fn different_masters_and_actions_have_independent_claims() {
        let manager = TaskLockoutManager::default();

        let first = manager
            .try_claim("master-a", "RefreshLibrary", Duration::ZERO)
            .unwrap();
        let second = manager
            .try_claim("master-b", "RefreshLibrary", Duration::ZERO)
            .unwrap();
        let third = manager
            .try_claim("master-a", "media-info repair", Duration::ZERO)
            .unwrap();

        drop((first, second, third));
    }

    #[test]
    fn concurrent_callers_cannot_acquire_the_same_claim() {
        const THREADS: usize = 8;

        let manager = Arc::new(TaskLockoutManager::default());
        let barrier = Arc::new(Barrier::new(THREADS));
        let successes = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let manager = Arc::clone(&manager);
                let barrier = Arc::clone(&barrier);
                let successes = Arc::clone(&successes);

                thread::spawn(move || {
                    let claim = manager.try_claim("master", "RefreshLibrary", Duration::ZERO);

                    if claim.is_ok() {
                        successes.fetch_add(1, Ordering::SeqCst);
                    }

                    // Keep any successful claim alive until every thread
                    // has attempted acquisition.
                    barrier.wait();
                    drop(claim);
                })
            })
            .collect();

        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(successes.load(Ordering::SeqCst), 1);
    }
}
