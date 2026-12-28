use crate::config::MasterTrigger;
use crate::config::{
    AutomaticCommandPolicy, AvailabilityConfig, CommandSpec, DeactivationTrigger,
    ManualCommandPolicy, MasterAvailabilityConfig, parse_duration,
};
use crate::history::{self, Event as HistoryEvent};
use jiff::Timestamp;
use std::{
    collections::HashMap,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
    sync::Mutex as AsyncMutex,
    task::JoinHandle,
    time::timeout as tokio_timeout,
};

#[derive(Debug, Clone)]
pub struct MasterAvailabilitySnapshot {
    pub id: String,
    pub state: String,
    pub manual_offline: bool,
    pub orchestrator_started: bool,
    pub last_transition_at: Option<Timestamp>,
    pub last_detected_online: Option<bool>,
    pub last_detected_at: Option<Timestamp>,
    /// Seconds since the master last had an active file lease. `None` while
    /// leases are held or when idle tracking has not started.
    pub idle_seconds: Option<u64>,
    /// Count of automatic idle deactivations since this process started.
    pub idle_deactivations: u64,
}

#[derive(Default)]
struct MasterState {
    state: String,
    manual_offline: bool,
    orchestrator_started: bool,
    active_leases: usize,
    last_transition_at: Option<Timestamp>,
    active_since: Option<Instant>,
    last_detected_online: Option<bool>,
    last_detected_at: Option<Timestamp>,
    idle_since: Option<std::time::Instant>,
    after_operation_pending: bool,
    idle_deactivations: u64,
}
#[derive(Clone)]
struct MasterAvailabilitySettings {
    config: MasterAvailabilityConfig,
    paths: Vec<PathBuf>,
}

struct AvailabilitySettings {
    global: Arc<AvailabilityConfig>,
    masters: HashMap<String, Arc<MasterAvailabilitySettings>>,
}

#[derive(Clone, Copy)]
struct ActivationRequest {
    manual: bool,
    trigger: MasterTrigger,
}

struct MasterEntry {
    // Serializes activation, manual state changes, and shutdown.
    operation: AsyncMutex<()>,
    // Protects only short-lived state snapshots/updates, never external commands.
    state: AsyncMutex<MasterState>,
}

pub struct MasterAvailabilityManager {
    settings: std::sync::RwLock<AvailabilitySettings>,
    // Entries are retained after removal so outstanding leases can be released.
    entries: Mutex<HashMap<String, Arc<MasterEntry>>>,
    after_operation_notify: tokio::sync::Notify,
}

fn settings_read_lock(
    lock: &std::sync::RwLock<AvailabilitySettings>,
) -> std::sync::RwLockReadGuard<'_, AvailabilitySettings> {
    lock.read().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned master availability settings read lock");
        poisoned.into_inner()
    })
}

fn settings_write_lock(
    lock: &std::sync::RwLock<AvailabilitySettings>,
) -> std::sync::RwLockWriteGuard<'_, AvailabilitySettings> {
    lock.write().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned master availability settings write lock");
        poisoned.into_inner()
    })
}

fn entries_lock(
    lock: &Mutex<HashMap<String, Arc<MasterEntry>>>,
) -> std::sync::MutexGuard<'_, HashMap<String, Arc<MasterEntry>>> {
    lock.lock().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned master availability entries lock");
        poisoned.into_inner()
    })
}

impl MasterAvailabilityManager {
    pub fn new(global: AvailabilityConfig) -> Self {
        Self {
            settings: std::sync::RwLock::new(AvailabilitySettings {
                global: Arc::new(global),
                masters: HashMap::new(),
            }),
            entries: Mutex::new(HashMap::new()),
            after_operation_notify: tokio::sync::Notify::new(),
        }
    }

    pub fn register_master(
        &self,
        id: impl Into<String>,
        config: MasterAvailabilityConfig,
        paths: Vec<PathBuf>,
    ) {
        let id = id.into();

        {
            let mut entries = entries_lock(&self.entries);
            entries.entry(id.clone()).or_insert_with(|| {
                Arc::new(MasterEntry {
                    operation: AsyncMutex::new(()),
                    state: AsyncMutex::new(MasterState {
                        state: "unknown".into(),
                        ..Default::default()
                    }),
                })
            });
        }

        settings_write_lock(&self.settings)
            .masters
            .insert(id, Arc::new(MasterAvailabilitySettings { config, paths }));
    }

    pub fn replace_configuration(
        &self,
        global: AvailabilityConfig,
        masters: Vec<(String, MasterAvailabilityConfig, Vec<PathBuf>)>,
    ) {
        let new_masters: HashMap<_, _> = masters
            .into_iter()
            .map(|(id, config, paths)| (id, Arc::new(MasterAvailabilitySettings { config, paths })))
            .collect();

        {
            let mut entries = entries_lock(&self.entries);

            for id in new_masters.keys() {
                entries.entry(id.clone()).or_insert_with(|| {
                    Arc::new(MasterEntry {
                        operation: AsyncMutex::new(()),
                        state: AsyncMutex::new(MasterState {
                            state: "unknown".into(),
                            ..Default::default()
                        }),
                    })
                });
            }
        }

        // Publish the new global and per-master configuration together.
        // Existing MasterEntry objects and their runtime state are preserved.
        *settings_write_lock(&self.settings) = AvailabilitySettings {
            global: Arc::new(global),
            masters: new_masters,
        };
    }

    fn entry(&self, id: &str) -> Result<Arc<MasterEntry>, String> {
        entries_lock(&self.entries)
            .get(id)
            .cloned()
            .ok_or_else(|| format!("unknown master '{id}'"))
    }

    fn settings_for(
        &self,
        id: &str,
    ) -> Result<(Arc<AvailabilityConfig>, Arc<MasterAvailabilitySettings>), String> {
        let settings = settings_read_lock(&self.settings);

        let master = settings
            .masters
            .get(id)
            .ok_or_else(|| format!("unknown master '{id}'"))?;

        Ok((Arc::clone(&settings.global), Arc::clone(master)))
    }

    /// Whether playback matching may trigger automatic activation.
    pub fn playback_match_activation_enabled(&self, id: &str) -> Result<bool, String> {
        let (global, master) = self.settings_for(id)?;
        Ok(global.enabled
            && master.config.enabled
            && master
                .config
                .activation
                .contains(&crate::config::ActivationTrigger::PlaybackMatch))
    }

    /// Whether an episode-refresh threshold may trigger automatic activation.
    pub fn episode_refresh_threshold_activation_enabled(&self, id: &str) -> Result<bool, String> {
        let (global, master) = self.settings_for(id)?;
        Ok(global.enabled
            && master.config.enabled
            && master
                .config
                .activation
                .contains(&crate::config::ActivationTrigger::EpisodeRefreshThreshold))
    }

    /// Return the manual-offline flag without probing or changing master state.
    pub async fn is_manual_offline(&self, id: &str) -> Result<bool, String> {
        let entry = self.entry(id)?;
        let _ = self.settings_for(id)?;
        let state = entry.state.lock().await;
        Ok(state.manual_offline)
    }

    /// Whether an operator currently holds the master offline.
    ///
    /// Waits for any wake or shutdown in progress, because an automatic
    /// shutdown sets the same flag temporarily while it runs.
    pub async fn is_operator_offline(&self, id: &str) -> bool {
        let Ok(entry) = self.entry(id) else {
            return false;
        };
        let _operation = entry.operation.lock().await;
        entry.state.lock().await.manual_offline
    }

    pub async fn statuses(&self) -> Vec<MasterAvailabilitySnapshot> {
        let ids: Vec<String> = settings_read_lock(&self.settings)
            .masters
            .keys()
            .cloned()
            .collect();

        let entries: Vec<_> = {
            let entries = entries_lock(&self.entries);
            ids.into_iter()
                .filter_map(|id| entries.get(&id).map(|entry| (id, Arc::clone(entry))))
                .collect()
        };

        let mut result = Vec::with_capacity(entries.len());

        for (id, entry) in entries {
            // Do not probe mounts here: status queries must remain responsive during wake/shutdown.
            let state = entry.state.lock().await;

            result.push(MasterAvailabilitySnapshot {
                id,
                state: state.state.clone(),
                manual_offline: state.manual_offline,
                orchestrator_started: state.orchestrator_started,
                last_transition_at: state.last_transition_at,
                last_detected_online: state.last_detected_online,
                last_detected_at: state.last_detected_at,
                idle_seconds: if state.active_leases == 0 {
                    state.idle_since.map(|since| since.elapsed().as_secs())
                } else {
                    None
                },
                idle_deactivations: state.idle_deactivations,
            });
        }

        result
    }

    pub async fn activation_triggers_async(
        &self,
        id: &str,
    ) -> Result<Vec<crate::config::ActivationTrigger>, String> {
        let (_, master) = self.settings_for(id)?;
        Ok(master.config.activation.clone())
    }

    pub async fn set_manual_offline(&self, id: &str) -> Result<(), String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;

        // Check that the master still exists in the active configuration.
        let _ = self.settings_for(id)?;

        let mut state = entry.state.lock().await;
        state.manual_offline = true;
        state.state = "manual_offline".into();
        state.last_transition_at = Some(Timestamp::now());

