[![crates.io](https://img.shields.io/crates/v/rusty_alloc.svg)](https://crates.io/crates/rusty_alloc)
[![docs.rs](https://img.shields.io/docsrs/rusty_alloc)](https://docs.rs/rusty_alloc)
[![CI](https://github.com/remade-with-rust/rusty_alloc/actions/workflows/ci.yml/badge.svg)](https://github.com/remade-with-rust/rusty_alloc/actions)
[![license](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![remade with rust](https://img.shields.io/badge/remade--with--rust-portfolio-orange.svg)](https://github.com/remade-with-rust)

### In The Wild with 130,396 Active Installs (6 hour Issue response, 72 hour Issue closure)
> [MATA Network](https://mata.network) uses `rusty_alloc` as their distributed cloud unified allocator
> deploying across Windows, MAC, Linux, Android, iPhone, WASM, and ESP-32 for Home devices.
> This diverse ecosystem is battle testing our code base in every environment for performance,
> and security.

> [RAG Converter](https://ragconverter.com) uses `rusty_alloc` as the allocator in wasm.
> It makes personal and work files AI-readable without them leaving the machine:
> the whole conversion runs as WebAssembly in the browser tab, with nothing
> uploaded and nothing to install.

> [DLDeploy.com](https://DLDEPLOY.COM) uses `rusty_alloc` as their allocator to deploy
> ESP-32 devices via WASM, but also within the ESP-32 devices as a memory allocation alternative
> to malloc() and free(), improving performance by over 23% while eliminating memory safety issues.

> [Rusty_JSON_Turbo](https://github.com/Remade-With-Rust/rusty_json_turbo) is a Serde fork, and saw a 54% top speed increase by implementing
> `rusty_alloc`.

# rusty_alloc

## The world's first unified allocator, remade in Rust.

**One allocator, one codebase, every target you ship to**: Linux, macOS and
Windows servers, desktop apps, the browser (WebAssembly), and bare-metal
microcontrollers. It replaces mimalloc, jemalloc, glibc `malloc`, `dlmalloc`
and `esp-alloc`, each on its home turf, with one pure-Rust dependency: no C
toolchain, no emscripten, no per-platform allocator to qualify.

```toml
[dependencies]
rusty_alloc-api = "2.5"
```

```rust
#[global_allocator]
static ALLOC: rusty_alloc_api::RustyAlloc = rusty_alloc_api::RustyAlloc;
```

## Against every allocator it replaces

Every number below is measured and reproducible from this repository. **The
losses are in the table too**, because you should know where the trade-offs
are before you ship.

| platform | replaces | result | trade-off |
|---|---|---|---|
| **Linux servers & CLIs** | mimalloc | allocator's own instructions **0.52× / 0.81× / 0.83×** on lua / perl / sqlite; whole program 0.96–1.00× | lead is widest in the allocator and narrowest across a whole program, because most instructions in a real program are not the allocator |
| **Linux** | jemalloc | whole program **0.84× / 0.89× / 0.98×** | — |
| **Linux** | glibc `malloc` | whole program **0.81× / 0.81× / 0.99×** | — |
| **Rust applications** | the default allocator path | **up to 27 % fewer whole-program instructions** vs rusty_alloc 2.2.0 via a dedicated `GlobalAlloc` fast path | short-lived-thread workloads: only 0.8 % |
| **Windows & macOS** | system heap | same codebase and fast paths, full test suites on each release | freed memory stays committed by default, as in mimalloc: one consumer read 461 MB retained where the Windows heap fell back to 4 MB; set `RUSTY_ALLOC_PURGE_DELAY` to return it |
| **Browser (wasm32)** | `dlmalloc` | churn workload **4.9–7.3× faster**; adds **+2,435 bytes gzipped** to a minimal module | a 2 KB tight alloc/free loop runs **0.55–0.83×** as fast as dlmalloc; small tight loops within noise |
| **Microcontrollers (ESP32-S3)** | `esp-alloc` | **2.1–3.9× faster** on silicon, flat capacity under churn | needs a **64 KiB** RAM floor vs 8 KiB; held 21 size classes at once vs 24; **357 NULLs** in 50,000 hostile churn allocations vs 0; refuses 64 KiB-aligned requests |

**A double free aborts instead of corrupting**, on the local and cross-thread
paths, where upstream mimalloc accepts it silently in release builds.

## Built for commercial use

- **Permissive MIT licence.** No GPL, no LGPL, no C anywhere in the dependency
  tree.
- **In production** across the Remade With Rust and Mata Network portfolio, with
  27,892 active installs. SpaceDB and rusty_zstd validate every release against
  their full test suites, and the Silesia corpus compresses byte-identically
  on the allocator.
- **Hardened**: 14 of 15 v1.0.0 security gates met, Miri-clean, a loom-verified
  cross-thread protocol, every `unsafe` block documented and ratcheted, and
  opt-in `secure` mode with encrypted free lists for hostile input. Details in
  [Security](#security).
- **Stable API**: frozen since 2.0 and following semver, with every release
  checked by `cargo-semver-checks`.
- **Deterministic evidence**: performance claims come from exact instruction
  counts, not a noisy stopwatch. Every comparison names its harness in
  `bench/`.

> **Current release: `2.2.1`.** The API is stable and follows semver.
> Upgrading from 1.x with `default-features = false`? Add
> `features = ["std"]`, since that flag now selects the bare-metal profile. The
> release history is in `CHANGELOG.md`.

## Performance (deterministic instruction counts)

Instructions retired under callgrind, x86-64 Linux, `LD_PRELOAD`. perl and
sqlite repeat to the instruction with the hash seed pinned; **lua does not —
its seed is not pinnable from the environment and it moves ~0.26% run to run**,
so read lua as indicative and the other two as verdicts. Real programs,
WHOLE-PROGRAM instructions:

| workload | vs mimalloc | vs jemalloc | vs glibc |
|---|---:|---:|---:|
| lua | **0.962** | **0.835** | 0.813 |
| perl | **0.988** | **0.889** | 0.810 |
| sqlite | **0.995** | **0.976** | 0.988 |

Those are whole-program ratios, and they understate the allocator by design,
because in a real program most instructions are not the allocator. The same
runs, decomposed:

| workload | allocator share | **allocator-only ra/mi** | whole program | floor if our allocator cost ZERO |
|---|---:|---:|---:|---:|
| lua | 3.3% | **0.44** | 0.962 | 0.93 |
| perl | 2.7% | **0.68** | 0.988 | 0.96 |
| sqlite | 1.2% | **0.70** | 0.995 | 0.98 |

Allocator-only Ir is summed by OBJECT from the raw callgrind file
(`bench/icount-arms.sh`), so code inlined from any source file counts. Measured
2026-11-12 (2.5.0) against the mimalloc v2.4.5 oracle build and jemalloc
5.3.0. At 2.4.0 the allocator-only column read 0.52 / 0.81 / 0.83.

**What moved since 2.2.0** — five rounds of exact-instruction work, every
change gated on the counts and on the full suites (`docs/LEDGER.md`,
CURIOSITY rounds one to four; `docs/opps.md`, vein census 4, for 2.5.0).
Per-op, `bench/opscan.sh` (lower is better):

| op | 2.2.0 (`c9631f4`) | 2.4.0 | 2.5.0 | Δ since 2.2.0 |
|---|---:|---:|---:|---:|
| cross-thread free (`xthread`) | 113.71 | 74.81 | **65.83** | −42 % |
| huge (2 MiB) alloc + free | 689.68 | 144.00 | **144.00** | −79 % |
| `big` (4 KiB) alloc + free | 121.00 | 94.00 | **89.00** | −26 % |
| `mixed` sizes | 110.93 | 93.56 | **85.80** | −23 % |
| `calloc` | 107.57 | 93.01 | **83.01** | −23 % |
| `posix_memalign` | 97.88 | 83.01 | **79.13** | −19 % |
| `realloc` (grow) | 259.86 | 227.97 | **203.45** | −22 % |
| `small` (32 B) alloc + free | 54.39 | 52.25 | **47.07** | −13 % |

Against mimalloc v2.4.5 on the same scan, every one of the 16 operations is
below it: 0.003× on the 2 MiB pair, 0.39× on the 256-byte pair, and 0.86× at
the narrowest (`liveset`, 65,536 live objects with a random victim replaced
each step).

Process start-up also got cheaper: reading the allocator's options used to
walk the environment 76 times; on Linux it now walks it once, about 25,000
instructions saved on every process launch.

### Rust programs (`GlobalAlloc`)

Rust deliverables reach the allocator through `GlobalAlloc`, which the C
instruments above never exercise. Four deterministic Rust workloads
(`bench/rust-globalalloc.sh`, whole-program Ir per 20,000 steps, identical
checksums between arms):

| workload | 2.4.0 | 2.5.0 | Δ |
|---|---:|---:|---:|
| boxed trees, buffers, `Rc` | 18,436,007 | 17,477,878 | **−5.2 %** |
| hash maps, B-trees, strings | 26,485,019 | 26,301,891 | −0.7 % |
| cache-line-aligned buffers (`realloc`) | 1,292,463 | 1,213,478 | **−6.1 %** |
| short-lived threads | 2,769,878 | 2,560,766 | **−7.5 %** |

Both columns measured 2026-11-12 with the same script and toolchain (Rust
1.97.1, LLVM 22). The numbers in this section are that compiler's. Rust
1.100 (LLVM 23) compiles every allocation and free fast path to the same
instructions, and the allocator's total on the C programs above moves by
+0.003 % to +0.024 %; the Rust workloads themselves are compiled differently
by it (`docs/opps.md`, "Toolchain"), so compare columns from one compiler
only. Against
2.2.0 (`c9631f4`, measured 2026-09-25) the boxed-trees workload has gone from
23,357,670 to 17,477,878 (−25 %) and the hash-maps one from 28,220,088 to
26,301,891 (−7 %).

What changed: the `GlobalAlloc` methods are `#[inline]` (as the `mimalloc`
crate's are), so rustc's `__rust_alloc` shims carry the fast path instead of
jumping to it; `dealloc` is the free fast path with its null test folded
away; layouts aligned to 16 bytes — every hashbrown table — are served from
the ordinary size classes, which are already 16-aligned, instead of the
aligned path; and `realloc` at any alignment keeps a block in place when it
fits instead of always copying.

**One more instruction, if the allocator is linked into an executable.** On
x86-64 Linux, add `--cfg ra_tls_local_exec` to `RUSTFLAGS` for a binary that
declares `#[global_allocator]`:

```sh
RUSTFLAGS="--cfg ra_tls_local_exec" cargo build --release
```

Every allocation finds its thread's heap through a thread-local slot. A
library has to reach it in two instructions, because the slot's offset is
only known when the program is loaded. In an executable the linker knows it,
and the load takes it as its own displacement: one instruction. Measured on
the workloads above, same checksums: boxed trees **−220,144** whole-program
(−1.24 %), hash maps −29,141, aligned buffers −3,684; `__rust_alloc` 16 → 15
instructions per call.

It is a `--cfg` and not a default because the same code cannot be linked into
a shared library: set it on a `cdylib` (the `LD_PRELOAD` override, a plugin)
and the link fails with `relocation R_X86_64_TPOFF32 ... cannot be used with
-shared`. That is the whole failure mode. It is a link error, never a wrong
program.

**Checked on real consumers, not just counted.** On 2026-09-25 SpaceDB (whole
workspace, 314 tests) and rusty_zstd (194 tests plus C-zstd cross tests) ran
on this allocator on Windows and Linux, and the Silesia corpus went through
rusty_zstd's CLI: every file at levels 1/3/9/19 and 4 threads compressed
**byte-identically** to the same CLI on 2.2.0 and round-tripped through C zstd
1.5.7 both ways (`tools/corpus/`, `docs/LEDGER.md` DOWNSTREAM CORPUS).

**Where this came from: `free`.** It is the function a real program spends its
allocator time in, so it is the one worth counting instruction by instruction.
Ours is now **17 instructions on the fast path against mimalloc's 25**, down
from 27 at 2.2.0 and 21 at 2.4.0:

| stage | rusty_alloc | mimalloc |
|---|---:|---:|
| null check + segment resolve | 4 | 4 |
| owner thread-id load | 1 | 1 |
| resolve pointer &rarr; page | **4** | 9 |
| page flags test | **0** | 2 |
| owner-thread compare | 2 | 2 |
| push onto `local_free` | 3 | 3 |
| `used--` and retire branch | **2** | 2 |
| CET landing pad + return | 1 | 2 |
| **total** | **17** | **25** |

The flags test is gone in 2.5.0: each page carries one owner word that holds
its thread's id only while the page is plain, so the same load and compare
that asks "is this my page" also asks "is it plain". The page is found
through a per-slice table of page pointers in the segment header.

## Embedded: bare metal, measured on silicon

`rusty_alloc` builds `no_std` and runs as the `#[global_allocator]` on an
ESP32-S3. Everything below was measured on a **Seeed XIAO ESP32-S3 Sense at
240 MHz**, against **`esp-alloc` 0.11**, the standard allocator for the
`esp-hal` bare-metal track.

### What a firmware has to set

**All three of these, not two.** Every number in this section is *of this
configuration*; the 64 KiB floor below is meaningless without the geometry flag.

```toml
rusty_alloc-api = { version = "2", default-features = false }
```

```sh
RUSTFLAGS="--cfg ra_single_threaded --cfg ra_small_profile"
```

```rust
use rusty_alloc::prim::fixed::{Region, good_region_size};

// The region: whole 64 KiB segments with no padding, and only 16-byte
// aligned — segments stride from its base, so the linker owes it no gap.
// Size it from a budget (or `region_for(usable)` from a need), never a
// round number, and hand it over once before the first allocation.
static HEAP: Region<{ good_region_size(220 * 1024) }> = Region::new();

let usable = HEAP.give().expect("region accepted, given once");
// usable == 196_608: three segments, nothing stranded.
```

Do not write your own container. A plain `static [u8; N]` has alignment 1,
so fifteen times in sixteen it sits off the 16-byte grid and yields a
segment fewer than its size says (`init_region` refuses that with
`FERR_MISALIGNED`); a `#[repr(align(65536))]` wrapper of your own is rounded
up to the next segment and costs more RAM than the granule it was meant to
save — 60,952 bytes of stack on the firmware that tried it. `Region<N>` is
the size it says, and nothing more.

| flag | what happens without it |
|---|---|
| `--cfg ra_single_threaded` | **build fails**, with a message telling you to set it |
| `--cfg ra_small_profile` | **builds and links clean, then nothing allocates** — `SEGMENT_SIZE` stays 32 MiB, a kilobyte-scale region yields zero segments, and the first `Vec` returns null |
| `Region::give` (or `init_region`) | every allocation fails; the backend has no memory |
| *(optional)* `--cfg ra_max_extents="8"` | the free-extent table keeps its default 32 slots (256 B of `.bss`, i.e. stack); 8 is plenty for a region of a few segments and returns 192 B — the doc on `MAX_EXTENTS` states the bound |
| *(optional)* `--cfg ra_aligned_region` | segments stride from the region's base: `Region` is 16-byte aligned, the linker leaves no gap before it, and `free` pays three instructions. With the flag, the 2.0.4 layout: the address mask on `free`, `Region` segment-aligned, up to 64 KiB of gap in front of it |
| *(optional)* `--cfg ra_segment_size="256k"` | a 64 KiB segment, so `LARGEST_SHARED_ALLOC` is 61,440 and any bigger request takes a dedicated **two** segments. With the flag, an 8 KiB slice x 32: a 64 KiB block is a span and three pack into one segment. Set it when your allocation unit is tens of KB; leave it unset for small objects, since it doubles the page floor |

Size the region with the two `const fn`s in `prim::fixed`, not a round
number: `good_region_size(220 * 1024)` is 196,608 — three whole segments,
nothing stranded — where a literal 220 KiB strands 28,672 bytes that neither
the allocator nor the firmware can use. The first heap's descriptor is a
1,752-byte static of the crate's, not a page of the region, which is what
lets the region be whole segments.

That middle row is the trap, and it was reported by the first outside firmware
to adopt 2.0.0 (`docs/plans/embedded-adoption.md`). `ra_single_threaded`
announces itself, so an integrator reasonably concludes the crate tells you what
it needs — and `ra_small_profile` did not. `init_region` now refuses a region
that cannot hold one segment at the active geometry, so the mistake is an `Err`
at startup rather than a wasted board run; **`--cfg ra_small_profile` is still
what you want to set**, because refusing early is a diagnosis, not a fix.

`ra_small_profile` is a `--cfg` and not a Cargo feature on purpose: it is
non-additive. Two crates in one graph cannot disagree about `SEGMENT_SIZE` the
way they can harmlessly disagree about `std`.

`ra_single_threaded` is more than a build permit. On a bare-metal target it is
also what lets the linker drop everything that only a second thread could ever
reach — abandon, adopt, the delayed-free list, the thread-exit hook — and on
`wasm32-unknown-unknown` without the atomics feature the same pruning happens
without any flag at all, because that target has one thread by construction.

### Throughput — 2.1x to 3.9x faster

Nanoseconds per allocate/free pair, lower is better:

| workload | `esp-alloc` | `rusty_alloc` | speedup |
|---|---:|---:|---:|
| 32 B alloc/free, one size | 1,638 | **595** | **2.75x** |
| 64 mixed blocks (8-512 B), batch out then back | 1,792 | **833** | **2.15x** |
| **churn: 64 live, random sizes 8-512 B, random replacement** | 3,987 | **1,011** | **3.94x** |
| 2048 B alloc/free | 1,638 | **1,134** | **1.44x** |

**`esp-alloc` wins this by 8.5x, and the reason is structural rather than a
missing optimisation.** A linked-list heap's floor is `bytes live + per-block
header`. A size-class page allocator's floor is `(size classes touched) x (page
size)` — independent of how many bytes you actually asked for. The measured
workload touches 10 classes and holds 4,914 bytes; nine of its pages hold 1,412
bytes between them.

### Stress: what a hostile workload does to each

Eight adversarial tests — every routing boundary, alignment up to a whole
segment, a realloc chain, `alloc_zeroed` over deliberately dirtied memory, a
fragmentation adversary, exhaustion and recovery, a 24-class sweep, and 50,000
random-replacement churn ops:

| | `esp-alloc` | `rusty_alloc` |
|---|---|---|
| routing boundaries, realloc chain, zeroing, fragmentation, exhaustion | PASS | PASS |
| 24 distinct size classes held at once | 24 | 21 |
| 64 KiB-aligned request | served | refused |
| NULLs in 50,000 churn allocations | 0 | 357 |
| 512 B capacity over the whole battery | flat 383 | flat 240 |

**Use it on a microcontroller when** allocation throughput or fragmentation
under churn matters and you have RAM to spare. **Use `esp-alloc` when** the
budget is tight — which on many parts it is. We would rather say that than sell
you the wrong one.

## Shipping it to a browser

Same module, run in node — nanoseconds per allocate/free pair, net of a measured
harness floor, with checksums proving both allocators did identical work:

| workload | dlmalloc | rusty_alloc | |
|---|---:|---:|---|
| **churn: 64 live blocks, random 8-512 B** | ~71-78 ns | ~10-15 ns | **4.9-7.3x faster** |
| 2048 B tight alloc/free | ~9-14 ns | ~16-22 ns | 0.55-0.83x |
| 32 B tight alloc/free, and 64 mixed batched | — | — | within noise |

**To ship it small:**

```toml
[profile.release]
opt-level = "z"      # "s" if you would rather have the speed
lto = "fat"
codegen-units = 1
panic = "abort"
strip = true
```

```sh
# Another ~16% off the RAW size (parse time and memory; gzip already
# captures most of what this does, so the download barely moves).
wasm-opt -Oz --enable-bulk-memory --strip-debug --strip-producers in.wasm -o out.wasm
```

**And check your own artifact for build paths.** Rust embeds panic locations as
absolute paths, so a published `.wasm` can carry your home directory and
username. `RUSTFLAGS="--remap-path-prefix=$PWD=."` fixes it on stable; Cargo's
`trim-paths` is still nightly.

## Security

Audited against the `use-protection-please` 41-gate hardening standard —
**14 of 15 v1.0.0 gates met**. The one open gate, H-27, is the 30-day
continuous-fuzz soak: the nightly mechanism is live and the corpus is committed
as a floor; the soak completes 2026-09-19 and ships under a time-bound owner
waiver. The residual-risk register (R-001..R-005) is owner-accepted; both
release waivers (H-05 release overflow-checks, H-27 soak) are time-bounded. The
gate-by-gate table is at the bottom of this README.

Default build:

- **A double free aborts** instead of handing one block to two owners — on the
  owner and cross-thread paths both.
- **Memory-safe core:** `unsafe` isolated with a stated invariant per block,
  `undocumented_unsafe_blocks` and `unsafe_op_in_unsafe_fn` denied
  workspace-wide, Miri-clean over the whole target, a loom-verified cross-thread
  protocol.
- **Mitigations verified for efficacy, not just presence:** `tests/corruption.rs`
  poisons a real free list and requires SIGABRT (detected-and-refused), not
  SIGSEGV (followed the poisoned link) — a mitigation nobody has watched fire is
  a claim, not a defence.

Opt-in for hostile input: **`secure`** (encrypted free-list links + a
same-segment link bound; flat ~15 instr/alloc) and **`blockmap`** (a per-page
block-liveness map that closes R-005 — a forged link handed out as a live block
— off by default on cost).

Threat model: [docs/threat-model.md](docs/threat-model.md) · `unsafe` inventory:
[crates/rusty_alloc/UNSAFE.md](crates/rusty_alloc/UNSAFE.md) · reports:
[SECURITY.md](SECURITY.md) (private GitHub advisories, 3-business-day
acknowledgement).

## What is this?

A reimplementation, not a binding. Every line of the allocator is Rust; the C
mimalloc in this repository is a development-only differential oracle, never a
dependency, never published.

`unsafe` is confined to the places an allocator genuinely needs it — the OS
primitive layer, page and segment metadata, and the lock-free cross-thread
protocol — with a stated invariant on every block, `unsafe_op_in_unsafe_fn`
denied and `undocumented_unsafe_blocks` denied workspace-wide.

## Features

**Allocator core** — 32 MiB segments sliced into 64 KiB spans, free-list-sharded
pages, the loom-verified four-state cross-thread free protocol, thread
abandonment and adoption, first-class heaps, arenas, huge allocations, aligned
allocation with interior-pointer recovery, and the full realloc family.

**Safety** — double-free detection on both the owner and cross-thread paths;
Miri-clean; `debug_checks` for full invariant validation; `secure` for encrypted
free-list links with a same-segment link bound (flat ~15 instr/alloc); `blockmap`
for a per-page block-liveness map that closes the read-primitive residual R-005
(off by default on cost). Mitigations are tested for efficacy — the corruption
suite asserts the allocator *aborts* on a poisoned free list.

**Portability** — x86-64 and aarch64, Linux, macOS and Windows, plus
`wasm32-unknown-unknown` via `memory.grow`.

**Memory** — freed memory goes back to the OS once it has stayed free for
`purge_delay` milliseconds: 10 by default on Windows and Unix, as in upstream
mimalloc. A span or chunk re-used inside that window is never purged, so a
loop that frees and re-allocates a buffer runs at the speed of no purging at
all (WSL2, per iteration: 1 MiB 0.76 us, 64 MiB 206 us, where glibc maps and
unmaps the 64 MiB buffer at 17.7 ms). There is no purge thread: purges run
as the allocator works, on later frees in the same segment and on the
heap's periodic collect (every `generic_collect` = 10,000 slow-path
allocations), and a forced `collect` purges everything pending at once.
So memory a thread frees and then leaves idle is purged only when that
thread allocates enough again, exits, or calls `collect(true)`. A daemon
that frees during setup and then parks in an event loop keeps it for good:
call `collect(true)` before entering the loop, or set `purge_delay` to `0`.
`collect` reaches only the calling thread's memory (its own heap, or the
shared light heap on a light thread), so call it on the thread that freed
the memory, at that thread's idle point: after a burst, not before it.
Give that idle point a deadline of its own, such as once after 2 s with no
I/O. A loop whose wait timeout comes from its own task deadlines always
wakes with a task due, so "collect when there is nothing to do" never runs
there. On rusty_WRT's odhcpd, in a test build that allocates a fresh
netlink buffer per read, that debounce took anonymous PSS from 432 to 260
KiB at boot.
The same collect also gives back the free slots of a page that still holds
a live block: a 512 KiB medium page (8-64 KiB requests) pinned by one
long-lived object returns each free slot's pages past its first
(`docs/plans/free-slot-purge.md`).
Set
`RUSTY_ALLOC_PURGE_DELAY` (or `MIMALLOC_PURGE_DELAY`) to `0` to purge as soon
as memory is free, or to `-1` to keep freed memory resident for the fastest
re-use, or call `options::set(15, ..)` before the first allocation.

**Options** — every mimalloc option name and index is accepted (they are
ABI), but only ten change behaviour: `show_errors`, `purge_decommits`,
`purge_delay`, `arena_reserve`, `disallow_arena_alloc`, `guarded_min`,
`guarded_max`, `guarded_sample_rate`, `guarded_sample_seed` and
`generic_collect`. The rest, including `eager_commit`,
`arena_eager_commit`, `reserve_os_memory`, `show_stats` and
`retry_on_oom`, are stored and returned but have no effect. The table is
in the `options` module docs, and a test holds it to the source.

## Install

```toml
[dependencies]
rusty_alloc-api = "2.5"
```

| crate | docs | what |
|---|---|---|
| [`rusty_alloc`](https://crates.io/crates/rusty_alloc) | [docs.rs](https://docs.rs/rusty_alloc) | allocator core |
| [`rusty_alloc-api`](https://crates.io/crates/rusty_alloc-api) | [docs.rs](https://docs.rs/rusty_alloc-api) | safe Rust surface — start here |

## Quick start

```rust
use rusty_alloc_api::RustyAlloc;

#[global_allocator]
static ALLOC: RustyAlloc = RustyAlloc;

fn main() {
    let v: Vec<u64> = (0..1_000).collect();
    println!("{}", v.iter().sum::<u64>());
}
```

## Architecture

```
crates/rusty_alloc            allocator core       (published)
crates/rusty_alloc_api        safe Rust surface    (published)
crates/rusty_alloc_ffi        mi_*-compatible C ABI
crates/rusty_alloc_override   malloc/free interposition cdylib
crates/rusty_alloc_bench      Tier-B harness + trace record/replay
crates/rusty_alloc_wasm       wasm self-test fixture
oracle/mimalloc               C mimalloc @ v2.4.5 — dev-only oracle
corpus/mimalloc-bench         the 1:1 benchmark corpus
docs/LEDGER.md                one entry per milestone: numbers, method, reverts
```

## Benchmarking

```sh
git submodule update --init oracle/mimalloc corpus/mimalloc-bench
bash oracle/build.sh                 # build the C oracle arms
bash bench/icount-arms.sh            # deterministic instruction A/B
bash bench/opscan.sh                 # per-operation scan vs mimalloc
bash corpus/sweep-all.sh             # full-corpus correctness sweep
bash corpus/realworld.sh             # real programs, checksummed, 3 arms
```

Note for anyone running the test suite: use a debug build — the allocation
counters behind `alloc::stats()` are `#[cfg(debug_assertions)]`, matching
upstream's `MI_STAT` rule.

## The Remade With Rust ecosystem

<!-- ORG BOILERPLATE — keep identical across repos -->

**Remade With Rust** is an initiative by **[Mata Network](https://www.mata.network/)**
to rebuild essential C and C++ tools in Rust — for the memory safety, the
predictable performance, and the freedom of a permissive license. Each project
is a reimplementation, not a fork: same wire protocols and file formats, new
code you can actually depend on.

We build the core to production grade and open-source it so the community can
extend it. No copyleft. No surprises. Just the tools we rely on, made faster and
safer.

| Project | What it is |
|---|---|
| 🎬 **[remade_ffmpeg_rs](https://github.com/Remade-With-Rust/remade_ffmpeg_rs)** | **Our FFmpeg alternative.** Drop-in `ffmpeg` and `ffprobe` binaries — demux → decode → filter → encode → mux, rebuilt as composable Rust crates with **zero GPL/LGPL**. Apache-2.0. `rusty_h264` is its H.264 codec. |
| 🧠 **[FFAI](https://github.com/Remade-With-Rust/FFAI)** | **Our sister project: media *for* AI.** "The AI media toolkit, remade with rust." Embedded ASR + TTS (**Mercury**), OCR (**Carmenta**) and vision-language captioning (**Argus**) behind an ffmpeg-style, swap-by-name architecture — no Python, no CUDA. MIT OR Apache-2.0. |
| 🌐 **[Mata Network](https://www.mata.network/)** | **The home page.** *"Stop sacrificing your privacy for convenience."* Sovereign, self-hostable privacy infrastructure — wallet & identity, password manager, contact manager, and a browser extension that stops information leaking as you browse. Remade With Rust is its open-source arm. |

→ All projects: **[github.com/Remade-With-Rust](https://github.com/Remade-With-Rust)**

<!-- /ORG BOILERPLATE -->

## License

MIT — see [LICENSE](LICENSE). No GPL or LGPL anywhere in the tree. The vendored
oracle and benchmark corpus are development-only, keep their own licences, and
never ship.

## About Mata Network

rusty_alloc is part of the [remade-with-rust](https://github.com/remade-with-rust)
portfolio from [Mata Network](https://www.mata.network/): foundational software
rebuilt in Rust, memory-safe by construction, measured rather than asserted.

---

<!-- HARDENING-TABLE:BEGIN generated by use-protection-please — edit docs/plans/use-protection-please.md, not this block -->
## Hardening status

**Tier** critical-path · **Audited** 2026-08-20 (survey) · **v1.0.0 gates** 14/15 · [Full checklist](docs/plans/use-protection-please.md)

`██████████████████░░` **94%** &nbsp;·&nbsp; 33 Completed · 1 Scheduled · 1 Incomplete · 20 N/A

| Phase | ✅ Completed | 🗓 Scheduled | ⬜ Incomplete | · N/A |
|---|--:|--:|--:|--:|
| 0 — Threat modeling | 2 | 0 | 0 | 0 |
| 1 — Toolchain | 4 | 0 | 0 | 0 |
| 2 — Supply chain | 8 | 0 | 0 | 0 |
| 3 — Code level | 6 | 0 | 0 | 1 |
| 4 — Static analysis | 1 | 0 | 0 | 0 |
| 5 — Dynamic analysis | 3 | 0 | 0 | 0 |
| 6 — Fuzzing and properties | 3 | 1 | 0 | 0 |
| 7 — Formal verification | 1 | 0 | 0 | 0 |
| 8 — Build and binary | 0 | 0 | 0 | 2 |
| 9 — Runtime privilege | 0 | 0 | 0 | 1 |
| 10 — Cryptography | 1 | 0 | 0 | 2 |
| 11 — CI/CD, release, and operations | 4 | 0 | 1 | 0 |
| 12 — Compliance controls | 0 | 0 | 0 | 14 |
| **Total** | **33** | **1** | **1** | **20** |

**Next up** — H-27 Continuous fuzzing with no open crashes (2026-09-19 (30 days from the nightly job's first run))

**Architect** — Tim — Mata Network
<!-- HARDENING-TABLE:END -->
