#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
BASE_URL="http://127.0.0.1:18095"
INFO_URL="${BASE_URL}/System/Info/Public"

cd "$SCRIPT_DIR"

echo "===== Starting Jellyfin 10.11.11 ====="
docker compose -f compose-11.yaml up -d --pull missing

echo
echo "===== Waiting for Jellyfin readiness ====="

ready=false

for attempt in $(seq 1 120); do
    response="$(curl -fsS --max-time 3 "$INFO_URL" 2>/dev/null || true)"

    version="$(printf '%s' "$response" | python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("Version", ""))
except (ValueError, AttributeError):
    print("")
' 2>/dev/null || true)"

    if [ -n "$version" ]; then
        ready=true
        break
    fi

    sleep 2
done

if [ "$ready" != true ]; then
    echo "ERROR: Jellyfin 10.11.11 did not become ready."
    docker compose -f compose-11.yaml ps
    docker compose -f compose-11.yaml logs --tail=100 jellyfin
    exit 1
fi

echo
echo "===== Checkpoint A passed ====="
echo "Expected version: 10.11.11"
echo "Reported version: $version"
echo "API URL: $BASE_URL"

if [[ "$version" != 10.11.11* ]]; then
    echo "ERROR: Unexpected Jellyfin version."
    exit 1
fi

docker compose -f compose-11.yaml ps
