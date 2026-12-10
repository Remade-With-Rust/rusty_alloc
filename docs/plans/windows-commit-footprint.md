# Windows commit footprint (issue #63)

Status: diagnosed and built 2026-12-02 (see Outcome); not merged.
Branch `fix/commit-footprint`, worktree `E:/coding/rusty_alloc-i63`. Kit: `bench/issue63/`.

## The report

fast-decomp (`b64727a`, Rust 1.100, release profile) with `rusty_alloc-api` 2.6.0 as the
global allocator is faster than the Windows heap and commits far more memory.
Reproduced here, same binaries and corpus as the issue:

| case | Windows heap commit | 2.6.0 commit | Windows heap working set | 2.6.0 working set |
|---|---:|---:|---:|---:|
| ninja, 1 thread | 17.7 MiB | 34.1 MiB | 29.9 MiB | 34.1 MiB |
| ninja, 6 threads | 34.0 MiB | 90.6 MiB | 44.1 MiB | 52.7 MiB |
| OpenTTD, 6 threads | 355 MiB | 490 MiB | 359 MiB | 440 MiB |

Work parity: `output_bytes` is identical in every run (5,736,577 and 178,016,411), and a
counting wrapper under both allocators sees the same 121,896 calls and the same peak of
requested bytes on ninja (14.35 MiB on one thread).

The gap is real. Most of it is commit charge for memory that is never touched, which
Windows counts and Linux (default overcommit) does not. This is a Windows problem first.

## Decomposition (ninja, reconciled to the byte)

Instrument: a `GlobalAlloc` wrapper in fast-decomp that counts requested bytes and walks
the address space with `VirtualQuery`, plus a temporary span/extend trace inside the
allocator. The walk finds exactly one 1 GiB arena with 32.00 MiB committed on one thread.

| line | 1 thread | 6 threads | class |
|---|---:|---:|---|
| spans holding large blocks (over 64 KiB) | 8.81 | 10.94 | data |
| medium pages (512 KiB), carved into blocks | 6.27 | 16.77 | data + block slack |
| medium pages, committed and never touched | **6.23** | **23.23** | granularity |
| small pages (64 KiB), carved into blocks | 4.47 | 10.77 | data + block slack |
| small pages, committed and never touched | **2.09** | **7.17** | granularity |
| committed ahead of the carve frontier | **3.75** | **14.31** | policy |
| free spans under the frontier | 0.25 | 0.38 | policy |
| segment headers | 0.13 | 0.44 | structure |
| **sum = committed in the arena** | **32.00** | **84.01** | |

The address-space walk reads 32.00 and 84.95 MiB (six-thread runs differ by a segment).
Segments: 2 on one thread (main plus one worker), 7 on six.

Never-touched commit is 12.1 of 32 MiB on one thread and 44.7 of 84 MiB on six.

OpenTTD, six threads, is less exact (purges move commit under the frontier and huge
segments were not traced): 129 medium pages with 33.5 MiB never touched, 910 small pages
with 4.7 MiB never touched, and 69 MiB of free spans under the frontier at the span peak.
At exit the process still has 314 MiB committed with 1.4 MiB live; the Windows heap has 11.

## Levers, ranked

1. **Commit step (policy). Measured.** `COMMIT_STEP_MAX_SLICES` commits up to 4 MiB past
   what a carve needs, per segment, and a thread's segment is rarely full. With the step at
   256 KiB: ninja 36.2 -> 32.5 MiB (the 3.75 predicted), ninja six threads 88.6-96.6 ->
   75.5-77.7, OpenTTD 493-496 -> 481. No time change visible in two runs per arm; that is
   not a timing result. Cost is more `VirtualAlloc` calls; count them before choosing a step.
2. **Freed spans that stay committed (policy). Measured as a knob, not as a fix.**
   `purge_delay=0` on OpenTTD: commit 490 -> 436 MiB, working set 440 -> 382, same time in
   single runs. `purge_delay=1`: 458. The default 10 ms delay is only acted on when the same
   segment frees another span or a collect runs, so a span freed last stays resident. The
   fix is to make the delay fire (a deadline another path checks), not to ship delay 0,
   which has a known 300x pathology on a free/re-allocate loop.
