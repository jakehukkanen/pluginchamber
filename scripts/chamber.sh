#!/usr/bin/env bash
# Single entrypoint for Docker-backed Linux/Xvfb builds, tests, scenarios, and MCP.
# Using one stable script path avoids re-prompting for ad-hoc `docker run` commands.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${PLUGINCHAMBER_IMAGE:-pluginchamber-dev}"
TARGET_VOL="${PLUGINCHAMBER_TARGET_VOL:-pluginchamber-cargo-target-2204}"
REGISTRY_VOL="${PLUGINCHAMBER_REGISTRY_VOL:-pluginchamber-cargo-registry}"

usage() {
    cat >&2 <<'EOF'
Usage: ./scripts/chamber.sh <command> [args...]

Commands:
  build                 Build the Ubuntu 22.04 Xvfb + Mesa Docker image
  test                  Run fmt, clippy, workspace tests, and smoke scenario in Docker
  run <scenario.toml>   Run a scenario file inside Docker Xvfb
  mcp                   Run `pluginchamber mcp` over stdio inside Docker Xvfb
  shell                 Open an interactive shell inside Docker Xvfb
EOF
    exit 2
}

cmd="${1:-}"
shift || true

case "${cmd}" in
    build)
        exec docker build -t "${IMAGE}" -f "${REPO_ROOT}/docker/Dockerfile" "${REPO_ROOT}"
        ;;
    test)
        exec docker run --rm \
            -v "${REPO_ROOT}:/workspace" \
            -v "${TARGET_VOL}:/workspace/target" \
            -v "${REGISTRY_VOL}:/usr/local/cargo/registry" \
            "${IMAGE}" bash -lc '
                set -euo pipefail
                cargo clippy --workspace --all-targets -- -D warnings
                cargo test --workspace
                cargo build --workspace
                ./target/debug/pluginchamber run scenarios/smoke_test_synth.toml
            '
        ;;
    run)
        scenario="${1:?missing scenario path}"
        shift
        exec docker run --rm \
            -v "${REPO_ROOT}:/workspace" \
            -v "${TARGET_VOL}:/workspace/target" \
            -v "${REGISTRY_VOL}:/usr/local/cargo/registry" \
            "${IMAGE}" ./target/debug/pluginchamber run "${scenario}" "$@"
        ;;
    mcp)
        exec docker run --rm -i \
            -v "${REPO_ROOT}:/workspace" \
            -v "${TARGET_VOL}:/workspace/target" \
            -v "${REGISTRY_VOL}:/usr/local/cargo/registry" \
            "${IMAGE}" ./target/debug/pluginchamber mcp "$@"
        ;;
    shell)
        exec docker run --rm -it \
            -v "${REPO_ROOT}:/workspace" \
            -v "${TARGET_VOL}:/workspace/target" \
            -v "${REGISTRY_VOL}:/usr/local/cargo/registry" \
            "${IMAGE}" bash
        ;;
    *)
        usage
        ;;
esac
