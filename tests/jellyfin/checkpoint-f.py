#!/usr/bin/env python3
"""Exercise media streaming, library mutations, and inventory pagination."""

import json
import os
import shutil
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent
DATA = ROOT / ".data"
MEDIA = DATA / "media"

SERVERS = [
    ("10.7.7", "credentials-10.7.7.json"),
    ("10.11.11", "credentials-10.11.11.json"),
    ("12.0.0", "credentials-12.0.0.json"),
]

FIELDS = [
    "Path", "MediaSources", "DateCreated", "DateLastContentAdded",
    "PremiereDate", "SeriesId", "SeriesName", "ParentIndexNumber",
    "IndexNumber", "RunTimeTicks",
]

EXPECTED_MOVIE = (
    "/media/movies/JPC Test Movie (2020)/JPC Test Movie (2020).mp4"
)
EXPECTED_EPISODES = {
    "/media/tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E01.mp4",
    "/media/tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E02.mp4",
}

MUTATION_RELATIVE = Path(
    "movies/JPC Mutation Test (2021)/JPC Mutation Test (2021).mp4"
)
MUTATION_PATH = "/media/" + MUTATION_RELATIVE.as_posix()


def request(base, path, token, method="GET", body=None):
    headers = {
        "Accept": "application/json",
        "Authorization": f'MediaBrowser Token="{token}"',
    }
    data = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode("utf-8")

    req = urllib.request.Request(
        base + path, data=data, headers=headers, method=method
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            raw = response.read()
            return response.status, json.loads(raw) if raw else {}
    except urllib.error.HTTPError as error:
        raw = error.read().decode("utf-8", "replace")
        try:
            raw = json.loads(raw)
        except (ValueError, TypeError):
            pass
        return error.code, raw


def require(status, expected, operation, result=None):
    if status not in expected:
        raise RuntimeError(f"{operation}: HTTP {status}: {result}")


def get_items(base, token, user_id, start=0, limit=5000, item_types="Movie,Series,Episode"):
    params = {
        "UserId": user_id,
        "Recursive": "true",
        "IncludeItemTypes": item_types,
        "Fields": ",".join(FIELDS),
        "EnableUserData": "true",
        "SortBy": "SortName",
        "SortOrder": "Ascending",
        "EnableTotalRecordCount": "true",
        "StartIndex": str(start),
        "Limit": str(limit),
    }
    path = "/Items?" + urllib.parse.urlencode(params)
    status, result = request(base, path, token)
    require(status, (200,), "JPC-style /Items query", result)
    return result


def refresh_library(base, token):
    status, result = request(base, "/Library/Refresh", token, "POST")
    require(status, (200, 204), "Start library refresh", result)


def wait_for_inventory(base, token, user_id, predicate, description, timeout=300):
    deadline = time.monotonic() + timeout
    last_error = "condition not yet satisfied"

    while time.monotonic() < deadline:
        try:
            result = get_items(base, token, user_id)
            if predicate(result):
                return result
            last_error = (
                f"TotalRecordCount={result.get('TotalRecordCount')}, "
                f"items={len(result.get('Items', []))}"
            )
        except RuntimeError as error:
            last_error = str(error)

        time.sleep(3)

    raise RuntimeError(f"Timed out waiting for {description}: {last_error}")


def test_media_delivery(base, token, user_id):
    print("  F1: Actual media delivery")

    result = get_items(base, token, user_id, item_types="Movie")
    movie = next(
        (item for item in result.get("Items", [])
         if item.get("Path") == EXPECTED_MOVIE),
        None,
    )
    if movie is None:
        raise RuntimeError(f"Could not find test movie: {EXPECTED_MOVIE}")

    sources = movie.get("MediaSources") or []
    if not sources or not sources[0].get("Id"):
        raise RuntimeError("Movie has no usable MediaSources[0].Id")

    item_id = movie.get("Id")
    if not item_id:
        raise RuntimeError("Movie response has no item Id")

    media_source_id = sources[0]["Id"]
    local_path = MEDIA / Path(movie["Path"]).relative_to("/media")
    if not local_path.is_file():
        raise RuntimeError(f"Local fixture file is missing: {local_path}")

    params = urllib.parse.urlencode({
        "static": "true",
        "MediaSourceId": media_source_id,
    })
    url = f"{base}/Videos/{item_id}/stream?{params}"
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f'MediaBrowser Token="{token}"',
            "Accept": "*/*",
            "Range": "bytes=0-1023",
        },
    )

    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            status = response.status
            content_range = response.headers.get("Content-Range", "")
            received = response.read()
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", "replace")[:500]
        raise RuntimeError(
            f"Jellyfin media stream failed: HTTP {error.code}: {detail}"
        ) from error

    if status != 206:
        raise RuntimeError(
            f"Expected HTTP 206 for byte-range stream, received {status}"
        )

    if not content_range.startswith("bytes 0-1023/"):
        raise RuntimeError(f"Unexpected Content-Range: {content_range!r}")

    if len(received) != 1024:
        raise RuntimeError(f"Expected 1024 streamed bytes, received {len(received)}")

    with local_path.open("rb") as fixture:
        expected = fixture.read(1024)

    if received != expected:
        raise RuntimeError("Streamed bytes do not match the local media fixture")

    print("    Playback stream endpoint: PASS")
    print("    HTTP byte-range response: PASS")
    print("    Streamed bytes match fixture: PASS")


