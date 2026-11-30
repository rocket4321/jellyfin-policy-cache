# Changelog

All notable changes to jellyfin-policy-cache are documented here.

## [Unreleased]

### Added

### Changed

- Centralized Jellyfin compatibility targets in
  `tests/jellyfin/versions.json`, shared by the local runner and GitHub
  Actions workflow.
- Pinned the Jellyfin 12.0.0 compatibility target to its verified image
  digest and made compatibility startup scripts pull images explicitly.
- Updated fixture generation to use the image from the compatibility
  manifest.

### Fixed

- Synchronized `Cargo.lock` with the v0.1.44 package version so locked
  builds and compatibility test runs succeed.

### Testing

- Successfully completed all compatibility checkpoints (A–F) and all
  three Rust live integration tests against digest-pinned Jellyfin 12.0.0
  and the rolling `latest` image.

### Removed
