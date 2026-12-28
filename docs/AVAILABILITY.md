# Master availability, playback gate and staging

[Back to README](../README.md)

- [Offline master behavior](#offline-master-behavior)
- [Master availability commands](#master-availability-commands)
- [Orchestration settings](#orchestration-settings)

## Offline master behavior

The master is the authoritative storage location. The cache can serve cached content even when the master is unavailable, but it cannot supply uncached file content.

When the master is unavailable:

- Cached files can still be served from the cache.
- Uncached files cannot be opened because their content is unavailable.
- Metadata for selected files may still be represented by the virtual filesystem.

For an uncached read on a reflection with a staging cache, the playback
gate can wait for a matching, unpaused Jellyfin `/Sessions` entry before
attempting to access the master. If playback matches and availability is
enabled with the `playback_match` activation trigger, JPC can activate the master and retain
a lease for the read. Views are not intended to use the playback gate (see the
note under [Activation triggers](#activation-triggers)); they can still use
the configured ordinary master-availability behavior, including
`on_read_miss` activation. Neither mechanism makes uncached content available
while the master remains offline.

## Master availability commands

Use the configured socket path in place of the example below:

```bash
SOCK=/tmp/jellyfin-policy-cache/status.sock

echo "availability status" | socat - "$SOCK"
# wake and shutdown can take minutes: -t keeps socat waiting for the reply
echo "master wake jellyfin_main" | socat -t 300 - "$SOCK"
echo "master online jellyfin_main" | socat - "$SOCK"
echo "master offline jellyfin_main" | socat - "$SOCK"
echo "master shutdown jellyfin_main" | socat -t 300 - "$SOCK"
```

- `availability status` reports each registered master's state, manual-offline flag, whether the orchestrator started it, and its last transition time.
- `master wake` invokes the activation path and waits for readiness. It fails if availability is disabled, the master cannot be activated, or readiness cannot be established. For a master that is not already ready, it requires `manual_activation` in the activation list (included by default).
- `master online` only tests readiness; it does not run the wake command. If the test fails, the master remains manually offline. It is not limited by activation triggers, command policies or whether orchestration is enabled.
- `master offline` sets a manual-offline override. It does not run the shutdown command or physically power down the master, and it is never limited by triggers or policies. Automatic activation is blocked while the override is set, and only `master online` or `master wake` clears it. It does not stop a refresh that is already running.
- `master shutdown` runs the configured shutdown command. It refuses to proceed while active file leases exist, blocks new activation during shutdown, and waits for offline confirmation.

Wake and shutdown commands run in managed process groups. When the command's leader exits, the remaining processes in its process group are terminated.
Commands must therefore complete their required work before exiting. Do not rely on backgrounded processes surviving command completion: this includes processes started with `nohup`, shell backgrounding (`&`), or helpers that fork into the background.

A successful shutdown requires confirmation that the master is no longer ready. A failed shutdown command, unsuccessful verification, or deactivation timeout is reported as a failure; after `master shutdown`, the master remains marked offline to prevent automatic reactivation (see [Idle deactivation](#idle-deactivation) for automatic shutdowns).

To clear a manual-offline override, use `master online <id>` after the master is ready. This command checks readiness rather than waking the master.

For `master wake` and `master shutdown`, availability orchestration must be enabled globally and for the individual master. Wake and shutdown commands must also permit the requested manual or automatic operation through their respective policies.

For playback-gated read behavior, including session matching, activation requirements, and timeout handling, see [Activation triggers](#activation-triggers).

### Refresh and a manually offline master

A refresh (manual, scheduled, read-triggered or playback-triggered), a reflection refresh and a background snapshot refresh never wake, read or copy from a manually offline master, and never clear the setting. The master is reported as skipped, not failed, and other masters refresh normally. A policy cache **shared** with a skipped master is left untouched for that refresh: nothing is removed or copied, including for the other masters that use it. `validate cache` and `cache reconcile` are separate operations and are not changed by this rule.

## Orchestration settings

Availability orchestration controls how master filesystems are activated, checked for readiness, and deactivated.

There are two configuration levels:

- Global `availability` settings control readiness checks and deactivation behavior.
- Each master's `availability` settings control that master's activation and lifecycle commands.

### Global availability settings

```yaml
availability:
  enabled: true
  auto_refresh_after_staging_copy: false

  readiness:
    timeout: "120s"
    poll_interval: "2s"

    filesystem:
      enabled: true
      verify_source: true
      require_readable: true

    command:
      program: "/usr/local/bin/check-master-ready"
      args:
        - "--verbose"
```

| Field | Default | Description |
|---|---|---|
| `enabled` | `false` | Enables global availability orchestration |
| `auto_refresh_after_staging_copy` | `false` | Enables failure-recovery snapshot refresh after a qualifying ordinary `on_read_miss` or playback-gated `playback_match` activation and successful staging copy |
| `readiness.timeout` | `120s` | Maximum time allowed for readiness checks |
| `readiness.poll_interval` | `2s` | Interval between readiness checks |
| `readiness.filesystem.enabled` | `true` | Enables filesystem readiness checks |
| `readiness.filesystem.verify_source` | `true` | Verifies the expected source |
| `readiness.filesystem.require_readable` | `true` | Requires the filesystem to be readable |
| `readiness.command` | None | Optional additional readiness command, defined as a program and argument list |
| `deactivation.timeout` | `30s` | Maximum time allowed for deactivation |
| `deactivation.on_timeout` | `fail` | Timeout behavior; currently only `fail` is supported |

Readiness timeout, poll interval, and deactivation timeout must be greater than zero. An optional readiness command must specify a non-empty program. Program and argument strings must not contain NUL bytes.

Commands use structured argument lists rather than shell command strings. The program is executed directly, and each argument is passed separately. No shell expansion, quoting, variable substitution, or command chaining is performed.

The global `availability.enabled` setting defaults to `false`. Defining master lifecycle commands does not by itself enable global orchestration.

`auto_refresh_after_staging_copy` is optional and defaults to false. When enabled, `library_snapshots.enabled` must also be true. The setting applies globally, but only masters with availability management enabled can participate.

### Per-master availability settings

```yaml
masters:
  - id: jellyfin_main
    type: jellyfin

    jellyfin:
      url: "http://jellyfin:8096"
      api_key: "YOUR_API_KEY"
      user_id: "YOUR_USER_ID"

    path_mappings:
      - jellyfin: "/media"
        local: "/media/exfat3-ro"

    availability:
      enabled: true
      activation: [before_operation]

      wake:
        command:
          program: "/usr/local/bin/wake-master"
          args:
            - "--target"
            - "Media Archive"
        timeout: "30s"
        automatic: when_triggered
        manual: enabled
        verify_command:
          program: "/usr/local/bin/verify-master-online"
          args: ["--quiet"]

      shutdown:
        command:
          program: "/usr/local/bin/shutdown-master"
          args:
            - "--target"
            - "Media Archive"
        timeout: "120s"
        automatic: when_started
        manual: enabled
        verify_command:
          program: "/usr/local/bin/verify-master-offline"
```

| Field | Default | Description |
|---|---|---|
| `availability.enabled` | `false` | Enables availability management for this master |
| `availability.activation` | `[manual_activation, manual_refresh]` | Determines which causes may activate the master |
| `availability.deactivation` | `[manual_deactivation]` | Determines which causes may deactivate the master |
| `availability.wake` | None | Optional wake/activation command configuration |
| `availability.shutdown` | None | Optional shutdown/deactivation command configuration |
| `wake.command` / `shutdown.command` | Required when configured | Program and argument list to execute |
| `wake.verify_command` / `shutdown.verify_command` | None | Optional command used to verify the resulting state |

Lifecycle commands name their program in the same structured format as readiness commands, and accept these fields:

- `program`: executable path or command name; must not be empty.
- `args`: optional list of arguments, passed individually and in order.
- `timeout`: maximum execution time for the lifecycle command.
- `verify_command`: optional structured command to verify the resulting state.

Commands are executed directly without a shell. Arguments containing spaces should be represented as individual YAML list items. Do not combine a complete command line into a single string.

### Activation triggers

Activation triggers independently determine when JPC attempts to make an unavailable master available. Configure a list containing any combination of these values. An explicit empty list disables all activation causes. If the field is omitted, `manual_activation` and `manual_refresh` are enabled.

| Trigger | Covers |
|---|---|
| `manual_activation` | An explicit `master wake`. On by default |
| `manual_refresh` | A user-requested whole-application refresh. On by default. Never overrides `master offline` |
| `periodic_snapshot` | Scheduled whole refreshes (`refresh.interval`) and background library snapshot refreshes. A background snapshot refresh wakes the master only if `jellyfin_library_scan` is enabled with activation `snapshot` or `always`, and is outside its `min_interval` |
| `episode_refresh_threshold` | A playback episode refresh. The playing episode need not be selected: a valid episode with zero selected episodes remaining can qualify. Only masters with this trigger are eligible, and the lease is held for the whole refresh and released when its outcome is final |
| `before_operation` | Before an operation that needs the master: activate and wait for readiness. Operations satisfiable from cache need no activation |
| `on_read_miss` | Opening the master source returns `ENOENT` (other open errors do not count) |
| `playback_match` | A pending playback-gated read is matched by an unpaused Jellyfin session. Designed for reflections with a staging cache |
| `read_activity` | A read-activity-triggered refresh |
| `staging_copy` | Staging-copy work |

  **Operational warning:** `on_read_miss` is evaluated only for an *ordinary* master open. When the master lists `playback_match`, the reflection has a staging cache, and the master is offline, an open of an uncached file is deferred until a matching unpaused Jellyfin session authorizes it. That open never reaches the ordinary path, so a Jellyfin library scan cannot activate the master through `on_read_miss`; only a read matched to an active playback session can. A scan can activate an offline master when its opens are *not* deferred: when `playback_match` is absent from the master's triggers, when the reflection has no staging cache, or on a view without a staging cache (see the note on views below). In those cases an ordinary open that fails with `ENOENT` activates the master if `on_read_miss` is enabled, global and per-master availability are enabled, and an automatic wake command is configured. Take care when scheduling or manually initiating Jellyfin library scans on such configurations if the master is expected to remain offline. The live tests `live_jellyfin_library_on_jpc_reflection_mount` (playback-gated: the scan must not wake the master) and `live_jellyfin_scan_with_on_read_miss_only_wakes_master` (the scan wakes it) pin both behaviors.

The triggers are independent. For example, `activation: [playback_match, on_read_miss]` enables both playback-gated and ordinary read-miss activation. Neither requires the other. `episode_refresh_threshold` is also independent: it does not require `playback_match` or a staging cache. The complete activation vocabulary is `manual_activation`, `manual_refresh`, `periodic_snapshot`, `episode_refresh_threshold`, `before_operation`, `on_read_miss`, `playback_match`, `read_activity`, and `staging_copy`. If `activation` is omitted, `manual_activation` and `manual_refresh` are enabled; an explicit `activation: []` disables every activation cause. These same cause names appear in master lifecycle history and structured lifecycle logs. Other operation-history entries retain their operation-specific attribution, such as `startup`, `socket`, `schedule`, and `playback`.

Activation triggers control when JPC attempts activation. The `automatic` and `manual` lifecycle command options below separately control whether configured wake or shutdown commands may run automatically or manually. `manual_activation` and `manual_refresh` use `wake.manual`; the automatic triggers use `wake.automatic`. Manual deactivation uses `shutdown.manual`.

**Playback-gated reads**

The playback gate is initialized at application startup. It is designed for
uncached reads on reflections that have a staging cache configured (see the note
below about views). For an eligible read, JPC can defer the
master read while checking Jellyfin /Sessions.

> **Note: views and the playback gate.** The playback gate is designed for
> reflections. It is not currently restricted to them: a view whose
> `cache_tiers` include a staging cache, on a master whose activation list
> includes `playback_match`, is gated too. This is not an intended use, so avoid
> that combination.

A matching session must:
- Belong to the same master as the pending read. 
- Have a `NowPlayingItem.Path` exactly matching the requested Jellyfin path. 
- Have `PlayState.IsPaused` set to `false`.

A matching session can trigger automatic master activation only when global availability is enabled, the master's availability is enabled, and its activation triggers include `playback_match`. The `on_read_miss` and `before_operation` triggers do not enable playback-triggered activation. A manual-offline override also blocks it.

If polling fails or no matching session is found, JPC does not treat that as authorization to open the master. Each pending read waits for at most the configured --playback-read-delay. The deferred read then completes with ETIMEDOUT if no matching session authorizes it before the deadline. A later read is a new request and receives a fresh wait.

Deferred playback-gated reads use distinct FUSE errors to identify why the request did not complete:
   - ETIMEDOUT: The playback-read wait expired without authorization 
   - EACCES: Playback-triggered activation is not permitted, or the master is manually offline 
   - EBADF:The file handle was released while the read was waiting, cancelling the deferred request 
   - EIO:Another deferred operation failed, including an activation or lease failure, or the mount is shutting down

These mappings apply to deferred playback-gated reads; they do not change the error mapping for ordinary filesystem operations.

**Session-authorized staging**

Staging authorization is separate from the playback gate. Ordinary FUSE opens and
reads are never deferred just to wait for playback detection. They continue using
the normal filesystem and master-availability behavior.

When a master-backed read is a candidate for a reflection's staging cache, JPC
marks that master as recently active and wakes the session poller. The poller
checks Jellyfin `/Sessions` immediately, then continues at the configured
poll interval while relevant activity for that master remains recent. It stops
polling an idle master after the `--playback-read-delay` activity window expires.
Masters without an eligible staging cache are not polled.

A staging copy is initiated only when a fresh session snapshot contains an
unpaused session for the same master whose `NowPlayingItem.Path` exactly matches
the requested Jellyfin path. This check applies to both ordinary and
playback-gated reads. If no matching session is available, the ordinary read
continues without staging; it is not made to wait or fail because of the
staging check. A later read can retry the check.

This prevents background library scans and other non-playback access from
starting staging copies. It does not prevent those operations from attempting
to read uncached master files through the normal master-availability path.
Depending on the configured activation triggers, those attempts can activate
an offline master; in particular, see the `on_read_miss` operational warning
under [Activation triggers](#activation-triggers). Session polling is authorization for staging, not a
requirement for ordinary master access.

The `availability.auto_refresh_after_staging_copy` option is independent of
this authorization rule. It controls whether a qualifying activation followed
by a successfully completed staging copy can trigger snapshot refresh; it does
not enable or disable staging itself.

Each mount limits how many distinct file requests can be pending at once (see [Playback gate timing options](#playback-gate-timing-options)); concurrent requests for an already-pending file share that request.

### Lifecycle command options

Both `wake` and `shutdown` support the following fields:

| Field | Default | Description |
|---|---|---|
| `command` | Required when the lifecycle command is configured | Command to execute |
| `timeout` | `30s` | Maximum command execution time |
| `automatic` | `never` | Controls automatic command execution |
| `manual` | `enabled` | Controls whether the command can be invoked manually |
| `verify_command` | None | Optional command used to verify the resulting state |

Automatic policies:

| Value | Description |
|---|---|
| `when_triggered` | Run automatically when one of the master's configured triggers fires: an `activation` trigger for a wake command, a `deactivation` trigger for a shutdown command |
| `never` | Do not run automatically |
| `when_started` | **`shutdown` only.** Run automatically when the master was started by the application. Rejected on `wake` |

Manual policies:

| Value | Description |
|---|---|
| `enabled` | Permit manual invocation |
| `disabled` | Do not permit manual invocation |

A configured lifecycle command must not be empty, and its timeout must be greater than zero. If a `verify_command` is provided, it must not be empty.

The default automatic policy is `never`; the default manual policy is `enabled`. If `wake` or `shutdown` is omitted, that lifecycle command is not configured.

### Activation and deactivation behavior

- Cached content can be served without activating an unavailable master.
- Operations that require the master can trigger activation according to the configured activation triggers.
- `on_read_miss` allows an uncached master open that returns `ENOENT` to trigger master activation.
- Readiness checks determine whether the master is ready for use.
- Deactivation waits for dependent file leases and handles to be released.
- If dependent leases or handles do not release before the configured deactivation timeout, deactivation fails according to the configured timeout policy.
- During deactivation, the master is treated as offline so that new operations do not begin using it while shutdown is in progress.

The global availability setting and the individual master's `availability.enabled` setting must both be considered when enabling this functionality.

### Complete example

Orchestration is disabled by default. Enable it globally and for each master that should participate.

```yaml
availability:
  enabled: true
  readiness:
    timeout: "120s"
    poll_interval: "2s"
    filesystem:
      enabled: true
      verify_source: true
      require_readable: true
    # Optional additional readiness check:
    # command:
    #   program: "/usr/local/bin/check-master-ready"
    #   args: ["--verbose"]
  deactivation:
    timeout: "30s"
    on_timeout: fail

masters:
  - id: jellyfin_main
    type: jellyfin
    availability:
      enabled: true
      activation: [before_operation]
      wake:
        command:
          program: "/usr/local/bin/wake-master"
          args: ["--target", "Media Archive"]
        timeout: "10s"
        automatic: when_triggered
        manual: enabled
      shutdown:
        command:
          program: "/usr/local/bin/shutdown-master"
          args: ["--target", "Media Archive"]
        timeout: "120s"
        automatic: never
        manual: enabled
        verify_command:
          program: "/usr/local/bin/verify-master-offline"
    # Existing jellyfin and path_mappings configuration follows.
```

The example commands are placeholders; replace them with commands appropriate for the storage system. The global `availability.enabled` and per-master `availability.enabled` must both be enabled for orchestration to operate.

Commands use structured `program` and `args` fields. They are executed directly without a shell; each argument is passed separately.

### Readiness and deactivation rules

Readiness defaults to a `120s` timeout and a `2s` polling interval. Filesystem checks are enabled by default, including source verification and readability checks. An optional `readiness.command` provides an additional readiness check.

Deactivation defaults to a `30s` timeout. Currently, `deactivation.on_timeout` supports only `fail`. Shutdown is not considered successful merely because the shutdown command exited successfully: the application must also confirm that the master is offline.

A shutdown is refused while active file leases remain. Once shutdown begins, the master is marked offline to block new activations while deactivation is in progress.

An activation through `episode_refresh_threshold` keeps its lease until the whole-application refresh outcome is finalized; configured `after_operation` or `idle` deactivation then applies.

The deactivation vocabulary is `manual_deactivation`, `idle`, and `after_operation`. `manual_deactivation` is the default when the field is omitted; an explicit `deactivation: []` disables all deactivation causes. The `idle` and `after_operation` triggers are independent.
`idle` deactivates an automatically started master after its configured
`shutdown.idle_delay` (60 seconds by default). `after_operation` requests
shutdown as soon as the final active lease is released, without a grace
period. If both are configured, either trigger can initiate deactivation;
the `after_operation` trigger can therefore initiate shutdown before the
idle delay expires. Configure `deactivation: []` to disable automatic
deactivation triggers.

### Staging-copy auto-refresh recovery

The optional `availability.auto_refresh_after_staging_copy` setting enables a failure-recovery mechanism for library snapshot refreshes associated with qualifying ordinary `on_read_miss` activation or playback-gated `playback_match` activation. In either path, the activation must actually wake the master; a master that was already online does not qualify.

It is disabled by default:

```yaml
availability:
  enabled: true
  auto_refresh_after_staging_copy: true

library_snapshots:
  enabled: true
  path: "/var/lib/jellyfin-policy-cache/snapshots"
  refresh_interval: "6h"
```

The setting requires `library_snapshots.enabled: true`. Its retry interval is taken from `library_snapshots.refresh_interval`; no separate retry interval is configured.

**Purpose**

A library snapshot refresh can be unable to inventory a master because the master is unavailable. A later activation may make that master available, but the periodic refresh interval may not coincide with the activation.

When this option is enabled, JPC can use a subsequent successful staging copy as an opportunity to retry the snapshot refresh.

**How retry eligibility is established**

JPC records confirmed master unavailability in either of these situations:

Startup cache validation: When availability management is enabled for the master and startup's non-waking lease check confirms that the master is offline, JPC records the unavailable state.

Periodic snapshot refresh: When a periodic refresh confirms that the master is offline and skips inventory scanning, JPC records the unavailable state.

An availability-manager error does not establish retry eligibility. Neither do Jellyfin API errors, snapshot persistence errors, or inventory errors.

The retry interval begins when unavailability is first recorded. Repeated offline observations do not reset that timestamp or overwrite a different retry state. A successful periodic snapshot refresh clears the master's auto-refresh retry state, regardless of whether it was recorded as unavailable, auto-refresh failed, or auto-refresh succeeded. If the master later becomes unavailable again, that outage can establish a fresh retry window.

**Qualifying activation paths**

There are two qualifying paths:
- Ordinary on_read_miss activation: An uncached master open encounters ENOENT and successfully activates the master through the `on_read_miss` activation trigger.
- Playback-gated activation on a reflection: A pending uncached read on a reflection with a configured staging cache is authorized by a matching unpaused Jellyfin session. The master must have the `playback_match` activation trigger configured, and the playback poller must actually wake it. A gate bypass or a master that was already online does not qualify.
  Views are not intended to use the playback gate (see the note under [Activation triggers](#activation-triggers)). Their normal qualifying path is activation through the `on_read_miss` trigger.

**Eligibility and retry rules**

The following rules apply:
- A confirmed unavailable state must previously have been recorded during startup cache validation or periodic snapshot refresh. 
- The previous unavailable observation or failed auto-refresh must have aged at least library_snapshots.refresh_interval. 
- The master must subsequently be activated through one of the qualifying activation paths described above. 
- The staging copy must complete successfully before the auto-refresh is submitted. 
- A normal master open that does not trigger activation, a cache hit, an unsuccessful staging copy, a playback-gate bypass, or an unrelated activation does not trigger this mechanism.

This is a failure-recovery retry, not an initial refresh mechanism. If there is no qualifying previous failure, no auto-refresh is triggered. After an auto-refresh succeeds, further staging copies do not trigger another attempt while that success record remains in effect. A successful periodic snapshot refresh clears that record, so a later confirmed outage can establish a new retry window. A failed auto-refresh can be retried after another full refresh_interval, provided a subsequent qualifying activation and successful staging copy occur. A successful periodic refresh also clears a failed auto-refresh record.

**Refresh and lease lifecycle**

The staging copy is fully completed and published in the staging cache before the refresh callback is invoked.

JPC transfers the staging worker's existing master lease to the auto-refresh operation. The lease is retained while the snapshot refresh runs, preventing the master from being deactivated during that refresh.

After the refresh finishes, the staging worker's lease is released. Normal master deactivation rules still apply: any other outstanding file leases or handles must also be released before configured deactivation can proceed.

If the refresh fails, the failure is recorded for a later eligible retry. A refresh interrupted by application shutdown is not treated as a completed failure.

**Configuration requirements**

- Global availability.enabled must be true.
- The individual master's availability.enabled must be true.
- The master must include `on_read_miss` for the ordinary path or `playback_match` for the playback-gated path in its activation trigger list.
- library_snapshots.enabled must be true.
- library_snapshots.refresh_interval determines the minimum delay between eligible attempts.
- availability.auto_refresh_after_staging_copy defaults to false.

The option does not change ordinary periodic refresh scheduling, library retry behavior, or the normal staging-copy workflow when disabled.

### Idle deactivation

JPC can automatically deactivate a master after its file leases have been released. This prevents the master from remaining powered on unnecessarily after playback or other operations have finished.

```yaml
availability:
  activation: [on_read_miss]
  deactivation: [idle]
  wake:
    command: { program: "/usr/local/bin/wake-master" }
    automatic: when_triggered
  shutdown:
    command: { program: "/usr/local/bin/shutdown-master" }
    automatic: when_started
     # Optional grace period; omitted means 60 seconds.
    idle_delay: 5m
```

The following conditions apply:
- The global and individual master availability settings must be enabled. 
- The master must have been automatically activated by JPC. A master that was already online independently is not automatically deactivated by this idle mechanism, even when `shutdown.automatic` is `when_triggered`. 
- `shutdown.automatic` must be `when_triggered` or `when_started`. `never` disables automatic idle deactivation. 
- A wake command with `automatic: when_triggered` must be configured so that JPC can automatically activate the master again when needed. 
- All active file leases must be released before deactivation can begin. 
- `shutdown.idle_delay` applies to the `idle` trigger. It is optional and defaults to 60 seconds. When configured, it must be a valid positive duration. It specifies how long JPC waits after the master becomes idle before attempting deactivation.
- `manual_deactivation` permits an explicit manual shutdown request (default when omitted).
- `after_operation` is an independent deactivation trigger. It requests shutdown as soon as the final active JPC lease is released, without a grace period.
- Configure `deactivation: [idle]` for delayed idle deactivation, `deactivation: [after_operation]` for immediate post-operation deactivation, or `deactivation: [idle, after_operation]` to enable both. When both are configured, either trigger can initiate shutdown; `after_operation` does not wait for `shutdown.idle_delay`.
- Automatic idle deactivation is delayed while a refresh is running, then performed after the ongoing refresh attempt finishes.

After successful automatic deactivation, the master is offline without a manual-offline override, allowing a subsequent operation to activate it again.

If a shutdown attempt fails, JPC clears the manual-offline override, restarts the idle timer, and can retry later.

JPC tracks its own file leases; it cannot determine whether other clients are using the same storage. Do not assume that zero JPC leases means the storage is unused by every other system.

### Playback gate timing options

These command-line options control deferred playback-gated reads. They do not
themselves enable gating for any mount.

| Option | Default | Valid range | Description |
|---|---:|---|---|
| `--playback-read-delay` | `10s` | Greater than zero, up to `120s` | Maximum time an eligible deferred read waits for a matching active Jellyfin session. On timeout, the read completes with `ETIMEDOUT`. |
| `--playback-poll-interval` | `5s` | Greater than zero, up to `120s` | Fallback interval for checking pending sessions. A newly admitted distinct pending read wakes the poller immediately, so this is not necessarily the initial wait before the first check. |

Durations accept an integer followed by `ms`, `s`, or `m`, or an integer
without a suffix (seconds). Zero, negative values, and durations greater than
120 seconds are rejected.

Views can independently limit the number of pending playback-gated requests
with `views[].playback_gate.max_pending`. The default is `4` per mount; this
setting is separate from the reflection playback timing options above. When a
mount reaches its limit, JPC evicts the oldest pending request that has not
started activation, reports an error to its waiters, and admits the new request.
Requests are never evicted after activation has started. If every pending
request is already activating, the new request bypasses the deferred gate
rather than evicting an in-progress activation.

For example, in a view definition:

```yaml
views:
  - id: view_main
    mount: "/media/jpc-main"
    master: jellyfin_main
    cache: cache_ssd
    playback_gate:
      max_pending: 4
```

The configured capacity is per mount, not per master. Reflection mounts use
the default capacity of `4`.

For example:

```bash
jellyfin-policy-cache \
  --playback-read-delay 10s \
  --playback-poll-interval 5s
```
