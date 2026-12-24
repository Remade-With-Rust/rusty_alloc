# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.8.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.7.1...rusty_alloc-v2.8.0) - 2026-12-23

### Changed

- **Blocks of 1 KiB to 64 KiB no longer take the general path.** They are
  served from the front page of their own queue, as small sizes are from the
  direct table: 57 to 34 instructions on Windows, 89 to 71 for an
  allocate-and-free pair on x86-64 Linux, 128 to 78 units of wasmtime fuel
  on wasm.
- **The moving `realloc` runs without a stack frame on every target**, not
  only x86-64 Linux: 100 to 200 bytes takes 110 to 70 instructions on
  Windows, 243 to 179 units of fuel on wasm.
- **Aligned requests reuse freed blocks directly**, and a small one looks in
  the size class its alignment rounds it to: 32 bytes aligned to 64 takes 71
  to 39 instructions on Windows, 305 to 110 on wasm.
- **arm64 macOS and iOS find the thread's heap without a call.** A pthread
  key, checked at run time before it is used, sits in front of the
  `thread_local!`; if the check fails, lookups work as before. Read from the
  compiled code, not timed.
- In a browser (node, five runs) a tight 2 KB allocate-and-free loop is now
  1.06-1.16x as fast as dlmalloc; it was 0.55-0.83x.
- Windows builds with `panic = "abort"`: one instruction fewer per `free`.
- Dearer: blocks of 1 MiB and up cost 3 instructions more on Linux and 6 on
  Windows; the median for 4 KiB aligned to 64 rises from 37 to 41 on Windows
  (the mean falls); a minimal wasm module grows by 284 bytes gzipped.

### Fixed

- **Windows: arena adoption no longer joins two OS reservations into one
  arena.** `adopt_os_block` extended an arena with a block that ended up
  right after it, as it should on wasm, where consecutive `memory.grow`
  blocks are one region. On Windows two back-to-back `VirtualAlloc`
  reservations stay separate, and one `MEM_COMMIT` cannot span them, so a
  multi-chunk run claimed across the seam failed to commit
  (`ERROR_INVALID_ADDRESS`) and the block fell back to the OS. Only tests
  adopt on Windows; this was the intermittent CI failure of
  `a_huge_buffer_loop_under_a_delay_never_purges_until_collected` (5 in 40
  local runs of the `ra_shared_light_heap` build, 0 in 80 with the fix).
  Adjacent blocks now get arenas of their own on Windows.
- **A freed segment could miss its delayed purge.** With a positive
  `purge_delay`, returning a segment armed the arena's deadline just before
  the segment read as free. A purge pass on another thread that came due in
  between took the deadline and skipped the segment as in use, so it stayed
  resident until a later release armed the arena again; a forced `collect`
  skipped it too. The deadline is now armed last.

## [2.7.1](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.7.0...rusty_alloc-v2.7.1) - 2026-12-10

### Fixed

- **Windows: a thread that allocated while it was exiting left a heap
  behind.** The exit hook is an FLS callback, and Windows runs other code
  on a dying thread after it: the callbacks of FLS slots created later,
  then the image TLS callbacks. Since Rust 1.98 std runs a thread's
  `thread_local!` destructors from such an FLS callback, and before 1.98
  from a TLS callback. An allocation made there created a new heap for the
  thread and stored it in the slot whose callback had already run, so
  nothing abandoned it. The heap stayed registered to a dead thread, with
  its pages and every abandoned segment it had adopted, where no other
  thread and no `collect` could reach them, until a later thread was given
  the same TEB address. Under `#[global_allocator]` on Windows 11, 4,096
  thread exits with a `thread_local!` destructor that allocates left about
  250 heaps registered and about 800 MiB committed after a forced
  `collect`; now none, and 0 MiB. A second hook runs last, as mimalloc's
  does since v2.1.8: a TLS callback in `.CRT$XLY` abandons whatever heap
  the thread still has. The FLS callback now also ignores a slot value
  that is not the thread's live heap (after `mi_thread_done`, or a fiber
  deleted from another thread), which it used to tear down a second time.
  Other platforms are unchanged (`tests/thread_exit_late.rs`,
  `rusty_alloc-api`'s `tests/thread_exit_tls_dtor.rs`).
- **Linux and macOS: `mi_thread_done` followed by the thread's exit tore
  the heap down twice.** `thread_done` released the heap box but left the
  thread's exit slot holding it, so the pthread destructor ran `thread_done`
  again on the released box. With the box in the cache, it was parked there
  twice and two live threads were later handed the same `HeapBox`; their
  exits then livelocked in `heaps_unregister` (a test thread spun at 745 %
  CPU for 40 minutes). `thread_done` now clears the slot when it still holds
  a value, which only the explicit path does. Windows had the same double
  teardown (a segfault in one run in ten), fixed above by the FLS callback's
  check against the live heap (`tests/thread_done_then_exit.rs`).

### Performance

- **Windows: a process's first allocation makes 6 system calls, not 84 to
  88.** The options are read in one walk of the environment block instead
  of 76 `GetEnvironmentVariableA` calls (same answers, held to them by a
  test); the 1 GiB arena is one reservation instead of up to five, the same
  count every run; the large-page size is asked only when something reads
  it; the first arena descriptor and the first heap box are static storage
  (also on Linux and macOS, one `mmap` each), which charges no more commit
  than the pages they had.
- **Windows: huge blocks stop committing and decommitting memory nothing
  touches.** A freed huge block went back to its arena with its untouched
  tail committed again, given back at the next allocation, and protection
  was reset on every free: a 40 MiB alloc/free loop made 150 calls in 50
  rounds, now 1. A freed block also holds that tail's commit no longer.
- **Windows: a huge block bigger than an arena takes one reservation.** It
  reserved a fresh 1 GiB arena it could not fit in on every allocation (also
  on Linux and macOS), taking one of the 32 arena slots for good, then an
  aligned reservation by luck or by a five-call dance. Now no arena, and
  `VirtualAlloc2` with an alignment requirement where Windows has it (10
  1803 and later; looked up at run time, so older Windows still loads).
  Three 2 GiB blocks: 16 to 24 calls, now 7. Measured with an OS-call census
  (`--cfg ra_os_census`, `bench/os-census.sh`); `docs/plans/windows-veins.md`
  has every count.

## [2.7.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.6.0...rusty_alloc-v2.7.0) - 2026-12-02

### Semver note (read before upgrading)

`heap::Heap` gained five public fields (`purge_next`, `purge_seen_ms`,
`bins_seen`, `queues_live`, `exiting`), `page::Page` two (`partly`,
`lazy_end`; it keeps its size) and `segment::Segment` one (`huge_trim`).
Every field of these is public, so code that builds one with a struct
literal must add them, and `cargo-semver-checks` reports it as breaking. It
ships as a minor release, as 2.2.4 and 2.6.0 did for the same class: these
are allocator state that callers obtain from the allocator (`Heap::new()`),
never construct field by field. If you build `Heap { .. }` yourself, start
from `Heap::new()` instead.

### Changed

- **Windows: a process commits far less memory for the same work** (issue 63).
  Measured on fast-decomp, Rust 1.100, against 2.6.0 and the Windows heap,
  peak commit charge (medians of interleaved runs):

  | program, threads | Windows heap | 2.6.0 | now |
  |---|---:|---:|---:|
  | ninja, 1 | 17.6 MiB | 34.0 | 21.9 |
  | ninja, 6 | 33.4 MiB | 90.6 | 43.0 |
  | OpenTTD, 6 | 361 MiB | 493 | 405 |
  | Godot editor, 6 | 1,024 MiB | 1,435 | 1,097 |

  Run time against the Windows heap: OpenTTD's paired ratio is 0.950, where
  2.6.0 measured 0.966 in the same rounds; ninja's differences are inside
  the noise of the runs. Six loops that free memory and take it back fault
  exactly as many pages as under 2.6.0 (`bench/issue63/faults.py`). A
  process of 64 threads that each touch every size class once committed
  518 MiB and now commits 134 (the Windows heap: 66). What changed, each its
  own cause (`docs/plans/windows-commit-footprint.md` has the byte-exact
  account). The first five are Windows only: elsewhere untouched memory is
  not charged.
  - **A medium page commits as it fills.** Its 512 KiB span was committed
    when carved and then filled four blocks at a time, so a size class
    holding one 40 KiB block charged 512 KiB. It now commits a 64 KiB slice
    at a time as its blocks are carved, and carves one slice of blocks a
    trip until the page is whole (`segment::PAGE_LAZY_COMMIT`).
  - **The first small page of a size class commits 16 KiB, then 32, then
    all 64.** A heap's first page for a class is the one that may hold three
    blocks for the life of its thread. Later pages of the class commit whole.
  - **A large block commits to its last OS page, not its last 64 KiB slice,**
    and its usable size is what was committed.
  - **A block above 32 MiB commits what it reaches, not whole 32 MiB
    chunks.** A 33 MiB block committed 64 MiB.
  - **A segment commits 256 KiB ahead of its carve cursor, not 4 MiB.** Every
    thread's segment carried up to 4 MiB nothing had asked for.
  - **Taking part of a purged free span commits the part taken.** The whole
    free span was re-committed first: one slice taken from a purged 6 MiB
    span committed 6 MiB. All platforms.
- **A heap gives back free spans it has seen unused for a whole
  `purge_delay`.** Under the default delay (10 ms) a freed span was given
  back only when the SAME segment freed another large span, or by the
  collect that runs every 10,000 slow-path allocations. A heap that freed
  its large spans and moved on kept them resident. Now, when a heap carves a
  span, it looks at its free spans at most once a delay, and purges those
  that were already free at its last look. A loop that frees, pauses past
  the delay and takes the same memory back (a frame, a request) purges
  nothing, as before: a first cut that purged everything due at the first
  carve after a pause made such a loop's allocations 2.2 times slower, and
  `a_loop_that_pauses_and_reuses_purges_nothing` holds the line. All
  platforms; this is resident memory, not only commit: OpenTTD's peak
  working set went from 437 to 412 MiB and Godot's from 1,416 to 1,136 MiB.
- **A large block grows in place.** `realloc` to a larger size moved every
  large block: a fresh span, a copy of the whole block, and the old span left
  free in the wrong size for the next growth. It now extends the block's
  span into the bump cursor or into a free span that follows it, when one
  does and the calling thread owns the segment (`segment::span_grow`). A
  buffer grown by doubling from the cursor never moves: that shape ran
  0.97 s and runs 0.87. All platforms.
- **The wasm module is 807 bytes larger gzipped** (21,432 to 22,239), most of
  it the growth in place above.
- **Free spans of two slices (128 KiB) and up are purged**, where it took
  eight (512 KiB). Measured with the delay in force, medians: OpenTTD 403 MiB
  at eight, 392 at two; Godot 1,165 at eight, 1,143 at two; same run time.
  One slice stays exempt: it is every small page a class retires and takes
  back.
- New public fields on `Heap`, `Page` and `Segment`: see the semver note above.

- **A short-lived thread costs 14 % fewer allocator instructions** (1,416 a
  thread on a probe that starts, allocates 16 blocks in, and joins 200
  threads), and **no system calls of its own** beyond its segment: a new
  heap's CSPRNG seeds itself at its first draw (most heaps never draw), so
  the `open`, `read` and `close` of `/dev/urandom` at every thread's first
  allocation are gone; a dying thread's freed spans are no longer scheduled
  for a delayed purge (its segment is freed or abandoned next, either way
  purged), which was four clock reads and a `madvise` a thread; a chunk a
  segment hands back records how much of it is committed, so the next
  thread to take it commits none of that again (three `mprotect` a thread);
  and a collect sweeps only the bin queues that may hold a page.
- **`realloc` copies up to 128 bytes in line** (was 64), on the global handle
  and in a first-class heap: opscan's realloc -6.4 % instructions, `Vec`
  growth -14.1 and -10.4 instructions a step. All platforms where the
  realloc leaf exists (x86-64 Linux).
- **`calloc` of memory that was decommitted zeroes nothing.** A free span
  purged by a decommit reads as zero once committed again (Linux
  `MADV_DONTNEED`, the Darwin remap, Windows `MEM_DECOMMIT`), and taking it
  now says so, as fresh memory does: a 256 KiB `calloc` of a purged span
  skipped a 256 KiB `memset`. The spans a loop reuses inside the purge delay
  are not purged, and are zeroed as before.
- **No panic is reachable from an allocation, and `Allocator` methods run
  without their guard** on x86-64 Linux release builds. The panic sites an
  `Allocator` method can reach went from 28 to 0
  (`tools/no-unwind-baseline.txt`), counted in the machine code under fat
  LTO and, new, under Cargo's default release profile (no LTO, 16 codegen
  units), which found two sites fat LTO's inlining had hidden. Each site was
  an index the optimiser could not prove in range: the bin formula and the
  arena's live chunk count now carry visible bounds, table walks go by
  pointer, a bin or subprocess id out of range aborts (as a corrupted free
  list does) instead of panicking, and the CSPRNG's `/dev/urandom` read and
  the diagnostic writer no longer go through std paths that can panic. With
  nothing left to guard, `rusty_alloc_api`'s `Allocator` impls drop the
  guard that turned an unwind into an abort where the scan proves the build
  (`rusty_alloc::NO_UNWIND_PROVEN`: x86-64 Linux, no debug assertions,
  `opt-level` 2 or 3, default features): `Vec::new_in(RustyAlloc)` −27.6
  instructions a step (−1.09 %), now about 1 % below the same work through
  `#[global_allocator]`, and −28.5 inside a `Heap` (−1.13 %). The guard
  stays everywhere else, including `opt-level` `s`, `z` and 1, where a few
  table indexes keep their bounds checks. Every other instrument is
  unchanged to the instruction (opscan, perl, sqlite, lua, python, the Rust
  workloads), with identical output.
