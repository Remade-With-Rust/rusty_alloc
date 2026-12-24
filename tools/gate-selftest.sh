#!/usr/bin/env bash
# Prove the load-bearing tests are not vacuous.
#
# A green test is not evidence until you have seen it go red for the right
# reason. This campaign found FOUR tests that passed under the exact bug they
# existed to catch — a region-shape that could not tell two placement policies
# apart, an arena too large to starve, a threshold below both arms, and an
# assertion that held with no region registered at all. Every one of them looked
# like coverage and was worth nothing.
#
# So: reintroduce each defect, run the test that owns it, and require it to
# FAIL. A mutation that leaves the suite green is a gate that is gone, and this
# script exits non-zero saying so.
#
# Sibling of `tools/semgrep-selftest.sh` (same idea, applied to lint rules) and
# `tools/unsafe-census.sh`. Add an entry here whenever you fix a defect that a
# test now guards; that is the cheapest moment, because the mutation is the diff
# you just reversed.
set -uo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

pass=0
fail=0
declare -a FAILED

# name | file | perl -0pe substitution | cargo test filter | extra RUSTFLAGS
#      | package arguments (default: the core crate)
#
# `GATE_ONLY=<regex>` runs only the cases whose name matches, for working on
# one gate. CI sets nothing and runs them all.
run_case() {
  local name="$1" file="$2" subst="$3" filter="$4" flags="${5:-}" pkg="${6:--p rusty_alloc}"
  if [[ -n "${GATE_ONLY:-}" && ! "$name" =~ $GATE_ONLY ]]; then return; fi
  local backup
  backup="$(mktemp)"
  cp "$file" "$backup"
  # shellcheck disable=SC2064
  trap "cp '$backup' '$file'; rm -f '$backup'" RETURN

  if ! perl -0pi -e "$subst" "$file"; then
    echo "  !! $name: mutation could not be applied (source moved?)"
    FAILED+=("$name (mutation did not apply)")
    fail=$((fail + 1))
    return
  fi
  if cmp -s "$backup" "$file"; then
    echo "  !! $name: mutation matched NOTHING — the anchor has moved"
    FAILED+=("$name (anchor moved)")
    fail=$((fail + 1))
    return
  fi

  local out
  if out="$(RUSTFLAGS="$flags" cargo test $pkg $filter 2>&1)"; then
    echo "  !! $name: VACUOUS — the suite is GREEN with the defect present"
    FAILED+=("$name")
    fail=$((fail + 1))
  else
    # A compile error is not the gate firing; it means the mutation was invalid.
    if grep -qE '^error(\[E[0-9]+\])?: ' <<<"$out" && ! grep -q 'test result: FAILED' <<<"$out"; then
      echo "  !! $name: mutation did not COMPILE — rewrite it so it is a real defect"
      FAILED+=("$name (did not compile)")
      fail=$((fail + 1))
    else
      echo "  ok $name: gate fires"
      pass=$((pass + 1))
    fi
  fi
}

echo "poisoning each load-bearing gate; every one must go red"
echo

# --- P4b: two-ended placement in the fixed-region backend -------------------
# Bottom-up first-fit puts a page-sized block below the first segment boundary
# and costs a whole segment of reach (small-metal §2.10).
run_case "prim::fixed two-ended placement" \
  "crates/rusty_alloc/src/prim/fixed.rs" \
  's/let from_top = align == FIXED_PAGE;/let from_top = false;/' \
  "--lib prim::fixed"

# --- P4d/P4e: collect must reclaim a bin's last all-free page ---------------
run_case "collect reclaims a bin's last page" \
  "crates/rusty_alloc/src/heap.rs" \
  's/if page_all_free\(p\) \{/if page_all_free(p) \&\& !((*q).first == p \&\& (*q).last == p) {/' \
  "--test heaps collect_reclaims"

# --- P4e: the periodic collect must actually be wired ----------------------
run_case "generic_collect fires on its own" \
  "crates/rusty_alloc/src/heap.rs" \
  's/unsafe \{ self\.collect_inner\(false, false\) \};/{}/' \
  "--test heaps generic_collect_fires"

