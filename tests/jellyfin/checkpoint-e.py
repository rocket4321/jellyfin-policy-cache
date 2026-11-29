#!/usr/bin/env python3
"""Exercise real Jellyfin playback-session transitions for JPC compatibility tests."""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent
DATA = ROOT / ".data"
CLIENT = (
    'MediaBrowser Client="JPC Integration Tests", Device="Local Test", '
    'DeviceId="jpc-integration-tests", Version="0.1.0"'
)


class JellyfinError(RuntimeError):
    pass


def request(base, path, method="GET", *, token=None, client_auth=False,
            body=None, query=None, timeout=15):
    url = base.rstrip("/") + path
    if query:
        url += "?" + urllib.parse.urlencode(query)
    headers = {"Accept": "application/json"}
    if token:
        headers["Authorization"] = (
            f'{CLIENT}, Token="{token}"' if client_auth
            else f'MediaBrowser Token="{token}"'
        )
    elif client_auth:
        headers["Authorization"] = CLIENT
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as response:
            raw = response.read()
            return json.loads(raw) if raw else None
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", "replace")[:300]
        raise JellyfinError(f"{method} {path}: HTTP {error.code}: {detail}") from error
    except urllib.error.URLError as error:
        raise JellyfinError(f"{method} {path}: {error.reason}") from error


def authenticate(base, credentials):
    result = request(
        base, "/Users/AuthenticateByName", "POST", client_auth=True,
        body={"Username": credentials["username"], "Pw": credentials["password"]},
    )
    if not result or not result.get("AccessToken"):
        raise JellyfinError("user authentication returned no AccessToken")
    return result["AccessToken"]


def find_movie(base, api_key, user_id):
    result = request(
        base, "/Items", token=api_key,
        query={
            "UserId": user_id, "Recursive": "true",
            "IncludeItemTypes": "Movie", "Fields": "Path,MediaSources",
            "Limit": "100",
        },
    ) or {}
    movies = result.get("Items", [])
    if not movies:
        raise JellyfinError("no Movie items found in the provisioned library")
    movie = next(
        (item for item in movies
         if "JPC Test Movie (2020).mp4" in item.get("Path", "")),
        movies[0],
    )
    sources = movie.get("MediaSources") or []
    if not sources or not sources[0].get("Id"):
        raise JellyfinError(
            "movie response has no MediaSources[0].Id; "
            "cannot safely construct a playback report"
        )
    if not movie.get("Path"):
        raise JellyfinError("movie response has no Path")
    return movie, sources[0]["Id"]


def playback_report(item_id, media_source_id, play_session_id, paused, position):
    return {
        "ItemId": item_id, "MediaSourceId": media_source_id,
        "PlaySessionId": play_session_id, "PlayMethod": "DirectPlay",
        "CanSeek": True, "IsPaused": paused, "IsMuted": False,
        "PositionTicks": position,
    }


def matching_session(sessions, item_id, path):
    for session in sessions or []:
        item = session.get("NowPlayingItem") or {}
        if item.get("Id") == item_id or item.get("Path") == path:
            return session
    return None


def wait_for_state(base, api_key, item_id, path, expected_paused, timeout=25):
    deadline = time.monotonic() + timeout
    last = "no matching session"
    while time.monotonic() < deadline:
        sessions = request(base, "/Sessions", token=api_key) or []
        session = matching_session(sessions, item_id, path)
        if session:
            paused = (session.get("PlayState") or {}).get("IsPaused")
            if paused is expected_paused:
                return
            last = f"matching session has IsPaused={paused!r}"
        time.sleep(1)
    raise JellyfinError(
        f"timed out waiting for IsPaused={expected_paused}: {last}"
    )


def wait_until_stopped(base, api_key, item_id, path, timeout=25):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        sessions = request(base, "/Sessions", token=api_key) or []
        if matching_session(sessions, item_id, path) is None:
            return
        time.sleep(1)
    raise JellyfinError("playback session remained visible after stop report")


def test_server(version, base):
    credentials_path = DATA / f"credentials-{version}.json"
    if not credentials_path.is_file():
        raise JellyfinError(f"missing credentials file: {credentials_path}")
    credentials = json.loads(credentials_path.read_text(encoding="utf-8"))
    api_key = credentials["api_key"]
    user_id = credentials["user_id"]

    print(f"\n===== Jellyfin {version}: playback sessions =====")
    user_token = authenticate(base, credentials)
    movie, media_source_id = find_movie(base, api_key, user_id)
    item_id, path = movie["Id"], movie["Path"]
    play_session_id = str(uuid.uuid4())

    def report(endpoint, paused, position):
        request(
            base, endpoint, "POST", token=user_token, client_auth=True,
            body=playback_report(
                item_id, media_source_id, play_session_id, paused, position
            ),
        )

    try:
        report("/Sessions/Playing", False, 0)
        wait_for_state(base, api_key, item_id, path, False)
        print("  playing: PASS")
        report("/Sessions/Playing/Progress", True, 10_000_000)
        wait_for_state(base, api_key, item_id, path, True)
        print("  paused: PASS")
        report("/Sessions/Playing/Progress", False, 20_000_000)
        wait_for_state(base, api_key, item_id, path, False)
        print("  resumed: PASS")
    finally:
        report("/Sessions/Playing/Stopped", False, 20_000_000)
        wait_until_stopped(base, api_key, item_id, path)
        print("  stopped: PASS")

    print(f"  item path: {path}")
    print("  media source ID: retrieved (not displayed)")


def main():
    selected = os.environ.get("JPC_JELLYFIN_VERSION")
    servers = [
        ("10.7.7", "http://127.0.0.1:18094"),
        ("10.11.11", "http://127.0.0.1:18095"),
        ("12.0.0", "http://127.0.0.1:18096"),
    ]
    if selected:
        servers = [server for server in servers if server[0] == selected]
        if not servers:
            raise JellyfinError(f"unsupported JPC_JELLYFIN_VERSION: {selected}")
    for version, base in servers:
        test_server(version, base)
    print("\nPlayback-session checkpoint passed.")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"\nERROR: {error}", file=sys.stderr)
        sys.exit(1)
