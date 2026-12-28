# Changelog

All notable changes to jellyfin-policy-cache are documented here.

## [Unreleased]

### Documentation

- The README is now a short guide, with reference material in `docs/`. Release
  archives include `docs/`.
- Corrected: refresh removes unselected cache files; a view with a staging cache
  can be playback-gated; the pending-request limit; socket command names; the
  systemd sample description.

### Fixed

- A refresh no longer wakes, reads or copies from a manually offline master,
  and no longer clears the offline setting. The master is reported as skipped.
  A policy cache shared with that master is not reconciled or populated during
  that refresh.
- Automatic master shutdown no longer clears a manual offline setting.
- `master online` is no longer limited by activation triggers or by whether
  availability orchestration is enabled.
- A slow status-socket command, such as `master wake`, no longer blocks
  `status`, `history` and other commands.
- A playback refresh request that waited behind a running refresh or the
  lockout is now rechecked, and dropped if the current selections no longer
  need it.
- Playback episode refresh no longer fails to trigger because a view that
  selects nothing from the playing series reported zero remaining episodes.

### Changed

- `refresh.playback_episode_refresh_threshold` now counts consecutive selected
  episodes from the playing one, over the current selections of all of a
  master's views. Watch status is ignored, and a count of zero (the playing
  episode is not selected) requests a refresh. A threshold of `0` still
  disables the feature.

### Breaking changes

- **`wake.automatic: when_started` is rejected.** It never woke a master. Use
  `when_triggered` or `never`. `shutdown.automatic` still accepts it.
- The default `availability.activation` is now
  `[manual_activation, manual_refresh]`.
- **Standardized YAML enum values on `snake_case`.** Configuration enum
  values that previously used hyphens must now use underscores. In particular,
  change the access preset `root-and-owner` to `root_and_owner`, automatic
  command policies `when-triggered` and `when-started` to `when_triggered`
  and `when_started`, and any kebab-case master lifecycle trigger values to
  their canonical snake_case forms. The previous spellings are not accepted;
  no compatibility aliases or automatic migration are provided. User-defined
  identifiers and names remain free-form strings and are not renamed.
- **Changed master availability activation and deactivation policy values.**
  `master.availability.activation` now accepts the cause-oriented triggers
  `manual_activation`, `manual_refresh`, `periodic_snapshot`,
  `episode_refresh_threshold`, `before_operation`, `on_read_miss`,
  `playback_match`, `read_activity`, and `staging_copy`.
  `master.availability.deactivation` accepts `manual_deactivation`, `idle`,
  and `after_operation`. Values from the opposite category are rejected.
  Existing configurations must be updated; previous trigger names and
  configuration forms are not supported.
- **Changed omitted master availability policy defaults.** When
  `master.availability.activation` is omitted, it defaults to
  `[manual_activation, manual_refresh]`; when `master.availability.deactivation` is omitted,
  it defaults to `[manual_deactivation]`. An explicitly configured empty
  list (`[]`) disables that entire policy category. A trigger not present
  in its corresponding list is denied. Manual command authorization remains
  a separate policy: `manual_activation` and `manual_refresh` use the manual
  wake-command policy, while automatic activation causes use the automatic
  wake-command policy. Lifecycle history and structured lifecycle logs use
  the same canonical trigger names; unrelated operation-history attribution
  remains separate.


### Added

- Added the `history` status-socket command, which lists the 100 most recent
  startup, reload, refresh, snapshot, reconciliation and validation operations
  with their trigger, duration, status, copy counts and Jellyfin sub-steps,
  as a text table or JSON lines, with filters.
- Added `min_interval` to Jellyfin library scans, media-info repair, and each
  follow-up task. A performed attempt starts its interval even if it fails,
  times out, or is interrupted; skipped attempts do not start or extend it.
  Interval history resets on process restart. Status now reports attempt
  durations and timeout state, Jellyfin task execution details, and the scan
  `skipped` outcome.
- Added per-view `playback_gate.max_pending` to bound deferred playback
  requests independently for each mount (default: `4`). When a mount is at
  capacity, JPC evicts the oldest pending request that has not begun activation
  and reports an error to its waiters before admitting the new request. Entries
  already activating are never evicted; if all pending entries are activating,
  the new request bypasses the deferred gate. Status and Prometheus metrics
  expose the configured aggregate capacity, capacity evictions, and bypasses.