# --- P4e: the generic path must reclaim before reporting OOM ---------------
# Small profile only: the cache starves a heap only where slices are scarce.
run_case "generic path reclaims before null" \
  "crates/rusty_alloc/src/heap.rs" \
  's/unsafe \{ self\.collect_inner\(true, true\) \};/{}/' \
  "--test heaps generic_path_reclaims" \
  "--cfg ra_small_profile"

# --- P3: options 64-bit atomics on a target without them -------------------
# Forwarding the caller's Ordering to 32-bit halves aborts on AcqRel.
run_case "split64 normalises orderings" \
  "crates/rusty_alloc/src/options.rs" \
  's/self\.lo\.load\(Ordering::Acquire\)/self.lo.load(_ord)/' \
  "--lib options::split64"

# --- firmware-code-size lever 1: ONE_THREAD must be FALSE on a hosted target -
# The single-context predicate folds every free to local and every adopt to
# null. If it ever read true where threads exist, a dying thread's segment
# would be abandoned into an `unreachable!` and cross-thread frees would land
# on the wrong heap. The subproc half of this test exits a thread with a live
# block, which is exactly the path the predicate prunes.
run_case "ONE_THREAD is false where threads exist"   "crates/rusty_alloc/src/lib.rs"   's/pub\(crate\) const ONE_THREAD: bool = cfg!\(any\(/pub(crate) const ONE_THREAD: bool = true || cfg!(any(/'   "--test heaps heaps_arenas_subprocs_options"

# --- firmware-what-is-left §1: good_region_size must do the arithmetic ------
# A const fn that returned a plausible number for the reported case but got the
# granule wrong would strand memory on every board that trusted it.
run_case "good_region_size strands nothing" \
  "crates/rusty_alloc/src/prim/fixed.rs" \
  's/\(budget \/ seg\) \* seg\n\}/budget\n}/' \
  "--lib prim::fixed::tests::good_region_size" \
  "--cfg ra_single_threaded --cfg ra_small_profile"

# --- firmware-what-is-left §3: ONE_REGION must be FALSE on a hosted target ----
# It folds arenas, the segment map and the option table to what one region
# needs. On a host with many OS ranges that is wrong. NOT the exclusive-arena
# test: that one skips, honestly, when a reservation fails, so it stayed green
# under this very mutation (found by this script on 2026-09-09). The broad
# heaps test `expect`s its arena reservation and asserts that `options::set`
# round-trips, and both go red.
run_case "ONE_REGION is false where arenas exist"   "crates/rusty_alloc/src/lib.rs"   's/pub\(crate\) const ONE_REGION: bool = FIXED_REGION \&\& /pub(crate) const ONE_REGION: bool = true || FIXED_REGION \&\& /'   "--test heaps heaps_arenas_subprocs_options"

# --- region-alignment-dissolve: the arena layer folds on FIXED_REGION too ---
# Forced true on a host, `segment_of` still resolves (a base of 0 is the
# mask) but every arena entry point is refused, and the same test goes red.
run_case "FIXED_REGION is false where an OS exists"   "crates/rusty_alloc/src/lib.rs"   's/pub\(crate\) const FIXED_REGION: bool = cfg!\(all\(/pub(crate) const FIXED_REGION: bool = true || cfg!(all(/'   "--test heaps heaps_arenas_subprocs_options"

# --- region-alignment-bug §3: init_region must refuse a segment-costing base -
# The refusal is one comparison; remove it and the exact-size-at-the-linker's-
# base probe is accepted and served two thirds of its heap, which is the
# startup panic the Janus firmware reported.
run_case "init_region refuses a misaligned exact region"   "crates/rusty_alloc/src/prim/fixed.rs"   's/if usable_bytes\(base, len\) < usable_bytes\(0, len\) \{/if false {/'   "--lib prim::fixed::tests::a_misaligned_exact_region"   "--cfg ra_single_threaded --cfg ra_small_profile"

