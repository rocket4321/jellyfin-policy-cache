use regex::Regex;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tracing::debug;

pub fn parse_size(value: &str) -> Result<u64, String> {
    let value = value.trim();

    let split_at = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .ok_or_else(|| format!("invalid size '{value}'"))?;

    let number = &value[..split_at];
    let unit = value[split_at..].trim();

    let number: f64 = number
        .parse()
        .map_err(|_| format!("invalid size '{value}'"))?;

    let multiplier = match unit {
        "B" => 1u64,

        // Binary units.
        "K" | "KiB" => 1024u64,
        "M" | "MiB" => 1024u64.pow(2),
        "G" | "GiB" => 1024u64.pow(3),
        "T" | "TiB" => 1024u64.pow(4),

        // Decimal SI units.
        "KB" => 1000u64,
        "MB" => 1000u64.pow(2),
        "GB" => 1000u64.pow(3),
        "TB" => 1000u64.pow(4),

        _ => return Err(format!("invalid size unit in '{value}'")),
    };

    let bytes = number * multiplier as f64;

    if !bytes.is_finite() || bytes < 0.0 || bytes >= u64::MAX as f64 {
        return Err(format!("size out of range '{value}'"));
    }

    Ok(bytes.round() as u64)
}

pub(crate) fn parse_duration(value: &str) -> Result<std::time::Duration, String> {
    let value = value.trim();

    if value == "0" {
        return Ok(std::time::Duration::ZERO);
    }

    let (number, unit) = if let Some(number) = value.strip_suffix("ms") {
        (number, "ms")
    } else if let Some(number) = value.strip_suffix('s') {
        (number, "s")
    } else if let Some(number) = value.strip_suffix('m') {
        (number, "m")
    } else if let Some(number) = value.strip_suffix('h') {
        (number, "h")
    } else {
        return Err(format!(
            "invalid duration '{value}' (use ms, s, m, h, or 0)"
        ));
    };

    let number: u64 = number
        .parse()
        .map_err(|_| format!("invalid duration '{value}'"))?;

    let millis = match unit {
        "ms" => Some(number),
        "s" => number.checked_mul(1_000),
        "m" => number.checked_mul(60_000),
        "h" => number.checked_mul(3_600_000),
        _ => unreachable!(),
    }
    .ok_or_else(|| format!("duration '{value}' is too large"))?;

    Ok(std::time::Duration::from_millis(millis))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibraryRetryConfig {
    pub initial_delay: String,
    pub max_delay: String,
    pub multiplier: f64,
    pub max_attempts: usize,
    pub timeout: String,
}

impl Default for LibraryRetryConfig {
    fn default() -> Self {
        Self {
            initial_delay: "15s".to_string(),
            max_delay: "10m".to_string(),
            multiplier: 2.0,
            max_attempts: 0,
            timeout: "0s".to_string(),
        }
    }
}

impl LibraryRetryConfig {
    pub fn initial_delay_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.initial_delay)
    }

    pub fn max_delay_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.max_delay)
    }

    pub fn timeout_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.timeout)
    }

    pub fn validate(&self) -> Result<(), String> {
        let initial = self.initial_delay_duration()?;
        let maximum = self.max_delay_duration()?;
        self.timeout_duration()?;

        if initial.is_zero() {
            return Err("initial_delay must be greater than zero".to_string());
        }

        if maximum < initial {
            return Err("max_delay must be greater than or equal to initial_delay".to_string());
        }

        if !self.multiplier.is_finite() || self.multiplier < 1.0 {
            return Err("multiplier must be finite and at least 1.0".to_string());
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessPreset {
    Owner,
    RootAndOwner,
    #[default]
    All,
}

impl AccessPreset {
    pub fn session_acl(self) -> fuser::SessionACL {
        match self {
            Self::Owner => fuser::SessionACL::Owner,
            Self::RootAndOwner => fuser::SessionACL::RootAndOwner,
            Self::All => fuser::SessionACL::All,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessUsers {
    pub users: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum AccessPolicy {
    Preset(AccessPreset),
    Users(AccessUsers),
}

impl Default for AccessPolicy {
    fn default() -> Self {
        Self::Preset(AccessPreset::default())
    }
}

impl AccessPolicy {
    pub fn session_acl(&self) -> fuser::SessionACL {
        match self {
            Self::Preset(preset) => preset.session_acl(),
            Self::Users(_) => fuser::SessionACL::All,
        }
    }

    /// Preset policies are enforced by the FUSE session ACL.
    /// Explicit UID lists are enforced by filesystem callbacks.
    pub fn allows_uid(&self, uid: u32) -> bool {
        match self {
            Self::Preset(_) => true,
            Self::Users(users) => uid == 0 || users.users.contains(&uid),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Self::Users(users) = self
            && users.users.is_empty()
        {
            return Err("users must contain at least one UID".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub masters: Vec<MasterConfig>,
    pub caches: Vec<CacheConfig>,

    /// Global cache priority. When omitted, the declaration order in `caches` is used.
    #[serde(default)]
    pub cache_order: Option<Vec<String>>,

    pub views: Vec<ViewConfig>,
    #[serde(default)]
    pub refresh: RefreshConfig,

    #[serde(default)]
    pub access: AccessPolicy,

    #[serde(default)]
    pub availability: AvailabilityConfig,

    #[serde(default)]
    pub reflections: Vec<ReflectionConfig>,

    #[serde(default)]
    pub share_cached_files_across_views: bool,

    #[serde(default)]
    pub library_snapshots: LibrarySnapshotConfig,

    #[serde(default)]
    pub library_retry: LibraryRetryConfig,

    #[serde(default)]
    pub metrics: MetricsConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl CommandSpec {
    pub fn validate(&self, label: &str) -> Result<(), String> {
        if self.program.trim().is_empty() {
            return Err(format!("{label}.program must not be empty"));
        }
        if self.program.contains('\0') {
            return Err(format!("{label}.program must not contain a NUL byte"));
        }
        if self.args.iter().any(|arg| arg.contains('\0')) {
            return Err(format!("{label}.args must not contain NUL bytes"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct AvailabilityConfig {
    pub enabled: bool,
    pub auto_refresh_after_staging_copy: bool,
    pub readiness: ReadinessConfig,
    pub deactivation: DeactivationConfig,
}

impl AvailabilityConfig {
    pub fn validate(&self) -> Result<(), String> {
        let timeout = parse_duration(&self.readiness.timeout)?;
        let poll = parse_duration(&self.readiness.poll_interval)?;
        let deactivation = parse_duration(&self.deactivation.timeout)?;

        if timeout.is_zero() {
            return Err("readiness.timeout must be greater than zero".into());
        }
        if poll.is_zero() {
            return Err("readiness.poll_interval must be greater than zero".into());
        }
        if deactivation.is_zero() {
            return Err("deactivation.timeout must be greater than zero".into());
        }
        if self.deactivation.on_timeout != "fail" {
            return Err("deactivation.on_timeout currently supports only 'fail'".into());
        }

        if let Some(command) = &self.readiness.command {
            command.validate("readiness.command")?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReadinessConfig {
    pub timeout: String,
    pub poll_interval: String,
    pub filesystem: FilesystemReadinessConfig,
    pub command: Option<CommandSpec>,
}

impl Default for ReadinessConfig {
    fn default() -> Self {
        Self {
            timeout: "120s".into(),
            poll_interval: "2s".into(),
            filesystem: FilesystemReadinessConfig::default(),
            command: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesystemReadinessConfig {
    pub enabled: bool,
    pub verify_source: bool,
    pub require_readable: bool,
}

impl Default for FilesystemReadinessConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            verify_source: true,
            require_readable: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeactivationConfig {
    pub timeout: String,
    pub on_timeout: String,
}

impl Default for DeactivationConfig {
    fn default() -> Self {
        Self {
            timeout: "30s".into(),
            on_timeout: "fail".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AutomaticCommandPolicy {
    WhenTriggered,
    #[default]
    Never,
    WhenStarted,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ManualCommandPolicy {
    #[default]
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MasterTrigger {
    ManualActivation,
    ManualRefresh,
    PeriodicSnapshot,
    EpisodeRefreshThreshold,
    BeforeOperation,
    OnReadMiss,
    PlaybackMatch,
    ReadActivity,
    StagingCopy,
    ManualDeactivation,
    Idle,
    AfterOperation,
}

// Both policy lists use the same vocabulary. Category membership is validated
// by MasterAvailabilityConfig::validate so cross-category entries are rejected.
pub type ActivationTrigger = MasterTrigger;
pub type DeactivationTrigger = MasterTrigger;

impl MasterTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManualActivation => "manual_activation",
            Self::ManualRefresh => "manual_refresh",
            Self::PeriodicSnapshot => "periodic_snapshot",
            Self::EpisodeRefreshThreshold => "episode_refresh_threshold",
            Self::BeforeOperation => "before_operation",
            Self::OnReadMiss => "on_read_miss",
            Self::PlaybackMatch => "playback_match",
            Self::ReadActivity => "read_activity",
            Self::StagingCopy => "staging_copy",
            Self::ManualDeactivation => "manual_deactivation",
            Self::Idle => "idle",
            Self::AfterOperation => "after_operation",
        }
    }

    pub fn is_activation(self) -> bool {
        !matches!(
            self,
            Self::ManualDeactivation | Self::Idle | Self::AfterOperation
        )
    }

    pub fn is_deactivation(self) -> bool {
        matches!(
            self,
            Self::ManualDeactivation | Self::Idle | Self::AfterOperation
        )
    }

    pub fn history_trigger(self) -> crate::history::Trigger {
        use crate::history::Trigger as H;
        match self {
            Self::ManualActivation => H::ManualActivation,
            Self::ManualRefresh => H::ManualRefresh,
            Self::PeriodicSnapshot => H::PeriodicSnapshot,
            Self::EpisodeRefreshThreshold => H::EpisodeRefreshThreshold,
            Self::BeforeOperation => H::BeforeOperation,
            Self::OnReadMiss => H::OnReadMiss,
            Self::PlaybackMatch => H::PlaybackMatch,
            Self::ReadActivity => H::ReadActivity,
            Self::StagingCopy => H::StagingCopy,
            Self::ManualDeactivation => H::ManualDeactivation,
            Self::Idle => H::Idle,
            Self::AfterOperation => H::AfterOperation,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LifecycleCommandConfig {
    pub command: CommandSpec,
    pub timeout: String,
    pub automatic: AutomaticCommandPolicy,
    pub manual: ManualCommandPolicy,
    pub verify_command: Option<CommandSpec>,

    /// Shutdown only: deactivate the master after it has had no active file
    /// leases for this long. Requires `automatic` to permit shutdown and a
    /// wake command with `automatic: when_triggered`.
    pub idle_delay: Option<String>,
}

impl Default for LifecycleCommandConfig {
    fn default() -> Self {
        Self {
            command: CommandSpec {
                program: String::new(),
                args: Vec::new(),
            },
            timeout: "30s".into(),
            automatic: AutomaticCommandPolicy::Never,
            manual: ManualCommandPolicy::Enabled,
            verify_command: None,
            idle_delay: None,
        }
    }
}

impl LifecycleCommandConfig {
    pub fn validate(&self, label: &str) -> Result<(), String> {
        self.command.validate(&format!("{label}.command"))?;

        if parse_duration(&self.timeout)?.is_zero() {
            return Err(format!("{label}.timeout must be greater than zero"));
        }

        if let Some(command) = &self.verify_command {
            command.validate(&format!("{label}.verify_command"))?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MasterAvailabilityConfig {
    pub enabled: bool,
    pub activation: Vec<ActivationTrigger>,
    pub deactivation: Vec<DeactivationTrigger>,
    pub wake: Option<LifecycleCommandConfig>,
    pub shutdown: Option<LifecycleCommandConfig>,
}

impl Default for MasterAvailabilityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            activation: vec![
                ActivationTrigger::ManualActivation,
                ActivationTrigger::ManualRefresh,
            ],
            deactivation: vec![DeactivationTrigger::ManualDeactivation],
            wake: None,
            shutdown: None,
        }
    }
}

impl MasterAvailabilityConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self
            .activation
            .iter()
            .any(|trigger| !trigger.is_activation())
        {
            return Err("master availability.activation contains a deactivation trigger".into());
        }
        if self
            .deactivation
            .iter()
            .any(|trigger| !trigger.is_deactivation())
        {
            return Err("master availability.deactivation contains an activation trigger".into());
        }
        if let Some(command) = &self.wake {
            command.validate("wake")?;

            if command.automatic == AutomaticCommandPolicy::WhenStarted {
                return Err(
                    "wake.automatic cannot be 'when_started'; use 'when_triggered' or 'never'"
                        .to_string(),
                );
            }
        }
        if let Some(command) = &self.shutdown {
            command.validate("shutdown")?;
        }

        if self
            .wake
            .as_ref()
            .is_some_and(|command| command.idle_delay.is_some())
        {
            return Err("idle_delay is only supported on shutdown".to_string());
        }

        if let Some(shutdown) = &self.shutdown {
            if shutdown.idle_delay.is_some()
                && !self.deactivation.contains(&DeactivationTrigger::Idle)
            {
                return Err(
                    "shutdown.idle_delay requires deactivation to include 'idle'".to_string(),
                );
            }

            if !matches!(shutdown.automatic, AutomaticCommandPolicy::Never) {
                let wake_reactivates = self.wake.as_ref().is_some_and(|wake| {
                    matches!(wake.automatic, AutomaticCommandPolicy::WhenTriggered)
                });

                if !wake_reactivates {
                    return Err(
                        "automatic shutdown requires a wake command with automatic: when_triggered so the master can be reactivated on demand"
                            .to_string(),
                    );
                }
            }

            if let Some(value) = &shutdown.idle_delay {
                let delay = parse_duration(value)
                    .map_err(|reason| format!("shutdown.idle_delay: {reason}"))?;

                if delay.is_zero() {
                    return Err("shutdown.idle_delay must be greater than zero".to_string());
                }

                if matches!(shutdown.automatic, AutomaticCommandPolicy::Never) {
                    return Err(
                        "shutdown.idle_delay requires shutdown.automatic to be 'when_triggered' or 'when_started'"
                            .to_string(),
                    );
                }
            }
        }

        Ok(())
    }

    /// Parsed `shutdown.idle_delay`, if configured.
    pub fn idle_delay(&self) -> Option<std::time::Duration> {
        self.shutdown
            .as_ref()
            .and_then(|shutdown| shutdown.idle_delay.as_deref())
            .and_then(|value| parse_duration(value).ok())
            .filter(|delay| !delay.is_zero())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibrarySnapshotConfig {
    pub enabled: bool,
    pub path: String,

    #[serde(default = "default_library_snapshot_refresh_interval")]
    pub refresh_interval: String,
}

fn default_library_snapshot_refresh_interval() -> String {
    "6h".to_string()
}
impl LibrarySnapshotConfig {
    pub fn refresh_interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.refresh_interval)
    }
}
impl Default for LibrarySnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            path: "./snapshots".to_string(),
            refresh_interval: "6h".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MasterConfig {
    pub id: String,

    #[allow(dead_code)]
    #[serde(rename = "type")]
    pub master_type: MasterType,

    pub jellyfin: JellyfinConfig,

    #[serde(default)]
    pub path_mappings: Vec<PathMapping>,

    /// Mapping-root-relative paths to omit, including their descendants.
    #[serde(default)]
    pub exclude: Vec<PathBuf>,

    #[serde(default)]
    pub availability: MasterAvailabilityConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MasterType {
    Jellyfin,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    /// Cache statistics refresh interval.
    pub cache_stats_ttl: String,

    /// Optional file containing the HTTP metrics bearer token.
    pub token_file: Option<PathBuf>,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            cache_stats_ttl: default_cache_stats_ttl(),
            token_file: None,
        }
    }
}

impl MetricsConfig {
    pub fn cache_stats_ttl_duration(&self) -> Result<std::time::Duration, String> {
        let duration = parse_duration(&self.cache_stats_ttl)?;
        if duration.is_zero() {
            return Err("metrics.cache_stats_ttl must be greater than zero".to_string());
        }
        Ok(duration)
    }
}

fn default_cache_stats_ttl() -> String {
    "5s".to_string()
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JellyfinConfig {
    pub url: String,
    pub api_key: String,
    pub user_id: String,

    #[serde(default)]
    pub request_timeout: Option<String>,
}

impl std::fmt::Debug for JellyfinConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JellyfinConfig")
            .field("url", &self.url)
            .field("api_key", &"[REDACTED]")
            .field("user_id", &self.user_id)
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl JellyfinConfig {
    pub fn request_timeout_duration(&self) -> Result<std::time::Duration, String> {
        let value = self.request_timeout.as_deref().unwrap_or("60s");

        let duration = parse_duration(value).map_err(|error| error.to_string())?;

        if duration.is_zero() {
            return Err("must be greater than zero".to_string());
        }

        if duration > std::time::Duration::from_secs(300) {
            return Err("must not exceed 5m".to_string());
        }

        Ok(duration)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathMapping {
    pub jellyfin: String,
    pub local: String,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CachePlacementPolicy {
    #[default]
    Fallback,
    Independent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconciliationDeletionLimit {
    Percentage(u8),
    Disabled,
}

impl Default for ReconciliationDeletionLimit {
    fn default() -> Self {
        Self::Percentage(50)
    }
}

impl<'de> Deserialize<'de> for ReconciliationDeletionLimit {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LimitVisitor;

        impl<'de> serde::de::Visitor<'de> for LimitVisitor {
            type Value = ReconciliationDeletionLimit;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an integer from 0 to 100 or the string 'disabled'")
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value <= 100 {
                    Ok(ReconciliationDeletionLimit::Percentage(value as u8))
                } else {
                    Err(E::custom("percentage must be between 0 and 100"))
                }
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if (0..=100).contains(&value) {
                    Ok(ReconciliationDeletionLimit::Percentage(value as u8))
                } else {
                    Err(E::custom("percentage must be between 0 and 100"))
                }
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if value == "disabled" {
                    Ok(ReconciliationDeletionLimit::Disabled)
                } else {
                    Err(E::custom("expected the string 'disabled'"))
                }
            }
        }

        deserializer.deserialize_any(LimitVisitor)
    }
}

fn default_allow_duplicates() -> bool {
    false
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    pub id: String,
    pub path: String,
    pub limits: Option<CacheLimits>,

    #[serde(default)]
    pub placement: CachePlacementPolicy,

    #[serde(default = "default_allow_duplicates")]
    pub allow_duplicates: bool,

    #[serde(default)]
    pub max_reconciliation_deletion_percentage: ReconciliationDeletionLimit,

    /// `policy` (default) or `staging`.
    #[serde(default)]
    pub role: CacheRole,

    /// Staging-only settings; rejected on policy caches.
    #[serde(default)]
    pub staging: Option<StagingConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheLimits {
    pub maximum_size: Option<String>,
    pub minimum_free_space: Option<String>,
    pub maximum_file_size: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedCacheLimits {
    pub maximum_size: Option<u64>,
    pub minimum_free_space: Option<u64>,
    pub maximum_file_size: Option<u64>,
    pub limit: Option<usize>,
}

impl TryFrom<&CacheLimits> for ParsedCacheLimits {
    type Error = String;

    fn try_from(limits: &CacheLimits) -> Result<Self, Self::Error> {
        Ok(Self {
            maximum_size: limits.maximum_size.as_deref().map(parse_size).transpose()?,
            minimum_free_space: limits
                .minimum_free_space
                .as_deref()
                .map(parse_size)
                .transpose()?,
            maximum_file_size: limits
                .maximum_file_size
                .as_deref()
                .map(parse_size)
                .transpose()?,
            limit: limits.limit,
        })
    }
}

/// Role of a cache definition.
///
/// `policy` caches are populated from selection rules. `staging` caches hold
/// files copied on demand while a master is being read; they are evicted by
/// least-recent read access and are never populated by selection rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRole {
    #[default]
    Policy,
    Staging,
}

/// What a staging copy does when every file handle that triggered it closes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StagingCloseAction {
    /// Finish the copy so the next read is served from the staging cache.
    #[default]
    Finish,
    /// Abandon the copy and remove the partial file.
    Cancel,
}

fn default_staging_max_concurrent_copies() -> usize {
    1
}

fn default_staging_failure_backoff() -> String {
    "10m".to_string()
}

/// Settings that apply only to caches whose role is `staging`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagingConfig {
    /// Aggregate copy throughput limit per second, for example `80MiB`.
    #[serde(default)]
    pub copy_rate_limit: Option<String>,

    /// Maximum number of simultaneous demand copies for this cache.
    #[serde(default = "default_staging_max_concurrent_copies")]
    pub max_concurrent_copies: usize,

    /// Behavior when all handles that triggered a copy have closed.
    #[serde(default)]
    pub on_all_handles_closed: StagingCloseAction,

    /// How long a failed copy suppresses new attempts for the same file.
    #[serde(default = "default_staging_failure_backoff")]
    pub failure_backoff: String,
}

impl Default for StagingConfig {
    fn default() -> Self {
        Self {
            copy_rate_limit: None,
            max_concurrent_copies: default_staging_max_concurrent_copies(),
            on_all_handles_closed: StagingCloseAction::default(),
            failure_backoff: default_staging_failure_backoff(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedStagingConfig {
    pub copy_rate_limit: Option<u64>,
    pub max_concurrent_copies: usize,
    pub on_all_handles_closed: StagingCloseAction,
    pub failure_backoff: std::time::Duration,
}

impl Default for ParsedStagingConfig {
    fn default() -> Self {
        Self {
            copy_rate_limit: None,
            max_concurrent_copies: default_staging_max_concurrent_copies(),
            on_all_handles_closed: StagingCloseAction::default(),
            failure_backoff: std::time::Duration::from_secs(600),
        }
    }
}

impl TryFrom<&StagingConfig> for ParsedStagingConfig {
    type Error = String;

    fn try_from(config: &StagingConfig) -> Result<Self, Self::Error> {
        let copy_rate_limit = match config.copy_rate_limit.as_deref() {
            Some(value) => {
                let bytes =
                    parse_size(value).map_err(|reason| format!("copy_rate_limit: {reason}"))?;

                if bytes == 0 {
                    return Err("copy_rate_limit must be greater than zero".to_string());
                }

                Some(bytes)
            }
            None => None,
        };

        if config.max_concurrent_copies == 0 {
            return Err("max_concurrent_copies must be greater than zero".to_string());
        }

        let failure_backoff = parse_duration(&config.failure_backoff)
            .map_err(|reason| format!("failure_backoff: {reason}"))?;

        Ok(Self {
            copy_rate_limit,
            max_concurrent_copies: config.max_concurrent_copies,
            on_all_handles_closed: config.on_all_handles_closed,
            failure_backoff,
        })
    }
}

impl CacheConfig {
    pub fn is_staging(&self) -> bool {
        self.role == CacheRole::Staging
    }

    /// Parsed staging settings, or defaults when the `staging` block is absent.
    pub fn staging_settings(&self) -> Result<ParsedStagingConfig, String> {
        match &self.staging {
            Some(staging) => ParsedStagingConfig::try_from(staging),
            None => Ok(ParsedStagingConfig::default()),
        }
    }
}

/// Resolve `.` and `..` lexically and canonicalize when the path exists, so
/// cache roots can be compared for nesting before they are created.
fn comparable_cache_root(path: &str) -> PathBuf {
    let base = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut cleaned = PathBuf::new();

    for component in base.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                cleaned.pop();
            }
            other => cleaned.push(other.as_os_str()),
        }
    }

    std::fs::canonicalize(&cleaned).unwrap_or(cleaned)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamespaceMode {
    #[default]
    Policy,
    AllMaster,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaybackGateConfig {
    #[serde(default = "default_playback_gate_max_pending")]
    pub max_pending: usize,
}

impl Default for PlaybackGateConfig {
    fn default() -> Self {
        Self {
            max_pending: default_playback_gate_max_pending(),
        }
    }
}

pub const DEFAULT_PLAYBACK_GATE_MAX_PENDING: usize = 4;

fn default_playback_gate_max_pending() -> usize {
    DEFAULT_PLAYBACK_GATE_MAX_PENDING
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewConfig {
    pub id: String,
    pub mount: String,
    pub master: String,
    pub cache: String,

    #[serde(default)]
    pub playback_gate: PlaybackGateConfig,

    #[serde(default)]
    pub access: Option<AccessPolicy>,

    #[serde(default)]
    pub namespace: NamespaceMode,

    #[serde(default = "default_view_uid")]
    pub uid: u32,

    #[serde(default = "default_view_gid")]
    pub gid: u32,

    #[serde(default)]
    pub cache_tiers: Option<Vec<String>>,

    #[serde(default)]
    pub selection_from: Option<String>,

    pub limits: Option<ViewLimits>,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReflectionConfig {
    pub id: String,
    pub mount: String,
    pub master: String,
    pub root: String,

    #[serde(default)]
    pub access: Option<AccessPolicy>,

    #[serde(default)]
    pub subpaths: Vec<String>,

    #[serde(default)]
    pub staging_cache: Option<String>,
}

pub struct ResolvedView<'a> {
    pub view: &'a ViewConfig,
    pub master: &'a MasterConfig,
    pub cache: &'a CacheConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub name: String,

    #[serde(rename = "type")]
    pub rule_type: RuleType,

    pub priority: i32,
    pub filter: Option<Filter>,
    pub sort: Option<Vec<SortCriterion>>,

    /// season_episodes only: ordering of episodes within each series.
    #[serde(default)]
    pub episode_sort: Option<Vec<SortCriterion>>,

    /// season_episodes only: ordering of series groups.
    #[serde(default)]
    pub series_sort: Option<Vec<SortCriterion>>,

    pub limit: Option<usize>,

    pub behind: Option<usize>,
    pub ahead: Option<usize>,

    pub ids: Option<Vec<String>>,

    #[serde(default)]
    pub seasons: Option<SeasonSelection>,

    /// season_episodes only: maximum number of distinct series included.
    #[serde(default)]
    pub limit_series: Option<usize>,

    /// season_episodes only: maximum number of episodes taken from each series.
    #[serde(default)]
    pub limit_per_series: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum SeasonSelection {
    Values(Vec<i32>),
    Expression(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleType {
    Pinned,
    RecentlyAdded,
    EpisodeWindow,
    CurrentlyWatching,
    SeasonEpisodes,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub media_type: Option<String>,
    pub title: Option<String>,
    pub series: Option<String>,
    pub title_regex: Option<String>,
    pub series_regex: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SortCriterion {
    pub by: String,
    pub direction: SortDirection,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewLimits {
    pub maximum_size: Option<String>,
    pub maximum_file_size: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedViewLimits {
    pub maximum_size: Option<u64>,
    pub maximum_file_size: Option<u64>,
    pub limit: Option<usize>,
}

impl TryFrom<&ViewLimits> for ParsedViewLimits {
    type Error = String;

    fn try_from(limits: &ViewLimits) -> Result<Self, Self::Error> {
        Ok(Self {
            maximum_size: limits.maximum_size.as_deref().map(parse_size).transpose()?,
            maximum_file_size: limits
                .maximum_file_size
                .as_deref()
                .map(parse_size)
                .transpose()?,
            limit: limits.limit,
        })
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid access policy for '{object}': {reason}")]
    InvalidAccessPolicy { object: String, reason: String },

    #[error("invalid library_retry configuration: {0}")]
    InvalidLibraryRetryConfig(String),

    #[error("invalid availability configuration: {0}")]
    InvalidAvailabilityConfig(String),

    #[error("invalid availability configuration for master '{master_id}': {reason}")]
    InvalidMasterAvailabilityConfig { master_id: String, reason: String },

    #[error("view '{view_id}' playback_gate.max_pending must be greater than zero")]
    InvalidPlaybackGateMaxPending { view_id: String },

    #[error(
        "rule '{rule_name}' has invalid seasons; use positive season numbers, 'all', or an ascending range such as '1-5'"
    )]
    InvalidSeasonSelection { rule_name: String },

    #[error("rule '{rule_name}' has invalid {field}; it must be greater than zero")]
    InvalidRuleLimit {
        rule_name: String,
        field: &'static str,
    },

    #[error("rule '{rule_name}' uses {field}, which is only supported by season_episodes rules")]
    UnsupportedRuleLimit {
        rule_name: String,
        field: &'static str,
    },

    #[error("rule '{rule_name}' has invalid {field} regex: {pattern}")]
    InvalidRegex {
        rule_name: String,
        field: &'static str,
        pattern: String,
    },
    #[error("duplicate master id '{id}'")]
    DuplicateMasterId { id: String },

    #[error("duplicate cache id '{id}'")]
    DuplicateCacheId { id: String },

    #[error("cache '{cache_id}' has a 'staging' block but its role is not 'staging'")]
    StagingBlockOnPolicyCache { cache_id: String },

    #[error("invalid staging configuration for cache '{cache_id}': {reason}")]
    InvalidStagingConfig { cache_id: String, reason: String },

    #[error("view '{view_name}' references more than one staging cache ('{first}' and '{second}')")]
    MultipleStagingCaches {
        view_name: String,
        first: String,
        second: String,
    },

    #[error("view '{view_name}' must reference at least one policy cache")]
    ViewWithoutPolicyCache { view_name: String },

    #[error(
        "staging cache '{staging_id}' path overlaps cache '{other_id}'; cache directories must be separate"
    )]
    StagingCacheRootOverlap {
        staging_id: String,
        other_id: String,
    },

    #[error("duplicate view id '{id}'")]
    DuplicateViewId { id: String },

    #[error(
        "view '{view_name}' mount path '{mount}' overlaps mount path '{other_mount}' of view '{other_view}'"
    )]
    OverlappingViewMount {
        view_name: String,
        mount: String,
        other_view: String,
        other_mount: String,
    },

    #[error("master id must not be empty")]
    EmptyMasterId,

    #[error("cache id must not be empty")]
    EmptyCacheId,

    #[error("view id must not be empty")]
    EmptyViewId,

    #[error("view '{view_name}' references unknown master '{master_id}'")]
    UnknownMaster {
        view_name: String,
        master_id: String,
    },

    #[error("view '{view_name}' references unknown cache '{cache_id}'")]
    UnknownCache { view_name: String, cache_id: String },

    #[error("reflection '{reflection_name}' references unknown staging cache '{cache_id}'")]
    UnknownReflectionStagingCache {
        reflection_name: String,
        cache_id: String,
    },

    #[error(
        "reflection '{reflection_name}' references cache '{cache_id}', which is not a staging cache"
    )]
    ReflectionCacheNotStaging {
        reflection_name: String,
        cache_id: String,
    },

    #[error("view '{view_name}' mount parent directory does not exist: '{mount_parent}'")]
    MissingViewMountParent {
        view_name: String,
        mount_parent: String,
    },

    #[error("view '{view_name}' mount path exists but is not a directory: '{mount}'")]
    InvalidViewMount { view_name: String, mount: String },

    #[error(
        "view '{view_name}' mount path is already mounted: '{mount}'\n\
     If this is a stale Jellyfin Policy Cache mount, remove it with the system's FUSE unmount helper."
    )]
    ViewMountAlreadyMounted { view_name: String, mount: String },

    #[error("failed to check whether view '{view_name}' mount path is mounted: '{mount}': {error}")]
    MountCheckFailed {
        view_name: String,
        mount: String,
        error: String,
    },

    #[error(
        "view '{view_name}' mount path '{mount}' is not writable/searchable by the service process: {error}"
    )]
    ViewMountAccessDenied {
        view_name: String,
        mount: String,
        error: String,
    },

    #[error("cache '{cache_id}' has invalid {field} size '{value}': {reason}")]
    InvalidCacheSize {
        cache_id: String,
        field: &'static str,
        value: String,
        reason: String,
    },
    #[error("view '{view_id}' has invalid {field} size '{value}': {reason}")]
    InvalidViewSize {
        view_id: String,
        field: &'static str,
        value: String,
        reason: String,
    },
    #[error("invalid refresh {field} duration '{value}': {error}")]
    InvalidRefreshDuration {
        field: String,
        value: String,
        error: String,
    },
    #[error("master '{master_id}' has invalid {field} duration '{value}': {error}")]
    InvalidMasterDuration {
        master_id: String,
        field: &'static str,
        value: String,
        error: String,
    },
    #[error("invalid refresh read completion threshold: '{value}'")]
    InvalidRefreshCompletionThreshold { value: String },
    #[error("invalid refresh.jellyfin_library_scan configuration: {0}")]
    InvalidJellyfinLibraryScan(String),

    #[error("invalid {kind} name '{name}': only letters, numbers, '-' and '_' are allowed")]
    InvalidName { kind: &'static str, name: String },

    #[error("duplicate rule name '{name}' in view '{view_name}'")]
    DuplicateRuleName { view_name: String, name: String },

    #[error(
        "invalid rule name '{name}' in view '{view_name}': only letters, numbers, '-' and '_' are allowed"
    )]
    InvalidRuleName { view_name: String, name: String },

    #[error("invalid sort field '{field}' in rule '{rule_name}' in view '{view_name}'")]
    InvalidSortField {
        view_name: String,
        rule_name: String,
        field: String,
    },

    #[error("view '{view_name}' must configure at least one cache tier")]
    EmptyCacheTiers { view_name: String },

    #[error("view '{view_name}' references unknown cache tier '{cache_id}'")]
    UnknownCacheTier { view_name: String, cache_id: String },

    #[error("view '{view_name}' lists cache tier '{cache_id}' more than once")]
    DuplicateCacheTier { view_name: String, cache_id: String },

    #[error("cache_order lists unknown cache '{cache_id}'")]
    UnknownCacheOrderEntry { cache_id: String },

    #[error("cache_order lists cache '{cache_id}' more than once")]
    DuplicateCacheOrderEntry { cache_id: String },

    #[error("cache_order is missing configured cache '{cache_id}'")]
    MissingCacheOrderEntry { cache_id: String },

    #[error("view '{view_name}' references unknown selection source view '{source_view_id}'")]
    UnknownSelectionSource {
        view_name: String,
        source_view_id: String,
    },
    #[error(
        "view '{view_name}' cannot inherit selection from '{source_view_id}' because they use different masters ('{view_master_id}' and '{source_master_id}')"
    )]
    SelectionSourceMasterMismatch {
        view_name: String,
        source_view_id: String,
        view_master_id: String,
        source_master_id: String,
    },

    #[error("selection inheritance cycle detected starting at view '{view_name}'")]
    SelectionSourceCycle { view_name: String },

    #[error(
        "master '{master_id}' has overlapping {side} path mappings '{path}' and '{other_path}'"
    )]
    OverlappingMasterPathMapping {
        master_id: String,
        side: &'static str,
        path: String,
        other_path: String,
    },

    #[error("reflection id must not be empty")]
    EmptyReflectionId,

    #[error("duplicate reflection id '{id}'")]
    DuplicateReflectionId { id: String },

    #[error("reflection '{reflection_name}' references unknown master '{master_id}'")]
    UnknownReflectionMaster {
        reflection_name: String,
        master_id: String,
    },

    #[error("reflection '{reflection_name}' has invalid {field} path '{path}': {reason}")]
    InvalidReflectionPath {
        reflection_name: String,
        field: &'static str,
        path: String,
        reason: String,
    },

    #[error(
        "reflection '{reflection_name}' mount path '{mount}' overlaps mount path '{other_mount}' of '{other_name}'"
    )]
    OverlappingReflectionMount {
        reflection_name: String,
        mount: String,
        other_name: String,
        other_mount: String,
    },

    #[error("rule '{rule_name}' cannot specify both 'sort' and 'episode_sort'")]
    ConflictingEpisodeSort { rule_name: String },

    #[error("rule '{rule_name}' uses {field}, which is only supported by season_episodes rules")]
    UnsupportedSeasonSort {
        rule_name: String,
        field: &'static str,
    },

    #[error("invalid metrics configuration: {0}")]
    InvalidMetricsConfig(String),

    #[error("invalid path for {object} field '{field}': '{path}': {reason}")]
    InvalidConfiguredPath {
        object: String,
        field: &'static str,
        path: String,
        reason: &'static str,
    },

    #[error("master '{master_id}' has invalid Jellyfin {field}: {reason}")]
    InvalidJellyfinConfig {
        master_id: String,
        field: &'static str,
        reason: String,
    },

    #[error("master '{master_id}' has invalid exclusion path '{path}': {reason}")]
    InvalidMasterExclusion {
        master_id: String,
        path: String,
        reason: &'static str,
    },
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum ReadTrigger {
    Enabled,
    #[default]
    Disabled,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JellyfinLibraryScanActivation {
    Manual,
    Automatic,
    Snapshot,
    StagingCopy,
    MasterAlreadyOnline,
    Always,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JellyfinLibraryScanConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub activation: Vec<JellyfinLibraryScanActivation>,
    #[serde(default = "default_jellyfin_library_poll_interval")]
    pub poll_interval: String,
    #[serde(default = "default_jellyfin_library_timeout")]
    pub timeout: String,
    #[serde(default = "default_jellyfin_task_lockout")]
    pub min_interval: String,
    #[serde(default)]
    pub continue_on_failure: bool,
    #[serde(default)]
    pub media_info_repair: MediaInfoRepairConfig,
    /// Jellyfin scheduled tasks to run, in order, after a Jellyfin library
    /// scan that JPC requested, while the master is online.
    #[serde(default)]
    pub followup_tasks: Vec<JellyfinFollowupTaskConfig>,
}

/// A Jellyfin scheduled task to run after a library scan. Identify it by
/// exactly one of `key` (recommended) or `id`; names are not accepted.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JellyfinFollowupTaskConfig {
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default = "default_followup_task_timeout")]
    pub timeout: String,
    #[serde(default = "default_jellyfin_task_lockout")]
    pub min_interval: String,
    /// When `false`, a failure of this task skips the tasks after it.
    #[serde(default)]
    pub continue_on_failure: bool,
    /// Run only when the master is available at the start of this task.
    #[serde(default = "default_require_master")]
    pub require_master: bool,
    /// When the master is not available, wake it first. Requires
    /// `require_master: true`, and the master's `availability.activation` must
    /// include `before_operation` with a wake policy that permits an automatic
    /// wake.
    #[serde(default)]
    pub wake_master: bool,
}

impl JellyfinFollowupTaskConfig {
    pub fn selector(&self) -> Result<crate::jellyfin::TaskSelector, String> {
        let key = self.key.as_deref().map(str::trim).filter(|v| !v.is_empty());
        let id = self.id.as_deref().map(str::trim).filter(|v| !v.is_empty());
        match (key, id) {
            (Some(key), None) => Ok(crate::jellyfin::TaskSelector::Key(key.to_string())),
            (None, Some(id)) => Ok(crate::jellyfin::TaskSelector::Id(id.to_string())),
            (Some(_), Some(_)) => Err("specify only one of 'key' or 'id'".to_string()),
            (None, None) => Err("specify one of 'key' or 'id'".to_string()),
        }
    }

    pub fn describe(&self) -> String {
        self.selector()
            .map(|selector| selector.describe())
            .unwrap_or_else(|_| "invalid task".to_string())
    }

    pub fn timeout_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.timeout)
    }

    pub fn min_interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.min_interval)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.selector()?;
        self.min_interval_duration()?;
        if self.timeout_duration()?.is_zero() {
            return Err("timeout must be greater than zero".to_string());
        }
        validate_master_requirement(self.require_master, self.wake_master)
    }
}

fn default_followup_task_timeout() -> String {
    "30m".to_string()
}

/// Re-probing of Jellyfin items that were indexed without media information.
/// Runs while the master is online by default; `wake_master` can optionally
/// allow the master to be woken first when the configured availability policy
/// permits it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaInfoRepairConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Most items re-probed per refresh.
    #[serde(default = "default_media_info_repair_max_items")]
    pub max_items: usize,
    /// How long to wait for Jellyfin to finish the re-probes.
    #[serde(default = "default_media_info_repair_timeout")]
    pub timeout: String,
    #[serde(default = "default_jellyfin_task_lockout")]
    pub min_interval: String,
    #[serde(default = "default_media_info_repair_poll_interval")]
    pub poll_interval: String,
    /// Run only when the master is available at the start of the repair.
    #[serde(default = "default_require_master")]
    pub require_master: bool,
    /// When the master is not available, wake it first. Requires
    /// `require_master: true`, and the master's `availability.activation` must
    /// include `before_operation` with a wake policy that permits an automatic
    /// wake.
    #[serde(default)]
    pub wake_master: bool,
}

impl Default for MediaInfoRepairConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_items: default_media_info_repair_max_items(),
            timeout: default_media_info_repair_timeout(),
            min_interval: default_jellyfin_task_lockout(),
            poll_interval: default_media_info_repair_poll_interval(),
            require_master: default_require_master(),
            wake_master: false,
        }
    }
}

fn default_require_master() -> bool {
    true
}

fn validate_master_requirement(require_master: bool, wake_master: bool) -> Result<(), String> {
    if wake_master && !require_master {
        return Err("wake_master: true requires require_master: true".to_string());
    }
    Ok(())
}

impl MediaInfoRepairConfig {
    pub fn timeout_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.timeout)
    }

    pub fn poll_interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.poll_interval)
    }

    pub fn min_interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.min_interval)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.min_interval_duration()?;
        if self.max_items == 0 {
            return Err("max_items must be greater than zero".to_string());
        }
        if self.timeout_duration()?.is_zero() {
            return Err("timeout must be greater than zero".to_string());
        }
        if self.poll_interval_duration()?.is_zero() {
            return Err("poll_interval must be greater than zero".to_string());
        }
        validate_master_requirement(self.require_master, self.wake_master)
    }
}

fn default_media_info_repair_max_items() -> usize {
    50
}

fn default_media_info_repair_timeout() -> String {
    "5m".to_string()
}

fn default_media_info_repair_poll_interval() -> String {
    "5s".to_string()
}

impl Default for JellyfinLibraryScanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            activation: Vec::new(),
            poll_interval: default_jellyfin_library_poll_interval(),
            timeout: default_jellyfin_library_timeout(),
            min_interval: default_jellyfin_task_lockout(),
            continue_on_failure: false,
            media_info_repair: MediaInfoRepairConfig::default(),
            followup_tasks: Vec::new(),
        }
    }
}

