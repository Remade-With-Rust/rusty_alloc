#!/bin/bash
# OS-call census on Windows, every scenario in a fresh process, N runs each
# (default 3) so a count that is not exact shows up as a differing line.
# usage: bench/os-census.sh [runs]
set -euo pipefail
cd "$(dirname "$0")/.."
runs=${1:-3}
export RUSTFLAGS="--cfg ra_os_census"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target/os-census}"
cargo build -q --release -p rusty_alloc --example os_census
exe="$CARGO_TARGET_DIR/release/examples/os_census"
for s in startup huge huge-os threads overflow; do
  echo "== $s"
  for _ in $(seq 1 "$runs"); do "$exe" "$s"; done | sort | uniq -c
done
