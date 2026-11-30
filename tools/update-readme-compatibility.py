
from datetime import datetime
from pathlib import Path
import shutil
import sys

root = Path(__file__).resolve().parents[1]
path = root / "README.md"

marker = "## 27. Jellyfin Compatibility\n"

replacement = """## 27. Jellyfin Compatibility

JPC uses the Jellyfin MediaBrowser authorization scheme with API-key
authentication. The oldest Jellyfin version verified by the compatibility
tests is 10.7.7.

The compatibility targets are maintained in one manifest:
`tests/jellyfin/versions.json`. It defines the container images, expected
versions, test ports, and authentication expectations used by the local
runner and GitHub Actions workflow.

The pinned compatibility targets are Jellyfin 10.7.7, 10.11.11, and
12.0.0. A separate rolling `latest` target is tested by the weekly
GitHub Actions schedule.

JPC v0.1.43 passed the complete local compatibility test sequence against
all four targets. Checkpoints A–F and all three Rust live integration tests
passed on each target. The `latest` image reported Jellyfin 12.4.0 during
the test.

The GitHub Actions workflow,
`.github/workflows/jellyfin-compatibility.yml`, supports manual dispatch
of the pinned matrix and a weekly scheduled run of the rolling `latest`
image. The hosted workflow has not yet been verified by a successful
GitHub Actions run.

See [Jellyfin Compatibility](docs/JELLYFIN_COMPATIBILITY.md) for the
complete matrix, authentication behavior, test procedure, and results.

Versions older than 10.7.7 and releases between the pinned versions
have not been individually verified. The rolling `latest` result only
establishes compatibility with the image version observed during that
particular test run.
"""

source = path.read_text()
count = source.count(marker)

if count != 1:
    print(f"ERROR: Expected exactly one section marker; found {count}.")
    sys.exit(1)

start = source.index(marker)

if source[start:].count("\n## ") > 1:
    print("ERROR: Additional section headings follow section 27.")
    print("Refusing to replace anything beyond the intended section.")
    sys.exit(1)

updated = source[:start] + replacement

if updated == source:
    print("ERROR: README is already identical to the replacement.")
    sys.exit(1)

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
backup = path.with_name(f"{path.name}.bak.{timestamp}")
shutil.copy2(path, backup)
path.write_text(updated)

print(f"Updated: {path}")
print(f"Backup:  {backup}")

