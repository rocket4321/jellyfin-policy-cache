#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
BASE_URL="http://127.0.0.1:18096"
INFO_URL="${BASE_URL}/System/Info/Public"

cd "$SCRIPT_DIR"

for command in docker curl python3; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "ERROR: Required command not found: $command" >&2
        exit 1
    fi
done

echo "===== Starting test Jellyfin ====="
docker compose up -d --pull missing

echo
echo "===== Waiting for Jellyfin readiness ====="

ready=false

for attempt in $(seq 1 120); do
    if response="$(curl -fsS --max-time 3 "$INFO_URL" 2>/dev/null)"; then
        if version="$(printf '%s' "$response" | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
    version = data.get("Version", "") if isinstance(data, dict) else ""
    if version:
        print(version)
    else:
        sys.exit(1)
except (ValueError, TypeError):
    sys.exit(1)
')"; then
            ready=true
            break
        fi
    fi

    sleep 2
done

if [ "$ready" != true ]; then
    echo "ERROR: Jellyfin did not become ready within 240 seconds."
    echo
    docker compose ps
    echo
    docker compose logs --tail=100 jellyfin
    exit 1
fi

if [[ "$version" != 12.0.0* ]]; then
    echo "ERROR: Expected Jellyfin 12.0.0, got: $version" >&2
    exit 1
fi

echo
echo "===== Checkpoint A passed ====="
echo "Jellyfin version: $version"
echo "API URL:          $BASE_URL"
echo "Container:        jpc-jellyfin-test"

echo
docker compose ps
