# Changelog

All notable changes to jellyfin-policy-cache are documented here.

## [Unreleased]

### Added

- Added `availability.auto_refresh_after_staging_copy` for guarded snapshot-refresh recovery after a qualifying activation and successful staging copy.
- Added systemd readiness notification support (`Type=notify`) and a sample systemd service unit.
- Added optional bearer-token authentication for the HTTP metrics endpoint.

### Changed

- Centralized Jellyfin compatibility targets in `tests/jellyfin/versions.json`, shared by the local runner and GitHub Actions workflow.
- Pinned the Jellyfin 12.0.0 compatibility target to its verified image
  digest and made compatibility startup scripts pull images explicitly.
- Updated fixture generation to use the image from the compatibility
  manifest.
- Hardened cache and snapshot filesystem permissions: service-owned directories use mode `0700`, files use `0600`, and cache symlink handling is restricted.
- Added immediate `after-operation` master deactivation when the final active lease is released, alongside the existing idle-deactivation behavior.
- Made playback-session polling demand-driven and shared per master, avoiding unnecessary periodic `/Sessions` requests.
- Updated full reload handling so staging-cache settings are reapplied and changed staging paths receive replacement cache instances.

### Fixed

- Synchronized `Cargo.lock` with the v0.1.44 package version so locked
  builds and compatibility test runs succeed.

- Added cleanup of expired staging-copy failure records during maintenance, reflection refresh, and full reload.
- Restricted automatic staging-refresh retries to masters with a previously recorded unavailable state, preventing retries when no failure has been recorded.

### Testing

- Successfully completed all compatibility checkpoints (A–F) and all
  three Rust live integration tests against digest-pinned Jellyfin 12.0.0
  and the rolling `latest` image.

- Expanded the Docker/Jellyfin compatibility harness with Checkpoint G for automatic staging-refresh and master-deactivation behavior, covering successful and failed refreshes with `after-operation`, idle-only, and combined triggers.
- Added real Jellyfin playback-session and mounted-FUSE integration coverage, including paused, resumed, and stopped session transitions.
- Pinned GitHub Actions dependencies in the Jellyfin compatibility workflow to full commit SHAs.

### Removed
