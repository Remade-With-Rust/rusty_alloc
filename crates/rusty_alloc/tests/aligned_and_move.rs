//! Random replacement through the aligned entry point and the moving
//! `realloc`: every block is aligned as asked, keeps its own bytes, and is
//! never handed out twice. The aligned path may swap a page's lists and pop
//! from a class other than the request's own; the moving `realloc` frees the
//! old block from its own copy of the free path. Each round also hands some
//! blocks to another thread to free, which turns the heap's short cuts off.

use rusty_alloc::alloc;
use rusty_alloc::types::SMALL_SIZE_MAX;

struct Block {
    p: *mut u8,
    size: usize,
    tag: u8,
}

impl Block {
    fn fill(p: *mut u8, size: usize, tag: u8) -> Self {
        assert!(!p.is_null());
        // SAFETY: `p` is a live block of at least `size` bytes.
        unsafe { p.write_bytes(tag, size) };
        Self { p, size, tag }
    }

    fn check(&self, upto: usize) {
        // SAFETY: the block is live and `upto <= self.size`.
        let bytes = unsafe { core::slice::from_raw_parts(self.p, upto) };
        assert!(bytes.iter().all(|&b| b == self.tag), "block overwritten");
    }
}

fn churn(steps: usize, seed: u64, hand_off: bool) {
    let mut live: Vec<Block> = Vec::new();
    let mut away: Vec<usize> = Vec::new();
    let mut r = seed;
    let mut next = |n: usize| {
        r = r.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (r >> 33) as usize % n
    };
    for step in 0..steps {
        let tag = step as u8;
        // Mostly small sizes, some past the direct table.
        let limit = if next(8) == 0 {
            4 * SMALL_SIZE_MAX
        } else {
            300
        };
        let size = 1 + next(limit);
        if live.len() < LIVE || next(3) == 0 {
            // Up to 4 KiB: past 256 a medium class is not a multiple of the
            // alignment, so only the check on the address keeps this true.
            let align = 8usize << next(10);
            let p = alloc::malloc_aligned(size, align);
            assert_eq!(p as usize % align, 0, "{size} B at {align}");
            live.push(Block::fill(p, size, tag));
        } else {
            let old = live.swap_remove(next(live.len()));
            old.check(old.size);
            // SAFETY: `old.p` is live and ours; it is not used again.
            let p = unsafe { alloc::realloc(old.p, size) };
            assert!(!p.is_null());
            let kept = old.size.min(size);
            Block { p, ..old }.check(kept);
            live.push(Block::fill(p, size, tag));
        }
        while live.len() > LIVE + LIVE / 2 {
            let b = live.swap_remove(next(live.len()));
            b.check(b.size);
            if hand_off && next(4) == 0 {
                away.push(b.p as usize);
            } else {
                // SAFETY: `b.p` is live and ours; it is not used again.
                unsafe { alloc::free(b.p) };
            }
        }
        if away.len() >= HAND_OFF || (step + 1 == steps && !away.is_empty()) {
            let batch = core::mem::take(&mut away);
            std::thread::spawn(move || {
                for p in batch {
                    // SAFETY: the block was handed over and is freed once.
                    unsafe { alloc::free(p as *mut u8) };
                }
            })
            .join()
            .unwrap();
        }
    }
    for b in live {
        b.check(b.size);
        // SAFETY: `b.p` is live and ours; it is not used again.
        unsafe { alloc::free(b.p) };
    }
}

// Under Miri every byte of every live block is tracked: the full shape took
// 2.7 GB there. A smaller live set reaches the same paths in fewer steps.
const STEPS: usize = if cfg!(miri) { 150 } else { 60_000 };
const LIVE: usize = if cfg!(miri) { 12 } else { 40 };
const HAND_OFF: usize = if cfg!(miri) { 4 } else { 16 };

#[test]
fn aligned_and_moving_churn_keeps_every_block() {
    churn(STEPS, 12345, false);
}

#[test]
fn aligned_and_moving_churn_with_frees_from_another_thread() {
    churn(STEPS, 54321, true);
}
