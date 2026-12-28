# Configuration

[Back to README](../README.md)

- [Files and samples](#files-and-samples)
- [Top-level options](#top-level-options)
- [Access and FUSE mounts](#access-and-fuse-mounts)
- [Masters](#masters)
- [Caches](#caches)
- [Views](#views)
- [Selection rules](#selection-rules)
- [Complete rules example](#complete-rules-example)
- [Refresh configuration](#refresh-configuration)
- [Library snapshots](#library-snapshots)
- [Library retry configuration](#library-retry-configuration)
- [Reflections](#reflections)
- [Sharing cached files across views](#sharing-cached-files-across-views)

## Files and samples

JPC is configured with one YAML file, `config.yaml` in the working directory by default (`--config` overrides it). Unknown keys are rejected, so a misspelled or unsupported field fails loading instead of being ignored.

| Sample (in the repository and release archives) | Use |
|---|---|
| `config.basic.sample.yaml` | Starting point: one Jellyfin master, one cache, one view with a `recently_added` rule, one reflection |
| `config.full.sample.yaml` | Complete reference: supported options with effective defaults, optional settings and a multi-tier cache |

```bash
cp config.basic.sample.yaml config.yaml    # or config.full.sample.yaml
```

Edit the copy, not the samples. They are not ready to run: check the Jellyfin credentials, Jellyfin-to-local path mappings, cache directories, view mountpoints and reflection root.

Keys and enum values use `snake_case`. Identifiers you choose (master, view and cache IDs, rule names) are free-form and kept as written.

## Top-level options

The following top-level keys are supported:

| Key | Required | Description |
|---|---|---|
| `masters` | Yes | Master media sources and their path mappings |
| `caches` | Yes | Cache storage locations and placement policies |
| `cache_order` | No | Optional global cache priority order; defaults to cache declaration order |
| `views` | Yes | Virtual filesystem views, selection rules, and view limits |
| `refresh` | No | Automatic and read-triggered refresh behavior |
| `availability` | No | Global master availability and readiness settings; disabled by default. See [Availability](AVAILABILITY.md) |
| `reflections` | No | Additional reflected filesystem mounts; defaults to an empty list |
| `share_cached_files_across_views` | No | Controls whether cached files may be shared across views; defaults to `false` |
| `library_snapshots` | No | Persistent library snapshot configuration; defaults to disabled |
| `library_retry` | No | Library loading retry configuration; uses built-in defaults when omitted |
| `metrics` | No | Cache-statistics TTL and optional token file. See [HTTP metrics](OPERATIONS.md#http-metrics-interface) |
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

## Access and FUSE mounts

Each view and reflection is its own FUSE mount (`type fuse`, named like `jellyfin-policy-cache-view_main`). A full reload mounts new ones, unmounts removed ones and remounts those whose mountpoint changed, without restarting the process.

### FUSE access control

The top-level `access` setting is the default for all mounts (default: `all`). A view or reflection can override it with its own `access`.

| Value | Who is allowed |
|---|---|
| `owner` | The FUSE mount owner |
| `root_and_owner` | root and the mount owner |
| `all` | All local users |
| `users: [1000, 1001]` | The listed Linux UIDs; root (UID 0) is always permitted. At least one UID. No group rules |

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

- `all` and `users` mount with FUSE `allow_other`. Unless JPC runs as root, `/etc/fuse.conf` needs an uncommented line reading exactly `user_allow_other` (restart JPC after adding it), or startup fails. `owner` and `root_and_owner` do not need it.
- **Security:** `access: all` lets any local user read the files the mount exposes, not only the Jellyfin account. Restrict it if that matters.
- `owner`, `root_and_owner` and `all` use FUSE session ACLs; `users` lists are checked against the request UID. Checks cover metadata and file operations, including reads on already-open handles. Releasing a handle is never blocked.
- Unix permission bits still apply (`DefaultPermissions`): virtual directories are `0755`, files `0644`.
- A view's `uid` and `gid` set the ownership shown on its entries. They do not control access.
- An access change affects the mount and is applied by a full reload.

## Masters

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

## Caches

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

#### How staging works

A view checks its policy caches and staging cache before reading from the master; a reflection checks only its staging cache. When an uncached master file is read:

1. A copy starts (or is joined) only if a current, unpaused Jellyfin session for the same master is playing exactly that path, and the file's size matches the indexed master size. Background scans and other reads access the master as usual but stage nothing. See [Session-authorized staging](AVAILABILITY.md#activation-triggers).
2. The copy holds its own master lease. When it completes, open handles switch to the staged copy without interrupting the reader; reads already in flight finish first.
3. When all leases are released, a master that JPC activated becomes eligible for [idle shutdown](AVAILABILITY.md#idle-deactivation).

To limit `/Sessions` traffic, a path already confirmed as playing is not re-checked for ordinary reads for up to six hours per master (32 recent items at most, kept through empty session responses). A deferred read for an offline master always checks afresh. Holding a read while the master wakes is the job of the [playback gate](AVAILABILITY.md#activation-triggers).

#### Staging cache maintenance

- **Eviction** removes the least recently read copy first. JPC records access time itself at open and close (at most once a minute per file, independent of the filesystem's `relatime`/`noatime` setting), and never changes modification time, which validates the copy. Open and in-progress files are never evicted. If a new copy cannot fit, it is skipped and the file streams from the master.
- **Reconciliation** never removes a staged file just because it is not selected. It removes copies whose size or modification time no longer match the master, within the deletion limit (nothing is removed for a master that failed to load, or for files missing from the inventory), then enforces `limits`.
- **Promotion:** when a rule selects a staged file, population moves it into the policy cache (rename on the same filesystem, otherwise copy and remove) if size and modification time still match and the master's metadata is readable.
- Staging limits are enforced separately from policy-cache limits, staged files never count toward selected size, and they never protect a policy-cache file from eviction.
- A staging directory must not equal, contain or sit inside another cache directory.

### Cache limits

| Field | Effect |
|---|---|
| `maximum_size` | Maximum total size of the cache |
| `minimum_free_space` | Free space to preserve on the filesystem holding the cache |
| `maximum_file_size` | Larger files are not populated into this cache |
| `limit` | Maximum number of files |

Sizes are written like `500GiB`, `20GiB` or `1TiB`. Limits apply when population or maintenance runs: a reload loads new values but copies nothing, so run `refresh` to populate.

### Cache placement policies

`placement` decides how a tier takes part in placement; `allow_duplicates` (default `false`) separately decides whether a file may be copied to more than one tier.

- `fallback` (default): once an eligible placement succeeds, later fallback tiers are not used for it.
- `independent`: the tier is populated independently, and placement continues to later tiers.

### Cache reconciliation deletion limit

`max_reconciliation_deletion_percentage` controls how many existing files may be removed from this cache tier in one pass. It applies to the removal of unselected files during **every refresh** as well as to `cache reconcile`.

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

A value of `0` prevents both refresh and `cache reconcile` from deleting unselected files. The explicit `cache reconcile force` command bypasses the percentage restriction. When a refresh exceeds the limit for a tier, nothing is removed from that tier, an error is reported, and the refresh still goes on to populate.

With small file counts the floor matters: at 50%, a tier holding one file can never have it removed without `force`.

An unresolved selection or failed tier preflight aborts explicit reconciliation before eviction begins. All active tiers must pass preflight before any tier starts deleting files.

The eviction phase is not transactional. Filesystem errors during execution can still result in partial deletion; these errors are reported in the application logs.

## Views

A view defines a virtual filesystem mount and the media-selection policy exposed through it.

```yaml
views:
  - id: view_main
    mount: "/media/jpc-main"

    master: jellyfin_main
    cache: cache_ssd

    # Optional per-mount playback-gate capacity (defaults to 4).
    playback_gate:
      max_pending: 4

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
| `playback_gate` | No | Per-view playback-gate settings; `max_pending` defaults to `4` and limits pending requests per mount |
| `selection_from` | No | Reference to another configured view |
| `limits` | No | Optional view-level selection limits |
| `rules` | Yes | Media-selection rules |

### Namespace modes

- `policy`: exposes the namespace constructed from the view's selection policy. This is the default.
- `all_master`: exposes the full master namespace rather than limiting the namespace to policy-selected items.

### Cache tiers

`cache_tiers` lists the caches a view may use. It is membership only: priority is the global `cache_order` (or the `caches:` declaration order) filtered to this list.

- If omitted, the view uses its primary `cache` only. `cache` stays required even when `cache_tiers` is set.
- If given, the list must not be empty, and each ID must be unique and refer to a configured cache.
- A view may include at most one `role: staging` cache, besides its policy caches. It is not a policy tier: it takes no part in placement, ordering or eviction order, or in selection and selected size. A staged hit is served without opening the master.
- If `cache` names a staging cache, `cache_tiers` must still include a policy cache; the highest-priority one acts as the primary.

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

A view with `cache_tiers: [cache_usb, cache_hdd]` uses `cache_usb`, then `cache_hdd`, and cannot use `cache_ssd`. A cache left out of a view can neither satisfy its placement nor suppress placement into its own caches, even if another view has already stored the same media there.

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

- Rules accumulate from the oldest ancestor down; a view's own rules follow the inherited ones. Priority still decides overlaps, and inherited rules keep their relative order.
- Limits can only tighten: the smallest `maximum_size`, `maximum_file_size` and `limit` in the chain apply.
- Only rules and view limits are inherited. Mountpoint, caches and tiers, namespace, ownership and other settings stay independent.
- The source must use the same master. Unknown sources, cross-master inheritance and cycles are rejected.
- Refresh is scheduled globally: a child does not need its source to refresh first.

### View limits

| Field | Description |
|---|---|
| `maximum_size` | Maximum total selected media size for the view |
| `maximum_file_size` | Maximum individual file size eligible for the view |
| `limit` | Maximum number of selected files |

View limits govern the view's selection. They are distinct from cache limits, which govern physical cache storage.

## Selection rules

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
- `currently_watching`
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

| Field | `pinned` | `recently_added` | `episode_window` | `currently_watching` | `season_episodes` |
|---|:---:|:---:|:---:|:---:|
| `filter` | Yes | Yes | No | No | Yes |
| `sort` | No | Yes | No | No | Yes* |
| `episode_sort` | No | No | No | No | Yes |
| `series_sort` | No | No | No | No | Yes |
| `limit` | Yes | Yes | Yes | Yes | Yes |
| `limit_series` | No | No | No | No | Yes |
| `limit_per_series` | No | No | No | No | Yes |
| `ids` | Yes | No | No | No | No |
| `behind` | No | No | Yes | Yes | No |
| `ahead` | No | No | Yes | Yes | No |
| `seasons` | No | No | No | No | Yes |

Omit fields a rule type does not use. \*For `season_episodes`, `sort` is an older alias for `episode_sort`; a rule cannot set both.

### Pinned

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

### Recently added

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

### Episode window and currently watching

Both rules select a window of episodes around anchor episodes. They differ in the anchor:

| Type | Anchors |
|---|---|
| `episode_window` | Every matching Jellyfin Next Up episode |
| `currently_watching` | Every actively playing episode in Jellyfin sessions |

```yaml
- name: next-up-window
  type: episode_window
  priority: 40
  behind: 1
  ahead: 1

- name: currently-watching-window
  type: currently_watching
  priority: 40
  behind: 1
  ahead: 1
```

| Field | Default | Description |
|---|---:|---|
| `behind` | `0` | Number of episodes before each anchor episode to include |
| `ahead` | `0` | Number of episodes after each anchor episode to include |

- Every valid anchor is always included, even beyond `limit`; `limit` only caps the surrounding episodes. With several anchors the total can therefore exceed it.
- `behind` and `ahead` count episodes before and after the anchor (both `0` selects only the anchor), so a series contributes up to `behind + ahead + 1` per anchor.
- Episodes are ordered by season and episode number. Several anchors in one series each get a window; overlaps are deduplicated.
- Neither rule uses `filter` or `sort`.

#### When `currently_watching` takes effect

- It is evaluated only when selections are calculated (at startup, refresh and reload). Starting playback does not by itself change the selection.
- Paused sessions are not anchors, so a refresh that runs during a pause drops that window.
- Sessions from **all** users count, unlike Next Up, which is loaded for the configured `user_id`.
- To move the window as playback advances, pair it with [playback episode refresh](#jellyfin-library-scan). Keep the threshold no larger than `ahead`, or playback asks for a refresh immediately after one.

### Season episodes

Selects episodes from given seasons, independent of Next Up and watched status.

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

Only episodes with valid, positive season and episode numbers are eligible, so season 0 specials are never selected. `filter` narrows the candidates.

| `seasons` value | Selects |
|---|---|
| omitted | Season 1 |
| `[1, 3, 5]` | The listed seasons |
| `"all"` (any case) | Every positive-numbered season |
| `"1-5"` | An inclusive range; the start must be positive and the end not smaller |

No other forms are supported.

Selection proceeds in this order:

1. Episodes are sorted within each series by `episode_sort` (default: `season_number`, then `episode_number`, ascending).
2. Series are ordered by `series_sort` (default: name, case-insensitive ascending, series key as tie-breaker). It takes the same criteria; an episode-level criterion compares each series by its first episode after `episode_sort`.
3. The limits apply. All are optional and must be greater than zero.

| Limit | Caps |
|---|---|
| `limit_series` | Number of series |
| `limit_per_series` | Episodes from each series |
| `limit` | Total episodes across the retained series |

4. The result is interleaved round-robin: the first episode of each series, then the second of each, and so on. This also sets each episode's relative `item_order`.

## Complete rules example

This example combines all five rule types in one view:

```yaml
views:
  - id: view_main
    mount: "/media/jpc-main"
    master: jellyfin_main
    cache: cache_ssd

    rules:
      - name: now-watching
        type: currently_watching
        priority: 1500
        behind: 1
        ahead: 3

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

## Refresh configuration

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
| `playback_episode_refresh_threshold` | `0` | Request a refresh when the consecutive selected episodes from the playing one number this many or fewer, including none; watch status is ignored; `0` disables this behavior |

Read-triggered refresh is disabled by default. Set `read_trigger: enabled` to activate it. The completion threshold is an end-of-file tolerance: with the default `1MiB`, a read can qualify when it reaches to within 1 MiB of the file's end. A zero periodic interval means no periodic refresh is scheduled.

#### Playback episode refresh

With `playback_episode_refresh_threshold` above `0`, playing an episode can request a refresh. JPC counts the consecutive episodes, starting with the playing one, that are selected by any view of that master (after view limits). If the count is at or below the threshold, including zero, a refresh is requested.

- Episodes follow season and episode order, and counting stops at the first unselected one. Gaps in numbering are not inferred, and watch status is ignored (so re-watching needs no flag changes).
- The playing episode must be in a view's library index with identifiable series and position, but need not be selected. Movies, season 0 specials, episodes without valid positive numbers and items not yet loaded never trigger.
- So playing any unselected episode requests a refresh, even if no rule would select that series.
- Detection uses the shared per-master `/Sessions` poller and fires for newly active, unpaused items. Continuous playback does not repeat it; stopping and restarting can. No staging cache or deferred read is needed.
- The request is a normal, non-forced refresh. If one is already running, the lockout is active or the queue is full, it stays pending and is retried.

### Jellyfin library scan

The optional `refresh.jellyfin_library_scan` subsection integrates a
Jellyfin library scan into the JPC refresh workflow. It is disabled by
default. When enabled and its activation condition matches, JPC refreshes the
master's reflection namespace first, then starts or waits for Jellyfin's
`RefreshLibrary` task. After that task completes successfully, JPC continues
with its own library and Next Up refresh.

```yaml
refresh:
  jellyfin_library_scan:
    enabled: true
    activation:
      - automatic
      - snapshot
      - staging_copy
      - master_already_online
    poll_interval: 5s
    timeout: 10m
    min_interval: 0
    continue_on_failure: false
```

| Field | Default | Description |
|---|---|---|
| `enabled` | `false` | Enables the optional Jellyfin library scan |
| `activation` | `[]` | List of independent conditions that request a scan |
| `poll_interval` | `5s` | Interval between Jellyfin task-state checks |
| `timeout` | `10m` | Maximum time JPC waits for the scan |
| `min_interval` | `0` | Minimum time between performed scan attempts; `0` disables the interval |
| `continue_on_failure` | `false` | Whether JPC proceeds with its library refresh after a scan failure or timeout |

**Minimum intervals.** The scan, media-info repair and each follow-up task have their own `min_interval`. A performed attempt starts it, even one that fails, times out or is interrupted. A skipped one neither starts nor extends it. The history is in memory and resets when JPC restarts.

The activation values are independent OR conditions:

| Value | When it requests a Jellyfin scan |
|---|---|
| `manual` | A user-initiated JPC refresh |
| `automatic` | An automatic JPC refresh, including periodic, completed-read, and playback episode-threshold refreshes |
| `snapshot` | A periodic background library snapshot refresh |
| `staging_copy` | A background snapshot refresh queued specifically by staging-copy-triggered recovery |
| `master_already_online` | The master is already online when the refresh request is evaluated |
| `always` | Every applicable refresh, regardless of its trigger |

`always` must be used by itself; it cannot be combined with other activation
values. All other values can be combined, and any one matching condition
qualifies. In particular, `master_already_online` is an independent condition,
not an additional requirement on another trigger. JPC uses a non-waking
readiness check for this condition. A lease already supplied by a staging-copy
operation, or acquired by the snapshot worker without waking the master, also
establishes that the master is online.

The `snapshot` and `staging_copy` conditions are distinct. `snapshot` applies
to periodic background snapshot refreshes; `staging_copy` applies to the
specific recovery refresh queued after a staging-copy event. The `automatic`
condition applies to automatic whole-application refreshes, not periodic
background snapshot refreshes.

JPC locates Jellyfin's scheduled task by the task key `RefreshLibrary`. If the
task is already running or cancelling, JPC waits for that execution rather
than starting another. If it is idle, JPC starts it and waits for that run to
complete. A previous successful execution is not treated as completion of the
requested scan.

The Jellyfin API key must have administrator permissions to inspect and start
the scheduled task. Missing task configuration, insufficient permissions,
task failure or cancellation, and timeout are reported as refresh failures.

A timeout or JPC shutdown ends JPC's wait only; JPC does **not** send a task
cancellation request to Jellyfin. With `continue_on_failure: false`, a failed
or timed-out Jellyfin scan prevents JPC from loading that master's library.
With `true`, JPC logs the failure and continues using the library data
available to it.

#### Media-info repair

Jellyfin indexes a file it cannot read, such as one on an offline master
behind a reflection, without probing it. Such an item has no runtime or stream
information. The first play of it makes Jellyfin probe the file before any
playback session exists, so the playback gate has nothing to match; the probe
times out and playback never starts. Once an item has been probed, later plays
from an offline master work normally.

`refresh.jellyfin_library_scan.media_info_repair` finds those items and asks
Jellyfin to re-probe them. After JPC loads a master's library it looks for
Movie and Episode items with a path but no runtime, limited to paths that
resolve through that master's `path_mappings` and are not covered by its
`exclude` entries. Unmapped paths and excluded paths are left alone, so media
outside JPC's managed namespace does not consume the repair budget. For up to
`max_items` eligible items, newest first, it calls Jellyfin's per-item refresh
(a full refresh that replaces no existing metadata or images), waits until
they report a runtime or `timeout` passes, and then reloads the library so
selection sees the result. The path and exclusion filters are applied before
the `max_items` limit and retry accounting.

```yaml
refresh:
  jellyfin_library_scan:
    media_info_repair:
      enabled: true
      max_items: 50
      timeout: 5m
      min_interval: 0
      poll_interval: 5s
```

| Setting | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Turn the repair step on. It is independent of the scan's own `enabled`. |
| `max_items` | `50` | Most items re-probed in one refresh. |
| `timeout` | `5m` | How long to wait for Jellyfin to finish the re-probes. |
| `min_interval` | `0` | Minimum time between performed repair attempts; `0` disables the interval. |
| `poll_interval` | `5s` | How often to check their progress. |
| `require_master` | `true` | Run only when the master is available at the start of the repair. |
| `wake_master` | `false` | When the master is not available, wake it first. Requires `require_master: true`. |

Behavior:
- It needs the master available; see
  [Master requirement](#master-requirement-for-repair-and-follow-up-tasks).
  By default it runs only when the master is available at the start of the
  repair and never wakes it. With nothing to repair it checks nothing and
  wakes nothing.
- An item that is still unprobed after three attempts in one process run is
  skipped, so an unreadable file cannot use up `max_items` forever. Restarting
  JPC clears this.
- Jellyfin does the probing and a full item refresh may also fill in missing
  metadata from its configured providers; existing metadata is not replaced.
- Progress and the remaining unprobed count are in the status response
  (`masters[].media_info_repair`, [Status reference](STATUS-REFERENCE.md#status-response-reference)).

#### Follow-up Jellyfin tasks

`refresh.jellyfin_library_scan.followup_tasks` lists other Jellyfin scheduled
tasks to run, in order, after a Jellyfin library scan that JPC requested. It is
empty by default. Use it for work that must read the media files, such as the
subtitle downloader (which computes a hash of each file), so it runs while the
master is online instead of at Jellyfin's own schedule when reads would fail.

```yaml
refresh:
  jellyfin_library_scan:
    enabled: true
    activation: [master_already_online, staging_copy]
    followup_tasks:
      - key: DownloadSubtitles
        timeout: 30m
        min_interval: 0
        continue_on_failure: true
      - key: RefreshChapterImages
        timeout: 1h
        min_interval: 0
```

| Setting | Default | Meaning |
|---|---|---|
| `key` | | The task's `Key` as listed by Jellyfin. Recommended. |
| `id` | | The task's `Id` (a GUID, with or without dashes) instead of `key`. |
| `timeout` | `30m` | How long to wait for this task to finish. |
| `min_interval` | `0` | Minimum time between performed attempts of this task; `0` disables the interval. |
| `continue_on_failure` | `false` | When `false`, a failure of this task skips the tasks after it. |
| `require_master` | `true` | Run this task only when the master is available when the task starts. |
| `wake_master` | `false` | When the master is not available, wake it first. Requires `require_master: true`. |

Identify each task by exactly one of `key` or `id`. A task's display name is
not accepted: it is translated and can change. List your server's tasks with:

```bash
curl -s -H 'Authorization: MediaBrowser Token="API_KEY"' http://JELLYFIN:8096/ScheduledTasks \
  | jq -r '.[] | [.Category, .Key, .Id, .Name] | @tsv'
```

Behavior:

- They run only after a JPC-requested scan has succeeded: scan, then [media-info repair](#media-info-repair) if enabled, then these tasks in list order. If the scan did not run or failed, none run.
- Each task checks the [master requirement](#master-requirement-for-repair-and-follow-up-tasks) when it starts. One skipped for an unavailable master does not end the chain. A lease taken for a task is held to the end of the chain, so idle shutdown cannot interrupt a later one.
- A task already running in Jellyfin is waited for, not restarted. A timeout or JPC shutdown ends only JPC's wait; the task is not cancelled in Jellyfin.
- A failed task never fails the JPC refresh. It skips the later tasks (reported as `skipped`) unless it has `continue_on_failure: true`.
- A task that reads many files keeps the master awake, so set `timeout` accordingly. Only tasks in Jellyfin's task list can be started, and the API key needs the same administrator permission as the scan.
- Progress is in the status response (`masters[].jellyfin_followup_tasks`, [Status reference](STATUS-REFERENCE.md#status-response-reference)).

#### Master requirement for repair and follow-up tasks

[Media-info repair](#media-info-repair) and each
[follow-up task](#follow-up-jellyfin-tasks) read media files through Jellyfin,
so by default they run only when the master is available. Each has two
settings:

| Setting | Default | Meaning |
|---|---|---|
| `require_master` | `true` | Run only when the master is available at the start of the operation. |
| `wake_master` | `false` | When the master is not available, wake it first. |

| `require_master` | `wake_master` | Master not available at the start of the operation |
|---|---|---|
| `true` | `false` | The operation is skipped. |
| `true` | `true` | JPC wakes the master if its policy allows it, then runs; otherwise the operation is skipped. |
| `false` | `false` | The operation runs anyway; it will usually fail because Jellyfin cannot read the files. |
| `false` | `true` | Rejected when the configuration is loaded, reloaded or validated. |

- **When it is checked.** Availability is checked once, when the operation
  begins, not when the refresh begins. A master that an earlier step of the
  refresh woke counts as available. The scan, snapshot refreshes and library
  loading have no such requirement.
- **When waking is allowed.** `wake_master: true` wakes the master only if its
  `availability.activation` list includes `before_operation` and its `wake`
  command has `automatic: when_triggered`. With `automatic: never`, or when the master is manually offline, JPC does not run the
  wake command; it logs why and treats the master as not available, so
  `require_master` decides whether the operation runs.
- **No orchestration.** A master without availability orchestration is assumed
  to be online: nothing is checked, and `wake_master` has no effect (JPC logs
  that it is ignored).
- **Logging and status.** When the master is not available, JPC logs it at
  info level, and logs the reason when it skips the operation or cannot wake
  the master. A skipped operation is reported as `skipped`, with the reason, in
  `masters[].media_info_repair` and `masters[].jellyfin_followup_tasks[]`
  ([Status reference](STATUS-REFERENCE.md#status-response-reference)).

## Library snapshots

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

[Staging-copy auto-refresh recovery](AVAILABILITY.md#staging-copy-auto-refresh-recovery) (`availability.auto_refresh_after_staging_copy`) can retry a failed snapshot refresh after a wake and a successful staging copy. It requires snapshots to be enabled and retries at `refresh_interval`.

## Library retry configuration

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

## Reflections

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
| `access` | No | Optional access-policy override for this reflection. Accepts `owner`, `root_and_owner`, `all`, or a non-empty `users` UID list. |

If `reflections` is omitted, it defaults to an empty list. The referenced master must exist. The root must be absolute and cannot contain `..` path components or NUL bytes.

Each reflection is mounted as an independent FUSE filesystem. The runtime tracks its active namespace entries and reflected structure. During `reload full`, changes to `mount`, `master`, `root`, `staging_cache`, subpaths, or the effective access policy are recognized as reflection configuration changes. Changes to the `staging_cache` association—including adding, changing, or removing it—are applied during reload. Unchanged reflections are also relinked to the current staging-cache registry objects before their namespaces are refreshed. If a newly configured staging cache is not initialized, the reload records an error and retains that reflection's existing staging-cache attachment rather than silently detaching it. The reflection namespace is built by validating the master's path mappings and scanning the configured root.

Reflections do not use policy caches, take part in selection or populate policy caches. With a `staging_cache` they serve staged files and submit demand copies when reading uncached ones. One staging cache can be shared by several views and reflections.

## Sharing cached files across views

```yaml
share_cached_files_across_views: false
```

This top-level option defaults to `false`. When enabled, cache reconciliation and population build and use a shared physical-cache inventory across runtime views. This lets cache management account for physical copies already present in shared cache storage rather than treating each view's inventory in isolation.

Enable it when multiple views intentionally use shared physical cache storage.
