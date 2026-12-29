#!/usr/bin/env bash
set -e

ROOT=$(git rev-parse --show-toplevel)
cd $ROOT

cd $ROOT/programs/marginfi/fuzz
cmd="cargo +nightly fuzz run lend --strip-dead-code --no-cfg-fuzzing -- -max_total_time=300 -verbosity=0 -close_fd_mask=1"
echo "Running: $cmd"
eval "$cmd"
