#!/usr/bin/env python3
"""Interactively add stable Jellyfin Docker releases to tests/jellyfin/versions.json.

Uses only the Python standard library. The local manifest is the write base;
the GitHub manifest is fetched for comparison and optional import of remote-only
targets. New image references are pinned to Docker Hub multi-architecture digests.
"""

from __future__ import annotations

import copy
import datetime as dt
import json
import os
import re
import shutil
import stat
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOCAL_MANIFEST = ROOT / "tests" / "jellyfin" / "versions.json"
GITHUB_MANIFEST_URL = (
    "https://raw.githubusercontent.com/rocket4321/"
    "jellyfin-policy-cache/main/tests/jellyfin/versions.json"
)
GHCR_TOKEN_URL = (
    "https://ghcr.io/token?"
    + urllib.parse.urlencode(
        {"scope": "repository:jellyfin/jellyfin:pull"}
    )
)
GHCR_TAGS_URL = "https://ghcr.io/v2/jellyfin/jellyfin/tags/list?n=1000"
GHCR_MANIFEST_URL = "https://ghcr.io/v2/jellyfin/jellyfin/manifests/"
VERSION_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:\.(0|[1-9][0-9]*))?$"
)
DIGEST_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
ACCEPT = ", ".join(
    (
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
    )
)
REQUIRED_FIELDS = {
    "id", "image", "expected_version", "port", "compose_project",
    "container_name", "legacy_auth_statuses", "manual", "weekly",
}


class UpdateError(RuntimeError):
    pass