# --- esp32-large-alloc-ceiling: a segment-sized request costs TWO segments -
# Drop the header slice from the price and a 64 KiB request looks like it fits
# one segment. That is the arithmetic a firmware sizes its region with, and the
# defect the rusty_zstd report measured as one block served from four segments.
run_case "dedicated_segments prices the header slice"   "crates/rusty_alloc/src/prim/fixed.rs"   's/slice\.checked_add\(size\)/size.checked_add(0)/'   "--lib prim::fixed::tests::dedicated_segments"   "--cfg ra_single_threaded --cfg ra_small_profile"

# --- rust1100-upgrades P2: the `Allocator` impls, clause by clause -----------
# Each is a rule of `core::alloc::Allocator`'s contract that the impls meet by
# a branch a careless edit could drop. The suite that owns them runs every
# check on the standard library's `System` as well, so none of these can be a
# test asserting something the contract does not say.
API="-p rusty_alloc-api --features allocator-api"

# A zero-sized layout is answered with a dangling pointer and never reaches
# the allocator. (The first match is `RustyAlloc::allocate`.)
run_case "Allocator: a zero-sized layout never reaches the allocator" \
  "crates/rusty_alloc_api/src/allocator.rs" \
  's/if layout\.size\(\) == 0 \{/if false {/' \
  "--test allocator_conformance a_zero_sized_block_is_dangling" "" "$API"

# `grow` may be handed a new alignment, which `GlobalAlloc::realloc` cannot
# honour: sent there anyway, an 8-aligned block grown to a 64-byte alignment
# comes back wherever the size class put it.
run_case "Allocator: grow honours a changed alignment" \
  "crates/rusty_alloc_api/src/allocator.rs" \
  's/if old_layout\.align\(\) == new_layout\.align\(\) \{/if true {/' \
  "--test allocator_conformance global_handle::resizing" "" "$API"

# `grow_zeroed` over memory the test dirtied first.
run_case "Allocator: grow_zeroed zeroes the tail" \
  "crates/rusty_alloc_api/src/allocator.rs" \
  's/unsafe \{ zero_tail\(grown, old_layout\.size\(\)\) \};/let _ = grown;/' \
  "--test allocator_conformance global_handle::resizing" "" "$API"

# A heap has to move an over-aligned block through the aligned path; the
# plain one returns whatever alignment the size class has.
run_case "Allocator: a heap keeps an over-aligned block aligned when it moves" \
  "crates/rusty_alloc_api/src/allocator.rs" \
  's/heap_malloc_aligned_at\(self\.hb, new_size, align, 0\)/heap_malloc(self.hb, new_size)/' \
  "--test allocator_conformance heap::resizing" "" "$API"

# `Heap::alloc`'s middle tier: a two-word alignment on a request shorter than
# two words is only met once the request is raised to two words. Written as
# `align <= 8` this was wrong on every 32-bit target until 2.6.0.
run_case "Heap::alloc raises a short two-word-aligned request" \
  "crates/rusty_alloc_api/src/lib.rs" \
  's/heap_malloc_fast\(self\.hb, layout\.size\(\)\.max\(NATURAL_ALIGN\)\)/heap_malloc_fast(self.hb, layout.size())/' \
  "--test allocator_conformance short_blocks_keep_a_large_alignment" "" "$API"

# A debug build keeps the allocator's assertions, so the methods run under a
# guard that aborts on an unwind. Disarmed, the panic reaches the caller.
run_case "Allocator: a debug build aborts where a method would unwind" \
  "crates/rusty_alloc_api/src/allocator.rs" \
  's/panic!\("rusty_alloc: an Allocator method must not unwind; aborting"\);//' \
  "--lib allocator::tests" "" "$API"

# --- the heap route's reallocation allocates from ITS heap -------------------
# `heap_realloc_fast` exists because the global realloc takes a moved block
# from the thread's own heap. Both of its moving arms, pointed back at the
# thread's heap, must be caught: a block that left a destroyable heap that
# way would survive the heap's teardown.
run_case "heap realloc: an out-of-line move allocates from the named heap" \
  "crates/rusty_alloc/src/alloc.rs" \
  's/let np = unsafe \{ heap_malloc_impl::<false>\(hb, newsize\) \};/let np = malloc_impl::<false, false>(newsize);/' \
  "--test allocator_conformance a_block_that_moves_stays_in_its_heap" "" "$API"