        Ok(())
    }

    /// Clear the operator's offline override if the master is ready.
    ///
    /// Like [`Self::set_manual_offline`], this is not limited by activation
    /// triggers, command policies or whether orchestration is enabled. It
    /// never runs the wake command.
    pub async fn set_manual_online(&self, id: &str) -> Result<(), String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        let (global, master) = self.settings_for(id)?;
        let paths = master.paths.as_slice();

        let ready = readiness_ready(id, "status-readiness", &global.readiness, paths).await;

        let mut state = entry.state.lock().await;
        state.last_detected_online = Some(ready);
        state.last_detected_at = Some(Timestamp::now());

        if !ready {
            state.manual_offline = true;
            state.state = "manual_offline".into();
            state.active_since = None;
            state.last_transition_at = Some(Timestamp::now());

            return Err(format!(
                "master '{id}' mount test failed; master remains manually offline"
            ));
        }

        let transitioned = state.state != "available" || state.manual_offline;
        state.manual_offline = false;
        state.state = "available".into();
        state.last_transition_at = Some(Timestamp::now());
        if transitioned || state.active_since.is_none() {
            state.active_since = Some(Instant::now());
        }
        drop(state);

        if transitioned {
            history::global().record_lifecycle(
                HistoryEvent::MasterActivate,
                MasterTrigger::ManualActivation,
                id,
                Some(Duration::ZERO),
            );
        }

        Ok(())
    }

    pub async fn ensure_online(&self, id: &str, manual: bool) -> Result<(), String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        let (global, master) = self.settings_for(id)?;
        let config = &master.config;
        let paths = master.paths.as_slice();

        let trigger = if manual {
            MasterTrigger::ManualActivation
        } else {
            MasterTrigger::BeforeOperation
        };
        self.ensure_online_serialized(
            id,
            ActivationRequest { manual, trigger },
            &entry,
            &global,
            config,
            paths,
        )
        .await
        .map(|_| ())
    }

    #[cfg(test)]
    pub async fn ensure_online_and_acquire_lease(
        &self,
        id: &str,
        manual: bool,
    ) -> Result<(), String> {
        self.ensure_online_and_acquire_lease_with_trigger(
            id,
            manual,
            if manual {
                MasterTrigger::ManualActivation
            } else {
                MasterTrigger::BeforeOperation
            },
        )
        .await
        .map(|_| ())
    }

    #[cfg(test)]
    pub async fn ensure_online_and_acquire_lease_with_activation(
        &self,
        id: &str,
        manual: bool,
    ) -> Result<bool, String> {
        self.ensure_online_and_acquire_lease_with_trigger(
            id,
            manual,
            if manual {
                MasterTrigger::ManualActivation
            } else {
                MasterTrigger::ReadActivity
            },
        )
        .await
    }

    pub async fn ensure_online_and_acquire_lease_with_trigger(
        &self,
        id: &str,
        manual: bool,
        trigger: MasterTrigger,
    ) -> Result<bool, String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        let (global, master) = self.settings_for(id)?;
        let config = &master.config;
        let paths = master.paths.as_slice();

        let was_woken = self
            .ensure_online_serialized(
                id,
                ActivationRequest { manual, trigger },
                &entry,
                &global,
                config,
                paths,
            )
            .await?;

        let mut state = entry.state.lock().await;
        state.active_leases = state.active_leases.saturating_add(1);
        state.idle_since = None;

        Ok(was_woken)
    }

    pub async fn is_online_without_waking_with_trigger(
        &self,
        id: &str,
        trigger: MasterTrigger,
    ) -> Result<bool, String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        let (global, master) = self.settings_for(id)?;
        let config = &master.config;
        let paths = master.paths.as_slice();

        if !global.enabled {
            return Err("master availability orchestration is disabled".into());
        }

        if !config.enabled {
            return Err(format!("availability is disabled for master '{id}'"));
        }

        {
            let state = entry.state.lock().await;
            if state.manual_offline {
                return Ok(false);
            }
        }

        let ready = readiness_ready(id, "availability-readiness", &global.readiness, paths).await;

        let mut state = entry.state.lock().await;
        state.last_detected_online = Some(ready);
        state.last_detected_at = Some(Timestamp::now());
        let transitioned = ready && state.state != "available";

        if ready {
            state.state = "available".into();
            if transitioned || state.active_since.is_none() {
                state.active_since = Some(Instant::now());
            }
        } else {
            state.state = "unavailable".into();
            state.active_since = None;
        }
        state.last_transition_at = Some(Timestamp::now());
        drop(state);

        if transitioned {
            history::global().record_lifecycle(
                HistoryEvent::MasterActivate,
                trigger,
                id,
                Some(Duration::ZERO),
            );
        }
        Ok(ready)
    }

    /// Acquire a file lease only if the master is already ready.
    ///
    /// This method never runs lifecycle commands. It is intended for
    /// cache fallback decisions where an offline master must remain offline.
    pub async fn try_acquire_lease_if_online(&self, id: &str) -> Result<bool, String> {
        self.try_acquire_lease_if_online_with_trigger(id, MasterTrigger::ReadActivity)
            .await
    }

    pub async fn try_acquire_lease_if_online_with_trigger(
        &self,
        id: &str,
        trigger: MasterTrigger,
    ) -> Result<bool, String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        let (global, master) = self.settings_for(id)?;
        let config = &master.config;
        let paths = master.paths.as_slice();

        if !global.enabled {
            return Err("master availability orchestration is disabled".into());
        }

        if !config.enabled {
            return Err(format!("availability is disabled for master '{id}'"));
        }

        {
            let state = entry.state.lock().await;
            if state.manual_offline {
                return Ok(false);
            }
        }

        let ready = readiness_ready(id, "availability-readiness", &global.readiness, paths).await;

        let mut state = entry.state.lock().await;
        state.last_detected_online = Some(ready);
        state.last_detected_at = Some(Timestamp::now());
        if !ready {
            state.state = "unavailable".into();
            state.active_since = None;
            state.last_transition_at = Some(Timestamp::now());
            return Ok(false);
        }

        let transitioned = state.state != "available";
        state.state = "available".into();
        if transitioned || state.active_since.is_none() {
            state.active_since = Some(Instant::now());
        }
        state.last_transition_at = Some(Timestamp::now());
        state.active_leases = state.active_leases.saturating_add(1);
        state.idle_since = None;
        drop(state);

        if transitioned {
            history::global().record_lifecycle(
                HistoryEvent::MasterActivate,
                trigger,
                id,
                Some(Duration::ZERO),
            );
        }
        Ok(true)
    }

    async fn ensure_online_serialized(
        &self,
        id: &str,
        request: ActivationRequest,
        entry: &MasterEntry,
        global: &AvailabilityConfig,
        config: &MasterAvailabilityConfig,
        paths: &[PathBuf],
    ) -> Result<bool, String> {
        let ActivationRequest { manual, trigger } = request;
        let manual = manual
            || matches!(
                trigger,
                MasterTrigger::ManualActivation | MasterTrigger::ManualRefresh
            );
        // Only an explicit activation request may override an operator's
        // offline setting. A manual refresh uses the manual wake policy but
        // must leave the override alone.
        let overrides_offline = trigger == MasterTrigger::ManualActivation;

        if !global.enabled {
            tracing::info!(
                master_id = %id,
                manual,
                reason = "global_availability_disabled",
                "Master activation not permitted"
            );
            return Err("master availability orchestration is disabled".into());
        }

        if !config.enabled {
            tracing::info!(
                master_id = %id,
                manual,
                reason = "master_availability_disabled",
                "Master activation not permitted"
            );
            return Err(format!("availability is disabled for master '{id}'"));
        }

        {
            let state = entry.state.lock().await;
            if state.manual_offline && !overrides_offline {
                tracing::info!(
                    master_id = %id,
                    manual,
                    reason = "manual_offline",
                    "Automatic master activation blocked"
                );
                return Err(format!("master '{id}' is manually offline"));
            }
        }

        let activation_started = Instant::now();
        let ready = readiness_ready(id, "activation-readiness", &global.readiness, paths).await;

        let already_ready_transition = {
            let mut state = entry.state.lock().await;
            state.last_detected_online = Some(ready);
            state.last_detected_at = Some(Timestamp::now());
            if ready {
                let transitioned = state.state != "available" || state.manual_offline;
                if overrides_offline {
                    state.manual_offline = false;
                }
                state.state = "available".into();
                state.last_transition_at = Some(Timestamp::now());
                if transitioned || state.active_since.is_none() {
                    state.active_since = Some(Instant::now());
                }
                Some(transitioned)
            } else {
                state.state = if state.manual_offline {
                    "manual_offline"
                } else {
                    "unavailable"
                }
                .into();
                state.active_since = None;
                state.last_transition_at = Some(Timestamp::now());
                None
            }
        };

        if let Some(transitioned) = already_ready_transition {
            if transitioned {
                history::global().record_lifecycle(
                    HistoryEvent::MasterActivate,
                    trigger,
                    id,
                    Some(activation_started.elapsed()),
                );
            }
            tracing::debug!(
                master_id = %id,
                manual,
                transitioned,
                reason = "already_ready",
                "Master is already ready; activation command not required"
            );
            return Ok(false);
        }

        if !config.activation.contains(&trigger) {
            tracing::info!(master_id = %id, trigger = trigger.as_str(), reason = "activation_trigger_denied", "Master activation not permitted");
            return Err(format!(
                "master '{id}' activation trigger '{}' is not enabled",
                trigger.as_str()
            ));
        }

        let wake = match config.wake.clone() {
            Some(wake) => wake,
            None => {
                tracing::info!(
                    master_id = %id,
                    manual,
                    reason = "wake_command_not_configured",
                    "Master is unavailable but no wake command is configured"
                );
                return Err(format!(
                    "master '{id}' is unavailable and has no wake command"
                ));
            }
        };

        let permitted = if manual {
            wake.manual == ManualCommandPolicy::Enabled
        } else {
            wake.automatic == AutomaticCommandPolicy::WhenTriggered
        };

        if !permitted {
            tracing::info!(
                master_id = %id,
                manual,
                automatic_policy = ?wake.automatic,
                manual_policy = ?wake.manual,
                reason = "wake_policy_denied",
                "Master wake command is not permitted by policy"
            );

            let mut state = entry.state.lock().await;
            state.state = if state.manual_offline {
                "manual_offline"
            } else {
                "unavailable"
            }
            .into();
            state.last_transition_at = Some(Timestamp::now());

            return Err(format!(
                "wake command policy does not permit activation of '{id}'"
            ));
        }

        tracing::info!(
            master_id = %id,
            manual,
            "Master activation proceeding; wake policy permits command execution"
        );

        {
            let mut state = entry.state.lock().await;
            state.state = "starting".into();
            state.last_transition_at = Some(Timestamp::now());
        }

        let activation_result: Result<bool, String> = async {
            run_command(
                id,
                "activate",
                &wake.command,
                parse_duration(&wake.timeout)?,
            )
            .await?;

            {
                let mut state = entry.state.lock().await;
                state.orchestrator_started = true;

                if state.active_leases == 0 {
                    state.idle_since = Some(std::time::Instant::now());
                }
            }

            if let Some(verify) = wake.verify_command.as_ref() {
                run_command(
                    id,
                    "activate-verify",
                    verify,
                    parse_duration(&wake.timeout)?,
                )
                .await?;
            }

            let timeout = parse_duration(&global.readiness.timeout)?;
            let interval = parse_duration(&global.readiness.poll_interval)?;
            let deadline = tokio::time::Instant::now() + timeout;

            loop {
                let ready =
                    readiness_ready(id, "activation-readiness", &global.readiness, paths).await;

                {
                    let mut state = entry.state.lock().await;
                    state.last_detected_online = Some(ready);
                    state.last_detected_at = Some(Timestamp::now());
                }

                if ready {
                    return Ok(true);
                }

                if tokio::time::Instant::now() >= deadline {
                    tracing::info!(
                        master_id = %id,
                        manual,
                        reason = "readiness_timeout",
                        "Master activation did not reach readiness before timeout"
                    );
                    return Err(format!("master '{id}' did not become ready before timeout"));
                }

                tokio::time::sleep(
                    interval.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                )
                .await;
            }
        }
        .await;

        let mut state = entry.state.lock().await;

        let result = match activation_result {
            Ok(was_woken) => {
                state.manual_offline = false;
                state.state = "available".into();
                state.last_transition_at = Some(Timestamp::now());
                state.active_since = Some(Instant::now());

                tracing::info!(
                    master_id = %id,
                    manual,
                    was_woken,
                    state = "available",
                    "Master activation/readiness completed successfully"
                );
                Ok(was_woken)
            }
            Err(error) => {
                tracing::info!(
                    master_id = %id,
                    manual,
                    state = "unavailable",
                    error = %error,
                    "Master activation/readiness failed"
                );

                state.state = if state.manual_offline {
                    "manual_offline"
                } else {
                    "unavailable"
                }
                .into();
                state.last_transition_at = Some(Timestamp::now());
                Err(error)
            }
        };
        drop(state);

        if result.is_ok() {
            history::global().record_lifecycle(
                HistoryEvent::MasterActivate,
                trigger,
                id,
                Some(activation_started.elapsed()),
            );
        }
        result
    }

    pub async fn shutdown_master(&self, id: &str, manual: bool) -> Result<(), String> {
        self.shutdown_master_with_trigger(
            id,
            manual,
            if manual {
                MasterTrigger::ManualDeactivation
            } else {
                MasterTrigger::Idle
            },
        )
        .await
    }

    pub async fn shutdown_master_with_trigger(
        &self,
        id: &str,
        manual: bool,
        trigger: MasterTrigger,
    ) -> Result<(), String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        let (global, master) = self.settings_for(id)?;
        let config = &master.config;
        let paths = master.paths.as_slice();

        if !global.enabled {
            return Err("master availability orchestration is disabled".into());
        }

        if !config.enabled {
            return Err(format!("availability is disabled for master '{id}'"));
        }

        if !config.deactivation.contains(&trigger) {
            tracing::info!(master_id = %id, trigger = trigger.as_str(), reason = "deactivation_trigger_denied", "Master deactivation not permitted");
            return Err(format!(
                "master '{id}' deactivation trigger '{}' is not enabled",
                trigger.as_str()
            ));
        }

        let manual = manual || trigger == MasterTrigger::ManualDeactivation;
        let shutdown = config
            .shutdown
            .clone()
            .ok_or_else(|| format!("master '{id}' has no shutdown command"))?;

        {
            let state = entry.state.lock().await;

            if state.active_leases > 0 {
                return Err(format!(
                    "cannot shut down master '{id}': {} active file lease(s)",
                    state.active_leases
                ));
            }

            if !manual && state.manual_offline {
                return Err(format!(
                    "master '{id}' is manually offline; automatic shutdown is not attempted"
                ));
            }

            let permitted = if manual {
                shutdown.manual == ManualCommandPolicy::Enabled
            } else {
                match shutdown.automatic {
                    AutomaticCommandPolicy::WhenTriggered => true,
                    AutomaticCommandPolicy::Never => false,
                    AutomaticCommandPolicy::WhenStarted => state.orchestrator_started,
                }
            };

            if !permitted {
                return Err(format!(
                    "shutdown command policy does not permit deactivation of '{id}'"
                ));
            }
        }

        let command_timeout = parse_duration(&shutdown.timeout)?;
        let deactivation_timeout = parse_duration(&global.deactivation.timeout)?;
        let poll_interval = parse_duration(&global.readiness.poll_interval)?;

        {
            let mut state = entry.state.lock().await;
            state.manual_offline = true;
            state.state = "shutting_down".into();
            state.last_transition_at = Some(Timestamp::now());
        }

        if let Err(error) = run_command(id, "deactivate", &shutdown.command, command_timeout).await
        {
            let mut state = entry.state.lock().await;

            if !manual {
                // A failed automatic attempt must not leave the manual override
                // set; the next read can wake the master again.
                state.manual_offline = false;
            }

            state.state = "shutdown_failed".into();
            state.last_transition_at = Some(Timestamp::now());

            return Err(format!("shutdown command for '{id}' failed: {error}"));
        }

        let deadline = tokio::time::Instant::now() + deactivation_timeout;

        loop {
            let ready =
                readiness_ready(id, "deactivation-readiness", &global.readiness, paths).await;

            {
                let mut state = entry.state.lock().await;
                state.last_detected_online = Some(ready);
                state.last_detected_at = Some(Timestamp::now());
            }

            if !ready {
                let verification = match shutdown.verify_command.as_ref() {
                    None => Ok(()),
                    Some(command) => {
                        let now = tokio::time::Instant::now();

                        if now >= deadline {
                            Err("deactivation deadline reached before verification".to_string())
                        } else {
                            run_command(
                                id,
                                "deactivate-verify",
                                command,
                                command_timeout.min(deadline.saturating_duration_since(now)),
                            )
                            .await
                        }
                    }
                };

                if verification.is_ok() {
                    let mut state = entry.state.lock().await;

                    if manual {
                        state.state = "manual_offline".into();
                    } else {
                        // Automatic (idle) deactivation must not leave the manual
                        // override set, or later reads could never reactivate the
                        // master.
                        state.manual_offline = false;
                        state.state = "offline".into();
                        state.idle_deactivations = state.idle_deactivations.saturating_add(1);
                    }

                    state.orchestrator_started = false;
                    state.idle_since = None;
                    state.last_transition_at = Some(Timestamp::now());
                    let active_duration = state.active_since.take().map(|since| since.elapsed());
                    drop(state);
                    history::global().record_lifecycle(
                        HistoryEvent::MasterDeactivate,
                        trigger,
                        id,
                        active_duration,
                    );
                    return Ok(());
                }
            }

            let now = tokio::time::Instant::now();

            if now >= deadline {
                let mut state = entry.state.lock().await;

                if !manual {
                    state.manual_offline = false;
                }

                state.state = "shutdown_unconfirmed".into();
                state.last_transition_at = Some(Timestamp::now());

                return Err(format!(
                    "shutdown of master '{id}' was requested, but deactivation could not be confirmed before timeout"
                ));
            }

            tokio::time::sleep(poll_interval.min(deadline.saturating_duration_since(now))).await;
        }
    }

    pub async fn acquire_lease(&self, id: &str) -> Result<(), String> {
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;

        // Reject new leases for masters removed by a reload.
        let _ = self.settings_for(id)?;

        let mut state = entry.state.lock().await;

        if state.manual_offline {
            return Err(format!(
                "cannot acquire file lease for master '{id}': master is offline or shutting down"
            ));
        }

        state.active_leases = state.active_leases.saturating_add(1);
        state.idle_since = None;
        Ok(())
    }

    pub async fn release_lease(&self, id: &str) -> Result<(), String> {
        // Deliberately do not require active configuration here:
        // a lease acquired before removal must still be releasable.
        let entry = self.entry(id)?;
        let after_operation_enabled = {
            let settings = settings_read_lock(&self.settings);
            settings.global.enabled
                && settings.masters.get(id).is_some_and(|master| {
                    master.config.enabled
                        && master
                            .config
                            .deactivation
                            .contains(&DeactivationTrigger::AfterOperation)
                })
        };

        let mut state = entry.state.lock().await;

        if state.active_leases == 0 {
            return Err(format!("master '{id}' has no active lease to release"));
        }

        state.active_leases -= 1;

        let notify =
            state.active_leases == 0 && after_operation_enabled && state.orchestrator_started;

        if state.active_leases == 0 {
            state.idle_since = Some(std::time::Instant::now());

            if notify {
                state.after_operation_pending = true;
            }
        }

        drop(state);

        if notify {
            self.after_operation_notify.notify_one();
        }

        Ok(())
    }

    /// Wait for a final-lease-release notification.
    pub async fn wait_for_after_operation_notification(&self) {
        self.after_operation_notify.notified().await;
    }

    /// Process automatic shutdown requests queued by final lease releases.
    ///
    /// Shutdown commands run here, never inside the FUSE lease-release path.
    pub async fn deactivate_after_operation_masters(&self) -> Vec<(String, Result<(), String>)> {
        let entries: Vec<(String, Arc<MasterEntry>)> = entries_lock(&self.entries)
            .iter()
            .map(|(id, entry)| (id.clone(), Arc::clone(entry)))
            .collect();

        let mut results = Vec::new();

        for (id, entry) in entries {
            let eligible_by_config = {
                let settings = settings_read_lock(&self.settings);
                settings.global.enabled
                    && settings.masters.get(&id).is_some_and(|master| {
                        master.config.enabled
                            && master
                                .config
                                .deactivation
                                .contains(&DeactivationTrigger::AfterOperation)
                            && master.config.shutdown.as_ref().is_some_and(|shutdown| {
                                !matches!(shutdown.automatic, AutomaticCommandPolicy::Never)
                            })
                    })
            };

            let due = {
                let mut state = entry.state.lock().await;
                if !state.after_operation_pending {
                    false
                } else {
                    state.after_operation_pending = false;
                    eligible_by_config
                        && !state.manual_offline
                        && state.active_leases == 0
                        && state.orchestrator_started
                }
            };

            if !due {
                continue;
            }

            tracing::info!(
                "Master '{}' has released its final file lease; deactivating.",
                id
            );

            results.push((
                id.clone(),
                self.shutdown_master_with_trigger(&id, false, MasterTrigger::AfterOperation)
                    .await,
            ));
        }

        results
    }

    /// Deactivate automatically activated masters that have no file leases.
    ///
    /// `shutdown.idle_delay` is an optional grace period and defaults to 60 seconds.
    /// Called periodically by the main loop. Only masters started by this
    /// orchestrator are eligible for idle deactivation. After a failed attempt
    /// the idle timer restarts so the command is not retried every tick.
    pub async fn deactivate_idle_masters(&self) -> Vec<(String, Result<(), String>)> {
        let candidates: Vec<(String, Duration)> = {
            let settings = settings_read_lock(&self.settings);

            if !settings.global.enabled {
                return Vec::new();
            }

            settings
                .masters
                .iter()
                .filter(|(_, master)| {
                    master.config.enabled
                        && master
                            .config
                            .deactivation
                            .contains(&DeactivationTrigger::Idle)
                })
                .filter_map(|(id, master)| {
                    let shutdown = master.config.shutdown.as_ref()?;
                    if matches!(shutdown.automatic, AutomaticCommandPolicy::Never) {
                        return None;
                    }

                    let delay = master
                        .config
                        .idle_delay()
                        .unwrap_or(Duration::from_secs(60));
                    Some((id.clone(), delay))
                })
                .collect()
        };

        let mut results = Vec::new();

        for (id, delay) in candidates {
            let Ok(entry) = self.entry(&id) else {
                continue;
            };

            let due = {
                let state = entry.state.lock().await;

                !state.manual_offline
                    && state.active_leases == 0
                    && state.orchestrator_started
                    && state
                        .idle_since
                        .is_some_and(|since| since.elapsed() >= delay)
            };

            if !due {
                continue;
            }

            tracing::info!(
                "Master '{}' has been idle for at least {:?}; deactivating.",
                id,
                delay
            );

            let result = self
                .shutdown_master_with_trigger(&id, false, MasterTrigger::Idle)
                .await;

            if result.is_err() {
                entry.state.lock().await.idle_since = Some(std::time::Instant::now());
            }

            results.push((id, result));
        }

        results
    }

    #[cfg(test)]
    pub async fn active_leases(&self, id: &str) -> Result<usize, String> {
        let entry = self.entry(id)?;
        Ok(entry.state.lock().await.active_leases)
    }
}

