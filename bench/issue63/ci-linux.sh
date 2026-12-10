#!/usr/bin/env bash
# Local mirror of the Linux CI jobs. usage: ci-linux.sh <tree> <tag>
. /root/.cargo/env
tree=$1; tag=$2
cd "$tree" || exit 2
T=/root/slh/t-$tag
ok=0; bad=0
step() { # name, target-dir suffix, env..., -- cmd
  local name=$1 td=$2; shift 2
  local envs=()
  while [ "$1" != "--" ]; do envs+=("$1"); shift; done; shift
  if env CARGO_TARGET_DIR=$T$td "${envs[@]}" "$@" > /root/slh/last.$tag.log 2>&1; then
    echo "PASS $name"; ok=$((ok+1))
  else
    echo "FAIL $name"; tail -25 /root/slh/last.$tag.log; bad=$((bad+1))
  fi
}
step "clippy all features" "" -- cargo clippy --workspace --all-targets --all-features -- -D warnings
step "clippy default" "" -- cargo clippy --workspace --all-targets -- -D warnings
for f in secure linkcheck blockmap debug_checks; do
  step "clippy --features $f" "" -- cargo clippy -p rusty_alloc --all-targets --features $f -- -D warnings
done
step "test all features" "" -- cargo test --workspace --all-features
step "test default" "" -- cargo test --workspace
step "test release api" "" -- cargo test --release -p rusty_alloc-api --features allocator-api
step "test release core lib" "" -- cargo test --release -p rusty_alloc --lib
step "test release destroy_no_adopt" "" -- cargo test --release -p rusty_alloc --test destroy_no_adopt
for g in "" "--cfg ra_small_profile"; do
  step "shared light heap test [$g]" "-slh" "RUSTFLAGS=--cfg ra_shared_light_heap $g" -- cargo test -p rusty_alloc -p rusty_alloc-api
  step "shared light heap clippy [$g]" "-slh" "RUSTFLAGS=--cfg ra_shared_light_heap $g" -- cargo clippy -p rusty_alloc --all-targets -- -D warnings
done
step "small profile test" "-small" "RUSTFLAGS=--cfg ra_small_profile" -- cargo test -p rusty_alloc
step "small profile clippy" "-small" "RUSTFLAGS=--cfg ra_small_profile" -- cargo clippy -p rusty_alloc --all-targets -- -D warnings
S3="RUSTFLAGS=--cfg ra_small_profile --cfg ra_single_threaded --cfg ra_aligned_region"
step "small+single+aligned fixed" "-sar" "$S3" -- cargo test -p rusty_alloc --lib prim::fixed
step "small+single+aligned region" "-sar" "$S3" -- cargo test -p rusty_alloc --test region
step "small+single+aligned clippy" "-sar" "$S3" -- cargo clippy -p rusty_alloc --all-targets -- -D warnings
S4='RUSTFLAGS=--cfg ra_small_profile --cfg ra_segment_size="256k"'
step "small 256k test" "-256" "$S4" -- cargo test -p rusty_alloc
step "small 256k clippy" "-256" "$S4" -- cargo clippy -p rusty_alloc --all-targets -- -D warnings
step "no_std clippy" "-nostd" "RUSTFLAGS=--cfg ra_single_threaded" -- cargo clippy -p rusty_alloc --no-default-features -- -D warnings
step "single-threaded fixed" "-nostd" "RUSTFLAGS=--cfg ra_single_threaded" -- cargo test -p rusty_alloc --lib prim::fixed
for target in riscv32imac-unknown-none-elf riscv32imafc-unknown-none-elf; do
  for g in "" "--cfg ra_small_profile"; do
    step "bare metal $target [$g]" "-rv" "RUSTFLAGS=--cfg ra_single_threaded $g" -- cargo build -p rusty_alloc --no-default-features --target $target
  done
done
step "api riscv" "-rv" "RUSTFLAGS=--cfg ra_small_profile --cfg ra_single_threaded" -- cargo build -p rusty_alloc-api --no-default-features --features allocator-api --target riscv32imac-unknown-none-elf
step "check windows target" "-win" -- cargo check --workspace --target x86_64-pc-windows-msvc
step "check wasm" "-wasm" -- cargo check -p rusty_alloc --target wasm32-unknown-unknown
step "build wasm release" "-wasm" -- cargo build -p rusty_alloc-wasm --target wasm32-unknown-unknown --release
step "msrv 1.88" "-msrv" -- cargo +1.88.0 check --locked -p rusty_alloc -p rusty_alloc-api
step "msrv 1.88 wasm" "-msrv" -- cargo +1.88.0 check --locked -p rusty_alloc --target wasm32-unknown-unknown
step "unsafe census" "" -- bash tools/unsafe-census.sh
step "no-unwind scan" "" -- bash tools/no-unwind-scan.sh
( cd "$tree" && mkdir -p target && rm -f target/wasm32-unknown-unknown 2>/dev/null; ln -sfn $T-wasm/wasm32-unknown-unknown target/wasm32-unknown-unknown )
step "wasm size" "" -- env -u CARGO_TARGET_DIR bash tools/wasm-size.sh
step "gate selftest" "" -- bash tools/gate-selftest.sh
echo "LOCAL CI: $ok passed, $bad failed"
