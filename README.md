# Jellyfin Policy Cache

[![CI](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/ci.yml/badge.svg)](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/ci.yml)
[![Jellyfin Compatibility](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/jellyfin-compatibility.yml/badge.svg)](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/jellyfin-compatibility.yml)
[![Release](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/release.yml/badge.svg)](https://github.com/rocket4321/jellyfin-policy-cache/actions/workflows/release.yml)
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

## Features

- Policy-based selection (pinned, recently added, episode window, currently watching, season episodes) with multiple masters, caches and views
- FUSE views and read-only reflections, with stable inodes while the filesystem runs
- Policy caches with limits, placement across tiers, validation, eviction and guarded reconciliation
- Staging caches for on-demand local copies, and a playback gate for reflections
- Offline operation for cached files, with optional wake and shutdown of masters
- Status, history and Prometheus metrics; refresh and full configuration reload at runtime

## Concepts

| Term | Meaning |
|---|---|
| **Master** | Authoritative media storage and path-mapping source. |
| **Policy cache** | Persistent cache populated from files selected by a view's rules. |
| **Staging cache** | Separate cache for temporary demand copies; staged files are not policy selections. |
| **Tier** | An ordered cache choice used by a view when locating a selected file. |
| **Lease** | A runtime reference that keeps a master active while an operation or open file handle depends on it. |
| **Reflection** | An independent read-only FUSE presentation of a configured master path, optionally backed by a staging cache. |
| **Playback gate** | A deferred-read mechanism, designed for uncached reflection reads with staging enabled; it checks for a matching active Jellyfin session before allowing the master read to proceed. |

A view checks its policy caches and staging cache before reading from the master. A reflection checks its staging cache only. Staged files become policy-cache files only if a view's rules later select them.

## Requirements

- Linux on x86-64 or ARM64, with kernel FUSE support and read/write access to `/dev/fuse`
- FUSE 3 userspace tools (`fuse3` package, which provides `fusermount3`)
- A Jellyfin server, an API key and a user ID. See [compatibility](docs/JELLYFIN_COMPATIBILITY.md)
- The master's media reachable at a local path on the JPC host
- `socat` (or any Unix-socket client) for runtime commands

## Install

**Release archive.** Download the archive for your architecture and its `.sha256` file from [Releases](https://github.com/rocket4321/jellyfin-policy-cache/releases). Release binaries require glibc 2.36 or newer (Debian 12 or later).

```bash
sha256sum --check jellyfin-policy-cache-*.tar.gz.sha256
tar -xzf jellyfin-policy-cache-*.tar.gz
sudo install -m 0755 jellyfin-policy-cache-*/jellyfin-policy-cache /usr/local/bin/
```

**From source.** Requires Rust 1.88 or newer (`rust-toolchain.toml` selects the tested version) and a C toolchain.

```bash
cargo build --release --locked
sudo install -m 0755 target/release/jellyfin-policy-cache /usr/local/bin/
```

## Quick start

1. Copy [`config.basic.sample.yaml`](config.basic.sample.yaml) and replace the Jellyfin URL, API key, user ID and paths. Each view and reflection mountpoint needs an existing parent directory.
2. Start JPC:

   ```bash
   jellyfin-policy-cache --config /etc/jellyfin-policy-cache/config.yaml
   ```

3. Check it from another terminal:

   ```bash
   echo "status" | socat - /tmp/jellyfin-policy-cache/status.sock
   ```

4. Confirm the mountpoints show the expected files, then point Jellyfin at them.

The socket path above is the default; `--status-socket` changes it.

## Basic configuration

```yaml
# Minimal working configuration: one Jellyfin master, one policy cache,
# one view, and one reflection mount.
masters:
  - id: jellyfin_main
    type: jellyfin
    jellyfin:
      url: "http://127.0.0.1:8096"
      api_key: "replace-with-jellyfin-api-key"
      user_id: "replace-with-jellyfin-user-id"
    path_mappings:
      - jellyfin: "/media"
        local: "/media"

caches:
  - id: cache_main
    path: "/var/cache/jellyfin-policy-cache"

views:
  - id: view_main
    mount: "/mnt/jellyfin"
    master: jellyfin_main
    cache: cache_main
    playback_gate:
      max_pending: 4
    rules:
      - name: recently-added
        type: recently_added
        priority: 10
        limit: 100

reflections:
  - id: reflect_main
    mount: "/mnt/jellyfin-reflection"
    master: jellyfin_main
    root: "/media"
```

`path_mappings` translates the paths Jellyfin reports into paths on the JPC host. This sample has no `refresh.interval`, so add one or run `refresh` yourself. See [Configuration](docs/CONFIGURATION.md); [`config.full.sample.yaml`](config.full.sample.yaml) annotates every option.

## Everyday commands

```bash
SOCK=/tmp/jellyfin-policy-cache/status.sock
echo "status"         | socat - "$SOCK"   # current state
echo "history"        | socat - "$SOCK"   # recent operations
echo "refresh"        | socat - "$SOCK"   # re-select, remove unselected files, populate
echo "validate cache" | socat - "$SOCK"
echo "reload what-if" | socat - "$SOCK"   # preview config changes
echo "reload full"    | socat - "$SOCK"   # apply them
```

A reload does not populate caches; run `refresh` afterwards. The full list is in the [command reference](docs/OPERATIONS.md#command-reference).

## Running as a service

Start from [`jpc-systemd.sample.service`](jpc-systemd.sample.service) and follow [Production operation](docs/OPERATIONS.md#production-operation). Start JPC before Jellyfin, with master and cache filesystems already mounted.

## Jellyfin in Docker

A container sees a FUSE mount made on the host only if the mount is propagated into it.

- Bind a host directory that **contains** the JPC mountpoints, not a mountpoint itself, using `rslave` propagation. That way a mount recreated by a restart or reload reappears in the container.
- The host mount holding that directory must be shared (usual on systemd hosts).
- If Jellyfin runs as a different user from JPC, set `access: all` (or list its UID) and see [FUSE access control](docs/CONFIGURATION.md#fuse-access-control).

```yaml
services:
  jellyfin:
    volumes:
      - type: bind
        source: /srv/jpc          # JPC mounts are below this directory
        target: /jpc
        bind:
          propagation: rslave
```

Set `path_mappings` so the paths Jellyfin reports map to the master's real files on the JPC host, not back to a JPC mount.

## Troubleshooting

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

## "Validate says the cache is empty."

If status reports:

```text
file_count: 0
size: 0
```

then there is nothing to validate.

Run a refresh/population first.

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

## "Refresh is being ignored."

A refresh can be rejected because:

1. another refresh is already active, or
2. the configured refresh lockout period has not expired.

The socket response explains which condition applies.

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

## "I used `--no-startup-refresh` and expected refreshes to be permanently disabled."

`--no-startup-refresh` only affects startup.

Manual refresh remains available:

```bash
echo "refresh" | socat - /tmp/jellyfin-policy-cache/status.sock
```

## Compatibility and known issues

Transcoding through a JPC mount is untested, and some library-scan behavior through a reflection or view deserves reading before you rely on it. See [compatibility and known issues](docs/JELLYFIN_COMPATIBILITY.md#known-issues-and-untested-features).

## Documentation

| Document | Contents |
|---|---|
| [Configuration](docs/CONFIGURATION.md) | Every YAML option, selection rules, refresh, caches, access |
| [Availability](docs/AVAILABILITY.md) | Offline masters, wake and shutdown, playback gate, staging recovery |
| [Operations](docs/OPERATIONS.md) | Command-line options, commands, history, logs, metrics, service setup |
| [Status reference](docs/STATUS-REFERENCE.md) | Every field of the `status` response |
| [Jellyfin compatibility](docs/JELLYFIN_COMPATIBILITY.md) | Tested versions and known issues |
| [Security](SECURITY.md), [Contributing](CONTRIBUTING.md), [Changelog](CHANGELOG.md) | Project policies and history |
