# Security Policy

## Supported Versions

Security fixes are generally provided for the latest published release.
Users should upgrade to the latest release where possible.

## Reporting a Vulnerability

Please do not disclose security vulnerabilities in public issues,
discussions, or pull requests.

Use GitHub's private vulnerability reporting facility:

https://github.com/rocket4321/jellyfin-policy-cache/security/advisories/new

Reports are directed privately to the repository owner,
[rocket4321](https://github.com/rocket4321).

If private vulnerability reporting is unavailable, contact the owner
through their GitHub profile to request a private reporting channel.
Do not include vulnerability details in a public issue.

Please include, where possible:

- A description of the vulnerability and its potential impact.
- The affected version or commit.
- Steps to reproduce the issue.
- Relevant logs or proof-of-concept material, with secrets removed.

Please allow reasonable time for investigation and coordinated
resolution before publicly disclosing a vulnerability.

## Local filesystem permissions

Jellyfin Policy Cache enforces configured access policies through its FUSE
mounts. These policies do not protect files from users who can directly access
the underlying cache directories.

Cache directories contain cached media content. Snapshot directories contain
library and namespace metadata. Both must be protected from untrusted local
users.

Newly created cache and snapshot directories use filesystem mode `0700`.
Newly created files, including temporary files, use mode `0600`. The service
account configured for Jellyfin Policy Cache should own these directories and
their contents.

Existing files and directories are not automatically migrated or have their
permissions repaired at startup. Administrators upgrading from earlier
versions must check and secure existing cache and snapshot contents.

Do not expose cache or snapshot storage to untrusted local users. Direct
filesystem access bypasses the access-policy enforcement provided by the FUSE
mount for cached media. Snapshot files may also disclose library and namespace
metadata.

## Service account and access policy

Run JPC as a dedicated, unprivileged service account. The account needs access
to `/dev/fuse`, the configured backing storage, cache and snapshot directories,
configuration files, log/PID paths, and any resources required by configured
lifecycle helpers. Do not run the daemon as root merely to avoid correcting
ownership or device permissions.

The global `access` policy defaults to `all`. This means every local user who
can traverse the FUSE mount and pass ordinary Unix permission checks may read
the files exposed by that mount; it does not restrict access to the Jellyfin
service account. Prefer `owner`, `root_and_owner`, or an explicit UID allowlist
when broader local access is not intended. Object-level overrides may further
restrict access. Root remains permitted by the access-policy implementation.
The `all` preset and explicit user lists may require `user_allow_other` in
`/etc/fuse.conf` when JPC runs as a non-root user.

The FUSE mount's access policy is not a boundary against users who can access
the underlying cache directories directly. Keep the cache and snapshot paths
owned by the service account and inaccessible to untrusted users. The local
filesystem permissions section above describes the modes applied to newly
created content and the manual migration needed for existing content.

## Runtime status socket

The status socket is a privileged control interface, not just a read-only
status endpoint. A client that can connect can issue runtime commands,
including operations that affect master availability and cache behavior.
Treat socket access as administrative access to JPC.

JPC creates the socket with mode `0600`. Its parent directory must also prevent
untrusted users from replacing or reaching the socket. The default parent
directory is private; for a custom path, provision and protect the parent
directory yourself. The sample systemd unit uses a service-owned runtime
directory with mode `0750`; the socket itself remains `0600`, so group
membership alone does not grant permission to connect. Do not make the socket
world-accessible.

## HTTP metrics endpoint

HTTP metrics are disabled unless both `--http-listen` and
`--http-allowed-subnet` are configured. The endpoint uses plain HTTP: it does
not encrypt traffic or authenticate clients with TLS. The IPv4 subnet check
is an application-level restriction, not a replacement for host/network
firewall rules. Bind to the intended interface where practical and restrict
access with a firewall as well. Avoid exposing the endpoint to untrusted
networks.

The metrics endpoint can disclose operational information about mounts,
caches, master availability, and activity. An optional bearer token can be
configured with `metrics.token_file`; the token is loaded at startup, and a
restart is required after changing it. The file must contain one non-empty
printable ASCII token (a conventional trailing newline is accepted). Make it
readable only by the service account and administrators (for example, mode
`0600`). Token authentication is additional protection, not a substitute for
network restrictions. Because transport is unencrypted, a bearer token sent
over HTTP can be observed by an attacker able to monitor that network path.
Use a trusted private network or a properly configured TLS-terminating proxy
when remote access is necessary. Review the [metrics section](docs/OPERATIONS.md#http-metrics-interface) for the
full listener, subnet, and token configuration behavior.

## Configured command execution

Configured readiness, wake, shutdown, and verification commands execute
programs under the JPC service account's operating-system privileges. JPC
passes the configured program and argument vector directly to process
execution; it does not implicitly invoke a shell. However, a configured shell,
script, interpreter, or helper can of course execute arbitrary code.

Treat the configuration and every referenced executable, script, interpreter,
and input file as trusted code. Protect them against modification by untrusted
users. Prefer absolute executable paths rather than relying on `PATH`, and
keep arguments narrowly scoped. Do not put secrets in command-line arguments:
they may be visible in process listings. Command stdout and stderr are captured
into JPC logs, so helpers must not print credentials or other secrets. Helpers
should be safe to run repeatedly where the configured lifecycle policy can
retry them, and should have their own appropriate privilege and input checks.

## systemd deployment and hardening

Use `Type=notify` and `NotifyAccess=main`; JPC reports readiness only after its
virtual filesystems have mounted. Use a dedicated `User` and `Group`, a
protected configuration directory, a private runtime directory for the status
socket, and a service-owned log directory. The repository's sample unit is a
deployment starting point, not a universal drop-in replacement: review storage
mount dependencies, configured paths, HTTP listener settings, and the Jellyfin
unit relationship before enabling it.

Apply systemd sandboxing incrementally and validate each change against the
actual deployment. In particular:

- Do not enable `PrivateDevices=true`: JPC needs access to `/dev/fuse`.
- Do not add `NoNewPrivileges=true` without checking lifecycle helpers. It can
  prevent helpers that rely on setuid programs or `sudo` from obtaining the
  privileges they require.
- `ProtectSystem=strict` or `ReadOnlyPaths` may be appropriate only after
  explicitly allowing every configured writable cache, snapshot, log, PID,
  runtime, and other state path. Account for mount points and FUSE operations.
- `ProtectHome=true` may break deployments whose configuration, storage, or
  helper files are under a home directory.
- Do not grant broad capabilities or run the daemon as root as a substitute
  for understanding the FUSE/device and mount requirements.

After changing unit restrictions, run `systemd-analyze verify` on the unit,
restart JPC in a maintenance window, and verify that all configured mounts,
status-socket commands, metrics access, cache writes, snapshot refreshes, and
wake/shutdown helpers still work. Check `journalctl -u jellyfin-policy-cache`
for startup or sandbox denials. Keep a known-good unit backup so restrictions
can be rolled back promptly.

