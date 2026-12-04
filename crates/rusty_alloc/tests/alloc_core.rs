//! M2 core allocator tests (G1-shaped, direct API — no global_allocator here;
//! that gate lives in rusty_alloc_bench/tests/selfhost.rs).

use rusty_alloc::alloc::{
    calloc, free, malloc, malloc_aligned, mallocn, realloc, usable_size, zalloc, zalloc_aligned,
};
use rusty_alloc::types::{MEDIUM_OBJ_SIZE_MAX, SMALL_SIZE_MAX};

#[test]
fn malloc_free_roundtrip_all_regimes() {
    // small page, medium page, huge segment
    for size in [
        1,
        8,
        24,
        100,
        1024,
        4096,
        SMALL_SIZE_MAX,
        100 * 1024,
        MEDIUM_OBJ_SIZE_MAX,
        300 * 1024,
        33 * 1024 * 1024,
    ] {
        let p = malloc(size);
        assert!(!p.is_null(), "malloc({size})");
        // SAFETY: fresh live block of ≥ size bytes.
        unsafe {
            assert!(usable_size(p) >= size, "usable < size for {size}");
            p.write(1);
            p.add(size.saturating_sub(1)).write(2);
            free(p);
        }
    }
}

#[test]
fn malloc_zero_size_is_valid_unique() {
    let a = malloc(0);
    let b = malloc(0);
    assert!(!a.is_null() && !b.is_null());
    assert_ne!(a, b, "malloc(0) must return unique pointers");
    // SAFETY: both live, freed once.
    unsafe {
        free(a);
        free(b);
    }
}

#[test]
fn zalloc_is_zero_and_reuse_is_rezeroed() {
    for _ in 0..3 {
        let sizes = [16usize, 200, 1024, 8192, 200 * 1024];
        let ptrs: Vec<*mut u8> = sizes.iter().map(|&s| zalloc(s)).collect();
        for (&size, &p) in sizes.iter().zip(&ptrs) {
            assert!(!p.is_null());
            // SAFETY: live block of ≥ size bytes.
            unsafe {
                for i in 0..size {
                    assert_eq!(p.add(i).read(), 0, "zalloc({size}) non-zero at {i}");
                }
                // Dirty it so the next round proves re-zeroing of recycled blocks.
                core::ptr::write_bytes(p, 0xFF, size);
                free(p);
            }
        }
    }
}

#[test]
fn calloc_overflow_returns_null() {
    assert!(calloc(usize::MAX / 2, 3).is_null());
    assert!(mallocn(usize::MAX, 2).is_null());
}

#[test]
fn block_reuse_same_size_class() {
    // Freeing then reallocating the same class must recycle memory (sharded
    // free lists working) — observed via the address coming back.
    // Pin the page with a live block: since M8, a page whose last block is
    // freed is RETIRED (its span returns to the segment), so an unpinned page
    // legitimately never hands the same address back.
    //
    // Under `ra_shared_light_heap` a light thread is promoted to its own heap
    // the first time it finds the shared lock contended, which other tests in
    // this binary can cause at any moment; its later allocations then come
    // from a different heap and `p1` is recycled there, not here (2 runs in
    // 60 observed it). This test is about ONE heap's free lists, so give the
    // thread its heap first: a request this size always promotes.
    #[cfg(ra_shared_light_heap)]
    // SAFETY: a live block, freed once.
    unsafe {
        free(malloc(1 << 20))
    };
    let pin = malloc(64);
    let p1 = malloc(64);
    // SAFETY: live then freed once.
    unsafe { free(p1) };
    // Hold non-matching blocks so we drain toward the recycled one.
    let mut held = Vec::new();
    let mut seen = false;
    for _ in 0..256 {
        let p = malloc(64);
        held.push(p);
        if p == p1 {
            seen = true;
            break;
        }
    }
    for p in held {
        // SAFETY: tracked live blocks.
        unsafe { free(p) };
    }
    // SAFETY: live block.
    unsafe { free(pin) };
    assert!(seen, "freed block never recycled — free lists broken");
}

