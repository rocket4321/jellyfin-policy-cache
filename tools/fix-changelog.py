
from datetime import datetime
from pathlib import Path
import shutil
import sys

path = Path("CHANGELOG.md")
text = path.read_text()

old = """All notable changes to jellyfin-policy-cache are documented here.

### Changed
"""

new = """All notable changes to jellyfin-policy-cache are documented here.

## [Unreleased]

### Added

### Changed
"""

if text.count(old) != 1:
    sys.exit("ERROR: Unexpected changelog opening; no changes made.")

if "### Removed" in text:
    sys.exit("ERROR: Removed heading already exists; inspect manually.")

backup = path.with_name(
    f"{path.name}.bak.{datetime.now().strftime('%Y%m%d-%H%M%S')}"
)
shutil.copy2(path, backup)
print(f"Backup: {backup}")

text = text.replace(old, new, 1)
text = text.rstrip() + "\n\n### Removed\n"
path.write_text(text)

print("Restored Unreleased, Added, and Removed headings.")


