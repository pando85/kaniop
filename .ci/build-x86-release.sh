#!/bin/bash
# Build and exercise the production x86 profile in the same portable userspace
# on PRs and when publishing images. No host libraries enter this build.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

cargo_home="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$cargo_home"

# The --pull fetch of the rust:1-bookworm base image fails intermittently with
# Docker Hub HTTP 429 responses, because hosted runners share outbound IPs.
# Retry the fetch; a genuine Dockerfile failure still fails with its own output.
for attempt in 1 2 3 4 5; do
    if docker build --pull -f .ci/x86-release.Dockerfile -t kaniop-x86-release-builder .ci; then
        break
    fi
    if [ "$attempt" -eq 5 ]; then
        echo "error: docker build failed after ${attempt} attempts" >&2
        exit 1
    fi
    echo "docker build failed (attempt ${attempt}/5), retrying in 15s" >&2
    sleep 15
done

docker run --rm \
    --user "$(id -u):$(id -g)" \
    -e HOME=/tmp -e CARGO_HOME=/cargo-cache \
    -v "$cargo_home:/cargo-cache" \
    -v "$PWD:/workspace" -w /workspace \
    kaniop-x86-release-builder \
    bash -euc '
        make CARGO_TARGET=x86_64-unknown-linux-gnu CARGO_TARGET_DIR=target-x86_64-unknown-linux-gnu CARGO_RELEASE_PROFILE=release release
        .ci/check-x86-64-baseline.sh target-x86_64-unknown-linux-gnu/x86_64-unknown-linux-gnu/release
    '