- **`rusty_alloc` has a build script.** It reads `OPT_LEVEL` and sets one
  `cfg`; no dependencies, files or network. It exists only for the line
  above: no `cfg` names the optimisation level.
- **Diagnostics go to fd 2 directly on unix**, not through
  `std::io::stderr()`, whose lock carries panics. Same bytes, unbuffered as
  before.

### Fixed

- **A resident span that merged with a purged neighbour was never purged.**
  The merged span was flagged purged, so that reuse would re-commit it, and
  the purge pass skips flagged spans: the resident part stayed resident
  until the span was reused. Such a span is now flagged `partly` and stays
  a purge candidate. At exit of the OpenTTD run above the process held
  314 MiB committed with 1.4 MiB live; it now holds 86.
- **An abandoned segment's free spans were not purged by default.** The
  purge before a dying thread's segment is orphaned read option 30
  (`guarded_min`, off unless guarded sampling is set) instead of
  `abandoned_page_purge`, from 0.3.0 on. A dying thread's spans were purged
  by its teardown collect instead; a segment abandoned with spans freed some
  other way kept their pages resident until another thread adopted it. It is
  unconditional now, as `options` documents.
- **`Heap::visit_blocks` reported a huge block at the wrong address.** The
  block's start was derived from the end of its reservation, which was right
  while a huge block's size was the whole reservation and has been wrong
  since 2.2 made it the size asked for: a 33 MiB block in its 64 MiB of
  chunks was reported 31 MiB above where it is.
- **An `options::set` racing the first option read could be lost.** The
  thread that reads an option first parses the environment and writes the
  whole option table; another thread that called `set` while that pass was
  running had its value overwritten with the default. The pass now fills
  only options nobody has set, so an explicit `set` always wins, with the
  environment still taking precedence over the built-in defaults. Seen as a
  one-in-five failure of `tests/heaps.rs` on Windows; `get` and `set` are
  unchanged.

## [2.6.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.5.0...rusty_alloc-v2.6.0) - 2026-11-13

### Fixed

