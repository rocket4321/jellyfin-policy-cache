#!/usr/bin/env python3
"""Helpers for running JPC contract tests against a real Jellyfin server.

Subcommands
-----------
setup   Complete the first-run wizard (if needed), create an admin user, an API
        key and two libraries pointing at --media-root, trigger a scan, wait
        for the scanned items, and write connection details to a state file
        (and optionally to $GITHUB_ENV).

play    Simulate a playback session for one scanned movie. `--mode playing`
        reports an unpaused session, `--mode paused` a paused one. The process
        keeps the session alive until it is terminated (or --duration ends),
        then reports playback stopped.

Only the Python standard library is used. The Jellyfin endpoints used here are
the public REST API (startup wizard, authentication, API keys, virtual folders,
library refresh, items, sessions). They have been stable across 10.x releases,
but the compatibility job exists precisely to notice when that changes.
"""

from __future__ import annotations

import argparse
import json
import os
import signal
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

CLIENT = 'Client="jpc-ci", Device="ci", DeviceId="jpc-ci-device", Version="1.0"'
DEFAULT_USER = "jpc-ci"
DEFAULT_PASSWORD = "jpc-ci-password"


class JellyfinError(RuntimeError):
    pass


def api(base, method, path, *, token=None, body=None, query=None, ok=(200, 204), timeout=30):
    url = base.rstrip("/") + path
    if query:
        url += "?" + urllib.parse.urlencode(query)

    headers = {
        "Accept": "application/json",
        "X-Emby-Authorization": f"MediaBrowser {CLIENT}"
        + (f', Token="{token}"' if token else ""),
    }
    if token:
        headers["X-Emby-Token"] = token

    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"

    request = urllib.request.Request(url, data=data, method=method, headers=headers)

    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            status = response.status
            payload = response.read()
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", "replace")[:300]
        raise JellyfinError(f"{method} {path} -> HTTP {error.code}: {detail}") from error
    except urllib.error.URLError as error:
        raise JellyfinError(f"{method} {path} failed: {error.reason}") from error

    if status not in ok:
        raise JellyfinError(f"{method} {path} -> unexpected HTTP {status}")

    if not payload:
        return None

    try:
        return json.loads(payload)
    except json.JSONDecodeError:
        return None


def wait_until(description, probe, timeout, interval=2.0):
    deadline = time.monotonic() + timeout
    last_error = None

    while time.monotonic() < deadline:
        try:
            result = probe()
            if result:
                return result
        except JellyfinError as error:
            last_error = error
        time.sleep(interval)

    detail = f" (last error: {last_error})" if last_error else ""
    raise JellyfinError(f"timed out waiting for {description}{detail}")


def complete_wizard(base, username, password):
    api(base, "POST", "/Startup/Configuration", body={
        "UICulture": "en-US",
        "MetadataCountryCode": "US",
        "PreferredMetadataLanguage": "en",
    })
    # The wizard creates its first user lazily; reading it first matches the web UI.
    try:
        api(base, "GET", "/Startup/User")
    except JellyfinError:
        pass
    api(base, "POST", "/Startup/User", body={"Name": username, "Password": password})
    api(base, "POST", "/Startup/RemoteAccess", body={
        "EnableRemoteAccess": True,
        "EnableAutomaticPortMapping": False,
    })
    api(base, "POST", "/Startup/Complete")


def authenticate(base, username, password):
    result = api(base, "POST", "/Users/AuthenticateByName",
                 body={"Username": username, "Pw": password})
    if not result or "AccessToken" not in result:
        raise JellyfinError("authentication response had no AccessToken")
    return result["AccessToken"], result["User"]["Id"]


def create_api_key(base, admin_token, app="jpc-ci"):
    api(base, "POST", "/Auth/Keys", token=admin_token, query={"app": app})
    keys = api(base, "GET", "/Auth/Keys", token=admin_token) or {}
    matching = [k for k in keys.get("Items", []) if k.get("AppName") == app]
    if not matching:
        raise JellyfinError("API key was not listed after creation")
    matching.sort(key=lambda key: key.get("DateCreated", ""))
    return matching[-1]["AccessToken"]


def ensure_library(base, token, name, collection_type, path):
    existing = api(base, "GET", "/Library/VirtualFolders", token=token) or []
    if any(folder.get("Name") == name for folder in existing):
        return
    api(
        base, "POST", "/Library/VirtualFolders", token=token,
        query={"name": name, "collectionType": collection_type, "refreshLibrary": "false"},
        body={"LibraryOptions": {"PathInfos": [{"Path": path}]}},
    )


def list_items(base, token, user_id):
    result = api(
        base, "GET", "/Items", token=token,
        query={
            "UserId": user_id,
            "Recursive": "true",
            "IncludeItemTypes": "Movie,Episode",
            "Fields": "Path,MediaSources",
        },
    ) or {}
    return result.get("Items", [])


