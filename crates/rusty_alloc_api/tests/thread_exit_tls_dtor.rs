//! A `thread_local!` destructor that allocates must not leave its thread's
//! heap behind.
//!
//! REGRESSION TEST for the Windows thread-exit heap leak, in the form
//! programs meet it: `RustyAlloc` as the `#[global_allocator]` and a
//! `thread_local!` whose destructor allocates. The allocator's exit hook is
//! an FLS callback, and the process's first allocation creates its slot
//! before std has one. std runs a thread's TLS destructors from its own FLS
//! callback (Rust 1.98 and later, rust-lang/rust#148799) or from a TLS
//! callback (earlier), and Windows runs both after ours. The destructor's
//! allocation then created a second heap for the dying thread that nothing
//! abandoned; `rusty_alloc`'s `tests/thread_exit_late.rs` has the mechanism.
//!
//! 4,096 such exits on Windows 11 left about 250 heaps registered and more
//! than 800 MiB committed that a forced `collect` could not return. The
//! registry is the measure here: one heap left behind per exit before the
//! fix, none after. Whether the destructor really ran after the hook is
//! std's business and is not asserted; no order may leave a heap behind.

#![cfg(all(windows, not(miri)))]

use std::hint::black_box;
use std::sync::atomic::{AtomicPtr, Ordering::SeqCst};

use rusty_alloc_api::RustyAlloc;

#[global_allocator]
static GLOBAL: RustyAlloc = RustyAlloc;

/// Above the small classes, so a thread always allocates it from a heap of
/// its own (`--cfg ra_shared_light_heap` serves small requests elsewhere).
const BLOCK: usize = 64 << 10;
const FILL: u8 = 0x5A;

/// The block the destructor allocated, for the test thread to check.
static LATE_BLOCK: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

struct AllocatesOnDrop;

impl Drop for AllocatesOnDrop {
    fn drop(&mut self) {
        let block = vec![FILL; BLOCK].into_boxed_slice();
        LATE_BLOCK.store(Box::into_raw(block).cast::<u8>(), SeqCst);
    }
}

thread_local! {
    static AT_EXIT: AllocatesOnDrop = const { AllocatesOnDrop };
}

fn live_heaps() -> usize {
    let mut n = 0;
    rusty_alloc::init::for_each_heap(&mut |_| n += 1);
    n
}

#[test]
fn a_tls_destructor_that_allocates_leaves_no_heap_behind() {
    let baseline = live_heaps();
    for exit in 0..8 {
        std::thread::spawn(|| {
            // First use registers the destructor.
            AT_EXIT.with(|_| {});
            black_box(vec![0u8; BLOCK]);
        })
        .join()
        .expect("thread panicked");
        // `join` waits on the thread handle, which is signalled only after
        // the thread has run every exit callback.

        let p = LATE_BLOCK.swap(core::ptr::null_mut(), SeqCst);
        assert!(!p.is_null(), "exit {exit}: the destructor did not run");
        // SAFETY: `Box::into_raw` of the destructor's BLOCK-byte box; the
        // thread has ended, so this is the only reference, reclaimed once.
        let late = unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(p, BLOCK)) };
        assert!(
            late.iter().all(|&b| b == FILL),
            "exit {exit}: the destructor's block was overwritten"
        );
        drop(late);
        assert_eq!(
            live_heaps(),
            baseline,
            "exit {exit}: the heap the destructor allocated from is still registered"
        );
    }
}