- Added `refresh.jellyfin_library_scan.media_info_repair`, which finds Jellyfin
  Movie and Episode items that were indexed without media information (for
  example because they were scanned while the master was offline, so the first
  play from an offline master would fail) and asks Jellyfin to re-probe them
  through its per-item refresh API. Settings: `enabled`, `max_items`,
  `timeout`, `poll_interval`, `min_interval`, `require_master` and `wake_master`.
  Status is
  reported in `masters[].media_info_repair`. Repair candidates are restricted
  to paths resolved by the master's `path_mappings` and not covered by its
  `exclude` entries; filtering happens before the `max_items` budget and retry
  accounting, so unmanaged or excluded media is not probed.
- Added `refresh.jellyfin_library_scan.followup_tasks`, an ordered list of
  Jellyfin scheduled tasks (identified by `key` or `id`) to run after a
  successful Jellyfin library scan that JPC requested, each with `timeout`,
  `min_interval`, `continue_on_failure`, `require_master` and `wake_master`.
  Status is reported
  in `masters[].jellyfin_followup_tasks`.
- Media-info repair and each follow-up task run only when the master is
  available at the start of the operation (`require_master`, default `true`).
  `wake_master` (default `false`) lets the operation wake an unavailable master
  when the master's `availability.activation` includes `before-operation` and
  its wake policy permits it. `require_master: false` with `wake_master: true`
  is rejected when the configuration is loaded. A master without availability
  orchestration is assumed to be online. Skips are logged at info level and
  reported as `skipped` in status.
- Added runtime log-level control through the status socket (`log level`),
  with independent console and file levels and optional timed reverts, and a
  `logging` object in the status response.

- Added optional `refresh.jellyfin_library_scan` integration to run or wait for
  Jellyfin's `RefreshLibrary` scheduled task (Jellyfin library scan) before
  JPC refreshes a master's library. Configurable activation conditions distinguish manual and
  automatic refreshes, periodic snapshots, staging-copy recovery, and masters
  already online. The feature is disabled by default and supports configurable
  polling, timeout, and continue-on-failure behavior. Existing Jellyfin task
  executions are awaited rather than duplicated; JPC timeouts and shutdown do
  not cancel the Jellyfin task.

- Added a `user_allow_other` preflight check so mounting fails early with
  an actionable diagnostic when FUSE is not configured to permit
  `allow_other`.

- Added bounded per-master playback-item/path history (32 distinct items)
  with a six-hour sliding time-to-live. Ordinary reads of a recently confirmed
  path suppress another `/Sessions` polling cycle during that window, while
  deferred reads still force a fresh session check before playback-triggered
  activation. Successful observations extend an item's TTL; empty session
  responses end the active edge but retain repeat-suppression history until
  expiry. Configuration replacement clears the history.

- Added `refresh.playback_episode_refresh_threshold` to trigger a normal
  refresh when a playing episode reaches the configured number of selected,
  unwatched episodes remaining in its series within a view's cached
  policy-selection window. Watched episodes and season 0 specials are excluded.
  A zero remaining count does not trigger a refresh. The setting defaults to
  `0` (disabled).
- Added the independent `episode-refresh-threshold` availability
  activation trigger. Opted-in masters can be activated for the resulting
  whole-application episode-threshold refresh, with their leases held until
  the refresh outcome is finalized.
- Added a configuration warning during startup and full reload when a
  master enables `episode-refresh-threshold` while
  `refresh.playback_episode_refresh_threshold` is zero, since the trigger
  cannot fire without a positive threshold.
- Added `availability.auto_refresh_after_staging_copy` for guarded snapshot-refresh recovery after a qualifying activation and successful staging copy.
- Added systemd readiness notification support (`Type=notify`) and a sample systemd service unit.
- Added optional bearer-token authentication for the HTTP metrics endpoint.

### Changed

- **Breaking configuration change:** renamed the scan, media-info repair and
  follow-up task interval setting from `lockout` to `min_interval`. Update
  those task-specific keys in existing configuration files; the old keys are
  not accepted. The separate `refresh.lockout` setting is unchanged.
- Renamed the `automatic` command policy value `always` to `when-triggered`
  for master availability `wake` and `shutdown` commands, because `always`
  suggested the command runs unconditionally. It runs automatically only when
  one of the master's configured `activation` (wake) or `deactivation`
  (shutdown) triggers fires. This is a breaking configuration change with no
  compatibility alias: a configuration that still uses the old value fails to
  load with an unknown-variant error. Update `automatic: always` to
  `automatic: when-triggered`. Related configuration error messages and the
  documentation use the new value.

- Made the top-level `refresh` configuration section optional; omitting it retains the existing refresh defaults.

- **Breaking configuration change:** `availability.activation` is now a
  list of triggers rather than a scalar trigger. Existing configuration
  files must be migrated from the scalar form to a list of triggers;
  otherwise, loading fails with a generic Serde deserialization error.
