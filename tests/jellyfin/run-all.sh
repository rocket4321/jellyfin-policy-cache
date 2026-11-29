#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd -- "$SCRIPT_DIR/../.." && pwd)"

cd "$ROOT_DIR"

for command in docker cargo python3; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "ERROR: Required command not found: $command" >&2
        exit 1
    fi
done

docker compose version >/dev/null

export JPC_JELLYFIN_TEST_DATA="$SCRIPT_DIR/.data"

echo "===== Generate Jellyfin media fixtures ====="
bash "$SCRIPT_DIR/generate-fixtures.sh"

run_version() (
    local version="$1"
    local compose_file="$2"
    local startup_script="$3"

    cleanup() {
        local status=$?
        trap - EXIT

        echo
        echo "===== Cleaning up Jellyfin $version ====="
        if ! docker compose -f "$compose_file" down --volumes --remove-orphans; then
            echo "ERROR: Docker cleanup failed for Jellyfin $version." >&2
            if (( status == 0 )); then
                status=1
            fi
        fi

        exit "$status"
    }

    trap cleanup EXIT

    export JPC_JELLYFIN_VERSION="$version"

    echo
    echo "=============================================="
    echo "===== Jellyfin $version compatibility run ====="
    echo "=============================================="

    bash "$SCRIPT_DIR/$startup_script"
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

    if [[ "$version" == "10.7.7" ]]; then
        echo "Skipping live_jellyfin_compatibility: this test supports 10.11.11 and 12.0.0."
    else
        cargo test --locked \
            live_jellyfin_compatibility \
            -- --ignored --nocapture
    fi

    echo
    echo "===== Jellyfin $version: all checkpoints and Rust tests passed ====="
)

run_version "10.7.7" \
    "$SCRIPT_DIR/compose-10-7.yaml" \
    "checkpoint-a-10-7.sh"

run_version "10.11.11" \
    "$SCRIPT_DIR/compose-11.yaml" \
    "checkpoint-a-11.sh"

run_version "12.0.0" \
    "$SCRIPT_DIR/compose.yaml" \
    "checkpoint-a.sh"

echo
echo "All Jellyfin compatibility tests passed on all three versions."