#[test]
fn aligned_allocations() {
    for (size, align) in [
        (1usize, 16usize),
        (24, 16),
        (100, 32),
        (256, 256),
        (1000, 512),
        (5000, 4096),
        (100, 65536),
        (300_000, 4096),
        (1024, 1 << 20),
    ] {
        // The allocator's alignment ceiling is SEGMENT_SIZE/2 (alloc.rs:451,
        // heap.rs:986) — it cannot promise an alignment a segment cannot hold.
        // At the default 32 MiB geometry that is 16 MiB and every case below
        // is far under it; under the small profile (P2, small-metal.md) it is
        // 32 KiB, so the larger cases are refused BY DESIGN and are skipped
        // rather than deleted, because the ceiling is what they document.
        if align > rusty_alloc::types::SEGMENT_SIZE / 2 {
            continue;
        }
        let p = malloc_aligned(size, align);
        assert!(!p.is_null(), "malloc_aligned({size}, {align})");
        assert_eq!(p as usize % align, 0, "misaligned for ({size}, {align})");
        // SAFETY: live block of ≥ size bytes.
        unsafe {
            assert!(usable_size(p) >= size);
            p.write(3);
            free(p);
        }
        let z = zalloc_aligned(size, align);
        assert!(!z.is_null());
        assert_eq!(z as usize % align, 0);
        // SAFETY: live zeroed block.
        unsafe {
            assert_eq!(z.read(), 0);
            assert_eq!(z.add(size - 1).read(), 0);
            free(z);
        }
    }
}

#[test]
fn churn_sweep_randomized() {
    // Bounded random churn across the full size spectrum with content checks —
    // an in-process mini-G1.
    let mut state = 0x1234_5678_9ABC_DEF0u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    // miri interprets every instruction — same shape, 100× smaller run.
    let iters: u64 = if cfg!(miri) { 2_000 } else { 200_000 };
    for i in 0..iters {
        if !live.is_empty() && (live.len() > 2000 || rng() % 100 < 47) {
            let idx = (rng() as usize) % live.len();
            let (p, size, tag) = live.swap_remove(idx);
            // SAFETY: tracked live block; verify canary then free.
            unsafe {
                assert_eq!(p.read(), tag, "canary head corrupted");
                assert_eq!(p.add(size - 1).read(), tag, "canary tail corrupted");
                free(p);
            }
        } else {
            let r = rng() % 1000;
            let size = if r < 800 {
                8 + (rng() as usize % 1016)
            } else if r < 980 {
                1024 + (rng() as usize % 15 * 1024)
            } else {
                16 * 1024 + (rng() as usize % (256 * 1024))
            }
            .max(1);
            let p = malloc(size);
            assert!(!p.is_null());
            let tag = (i as u8) | 1;
            // SAFETY: fresh live block of ≥ size bytes.
            unsafe {
                p.write(tag);
                p.add(size - 1).write(tag);
            }
            live.push((p, size, tag));
        }
    }
    for (p, size, tag) in live.drain(..) {
        // SAFETY: tracked live blocks.
        unsafe {
            assert_eq!(p.read(), tag);
            assert_eq!(p.add(size - 1).read(), tag);
            free(p);
        }
    }
    // Counters are process-global and tests run in parallel — a strict
    // allocs==frees leak check needs a single-test process (the replay gate
    // does it); here just assert the counters observed our work.
    //
    // DEBUG ONLY, and this gate is the fix for a real defect: `stats.allocs`
    // is itself `#[cfg(debug_assertions)]` (see `Heap::stat_alloc`), so in a
    // release build it is never incremented and stays 0 — making this
    // assertion fail 100% of the time, not flakily. It went unnoticed because
    // CI runs `cargo test --workspace --all-features` in DEBUG and never in
    // release, so `cargo test --release` has been red on this crate the whole
    // time with nobody watching.
    #[cfg(debug_assertions)]
    {
        let s = rusty_alloc::alloc::stats();
        assert!(s.allocs >= iters / 2);
    }
}