impl JellyfinLibraryScanConfig {
    pub fn poll_interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.poll_interval)
    }

    pub fn timeout_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.timeout)
    }

    pub fn min_interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.min_interval)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.min_interval_duration()?;
        if self
            .activation
            .iter()
            .enumerate()
            .any(|(index, activation)| self.activation[..index].contains(activation))
        {
            return Err("activation contains duplicate values".to_string());
        }

        if self
            .activation
            .contains(&JellyfinLibraryScanActivation::Always)
            && self.activation.len() != 1
        {
            return Err("activation 'always' must be used by itself".to_string());
        }

        let poll_interval = self.poll_interval_duration()?;
        if poll_interval.is_zero() {
            return Err("poll_interval must be greater than zero".to_string());
        }

        let timeout = self.timeout_duration()?;
        if timeout.is_zero() {
            return Err("timeout must be greater than zero".to_string());
        }

        self.media_info_repair
            .validate()
            .map_err(|error| format!("media_info_repair: {error}"))?;

        for (index, task) in self.followup_tasks.iter().enumerate() {
            task.validate()
                .map_err(|error| format!("followup_tasks[{index}]: {error}"))?;
            let selector = task.selector()?;
            if self.followup_tasks[..index]
                .iter()
                .any(|earlier| earlier.selector().ok().as_ref() == Some(&selector))
            {
                return Err(format!(
                    "followup_tasks[{index}]: duplicate task ({})",
                    selector.describe()
                ));
            }
        }

        Ok(())
    }
}

