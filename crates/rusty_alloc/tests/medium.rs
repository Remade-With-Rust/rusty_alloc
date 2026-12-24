//! Medium sizes (past the direct table, up to `MEDIUM_OBJ_SIZE_MAX`): served
//! from their queue's front page (`alloc::malloc_medium`). A file of its own:
//! `heaps.rs` lowers a process-wide option these counts depend on.

use rusty_alloc::types::{MEDIUM_OBJ_SIZE_MAX, SMALL_SIZE_MAX};
use rusty_alloc::{alloc, init};

/// A medium size is served from its bin's queue front, not by a generic trip
/// per call: the tight loop leaves its block on `local_free`, and the swap in
/// `malloc_medium` is what finds it there.
#[test]
fn a_medium_loop_stays_off_the_generic_path() {
    const PAIRS: usize = if cfg!(miri) { 200 } else { 25_000 };
    let h = init::create_heap(0, true, -1);
    // SAFETY: `h` is ours, freshly created, and destroyed below.
    unsafe {
        for size in [SMALL_SIZE_MAX + 1, 2 * SMALL_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX] {
            alloc::free(alloc::heap_malloc_fast(h, size));
            let g0 = (*(*h).heap.get()).stats.generic;
            // Past the periodic collect's countdown (10,000 trips): a miss path
            // that served the block without resetting it left the swap
            // refused, and every pair after that took a generic trip.
            for _ in 0..PAIRS {
                let p = alloc::heap_malloc_fast(h, size);
                assert!(!p.is_null());
                alloc::free(p);
            }
            let trips = (*(*h).heap.get()).stats.generic - g0;
            assert!(
                trips <= PAIRS as u64 / 10,
                "{size} B: {trips} generic trips in {PAIRS} pairs"
            );
        }
        init::heap_destroy(h);
    }
}

/// Medium blocks under random replacement: pages fill, park, come back and
/// grow, and every live block keeps its own bytes throughout.
#[test]
fn medium_churn_never_hands_out_a_live_block() {
    let h = init::create_heap(0, true, -1);
    // SAFETY: `h` is ours; every pointer is used within its own size.
    unsafe {
        let mut live: Vec<(*mut u8, usize, u8)> = Vec::new();
        let mut r = 12345u64;
        for step in 0..if cfg!(miri) { 300 } else { 20_000usize } {
            r = r.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let i = (r >> 33) as usize;
            if live.len() >= 60 {
                let (p, n, tag) = live.swap_remove(i % live.len());
                assert_eq!((*p, *p.add(n - 1)), (tag, tag), "block overwritten");
                alloc::free(p);
            }
            let n = SMALL_SIZE_MAX + 1 + i % (4 * SMALL_SIZE_MAX);
            let p = alloc::heap_malloc_fast(h, n);
            assert!(!p.is_null());
            let tag = step as u8;
            p.write(tag);
            p.add(n - 1).write(tag);
            live.push((p, n, tag));
        }
        for (p, n, tag) in live {
            assert_eq!((*p, *p.add(n - 1)), (tag, tag), "block overwritten");
            alloc::free(p);
        }
        init::heap_destroy(h);
    }
}
