# Changelog

All notable changes to jellyfin-policy-cache are documented here.

## [Unreleased]

### Added

- Added a `user_allow_other` preflight check so mounting fails early with
  an actionable diagnostic when FUSE is not configured to permit
  `allow_other`.

- Added bounded per-master playback-item history (32 distinct items)
  with a six-hour sliding time-to-live, preventing continuous playback from
  retriggering episode refresh after the polling activity window expires.
  Successful observations extend an item's TTL; expired entries are pruned
  on the next successful `/Sessions` poll. A successful empty session
  response resets the history, and configuration replacement also clears it.

- Added `refresh.playback_episode_refresh_threshold` to trigger a normal
  refresh when a playing episode reaches the configured number of selected
  episodes remaining in its series within a view's cached policy-selection
  window. The setting defaults to `0` (disabled).
- Added `availability.auto_refresh_after_staging_copy` for guarded snapshot-refresh recovery after a qualifying activation and successful staging copy.
- Added systemd readiness notification support (`Type=notify`) and a sample systemd service unit.
- Added optional bearer-token authentication for the HTTP metrics endpoint.

### Changed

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
  polling starts and stops for a master.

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
- Rebuilt episode-refresh observer APIs on full configuration reload; a zero threshold disables observer polling and clears its active-item tracking.
- Updated full reload handling so staging-cache settings are reapplied and changed staging paths receive replacement cache instances.
- Added structured INFO-level diagnostics for master activation decisions, including skipped activation reasons and readiness results.
- Reduced cache-population log noise: individual existing and copied files are logged at DEBUG, with one INFO summary reporting pre-existing, failed, and copied file counts.

### Fixed

- Redacted the Jellyfin API key from `JellyfinConfig` debug output.
- Strengthened configuration validation for absolute filesystem paths,
  Jellyfin URLs, and required non-empty Jellyfin user fields.

- Synchronized `Cargo.lock` with the v0.1.44 package version so locked
  builds and compatibility test runs succeed.

- Added cleanup of expired staging-copy failure records during maintenance, reflection refresh, and full reload.
- Restricted automatic staging-refresh retries to masters with a previously recorded unavailable state, preventing retries when no failure has been recorded.

### Testing

- Added regression coverage for playback-item history across idle polling
  windows, successful empty-session resets, bounded FIFO eviction, and
  per-master history isolation.
- Added coverage for playback episode-refresh API construction when no
  masters are mounted.

- Successfully completed all compatibility checkpoints (A–G) and all
  three Rust live integration tests across the selected Jellyfin targets,
  including digest-pinned 12.0.0 and the rolling `latest` image.

- Expanded the Docker/Jellyfin compatibility harness with Checkpoint G for automatic staging-refresh and master-deactivation behavior, covering successful and failed refreshes with `after-operation`, idle-only, and combined triggers.
- Added real Jellyfin playback-session and mounted-FUSE integration coverage, including paused, resumed, and stopped session transitions.
- Extended the live playback-gate integration test to verify episode-observer paused suppression, first-play emission, duplicate suppression, stop/reset, and restart emission against Jellyfin 10.7.7.
- Validated the selected Jellyfin 10.7.7 compatibility run, including the live playback observer, mounted-FUSE playback, Jellyfin API compatibility, and staging-refresh deactivation lifecycle tests.
- Pinned GitHub Actions dependencies in the Jellyfin compatibility workflow to full commit SHAs.

