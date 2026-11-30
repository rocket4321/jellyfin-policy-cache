
#!/usr/bin/env python3

from datetime import datetime
from pathlib import Path
import shutil
import sys

root = Path(__file__).resolve().parent.parent
readme = root / "README.md"
changelog = root / "CHANGELOG.md"

old_readme = """JPC v0.1.43 passed the complete local compatibility test sequence against
all four targets. Checkpoints A–F and all three Rust live integration tests
passed on each target. The `latest` image reported Jellyfin 12.4.0 during
the test.

"""

new_changelog = """### Changed

- Centralized Jellyfin compatibility targets in
  `tests/jellyfin/versions.json`, shared by the local runner and GitHub
  Actions workflow.
- Pinned the Jellyfin 12.0.0 compatibility target to its verified image
  digest and made compatibility startup scripts pull images explicitly.
- Updated fixture generation to use the image from the compatibility
  manifest.

### Fixed

- Synchronized `Cargo.lock` with the v0.1.44 package version so locked
  builds and compatibility test runs succeed.

### Testing

- Successfully completed all compatibility checkpoints (A–F) and all
  three Rust live integration tests against digest-pinned Jellyfin 12.0.0
  and the rolling `latest` image.

"""

readme_text = readme.read_text()
changelog_text = changelog.read_text()

if readme_text.count(old_readme) != 1:
    sys.exit("ERROR: Expected README test-results paragraph was not found exactly once.")

expected_changelog = """## [Unreleased]

### Added

### Changed

### Fixed

### Removed
"""

if changelog_text.count(expected_changelog) != 1:
    sys.exit("ERROR: Expected Unreleased changelog section was not found exactly once.")

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")

for path in (readme, changelog):
    backup = path.with_name(f"{path.name}.bak.{timestamp}")
    shutil.copy2(path, backup)
    print(f"Backup: {backup.relative_to(root)}")

readme_text = readme_text.replace(old_readme, "")
changelog_text = changelog_text.replace(expected_changelog, new_changelog.rstrip() + "\n")

readme.write_text(readme_text)
changelog.write_text(changelog_text)

print("\nUpdated README.md and CHANGELOG.md.")


