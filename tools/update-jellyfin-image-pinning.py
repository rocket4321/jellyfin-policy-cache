from datetime import datetime
from pathlib import Path
import shutil
import sys

root = Path(__file__).resolve().parents[1]

digest_image = (
    "ghcr.io/jellyfin/jellyfin@sha256:"
    "74f4d87d9cf262c52d62be6be265c0355c6a7e21d0477ab6c654a49a4f8b1fd4"
)

changes = {
    "tests/jellyfin/versions.json": [
        (
            '"image": "ghcr.io/jellyfin/jellyfin:12.0"',
            f'"image": "{digest_image}"',
            1,
        ),
    ],
    "tests/jellyfin/checkpoint-a-manifest.sh": [
        ("compose up -d --pull missing", "compose up -d --pull always", 1),
    ],
    "tests/jellyfin/checkpoint-a.sh": [
        ("docker compose up -d --pull missing",
         "docker compose up -d --pull always", 1),
    ],
    "tests/jellyfin/checkpoint-a-10-7.sh": [
        ("docker compose -f compose-10-7.yaml up -d --pull missing",
         "docker compose -f compose-10-7.yaml up -d --pull always", 1),
    ],
    "tests/jellyfin/checkpoint-a-11.sh": [
        ("docker compose -f compose-11.yaml up -d --pull missing",
         "docker compose -f compose-11.yaml up -d --pull always", 1),
    ],
    "docs/JELLYFIN_COMPATIBILITY.md": [
        (
            "`ghcr.io/jellyfin/jellyfin:12.0`",
            f"`{digest_image}`",
            1,
        ),
    ],
}

originals = {}
updated = {}

for relative, replacements in changes.items():
    path = root / relative

    if not path.is_file():
        print(f"ERROR: Missing file: {relative}")
        sys.exit(1)

    source = path.read_text()
    result = source

    for old, new, expected_count in replacements:
        count = result.count(old)
        if count != expected_count:
            print(
                f"ERROR: {relative}: expected {expected_count} "
                f"occurrence(s), found {count} for {old!r}"
            )
            sys.exit(1)
        result = result.replace(old, new)

    originals[path] = source
    updated[path] = result

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
backups = {}

for path in originals:
    backup = path.with_name(f"{path.name}.bak.{timestamp}")
    shutil.copy2(path, backup)
    backups[path] = backup

try:
    for path, content in updated.items():
        path.write_text(content)
except Exception:
    for path, content in originals.items():
        content_path = path
        content_path.write_text(content)
    print("ERROR: Write failed; original contents restored.")
    raise

print("Updated files:")
for path in updated:
    print(f"  {path.relative_to(root)}")
    print(f"    Backup: {backups[path].name}")

