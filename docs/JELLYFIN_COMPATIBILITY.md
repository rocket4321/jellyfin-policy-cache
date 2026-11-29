# Jellyfin Compatibility

This document records the Jellyfin server versions tested by JPC v0.1.43
and the authentication behavior required by its API client.

## Compatibility matrix

| Jellyfin version | Container image | Modern Authorization header | Legacy X-Emby-Token | Local test status |
|---|---|---|---|---|
| 10.7.7 | `jellyfin/jellyfin:10.7.7` | HTTP 200 | HTTP 200 | Passed |
| 10.11.11 | `ghcr.io/jellyfin/jellyfin:10.11.11` | HTTP 200 | HTTP 200 (default configuration) | Passed |
| 12.0.0 | `ghcr.io/jellyfin/jellyfin:12.0` | HTTP 200 | HTTP 401 | Passed |

Jellyfin 10.7.7 is the oldest version verified by this test matrix. Versions older
than 10.7.7 have not been tested. Releases between the listed versions have
not all been individually tested.

## Authentication behavior

JPC uses the Jellyfin MediaBrowser authorization scheme with an API key:

```http
Authorization: MediaBrowser Token="API_KEY"
```

The integration provisioning test also probes the legacy `X-Emby-Token`
header. The observed results were HTTP 200 for 10.7.7 and 10.11.11, and
HTTP 401 for 12.0.0.

Jellyfin 10.11 deployments may have legacy authorization disabled by
configuration. The HTTP 200 result for 10.11.11 reflects the tested
default configuration; deployments with that setting changed may reject
the legacy header. JPC itself uses the modern authorization header.

## Integration test environment

The compatibility workflow is
`.github/workflows/jellyfin-compatibility.yml`. It is manually dispatched
and runs separate jobs for the configured Jellyfin versions.

The complete local sequence is run with:

```bash
bash tests/jellyfin/run-all.sh
```

The runner generates test media fixtures, starts each Jellyfin version,
runs its compatibility checkpoints and applicable Rust live tests, and
cleans up the containers and named volumes. The generated `.data/`
directory is retained locally and is gitignored.

The checkpoints are:

1. **A — Startup:** start Jellyfin and verify its reported version and readiness.
2. **B — Provisioning:** create an administrator and API key; check modern and legacy authentication.
3. **C — Library inventory:** create the test libraries, refresh them, and verify indexed items and paths.
4. **D — Authentication and recovery:** check protected endpoints, invalid credentials, outage handling, and server restart behavior.
5. **E — Playback sessions:** exercise real playback-session start, progress, and stop reports.
6. **F — Media and inventory behavior:** verify HTTP byte-range streaming against fixture bytes, paginated inventory without duplicate IDs, and library indexing after adding and removing a media file.

All six checkpoints passed locally against all three configured versions.

The Rust live integration tests are:

- `live_jellyfin_playback_gate_tracks_real_session_transitions`
- `live_jellyfin_mounted_fuse_read_tracks_real_session_transitions`
- `live_jellyfin_compatibility`

The playback-gate and mounted-FUSE tests passed against all three
versions. The API compatibility test passed against 10.11.11 and
12.0.0; it is not run against 10.7.7 because that test does not support
that version.

The ordinary local Rust test suite passed: 433 passed, 0 failed, and
3 ignored. Those three ignored tests are the live integration tests,
which are run separately by the compatibility runner where supported.

These results establish local compatibility test coverage. They do not
represent a completed GitHub Actions run; the workflow remains manually
dispatchable and must be run separately to verify the hosted workflow.

## Current test status

The minimum Jellyfin version established by the current test matrix is
10.7.7. All three listed versions passed checkpoints A–F and the
Rust live tests applicable to each version. The API compatibility test
was run against 10.11.11 and 12.0.0 only.

This matrix records the exact versions tested and does not imply that
every intervening release has been individually tested.
