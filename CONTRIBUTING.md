# Contributing to jellyfin-policy-cache

Thank you for your interest in improving jellyfin-policy-cache (JPC). This
document explains how to report problems, propose changes, and get a pull
request merged.

JPC is an independent project. It is not affiliated with or endorsed by the
Jellyfin project.

Please read the [Code of Conduct](CODE_OF_CONDUCT.md) before participating.
Security problems must **not** be reported in public issues; see
[SECURITY.md](SECURITY.md).

## Ways to help

- Report a bug or an unclear part of the documentation.
- Test against a Jellyfin version, distribution, or storage setup we have not
  tried, and tell us the result.
- Improve the README, documentation, examples, or troubleshooting guidance.
- Add tests, especially for failure modes (full disks, unreachable masters,
  slow storage, unusual file names).
- Fix an issue labeled `good first issue` or `help wanted`.

## Before you start

- **Search existing issues and discussions** first.
- **Open an issue before large changes**: new configuration options, changes to
  cache deletion or eviction behavior, changes to master activation or
  shutdown, or anything that touches the FUSE read path. A short design
  discussion saves rework.
- Small fixes (typos, obvious bugs, test improvements) can go straight to a
  pull request.

### Bug reports

Please include:

- JPC version (`Cargo.toml` or the startup log line) and how you installed it.
- Jellyfin version and how it runs (bare metal, Docker, and the mount setup).
- Linux distribution, kernel version, and FUSE version (`fusermount3 --version`).
- The relevant part of your configuration, **with API keys and tokens removed**.
- Logs around the problem (run with `--log-level debug` if you can) and the
  output of the `status` socket command.
- What you expected to happen and what happened instead.

## Development setup

Requirements:

- A Rust toolchain at or above the minimum supported version in
  `Cargo.toml` (`rust-version`). Install with [rustup](https://rustup.rs).
- A Linux system with FUSE 3 (`fusermount3` and `/dev/fuse`). Depending on how
  the `fuser` dependency is built, you may also need the libfuse 3 development
  package and `pkg-config`.
- Optional but useful: a Jellyfin instance for manual testing.

Build and test:

```bash
cargo build
cargo test
```

Some tests mount real FUSE filesystems. They need access to `/dev/fuse`. In a
container, run with `--device /dev/fuse --cap-add SYS_ADMIN`.

## Quality gates

Every pull request must pass:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

CI runs the same commands. Please run them locally before pushing.

## Design rules for the filesystem and cache code

These rules exist because the failures they prevent are expensive: a stalled
media mount, or deleted cache content.

1. **The FUSE read path never waits on the network.** Do not call Jellyfin or
   wait on a long operation from `open`, `read`, `lookup`, or `readdir`.
   Authorization and activation work is done asynchronously and replies are
   completed later.
2. **Never block a FUSE worker thread** for an unbounded time. If a request must
   wait, complete its reply from another thread or task.
3. **Do not hold locks across `.await` or across blocking I/O** (file opens on a
   master, network calls, long copies).
4. **Fail closed on deletion.** Cache removal must not happen on missing or
   stale information. Respect the reconciliation deletion limit, skip masters
   that failed to load, and treat unresolvable selections as errors, not as
   permission to delete.
5. **Never trust paths from outside the process** (Jellyfin responses, snapshot
   files, configuration). Reject `..` components, do not follow symlinks when
   deleting cache files, and keep cache operations inside the cache root.
6. **Reads must stay correct under change.** A copy that does not match the
   master's size and modification time must not be served. Hot swaps between
   a master and a cached copy must not change the bytes a reader sees.
7. **Every master lease must be released** on every path, including errors and
   dropped requests. Prefer RAII guards.
8. **Keep configuration strict.** Configuration structs reject unknown fields.
   Validate new options at load time, not at first use.

## Changing behavior or configuration

When you add or change an option, behavior, command, or metric:

- Add validation and unit tests (accepted values, rejected values, defaults).
- Update the documentation (`README.md` and `docs/`), `config.basic.sample.yaml`, and `config.full.sample.yaml` (and `status.sample.json` if the
  status output changed).
- Add a line to `CHANGELOG.md` under *Unreleased*, and call out anything that
  can break an existing configuration.
- If you add or remove a Prometheus metric, update the metric list and count in
  `docs/OPERATIONS.md`. Keep documentation links and code fences valid;
  CI checks this.

## Tests we expect

- **Unit tests** next to the code for parsing, validation, selection, and state
  machines.
- **Regression tests** for every fixed bug.
- **FUSE integration tests** for mount behavior. Tests must clean up their
  mounts and temporary directories, and must not depend on timing that fails on
  a slow CI machine; wait on conditions, not fixed sleeps.
- **Jellyfin contract tests** use saved API responses under the test fixtures.
  If you rely on a new Jellyfin API field, add a fixture (sanitized of real
  names, paths, and tokens) and record which Jellyfin versions you tested.
- The `scripts/update-jellyfin-versions.py` utility is maintainer-only.
  It is an interactive script that queries `ghcr.io` to update the supported
  Jellyfin version manifest. Contributors should not run it as part of normal
  development or testing.
- Tests must never contain real API keys, tokens, hostnames, or personal paths.

## Pull request process

1. Fork the repository and create a topic branch from `main`.
2. Keep each pull request focused on one change. Separate refactors from
   behavior changes.
3. Write clear commit messages: a short summary line (imperative mood), then
   a paragraph explaining the *why* when it is not obvious.
4. Fill in the pull request template: what changed, why, how you tested it,
   and any user-visible or configuration impact.
5. Be ready to iterate. The repository owner, [rocket4321](https://github.com/rocket4321), reviews contributions as time permits. There is no guaranteed response time. If you have not received a response, follow up through the [GitHub issue tracker](https://github.com/rocket4321/jellyfin-policy-cache/issues).

### Using AI tools

AI-assisted contributions are welcome under the same rules as any other:
you are responsible for the change, you must understand it, and it must pass
the quality gates and include tests. Please mention significant AI assistance
in the pull request description. Do not paste secrets or private logs into
external tools.

## Licensing of contributions

By contributing, you agree that your contribution is licensed under the
project's license (see [LICENSE](LICENSE)). No Developer Certificate of Origin is currently required.

## Questions

Use the [GitHub issue tracker](https://github.com/rocket4321/jellyfin-policy-cache/issues) for questions, ideas, confirmed bugs, and concrete feature requests. Check existing issues before opening a new one.

