#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
BASE_URL="http://127.0.0.1:18094"
INFO_URL="${BASE_URL}/System/Info/Public"

cd "$SCRIPT_DIR"

for command in docker curl python3; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "ERROR: Required command not found: $command" >&2
        exit 1
    fi
done

echo "===== Starting Jellyfin 10.7.7 ====="
docker compose -f compose-10-7.yaml up -d --pull missing

echo "===== Waiting for Jellyfin readiness ====="
ready=false
for attempt in $(seq 1 120); do
    response="$(curl -fsS --max-time 3 "$INFO_URL" 2>/dev/null || true)"
    version="$(printf "%s" "$response" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("Version",""))' 2>/dev/null || true)"
    if [[ "$version" == 10.7.7* ]]; then
        ready=true
        break
    fi
    sleep 2
done

if [ "$ready" != true ]; then
    echo "ERROR: Jellyfin 10.7.7 did not become ready with the expected version."
    docker compose -f compose-10-7.yaml ps
    docker compose -f compose-10-7.yaml logs --tail=100 jellyfin
    exit 1
fi

echo "===== Checkpoint A passed ====="
echo "Jellyfin version: $version"
echo "API URL: $BASE_URL"
docker compose -f compose-10-7.yaml ps
