# Jellyfin Compatibility

This document records the Jellyfin server versions tested by JPC
and the authentication behavior required by its API client.

## Compatibility targets

The compatibility targets are defined centrally in
`tests/jellyfin/versions.json`. This manifest is the single source of truth
for the Jellyfin container images, expected server versions, test ports,
container names, and authentication expectations.

The current targets are:

| Target | Container image | Expected server version | Legacy X-Emby-Token |
|---|---|---|---|
| 10.7.7 | `jellyfin/jellyfin:10.7.7` | 10.7.7 | HTTP 200 |
| 10.11.11 | `ghcr.io/jellyfin/jellyfin:10.11.11` | 10.11.11 | HTTP 200 (default configuration) |
| 12.0.0 | `ghcr.io/jellyfin/jellyfin@sha256:74f4d87d9cf262c52d62be6be265c0355c6a7e21d0477ab6c654a49a4f8b1fd4` | 12.0.0 | HTTP 401 |
| 12.3 | `ghcr.io/jellyfin/jellyfin@sha256:2038fe038ab3876a80f6e7b7e0aef6607b032c7dc0c9b3ad3296d0b2eba3bbb5` | 12.3 | HTTP 401 |
| latest | `ghcr.io/jellyfin/jellyfin:latest` | Rolling | HTTP 200 or 401 |

The `manual` and `weekly` manifest properties determine which targets
are selected by the compatibility workflow:

- Manual runs test the four pinned versions (10.7.7, 10.11.11, 12.0.0 and 12.3).
- Scheduled weekly runs test the rolling `latest` image.

The `latest` image is not a pinned version. Its actual server version is
reported and checked for successful startup, but is not compared against
a fixed expected version.

Jellyfin 10.7.7 is the oldest version verified by this test matrix. Versions
older than 10.7.7 have not been tested. Releases between the pinned versions
have not all been individually tested.

## Authentication behavior

JPC uses the Jellyfin MediaBrowser authorization scheme with an API key:

```http
Authorization: MediaBrowser Token="API_KEY"
```

The integration provisioning test also probes the legacy `X-Emby-Token`
header. The observed results were:

- HTTP 200 for 10.7.7 and 10.11.11.
- HTTP 401 for 12.0.0 and the tested `latest` image (12.4.0).

Jellyfin 10.11 deployments may have legacy authorization disabled by
configuration. The HTTP 200 result for 10.11.11 reflects the tested
default configuration; deployments with that setting changed may reject
the legacy header.

The `latest` target allows either HTTP 200 or HTTP 401 for the legacy
header because it tracks a rolling image. JPC itself uses the modern
authorization header.

## Integration test environment

The compatibility workflow is
`.github/workflows/jellyfin-compatibility.yml`.

It supports two execution modes:

- **Manual dispatch:** tests the four pinned versions defined by the manifest.
- **Scheduled execution:** runs weekly on Monday at 08:00 UTC against
  the rolling `latest` image.

The workflow creates a separate job for each selected target.

The complete local sequence is run with:

```bash
bash tests/jellyfin/run-all.sh
```

To test one specific target locally:

```bash
JPC_JELLYFIN_VERSION=latest bash tests/jellyfin/run-all.sh
```

The runner reads target configuration from the manifest, generates test
media fixtures, starts the selected Jellyfin version, runs its compatibility
checkpoints and Rust live tests, and cleans up the containers and named
volumes. The generated `.data/` directory is retained locally and is
gitignored.

The checkpoints are:

1. **A — Startup:** start Jellyfin and verify its reported version and readiness.
2. **B — Provisioning:** create an administrator and API key; check modern and legacy authentication.
3. **C — Library inventory:** create the test libraries, refresh them, and verify indexed items and paths.
4. **D — Authentication and recovery:** check protected endpoints, invalid credentials, outage handling, and server restart behavior.
5. **E — Playback sessions:** exercise real playback-session start, progress, and stop reports.
6. **F — Media and inventory behavior:** verify HTTP byte-range streaming against fixture bytes, paginated inventory without duplicate IDs, and library indexing after adding and removing a media file.
7. **G — Staging-refresh deactivation:** automatic staging-refresh recovery and deactivation against live Jellyfin (Rust test).
8. **H — Jellyfin on a JPC reflection mount:** a real Jellyfin uses a mounted reflection as its media root (Rust tests, below).
9. **I — Policy loop:** real NextUp and watched state drive selection and cache contents (Rust test, below).

