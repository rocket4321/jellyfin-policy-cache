# Jellyfin Compatibility

This document records the Jellyfin server versions tested by JPC v0.1.43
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
| latest | `ghcr.io/jellyfin/jellyfin:latest` | Rolling | HTTP 200 or 401 |

The `manual` and `weekly` manifest properties determine which targets
are selected by the compatibility workflow:

- Manual runs test the three pinned versions.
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

- **Manual dispatch:** tests the pinned versions defined by the manifest.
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

## Rust live integration tests

The Rust live integration tests are:

- `live_jellyfin_playback_gate_tracks_real_session_transitions`
- `live_jellyfin_mounted_fuse_read_tracks_real_session_transitions`
- `live_jellyfin_compatibility`

All three tests passed against each of the four tested targets:
10.7.7, 10.11.11, 12.0.0, and `latest` (12.4.0).

The tests are run separately by the compatibility runner because they
are ignored during the ordinary Rust test suite.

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

