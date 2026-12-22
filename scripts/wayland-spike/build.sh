#!/bin/bash
# Build the Wayland capture spike in Docker and drop the binary beside this
# script. Cargo never runs on the host; the binary does.
#
# Usage: scripts/wayland-spike/build.sh
#
# The crate is not a member of the repository's cargo workspace and nothing
# here touches `make`'s devcontainer: the PipeWire crate needs C headers and
# libclang at build time, and andris's own build must not acquire them.

set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IMAGE="wayland-spike-build:latest"
CACHE="$HERE/.cargo-cache"

mkdir -p "$CACHE/registry" "$CACHE/git" "$HERE/target"

docker build -t "$IMAGE" "$HERE"

# Shared pieces of the docker run invocations. The container runs as the
# invoking user so that everything it writes is owned by them.
base_args=(
    --rm
    -w /work
    -u "$(id -u):$(id -g)"
    -e HOME=/build
)
cache_rw=(
    -v "$CACHE/registry":/build/.cargo/registry
    -v "$CACHE/git":/build/.cargo/git
)
cache_ro=(
    -v "$CACHE/registry":/build/.cargo/registry:ro
    -v "$CACHE/git":/build/.cargo/git:ro
)

# Downloading is the only stage with the network up, and the only one that
# compiles nothing. --locked makes a Cargo.lock that has drifted from
# Cargo.toml an error rather than a silent rewrite; drop it for the one run
# that intends to update the lock.
echo '==> fetching crates'
docker run "${base_args[@]}" "${cache_rw[@]}" -v "$HERE":/work "$IMAGE" cargo fetch --locked

# Everything that compiles runs with no network and a read-only checkout and
# crate cache: a build script runs arbitrary code at compile time, and
# libspa-sys brings bindgen, cc and system-deps with it. Only target/ is
# writable, so treat target/ as exactly as trustworthy as what was compiled.
echo '==> formatting, linting, testing and building'
docker run "${base_args[@]}" "${cache_ro[@]}" --network none \
    -v "$HERE":/work:ro -v "$HERE/target":/work/target "$IMAGE" \
    sh -euc '
        cargo fmt --check
        cargo clippy --offline --all-targets -- -D warnings
        cargo test --offline
        cargo build --offline --release
    '

cp "$HERE/target/release/wayland-spike" "$HERE/wayland-spike"
echo "==> built $HERE/wayland-spike"