3. **Commit a page as it fills (granularity). Arithmetic, not yet measured.** A page's
   whole span is committed when carved; blocks are linked in 4 KiB steps. Committing with
   the extend instead removes up to the never-touched lines above: 8.3, 30.4 and 38 MiB,
   less rounding to the commit step chosen. Medium pages are the bulk and the easy half
   (512 KiB page, 64 KiB steps: at most 8 commits a page). This changes the invariant that
   everything under `commit_end` is backed unless flagged `purged`, which is the invariant
   behind the two access-violation bugs of October. It needs its own gates.
4. **Retention at exit and at idle (policy).** Not a peak cost. Matters for a long-running
   process: 314 MiB held for 1.4 MiB live.

Projection, not measurement: levers 1 to 3 together put OpenTTD near 385 MiB against 355,
and ninja on one thread near 20 MiB against 17.7.

## What does not close

After the levers, carved blocks still exceed requested bytes (ninja: 10.7 MiB carved in
small and medium pages for about 6.4 MiB requested there). That is size-class rounding and
free blocks inside live pages, per thread heap. It is the price of the free-list design
and of the speed result, and it is also the remaining working-set gap. Expect to land
within about 10 to 20 % of the Windows heap on commit, not under it.

## Dead hypotheses

- Arena reservation: the 1 GiB arena is reserved, not committed. Changing `arena_reserve`
  or `disallow_arena_alloc` moves nothing.
- Span-level fragmentation on ninja: frontier 28.25 MiB against 27.88 MiB of live spans.
- `generic_collect` cadence: no effect on the peak.
- The 1,078 MiB in the original post was 2.2.6. It does not reproduce on 2.6.0.

## Outcome (2026-12-02, two passes)

Built on `fix/commit-footprint`. Same binaries, corpus and harness as the
report; `timing.py` interleaves the Windows heap, 2.6.0, this branch and the
Windows heap again, pinned, 7 / 7 / 5 rounds; Godot is three interleaved
rounds of `multi.py`.

| case | Windows heap | 2.6.0 | this branch | ratio to the heap, before -> now |
|---|---:|---:|---:|---|
| ninja, 1 thread, commit | 17.6 MiB | 34.0 | 22.0 | 1.93 -> 1.25 |
| ninja, 6 threads, commit | 32.3 MiB | 90.6 | 43.7 | 2.80 -> 1.35 |
| OpenTTD, 6 threads, commit | 364 MiB | 495 | 410 | 1.36 -> 1.13 |
| Godot, 6 threads, commit | 1,024 MiB | 1,488 | 1,125 | 1.45 -> 1.10 |
| OpenTTD, working set | 368 MiB | 437 | 412 | 1.19 -> 1.12 |
| Godot, working set | 1,045 MiB | 1,416 | 1,136 | 1.35 -> 1.09 |

Time, paired ratio to the Windows heap in the same round (below 1 is faster):

| case | 2.6.0 | this branch | noise arm (heap again) |
|---|---:|---:|---:|
| ninja, 1 thread | 0.964 (6/7) | 0.986 (5/7) | 0.993 |
| ninja, 6 threads | 0.926 (7/7) | 0.948 (5/7) | 1.000 |
| OpenTTD, 6 threads | 0.946 (5/5) | 0.963 (5/5) | 0.994 |

This branch reads about two points slower than 2.6.0 in each row, which is
twice the noise arm's spread: likely real, small, and not resolved further
here. It is faster than the Windows heap in every OpenTTD round.

Five synthetic shapes (`E:/coding/fd-i63/microbench`, medians of five):

| shape | Windows heap | 2.6.0 | this branch |
|---|---|---|---|
| 8 M small blocks kept | 0.89 s, 570 MiB | 0.24 s, 435 MiB | 0.24 s, 431 MiB |
| 64 threads, every class once | 66 MiB | 518 MiB | 134 MiB |
| 50 MiB allocated and freed, 40 rounds | 1.85 s | 0.46 s | 0.47 s |
| the same with a 25 ms pause a round | 3.10 s | 1.62 s | 1.70 s |
| a 3 MB buffer grown by doubling, 300 times | 1.70 s | 1.02 s | 1.05 s |

What landed:

1. Commit step 256 KiB on Windows (`COMMIT_STEP_MAX_SLICES`).
2. One purge trigger besides the two that existed: `Heap::purge_tick`, run
   when the heap carves a span. It looks at most once a delay and purges only
   spans already free at its last look (`segment::purge_aged`). A first cut
   purged everything due at the first carve after a pause, and at every
   commit: the pause-and-reuse shape above ran 2.43 s against 1.62. The
   observation rule brought it back and kept the peaks (OpenTTD 393 against
   398, Godot 1,134 against 1,138, medians of interleaved runs).
