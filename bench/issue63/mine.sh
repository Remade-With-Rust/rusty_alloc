#!/usr/bin/env bash
# Paired instruction counts, previous tree against new tree, in ONE invocation.
#   mine.sh <prev tree> <new tree> [what...]
# what: opscan op names, and/or the programs  perl sqlite lua python thr  (default: all)
# Prints Ir/op (two-point estimator) for ops, allocator-object self Ir for
# programs with an output hash as the work anchor, and Ir per thread for `thr`.
. /root/.cargo/env
export PERL_HASH_SEED=0 PERL_PERTURB_KEYS=0
prev=$1; new=$2; shift 2
W=/root/slh/mine; mkdir -p $W
lib() { echo /root/slh/t-mine-$(basename "$1")/release/librusty_alloc_override.so; }
for t in "$prev" "$new"; do
  ( cd "$t" && CARGO_TARGET_DIR=/root/slh/t-mine-$(basename "$t") cargo build -q --release -p rusty_alloc-override ) || { echo "BUILD FAILED: $t"; exit 1; }
done
gcc -O2 -o $W/opscan "$new/bench/opscan.c" -lpthread || exit 1
cat > $W/thr.c <<'EOF'
#include <pthread.h>
#include <stdlib.h>
#include <stdio.h>
static void *work(void *a) { void *p[16]; for (int i = 0; i < 16; i++) { p[i] = malloc(100 + 8 * i); ((char *)p[i])[0] = 1; } for (int i = 0; i < 16; i++) free(p[i]); return a; }
int main(int c, char **v) { int n = atoi(v[1]); for (int i = 0; i < n; i++) { pthread_t t; pthread_create(&t, 0, work, 0); pthread_join(t, 0); } printf("%d\n", n); return 0; }
EOF
gcc -O2 -o $W/thr $W/thr.c -lpthread || exit 1
ir() { # lib cmd... -> whole-program Ir
  local e; e=$(mktemp)
  LD_PRELOAD="$1" valgrind --tool=callgrind --callgrind-out-file=/dev/null --cache-sim=no --branch-sim=no "${@:2}" >/dev/null 2>"$e"
  grep -oP 'refs:\s+\K[0-9,]+' "$e" | tr -d ','; rm -f "$e"
}
alloc_ir() { # lib cmd... -> "<allocator self Ir> <md5 of stdout>"
  local cg o; cg=$(mktemp); o=$(mktemp)
  LD_PRELOAD="$1" valgrind --tool=callgrind --callgrind-out-file="$cg" --cache-sim=no --branch-sim=no "${@:2}" >"$o" 2>/dev/null
  local a; a=$(awk -v want="$(basename "$1")" '
    function reg(kind, spec,   id, rest) { if (spec ~ /^\([0-9]+\)/) { id = spec; sub(/^\(/, "", id); sub(/\).*$/, "", id); rest = spec; sub(/^\([0-9]+\)[ ]?/, "", rest); if (rest != "") N[kind "/" id] = rest; return N[kind "/" id] } return spec }
    /^ob=/ { ob = reg("ob", substr($0,4)); next } /^cob=/ { reg("ob", substr($0,5)); next } /^calls=/ { skip = 1; next }
    /^[0-9+*-]/ { if (skip) { skip = 0; next } if (index(ob, want) > 0) a += $2; next } END { print a + 0 }' "$cg")
  echo "$a $(md5sum < "$o" | cut -c1-8)"; rm -f "$cg" "$o"
}
declare -A N=( [small]=200000 [small_touch]=200000 [med]=200000 [big]=100000 [large]=20000 [huge]=2000 [calloc]=200000 [calloc_big]=20000 [batch_lifo]=200000 [batch_fifo]=200000 [calloc_batch]=200000 [new_batch]=200000 [realloc]=100000 [realloc_small]=200000 [aligned]=200000 [aligned_alloc]=200000 [usable]=400000 [mixed]=200000 [xthread]=100000 )
ALL="small med big large huge calloc calloc_batch batch_lifo realloc realloc_small aligned aligned_alloc mixed xthread thr perl sqlite lua python"
what="${*:-$ALL}"
printf "%-14s %14s %14s %12s  %s\n" what prev new delta anchor
for w in $what; do
  case $w in
    perl)   cmd=(perl -e 'my %h; for my $i (1..150000) { $h{"key$i"} = [ $i, "v$i" ]; } my $s=0; while (my ($k,$v)=each %h) { $s += $v->[0] } print "$s\n";') ;;
    sqlite) cmd=(sqlite3 :memory: "CREATE TABLE t(a INTEGER, b TEXT); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<60000) INSERT INTO t SELECT x, hex(x*7919) FROM c; SELECT count(*), sum(a) FROM t;") ;;
    lua)    cmd=(lua5.4 -e "local t={} for i=1,120000 do t[#t+1]=tostring(i)..'x' end local m={} for i=1,60000 do m['k'..i]={i,i*2,tostring(i)} end local s=0 for k,v in pairs(m) do s=s+v[2] end print(#t,s)") ;;
    python) cmd=(python3 -c "d={}
for i in range(60000): d['k%d'%i]=[i,str(i)]
print(len(d), sum(v[0] for v in d.values()))") ;;
    *) cmd=() ;;
  esac
  if [ ${#cmd[@]} -gt 0 ]; then
    read -r a ha <<<"$(alloc_ir "$(lib "$prev")" "${cmd[@]}")"; read -r b hb <<<"$(alloc_ir "$(lib "$new")" "${cmd[@]}")"
    printf "%-14s %14d %14d %+12d  %s %s\n" $w $a $b $((b-a)) $ha $([ "$ha" = "$hb" ] && echo same || echo "OUTPUT DIFFERS $hb")
  elif [ $w = thr ]; then
    for t in prev new; do tree=${!t}; l=$(lib "$tree"); x=$(ir "$l" $W/thr 200); y=$(ir "$l" $W/thr 400); eval "v_$t=$(awk -v a=$x -v b=$y 'BEGIN{printf "%.2f", (b-a)/200}')"; done
    printf "%-14s %14s %14s %12s  per thread\n" thr $v_prev $v_new $(awk -v a=$v_prev -v b=$v_new 'BEGIN{printf "%+.2f", b-a}')
  else
    n=${N[$w]:-100000}
    for t in prev new; do tree=${!t}; l=$(lib "$tree"); x=$(ir "$l" $W/opscan $w $n); y=$(ir "$l" $W/opscan $w $((2*n))); eval "v_$t=$(awk -v a=$x -v b=$y -v n=$n 'BEGIN{printf "%.2f", (b-a)/n}')"; done
    printf "%-14s %14s %14s %12s  per op\n" $w $v_prev $v_new $(awk -v a=$v_prev -v b=$v_new 'BEGIN{printf "%+.2f", b-a}')
  fi
done
