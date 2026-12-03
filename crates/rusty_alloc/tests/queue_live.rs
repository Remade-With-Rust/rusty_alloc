//! `Heap::queues_live`: a collect sweeps only the bin queues marked as
//! possibly holding a page. A queue that holds a page while unmarked is
//! skipped, so a dead page in it is never retired. This drives the one
//! marking site the rest of the suite does not reach: a FULL page returning
//! to a bin queue that a collect has already emptied and unmarked.
//!
//! Own test binary: the assertions read this thread's heap counters, and
//! this thread must be the only user of the size class.
//!
//! Not under `secure`: page detection below relies on a fresh page handing
//! out its blocks in address order, which the secure build randomizes.
#![cfg(not(feature = "secure"))]

use rusty_alloc::alloc::{collect, free, malloc, stats, usable_size};

/// A size class nothing else in this process allocates, small enough that a
/// page holds several blocks: three quarters of the largest small object, an
/// eighth of a small page, so about ten blocks to a page in every geometry
/// (6,144 by default). It was a fixed 6,000, which the small profiles round
/// to a block that is a page of its own: each free then retired its page on
/// the spot and the FULL page this test needs never formed.
const SIZE: usize = rusty_alloc::types::SMALL_OBJ_SIZE_MAX * 3 / 4;

#[test]
fn a_full_page_returning_to_an_emptied_queue_is_still_collected() {
    // Fill page A: allocate until a block is not contiguous with the one
    // before it. That block is on page B, and finding A full on the way
    // parked A in the FULL queue.
    let first = malloc(SIZE);
    assert!(!first.is_null());
    // SAFETY: live block.
    let bsize = unsafe { usable_size(first) };
    let mut page_a = vec![first];
    let on_b = loop {
        let p = malloc(SIZE);
        assert!(!p.is_null());
        let prev = *page_a.last().unwrap();
        if p as usize != prev as usize + bsize {
            break p;
        }
        page_a.push(p);
        assert!(page_a.len() < 4096, "no page boundary found");
    };
    assert!(
        page_a.len() > 1,
        "page A held a single block; pick a smaller SIZE"
    );

    // Empty the bin queue: B's only block freed (B stays queued as its bin's
    // only page), then a collect retires B and leaves the queue empty, so the
    // sweep unmarks it.
    // SAFETY: each block is live and freed exactly once.
    unsafe { free(on_b) };
    let before_b = stats().pages_retired;
    collect(false);
    assert!(
        stats().pages_retired > before_b,
        "the collect did not retire the all-free page B"
    );

    // A's first free moves A from FULL back into the EMPTY bin queue. The rest
    // leave A all-free and its bin's only page, so the free path keeps it.
    for &p in &page_a {
        // SAFETY: live, freed exactly once.
        unsafe { free(p) };
    }
    let before_a = stats().pages_retired;
    // The sweep must visit A's queue. Unmarked, it is skipped: A is never
    // retired (and a debug build's invariant check fires first).
    collect(false);
    assert!(
        stats().pages_retired > before_a,
        "a page that returned from FULL to an emptied queue was not collected"
    );
}
