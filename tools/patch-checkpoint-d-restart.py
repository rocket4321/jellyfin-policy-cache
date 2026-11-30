
from datetime import datetime
from pathlib import Path
import shutil
import sys

root = Path(__file__).resolve().parents[1]
path = root / "tests/jellyfin/checkpoint-d.py"

old = '''    while time.monotonic() < deadline:
        status, info = request(base, "/System/Info/Public")
        server_version = info.get("Version")
        if status == 200 and server_version and (
            not expected_version or server_version.startswith(expected_version)
        ):
            break
        time.sleep(2)
'''

new = '''    while time.monotonic() < deadline:
        status, info = request(base, "/System/Info/Public")
        if status == 200 and isinstance(info, dict):
            server_version = info.get("Version")
            if server_version and (
                not expected_version or server_version.startswith(expected_version)
            ):
                break
        time.sleep(2)
'''

source = path.read_text()
count = source.count(old)

if count != 1:
    print(
        f"PATCH ABORTED: expected exactly one matching block, found {count}",
        file=sys.stderr,
    )
    sys.exit(1)

timestamp = datetime.now().strftime("%Y%m%d-%H%M%S")
backup = path.with_name(f"{path.name}.bak.{timestamp}")
shutil.copy2(path, backup)

path.write_text(source.replace(old, new, 1))

print(f"Backup: {backup.relative_to(root)}")
print("Patched Checkpoint D restart readiness handling.")