#[test]
fn aligned_at_offsets() {
    use rusty_alloc::alloc::{malloc_aligned_at, zalloc_aligned_at};
    // (p + offset) % align == 0 across tiers: natural-fit, oversize-adjust
    // (interior pointer), large spans, and huge placement.
    for (size, align, offset) in [
        (64usize, 64usize, 0usize),
        (100, 128, 8),
        (100, 128, 24),
        (1000, 4096, 16),
        (5000, 512, 128),
        (200 * 1024, 4096, 32),          // large span, adjusted
        (100, 65536, 40),                // big align, small size
        (20 * 1024 * 1024, 1 << 20, 64), // huge placement
    ] {
        // Same ceiling as `aligned_allocations` above: SEGMENT_SIZE/2.
        if align > rusty_alloc::types::SEGMENT_SIZE / 2 {
            continue;
        }
        let p = malloc_aligned_at(size, align, offset);
        assert!(!p.is_null(), "malloc_aligned_at({size},{align},{offset})");
        assert_eq!(
            (p as usize + offset) % align,
            0,
            "constraint violated ({size},{align},{offset})"
        );
        // SAFETY: live block of ≥ size usable bytes from p.
        unsafe {
            assert!(rusty_alloc::alloc::usable_size(p) >= size);
            p.write(0xEE);
            p.add(size - 1).write(0xDD);
            assert_eq!(p.read(), 0xEE);
            rusty_alloc::alloc::free(p); // interior-pointer recovery path
        }
        let z = zalloc_aligned_at(size.min(300_000), align, offset);
        assert!(!z.is_null());
        // SAFETY: live zeroed block.
        unsafe {
            assert_eq!((z as usize + offset) % align, 0);
            assert_eq!(z.read(), 0);
            assert_eq!(z.add(size.min(300_000) - 1).read(), 0);
            rusty_alloc::alloc::free(z);
        }
    }
}

#[test]
fn rezalloc_grows_zero() {
    use rusty_alloc::alloc::{recalloc, rezalloc, zalloc};
    let p = zalloc(100);
    // SAFETY: zalloc lineage maintained throughout; each pointer consumed once.
    unsafe {
        core::ptr::write_bytes(p, 0x11, 100);
        // Grow far: moved; prefix kept; tail reads zero to the new usable end.
        let p2 = rezalloc(p, 5000);
        assert!(!p2.is_null());
        for i in 0..100 {
            assert_eq!(p2.add(i).read(), 0x11, "prefix lost at {i}");
        }
        let us = rusty_alloc::alloc::usable_size(p2);
        for i in 100..us {
            assert_eq!(p2.add(i).read(), 0, "rezalloc tail not zero at {i}");
        }
        // recalloc overflow guard.
        assert!(recalloc(core::ptr::null_mut(), usize::MAX / 2, 3).is_null());
        rusty_alloc::alloc::free(p2);
    }
}

#[test]
fn align_storm() {
    use rusty_alloc::alloc::{free, malloc_aligned_at, usable_size};
    // Randomized aligned churn with canaries — the M5 fuzz-shaped gate.
    let mut state = 0xA11C_C0FF_EE55_EED5u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let iters = if cfg!(miri) { 400 } else { 30_000 };
    let mut live: Vec<(*mut u8, usize, usize, usize, u8)> = Vec::new(); // p,size,align,offset,tag
    for i in 0..iters {
        if !live.is_empty() && (live.len() > 600 || rng() % 2 == 0) {
            let idx = (rng() as usize) % live.len();
            let (p, size, align, offset, tag) = live.swap_remove(idx);
            // SAFETY: tracked live block.
            unsafe {
                assert_eq!((p as usize + offset) % align, 0);
                assert_eq!(p.read(), tag);
                assert_eq!(p.add(size - 1).read(), tag);
                free(p);
            }
        } else {
            let size = 1 + (rng() as usize) % 20_000;
            let align = 1usize << (3 + (rng() as usize) % 12); // 8..16 KiB
            let offset = if rng() % 3 == 0 {
                (rng() as usize) % 256
            } else {
                0
            };
            let p = malloc_aligned_at(size, align, offset);
            assert!(!p.is_null());
            let tag = (i as u8) | 1;
            // SAFETY: fresh live block; usable ≥ size from p.
            unsafe {
                assert!(usable_size(p) >= size);
                p.write(tag);
                p.add(size - 1).write(tag);
            }
            live.push((p, size, align, offset, tag));
        }
    }
    for (p, size, align, offset, tag) in live.drain(..) {
        // SAFETY: tracked live blocks.
        unsafe {
            assert_eq!((p as usize + offset) % align, 0);
            assert_eq!(p.read(), tag);
            assert_eq!(p.add(size - 1).read(), tag);
            free(p);
        }
    }
}

