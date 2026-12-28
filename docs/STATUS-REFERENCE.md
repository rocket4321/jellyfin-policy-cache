# Status reference

[Back to README](../README.md)

- [Reading `status`](#reading-status)
- [View status](#view-status)
- [Policy cache status](#policy-cache-status)
- [I/O statistics](#io-statistics)
- [Troubleshooting with `status`](#troubleshooting-with-status)
- [Process status](#process-status)
- [View status troubleshooting](#view-status-troubleshooting)
- [Policy cache status troubleshooting](#policy-cache-status-troubleshooting)
- [I/O statistics troubleshooting](#io-statistics-troubleshooting)
- [Cache validation](#cache-validation)
- [Status response reference](#status-response-reference)

## Reading `status`

Return the current runtime state.

Example:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

The response is JSON.

A shortened example of the current response structure is shown below; the arrays and objects are abbreviated:

```json
{
  "namespace_scans": [],
  "pid": 12345,
  "started_at": "2026-10-03T10:39:00-07:00",
  "state": "Running",
  "uptime": "...",
  "views": [],
  "caches": [],
  "masters": [],
  "io_stats": {},
  "cache_validations": {},
  "refresh": null,
  "reconciliation_error": null
}
```

## View status

Each view reports information such as:

```json
{
  "id": "view_main",
  "mount": "/media/jpc-main",
  "master": "jellyfin_main",
  "cache": "cache_main",
  "mounted": true,
  "selected_count": 50
}
```

Important fields:

- `id` — view identifier
- `mount` — FUSE mountpoint
- `master` — configured master
- `cache` — configured cache
- `mounted` — whether the view is currently mounted
- `selected_count` — number of selected media files

Mount validation information is also included when available.

## Policy cache status

A policy cache reports information such as:

```json
{
  "id": "cache_main",
  "path": "/media/ext2/jellyfin-policy-cache",
  "size": 123456789,
  "file_count": 25
}
```

This is useful for determining whether a policy cache is actually populated.

For example:

```text
size: 0
file_count: 0
```

means that the cache currently contains no populated files according to runtime accounting.

Changing cache limits does not by itself populate the cache.

## I/O statistics

The status response includes I/O counters such as:

```json
"io_stats": {
  "files_copied": 0,
  "bytes_copied": 0,
  "copy_time_ms": 0,
  "cache_reads": 0,
  "cache_read_bytes": 0,
  "cache_read_time_ms": 0,
  "master_reads": 5,
  "master_read_bytes": 81920,
  "master_read_time_ms": 79,
  "copy_throughput_bytes_per_sec": 0.0,
  "cache_read_throughput_bytes_per_sec": 0.0,
  "master_read_throughput_bytes_per_sec": 1030420.7,
  "peak_active_copies": 0,
  "peak_active_cache_reads": 0,
  "peak_active_master_reads": 1,
  "copy_errors": 0,
  "cache_read_errors": 0,
  "master_read_errors": 0
}
```

These counters distinguish:

- cache copies
- cache reads
- master reads
- throughput
- concurrent operations
- errors

## Troubleshooting with `status`

When troubleshooting, the following fields are particularly useful.

## Process status

```text
pid
started_at
state
uptime
```

Confirms that the application is running and indicates whether it recently restarted.

## View status troubleshooting

```text
mounted
selected_count
mount_check
```

Confirm that the expected virtual filesystems exist and passed mount validation.

## Policy cache status troubleshooting

```text
size
file_count
```

Confirm whether policy-cache tiers actually contain data.

## I/O statistics troubleshooting

```text
files_copied
bytes_copied
copy_errors
cache_reads
cache_read_errors
master_reads
master_read_errors
```

Help determine where file content is actually coming from.

## Cache validation

```text
files_checked
valid_files
invalid_files
missing_files
size_mismatches
modified_mismatches
unreadable_files
permission_errors
```

Shows whether the cache contents agree with the master metadata.

## Status response reference

`status` returns one JSON object. This section defines every field, names the
`config.yaml` setting that controls it where there is one, and says what
`null` means. Field names are those of the current source; a running process
started from an older build can report older names (for example
`jellyfin_library_refresh`, the former name of `jellyfin_library_scan`).
Restart the process after upgrading to see current names.

Conventions:

- **Timestamps** are RFC 3339 in UTC (`2026-12-18T05:10:13Z`), except the
  top-level `started_at`, which is in the host's local time zone and includes
  the zone name.
- **`null`** means "not available or not yet known", never zero. Counters and
  sizes that have not been measured yet are `0` or `null` as noted.
- **"Refresh"** always means a *JPC refresh*: JPC reloads the Jellyfin library,
  re-runs the selection rules and reconciles the policy cache. A **Jellyfin
  library scan** is Jellyfin itself scanning its own media folders, which JPC
  can request during a refresh or snapshot refresh. They are separate: JPC refresh is the
  top-level `refresh` object and the `refresh:` YAML settings; the Jellyfin
  scan is `masters[].jellyfin_library_scan` and
  `refresh.jellyfin_library_scan`.
- Counters marked *since start* reset when the process restarts.

### Top level

| Field | Type | Meaning | YAML |
|---|---|---|---|
| `pid` | number | Process ID. | — |
| `started_at` | string | When this process started, in local time with the zone name. | — |
| `state` | string | Process state: `Starting`, `Loading`, `Running` or `Stopping`. | — |
| `uptime` | string | Time since start. | — |
| `automatic_refresh_enabled` | boolean | `true` when a periodic JPC refresh is scheduled. | `refresh.interval` (`0` disables) |
| `next_scheduled_refresh_utc` | string or null | When the next periodic refresh is due; `null` when automatic refresh is disabled. | `refresh.interval` |
| `next_scheduled_refresh_in` | string or null | Time remaining until it; `null` when disabled. | `refresh.interval` |
| `refresh` | object or null | The most recent JPC refresh; `null` until one has run. See [`refresh`](#refresh). | `refresh.*` |
| `reconciliation_error` | string or null | Error from the last cache reconciliation; `null` when it succeeded. | — |
| `full_reload_error` | string or null | Error from the last full configuration reload; `null` when none failed. | — |
| `masters` | array | One entry per Jellyfin master. See [`masters[]`](#masters). | `masters:` |
| `views` | array | One entry per view mount. See [`views[]`](#views). | `views:` |
| `reflections` | array | One entry per reflection mount. See [`reflections[]`](#reflections). | `reflections:` |
| `caches` | array | One entry per policy cache. See [`caches[]`](#caches). | `caches:` |
| `staging_caches` | array | One entry per staging cache. See [`staging_caches[]`](#staging_caches). | `caches:` with a `staging` section |
| `cache_validations` | object | Results of `validate cache`, keyed by cache id; empty until a validation has run. See [`cache_validations`](#cache_validations). | — |
| `namespace_scans` | array | Result of the latest namespace scan per reflection. See [`namespace_scans[]`](#namespace_scans). | `reflections:` |
| `playback_gate` | object | Playback-gate counters. See [`playback_gate`](#playback_gate). | `availability:`, `masters[].availability` |
| `io_stats` | object | Copy and read throughput counters. See [`io_stats`](#io_stats). | — |
| `logging` | object | Current log levels. See [`logging`](#logging). | `--log-level`, `--log-file` |

Whether reconciliation was blocked by the deletion limit is not in the status
JSON; it is exported as the metric `jpc_reconciliation_blocked_by_deletion_limit`
(setting: the cache's `max_reconciliation_deletion_percentage`).

### `refresh`

The most recent JPC refresh (selection plus cache reconciliation), whatever
started it: the timer, a read trigger, a playback threshold or a manual
command.

| Field | Meaning |
|---|---|
| `last_attempt_at` | When the latest refresh began. |
| `last_completed_at` | When the latest refresh finished, successfully or not; `null` while the first is running. |
| `last_success_at` | When a refresh last completed successfully; `null` if none has. |
| `outcome` | `running`, `succeeded`, `partial_failure` or `interrupted` (stopped by shutdown). |
| `message` | Detail for a non-successful outcome; `null` otherwise. |

### `masters[]`

One entry per configured Jellyfin master (`masters[].id`).

| Field | Meaning | YAML |
|---|---|---|
| `id` | Master id. | `masters[].id` |
| `library_source` | Where the master's library data came from: `live` (loaded from Jellyfin) or `snapshot` (loaded from a saved snapshot because Jellyfin was unavailable). It becomes `live` after a refresh loads live data. | `library_snapshots` |
| `library_snapshot_saved_at` | When the snapshot used at startup was saved. It is set when the process started from a snapshot and is kept after `library_source` becomes `live`; `null` when it started live. | `library_snapshots` |
| `availability_state` | Master availability. See [availability states](#availability-states). | `masters[].availability` |
| `manual_offline` | `true` while `master offline` or `master shutdown` holds the master offline (and briefly during an automatic shutdown). Reads and refreshes do not wake it. | — |
| `orchestrator_started` | `true` when JPC itself started the master (ran the wake command) and is therefore responsible for its idle deactivation. | `masters[].availability` |
| `last_transition_at` | When `availability_state` last changed. | — |
| `last_detected_online` | The result of the last availability probe: `true`, `false`, or `null` if never probed. | `availability.readiness` |
| `last_detected_at` | When that probe ran. | `availability.readiness` |
| `idle_seconds` | Seconds since the master last had an open file lease. Absent (`null`) while a lease is held. | `masters[].availability` (idle deactivation) |
| `idle_deactivations` | Automatic idle shutdowns performed *since start*. | `masters[].availability` (`deactivation: idle`, `shutdown.idle_delay`) |
| `jellyfin_library_snapshot` | Status of saving the Jellyfin library snapshot. See [snapshot datasets](#snapshot-datasets). | `library_snapshots` |
| `master_metadata_snapshot` | Status of saving the master file-metadata snapshot. See [snapshot datasets](#snapshot-datasets). | `library_snapshots` |
| `jellyfin_library_scan` | The Jellyfin library scan JPC requests during a refresh or snapshot refresh. See [`jellyfin_library_scan`](#jellyfin_library_scan). | `refresh.jellyfin_library_scan` |
| `media_info_repair` | Re-probing of Jellyfin items that have no media information. See [`media_info_repair`](#media_info_repair). | `refresh.jellyfin_library_scan.media_info_repair` |
| `jellyfin_followup_tasks` | Jellyfin tasks run after the scan. See [`jellyfin_followup_tasks[]`](#jellyfin_followup_tasks). | `refresh.jellyfin_library_scan.followup_tasks` |

#### Availability states

| Value | Meaning |
|---|---|
| `unknown` | Not yet determined (startup). |
| `available` | The master is online and readable. |
| `unavailable` | The master is offline. Reads of uncached files are deferred or fail, and may wake it according to its activation triggers. |
| `starting` | A wake command is running or readiness is being awaited. |
| `shutting_down` | A shutdown command is running. |
| `offline` | An automatic (idle) shutdown completed and was confirmed. |
| `manual_offline` | An operator shut the master down (or marked it offline); automatic activation is suppressed until `master online` or `master wake`. |
| `shutdown_failed` | The shutdown command failed. |
| `shutdown_unconfirmed` | The shutdown command ran but the master was still online when the confirmation timeout expired. |

#### Snapshot datasets

`jellyfin_library_snapshot` and `master_metadata_snapshot` share one shape.
Snapshots are written periodically and after refreshes
(`library_snapshots.enabled`, `library_snapshots.refresh_interval`).

| Field | Meaning |
|---|---|
| `last_attempt_at` | When a save was last attempted. |
| `last_attempt_outcome` | `running`, `success`, `failed` or `interrupted`; `null` if none attempted. |
| `last_attempt_message` | Error text for a failed attempt; `null` otherwise. |
| `last_successful_save_at` | When the snapshot on disk was last written successfully. |

#### `jellyfin_library_scan`

The Jellyfin library scan that JPC can request after a snapshot refresh, so
that Jellyfin notices files JPC has just added or removed. It is not the JPC
refresh. The first six fields echo the configuration. The scan, repair and follow-up
`min_interval` histories are held in memory and reset when JPC restarts. A
performed attempt starts its interval even if it fails, times out or is
interrupted; skipped attempts do not start or extend the interval.

| Field | Meaning | YAML (`refresh.jellyfin_library_scan.`) |
|---|---|---|
| `enabled` | Whether scans are requested. | `enabled` |
| `activation` | Conditions that allow a scan: `manual`, `automatic`, `snapshot`, `staging_copy`, `master_already_online`, `always`. | `activation` |
| `poll_interval` | How often JPC polls Jellyfin for scan completion. | `poll_interval` |
| `timeout` | How long JPC waits for a scan to finish. | `timeout` |
| `min_interval` | Minimum time between performed scan attempts; `0` disables the interval. | `min_interval` |
| `continue_on_failure` | Whether a failed scan lets later steps continue. | `continue_on_failure` |
| `applicable` | Whether the `activation` conditions called for a scan at the last evaluation; `null` until evaluated. | `activation` |
| `in_progress` | `true` while a scan is running. | — |
| `started_at` | When the running or latest scan started. | — |
| `last_attempt_at` | When a scan was last requested. | — |
| `last_duration_ms` | Duration of the latest JPC scan attempt in milliseconds; `null` before an attempt. | — |
| `last_timed_out` | Whether the latest JPC scan attempt timed out; `null` before an attempt. | — |
| `jellyfin_last_duration_ms` | Duration of the latest Jellyfin scheduled-task execution in milliseconds. | — |
| `jellyfin_last_outcome` | Outcome of the latest Jellyfin scheduled-task execution. | — |
| `jellyfin_last_error` | Error from the latest Jellyfin scheduled-task execution; `null` when none. | — |
| `last_outcome` | `running`, `succeeded`, `failed`, `skipped` or `interrupted`; `null` if none yet. | — |
| `last_error` | Error text for a failed or interrupted scan; `null` otherwise. | — |
| `last_completed_at` | When a scan last finished (success or failure; not set by `interrupted`). | — |
| `last_success_at` | When a scan last succeeded. | — |

#### `media_info_repair`

Status of the [media-info repair](CONFIGURATION.md#media-info-repair) step.

| Field | Meaning | YAML (`refresh.jellyfin_library_scan.media_info_repair.`) |
|---|---|---|
| `enabled` | Whether the repair step is on. | `enabled` |
| `max_items` | Most items re-probed per refresh. | `max_items` |
| `require_master` | Whether the repair requires an available master. | `require_master` |
| `wake_master` | Whether the repair may wake the master. | `wake_master` |
| `min_interval` | Minimum time between performed repair attempts; `0` disables the interval. | `min_interval` |
| `last_duration_ms` | Duration of the latest repair attempt in milliseconds; `null` before an attempt. | — |
| `last_timed_out` | Whether the latest repair attempt timed out; `null` before an attempt. | — |
| `last_attempted` | Number of items attempted during the latest repair run. | — |
| `unprobed_items` | Mapped, non-excluded Movie and Episode items with no runtime left after the latest run; items outside this master's `path_mappings` or under its `exclude` paths are not included. `null` until a run has happened. | — |
| `last_attempt_at` | When the latest run happened. | — |
| `last_outcome` | `nothing_to_do` (no unprobed items), `succeeded` (all requested items repaired), `partial` (some repaired), `failed` (none repaired or the requests failed) or `skipped` (the master was not available; see `last_error`). | — |
| `last_requested` | Items Jellyfin accepted a re-probe request for. | — |
| `last_repaired` | Requested items that now have a runtime. | — |
| `skipped_after_retries` | Unprobed items skipped because earlier attempts did not fix them. | — |
| `last_error` | Error or shortfall description; `null` when none. | — |

#### `jellyfin_followup_tasks[]`

One entry per configured [follow-up task](CONFIGURATION.md#follow-up-jellyfin-tasks), in
configuration order. Empty when none are configured. Interval history is
held in memory and resets when JPC restarts.

| Field | Meaning | YAML (`followup_tasks[].`) |
|---|---|---|
| `task` | How the task is identified: `key <Key>` or `id <Id>`. | `key` / `id` |
| `timeout` | How long JPC waits for it. | `timeout` |
| `min_interval` | Minimum time between performed attempts of this task; `0` disables the interval. | `min_interval` |
| `last_duration_ms` | Duration of the latest JPC attempt in milliseconds; `null` before an attempt. | — |
| `last_timed_out` | Whether the latest JPC attempt timed out; `null` before an attempt. | — |
| `jellyfin_last_duration_ms` | Duration of the latest Jellyfin task execution in milliseconds. | — |
| `jellyfin_last_outcome` | Outcome of the latest Jellyfin task execution. | — |
| `jellyfin_last_error` | Error from the latest Jellyfin task execution; `null` when none. | — |
| `continue_on_failure` | Whether a failure lets later tasks run. | `continue_on_failure` |
| `require_master` | Whether the task requires an available master. | `require_master` |
| `wake_master` | Whether the task may wake the master. | `wake_master` |
| `last_attempt_at` | When it was last started (or skipped). | — |
| `last_completed_at` | When it last finished; `null` while running or if it never ran. | — |
| `last_outcome` | `running`, `succeeded`, `failed`, `skipped` (an earlier task failed, or the master was not available) or `interrupted` (shutdown); `null` if never run. | — |
| `last_error` | Error text for `failed`, `skipped` and `interrupted`; `null` otherwise. | — |

### `views[]`

| Field | Meaning | YAML |
|---|---|---|
| `id`, `mount`, `master`, `cache` | The view's id, FUSE mount point, master id and policy cache id. | `views[].id`, `.mount`, `.master`, `.cache` |
| `mounted` | `true` while the view is mounted. | — |
| `selected_count` | Files the selection rules chose for this view. | `views[].rules` |
| `cached_count` | Selected files verified present in the policy cache with the expected size and modification time. | — |
| `actual_count` | Regular files visible in the mount. This can exceed `selected_count` because the namespace also lists uncached master files, and can be lower when selected files have no path mapping. | `masters[].path_mappings` |
| `mount_check` | Latest mount check, or `null` before one has run. | — |

`selected_count` greater than `cached_count` means the cache has not caught up
yet (or files are missing); equal counts mean everything selected is cached.

#### `mount_check`

| Field | Meaning |
|---|---|
| `state` | `passed` (no findings), `warning` (only warnings) or `failed` (a fatal finding). |
| `checked_at` | When the check ran. |
| `checks_run` | Number of individual checks executed. |
| `elapsed_ms` | How long the check took. |
| `findings` | List of `{check, severity, detail}`. `severity` is `warn` or `fatal`. `check` is the check family (`coverage`, `mountinfo`, `root` or `runner`); `detail` is human-readable text. |

For example, a `coverage` warning such as "1 of 491 selected items are not in
the namespace" means one selected file has no path mapping or a duplicate path
(this is also why `actual_count` can be lower than `selected_count`). Other
`coverage` findings report files listed but unreadable (master offline and not
cached) or files with size 0.

### `reflections[]`

| Field | Meaning | YAML |
|---|---|---|
| `id`, `mount`, `master` | Reflection id, mount point and master id. | `reflections[].id`, `.mount`, `.master` |
| `mounted` | `true` while mounted. | — |

### `caches[]`

Policy caches (and the base information for staging caches).

| Field | Meaning | YAML |
|---|---|---|
| `id` | Cache id. | `caches[].id` |
| `path` | Directory on disk. | `caches[].path` |
| `size` | Total bytes of files in the cache. | — |
| `file_count` | Number of files in the cache. | — |

`size` and `file_count` come from scanning the directory and are refreshed at
most every `metrics.cache_stats_ttl`, so they can lag recent changes.

### `staging_caches[]`

Staging caches hold files copied on demand during playback. Counters are
*since start*.

| Field | Meaning |
|---|---|
| `id`, `path` | Cache id and directory (`caches[].id`, `caches[].path`). |
| `copies_started` | Background copies started. |
| `copies_completed` | Copies that finished successfully. |
| `copies_failed` | Copies that ended in an error. |
| `copies_cancelled` | Copies stopped before finishing (for example when playback ended or on shutdown). |
| `copies_skipped` | Requests that did not start a copy: backoff, busy, too large, no space, thread-spawn failure, or an active lease. |
| `copies_in_progress` | Copies running now. |
| `handles_swapped` | Open handles that were switched from reading the master to reading the staged copy mid-playback. |
| `bytes_copied` | Bytes copied into the staging cache. |
| `evictions` | Staged files removed to make room. |
| `promotions` | Staged files promoted into a policy cache. |
| `staged_files`, `staged_bytes` | Files and bytes currently in the staging cache. |
| `last_error` | Most recent error, or `null`. |
| `masters` | Per master: `id`, `idle_seconds`, `idle_deactivations` (same meaning as in [`masters[]`](#masters)). |

### `cache_validations`

An object keyed by cache id, filled in by the `validate cache` command; `{}`
until one has run.

| Field | Meaning |
|---|---|
| `checked_at` | When the last completed validation ran. |
| `files_checked`, `valid_files`, `invalid_files` | Files examined, passing, and failing. |
| `missing_files`, `size_mismatches`, `modified_mismatches`, `unreadable_files`, `permission_errors` | Breakdown of why files failed. |
| `last_attempt_at`, `last_attempt_outcome`, `last_attempt_message` | Latest attempt, its outcome and any error text. |

### `namespace_scans[]`

The latest scan of each reflection's master directory tree.

| Field | Meaning |
|---|---|
| `target` | What was scanned, as `reflection:<id>`. |
| `completed_at` | When it finished. |
| `outcome` | `success` or `failed`. |
| `entries_discovered` | Directory entries found. |
| `skipped_entries` | Entries skipped (for example excluded or unreadable). |
| `directory_cycles` | Directory cycles detected and not followed. |
| `error` | Error text, or `null`. |

### `playback_gate`

Counters for the [playback gate](AVAILABILITY.md#activation-triggers), which holds
reads of uncached files until a matching Jellyfin session authorizes them.
`matches_total`, `timeouts_total`, `poll_errors_total`,
`capacity_evictions_total` and `capacity_bypasses_total` are *since start*;
`pending`, `max_pending` and `oldest_wait_seconds` describe now.
`max_pending` is the aggregate configured capacity across registered mounts.

| Field | Meaning |
|---|---|
| `pending` | Reads currently held, waiting for a matching session. |
| `max_pending` | Aggregate configured pending-request capacity across registered mounts. |
| `oldest_wait_seconds` | How long the longest-waiting held read has waited; `0` when none. |
| `matches_total` | Held reads released because a session matched. |
| `capacity_evictions_total` | Pending requests evicted to admit a new request. |
| `capacity_bypasses_total` | Requests that bypassed the deferred gate because all pending entries were already activating. |
| `timeouts_total` | Held reads that gave up without a match. High values are expected while Jellyfin scans a library through a reflection (see [known issues](JELLYFIN_COMPATIBILITY.md#known-issues-and-untested-features)). |
| `poll_errors_total` | Failed polls of Jellyfin's `/Sessions`. |

### `io_stats`

Process-wide read and copy counters, *since start*. Times are cumulative
milliseconds spent in the operation, and each throughput is the matching byte
count divided by that cumulative time, that is, the average speed while
active, not bytes per wall-clock second.

| Field | Meaning |
|---|---|
| `files_copied`, `bytes_copied`, `copy_time_ms`, `copy_throughput_bytes_per_sec` | Policy-cache copies from master to cache. |
| `cache_reads`, `cache_read_bytes`, `cache_read_time_ms`, `cache_read_throughput_bytes_per_sec` | Reads served from caches. |
| `master_reads`, `master_read_bytes`, `master_read_time_ms`, `master_read_throughput_bytes_per_sec` | Reads served directly from the master. |
| `peak_active_copies`, `peak_active_cache_reads`, `peak_active_master_reads` | Highest number of those operations seen running at once. |
| `copy_errors`, `cache_read_errors`, `master_read_errors` | Failed operations of each kind. |

### `logging`

The current log level of each output. Levels start at `--log-level` and can be
changed while the process runs with `log level` (see
[Changing log levels at runtime](OPERATIONS.md#changing-log-levels-at-runtime)). Absent when
log control is unavailable.

| Field | Meaning |
|---|---|
| `console` | The stderr output. An object with the fields below. |
| `file` | The `--log-file` output: an object with the fields below, or `null` when no log file was configured. |
| `level` | Current level: `error`, `warn`, `info`, `debug` or `trace`. |
| `startup_level` | The level the process started with (`--log-level`); where `level` returns on `log level reset` or when a timed change expires. |
| `reverts_in_seconds` | Seconds until a timed level change reverts to `startup_level`; `null` when no revert is pending. |

Example: the file at `debug` for another ten minutes while the console stays at `info`.

```json
"logging": {
  "console": { "level": "info", "startup_level": "info", "reverts_in_seconds": null },
  "file": { "level": "debug", "startup_level": "info", "reverts_in_seconds": 600 }
}
```

### Example

An abbreviated response for a master that is offline between playbacks:

```json
{
  "state": "Running",
  "automatic_refresh_enabled": false,
  "next_scheduled_refresh_utc": null,
  "masters": [
    {
      "id": "jellyfin_main",
      "availability_state": "unavailable",
      "idle_deactivations": 5,
      "jellyfin_library_scan": { "enabled": true, "last_outcome": "succeeded" }
    }
  ],
  "views": [
    { "id": "view_main", "selected_count": 491, "cached_count": 482, "actual_count": 490 }
  ],
  "playback_gate": { "pending": 0, "matches_total": 1, "timeouts_total": 3830 }
}
```
