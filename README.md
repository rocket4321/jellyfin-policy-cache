# Jellyfin Policy Cache

[![CI](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/ci.yml/badge.svg)](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/ci.yml)
[![Jellyfin Compatibility](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/jellyfin-compatibility.yml/badge.svg)](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/jellyfin-compatibility.yml)
[![Latest Release](https://img.shields.io/github/v/release/rocket4321/jellyfin-policy-cache)](https://github.com/rocket4321/jellyfin-policy-cache/releases)
[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue.svg)](LICENSE)

`jellyfin-policy-cache` is a Rust-based FUSE filesystem and cache manager for Jellyfin media libraries.

It presents a virtual filesystem to apps, primarily Jellyfin, while maintaining a local cache of selected media files. Selection is driven by configurable policies and rules rather than solely by the Jellyfin database.

A **view** exposes a policy-selected subset of a master library. A **reflection**
exposes a configured master path through an independent, read-only FUSE
filesystem, without creating policy-cache selections.

JPC is intended for media servers whose libraries may be larger than their
always-available local storage. Selection rules can anticipate demand using
Recently Added items, Next Up episodes, season episodes, and other criteria.
Selected files can be populated into policy caches, while an unavailable master
(for example, a NAS or removable USB drive) can be activated when required by
the configured availability policy.

Staging caches provide temporary local copies of files accessed on demand.
Views and reflections can use staging caches to serve subsequent reads locally
after a background copy completes. Staging is separate from policy-cache
selection and placement: staged files do not become policy-cache entries unless
they are later promoted because a file is selected by a view's policy.

The project is intended for Jellyfin administrators who want policy-driven
local media caching, controlled access to intermittently available master
storage, or additional virtual filesystem layouts for other clients.

The system supports:

- Jellyfin library discovery
- Policy-based media selection
- Multiple masters, caches, and views
- FUSE virtual filesystems
- Offline master operation for cached files
- Cache population
- Cache validation
- Cache eviction/maintenance
- Runtime status reporting
- Runtime refresh
- Configuration validation without applying changes
- Full runtime configuration reload
- I/O statistics
- Mount validation
- Persistent stable inode assignment within a running filesystem

## Quick start

1. Install the `jellyfin-policy-cache` executable using the release or build
   procedure appropriate to your host.
2. Create a YAML configuration file. Start with the master, path mappings,
   cache definitions, and at least one view or reflection. See
   [Configuration](#2-configuration) for the complete schema and examples.
3. Check the configuration and startup requirements before connecting Jellyfin
   to the new mountpoints.
4. Start JPC with an explicit configuration path:

   ```bash
   jellyfin-policy-cache --config /etc/jellyfin-policy-cache/config.yaml
   ```

5. Verify the process and mounted filesystems using the configured runtime
   socket:

   ```bash
   echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
   ```

6. Confirm that the reflected or viewed paths expose the expected files.
   Configure Jellyfin to use the JPC mountpoints only after verifying them.
7. For service-managed deployments, order Jellyfin after JPC and ensure the
   master and cache filesystems are mounted before JPC starts. See
   [Production Operation](#17-production-operation) and
   [FUSE Mounts](#18-fuse-mounts).

The socket path above is the documented default; use your configured path if
`--status-socket` overrides it.

## Contents

- [1. Basic Architecture](#1-basic-architecture)
- [2. Configuration](#2-configuration)
- [3. Starting the Application](#3-starting-the-application)
- [4. Command-Line Options](#4-command-line-options)
- [5. Runtime Socket](#5-runtime-socket)
- [6. Socket Commands](#6-socket-commands)
- [7. `status`](#7-status)
- [8. `refresh`](#8-refresh)
- [9. `validate cache`](#9-validate-cache)
- [10. `evict`](#10-evict)
- [11. `reload what-if`](#11-reload-what-if)
- [12. `reload full`](#12-reload-full)
- [13. Typical Cache Workflow](#13-typical-cache-workflow)
- [14. Changing Configuration Safely](#14-changing-configuration-safely)
- [15. Monitoring Logs and Metrics](#15-monitoring-logs-and-metrics)
- [16. Development Operation](#16-development-operation)
- [17. Production Operation](#17-production-operation)
- [18. FUSE Mounts](#18-fuse-mounts)
- [19. Offline Master Behavior](#19-offline-master-behavior)
- [20. Cache Limits](#20-cache-limits)
- [21. Understanding `status`](#21-understanding-status)
- [22. Common Operational Mistakes](#22-common-operational-mistakes)
- [23. Quick Command Reference](#23-quick-command-reference)
- [24. Command Semantics at a Glance](#24-command-semantics-at-a-glance)
- [25. Recommended Operational Sequence](#25-recommended-operational-sequence)
- [26. Current Socket Interface](#26-current-socket-interface)
- [27. Jellyfin Compatibility](#27-jellyfin-compatibility)

---

# 1. Basic Architecture

The system has three important concepts:

## Master

A **master** is the authoritative media storage location.

For a Jellyfin master, the application obtains the library inventory from Jellyfin and maps Jellyfin paths to local filesystem paths.

Example:

```text
Jellyfin
   │
   ▼
Master
/media/Movies/Example.mkv
```

## Cache

A **cache** contains local copies of selected files.

The cache is populated from the master according to the active selection.

```text
Master
   │
   │ copy selected files
   ▼
Cache
```

## View

A **view** is the FUSE filesystem presented to Jellyfin.

A view has:

- a mountpoint
- a master
- a cache
- selection rules
- optional limits

For example:

```text
/media/jpc-main
        │
        ▼
   FUSE view_main
      /Movies
      /TV
```

The view exposes the selected namespace while transparently choosing between cache and master storage when a file is opened.

---

# 2. Configuration

The application is configured through a YAML file. Configuration is divided into master sources, cache storage, virtual filesystem views, selection rules, refresh behavior, library snapshots and retries, reflections, and master availability orchestration. Configuration structs reject unknown keys, so misspelled or unsupported YAML fields cause configuration loading to fail instead of being silently ignored.

## 2.1 Top-level options

The following top-level keys are supported:

| Key | Required | Description |
|---|---|---|
| `masters` | Yes | Master media sources and their path mappings |
| `caches` | Yes | Cache storage locations and placement policies |
| `cache_order` | No | Optional global cache priority order; defaults to cache declaration order |
| `views` | Yes | Virtual filesystem views, selection rules, and view limits |
| `refresh` | Yes | Automatic and read-triggered refresh behavior |
| `availability` | No | Global master availability and readiness settings; disabled by default |
| `reflections` | No | Additional reflected filesystem mounts; defaults to an empty list |
| `share_cached_files_across_views` | No | Controls whether cached files may be shared across views; defaults to `false` |
| `library_snapshots` | No | Persistent library snapshot configuration; defaults to disabled |
| `library_retry` | No | Library loading retry configuration; uses built-in defaults when omitted |
| `metrics` | No | Metrics endpoint settings, including cache-statistics TTL and optional token file |
| `access` | No | Global default FUSE access policy. Defaults to `all`. |

A minimal configuration has the following overall structure:

```yaml
masters: []
caches: []
views: []

refresh:
  interval: "0"

availability:
  enabled: false
  auto_refresh_after_staging_copy: false  

reflections: []

share_cached_files_across_views: false

library_snapshots:
  enabled: false
  path: "/var/lib/jellyfin-policy-cache/snapshots"

library_retry:
  initial_delay: "15s"
  max_delay: "10m"
  multiplier: 2.0
  max_attempts: 0
  timeout: "0s"
```

The `library_snapshots` and `library_retry` sections may be omitted entirely. If `library_snapshots` is supplied, both `enabled` and `path` are required; `refresh_interval` is optional and defaults to `6h`. The default snapshot configuration is disabled and uses `./snapshots` as its directory.

### Access policies

The optional top-level `access` setting defines the default access policy for
FUSE views and reflections. It defaults to `all`.

Supported presets:

- `owner` — allow the FUSE mount owner.
- `root-and-owner` — allow root and the FUSE mount owner.
- `all` — allow all users.

An explicit UID allowlist can also be used:

```yaml
access:
  users: [1000, 1001]
```

Only the listed Linux UIDs are allowed. Root (UID 0) is always permitted with an explicit UID allowlist. The list must contain at least one UID. Group-based access rules are not supported.

For non-root JPC processes, the `all` and explicit `users` policies require
FUSE's `user_allow_other` setting. Ensure `/etc/fuse.conf` contains an
uncommented line with exactly `user_allow_other`, then restart JPC. Without
that setting, FUSE rejects mounts that request `allow_other`. The `owner` and
`root-and-owner` presets do not require it.

**Security note:** `access: all` allows any local user to access and read files
exposed by the mount; it does not restrict access to the Jellyfin service
account. Normal Unix file permission checks still apply to the files exposed
through the mount. Use `owner`, `root-and-owner`, or an explicit UID allowlist
when access should be restricted.

Views and reflections can override the global policy with their own access setting. For example:

```yaml
access: owner

views:
  - id: main
    mount: /media/main
    master: jellyfin_main
    cache: cache_main
    access:
      users: [1000, 1001]
```
The uid and gid settings on a view are separate: they control virtual filesystem entry ownership, not which users may access the mount.

## 2.2 Masters

A master represents an authoritative media source. The current supported master type is `jellyfin`.

```yaml
masters:
  - id: jellyfin_main
    type: jellyfin

    jellyfin:
      url: "http://jellyfin:8096"
      api_key: "YOUR_API_KEY"
      user_id: "YOUR_USER_ID"
      request_timeout: "60s"

    path_mappings:
      - jellyfin: "/media"
        local: "/media/exfat3-ro"

    availability:
      enabled: false
      activation: []
```

### Master fields

| Field | Required | Description |
|---|---|---|
| `id` | Yes | Unique master identifier |
| `type` | Yes | Master type; currently `jellyfin` |
| `jellyfin` | Yes | Jellyfin connection settings |
| `jellyfin.url` | Yes | Jellyfin server URL |
| `jellyfin.api_key` | Yes | Jellyfin API key |
| `jellyfin.user_id` | Yes | Jellyfin user ID used for library and Next Up operations |
| `jellyfin.request_timeout` | No | HTTP request timeout; defaults to `60s` |
| `path_mappings` | No | Maps Jellyfin-visible paths to local filesystem paths |
| `exclude` | No | Mapping-root-relative paths omitted from namespace scans, including everything beneath them (for example `lost+found`). Each entry must be a non-empty relative path with no `.` or `..` components, and entries must be unique |
| `availability` | No | Per-master activation and lifecycle command settings |

`request_timeout` must be greater than zero and no greater than 300 seconds.

Each `path_mappings` entry contains:

- `jellyfin`: the path as represented by Jellyfin.
- `local`: the corresponding path on the host filesystem.

Path mappings allow the application to translate Jellyfin library paths into paths on the master filesystem.

Namespace and reflection scans follow symbolic links. A symlink within a mapping can therefore cause files or directories outside the mapping's local root to be included under the symlink's virtual path. Broken or inaccessible symlinks are skipped. Canonical-directory tracking prevents cycles and repeated directory traversal, but does not enforce containment within the mapping root. Path mappings are therefore not a filesystem security boundary.

## 2.3 Caches

A cache defines a filesystem location used to store locally available media files.

```yaml
caches:
  - id: cache_ssd
    path: "/media/ssd/jellyfin-cache"

    placement: fallback
    allow_duplicates: false

    # Maximum percentage of existing cache files reconciliation may delete.
    # Defaults to 50; use 100 or "disabled" for no percentage restriction.
    max_reconciliation_deletion_percentage: 50

    limits:
      maximum_size: "500GiB"
      minimum_free_space: "20GiB"
      maximum_file_size: "50GiB"
      limit: 1000
```

### Global cache order

`cache_order` is an optional top-level list defining the global priority of configured caches.

```yaml
cache_order:
  - cache_ssd
```

- When specified, the list must contain every configured cache ID exactly once.
- Unknown IDs, duplicate IDs, or omitted configured caches are invalid.
- When omitted, the declaration order under top-level `caches:` is used.
- Global priority does not add cache membership to a view. Each view can use only its own configured cache tiers.


### Cache fields

| Field | Required | Description |
|---|---|---|
| `id` | Yes | Unique cache identifier |
| `path` | Yes | Cache directory |
| `placement` | No | Placement policy: `fallback` or `independent`; defaults to `fallback` |
| `allow_duplicates` | No | Controls whether duplicate placement is permitted; defaults to `false` |
| `max_reconciliation_deletion_percentage` | No | Maximum percentage of existing files reconciliation may delete in one pass; defaults to `50` |
| `limits` | No | Optional cache storage limits |
| `role` | No | `policy` (default) or `staging`; see [Staging caches](#staging-caches) |
| `staging` | No | Staging-only settings; rejected on `policy` caches |

**Filesystem permissions.** Newly created cache directories use mode `0700`;
newly created cache files, including temporary copy files, use mode `0600`.
This applies to both policy and staging caches. Existing cache directories
and files are not automatically chmod'ed or migrated at startup.

The configured cache root may be a symlink. Symlinked directories below the
cache root are rejected when JPC creates or manages cache files.

### Staging caches

A cache with `role: staging` holds files that are copied **on demand** while a
master is being read. It supports the same `path`, `limits`, and
`max_reconciliation_deletion_percentage` options as other caches. `placement`
and `allow_duplicates` have no meaning for staging caches and are ignored.

```yaml
caches:
  - id: staging_main
    path: /mnt/ssd/jpc-staging
    role: staging
    limits:
      maximum_size: 300GiB
      minimum_free_space: 50GiB
    staging:
      copy_rate_limit: 80MiB          # aggregate per second; default unlimited
      max_concurrent_copies: 1        # default 1
      on_all_handles_closed: finish   # finish (default) or cancel
      failure_backoff: 10m            # default 10m
```

| `staging` field | Default | Description |
|---|---|---|
| `copy_rate_limit` | none | Aggregate copy throughput limit for the cache, as a size per second |
| `max_concurrent_copies` | `1` | Simultaneous demand copies; further files keep streaming from the master |
| `on_all_handles_closed` | `finish` | When every handle that triggered a copy closes: `finish` completes the copy so the next read is served from staging, `cancel` abandons it |
| `failure_backoff` | `10m` | How long a failed copy suppresses new attempts for the same file |

These settings belong to the cache, not the view, because several views can
share one staging cache.

**How it works**

1. A view checks its policy-cache tiers and staging cache before reading from the master. A reflection checks its configured staging cache; reflections do not use policy caches.
2. For an uncached read on a **reflection with a configured staging cache**, JPC's playback gate can defer the master read while checking Jellyfin `/Sessions`. Views do not use the playback gate. A pending reflection read is eligible for playback-triggered activation only when the session's `NowPlayingItem.Path` exactly matches the requested Jellyfin path for the same master and `PlayState.IsPaused` is `false`.
3. When a matching session is found, JPC can activate the master only if global availability and the master's availability are enabled and its activation triggers include `playback-match`. A manual-offline override prevents automatic activation. Failed session polling does not authorize a master open.
4. Once the master is available, JPC opens the file and retains a master lease in the FUSE handle. A staging copy is started or joined only when a current, unpaused Jellyfin session for the same master has a `NowPlayingItem.Path` exactly matching the file's requested Jellyfin path. This staging authorization check also applies to ordinary FUSE reads; those reads are not deferred while waiting for a session. Staging begins only after the actual file size matches the indexed master-file size. The staging worker acquires a separate master lease for the duration of its copy.
5. When the copy completes, open handles for the file are switched to the staged copy. Reads are positional, so the reading process is not interrupted. Reads already in progress against the master finish before the corresponding handle releases its master lease.
6. Once all dependent file leases have been released, the master becomes eligible for automatic idle deactivation if JPC automatically activated it and automatic shutdown is enabled. The optional `shutdown.idle_delay` controls the grace period before deactivation. When omitted, the delay defaults to 60 seconds.

A playback session must match the exact requested path; a different file, paused session, or session belonging to another master cannot authorize a deferred read or staging copy. Failed or stale `/Sessions` data never authorizes staging. Ordinary reads and background scans continue to access the master normally, but do not start staging copies unless the exact active-session check succeeds.

**Eviction** is by least-recent read access. Access time is recorded
explicitly (not through filesystem `relatime`/`noatime` behavior) at open and
close, at most once per minute per file. Modification time is never changed,
because it is the validity marker for the copy. Files with open handles and
files being copied are never evicted. When a new copy cannot fit, it is skipped
and the file keeps streaming from the master.

**Reconciliation** never removes staged files because they are not selected.
It removes staged copies that no longer match the master's size or modification
time (subject to the cache's deletion percentage limit; nothing is removed for
masters that failed to load or files absent from the inventory) and then
enforces `limits`. Staged copies are never counted as protecting a policy cache
file from eviction.

**Promotion.** When a rule later selects a staged file, population promotes it
into the policy cache instead of copying from the master: the file is renamed
when both caches are on the same filesystem, otherwise copied and then removed
from staging. The staged copy must match the master's size and modification
time, and the master's file metadata must be readable.

**Directories.** A staging cache's directory must not equal, contain, or sit
inside any other cache's directory.

### Cache limits

| Field | Description |
|---|---|
| `maximum_size` | Maximum total cache size |
| `minimum_free_space` | Minimum free space to preserve on the cache filesystem |
| `maximum_file_size` | Maximum size of an individual file eligible for this cache |
| `limit` | Maximum number of files |

Size values are expressed as human-readable quantities, for example `500GiB`, `20GiB`, or `1TiB`.

### Cache placement policies

- `fallback`: the cache is a fallback tier. Once an eligible placement succeeds, later fallback tiers are not used for that placement.
- `independent`: the cache can be populated independently of other tiers, allowing placement to continue to subsequent tiers.
- `allow_duplicates`: controls whether duplicate copies are permitted across cache placements. Its default is `false`.

The `placement` policy and `allow_duplicates` setting are separate controls. A cache's placement policy determines how the tier participates in placement; `allow_duplicates` controls duplicate placement.

### Cache reconciliation deletion limit

`max_reconciliation_deletion_percentage` controls how many existing files a manual cache reconciliation may remove from this cache tier in one pass.

Accepted values:

- An integer from `0` through `100`.
- The exact string `"disabled"` to disable the percentage restriction.
- `100` also disables the percentage restriction.
- If omitted, the default is `50`.

The allowed deletion count is calculated using the floor of the initial cached-file count multiplied by the configured percentage.

For example, with a 50% limit:

| Initial cached files | Maximum permitted deletions |
|---:|---:|
| 1 | 0 |
| 2 | 1 |
| 3 | 1 |
| 10 | 5 |
| 100 | 50 |

The limit is evaluated independently for each cache tier.

The percentage applies to proposed deletions, not cache additions. Files still required by another active view using shared-cache inventory are excluded from deletion candidates.

A value of `0` prevents normal reconciliation from deleting files. The explicit `cache reconcile force` command bypasses the percentage restriction.

An unresolved selection or failed tier preflight aborts explicit reconciliation before eviction begins. All active tiers must pass preflight before any tier starts deleting files.

The eviction phase is not transactional. Filesystem errors during execution can still result in partial deletion; these errors are reported in the application logs.

## 2.4 Views

A view defines a virtual filesystem mount and the media-selection policy exposed through it.

```yaml
views:
  - id: view_main
    mount: "/media/jpc-main"

    master: jellyfin_main
    cache: cache_ssd

    namespace: policy

    uid: 1000
    gid: 1000

    access:
      users: [1000, 1001]    

    # Optional list of cache IDs available to this view.
    # Priority comes from the global cache_order, not this list's order.
    # If omitted, only the primary cache is available.
    cache_tiers:
      - cache_ssd
      - cache_hdd

    # Optional reference to another configured view.
    selection_from: view_source

    limits:
      maximum_size: "500GiB"
      maximum_file_size: "50GiB"
      limit: 100

    rules: []
```

### View fields

| Field | Required | Description |
|---|---|---|
| `id` | Yes | Unique view identifier |
| `mount` | Yes | Filesystem mountpoint |
| `master` | Yes | ID of the master used by the view |
| `cache` | Yes | Primary cache ID |
| `namespace` | No | Namespace mode; defaults to `policy` |
| `uid` | No | Owner UID presented by the view; defaults to `1000` |
| `gid` | No | Owner GID presented by the view; defaults to `1000` |
| `cache_tiers` | No | Cache membership list defining which caches are available to the view |
| `selection_from` | No | Reference to another configured view |
| `limits` | No | Optional view-level selection limits |
| `rules` | Yes | Media-selection rules |

### Namespace modes

- `policy`: exposes the namespace constructed from the view's selection policy. This is the default.
- `all_master`: exposes the full master namespace rather than limiting the namespace to policy-selected items.

### Cache tiers

`cache_tiers` specifies the cache membership available to a view. It does not
define cache priority; priority is determined by the global `cache_order`.

- If omitted, the view uses its primary `cache` only.
- If specified, the list must not be empty.
- Cache IDs must be unique within the list.
- Every listed ID must refer to a configured cache.
- The order of IDs in this list does not determine placement priority.

The effective tier order for a view is the global cache order filtered to
include only caches listed in that view's `cache_tiers`.

A view may reference at most one cache with `role: staging`, in addition to one or more policy caches.

The staging cache is not a policy-cache tier. It does not participate in policy-cache placement, cache ordering, or the global policy-cache eviction order. The view checks its policy-cache tiers and staging cache when resolving file content. A staged hit can be served locally without opening the master.

If `cache` references a staging cache, the view must still have at least one policy cache configured through `cache_tiers`. In that case, the primary policy cache is the highest-priority policy cache in `cache_tiers`.

Staging caches are used for temporary demand copies. They do not affect selection, selected-size calculations, or policy-cache population until a staged file is promoted into a policy cache.

```yaml
views:
  - id: main
    cache: cache_main
    cache_tiers: [cache_main, staging_main]
```

For example, with this global order:

```yaml
cache_order:
  - cache_ssd
  - cache_usb
  - cache_hdd
```

A view with `cache_tiers: [cache_usb, cache_hdd]` uses `cache_usb` followed by `cache_hdd`. It cannot use `cache_ssd`.

A cache omitted from a view cannot satisfy that view's placement or suppress placement into one of its eligible caches, even if another view uses that cache and has already stored the same media there. This membership rule also applies when caches are shared across views.

When `cache_order` is omitted, the declaration order under top-level `caches:` provides the global priority, still filtered by each view's membership.

The primary `cache` remains a required view field, even when `cache_tiers` is specified.


### Selection source

`selection_from` inherits the selection policy of another configured view.

```yaml
views:
  - id: view_base
    mount: "/media/view-base"
    master: jellyfin_main
    cache: cache_ssd
    rules:
      - name: recent_movies
        type: recently_added
        priority: 50
        filter:
          media_type: movie

  - id: view_mobile
    mount: "/media/view-mobile"
    master: jellyfin_main
    cache: cache_mobile
    selection_from: view_base
    limits:
      maximum_size: "50GiB"
      maximum_file_size: "10GiB"
      limit: 20
    rules:
      - name: pinned
        type: pinned
        priority: 100
        ids:
          - "item-id"
```

The effective selection policy combines the rules and limits from the inheritance chain.
- Rules are accumulated from the oldest ancestor to the current view.
- A view's own rules are appended after its inherited rules.
- Rule priorities continue to determine selection precedence; inherited rules retain their relative order.
- maximum_size and maximum_file_size use the tightest configured value across the chain.
- limit uses the smallest configured count across the chain.
- A child view can tighten inherited limits, but cannot relax them. Inheritance is restricted to views using the same master. Unknown source views, cross-master inheritance, and inheritance cycles are rejected during configuration validation.

Only selection rules and view-level selection limits are inherited. Mountpoints, cache settings and tiers, namespace mode, ownership, and other view configuration remain independent.

Refresh scheduling is configured globally. Each view refreshes its own effective selection policy using the configured refresh behavior; a child does not require its source view to refresh first.

### View limits

| Field | Description |
|---|---|
| `maximum_size` | Maximum total selected media size for the view |
| `maximum_file_size` | Maximum individual file size eligible for the view |
| `limit` | Maximum number of selected files |

View limits govern the view's selection. They are distinct from cache limits, which govern physical cache storage.

## 2.5 Selection rules

Each view has a `rules` list. A rule describes which library items should be selected for that view.

Every rule has these common fields:

| Field | Required | Description |
|---|---|---|
| `name` | Yes | Descriptive rule name |
| `type` | Yes | Rule type |
| `priority` | Yes | Priority used when selections overlap |
| `filter` | No | Optional media-item filter |
| `sort` | No | Optional ordering criteria |
| `limit` | No | Maximum number of items selected by the rule |

The supported rule types are:

- `pinned`
- `recently_added`
- `episode_window`
- `season_episodes`

Rule type names use lowercase snake case.

### Rule priority and overlapping selections

Rules can select the same media item. When selections overlap, the higher-priority rule wins. If priorities are equal, the earlier rule in the YAML list wins. Item ordering is used as a further tie-breaker.

Priority affects conflict resolution; it does not change the ordering within a rule.

### Filters

A filter can contain one or more of the following fields:

```yaml
filter:
  media_type: movie
  title: "example"
  series: "example series"
  title_regex: "pattern"
  series_regex: "pattern"
```

| Field | Description |
|---|---|
| `media_type` | Restricts matches by media type |
| `title` | Case-insensitive substring match against the item title |
| `series` | Case-insensitive substring match against the series name |
| `title_regex` | Regular-expression match against the item title |
| `series_regex` | Regular-expression match against the series name |

Supported `media_type` values and aliases:

| Value | Matches |
|---|---|
| `movie` | Movies |
| `series` | Series |
| `episode` | Episodes |
| `tv` | Both Series and Episodes |

Regular expressions are validated during configuration validation. Matching is case-sensitive unless the expression itself specifies otherwise.

### Sorting

A `sort` list contains one or more sort criteria. Each criterion has a `by` field and a `direction` field.

```yaml
sort:
  - by: date_created
    direction: descending
  - by: title
    direction: ascending
```

Supported `by` values:

| Sort key | Description |
|---|---|
| `date_created` | Item creation date |
| `date_last_content_added` | Date content was last added |
| `premiere_date` | Premiere date |
| `episode_number` | Episode number |
| `season_number` | Season number |
| `series_name` | Series name |
| `played` | Played state |
| `play_count` | Play count |

Supported directions are `ascending` and `descending`.

When multiple criteria are supplied, they are applied in list order. Item ID is used as a deterministic tie-breaker.

### Rule-specific fields

Not every field applies to every rule type.

| Field | `pinned` | `recently_added` | `episode_window` | `season_episodes` |
|---|:---:|:---:|:---:|:---:|
| `filter` | Yes | Yes | No | Yes |
| `sort` | No | Yes | No | Yes* |
| `episode_sort` | No | No | No | Yes |
| `series_sort` | No | No | No | Yes |
| `limit` | Yes | Yes | Yes | Yes |
| `limit_series` | No | No | No | Yes |
| `limit_per_series` | No | No | No | Yes |
| `ids` | Yes | No | No | No |
| `behind` | No | No | Yes | No |
| `ahead` | No | No | Yes | No |
| `seasons` | No | No | No | Yes |

Fields not used by a particular rule type should be omitted.

`sort` is not used by `pinned` or `episode_window`. For `season_episodes`, `sort` is a backward-compatible alias for `episode_sort`; the two cannot be specified together.

`episode_sort`, `series_sort`, `limit_series`, and `limit_per_series` are supported only by `season_episodes`.

`filter` is not used by `episode_window`.

### 2.5.1 Pinned

A `pinned` rule selects explicitly identified Jellyfin items and can optionally add items matching a filter.

```yaml
- name: pinned-items
  type: pinned
  priority: 100
  ids:
    - "JELLYFIN_ITEM_ID_1"
    - "JELLYFIN_ITEM_ID_2"
  filter:
    media_type: movie
    title: "favorite"
  limit: 20
```

Behavior:

1. Explicit IDs are selected in YAML list order.
2. If a filter is provided, matching items are added in item-ID order.
3. Items already selected by explicit ID are not added again through the filter.
4. `limit`, when provided, applies to the combined selection.

`ids` is specific to this rule type. `sort` is not used.

### 2.5.2 Recently added

A `recently_added` rule selects items matching an optional filter and orders them by recency.

```yaml
- name: recent-movies
  type: recently_added
  priority: 50
  filter:
    media_type: movie
  sort:
    - by: date_created
      direction: descending
  limit: 10
```

Behavior:

- The optional filter restricts the candidate items.
- If `sort` is omitted, items are ordered by `date_created`, newest first.
- An explicit `sort` replaces the default ordering.
- `limit` is applied after sorting.

### 2.5.3 Episode window

An `episode_window` rule selects episodes around the series' Jellyfin Next Up position.

```yaml
- name: next-up-window
  type: episode_window
  priority: 40
  behind: 1
  ahead: 1
```

| Field | Default | Description |
|---|---:|---|
| `behind` | `0` | Number of episodes before the Next Up episode to include |
| `ahead` | `0` | Number of episodes after the Next Up episode to include |

The Next Up episode is always included. `behind` and `ahead` count only the episodes before and after it, respectively. Both values may be zero; in that case, the rule selects only the Next Up episode.

Each series contributes up to `behind + ahead + 1` episodes, subject to the available episodes. The optional `limit` caps the total number of episodes processed by this rule across all series. Episodes already selected by another rule still count toward this limit.

The rule uses Jellyfin's Next Up information and orders episodes within each series by season number and episode number. It does not use `filter` or `sort`.

This rule is intended for a moving episode window, rather than selecting a fixed list of seasons or episodes.

### 2.5.4 Season episodes

A `season_episodes` rule selects episodes from specified seasons. It does not depend on Jellyfin Next Up or watched status.

```yaml
- name: selected-seasons
  type: season_episodes
  priority: 30
  seasons: [1, 3, 5]
  filter:
    series: "Example"
  episode_sort:
    - by: season_number
      direction: ascending
    - by: episode_number
      direction: ascending
  series_sort:
    - by: series_name
      direction: ascending
  limit_series: 5
  limit_per_series: 4
  limit: 20
```

**Behavior:**

- Selects episodes with valid, positive season and episode numbers.

- Excludes season 0 specials.

- Excludes episodes with missing, zero, or invalid season or episode numbers.

- If seasons is omitted, season 1 is selected.

- filter, when supplied, further restricts the candidate episodes.

Episodes are sorted within each series using episode_sort.

Series groups are ordered using series_sort.

If limit_series is supplied, it limits the number of series groups retained.

If limit_per_series is supplied, it limits the number of episodes retained from each series.

If limit is supplied, it limits the combined selection across all retained series.

The final output is interleaved round-robin across series, rather than grouped by series. The first episode from each series is emitted before the second episode from any series, and so on. This ordering also determines the relative item_order of selected episodes.

**Episode sorting**

`episode_sort` controls the ordering of episodes within each series. It accepts the same sort criteria supported by the general `sort` field.
If omitted, episodes are ordered by:

season_number ascending

episode_number ascending

The existing sort field remains supported as a backward-compatible alias for episode_sort. A rule must not specify both fields.

**Series sorting**

`series_sort` controls the ordering of series groups before round-robin selection.

If omitted, series are ordered by series name, case-insensitively ascending, with the series key used as a deterministic tie-breaker.

It accepts the same sort criteria as episode_sort. For criteria that describe individual episodes rather than a series, the first episode in each series after episode_sort is used as the representative item for comparing series.

**The three selection limits**

| Field | Description |
|---|---|
| `limit_series` | Maximum number of series groups retained |
| `limit_per_series` | Maximum number of episodes retained from each series |
| `limit` | Maximum total number of episodes selected across all retained series |

All three limits are optional. If specified, each must be greater than zero.

**The seasons field**

The seasons field accepts three forms.

**Explicit season list**

```yaml
seasons: [1, 3, 5]
```
**All seasons**

```yaml
seasons: "all"
```
The expression is case-insensitive. It selects all eligible positive-numbered seasons, but does not include season 0 Specials.

**Inclusive season range**

```yaml
seasons: "1-5"
```

The first season must be positive, and the last season must be greater than or equal to the first.

If the field is omitted, the rule selects season 1:

```yaml
# Equivalent to seasons: [1]
- name: first-season
  type: season_episodes
  priority: 30
```

Other season expressions are not supported.

## 2.6 Complete rules example

This example combines all four rule types in one view:

```yaml
views:
  - id: view_main
    mount: "/media/jpc-main"
    master: jellyfin_main
    cache: cache_ssd

    rules:
      - name: pinned-items
        type: pinned
        priority: 100
        ids:
          - "JELLYFIN_ITEM_ID"

      - name: recent-movies
        type: recently_added
        priority: 50
        filter:
          media_type: movie
        sort:
          - by: date_created
            direction: descending
        limit: 10

      - name: next-up-window
        type: episode_window
        priority: 40
        behind: 1
        ahead: 1

      - name: selected-seasons
        type: season_episodes
        priority: 30
        seasons: [1, 3, 5]
        filter:
          series: "Example"
        limit: 20
```

## 2.7 Refresh configuration

The `refresh` section controls refresh scheduling and read-triggered refresh behavior.

```yaml
refresh:
  read_trigger: disabled
  interval: "0"
  lockout: "20m"
  read_delay: "20m"
  read_completion_threshold: "1MiB"
  playback_episode_refresh_threshold: 0
```

| Field | Default | Description |
|---|---|---|
| `read_trigger` | `disabled` | Enables or disables read-triggered refresh |
| `interval` | `"0"` | Periodic refresh interval; `"0"` disables periodic refresh |
| `lockout` | `"20m"` | Lockout interval between refresh operations |
| `read_delay` | `"20m"` | Delay before a read-triggered refresh is scheduled |
| `read_completion_threshold` | `"1MiB"` | How close a read must get to the end of a file to qualify as complete |
| `playback_episode_refresh_threshold` | `0` | Refresh when a playing episode has this many or fewer selected episodes remaining in its series within a view's cached policy-selection window; `0` disables this behavior |

Read-triggered refresh is disabled by default. Set `read_trigger: enabled` to activate it. The completion threshold is an end-of-file tolerance: with the default `1MiB`, a read can qualify when it reaches to within 1 MiB of the file's end. A zero periodic interval means no periodic refresh is scheduled.

**Playback episode refresh.** Set `playback_episode_refresh_threshold` to a
positive integer to request a refresh when playback reaches the configured
number of selected episodes remaining. An observation qualifies only when the
currently playing item resolves as an episode and is present in a runtime
view's cached policy-selection window. JPC counts actual selected episode
entries in the same series, starting with and including the currently playing
episode. It does not infer missing episodes from episode numbers, so gaps and
season boundaries are handled using the selected entries themselves. A
refresh is requested when the remaining count is less than or equal to the
threshold. The default `0` disables the feature.

The observer uses the shared, per-master Jellyfin `/Sessions` poller and
detects newly active, unpaused item IDs. Repeated polls during the same
continuous playback do not repeatedly request refreshes; stopping and
restarting playback can create a new trigger. This feature does not require a
staging cache or a deferred reflection read. The resulting request is a normal
non-forced whole-app refresh. It is subject to the configured refresh lockout
and refresh-queue capacity; if a refresh is already active, the lockout has not
expired, or the queue is temporarily full, the request remains pending for a
later retry.

## 2.8 Library snapshots

The `library_snapshots` section configures persistent library snapshots. The `path` value is a directory, not a snapshot filename. The application stores a separate `{master_id}.json` file for each master. If the section is omitted, snapshots are disabled by default and the default directory is `./snapshots`.

```yaml
library_snapshots:
  enabled: true
  path: "/var/lib/jellyfin-policy-cache/snapshots"
  refresh_interval: "6h"
```

| Field | Required | Description |
|---|---|---|
| `enabled` | Yes | Enables or disables library snapshot use |
| `path` | Yes | Directory in which per-master `{master_id}.json` snapshot files are stored |
| `refresh_interval` | No | Snapshot refresh interval; defaults to `6h` |

When this section is explicitly supplied, `enabled` and `path` are required. Only `refresh_interval` has a field-level default.

**Filesystem permissions.** Newly created snapshot directories use mode
`0700`; newly created snapshot files and atomic temporary files use mode
`0600`. This applies to library snapshots, namespace snapshots, and scan
reports. Existing snapshot directories and files are left unchanged.

Snapshot paths may traverse symlinked directories. JPC follows those
symlinks and emits a warning when the creation path traverses a symlink.

Snapshots allow the application to retain a library namespace for use when the master is unavailable, subject to snapshot validity and the configured master/path mapping identity.

Staging-copy auto-refresh recovery: The optional `availability.auto_refresh_after_staging_copy` setting can retry a failed snapshot refresh after a qualifying activation and successful staging copy. Qualifying activations include ordinary uncached master opens activated through `on-read-miss`, and playback-gated reads activated through `playback-match` when the playback poller actually wakes the master. The setting requires `library_snapshots.enabled: true` and uses `library_snapshots.refresh_interval` as its retry interval. See [Staging-copy auto-refresh recovery](#staging-copy-auto-refresh-recovery).

## 2.9 Library retry configuration

The `library_retry` section configures retry behavior when loading a library.

```yaml
library_retry:
  initial_delay: "15s"
  max_delay: "10m"
  multiplier: 2.0
  max_attempts: 0
  timeout: "0s"
```

| Field | Default | Description |
|---|---:|---|
| `initial_delay` | `15s` | Initial retry delay |
| `max_delay` | `10m` | Maximum retry delay |
| `multiplier` | `2.0` | Delay multiplier between retries |
| `max_attempts` | `0` | Maximum number of attempts; zero means unlimited attempts |
| `timeout` | `0s` | Overall retry deadline; zero disables the deadline |

Validation requirements:

- `initial_delay` must be greater than zero.
- `max_delay` must be greater than or equal to `initial_delay`.
- `multiplier` must be finite and at least `1.0`.
- `timeout` must be a valid duration.

When both limits are configured, retrying stops when either the positive attempt limit or the overall timeout is reached. A positive timeout also bounds an individual library-load attempt using the time remaining in the overall deadline; it is not merely checked between attempts. Snapshot fallback may be attempted during the retry process when available and valid.

## 2.10 Reflections

The optional `reflections` list configures additional reflected filesystem mounts.

```yaml
reflections:
  - id: reflection_main
    mount: "/media/reflected"
    master: jellyfin_main
    root: "/media"
    staging_cache: staging_main
    access: all
    subpaths:
      - "Movies"
      - "TV"
```

| Field | Required | Description |
|---|---|---|
| `id` | Yes | Unique reflection identifier; cannot duplicate a view ID or another reflection ID |
| `mount` | Yes | Reflection mountpoint |
| `master` | Yes | ID of the configured master source |
| `root` | Yes | Absolute path used as the reflection root |
| `staging_cache` | No | Optional ID of a configured cache with `role: staging`; policy caches are not permitted |
| `subpaths` | No | Optional list of subpaths to include |
| `access` | No | Optional access-policy override for this reflection. Accepts `owner`, `root-and-owner`, `all`, or a non-empty `users` UID list. |

If `reflections` is omitted, it defaults to an empty list. The referenced master must exist. The root must be absolute and cannot contain `..` path components or NUL bytes.

Each reflection is mounted as an independent FUSE filesystem. The runtime tracks its active namespace entries and reflected structure. During `reload full`, changes to `mount`, `master`, `root`, `staging_cache`, subpaths, or the effective access policy are recognized as reflection configuration changes. Changes to the `staging_cache` association—including adding, changing, or removing it—are applied during reload. Unchanged reflections are also relinked to the current staging-cache registry objects before their namespaces are refreshed. If a newly configured staging cache is not initialized, the reload records an error and retains that reflection's existing staging-cache attachment rather than silently detaching it. The reflection namespace is built by validating the master's path mappings and scanning the configured root.

A reflection may reference one staging cache through staging_cache. The referenced cache must exist and have role: staging. Reflections do not use policy caches, create policy-cache links, participate in selection, or populate policy caches. They can serve existing staged files and submit demand copies to their configured staging cache when reading uncached master files. A staging cache can be shared by multiple views and reflections.

## 2.11 Sharing cached files across views

```yaml
share_cached_files_across_views: false
```

This top-level option defaults to `false`. When enabled, cache reconciliation and population build and use a shared physical-cache inventory across runtime views. This lets cache management account for physical copies already present in shared cache storage rather than treating each view's inventory in isolation.

Enable it when multiple views intentionally use shared physical cache storage.

## 2.12 Master availability orchestration

Availability orchestration controls how master filesystems are activated, checked for readiness, and deactivated.

There are two configuration levels:

- Global `availability` settings control readiness checks and deactivation behavior.
- Each master's `availability` settings control that master's activation and lifecycle commands.

### 2.12.1 Global availability settings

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
| `auto_refresh_after_staging_copy` | `false` | Enables failure-recovery snapshot refresh after a qualifying ordinary `on-read-miss` or playback-gated `playback-match` activation and successful staging copy |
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

### 2.12.2 Per-master availability settings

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
      activation: [before-operation]

      wake:
        command:
          program: "/usr/local/bin/wake-master"
          args:
            - "--target"
            - "Media Archive"
        timeout: "30s"
        automatic: when-started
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
        automatic: when-started
        manual: enabled
        verify_command:
          program: "/usr/local/bin/verify-master-offline"
```

| Field | Default | Description |
|---|---|---|
| `availability.enabled` | `false` | Enables availability management for this master |
| `availability.activation` | `never` | Determines when the master is activated |
| `availability.wake` | None | Optional wake/activation command configuration |
| `availability.shutdown` | None | Optional shutdown/deactivation command configuration |
| `wake.command` / `shutdown.command` | Required when configured | Program and argument list to execute |
| `wake.verify_command` / `shutdown.verify_command` | None | Optional command used to verify the resulting state |

Lifecycle commands use the same structured `CommandSpec` format as readiness commands:

- `program`: executable path or command name; must not be empty.
- `args`: optional list of arguments, passed individually and in order.
- `timeout`: maximum execution time for the lifecycle command.
- `verify_command`: optional structured command to verify the resulting state.

Commands are executed directly without a shell. Arguments containing spaces should be represented as individual YAML list items. Do not combine a complete command line into a single string.

### 2.12.2 Activation triggers

Activation triggers independently determine when JPC attempts to make an unavailable master available. Configure a list containing any combination of these values. An empty list disables automatic activation.

- `before-operation`: before an operation that needs the master, attempt activation and wait for readiness. Operations that can be satisfied from cache do not require activation.
- `playback-match`: permit activation when a pending playback-gated read is authorized by a matching unpaused Jellyfin session. This trigger applies to reflections configured with a staging cache.
- `on-read-miss`: permit activation when an ordinary master open fails with `ENOENT`. Other open errors do not trigger this activation.

  **Operational warning:** A Jellyfin library scan that accesses uncached files through a reflection can activate an offline master when that reflection has a staging cache configured. This occurs when an ordinary master open encounters `ENOENT` and the master's `on-read-miss` activation trigger is enabled. JPC can then run the configured automatic wake command, provided global and per-master availability are enabled. Take care when scheduling or manually initiating Jellyfin library scans if the master is expected to remain offline.

The triggers are independent. For example, `activation: [playback-match, on-read-miss]` enables both playback-gated and ordinary read-miss activation. Neither requires the other.

Activation triggers control when JPC attempts activation. The `automatic` and `manual` lifecycle command options below separately control whether configured wake or shutdown commands may run automatically or manually.

**Playback-gated reads**

The playback gate is initialized at application startup. It applies only to
uncached reads on reflections that have a staging cache configured; view reads
are not playback-gated. For an eligible reflection read, JPC can defer the
master read while checking Jellyfin /Sessions.

A matching session must:
- Belong to the same master as the pending read. 
- Have a `NowPlayingItem.Path` exactly matching the requested Jellyfin path. 
- Have `PlayState.IsPaused` set to `false`.

A matching session can trigger automatic master activation only when global availability is enabled, the master's availability is enabled, and its activation triggers include `playback-match`. The `on-read-miss` and `before-operation` triggers do not enable playback-triggered activation. A manual-offline override also blocks it.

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
Masters without an eligible reflection staging cache are not polled.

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
an offline master; in particular, see the `on-read-miss` operational warning
in Section 2.12.2. Session polling is authorization for staging, not a
requirement for ordinary master access.

The `availability.auto_refresh_after_staging_copy` option is independent of
this authorization rule. It controls whether a qualifying activation followed
by a successfully completed staging copy can trigger snapshot refresh; it does
not enable or disable staging itself.

Each mount tracks at most four distinct pending file requests; concurrent requests for an already-pending file share that pending request.

**Pending-request limit and bypass**

When four distinct file requests are already pending, a fifth distinct request
bypasses the playback gate. This bypass is permitted only when the master is
already online: JPC does not attempt to wake or activate the master for a
bypassed request. If the master is offline, the bypassed request fails with
EIO. Consequently, a scan that reaches more than four distinct files while
the master is online reads subsequent files without playback gating.

### 2.12.3 Lifecycle command options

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
| `always` | Run automatically whenever the applicable lifecycle action occurs |
| `never` | Do not run automatically |
| `when-started` | Run automatically when the master was started by the application |

Manual policies:

| Value | Description |
|---|---|
| `enabled` | Permit manual invocation |
| `disabled` | Do not permit manual invocation |

A configured lifecycle command must not be empty, and its timeout must be greater than zero. If a `verify_command` is provided, it must not be empty.

The default automatic policy is `never`; the default manual policy is `enabled`. If `wake` or `shutdown` is omitted, that lifecycle command is not configured.

### 2.12.4 Activation and deactivation behavior

- Cached content can be served without activating an unavailable master.
- Operations that require the master can trigger activation according to the configured activation triggers.
- `on-read-miss` allows an uncached master open that returns `ENOENT` to trigger master activation.
- Readiness checks determine whether the master is ready for use.
- Deactivation waits for dependent file leases and handles to be released.
- If dependent leases or handles do not release before the configured deactivation timeout, deactivation fails according to the configured timeout policy.
- During deactivation, the master is treated as offline so that new operations do not begin using it while shutdown is in progress.

The global availability setting and the individual master's `availability.enabled` setting must both be considered when enabling this functionality.


### Staging-copy auto-refresh recovery

The optional `availability.auto_refresh_after_staging_copy` setting enables a failure-recovery mechanism for library snapshot refreshes associated with qualifying ordinary `on-read-miss` activation or playback-gated `playback-match` activation. In either path, the activation must actually wake the master; a master that was already online does not qualify.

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
- Ordinary on-read-miss activation: An uncached master open encounters ENOENT and successfully activates the master through the `on-read-miss` activation trigger.
- Playback-gated activation on a reflection: A pending uncached read on a reflection with a configured staging cache is authorized by a matching unpaused Jellyfin session. The master must have the `playback-match` activation trigger configured, and the playback poller must actually wake it. A gate bypass or a master that was already online does not qualify.
  Views do not use the playback gate. Their qualifying path is activation through the `on-read-miss` trigger.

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
- The master must include `on-read-miss` for the ordinary path or `playback-match` for the playback-gated path in its activation trigger list.
- library_snapshots.enabled must be true.
- library_snapshots.refresh_interval determines the minimum delay between eligible attempts.
- availability.auto_refresh_after_staging_copy defaults to false.

The option does not change ordinary periodic refresh scheduling, library retry behavior, or the normal staging-copy workflow when disabled.

### Idle deactivation

JPC can automatically deactivate a master after its file leases have been released. This prevents the master from remaining powered on unnecessarily after playback or other operations have finished.

```yaml
availability:
  activation: [on-read-miss]
  deactivation: [idle]
  wake:
    command: { program: "/usr/local/bin/wake-master" }
    automatic: always
  shutdown:
    command: { program: "/usr/local/bin/shutdown-master" }
    automatic: when-started
     # Optional grace period; omitted means 60 seconds.
    idle_delay: 5m
```

The following conditions apply:
- The global and individual master availability settings must be enabled. 
- The master must have been automatically activated by JPC. A master that was already online independently is not automatically deactivated by this idle mechanism, even when shutdown.automatic is always. 
- `shutdown.automatic` must be `always` or `when-started`. `never` disables automatic idle deactivation. 
- A wake command with `automatic: always` must be configured so that JPC can automatically activate the master again when needed. 
- All active file leases must be released before deactivation can begin. 
- `shutdown.idle_delay` applies to the `idle` trigger. It is optional and defaults to 60 seconds. When configured, it must be a valid positive duration. It specifies how long JPC waits after the master becomes idle before attempting deactivation.
- `after-operation` is an independent deactivation trigger. It requests shutdown as soon as the final active JPC lease is released, without a grace period.
- Configure `deactivation: [idle]` for delayed idle deactivation, `deactivation: [after-operation]` for immediate post-operation deactivation, or `deactivation: [idle, after-operation]` to enable both. When both are configured, either trigger can initiate shutdown; `after-operation` does not wait for `shutdown.idle_delay`.
- Automatic idle deactivation is delayed while a refresh is running, then performed after the ongoing refresh attempt finishes.

After successful automatic deactivation, the master is offline without a manual-offline override, allowing a subsequent operation to activate it again.

If a shutdown attempt fails, JPC clears the manual-offline override, restarts the idle timer, and can retry later.

JPC tracks its own file leases; it cannot determine whether other clients are using the same storage. Do not assume that zero JPC leases means the storage is unused by every other system.

### Master availability orchestration

Master availability orchestration is configured in two places:

- Top-level `availability` controls readiness checks and safe deactivation.
- Each entry in `masters` has its own `availability` block controlling activation and optional wake/shutdown commands.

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
      activation: [before-operation]
      wake:
        command:
          program: "/usr/local/bin/wake-master"
          args: ["--target", "Media Archive"]
        timeout: "10s"
        automatic: always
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

#### Activation triggers

Activation triggers are independent. Configure a list of any combination of
the following values. An empty list disables automatic activation.

| Value | Behavior |
|---|---|
| `before-operation` | Ensure the master is ready before an operation that requires it. |
| `playback-match` | Activate the master when a pending playback-gated read is authorized by a matching unpaused Jellyfin session. |
| `on-read-miss` | Attempt activation when opening the master source returns `ENOENT`. Other open errors do not trigger this activation. |

For example, `activation: [playback-match, on-read-miss]` enables both
playback-gated and ordinary read-miss activation. Neither trigger requires
the other to be configured.

#### Lifecycle command policies

Both `wake` and `shutdown` use the same command configuration fields:

- `command`: required command to execute.
- `timeout`: maximum command execution time; defaults to `30s`.
- `automatic`: `always`, `never`, or `when-started`.
- `manual`: `enabled` or `disabled`.
- `verify_command`: optional additional verification command.

The defaults are `automatic: never` and `manual: enabled`. An omitted wake or shutdown block means that command is not configured.

#### Readiness and deactivation

Readiness defaults to a `120s` timeout and a `2s` polling interval. Filesystem checks are enabled by default, including source verification and readability checks. An optional `readiness.command` provides an additional readiness check.

Deactivation defaults to a `30s` timeout. Currently, `deactivation.on_timeout` supports only `fail`. Shutdown is not considered successful merely because the shutdown command exited successfully: the application must also confirm that the master is offline.

A shutdown is refused while active file leases remain. Once shutdown begins, the master is marked offline to block new activations while deactivation is in progress.

The `idle` and `after-operation` deactivation triggers are independent.
`idle` deactivates an automatically started master after its configured
`shutdown.idle_delay` (60 seconds by default). `after-operation` requests
shutdown as soon as the final active lease is released, without a grace
period. If both are configured, either trigger can initiate deactivation;
the `after-operation` trigger can therefore initiate shutdown before the
idle delay expires. Configure `deactivation: []` to disable automatic
deactivation triggers.

---

# 3. Starting the Application

The executable is:

```bash
jellyfin-policy-cache
```

When running from the project during development:

```bash
cargo run
```

or:

```bash
cargo run --release
```

The application parses its command-line arguments and then loads its configured runtime.

---

# 4. Command-Line Options

## `--config`

Choose the YAML configuration file loaded at startup.

Default:

```text
config.yaml
```

Example:

```bash
jellyfin-policy-cache --config /etc/jellyfin-policy-cache/config.yaml
```

Both `reload full` and `reload what-if` without an explicit path use the configuration file specified by the startup `--config` option. `reload what-if <path>` can still be used to preview a different configuration file without changing the path used by `reload full`.

---

## `--log-file`

Write logs to a file in addition to the normal stderr logging.

Example:

```bash
jellyfin-policy-cache \
  --log-file /var/log/jellyfin-policy-cache.log
```

The file is opened in append mode and created if it does not already exist.

---

## `--log-level`

Set the tracing log level.

Default:

```text
info
```

Example:

```bash
jellyfin-policy-cache --log-level debug
```

Typical values include:

```text
error
warn
info
debug
trace
```

For normal operation, `info` is generally appropriate.

For troubleshooting:

```bash
jellyfin-policy-cache --log-level debug
```

The configured level is applied to the `jellyfin_policy_cache` tracing target.

---

## `--status-socket`

Choose the Unix socket used for runtime status and control commands.

Default:

```text
/tmp/jellyfin-policy-cache/status.sock
```

Example:

```bash
jellyfin-policy-cache \
  --status-socket /run/jellyfin-policy-cache.sock
```

The default socket is created inside `/tmp/jellyfin-policy-cache/`, a directory
owned by the service account and restricted to mode `0700`. The socket itself
is restricted to mode `0600`. The directory is created automatically if absent.

The socket must be accessible to whatever account is expected to issue runtime commands.
For a custom socket path, choose a parent directory with appropriate ownership
and access restrictions.

---

## `--http-listen`

Enable the optional HTTP metrics server and choose the TCP address on which it listens.

HTTP metrics are disabled by default. The server is started only when this option is supplied.

There is no default listening address.

Example:

```bash
jellyfin-policy-cache \
  --http-listen 192.168.1.10:9108 \
  --http-allowed-subnet 192.168.1.0/24
```

The listening address is a `SocketAddr` and may use IPv4 or IPv6 socket-address syntax.

Use an address assigned to the server's network interface. Binding to `0.0.0.0` listens on all IPv4 interfaces. An IPv6 socket address can also be specified, but the current client allowlist is IPv4-only, so IPv6 clients cannot pass the access check.

**Important:** Enabling the HTTP server also requires `--http-allowed-subnet`. The application refuses to start the HTTP listener without an allowed client subnet.

---

## `--http-allowed-subnet`

Specify the IPv4 subnet permitted to access the HTTP metrics server.

This option is mandatory whenever `--http-listen` is specified.

The subnet must use IPv4 CIDR notation, including an explicit prefix length.

Example:

```bash
--http-allowed-subnet 192.168.1.0/24
```

Other examples:

```text
192.168.1.0/24       Typical private LAN
192.168.0.0/16       Larger private network
10.20.30.0/24        Private subnet
172.16.0.0/12        Private network range
```

The supplied address is normalized to its network address. For example:

```text
192.168.23.45/16
```

allows clients in:

```text
192.168.0.0/16
```

Clients outside the configured subnet receive:

```text
HTTP 403 Forbidden
```

IPv6 subnets are not supported. IPv6 client addresses are not allowed by this IPv4-only access policy.

The subnet restriction is enforced by the application. It does not replace firewall rules or other network security controls.

---

## `--http-metrics-path`

Set the HTTP path used to serve Prometheus metrics.

Default:

```text
/metrics
```

Example:

```bash
jellyfin-policy-cache \
  --http-listen 192.168.1.10:9108 \
  --http-allowed-subnet 192.168.1.0/24 \
  --http-metrics-path /internal/prometheus
```

The endpoint accepts HTTP GET requests. Requests to other paths receive `404 Not Found`, and methods other than GET receive `405 Method Not Allowed`.

The path must be an absolute, unambiguous URL path. Query strings, fragments, trailing slashes, spaces, and path traversal components are rejected.

The metrics response uses the Prometheus text exposition format.

Omitting `--http-listen` disables the HTTP server, regardless of the metrics path setting.

---

## `--no-startup-refresh`

Skip the initial refresh and cache population performed during startup.

Example:

```bash
jellyfin-policy-cache --no-startup-refresh
```

This does **not** disable the refresh functionality.

It only prevents the initial startup refresh/population.

A later manual refresh can still be requested through the socket:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

This distinction is important.

### With normal startup

```text
start application
       │
       ▼
initial refresh
       │
       ▼
cache population
       │
       ▼
FUSE views available
```

### With `--no-startup-refresh`

```text
start application
       │
       ▼
skip startup refresh/population
       │
       ▼
FUSE views available
```

A manual `refresh` can then be performed when desired.

---

## `--pid-file`

Write the process ID to the specified file. The file is removed when the process exits and its ownership guard is dropped. A stale PID file may be replaced, but a file belonging to a running process is not overwritten.

Example:

```bash
jellyfin-policy-cache --pid-file /run/jellyfin-policy-cache.pid
```

---

## `--auto-unmount-stale`

Before startup, automatically unmount a stale Jellyfin Policy Cache FUSE mount occupying a configured view mountpoint. The check verifies that the mounted filesystem belongs to the expected JPC view; this is not a general-purpose unmount option.

Example:

```bash
jellyfin-policy-cache --auto-unmount-stale
```

## Playback gate timing options

These options control deferred playback-gated reads on reflections with a
staging cache. They do not enable playback gating for views.

| Option | Default | Valid range | Description |
|---|---:|---|---|
| `--playback-read-delay` | `10s` | Greater than zero, up to `120s` | Maximum time an eligible deferred read waits for a matching active Jellyfin session. On timeout, the read completes with `ETIMEDOUT`. |
| `--playback-poll-interval` | `5s` | Greater than zero, up to `120s` | Fallback interval for checking pending sessions. A newly admitted distinct pending read wakes the poller immediately, so this is not necessarily the initial wait before the first check. |

Durations accept an integer followed by `ms`, `s`, or `m`, or an integer
without a suffix (seconds). Zero, negative values, and durations greater than
120 seconds are rejected. For example:

```bash
jellyfin-policy-cache \
  --playback-read-delay 10s \
  --playback-poll-interval 5s
```

---

# 5. Runtime Socket

The application exposes a Unix-domain socket for runtime commands.

Default:

```text
/tmp/jellyfin-policy-cache/status.sock
```

The examples in this document use:

```bash
/tmp/jellyfin-policy-cache/status.sock
```

The easiest way to send a command is with `socat`:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Each request is a single line.

---

# 6. Socket Commands

The runtime socket accepts newline-terminated commands. Each connection handles one request.

The currently supported commands are:

| Command | Purpose |
|---|---|
| `help` | Show socket command help |
| `status` | Return current runtime status as JSON |
| `refresh` | Request a manual refresh and cache population |
| `refresh force` | Request a manual refresh, bypassing refresh lockout and forcing policy namespace reload for unchanged views; still rejected if a refresh is active |
| `refresh reflection` | Refresh all configured reflections |
| `refresh reflections` | Alias for refreshing all reflections |
| `refresh reflection force` | Force a full scan of all reflections |
| `refresh reflections force` | Alias for forcing a full scan of all reflections |
| `refresh reflection <id>` | Refresh one reflection |
| `refresh reflection <id> force` | Force a full scan of one reflection |
| `refresh reflections <id>` | Alias for refreshing one reflection |
| `refresh reflections <id> force` | Alias for forcing a full scan of one reflection |
| `validate cache` | Validate cached files against the master |
| `evict` | Run cache eviction and storage-limit maintenance |
| `cache reconcile` | Remove stale cache files subject to configured per-tier deletion limits |
| `cache reconcile force` | Remove stale cache files while bypassing the percentage deletion limits |
| `reload what-if` | Preview reload using the startup --config path |
| `reload what-if <path>` | Preview a reload using a specified configuration |
| `reload full` | Apply a full configuration reload |
| `reload full force` | Apply a forced full configuration reload |
| `availability status` | Show registered master availability states |
| `master wake <id>` | Run the wake/activation path and verify readiness |
| `master online <id>` | Test readiness and clear the manual-offline override if ready |
| `master offline <id>` | Set the manual-offline override without running shutdown |
| `master shutdown <id>` | Run the configured shutdown command and confirm deactivation |

## Refresh, eviction, and reconciliation

These operations have deliberately different responsibilities:

**`refresh force`**

Requests the same manual refresh as `refresh`, but bypasses only the refresh lockout check and forces a policy namespace reload even for views whose selection is unchanged. It does not bypass the active-refresh check: if another refresh is already running, the request is rejected. It also uses the normal refresh queue, so a full queue can still reject the request.

**`refresh`**

Updates library and selection state and may populate the cache according to the active configuration and cache limits.

**`evict`**

Runs cache maintenance to enforce storage limits, such as maximum size, minimum free space, and file-count limits.

**`cache reconcile`**

Compares the existing cached files against the active cache selections and removes files that are no longer required. Each cache tier's `max_reconciliation_deletion_percentage` setting controls the maximum percentage of existing files that normal reconciliation may delete in one pass.

**`cache reconcile force`**

Performs the same reconciliation while bypassing the configured percentage deletion limits. It does not bypass unresolved-selection checks, shared-cache dependency protection, physical-cache-root validation, or global preflight.

The explicit reconciliation command prepares all active cache tiers before beginning eviction. If any tier fails preflight, no tier begins deleting files. Filesystem errors during the subsequent execution phase can still result in partial deletion; these errors are reported in the application logs.

Reconciliation uses the currently active runtime views and selections. It does not reload configuration.

## Reload and refresh are separate

A reload applies configuration changes. A refresh updates library and selection state and may populate the cache.

In particular:

> **`reload full force` is not the same as `cache reconcile force`.**

`reload full force` controls full-reload behavior. It does not bypass cache reconciliation deletion limits.

## Submission responses

Commands that are queued for asynchronous processing return an acceptance response. Acceptance means the request was placed in the runtime command queue; it does not mean the operation has completed.

For example, cache reconciliation returns one of:

```text
cache reconciliation accepted
cache reconciliation force accepted
```

Check the application logs and `status` for the eventual result.

---

# 7. `status`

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

---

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

---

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

---

# 8. `refresh`

`refresh` is the command that performs a manual refresh and cache population.

Example:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Successful submission returns:

```text
refresh accepted
```

The command is asynchronous: `accepted` means the request was queued, not that the entire operation has finished.

Use:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

and the application log to monitor progress.

## What refresh does

The refresh operation updates the library/selection state and populates the cache according to the active selection and cache limits.

Conceptually:

```text
Jellyfin/library
       │
       ▼
inventory
       │
       ▼
selection rules
       │
       ▼
selected files
       │
       ▼
cache population
```

The cache's configured limits determine how much can be populated.

For example:

```yaml
limits:
  maximum_size: "50GiB"
  maximum_file_size: "25GiB"
  limit: 25
```

does not mean "copy 25 files immediately when the configuration changes."

It means the cache population process is constrained by those limits when it runs.

---

## Refresh locking

Only one refresh can be active at a time.

If another refresh is requested while one is already running, the socket reports something like:

```text
refresh request ignored: refresh is already active (running for 12s)
```

There is also a post-refresh lockout period configured by the refresh settings.

During that period a new request can return:

```text
refresh request ignored: refresh lockout active (42s remaining)
```

This prevents repeated manual refresh requests from unnecessarily triggering expensive library operations.

---

# 9. `validate cache`

Validate the files currently in the cache against the master's expected metadata.

Example:

```bash
echo "validate cache" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Successful submission:

```text
cache validation accepted
```

Validation checks cached files for conditions including:

- missing files
- size mismatches
- modified-time mismatches
- unreadable files
- permission errors

The results are available through `status`.

Example:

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

Validation does **not** populate missing cache files.

It reports the state of the existing cache.

A staging-cache directory must be distinct from every other cache directory. It cannot be equal to, contain, or be contained by another cache directory. This prevents staging files from overlapping policy-cache storage or another staging cache's contents.

---

# 10. `evict`

Run cache eviction and maintenance to enforce configured cache limits.

Example:

```bash
echo "evict" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Successful submission:

```text
cache eviction maintenance accepted
```

Eviction/maintenance is separate from refresh and cache reconciliation.
- refresh selects media and populates configured caches.
- evict performs cache maintenance and enforces configured storage limits.
- cache reconcile removes cached files that are no longer required by the active selections.
- validate cache inspects cache correctness.
  
See Socket Commands for the reconciliation commands and their safety behavior.
  
Empty directory cleanup
  When eviction removes a cache file, it also attempts to prune empty parent directories.

Pruning proceeds upward from the removed file's parent directory and stops before the cache root. Non-empty directories are preserved. Directory cleanup is best-effort; a directory that cannot be removed does not prevent the file eviction from completing.

Recommended checks
After eviction, inspect the cache status:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Use validate cache when you want to check cache correctness independently of storage maintenance.

---

# 11. `reload what-if`

Evaluate a configuration without applying it to the running runtime.

With the default configuration path:

```bash
echo "reload what-if" | socat - /tmp/jellyfin-policy-cache/status.sock
```

The default path is the configuration file specified by the startup `--config` option. If `--config` is not specified, the default is `config.yaml` (relative to the process working directory).

A specific configuration can be supplied:

```bash
echo "reload what-if /path/to/test-config.yaml" \
  | socat - /tmp/jellyfin-policy-cache/status.sock
```

The response is:

```text
reload what-if accepted
```

The operation is asynchronous.

## Purpose

`reload what-if` is intended for safely checking a proposed configuration before applying it.

It can be used to answer questions such as:

- Does the YAML validate?
- Are the referenced masters valid?
- Are the caches valid?
- What would the views select?
- What cache sizes would result?
- Would the configuration require topology changes?

It does **not** replace the currently running configuration.

---

# 12. `reload full`

Apply the current configuration without restarting the process.

Example:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Response:

```text
reload full accepted
```

The reload is asynchronous.

A successful reload can:

- reload configuration
- reevaluate selections
- update existing views
- apply reflection `staging_cache` additions, changes, and removals; if a newly referenced cache is not initialized, the affected reflection retains its existing attachment and the reload reports an error
- add new views
- remove views
- change view mountpoints
- rebuild affected virtual namespaces
- mount newly required FUSE filesystems
- unmount views that are removed or whose mountpoint changes
- update runtime status

**Reload limitations:** `reload full` always reads the configuration file specified by the startup `--config` option. `reload what-if` without an explicit path uses the same file. Supplying a path to `reload what-if <path>` overrides the startup path for that preview only; it does not change the path used by `reload full`.

Process command-line settings such as the HTTP listen address, allowed subnet, metrics path, status socket, log settings, and PID-file path are startup-only. The metrics bearer token (`metrics.token_file`) is loaded once at startup, and `metrics.cache_stats_ttl` is used to construct the startup metrics provider; changing either setting in a reload does not update the running provider. Restart the process to apply those changes.

For example, changing a view mount from:

```text
./mount-test
```

to:

```text
./mount-test-reload
```

causes the old FUSE session to be unmounted and a new one to be mounted at the new location.

---

## Reloading does not equal refreshing

This distinction is especially important.

### Reload

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

means:

> "Apply the configuration currently on disk."

### Refresh

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

means:

> "Perform the refresh/cache-population operation."

If you change:

```yaml
maximum_size: "500GiB"
```

to:

```yaml
maximum_size: "50GiB"
```

and run:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

the new limit is loaded, but that alone should not be interpreted as a request to fill the cache.

If you also want to run the population process, issue:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

subject to refresh lockout/active-refresh rules.

---

# 13. Typical Cache Workflow

This section describes a typical operating sequence for Jellyfin Policy Cache.

1. Start the service

Start the Jellyfin Policy Cache service and confirm that its FUSE views are mounted.

2. Inspect current status

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```
Check the active views, cache tiers, selected item counts, and cache usage.

3. Review configuration changes

Before applying configuration changes, run a what-if reload:

```bash
echo "reload what-if" | socat - /tmp/jellyfin-policy-cache/status.sock
```
If the proposed configuration is correct, apply it:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```
A full reload is separate from cache reconciliation. It does not bypass the reconciliation deletion limit.

4. Refresh selections and populate caches

Run a refresh:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```
Use status and service logs to monitor progress.

5. Validate cache contents

```bash
echo "validate cache" | socat - /tmp/jellyfin-policy-cache/status.sock
```
Validation checks cache correctness independently of refresh and eviction.

6. Run cache maintenance

```bash
echo "evict" | socat - /tmp/jellyfin-policy-cache/status.sock
```
Eviction enforces configured cache limits. Empty parent directories left by removed files are pruned on a best-effort basis, without removing the cache root.

7. Reconcile stale cache files

When active selections have changed, remove cached files that are no longer required:

```bash
echo "cache reconcile" | socat - /tmp/jellyfin-policy-cache/status.sock
```
The configured max_reconciliation_deletion_percentage limit is enforced independently for each cache tier. All tiers must pass preflight before deletion begins.

If the normal reconciliation is rejected by the percentage limit and you have verified that the proposed deletions are appropriate, you can explicitly bypass that limit:

```bash
echo "cache reconcile force" | socat - /tmp/jellyfin-policy-cache/status.sock
```
The force command bypasses only the percentage limit. It does not bypass unresolved-selection safety checks or other preflight failures.

8. Inspect the result

Run status again and review the service logs:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```
Reconciliation is not transactional: filesystem errors or concurrent changes during execution can still result in partial deletion. Review reported errors before assuming that every candidate was removed.

---

# 14. Changing Configuration Safely

When changing configuration, a useful workflow is:

```bash
echo "reload what-if /path/to/new-config.yaml" \
  | socat - /tmp/jellyfin-policy-cache/status.sock
```

Review the application log.

If the configuration is acceptable, place it at the path specified by the startup `--config` option (or `config.yaml` if omitted), then run:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Then verify:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Finally, if the change requires cache population:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

---

# 15. Monitoring Logs and Metrics

## Logging

Normal foreground operation logs to stderr.

For a more verbose troubleshooting session:

```bash
jellyfin-policy-cache --log-level debug
```

To additionally save logs:

```bash
jellyfin-policy-cache \
  --log-level debug \
  --log-file /tmp/jellyfin-policy-cache.log
```

Then:

```bash
tail -f /tmp/jellyfin-policy-cache.log
```

For normal operation:

```bash
jellyfin-policy-cache --log-level info
```

is the default.

## HTTP Metrics Interface

The application optionally provides an HTTP endpoint exposing runtime metrics in Prometheus text format.

The HTTP interface is disabled by default. To enable it, specify both the listening address and the allowed client subnet.

Example:

```bash
jellyfin-policy-cache \
  --http-listen 192.168.1.10:9108 \
  --http-allowed-subnet 192.168.1.0/24
```

In this example:

- The server listens on `192.168.1.10`, TCP port `9108`.
- Only clients whose IPv4 addresses belong to `192.168.1.0/24` are permitted.
- The metrics endpoint is available at `/metrics`.

The resulting endpoint is:

```text
http://192.168.1.10:9108/metrics
```

You can test it from an allowed client:

```bash
curl http://192.168.1.10:9108/metrics
```

A request from outside the allowed subnet receives HTTP `403 Forbidden`.

### Cache statistics refresh interval

Cache size and file-count metrics are collected together in one directory traversal per cache. Results are reused until the configured interval expires. The default is five seconds.

Configure the interval with `metrics.cache_stats_ttl`:

    metrics:
      cache_stats_ttl: "5s"

The value must be a valid, non-zero duration.

### Optional bearer-token authentication

An additional bearer token can be required by configuring metrics.token_file in the YAML configuration file.

Example:

```yaml
metrics:
  token_file: metrics.token
```
The token file path may be absolute or relative. Relative paths are resolved relative to the directory containing the YAML configuration file, not the process working directory.

Create the token file with a single printable ASCII token:

```bash
umask 077
openssl rand -hex 32 > metrics.token
chmod 600 metrics.token
```
The token file should be readable only by the service account and administrators who need access. Do not place the token in application logs, command-line arguments, or publicly accessible files.

The token is read once during application startup. Changing the file or reloading the YAML configuration does not update the active token. Restart the application after changing the token.

When token authentication is configured, every request must include exactly one valid Authorization header using the Bearer scheme:

```bash
curl \
  -H "Authorization: Bearer $(cat metrics.token)" \
  http://192.168.1.10:9108/metrics
```
Requests with a missing, invalid, or duplicate Authorization header receive HTTP 401 Unauthorized.

The IPv4 subnet restriction remains active whether or not bearer authentication is configured. Both checks must pass when a token is enabled.

### Exposed metric series

The endpoint currently exposes the following 63 series:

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
jpc_playback_gate_oldest_wait_seconds
jpc_playback_gate_matches_total
jpc_playback_gate_timeouts_total
jpc_playback_gate_poll_errors_total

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

Playback-gate gauges are aggregated across registered mounts. `jpc_playback_gate_matches_total` counts eligible pending requests matched to active Jellyfin sessions, not successful activations. `jpc_playback_gate_poll_errors_total` increments once per failed `/Sessions` call for a master.

`jpc_master_idle_seconds` and `jpc_staging_master_idle_seconds` are absent
while the master holds active file leases. Staging counters reset when the
process restarts. The `status` socket output includes a `staging_caches` array
with the same figures plus `last_error` and the masters each staging cache
serves (with `idle_seconds`).

If --http-listen is not supplied, the HTTP server is disabled and the token file is not loaded.

Staging-cache metrics describe temporary staged copies and staging activity. They are separate from policy-cache capacity, selected-size, and population metrics. A file being present in a staging cache does not mean it has been selected or populated into a policy cache.

### Custom metrics path

The default endpoint is `/metrics`.

To use a different path:

```bash
jellyfin-policy-cache \
  --http-listen 192.168.1.10:9108 \
  --http-allowed-subnet 192.168.1.0/24 \
  --http-metrics-path /internal/prometheus
```

The endpoint is then:

```text
http://192.168.1.10:9108/internal/prometheus
```

### Prometheus scrape configuration

Add a scrape job to the Prometheus configuration:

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

Replace `192.168.1.10` with the actual IP address of the Jellyfin Policy Cache server.

The Prometheus server's source IP must belong to the configured `--http-allowed-subnet`.

For example, if Prometheus runs at `192.168.1.20`, the following configuration permits it:

```bash
--http-allowed-subnet 192.168.1.0/24
```

After reloading Prometheus, verify that the `jellyfin-policy-cache` target is reported as **UP**.

### Network security

The metrics endpoint uses plain HTTP. Bearer-token authentication does not encrypt the token or the metrics response while they are in transit.

The allowed subnet is checked by the application for each client connection. It is an application-level access restriction, not a replacement for firewall rules.

Docker bridge networking caveat: When clients connect through Docker bridge NAT, the application may see the Docker gateway address rather than the original client address. In that situation, multiple containers can appear to originate from the same gateway IP, making the subnet restriction less meaningful as a per-client control. Bearer-token authentication provides an additional application-level restriction.

IPv6 clients, including IPv4-mapped IPv6 addresses, are denied. The HTTP access policy supports IPv4 only.

Recommended practices:

- Bind to the server's intended LAN address instead of 0.0.0.0 when practical. 
- Restrict access with --http-allowed-subnet. 
- Enable bearer-token authentication when appropriate. 
- Protect the token file with restrictive filesystem permissions. 
- Use firewall rules to limit access to the monitoring host or subnet. 
- Do not expose the metrics endpoint directly to untrusted networks or the public internet. 
- Use an appropriately secured VPN or TLS-enabled reverse proxy when monitoring across an untrusted network.

Important: A bearer token sent over plain HTTP can be intercepted by someone able to observe the network traffic. Use TLS termination or a trusted encrypted network when token confidentiality matters.
---

# 16. Development Operation

During development, the application can be run directly from the project:

```bash
cd ~/jellyfin-policy-cache
cargo run
```

For an optimized build:

```bash
cargo run --release
```

Build only:

```bash
cargo build --release
```

Tests:

```bash
cargo test
```

Release tests:

```bash
cargo test --release
```

The development instance should use development-specific configuration, cache paths, and mountpoints rather than the production locations.

For example, development views may be mounted under:

```text
/home/user/jellyfin-policy-cache/mount
/home/user/jellyfin-policy-cache/mount-secondary
/home/user/jellyfin-policy-cache/mount-test-reload
```

while production views may use:

```text
/media/jpc-main
/media/jpc-mobile1
```

Do not accidentally run a development configuration against production mountpoints.

---

# 17. Production Operation

A production deployment normally runs the installed release binary rather than `cargo run`.

Example:

```text
/usr/local/bin/jellyfin-policy-cache
```

The production service should use its configured systemd unit, configuration directory, runtime directory, and storage paths.

The repository includes [`jpc-systemd.sample.service`](jpc-systemd.sample.service)
as a starting point. Copy it to
`/etc/systemd/system/jellyfin-policy-cache.service`, review every path, account,
mount dependency, and network setting, then run `systemctl daemon-reload`.

The sample uses `Type=notify` because JPC sends systemd a READY notification
after its virtual filesystems have mounted. `WorkingDirectory` determines the
default `config.yaml` location; with the sample, that is
`/etc/jellyfin-policy-cache/config/config.yaml`. The sample also uses
`RuntimeDirectory` for the status socket and `LogsDirectory` for its PID and
log files. systemd creates those directories with the configured service
account ownership.

`Before=jellyfin.service` establishes ordering only; it does not by itself
cause JPC to start when Jellyfin starts. If Jellyfin must require JPC, add a
drop-in to the Jellyfin unit with `Requires=jellyfin-policy-cache.service`
and `After=jellyfin-policy-cache.service`, then reload systemd. Adapt this
dependency to the actual Jellyfin unit name and desired failure behavior.

The sample enables the optional HTTP metrics listener on all IPv4 interfaces
but restricts clients to the example `192.168.1.0/24` subnet. Change this to
your intended interface and trusted subnet, or remove both HTTP options to
disable the endpoint. See [Monitoring Logs and Metrics](#15-monitoring-logs-and-metrics)
and [SECURITY.md](SECURITY.md) before exposing it.

The service account configured by systemd's `User` and `Group` settings must
own the cache and snapshot directories and their contents. It must also be
able to traverse their parent directories.

JPC applies restrictive permissions to newly created cache and snapshot
content, but does not repair permissions on existing content at startup.
Administrators upgrading from an earlier version should inspect and secure
existing storage manually.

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

Change `OWNER` to match the service account configured in the systemd unit.

The runtime socket may therefore be different from the development default.

Always check the service configuration for the actual `--status-socket` path before issuing commands.

For example:

```bash
systemctl status jellyfin-policy-cache
```

and then:

```bash
echo "status" | socat - /run/jellyfin-policy-cache.sock
```

if that is the configured socket.

---

# 18. FUSE Mounts

Each configured view normally corresponds to one FUSE mount.

Example:

```text
jellyfin-policy-cache-view_main
    on /media/jpc-main
    type fuse
```

The application owns the FUSE filesystem session.

A view can be:

- mounted normally
- removed during a full reload
- remounted when its mountpoint changes
- newly mounted when added to configuration
- unmounted when removed from configuration

A successful reload does not require restarting the entire process.

---

### FUSE access control

Each view and reflection uses an effective access policy. An object-level `access` setting overrides the global policy; otherwise, the top-level `access` setting applies.

The `owner`, `root-and-owner`, and `all` presets use FUSE session ACLs. Explicit `users` policies use Linux request UIDs to authorize access, with root (UID 0) always permitted.

Access is checked for metadata and file operations, including reads through already-open file handles. Releasing a file handle is not restricted, so cleanup and resource release can always complete.

FUSE `DefaultPermissions` remains enabled. Virtual directories use mode `0755` and files use mode `0644`; normal permission-bit checks therefore continue to apply in addition to the configured access policy.

View `uid` and `gid` settings describe virtual filesystem entry ownership. They do not define the access policy.

Changes to a view's or reflection's effective access policy are mount-affecting configuration changes and are applied when the configuration is fully reloaded.

# 19. Offline Master Behavior

The master is the authoritative storage location. The cache can serve cached content even when the master is unavailable, but it cannot supply uncached file content.

When the master is unavailable:

- Cached files can still be served from the cache.
- Uncached files cannot be opened because their content is unavailable.
- Metadata for selected files may still be represented by the virtual filesystem.

For an uncached read on a reflection with a staging cache, the playback
gate can wait for a matching, unpaused Jellyfin `/Sessions` entry before
attempting to access the master. If playback matches and availability is
enabled with the `playback-match` activation trigger, JPC can activate the master and retain
a lease for the read. Views do not use the playback gate; they can still use
the configured ordinary master-availability behavior, including
`on-read-miss` activation. Neither mechanism makes uncached content available
while the master remains offline.

## Master availability commands

Use the configured socket path in place of the example below:

```bash
SOCK=/tmp/jellyfin-policy-cache/status.sock

echo "availability status" | socat - "$SOCK"
echo "master wake jellyfin_main" | socat - "$SOCK"
echo "master online jellyfin_main" | socat - "$SOCK"
echo "master offline jellyfin_main" | socat - "$SOCK"
echo "master shutdown jellyfin_main" | socat - "$SOCK"
```

- `availability status` reports each registered master's state, manual-offline flag, whether the orchestrator started it, and its last transition time.
- `master wake` invokes the activation path and waits for readiness. It fails if availability is disabled, the master cannot be activated, or readiness cannot be established.
- `master online` only tests readiness; it does not run the wake command. If the test fails, the master remains manually offline.
- `master offline` sets a manual-offline override. It does not run the shutdown command or physically power down the master. Automatic activation is blocked while the override is set.
- `master shutdown` runs the configured shutdown command. It refuses to proceed while active file leases exist, blocks new activation during shutdown, and waits for offline confirmation.

Wake and shutdown commands run in managed process groups. When the command's leader exits, the remaining processes in its process group are terminated.
Commands must therefore complete their required work before exiting. Do not rely on backgrounded processes surviving command completion: this includes processes started with `nohup`, shell backgrounding (`&`), or helpers that fork into the background.

A successful shutdown requires confirmation that the master is no longer ready. A failed shutdown command, unsuccessful verification, or deactivation timeout is reported as a failure; the master remains marked offline to prevent automatic reactivation.

To clear a manual-offline override, use `master online <id>` after the master is ready. This command checks readiness rather than waking the master.

Availability orchestration must be enabled globally and for the individual master. Wake and shutdown commands must also permit the requested manual or automatic operation through their respective policies.

For playback-gated read behavior, including session matching, activation requirements, and timeout handling, see Section 2.12.2, **Activation triggers**.

---

# 20. Cache Limits

Cache limits control population/maintenance behavior.

Common limits include:

### Maximum size

```yaml
maximum_size: "500GiB"
```

Limits total cache storage.

### Minimum free space

```yaml
minimum_free_space: "50GiB"
```

Preserves free space on the filesystem containing the cache.

### Maximum file size

```yaml
maximum_file_size: "25GiB"
```

Prevents individual files above the configured size from being populated.

### File-count limit

```yaml
limit: 25
```

Limits the number of files selected/populated according to the cache population logic.

Changing these settings and performing:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

loads the new configuration.

It does not mean that all desired cache contents are immediately copied.

Use:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

when an actual refresh/population operation is wanted.

---

# 21. Understanding `status`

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

---

# 22. Common Operational Mistakes

## "I changed the cache size but the cache is still empty."

Changing:

```yaml
maximum_size: "50GiB"
```

and running:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

changes the active configuration.

It does not necessarily populate the cache.

Run:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

to request cache population.

---

## "Validate says the cache is empty."

If status reports:

```text
file_count: 0
size: 0
```

then there is nothing to validate.

Run a refresh/population first.

---

## "Refresh says it was accepted but nothing happened immediately."

Socket commands are queued for asynchronous processing.

For example:

```text
refresh accepted
```

means the request was accepted by the runtime command interface.

It does not mean that copying has already completed.

Monitor the log and query:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

---

## "Refresh is being ignored."

A refresh can be rejected because:

1. another refresh is already active, or
2. the configured refresh lockout period has not expired.

The socket response explains which condition applies.

---

## "I changed a mountpoint and the old mount is still there."

A full reload handles topology changes by unmounting the old FUSE session and mounting the new one.

Run:

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Then verify:

```bash
mount | grep jellyfin-policy-cache
```

and:

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

---

## "I used `--no-startup-refresh` and expected refreshes to be permanently disabled."

`--no-startup-refresh` only affects startup.

Manual refresh remains available:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

---

# 23. Quick Command Reference

All commands below use the status socket:

```text
/tmp/jellyfin-policy-cache/status.sock
```

### Inspect status

```bash
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
```

### Refresh selections and populate caches

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

### Validate cache contents

```bash
echo "validate cache" | socat - /tmp/jellyfin-policy-cache/status.sock
```

### Run cache eviction and maintenance

```bash
echo "evict" | socat - /tmp/jellyfin-policy-cache/status.sock
```

### Reconcile stale cache files

Use the configured deletion-percentage guard:

```bash
echo "cache reconcile" | socat - /tmp/jellyfin-policy-cache/status.sock
```

Explicitly bypass only the percentage guard:

```bash
echo "cache reconcile force" | socat - /tmp/jellyfin-policy-cache/status.sock
```

The force command does not bypass unresolved-selection checks or other preflight failures.

### Test configuration changes

```bash
echo "reload what-if" | socat - /tmp/jellyfin-policy-cache/status.sock
```

### Apply configuration changes

```bash
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock
```

`reload full force` retains its existing reload-force semantics. It does not bypass the cache reconciliation deletion limit.

### Follow service logs

```bash
journalctl -u jellyfin-policy-cache.service -f
```

---



# 24. Command Semantics at a Glance

The main commands have distinct responsibilities:

| Command | Purpose |
|---|---|
| `status` | Inspect runtime state, views, and cache usage |
| `reload what-if` | Preview configuration changes without applying them |
| `reload full` | Apply configuration changes and rebuild runtime state |
| `refresh` | Refresh selections and populate caches |
| `validate cache` | Inspect cache correctness |
| `evict` | Enforce configured cache storage limits |
| `cache reconcile` | Remove cached files no longer required by active selections, subject to the configured deletion limit |
| `cache reconcile force` | Perform the same reconciliation while bypassing only the percentage deletion limit |

### Operational flow

```text
Configuration
     |
     v
reload what-if
     |
     v
reload full
     |
     v
Running application
     |
     v
refresh
     |
     v
Selected media
     |
     v
Cache population
     |
     +----------------------+
     |                      |
     v                      v
validate cache          evict
                            |
                            v
                    Storage maintenance

Changed selections
     |
     v
cache reconcile
     |
     v
Remove stale cached files
```

### Important distinctions

**`refresh` is not reconciliation.** Refresh updates selections and populates caches. It does not replace the explicit stale-file cleanup operation.

**`evict` is not reconciliation.** Eviction enforces configured storage limits. Reconciliation removes files that are no longer required by active selections.

**Reconciliation is guarded.** The configured `max_reconciliation_deletion_percentage` applies independently to each cache tier. All tiers must pass preflight before deletion begins.

**Force has a narrow scope.** `cache reconcile force` bypasses the percentage limit only. It does not bypass unresolved-selection checks or other preflight failures.

**Reload force is separate.** `reload full force` retains its existing reload behavior and does not bypass the reconciliation deletion limit.

**Reconciliation is not transactional.** Once execution begins, filesystem errors or concurrent changes can still cause partial deletion. Review the operation's logs and reported errors.



---

# 25. Recommended Operational Sequence

For a normal configuration change:

```bash
# 1. Check current state
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock

# 2. Test the new configuration
echo "reload what-if /path/to/config.yaml" \
  | socat - /tmp/jellyfin-policy-cache/status.sock

# 3. Apply the configuration
echo "reload full" | socat - /tmp/jellyfin-policy-cache/status.sock

# 4. Verify views and selection
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock

# 5. Populate the cache if required
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock

# 6. Verify cache contents
echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock

# 7. Validate cached files when appropriate
echo "validate cache" | socat - /tmp/jellyfin-policy-cache/status.sock
```

This separates configuration changes, cache population, and cache verification so that each operation has a clear purpose.

---



# Glossary

| Term | Meaning |
|---|---|
| **Master** | Authoritative media storage and path-mapping source. |
| **Policy cache** | Persistent cache populated from files selected by a view's rules. |
| **Staging cache** | Separate cache for temporary demand copies; staged files are not policy selections. |
| **Tier** | An ordered cache choice used by a view when locating a selected file. |
| **Lease** | A runtime reference that keeps a master active while an operation or open file handle depends on it. |
| **Reflection** | An independent read-only FUSE presentation of a configured master path, optionally backed by a staging cache. |
| **Playback gate** | A deferred-read mechanism for uncached reflection reads with staging enabled; it checks for a matching active Jellyfin session before allowing the master read to proceed. |

---

# 26. Current Socket Interface

The following commands are available through the Jellyfin Policy Cache status socket:

```text
help
status

refresh
refresh force

refresh reflection
refresh reflection force
refresh reflection <id>
refresh reflection <id> force

refresh reflections
refresh reflections force
refresh reflections <id>
refresh reflections <id> force

validate cache
evict

cache reconcile
cache reconcile force

reload what-if
reload what-if <path>
reload full
reload full force

availability status
availability master online <id>
availability master offline <id>
availability master wake <id>
availability master shutdown <id>
```

### Refresh force

- `refresh force` bypasses only the refresh lockout check and forces a policy namespace reload for views even when their selection is unchanged.
- It does not bypass the check for an already-active refresh; the request is rejected while another refresh is running.
- It uses the normal refresh queue, so queue-capacity failures still apply.

### Cache reconciliation

- `cache reconcile` runs stale-cache reconciliation with the configured deletion-percentage limit.
- `cache reconcile force` bypasses only that percentage limit.
- Both commands perform global preflight across cache tiers before beginning deletion.
- Unresolved selections and other preflight failures still prevent deletion.
- Reconciliation is not transactional; inspect service logs for execution errors.

Staging caches are reconciled separately from policy-cache selection.

- Staged files are not considered selected files and do not contribute to selected-size calculations.
- A staged file is not deleted merely because it is absent from the current selection.
- Staged files whose recorded master metadata no longer matches the current master inventory may be removed, subject to the configured deletion limit.
- If the master is unavailable or its inventory cannot be obtained, reconciliation must not interpret the missing inventory as evidence that staged files are stale.
- Staging-cache size and file-count limits are enforced independently of policy-cache limits.
- Files with active staging copies or open staged handles are protected from eviction.

When a staged file becomes selected for a policy cache, it can be promoted into that cache if its size and modification time still match the master metadata. Promotion uses a rename when the paths are on the same filesystem, or a copy followed by removal when they are on different filesystems.

### Reload semantics

- `reload what-if` previews configuration changes.
- `reload full` applies configuration changes.
- `reload full force` retains its existing reload-force behavior. It does not bypass the cache reconciliation deletion limit.
- Staging cache definitions are applied on `reload full`: limits and copy settings update in place; a changed `path` creates a new staging cache object (copies in flight on the old one finish or cancel on their own). A reload fails before changing any view if a staging directory cannot be created.

## 27. Jellyfin Compatibility

JPC uses the Jellyfin MediaBrowser authorization scheme with API-key
authentication. The oldest Jellyfin version verified by the compatibility
tests is 10.7.7.

The compatibility targets are maintained in one manifest:
`tests/jellyfin/versions.json`. It defines the container images, expected
versions, test ports, and authentication expectations used by the local
runner and GitHub Actions workflow.

The pinned compatibility targets are Jellyfin 10.7.7, 10.11.11, and
12.0.0. A separate rolling `latest` target is tested by the weekly
GitHub Actions schedule.

The GitHub Actions workflow,
`.github/workflows/jellyfin-compatibility.yml`, supports manual dispatch
of the pinned matrix and a weekly scheduled run of the rolling `latest`
image. Both hosted execution modes have completed successfully, including
all three pinned targets and the rolling `latest` target.

See [Jellyfin Compatibility](docs/JELLYFIN_COMPATIBILITY.md) for the
complete matrix, authentication behavior, test procedure, and results.

Versions older than 10.7.7 and releases between the pinned versions
have not been individually verified. The rolling `latest` result only
establishes compatibility with the image version observed during that
particular test run.