3. Medium pages commit as they fill; the first small page of a class commits
   16, 32, then 64 KiB (`PAGE_LAZY_COMMIT`, `Page::lazy_end` in 16 KiB units,
   `segment::page_commit_to`, `Heap::bins_seen`). A short page carves one
   slice or unit of blocks a trip, so a page's first trip never commits.
4. A large block commits to its last OS page and reports that as its size
   (`segment::span_alloc_first`); the one-span large cache checks it.
5. A huge block has the arena commit what it reaches
   (`arena::chunk_alloc_n_part`), or gives back its tail when the chunks came
   committed; `Segment::huge_trim` lets the free commit only that tail back.
   Committing the whole range again was charged in full while the call ran:
   a freed 61 MiB block took the peak from 66 to 127 MiB.
6. Purge candidates from two slices up (`PURGE_MIN_SLICES`), was eight.
7. Found on the way and fixed:
   - Taking part of a purged free span re-committed the whole span.
   - A resident span merged with a purged neighbour was flagged purged and
     skipped by every later purge. New flag `Page::partly`. At exit OpenTTD
     held 314 MiB committed with 1.4 MiB live; it now holds 86.
   - `Heap::visit_blocks` reported a huge block at the wrong address.

Gates: `segment::commit_footprint_tests` (16 tests) and an addition to
`tests/heaps.rs`. Twenty-five mutations of the new rules were each caught by
at least one test (`bench/issue63/poison.py`); five are permanent in
`tools/gate-selftest.sh`. (After the third pass: 23 tests, 34 mutations,
seven gates; the fourth pass landed nothing.)

What is left of the gap:

- Commit now sits at or below the working set on the large programs, so
  what remains there is touched memory: size-class rounding and free blocks
  inside live pages, per thread. OpenTTD 1.12 and Godot 1.09 by working set.
- ninja (1.25, 1.35) is the per-thread floor: 6 threads times a first page
  for each class touched, in 16 KiB units, plus one slice a medium class.
- Small pages after a class's first still commit whole; a segment still
  commits 256 KiB ahead.
- Linux gets the purge changes and the partial re-commit only. Its
  footprint and wall clock under them were not measured.

## Third pass (2026-12-02): where the rest is, and what it took

A fresh trace of the built tree (`trace_on.py`, `tr3.py`: span, extend and OS
commit events, decomposed at the moment of peak commit) instead of guessing.

OpenTTD, six threads, at its peak (403 MiB committed):

| line | committed | carved into blocks |
|---|---:|---:|
| small pages (973) | 60.0 | 56.3 |
| medium pages (89) | 28.0 | 25.3 |
| large blocks (114) | 128.9 | 128.9 |
| huge blocks (2) | 61.8 | 61.8 |
| **free spans, still committed** | **122.8** | |
| headers, ahead of the cursor | 1.5 | |

Of the free spans, 117 MiB was in runs of half a megabyte and more, while an
8 MiB block was being committed fresh. They are not the committing thread's:
they belong to the other five heaps, freed inside the purge delay.

What that led to:

- **Large blocks grow in place** (`segment::span_grow`, called from
  `realloc`): into the bump cursor, into the front of a free span that
  follows, or inside a short block's own last slice. By bytes of large span
  freed on OpenTTD, the cursor followed 12 %, a free span at least as long
  23 %, a shorter free span 24 % (`adj.py`). No fresh span, no copy, no old
  span left behind. The growth shape runs 0.97 s -> 0.87 s; Godot's peak fell
  about 23 MiB in the runs that isolated it; OpenTTD's did not move.
- **The purge delay is the remaining lever, and it is a trade.** OpenTTD's
  peak by `purge_delay`: 10 ms (default) 401 to 414 MiB, 1 ms 368 to 377,
  0 ms 366 to 376; the Windows heap is 358 to 364. The same settings on a
  loop that allocates and frees 50 MiB of small blocks back to back: 0.52 s
  at 10 ms, 0.83 at 3, 1.21 at 1, 1.83 at 0. The default stays 10 ms.
  `RUSTY_ALLOC_PURGE_DELAY` is the knob for a program that would rather have
  the memory.

