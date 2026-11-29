#!/usr/bin/env python3
import json
import os
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent
DATA = ROOT / ".data"

SERVERS = [
    ("10.7.7", "credentials-10.7.7.json", "jpc-jellyfin-10-7-test"),
    ("10.11.11", "credentials-10.11.11.json", "jpc-jellyfin-11-test"),
    ("12.0.0", "credentials-12.0.0.json", "jpc-jellyfin-test"),
]

EXPECTED_COUNTS = {"Movie": 1, "Series": 1, "Episode": 2}


def request(base, path, token=None):
    headers = {"Accept": "application/json"}
    if token is not None:
        headers["Authorization"] = f'MediaBrowser Token="{token}"'

    req = urllib.request.Request(base + path, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode(errors="replace")
    except urllib.error.URLError as error:
        return None, str(error.reason)
    except OSError as error:
        # Connection refused/reset and other transient socket failures
        # are expected while a test container is restarting.
        return None, str(error)


def require_status(actual, expected, operation, detail=None):
    if actual != expected:
        raise RuntimeError(
            f"{operation}: expected HTTP {expected}, got {actual}: {detail}"
        )


def unused_local_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def check_unavailable_server():
    port = unused_local_port()
    status, detail = request(f"http://127.0.0.1:{port}", "/System/Info/Public")
    if status is not None:
        raise RuntimeError(
            f"Unavailable-server check unexpectedly returned HTTP {status}"
        )
    print(f"  Unavailable server:      PASS ({detail})")


def get_inventory(base, token, user_id):
    params = urllib.parse.urlencode({
        "UserId": user_id,
        "Recursive": "true",
        "IncludeItemTypes": "Movie,Series,Episode",
        "Fields": "Path,MediaSources",
        "EnableTotalRecordCount": "true",
        "StartIndex": "0",
        "Limit": "5000",
    })
    status, result = request(base, "/Items?" + params, token)
    require_status(status, 200, "Authenticated inventory query", result)

    counts = {"Movie": 0, "Series": 0, "Episode": 0}
    for item in result.get("Items", []):
        item_type = item.get("Type")
        if item_type in counts:
            counts[item_type] += 1

    if counts != EXPECTED_COUNTS:
        raise RuntimeError(f"Inventory changed after restart: {counts}")

    if result.get("TotalRecordCount") != 4:
        raise RuntimeError(
            f"Unexpected TotalRecordCount after restart: "
            f"{result.get('TotalRecordCount')}"
        )
    return counts


def check_server(version, filename, container):
    print(f"\n===== Jellyfin {version} =====")
    credentials = json.loads((DATA / filename).read_text())
    base = credentials["url"]
    token = credentials["api_key"]
    user_id = credentials["user_id"]

    status, info = request(base, "/System/Info/Public")
    require_status(status, 200, "Unauthenticated public readiness", info)
    if not info.get("Version", "").startswith(version):
        raise RuntimeError(f"Unexpected server version: {info.get('Version')}")
    print("  Public readiness:        PASS")

    status, detail = request(base, "/System/Info")
    require_status(status, 401, "Unauthenticated protected endpoint", detail)
    print("  Missing authentication:  PASS (HTTP 401)")

    status, detail = request(base, "/System/Info", "jpc-deliberately-invalid-token")
    require_status(status, 401, "Invalid API key", detail)
    print("  Invalid API key:          PASS (HTTP 401)")

    status, detail = request(base, "/Items", "jpc-deliberately-invalid-token")
    require_status(status, 401, "Invalid API key on inventory endpoint", detail)
    print("  Protected inventory:     PASS (HTTP 401)")

    check_unavailable_server()

    print("  Restarting isolated test container...")
    result = subprocess.run(
        ["docker", "restart", container],
        check=True, capture_output=True, text=True, timeout=90,
    )
    print(f"  Container restart:       PASS ({result.stdout.strip()})")

    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        status, info = request(base, "/System/Info/Public")
        if status == 200 and info.get("Version", "").startswith(version):
            break
        time.sleep(2)
    else:
        raise RuntimeError("Server did not become ready after restart")

    print("  Readiness after restart: PASS")

    status, info = request(base, "/System/Info", token)
    require_status(status, 200, "Saved API key after restart", info)
    print("  Saved API key:           PASS")

    counts = get_inventory(base, token, user_id)
    print(f"  Inventory after restart: PASS ({counts})")


def main():
    selected = os.environ.get('JPC_JELLYFIN_VERSION')
    servers = [s for s in SERVERS if not selected or s[0] == selected]
    if selected and not servers:
        raise RuntimeError(f'Unsupported JPC_JELLYFIN_VERSION: {selected}')
    for version, filename, container in servers:
        check_server(version, filename, container)
    print(
        f"\nCheckpoint D passed on Jellyfin {selected}."
        if selected else "\nCheckpoint D passed on all configured Jellyfin versions."
    )


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"\nERROR: {error}", file=sys.stderr)
        sys.exit(1)