run_case "heap realloc: the leaf move allocates from the named heap" \
  "crates/rusty_alloc/src/alloc.rs" \
  's/if newsize <= SMALL_SIZE_MAX \{\n            let h = \(\*hb\)\.heap\.get\(\);\n            let np = crate::page::page_pop/if newsize <= SMALL_SIZE_MAX {\n            let h = (*init::heap_box_fast()).heap.get();\n            let np = crate::page::page_pop/' \
  "--test allocator_conformance a_block_that_moves_stays_in_its_heap" "" "$API"

# --- a heap that can be destroyed never adopts an abandoned segment ----------
# `heap_destroy` releases every segment the heap owns; an adopted one holds a
# dead thread's live blocks. Both places a heap adopts carry the check, and
# each is its own gate. (`--test-threads=1`: the tests share one abandoned
# list, and the control test would take the orphans first.)
run_case "a destroyable heap does not adopt when it needs a span" \
  "crates/rusty_alloc/src/heap.rs" \
  's/let adopt_budget = if self\.no_reclaim \{ 0 \} else \{ MAX_ADOPT \};/let adopt_budget = MAX_ADOPT;/' \
  "--test destroy_no_adopt -- --test-threads=1"

run_case "a destroyable heap does not adopt in a collect" \
  "crates/rusty_alloc/src/heap.rs" \
  's/if reclaim && !self\.no_reclaim \{/if reclaim {/' \
  "--test destroy_no_adopt -- --test-threads=1"

# --- what a segment commits, and when it gives memory back (issue 63) --------
# Taking part of a purged free span commits the part taken; the remainder must
# go on saying it is purged, or it is handed out unbacked later.
run_case "the remainder of a purged span stays purged" \
  "crates/rusty_alloc/src/segment.rs" \
  's/\(\*rest\)\.purged = was_purged;/(*rest).purged = false;/' \
  "--lib commit_footprint_tests::taking_part_of_a_purged_span_commits_only_what_is_taken"

# A resident span that merges with a purged neighbour is flagged for re-commit
# and must still be purged when its delay runs out.
run_case "a resident span merged with a purged one is still a purge candidate" \
  "crates/rusty_alloc/src/segment.rs" \
  's/if \(!\(\*s\)\.purged \|\| \(\*s\)\.partly\) && len >= PURGE_MIN_SLICES \{(\n\s*\/\/ Milliseconds)/if !(*s).purged && len >= PURGE_MIN_SLICES {$1/' \
  "--lib commit_footprint_tests::a_resident_span_merged_with_a_purged_one_is_purged_later"

# A due purge runs when the heap next carves a span, not only on another large
# free in the same segment; and only on what it has seen free for a delay.
run_case "a heap purges what it has seen free for a delay when it carves a span" \
  "crates/rusty_alloc/src/heap.rs" \
  's/if self\.purge_next != 0 \{\n                self\.purge_tick\(\);\n            \}//' \
  "--lib commit_footprint_tests::a_heap_purges_what_it_has_seen_free_for_a_delay"

run_case "a heap does not purge what it first sees free" \
  "crates/rusty_alloc/src/heap.rs" \
  's/self\.stats\.purges \+= segment::purge_aged\(s, now, since\) as u64;/self.stats.purges += segment::purge_aged(s, now, 0) as u64;/' \
  "--lib commit_footprint_tests::a_loop_that_pauses_and_reuses_purges_nothing"

# A large block grows where it is when the cursor or a free span follows it,
# and only at the hands of the thread that owns its segment.
run_case "realloc grows a large block in place"   "crates/rusty_alloc/src/alloc.rs"   's/&& crate::segment::span_grow\(seg, pg, newsize\)/\&\& false/'   "--lib commit_footprint_tests::realloc_grows_a_large_block_where_it_is"

