//! A heap created while its thread is already exiting must be abandoned like
//! any other.
//!
//! REGRESSION TEST for the Windows thread-exit heap leak (2.7.0 and
//! earlier). Our exit hook is the callback of an FLS slot, created at the
//! process's first allocation, and Windows runs a dying thread's FLS
//! callbacks in slot order. A callback of a
//! LATER slot that allocates finds the thread's heap gone and gets a new one,
//! which was stored in the slot whose callback had already run: nothing ever
//! abandoned it. It stayed registered to a dead thread, with its pages and
//! every abandoned segment it had adopted, out of reach of a forced `collect`,
//! until a later thread happened to get the same TEB address. Since Rust 1.98
//! std's `thread_local!` destructors run from exactly such a callback
//! (`rusty_alloc-api`'s `tests/thread_exit_tls_dtor.rs` is that case); this
//! test builds the order itself, so it does not depend on what std does.
//!
//! The registry is the measure, and it is exact: one heap left behind per
//! thread exit before the fix, none after.

#![cfg(all(windows, not(miri)))]

use core::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering::SeqCst};

use rusty_alloc::alloc::{free, malloc};
use rusty_alloc::init;
use windows_sys::Win32::System::Threading::{FlsAlloc, FlsSetValue};

/// Above the small classes, so a thread always allocates it from a heap of
/// its own (`--cfg ra_shared_light_heap` serves small requests elsewhere).
const BLOCK: usize = 64 << 10;
const FILL: u8 = 0x5A;

/// What `allocate_at_exit` found: 1 when our exit hook had already run on the
/// thread, 2 when it had not, 0 when the callback never ran.
static HOOK_RAN: AtomicUsize = AtomicUsize::new(0);
/// The block `allocate_at_exit` allocated, for the test thread to check.
static LATE_BLOCK: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

fn live_heaps() -> usize {
    let mut n = 0;
    init::for_each_heap(&mut |_| n += 1);
    n
}

/// The callback of the late slot. It runs on the dying thread and must not
/// unwind, so it only records; the test thread does the asserting.
unsafe extern "system" fn allocate_at_exit(_: *const c_void) {
    // Our hook leaves the heap slot at the empty sentinel.
    let hook_ran = init::heap_box_fast() == init::empty_heap_box_ptr();
    HOOK_RAN.store(if hook_ran { 1 } else { 2 }, SeqCst);
    let p = malloc(BLOCK);
    if !p.is_null() {
        // SAFETY: a live block of BLOCK bytes that nothing else knows yet.
        unsafe { p.write_bytes(FILL, BLOCK) };
    }
    LATE_BLOCK.store(p, SeqCst);
}

#[test]
fn a_heap_created_after_the_exit_hook_is_abandoned() {
    // The process's first allocation creates our done slot, so the slot
    // allocated next has a higher index and its callback runs later.
    let keep = malloc(BLOCK);
    assert!(!keep.is_null());
    // SAFETY: a callback of the FLS signature, for the life of the process.
    let slot = unsafe { FlsAlloc(Some(allocate_at_exit)) };
    assert_ne!(slot, u32::MAX, "FlsAlloc failed");

    let baseline = live_heaps();
    for exit in 0..8 {
        std::thread::spawn(move || {
            // The thread's own heap, which our exit hook abandons.
            let p = malloc(BLOCK);
            assert!(!p.is_null());
            // SAFETY: allocated above, freed once. The slot is live, and a
            // non-null value is what makes its callback run for this thread.
            unsafe {
                free(p);
                assert_ne!(FlsSetValue(slot, core::ptr::without_provenance(1)), 0);
            }
        })
        .join()
        .expect("thread panicked");
        // `join` waits on the thread handle, which is signalled only after
        // the thread has run every exit callback.

        // If this fails the test no longer builds the case: Windows ran the
        // later slot's callback first, and nothing below means anything.
        assert_eq!(
            HOOK_RAN.swap(0, SeqCst),
            1,
            "exit {exit}: the late FLS callback did not run after the exit hook"
        );
        let p = LATE_BLOCK.swap(core::ptr::null_mut(), SeqCst);
        assert!(!p.is_null(), "exit {exit}: malloc failed in the callback");
        // SAFETY: BLOCK bytes allocated and filled by the callback; the
        // thread has ended, so this is the only reference, freed once.
        unsafe {
            let intact = core::slice::from_raw_parts(p, BLOCK)
                .iter()
                .all(|&b| b == FILL);
            assert!(intact, "exit {exit}: the late block was overwritten");
            free(p);
        }
        assert_eq!(
            live_heaps(),
            baseline,
            "exit {exit}: the heap created after the exit hook is still registered"
        );
    }
    // SAFETY: allocated at the top, freed once.
    unsafe { free(keep) };
}
