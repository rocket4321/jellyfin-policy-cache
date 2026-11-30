
from datetime import datetime
from pathlib import Path
import shutil
import sys

files = {
    Path(".github/workflows/jellyfin-compatibility.yml"): 2,
    Path(".github/workflows/ci.yml"): 8,
    Path(".github/workflows/release.yml"): 1,
}

old = "actions/checkout@v4"
new = "actions/checkout@v7"

contents = {}

for path, expected_count in files.items():
    text = path.read_text()
    actual_count = text.count(old)

    if actual_count != expected_count:
        sys.exit(
            f"ERROR: {path}: expected {expected_count} occurrences, "
            f"found {actual_count}. No files changed."
        )

    contents[path] = text

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")

for path, text in contents.items():
    backup = path.with_name(f"{path.name}.bak.{timestamp}")
    shutil.copy2(path, backup)
    print(f"Backup: {backup}")

for path, text in contents.items():
    path.write_text(text.replace(old, new))

print("Updated all actions/checkout references to @v7.")