fn default_jellyfin_library_poll_interval() -> String {
    "5s".to_string()
}

fn default_jellyfin_library_timeout() -> String {
    "10m".to_string()
}

fn default_jellyfin_task_lockout() -> String {
    "0".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshConfig {
    #[serde(default)]
    pub read_trigger: ReadTrigger,
    #[serde(default = "default_refresh_interval")]
    pub interval: String,

    #[serde(default = "default_refresh_lockout")]
    pub lockout: String,

    #[serde(default = "default_refresh_read_delay")]
    pub read_delay: String,

    #[serde(default = "default_refresh_completion_threshold")]
    pub read_completion_threshold: String,

    /// Refresh when a playback-matched episode has this many or fewer
    /// episodes remaining in its cached policy window. Zero disables it.
    #[serde(default = "default_playback_episode_refresh_threshold")]
    pub playback_episode_refresh_threshold: u32,

    #[serde(default)]
    pub jellyfin_library_scan: JellyfinLibraryScanConfig,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        Self {
            read_trigger: ReadTrigger::default(),
            interval: default_refresh_interval(),
            lockout: default_refresh_lockout(),
            read_delay: default_refresh_read_delay(),
            read_completion_threshold: default_refresh_completion_threshold(),
            playback_episode_refresh_threshold: default_playback_episode_refresh_threshold(),
            jellyfin_library_scan: JellyfinLibraryScanConfig::default(),
        }
    }
}

impl RefreshConfig {
    pub fn read_trigger_enabled(&self) -> bool {
        self.read_trigger == ReadTrigger::Enabled
    }

    pub fn read_completion_threshold(&self) -> Result<u64, String> {
        parse_size(&self.read_completion_threshold)
    }
    pub fn interval_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.interval)
    }
    pub fn lockout_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.lockout)
    }
    pub fn read_delay_duration(&self) -> Result<std::time::Duration, String> {
        parse_duration(&self.read_delay)
    }
}

fn default_refresh_interval() -> String {
    "0".to_string()
}
fn default_refresh_lockout() -> String {
    "20m".to_string()
}
fn default_refresh_read_delay() -> String {
    "20m".to_string()
}
fn default_refresh_completion_threshold() -> String {
    "1MiB".to_string()
}
fn default_playback_episode_refresh_threshold() -> u32 {
    0
}
fn default_view_uid() -> u32 {
    1000
}

fn default_view_gid() -> u32 {
    1000
}

fn check_mount_access(path: &std::path::Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let path_c = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "mount path contains a NUL byte",
        )
    })?;

    let result = unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            path_c.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };

    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
fn check_snapshot_directory(path: &std::path::Path) -> std::io::Result<()> {
    let mut candidate = path;

    while !candidate.exists() {
        candidate = candidate.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no existing parent directory")
        })?;
    }

    if !candidate.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("'{}' is not a directory", candidate.display()),
        ));
    }

    check_mount_access(candidate)
}
fn is_mountpoint(path: &std::path::Path) -> std::io::Result<bool> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };

    let path = path
        .components()
        .collect::<std::path::PathBuf>()
        .to_string_lossy()
        .into_owned();

    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(is_mountpoint_in_mountinfo(&path, &mounts))
}

fn is_mountpoint_in_mountinfo(path: &str, mounts: &str) -> bool {
    for line in mounts.lines() {
        let Some(separator) = line.find(" - ") else {
            continue;
        };

        let mount_fields = &line[..separator];
        let mut fields = mount_fields.split_whitespace();

        let _mount_id = fields.next();
        let _parent_id = fields.next();
        let _major_minor = fields.next();
        let _root = fields.next();

        let Some(mount_point) = fields.next() else {
            continue;
        };

        if crate::mount_check::unescape_mountinfo(mount_point) == path {
            return true;
        }
    }

    false
}

fn validate_absolute_config_path(
    object: String,
    field: &'static str,
    value: &str,
) -> Result<(), ConfigError> {
    let path = std::path::Path::new(value);
    let reason = if !path.is_absolute() {
        Some("must be an absolute path")
    } else if value.contains('\0') {
        Some("must not contain NUL bytes")
    } else {
        None
    };

    if let Some(reason) = reason {
        return Err(ConfigError::InvalidConfiguredPath {
            object,
            field,
            path: value.to_string(),
            reason,
        });
    }

    Ok(())
}

fn validate_name(kind: &'static str, name: &str) -> Result<(), ConfigError> {
    if name.is_empty()
        || !name.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        })
    {
        return Err(ConfigError::InvalidName {
            kind,
            name: name.to_string(),
        });
    }

    Ok(())
}
fn merge_view_limits(
    target: &mut Option<ParsedViewLimits>,
    incoming: &ViewLimits,
) -> Result<(), String> {
    let incoming = ParsedViewLimits::try_from(incoming)?;

    let Some(current) = target.as_mut() else {
        *target = Some(incoming);
        return Ok(());
    };

    fn tighter_size(current: &mut Option<u64>, incoming: Option<u64>) {
        if let Some(incoming) = incoming {
            *current = Some(
                current
                    .map(|existing| existing.min(incoming))
                    .unwrap_or(incoming),
            );
        }
    }

    tighter_size(&mut current.maximum_size, incoming.maximum_size);
    tighter_size(&mut current.maximum_file_size, incoming.maximum_file_size);

    if let Some(incoming_limit) = incoming.limit {
        current.limit = Some(
            current
                .limit
                .map(|existing| existing.min(incoming_limit))
                .unwrap_or(incoming_limit),
        );
    }

    Ok(())
}

fn episode_refresh_threshold_trigger_is_inactive(
    refresh_threshold: u32,
    availability: &MasterAvailabilityConfig,
) -> bool {
    refresh_threshold == 0
        && availability
            .activation
            .contains(&ActivationTrigger::EpisodeRefreshThreshold)
}

impl Config {
    pub fn load_from_file_with_mount_checks(
        path: impl AsRef<std::path::Path>,
        check_mounts: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        debug!("  Reading config...");
        let yaml = std::fs::read_to_string(path)?;
        debug!("  Config read.");

        debug!("  Parsing YAML...");
        let config: Config = serde_yaml::from_str(&yaml)?;
        debug!("  YAML parsed.");

        debug!("  Validating config...");
        config.validate_with_mount_checks(check_mounts)?;
        config.warn_inactive_episode_refresh_threshold_triggers();
        debug!("  Config validated.");

        Ok(config)
    }

    /// Warn when a master enables the episode-refresh threshold trigger
    /// while the global threshold is disabled.
    pub fn warn_inactive_episode_refresh_threshold_triggers(&self) {
        for master in &self.masters {
            if episode_refresh_threshold_trigger_is_inactive(
                self.refresh.playback_episode_refresh_threshold,
                &master.availability,
            ) {
                tracing::warn!(
                    master_id = %master.id,
                    "Master enables activation trigger 'episode_refresh_threshold', but refresh.playback_episode_refresh_threshold is 0; the trigger cannot fire."
                );
            }
        }
    }

    pub fn view(&self, id: &str) -> Option<&ViewConfig> {
        self.views.iter().find(|view| view.id == id)
    }

    /// Resolve the selection policy for a view, applying inherited views
    /// from the oldest ancestor to the view itself.
    ///
    /// Configuration validation guarantees that all referenced views exist,
    /// share the same master, and do not form cycles.
    pub fn effective_selection_policy(
        &self,
        view: &ViewConfig,
    ) -> Result<(Vec<Rule>, Option<ParsedViewLimits>), String> {
        let mut chain = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut current = Some(view);

        while let Some(current_view) = current {
            if !visited.insert(current_view.id.as_str()) {
                return Err(format!(
                    "cycle detected while resolving selection policy for view '{}'",
                    view.id
                ));
            }

            chain.push(current_view);
            current = current_view
                .selection_from
                .as_deref()
                .and_then(|source_id| self.view(source_id));
        }

        chain.reverse();

        let mut rules = Vec::new();
        let mut limits: Option<ParsedViewLimits> = None;

        for chain_view in chain {
            rules.extend(chain_view.rules.iter().cloned());

            if let Some(view_limits) = &chain_view.limits {
                merge_view_limits(&mut limits, view_limits).map_err(|reason| {
                    format!(
                        "invalid inherited limits for view '{}': {reason}",
                        chain_view.id
                    )
                })?;
            }
        }

        Ok((rules, limits))
    }

    pub fn resolve_view(&self, id: &str) -> Option<ResolvedView<'_>> {
        let view = self.view(id)?;
        let master = self.master(&view.master)?;
        let cache = self.cache(self.primary_cache_id(view))?;

