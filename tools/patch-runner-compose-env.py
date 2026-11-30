
from datetime import datetime
from pathlib import Path
import shutil
import sys

root = Path(__file__).resolve().parents[1]
path = root / "tests/jellyfin/run-all.sh"

old = '''    export JPC_JELLYFIN_VERSION="$version"
    project="$(python3 "$CONFIG" --get "$version" compose_project)"
'''

new = '''    export JPC_JELLYFIN_VERSION="$version"
    export JPC_JELLYFIN_IMAGE="$(python3 "$CONFIG" --get "$version" image)"
    export JPC_JELLYFIN_CONTAINER="$(python3 "$CONFIG" --get "$version" container_name)"
    export JPC_JELLYFIN_PORT="$(python3 "$CONFIG" --get "$version" port)"
    project="$(python3 "$CONFIG" --get "$version" compose_project)"
'''

source = path.read_text()
count = source.count(old)

if count != 1:
    print(f"PATCH ABORTED: expected one matching block, found {count}", file=sys.stderr)
    sys.exit(1)

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
backup = path.with_name(f"{path.name}.bak.{timestamp}")
shutil.copy2(path, backup)
path.write_text(source.replace(old, new, 1))

print(f"Backup: {backup.relative_to(root)}")
print("Patched run-all.sh to export the Compose target variables.")

