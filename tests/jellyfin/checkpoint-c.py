#!/usr/bin/env python3
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent
DATA = ROOT / ".data"

SERVERS = [
    ("10.7.7", "credentials-10.7.7.json"),
    ("10.11.11", "credentials-10.11.11.json"),
    ("12.0.0", "credentials-12.0.0.json"),
]

LIBRARIES = [
    ("JPC Test Movies", "movies", "/media/movies"),
    ("JPC Test TV", "tvshows", "/media/tv"),
]

EXPECTED_EPISODES = {
    "/media/tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E01.mp4",
    "/media/tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E02.mp4",
}
EXPECTED_MOVIE = (
    "/media/movies/JPC Test Movie (2020)/JPC Test Movie (2020).mp4"
)

FIELDS = [
    "Path", "MediaSources", "DateCreated", "DateLastContentAdded",
    "PremiereDate", "SeriesId", "SeriesName", "ParentIndexNumber",
    "IndexNumber", "RunTimeTicks",
]


def request(base, path, token, method="GET", body=None):
    headers = {
        "Accept": "application/json",
        "Authorization": f'MediaBrowser Token="{token}"',
    }
    if body is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(
        base + path, data=(json.dumps(body).encode() if body is not None else None), headers=headers, method=method
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as error:
        raw = error.read().decode(errors="replace")
        try:
            raw = json.loads(raw)
        except (ValueError, TypeError):
            pass
        return error.code, raw


def require(status, expected, operation, result=None):
    if status not in expected:
        raise RuntimeError(f"{operation}: HTTP {status}: {result}")


def get_items(base, token, user_id):
    params = {
        "UserId": user_id,
        "Recursive": "true",
        "IncludeItemTypes": "Movie,Series,Episode",
        "Fields": ",".join(FIELDS),
        "EnableUserData": "true",
        "SortBy": "SortName",
        "SortOrder": "Ascending",
        "EnableTotalRecordCount": "true",
        "StartIndex": "0",
        "Limit": "5000",
    }
    path = "/Items?" + urllib.parse.urlencode(params)
    status, result = request(base, path, token)
    require(status, (200,), "JPC-style /Items query", result)
    return result


def provision_libraries(base, token):
    status, folders = request(base, "/Library/VirtualFolders", token)
    require(status, (200,), "List virtual folders", folders)

    existing = {
        folder.get("Name", "").casefold()
        for folder in folders
    }

    for name, collection, media_path in LIBRARIES:
        if name.casefold() in existing:
            print(f"  Library exists: {name}")
            continue

        params = urllib.parse.urlencode({
            "name": name,
            "collectionType": collection,
            "paths": media_path,
            "refreshLibrary": "false",
        })
        status, result = request(
            base, "/Library/VirtualFolders?" + params, token, "POST", body={}
        )
        require(status, (200, 204), f"Create library {name}", result)
        print(f"  Created library: {name}")


def validate_inventory(items):
    counts = {"Movie": 0, "Series": 0, "Episode": 0}
    movie_paths = set()
    episode_paths = set()
    media_source_paths = set()

    for item in items.get("Items", []):
        item_type = item.get("Type")
        if item_type in counts:
            counts[item_type] += 1

        path = item.get("Path")
        if item_type == "Movie" and path:
            movie_paths.add(path)
        if item_type == "Episode" and path:
            episode_paths.add(path)

        for source in item.get("MediaSources") or []:
            source_path = source.get("Path")
            if source_path:
                media_source_paths.add(source_path)

    if counts != {"Movie": 1, "Series": 1, "Episode": 2}:
        raise RuntimeError(f"Unexpected item counts: {counts}")

    if EXPECTED_MOVIE not in movie_paths:
        raise RuntimeError(f"Movie path missing: {movie_paths}")

    if episode_paths != EXPECTED_EPISODES:
        raise RuntimeError(f"Unexpected episode paths: {episode_paths}")

    expected_sources = EXPECTED_EPISODES | {EXPECTED_MOVIE}
    if not expected_sources.issubset(media_source_paths):
        raise RuntimeError(
            "MediaSources paths missing expected files: "
            f"{expected_sources - media_source_paths}"
        )

    total = items.get("TotalRecordCount")
    if total is not None and total != 4:
        raise RuntimeError(f"Unexpected TotalRecordCount: {total}")

    return counts, total


def run(version, filename):
    print(f"\n===== Jellyfin {version} =====")
    credentials = json.loads((DATA / filename).read_text())
    base = credentials["url"]
    token = credentials["api_key"]
    user_id = credentials["user_id"]

    provision_libraries(base, token)

    status, result = request(base, "/Library/Refresh", token, "POST")
    require(status, (200, 204), "Start library scan", result)
    print("  Library scan requested.")

    deadline = time.monotonic() + 300
    last_error = None

    while time.monotonic() < deadline:
        try:
            items = get_items(base, token, user_id)
            counts, total = validate_inventory(items)
            print(f"  Item counts:             {counts}")
            print(f"  TotalRecordCount:        {total}")
            print("  Movie Path:              PASS")
            print("  Episode Paths:           PASS")
            print("  MediaSources paths:      PASS")
            print("  JPC-style /Items query:  PASS")
            return
        except RuntimeError as error:
            last_error = str(error)
            time.sleep(3)

    raise RuntimeError(f"Library scan did not produce expected inventory: {last_error}")


def main():
    selected = os.environ.get('JPC_JELLYFIN_VERSION')
    servers = [s for s in SERVERS if not selected or s[0] == selected]
    if selected and not servers:
        raise RuntimeError(f'Unsupported JPC_JELLYFIN_VERSION: {selected}')
    for version, filename in servers:
        run(version, filename)
    print(
        f"\nCheckpoint C passed on Jellyfin {selected}."
        if selected else "\nCheckpoint C passed on all configured Jellyfin versions."
    )


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"\nERROR: {error}", file=sys.stderr)
        sys.exit(1)
