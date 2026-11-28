#!/usr/bin/env bash
set -euo pipefail

# Start an isolated Xvfb display if DISPLAY is not already set and reachable.
# IMPORTANT: All diagnostics go to stderr so stdout remains 100% clean for MCP stdio.
XVFB_PID=""

cleanup() {
    if [[ -n "${XVFB_PID}" ]]; then
        kill "${XVFB_PID}" 2>/dev/null || true
    fi
}
trap cleanup EXIT

export LIBGL_ALWAYS_SOFTWARE="${LIBGL_ALWAYS_SOFTWARE:-1}"
export GALLIUM_DRIVER="${GALLIUM_DRIVER:-llvmpipe}"

if [[ -z "${DISPLAY:-}" ]]; then
    DISPLAY_NUM="${PLUGINCHAMBER_DISPLAY_NUM:-99}"
    export DISPLAY=":${DISPLAY_NUM}"
    SCREEN_GEOM="${PLUGINCHAMBER_SCREEN_GEOMETRY:-3840x2160x24}"

    # Remove stale lock file if previous container stopped abruptly
    rm -f "/tmp/.X${DISPLAY_NUM}-lock" "/tmp/.X11-unix/X${DISPLAY_NUM}"

    Xvfb "${DISPLAY}" -screen 0 "${SCREEN_GEOM}" -ac +extension GLX +extension XTEST +render -noreset >&2 &
    XVFB_PID=$!

    # Wait until the X11 Unix socket appears (max ~5s)
    for _ in $(seq 1 50); do
        if [[ -S "/tmp/.X11-unix/X${DISPLAY_NUM}" ]]; then
            break
        fi
        sleep 0.1
    done
fi

"$@"
