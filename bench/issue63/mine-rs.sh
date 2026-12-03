#!/usr/bin/env bash
# The Rust GlobalAlloc / Allocator workloads (bench/rust-globalalloc), paired:
# previous tree against new tree, whole-program Ir per n steps by Ir(2n)-Ir(n),
# with the program's checksum as the work anchor.  mine-rs.sh <prev> <new> [n]
. /root/.cargo/env
prev=$1; new=$2; n=${3:-20000}
for t in "$prev" "$new"; do
  ( cd "$t" && CARGO_TARGET_DIR=/root/slh/t-rs-$(basename "$t") cargo build --release -q --manifest-path bench/rust-globalalloc/Cargo.toml ) || { echo "BUILD FAILED $t"; exit 1; }
done
ir() { local o; o=$(mktemp); valgrind --tool=callgrind --callgrind-out-file="$o" --cache-sim=no --branch-sim=no "$1" "$2" >/dev/null 2>&1; grep -m1 '^summary:' "$o" | awk '{print $2}'; rm -f "$o"; }
printf "%-12s %14s %14s %12s  %s\n" bin prev new delta checksum
for b in maps trees threads overaligned vec_global vec_direct vec_heap; do
  for t in prev new; do
    tree=${!t}; bin=/root/slh/t-rs-$(basename "$tree")/release/$b
    a=$(ir "$bin" "$n"); c=$(ir "$bin" $((2 * n)))
    eval "v_$t=$((c - a))"; eval "k_$t='$("$bin" "$n" | md5sum | cut -c1-8)'"
  done
  printf "%-12s %14d %14d %+12d  %s\n" $b $v_prev $v_new $((v_new - v_prev)) "$([ "$k_prev" = "$k_new" ] && echo "same $k_new" || echo "DIFFERS $k_prev $k_new")"
done