def test_pagination(base, token, user_id):
    print("  F2: Inventory pagination")

    first = get_items(base, token, user_id, start=0, limit=2)
    total = first.get("TotalRecordCount")
    if total != 4:
        raise RuntimeError(f"Expected 4 inventory records, received {total!r}")

    first_items = first.get("Items", [])
    if len(first_items) != 2:
        raise RuntimeError(f"First page should contain 2 items, got {len(first_items)}")

    second = get_items(base, token, user_id, start=2, limit=2)
    if second.get("TotalRecordCount") != total:
        raise RuntimeError("TotalRecordCount changed between pages")

    second_items = second.get("Items", [])
    if len(second_items) != 2:
        raise RuntimeError(f"Second page should contain 2 items, got {len(second_items)}")

    combined = first_items + second_items
    ids = [item.get("Id") for item in combined]
    if any(not item_id for item_id in ids):
        raise RuntimeError("An item in the paginated results has no Id")

    if len(set(ids)) != 4:
        raise RuntimeError(f"Pagination returned duplicate or missing items: {ids}")

    paths = {item.get("Path") for item in combined}
    if EXPECTED_MOVIE not in paths:
        raise RuntimeError("Paginated inventory is missing the expected movie")

    if not EXPECTED_EPISODES.issubset(paths):
        raise RuntimeError("Paginated inventory is missing expected episodes")

    types = {}
    for item in combined:
        item_type = item.get("Type")
        types[item_type] = types.get(item_type, 0) + 1

    if types != {"Movie": 1, "Series": 1, "Episode": 2}:
        raise RuntimeError(f"Unexpected paginated item types: {types}")

    print("    Two-page inventory: PASS")
    print("    No duplicate or missing IDs: PASS")
    print("    Combined item types and paths: PASS")


def test_library_mutation(base, token, user_id):
    print("  F3: Library add/remove and rescan")

    mutation_file = MEDIA / MUTATION_RELATIVE
    mutation_dir = mutation_file.parent
    source_file = MEDIA / Path(EXPECTED_MOVIE).relative_to("/media")

    if mutation_file.exists():
        raise RuntimeError(
            f"Mutation fixture already exists; inspect and remove it first: {mutation_file}"
        )

    try:
        mutation_dir.mkdir(parents=True, exist_ok=False)
        shutil.copy2(source_file, mutation_file)

        refresh_library(base, token)

        def added(result):
            items = result.get("Items", [])
            return (
                result.get("TotalRecordCount") == 5
                and any(item.get("Path") == MUTATION_PATH for item in items)
            )

        wait_for_inventory(
            base, token, user_id, added, "new movie to appear in inventory"
        )
        print("    Added movie indexed: PASS")

        mutation_file.unlink()
        mutation_dir.rmdir()
        refresh_library(base, token)

        def removed(result):
            items = result.get("Items", [])
            return (
                result.get("TotalRecordCount") == 4
                and not any(item.get("Path") == MUTATION_PATH for item in items)
            )

        wait_for_inventory(
            base, token, user_id, removed, "removed movie to disappear from inventory"
        )
        print("    Removed movie disappears after rescan: PASS")

    finally:
        if mutation_file.exists():
            mutation_file.unlink()
        if mutation_dir.exists():
            try:
                mutation_dir.rmdir()
            except OSError:
                pass
        refresh_library(base, token)


def run(version, filename):
    print(f"\n===== Jellyfin {version}: Checkpoint F =====")
    credentials = json.loads((DATA / filename).read_text(encoding="utf-8"))
    base = credentials["url"]
    token = credentials["api_key"]
    user_id = credentials["user_id"]

    baseline = get_items(base, token, user_id)
    if baseline.get("TotalRecordCount") != 4:
        raise RuntimeError(
            "Checkpoint F requires the original four-item inventory; "
            f"found {baseline.get('TotalRecordCount')!r}"
        )

    test_media_delivery(base, token, user_id)
    test_pagination(base, token, user_id)
    test_library_mutation(base, token, user_id)

    final = get_items(base, token, user_id)
    if final.get("TotalRecordCount") != 4:
        raise RuntimeError(
            f"Inventory was not restored after mutation test: "
            f"{final.get('TotalRecordCount')!r}"
        )

    print(f"Checkpoint F passed on Jellyfin {version}.")


def main():
    selected = os.environ.get("JPC_JELLYFIN_VERSION")
    servers = [server for server in SERVERS if not selected or server[0] == selected]
    if selected and not servers:
        raise RuntimeError(f"Unsupported JPC_JELLYFIN_VERSION: {selected}")

    for version, filename in servers:
        run(version, filename)


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"\nERROR: {error}", file=sys.stderr)
        sys.exit(1)