Final numbers, same harness (the machine was busier in this round: the noise
arm reads 1.08, 1.05 and 0.98, so the ninja time rows say nothing):

| case | Windows heap | 2.6.0 | this branch | ratio to the heap, before -> now |
|---|---:|---:|---:|---|
| ninja, 1 thread, commit | 17.6 MiB | 34.0 | 21.9 | 1.93 -> 1.24 |
| ninja, 6 threads, commit | 33.4 MiB | 86.6 | 42.7 | 2.59 -> 1.28 |
| OpenTTD, 6 threads, commit | 358 MiB | 485 | 403 | 1.35 -> 1.13 |
| Godot, 6 threads, commit | 1,073 MiB | 1,458 | 1,096 | 1.36 -> 1.02 |

OpenTTD's time, paired to the Windows heap: 2.6.0 0.925, this branch 0.945,
both faster in 5 of 5 rounds.

Dead in this pass, with how each died:

- **Giving back a heap's own free spans when it must commit a long span**
  (largest first, as much as it takes). OpenTTD 396 against 397, Godot no
  better: the free memory at the peak is in other heaps. Removed.
- **Carving fewer blocks ahead a trip** (no doubling, or half). ninja 43.6,
  43.6 and 43.3 MiB; one thread 21.9 in all three. The gap between carved and
  requested bytes in small and medium pages is not carve-ahead: it is blocks
  freed inside live pages and each class's own peak. Not changed.
- **A shorter default delay**: see the trade above.

What is left on ninja (1.24, 1.28) is that last line: 13.0 MiB of small pages
and 16.5 of medium for 5.8 and 8.8 MiB requested at the peak, six heaps each
with a page for every class it touched.

The wasm module grew 650 bytes gzipped (21,432 -> 22,082, 3 %), most of it
in-place growth, which serves wasm too; the size baseline was updated
deliberately.

## Fourth pass (2026-12-02): the purge delay's memory, without its price

A shorter `purge_delay` closes OpenTTD's gap and makes a free-and-reallocate
loop 1.6 to 3.5 times slower, which is not acceptable. Five other routes to
the same memory were prototyped and measured against the peaks AND against
the reuse shapes (`E:/coding/fd-i63/microbench`: small-block churn with and
without a pause, a buffer grown by doubling, three large buffers a round on
one thread and on six, six threads growing buffers, 8 M small blocks, 64
threads touching every class). **None was landed.** The tree is the third
pass's.

The instrument that decided it is a count, not a clock: page faults of the
whole run (`faults.py`). On a machine at 70 to 100 % CPU the timings moved by
tens of per cent between rounds; the fault count of a shape is the same to a
few units run after run when the machine is free, and it is exactly the cost
at issue (a purge that is taken back is a re-commit and a fault a page).

| route | OpenTTD peak | faults on the reuse shapes | verdict |
|---|---|---|---|
| pressure: a fresh commit of 1 MiB or more makes every other heap purge at its next span event | 390 -> 387 MiB | not counted; times unchanged | too weak |
| a freed large span of 1 MiB or more, not cached, is purged at once | 390 -> 373 | three large buffers a round 0.26 s -> 1.85 s; six threads 0.58 -> 3.46; small churn 0.42 -> 1.42 | rejected |
| blocks of 1 MiB and up in an arena chunk of their own, the committed prefix tracked and reused across threads | 389 -> 379 (ws 388 -> 371); Godot commit unchanged | times at parity, but six threads of mixed large sizes commit 136 to 154 MiB for 123 | set aside: `route3-big-blocks-in-chunks.patch` |
| each segment learns whether its purged memory is taken back (ratio of slices purged to slices taken back) | 405 -> 390, 397 -> 389, 404 -> 389, 408 -> 387 | small churn 17,700 -> 23,000 to 40,000 | rejected |
| the same with stricter evidence: only spans a heap look found idle count | 408 -> 403 | small churn 17,700 -> 17,700 to 23,000 | no gain |
| the same as a ledger: purge at once only on credit earned by idle spans, spent by each purge, doubled back if it stays unused, charged double if taken back | 408 -> 413 (no gain); with aged-out spans earning too: churn 30,000 to 36,000 | | no gain, or the cost back |
| purge at once only the span a large block leaves when `realloc` has to move it | 406 -> 405 | identical | no gain: growth in place already removed those spans |

