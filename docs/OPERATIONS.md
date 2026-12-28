# Operations

[Back to README](../README.md)

- [Running the daemon](#running-the-daemon)
- [Status socket and commands](#status-socket-and-commands)
- [What the commands do](#what-the-commands-do)
- [Operation history](#operation-history)
- [Changing configuration safely](#changing-configuration-safely)
- [Logging](#logging)
- [HTTP Metrics Interface](#http-metrics-interface)
- [Production operation](#production-operation)
- [Development operation](#development-operation)

## Running the daemon

```bash
jellyfin-policy-cache --config /etc/jellyfin-policy-cache/config.yaml
```

### Command-line options

| Option | Default | Effect |
|---|---|---|
| `--config <path>` | `config.yaml` | Configuration file. `reload full`, and `reload what-if` without a path, re-read this file |
| `--log-level <level>` | `info` | Startup level: `error`, `warn`, `info`, `debug`, `trace` (the `jellyfin_policy_cache` target) |
| `--log-file <path>` | none | Also write logs to this file, besides stderr. Appended to; created if missing |
| `--status-socket <path>` | `/tmp/jellyfin-policy-cache/status.sock` | Control socket |
| `--pid-file <path>` | none | Write the process ID; removed on exit. A stale file is replaced, one for a running process is not overwritten |
| `--no-startup-refresh` | off | Skip the startup refresh and population. Views still mount, and later refreshes work normally |
| `--auto-unmount-stale` | off | Before startup, unmount a stale mount on a configured view mountpoint, only if it belongs to that JPC view |
| `--http-listen <addr:port>` | disabled | Serve [HTTP metrics](#http-metrics-interface) |
| `--http-allowed-subnet <cidr>` | none | Allowed client subnet; required with `--http-listen` |
| `--http-metrics-path <path>` | `/metrics` | Metrics URL path |
| `--playback-read-delay`, `--playback-poll-interval` | `10s`, `5s` | See [playback gate timing](AVAILABILITY.md#playback-gate-timing-options) |

Command-line settings are read only at startup; restart to change them.

### Changing log levels at runtime

Console (stderr) and `--log-file` output have separate levels that you can change on a running process, without a restart or reload.

| Command | Effect |
|---|---|
| `log level` | Show the current and startup level of each sink, and the time left before a pending revert |
| `log level <level>` | Set both sinks (the console only, when no log file is configured) |
| `log level <level> console` | Set only the console output |
| `log level <level> file` | Set only the log file; fails if `--log-file` was not given |
| `log level <level> [console\|file\|all] <duration>` | Revert to the startup level after the duration (`30s`, `10m`, `2h`) |
| `log level reset [console\|file\|all]` | Return to the startup level now |

Levels are `error`, `warn`, `info`, `debug` and `trace`. A level applies to
JPC's own events (the `jellyfin_policy_cache` target), as `--log-level` does.

Typical use: start normally with `--log-file` at `info`, then raise only the
file when something needs a closer look, so the console stays readable:

```bash
echo "log level debug file 30m" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Notes:

- Give a duration whenever you raise a level for diagnosis. The level then
  returns to its startup value on its own and is not left on by accident. A
  later `log level` command for the same sink replaces a pending revert.
- `debug` and especially `trace` produce much more output, including on
  frequently used read paths, and the log file grows accordingly. Prefer
  `debug`, keep `trace` for short periods, and watch the file size.
- Every change and every automatic revert is itself logged at `warn` level so
  it can be found in the log afterwards.
- Levels are not persisted. A restart returns to `--log-level`.
- The log file can only be changed if it was opened at startup; a file cannot
  be attached to a running process.

## Status socket and commands

The daemon takes commands on a Unix socket, one newline-terminated command per connection:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

- The default socket directory `/tmp/jellyfin-policy-cache/` is created automatically with mode `0700`, and the socket has mode `0600`. For a custom path, choose a directory with suitable ownership; the account issuing commands must be able to reach it.
- Up to 32 connections are served at once, so `status` and `history` answer while a wake or shutdown runs. Two operations on one master still run one at a time.
- `master wake` and `master shutdown` reply when finished. `socat` gives up about half a second after sending, so use `socat -t 300` for them.

### Command reference

`help` prints the list built into your version.

| Command | What it does |
|---|---|
| `help` | Show socket command help |
| `status` | Current runtime status as JSON. See [Status reference](STATUS-REFERENCE.md) |
| `history [key=value ...]` | Recent operations. See [Operation history](#operation-history) |
| `refresh` | Reload the library, re-run selection rules, remove unselected cache files (within deletion limits) and populate |
| `refresh force` | Same, bypassing refresh lockout and reloading policy namespaces for unchanged views. Still rejected while a refresh is active |
| `refresh reflection [<id>] [force]` | Refresh all reflections or one; `force` makes a full scan. `refresh reflections` is an alias |
| `validate cache` | Check cached files against the master |
| `evict` | Enforce cache storage limits |
| `cache reconcile` | Remove files no longer selected, without refreshing, within deletion limits |
| `cache reconcile force` | Same, bypassing only the percentage deletion limits |
| `reload what-if [<path>]` | Preview a reload of the startup `--config` file, or of `<path>` |
| `reload full` | Apply a full configuration reload |
| `reload full force` | Apply a forced full reload. It does not bypass deletion limits |
| `availability status` | Master availability states |
| `master wake <id>` | Run the wake path and verify readiness |
| `master online <id>` | Test readiness and clear the manual-offline setting if ready |
| `master offline <id>` | Set the manual-offline setting without running shutdown |
| `master shutdown <id>` | Run the shutdown command and confirm it |
| `log level` | Show console and file log levels |
| `log level <level> [console\|file\|all] [duration]` | Change a level at runtime; `duration` reverts it |
| `log level reset [console\|file\|all]` | Return to the startup level |

### Queued commands

`refresh`, `validate cache`, `evict`, `cache reconcile` and `reload` commands are queued. An `accepted` reply (for example `refresh accepted`, `cache validation accepted`, `cache eviction maintenance accepted`, `cache reconciliation accepted`, `cache reconciliation force accepted`, `reload what-if accepted`, `reload full accepted`) means queued, not finished. Follow progress in `status` and the logs.

## What the commands do

### Refresh

Reloads the library, re-runs the selection rules, **removes policy-cache files that are no longer selected** (within each tier's `max_reconciliation_deletion_percentage`) and populates within the cache limits. Caches that depend on a failed or manually offline master are left untouched.

Only one refresh runs at a time, followed by a configurable lockout:

```text
refresh request ignored: refresh is already active (running for 12s)
refresh request ignored: refresh lockout active (42s remaining)
```

`refresh force` skips only the lockout, and reloads policy namespaces even for views whose selection is unchanged. It is still rejected while a refresh is active, or if the queue is full.

### Validate cache

Checks cached files against the master's metadata (missing files, size and modification-time mismatches, unreadable files, permission errors). It copies nothing. Results appear in `status`:

```json
"cache_validations": {
  "cache_main": {
    "files_checked": 25,
    "valid_files": 24,
    "invalid_files": 1,
    "missing_files": 1,
    "size_mismatches": 0,
    "modified_mismatches": 0,
    "unreadable_files": 0,
    "permission_errors": 0
  }
}
```

### Evict

Enforces storage limits (size, free space, file count). It does not select or populate, and it does not remove files just because they are unselected. Empty parent directories of removed files are pruned, best effort, up to but not including the cache root.

### Cache reconcile

Removes files no longer required by the active selections, without reloading the library or configuration and without populating.

- The deletion percentage applies to each cache tier separately. `cache reconcile force` bypasses that percentage and nothing else: unresolved-selection checks, shared-cache dependency protection, physical cache-root validation and global preflight still apply.
- All tiers must pass preflight before any tier deletes.
- It is not transactional. Filesystem errors or concurrent changes can leave a partial result, so check the logs.
- Staged files follow [their own rules](CONFIGURATION.md#staging-cache-maintenance).

### Reload what-if

Checks a configuration without applying it: does the YAML validate, are masters and caches valid, what would views select, what cache sizes would result, and would mounts change.

```bash
echo "reload what-if" | socat - /tmp/jellyfin-policy-cache/status.sock
echo "reload what-if /path/to/new-config.yaml" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Without a path it reads the startup `--config` file. A path applies to that preview only.

### Reload full

Applies the startup `--config` file without restarting. It can re-evaluate selections; add, update and remove views; move mountpoints; rebuild namespaces; mount and unmount; and update status. It does not populate caches.

- Reflection `staging_cache` additions, changes and removals are applied. If a newly referenced cache is not initialized, that reflection keeps its current one and the reload reports an error.
- Staging cache limits and copy settings update in place. A changed `path` creates a new cache object (copies on the old one finish or cancel on their own). The reload fails before changing any view if a staging directory cannot be created.
- Startup-only, so a reload does not apply them: command-line settings, `metrics.token_file` and `metrics.cache_stats_ttl`.
- `reload full force` forces the reload. It is **not** `cache reconcile force` and does not bypass deletion limits.

## Operation history

`history` lists the 100 most recent top-level operations since startup, newest
first. The history is held in memory: a restart clears it, a reload keeps it.

```bash
echo "history count=20 event=refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

```text
ID    LOCAL START                UTC START             EVENT      TRIGGER        DURATION  STATUS     COPIED  FAILED  NOTE
3     2026-12-25 13:40:42 -0800  2026-12-25T21:40:42Z  refresh    socket             1.5s  partial         0       1  1 file(s) failed
```

Parameters are optional and can be given in any order. A comma list matches any
of its values, different parameters must all match, and `count` applies after
filtering.

| Parameter | Values | Default |
|---|---|---|
| `format` | `text`, `json` (one object per event per line) | `text` |
| `count` | 1-100 | 100 |
| `event` | `startup`, `reload`, `refresh`, `snapshot`, `reconcile`, `validate` | all |
| `status` | `running`, `success`, `partial`, `failed`, `skipped`, `rejected`, `cancelled` | all |
| `trigger` | `startup`, `socket`, `schedule`, `read_activity`, `playback`, `staging_copy` | all |
| `since` | a number followed by `s`, `m`, `h` or `d` | since startup |

- Jellyfin library scans, media-info repair and follow-up tasks appear as
  indented lines (`steps` in JSON) under their event. A failed step makes the
  event `partial`; a skipped step does not.
- A library snapshot refresh is one event per master and stays `running` until
  the main runtime has applied it, including cache copies.
- `COPIED` and `FAILED` count rule-based cache copies. They show `-` when the
  operation does not copy. Staging copies are not included, and a file that a
  cache tier declines because of its limits is not counted as failed.
- `reload what-if` is listed as a `reload` marked `what-if preview`. `evict`
  and master commands are not listed.
- Local time uses the system time zone of the daemon.

## Changing configuration safely

```bash
SOCK=/tmp/jellyfin-policy-cache/status.sock
echo "reload what-if /path/to/new-config.yaml" | socat - "$SOCK"  # preview, then read the log
# copy the new file over the startup --config path
echo "reload full"    | socat - "$SOCK"   # apply
echo "status"         | socat - "$SOCK"   # check views, tiers and counts
echo "refresh"        | socat - "$SOCK"   # populate
echo "validate cache" | socat - "$SOCK"   # optional: check cached files
```

If a refresh or `cache reconcile` is blocked by the deletion percentage, check that the proposed deletions are right before running `cache reconcile force`.

## Logging

Logs go to stderr, and also to `--log-file` if given. Under systemd:

```bash
journalctl -u jellyfin-policy-cache.service -f
```

For troubleshooting, start with `--log-level debug` (and `tail -f` the log file), or [raise the level at runtime](#changing-log-levels-at-runtime).

## HTTP Metrics Interface

Prometheus text-format metrics over plain HTTP, disabled unless `--http-listen` is given.

```bash
jellyfin-policy-cache \
  --http-listen 192.168.1.10:9108 \
  --http-allowed-subnet 192.168.1.0/24

curl http://192.168.1.10:9108/metrics
```

| Setting | Rules |
|---|---|
| Listen address | A socket address, IPv4 or IPv6 syntax; no default. `0.0.0.0` binds all IPv4 interfaces |
| Allowed subnet | Mandatory. IPv4 CIDR with a prefix length, normalized to the network address (`192.168.23.45/16` allows `192.168.0.0/16`). Others get `403 Forbidden` |
| Path | `--http-metrics-path`, for example `/internal/prometheus`. Absolute and unambiguous: no query, fragment, trailing slash, spaces or traversal |
| Requests | `GET` only. Other paths get `404`, other methods `405` |

IPv6 clients, including IPv4-mapped addresses, are always denied.

### Cache statistics refresh interval

Cache size and file counts come from one directory walk per cache, reused until `metrics.cache_stats_ttl` expires (default `5s`; must be non-zero).

```yaml
metrics:
  cache_stats_ttl: "5s"
```

### Optional bearer-token authentication

```yaml
metrics:
  token_file: metrics.token
```

A relative path is resolved from the configuration file's directory. The file holds a single printable ASCII token, readable only by the service account and administrators:

```bash
umask 077
openssl rand -hex 32 > metrics.token
chmod 600 metrics.token

curl -H "Authorization: Bearer $(cat metrics.token)" http://192.168.1.10:9108/metrics
```

Every request then needs exactly one `Authorization: Bearer` header. The token is read once at startup (and not loaded if HTTP is disabled); restart after changing it. Keep it out of logs, command lines and public files.

### Exposed metric series

The endpoint currently exposes the following 66 series:

```text
# Build and process
jpc_build_info
jpc_process_pid
jpc_process_start_time_seconds
jpc_process_state
jpc_process_up
jpc_process_uptime_seconds
jpc_process_lifetime_peak_active_cache_reads
jpc_process_lifetime_peak_active_copies
jpc_process_lifetime_peak_active_master_reads

# Cache
jpc_cache_files
jpc_cache_size_bytes
jpc_cache_stats_errors_total
jpc_cache_stats_last_success_timestamp_seconds
jpc_cache_validation_files
jpc_cache_validation_last_attempt_timestamp_seconds

# Cache reads
jpc_cache_read_bytes_total
jpc_cache_read_errors_total
jpc_cache_reads_total
jpc_cache_read_throughput_bytes_per_second
jpc_cache_read_time_seconds_total

# Copy operations
jpc_bytes_copied_total
jpc_copy_errors_total
jpc_copy_throughput_bytes_per_second
jpc_copy_time_seconds_total
jpc_files_copied_total

# Master reads and availability
jpc_master_availability
jpc_master_idle_deactivations_total
jpc_master_idle_seconds
jpc_master_manual_offline
jpc_master_orchestrator_started
jpc_master_read_bytes_total
jpc_master_read_errors_total
jpc_master_reads_total
jpc_master_read_throughput_bytes_per_second
jpc_master_read_time_seconds_total

# Namespace scans and reconciliation
jpc_namespace_scan_directory_cycles
jpc_namespace_scan_entries
jpc_namespace_scan_last_completed_timestamp_seconds
jpc_namespace_scan_skipped_entries
jpc_namespace_scan_success
jpc_reconciliation_blocked_by_deletion_limit

# Playback gate
jpc_playback_gate_pending
jpc_playback_gate_max_pending
jpc_playback_gate_oldest_wait_seconds
jpc_playback_gate_matches_total
jpc_playback_gate_timeouts_total
jpc_playback_gate_poll_errors_total
jpc_playback_gate_capacity_evictions_total
jpc_playback_gate_capacity_bypasses_total

# Staging caches (labeled by cache; master idle time also by master)
jpc_staging_bytes
jpc_staging_bytes_copied_total
jpc_staging_copies_cancelled_total
jpc_staging_copies_completed_total
jpc_staging_copies_failed_total
jpc_staging_copies_in_progress
jpc_staging_copies_skipped_total
jpc_staging_copies_started_total
jpc_staging_evictions_total
jpc_staging_files
jpc_staging_handles_swapped_total
jpc_staging_master_idle_seconds
jpc_staging_promotions_total

# Views
jpc_view_actual_files
jpc_view_cached_files
jpc_view_mounted
jpc_view_selected_files
```

Playback-gate gauges are aggregated across registered mounts.
`jpc_playback_gate_max_pending` is the sum of the configured per-mount
capacities; reflection mounts contribute the default capacity of `4`.
`jpc_playback_gate_capacity_evictions_total` counts pending requests evicted
to admit a new request. `jpc_playback_gate_capacity_bypasses_total` counts
requests that bypassed the deferred gate because all pending entries were
already activating and could not safely be evicted.
`jpc_playback_gate_matches_total` counts eligible pending requests matched to
active Jellyfin sessions, not successful activations.
`jpc_playback_gate_poll_errors_total` increments once per failed `/Sessions`
call for a master.

`jpc_master_idle_seconds` and `jpc_staging_master_idle_seconds` are absent
while the master holds active file leases. Staging counters reset when the
process restarts. The `status` socket output includes a `staging_caches` array
with the same figures plus `last_error` and the masters each staging cache
serves (with `idle_seconds`).

Staging metrics describe temporary copies only; a staged file has not been selected or populated into a policy cache.

### Prometheus scrape configuration

```yaml
scrape_configs:
  - job_name: jellyfin-policy-cache
    scrape_interval: 30s
    static_configs:
      - targets:
          - 192.168.1.10:9108
    # Include this block only when metrics.token_file is configured.
    authorization:
      type: Bearer
      credentials_file: /path/to/metrics.token
```

Use your server's address. Prometheus's source IP must be inside the allowed subnet. Reload Prometheus and check that the target is **UP**.

### Network security

- The token and metrics travel unencrypted, so a bearer token can be captured by anyone who sees the traffic. Across untrusted networks use a VPN or a TLS reverse proxy, and never expose the endpoint to the internet.
- The subnet check is made by the application and does not replace a firewall. Bind to the intended LAN address rather than `0.0.0.0`, restrict the subnet, use a token and protect its file.
- Behind Docker bridge NAT, clients may all appear as the gateway address, which makes the subnet check weak per client; the token still applies.

## Production operation

Run the installed release binary (for example `/usr/local/bin/jellyfin-policy-cache`) under systemd. Copy [`jpc-systemd.sample.service`](../jpc-systemd.sample.service) to `/etc/systemd/system/jellyfin-policy-cache.service`, review every path, account, mount dependency and network setting, then run `systemctl daemon-reload`.

About the sample:

- `Type=notify`: JPC reports READY after its filesystems have mounted.
- `WorkingDirectory` sets where `config.yaml` is found: `/etc/jellyfin-policy-cache/config.yaml`.
- systemd creates `RuntimeDirectory` (status socket) and `LogsDirectory` (PID and log files), owned by the service account.
- It passes `--no-startup-refresh` and `--auto-unmount-stale`.
- It serves metrics on `192.0.2.10:9876` to `192.0.2.0/24`. These are documentation-only addresses: replace them, or remove both HTTP options. Read [SECURITY.md](../SECURITY.md) first.
- `Before=jellyfin.service` only orders startup. If Jellyfin must require JPC, add a drop-in to the Jellyfin unit with `Requires=jellyfin-policy-cache.service` and `After=jellyfin-policy-cache.service`, adapted to your unit name and failure behavior, and reload systemd.

The socket path under systemd differs from the default; check the unit's `--status-socket`:

```bash
systemctl status jellyfin-policy-cache
echo "status" | socat - /run/jellyfin-policy-cache/jellyfin-policy-cache.sock
```

### Storage ownership and permissions

The `User`/`Group` account must own the cache and snapshot directories and their contents, and be able to traverse their parents. JPC restricts permissions on content it creates, but does not repair existing content, so secure older storage yourself.

For ordinary directory paths, the following commands set ownership and
permissions recursively. First inspect the configured paths with `namei -l`.
If a configured path is a symlink, resolve its target before applying these
commands. Do not apply them to unrelated mount-point ancestors.

```bash
CACHE=/path/to/cache
SNAPSHOTS=/path/to/snapshots
OWNER=jellyfin-policy-cache:jellyfin-policy-cache

sudo chown -R "$OWNER" "$CACHE" "$SNAPSHOTS"
sudo find "$CACHE" "$SNAPSHOTS" -type d -exec chmod 0700 {} +
sudo find "$CACHE" "$SNAPSHOTS" -type f -exec chmod 0600 {} +
```

Change `OWNER` to match the unit.

## Development operation

```bash
cargo run                # or: cargo run --release
cargo build --release
cargo test               # or: cargo test --release
```

Use separate configuration, cache paths and mountpoints from production (for example under `~/jellyfin-policy-cache/`, not `/media/jpc-main`), and never point a development configuration at production mountpoints.