async fn readiness_ready(
    master_id: &str,
    operation: &'static str,
    config: &crate::config::ReadinessConfig,
    paths: &[PathBuf],
) -> bool {
    if config.filesystem.enabled {
        if paths.is_empty() {
            return false;
        }
        for path in paths {
            match crate::mount_check::mount_present_exact(path) {
                Ok(true) => {}
                Ok(false) | Err(_) => return false,
            }
        }
    }
    if let Some(command) = config.command.as_ref() {
        let timeout = match parse_duration(&config.timeout) {
            Ok(value) => value,
            Err(_) => return false,
        };
        if run_command(master_id, operation, command, timeout)
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

async fn log_command_output<R>(
    reader: R,
    master_id: String,
    operation: &'static str,
    stream: &'static str,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();

        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {
                let output = line.trim_end_matches(&['\r', '\n'][..]);

                if stream == "stderr" {
                    tracing::warn!(
                        master_id = %master_id,
                        operation,
                        stream,
                        output,
                        "Master command output"
                    );
                } else {
                    tracing::info!(
                        master_id = %master_id,
                        operation,
                        stream,
                        output,
                        "Master command output"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    master_id = %master_id,
                    operation,
                    stream,
                    error = %error,
                    "Failed reading master command output"
                );
                break;
            }
        }
    }
}

struct ProcessGroupGuard {
    pgid: i32,
}

impl ProcessGroupGuard {
    fn terminate(&self) {
        let result = unsafe { libc::kill(-self.pgid, libc::SIGKILL) };

        if result == -1 {
            let error = std::io::Error::last_os_error();

            if error.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!(
                    pgid = self.pgid,
                    error = %error,
                    "Failed terminating master command process group"
                );
            }
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

async fn join_command_output(
    handle: JoinHandle<()>,
    master_id: &str,
    operation: &'static str,
    stream: &'static str,
) {
    if let Err(error) = handle.await {
        tracing::warn!(
            master_id,
            operation,
            stream,
            error = %error,
            "Master command output task failed"
        );
    }
}

async fn run_command(
    master_id: &str,
    operation: &'static str,
    command: &CommandSpec,
    timeout: Duration,
) -> Result<(), String> {
    command.validate("command")?;

    let program = command.program.as_str();
    let started = tokio::time::Instant::now();

    let mut process = Command::new(program);
    process
        .args(&command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    process.as_std_mut().process_group(0);

    let mut child = process.spawn().map_err(|error| {
        tracing::error!(
            master_id,
            operation,
            program,
            error = %error,
            "Could not start master command"
        );
        format!("could not start '{program}': {error}")
    })?;

    let pgid = child
        .id()
        .ok_or_else(|| format!("could not determine process ID for '{program}'"))?;

    let pgid = i32::try_from(pgid)
        .map_err(|_| format!("process ID for '{program}' exceeds the supported range"))?;

    let _process_group = ProcessGroupGuard { pgid };

    let stdout_task = child.stdout.take().map(|stdout| {
        tokio::spawn(log_command_output(
            stdout,
            master_id.to_string(),
            operation,
            "stdout",
        ))
    });

    let stderr_task = child.stderr.take().map(|stderr| {
        tokio::spawn(log_command_output(
            stderr,
            master_id.to_string(),
            operation,
            "stderr",
        ))
    });

    tracing::info!(master_id, operation, program, "Master command started");

    let result = match tokio_timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            // The command leader has exited. Terminate any remaining
            // descendants before waiting for their output pipes to close.
            _process_group.terminate();

            let elapsed_ms = started.elapsed().as_millis() as u64;

            tracing::info!(
                master_id,
                operation,
                program,
                %status,
                elapsed_ms,
                "Master command finished"
            );

            if status.success() {
                Ok(())
            } else {
                Err(format!("'{program}' exited with {status}"))
            }
        }
        Ok(Err(error)) => {
            _process_group.terminate();
            let _ = child.start_kill();
            let _ = child.wait().await;

            tracing::error!(
                master_id,
                operation,
                program,
                error = %error,
                "Failed waiting for master command"
            );

            Err(format!("failed waiting for '{program}': {error}"))
        }
        Err(_) => {
            _process_group.terminate();
            let _ = child.start_kill();
            let _ = child.wait().await;

            tracing::error!(
                master_id,
                operation,
                program,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Master command timed out"
            );

            Err(format!("'{program}' timed out"))
        }
    };

    if let Some(handle) = stdout_task {
        join_command_output(handle, master_id, operation, "stdout").await;
    }

    if let Some(handle) = stderr_task {
        join_command_output(handle, master_id, operation, "stderr").await;
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_for_reuses_shared_master_settings() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig::default());
        manager.register_master("master", MasterAvailabilityConfig::default(), Vec::new());

        let (_, first) = manager.settings_for("master").unwrap();
        let (_, second) = manager.settings_for("master").unwrap();

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn playback_match_activation_requires_enabled_playback_match_trigger() {
        let check = |global_enabled,
                     master_enabled,
                     activation: Vec<crate::config::ActivationTrigger>,
                     expected| {
            let manager = MasterAvailabilityManager::new(AvailabilityConfig {
                enabled: global_enabled,
                ..AvailabilityConfig::default()
            });
            manager.register_master(
                "master",
                MasterAvailabilityConfig {
                    enabled: master_enabled,
                    activation,
                    ..MasterAvailabilityConfig::default()
                },
                Vec::new(),
            );

            assert_eq!(
                manager.playback_match_activation_enabled("master").unwrap(),
                expected
            );
        };

        check(
            false,
            true,
            vec![crate::config::ActivationTrigger::PlaybackMatch],
            false,
        );
        check(
            true,
            false,
            vec![crate::config::ActivationTrigger::PlaybackMatch],
            false,
        );
        check(true, true, Vec::new(), false);
        check(
            true,
            true,
            vec![crate::config::ActivationTrigger::BeforeOperation],
            false,
        );
        check(
            true,
            true,
            vec![crate::config::ActivationTrigger::OnReadMiss],
            false,
        );
        check(
            true,
            true,
            vec![crate::config::ActivationTrigger::PlaybackMatch],
            true,
        );
    }

    #[test]
    fn episode_refresh_threshold_activation_requires_its_own_enabled_trigger() {
        let check = |global_enabled,
                     master_enabled,
                     activation: Vec<crate::config::ActivationTrigger>,
                     expected| {
            let manager = MasterAvailabilityManager::new(AvailabilityConfig {
                enabled: global_enabled,
                ..AvailabilityConfig::default()
            });
            manager.register_master(
                "master",
                MasterAvailabilityConfig {
                    enabled: master_enabled,
                    activation,
                    ..MasterAvailabilityConfig::default()
                },
                Vec::new(),
            );

            assert_eq!(
                manager
                    .episode_refresh_threshold_activation_enabled("master")
                    .unwrap(),
                expected
            );
        };

        use crate::config::ActivationTrigger as Trigger;

        check(false, true, vec![Trigger::EpisodeRefreshThreshold], false);
        check(true, false, vec![Trigger::EpisodeRefreshThreshold], false);
        check(true, true, Vec::new(), false);
        check(true, true, vec![Trigger::PlaybackMatch], false);
        check(true, true, vec![Trigger::BeforeOperation], false);
        check(true, true, vec![Trigger::EpisodeRefreshThreshold], true);
    }

    #[test]
    fn entries_lock_recovers_poisoned_entries_mutex() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig::default());

        let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = manager.entries.lock().unwrap();
            panic!("intentionally poison entries mutex");
        }));
        assert!(panic_result.is_err());

        let entries = entries_lock(&manager.entries);
        assert!(entries.is_empty());
    }

    #[test]
    fn settings_for_recovers_poisoned_settings_lock() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig::default());
        manager.register_master("master", MasterAvailabilityConfig::default(), Vec::new());

        let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = manager.settings.write().unwrap();
            panic!("intentionally poison settings lock");
        }));
        assert!(panic_result.is_err());

        assert!(manager.settings_for("master").is_ok());
    }

    #[test]
    fn master_availability_duration_uses_shared_parser() {
        for (value, expected) in [
            ("0", Duration::ZERO),
            ("250ms", Duration::from_millis(250)),
            ("2s", Duration::from_secs(2)),
            ("3m", Duration::from_secs(180)),
            ("1h", Duration::from_secs(3600)),
        ] {
            assert_eq!(parse_duration(value).unwrap(), expected);
        }

        for value in ["bad", "5", "5é"] {
            assert!(
                parse_duration(value).is_err(),
                "expected {value:?} to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn failed_manual_online_keeps_offline_and_does_not_wake() {
        let root = temporary_ready_directory("online-no-wake");
        let missing = root.join("not-ready");
        let wake_marker = root.join("wake-ran");

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                timeout: "100ms".into(),
                poll_interval: "10ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), missing.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        });

        manager.register_master(
            "master",
            activation_config(crate::config::CommandSpec {
                program: "touch".into(),
                args: vec![wake_marker.to_string_lossy().into_owned()],
            }),
            vec![missing],
        );
        manager.set_manual_offline("master").await.unwrap();

        assert!(manager.set_manual_online("master").await.is_err());
        assert!(
            !wake_marker.exists(),
            "Online must not run the wake command"
        );

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert!(status.manual_offline);
        assert_eq!(status.state, "manual_offline");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn manual_offline_blocks_automatic_activation() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..AvailabilityConfig::default()
        });
        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: true,
                ..MasterAvailabilityConfig::default()
            },
            vec![],
        );

        manager.set_manual_offline("test").await.unwrap();
        let result = manager.ensure_online("test", false).await;
        assert!(result.is_err());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .expect("master status should exist");

        assert!(status.manual_offline);
        assert_eq!(status.state, "manual_offline");
    }

    fn temporary_ready_directory(label: &str) -> std::path::PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jpc-availability-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    fn shutdown_config(command: crate::config::CommandSpec) -> MasterAvailabilityConfig {
        MasterAvailabilityConfig {
            enabled: true,
            shutdown: Some(crate::config::LifecycleCommandConfig {
                command,
                timeout: "1s".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn after_operation_deactivation_manager(path: &std::path::Path) -> MasterAvailabilityManager {
        let mut config = shutdown_config(crate::config::CommandSpec {
            program: "rmdir".into(),
            args: vec![path.to_string_lossy().into_owned()],
        });
        config.deactivation = vec![crate::config::DeactivationTrigger::AfterOperation];
        config.shutdown.as_mut().unwrap().automatic =
            crate::config::AutomaticCommandPolicy::WhenTriggered;

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                poll_interval: "5ms".into(),
                ..Default::default()
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "1s".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        manager.register_master("test", config, vec![path.to_path_buf()]);
        manager
    }

    #[tokio::test]
    async fn after_operation_deactivation_waits_for_final_lease_and_runs_deferred() {
        let path = temporary_ready_directory("after-operation-final-lease");
        let manager = after_operation_deactivation_manager(&path);
        mark_test_master_automatically_started(&manager).await;

        manager.acquire_lease("test").await.unwrap();
        manager.acquire_lease("test").await.unwrap();

        manager.release_lease("test").await.unwrap();
        assert!(
            manager
                .deactivate_after_operation_masters()
                .await
                .is_empty()
        );
        assert!(path.exists());

        manager.release_lease("test").await.unwrap();

        // Releasing the final lease only queues shutdown; it does not run
        // the shutdown command in the lease-release path.
        assert!(path.exists());

        let results = manager.deactivate_after_operation_masters().await;
        assert_eq!(results.len(), 1);
        assert!(results[0].1.is_ok(), "unexpected result: {results:?}");
        assert!(!path.exists());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .unwrap();
        assert!(!status.orchestrator_started);
        assert_eq!(status.idle_deactivations, 1);
    }

    #[tokio::test]
    async fn after_operation_deactivation_ignores_idle_delay_when_both_triggers_are_enabled() {
        let path = temporary_ready_directory("after-operation-with-idle-delay");
        let mut config = shutdown_config(crate::config::CommandSpec {
            program: "rmdir".into(),
            args: vec![path.to_string_lossy().into_owned()],
        });
        config.deactivation = vec![
            crate::config::DeactivationTrigger::Idle,
            crate::config::DeactivationTrigger::AfterOperation,
        ];
        let shutdown = config.shutdown.as_mut().unwrap();
        shutdown.automatic = crate::config::AutomaticCommandPolicy::WhenTriggered;
        shutdown.idle_delay = Some("60s".into());

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                poll_interval: "5ms".into(),
                ..Default::default()
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "1s".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        manager.register_master("test", config, vec![path.to_path_buf()]);
        mark_test_master_automatically_started(&manager).await;

        manager.acquire_lease("test").await.unwrap();
        manager.release_lease("test").await.unwrap();
        assert!(path.exists(), "lease release should only queue shutdown");

        let results = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            manager.deactivate_after_operation_masters(),
        )
        .await
        .expect("after-operation shutdown must not wait for idle_delay");

        assert_eq!(results.len(), 1);
        assert!(results[0].1.is_ok(), "unexpected result: {results:?}");
        assert!(
            !path.exists(),
            "after-operation should shut down immediately"
        );
    }

    #[tokio::test]
    async fn after_operation_notification_wakes_deactivation_worker() {
        let path = temporary_ready_directory("after-operation-notification");
        let manager = Arc::new(after_operation_deactivation_manager(&path));
        mark_test_master_automatically_started(&manager).await;

        manager.acquire_lease("test").await.unwrap();

        // This mirrors the production supervisor's wait-then-process loop.
        let worker_manager = Arc::clone(&manager);
        let worker = tokio::spawn(async move {
            worker_manager.wait_for_after_operation_notification().await;
            worker_manager.deactivate_after_operation_masters().await
        });

        manager.release_lease("test").await.unwrap();

        let results = tokio::time::timeout(std::time::Duration::from_secs(2), worker)
            .await
            .expect("deactivation worker was not woken")
            .expect("deactivation worker panicked");

        assert_eq!(results.len(), 1);
        assert!(results[0].1.is_ok(), "unexpected result: {results:?}");
        assert!(!path.exists(), "notification should cause shutdown");
    }

    #[tokio::test]
    async fn after_operation_deactivation_skips_shutdown_after_lease_reacquisition() {
        let path = temporary_ready_directory("after-operation-reacquired-lease");
        let manager = after_operation_deactivation_manager(&path);
        mark_test_master_automatically_started(&manager).await;

        manager.acquire_lease("test").await.unwrap();
        manager.release_lease("test").await.unwrap();

        // A new operation acquires a lease before the deferred worker runs.
        manager.acquire_lease("test").await.unwrap();

        assert!(
            manager
                .deactivate_after_operation_masters()
                .await
                .is_empty()
        );
        assert!(path.exists(), "shutdown must be skipped while leased");
        assert_eq!(manager.active_leases("test").await.unwrap(), 1);

        // The newly acquired lease is now the final lease.
        manager.release_lease("test").await.unwrap();

        let results = manager.deactivate_after_operation_masters().await;
        assert_eq!(results.len(), 1);
        assert!(results[0].1.is_ok(), "unexpected result: {results:?}");
        assert!(
            !path.exists(),
            "shutdown should run after the new final release"
        );
    }

    #[tokio::test]
    async fn after_operation_shutdown_failure_clears_manual_offline_without_retry() {
        let path = temporary_ready_directory("after-operation-shutdown-failure");
        let mut config = shutdown_config(crate::config::CommandSpec {
            program: "false".into(),
            args: vec![],
        });
        config.deactivation = vec![crate::config::DeactivationTrigger::AfterOperation];
        config.shutdown.as_mut().unwrap().automatic =
            crate::config::AutomaticCommandPolicy::WhenTriggered;

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..Default::default()
        });
        manager.register_master("test", config, vec![path.clone()]);
        mark_test_master_automatically_started(&manager).await;

        manager.acquire_lease("test").await.unwrap();
        manager.release_lease("test").await.unwrap();

        let results = manager.deactivate_after_operation_masters().await;
        assert_eq!(results.len(), 1);
        assert!(
            results[0]
                .1
                .as_ref()
                .is_err_and(|error| error.contains("shutdown command")),
            "expected shutdown command failure, got: {results:?}"
        );

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .expect("master status should exist");
        assert!(!status.manual_offline);
        assert_eq!(status.state, "shutdown_failed");
        assert!(status.orchestrator_started);

        assert!(
            manager
                .deactivate_after_operation_masters()
                .await
                .is_empty(),
            "a failed request must not be retried without another final lease release"
        );
        assert!(path.exists());

        std::fs::remove_dir(path).unwrap();
    }

    #[tokio::test]
    async fn after_operation_deactivation_does_not_stop_unmanaged_master() {
        let path = temporary_ready_directory("after-operation-unmanaged");
        let manager = after_operation_deactivation_manager(&path);

        manager.acquire_lease("test").await.unwrap();
        manager.release_lease("test").await.unwrap();

        assert!(
            manager
                .deactivate_after_operation_masters()
                .await
                .is_empty()
        );
        assert!(path.exists());

        std::fs::remove_dir(path).unwrap();
    }

    #[tokio::test]
    async fn shutdown_rejects_active_lease() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..Default::default()
        });
        manager.register_master(
            "test",
            shutdown_config(crate::config::CommandSpec {
                program: "true".into(),
                args: vec![],
            }),
            vec![],
        );
        manager.acquire_lease("test").await.unwrap();

        let error = manager.shutdown_master("test", true).await.unwrap_err();
        assert!(error.contains("active file lease"));
        assert_eq!(manager.active_leases("test").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn shutdown_rejects_disabled_manual_policy() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..Default::default()
        });
        let mut config = shutdown_config(crate::config::CommandSpec {
            program: "true".into(),
            args: vec![],
        });
        config.shutdown.as_mut().unwrap().manual = crate::config::ManualCommandPolicy::Disabled;
        manager.register_master("test", config, vec![]);

        let error = manager.shutdown_master("test", true).await.unwrap_err();
        assert!(error.contains("policy does not permit"));
    }

    #[tokio::test]
    async fn shutdown_succeeds_after_readiness_disappears() {
        let path = temporary_ready_directory("success");
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            auto_refresh_after_staging_copy: false,
            readiness: crate::config::ReadinessConfig {
                poll_interval: "5ms".into(),
                ..Default::default()
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "1s".into(),
                ..Default::default()
            },
        });
        manager.register_master(
            "test",
            shutdown_config(crate::config::CommandSpec {
                program: "rmdir".into(),
                args: vec![path.to_string_lossy().into_owned()],
            }),
            vec![path.clone()],
        );

        let result = manager.shutdown_master("test", true).await;
        assert!(result.is_ok(), "unexpected shutdown result: {result:?}");
        assert!(!path.exists());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .expect("master status should exist");

        assert!(status.manual_offline);
        assert_eq!(status.state, "manual_offline");
    }

    #[tokio::test]
    async fn shutdown_verification_failure_keeps_master_offline() {
        let path = temporary_ready_directory("verify-failure");
        let mut config = shutdown_config(crate::config::CommandSpec {
            program: "rmdir".into(),
            args: vec![path.to_string_lossy().into_owned()],
        });
        config.shutdown.as_mut().unwrap().verify_command = Some(crate::config::CommandSpec {
            program: "false".into(),
            args: vec![],
        });

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            auto_refresh_after_staging_copy: false,
            readiness: crate::config::ReadinessConfig {
                poll_interval: "5ms".into(),
                ..Default::default()
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "25ms".into(),
                ..Default::default()
            },
        });
        manager.register_master("test", config, vec![path.clone()]);

        let error = manager.shutdown_master("test", true).await.unwrap_err();
        assert!(error.contains("could not be confirmed before timeout"));
        assert!(!path.exists());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .expect("master status should exist");

        assert!(status.manual_offline);
        assert_eq!(status.state, "shutdown_unconfirmed");
    }

    #[tokio::test]
    async fn shutdown_command_failure_keeps_master_offline() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..Default::default()
        });
        manager.register_master(
            "test",
            shutdown_config(crate::config::CommandSpec {
                program: "false".into(),
                args: vec![],
            }),
            vec![],
        );

        let error = manager.shutdown_master("test", true).await.unwrap_err();
        assert!(error.contains("shutdown command"));

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .expect("master status should exist");

        assert!(status.manual_offline);
        assert_eq!(status.state, "shutdown_failed");
    }

    #[tokio::test]
    async fn shutdown_times_out_if_master_remains_ready() {
        let path = temporary_ready_directory("timeout");
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            auto_refresh_after_staging_copy: false,
            readiness: crate::config::ReadinessConfig {
                poll_interval: "5ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), path.to_string_lossy().into_owned()],
                }),
                ..Default::default()
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "20ms".into(),
                ..Default::default()
            },
        });
        manager.register_master(
            "test",
            shutdown_config(crate::config::CommandSpec {
                program: "true".into(),
                args: vec![],
            }),
            vec![path.clone()],
        );

        let error = manager.shutdown_master("test", true).await.unwrap_err();
        assert!(error.contains("could not be confirmed before timeout"));

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .expect("master status should exist");

        assert_eq!(status.state, "shutdown_unconfirmed");
        assert!(status.manual_offline);
        std::fs::remove_dir_all(path).unwrap();
    }

    /// A manager whose only master has no readiness target until `ready`
    /// exists and uses the default trigger lists.
    fn offline_override_manager(ready: &std::path::Path) -> MasterAvailabilityManager {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                timeout: "100ms".into(),
                poll_interval: "10ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-f".into(), ready.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        });
        manager.register_master(
            "m",
            MasterAvailabilityConfig {
                enabled: true,
                activation: Vec::new(),
                deactivation: Vec::new(),
                ..Default::default()
            },
            vec![],
        );
        manager
    }

    #[tokio::test]
    async fn manual_online_is_not_limited_by_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let manager = offline_override_manager(&ready);
        manager.set_manual_offline("m").await.unwrap();

        assert!(manager.set_manual_online("m").await.is_err(), "not ready");
        assert!(manager.is_operator_offline("m").await);

        std::fs::write(&ready, b"").unwrap();
        manager.set_manual_online("m").await.unwrap();
        assert!(!manager.is_operator_offline("m").await);
    }

    #[tokio::test]
    async fn only_manual_activation_overrides_the_offline_setting() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        std::fs::write(&ready, b"").unwrap();
        let manager = offline_override_manager(&ready);
        manager.set_manual_offline("m").await.unwrap();

        let refresh = manager
            .ensure_online_and_acquire_lease_with_trigger(
                "m",
                false,
                crate::config::MasterTrigger::ManualRefresh,
            )
            .await;
        assert!(refresh.is_err());
        assert!(manager.is_operator_offline("m").await);
        assert!(manager.shutdown_master("m", false).await.is_err());
        assert!(manager.is_operator_offline("m").await);

        manager.ensure_online("m", true).await.unwrap();
        assert!(!manager.is_operator_offline("m").await);
    }

    fn activation_config(command: crate::config::CommandSpec) -> MasterAvailabilityConfig {
        MasterAvailabilityConfig {
            enabled: true,
            activation: vec![
                crate::config::ActivationTrigger::ManualActivation,
                crate::config::ActivationTrigger::ManualRefresh,
                crate::config::ActivationTrigger::PeriodicSnapshot,
                crate::config::ActivationTrigger::EpisodeRefreshThreshold,
                crate::config::ActivationTrigger::BeforeOperation,
                crate::config::ActivationTrigger::OnReadMiss,
                crate::config::ActivationTrigger::PlaybackMatch,
                crate::config::ActivationTrigger::ReadActivity,
                crate::config::ActivationTrigger::StagingCopy,
            ],
            wake: Some(crate::config::LifecycleCommandConfig {
                command,
                timeout: "2s".into(),
                automatic: AutomaticCommandPolicy::WhenTriggered,
                manual: ManualCommandPolicy::Enabled,
                verify_command: None,
                idle_delay: None,
            }),
            ..Default::default()
        }
    }

    fn write_activation_helper(helper: &std::path::Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(helper, script).unwrap();
        let mut permissions = std::fs::metadata(helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(helper, permissions).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_lease_lifecycle_never_shuts_down_with_active_leases() {
        const ACQUIRERS: usize = 128;
        const SHUTDOWN_CALLERS: usize = 32;
        const RELEASERS: usize = 128;

        let root = temporary_ready_directory("lease-stress");
        let ready = root.join("ready");
        std::fs::create_dir(&ready).unwrap();
        let shutdown_count = root.join("shutdown-count");
        let helper = root.join("shutdown-master");

        write_activation_helper(
            &helper,
            &format!(
                "#!/bin/sh\n\
                 echo shutdown >> '{}'\n\
                 rmdir '{}'\n",
                shutdown_count.display(),
                ready.display(),
            ),
        );

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..Default::default()
        }));

        manager.register_master(
            "master",
            shutdown_config(crate::config::CommandSpec {
                program: helper.to_string_lossy().into_owned(),
                args: vec![],
            }),
            vec![ready.clone()],
        );

        // Acquire 128 leases concurrently.
        let barrier = Arc::new(tokio::sync::Barrier::new(ACQUIRERS));
        let mut tasks = Vec::with_capacity(ACQUIRERS);

        for _ in 0..ACQUIRERS {
            let manager = Arc::clone(&manager);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                manager.acquire_lease("master").await
            }));
        }

        for task in tasks {
            task.await.unwrap().unwrap();
        }

        assert_eq!(manager.active_leases("master").await.unwrap(), ACQUIRERS);

        // Simultaneous shutdown attempts must all be rejected.
        let barrier = Arc::new(tokio::sync::Barrier::new(SHUTDOWN_CALLERS));
        let mut tasks = Vec::with_capacity(SHUTDOWN_CALLERS);

        for _ in 0..SHUTDOWN_CALLERS {
            let manager = Arc::clone(&manager);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                manager.shutdown_master("master", true).await
            }));
        }

        for task in tasks {
            let result = task.await.unwrap();
            let error = result.expect_err("shutdown succeeded while leases were active");
            assert!(
                error.contains("active file lease"),
                "unexpected shutdown error: {error}"
            );
        }

        assert_eq!(manager.active_leases("master").await.unwrap(), ACQUIRERS);
        assert!(
            !shutdown_count.exists(),
            "shutdown command ran while leases were active"
        );
        assert!(ready.exists());

        // Release all leases concurrently.
        let barrier = Arc::new(tokio::sync::Barrier::new(RELEASERS));
        let mut tasks = Vec::with_capacity(RELEASERS);

        for _ in 0..RELEASERS {
            let manager = Arc::clone(&manager);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                manager.release_lease("master").await
            }));
        }

        for task in tasks {
            task.await.unwrap().unwrap();
        }

        assert_eq!(manager.active_leases("master").await.unwrap(), 0);

        // Shutdown must now succeed.
        manager.shutdown_master("master", true).await.unwrap();

        assert!(!ready.exists());
        assert_eq!(
            std::fs::read_to_string(&shutdown_count)
                .unwrap()
                .lines()
                .count(),
            1,
            "shutdown command should execute exactly once"
        );

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert!(status.manual_offline);
        assert_eq!(status.state, "manual_offline");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_activation_calls_run_one_wake_command() {
        let root = temporary_ready_directory("concurrent");
        let ready = root.join("ready");
        let count = root.join("wake-count");
        let helper = root.join("wake-master");

        write_activation_helper(
            &helper,
            &format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 sleep 0.15\n\
                 mkdir -p '{}'\n",
                count.display(),
                ready.display(),
            ),
        );

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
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
                    args: vec!["-d".into(), ready.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        }));

        manager.register_master(
            "master",
            activation_config(crate::config::CommandSpec {
                program: helper.to_string_lossy().into_owned(),
                args: vec![],
            }),
            vec![ready.clone()],
        );

        let callers = 8;
        let barrier = Arc::new(tokio::sync::Barrier::new(callers));
        let mut tasks = Vec::new();

        for _ in 0..callers {
            let manager = Arc::clone(&manager);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                manager.ensure_online("master", false).await
            }));
        }

        for task in tasks {
            task.await.unwrap().unwrap();
        }

        let wakes = std::fs::read_to_string(&count).unwrap();
        assert_eq!(wakes.lines().count(), 1, "wake command ran more than once");

        // Subsequent calls after readiness must not invoke wake again.
        manager.ensure_online("master", false).await.unwrap();
        manager.ensure_online("master", false).await.unwrap();

        let wakes = std::fs::read_to_string(&count).unwrap();
        assert_eq!(wakes.lines().count(), 1);

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "available");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn failed_activation_can_be_retried() {
        let root = temporary_ready_directory("retry");
        let ready = root.join("ready");
        let count = root.join("wake-count");
        let first_attempt = root.join("first-attempt");
        let helper = root.join("wake-master");

        write_activation_helper(
            &helper,
            &format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 if [ ! -e '{}' ]; then\n\
                   touch '{}'\n\
                   exit 1\n\
                 fi\n\
                 mkdir -p '{}'\n",
                count.display(),
                first_attempt.display(),
                first_attempt.display(),
                ready.display(),
            ),
        );

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                timeout: "1s".into(),
                poll_interval: "10ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        });

        manager.register_master(
            "master",
            activation_config(crate::config::CommandSpec {
                program: helper.to_string_lossy().into_owned(),
                args: vec![],
            }),
            vec![ready.clone()],
        );

        assert!(manager.ensure_online("master", false).await.is_err());

        // A failed attempt must not permanently suppress another attempt.
        manager.ensure_online("master", false).await.unwrap();

        let wakes = std::fs::read_to_string(&count).unwrap();
        assert_eq!(wakes.lines().count(), 2);

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "available");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn failed_wake_does_not_leave_starting_status() {
        let root = temporary_ready_directory("failed-status");
        let ready = root.join("ready");

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                timeout: "100ms".into(),
                poll_interval: "10ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        });

        manager.register_master(
            "master",
            activation_config(crate::config::CommandSpec {
                program: "false".into(),
                args: vec![],
            }),
            vec![ready],
        );

        assert!(manager.ensure_online("master", false).await.is_err());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(
            status.state, "unavailable",
            "failed activation must not leave stale 'starting' status"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn command_only_readiness_does_not_probe_filesystem_paths() {
        let root = temporary_ready_directory("command-only");
        let helper = root.join("ready-check");

        write_activation_helper(&helper, "#!/bin/sh\nexit 0\n");

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: false,
                    require_readable: false,
                },
                command: Some(crate::config::CommandSpec {
                    program: helper.to_string_lossy().into_owned(),
                    args: vec![],
                }),
                ..Default::default()
            },
            ..Default::default()
        });

        let missing_path = root.join("does-not-exist");
        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                wake: None,
                ..Default::default()
            },
            vec![missing_path],
        );

        manager.ensure_online("master", false).await.unwrap();

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "available");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn try_acquire_lease_if_online_acquires_when_ready() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "true".into(),
                    args: vec![],
                }),
                ..Default::default()
            },
            ..Default::default()
        });

        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: true,
                ..Default::default()
            },
            vec![],
        );

        assert!(manager.try_acquire_lease_if_online("test").await.unwrap());
        assert_eq!(manager.active_leases("test").await.unwrap(), 1);

        manager.release_lease("test").await.unwrap();
    }

    #[tokio::test]
    async fn try_acquire_lease_if_online_does_not_wake_when_offline() {
        let root = temporary_ready_directory("no-wake");
        let wake_marker = root.join("wake-ran");

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "false".into(),
                    args: vec![],
                }),
                ..Default::default()
            },
            ..Default::default()
        });

        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: true,
                wake: Some(crate::config::LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: "touch".into(),
                        args: vec![wake_marker.to_string_lossy().into_owned()],
                    },
                    timeout: "1s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    ..Default::default()
                }),
                ..Default::default()
            },
            vec![],
        );

        assert!(!manager.try_acquire_lease_if_online("test").await.unwrap());
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
        assert!(!wake_marker.exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn try_acquire_lease_if_online_respects_manual_offline() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "true".into(),
                    args: vec![],
                }),
                ..Default::default()
            },
            ..Default::default()
        });

        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: true,
                ..Default::default()
            },
            vec![],
        );

        manager.set_manual_offline("test").await.unwrap();

        assert!(!manager.try_acquire_lease_if_online("test").await.unwrap());
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .unwrap();

        assert!(status.manual_offline);
        assert_eq!(status.state, "manual_offline");
    }

    #[tokio::test]
    async fn try_acquire_lease_if_online_rejects_disabled_availability() {
        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: false,
            ..Default::default()
        });

        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: true,
                ..Default::default()
            },
            vec![],
        );

        assert!(manager.try_acquire_lease_if_online("test").await.is_err());
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            ..Default::default()
        });

        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: false,
                ..Default::default()
            },
            vec![],
        );

        assert!(manager.try_acquire_lease_if_online("test").await.is_err());
        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
    }

    fn idle_deactivation_manager(
        path: &std::path::Path,
        idle_delay: Option<&str>,
    ) -> MasterAvailabilityManager {
        let mut config = shutdown_config(crate::config::CommandSpec {
            program: "rmdir".into(),
            args: vec![path.to_string_lossy().into_owned()],
        });
        config.deactivation = vec![DeactivationTrigger::Idle];
        let shutdown = config.shutdown.as_mut().unwrap();
        shutdown.automatic = AutomaticCommandPolicy::WhenTriggered;
        shutdown.idle_delay = idle_delay.map(str::to_string);

        let manager = MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                poll_interval: "5ms".into(),
                ..Default::default()
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "1s".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        manager.register_master("test", config, vec![path.to_path_buf()]);
        manager
    }

    async fn mark_test_master_automatically_started(manager: &MasterAvailabilityManager) {
        let entry = manager.entry("test").unwrap();
        let mut state = entry.state.lock().await;
        state.orchestrator_started = true;
        state.idle_since = Some(std::time::Instant::now());
    }

    #[tokio::test]
    async fn idle_deactivation_defaults_to_sixty_second_delay() {
        let path = temporary_ready_directory("idle-default-delay");
        let manager = idle_deactivation_manager(&path, None);
        mark_test_master_automatically_started(&manager).await;

        let results = manager.deactivate_idle_masters().await;
        assert!(results.is_empty());
        assert!(path.exists());

        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn idle_deactivation_occurs_after_default_sixty_second_delay() {
        let path = temporary_ready_directory("idle-default-delay-expired");
        let manager = idle_deactivation_manager(&path, None);
        mark_test_master_automatically_started(&manager).await;
        {
            let entry = manager.entry("test").unwrap();
            entry.state.lock().await.idle_since =
                Some(std::time::Instant::now() - Duration::from_secs(61));
        }

        let results = manager.deactivate_idle_masters().await;
        assert_eq!(results.len(), 1);
        assert!(
            results[0].1.is_ok(),
            "unexpected idle deactivation result: {:?}",
            results[0].1
        );
        assert!(!path.exists());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .unwrap();
        assert!(!status.orchestrator_started);
        assert_eq!(status.idle_deactivations, 1);
    }

    #[tokio::test]
    async fn idle_deactivation_respects_configured_delay() {
        let path = temporary_ready_directory("idle-configured-delay");
        let manager = idle_deactivation_manager(&path, Some("60s"));
        mark_test_master_automatically_started(&manager).await;

        let results = manager.deactivate_idle_masters().await;
        assert!(results.is_empty());
        assert!(path.exists());

        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test]
    async fn idle_deactivation_does_not_stop_master_not_started_by_orchestrator() {
        let path = temporary_ready_directory("idle-not-orchestrator-started");
        let manager = idle_deactivation_manager(&path, None);
        let entry = manager.entry("test").unwrap();
        entry.state.lock().await.idle_since = Some(std::time::Instant::now());

        let results = manager.deactivate_idle_masters().await;
        assert!(results.is_empty());
        assert!(path.exists());

        std::fs::remove_dir_all(path).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_lease_acquisition_races_with_idle_deactivation() {
        const ACQUIRERS: usize = 32;

        let root = temporary_ready_directory("idle-lease-race");
        let ready = root.join("ready");
        let shutdown_count = root.join("shutdown-count");
        let wake_count = root.join("wake-count");
        let shutdown_entered = root.join("shutdown-entered");
        let release_shutdown = root.join("release-shutdown");
        let shutdown_helper = root.join("shutdown-master");
        let wake_helper = root.join("wake-master");
        std::fs::create_dir(&ready).unwrap();

        write_activation_helper(
            &shutdown_helper,
            &format!(
                "#!/bin/sh\n\
                 echo shutdown >> '{}'\n\
                 touch '{}'\n\
                 while [ ! -e '{}' ]; do sleep 0.01; done\n\
                 rmdir '{}'\n",
                shutdown_count.display(),
                shutdown_entered.display(),
                release_shutdown.display(),
                ready.display()
            ),
        );
        write_activation_helper(
            &wake_helper,
            &format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 mkdir -p '{}'\n",
                wake_count.display(),
                ready.display()
            ),
        );

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: crate::config::ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "5ms".into(),
                filesystem: crate::config::FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready.to_string_lossy().into_owned()],
                }),
            },
            deactivation: crate::config::DeactivationConfig {
                timeout: "2s".into(),
                ..Default::default()
            },
            ..Default::default()
        }));

        manager.register_master(
            "test",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::ReadActivity],
                deactivation: vec![DeactivationTrigger::Idle],
                wake: Some(crate::config::LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: wake_helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    ..Default::default()
                }),
                shutdown: Some(crate::config::LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: shutdown_helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "5s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    idle_delay: Some("1ms".into()),
                    ..Default::default()
                }),
            },
            vec![ready.clone()],
        );

        mark_test_master_automatically_started(&manager).await;
        {
            let entry = manager.entry("test").unwrap();
            entry.state.lock().await.idle_since =
                Some(std::time::Instant::now() - Duration::from_secs(1));
        }

        // Start idle deactivation and wait until its command is holding the
        // operation lock. This guarantees the shutdown-first ordering.
        let idle_manager = Arc::clone(&manager);
        let idle_task = tokio::spawn(async move { idle_manager.deactivate_idle_masters().await });

        tokio_timeout(Duration::from_secs(2), async {
            loop {
                if shutdown_entered.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("idle shutdown helper did not start");

        // Each task signals immediately before attempting lease acquisition.
        // The shutdown helper remains blocked until all 32 have reached this
        // point, so none can acquire a lease before shutdown completes.
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = Vec::with_capacity(ACQUIRERS);

        for _ in 0..ACQUIRERS {
            let manager = Arc::clone(&manager);
            let started = started_tx.clone();
            tasks.push(tokio::spawn(async move {
                started.send(()).unwrap();
                manager
                    .ensure_online_and_acquire_lease_with_activation("test", false)
                    .await
            }));
        }
        drop(started_tx);

        for _ in 0..ACQUIRERS {
            started_rx
                .recv()
                .await
                .expect("lease acquisition task failed to start");
        }

        // Shutdown now removes readiness. The queued acquisitions must then
        // serialize, with only the first one running the wake command.
        std::fs::write(&release_shutdown, b"").unwrap();

        let idle_results = idle_task.await.unwrap();
        assert_eq!(idle_results.len(), 1, "idle shutdown was not attempted");
        assert!(
            idle_results[0].1.is_ok(),
            "idle shutdown failed: {:?}",
            idle_results[0].1
        );

        let mut wake_results = 0;
        for task in tasks {
            if task.await.unwrap().unwrap() {
                wake_results += 1;
            }
        }

        assert_eq!(
            wake_results, 1,
            "exactly one acquisition should perform the wake"
        );
        assert!(ready.exists(), "all successful leases require readiness");
        assert_eq!(manager.active_leases("test").await.unwrap(), ACQUIRERS);

        let shutdowns = std::fs::read_to_string(&shutdown_count)
            .unwrap()
            .lines()
            .count();
        let wakes = std::fs::read_to_string(&wake_count)
            .unwrap()
            .lines()
            .count();
        assert_eq!(shutdowns, 1, "shutdown must run exactly once");
        assert_eq!(wakes, 1, "wake must run exactly once");

        // The other ordering: while leases are held, idle deactivation must
        // exclude this master rather than attempting another shutdown.
        let idle_results = manager.deactivate_idle_masters().await;
        assert!(
            idle_results.is_empty(),
            "idle deactivation must skip a master with active leases"
        );
        assert_eq!(
            std::fs::read_to_string(&shutdown_count)
                .unwrap()
                .lines()
                .count(),
            1,
            "shutdown ran while leases were active"
        );

        for _ in 0..ACQUIRERS {
            manager.release_lease("test").await.unwrap();
        }

        assert_eq!(manager.active_leases("test").await.unwrap(), 0);
        assert!(ready.exists());

        let status = manager
            .statuses()
            .await
            .into_iter()
            .find(|status| status.id == "test")
            .unwrap();
        assert_eq!(status.state, "available");
        assert!(status.orchestrator_started);
        assert_eq!(status.idle_deactivations, 1);

        std::fs::remove_dir_all(root).unwrap();
    }
}
