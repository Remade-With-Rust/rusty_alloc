#!/usr/bin/env bash
# Instructions per operation, base tree vs new tree (LD_PRELOAD override), two-point estimator.
# usage: ir-ab.sh <base tree> <new tree>
. /root/.cargo/env
base=$1; new=$2
gcc -O2 -o /root/slh/i63-opscan "$new/bench/opscan.c" || exit 1
for t in base new; do
  tree=${!t}
  ( cd "$tree" && CARGO_TARGET_DIR=/root/slh/t-i63-ir-$t cargo build -q --release -p rusty_alloc-override ) || exit 1
done
ir() { # lib op iters
  local out; out=$(mktemp)
  LD_PRELOAD="$1" valgrind --tool=callgrind --callgrind-out-file="$out" --cache-sim=no --branch-sim=no /root/slh/i63-opscan "$2" "$3" >/dev/null 2>&1
  grep -m1 '^summary:' "$out" | awk '{print $2}'; rm -f "$out"
}
printf "%-12s %12s %12s %10s\n" op base new delta
for spec in small:200000 med:200000 big:100000 large:20000 huge:2000 calloc:200000 batch_lifo:200000 batch_fifo:200000 realloc:100000 aligned:200000 mixed:200000; do
  op=${spec%:*}; n=${spec#*:}
  for t in base new; do
    lib=/root/slh/t-i63-ir-$t/release/librusty_alloc_override.so
    a=$(ir $lib $op $n); b=$(ir $lib $op $((2*n)))
    eval "v_$t=$(awk -v a=$a -v b=$b -v n=$n 'BEGIN{printf "%.2f", (b-a)/n}')"
  done
  printf "%-12s %12s %12s %10s\n" $op $v_base $v_new $(awk -v a=$v_base -v b=$v_new 'BEGIN{printf "%+.2f", b-a}')
done