/// A huge block's usable size is what was asked for, rounded up to a slice —
/// not the chunk-rounded reservation it lives in.
///
/// This is the deterministic half of `docs/plans/youslowbro.md` §3: `realloc`
/// copies `usable_size` bytes when it moves a block, and a 33 MB block used
/// to report the whole 64 MiB chunk pair as usable — so growing it copied
/// (and first-touched, on both sides) twice what the caller had written, and
/// a consumer measured the step at 1.41x mimalloc. The reservation itself is
/// unchanged; only what is REPORTED, and therefore what is copied and what
/// `zalloc` zeroes on a recycled chunk.
#[test]
fn huge_usable_size_is_the_request_not_the_reservation() {
    use rusty_alloc::types::{SEGMENT_SIZE, SEGMENT_SLICE_SIZE};
    for mb in [33usize, 64] {
        let size = mb << 20;
        assert!(size > SEGMENT_SIZE, "{mb} MB must be a huge allocation");
        let p = malloc(size);
        assert!(!p.is_null(), "malloc({size})");
        // SAFETY: fresh live block of ≥ size bytes; freed once below.
        unsafe {
            let us = usable_size(p);
            assert!(us >= size, "usable {us} < requested {size}");
            assert!(
                us < size + SEGMENT_SLICE_SIZE,
                "usable {us} for a {mb} MB block reports the reservation \
                 ({} would be the chunk boundary), not the request",
                size.div_ceil(SEGMENT_SIZE) * SEGMENT_SIZE
            );
            // The bytes a move preserves are exactly the ones the caller
            // could have written: fill the whole usable extent, grow past
            // the reservation, and check the prefix survived.
            p.write(0xA5);
            p.add(us - 1).write(0x5A);
            let np = realloc(p, 2 * size);
            assert!(!np.is_null(), "realloc({size} -> {})", 2 * size);
            assert_eq!(np.read(), 0xA5);
            assert_eq!(np.add(us - 1).read(), 0x5A);
            assert!(usable_size(np) >= 2 * size);
            free(np);
        }
    }
}

