#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
CONFIG="$SCRIPT_DIR/config.py"
COMPOSE_FILE="$SCRIPT_DIR/compose.yaml"

cd "$ROOT_DIR"

for command in docker cargo python3; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "ERROR: Required command not found: $command" >&2
        exit 1
    fi
done

docker compose version >/dev/null

if [[ "$(id -u)" != "0" ]] && ! grep -Eq '^[[:space:]]*user_allow_other' /etc/fuse.conf 2>/dev/null; then
    echo "ERROR: Checkpoint H mounts JPC with allow_other; add 'user_allow_other' to /etc/fuse.conf." >&2
    exit 1
fi

export JPC_JELLYFIN_TEST_DATA="$SCRIPT_DIR/.data"

if [[ -n "${JPC_JELLYFIN_VERSION:-}" ]]; then
    python3 "$CONFIG" --get "$JPC_JELLYFIN_VERSION" id >/dev/null
    TARGET_LIST="$JPC_JELLYFIN_VERSION"
else
    TARGET_LIST="$(python3 "$CONFIG" --list manual)"
fi

if [[ -z "$TARGET_LIST" ]]; then
    echo "ERROR: No Jellyfin test targets selected." >&2
    exit 1
fi

echo "===== Generate Jellyfin media fixtures ====="
bash "$SCRIPT_DIR/generate-fixtures.sh"

run_version() (
    local version="$1"
    local project
    local status

    export JPC_JELLYFIN_VERSION="$version"
    export JPC_JELLYFIN_IMAGE="$(python3 "$CONFIG" --get "$version" image)"
    export JPC_JELLYFIN_CONTAINER="$(python3 "$CONFIG" --get "$version" container_name)"
    export JPC_JELLYFIN_PORT="$(python3 "$CONFIG" --get "$version" port)"
    project="$(python3 "$CONFIG" --get "$version" compose_project)"

    cleanup() {
        status=$?
        trap - EXIT

        echo
        echo "===== Cleaning up Jellyfin $version ====="

        if ! docker compose -p "$project" -f "$COMPOSE_FILE" \
            down --volumes --remove-orphans; then
            echo "ERROR: Docker cleanup failed for Jellyfin $version." >&2
            if (( status == 0 )); then
                status=1
            fi
        fi

        exit "$status"
    }

    trap cleanup EXIT

    echo
    echo "=============================================="
    echo "===== Jellyfin $version compatibility run ====="
    echo "=============================================="

    bash "$SCRIPT_DIR/checkpoint-a-manifest.sh"
    python3 "$SCRIPT_DIR/provision.py"
    python3 "$SCRIPT_DIR/checkpoint-c.py"
    python3 "$SCRIPT_DIR/checkpoint-f.py"
    python3 "$SCRIPT_DIR/checkpoint-d.py"
    python3 "$SCRIPT_DIR/checkpoint-e.py"

    echo
    echo "===== Rust live tests: Jellyfin $version ====="

    cargo test --locked \
        live_jellyfin_playback_gate_tracks_real_session_transitions \
        -- --ignored --nocapture

    cargo test --locked \
        live_jellyfin_mounted_fuse_read_tracks_real_session_transitions \
        -- --ignored --nocapture

    cargo test --locked \
        live_jellyfin_compatibility \
        -- --ignored --nocapture

    echo
    echo "===== Checkpoint G: automatic staging-refresh deactivation ====="
    cargo test --locked \
        live_jellyfin_auto_refresh_deactivation_lifecycle \
        -- --ignored --nocapture

    echo
    echo "===== Episode-threshold all-master refresh from live playback ====="
    cargo test --locked \
        live_playback_episode_threshold_triggers_all_master_refresh \
        -- --ignored --nocapture

    echo
    echo "===== Checkpoint H: Jellyfin library on a JPC reflection mount ====="
    cargo test --locked \
        live_jellyfin_library_on_jpc_reflection_mount \
        -- --ignored --nocapture

    echo
    echo "===== Checkpoint H (variant): on-read-miss only, a scan wakes the master ====="
    cargo test --locked \
        live_jellyfin_scan_with_on_read_miss_only_wakes_master \
        -- --ignored --nocapture

    echo
    echo "===== Checkpoint I: policy loop (NextUp, selection, cache) ====="
    cargo test --locked \
        live_jellyfin_policy_loop_nextup_selection_and_cache \
        -- --ignored --nocapture

    echo
    echo "===== Jellyfin $version: all checkpoints and Rust tests passed ====="
)

while IFS= read -r version; do
    [[ -z "$version" ]] && continue
    run_version "$version"
done <<< "$TARGET_LIST"

echo
echo "All selected Jellyfin compatibility tests passed."
