#!/usr/bin/env python3
"""Shared configuration reader for Jellyfin integration-test targets."""

import argparse
import json
import os
from pathlib import Path

MANIFEST = Path(__file__).with_name("versions.json")


def load_targets():
    document = json.loads(MANIFEST.read_text(encoding="utf-8"))

    if document.get("schema_version") != 1:
        raise RuntimeError("Unsupported Jellyfin target manifest schema")

    targets = document.get("targets")
    if not isinstance(targets, list) or not targets:
        raise RuntimeError("Manifest must contain a non-empty targets list")

    required = {
        "id", "image", "expected_version", "port",
        "compose_project", "container_name",
        "legacy_auth_statuses", "manual", "weekly",
    }
    seen_ids = set()
    seen_ports = set()

    for target in targets:
        missing = required - target.keys()
        if missing:
            raise RuntimeError(
                f"Target is missing fields {sorted(missing)}: {target}"
            )

        target_id = target["id"]
        if not isinstance(target_id, str) or not target_id:
            raise RuntimeError(f"Invalid target ID: {target_id!r}")
        if target_id in seen_ids:
            raise RuntimeError(f"Duplicate target ID: {target_id}")
        seen_ids.add(target_id)

        port = target["port"]
        if not isinstance(port, int) or not 1 <= port <= 65535:
            raise RuntimeError(f"Invalid port for target {target_id}")
        if port in seen_ports:
            raise RuntimeError(f"Duplicate host port: {port}")
        seen_ports.add(port)

        if not isinstance(target["image"], str) or ":" not in target["image"]:
            raise RuntimeError(f"Invalid image for target {target_id}")

        expected = target["expected_version"]
        if expected is not None and not isinstance(expected, str):
            raise RuntimeError(
                f"Invalid expected_version for target {target_id}"
            )

        statuses = target["legacy_auth_statuses"]
        if (
            not isinstance(statuses, list)
            or not statuses
            or any(status not in (200, 401) for status in statuses)
        ):
            raise RuntimeError(
                f"Invalid legacy_auth_statuses for target {target_id}"
            )

        if not isinstance(target["manual"], bool):
            raise RuntimeError(f"Invalid manual flag for target {target_id}")
        if not isinstance(target["weekly"], bool):
            raise RuntimeError(f"Invalid weekly flag for target {target_id}")

    return targets


def get_target(target_id):
    for target in load_targets():
        if target["id"] == target_id:
            return target
    raise RuntimeError(f"Unknown JPC_JELLYFIN_VERSION: {target_id}")


def selected_targets():
    selected = os.environ.get("JPC_JELLYFIN_VERSION")
    targets = load_targets()

    if selected:
        return [get_target(selected)]

    return [target for target in targets if target["manual"]]


def targets_for_run(run_type):
    if run_type not in ("manual", "weekly", "all"):
        raise RuntimeError(f"Unknown target group: {run_type}")

    targets = load_targets()
    if run_type == "all":
        return targets

    return [target for target in targets if target[run_type]]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--list", choices=("manual", "weekly", "all"),
        help="Print target IDs, one per line",
    )
    parser.add_argument(
        "--matrix", choices=("manual", "weekly", "all"),
        help="Print a JSON array suitable for a GitHub Actions matrix",
    )
    parser.add_argument(
        "--get", nargs=2, metavar=("TARGET_ID", "FIELD"),
        help="Print one target field",
    )
    args = parser.parse_args()

    if args.list:
        for target in targets_for_run(args.list):
            print(target["id"])
    elif args.matrix:
        print(json.dumps(targets_for_run(args.matrix), separators=(",", ":")))
    elif args.get:
        target_id, field = args.get
        target = get_target(target_id)
        if field not in target:
            raise RuntimeError(f"Unknown target field: {field}")
        value = target[field]
        print("" if value is None else value)
    else:
        parser.error("Specify --list, --matrix, or --get")


if __name__ == "__main__":
    main()
