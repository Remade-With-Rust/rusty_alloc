//! A dying thread's segment that still holds a live block is abandoned with
//! its free spans purged (`abandoned_page_purge`, documented as always on).
//!
//! From 0.3.0 until 2.6.1 the purge was gated on the wrong option index
//! (`guarded_min`), so it never ran by default; the spans were purged instead
//! by a forced pass in the teardown collect, which scheduled and purged them
//! one by one. That pass is gone (`Heap::collect_for_thread_exit`), so this
//! test is what keeps an abandoned segment from holding its pages.

use rusty_alloc::alloc::{free, malloc};
use rusty_alloc::{init, segment};

#[test]
#[cfg_attr(miri, ignore = "the miri mock's thread-exit destructors never fire")]
fn an_abandoned_segment_has_its_free_spans_purged() {
    use rusty_alloc::types::{
        LARGE_OBJ_SIZE_MAX, MEDIUM_OBJ_SIZE_MAX, SEGMENT_SLICE_SIZE, SLICES_PER_SEGMENT,
    };
    if !cfg!(any(unix, windows)) {
        return;
    }
    // Large blocks (a span each), three of them and the small block's page
    // in ONE segment; a geometry whose segments cannot hold that (the small
    // profiles) has nothing to show here.
    let big = (MEDIUM_OBJ_SIZE_MAX + 1).max(2 * SEGMENT_SLICE_SIZE);
    if big > LARGE_OBJ_SIZE_MAX || 3 * big.div_ceil(SEGMENT_SLICE_SIZE) + 2 > SLICES_PER_SEGMENT {
        return;
    }
    // No delayed purge, so no span is purged on the way: what is purged at
    // the end was purged by the abandon, which ignores `purge_delay`.
    rusty_alloc::options::set(15, -1);
    // A subprocess of its own: only threads in it pop its abandoned list, so
    // nothing else in this process can adopt the segment before we look.
    let sp = init::subproc_new();
    assert!(sp < 64, "no subprocess id left");
    let keep = std::thread::spawn(move || {
        init::subproc_add_current_thread(sp);
        let keep = malloc(100);
        assert!(!keep.is_null());
        // Three large blocks freed in a row: spans that coalesce into a free
        // span of the thread's segment.
        let blocks: Vec<*mut u8> = (0..3).map(|_| malloc(big)).collect();
        for &p in &blocks {
            assert!(!p.is_null());
            // SAFETY: a live block of `big` bytes, written and freed once.
            unsafe {
                p.write_bytes(0x5A, big);
                free(p);
            }
        }
        keep.expose_provenance()
    })
    .join()
    .expect("the worker");
    let keep = core::ptr::with_exposed_provenance_mut::<u8>(keep);
    let seg = segment::segment_of(keep);
    // SAFETY: `keep` is live, so its segment is mapped; it is abandoned in a
    // subprocess no running thread belongs to, so nothing mutates it.
    unsafe {
        assert_eq!(
            (*seg).thread_id.load(core::sync::atomic::Ordering::Acquire),
            0,
            "setup: the segment was not abandoned"
        );
        let mut spans = 0;
        let mut s = (*seg).free_spans;
        while !s.is_null() {
            spans += 1;
            assert!(
                (*s).purged && !(*s).partly,
                "an abandoned segment kept a free span of {} slices resident",
                (*s).slice_count
            );
            s = (*s).next;
        }
        assert!(spans > 0, "setup: the segment has no free span");
        free(keep);
    }
}