## Rust live integration tests

The Rust live integration tests are:

- `live_jellyfin_playback_gate_tracks_real_session_transitions`
- `live_jellyfin_mounted_fuse_read_tracks_real_session_transitions`
- `live_jellyfin_compatibility`
- `live_jellyfin_auto_refresh_deactivation_lifecycle` (Checkpoint G)
- `live_playback_episode_threshold_triggers_all_master_refresh`
- `live_jellyfin_library_on_jpc_reflection_mount` (Checkpoint H)
- `live_jellyfin_scan_with_on_read_miss_only_wakes_master` (Checkpoint H variant)
- `live_jellyfin_policy_loop_nextup_selection_and_cache` (Checkpoint I)

### Checkpoint H: Jellyfin library on a JPC reflection mount

The test starts its own Jellyfin container (`compose-mount.yaml`, host port =
target port + 100) whose media root is a JPC reflection mounted on the host
with the production mount code and bind-mounted into the container with
`rslave` propagation.

- **Playback-gated** (`live_jellyfin_library_on_jpc_reflection_mount`): the
  master lists `[playback_match, on_read_miss]` and the reflection has a
  staging cache. Jellyfin scans the library with default options and with
  trickplay, chapter-image and local-metadata options enabled. The test checks
  that the scan finishes and indexes every file, and that no master wake,
  staging copy, lease, pending read or tree change results. It checks that
  writes to the mount fail. It then reports a playing session and has Jellyfin
  direct-play stream the movie with a Range request; the matching session must
  release the read, wake the master, return the exact fixture bytes and
  populate the staging cache.
- **on_read_miss only** (`live_jellyfin_scan_with_on_read_miss_only_wakes_master`):
  the master lists only `on_read_miss`. Nothing is deferred, so the same scan
  wakes the offline master. This pins the behavior described in the documentation
  `on_read_miss` operational warning.

Requirements: Docker, `/dev/fuse`, `user_allow_other` in `/etc/fuse.conf`
(non-root) and a shared host mount for the fixture directory. Each runs one
Jellyfin version per process.