def cmd_setup(args):
    base = args.url

    status = wait_until(
        "Jellyfin to answer /System/Info/Public",
        lambda: api(base, "GET", "/System/Info/Public"),
        args.timeout,
    )

    if not status.get("StartupWizardCompleted"):
        print("Completing the first-run wizard...")
        complete_wizard(base, args.user, args.password)
    else:
        print("Wizard already completed.")

    user_token, user_id = authenticate(base, args.user, args.password)
    api_key = create_api_key(base, user_token)

    root = args.media_root.rstrip("/")
    ensure_library(base, user_token, "CI Movies", "movies", f"{root}/movies")
    ensure_library(base, user_token, "CI Shows", "tvshows", f"{root}/tv")

    print("Scanning libraries...")
    api(base, "POST", "/Library/Refresh", token=user_token)

    last_refresh = [time.monotonic()]

    def scanned():
        items = list_items(base, user_token, user_id)
        if len(items) >= args.expect_items:
            return items
        if time.monotonic() - last_refresh[0] > 30:
            api(base, "POST", "/Library/Refresh", token=user_token)
            last_refresh[0] = time.monotonic()
        return None

    items = wait_until(f"{args.expect_items} scanned items", scanned, args.timeout, 3.0)

    movies = [item for item in items if item.get("Type") == "Movie" and item.get("Path")]
    if not movies:
        raise JellyfinError("scan finished but no Movie item had a Path")

    movie = movies[0]
    state = {
        "url": base,
        "api_key": api_key,
        "user_id": user_id,
        "user_token": user_token,
        "media_prefix": root,
        "playing_item_id": movie["Id"],
        "playing_path": movie["Path"],
        "item_count": len(items),
    }

    with open(args.state_file, "w", encoding="utf-8") as handle:
        json.dump(state, handle, indent=2)

    env = {
        "JPC_TEST_JELLYFIN_URL": base,
        "JPC_TEST_JELLYFIN_API_KEY": api_key,
        "JPC_TEST_JELLYFIN_USER_ID": user_id,
        "JPC_TEST_MEDIA_PREFIX": root,
        "JPC_TEST_PLAYING_PATH": movie["Path"],
    }

    github_env = os.environ.get("GITHUB_ENV")
    if args.github_env and github_env:
        with open(github_env, "a", encoding="utf-8") as handle:
            for key, value in env.items():
                handle.write(f"{key}={value}\n")
        # Mask the secret in later log output.
        print(f"::add-mask::{api_key}")

    print(f"Setup complete: {len(items)} items, playing path {movie['Path']}")
    return 0


def report(base, token, state, mode, position_ticks):
    paused = mode == "paused"
    body = {
        "ItemId": state["playing_item_id"],
        "MediaSourceId": state["playing_item_id"],
        "PlaySessionId": "jpc-ci-session",
        "PlayMethod": "DirectPlay",
        "CanSeek": True,
        "IsPaused": paused,
        "IsMuted": False,
        "PositionTicks": position_ticks,
    }
    return body


def cmd_play(args):
    with open(args.state_file, encoding="utf-8") as handle:
        state = json.load(handle)

    base = state["url"]
    token = state["user_token"]
    stopping = {"flag": False}

    def stop(_signum, _frame):
        stopping["flag"] = True

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    position = 0
    api(base, "POST", "/Sessions/Playing", token=token,
        body=report(base, token, state, args.mode, position))

    ready_written = False
    deadline = time.monotonic() + args.duration if args.duration else None

    try:
        while not stopping["flag"]:
            position += 20_000_000 if args.mode == "playing" else 0
            api(base, "POST", "/Sessions/Playing/Progress", token=token,
                body=report(base, token, state, args.mode, position))

            if not ready_written and args.ready_file:
                with open(args.ready_file, "w", encoding="utf-8") as handle:
                    handle.write("ready\n")
                ready_written = True

            if deadline and time.monotonic() >= deadline:
                break
            time.sleep(args.interval)
    finally:
        try:
            api(base, "POST", "/Sessions/Playing/Stopped", token=token,
                body=report(base, token, state, args.mode, position))
        except JellyfinError as error:
            print(f"warning: could not report playback stopped: {error}", file=sys.stderr)

    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)

    setup = sub.add_parser("setup")
    setup.add_argument("--url", default="http://127.0.0.1:8096")
    setup.add_argument("--media-root", default="/media")
    setup.add_argument("--user", default=DEFAULT_USER)
    setup.add_argument("--password", default=DEFAULT_PASSWORD)
    setup.add_argument("--expect-items", type=int, default=2)
    setup.add_argument("--timeout", type=int, default=300)
    setup.add_argument("--state-file", default="jellyfin-ci-state.json")
    setup.add_argument("--github-env", action="store_true")
    setup.set_defaults(func=cmd_setup)

    play = sub.add_parser("play")
    play.add_argument("--state-file", default="jellyfin-ci-state.json")
    play.add_argument("--mode", choices=["playing", "paused"], default="playing")
    play.add_argument("--ready-file", default="")
    play.add_argument("--interval", type=float, default=2.0)
    play.add_argument("--duration", type=int, default=0)
    play.set_defaults(func=cmd_play)

    args = parser.parse_args()

    try:
        return args.func(args)
    except JellyfinError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