- Changed the project license to `AGPL-3.0-only`.
- Replaced `chrono` with `jiff` for date and time handling.
- Updated the FUSE dependency to `fuser` 0.19.
- Limited playback episode-refresh observer clients to successfully mounted
  masters, avoiding unnecessary clients for unavailable or unmounted masters.
- Added INFO-level diagnostics when demand-driven Jellyfin `/Sessions`
  polling starts and stops for a master, including the media filename basename.

- Centralized Jellyfin compatibility targets in `tests/jellyfin/versions.json`, shared by the local runner and GitHub Actions workflow.
- Pinned the Jellyfin 12.0.0 compatibility target to its verified image
  digest and made compatibility startup scripts pull images explicitly.
- Updated fixture generation to use the image from the compatibility
  manifest.
- Hardened cache and snapshot filesystem permissions: service-owned directories use mode `0700`, files use `0600`, and cache symlink handling is restricted.
- Added immediate `after-operation` master deactivation when the final active lease is released, alongside the existing idle-deactivation behavior.
- Made playback-session polling demand-driven and shared per master, avoiding unnecessary periodic `/Sessions` requests.
- Reused the shared per-master `/Sessions` poller for playback episode refresh observation, with rising-edge item tracking and no duplicate trigger during continuous playback.
- Optimized playback episode-refresh observations with a per-runtime-view
  Jellyfin library item index. Item metadata lookup and selected-series
  episode counting reuse the index instead of scanning the library or
  rebuilding an item map for each observation. The index is rebuilt when a
  runtime view's library is successfully updated or its application is
  replaced.
- Clarified threshold counting so it includes selected episodes in the
  playing series at or after the current playback position. The playing
  episode itself need not be selected or present in policy-selection
  results; a valid observation with no selected episodes remaining counts
  as zero.
- Rebuilt episode-refresh observer APIs on full configuration reload; a zero threshold disables observer polling and clears its active-item tracking.
- Updated full reload handling so staging-cache settings are reapplied and changed staging paths receive replacement cache instances.
- Added structured INFO-level diagnostics for master activation decisions, including skipped activation reasons and readiness results.
- Reduced cache-population log noise: individual existing and copied files are logged at DEBUG, with one INFO summary reporting pre-existing, failed, and copied file counts.
- Removed `Swatinem/rust-cache` from the signed release workflow so release
  builds do not restore cached Rust build artifacts; Rust caching remains
  enabled in the regular CI workflows.

### Fixed

- Redacted the Jellyfin API key from `JellyfinConfig` debug output.
- Strengthened configuration validation for absolute filesystem paths,
  Jellyfin URLs, and required non-empty Jellyfin user fields.
- Synchronized `Cargo.lock` with the v0.1.44 package version so locked
  builds and compatibility test runs succeed.
- Added cleanup of expired staging-copy failure records during maintenance, reflection refresh, and full reload.
- Restricted automatic staging-refresh retries to masters with a previously recorded unavailable state, preventing retries when no failure has been recorded.
- A reflection read matching a path in the existing six-hour history no longer reactivates the poller

### Testing

- Corrected playback episode-observer regression coverage to verify that
  recently observed items remain suppressed across empty sessions while
  genuinely new items emit observations, using complete Jellyfin item ID
  and path fixtures.

- Added regression coverage for six-hour path-based polling suppression,
  history retention across empty session responses, TTL expiry, bounded FIFO
  eviction, and per-master history isolation.
- Added coverage for playback episode-refresh API construction when no
  masters are mounted.

- Successfully completed all compatibility checkpoints (A–G) and all
  selected Rust live integration tests across the selected Jellyfin
  targets, including digest-pinned 12.0.0 and the rolling `latest` image.

- Expanded the Docker/Jellyfin compatibility harness with Checkpoint G for automatic staging-refresh and master-deactivation behavior, covering successful and failed refreshes with `after-operation`, idle-only, and combined triggers.
- Added real Jellyfin playback-session and mounted-FUSE integration coverage, including paused, resumed, and stopped session transitions.
- Extended the live playback-gate integration test to verify episode-observer paused suppression, first-play emission, duplicate suppression, stop/reset, and restart emission against Jellyfin 10.7.7.
- Validated the selected Jellyfin 10.7.7 compatibility run, including the live playback observer, mounted-FUSE playback, Jellyfin API compatibility, and staging-refresh deactivation lifecycle tests.
- Pinned GitHub Actions dependencies in the Jellyfin compatibility workflow to full commit SHAs.

- Added live Jellyfin integration coverage verifying that the configured
  episode-history threshold triggers a whole-application refresh across all
  configured masters, using real `/Sessions` polling and the manual refresh
  handler.
- Added configuration-condition regression coverage confirming that the
  episode-refresh activation warning applies only when the trigger is
  enabled and the global threshold is zero.