Not covered: transcoding. See [Known issues](#known-issues-and-untested-features).

### Checkpoint I: policy loop

`live_jellyfin_policy_loop_nextup_selection_and_cache` starts its own Jellyfin
container (`compose-policy.yaml`, host port = target port + 200) with five
episodes and three movies created in order. An `episode_window` rule
(`behind: 0`, `ahead: 2`) and a `recently_added` rule (`limit: 2`) select from
the live library, and the production reconcile-and-populate path fills a
policy cache. The test watches E01 first so that NextUp is deterministic, then
checks that NextUp is E02 and
the cache holds E02 to E04. Watching E02 and E03 moves NextUp to E04; the cache
loses E02 and E03 and gains E05 while the movie selection is unchanged.
Unwatching E02 and E03 restores the earlier state. It calls the reconcile and
populate function directly and does not drive the scheduler or a mounted view.

The tests are run separately by the compatibility runner because they
are ignored during the ordinary Rust test suite. The first three passed against
each of the four targets in the earlier local run recorded below; the later
additions are recorded at the end of this document.

## Current test status

The complete local compatibility sequence passed against all four
targets:

| Target | Actual server version | Checkpoints A–F | Rust live tests |
|---|---:|---|---|
| 10.7.7 | 10.7.7 | Passed | All three passed |
| 10.11.11 | 10.11.11 | Passed | All three passed |
| 12.0.0 | 12.0.0 | Passed | All three passed |
| latest | 12.4.0 | Passed | All three passed |

These results establish local compatibility test coverage for the
specific server versions tested. The rolling `latest` result applies
to the image version observed during that run; it does not guarantee
compatibility with future releases.

The GitHub Actions compatibility workflow completed successfully on
November 29, 2026, verifying all three pinned targets on GitHub-hosted
runners:

| Target | Hosted workflow result |
|---|---|
| 10.7.7 | Passed |
| 10.11.11 | Passed |
| 12.0.0 | Passed |

This confirms that the hosted workflow successfully executed the
compatibility checks for each pinned target. The local results above
also cover the rolling `latest` image. Hosted verification of the
rolling `latest` target is not recorded here.

### Later additions

A local `bash tests/jellyfin/run-all.sh` run of the manual targets (10.7.7,
10.11.11, 12.0.0 and 12.3) passed with every Rust live test listed above
included: Checkpoint G, the episode-threshold test, both Checkpoint H
scenarios (playback-gated and on_read_miss only) and Checkpoint I.

These additions have not yet been recorded on GitHub-hosted runners, and the
rolling `latest` target has not been run with them.

## Compatibility summary

JPC uses the Jellyfin MediaBrowser authorization scheme with API-key
authentication. The oldest Jellyfin version verified by the compatibility
tests is 10.7.7.

The compatibility targets are maintained in one manifest:
`tests/jellyfin/versions.json`. It defines the container images, expected
versions, test ports, and authentication expectations used by the local
runner and GitHub Actions workflow.

The pinned compatibility targets are Jellyfin 10.7.7, 10.11.11, 12.0.0,
and 12.3. A separate rolling `latest` target is tested by the weekly
GitHub Actions schedule.

The GitHub Actions workflow,
`.github/workflows/jellyfin-compatibility.yml`, supports manual dispatch
of the pinned matrix and a weekly scheduled run of the rolling `latest`
image. Both hosted execution modes have completed successfully, including
all three pinned targets and the rolling `latest` target.

See [Jellyfin Compatibility](JELLYFIN_COMPATIBILITY.md) for the
complete matrix, authentication behavior, test procedure, and results.

Versions older than 10.7.7 and releases between the pinned versions
have not been individually verified. The rolling `latest` result only
establishes compatibility with the image version observed during that
particular test run.

## Known issues and untested features

### Untested: Jellyfin transcoding

JPC has not been tested with Jellyfin playback that transcodes (for example a
client that cannot direct play, a bitrate limit, or a subtitle burn-in). The
maintainer does not use transcoding, so there is no first-hand experience of
how it interacts with the playback gate.

What is verified: direct play and HTTP Range streaming through a JPC
reflection mount match the playing session and release deferred reads (see
[Jellyfin Compatibility](JELLYFIN_COMPATIBILITY.md)). What is unknown:
whether a transcoding session's `NowPlayingItem.Path` and `PlayMethod`
behave the same way, whether the transcoder's own reads (ffmpeg opening the
file, possibly more than once or by seeking) are authorized by the session
match, and how that interacts with read timeouts and staging.

If you use transcoding with JPC, feedback is welcome: whether you want it
supported, which clients and settings you use, and what you observe (gate and
status output, plus the Jellyfin log for the session). Please open an issue.

### Library scans through a reflection or view

- A Jellyfin library scan reads uncached files through the mount. On a
  playback-gated reflection those reads are held and then fail with a timeout
  (`ETIMEDOUT`) after the playback gate timeout, so Jellyfin cannot probe
  media information or extract thumbnails, trickplay images or chapter images
  for uncached files. Items are still indexed by file name. Expect timeout
  messages in the Jellyfin log during scans.
- Writes to the mount fail (it is read-only). Jellyfin features that write next
  to the media, such as saving local metadata, cannot do so.
- A scan can wake an offline master when `on_read_miss` is enabled and the
  reflection is not playback-gated; see the `on_read_miss` operational warning
  in [Availability](AVAILABILITY.md#activation-triggers).
- An item Jellyfin indexed without being able to probe it fails on its first
  play from an offline master: Jellyfin probes the file before any playback
  session exists, so the playback gate cannot match one. Enable
  `refresh.jellyfin_library_scan.media_info_repair` ([refresh configuration](CONFIGURATION.md#jellyfin-library-scan)) so JPC has
  Jellyfin re-probe such items while the master is online.

### Not yet covered by automated tests

These have no automated coverage today; behavior with them is unverified:

- Jellyfin versions older than 10.7.7 and releases between the tested versions.
- Transcoding (above).
- More than one concurrent user or session, and media items that have more
  than one version.
- Users that are not administrators or are restricted by parental rating, and
  a Jellyfin behind a reverse proxy with a base-URL prefix.
- Very large libraries and library changes made while JPC is paging inventory.
- File names with unusual Unicode normalization, specials (season 0),
  multi-episode files, `.strm` items, BDMV folders and symlinks.
