#!/usr/bin/env python3
import json
import secrets
import sys
import urllib.error
import urllib.request
from pathlib import Path

from config import selected_targets

ROOT = Path(__file__).resolve().parent
DATA = ROOT / ".data"

APP = "JPC-Integration-Test"
CLIENT = 'MediaBrowser Client="JPC Integration Tests", Device="Local Test", DeviceId="jpc-integration-tests", Version="0.1.0"'


def request(base, path, method="GET", body=None, token=None, legacy=False):
    headers = {"Accept": "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"

    if token:
        if legacy:
            headers["X-Emby-Token"] = token
        else:
            headers["Authorization"] = f'MediaBrowser Token="{token}"'
    elif method == "POST" and path == "/Users/AuthenticateByName":
        headers["Authorization"] = CLIENT

    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        base + path, data=data, headers=headers, method=method
    )

    try:
        with urllib.request.urlopen(req, timeout=15) as response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode(errors="replace")


def save(path, data):
    path.write_text(json.dumps(data, indent=2) + "\n")
    path.chmod(0o600)


def require(status, expected, operation, detail=None):
    if status not in expected:
        raise RuntimeError(
            f"{operation}: HTTP {status}: {detail if detail is not None else ''}"
        )


def provision(target):
    version = target["id"]
    base = f"http://127.0.0.1:{target['port']}"
    expected_version = target["expected_version"]
    print(f"\n===== Jellyfin target {version} =====")

    info_status, info = request(base, "/System/Info/Public")
    require(info_status, (200,), "Read public server information")

    server_version = info.get("Version")
    if not server_version:
        raise RuntimeError("Jellyfin did not report a server version")
    if expected_version and not server_version.startswith(expected_version):
        raise RuntimeError(
            f"Expected {expected_version}, received {server_version}"
        )

    path = DATA / f"credentials-{version}.json"
    credentials = json.loads(path.read_text()) if path.exists() else None

    if not info.get("StartupWizardCompleted"):
        if credentials is None:
            credentials = {
                "username": "jpc-test-admin",
                "password": secrets.token_urlsafe(32),
                "user_id": "",
                "api_key": "",
            }
            save(path, credentials)

        status, _ = request(base, "/Startup/User")
        require(status, (200,), "Read initial user")

        status, result = request(
            base, "/Startup/User", "POST",
            {"Name": credentials["username"], "Password": credentials["password"]},
        )
        require(status, (200, 204), "Create administrator", result)

        status, result = request(base, "/Startup/Complete", "POST")
        require(status, (200, 204), "Complete startup wizard", result)

        print("Startup wizard completed.")
    elif credentials is None:
        raise RuntimeError(
            f"Server is initialized but {path.name} is missing. "
            "Refusing to guess or reset its credentials."
        )

    status, result = request(
        base, "/Users/AuthenticateByName", "POST",
        {"Username": credentials["username"], "Pw": credentials["password"]},
    )
    require(status, (200,), "Administrator authentication", result)

    credentials["user_id"] = result["User"]["Id"]
    user_token = result["AccessToken"]

    if credentials.get("api_key"):
        status, _ = request(
            base, "/System/Info", token=credentials["api_key"]
        )
        if status != 200:
            credentials["api_key"] = ""

    if not credentials.get("api_key"):
        status, keys = request(
            base, "/Auth/Keys", token=user_token
        )
        require(status, (200,), "List existing API keys", keys)

        items = keys.get("Items", keys.get("items", []))
        matching = [
            item for item in items
            if item.get("AppName", item.get("appName")) == APP
            and item.get("AccessToken", item.get("accessToken"))
        ]

        if not matching:
            status, result = request(
                base, f"/Auth/Keys?app={APP}", "POST", token=user_token
            )
            require(status, (200, 204), "Create API key", result)

            # Jellyfin returns 204 with no body; retrieve the key separately.
            status, keys = request(
                base, "/Auth/Keys", token=user_token
            )
            require(status, (200,), "Retrieve newly created API key", keys)

            items = keys.get("Items", keys.get("items", []))
            matching = [
                item for item in items
                if item.get("AppName", item.get("appName")) == APP
                and item.get("AccessToken", item.get("accessToken"))
            ]

        if not matching:
            raise RuntimeError(
                f"API key creation succeeded but no key named {APP!r} "
                "was found in GET /Auth/Keys"
            )

        key = matching[-1]
        credentials["api_key"] = key.get(
            "AccessToken", key.get("accessToken")
        )

    status, result = request(
        base, "/System/Info", token=credentials["api_key"]
    )
    require(status, (200,), "Verify modern API-key authentication", result)

    legacy_status, legacy_result = request(
        base, "/System/Info", token=credentials["api_key"], legacy=True
    )
    legacy_expected = tuple(target["legacy_auth_statuses"])
    require(
        legacy_status, legacy_expected,
        "Legacy X-Emby-Token behavior", legacy_result
    )

    credentials["version"] = version
    credentials["server_version"] = server_version
    credentials["url"] = base
    save(path, credentials)

    print(f"Target:                  {version}")
    print(f"Server version:          {server_version}")
    print(f"Startup wizard complete: {info.get('StartupWizardCompleted') or 'now'}")
    print(f"Administrator:           {credentials['username']}")
    print(f"User ID:                 {credentials['user_id']}")
    print("Modern API-key auth:     PASS")
    print(f"Legacy X-Emby-Token:     HTTP {legacy_status} (expected)")
    print(f"Credentials:             {path}")
    print("API key:                 stored (not displayed)")


def main():
    targets = selected_targets()
    DATA.mkdir(parents=True, exist_ok=True)
    for target in targets:
        provision(target)

    selected = ", ".join(target["id"] for target in targets)
    print(f"\nCheckpoint B passed on Jellyfin targets: {selected}.")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"\nERROR: {error}", file=sys.stderr)
        sys.exit(1)