- **Destroying a heap could unmap another thread's live blocks.** A heap
  that needs a span first adopts the segments dead threads left behind,
  and so did a heap created to be destroyed (`mi_heap_new`,
  `Heap::new_destroyable`). `heap_destroy` releases every segment the
  heap owns, so an adopted one went with it, along with whatever of the
  dead thread's blocks were still in use: handed to another thread, for
  one. A use-after-free on the next touch. It takes three things in one
  process: a destroyable heap, a block that outlives the thread that
  allocated it, and the heap allocating after that thread has exited.
  Such a heap now never adopts (`Heap::no_reclaim`, upstream's name and
  upstream's rule), at either place adoption happens: when a span is
  needed, and in a forced collect. Ordinary heaps adopt as before.
  Found by the `Allocator` conformance suite the first time it ran in a
  release build: a segmentation fault in about one run in three, and in
  none of 60 after. `tests/destroy_no_adopt.rs` does not wait for the
  fault: it asks the heap whether it owns a dead thread's block.

- **The crate declares its minimum Rust version, 1.88.** The workspace set
  `rust-version` and no crate inherited it, so the published manifests
  carried none. CI now builds on exactly 1.88, hosted, wasm32 and
  bare-metal riscv32.

### Changed

- **Built and measured with Rust 1.100** (was 1.97.1; LLVM 22 to 23). Every
  allocation and free fast path compiles to the same instructions under
  both. Allocator-only on real programs moves by +0.003 % to +0.024 %;
  three cold functions are a few instructions longer (`docs/opps.md`,
  "Toolchain"). Nothing changes for a user's own compiler choice.
- `heap::Heap` has a new last field, `no_reclaim` (the fix above). It is an
  allocator internal that happens to be `pub`; a heap is made by
  `init::create_heap`, not by a struct literal.

### Added

- **`alloc::heap_malloc_fast`, `heap_zalloc_fast` and `heap_realloc_fast`:**
  the fast paths of `malloc`, `zalloc` and the Rust `realloc`, for a
  first-class heap. Each is the tuned body with the heap's box passed in
  where the original reads the thread's, so a caller that can inline them
  (`rusty_alloc-api`'s `Heap`) pays for a heap what it pays for the global
  allocator: `heap_realloc_fast` is 25.3 instructions a call where
  `heap_realloc` is 64.5. `heap_malloc`, `heap_zalloc` and `heap_realloc`
  are unchanged, and so is every existing entry point: the LD_PRELOAD
  object's code is byte-identical before and after.

## [2.5.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.4.0...rusty_alloc-v2.5.0) - 2026-11-12

### Changed

- **Census 4: thirty measured instruction wins across ten veins, three
  independent commits each** (`docs/opps.md`, "Vein census 4"). Against
  2.4.0, same program output on every instrument: allocator instructions
  perl **-15.0 %**, sqlite **-15.2 %**, lua **-12.6 %**, python
  **-16.6 %**; Rust `GlobalAlloc` workloads boxed trees -5.1 %, aligned
  buffers -5.1 %, short-lived threads -6.8 %, hash maps -0.7 %
  whole-program. Per operation: small alloc/free pair 52.25 -> 47.07
  instructions, 256-byte 56.01 -> 48.07, `calloc` 93.01 -> 83.01,
  `realloc` growth 227.97 -> 203.45, small `realloc` growth
  364.28 -> 292.29, `aligned_alloc` 74.44 -> 65.94, a cross-thread
  alloc/free 74.81 -> 65.83. What changed, in one line each:
  - `free` is one compare: a per-page owner word answers "my segment" and
    "plain page" together (21 -> 17 instructions with the next item). A
    cross-thread free in the common state is a straight line, and a local
    free into a flagged page is asked who owns it once.
  - The per-slice owner table holds page pointers, and is the only record
    of which span owns a slice (`Page::slice_offset` is gone). A recycled
    segment clears it in ~320 instructions instead of a 4,115-instruction
    `rep stosb`, which every short-lived thread paid.
  - A dry page with frees on it swaps its lists in 20 instructions instead
    of a trip round the generic path, for `malloc`, `calloc` and
    `operator new`.
  - A moving `realloc` of up to 64 bytes is a leaf: no call, no frame, the
    copy straight-line. Rust's `realloc` lands with its four arguments in
    place; an over-aligned one that stays pushes nothing.
  - The `calloc`, `aligned_alloc` and `memalign` exports no longer move or
    jump before they work; the allocation miss recognises a thread with no
    heap through the flag it already reads.
  - Carving links two blocks per SSE2 store (`grow_front` 856 -> 570
    instructions per call on perl); re-marking a span is a paired fill.
  - Starting up is cheaper: a segment's first commit covers its first span,
    the default arena's reservation is not trimmed, and a new heap does not
    sweep its empty queues on its first slow allocation (520 instructions
    and a clock read per thread and per process).
- **Recorded trades.** A `realloc` that copies more than 64 bytes pays
  about 4 more instructions around its `memcpy`. A dry small-size miss with
  nothing to swap pays 4 (perl +0.02 %). A carve under 64 blocks pays one
  compare (sqlite +0.02 %). A heap's later segments now start a whole
  4 MiB commit step in (fewer commit calls: lua 26 -> 21), which costs a
  one-segment program two instructions.

### Added

- **`--cfg ra_tls_local_exec`**: for an x86-64 Linux EXECUTABLE that links
  the allocator statically, the thread's heap pointer is loaded in one
  instruction instead of two (local-exec TLS). `__rust_alloc` 16 -> 15
  instructions; boxed-trees workload -1.24 % whole-program. Not for a
  `cdylib`: there it is a link error (`R_X86_64_TPOFF32 ... cannot be used
  with -shared`), never a wrong program. See the README's Rust section.
- `alloc::realloc_rust`, `alloc::usable_size_plain`,
  `segment::segment_alloc_for`, `segment::slice_owner`,
  `os::reserve_aligned_forever`, `alloc::malloc_aligned_c`,
  `heap::Heap::sentinel`; opscan ops `calloc_batch`, `new_batch`,
  `realloc_small`, `aligned_alloc`, `calloc_big`, `giant`.

### Removed

- `Page::slice_offset` and `segment::slot_stride` (the owner table is the
  one record now). `Segment::page_off` holds `OwnerEntry` (a page pointer;
  a `u32` offset only when `secure` and `blockmap` are both on) and
  `segment::page_off_for` returns `usize`. These are internals that happen
  to be `pub`; nothing in the documented API changes.

## [2.4.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.3.1...rusty_alloc-v2.4.0) - 2026-11-01

### Added

- **The free-slot purge: a page that still holds live blocks gives back the
  free ones.** One long-lived block keeps its 512 KiB medium page from ever
  emptying, and the span purge only reaches free spans, so every 8-64 KiB
  slot the page ever used stayed resident whatever the purge settings. Now,
  while purging is on, a collect gives back each free block's whole OS pages
  past its first (which keeps the free-list link): at once under
  `purge_delay = 0` or a forced `collect`, otherwise once the block has been
  seen free for the delay. Linux uses `MADV_DONTNEED`, Windows `MEM_RESET`:
  the slots stay mapped and are re-used as before. Measured on WSL2 (one
  block pinned, the rest of the page churned, then `collect(true)`): 64 KiB
  blocks +452 -> +32 KiB, 32 KiB +484 -> +64, 16 KiB +500 -> +128 (glibc
  +132). Churn loops over 16 and 64 KiB blocks and perl / sqlite / lua are
  unchanged within noise.

### Changed

- **Purging is on by default: `purge_delay` defaults to 10 ms on Windows and
  Unix**, upstream's value, instead of -1. Freed spans of 512 KiB or more
  and chunks returned to an arena go back to the OS once they have stayed
  free for 10 ms, so a process that once held a large peak no longer keeps
  reading near it. Re-use inside the window is unaffected (WSL2, a loop
  that frees and re-allocates a buffer, per iteration: 1 MiB 0.76 us, 8 MiB
  6.7 us, 64 MiB 206 us, against 0.69 / 6.9 / 300 us with purging off); on
  perl, sqlite and lua the cost is at most 0.012 % of instructions and 0-4
  syscalls. Set `purge_delay` to `-1` for the old behaviour or `0` to purge
  at once. The fixed-region and wasm targets, where a purge returns nothing,
  keep -1.
- **`purge_delay` is a delay now**, in milliseconds as upstream's is. It was
  sign-only: any value `>= 0` purged a freed span of 512 KiB or more the
  moment it was freed (and turned the large-span cache off), so a loop that
  frees and re-allocates a buffer refaulted every page of it on every
  iteration (WSL2, per iteration: 1 MiB 0.7 -> 206 us, 8 MiB 7.0 -> 1,887
  us). A positive value now purges a span only once it has stayed free that
  long: the span records when it was freed, and due spans are purged on the
  segment's later span frees and on every collect (a forced `collect` purges
  at once). With `purge_delay = 10` the same loops run at 0.67 and 6.48 us,
  the speed of purging off, with no extra faults. `0` still purges at once
  and `< 0` never purges.
- **Under a positive `purge_delay`, chunks go back to the arena pending, not
  purged.** A freed huge block's chunks, and an emptied segment's chunk,
  were purged as they went back, so a loop that frees and re-allocates a
  buffer above 32 MiB refaulted all of it on every iteration. They now go
  back resident with the time they were freed, and the arena purges those
  free for the whole delay on every collect (a forced `collect` purges them
  at once). Each is claimed before it is purged, so no tenant receives a
  chunk mid-purge, and a decommit marks it uncommitted for its next tenant.

### Fixed

- **`stats::process_info` reports current RSS exactly on Linux.** It read
  `/proc/self/statm`, whose counters Linux 6.2+ keeps per CPU and reads
  approximately: on a 24-CPU 6.6 kernel it did not move at all across a
  180 KiB `MADV_DONTNEED` that `/proc/self/smaps_rollup` reported to the KiB.
  Current RSS now comes from `smaps_rollup` (Linux 4.14+), with `statm` as
  the fallback. This was the small-profile `huge_purge` failure seen on many
  -core machines since 2.3.0: the purge worked and the reading did not move.
- **The wasm module is back under its size gate.** 2.3.1's commit-on-claim
  bookkeeping, and since then commit on demand, the purge delays and the
  free-slot purge, compiled into wasm, where committing and purging are
  no-ops: 653 bytes gzipped over the gate at 2.3.1, 2,768 with this
  release's work. All of it now folds away on a constant where commit and
  purge are no-ops (wasm, fixed region): 21,291 bytes gzipped, 90 over 2.3.0
  on the same toolchain.
- **A thread no longer costs 32 MiB of commit.** Every segment committed its
  whole 32 MiB when it was claimed, and each thread's first allocation claims
  one, so on Windows the commit charge grew by 32 MiB per live thread however
  little it allocated (measured, threads that allocate 100 bytes and wait:
  33 / 65 / 162 / 547 MiB for 0 / 1 / 4 / 16 threads, with a 4 MiB working
  set). Segments now commit their slices as they carve them, doubling from
  the header to steps of at most 4 MiB, and return their chunk to the arena
  marked uncommitted unless they ended fully committed; the same threads now
  charge 2 / 2 / 3 / 5 MiB, and 64 threads 14 MiB. Linux under
  `overcommit_memory = 2` charges `Committed_AS` the same way. A refused
  commit is a failed span, as a refused re-commit already was. Off on targets
  whose commit is a no-op (fixed region, wasm) and in the small profile.
- **A guarded object freed with purging on no longer leaks its chunk on
  Windows.** Since 2.2.4 a freed huge block is purged before its chunks
  return to the arena, and for a guarded object that decommits the guard
  page too; the restore then lifted the guard before re-committing, and
  `VirtualProtect` refuses decommitted pages. Every such free retired its
  chunk for the life of the process and counted a refused commit in
  `stats::commit_failures`. The restore now commits first. Only with guarded
  sampling enabled (`guarded_max` or `guarded_set_sample_rate`), which is off
  by default.

## [2.3.1](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.3.0...rusty_alloc-v2.3.1) - 2026-10-31

### Fixed

- **The default arena no longer commits its whole reservation.** Every
  process reserved its 1 GiB arena (`arena_reserve`) committed. On Windows
  that charged 1 GiB of commit per process, whatever it used (measured:
  1027 MiB of commit with a 4 MiB working set; now 33 MiB). On Linux the
  read-write mapping counted against the overcommit heuristic, so a machine
  with about 1 GiB of RAM (rusty_WRT's 512 MB routers, a 1 GB VM) refused it,
  logged `__vm_enough_memory` at every process start and fell back to one OS
  mapping per segment. The arena is now reserved without committing
  (`PROT_NONE` + `MAP_NORESERVE` on Linux, `MEM_RESERVE` on Windows), and
  each 32 MiB chunk is committed the first time a segment claims it. If the
  OS refuses that commit, the claim is released and the allocation falls back
  as before, without reserving further arenas. Cost: one `mprotect` or
  `VirtualAlloc` per chunk over the life of the process (perl +13 Ir on
  772 M, sqlite +10 on 316 M). Verified in rusty_WRT on a KVM guest
  (overcommit mode 0) at 1024 and 512 MiB, 1600 process starts per arm:
  `__vm_enough_memory` lines went from 10–11 per block of 200 starts (the
  printk rate limit; every start failed) to 0, the long-lived daemon now
  holds the reservation (`---p`, Rss 0) plus one 32 MiB chunk, and RSS and
  start time are unchanged.
- `arena::reserve_os_memory_ex` honours `commit = false`, which it ignored
  before.

## [2.3.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.7...rusty_alloc-v2.3.0) - 2026-10-30

### Fixed

- **A build whose segment slice is smaller than the OS page now refuses to
  run** instead of misbehaving. `--cfg ra_small_profile` uses a 4 KiB slice,
  which a 16 KiB-page (Apple Silicon, some arm64 Linux) or 64 KiB-page kernel
  cannot serve. The first OS-configuration read now checks the page size
  and aborts with a message naming the flag. The default 64 KiB slice fits
  every page size in use, so default builds are unaffected.

### Documentation

- **Which options take effect.** All 38 mimalloc options are accepted (the
  indices and names are ABI), but only 10 change behaviour: `show_errors`,
  `purge_decommits`, `purge_delay`, `arena_reserve`, `disallow_arena_alloc`,
  `guarded_min`, `guarded_max`, `guarded_sample_rate`, `guarded_sample_seed`
  and `generic_collect`. The other 28, including `eager_commit`,
  `arena_eager_commit`, `reserve_os_memory`, `abandoned_page_purge`,
  `show_stats` and `retry_on_oom`, are stored but have no effect. The
  `options` module docs carry the table, and a new test fails if it and the
  source disagree.
- **`purge_delay` is read for its sign only.** The README said to set it "to
  a delay in milliseconds". Any value `>= 0` purges a freed span at once, and
  there is no delayed purge.
- `docs/LEDGER.md`: the `MIMALLOC_ABANDONED_PAGE_PURGE=0` vs `1` A/B it
  prescribed compared identical code, because nothing reads that option.

### Performance

Measured against 2.2.5 with callgrind, allocator instructions, outputs
identical: Endless Sky start-up -6.85 %, lua -2.23 %, perl -1.64 %, sqlite
-0.11 %; Rust `GlobalAlloc` workloads up to -4.24 % whole-program. Peak RSS
within +-0.4 %. Details: `docs/opps.md`, "Vein census 3".

- **Pages carve in growing batches.** A page's first extension is still one
  4 KiB OS page; each later one carves as many blocks as the page already
  holds. Each extension costs a slow-path trip, and those trips, not the
  linking, were the cost. Thread start-up is unchanged.
- **A cross-thread free into a full page goes straight to its owner** (the
  `free`/`operator delete` exports test the owner first). Rust's `dealloc`
  keeps the 2.2.5 order, which keeps `__rust_dealloc` inlinable into drop
  glue. Trade-off: a same-thread free of a large or huge block costs 2 more
  instructions (about 1.4 % of that path).
- **The slow path looks up a small size's bin from a table.**
- **`operator new`'s slow path has a smaller frame** (`malloc_or_with`, a
  typed OOM handler).
- **A moving `realloc` resolves the block's page once, not twice.**
- **Exited threads' heap boxes are reused**, saving an `mmap`/`munmap` pair
  and a page fault per thread.
- **Rust: the natural-alignment arm of `GlobalAlloc::alloc` is out of line,
  and `usable_size` is inlinable.**
- **MSVC builds with `panic = "unwind"`** take back one of the three
  instructions per free that 2.2.5's fix cost them.

### Added

- `alloc::malloc_or_with` and the `alloc::OnOom` trait: `malloc_or` with the
  OOM handler as a type.
- `alloc::free_inline_flags_first`: `free_inline`'s body in the 2.2.5 test
  order, for Rust's `GlobalAlloc::dealloc`.
- **Experimental: `--cfg ra_shared_light_heap`** (off by default;
  `docs/plans/shared-light-heap.md`). A thread's small requests come from one
  shared heap until it has allocated 64 KiB, asks for anything larger than a
  small-page class or aligned, or finds the shared lock contended; then it
  gets its own heap as before. The first thread that ever allocates (the
  main thread, in practice) is never light, so a single-threaded process
  never touches the shared heap. On rusty_WRT's daemon shape it cut the
  per-thread floor from 100.5 to 46.5–58 KiB (glibc: 44), with busy-thread
  and single-threaded instruction counts unchanged. In a whole-system
  rusty_WRT boot it cut procd (3 threads) by 96 KiB of anonymous PSS, left
  the single-threaded daemons unchanged, and lowered total PSS by about
  93 KiB. Without the cfg the
  build's machine code is byte-identical to before. Adds the `shared_light`
  module (cfg-only).

## [2.2.7](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.6...rusty_alloc-v2.2.7) - 2026-10-24

### Fixed

- **A process no longer hangs in `ExitProcess`** (Windows, multithreaded).
  `ExitProcess` terminates every other thread wherever it stands, then runs
  the exiting thread's FLS callbacks, including the one that abandons its
  heap. A thread killed while it held the heap-registry lock (for example a
  pool worker in its own teardown) left that teardown spinning on the lock
  forever, at 100 % of a core, in a process `TerminateProcess` cannot end.
  Reported by ArtCraft: 2 hangs in about 1,060 runs of a rayon program, one
  core, loaded box. The callback now does nothing once process shutdown has
  begun (`RtlDllShutdownInProgress`); the address space is about to be
  discarded and nothing could adopt the abandoned heap anyway. Ordinary
  thread exits are unchanged. Regression test: `tests/exit_hang.rs`.

## [2.2.6](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.5...rusty_alloc-v2.2.6) - 2026-10-09

### Fixed

- **A merged free span no longer hides a decommitted neighbour** (Windows,
  purging on). When a freed span merged with an already-purged neighbour and
  the merged span was not re-purged as a whole (the purge failed, or purging
  had been switched off at runtime), the merged span kept a clear `purged`
  flag over the neighbour's decommitted memory, and the next allocation wrote
  to it: an access violation, reproduced as `STATUS_ACCESS_VIOLATION`. The
  merged span now keeps the flag if any part of it was purged, so it is
  re-committed before reuse. Cost: about 2 instructions per span free.
  Mechanism B of `docs/plans/recommit-failure-ignored.md`.

## [2.2.5](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.4...rusty_alloc-v2.2.5) - 2026-10-08

### Fixed

- **2.2.1–2.2.4 failed to build in an MSVC consumer that unwinds, with LTO.**
  `free_inline`'s fast path is an `asm!` goto (LLVM `callbr`), and since
  2.2.1 `GlobalAlloc::dealloc` inlines it into every Rust deallocation,
  including the drops a panic runs. On MSVC targets those are EH cleanup
  funclets, which cannot hold a `callbr`: LLVM rejected the module ("Bogus
  funclet pad use ... Broken module found"). Reported by rusty_sloth (thin
  LTO, one codegen unit, `panic = "unwind"`). On `target_env = "msvc"` with
  `panic = "unwind"`, `free_inline` now uses the plain-Rust decrement that
  aarch64 and Miri already use. The fix sits in `free_inline` itself, so it
  covers every caller, `rusty_alloc::alloc::free` and
  `rusty_alloc_api::Heap::dealloc` included, not just `dealloc`. MSVC builds
  with `panic = "abort"` and every other target are unchanged.
  Cost, on affected builds only: +3 instructions per local free (callgrind,
  the same code forced on Linux: small 52.26 -> 55.26 Ir/op); Rust
  `GlobalAlloc` workloads +0.30 % to +3.56 % whole-program, output identical.

## [2.2.4](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.3...rusty_alloc-v2.2.4) - 2026-10-08

### Semver note (read before upgrading)

`rusty_alloc::heap::Heap` gained three public fields (`large_cache`,
`large_freed`, `deferred_due`). Every field of `Heap` is public, so code that
builds a `Heap` with a struct literal must add them; `cargo-semver-checks`
reports this as a breaking change. It ships as a patch deliberately: `Heap`
is allocator state that callers create with `Heap::new()`, and every known
consumer (spacedb, rusty_alloc_default, rusty_zstd) compiles unchanged. If
you build `Heap { .. }` yourself, start from `Heap::new()` instead.

### Fixed

- **Freed model memory no longer stays stranded after a loader thread
  exits.** A thread that exits abandons its segments with their blocks live;
  blocks freed into them later are collected when another thread adopts the
  segment, but adoption retired only ONE dead large span per segment and left
  the rest carved for the life of the process. A model loaded on one thread
  and dropped on another kept ~0.6 of its size resident and unreusable,
  whatever `purge_delay` said. Every dead large span is now retired. Adoption
  also no longer releases the empty segment it has just parked (which left
  the heap releasing every empty segment instead of keeping one).
- **A freed huge block (> 32 MiB) is purged when purging is on.** It used to
  rejoin the arena resident whatever `purge_delay` said: a dead Whisper-small
  embedding (152 MiB) stayed resident for the life of the process. Details,
  measurements and the consumer report: `docs/plans/huge-free-retention.md`.

- **A deferred-free hook that allocates is no longer undefined behaviour.**
  `mi_register_deferred_free`'s hook fired inside the generic allocation
  path while that path held `&mut Heap`, so a hook that allocated (or freed)
  re-entered the heap under a protected exclusive borrow. Miri reported it
  (Stacked Borrows, `tests/openheimer.rs`), and it had kept the `miri` CI job
  red since 2.2.3. The hook now fires at the next allocation entry, before
  any `&mut Heap` exists. Cost: one flag test per slow-path entry (perl and
  sqlite allocator instructions +0.16 % / +0.22 %).

### Performance

- **Recycled segments are no longer scrubbed whole.** Every thread's first
  segment and every huge allocation zeroed the 45 KB header of a recycled
  chunk; now only the owner table and the slots read before a carve are
  zeroed, and a slot is zeroed at its first carve. Huge segments also skip
  511 unused slot writes and scan one slot, not 511, when freed. Measured
  (callgrind, memset counted as real instructions): 64 MiB malloc+free
  8,959 -> 824 Ir (-90.8 %), a thread's life -12.4 %, a Rust thread-pool
  workload -15.0 %.
- **A freed large block (<= 4 MiB) is kept for same-size reuse** while
  purging is off, and only when it is a lone free (never the end of a
  teardown run, so a model swap lays out exactly as before). A 2 MiB
  malloc/free pair 293 -> 138 Ir.
- **Multi-chunk arena claims** read each bitmap word once and claim a
  one-word run with one atomic: 6 -> 2 locked read-modify-writes per huge
  allocation.

Every opscan op is unchanged or better; perl, sqlite and Endless Sky are flat
on allocator instructions; code size +361 bytes gzipped on wasm.

## [2.2.3](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.2...rusty_alloc-v2.2.3) - 2026-10-05

### Fixed

- **A failed re-commit no longer hands out unbacked memory (Windows, purging
  on).** With `purge_delay >= 0` and `purge_decommits` on, a freed span is
  decommitted, and reuse re-commits it — but the result of that commit was
  discarded. Windows has no overcommit, so `MEM_COMMIT` fails once the
  system's commit is exhausted, and the span was carved anyway: the first
  store into it was an access violation in `page_extend`. One was seen in a
  shipping consumer (`secure` on, `purge_delay = 0`, the machine at 98.5 % of
  its commit limit). A failed re-commit is now a failed span: it stays on the
  free list still marked purged, the allocator moves on, and true exhaustion
  ends as an ordinary allocation failure. The default configuration
  (`purge_delay = -1`) never purges and was not exposed. Details:
  `docs/plans/recommit-failure-ignored.md`.
- **The same for whole segments.** `segment_free` and `huge_free` restore a
  purged or guarded segment's commit and access before recycling it, and
  dropped both results. A segment the OS will not restore is no longer
  recycled: it is released to the OS, or, inside an arena, retired in place.

### Added

- `stats::commit_failures()`: a process-wide count of commits refused on
  those paths, also printed by `stats::print_process` as `failed commits N`.
  Non-zero after a fault in the page layer says the machine ran out of
  commit.

## [2.2.2](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.1...rusty_alloc-v2.2.2) - 2026-10-01

### Fixed

- *(prim)* macOS range_is_reserved via mach_vm_region, not mincore
- *(blockmap)* clear a reused slot's map pointer -- stress_mt aborted on 4 CPUs
- *(prim)* build on macOS -- mincore's out-vector type differs on Apple

### Other

- *(unsafe)* record the two macOS range_is_reserved sites; ratchet 963 -> 965

## [2.2.1](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.2.0...rusty_alloc-v2.2.1) - 2026-09-25

### Fixed

- **Growing a huge block with `realloc` copied its whole reservation.** A
  huge segment's page reported its usable size as the chunk-rounded
  reservation minus the header — 64 MiB for a 33 MB request, 96 MiB for a
  64 MB one — and `realloc` copies `usable_size` bytes when it moves a block,
  so growing a 33 MB block copied, and first-touched on both sides, twice what
  the caller had written; `zalloc` on a recycled chunk zeroed the same extent.
  A consumer measured the two `realloc` steps that cross the segment size at
  **1.41x and 1.23x mimalloc, 0/6 pairs**, with every step below it faster
  than mimalloc, and a `Vec` pushed to 64 MB at 1.23x
  (`docs/plans/youslowbro.md` §3). The page now reports the request rounded
  up to a slice — upstream's `psize`, and what `mi_usable_size` returns there
  — while the reservation itself is unchanged. On the consumer's own
  harness, pinned and ABBA-paired against the tree before the fix: see the
  LEDGER entry for the numbers. `tests/alloc_core.rs::huge_usable_size_is_the_request_not_the_reservation`
  pins the reported size and the bytes a move preserves.
- **The options pass made 251 allocations through the global allocator on
  the first allocation of every process.** `options::ensure_init` built its
  38 x 2 environment keys with `to_uppercase` and `format!` and read them with
  `std::env::var`, every one an owned `String` — inside the heap that was
  still being set up, and on every short CLI run. mimalloc makes none. The
  keys are now built in a stack buffer sized by the table and read through
  `prim::getenv` (a raw `getenv` / `GetEnvironmentVariableA`, the calls
  upstream's prim makes) into a second stack buffer, and the value grammar is
  parsed in place. On the consumer's counting probe the process's start-up
  went from **263 allocations to 12, which is exactly what mimalloc reads
  there**. `tests/options_env.rs` proves the variables still arrive (both
  prefixes, precedence, the boolean grammar, KiB scaling) from a child
  process, and `rusty_alloc_api/tests/reentrancy.rs` fails the build if the
  allocator ever allocates through the global allocator again while serving
  a request (`docs/plans/youslowbro.md` §4).
- **A cross-thread double free could hang the next collect instead of
  aborting.** The README says a double free aborts "on both the local and the
  cross-thread path". The cross-thread arm of that check lived in
  `page_collect` and compared the drained chain's length against `used` —
  AFTER walking the chain. A block freed twice from another thread is linked
  onto `xthread_free` twice, which makes the chain CYCLIC, so the walk never
  reached the compare: the owner's next collect, or on an abandoned page the
  next reclaim, spun forever, and nothing aborted. Now `remote_free` refuses a
  block that is already the chain head — one compare on the cross-thread arm,
  and the local path is byte-identical, checked on the x86-64 release
  assembly for Windows and Linux — and the collect walk is bounded by `used`,
  so the interleaved case (A, B, A) aborts on the first collect instead of
  hanging. Four child-process regressions in `tests/double_free.rs` (a block
  abandoned by a dying thread; `set_default_heap` then exit; a first-class
  heap then exit; interleaved A-B-A), green under `secure`, `blockmap` and
  both. Found by the Openheimer campaign as OH-rusty_alloc-11, whose log
  claimed a fix that had never been written.
- **Thread exit abandoned only the heap in `done_slot`.** A first-class heap
  never `heap_delete`d before its thread exited, or one installed with
  `set_default_heap`, stayed DELAYED under a dead owner: its blocks could be
  freed any number of times onto a delayed list no thread would ever drain,
  and a thread that only ever called `create_heap` had no exit hook at all.
  `create_heap` now bootstraps the thread first and exit abandons every heap
  the thread still owns; upstream deletes non-backing heaps at thread exit
  for the same reason (OH-rusty_alloc-13).
- **Integer wraps a caller could reach with a size, alignment, offset or
  option value, all on cold paths:** `malloc(usize::MAX)` overflowed
  `header + size` in `huge_alloc`; a huge `offset` to `malloc_aligned_at` or
  `realloc_aligned_at` wrapped `p + offset` (debug panic, release wild
  pointer); guarded `malloc(MAX)` wrapped `payload + page`; `os::page_align_up`
  and `os::alloc_aligned` on an unrepresentable size or a garbage alignment;
  `bin_size` of a garbage index; `page_under_utilized` with a huge percentage;
  `options::get_size` KiB scaling; `get_clamp` with inverted bounds;
  `reserve_huge_os_pages` `pages * 1 GiB`; `prim::fixed::dedicated_segments`
  and `region_for` at `usize::MAX`; `segment_map::register_range` within one
  window of the top of the address space (the window walk is bounded);
  `subproc_new` exhaustion and `subproc_add_current_thread` out of range,
  which were `assert!`s on public entries; and `is_aligned_to(x, 0)`, which
  was true for every `x`. Each returns null, `Err`, `false` or a refused id
  instead (OH-rusty_alloc-5, 6, 8, 9, 10, 14, 18–21, 28–34, 42–45).
- **`manage_os_memory` adopted anything it was handed.** Null, a range that
  wrapped, an unmapped address, or a window this allocator already owns all
  became an arena, and the next default `malloc` wrote a `Segment` header
  there. The range must now be non-null, non-wrapping, mapped (`mincore` /
  `VirtualQuery` behind `prim::range_is_reserved`) and not already a
  registered window; a real OS reservation still adopts. `arena_register`
  claims its slot with a CAS and frees the descriptor and the mapping when
  refused; `chunk_alloc_n(0)` is `None`, and `chunk_free_n` / `chunk_free`
  refuse a count past the bitmap or an interior pointer instead of releasing
  a live chunk (OH-rusty_alloc-12, 15, 22, 25, 27, 201, 202).
- **Hook re-entry.** A deferred-free, error or output hook that allocated,
  printed or errored re-entered itself until the stack was gone; each hook
  now runs under a thread-local in-hook flag (OH-rusty_alloc-17, 23, 24).
- **`--release --features debug_checks` did not check.** The foreign-pointer
  guard was a `debug_assert!` inside the `debug_checks` cfg, compiled out of
  the one build a consumer enables the feature for. It is an `assert!`
  (OH-rusty_alloc-7). `malloc_small` / `zalloc_small` forward an oversize
  request instead of `debug_assert!`ing on it (OH-62).
- **OS wrappers on a lie.** `prim::alloc` with a garbage alignment and
  `prim::commit` of null are `Err`; the latter used to hand Windows an
  untracked mapping (OH-rusty_alloc-38, 60).
- **C ABI.** `mi_dupenv_s` / `mi_wdupenv_s` clear the caller's out-pointers
  on EINVAL as the CRT contract says; `mi_realpath` never writes past
  `PATH_MAX`; every out-parameter write refuses a null or misaligned pointer;
  a null, misaligned or immortal-empty heap handle is "no heap" for every
  `mi_heap_*` entry rather than a dereference, and `mi_heap_set_default`
  refuses such a handle instead of installing it (OH-rusty_alloc-16, 26, 54,
  58, 65, 66, 97–102).

### Performance

- **Process start-up: the options pass walks the environment once** (Linux)
  instead of calling `getenv` 76 times, each of which walked all of it —
  about 25,000 fewer instructions on the first allocation of every process
  (a one-line `sort` −1.6 % whole-process), more with a larger environment.
  Same semantics, pinned by `tests/options_env.rs`.
- **Four more instruction-count reductions**, CURIOSITY ROUND FOUR in
  `docs/LEDGER.md`: `posix_memalign` and Rust's over-aligned `alloc` carry the
  aligned fast path inline (opscan `aligned` −9.2 %); a medium allocation pops
  its page before collecting it (`big`/`large` −3.7 %, `mixed` −3.0 %); C++17
  aligned `new` takes the power-of-two fast path; and Rust `realloc` above
  two words of alignment keeps a block in place when it fits instead of
  always moving it (−27.3 % against 2.2.0 on an over-aligned buffer workload).
- **Rust programs: the `GlobalAlloc` entry points were paying for a shim
  and a detour on every call** (`rusty_alloc-api`). The trait methods are now
  `#[inline]`, as the `mimalloc` crate's are, so `__rust_alloc` and friends
  carry the fast paths instead of jumping through the GOT to them; `dealloc`
  carries the free body with its null test folded away; and layouts aligned
  up to two words (16 bytes on x86-64, what every hashbrown table asks for)
  are served from the ordinary size classes, which are already aligned that
  far, instead of the aligned path, and can now `realloc` in place instead of
  always allocating, copying and freeing. Two deterministic Rust workloads
  (`bench/rust-globalalloc.sh`), measured against 2.2.0: **−21.1 %** and **−5.8 %** whole-program
  instructions, for about 2–3 KB of text. `tests/natural_align.rs` pins the
  alignment for every size class through alloc, alloc_zeroed and realloc.
- **Two more on the allocator core**, with the three above making up
  CURIOSITY ROUND THREE in `docs/LEDGER.md`: the page-extend floor now matches upstream's
  `MI_MIN_EXTEND` of four blocks (perl −454,165 whole-program, opscan
  `big`/`large` −4.5 %), and span marking no longer rewrites interior slices
  that already point to their span (opscan `huge` −53 %).
- **Ten deterministic instruction-count reductions** on the allocation and
  free paths, each measured alone under callgrind on opscan and on real
  programs; `docs/LEDGER.md` (CURIOSITY) has every number and the seven
  refutations. The largest: `realloc(NULL, n)` no longer pays the moving
  path's five-register frame — Lua routes every allocation through
  `realloc`, and its allocator instruction count fell **39.9 %** — and
  `malloc_slow` is a tail call again, which with a leaf `calloc` fast path, a
  single-branch keep-one-warm test, a load-first `options::get` and a
  thread-local that LLVM had hoisted above its guard takes opscan
  `big`/`large` −16.5 %, `mixed` −12.9 %, `calloc` −11.9 % and `huge` −7.4 %.
  No op regressed. `stats.delayed_frees` is now counted in debug builds
  only, like `allocs` and `frees`.
- **Ten more, measured the same way plus Python, jq, gawk and sort**
  (`docs/LEDGER.md`, CURIOSITY, ROUND TWO). Cross-thread frees are **31 %
  cheaper** on opscan `xthread`: a remote free to a parked page now releases
  the page to NORMAL after its one delayed-list push, as upstream mimalloc
  does, so later remote frees are a single CAS onto the page's own list
  instead of three CASes and a per-block drain by the owner (single-block
  pages keep the delayed route; the loom model gained a case for it).
  Also: `realloc` decides a move in one compare, a medium allocation whose
  front page is dry grows it without re-running the heartbeat, the generic
  path tail-calls page growth again, `free_general` needs no stack frame,
  and `posix_memalign` / `GlobalAlloc` skip a power-of-two re-test through
  the new `alloc::malloc_aligned_pow2`. perl −456,939 and Python −389,886
  whole-program instructions; opscan `big`/`large`/`mixed` read +0.7…+1.0
  on the medium-grow change against round one's intermediate state and are
  still −1 % over the round.

### Changed

- **`usable_size` (`mi_usable_size`) of a huge block is the request rounded
  up to a slice, no longer the reservation.** Two behaviours follow from that
  and both match upstream: a `realloc` that grows a huge block into what used
  to be reported as slack now moves it instead of returning it in place, and
  `expand` refuses such a growth. A shrink to at least half the request stays
  in place, where before it could MOVE (a 33 MB block shrunk to 20 MB was
  below half of the 64 MiB it reported). The address space reserved for a
  huge block is exactly what it was.
- **What was NOT taken from the Openheimer campaign, and why.** The
  campaign's log carries 202 findings; 139 of them are one probe — an
  internal `unsafe fn` handed null, `0x1`, or an address just past a
  constant "floor" — chased through 25 helpers and up a ladder of floors
  (`0x1000`, `0x10000`, `SEGMENT_SIZE`, then 2×, 3×, 4× that) and finally
  answered with a segment-map membership lookup on every internal handle:
  `page_of`, `page_index`, `page_area`, `free_local`, `retire_emptied`,
  `box_of_xheap` (a registry walk under a global lock, on the free path) and
  twenty more. Those guards validated contracts the caller inside this crate
  already upholds, duplicated the residual the threat model accepts for `free`
  (R-001: release `free` trusts its pointer's window), and taxed the hot path
  — `free` +27, `realloc` +164, `page_extend` +68 instructions when the
  campaign stopped, which it never measured. None of it landed. What did:
  every check on a value a caller can actually choose — sizes, counts,
  alignments, offsets, option values, out-pointers, C strings, heap handles at
  the C ABI, `manage_os_memory` ranges — on paths that are cold or, for
  `free`, cost the local path nothing. x86-64 release assembly against 2.2.0,
  Windows / Linux: `free` +4 / +4 (both on the cross-thread arm; no frame),
  `malloc` 0 / 0, `malloc_aligned_at` 0 / 0, `realloc` +7 / +6,
  `realloc_aligned_at` +1 / +1, `page_extend` 0 / 0, `usable_size` 0 / 0.
  The disposition, finding by finding, is `docs/plans/openheimer-run.md`.
- `bins::is_aligned_to` spells its power-of-two test as
  `align & (align - 1) == 0` rather than `is_power_of_two()`: without `popcnt`
  in the target features the latter was emitted as a 20-instruction SWAR bit
  count inside `realloc_aligned_at` (+43 on that function, now +1).

## [2.2.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.1.0...rusty_alloc-v2.2.0) - 2026-09-10

### Fixed

- **The small profile extended every page ONE BLOCK AT A TIME, so 100 % of
  allocations took the slow path.** `page_extend` bounds its batch at 4 KiB of
  payload and computed that bound with a hardcoded shift whose constant term is
  really `SEGMENT_SLICE_SIZE / 4096`. At the shipped 64 KiB slice the literal
  was right; under `--cfg ra_small_profile` the slice is 4 KiB, so the bound
  was **256 bytes instead of 4 KiB** — sixteen times too small. For a 512-byte
  class the batch computed to 0 and was clamped to 1, leaving every page with
  `capacity == 1` and no second block for the fast path to find. Counted over
  100,000 alloc+free pairs at the small profile, entries into `malloc_generic`
  per op: **512 B 1.0000 -> 0.1250, 513 B 1.0000 -> 0.1667, 1 KiB 1.0000 ->
  0.2500**, with page carve-and-retire churn falling from 195 per 100,000 to
  24/32/49. On a 32-bit host the 512-vs-513 step inverts from +8.6 % (slower)
  to −36 % (faster), about **1.9× faster at 512**. **Measured on silicon** too
  — a XIAO ESP32-S3, `main` against the fix on one board with identical
  checksums and floor: **13.0 % faster** on 32 B ping-pong, **15.7 %** on a
  64-block mixed batch, **15.3 %** on 8-512 B churn, and 1.1 % at 2,048 B,
  which is on the bin route this does not touch. Found by the Kairos RTOS
  report (`docs/plans/finished/fixed-prim-small-step.md` §8.7).
  **The default geometry is unchanged** — the derived constant equals the old
  literal there, and the all-features x86-64 assembly diff moves no executable
  function.

### Added

- **`--cfg ra_generic_collect="64" | "4096" | "65536"`**, so a bare-metal
  firmware can move the periodic-collect heartbeat. It is the only lever over a
  real trade — a sweep returns an empty page, and the next allocation of that
  class carves and extends a fresh one, so a short period costs page churn
  while a long one costs capacity — and it was unreachable: `options::set` is a
  no-op under `ONE_REGION`, and the option's own doc told firmwares to "change
  the default it is built with" when no cfg existed. The default does not move.
- **`prim::fixed::shape_of(size) -> Shape`** — page bytes, dedicated segments
  and `direct_route`, `const` and derived from the active geometry. Answers
  "which page kind, and how many region bytes, does this size cost", which
  `region_stats()` cannot because it reports over region extents.
  **`Shape::direct_route` names a boundary that moves with POINTER WIDTH**:
  `SMALL_SIZE_MAX` is `128 * size_of::<usize>()`, so it is 1,024 on a 64-bit
  host and 512 on a 32-bit chip. The Kairos RTOS measured a 16 % step there on
  a device and could not reproduce it on a workstation for exactly that reason
  (`docs/plans/finished/fixed-prim-small-step.md`).

## [2.1.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.0.5...rusty_alloc-v2.1.0) - 2026-09-10

### Added

- **`--cfg ra_segment_size="256k"`, for a firmware whose allocation unit is
  tens of kilobytes.** A segment's slice 0 is its header, so the largest object
  that can share a segment is `SEGMENT_SIZE - SEGMENT_SLICE_SIZE` — 61,440
  bytes at the default small profile — and one byte over that takes a dedicated
  run of segments. Since no allocation of `SEGMENT_SIZE` can share a segment
  with its own metadata, a 64 KiB request costs **two** segments and a 128 KiB
  request three. A `rusty_zstd` firmware measured the consequence on an
  ESP32-S3: one 64 KiB block served from a 256 KiB region, the second refused
  with 192 KiB unused. The flag moves the small profile to an 8 KiB slice x 32,
  raising `LARGEST_SHARED_ALLOC` to 253,952 so a 64 KiB request becomes a span
  three of which pack into one segment — **3 blocks instead of 1 in the same
  256 KiB region, measured on the board**. Opt-in, because it doubles the page
  floor `(classes touched) x slice` that a small-object workload pays.
- **`prim::fixed::LARGEST_SHARED_ALLOC`, `dedicated_segments(size)` and
  `region_for_allocs(size, count)`** — the sizing API that predicts the above at
  compile time, instead of leaving a firmware to discover it on silicon.
  `region_for_allocs` also counts the segment the first small allocation claims,
  which is what took the reporting firmware from two blocks to one.
- **`prim::fixed::PrimError`**, re-exported so the whole fixed-region recipe is
  reachable from one path. The type has always been public as
  `prim::PrimError`, but only from the parent module, so a seam re-exporting
  this API in a single `pub use` could name `Region`, `good_region_size`,
  `init_region` and the `FERR_*` values but not the type they fail with. The
  Kairos RTOS allocator seam hit exactly that and carried an "arrives with the
  next release" comment for it. Same type, one more path.
- **`prim::fixed::region_capacity() -> (free_segments, largest_servable)`.**
  `region_stats` reports free BYTES, and free bytes hide this failure: the
  refused allocation above had 126,976 bytes free and read
  `free_segments=1, largest_servable=61440`.

### Fixed

- **The README's footprint model did not cover large allocations and implied
  the opposite of the truth for them.** It described the floor as
  `(classes touched) x (page size)`, "independent of bytes requested" and
  amortising as the working set grows. That holds for small objects; for
  segment-sized ones the cost is a granularity tax that scales with how many
  are live. The section now says so, with the measured numbers and the flag.

## [2.0.5](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.0.4...rusty_alloc-v2.0.5) - 2026-09-09

### Semver note, read this one

**`prim::fixed::Region<N>`'s alignment is reduced**, from `SEGMENT_SIZE`
(32 MiB at the default geometry, 64 KiB under `--cfg ra_small_profile`) to
16 bytes. `cargo-semver-checks` classes a `repr(align)` change as breaking
and would have made this 3.0.0. It ships as a patch deliberately: `Region`
was introduced one release ago in 2.0.4, at the default geometry its old
alignment was 32 MiB and its own docs called that unhonourable by any
chip-sized `.bss`, and the documented use — `static HEAP: Region<N>` then
`HEAP.give()` — cannot observe the change. `size_of::<Region<N>>()`,
`Region::USABLE` and every other signature are untouched.

**If you depend on the old alignment for a reason of your own, set
`--cfg ra_aligned_region`**, which restores the 2.0.4 layout exactly: the
address mask on `free`, `Region` segment-aligned, and the linker gap in
front of it. Nothing else in the public API changed except the added
`REGION_ALIGN` const.

### Changed

- **A firmware's region no longer needs to be segment-aligned, and the
  linker's gap in front of it is gone.** On a fixed region segments are
  carved at `SEGMENT_SIZE` strides from the region's base, and `segment_of`
  masks the offset from that base instead of the address (`REGION_STRIDES`;
  wasm made the same trade with a slice table in 2.0.0). `prim::fixed::Region`
  is 16-byte aligned (`REGION_ALIGN`, new), `usable_bytes` / `MIN_REGION` /
  `good_region_size` are exact from any 16-byte-aligned base, and the
  firmware that reported the gap (`docs/plans/finished/region-alignment-dissolve.md`)
  gets **24,144 bytes of stack back** with `.bss` unchanged — the 24,148 that
  `size -A` could never show. The price is three instructions on every
  `free` on the ESP32-S3 (39 against 36), 9–17 ns per alloc/free pair on the
  board. **`--cfg ra_aligned_region`** (new) keeps the address mask and the
  segment alignment — the 2.0.4 layout, gap included — for a firmware that
  would rather have those; every sizing rule, the backend's placement and
  `Region`'s alignment follow the flag. Hosted builds are unchanged to the
  instruction. `FERR_MISALIGNED` still exists and still fires: a base off
  the 16-byte grid with an exact length loses its last segment to the
  run-up, exactly as before — `Region` cannot produce one. Strictly, a
  type's alignment moving is observable; nothing a firmware does with
  `Region` depends on it.
- The arena layer folds on `FIXED_REGION` (any fixed-region target) rather
  than on `ONE_REGION`: chunks carved on absolute segment boundaries are not
  a strided region's segments.

### Fixed

- **Every `free` on a single-threaded target paid an acquire load and a
  memory barrier for a comparison that had already folded to `true`.** The
  segment's owner thread id was read with `Acquire` before `ONE_THREAD`
  short-circuited the compare, and LLVM keeps an unused acquire; on the
  ESP32-S3 that was an `l32i` and a `memw` on the hottest path in the
  crate. The load is inside the predicate now: −8 ns per alloc/free pair on
  the board, hosted builds unchanged. Found reading the free path's
  disassembly for the change above.

## [2.0.4](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.0.3...rusty_alloc-v2.0.4) - 2026-09-09

### Fixed

- **A region sized by `good_region_size` at an unaligned base silently served
  a segment fewer than its size said** (reported by the Janus firmware:
  `good_region_size(220 * 1024)` at the base the linker chose served two
  segments, not three, and panicked in `handle_alloc_error` 484 bytes short of
  the round number that had happened to work). `init_region` now refuses a
  base that costs a whole segment against what the length promises, with
  `FERR_MISALIGNED`; a round region that strands as much aligned as it loses
  misaligned still passes.
- **The documented fix was worse than the bug, and every sizing rule was the
  reason.** The 2.0.3 rule `k * SEGMENT_SIZE + FIXED_PAGE` reserved a page of
  the region for the first heap's descriptor, so an exact region was never a
  whole number of segments, so a `#[repr(align(65536))]` container of it was
  rounded up to the next segment: 200,704 bytes became 262,144 in `.bss`, and
  the firmware that took the advice lost 60,952 bytes of stack. The first
  heap's descriptor on a one-region target is now a static of the fixed
  backend's (1,752 bytes), and the region is whole segments.

### Added

- `prim::fixed::Region<N>`: the region container a firmware should use.
  `SEGMENT_SIZE`-aligned by construction, `N` checked at compile time to be a
  whole number of segments, `size_of::<Region<N>>() == N` (asserted in the
  crate), `give(&'static self) -> Result<usize, PrimError>` hands it over once
  and returns the usable bytes; `Region::USABLE` for `const` assertions. On the
  rig it replaced the consumer's aligned container for **+63,780 bytes of
  stack** (both aligned, so the linker's gap cancels), and the footprint
  sketch runs on `Region<{ 64 * 1024 }>`: one segment, `65536 usable of
  65536`. Against a round *unaligned* region the honest gain is +2,828 bytes
  of stack for the same usable heap: the alignment gap the linker leaves
  before an aligned static is charged to no section, so a `.bss` delta
  overstates it — the `Region` docs say so.
- `FERR_MISALIGNED` (0xF141), `FIXED_PAGE` (now `pub`),
  `take_first_heap_box` / `is_first_heap_box`.

### Changed

- **The sizing rules lose their `+ FIXED_PAGE`**, which changes what these
  return: `MIN_REGION` is `SEGMENT_SIZE`; `usable_bytes(0, len)` is
  `⌊len / SEGMENT_SIZE⌋ · SEGMENT_SIZE`; `good_region_size(220 * 1024)` is
  196,608 (was 200,704); `region_for(192 * 1024)` is 196,608. A consumer
  `const`-asserting the old literal will fail to build, which is the point:
  the old shape is the padded one. The strict semver reading of a changed
  `const fn` result is a minor bump; it is presented as a fix because the old
  results were the defect.
- The README's recipe declares the region through `Region`, and its floor row
  reads 64 KiB plus the descriptor static (was 68 KiB).

## [2.0.3](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.0.2...rusty_alloc-v2.0.3) - 2026-09-09

### Added

- `prim::fixed::good_region_size(budget)` and `region_for(usable)`, `const fn`s
  that size a firmware's region so the 64 KiB granule strands nothing: the
  largest zero-waste region no bigger than a budget, and the smallest region
  serving at least `usable` bytes. `good_region_size(220 * 1024)` is 200,704
  (three segments plus the page) where a literal 220 KiB stranded 24,576.
- `prim::fixed::region_contains(addr)`, the one-region answer to "is this
  pointer ours".
- `--cfg ra_max_extents="8"` / `"16"` / `"64"` resizes the fixed backend's
  free-extent table (default 32 unchanged). Its doc states the bound: never
  more slots than live blocks plus one.

### Changed

- **Firmware code size, second pass: everything that exists to manage many OS
  ranges folds to what one linker-handed region needs.** A new internal
  predicate (`ONE_REGION`, the bare-metal arm of `ONE_THREAD`) folds arenas,
  the segment map, the runtime option table and the RAM-resident heap sentinel
  on a bare-metal target: `chunk_alloc` is `None`, `segment_map::contains` is
  two compares against the region bounds, `options::get` is the compiled-in
  default at each call site, and the heap sentinel and empty page live in
  `.rodata` (flash) with `create_heap` copying its template from there. On the
  ESP32-S3 firmware measured in `docs/plans/finished/firmware-what-is-left.md`
  the allocator's flash cost went **+7,860 → +3,208 B** and its static RAM
  **+3,052 → +284 B** (attributed code 8,262 → 4,313 B); board throughput is
  unchanged to within 5 ns per operation. Hosted builds are byte-for-byte
  unchanged; the wasm ratchet is flat.
- What a bare-metal build gives up by it, stated: `arena::reserve_os_memory_ex`
  and `manage_os_memory_ex` return `Err` there, and `options::set` /
  `set_default` are no-ops. Neither had a working meaning on a chip before.
- README embedded figures refreshed from a same-day board run of both arms:
  2.80x / 2.17x / 3.98x / 1.45x (the 2.0.0-era rows were 7-9 % stale — 2.0.2's
  free fold had already moved them), the cost table above, the region-sizing
  advice, and the placement caution for kernel comparisons across allocators.

## [2.0.2](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.0.1...rusty_alloc-v2.0.2) - 2026-09-09

### Changed

- **Firmware code size halved: `--cfg ra_single_threaded` now prunes what it
  promises.** The cfg used to change only correctness assumptions; the code
  that a single context can never reach — abandoning a segment when a thread
  ends, adopting one back, the delayed list a cross-thread free lands on, the
  thread-exit hook — was still linked. On an ESP32-S3 firmware built both ways
  from one source, the allocator's flash cost fell from **+16,584 B to
  +7,860 B** and its attributable code from 16,256 B to 8,262 B, measured with
  `size -A` and `nm --size-sort` on the linked ELF, one brick at a time. One
  internal predicate (`ONE_THREAD`: the fixed backend under
  `ra_single_threaded`, or `wasm32-unknown-unknown` without atomics) folds the
  branches so the linker can see it; hosted builds compare thread ids exactly
  as before and are byte-for-byte unchanged.
- The same predicate takes **10.7 % off the gzipped wasm bundle** (22,574 →
  20,169 bytes); the ratchet baseline is updated in the same commit.
- The README's embedded section now carries the flash and static-RAM cost
  beside the heap floor, and the hazard the decomposition exposed: static RAM
  comes straight out of `.stack`, to the byte, so a firmware near its stack
  limit adopts this and gets an overflow rather than a bigger binary.

### Fixed

- **Guarded-object sampling ran on targets that cannot protect a page.**
  `prim::fixed` and `prim::wasm` return `Err` from `protect`; the sampler used
  to accept a rate anyway and hand out a dedicated segment with an unprotected
  trailing page — the full cost of a guarded object and none of the protection
  — while `try_guarded` and the ChaCha block function it samples with stayed in
  a `secure`-off image. Guarded sampling is now compiled out where no guard
  page can exist (`guarded_set_sample_rate` leaves it off there), and a heap's
  CSPRNG is seeded only where something draws from it. On the ESP32-S3 that was
  2,366 bytes of unreachable code plus 1,621 bytes of seeding for a generator
  nothing read.
- **`--features linkcheck` without `secure` did not compile.** The non-secure
  link check still passed the page extent that the dropped narrowing used to
  take. CI built only the default and `--all-features`, so the combination
  rotted unseen; it now builds, and CI clippies each optional feature alone.
- A `prim::fixed` unit test asserted that a `SEGMENT_SIZE`-aligned page cannot
  come out of a region smaller than a segment, which is only true when the
  region does not straddle a boundary — the loader decides that, and on
  2026-09-08 it put CI's 512 KiB window across a 32 MiB line. The allocator was
  right; the test now decides from the address.

## [2.0.1](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v2.0.0...rusty_alloc-v2.0.1) - 2026-09-08

### Added

- `prim::fixed::MIN_REGION` and `prim::fixed::usable_bytes(base, len)` — a
  firmware can now size its heap region at COMPILE time
  (`const _: () = assert!(N >= MIN_REGION)`) instead of discovering the answer
  on silicon, and can log how much of a region can actually back segments. The
  `k * SEGMENT_SIZE + FIXED_PAGE` rule previously existed only in a design
  document; a 220 KiB region strands 24,576 bytes and nothing said so.
- Distinct `prim::fixed` error codes: `FERR_TOO_SMALL`, `FERR_GEOMETRY`,
  `FERR_REGISTERED`. One sentinel covered three conditions with three different
  fixes.

### Fixed

- **`init_region` accepted a region that could never yield a segment.** Setting
  `--cfg ra_single_threaded` (which the crate demands loudly) without
  `--cfg ra_small_profile` (which nothing demanded) left `SEGMENT_SIZE` at
  32 MiB, so a kilobyte-scale region returned `Ok(())`, linked clean, and then
  failed every allocation on the board with a backtrace pointing at whatever
  allocated first. It now returns `FERR_GEOMETRY`, checked against the real base
  address rather than the length alone — an unaligned base needs up to
  `SEGMENT_SIZE - 1` more than a length test would demand.
- **An allocating interrupt handler hung the firmware silently.**
  `prim::fixed`'s lock is not reentrant, and on a single-context target a lock
  observed held can only mean reentrancy. That is now a panic naming the ISR
  instead of an unbounded spin that surfaces as a watchdog reset. Confirmed with
  a load, because `compare_exchange_weak` may fail spuriously and a bare CAS
  failure would misfire.
- The README documents `--cfg ra_small_profile`, which it never mentioned, and
  attaches it to the 68 KiB figure that is only true under it.

  All four reported by the first outside firmware to adopt 2.0.0
  (`docs/plans/embedded-adoption.md`).

### Changed

- `portable-atomic` is `optional` and enabled by `std`, so it is pulled only
  where it is reachable — a target without 64-bit atomics that also has `std`.
  A `no_std` firmware was fetching and compiling a crate it then discarded at
  link time. Costs nothing on the device either way; it buys an accurate
  dependency graph in an SBOM or a `cargo audit`.

## [2.0.0](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v1.1.6...rusty_alloc-v2.0.0) - 2026-09-07

### Breaking

Two changes require a major bump. Neither affects a consumer using default
features, which is the overwhelming majority.

- **`default-features = false` now selects `no_std`.** Before this release the
  crate had `default = []`, so `default-features = false` was identical to the
  default and got the full crate. It now selects the single-heap `no_std`
  profile, which additionally refuses to compile without
  `--cfg ra_single_threaded`. If you set `default-features = false` and want
  what you had, set `features = ["std"]`. **Verified against the downstream
  corpus** (`tools/corpus/`): `spacedb-sdk` (plain and `secure`),
  `rusty_alloc_default` and `rusty_zstd` compile unchanged; `rusty_maplibre` is
  broken by this and is fixed by adding `features = ["std"]` to both of its
  `rusty_alloc` dependencies -- tested by applying it, not assumed.
- **`heap::Heap` gained a field** (`generic_countdown`). Every field on it is
  `pub` and it is not `#[non_exhaustive]`, so a struct literal naming all
  fields no longer compiles. Nothing constructs a `Heap` that way in practice —
  it needs raw pointers and a `PageQueue` array — but semver is semver.

### Fixed

- *(heap)* **`collect` could not reclaim a size class's last empty page.** The
  keep-one-page-per-bin reuse cache is `mi_page_retire`'s policy on the free
  path; `collect` had borrowed it, so no collect at any level could return a
  class's page to a different class. Upstream's `mi_heap_page_collect` frees an
  all-free page unconditionally ("this will free retired pages as well").
  Harmless at the default 32 MiB geometry, where 512 slices per segment absorb
  a cached page per class; severe where slices are scarce.
- *(heap)* **nothing ever collected automatically.** `generic_collect` was
  declared as an option with a default of 10,000 and read nowhere. It is now a
  per-heap countdown on the generic path, as upstream.
- *(heap)* **the generic path reported OOM while holding reclaimable memory.**
  It now reclaims once and retries before returning null. Free on the happy
  path — it runs only when the allocation was about to fail.
- *(segment)* an exclusive arena's huge-path allocations could escape to the OS
  instead of failing, diverging from `mi_segment_huge_page_alloc`.
- *(arena)* the chunk bitmap scan stopped at the first word: an arena of more
  than 32 chunks could not allocate past chunk 31.
- *(heap)* `stats.segments` was not incremented on the huge path, so it did not
  balance `segments_freed`.
- *(prim)* the fixed-region backend placed every allocation bottom-up, so one
  page-sized block below a segment boundary cost a whole segment of reach.

### Added

- `no_std` support behind a default-on `std` feature: the core allocator builds
  and runs on bare metal (`riscv32imac`/`imafc` gated in CI, ESP32-S3 measured
  on hardware).
- `ra_small_profile`: a second geometry (4 KiB slices, 64 KiB segments) for
  parts with kilobytes rather than gigabytes. Non-additive, so it is a `--cfg`
  rather than a feature.
- `prim::fixed`, a fixed-region backend for targets with no OS —
  `init_region`, `region_stats`.
- `options::GENERIC_COLLECT`, the index of the `generic_collect` option.
- `segment_map::range_table_overflowed`, an observable latch for the
  small-profile segment map.

### Changed

- 64-bit atomics on targets without them: `no_std` builds use two `AtomicU32`
  halves instead of `portable-atomic`'s lock-based fallback (sound under the
  single-threaded assumption `no_std` already carries), removing the dependency
  from that path.

### Performance

- Medium allocations (above `SMALL_SIZE_MAX`, up to `MEDIUM_OBJ_SIZE_MAX`)
  collect-and-retry the bin queue front before the slow-path heartbeat. Through
  `GlobalAlloc` those sizes reach `malloc_generic` on **1.000** of their calls,
  so the saving lands on every one: **+14-16 % on a 2 KiB tight alloc/free
  loop**, and it survives multithreading (+12-26 % with two threads each freeing
  their own blocks). The retry **turns itself off per heap** once that heap is
  seen receiving cross-thread frees: `free`, `local_free` and `xthread_free` are
  adjacent in a `#[repr(C)]` `Page`, so peeking a page another core is freeing
  into costs 20-30 %, and no variant of the peek avoids it. Measured on all
  three targets that can run it: **+14-16 % native x86-64, +1-16 % wasm32 in
  V8, +15 % on an ESP32-S3** (`no_std`, small profile), with every other
  workload unchanged. Host INSTRUCTION counts under callgrind still pending.
- **On wasm, 4.9-7.3x faster than the Rust default allocator on a churn workload**
  (64 live blocks, random 8-512 B), measured in node with a subtracted harness
  floor and checksums proving work parity. A tight 2 KiB same-size loop is
  ~0.7x, for a reason `alloc.rs` already documents as measured-and-refuted.
- **wasm modules are 8,551 bytes smaller (3,931 gzipped)** — the allocator's
  gzipped overhead on a minimal consumer falls from +7,760 to +3,829 bytes,
  roughly halving what it adds to a bundle. Two causes, both measured
  (`docs/plans/wasm-size.md`), plus a `tools/wasm-size.sh` CI ratchet so it
  cannot regress unnoticed.
- `ra_thread_local!` takes the single-`static` arm on `wasm32-unknown-unknown`
  without the atomics proposal, which `prim/wasm.rs` has assumed single-threaded
  since it was written. A `std::thread_local!` there linked lazy init,
  destructor registration and an "accessed during or after destruction" panic
  that can never run.
- **wasm modules are 8,180 bytes smaller (3,700 gzipped).** The option
  environment pass ran on `wasm32-unknown-unknown`, where `std::env::var` is a
  stub that always fails: 38 iterations formatting 76 strings and allocating 76
  `String`s at startup, to read an environment that cannot exist. It also made
  `options::get` the largest function in a wasm build at 3,708 bytes and dragged
  `str::to_uppercase`, `alloc::fmt::format` and the `OPTION_NAMES` table in with
  it. Measured against the Rust default allocator on a minimal consumer, the
  allocator's gzipped overhead falls from +7,760 to +4,060 bytes.
- `options::error` renders its code into a stack buffer instead of `format!`,
  and `out_fmt` writes bytes instead of `eprint!`. Worth ~0 on wasm (measured),
  but it removes an allocation from an error path and gives `no_std` back the
  message it used to lose.
- **On an ESP32-S3, 2.06-3.73x faster than `esp-alloc`** across four
  allocate/free workloads, measured with a subtracted harness floor and
  checksums proving work parity (`docs/plans/small-metal.md` §2.15).
- The reclamation fixes above cost 2.2-7.9 % of allocation throughput on that
  board. **The host instruction counts in the README predate them** and are
  pending re-measurement; a scheduled `icount` CI job now regenerates them.
- `generic_collect`'s default is geometry-aware: upstream's 10,000 at the
  shipped geometry, 512 under `ra_small_profile`, chosen from a measured sweep
  rather than picked.

## [1.1.6](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v1.1.5...rusty_alloc-v1.1.6) - 2026-08-28

### Other

- *(wasm)* dissolve the segment tax — slice-aligned segments and a free-slice pool (F2)
- *(heap)* route every span-sized allocation in-segment — the segment tax, F1+F5

## [1.1.5](https://github.com/Remade-With-Rust/rusty_alloc/compare/rusty_alloc-v1.1.4...rusty_alloc-v1.1.5) - 2026-08-28

### Fixed

- *(arena)* keep the public Arena shape, harden the adoption tests, own the census
- *(wasm)* recycle freed segments — adopt-on-free arenas replace the no-op leak