#[test]
fn realloc_storm() {
    // Seeded randomized realloc churn with content verification — the M3
    // fuzz-shaped gate (cargo-fuzz targets extend this in CI later).
    let mut state = 0xC0FF_EE00_D15E_A5E5u64;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let iters: u64 = if cfg!(miri) { 1_500 } else { 60_000 };
    let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
    for i in 0..iters {
        match rng() % 10 {
            // realloc a random live block
            0..=3 if !live.is_empty() => {
                let idx = (rng() as usize) % live.len();
                let (p, size, tag) = live[idx];
                let grow = rng() % 3 != 0;
                let newsize = if grow {
                    (size * 2 + rng() as usize % 512).min(1 << 21)
                } else {
                    (size / 3).max(1)
                };
                // SAFETY: tracked live block; prefix checked below.
                unsafe {
                    let np = realloc(p, newsize);
                    assert!(!np.is_null());
                    for j in 0..size.min(newsize).min(64) {
                        assert_eq!(np.add(j).read(), tag, "storm: prefix lost at {j}");
                    }
                    let ntag = (i as u8) | 1;
                    core::ptr::write_bytes(np, ntag, newsize);
                    live[idx] = (np, newsize, ntag);
                }
            }
            // free
            4..=6 if !live.is_empty() => {
                let idx = (rng() as usize) % live.len();
                let (p, size, tag) = live.swap_remove(idx);
                // SAFETY: tracked live block.
                unsafe {
                    assert_eq!(p.read(), tag);
                    assert_eq!(p.add(size - 1).read(), tag);
                    free(p);
                }
            }
            // alloc
            _ => {
                if live.len() > 1200 {
                    continue;
                }
                let size = 1 + (rng() as usize) % 100_000;
                let p = malloc(size);
                assert!(!p.is_null());
                let tag = (i as u8) | 1;
                // SAFETY: fresh live block.
                unsafe { core::ptr::write_bytes(p, tag, size) };
                live.push((p, size, tag));
            }
        }
    }
    for (p, size, tag) in live.drain(..) {
        // SAFETY: tracked live blocks.
        unsafe {
            assert_eq!(p.read(), tag);
            assert_eq!(p.add(size - 1).read(), tag);
            free(p);
        }
    }
}

/// Every copy length a moving `realloc` makes in line (up to 128 bytes, the
/// leaf's ladder and its 65..=128 arm) and the first lengths past it keep
/// every byte, growing and shrinking, with a pattern that differs per byte so
/// a copy that overlaps wrongly or stops short is seen.
#[test]
fn realloc_keeps_every_byte_for_every_short_copy_length() {
    for len in 1..=160usize {
        // SAFETY: each block is written within the size it was allocated
        // with, read within the size realloc kept, and freed once.
        unsafe {
            let p = malloc(len);
            assert!(!p.is_null());
            for i in 0..len {
                p.add(i)
                    .write((i as u8).wrapping_mul(31).wrapping_add(len as u8));
            }
            // Growth: the whole old block is the copy.
            let q = realloc(p, 2 * len + 200);
            assert!(!q.is_null());
            for i in 0..len {
                assert_eq!(
                    q.add(i).read(),
                    (i as u8).wrapping_mul(31).wrapping_add(len as u8),
                    "grow from {len}: byte {i}"
                );
            }
            // Shrink below half: the new size is the copy.
            let keep = len.div_ceil(4);
            let r = realloc(q, keep);
            assert!(!r.is_null());
            for i in 0..keep {
                assert_eq!(
                    r.add(i).read(),
                    (i as u8).wrapping_mul(31).wrapping_add(len as u8),
                    "shrink from {len} to {keep}: byte {i}"
                );
            }
            free(r);
        }
    }
}

/// The same through a first-class heap's realloc (`heap_realloc_fast`, the
/// route `Vec::new_in(&heap)` grows through), which has a leaf of its own.
#[test]
fn heap_realloc_keeps_every_byte_for_every_short_copy_length() {
    let h = rusty_alloc::init::create_heap(0, true, -1);
    for len in 1..=160usize {
        // SAFETY: the heap is this thread's; blocks are written and read
        // within their sizes and die with the heap.
        unsafe {
            let p = rusty_alloc::alloc::heap_malloc(h, len);
            assert!(!p.is_null());
            for i in 0..len {
                p.add(i)
                    .write((i as u8).wrapping_mul(37).wrapping_add(len as u8));
            }
            let q = rusty_alloc::alloc::heap_realloc_fast(
                h,
                core::ptr::NonNull::new(p).expect("live"),
                2 * len + 200,
            );
            assert!(!q.is_null());
            for i in 0..len {
                assert_eq!(
                    q.add(i).read(),
                    (i as u8).wrapping_mul(37).wrapping_add(len as u8),
                    "heap grow from {len}: byte {i}"
                );
            }
        }
    }
    // SAFETY: nothing of the heap is used after this.
    unsafe { rusty_alloc::init::heap_destroy(h) };
}
