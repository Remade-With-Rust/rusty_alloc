#!/usr/bin/env bash
# Gzipped bytes rusty_alloc adds to a minimal wasm module over the Rust
# default (dlmalloc). Deterministic for one toolchain.
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}"
size() {
  cargo build -q --release --target wasm32-unknown-unknown "$@"
  python -c 'import gzip,sys; print(len(gzip.compress(open(sys.argv[1],"rb").read(),9)))' \
    "$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/wasm_min.wasm"
}
a=$(size) b=$(size --features ra)
echo "dlmalloc $a, rusty_alloc $b, added $((b - a)) bytes gzipped"
