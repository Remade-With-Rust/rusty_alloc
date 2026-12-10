# Windows veins: system calls the allocator did not need

2026-12-09. A survey of the Windows-only paths for work that runs more often
than it must, then one change per finding, each output-identical, each
measured by an exact count.

## The instrument

There is no callgrind on Windows, and most of what this round removes is
system calls, which no user-mode counter sees. So the instrument counts
calls: `prim::census` (built under `--cfg ra_os_census`, empty otherwise) has
one counter per OS call kind, bumped at every call site in `prim/windows.rs`.
`examples/os_census.rs` runs one scenario per process and prints each phase's
calls; `bench/os-census.sh` runs every scenario twice, so a count that is not
exact shows as two lines.

```
bash bench/os-census.sh            # RUSTFLAGS="--cfg ra_os_census" is set inside
```

The baseline is `main` (2.7.0) with only the census added.

## Results

| scenario | `main` | this branch |
|---|---:|---:|
| first malloc (process start) | 84 or 88 | **6** |
| huge 40 MiB alloc/free x50 | 200 | **51** |
| huge 300 MiB alloc/free x10 | 40 | **11** |
| huge 300/40 MiB alternating x10 | 80 | **39** |
| huge 2 GiB (beyond an arena) x3 | 16 to 24 | **7** |
| 64 short-lived threads | 385 | 385 |
| 1.5 GiB of 256 KiB blocks, fill + free | 12,386 | 12,386 |

`main`'s first malloc and its OS-backed huge path vary from run to run: they
depend on whether ASLR happens to hand out an aligned address. This branch
makes the same calls every run. What remains in the huge loops is one
`QueryPerformanceCounter` per free (the purge-delay stamp; see "Not done").

## The wins

**Startup (vein 1).**
1. *One environment walk* (`options::env::scan_values_wide`). 76
   `GetEnvironmentVariableA` calls, each converting its name to UTF-16 on the
   process heap, taking the PEB lock and walking the whole block, became one
   `GetEnvironmentStringsW`. The answers match the 76 lookups by construction,
   and `wide_walk_matches_keyed_lookups` holds 14 cases to it: names compare
   case-insensitively, and a name holding `ı` or `ſ` (the two non-ASCII
   characters the NLS table uppercases to ASCII) falls back; first match wins;
   empty reads unset (the A call returns 0 for both, and `parse_value("")` is
   true, so this matters); too long reads unset; a non-ASCII value falls back,
   so best-fit conversion keeps its answer. env 76 -> 1.
2. *Large-page size asked on first use* (`os::large_page_size`). Nothing at
   startup read it. `prim::mem_init` still returns it resolved. 1 -> 0.
3. *Static first heap box* (`init::hosted_first_box`). A 3,392-byte struct
   had a 4 KiB committed page of its own; the firmware build already used a
   static. reserve -1.

**Arena reservation (vein 2).**
4. *One reservation* (`windows::reserve_untrimmed`). The 1 GiB arena wants 32
   MiB alignment; an exact-size reservation gets it only by luck, then the
   dance (release, probe, release, reserve) ran. An arena is never released,
   so the over-reservation now simply stays, as on Unix. 1 to 7 calls -> 1.
5. *Static first arena descriptor* (`arena::first_descriptor`). ~8.6 KB, which
   `alloc_aligned` rounded to 12 KiB of commit. reserve -1. Only the first: a
   second static would be charged to every process that never grows an arena.

**Aligned OS reservations (vein 3).**
6. *No arena that cannot hold the request* (`arena::chunk_alloc_n_part`). A
   huge block longer than `arena_reserve` reserved a fresh 1 GiB arena on
   every miss, took an arena slot for good, and went to the OS anyway.
7. *No doomed exact-size attempt* above the 64 KiB granularity
   (`windows::alloc`). Measured alone with `--cfg ra_no_virtual_alloc2`:
   huge 2 GiB x3, 12 calls.
8. *`VirtualAlloc2` with an alignment requirement*, looked up once in
   `kernelbase.dll` (linking it would fail to load on Windows 10 before 1803).
   One call, no race. Huge 2 GiB x3: 7 calls.

**Huge tail (vein 5).**
9. *Keep the committed prefix on free* (`segment::huge_free`,
   `arena::chunk_release_prefix`). The tail past a huge block was committed
   again at every free, so the arena could call the run "committed in full",
   and given back at the next allocation. Now the run goes back as it is:
   whole chunks committed, the boundary chunk's prefix stamped, the rest
   uncommitted. A freed run also holds that tail's commit no longer.
10. *Commit only what is missing* (`arena::commit_claimed_part`). The next
    tenant reads the committed prefix and commits from there, nothing at all
    for the same size. A larger prefix than the block reaches is given back
    (`huge_alloc`), so a shrinking sequence holds no more commit than before.

**#4.** `segment::restore_for_reuse` lifted protection over the whole segment
whenever it had been purged, guarded or not. Only the guard page ever lowers
it, and it sets `guarded`. 1 `VirtualProtect` per huge free -> 0.

## Not done, and why

- *The clock stamp per free.* Each freed span records when, so the purge
  delay (10 ms) can be honoured. Only reading the clock says the time; a
  coarser Windows clock ticks at 15.6 ms and would change purge timing. QPC
  is a user-mode `rdtsc` read on Windows 10 and later, not a system call.
- *A third arena-reservation win.* Growing an arena in place would let a
  multi-chunk block straddle two reservations, and Windows refuses a commit
  across reservations.
- *Survey items 6 to 10* (fused owner check, 3-instruction TLS read,
  large-page retry, commit step sizes, the clock forwarder): left for later;
  item 9 is a footprint policy, not a free win.