        Some(ResolvedView {
            view,
            master,
            cache,
        })
    }

    pub fn master(&self, id: &str) -> Option<&MasterConfig> {
        self.masters.iter().find(|master| master.id == id)
    }

    pub fn cache(&self, id: &str) -> Option<&CacheConfig> {
        self.caches.iter().find(|cache| cache.id == id)
    }

    pub fn effective_view_access<'a>(&'a self, view: &'a ViewConfig) -> &'a AccessPolicy {
        view.access.as_ref().unwrap_or(&self.access)
    }

    pub fn effective_reflection_access<'a>(
        &'a self,
        reflection: &'a ReflectionConfig,
    ) -> &'a AccessPolicy {
        reflection.access.as_ref().unwrap_or(&self.access)
    }

    pub fn cache_role(&self, id: &str) -> Option<CacheRole> {
        self.cache(id).map(|cache| cache.role)
    }

    pub fn is_staging_cache(&self, id: &str) -> bool {
        self.cache_role(id) == Some(CacheRole::Staging)
    }

    /// The staging cache a view uses, if any. A view lists it through `cache`
    /// or `cache_tiers`; the cache definition's role decides which kind it is.
    pub fn view_staging_cache_id<'a>(&'a self, view: &'a ViewConfig) -> Option<&'a str> {
        std::iter::once(view.cache.as_str())
            .chain(view.cache_tiers.iter().flatten().map(String::as_str))
            .find(|id| self.is_staging_cache(id))
    }

    /// The view's primary policy cache: `cache` when it is a policy cache,
    /// otherwise the highest-priority policy cache among its tiers.
    pub fn primary_cache_id<'a>(&'a self, view: &'a ViewConfig) -> &'a str {
        if !self.is_staging_cache(&view.cache) {
            return view.cache.as_str();
        }

        self.effective_cache_tier_ids(view)
            .first()
            .copied()
            .unwrap_or(view.cache.as_str())
    }

    #[cfg(test)]
    pub fn views_for_staging_cache(&self, cache_id: &str) -> Vec<&ViewConfig> {
        self.views
            .iter()
            .filter(|view| self.view_staging_cache_id(view) == Some(cache_id))
            .collect()
    }

    /// Return this view's policy cache membership in global priority order.
    ///
    /// A view can use only its configured tiers; global ordering never adds a
    /// cache to a view. When `cache_order` is absent, `caches` declaration
    /// order provides the backward-compatible global priority. Staging caches
    /// are never tiers: see `view_staging_cache_id`.
    pub fn effective_cache_tier_ids<'a>(&'a self, view: &'a ViewConfig) -> Vec<&'a str> {
        let membership: std::collections::HashSet<&str> = match &view.cache_tiers {
            Some(tiers) => tiers.iter().map(String::as_str).collect(),
            None => std::iter::once(view.cache.as_str()).collect(),
        };

        match &self.cache_order {
            Some(order) => order
                .iter()
                .map(String::as_str)
                .filter(|cache_id| membership.contains(cache_id))
                .filter(|cache_id| !self.is_staging_cache(cache_id))
                .collect(),
            None => self
                .caches
                .iter()
                .map(|cache| cache.id.as_str())
                .filter(|cache_id| membership.contains(cache_id))
                .filter(|cache_id| !self.is_staging_cache(cache_id))
                .collect(),
        }
    }

    pub fn views_for_cache(&self, cache_id: &str) -> Vec<&ViewConfig> {
        self.views
            .iter()
            .filter(|view| self.effective_cache_tier_ids(view).contains(&cache_id))
            .collect()
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_with_mount_checks(true)
    }

    pub fn validate_with_mount_checks(&self, check_mounts: bool) -> Result<(), ConfigError> {
        self.access
            .validate()
            .map_err(|reason| ConfigError::InvalidAccessPolicy {
                object: "global".to_string(),
                reason,
            })?;

        self.metrics
            .cache_stats_ttl_duration()
            .map_err(ConfigError::InvalidMetricsConfig)?;

        if self
            .metrics
            .token_file
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(ConfigError::InvalidMetricsConfig(
                "metrics.token_file must not be empty".to_string(),
            ));
        }

        if let Some(order) = &self.cache_order {
            let mut seen = std::collections::HashSet::new();
            for cache_id in order {
                if self.cache(cache_id).is_none() {
                    return Err(ConfigError::UnknownCacheOrderEntry {
                        cache_id: cache_id.clone(),
                    });
                }
                if !seen.insert(cache_id) {
                    return Err(ConfigError::DuplicateCacheOrderEntry {
                        cache_id: cache_id.clone(),
                    });
                }
            }
            for cache in &self.caches {
                if !seen.contains(&cache.id) {
                    return Err(ConfigError::MissingCacheOrderEntry {
                        cache_id: cache.id.clone(),
                    });
                }
            }
        }

        debug!("  Validating masters...");

        let mut master_ids = std::collections::HashSet::new();

        self.library_retry
            .validate()
            .map_err(ConfigError::InvalidLibraryRetryConfig)?;

        self.availability
            .validate()
            .map_err(ConfigError::InvalidAvailabilityConfig)?;

        if self.availability.auto_refresh_after_staging_copy && !self.library_snapshots.enabled {
            return Err(ConfigError::InvalidAvailabilityConfig(
                "auto_refresh_after_staging_copy requires library_snapshots.enabled: true"
                    .to_string(),
            ));
        }

        for master in &self.masters {
            if master.id.is_empty() {
                return Err(ConfigError::EmptyMasterId);
            }

            validate_name("master id", &master.id)?;

            if !master_ids.insert(&master.id) {
                return Err(ConfigError::DuplicateMasterId {
                    id: master.id.clone(),
                });
            }

            Self::validate_master_path_mappings(master)?;

            let jellyfin_url = reqwest::Url::parse(&master.jellyfin.url).map_err(|error| {
                ConfigError::InvalidJellyfinConfig {
                    master_id: master.id.clone(),
                    field: "url",
                    reason: format!("must be a valid absolute URL: {error}"),
                }
            })?;

            if !matches!(jellyfin_url.scheme(), "http" | "https") {
                return Err(ConfigError::InvalidJellyfinConfig {
                    master_id: master.id.clone(),
                    field: "url",
                    reason: "scheme must be 'http' or 'https'".to_string(),
                });
            }

            if jellyfin_url.host_str().is_none() {
                return Err(ConfigError::InvalidJellyfinConfig {
                    master_id: master.id.clone(),
                    field: "url",
                    reason: "must include a host".to_string(),
                });
            }

            if master.jellyfin.api_key.trim().is_empty() {
                return Err(ConfigError::InvalidJellyfinConfig {
                    master_id: master.id.clone(),
                    field: "api_key",
                    reason: "must not be empty or whitespace-only".to_string(),
                });
            }

            if master.jellyfin.user_id.trim().is_empty() {
                return Err(ConfigError::InvalidJellyfinConfig {
                    master_id: master.id.clone(),
                    field: "user_id",
                    reason: "must not be empty or whitespace-only".to_string(),
                });
            }

            if let Some(value) = &master.jellyfin.request_timeout {
                master
                    .jellyfin
                    .request_timeout_duration()
                    .map_err(|error| ConfigError::InvalidMasterDuration {
                        master_id: master.id.clone(),
                        field: "jellyfin.request_timeout",
                        value: value.clone(),
                        error,
                    })?;
            }

            master.availability.validate().map_err(|reason| {
                ConfigError::InvalidMasterAvailabilityConfig {
                    master_id: master.id.clone(),
                    reason,
                }
            })?;
        }
        debug!("  Masters validated.");

        let mut cache_ids = std::collections::HashSet::new();

        for cache in &self.caches {
            validate_absolute_config_path(format!("cache '{}'", cache.id), "path", &cache.path)?;

            if cache.id.is_empty() {
                return Err(ConfigError::EmptyCacheId);
            }

            validate_name("cache id", &cache.id)?;

            if !cache_ids.insert(&cache.id) {
                return Err(ConfigError::DuplicateCacheId {
                    id: cache.id.clone(),
                });
            }

            if let Some(limits) = &cache.limits {
                for (field, value) in [
                    ("maximum_size", limits.maximum_size.as_deref()),
                    ("minimum_free_space", limits.minimum_free_space.as_deref()),
                    ("maximum_file_size", limits.maximum_file_size.as_deref()),
                ] {
                    if let Some(value) = value {
                        parse_size(value).map_err(|reason| ConfigError::InvalidCacheSize {
                            cache_id: cache.id.clone(),
                            field,
                            value: value.to_string(),
                            reason,
                        })?;
                    }
                }
            }

            if cache.staging.is_some() && !cache.is_staging() {
                return Err(ConfigError::StagingBlockOnPolicyCache {
                    cache_id: cache.id.clone(),
                });
            }

            if cache.is_staging() {
                cache
                    .staging_settings()
                    .map_err(|reason| ConfigError::InvalidStagingConfig {
                        cache_id: cache.id.clone(),
                        reason,
                    })?;
            }
        }

        // Staging directories must be disjoint from every other cache root.
        // Reconciliation treats everything under a policy cache root as that
        // cache's own files, so overlap would delete staged files.
        for staging in self.caches.iter().filter(|cache| cache.is_staging()) {
            let staging_root = comparable_cache_root(&staging.path);

            for other in self.caches.iter().filter(|other| other.id != staging.id) {
                let other_root = comparable_cache_root(&other.path);

                if staging_root.starts_with(&other_root) || other_root.starts_with(&staging_root) {
                    return Err(ConfigError::StagingCacheRootOverlap {
                        staging_id: staging.id.clone(),
                        other_id: other.id.clone(),
                    });
                }
            }
        }

        debug!("  Caches validated.");

        let mut view_ids = std::collections::HashSet::new();

        for view in &self.views {
            validate_absolute_config_path(format!("view '{}'", view.id), "mount", &view.mount)?;

            if let Some(access) = &view.access {
                access
                    .validate()
                    .map_err(|reason| ConfigError::InvalidAccessPolicy {
                        object: format!("view '{}'", view.id),
                        reason,
                    })?;
            }

            debug!("  Validating view '{}'...", view.id);
            if view.id.is_empty() {
                return Err(ConfigError::EmptyViewId);
            }

            validate_name("view id", &view.id)?;

            if view.playback_gate.max_pending == 0 {
                return Err(ConfigError::InvalidPlaybackGateMaxPending {
                    view_id: view.id.clone(),
                });
            }

            if !view_ids.insert(&view.id) {
                return Err(ConfigError::DuplicateViewId {
                    id: view.id.clone(),
                });
            }
            debug!("    Checking mount overlap...");
            for other_view in &self.views {
                if view.id == other_view.id {
                    continue;
                }

                let mount = std::path::Path::new(&view.mount);
                let other_mount = std::path::Path::new(&other_view.mount);

                if mount == other_mount
                    || mount.starts_with(other_mount)
                    || other_mount.starts_with(mount)
                {
                    return Err(ConfigError::OverlappingViewMount {
                        view_name: view.id.clone(),
                        mount: view.mount.clone(),
                        other_view: other_view.id.clone(),
                        other_mount: other_view.mount.clone(),
                    });
                }
            }
            debug!("    Mount overlap checked.");

            if check_mounts {
                debug!("    Checking mount path...");
                let mount = std::path::Path::new(&view.mount);

                if is_mountpoint(mount).map_err(|error| ConfigError::MountCheckFailed {
                    view_name: view.id.clone(),
                    mount: view.mount.clone(),
                    error: error.to_string(),
                })? {
                    return Err(ConfigError::ViewMountAlreadyMounted {
                        view_name: view.id.clone(),
                        mount: view.mount.clone(),
                    });
                }

                let access_path = if mount.exists() {
                    mount
                } else {
                    mount.parent().unwrap_or(mount)
                };

                check_mount_access(access_path).map_err(|error| {
                    ConfigError::ViewMountAccessDenied {
                        view_name: view.id.clone(),
                        mount: view.mount.clone(),
                        error: error.to_string(),
                    }
                })?;

                if mount.exists() {
                    if !mount.is_dir() {
                        return Err(ConfigError::InvalidViewMount {
                            view_name: view.id.clone(),
                            mount: view.mount.clone(),
                        });
                    }
                } else if let Some(parent) = mount.parent()
                    && (!parent.exists() || !parent.is_dir())
                {
                    return Err(ConfigError::MissingViewMountParent {
                        view_name: view.id.clone(),
                        mount_parent: parent.display().to_string(),
                    });
                }
                debug!("    Mount path checked.");
            }
            debug!("    Checking view sizes...");
            if let Some(limits) = &view.limits {
                for (field, value) in [
                    ("maximum_size", limits.maximum_size.as_deref()),
                    ("maximum_file_size", limits.maximum_file_size.as_deref()),
                ] {
                    if let Some(value) = value {
                        parse_size(value).map_err(|reason| ConfigError::InvalidViewSize {
                            view_id: view.id.clone(),
                            field,
                            value: value.to_string(),
                            reason,
                        })?;
                    }
                }
            }
            debug!("    View sizes checked.");

            if self.master(&view.master).is_none() {
                return Err(ConfigError::UnknownMaster {
                    view_name: view.id.clone(),
                    master_id: view.master.clone(),
                });
            }

            if self.cache(&view.cache).is_none() {
                return Err(ConfigError::UnknownCache {
                    view_name: view.id.clone(),
                    cache_id: view.cache.clone(),
                });
            }

            if let Some(tiers) = &view.cache_tiers {
                if tiers.is_empty() {
                    return Err(ConfigError::EmptyCacheTiers {
                        view_name: view.id.clone(),
                    });
                }

                let mut seen_tiers = std::collections::HashSet::new();

                for cache_id in tiers {
                    if !seen_tiers.insert(cache_id) {
                        return Err(ConfigError::DuplicateCacheTier {
                            view_name: view.id.clone(),
                            cache_id: cache_id.clone(),
                        });
                    }

                    if self.cache(cache_id).is_none() {
                        return Err(ConfigError::UnknownCacheTier {
                            view_name: view.id.clone(),
                            cache_id: cache_id.clone(),
                        });
                    }
                }
            }

            let mut view_staging_ids: Vec<&str> = Vec::new();

            for cache_id in std::iter::once(view.cache.as_str())
                .chain(view.cache_tiers.iter().flatten().map(String::as_str))
            {
                if self.is_staging_cache(cache_id) && !view_staging_ids.contains(&cache_id) {
                    view_staging_ids.push(cache_id);
                }
            }

            if view_staging_ids.len() > 1 {
                return Err(ConfigError::MultipleStagingCaches {
                    view_name: view.id.clone(),
                    first: view_staging_ids[0].to_string(),
                    second: view_staging_ids[1].to_string(),
                });
            }

            if self.effective_cache_tier_ids(view).is_empty() {
                return Err(ConfigError::ViewWithoutPolicyCache {
                    view_name: view.id.clone(),
                });
            }

            if let Some(source_view_id) = &view.selection_from
                && self.view(source_view_id).is_none()
            {
                return Err(ConfigError::UnknownSelectionSource {
                    view_name: view.id.clone(),
                    source_view_id: source_view_id.clone(),
                });
            }
        }
        debug!("  Views validated.");

        for view in &self.views {
            let mut visited = std::collections::HashSet::new();
            let mut current = view;

            visited.insert(current.id.as_str());

            while let Some(source_id) = current.selection_from.as_deref() {
                let source = self
                    .view(source_id)
                    .expect("selection source existence was validated");

                if current.master != source.master {
                    return Err(ConfigError::SelectionSourceMasterMismatch {
                        view_name: current.id.clone(),
                        source_view_id: source.id.clone(),
                        view_master_id: current.master.clone(),
                        source_master_id: source.master.clone(),
                    });
                }

                if !visited.insert(source.id.as_str()) {
                    return Err(ConfigError::SelectionSourceCycle {
                        view_name: view.id.clone(),
                    });
                }

                current = source;
            }
        }

        let mut reflection_ids = std::collections::HashSet::new();

        for reflection in &self.reflections {
            validate_absolute_config_path(
                format!("reflection '{}'", reflection.id),
                "mount",
                &reflection.mount,
            )?;

            if let Some(access) = &reflection.access {
                access
                    .validate()
                    .map_err(|reason| ConfigError::InvalidAccessPolicy {
                        object: format!("reflection '{}'", reflection.id),
                        reason,
                    })?;
            }

            if reflection.id.is_empty() {
                return Err(ConfigError::EmptyReflectionId);
            }

            validate_name("reflection id", &reflection.id)?;

            if !reflection_ids.insert(&reflection.id) || view_ids.contains(&reflection.id) {
                return Err(ConfigError::DuplicateReflectionId {
                    id: reflection.id.clone(),
                });
            }

            if !master_ids.contains(&reflection.master) {
                return Err(ConfigError::UnknownReflectionMaster {
                    reflection_name: reflection.id.clone(),
                    master_id: reflection.master.clone(),
                });
            }

            if let Some(cache_id) = &reflection.staging_cache {
                let cache = self.cache(cache_id).ok_or_else(|| {
                    ConfigError::UnknownReflectionStagingCache {
                        reflection_name: reflection.id.clone(),
                        cache_id: cache_id.clone(),
                    }
                })?;

                if cache.role != CacheRole::Staging {
                    return Err(ConfigError::ReflectionCacheNotStaging {
                        reflection_name: reflection.id.clone(),
                        cache_id: cache_id.clone(),
                    });
                }
            }

            let root = std::path::Path::new(&reflection.root);

            if !root.is_absolute()
                || reflection.root.contains('\0')
                || root
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
            {
                return Err(ConfigError::InvalidReflectionPath {
                    reflection_name: reflection.id.clone(),
                    field: "root",
                    path: reflection.root.clone(),
                    reason: "must be an absolute path without '..' components or NUL bytes"
                        .to_string(),
                });
            }

            let master = self
                .masters
                .iter()
                .find(|master| master.id == reflection.master)
                .expect("reflection master was validated above");

            if master.resolve_jellyfin_path(root).is_none() {
                return Err(ConfigError::InvalidReflectionPath {
                    reflection_name: reflection.id.clone(),
                    field: "root",
                    path: reflection.root.clone(),
                    reason: "must be within a configured local path mapping".to_string(),
                });
            }

            let mut seen_subpaths = std::collections::HashSet::new();

            for subpath in &reflection.subpaths {
                let path = std::path::Path::new(subpath);

                if subpath.is_empty()
                    || subpath.contains('\0')
                    || path.is_absolute()
                    || path.components().any(|component| {
                        matches!(
                            component,
                            std::path::Component::ParentDir
                                | std::path::Component::RootDir
                                | std::path::Component::Prefix(_)
                        )
                    })
                {
                    return Err(ConfigError::InvalidReflectionPath {
                        reflection_name: reflection.id.clone(),
                        field: "subpaths",
                        path: subpath.clone(),
                        reason: "must be a non-empty relative path without root, '..', or NUL components"
                            .to_string(),
                    });
                }

                if !seen_subpaths.insert(subpath) {
                    return Err(ConfigError::InvalidReflectionPath {
                        reflection_name: reflection.id.clone(),
                        field: "subpaths",
                        path: subpath.clone(),
                        reason: "duplicate subpath".to_string(),
                    });
                }
            }
        }
        for reflection in &self.reflections {
            let mount = std::path::Path::new(&reflection.mount);

            for view in &self.views {
                let other_mount = std::path::Path::new(&view.mount);

                if mount == other_mount
                    || mount.starts_with(other_mount)
                    || other_mount.starts_with(mount)
                {
                    return Err(ConfigError::OverlappingReflectionMount {
                        reflection_name: reflection.id.clone(),
                        mount: reflection.mount.clone(),
                        other_name: view.id.clone(),
                        other_mount: view.mount.clone(),
                    });
                }
            }

            for other in &self.reflections {
                if reflection.id == other.id {
                    continue;
                }

                let other_mount = std::path::Path::new(&other.mount);

                if mount == other_mount
                    || mount.starts_with(other_mount)
                    || other_mount.starts_with(mount)
                {
                    return Err(ConfigError::OverlappingReflectionMount {
                        reflection_name: reflection.id.clone(),
                        mount: reflection.mount.clone(),
                        other_name: other.id.clone(),
                        other_mount: other.mount.clone(),
                    });
                }
            }
        }
        debug!("  Reflections validated.");

        self.refresh
            .interval_duration()
            .map_err(|error| ConfigError::InvalidRefreshDuration {
                field: "interval".to_string(),
                value: self.refresh.interval.clone(),
                error,
            })?;

        self.refresh
            .lockout_duration()
            .map_err(|error| ConfigError::InvalidRefreshDuration {
                field: "lockout".to_string(),
                value: self.refresh.lockout.clone(),
                error,
            })?;

        self.refresh.read_delay_duration().map_err(|error| {
            ConfigError::InvalidRefreshDuration {
                field: "read_delay".to_string(),
                value: self.refresh.read_delay.clone(),
                error,
            }
        })?;
        parse_size(&self.refresh.read_completion_threshold).map_err(|_| {
            ConfigError::InvalidRefreshCompletionThreshold {
                value: self.refresh.read_completion_threshold.clone(),
            }
        })?;

        self.refresh
            .jellyfin_library_scan
            .validate()
            .map_err(ConfigError::InvalidJellyfinLibraryScan)?;

        debug!("  Refresh validated.");

        let snapshot_refresh_interval = self
            .library_snapshots
            .refresh_interval_duration()
            .map_err(|error| ConfigError::InvalidRefreshDuration {
                field: "library_snapshots.refresh_interval".to_string(),
                value: self.library_snapshots.refresh_interval.clone(),
                error,
            })?;

        if self.library_snapshots.enabled {
            validate_absolute_config_path(
                "library_snapshots".to_string(),
                "path",
                &self.library_snapshots.path,
            )?;

            if snapshot_refresh_interval < std::time::Duration::from_secs(5 * 60) {
                return Err(ConfigError::InvalidRefreshDuration {
                    field: "library_snapshots.refresh_interval".to_string(),
                    value: self.library_snapshots.refresh_interval.clone(),
                    error: "refresh interval must be at least 5m".to_string(),
                });
            }

            let snapshot_path = std::path::Path::new(&self.library_snapshots.path);
            if let Err(error) = check_snapshot_directory(snapshot_path) {
                tracing::warn!(
                    "Library snapshots are enabled, but snapshot path '{}' may not be writable by the service process: {}",
                    snapshot_path.display(),
                    error
                );
            }
        }
        debug!("  Library snapshots validated.");

        for view in &self.views {
            let mut rule_names = std::collections::HashSet::new();

            for rule in &view.rules {
                validate_name("rule name", &rule.name).map_err(|_| {
                    ConfigError::InvalidRuleName {
                        view_name: view.id.clone(),
                        name: rule.name.clone(),
                    }
                })?;

                if !rule_names.insert(&rule.name) {
                    return Err(ConfigError::DuplicateRuleName {
                        view_name: view.id.clone(),
                        name: rule.name.clone(),
                    });
                }

                if let Some(sort) = &rule.sort {
                    for criterion in sort {
                        match criterion.by.as_str() {
                            "date_created"
                            | "date_last_content_added"
                            | "premiere_date"
                            | "episode_number"
                            | "season_number"
                            | "series_name"
                            | "played"
                            | "play_count" => {}
                            field => {
                                return Err(ConfigError::InvalidSortField {
                                    view_name: view.id.clone(),
                                    rule_name: rule.name.clone(),
                                    field: field.to_string(),
                                });
                            }
                        }
                    }
                }

                if matches!(&rule.rule_type, RuleType::SeasonEpisodes) {
                    if rule.sort.is_some() && rule.episode_sort.is_some() {
                        return Err(ConfigError::ConflictingEpisodeSort {
                            rule_name: rule.name.clone(),
                        });
                    }

                    for sort in [&rule.episode_sort, &rule.series_sort]
                        .into_iter()
                        .flatten()
                    {
                        for criterion in sort {
                            match criterion.by.as_str() {
                                "date_created"
                                | "date_last_content_added"
                                | "premiere_date"
                                | "episode_number"
                                | "season_number"
                                | "series_name"
                                | "played"
                                | "play_count" => {}
                                invalid => {
                                    return Err(ConfigError::InvalidSortField {
                                        view_name: view.id.clone(),
                                        rule_name: rule.name.clone(),
                                        field: invalid.to_string(),
                                    });
                                }
                            }
                        }
                    }
                } else {
                    for (field, sort) in [
                        ("episode_sort", &rule.episode_sort),
                        ("series_sort", &rule.series_sort),
                    ] {
                        if sort.is_some() {
                            return Err(ConfigError::UnsupportedSeasonSort {
                                rule_name: rule.name.clone(),
                                field,
                            });
                        }
                    }
                }

                if matches!(&rule.rule_type, RuleType::SeasonEpisodes) {
                    for (field, value) in [
                        ("limit", rule.limit),
                        ("limit_series", rule.limit_series),
                        ("limit_per_series", rule.limit_per_series),
                    ] {
                        if value == Some(0) {
                            return Err(ConfigError::InvalidRuleLimit {
                                rule_name: rule.name.clone(),
                                field,
                            });
                        }
                    }
                } else {
                    for (field, value) in [
                        ("limit_series", rule.limit_series),
                        ("limit_per_series", rule.limit_per_series),
                    ] {
                        if value.is_some() {
                            return Err(ConfigError::UnsupportedRuleLimit {
                                rule_name: rule.name.clone(),
                                field,
                            });
                        }
                    }
                }

                if matches!(&rule.rule_type, RuleType::SeasonEpisodes) {
                    let valid = match &rule.seasons {
                        None => true,
                        Some(SeasonSelection::Values(values)) => {
                            !values.is_empty()
                                && values.iter().all(|season| *season > 0)
                                && values
                                    .iter()
                                    .collect::<std::collections::HashSet<_>>()
                                    .len()
                                    == values.len()
                        }
                        Some(SeasonSelection::Expression(expression)) => {
                            let expression = expression.trim();
                            if expression.eq_ignore_ascii_case("all") {
                                true
                            } else if let Some((first, last)) = expression.split_once('-') {
                                match (first.trim().parse::<i32>(), last.trim().parse::<i32>()) {
                                    (Ok(first), Ok(last)) => first > 0 && last >= first,
                                    _ => false,
                                }
                            } else {
                                false
                            }
                        }
                    };

                    if !valid {
                        return Err(ConfigError::InvalidSeasonSelection {
                            rule_name: rule.name.clone(),
                        });
                    }
                }

                if let Some(filter) = &rule.filter {
                    if let Some(pattern) = &filter.title_regex {
                        Regex::new(pattern).map_err(|_| ConfigError::InvalidRegex {
                            rule_name: rule.name.clone(),
                            field: "title_regex",
                            pattern: pattern.clone(),
                        })?;
                    }

                    if let Some(pattern) = &filter.series_regex {
                        Regex::new(pattern).map_err(|_| ConfigError::InvalidRegex {
                            rule_name: rule.name.clone(),
                            field: "series_regex",
                            pattern: pattern.clone(),
                        })?;
                    }
                }
            }
        }
        debug!("  Rules validated.");
        Ok(())
    }

    fn validate_master_path_mappings(master: &MasterConfig) -> Result<(), ConfigError> {
        fn paths_overlap(a: &std::path::Path, b: &std::path::Path) -> bool {
            a == b || a.starts_with(b) || b.starts_with(a)
        }

        for i in 0..master.path_mappings.len() {
            for j in (i + 1)..master.path_mappings.len() {
                let a = &master.path_mappings[i];
                let b = &master.path_mappings[j];

                let jellyfin_a = std::path::Path::new(&a.jellyfin);
                let jellyfin_b = std::path::Path::new(&b.jellyfin);

                if paths_overlap(jellyfin_a, jellyfin_b) {
                    return Err(ConfigError::OverlappingMasterPathMapping {
                        master_id: master.id.clone(),
                        side: "Jellyfin",
                        path: a.jellyfin.clone(),
                        other_path: b.jellyfin.clone(),
                    });
                }

                let local_a = std::path::Path::new(&a.local);
                let local_b = std::path::Path::new(&b.local);

                if paths_overlap(local_a, local_b) {
                    return Err(ConfigError::OverlappingMasterPathMapping {
                        master_id: master.id.clone(),
                        side: "local",
                        path: a.local.clone(),
                        other_path: b.local.clone(),
                    });
                }
            }
        }
        let mut exclusions = std::collections::HashSet::new();

        for excluded in &master.exclude {
            let path_text = excluded.to_string_lossy().into_owned();

            let valid = !excluded.as_os_str().is_empty()
                && excluded
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_)));

            if !valid {
                return Err(ConfigError::InvalidMasterExclusion {
                    master_id: master.id.clone(),
                    path: path_text,
                    reason: "must be a non-empty relative path without '.' or '..' components",
                });
            }

            if !exclusions.insert(excluded) {
                return Err(ConfigError::InvalidMasterExclusion {
                    master_id: master.id.clone(),
                    path: path_text,
                    reason: "duplicate exclusion path",
                });
            }
        }

        Ok(())
    }
}
impl MasterConfig {
    /// Return the common Jellyfin namespace root for all configured mappings.
    ///
    /// A single mapping uses its own root so its contents remain directly
    /// visible at the FUSE root. Multiple mappings use their deepest common
    /// ancestor so each mapping retains its distinct path in the namespace.
    pub fn namespace_root(&self) -> Option<PathBuf> {
        let mut mappings = self.path_mappings.iter();
        let first = mappings.next()?;

        let mut common = PathBuf::from(&first.jellyfin);

        for mapping in mappings {
            let candidate = Path::new(&mapping.jellyfin);

            while !candidate.starts_with(&common) {
                if !common.pop() {
                    return None;
                }
            }
        }

        Some(common)
    }