What the learning routes showed is the shape of the problem. A segment's
history does not say which of its spans is coming back: a loop that reuses
most of what it frees still has a few megabytes that sit idle, those earn
the right to purge at once, and the right is spent on the spans that ARE
coming back. Evidence strict enough never to be wrong is too rare to move
the peak. So at the default delay the remaining gap on OpenTTD (about 8 %,
30 MiB) is what a 10 ms reuse cache holds across six heaps, and every way of
giving it back sooner is paid for by some program that wanted it back.
`RUSTY_ALLOC_PURGE_DELAY` remains the knob for a program that knows it does
not.

The third pass's tree on the same counter, against 2.6.0 (minimum / median
of five runs each):

| shape | 2.6.0 | this branch |
|---|---:|---:|
| small-block churn | 17,674 / 17,678 | 17,669 / 17,760 |
| the same with a 25 ms pause | 110,448 / 110,457 | 110,669 / 112,657 |
| three large buffers a round | 6,400 / 6,404 | 6,408 / 6,410 |
| the same on six threads | 32,173 / 32,175 | 32,178 / 32,181 |
| six threads growing buffers | 238,461 / 266,258 | 26,611 / 26,613 |
| a buffer grown by doubling | 3,215 / 3,218 | 2,977 / 2,979 |

Final numbers for the tree as it stands (the machine at about 37 % CPU):

| case | Windows heap | 2.6.0 | this branch | ratio to the heap, before -> now |
|---|---:|---:|---:|---|
| ninja, 1 thread, commit | 17.6 MiB | 34.0 | 21.9 | 1.93 -> 1.24 |
| ninja, 6 threads, commit | 33.4 MiB | 90.6 | 43.0 | 2.71 -> 1.29 |
| OpenTTD, 6 threads, commit | 361 MiB | 493 | 405 | 1.36 -> 1.12 |
| Godot, 6 threads, commit | 1,024 MiB | 1,435 | 1,097 | 1.40 -> 1.07 |

| time, paired to the Windows heap | 2.6.0 | this branch | noise arm |
|---|---:|---:|---:|
| ninja, 1 thread | 1.011 (3/7) | 0.986 (4/7) | 0.997 |
| ninja, 6 threads | 0.968 (7/7) | 0.986 (4/7) | 0.996 |
| OpenTTD, 6 threads | 0.966 (4/5) | 0.950 (5/5) | 0.994 |

## Checks run on the final tree (2026-12-02)

- Windows: workspace in debug (218 tests), `--all-features` (263), the core
  and API crates in release (243), `debug_checks` and `secure` (192 each);
  fmt and clippy. `--features secure` failed once in 23 runs across the
  passes, not reproduced and not identified (that run's log was not kept).
- Linux (WSL), the CI jobs locally (`bench/issue63/ci-linux.sh`): every clippy
  configuration, tests in debug and release, shared-light-heap and the three
  small-profile geometries, bare-metal riscv, wasm, Rust 1.88, the unsafe
  census (1223 -> 1278, recorded in `UNSAFE.md`), the no-unwind scan, the wasm
  size ratchet (baseline raised, see above) and the whole gate self-test
  (27 gates).
- miri on the core crate's unit tests: 69 passed, 0 failed, 14 ignored.
- Linux instructions per operation, base against this tree (`ir-ab.sh`):
  small, med, big, large, huge, calloc, batch_lifo and batch_fifo identical;
  realloc 203.92 -> 204.24, aligned 79.63 -> 79.76, mixed 85.80 -> 85.81.

Not run: macOS, the full miri matrix (three hours in CI), Kani, fuzz, and
any Linux footprint or wall-clock measurement of the purge change.

## Reproduce

`bench/issue63/`: `fast-decomp-probe.patch` and `probe.rs` (fast-decomp side, features
`probe`, `trace`), `allocator-trace-and-step.patch` (temporary trace, do not land),
`probe.py` (launch pinned, read peak counters), `tr2.py` (decompose a trace),
`timing.py` (interleaved rounds), `poison.py` (the mutation run), `ci-linux.sh`
(the Linux CI jobs, locally), `ir-ab.sh` (Linux instructions per operation),
`trace_on.py` / `tr3.py` / `adj.py` (the third pass's trace: apply, build,
restore; decompose at the peak; growth-in-place census).