run_case "only the owning thread grows a large block in place"   "crates/rusty_alloc/src/alloc.rs"   's/&& \(\*seg\)\.thread_id\.load\(Ordering::Relaxed\) == init::thread_id\(\)
\s*&& crate::segment::span_grow/\&\& crate::segment::span_grow/'   "--lib commit_footprint_tests::realloc_from_another_thread_moves_a_large_block"

# --- the optimization round after issue 63 ----------------------------------
# An abandoned segment's free spans are purged unconditionally (the gate read
# the wrong option index from 0.3.0 to 2.6.1, and never ran by default).
run_case "an abandoned segment has its free spans purged" \
  "crates/rusty_alloc/src/init.rs" \
  's/    unsafe \{ crate::segment::purge_free_spans\(seg\) \};/    if crate::options::is_enabled(30) {\n        unsafe { crate::segment::purge_free_spans(seg) };\n    }/' \
  "--test abandon_purge"

# A span purged by a decommit reads as zero; one that merges a written span
# from the right into it must not.
run_case "a written span merged into a zero one is not zero" \
  "crates/rusty_alloc/src/segment.rs" \
  's/                \(\*lstart\)\.free_is_zero = false;\n//' \
  "--lib commit_footprint_tests::a_decommitted_span_is_reported_zero_and_is"

# The realloc leaf's 65..=128-byte arm copies the whole block.
run_case "the realloc leaf's 128-byte arm keeps every byte" \
  "crates/rusty_alloc/src/alloc.rs" \
  's/core::ptr::copy_nonoverlapping\(p\.add\(copy - 64\), np\.add\(copy - 64\), 64\);\n                \} else \{\n                    copy_small\(p, np, copy\);\n                \}\n                stat_realloc\(false\);\n                return free_moved\(p, pg, np\);\n            \}\n        \}\n        if ONE_ORDER/core::ptr::copy_nonoverlapping(p.add(copy - 65), np.add(copy - 65), 64);\n                } else {\n                    copy_small(p, np, copy);\n                }\n                stat_realloc(false);\n                return free_moved(p, pg, np);\n            }\n        }\n        if ONE_ORDER/' \
  "--release --test alloc_core realloc_keeps_every_byte"

# A medium miss that finds the collect countdown at zero must run the
# heartbeat. Serving the block without it left the swap refused for good, so
# the short path switched itself off after 10,000 trips.
run_case "a medium miss at a zero countdown runs the heartbeat" \
  "crates/rusty_alloc/src/heap.rs" \
  's/        if self\.generic_countdown == 0 \{\n            self\.heartbeat\(\);\n            return self\.malloc_generic_once\(size\);\n        \}\n        self\.stats\.generic/        self.stats.generic/' \
  "--release --test medium a_medium_loop_stays_off_the_generic_path"

# The aligned path tests the block's own address, on the pop and on the swap.
run_case "an aligned pop checks the block's address" \
  "crates/rusty_alloc/src/alloc.rs" \
  's/if b\.addr\(\) & mask == 0 \{/if b.addr() | mask != 0 {/' \
  "--release --test aligned_and_move"
run_case "an aligned swap checks the block's address" \
  "crates/rusty_alloc/src/alloc.rs" \
  's/else if \(\*p\)\.local_free\.addr\(\) & mask == 0/else if (*p).local_free.addr() | mask != 0/' \
  "--release --test aligned_and_move"

# The moving realloc frees the block it moved out of, not the one it returns.
run_case "the moving realloc frees the old block" \
  "crates/rusty_alloc/src/alloc.rs" \
  's/(unsafe fn free_moved\(.*?page_link_local\(pg, )p\.cast/$1np.cast/s' \
  "--release --test aligned_and_move"

echo
if ((fail > 0)); then
  echo "GATE SELFTEST FAILED: $fail of $((pass + fail)) gates did not fire."
  for f in "${FAILED[@]}"; do echo "  - $f"; done
  echo
  echo "A gate that stays green with its defect reintroduced is not protecting"
  echo "anything. Either the test needs to be able to fail, or the mutation no"
  echo "longer describes the defect and this script needs updating."
  exit 1
fi
echo "GATE SELFTEST OK: all $pass gates fire."
