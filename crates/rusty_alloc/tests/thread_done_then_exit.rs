//! An explicit `thread_done` (`mi_thread_done`) followed by the thread's exit
//! must tear the heap down ONCE.
//!
//! REGRESSION TEST. `thread_done` released the heap box (to the box cache, or
//! back to the OS) but left the thread's done slot holding it, so the exit
//! hook ran `thread_done` a second time on the released box. With the box in
//! the cache, the second teardown parked it there twice and two live threads
//! were later handed the same `HeapBox`; with the box already reissued, it
//! tore down another thread's live heap. #67 guards the Windows hook with
//! `BACKING_PTR`; the pthread destructor had no guard at all.
//!
//! The checks are exact: the registry returns to its baseline, and eight live
//! threads hold eight distinct boxes.

use std::sync::{Arc, Barrier};

use rusty_alloc::alloc::{free, malloc};
use rusty_alloc::init;

fn live_heaps() -> usize {
    let mut n = 0;
    init::for_each_heap(&mut |_| n += 1);
    n
}

/// Live threads at once, each with a heap of its own.
const LIVE: usize = 8;
/// Above the small classes, so `--cfg ra_shared_light_heap` still gives each
/// thread a heap of its own.
const BLOCK: usize = 64 << 10;

/// The bug's usual symptom is not a failed assertion but a livelock: two
/// exiting threads tearing down one box spin forever in `heaps_unregister`.
/// Turn that into a failure instead of a CI job that never ends.
fn watchdog(secs: u64) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(secs));
        eprintln!("thread_done_then_exit: no progress in {secs} s (double teardown livelock?)");
        std::process::abort();
    });
}

// Under Miri the mock prim's TLS destructors never fire (`prim/mock.rs`), so
// no exit hook runs: there is no second teardown to catch, and the registry
// cannot return to its baseline when the live threads exit.
#[test]
#[cfg_attr(miri, ignore)]
fn explicit_thread_done_then_exit_tears_down_once() {
    watchdog(120);
    // Make sure the calling thread (and so the process) has its heap first.
    let p = malloc(BLOCK);
    assert!(!p.is_null());
    // SAFETY: p came from malloc above.
    unsafe { free(p) };
    for round in 0..64 {
        let base = live_heaps();
        std::thread::spawn(|| {
            let p = malloc(BLOCK);
            assert!(!p.is_null());
            // SAFETY: p came from malloc above.
            unsafe { free(p) };
            let hb = init::heap_box();
            // SAFETY: hb is this thread's live box and nothing tears it down
            // before the call; the thread allocates nothing afterwards, so its
            // exit hook is the only other teardown path.
            unsafe { init::thread_done(hb) };
        })
        .join()
        .unwrap();
        assert_eq!(
            live_heaps(),
            base,
            "round {round}: registry after explicit done + exit"
        );

        let barrier = Arc::new(Barrier::new(LIVE));
        // Every thread must be spawned before any is joined: they meet at the
        // barrier. Clippy's "use the iterator" would join each before the
        // next is spawned, and the first would wait forever.
        #[allow(clippy::needless_collect)]
        let threads: Vec<_> = (0..LIVE)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let p = malloc(BLOCK);
                    assert!(!p.is_null());
                    let hb = init::heap_box_fast() as usize;
                    // Every thread holds its heap until all have reported.
                    barrier.wait();
                    // SAFETY: p came from malloc above.
                    unsafe { free(p) };
                    hb
                })
            })
            .collect();
        let mut boxes: Vec<usize> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        boxes.sort_unstable();
        boxes.dedup();
        assert_eq!(
            boxes.len(),
            LIVE,
            "round {round}: two live threads share one heap box"
        );
        assert_eq!(
            live_heaps(),
            base,
            "round {round}: registry after the live threads exit"
        );
    }
}