    /// Whether a mapping-root-relative path is excluded from scanning.
    pub fn is_excluded_path(&self, relative_path: &Path) -> bool {
        self.exclude
            .iter()
            .any(|excluded| relative_path == excluded || relative_path.starts_with(excluded))
    }

    pub fn is_local_media_available(&self) -> bool {
        !self.path_mappings.is_empty()
            && self
                .path_mappings
                .iter()
                .all(|mapping| std::path::Path::new(&mapping.local).is_dir())
    }

    pub fn resolve_local_path_with_mapping(
        &self,
        jellyfin_path: &std::path::Path,
    ) -> Option<(usize, std::path::PathBuf)> {
        self.path_mappings
            .iter()
            .enumerate()
            .find_map(|(mapping_index, mapping)| {
                let root = std::path::Path::new(&mapping.jellyfin);

                jellyfin_path.strip_prefix(root).ok().map(|relative| {
                    (
                        mapping_index,
                        std::path::Path::new(&mapping.local).join(relative),
                    )
                })
            })
    }

    pub fn resolve_local_path(
        &self,
        jellyfin_path: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        self.resolve_local_path_with_mapping(jellyfin_path)
            .map(|(_, path)| path)
    }

    /// Converts a local storage path into its Jellyfin namespace path.
    pub fn resolve_jellyfin_path(
        &self,
        local_path: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        self.path_mappings.iter().find_map(|mapping| {
            let local_root = std::path::Path::new(&mapping.local);

            local_path
                .strip_prefix(local_root)
                .ok()
                .map(|relative| std::path::Path::new(&mapping.jellyfin).join(relative))
        })
    }

    pub fn relative_path(&self, jellyfin_path: &std::path::Path) -> Option<std::path::PathBuf> {
        self.path_mappings.iter().find_map(|mapping| {
            let root = std::path::Path::new(&mapping.jellyfin);

            jellyfin_path
                .strip_prefix(root)
                .ok()
                .map(std::path::Path::to_path_buf)
        })
    }

    /// Converts a full Jellyfin namespace path into a cache-relative path.
    /// Preserves the mapping root to prevent collisions between mappings.
    pub fn cache_relative_path(
        &self,
        jellyfin_path: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        if !jellyfin_path.is_absolute() {
            return None;
        }

        let mut relative = std::path::PathBuf::new();

        for component in jellyfin_path.components() {
            match component {
                std::path::Component::RootDir => {}
                std::path::Component::Normal(part) => relative.push(part),
                _ => return None,
            }
        }

        if relative.as_os_str().is_empty() {
            return None;
        }

        Some(relative)
    }

    pub fn resolve_local_relative_path(
        &self,
        mapping_index: usize,
        relative_path: &std::path::Path,
    ) -> Option<std::path::PathBuf> {
        let mapping = self.path_mappings.get(mapping_index)?;

        Some(std::path::Path::new(&mapping.local).join(relative_path))
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn refresh_section_is_optional_and_uses_defaults() {
        let yaml = r#"
masters: []
caches: []
views: []
"#;

        let config: super::Config = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.refresh.interval, "0");
        assert_eq!(config.refresh.lockout, "20m");
        assert_eq!(config.refresh.read_delay, "20m");
        assert_eq!(config.refresh.read_completion_threshold, "1MiB");
        assert!(!config.refresh.read_trigger_enabled());
        assert_eq!(config.refresh.playback_episode_refresh_threshold, 0);
    }

    use super::{
        AccessPolicy, AccessPreset, AccessUsers, ActivationTrigger, Config, ConfigError,
        DeactivationTrigger, JellyfinConfig,
    };
    use crate::config::MasterConfig;
    use std::path::{Path, PathBuf};

    #[test]
    fn jellyfin_config_debug_redacts_api_key() {
        let secret = "distinctive-secret-api-key";
        let config = JellyfinConfig {
            url: "http://127.0.0.1:8096".to_string(),
            api_key: secret.to_string(),
            user_id: "test-user".to_string(),
            request_timeout: Some("30s".to_string()),
        };

        let debug = format!("{config:?}");

        assert!(debug.contains("JellyfinConfig"));
        assert!(debug.contains("http://127.0.0.1:8096"));
        assert!(debug.contains("test-user"));
        assert!(debug.contains("30s"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(secret));
    }

    #[test]
    fn config_sample_yaml_deserializes() {
        let yaml = include_str!("../config.full.sample.yaml");
        let config: Config =
            serde_yaml::from_str(yaml).expect("config.full.sample.yaml should deserialize");

        config
            .validate_with_mount_checks(false)
            .expect("config.full.sample.yaml should pass configuration validation");
    }

    #[test]
    fn basic_config_sample_yaml_deserializes() {
        let yaml = include_str!("../config.basic.sample.yaml");
        let config: Config =
            serde_yaml::from_str(yaml).expect("config.basic.sample.yaml should deserialize");

        config
            .validate_with_mount_checks(false)
            .expect("config.basic.sample.yaml should pass configuration validation");
    }

    #[test]
    fn configured_cache_path_must_be_absolute() {
        let yaml = r#"
masters: []
caches:
  - id: cache_main
    path: ./cache
views: []
refresh:
  interval: 1h
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::InvalidConfiguredPath {
                object,
                field: "path",
                ..
            }) if object == "cache 'cache_main'"
        ));
    }

    #[test]
    fn configured_view_playback_gate_rejects_zero_max_pending() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
caches:
  - id: cache_main
    path: /tmp/cache-main
views:
  - id: test_view
    mount: /tmp/view
    master: test_master
    cache: cache_main
    playback_gate:
      max_pending: 0
    rules: []
refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::InvalidPlaybackGateMaxPending { view_id })
                if view_id == "test_view"
        ));
    }

    #[test]
    fn configured_view_mount_must_be_absolute() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
caches:
  - id: cache_main
    path: /tmp/cache-main
views:
  - id: test_view
    mount: ./view
    master: test_master
    cache: cache_main
    rules: []
refresh:
  interval: 1h
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::InvalidConfiguredPath {
                object,
                field: "mount",
                ..
            }) if object == "view 'test_view'"
        ));
    }

    #[test]
    fn configured_reflection_mount_must_be_absolute() {
        let yaml = reflection_config_yaml("/mnt/media", "[]")
            .replace("mount: /mnt/reflection", "mount: ./reflection");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::InvalidConfiguredPath {
                object,
                field: "mount",
                ..
            }) if object == "reflection 'jellyfin_media'"
        ));
    }

    #[test]
    fn enabled_snapshot_path_must_be_absolute_but_disabled_default_is_valid() {
        let relative_path_yaml = r#"
masters: []
caches: []
views: []
refresh:
  interval: 1h
library_snapshots:
  enabled: true
  path: ./snapshots
  refresh_interval: 6h
"#;
        let config: Config = serde_yaml::from_str(relative_path_yaml).unwrap();
        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::InvalidConfiguredPath {
                object,
                field: "path",
                ..
            }) if object == "library_snapshots"
        ));

        let disabled_yaml = r#"
masters: []
caches: []
views: []
refresh:
  interval: 1h