def http_json(url: str, *, headers: dict[str, str] | None = None):
    request = urllib.request.Request(
        url, headers={"User-Agent": "jpc-jellyfin-manifest-updater/1.0",
                       **(headers or {})}
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return json.loads(response.read().decode("utf-8"))
    except (urllib.error.URLError, TimeoutError, UnicodeError, json.JSONDecodeError) as exc:
        raise UpdateError(f"Request failed for {url}: {exc}") from exc


def validate_manifest(document: object, source: str) -> dict:
    if not isinstance(document, dict) or document.get("schema_version") != 1:
        raise UpdateError(f"{source}: expected a schema_version 1 object")
    targets = document.get("targets")
    if not isinstance(targets, list) or not targets:
        raise UpdateError(f"{source}: targets must be a non-empty array")

    ids: set[str] = set()
    ports: set[int] = set()
    projects: set[str] = set()
    containers: set[str] = set()
    for target in targets:
        if not isinstance(target, dict):
            raise UpdateError(f"{source}: each target must be an object")
        missing = REQUIRED_FIELDS - target.keys()
        if missing:
            raise UpdateError(
                f"{source}: target is missing fields {sorted(missing)}"
            )
        target_id = target["id"]
        if not isinstance(target_id, str) or not target_id:
            raise UpdateError(f"{source}: invalid target id {target_id!r}")
        if target_id in ids:
            raise UpdateError(f"{source}: duplicate target id {target_id}")
        ids.add(target_id)

        port = target["port"]
        if isinstance(port, bool) or not isinstance(port, int) or not 1 <= port <= 65535:
            raise UpdateError(f"{source}: invalid port for {target_id}")
        if port in ports:
            raise UpdateError(f"{source}: duplicate port {port}")
        ports.add(port)

        for field, used in (("compose_project", projects),
                            ("container_name", containers)):
            value = target[field]
            if not isinstance(value, str) or not value:
                raise UpdateError(f"{source}: invalid {field} for {target_id}")
            if value in used:
                raise UpdateError(f"{source}: duplicate {field} {value}")
            used.add(value)

        if not isinstance(target["image"], str) or not target["image"]:
            raise UpdateError(f"{source}: invalid image for {target_id}")
        expected = target["expected_version"]
        if expected is not None and not isinstance(expected, str):
            raise UpdateError(f"{source}: invalid expected_version for {target_id}")
        statuses = target["legacy_auth_statuses"]
        if (not isinstance(statuses, list) or not statuses
                or any(type(status) is not int or status not in (200, 401)
                       for status in statuses)):
            raise UpdateError(f"{source}: invalid legacy_auth_statuses for {target_id}")
        if type(target["manual"]) is not bool or type(target["weekly"]) is not bool:
            raise UpdateError(f"{source}: manual/weekly must be booleans")
    return document


def read_local_manifest() -> dict:
    try:
        document = json.loads(LOCAL_MANIFEST.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise UpdateError(f"Cannot read local manifest {LOCAL_MANIFEST}: {exc}") from exc
    return validate_manifest(document, "Local manifest")


def read_github_manifest() -> dict:
    request = urllib.request.Request(
        GITHUB_MANIFEST_URL,
        headers={"User-Agent": "jpc-jellyfin-manifest-updater/1.0"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            document = json.loads(response.read().decode("utf-8"))
    except (urllib.error.URLError, TimeoutError, OSError,
            UnicodeError, json.JSONDecodeError) as exc:
        raise UpdateError(f"Cannot fetch GitHub manifest: {exc}") from exc
    return validate_manifest(document, "GitHub manifest")


def version_tuple(tag: str):
    """Normalize stable release tags to (major, minor, patch).

    Jellyfin 10.x uses three-component tags. Jellyfin 12.x and later
    also use two-component stable tags; two-component 10.x tags are aliases.
    """
    match = VERSION_RE.fullmatch(tag)
    if not match:
        return None

    major = int(match.group(1))
    minor = int(match.group(2))
    patch_text = match.group(3)

    if patch_text is None:
        if major < 12:
            return None
        return (major, minor, 0)

    return (major, minor, int(patch_text))


def ghcr_bearer_token() -> str:
    payload = http_json(GHCR_TOKEN_URL)
    token = payload.get("token") or payload.get("access_token")
    if not isinstance(token, str) or not token:
        raise UpdateError("GHCR did not return an anonymous pull token")
    return token


def next_link(response_headers) -> str | None:
    for header in response_headers.get_all("Link", []):
        for part in header.split(","):
            match = re.search(r'<([^>]+)>\s*;\s*rel="?next"?', part.strip())
            if match:
                return match.group(1)
    return None


def fetch_stable_tags(token: str) -> list[str]:
    url: str | None = GHCR_TAGS_URL
    tags: set[str] = set()
    pages = 0
    headers = {"Authorization": f"Bearer {token}"}
    while url:
        request = urllib.request.Request(
            url, headers={"User-Agent": "jpc-jellyfin-manifest-updater/1.0",
                           **headers}
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                payload = json.loads(response.read().decode("utf-8"))
                next_url = next_link(response.headers)
        except urllib.error.HTTPError as exc:
            detail = exc.read(2048).decode("utf-8", errors="replace").strip()
            raise UpdateError(
                f"GHCR tag enumeration failed: HTTP {exc.code}"
                + (f": {detail}" if detail else "")
            ) from exc
        except (urllib.error.URLError, TimeoutError, OSError,
                UnicodeError, json.JSONDecodeError) as exc:
            raise UpdateError(f"Cannot enumerate GHCR tags: {exc}") from exc

        page_tags = payload.get("tags")
        if not isinstance(page_tags, list):
            raise UpdateError("GHCR tags response has no tags array")
        for tag in page_tags:
            if isinstance(tag, str) and version_tuple(tag) is not None:
                tags.add(tag)

        if next_url:
            url = next_url
        elif len(page_tags) >= 1000:
            last = page_tags[-1] if page_tags else None
            url = (
                GHCR_TAGS_URL.split("?", 1)[0]
                + "?n=1000&last=" + urllib.parse.quote(last, safe="")
                if last else None
            )
        else:
            url = None

        pages += 1
        if pages > 100:
            raise UpdateError("GHCR tag pagination exceeded 100 pages")
    return sorted(tags, key=version_tuple, reverse=True)


def resolve_multiarch_digest(tag: str, token: str) -> str:
    url = GHCR_MANIFEST_URL + urllib.parse.quote(tag, safe="")
    headers = {
        "Authorization": f"Bearer {token}",
        "Accept": ACCEPT,
    }
    request = urllib.request.Request(
        url, headers={"User-Agent": "jpc-jellyfin-manifest-updater/1.0",
                       **headers}
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            media_type = response.headers.get("Content-Type", "").split(";")[0].strip()
            digest = response.headers.get("Docker-Content-Digest", "").strip()
            body = response.read()
    except urllib.error.HTTPError as exc:
        detail = exc.read(2048).decode("utf-8", errors="replace").strip()
        raise UpdateError(
            f"Cannot resolve GHCR manifest for {tag}: HTTP {exc.code}"
            + (f": {detail}" if detail else "")
        ) from exc
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        raise UpdateError(f"Cannot resolve GHCR manifest for {tag}: {exc}") from exc

    if media_type not in {
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
    }:
        try:
            manifest_type = json.loads(body.decode("utf-8")).get("mediaType")
        except (UnicodeError, json.JSONDecodeError, AttributeError):
            manifest_type = None
        media_type = manifest_type or media_type

    if media_type not in {
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
    }:
        raise UpdateError(
            f"{tag}: GHCR did not return a multi-architecture image index "
            f"(media type: {media_type or 'unknown'}); refusing an architecture-specific pin"
        )
    if not DIGEST_RE.fullmatch(digest):
        raise UpdateError(f"{tag}: GHCR returned an invalid manifest digest")
    return digest


def prompt_choice(prompt: str, allowed: set[str]) -> str:
    while True:
        value = input(prompt).strip().lower()
        if value in allowed:
            return value
        print(f"Please enter one of: {', '.join(sorted(allowed))}")


def import_remote_only(local: dict, remote: dict) -> None:
    local_targets = local["targets"]
    local_ids = {target["id"] for target in local_targets}
    remote_only = [
        copy.deepcopy(target) for target in remote["targets"]
        if target["id"] not in local_ids
    ]
    if not remote_only:
        return

    print("\nTargets present on GitHub but missing locally:")
    for target in remote_only:
        print(f"  {target['id']} (port {target['port']})")
    answer = prompt_choice(
        "Import these GitHub-only targets into the local manifest? [y/N]: ",
        {"y", "n", ""},
    )
    if answer != "y":
        print("Leaving GitHub-only targets out; local entries remain the write base.")
        return

    for target in remote_only:
        # Validate each candidate against the current local document. A conflict
        # must be resolved manually rather than silently changing an existing target.
        candidate = copy.deepcopy(local)
        candidate["targets"].append(target)
        try:
            validate_manifest(candidate, "Merged manifest")
        except UpdateError as exc:
            print(f"  Skipping {target['id']} due to a local conflict: {exc}")
            continue
        local_targets.append(target)
        local_ids.add(target["id"])
        print(f"  Imported {target['id']}")


def report_manifest_differences(local: dict, remote: dict) -> None:
    local_by_id = {target["id"]: target for target in local["targets"]}
    remote_by_id = {target["id"]: target for target in remote["targets"]}
    shared = sorted(local_by_id.keys() & remote_by_id.keys())
    changed = []
    for target_id in shared:
        if local_by_id[target_id] != remote_by_id[target_id]:
            changed.append(target_id)
    if changed:
        print("\nTargets whose local definitions differ from GitHub (local versions will be kept):")
        for target_id in changed:
            print(f"  {target_id}")
    local_only = sorted(local_by_id.keys() - remote_by_id.keys())
    if local_only:
        print("\nLocal-only targets (will be preserved): " + ", ".join(local_only))


def next_port(targets: list[dict]) -> int:
    used = {target["port"] for target in targets}
    port = 18098
    while port in used and port <= 65535:
        port += 1
    if port > 65535:
        raise UpdateError("No unused TCP port remains")
    return port


def unique_name(base: str, existing: set[str]) -> str:
    if base not in existing:
        return base
    suffix = 2
    while f"{base}-{suffix}" in existing:
        suffix += 1
    return f"{base}-{suffix}"


def make_target(tag: str, digest: str, targets: list[dict],
                statuses: list[int]) -> dict:
    major, minor, patch = version_tuple(tag)
    slug = f"{major}-{minor}-{patch}"
    projects = {target["compose_project"] for target in targets}
    containers = {target["container_name"] for target in targets}
    project = unique_name(f"jpc-jellyfin-{slug}-test", projects)
    container = unique_name(f"jpc-jellyfin-{slug}-test", containers)
    return {
        "id": tag,
        "image": f"ghcr.io/jellyfin/jellyfin@{digest}",
        "expected_version": tag,
        "port": next_port(targets),
        "compose_project": project,
        "container_name": container,
        "legacy_auth_statuses": statuses,
        "manual": True,
        "weekly": False,
    }


def display_target(target: dict) -> None:
    print("\nProposed target:")
    print(json.dumps(target, indent=2))


def atomic_write(document: dict) -> Path:
    validate_manifest(document, "Final manifest")
    timestamp = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    backup = LOCAL_MANIFEST.with_name(
        f"{LOCAL_MANIFEST.name}.{timestamp}.bak"
    )
    if backup.exists():
        raise UpdateError(f"Backup already exists; refusing to overwrite {backup}")
    original_mode = stat.S_IMODE(LOCAL_MANIFEST.stat().st_mode)
    shutil.copy2(LOCAL_MANIFEST, backup)

    rendered = json.dumps(document, indent=2, ensure_ascii=False) + "\n"
    fd, temp_name = tempfile.mkstemp(
        prefix=f".{LOCAL_MANIFEST.name}.", suffix=".tmp",
        dir=str(LOCAL_MANIFEST.parent),
    )
    try:
        os.chmod(temp_name, original_mode)
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(rendered)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temp_name, LOCAL_MANIFEST)
    except Exception:
        try:
            os.unlink(temp_name)
        except OSError:
            pass
        raise
    return backup


def main() -> int:
    print("Jellyfin stable-release manifest updater")
    print(f"Local manifest: {LOCAL_MANIFEST}")
    if not LOCAL_MANIFEST.is_file():
        raise UpdateError(f"Manifest not found: {LOCAL_MANIFEST}")

    local = read_local_manifest()
    remote = read_github_manifest()
    report_manifest_differences(local, remote)
    import_remote_only(local, remote)

    known_ids = {target["id"] for target in local["targets"]}
    # Do not offer a release already represented in the GitHub manifest, even
    # if the user chose not to import its target locally.
    known_ids.update(target["id"] for target in remote["targets"])

    known_release_keys = {
        version_tuple(target["id"])
        for target in local["targets"] + remote["targets"]
        if version_tuple(target["id"]) is not None
    }

    print("\\nAuthenticating anonymously to GHCR and discovering stable Jellyfin release tags...")
    token = ghcr_bearer_token()
    tags = fetch_stable_tags(token)

    candidates = []
    candidate_release_keys = set()
    for tag in tags:
        release_key = version_tuple(tag)
        if (
            tag in known_ids
            or release_key is None
            or release_key in known_release_keys
            or release_key in candidate_release_keys
        ):
            continue
        candidates.append(tag)
        candidate_release_keys.add(release_key)
    if not candidates:
        print("No stable Docker releases are missing from both manifests.")
        return 0

    print(f"Found {len(candidates)} stable release(s) not represented in either manifest.")
    additions: list[dict] = []
    while True:
        remaining = [tag for tag in candidates
                     if tag not in {target["id"] for target in additions}]
        if not remaining:
            print("\nNo more unselected stable releases.")
            break

        print("\nStable releases available to add (newest first):")
        for index, tag in enumerate(remaining, start=1):
            print(f"  {index:3d}) {tag}")
        print("   q) Finish selecting releases")
        selection = input("Select a release number or q: ").strip().lower()
        if selection == "q":
            break
        if not selection.isdigit() or not 1 <= int(selection) <= len(remaining):
            print("Invalid selection.")
            continue

        tag = remaining[int(selection) - 1]
        statuses_choice = prompt_choice(
            f"Expected legacy-auth HTTP status for {tag} "
            "[200/401/both]: ",
            {"200", "401", "both"},
        )
        statuses = {"200": [200], "401": [401], "both": [200, 401]}[statuses_choice]

        try:
            digest = resolve_multiarch_digest(tag, token)
        except UpdateError as exc:
            print(f"\nUnable to add {tag}: {exc}")
            retry = prompt_choice("Continue with another release? [Y/n]: ", {"y", "n", ""})
            if retry == "n":
                break
            continue

        target = make_target(tag, digest, local["targets"] + additions, statuses)
        display_target(target)
        if prompt_choice("Add this target? [y/N]: ", {"y", "n", ""}) == "y":
            additions.append(target)
            print(f"Added {tag} to the pending changes.")
        else:
            print(f"Skipped {tag}.")

    if not additions and local == read_local_manifest():
        print("\nNo changes selected; local manifest was not modified.")
        return 0

    final_document = copy.deepcopy(local)
    final_document["targets"].extend(additions)
    validate_manifest(final_document, "Proposed final manifest")

    print("\nFinal manifest summary:")
    print(f"  Targets in output: {len(final_document['targets'])}")
    print(f"  Newly selected stable releases: {len(additions)}")
    for target in additions:
        print(f"    {target['id']} -> {target['image']} (port {target['port']})")
    if not additions:
        print("  No new stable releases; only explicitly imported GitHub targets are pending.")

    if prompt_choice("Write the revised local versions.json? [y/N]: ", {"y", "n", ""}) != "y":
        print("Cancelled; local manifest was not modified.")
        return 0

    backup = atomic_write(final_document)
    print(f"\nUpdated: {LOCAL_MANIFEST}")
    print(f"Backup:  {backup}")
    print("Validated JSON and manifest uniqueness constraints before writing.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (UpdateError, KeyboardInterrupt) as exc:
        if isinstance(exc, KeyboardInterrupt):
            print("\nInterrupted; local manifest was not modified.", file=sys.stderr)
            raise SystemExit(130)
        print(f"ERROR: {exc}", file=sys.stderr)
        raise SystemExit(1)
