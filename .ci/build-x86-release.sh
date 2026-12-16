#!/bin/bash
# Build and exercise the production x86 profile in the same portable userspace
# on PRs and when publishing images. No host libraries enter this build.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

cargo_home="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$cargo_home"

# Hosted runners share outbound IPs and Docker Hub throttles the anonymous
# token request, so fetching the base image fails intermittently with 401 or
# 429 responses from auth.docker.io. Pull it on its own with retries and let
# the build resolve it from the local image store. A real failure is never
# hidden: an exhausted pull aborts the job and the build keeps --pull=false
# only because this step already fetched the newest tag.
base_image=$(awk '$1 == "FROM" {print $2; exit}' .ci/x86-release.Dockerfile)
for attempt in 1 2 3 4 5 6; do
    if docker pull "$base_image"; then
        break
    fi
    if [ "$attempt" -eq 6 ]; then
        echo "error: pulling ${base_image} failed after ${attempt} attempts" >&2
        exit 1
    fi
    echo "pulling ${base_image} failed (attempt ${attempt}/6), retrying in $((attempt * 15))s" >&2
    sleep "$((attempt * 15))"
done

docker build --pull=false -f .ci/x86-release.Dockerfile -t kaniop-x86-release-builder .ci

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
