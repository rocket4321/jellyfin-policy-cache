#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
CONFIG="$SCRIPT_DIR/config.py"
COMPOSE_FILE="$SCRIPT_DIR/compose.yaml"

cd "$SCRIPT_DIR"

if [[ -z "${JPC_JELLYFIN_VERSION:-}" ]]; then
    echo "ERROR: JPC_JELLYFIN_VERSION must identify a manifest target." >&2
    exit 1
fi

for command in docker curl python3; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "ERROR: Required command not found: $command" >&2
        exit 1
    fi
done

get_target_field() {
    python3 "$CONFIG" --get "$JPC_JELLYFIN_VERSION" "$1"
}

export JPC_JELLYFIN_IMAGE="$(get_target_field image)"
export JPC_JELLYFIN_CONTAINER="$(get_target_field container_name)"
export JPC_JELLYFIN_PORT="$(get_target_field port)"

PROJECT="$(get_target_field compose_project)"
EXPECTED_VERSION="$(get_target_field expected_version)"
BASE_URL="http://127.0.0.1:$JPC_JELLYFIN_PORT"
INFO_URL="$BASE_URL/System/Info/Public"

compose() {
    docker compose -p "$PROJECT" -f "$COMPOSE_FILE" "$@"
}

echo "===== Starting Jellyfin target $JPC_JELLYFIN_VERSION ====="
echo "Image:     $JPC_JELLYFIN_IMAGE"
echo "Container: $JPC_JELLYFIN_CONTAINER"
echo "Project:   $PROJECT"
echo "API URL:   $BASE_URL"

compose up -d --pull always

echo
echo "===== Waiting for Jellyfin readiness ====="

ready=false
version=""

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

if [[ "$ready" != true ]]; then
    echo "ERROR: Jellyfin did not become ready within 240 seconds." >&2
    compose ps
    compose logs --tail=100 jellyfin
    exit 1
fi

if [[ -n "$EXPECTED_VERSION" && "$version" != "$EXPECTED_VERSION"* ]]; then
    echo "ERROR: Expected Jellyfin $EXPECTED_VERSION, got: $version" >&2
    compose ps
    compose logs --tail=100 jellyfin
    exit 1
fi

echo
echo "===== Checkpoint A passed ====="
echo "Jellyfin version: $version"
echo "API URL:          $BASE_URL"
echo "Container:        $JPC_JELLYFIN_CONTAINER"

echo
compose ps
