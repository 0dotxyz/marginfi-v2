#!/usr/bin/env sh
set -eu

ROOT=$(git rev-parse --show-toplevel)
cd "$ROOT"

# Anchor 1.0.2 fixes platform-tools to v1.52, which cannot build the current
# sBPF v3 target. Anchor builds the IDLs separately; build the test binaries
# directly with a compatible, pinned platform-tools release.
TOOLS_VERSION=${SBPF_V3_TOOLS_VERSION:-v1.54}
export CARGO_TARGET_DIR="$ROOT/target/sbf-v3-localnet"
OUT_DIR="$ROOT/target/deploy"
mkdir -p "$OUT_DIR"

for program in mocks test_transfer_hook; do
    cargo build-sbf --manifest-path "programs/$program/Cargo.toml" \
        --arch v3 --tools-version "$TOOLS_VERSION" --sbf-out-dir "$OUT_DIR"
done

cargo build-sbf --manifest-path programs/marginfi/Cargo.toml \
    --arch v3 --tools-version "$TOOLS_VERSION" --sbf-out-dir "$OUT_DIR" \
    -- --no-default-features --features custom-heap
