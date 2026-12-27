//! Availability gate for operations that need the master online.
//!
//! The media-info repair and the follow-up Jellyfin tasks read media files
//! through Jellyfin, so they are only useful while the master is available.
//! Each of them has two settings:
//!
//! * `require_master` (default `true`): the operation runs only when the
//!   master is available at the start of the operation.
//! * `wake_master` (default `false`): when the master is not available, wake
//!   it first. Waking is allowed only when the master's `availability.activation`
//!   includes `before_operation` and its wake policy permits an automatic wake
//!   (`wake.automatic: when_triggered`); a manual-offline override blocks it.
//!
//! `require_master: false` together with `wake_master: true` is rejected when
//! the configuration is loaded. Availability is checked once, at the start of
//! the operation. A master without availability orchestration is assumed to
//! be online: there is nothing to check and no command to wake it.

use crate::config::{ActivationTrigger, MasterConfig};
use crate::master_availability::MasterAvailabilityManager;
use crate::staging::MasterLeaseGuard;
use std::sync::Arc;
use tracing::info;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasterRequirement {
    pub require_master: bool,
    pub wake_master: bool,
}

/// Decides whether `operation` may run for `master`.
///
/// Returns `Ok` when it may; the value is a lease that keeps the master online
/// and must be held for the duration of the operation (`None` when no lease was
/// taken). Returns `Err(reason)` when the operation must be skipped; the
/// reason has already been logged at info level.
pub async fn acquire_master_for_operation(
    manager: &Arc<MasterAvailabilityManager>,
    availability_enabled: bool,
    master: &MasterConfig,
    operation: &str,
    requirement: MasterRequirement,
) -> Result<Option<MasterLeaseGuard>, String> {
    if !availability_enabled || !master.availability.enabled {
        if requirement.wake_master {
            info!(
                master = %master.id,
                operation,
                "wake_master is ignored: the master has no availability orchestration and is assumed to be online."
            );
        }
        return Ok(None);
    }

    if !requirement.require_master {
        return Ok(None);
    }

    let lease = || {
        MasterLeaseGuard::new(
            Arc::clone(manager),
            tokio::runtime::Handle::current(),
            master.id.clone(),
        )
    };

    match manager
        .try_acquire_lease_if_online_with_trigger(
            &master.id,
            crate::config::MasterTrigger::BeforeOperation,
        )
        .await
    {
        Ok(true) => return Ok(Some(lease())),
        Ok(false) => {}
        Err(error) => {
            info!(
                master = %master.id,
                operation,
                %error,
                "Could not determine whether the master is available."
            );
        }
    }

    info!(
        master = %master.id,
        operation,
        "The master is not available at the start of the operation."
    );

    if !requirement.wake_master {
        let reason = format!(
            "the master is not available and {operation} does not wake it (wake_master: false)"
        );
        info!(master = %master.id, operation, "Skipping {operation}: {reason}.");
        return Err(reason);
    }

    if !master
        .availability
        .activation
        .contains(&ActivationTrigger::BeforeOperation)
    {
        let reason = format!(
            "wake_master is true but the master's availability.activation does not include before_operation, so {operation} may not wake it"
        );
        info!(master = %master.id, operation, "Skipping {operation}: {reason}.");
        return Err(reason);
    }

    info!(master = %master.id, operation, "Waking the master for {operation}.");
    match manager
        .ensure_online_and_acquire_lease_with_trigger(
            &master.id,
            false,
            crate::config::MasterTrigger::BeforeOperation,
        )
        .await
    {
        Ok(_) => Ok(Some(lease())),
        Err(error) => {
            let reason = format!("the master could not be woken for {operation}: {error}");
            info!(master = %master.id, operation, "Skipping {operation}: {reason}.");
            Err(reason)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AvailabilityConfig, CommandSpec, FilesystemReadinessConfig, JellyfinConfig,
        LifecycleCommandConfig, MasterAvailabilityConfig, MasterType, ReadinessConfig,
    };

    fn master(availability: MasterAvailabilityConfig) -> MasterConfig {
        MasterConfig {
            id: "gate-master".into(),
            master_type: MasterType::Jellyfin,
            jellyfin: JellyfinConfig {
                url: "http://127.0.0.1:1".into(),
                api_key: "key".into(),
                user_id: "user".into(),
                request_timeout: Some("1s".into()),
            },
            path_mappings: Vec::new(),
            exclude: Vec::new(),
            availability,
        }
    }

    /// A manager whose master is "online" while `marker` exists.
    fn build_manager(
        master: &MasterConfig,
        marker: &std::path::Path,
    ) -> Arc<MasterAvailabilityManager> {
        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "20ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(CommandSpec {
                    program: "test".into(),
                    args: vec!["-e".into(), marker.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        }));
        manager.register_master(&master.id, master.availability.clone(), Vec::new());
        manager
    }

    const REQUIRE: MasterRequirement = MasterRequirement {
        require_master: true,
        wake_master: false,
    };

    #[tokio::test]
    async fn masters_without_orchestration_are_assumed_online() {
        let dir = tempfile::tempdir().unwrap();
        let master = master(MasterAvailabilityConfig {
            enabled: false,
            ..Default::default()
        });
        let manager = build_manager(&master, &dir.path().join("absent"));

        let result = acquire_master_for_operation(&manager, true, &master, "test", REQUIRE).await;
        assert!(matches!(result, Ok(None)));
        let result = acquire_master_for_operation(&manager, false, &master, "test", REQUIRE).await;
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn an_available_master_yields_a_lease() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("online");
        std::fs::write(&marker, b"").unwrap();
        let master = master(MasterAvailabilityConfig {
            enabled: true,
            ..Default::default()
        });
        let manager = build_manager(&master, &marker);

        let result = acquire_master_for_operation(&manager, true, &master, "test", REQUIRE).await;
        assert!(matches!(result, Ok(Some(_))));
    }

    #[tokio::test]
    async fn an_unavailable_master_is_skipped_unless_not_required() {
        let dir = tempfile::tempdir().unwrap();
        let master = master(MasterAvailabilityConfig {
            enabled: true,
            ..Default::default()
        });
        let manager = build_manager(&master, &dir.path().join("absent"));

        let reason = acquire_master_for_operation(&manager, true, &master, "repair", REQUIRE)
            .await
            .err()
            .expect("skipped");
        assert!(reason.contains("does not wake it"), "{reason}");

        let not_required = MasterRequirement {
            require_master: false,
            wake_master: false,
        };
        let result =
            acquire_master_for_operation(&manager, true, &master, "repair", not_required).await;
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn waking_requires_the_before_operation_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let wake_requirement = MasterRequirement {
            require_master: true,
            wake_master: true,
        };

        let without_trigger = master(MasterAvailabilityConfig {
            enabled: true,
            wake: Some(LifecycleCommandConfig::default()),
            ..Default::default()
        });
        let manager = build_manager(&without_trigger, &dir.path().join("absent"));
        let reason = acquire_master_for_operation(
            &manager,
            true,
            &without_trigger,
            "repair",
            wake_requirement,
        )
        .await
        .err()
        .expect("skipped");
        assert!(reason.contains("before_operation"), "{reason}");

        // With the trigger but the default wake policy (never), the manager
        // refuses the wake and the operation is skipped.
        let with_trigger = master(MasterAvailabilityConfig {
            enabled: true,
            activation: vec![ActivationTrigger::BeforeOperation],
            wake: Some(LifecycleCommandConfig::default()),
            ..Default::default()
        });
        let manager = build_manager(&with_trigger, &dir.path().join("absent"));
        let reason =
            acquire_master_for_operation(&manager, true, &with_trigger, "repair", wake_requirement)
                .await
                .err()
                .expect("skipped");
        assert!(reason.contains("could not be woken"), "{reason}");
    }
}
