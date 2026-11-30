#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
MEDIA_DIR="$SCRIPT_DIR/.data/media"
CONFIG="$SCRIPT_DIR/config.py"

for command in docker python3; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "ERROR: Required command not found: $command" >&2
        exit 1
    fi
done

IMAGE="$(python3 "$CONFIG" --get 12.0.0 image)"

if [[ -z "$IMAGE" ]]; then
    echo "ERROR: Could not resolve Jellyfin 12.0.0 image." >&2
    exit 1
fi

echo "Fixture generator image: $IMAGE"

mkdir -p \
    "$MEDIA_DIR/movies/JPC Test Movie (2020)" \
    "$MEDIA_DIR/tv/JPC Test Series (2020)/Season 01"

generate_video() {
    local relative_path="$1"

    docker run --rm \
        --user 0:0 \
        --entrypoint /usr/lib/jellyfin-ffmpeg/ffmpeg \
        -v "$MEDIA_DIR:/output" \
        "$IMAGE" \
        -hide_banner -loglevel error -y \
        -f lavfi -i "testsrc=size=320x180:rate=24" \
        -t 3 -an -c:v libx264 -pix_fmt yuv420p \
        "/output/$relative_path"
}

generate_video "movies/JPC Test Movie (2020)/JPC Test Movie (2020).mp4"
generate_video "tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E01.mp4"
generate_video "tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E02.mp4"

echo "Generated media fixtures:"
find "$MEDIA_DIR" -type f -printf '%P (%s bytes)\n' | sort