"#;
        let config: Config = serde_yaml::from_str(disabled_yaml).unwrap();
        assert_eq!(config.library_snapshots.path, "./snapshots");
        assert!(config.validate_with_mount_checks(false).is_ok());
    }

    fn validate_test_jellyfin_settings(
        url: &str,
        api_key: &str,
        user_id: &str,
    ) -> Result<(), ConfigError> {
        let yaml = format!(
            r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "{url}"
      api_key: "{api_key}"
      user_id: "{user_id}"
caches: []
views: []
refresh:
  interval: 1h
"#
        );
        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        config.validate_with_mount_checks(false)
    }

    #[test]
    fn jellyfin_url_requires_valid_http_or_https_url_with_host() {
        for url in ["not-a-url", "ftp://example.com", "http://["] {
            let error = validate_test_jellyfin_settings(url, "test-key", "test-user")
                .expect_err("invalid Jellyfin URL should be rejected");
            assert!(
                matches!(
                    &error,
                    ConfigError::InvalidJellyfinConfig { field: "url", .. }
                ),
                "unexpected error for URL {url:?}: {error:?}"
            );
        }

        assert!(
            validate_test_jellyfin_settings(
                "https://jellyfin.example.com:8920",
                "test-key",
                "test-user"
            )
            .is_ok()
        );
    }

    #[test]
    fn jellyfin_api_key_and_user_id_must_not_be_blank() {
        for (api_key, user_id, expected_field) in [
            ("", "test-user", "api_key"),
            ("   ", "test-user", "api_key"),
            ("test-key", "", "user_id"),
            ("test-key", "  ", "user_id"),
        ] {
            let error = validate_test_jellyfin_settings("http://127.0.0.1:8096", api_key, user_id)
                .expect_err("blank Jellyfin credentials should be rejected");

            assert!(matches!(
                error,
                ConfigError::InvalidJellyfinConfig { field, .. } if field == expected_field
            ));
            if !api_key.is_empty() {
                assert!(!error.to_string().contains(api_key));
            }
        }
    }

    #[test]
    fn metrics_cache_stats_ttl_defaults_to_five_seconds() {
        let config = super::MetricsConfig::default();
        assert_eq!(config.cache_stats_ttl, "5s");
        assert_eq!(
            config.cache_stats_ttl_duration().unwrap(),
            std::time::Duration::from_secs(5)
        );
    }

    #[test]
    fn metrics_cache_stats_ttl_accepts_custom_duration() {
        let config = super::MetricsConfig {
            cache_stats_ttl: "250ms".to_string(),
            token_file: None,
        };
        assert_eq!(
            config.cache_stats_ttl_duration().unwrap(),
            std::time::Duration::from_millis(250)
        );
    }

    #[test]
    fn metrics_cache_stats_ttl_rejects_zero_and_invalid_values() {
        for value in ["0", "0s", "invalid"] {
            let config = super::MetricsConfig {
                cache_stats_ttl: value.to_string(),
                token_file: None,
            };
            assert!(
                config.cache_stats_ttl_duration().is_err(),
                "expected {value:?} to be rejected"
            );
        }
    }

    fn config_with_views(views: &str) -> Config {
        let yaml = format!(
            r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []
  - id: other_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8097"
      api_key: "test"
      user_id: "other-user"
    path_mappings: []

caches:
  - id: cache_main
    path: /tmp/cache-main

views:
{views}

refresh:
  interval: 1h
"#
        );

        serde_yaml::from_str(&yaml).unwrap()
    }

    fn season_rule_config_yaml(seasons: &str) -> String {
        let season_line = if seasons.is_empty() {
            String::new()
        } else {
            format!("        seasons: {seasons}\n")
        };

        format!(
            r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test"
    path_mappings:
      - jellyfin: /media
        local: /mnt/media
caches:
  - id: test_cache
    path: /mnt/cache
views:
  - id: test_view
    mount: /tmp
    master: test_master
    cache: test_cache
    rules:
      - name: season-test
        type: season_episodes
        priority: 0
{season_line}refresh:
  interval: 60s
"#
        )
    }

    fn validate_season_rule_config(seasons: &str) -> Result<(), ConfigError> {
        let yaml = season_rule_config_yaml(seasons);
        let config: Config =
            serde_yaml::from_str(&yaml).expect("season rule YAML should deserialize");
        config.validate_with_mount_checks(false)
    }

    fn validate_rule_with_extra(rule_type: &str, extra: &str) -> Result<(), ConfigError> {
        let yaml = format!(
            r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test"
    path_mappings:
      - jellyfin: /media
        local: /mnt/media
caches:
  - id: test_cache
    path: /mnt/cache
views:
  - id: test_view
    mount: /tmp
    master: test_master
    cache: test_cache
    rules:
      - name: limit-test
        type: {rule_type}
        priority: 0
{extra}refresh:
  interval: 60s
"#
        );
        let config: Config = serde_yaml::from_str(&yaml).expect("rule YAML should deserialize");
        config.validate_with_mount_checks(false)
    }

    #[test]
    fn season_episodes_accepts_series_and_per_series_limits() {
        let result = validate_rule_with_extra(
            "season_episodes",
            "        limit: 20\n        limit_series: 5\n        limit_per_series: 4\n",
        );
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn season_episodes_rejects_zero_limits() {
        for field in ["limit", "limit_series", "limit_per_series"] {
            let result =
                validate_rule_with_extra("season_episodes", &format!("        {field}: 0\n"));
            assert!(
                matches!(result, Err(ConfigError::InvalidRuleLimit { field: f, .. }) if f == field),
                "expected InvalidRuleLimit for {field}, got {result:?}"
            );
        }
    }

    #[test]
    fn series_limits_are_rejected_on_other_rule_types() {
        for field in ["limit_series", "limit_per_series"] {
            let result =
                validate_rule_with_extra("recently_added", &format!("        {field}: 3\n"));
            assert!(
                matches!(result, Err(ConfigError::UnsupportedRuleLimit { field: f, .. }) if f == field),
                "expected UnsupportedRuleLimit for {field}, got {result:?}"
            );
        }
    }

    #[test]
    fn episode_window_accepts_zero_behind_and_ahead() {
        let result =
            validate_rule_with_extra("episode_window", "        behind: 0\n        ahead: 0\n");

        assert!(
            result.is_ok(),
            "expected zero/zero episode window to be valid: {result:?}"
        );
    }

    #[test]
    fn season_selection_config_accepts_default_and_supported_formats() {
        for seasons in ["", "all", "\"1-5\"", "[1, 3, 5]"] {
            let result = validate_season_rule_config(seasons);
            assert!(
                result.is_ok(),
                "expected valid seasons '{seasons}': {result:?}"
            );
        }
    }

    #[test]
    fn season_selection_config_rejects_invalid_lists_and_ranges() {
        for seasons in [
            "[]", "[0]", "[-1]", "[1, 1]", "\"0-5\"", "\"5-1\"", "\"1-\"", "\"-1-5\"", "\"1,3\"",
            "\"none\"",
        ] {
            let result = validate_season_rule_config(seasons);
            assert!(
                matches!(result, Err(ConfigError::InvalidSeasonSelection { .. })),
                "expected InvalidSeasonSelection for {seasons}, got {result:?}"
            );
        }
    }

    #[test]
    fn reconciliation_deletion_limit_deserializes_supported_values() {
        use super::ReconciliationDeletionLimit as Limit;

        assert_eq!(Limit::default(), Limit::Percentage(50));
        assert_eq!(
            serde_yaml::from_str::<Limit>("0").unwrap(),
            Limit::Percentage(0)
        );
        assert_eq!(
            serde_yaml::from_str::<Limit>("50").unwrap(),
            Limit::Percentage(50)
        );
        assert_eq!(
            serde_yaml::from_str::<Limit>("100").unwrap(),
            Limit::Percentage(100)
        );
        assert_eq!(
            serde_yaml::from_str::<Limit>("\"disabled\"").unwrap(),
            Limit::Disabled
        );

        for invalid in ["-1", "101", "\"Disabled\"", "\"none\"", "true", "1.5"] {
            assert!(
                serde_yaml::from_str::<Limit>(invalid).is_err(),
                "expected invalid limit to be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn cross_view_cache_sharing_defaults_to_disabled_and_parses() {
        let yaml_without_setting = r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s
"#;

        let config: Config = serde_yaml::from_str(yaml_without_setting).unwrap();
        assert!(!config.share_cached_files_across_views);

        let yaml_with_setting = r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s
share_cached_files_across_views: true
"#;

        let config: Config = serde_yaml::from_str(yaml_with_setting).unwrap();
        assert!(config.share_cached_files_across_views);
    }

    #[test]
    fn namespace_mode_defaults_to_policy() {
        assert_eq!(
            super::NamespaceMode::default(),
            super::NamespaceMode::Policy
        );
    }

    #[test]
    fn view_namespace_defaults_to_policy_and_parses_all_master() {
        let default_yaml = r#"
id: test_view
mount: /tmp/view
master: test_master
cache: test_cache
rules: []
"#;
        let default_view: super::ViewConfig = serde_yaml::from_str(default_yaml).unwrap();
        assert_eq!(default_view.namespace, super::NamespaceMode::Policy);

        let all_master_yaml = r#"
id: test_view
mount: /tmp/view
master: test_master
cache: test_cache
namespace: all_master
rules: []
"#;
        let all_master_view: super::ViewConfig = serde_yaml::from_str(all_master_yaml).unwrap();
        assert_eq!(all_master_view.namespace, super::NamespaceMode::AllMaster);
    }

    #[test]
    fn view_uid_gid_default_and_custom_values() {
        let defaults_yaml = r#"
id: test_view
mount: /tmp/view
master: test_master
cache: test_cache
rules: []
"#;

        let view: super::ViewConfig =
            serde_yaml::from_str(defaults_yaml).expect("default ownership should deserialize");
        assert_eq!(view.uid, 1000);
        assert_eq!(view.gid, 1000);

        let custom_yaml = r#"
id: test_view
mount: /tmp/view
master: test_master
cache: test_cache
uid: 999
gid: 986
rules: []
"#;

        let view: super::ViewConfig =
            serde_yaml::from_str(custom_yaml).expect("custom ownership should deserialize");
        assert_eq!(view.uid, 999);
        assert_eq!(view.gid, 986);

        let uid_only_yaml = r#"
id: test_view
mount: /tmp/view
master: test_master
cache: test_cache
uid: 1234
rules: []
"#;

        let view: super::ViewConfig =
            serde_yaml::from_str(uid_only_yaml).expect("uid-only configuration should deserialize");
        assert_eq!(view.uid, 1234);
        assert_eq!(view.gid, 1000);

        let gid_only_yaml = r#"
id: test_view
mount: /tmp/view
master: test_master
cache: test_cache
gid: 2345
rules: []
"#;

        let view: super::ViewConfig =
            serde_yaml::from_str(gid_only_yaml).expect("gid-only configuration should deserialize");
        assert_eq!(view.uid, 1000);
        assert_eq!(view.gid, 2345);
    }

    #[test]
    fn library_snapshot_config_rejects_invalid_refresh_interval() {
        let yaml = r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s

library_snapshots:
  enabled: true
  path: "/tmp/test-snapshots"
  refresh_interval: "not-a-duration"
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        let error = config.validate().unwrap_err();

        match error {
            super::ConfigError::InvalidRefreshDuration { field, value, .. } => {
                assert_eq!(field, "library_snapshots.refresh_interval");
                assert_eq!(value, "not-a-duration");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn library_snapshot_config_defaults_and_parses() {
        let yaml = r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s

library_snapshots:
  enabled: true
  path: "/tmp/test-snapshots"
  refresh_interval: "2h"
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        assert!(config.library_snapshots.enabled);
        assert_eq!(config.library_snapshots.path, "/tmp/test-snapshots");
        assert_eq!(config.library_snapshots.refresh_interval, "2h");

        let duration = config
            .library_snapshots
            .refresh_interval_duration()
            .unwrap();

        assert_eq!(duration, std::time::Duration::from_secs(2 * 60 * 60));

        let yaml_without_snapshots = r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s
"#;

        let config: Config = serde_yaml::from_str(yaml_without_snapshots).unwrap();

        assert!(!config.library_snapshots.enabled);
        assert_eq!(config.library_snapshots.path, "./snapshots");
        assert_eq!(config.library_snapshots.refresh_interval, "6h");
    }

    #[test]
    fn sort_rejects_invalid_field() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: test_cache
    path: /tmp/test-cache

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: test_cache
    rules:
      - name: test_rule
        type: recently_added
        priority: 1
        sort:
          - by: not_a_sort_field
            direction: ascending

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        let error = config.validate().unwrap_err();

        match error {
            super::ConfigError::InvalidSortField {
                view_name,
                rule_name,
                field,
            } => {
                assert_eq!(view_name, "test_view");
                assert_eq!(rule_name, "test_rule");
                assert_eq!(field, "not_a_sort_field");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn sort_accepts_multiple_valid_criteria() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: test_cache
    path: /tmp/test-cache

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: test_cache
    rules:
      - name: test_rule
        type: recently_added
        priority: 1
        sort:
          - by: series_name
            direction: ascending
          - by: season_number
            direction: ascending
          - by: episode_number
            direction: ascending

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        config.validate().unwrap();

        let sort = config.views[0].rules[0].sort.as_ref().unwrap();

        assert_eq!(sort.len(), 3);
        assert_eq!(sort[0].by, "series_name");
        assert_eq!(sort[0].direction, super::SortDirection::Ascending);
        assert_eq!(sort[1].by, "season_number");
        assert_eq!(sort[1].direction, super::SortDirection::Ascending);
        assert_eq!(sort[2].by, "episode_number");
        assert_eq!(sort[2].direction, super::SortDirection::Ascending);
    }

    #[test]
    fn cache_relative_path_preserves_jellyfin_namespace() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![
                crate::config::PathMapping {
                    jellyfin: "/media/tv".to_string(),
                    local: "/mnt/disk1/tv".to_string(),
                },
                crate::config::PathMapping {
                    jellyfin: "/media/movies".to_string(),
                    local: "/mnt/disk2/movies".to_string(),
                },
            ],
        };

        let tv = master
            .cache_relative_path(std::path::Path::new("/media/tv/Season 1/Episode 1.mkv"))
            .unwrap();

        let movie = master
            .cache_relative_path(std::path::Path::new("/media/movies/Season 1/Episode 1.mkv"))
            .unwrap();

        assert_eq!(
            tv,
            std::path::PathBuf::from("media/tv/Season 1/Episode 1.mkv")
        );
        assert_eq!(
            movie,
            std::path::PathBuf::from("media/movies/Season 1/Episode 1.mkv")
        );
        assert_ne!(tv, movie);
    }

    #[test]
    fn cache_relative_path_rejects_unsafe_paths() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![],
        };

        assert!(
            master
                .cache_relative_path(std::path::Path::new("media/tv/Episode.mkv"))
                .is_none()
        );

        assert!(
            master
                .cache_relative_path(std::path::Path::new("/media/../outside.mkv"))
                .is_none()
        );

        assert!(
            master
                .cache_relative_path(std::path::Path::new("/"))
                .is_none()
        );
    }

    #[test]
    fn resolve_local_path_uses_matching_mapping() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![
                crate::config::PathMapping {
                    jellyfin: "/media/tv".to_string(),
                    local: "/mnt/disk1/tv".to_string(),
                },
                crate::config::PathMapping {
                    jellyfin: "/media/movies".to_string(),
                    local: "/mnt/disk2/movies".to_string(),
                },
            ],
        };

        let jellyfin_path = std::path::Path::new("/media/movies/Season 1/Episode 1.mkv");

        let (mapping_index, local_path) = master
            .resolve_local_path_with_mapping(jellyfin_path)
            .expect("path should match mapping");

        assert_eq!(mapping_index, 1);
        assert_eq!(
            local_path,
            std::path::PathBuf::from("/mnt/disk2/movies/Season 1/Episode 1.mkv")
        );

        assert_eq!(
            master.resolve_local_relative_path(
                mapping_index,
                std::path::Path::new("Season 1/Episode 1.mkv"),
            ),
            Some(std::path::PathBuf::from(
                "/mnt/disk2/movies/Season 1/Episode 1.mkv"
            ))
        );
    }

    #[test]
    fn cache_tiers_default_to_primary_cache() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_main
    path: /tmp/cache-main

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_main
    rules: []

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.validate().unwrap();

        assert_eq!(
            config.effective_cache_tier_ids(&config.views[0]),
            vec!["cache_main"]
        );
    }

    #[test]
    fn cache_tiers_preserve_explicit_order() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_ssd
    path: /tmp/cache-ssd
  - id: cache_hdd
    path: /tmp/cache-hdd

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_ssd
    cache_tiers:
      - cache_ssd
      - cache_hdd
    rules: []

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.validate().unwrap();

        assert_eq!(
            config.effective_cache_tier_ids(&config.views[0]),
            vec!["cache_ssd", "cache_hdd"]
        );
    }

    #[test]
    fn cache_order_is_global_priority_filtered_by_view_membership() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_ssd
    path: /tmp/cache-ssd
  - id: cache_usb
    path: /tmp/cache-usb
  - id: cache_hdd
    path: /tmp/cache-hdd

cache_order: [cache_hdd, cache_usb, cache_ssd]

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_ssd
    cache_tiers: [cache_ssd, cache_usb]
    rules: []

refresh:
  interval: 1h
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.effective_cache_tier_ids(&config.views[0]),
            vec!["cache_usb", "cache_ssd"]
        );
    }

    #[test]
    fn cache_order_defaults_to_cache_declaration_order_filtered_by_membership() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_ssd
    path: /tmp/cache-ssd
  - id: cache_usb
    path: /tmp/cache-usb
  - id: cache_hdd
    path: /tmp/cache-hdd

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_ssd
    cache_tiers: [cache_hdd, cache_ssd]
    rules: []

refresh:
  interval: 1h
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.validate().unwrap();
        assert_eq!(
            config.effective_cache_tier_ids(&config.views[0]),
            vec!["cache_ssd", "cache_hdd"]
        );
    }

    #[test]
    fn cache_order_must_list_every_cache_exactly_once() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_ssd
    path: /tmp/cache-ssd
  - id: cache_usb
    path: /tmp/cache-usb

cache_order: [cache_ssd]

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_ssd
    rules: []

refresh:
  interval: 1h
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(matches!(
            config.validate(),
            Err(super::ConfigError::MissingCacheOrderEntry { cache_id }) if cache_id == "cache_usb"
        ));
    }

    #[test]
    fn cache_tiers_reject_unknown_cache() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_main
    path: /tmp/cache-main

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_main
    cache_tiers:
      - cache_missing
    rules: []

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        match config.validate().unwrap_err() {
            super::ConfigError::UnknownCacheTier {
                view_name,
                cache_id,
            } => {
                assert_eq!(view_name, "test_view");
                assert_eq!(cache_id, "cache_missing");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn selection_inheritance_combines_rules_and_tightens_limits() {
        let config = config_with_views(
            r#"
  - id: root
    mount: /tmp/view-root
    master: test_master
    cache: cache_main
    limits:
      maximum_size: "100GiB"
      maximum_file_size: "20GiB"
      limit: 50
    rules:
      - name: root_rule
        type: pinned
        priority: 10
        ids: ["root-item"]

  - id: middle
    mount: /tmp/view-middle
    master: test_master
    cache: cache_main
    selection_from: root
    limits:
      maximum_size: "80GiB"
      maximum_file_size: "30GiB"
      limit: 40
    rules:
      - name: middle_rule
        type: pinned
        priority: 20
        ids: ["middle-item"]

  - id: child
    mount: /tmp/view-child
    master: test_master
    cache: cache_main
    selection_from: middle
    limits:
      maximum_size: "90GiB"
      maximum_file_size: "10GiB"
      limit: 30
    rules:
      - name: child_rule
        type: pinned
        priority: 30
        ids: ["child-item"]
"#,
        );

        config.validate().unwrap();

        let (rules, limits) = config
            .effective_selection_policy(config.view("child").unwrap())
            .unwrap();

        assert_eq!(
            rules
                .iter()
                .map(|rule| rule.name.as_str())
                .collect::<Vec<_>>(),
            vec!["root_rule", "middle_rule", "child_rule"]
        );

        let limits = limits.unwrap();
        assert_eq!(limits.maximum_size, Some(80 * 1024u64.pow(3)));
        assert_eq!(limits.maximum_file_size, Some(10 * 1024u64.pow(3)));
        assert_eq!(limits.limit, Some(30));
    }

    #[test]
    fn selection_without_source_keeps_own_policy_only() {
        let config = config_with_views(
            r#"
  - id: independent
    mount: /tmp/view-independent
    master: test_master
    cache: cache_main
    limits:
      maximum_size: "40GiB"
      limit: 12
    rules:
      - name: own_rule
        type: pinned
        priority: 10
        ids: ["own-item"]
"#,
        );

        config.validate().unwrap();

        let (rules, limits) = config
            .effective_selection_policy(config.view("independent").unwrap())
            .unwrap();

        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "own_rule");

        let limits = limits.unwrap();
        assert_eq!(limits.maximum_size, Some(40 * 1024u64.pow(3)));
        assert_eq!(limits.limit, Some(12));
        assert_eq!(limits.maximum_file_size, None);
    }

    #[test]
    fn selection_from_rejects_cross_master_inheritance() {
        let config = config_with_views(
            r#"
  - id: source
    mount: /tmp/view-source
    master: test_master
    cache: cache_main
    rules: []

  - id: child
    mount: /tmp/view-cross-master
    master: other_master
    cache: cache_main
    selection_from: source
    rules: []
"#,
        );

        match config.validate().unwrap_err() {
            ConfigError::SelectionSourceMasterMismatch {
                view_name,
                source_view_id,
                view_master_id,
                source_master_id,
            } => {
                assert_eq!(view_name, "child");
                assert_eq!(source_view_id, "source");
                assert_eq!(view_master_id, "other_master");
                assert_eq!(source_master_id, "test_master");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn selection_from_rejects_self_cycle() {
        let config = config_with_views(
            r#"
  - id: self
    mount: /tmp/view-self
    master: test_master
    cache: cache_main
    selection_from: self
    rules: []
"#,
        );

        match config.validate().unwrap_err() {
            ConfigError::SelectionSourceCycle { view_name } => {
                assert_eq!(view_name, "self");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn selection_from_rejects_multi_view_cycle() {
        let config = config_with_views(
            r#"
  - id: view_a
    mount: /tmp/view-a
    master: test_master
    cache: cache_main
    selection_from: view_b
    rules: []

  - id: view_b
    mount: /tmp/view-b
    master: test_master
    cache: cache_main
    selection_from: view_a
    rules: []
"#,
        );

        match config.validate().unwrap_err() {
            ConfigError::SelectionSourceCycle { view_name } => {
                assert_eq!(view_name, "view_a");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn selection_from_rejects_unknown_view() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_main
    path: /tmp/cache-main

views:
  - id: test_view
    mount: /tmp/test-view
    master: test_master
    cache: cache_main
    selection_from: missing_view
    rules: []

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();

        match config.validate().unwrap_err() {
            super::ConfigError::UnknownSelectionSource {
                view_name,
                source_view_id,
            } => {
                assert_eq!(view_name, "test_view");
                assert_eq!(source_view_id, "missing_view");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn views_for_cache_includes_secondary_tiers() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test-user"
    path_mappings: []

caches:
  - id: cache_ssd
    path: /tmp/cache-ssd
  - id: cache_hdd
    path: /tmp/cache-hdd

views:
  - id: view_main
    mount: /tmp/view-main
    master: test_master
    cache: cache_ssd
    cache_tiers: [cache_ssd, cache_hdd]
    rules: []
  - id: view_mobile
    mount: /tmp/view-mobile
    master: test_master
    cache: cache_ssd
    rules: []

refresh:
  interval: 1h
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();
        config.validate().unwrap();

        let hdd_views = config.views_for_cache("cache_hdd");
        assert_eq!(hdd_views.len(), 1);
        assert_eq!(hdd_views[0].id, "view_main");

        let ssd_views = config.views_for_cache("cache_ssd");
        assert_eq!(ssd_views.len(), 2);
    }

    #[test]
    fn refresh_read_trigger_defaults_to_disabled() {
        let refresh: super::RefreshConfig =
            serde_yaml::from_str("interval: 0\nlockout: 10m\n").unwrap();
        assert!(!refresh.read_trigger_enabled());
    }

    #[test]
    fn refresh_read_trigger_can_be_enabled_in_yaml() {
        let refresh: super::RefreshConfig =
            serde_yaml::from_str("read_trigger: enabled\ninterval: 0\nlockout: 10m\n").unwrap();
        assert!(refresh.read_trigger_enabled());
    }

    #[test]
    fn playback_episode_refresh_threshold_defaults_to_disabled() {
        let refresh: super::RefreshConfig =
            serde_yaml::from_str("interval: 0\nlockout: 10m\n").unwrap();
        assert_eq!(refresh.playback_episode_refresh_threshold, 0);
    }

    #[test]
    fn playback_episode_refresh_threshold_accepts_yaml_integer() {
        let refresh: super::RefreshConfig = serde_yaml::from_str(
            "interval: 0\nlockout: 10m\nplayback_episode_refresh_threshold: 3\n",
        )
        .unwrap();
        assert_eq!(refresh.playback_episode_refresh_threshold, 3);
    }

    #[test]
    fn playback_episode_refresh_threshold_rejects_string_and_negative_values() {
        for yaml in [
            "interval: 0\nlockout: 10m\nplayback_episode_refresh_threshold: \"3\"\n",
            "interval: 0\nlockout: 10m\nplayback_episode_refresh_threshold: -1\n",
        ] {
            assert!(
                serde_yaml::from_str::<super::RefreshConfig>(yaml).is_err(),
                "unexpectedly accepted YAML: {yaml}"
            );
        }
    }

    #[test]
    fn episode_refresh_threshold_activation_warns_only_without_positive_threshold() {
        let mut availability = super::MasterAvailabilityConfig::default();
        availability
            .activation
            .push(super::ActivationTrigger::EpisodeRefreshThreshold);

        assert!(super::episode_refresh_threshold_trigger_is_inactive(
            0,
            &availability
        ));
        assert!(!super::episode_refresh_threshold_trigger_is_inactive(
            1,
            &availability
        ));

        availability.activation.clear();
        assert!(!super::episode_refresh_threshold_trigger_is_inactive(
            0,
            &availability
        ));
    }

    fn master_with_mappings(mappings: &[(&str, &str)]) -> MasterConfig {
        let path_mappings = mappings
            .iter()
            .map(|(jellyfin, local)| {
                format!("  - jellyfin: {:?}\n    local: {:?}", jellyfin, local)
            })
            .collect::<Vec<_>>()
            .join("\n");

        let yaml = format!(
            "id: test_master\n\
             type: jellyfin\n\
             jellyfin:\n\
             \x20 url: http://127.0.0.1:8096\n\
             \x20 api_key: test\n\
             \x20 user_id: test\n\
             path_mappings:\n{path_mappings}\n"
        );

        serde_yaml::from_str(&yaml).expect("test master config should deserialize")
    }

    #[test]
    fn master_path_mappings_reject_identical_jellyfin_roots() {
        let master = master_with_mappings(&[("/media/tv", "/mnt/tv1"), ("/media/tv", "/mnt/tv2")]);

        assert!(Config::validate_master_path_mappings(&master).is_err());
    }

    #[test]
    fn master_path_mappings_reject_nested_jellyfin_roots() {
        let master = master_with_mappings(&[("/media", "/mnt/media"), ("/media/tv", "/mnt/tv")]);

        assert!(Config::validate_master_path_mappings(&master).is_err());
    }

    #[test]
    fn master_path_mappings_reject_identical_local_roots() {
        let master =
            master_with_mappings(&[("/media/tv", "/mnt/media"), ("/media/movies", "/mnt/media")]);

        assert!(Config::validate_master_path_mappings(&master).is_err());
    }

    #[test]
    fn master_path_mappings_reject_nested_local_roots() {
        let master = master_with_mappings(&[
            ("/media/tv", "/mnt/media"),
            ("/media/movies", "/mnt/media/movies"),
        ]);

        assert!(Config::validate_master_path_mappings(&master).is_err());
    }

    #[test]
    fn master_path_mappings_accept_component_prefix_lookalikes() {
        let master =
            master_with_mappings(&[("/media/tv", "/mnt/tv"), ("/media/tv-old", "/mnt/tv-old")]);

        assert!(Config::validate_master_path_mappings(&master).is_ok());
    }

    #[test]
    fn master_path_mappings_accept_disjoint_roots() {
        let master =
            master_with_mappings(&[("/media/tv", "/mnt/tv"), ("/media/movies", "/mnt/movies")]);

        assert!(Config::validate_master_path_mappings(&master).is_ok());
    }

    #[test]
    fn master_exclusions_match_exact_paths_and_descendants_only() {
        let mut master = master_with_mappings(&[("/media", "/mnt/media")]);
        master.exclude = vec![PathBuf::from("lost+found")];

        assert!(master.is_excluded_path(Path::new("lost+found")));
        assert!(master.is_excluded_path(Path::new("lost+found/recovered")));
        assert!(master.is_excluded_path(Path::new("lost+found/recovered/file.mkv")));

        assert!(!master.is_excluded_path(Path::new("lost+found-media")));
        assert!(!master.is_excluded_path(Path::new("movies/lost+found")));
        assert!(!master.is_excluded_path(Path::new("movies")));
    }

    #[test]
    fn master_exclusions_reject_invalid_paths() {
        let invalid_paths = [
            PathBuf::from(""),
            PathBuf::from("/absolute/path"),
            PathBuf::from("../outside"),
            PathBuf::from("inside/../outside"),
            PathBuf::from("./relative"),
            PathBuf::from("."),
        ];

        for path in invalid_paths {
            let mut master = master_with_mappings(&[("/media", "/mnt/media")]);
            master.exclude = vec![path];

            assert!(
                Config::validate_master_path_mappings(&master).is_err(),
                "expected exclusion path '{}' to be rejected",
                master.exclude[0].display()
            );
        }
    }

    #[test]
    fn master_exclusions_reject_duplicates() {
        let mut master = master_with_mappings(&[("/media", "/mnt/media")]);
        master.exclude = vec![PathBuf::from("lost+found"), PathBuf::from("lost+found")];

        assert!(Config::validate_master_path_mappings(&master).is_err());
    }

    #[test]
    fn master_exclusions_accept_valid_relative_paths() {
        let mut master = master_with_mappings(&[("/media", "/mnt/media")]);
        master.exclude = vec![
            PathBuf::from("lost+found"),
            PathBuf::from("System Volume Information"),
            PathBuf::from("metadata/cache"),
        ];

        assert!(Config::validate_master_path_mappings(&master).is_ok());
    }

    fn reflection_config_yaml(root: &str, subpaths: &str) -> String {
        format!(
            r#"
masters:
  - id: jellyfin_main
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test"
    path_mappings:
      - jellyfin: /media
        local: /mnt/media
caches: []
views: []
reflections:
  - id: jellyfin_media
    mount: /mnt/reflection
    master: jellyfin_main
    root: "{root}"
    subpaths: {subpaths}
refresh:
  interval: 60s
"#
        )
    }

    #[test]
    fn reflection_accepts_absolute_root_and_empty_subpaths() {
        let yaml = reflection_config_yaml("/mnt/media", "[]");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();

        assert!(config.validate_with_mount_checks(false).is_ok());
    }

    #[test]
    fn reflection_accepts_nested_relative_subpaths() {
        let yaml = reflection_config_yaml("/mnt/media", "[Movies, TV/Series]");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();

        assert!(config.validate_with_mount_checks(false).is_ok());
    }

    #[test]
    fn reflection_rejects_relative_root() {
        let yaml = reflection_config_yaml("media", "[]");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();

        assert!(config.validate_with_mount_checks(false).is_err());
    }

    #[test]
    fn reflection_rejects_parent_traversal_subpath() {
        let yaml = reflection_config_yaml("/mnt/media", "[Movies/../TV]");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();

        assert!(config.validate_with_mount_checks(false).is_err());
    }

    #[test]
    fn reflection_rejects_absolute_subpath() {
        let yaml = reflection_config_yaml("/mnt/media", "[/etc]");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();

        assert!(config.validate_with_mount_checks(false).is_err());
    }

    #[test]
    fn reflection_rejects_duplicate_subpaths() {
        let yaml = reflection_config_yaml("/mnt/media", "[Movies, Movies]");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();

        assert!(config.validate_with_mount_checks(false).is_err());
    }

    #[test]
    fn library_snapshot_config_validates_refresh_interval_when_disabled() {
        for interval in ["5é", "5d"] {
            let yaml = format!(
                r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s
library_snapshots:
  enabled: false
  path: "./snapshots"
  refresh_interval: "{interval}"
"#
            );

            let config: Config = serde_yaml::from_str(&yaml).unwrap();
            let error = config.validate().unwrap_err();

            match error {
                ConfigError::InvalidRefreshDuration { field, value, .. } => {
                    assert_eq!(field, "library_snapshots.refresh_interval");
                    assert_eq!(value, interval);
                }
                other => panic!("unexpected error for {interval}: {other:?}"),
            }
        }

        // The five-minute minimum applies only when snapshots are enabled.
        let yaml = r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s
library_snapshots:
  enabled: false
  path: "./snapshots"
  refresh_interval: "1s"
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn library_snapshot_config_rejects_refresh_interval_below_five_minutes() {
        for interval in ["0", "1s", "4m", "299s"] {
            let yaml = format!(
                r#"
masters: []
caches: []
views: []
refresh:
  interval: 60s
library_snapshots:
  enabled: true
  path: "/tmp/test-snapshots"
  refresh_interval: "{interval}"
"#
            );

            let config: Config = serde_yaml::from_str(&yaml).unwrap();
            let error = config.validate().unwrap_err();

            match error {
                ConfigError::InvalidRefreshDuration { field, value, .. } => {
                    assert_eq!(field, "library_snapshots.refresh_interval");
                    assert_eq!(value, interval);
                }
                other => panic!("unexpected error for {interval}: {other:?}"),
            }
        }
    }

    #[test]
    fn parse_duration_rejects_invalid_utf8_and_suffixes_without_panicking() {
        for value in ["5é", "5d", "5", "ms", "s", ""] {
            let result = std::panic::catch_unwind(|| super::parse_duration(value));

            assert!(
                matches!(result, Ok(Err(_))),
                "expected a parsing error for {value:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn parse_duration_preserves_valid_values_and_overflow_checks() {
        for (value, expected) in [
            ("0", 0),
            ("250ms", 250),
            ("5s", 5_000),
            ("2m", 120_000),
            ("3h", 10_800_000),
        ] {
            assert_eq!(
                super::parse_duration(value).unwrap(),
                std::time::Duration::from_millis(expected)
            );
        }

        assert!(super::parse_duration("18446744073709551615s").is_err());
        assert!(super::parse_duration("18446744073709551615m").is_err());
        assert!(super::parse_duration("18446744073709551615h").is_err());
    }

    #[test]
    fn config_rejects_invalid_master_request_timeout() {
        let yaml = r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test"
      request_timeout: "5é"
    path_mappings:
      - jellyfin: /media
        local: /mnt/media
caches: []
views: []
refresh:
  interval: 60s
"#;

        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let error = config.validate_with_mount_checks(false).unwrap_err();

        assert!(
            matches!(
                error,
                ConfigError::InvalidMasterDuration {
                    ref master_id,
                    field: "jellyfin.request_timeout",
                    ..
                } if master_id == "test_master"
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn access_policy_defaults_to_all() {
        let policy = AccessPolicy::default();

        assert_eq!(policy, AccessPolicy::Preset(AccessPreset::All));
        assert!(policy.allows_uid(0));
        assert!(policy.allows_uid(1000));
        assert!(policy.allows_uid(65534));

        let parsed: AccessPolicy = serde_yaml::from_str("all").unwrap();
        assert_eq!(parsed, AccessPolicy::Preset(AccessPreset::All));
    }

    #[test]
    fn access_policy_deserializes_all_presets() {
        for (yaml, expected) in [
            ("owner", AccessPreset::Owner),
            ("root_and_owner", AccessPreset::RootAndOwner),
            ("all", AccessPreset::All),
        ] {
            let policy: AccessPolicy = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(policy, AccessPolicy::Preset(expected));
        }
        assert!(serde_yaml::from_str::<AccessPolicy>("root-and-owner").is_err());
    }

    #[test]
    fn explicit_access_policy_checks_uids_and_always_allows_root() {
        let policy: AccessPolicy = serde_yaml::from_str("users: [1000, 1001]").unwrap();

        assert!(policy.allows_uid(0));
        assert!(policy.allows_uid(1000));
        assert!(policy.allows_uid(1001));
        assert!(!policy.allows_uid(1002));
        assert!(policy.validate().is_ok());
    }

    #[test]
    fn explicit_access_policy_rejects_empty_uid_list() {
        let policy: AccessPolicy = serde_yaml::from_str("users: []").unwrap();
        assert!(policy.validate().is_err());
    }

    #[test]
    fn explicit_access_policy_rejects_unknown_fields() {
        let result: Result<AccessPolicy, _> = serde_yaml::from_str("users: [1000]\ngroups: [100]");
        assert!(result.is_err());
    }

    #[test]
    fn access_policy_defaults_and_view_override_are_resolved() {
        let default_config = config_with_views(
            "  - id: test_view\n    mount: /tmp/test-view\n    master: test_master\n    cache: cache_main\n    rules: []",
        );
        let view = default_config.view("test_view").unwrap();
        assert_eq!(
            default_config.effective_view_access(view),
            &AccessPolicy::default()
        );

        let override_config = config_with_views(
            "  - id: test_view\n    mount: /tmp/test-view\n    master: test_master\n    cache: cache_main\n    access:\n      users: [1000, 1001]\n    rules: []",
        );
        let view = override_config.view("test_view").unwrap();
        assert_eq!(
            override_config.effective_view_access(view),
            &AccessPolicy::Users(AccessUsers {
                users: vec![1000, 1001]
            })
        );
    }
    #[test]
    fn is_mountpoint_matches_escaped_mountinfo_paths() {
        let mounts = r"45 30 0:41 / /mnt/my\040media ro - nfs4 server:/media ro";

        assert!(super::is_mountpoint_in_mountinfo("/mnt/my media", mounts));
        assert!(!super::is_mountpoint_in_mountinfo("/mnt/my", mounts));
        assert!(!super::is_mountpoint_in_mountinfo(
            r"/mnt/my\040media",
            mounts
        ));
    }

    #[test]
    fn parse_size_supports_binary_short_units() {
        assert_eq!(super::parse_size("1K").unwrap(), 1024);
        assert_eq!(super::parse_size("1M").unwrap(), 1024u64.pow(2));
        assert_eq!(super::parse_size("1G").unwrap(), 1024u64.pow(3));
        assert_eq!(super::parse_size("1T").unwrap(), 1024u64.pow(4));
    }

    #[test]
    fn parse_size_supports_decimal_units() {
        assert_eq!(super::parse_size("1KB").unwrap(), 1000);
        assert_eq!(super::parse_size("1MB").unwrap(), 1000u64.pow(2));
        assert_eq!(super::parse_size("1GB").unwrap(), 1000u64.pow(3));
        assert_eq!(super::parse_size("1TB").unwrap(), 1000u64.pow(4));
    }

    #[test]
    fn parse_size_preserves_binary_unit_suffixes() {
        assert_eq!(super::parse_size("1KiB").unwrap(), 1024);
        assert_eq!(super::parse_size("1MiB").unwrap(), 1024u64.pow(2));
        assert_eq!(super::parse_size("1GiB").unwrap(), 1024u64.pow(3));
        assert_eq!(super::parse_size("1TiB").unwrap(), 1024u64.pow(4));
    }

    #[test]
    fn parse_size_rejects_u64_overflow_boundary() {
        assert!(super::parse_size("18446744073709551616B").is_err());
        assert!(super::parse_size("18446744073709551616K").is_err());
    }

    #[test]
    fn season_episodes_accepts_episode_and_series_sort() {
        let result = validate_rule_with_extra(
            "season_episodes",
            "        episode_sort:\n          - by: episode_number\n            direction: descending\n        series_sort:\n          - by: series_name\n            direction: ascending\n",
        );

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn season_episodes_rejects_legacy_and_episode_sort_together() {
        let result = validate_rule_with_extra(
            "season_episodes",
            "        sort:\n          - by: episode_number\n            direction: ascending\n        episode_sort:\n          - by: episode_number\n            direction: descending\n",
        );

        assert!(
            matches!(result, Err(ConfigError::ConflictingEpisodeSort { .. })),
            "expected conflicting sort error, got {result:?}"
        );
    }

    #[test]
    fn episode_and_series_sort_are_rejected_on_other_rule_types() {
        for field in ["episode_sort", "series_sort"] {
            let result = validate_rule_with_extra(
                "recently_added",
                &format!(
                    "        {field}:\n          - by: series_name\n            direction: ascending\n"
                ),
            );

            assert!(
                matches!(
                    result,
                    Err(ConfigError::UnsupportedSeasonSort { field: f, .. })
                        if f == field
                ),
                "expected UnsupportedSeasonSort for {field}, got {result:?}"
            );
        }
    }

    #[test]
    fn cache_config_rejects_misspelled_deletion_percentage() {
        let yaml = r#"
id: cache_main
path: /cache
max_reconciliation_deletion_percantage: 25
"#;
        assert!(serde_yaml::from_str::<super::CacheConfig>(yaml).is_err());
    }

    #[test]
    fn reflection_config_rejects_unsupported_cache_field() {
        let yaml = r#"
id: reflection
mount: /mnt/reflection
master: jellyfin_main
root: /media
cache: cache_main
"#;
        assert!(serde_yaml::from_str::<super::ReflectionConfig>(yaml).is_err());
    }

    #[test]
    fn view_config_accepts_access_override() {
        let yaml = r#"
id: test_view
mount: /mnt/view
master: jellyfin_main
cache: cache_main
access: owner
rules: []
"#;
        let view: super::ViewConfig =
            serde_yaml::from_str(yaml).expect("view access override should deserialize");

        assert!(matches!(
            view.access,
            Some(AccessPolicy::Preset(AccessPreset::Owner))
        ));
    }

    #[test]
    fn rule_rejects_unknown_fields() {
        let yaml = r#"
name: test
type: recently_added
priority: 1
unexpected_option: true
"#;
        assert!(serde_yaml::from_str::<super::Rule>(yaml).is_err());
    }

    #[test]
    fn library_retry_config_rejects_unknown_fields() {
        let yaml = "unexpected_option: true\n";
        assert!(serde_yaml::from_str::<super::LibraryRetryConfig>(yaml).is_err());
    }

    fn staging_yaml(availability: &str, caches: &str, view_caches: &str) -> String {
        format!(
            r#"
masters:
  - id: test_master
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "test"
      user_id: "test"
    path_mappings:
      - jellyfin: /media
        local: /mnt/media
{availability}caches:
{caches}views:
  - id: test_view
    mount: /tmp
    master: test_master
{view_caches}    rules:
      - name: season-test
        type: season_episodes
        priority: 0
refresh:
  interval: 60s
"#
        )
    }

    const STAGING_POLICY_CACHE: &str = "  - id: cache_main\n    path: /mnt/cache/main\n";
    const STAGING_CACHE: &str =
        "  - id: staging_main\n    path: /mnt/cache/staging\n    role: staging\n";

    fn staging_config(caches: &str, view_caches: &str) -> Config {
        serde_yaml::from_str(&staging_yaml("", caches, view_caches))
            .expect("staging YAML should deserialize")
    }

    fn staging_config_with_reflection(
        caches: &str,
        staging_cache: Option<&str>,
    ) -> Result<Config, super::ConfigError> {
        let mut yaml = staging_yaml("", caches, "    cache: cache_main\n");
        let reflection = match staging_cache {
            Some(cache_id) => format!(
                "reflections:\n  - id: test_reflection\n    mount: /mnt/reflection\n    master: test_master\n    root: /mnt/media\n    staging_cache: {cache_id}\n"
            ),
            None => "reflections:\n  - id: test_reflection\n    mount: /mnt/reflection\n    master: test_master\n    root: /mnt/media\n".to_string(),
        };
        yaml = yaml.replacen("refresh:\n", &format!("{reflection}refresh:\n"), 1);

        let config: Config =
            serde_yaml::from_str(&yaml).expect("reflection test YAML should deserialize");
        config.validate_with_mount_checks(false)?;
        Ok(config)
    }

    #[test]
    fn reflection_accepts_an_associated_staging_cache() {
        let caches = format!("{STAGING_POLICY_CACHE}{STAGING_CACHE}");
        let config = staging_config_with_reflection(&caches, Some("staging_main"));
        assert!(
            config.is_ok(),
            "unexpected config validation error: {config:?}"
        );
    }

    #[test]
    fn reflection_without_staging_cache_remains_valid() {
        let config = staging_config_with_reflection(STAGING_POLICY_CACHE, None);
        assert!(
            config.is_ok(),
            "unexpected config validation error: {config:?}"
        );
    }

    #[test]
    fn reflection_rejects_unknown_staging_cache() {
        let config = staging_config_with_reflection(STAGING_POLICY_CACHE, Some("missing_cache"));

        assert!(matches!(
            config,
            Err(super::ConfigError::UnknownReflectionStagingCache {
                reflection_name,
                cache_id,
            }) if reflection_name == "test_reflection" && cache_id == "missing_cache"
        ));
    }

    #[test]
    fn reflection_rejects_policy_cache_as_staging_cache() {
        let config = staging_config_with_reflection(STAGING_POLICY_CACHE, Some("cache_main"));

        assert!(matches!(
            config,
            Err(super::ConfigError::ReflectionCacheNotStaging {
                reflection_name,
                cache_id,
            }) if reflection_name == "test_reflection" && cache_id == "cache_main"
        ));
    }

    #[test]
    fn staging_cache_is_not_a_tier_and_is_found_through_cache_tiers() {
        let caches = format!("{STAGING_POLICY_CACHE}{STAGING_CACHE}");
        let config = staging_config(
            &caches,
            "    cache: cache_main\n    cache_tiers: [cache_main, staging_main]\n",
        );

        assert!(config.validate_with_mount_checks(false).is_ok());

        let view = &config.views[0];
        assert_eq!(config.view_staging_cache_id(view), Some("staging_main"));
        assert_eq!(config.effective_cache_tier_ids(view), vec!["cache_main"]);
        assert_eq!(config.primary_cache_id(view), "cache_main");
        assert_eq!(config.views_for_cache("cache_main").len(), 1);
        assert!(config.views_for_cache("staging_main").is_empty());
        assert_eq!(config.views_for_staging_cache("staging_main").len(), 1);
    }

    #[test]
    fn staging_cache_named_by_cache_field_leaves_primary_policy_cache_in_tiers() {
        let caches = format!("{STAGING_POLICY_CACHE}{STAGING_CACHE}");
        let config = staging_config(
            &caches,
            "    cache: staging_main\n    cache_tiers: [cache_main]\n",
        );

        assert!(config.validate_with_mount_checks(false).is_ok());

        let view = &config.views[0];
        assert_eq!(config.view_staging_cache_id(view), Some("staging_main"));
        assert_eq!(config.primary_cache_id(view), "cache_main");
        assert_eq!(
            config.resolve_view("test_view").unwrap().cache.id,
            "cache_main"
        );
    }

    #[test]
    fn view_with_only_a_staging_cache_is_rejected() {
        let caches = format!("{STAGING_POLICY_CACHE}{STAGING_CACHE}");
        let config = staging_config(&caches, "    cache: staging_main\n");

        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::ViewWithoutPolicyCache { .. })
        ));
    }

    #[test]
    fn view_with_two_staging_caches_is_rejected() {
        let caches = format!(
            "{STAGING_POLICY_CACHE}{STAGING_CACHE}  - id: staging_two\n    path: /mnt/cache/staging-two\n    role: staging\n"
        );
        let config = staging_config(
            &caches,
            "    cache: cache_main\n    cache_tiers: [cache_main, staging_main, staging_two]\n",
        );

        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::MultipleStagingCaches { .. })
        ));
    }

    #[test]
    fn staging_block_on_a_policy_cache_is_rejected() {
        let caches = "  - id: cache_main\n    path: /mnt/cache/main\n    staging:\n      max_concurrent_copies: 2\n";
        let config = staging_config(caches, "    cache: cache_main\n");

        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::StagingBlockOnPolicyCache { .. })
        ));
    }

    #[test]
    fn invalid_staging_settings_are_rejected() {
        for staging in [
            "      max_concurrent_copies: 0\n",
            "      copy_rate_limit: nonsense\n",
            "      copy_rate_limit: 0B\n",
            "      failure_backoff: soon\n",
        ] {
            let caches = format!("{STAGING_POLICY_CACHE}{STAGING_CACHE}    staging:\n{staging}");
            let config = staging_config(
                &caches,
                "    cache: cache_main\n    cache_tiers: [cache_main, staging_main]\n",
            );

            assert!(
                matches!(
                    config.validate_with_mount_checks(false),
                    Err(ConfigError::InvalidStagingConfig { .. })
                ),
                "expected rejection for: {staging}"
            );
        }
    }

    #[test]
    fn unknown_staging_field_is_rejected() {
        let yaml = staging_yaml(
            "",
            &format!("{STAGING_POLICY_CACHE}{STAGING_CACHE}    staging:\n      copy_rate: 1MiB\n"),
            "    cache: cache_main\n",
        );

        assert!(serde_yaml::from_str::<Config>(&yaml).is_err());
    }

    #[test]
    fn staging_directory_overlapping_another_cache_is_rejected() {
        let caches = "  - id: cache_main\n    path: /mnt/cache/main\n  - id: staging_main\n    path: /mnt/cache/main/staging\n    role: staging\n";
        let config = staging_config(
            caches,
            "    cache: cache_main\n    cache_tiers: [cache_main, staging_main]\n",
        );

        assert!(matches!(
            config.validate_with_mount_checks(false),
            Err(ConfigError::StagingCacheRootOverlap { .. })
        ));
    }

    #[test]
    fn availability_trigger_lists_default_to_manual_only_causes() {
        let config: crate::config::MasterAvailabilityConfig =
            serde_yaml::from_str("enabled: true\n").unwrap();

        assert!(config.enabled);
        assert_eq!(
            config.activation,
            vec![
                ActivationTrigger::ManualActivation,
                ActivationTrigger::ManualRefresh
            ]
        );
        assert_eq!(
            config.deactivation,
            vec![DeactivationTrigger::ManualDeactivation]
        );

        let explicit_empty: crate::config::MasterAvailabilityConfig =
            serde_yaml::from_str("enabled: true\nactivation: []\ndeactivation: []\n").unwrap();

        assert!(explicit_empty.activation.is_empty());
        assert!(explicit_empty.deactivation.is_empty());
    }

    #[test]
    fn availability_trigger_lists_deserialize_independently() {
        use crate::config::{ActivationTrigger, DeactivationTrigger};

        let yaml = r#"
enabled: true
activation: [manual_activation, manual_refresh, periodic_snapshot, episode_refresh_threshold, before_operation, on_read_miss, playback_match, read_activity, staging_copy]
deactivation: [manual_deactivation, idle, after_operation]
"#;
        let config: crate::config::MasterAvailabilityConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(
            config.activation,
            vec![
                ActivationTrigger::ManualActivation,
                ActivationTrigger::ManualRefresh,
                ActivationTrigger::PeriodicSnapshot,
                ActivationTrigger::EpisodeRefreshThreshold,
                ActivationTrigger::BeforeOperation,
                ActivationTrigger::OnReadMiss,
                ActivationTrigger::PlaybackMatch,
                ActivationTrigger::ReadActivity,
                ActivationTrigger::StagingCopy,
            ]
        );
        assert_eq!(
            config.deactivation,
            vec![
                DeactivationTrigger::ManualDeactivation,
                DeactivationTrigger::Idle,
                DeactivationTrigger::AfterOperation,
            ]
        );
    }

    #[test]
    fn availability_trigger_lists_reject_cross_category_values() {
        let mut config = crate::config::MasterAvailabilityConfig {
            activation: vec![ActivationTrigger::Idle],
            ..Default::default()
        };
        assert!(
            config
                .validate()
                .unwrap_err()
                .contains("deactivation trigger")
        );

        config.activation = vec![ActivationTrigger::ManualRefresh];
        config.deactivation = vec![DeactivationTrigger::PlaybackMatch];
        assert!(
            config
                .validate()
                .unwrap_err()
                .contains("activation trigger")
        );
    }

    #[test]
    fn availability_trigger_lists_reject_unknown_values() {
        for yaml in [
            "activation: [unknown-trigger]\n",
            "activation: [schedule]\n",
            "activation: [before-operation]\n",
            "deactivation: [unknown-trigger]\n",
        ] {
            assert!(
                serde_yaml::from_str::<crate::config::MasterAvailabilityConfig>(yaml).is_err(),
                "expected rejection for: {yaml}"
            );
        }
    }

    fn idle_availability(automatic_wake: &str, automatic_shutdown: &str, idle: &str) -> String {
        format!(
            "    availability:\n      enabled: true\n      activation: [on_read_miss]\n      deactivation: [idle]\n      wake:\n        command:\n          program: /bin/true\n        automatic: {automatic_wake}\n      shutdown:\n        command:\n          program: /bin/true\n        automatic: {automatic_shutdown}\n        idle_delay: {idle}\n"
        )
    }

    fn validate_idle(availability: &str) -> Result<(), ConfigError> {
        let yaml = staging_yaml(
            availability,
            STAGING_POLICY_CACHE,
            "    cache: cache_main\n",
        );
        let config: Config = serde_yaml::from_str(&yaml).expect("idle YAML should deserialize");
        config.validate_with_mount_checks(false)
    }

    fn idle_availability_without_delay(automatic_wake: &str, automatic_shutdown: &str) -> String {
        idle_availability(automatic_wake, automatic_shutdown, "5m")
            .replace("        idle_delay: 5m\n", "")
    }

    #[test]
    fn idle_delay_is_accepted_with_automatic_wake_and_shutdown() {
        assert!(validate_idle(&idle_availability("when_triggered", "when_started", "5m")).is_ok());
    }

    #[test]
    fn automatic_command_policy_rejects_kebab_case_values() {
        assert!(
            serde_yaml::from_str::<crate::config::AutomaticCommandPolicy>("when-triggered")
                .is_err()
        );
        assert!(
            serde_yaml::from_str::<crate::config::AutomaticCommandPolicy>("when-started").is_err()
        );
    }

    #[test]
    fn idle_delay_requires_automatic_shutdown() {
        assert!(validate_idle(&idle_availability("when_triggered", "never", "5m")).is_err());
    }

    #[test]
    fn idle_delay_requires_automatic_wake() {
        assert!(validate_idle(&idle_availability("never", "when_started", "5m")).is_err());
    }

    #[test]
    fn automatic_shutdown_requires_automatic_wake_without_idle_delay() {
        assert!(validate_idle(&idle_availability_without_delay("never", "when_started")).is_err());
    }

    #[test]
    fn automatic_shutdown_without_idle_delay_accepts_automatic_wake() {
        assert!(
            validate_idle(&idle_availability_without_delay(
                "when_triggered",
                "when_started"
            ))
            .is_ok()
        );
    }

    #[test]
    fn idle_delay_must_be_positive_and_valid() {
        assert!(
            validate_idle(&idle_availability("when_triggered", "when_triggered", "0s")).is_err()
        );
        assert!(
            validate_idle(&idle_availability(
                "when_triggered",
                "when_triggered",
                "later"
            ))
            .is_err()
        );
    }
}

#[cfg(test)]
mod followup_task_config_tests {
    use super::*;

    fn task(key: Option<&str>, id: Option<&str>) -> JellyfinFollowupTaskConfig {
        JellyfinFollowupTaskConfig {
            key: key.map(str::to_string),
            id: id.map(str::to_string),
            timeout: "30m".to_string(),
            min_interval: "0".to_string(),
            continue_on_failure: false,
            require_master: true,
            wake_master: false,
        }
    }

    #[test]
    fn a_task_needs_exactly_one_of_key_or_id() {
        assert!(task(Some("DownloadSubtitles"), None).validate().is_ok());
        assert!(
            task(None, Some("a1b2c3d4e5f60718293a4b5c6d7e8f90"))
                .validate()
                .is_ok()
        );
        assert!(
            task(Some("DownloadSubtitles"), Some("abc"))
                .validate()
                .is_err()
        );
        assert!(task(None, None).validate().is_err());
        assert!(task(Some("  "), None).validate().is_err());
    }

    #[test]
    fn scan_config_rejects_duplicate_tasks_and_zero_timeouts() {
        let mut config = JellyfinLibraryScanConfig {
            followup_tasks: vec![
                task(Some("DownloadSubtitles"), None),
                task(Some("DownloadLyrics"), None),
            ],
            ..Default::default()
        };
        assert!(config.validate().is_ok());

        config
            .followup_tasks
            .push(task(Some("DownloadSubtitles"), None));
        let error = config.validate().unwrap_err();
        assert!(
            error.contains("followup_tasks[2]") && error.contains("duplicate"),
            "{error}"
        );

        config.followup_tasks.pop();
        config.followup_tasks[1].timeout = "0s".to_string();
        assert!(config.validate().unwrap_err().contains("followup_tasks[1]"));
    }

    #[test]
    fn task_names_are_not_accepted_in_yaml() {
        let accepted: JellyfinLibraryScanConfig = serde_yaml::from_str(
            "followup_tasks:\n  - key: DownloadSubtitles\n    continue_on_failure: true\n",
        )
        .expect("key form should parse");
        assert_eq!(accepted.followup_tasks.len(), 1);
        assert!(accepted.followup_tasks[0].continue_on_failure);

        let rejected = serde_yaml::from_str::<JellyfinLibraryScanConfig>(
            "followup_tasks:\n  - name: Download missing subtitles\n",
        );
        assert!(rejected.is_err());
    }

    #[test]
    fn waking_the_master_requires_requiring_it() {
        let mut wake_only = task(Some("DownloadSubtitles"), None);
        wake_only.require_master = false;
        wake_only.wake_master = true;
        let error = wake_only.validate().unwrap_err();
        assert!(error.contains("require_master"), "{error}");

        let mut config = JellyfinLibraryScanConfig {
            followup_tasks: vec![wake_only],
            ..Default::default()
        };
        assert!(config.validate().unwrap_err().contains("followup_tasks[0]"));

        config.followup_tasks[0].require_master = true;
        assert!(config.validate().is_ok());

        let repair = MediaInfoRepairConfig {
            require_master: false,
            wake_master: true,
            ..Default::default()
        };
        assert!(repair.validate().is_err());
        for (require_master, wake_master) in [(true, false), (true, true), (false, false)] {
            let repair = MediaInfoRepairConfig {
                require_master,
                wake_master,
                ..Default::default()
            };
            assert!(repair.validate().is_ok(), "{require_master}/{wake_master}");
        }
    }

    #[test]
    fn task_min_intervals_default_to_disabled_and_parse_durations() {
        let scan = JellyfinLibraryScanConfig::default();
        assert_eq!(scan.min_interval, "0");
        assert!(scan.min_interval_duration().unwrap().is_zero());

        let mut scan = scan;
        scan.min_interval = "90s".to_string();
        assert_eq!(
            scan.min_interval_duration().unwrap(),
            std::time::Duration::from_secs(90)
        );

        let mut task = task(Some("DownloadSubtitles"), None);
        assert_eq!(task.min_interval, "0");
        task.min_interval = "2m".to_string();
        assert_eq!(
            task.min_interval_duration().unwrap(),
            std::time::Duration::from_secs(120)
        );

        let mut repair = MediaInfoRepairConfig::default();
        assert_eq!(repair.min_interval, "0");
        repair.min_interval = "250ms".to_string();
        assert_eq!(
            repair.min_interval_duration().unwrap(),
            std::time::Duration::from_millis(250)
        );
    }

    #[test]
    fn invalid_task_min_intervals_are_rejected() {
        let scan = JellyfinLibraryScanConfig {
            min_interval: "later".to_string(),
            ..Default::default()
        };
        assert!(scan.validate().is_err());

        let mut task = task(Some("DownloadSubtitles"), None);
        task.min_interval = "-5m".to_string();
        assert!(task.validate().is_err());

        let repair = MediaInfoRepairConfig {
            min_interval: "5d".to_string(),
            ..Default::default()
        };
        assert!(repair.validate().is_err());
    }

    #[test]
    fn master_requirement_defaults_to_required_without_waking() {
        let repair = MediaInfoRepairConfig::default();
        assert!(repair.require_master);
        assert!(!repair.wake_master);

        let parsed: JellyfinLibraryScanConfig =
            serde_yaml::from_str("followup_tasks:\n  - key: DownloadSubtitles\n").expect("parses");
        assert!(parsed.followup_tasks[0].require_master);
        assert!(!parsed.followup_tasks[0].wake_master);
    }
}

#[cfg(test)]
mod wake_policy_tests {
    use super::*;

    fn availability(wake: &str) -> Result<(), String> {
        let config: MasterAvailabilityConfig = serde_yaml::from_str(&format!(
            "wake: {{command: {{program: wake}}, automatic: {wake}}}"
        ))
        .map_err(|error| error.to_string())?;
        config.validate()
    }

    #[test]
    fn wake_automatic_rejects_unacceptable_values() {
        assert!(availability("when_triggered").is_ok());
        assert!(availability("never").is_ok());
        assert!(
            availability("when_started")
                .unwrap_err()
                .contains("cannot be 'when_started'")
        );
        assert!(availability("sometimes").is_err());
    }
}
