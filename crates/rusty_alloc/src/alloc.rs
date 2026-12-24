//! Public allocation entry points (mirrors `alloc.c`/`free.c` routing).
//!
//! M4: NO LOCK. Each thread allocates from its own TLS heap; `free` routes by
//! ownership — the segment's `thread_id` decides between the owner's local
//! path and the loom-modeled remote protocol. `usable_size`/`realloc`/`expand`
//! work on any thread's blocks (they only read page metadata that is stable
//! while the block is live).

use core::ptr;
use core::sync::atomic::Ordering;

use crate::heap::Heap;
use crate::init;
use crate::page::{Block, Page, pflags, remote_free};
use crate::segment::{self, Segment, SegmentKind, page_of, segment_of};
use crate::types::{BIN_HUGE, SMALL_SIZE_MAX};

/// Recover the block start from a possibly-interior pointer (aligned-at
/// blocks). Identity unless the page carries `has_aligned`.
///
/// # Safety
/// `pg` must be the live page of `p`.
unsafe fn unalign(pg: *mut Page, p: *mut u8) -> *mut u8 {
    // SAFETY: page fields are stable while any of its blocks are live.
    unsafe {
        if (*pg).flags.load(Ordering::Relaxed) & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK) == 0 {
            return p;
        }
        // `page_area(seg, page_index(seg, pg))` recovers a value the page is
        // already carrying. `Page::area` IS `seg + idx * SEGMENT_SLICE_SIZE`,
        // written once at carve, so the round-trip through a slot index buys
        // nothing and costs `segment_of`'s mask, a `movabs; mul; shr` magic
        // divide by `size_of::<Page>()` (88 = 8 * 11 — `docs/opps.md` #1) and
        // the scale back up. One load replaces all of it.
        let area = (*pg).area;
        debug_assert!(
            {
                let seg = segment_of(p);
                area == segment::page_area(seg, segment::page_index(seg, pg))
            },
            "unalign: Page::area disagrees with page_area(page_index(..))"
        );
        // One block, and it begins at `area` — the old code reached the same
        // answer through `(off / bsize) * bsize` with `off < bsize`, paying a
        // division to compute zero.
        if (*pg).flags.load(Ordering::Relaxed) & pflags::SINGLE_BLOCK != 0 {
            return area;
        }
        let off = p.addr() - area.addr();
        let bsize = (*pg).block_size;
        // `off / bsize` by a RUNTIME divisor is a real `div`, and because this
        // function inlines into `free_general`, `usable_size_slow`,
        // `malloc_aligned_at_slow` and the aligned realloc family, that ONE
        // source division was emitted right across the binary.
        //
        // Two facts remove it. A SINGLE_BLOCK page holds exactly one block and
        // it starts at `area`, so the round-down is the identity there and
        // needs no arithmetic — which also excludes the only pages whose
        // `block_size` is not a bin size (`slices * SEGMENT_SLICE_SIZE`, any
        // odd part). What remains is a BINNED page, and every bin size is
        // `odd << k` with odd in {1,3,5,7}, so the division is by one of four
        // compile-time constants. See `bins::div_by_block_size`.
        // With SINGLE_BLOCK handled above, `bsize` is necessarily
        // `bins::bin_size(bin)`, so `div_by_block_size` applies and its
        // diverging arm is unreachable. This removes the `div` from all five
        // functions this one inlines into.
        area.add(crate::bins::div_by_block_size(off, bsize) * bsize)
    }
}

/// `free_local_at` on the owning heap, for [`free_general`]'s local arm.
///
/// [`owner_heap`] inlined there carried its fallback — `my_heap()`, which can
/// CREATE the heap — as a non-tail call, and that one call gave
/// `free_general` a three-register frame paid by every general free,
/// including the cross-thread frees it hands to `remote_free` and never
/// reach this arm (callgrind, opscan `xthread`). Here the common case is a
/// tail call and the fallback is its own cold function.
///
/// # Safety
/// As [`owner_heap`] and `Heap::free_local_at`.
#[inline(always)]
unsafe fn free_local_owned(seg: *mut Segment, pg: *mut Page, block: *mut u8) {
    // SAFETY: forwarded contract.
    unsafe {
        let xh = (*pg).xheap.load(core::sync::atomic::Ordering::Acquire);
        if xh == 0 {
            return free_local_no_xheap(seg, pg, block);
        }
        (*(*init::box_of_xheap(xh)).heap.get()).free_local_at(seg, pg, block);
    }
}

/// [`owner_heap`]'s fallback arm, out of line so its call stays out of
/// `free_general`'s frame.
///
/// # Safety
/// As [`free_local_owned`].
#[cold]
#[inline(never)]
unsafe fn free_local_no_xheap(seg: *mut Segment, pg: *mut Page, block: *mut u8) {
    // SAFETY: forwarded contract.
    unsafe { (*owner_heap(pg)).free_local_at(seg, pg, block) };
}

/// The heap that OWNS `pg` — recovered from the page's `xheap` back-pointer
/// (container-of over the `HeapBox`'s offset-0 delayed list), so it is right
/// even when the thread holds several first-class heaps.
///
/// # Safety
/// `pg` must be a live page.
#[inline]
unsafe fn owner_heap(pg: *mut Page) -> *mut Heap {
    // SAFETY: page metadata is stable while any of its blocks are live.
    unsafe {
        let xh = (*pg).xheap.load(core::sync::atomic::Ordering::Acquire);
        if xh != 0 {
            (*init::box_of_xheap(xh)).heap.get()
        } else {
            // Pre-M6 pages / fallback. Reaching here on a thread whose heap
            // creation FAILED is impossible for a live page: the local free
            // path requires this thread to own the segment, which requires it
            // to have allocated, which requires a created heap.
            let h = my_heap();
            debug_assert!(!h.is_null(), "owner_heap fallback on a heapless thread");
            h
        }
    }
}

/// This thread's heap, creating it on first use — NULL when creation fails
/// (memory exhaustion). Every caller is a slow path and must treat null as
/// "the allocation fails": return null / skip the bookkeeping. The malloc
/// FAST path never sees this — the TLS slot holds the immortal sentinel, and
/// `malloc_slow` performs its own null check after `ensure_heap`.
#[inline]
fn my_heap() -> *mut Heap {
    let hb = init::heap_box();
    if hb.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: non-null ⇒ this thread's live box.
    unsafe { (*hb).heap.get() }
}

/// Catch a FOREIGN pointer handed to `free` — one this allocator never
/// returned — before it is used to derive metadata (hardening gate H-19,
/// residual risk R-001).
///
/// `free` masks the pointer to a 32 MiB segment base and reads `slice_offset`
/// out of it. For a pointer we own that is correct by construction; for a
/// pointer belonging to *another* allocator it reads whatever happens to sit
/// at that address and follows it. That is the mechanism behind the
/// mixed-allocator crashes this project has already documented (a
/// jemalloc-linked redis under `LD_PRELOAD`), and upstream mimalloc's
/// `mi_free` has the identical shape.
///
/// The global segment map already answers "is this address in a window we
/// own?" in one load and one bit test — it was built for
/// `mi_is_in_heap_region` and simply was not wired to the free path. It is
/// wired here **under `debug_assertions` and `debug_checks` only**, because:
///
///   * it is a DIAGNOSTIC, not a safety oracle — a racing segment release can
///     flip the answer, so a hard release-mode abort could fire on a
///     legitimate free; and
///   * on the release fast path it would cost a dependent load of a 1 MiB
///     sparse table per free, which is exactly the kind of cost this crate
///     measures before adopting.
///
/// What it buys: every test, every Miri run, every fuzz iteration and every
/// debug-built consumer now turns "mysterious corruption later" into "this
/// pointer was not ours, at this call". That is where the bug is findable.
///
/// The check is `assert!`, not `debug_assert!`. A `debug_assert!` inside this
/// cfg compiles OUT of `--release --features debug_checks`, which made the
/// feature vacuous in exactly the build a consumer enables it for
/// (OH-rusty_alloc-7).
#[inline(always)]
fn debug_foreign_pointer_guard(p: *mut u8) {
    #[cfg(any(debug_assertions, feature = "debug_checks"))]
    {
        assert!(
            crate::segment_map::contains(p),
            "rusty_alloc: free() called on a pointer this allocator never returned \
             ({p:p} is not in any registered segment window). A foreign pointer here \
             reads metadata from memory we do not own — see UNSAFE.md and R-001."
        );
    }
    #[cfg(not(any(debug_assertions, feature = "debug_checks")))]
    {
        let _ = p;
    }
}

/// Bump a per-heap realloc counter, tolerating a heapless thread (a thread
/// whose heap creation failed under memory exhaustion has no counters).
///
/// DEBUG ONLY, and that is the point: like `Heap::stat_alloc`/`stat_free` — and
/// like upstream's `MI_STAT` — the realloc counters exist for diagnostics, not
/// for the shipped allocator. Keeping them live cost the RELEASE realloc path a
/// full `my_heap()` resolution (a TLS load, a null check, a `heap.get()`) on
/// every call, purely to increment a number nobody reads in production — the
/// realloc decision itself needs only `usable_size(p)`, never the owning heap.
/// In release this compiles to nothing and the resolution disappears.
#[inline]
fn stat_realloc(in_place: bool) {
    #[cfg(debug_assertions)]
    {
        let h = my_heap();
        if !h.is_null() {
            // SAFETY: own live heap; counters only.
            unsafe {
                if in_place {
                    (*h).stats.realloc_in_place += 1;
                } else {
                    (*h).stats.realloc_moved += 1;
                }
            }
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = in_place;
    }
}

/// The calling thread's id ([`init::thread_id`]) as an x86-64 memory operand,
/// for a compare that needs no register.
#[cfg(all(target_arch = "x86_64", target_os = "linux", not(miri)))]
macro_rules! thread_id_operand {
    () => {
        "fs:0"
    };
}
#[cfg(all(target_arch = "x86_64", windows, not(miri)))]
macro_rules! thread_id_operand {
    () => {
        "gs:[0x30]"
    };
}

/// Allocate `size` bytes (8-byte aligned; 16-multiple bins are 16-aligned).
/// `malloc(0)` returns a valid unique pointer.
///
/// The fast path here reads through RAW POINTERS only and takes ONE branch
/// beyond the size class test. The TLS slot is never null — an uninitialised
/// thread holds the shared empty-heap SENTINEL, whose direct table of empty
/// pages routes the first allocation to [`malloc_slow`] exactly as an
/// exhausted real page does — so the "is this thread initialised?" test is
/// gone from the hot path entirely, and no `&mut` is ever formed on a heap
/// that might be the shared sentinel. The miss is a tail call, so the fast
/// path also needs no callee-saved registers.
///
/// The miss takes `size` FIRST. It took the heap box first until 2.4.1, and
/// since `size` arrives in the first argument register, every `malloc` opened
/// with a register move to put it where the cold call wanted it: one
/// instruction on the hot path for the benefit of the cold one (callgrind:
/// 1.00 Ir per call on the entry line; perl 608,388 of them).
#[inline]
pub fn malloc(size: usize) -> *mut u8 {
    malloc_impl::<true, true>(size)
}

/// WebAssembly has no argument registers: an argument is a local, in any
/// position, so the two orders of each miss are one function there and the
/// second symbol is only bytes in every visitor's download. The same goes for
/// `realloc_move_out`'s two copies (`docs/opps.md`, "Off-Linux paths").
const ONE_ORDER: bool = cfg!(target_arch = "wasm32");

/// [`malloc`], with the miss's argument order chosen by the caller:
/// `SIZE_FIRST` where `size` arrives in the first argument register (`malloc`
/// itself), heap-first where it arrives in the second (`realloc`'s null arm,
/// whose slow trips each paid three register moves under the other order:
/// lua +12,174 Ir over 4,151 trips).
#[inline(always)]
fn malloc_impl<const SIZE_FIRST: bool, const DRY: bool>(size: usize) -> *mut u8 {
    let hb = init::heap_box_fast();
    // SAFETY: raw reads only — `hb` may be the shared immortal sentinel (see
    // `heap_box_fast`), which must never see a `&mut` or a write. `direct`
    // entries always point at a live page of this thread's heap or at the
    // immortal empty-page sentinel, and `page_pop` on the sentinel returns
    // null before its first store.
    unsafe {
        if size <= SMALL_SIZE_MAX {
            let w = crate::types::wsize_from_size(size);
            let h = (*hb).heap.get();
            let p = (*h).direct[w];
            let b = crate::page::page_pop(p);
            if !b.is_null() {
                #[cfg(debug_assertions)]
                {
                    // Raw-pointer RMW: `b` is non-null, so `h` is this
                    // thread's REAL heap (the sentinel never yields a block).
                    (*h).stats.allocs += 1;
                }
                return b;
            }
            // The miss knows WHY it missed, and says so: a dry list and a
            // non-small size go to different cold symbols, at no cost here
            // (each was a jump to a stub already). The dry one gets the page
            // it just looked at.
            //
            // `DRY` is false at ONE site, the allocation inside a moving
            // `realloc`, and that is measured: there the miss is a real call
            // with the copy length live across it, in the register the page
            // would have to travel in, and LLVM answered by giving the whole
            // function a fourth callee-saved register again —
            // `realloc_live` 46.0 -> 50.0 Ir on EVERY call (lua +1,165,302
            // allocator Ir) to save 45 on 1,179 of them.
            if DRY {
                return if SIZE_FIRST && !ONE_ORDER {
                    malloc_dry(size, hb, p)
                } else {
                    malloc_dry_hb_first(hb, size, p)
                };
            }
        }
        // Every size past the table, and at the `!DRY` site the dry list too:
        // ONE call there, and to a `#[cold]` symbol. Both halves are measured
        // on `realloc_move_out` (vec_global, 10,000 steps, against the tree
        // before `malloc_medium`): one cold call -36,824; two cold calls, the
        // dry list going to `malloc_slow`, +43,922; one call not marked cold
        // +114,994, because LLVM then keeps the copy length in a callee-saved
        // register on every call instead of saving it around the miss.
        if SIZE_FIRST && !ONE_ORDER {
            malloc_medium(size, hb)
        } else {
            malloc_medium_hb_first(hb, size)
        }
    }
}

/// `malloc`'s other miss: a size past the direct table.
///
/// A medium size (up to [`crate::types::MEDIUM_OBJ_SIZE_MAX`]) has a queue
/// like any other, one bin computation away, and its front page is served
/// here exactly as [`malloc`] and [`malloc_dry`] serve a small one: pop, or
/// swap `local_free` in and pop. It went through the generic path's frame,
/// guard test and collect on every call (opscan `big`: 1.000 generic trips
/// per operation).
///
/// Peeking at `free` ALONE from here is the refuted form (`big` +25.00, see
/// [`malloc_slow_body`]): a tight alloc/free loop leaves the block on
/// `local_free`, so that peek never hits. The swap is what makes it pay.
///
/// The miss goes on to [`crate::heap::Heap::malloc_medium_dry`] with the bin
/// in hand rather than starting the generic path over: on a real program the
/// miss is common (perl: 7,693 of 7,707 medium requests).
///
/// The sentinel needs no test: its queues are empty, so it falls through to
/// [`malloc_slow`], which recognises it.
///
/// # Safety
/// As [`malloc_slow`].
#[cold]
#[inline(never)]
unsafe fn malloc_medium(size: usize, hb: *mut init::HeapBox) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        match medium_hit::<false>(size, hb) {
            Medium::Hit(b) => b,
            Medium::Dry(bin) => malloc_medium_dry(size, hb, bin),
            Medium::Other => malloc_slow(size, hb),
        }
    }
}

/// [`malloc_medium`] for a caller holding `size` in the SECOND argument
/// register (see [`malloc_slow_hb_first`]).
///
/// # Safety
/// As [`malloc_slow`].
#[cold]
#[inline(never)]
unsafe fn malloc_medium_hb_first(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        match medium_hit::<true>(size, hb) {
            Medium::Hit(b) => b,
            Medium::Dry(bin) => malloc_medium_dry(size, hb, bin),
            Medium::Other => malloc_slow_hb_first(hb, size),
        }
    }
}

/// What [`medium_hit`] found.
enum Medium {
    /// A block.
    Hit(*mut u8),
    /// This bin has a front page and it had nothing ready.
    Dry(usize),
    /// Not a medium size, an empty queue, or a heap that receives
    /// cross-thread frees (`Heap::saw_remote_free` says why those stay off
    /// the queue front).
    Other,
}

/// # Safety
/// As [`malloc_slow`].
#[inline(always)]
unsafe fn medium_hit<const SMALL_TOO: bool>(size: usize, hb: *mut init::HeapBox) -> Medium {
    // `SMALL_TOO`: a small size does arrive through the heap-first symbol, from
    // the allocation inside a moving `realloc` (`malloc_impl`'s `DRY`), and
    // both bounds are one compare. `malloc` itself has tested the lower one.
    let out = if SMALL_TOO {
        size.wrapping_sub(SMALL_SIZE_MAX + 1) >= crate::types::MEDIUM_OBJ_SIZE_MAX - SMALL_SIZE_MAX
    } else {
        // Told, not tested: `bins::bin` drops its small arm on it (-3 Ir).
        // SAFETY: the size-first symbol is reached only from `malloc_impl`
        // past its `size <= SMALL_SIZE_MAX` arm, which returns (`DRY`).
        unsafe { core::hint::assert_unchecked(size > SMALL_SIZE_MAX) };
        size > crate::types::MEDIUM_OBJ_SIZE_MAX
    };
    if out {
        return Medium::Other;
    }
    // SAFETY: raw reads only until a block is in hand, as in `malloc_impl`:
    // `hb` may be the sentinel, whose queues are permanently empty. A queue's
    // front page is a live page of this thread's heap.
    unsafe {
        let h = (*hb).heap.get();
        if (*h).saw_remote_free {
            return Medium::Other;
        }
        let bin = crate::bins::bin(size);
        let p = (*h).pages[bin].first;
        if p.is_null() {
            return Medium::Other;
        }
        let b = crate::page::page_pop(p);
        if !b.is_null() {
            #[cfg(debug_assertions)]
            {
                (*h).stats.allocs += 1;
            }
            return Medium::Hit(b);
        }
        match swap_trip(hb, p) {
            Some(b) => Medium::Hit(b),
            None => Medium::Dry(bin),
        }
    }
}

/// [`malloc_medium`]'s miss.
///
/// # Safety
/// `hb` is this thread's real box, and `bin` is `size`'s bin.
#[cold]
#[inline(never)]
unsafe fn malloc_medium_dry(size: usize, hb: *mut init::HeapBox, bin: usize) -> *mut u8 {
    // SAFETY: a sentinel never reaches here (its queues are empty), so this
    // is the thread's own live heap; `&mut Heap` is formed only once the
    // deferred hook has been ruled out.
    unsafe {
        let h = (*hb).heap.get();
        if (*h).deferred_due {
            return malloc_slow_deferred(h, size);
        }
        (*h).malloc_medium_dry(size, bin).0
    }
}

/// `malloc`'s small miss: the direct page's `free` list is dry.
///
/// **The swap trip.** A page's blocks come back on `local_free`, and the next
/// allocation that finds `free` dry moves that list over and carries on. That
/// is the commonest reason a real program leaves the fast path at all —
/// perl: 6,175 of its slow trips did nothing else; sqlite: 2,478 of 2,729 —
/// and it went the whole way round: the generic path's entry, the heartbeat,
/// the bin, the queue front, the collect, the direct-table check. 63 to 72
/// instructions to move one pointer (callgrind, census 4, vein 6).
///
/// Here it is the move and the pop, when the heartbeat has nothing to do:
///
/// - no cross-thread free is waiting on the heap's delayed list (the
///   heartbeat's first duty — the same peek it makes);
/// - no deferred-free hook is registered (its second);
/// - the periodic-collect countdown has not run out. It is DECREMENTED here,
///   so the sweep comes round after exactly as many slow trips as before;
/// - guarded sampling is off, since the generic path is where a sample is
///   taken.
///
/// Otherwise, and whenever `local_free` is empty too, this is `malloc_slow`
/// — by a JUMP to it, not a copy of it. Inlined here, the generic call stopped
/// being a tail call (its pair return, narrowed to the pointer, no longer met
/// a lone `ret`), and a dry trip with nothing to swap paid 14 instructions
/// where `malloc_slow` pays 8; behind the jump it pays 4 more than before
/// the split, which is the price of asking (perl: 1,226 such trips).
/// The page's cross-thread list is not collected by the swap; it is the next
/// time both lists are dry, which the generic path still handles. With no
/// other thread freeing into the page the blocks come out in the same order
/// as before, so a single-threaded program's addresses do not change.
///
/// # Safety
/// As [`malloc_slow`], with `pg` the page `hb`'s direct table holds for
/// `size`, its `free` list empty.
#[cold]
#[inline(never)]
unsafe fn malloc_dry(size: usize, hb: *mut init::HeapBox, pg: *mut Page) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        if let Some(b) = swap_trip(hb, pg) {
            return b;
        }
        malloc_slow(size, hb)
    }
}

/// [`malloc_dry`] for a caller holding `size` in the SECOND argument
/// register (see [`malloc_slow_hb_first`]).
///
/// # Safety
/// As [`malloc_dry`].
#[cold]
#[inline(never)]
unsafe fn malloc_dry_hb_first(hb: *mut init::HeapBox, size: usize, pg: *mut Page) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        if let Some(b) = swap_trip(hb, pg) {
            return b;
        }
        malloc_slow_hb_first(hb, size)
    }
}

/// The swap itself: `Some(block)` when `pg` had frees to hand back and the
/// heartbeat had nothing to do, `None` for the generic path.
///
/// # Safety
/// As [`malloc_dry`].
#[inline(always)]
unsafe fn swap_trip(hb: *mut init::HeapBox, pg: *mut Page) -> Option<*mut u8> {
    // SAFETY: `pg` is a live page of this thread's heap or the immortal
    // empty-page sentinel. The sentinel is never freed into, so a non-null
    // `local_free` proves `pg` is a real page and `hb` this thread's real,
    // initialised box; every write below is behind that test.
    unsafe {
        let lf = (*pg).local_free;
        if lf.is_null() {
            return None;
        }
        let h = (*hb).heap.get();
        let quiet = (crate::ONE_THREAD || (*hb).delayed.head.load(Ordering::Acquire) == 0)
            && !(crate::GUARD_PAGES && (*h).guarded_rate != 0)
            && !crate::options::deferred_registered();
        if !quiet {
            return None;
        }
        // One decrement whose wrap means "it was zero" (as the generic
        // path's own): a wrap puts the zero back and leaves the trip, and
        // the sweep, to the generic path.
        let left = (*h).generic_countdown.wrapping_sub(1);
        (*h).generic_countdown = left;
        if left == usize::MAX {
            (*h).generic_countdown = 0;
            return None;
        }
        #[cfg(debug_assertions)]
        {
            (*h).stats.allocs += 1;
        }
        Some(crate::page::page_swap_pop(pg, lf))
    }
}

/// [`malloc`] for C++ `operator new`: the same fast path, but the miss TAIL
/// CALLS a cold arm that also runs the caller's out-of-memory handler, so the
/// caller needs no null test of its own.
///
/// This exists because of what a null test costs the caller. `malloc`'s miss
/// is a tail call precisely so its fast path needs no callee-saved registers
/// (see its doc) — but a caller that inspects the RESULT and may then use
/// `size` again has to keep `size` alive across that call, and one live value
/// is enough to give the whole function a frame. On `larson-sized` that frame
/// cost the `operator new[]` export **3.00 Ir on every allocation**, 5.8% of
/// the allocator, for an OOM arm that never runs.
///
/// `on_oom` is a plain `fn` pointer rather than a generic so this stays a
/// single instantiation; it is passed straight through to the cold arm, so it
/// is never live across anything either, and LLVM folds it to a direct call
/// at each inlined call site.
#[inline]
pub fn malloc_or(size: usize, on_oom: fn(usize) -> *mut u8) -> *mut u8 {
    let hb = init::heap_box_fast();
    // SAFETY: as [`malloc`] — raw reads only, `hb` may be the immortal
    // sentinel, and `page_pop` on the sentinel returns null before any store.
    unsafe {
        if size <= SMALL_SIZE_MAX {
            let w = crate::types::wsize_from_size(size);
            let h = (*hb).heap.get();
            let p = (*h).direct[w];
            let b = crate::page::page_pop(p);
            if !b.is_null() {
                #[cfg(debug_assertions)]
                {
                    // Raw-pointer RMW: `b` is non-null, so `h` is this
                    // thread's REAL heap (the sentinel never yields a block).
                    (*h).stats.allocs += 1;
                }
                return b;
            }
        }
        malloc_or_slow(size, hb, on_oom)
    }
}

/// A compile-time OOM handler for [`malloc_or_with`].
pub trait OnOom {
    /// Called once the ordinary slow path has returned null for `size`.
    fn on_oom(size: usize) -> *mut u8;
}

/// [`malloc_or`] with the handler as a TYPE rather than a `fn` pointer.
///
/// The cold arm is out of line, so inside it a `fn` pointer is a runtime
/// value that has to survive the slow-path call next to `size`: two
/// callee-saved registers and an alignment slot, a 12-instruction frame on
/// every slow `operator new` (Endless Sky: 70,115 calls, 841 k Ir). With a
/// type the handler call is direct and only `size` is live.
#[inline]
pub fn malloc_or_with<H: OnOom>(size: usize) -> *mut u8 {
    let hb = init::heap_box_fast();
    // SAFETY: as [`malloc_or`].
    unsafe {
        if size <= SMALL_SIZE_MAX {
            let w = crate::types::wsize_from_size(size);
            let h = (*hb).heap.get();
            let p = (*h).direct[w];
            let b = crate::page::page_pop(p);
            if !b.is_null() {
                #[cfg(debug_assertions)]
                {
                    (*h).stats.allocs += 1;
                }
                return b;
            }
            // A dry list, as distinct from a non-small size: see
            // `malloc_dry`.
            return malloc_or_dry_with::<H>(size, hb, p);
        }
        malloc_or_slow_with::<H>(size, hb)
    }
}

/// [`malloc_or_with`]'s small miss: the direct page's `free` list is dry.
/// The swap trip of [`malloc_dry`]; a swapped block is never null, so the
/// out-of-memory arm stays where it was, behind the plain miss.
///
/// # Safety
/// As [`malloc_dry`].
#[cold]
#[inline(never)]
unsafe fn malloc_or_dry_with<H: OnOom>(
    size: usize,
    hb: *mut init::HeapBox,
    pg: *mut Page,
) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        if let Some(b) = swap_trip(hb, pg) {
            return b;
        }
        malloc_or_slow_with::<H>(size, hb)
    }
}

/// The cold arm of [`malloc_or_with`].
///
/// # Safety
/// As [`malloc_slow`].
#[cold]
#[inline(never)]
unsafe fn malloc_or_slow_with<H: OnOom>(size: usize, hb: *mut init::HeapBox) -> *mut u8 {
    // SAFETY: forwarded contract.
    let p = unsafe { malloc_slow(size, hb) };
    if p.is_null() { H::on_oom(size) } else { p }
}

/// The cold arm of [`malloc_or`]: the ordinary slow path, then the caller's
/// OOM handler if even that could not serve.
///
/// # Safety
/// As [`malloc_slow`].
#[cold]
#[inline(never)]
unsafe fn malloc_or_slow(
    size: usize,
    hb: *mut init::HeapBox,
    on_oom: fn(usize) -> *mut u8,
) -> *mut u8 {
    // Duplicating `malloc_slow`'s body here to avoid nesting a second cold
    // frame measured EXACTLY FLAT — 4 instructions over 16,107 slow calls —
    // because the call it would remove is already a tail-call `jmp`. Reverted;
    // the plain call is the clearer code for the same instruction count.
    // SAFETY: forwarded contract.
    let p = unsafe { malloc_slow(size, hb) };
    if p.is_null() { on_oom(size) } else { p }
}

/// Everything `malloc`'s fast path could not serve: an uninitialised thread
/// (the sentinel box), a dry fast list, or a non-small size. Cold and
/// out-of-line so the fast path carries no register setup for it; `&mut Heap`
/// is formed only HERE, after the sentinel has been replaced by the thread's
/// real heap.
///
/// # Safety
/// `hb` must be the calling thread's TLS box: its real heap box, or the
/// shared sentinel.
#[cold]
#[inline(never)]
unsafe fn malloc_slow(size: usize, hb: *mut init::HeapBox) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { malloc_slow_body(size, hb) }
}

/// [`malloc_slow`] for a caller holding `size` in the SECOND argument
/// register. The same body under a second symbol, not a jump to the first.
///
/// # Safety
/// As [`malloc_slow`].
#[cold]
#[inline(never)]
unsafe fn malloc_slow_hb_first(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { malloc_slow_body(size, hb) }
}

/// # Safety
/// As [`malloc_slow`].
#[inline(always)]
unsafe fn malloc_slow_body(size: usize, hb: *mut init::HeapBox) -> *mut u8 {
    if SENTINEL_BY_FLAG {
        // ONE test for the two rare things a miss can find: a thread with
        // no heap yet (the sentinel, whose flag is permanently set: see
        // `Heap::sentinel`) and a deferred-free hook that is due. It was a
        // compare against the sentinel's address and then this flag, two
        // instructions more on every slow-path allocation, and a medium
        // allocation takes this path every time (opscan big 90 -> 88).
        //
        // SAFETY: a raw one-byte read; `hb` is the TLS box, real or the
        // immortal sentinel. `&mut Heap` is formed only when the flag is
        // clear, which the sentinel's never is.
        unsafe {
            let h = (*hb).heap.get();
            if (*h).deferred_due {
                return malloc_slow_rare(size, hb);
            }
            return (*h).malloc_generic(size).0;
        }
    }
    if hb != init::empty_heap_box_ptr() {
        // SAFETY: a non-sentinel box is this thread's live, initialised box —
        // exclusive &mut scope on the calling thread's own heap. Straight to
        // the generic path: the fast list was dry (or the size non-small) a
        // moment ago on this same thread, so re-running the fast path here
        // could only repeat the miss — `mixed` measured +0.68 Ir/op for that
        // repeat before this went direct. This arm must stay a TAIL call: the
        // first OOM-handling shape kept the once-per-thread init in this
        // function, whose register needs cost the common slow path a
        // push/pop + call/ret pair (+2.4 Ir/op on `mixed`).
        //
        // REFUTED 2026-08-21 — peeking the MEDIUM bin's queue front here,
        // the way `Heap::malloc` now does, is a large regression: `big` and
        // `large` +25.00 Ir/op each, `med` +0.37, `realloc` +1.03, against
        // `mixed` −30.22. The reason is which list the block is on. A tight
        // alloc/free loop frees into `local_free`, so the queue front's `free`
        // list is ALWAYS dry when the next allocation arrives — the peek can
        // never hit, and every one of them pays the bin computation, the queue
        // read and a failed `page_pop` before falling through anyway. It pays
        // only where a workload leaves populated free lists behind
        // (`mixed`, and `rptest` through `Heap::malloc`). A fast path is worth
        // its cost only where the thing it looks for is actually there.
        //
        // The peek WITH the swap is a different answer, and landed:
        // `malloc_medium`, which sizes past the table reach directly.
        //
        // The deferred-free hook check stays in TAIL position too: a due hook
        // jumps to the cold `malloc_slow_deferred`, which fires it and then
        // allocates. Calling `fire_deferred_if_due` here instead put a call in
        // this function and gave it a frame: big 91 -> 100, mixed +6.6 Ir/op.
        // SAFETY: as above; the flag read forms no reference.
        unsafe {
            let h = (*hb).heap.get();
            if (*h).deferred_due {
                return malloc_slow_deferred(h, size);
            }
            return (*h).malloc_generic(size).0;
        }
    }
    malloc_first(size)
}

/// Whether the allocation miss recognises the sentinel by its heap's
/// `deferred_due` flag. Everywhere: the flag is part of the static.
const SENTINEL_BY_FLAG: bool = true;

/// The rare half of [`malloc_slow_body`]'s one test: no heap yet, or the
/// deferred-free hook is due.
///
/// # Safety
/// As [`malloc_slow`].
#[cold]
#[inline(never)]
unsafe fn malloc_slow_rare(size: usize, hb: *mut init::HeapBox) -> *mut u8 {
    if hb == init::empty_heap_box_ptr() {
        return malloc_first(size);
    }
    // SAFETY: a non-sentinel box is this thread's live, initialised box.
    unsafe { malloc_slow_deferred((*hb).heap.get(), size) }
}

/// [`malloc_slow`] when the heartbeat marked the deferred-free hook due: fire
/// it while no `&mut Heap` exists, then allocate (see
/// [`fire_deferred_if_due`]).
///
/// # Safety
/// `h` is the calling thread's live, initialised heap.
#[cold]
#[inline(never)]
unsafe fn malloc_slow_deferred(h: *mut crate::heap::Heap, size: usize) -> *mut u8 {
    // SAFETY: per contract; the hook runs before `&mut Heap` is formed.
    unsafe {
        fire_deferred_if_due(h);
        (*h).malloc_generic(size).0
    }
}

/// Fire the deferred-free hook if the generic path's heartbeat marked it due
/// ([`crate::heap::Heap::deferred_due`]). Called at every allocation entry
/// BEFORE it forms `&mut Heap`, which is the point: run inside the heartbeat,
/// a hook that allocates re-entered the heap while `malloc_generic`'s
/// `&mut self` was protected — undefined behaviour under Stacked Borrows
/// (Miri, `oh_f01_deferred_free_hook_that_mallocs_is_contained`, red on main
/// since 2.2.3). Upstream calls the hook at the start of the generic path,
/// with no aliasing rules to break; here it runs at the start of the NEXT
/// allocation entry, which the hook's contract ("called occasionally, with a
/// heartbeat") allows.
///
/// # Safety
/// `h` is a live heap owned by the calling thread, and no reference to it is
/// live.
#[inline(always)]
unsafe fn fire_deferred_if_due(h: *mut crate::heap::Heap) {
    // SAFETY: a raw field read and write on the caller's own heap; no
    // reference to the heap is formed, so the hook may re-enter it.
    unsafe {
        if (*h).deferred_due {
            (*h).deferred_due = false;
            fire_deferred_now();
        }
    }
}

/// The hook call itself, out of line and cold: it is an indirect call that is
/// almost never reached, and inlined it would cost every entry's register
/// allocation.
#[cold]
#[inline(never)]
fn fire_deferred_now() {
    crate::options::deferred_free(false);
}

/// A fresh thread's very first allocation: create the heap, then allocate.
/// Split from [`malloc_slow`] so its register needs (keeping `size` alive
/// across `init_thread_heap`) are paid once per THREAD, not once per slow
/// call.
#[cold]
#[inline(never)]
fn malloc_first(size: usize) -> *mut u8 {
    // A light thread's small request is served by the shared heap and the
    // thread stays heapless (`docs/plans/shared-light-heap.md`).
    #[cfg(ra_shared_light_heap)]
    if let Some(p) = crate::shared_light::try_alloc(size, false) {
        return p;
    }
    let hb = init::ensure_heap(init::empty_heap_box_ptr());
    if hb.is_null() {
        // Heap creation failed (memory exhaustion): the malloc contract on
        // OOM is a null return, never an abort. The TLS slot still holds the
        // sentinel, so a later call retries creation.
        return ptr::null_mut();
    }
    // SAFETY: hb is this thread's live, initialised box.
    unsafe { (*(*hb).heap.get()).malloc_generic(size).0 }
}

/// Allocate `size` zeroed bytes.
#[inline]
pub fn zalloc(size: usize) -> *mut u8 {
    // Same TLS shape as `malloc` and `malloc_aligned_at`: `heap_box_fast` and
    // one compare against the shared sentinel, not `my_heap` — which goes
    // through `heap_box`, the variant that CREATES the heap when it finds the
    // sentinel, and so carries the once-per-thread initialisation and a null
    // check for its failure on a path taken once per ALLOCATION. `rptest`
    // calls calloc 43,449 times and paid it on every one.
    //
    // And no compare against the sentinel either, now: the fast path is
    // `malloc`'s — RAW reads only, so `hb` may be the sentinel, whose direct
    // table of empty pages always misses — and the sentinel test moved into
    // the cold miss. It was a `cmp; je` on every `calloc` (Python: 60,336 of
    // them in the real-program gate) for a case that a miss already routes.
    // The zeroing keeps the popped page in hand, as `Heap::zalloc` does
    // (opps.md #5).
    let hb = init::heap_box_fast();
    // SAFETY: raw reads only, exactly as `malloc`: `direct` entries point at a
    // live page of this thread's heap or at the immortal empty page, and
    // `page_pop` on that returns null before its first store. A non-null
    // block means `hb` is this thread's real heap.
    unsafe {
        if size <= SMALL_SIZE_MAX {
            let w = crate::types::wsize_from_size(size);
            let h = (*hb).heap.get();
            let p = (*h).direct[w];
            let b = crate::page::page_pop(p);
            if !b.is_null() {
                #[cfg(debug_assertions)]
                {
                    (*h).stats.allocs += 1;
                }
                if (*p).free_is_zero {
                    b.cast::<usize>().write(0);
                } else {
                    ptr::write_bytes(b, 0, (*p).block_size);
                }
                return b;
            }
            // A dry list, as distinct from a non-small size: see
            // `malloc_dry`.
            return zalloc_dry(hb, size, p);
        }
        zalloc_generic_from(hb, size)
    }
}

/// [`zalloc`]'s small miss: the direct page's `free` list is dry. The swap
/// trip of [`malloc_dry`], and then the zeroing with the page still in hand.
///
/// calloc's swap trip was dearer than malloc's: the old `zalloc_slow`, then
/// `Heap::zalloc` trying the same dry list again, then the generic path, and
/// then `usable_size` resolving the page from the block to learn how much to
/// zero. Here the page is the one the fast path just read.
///
/// # Safety
/// As [`malloc_dry`], `hb` first as [`zalloc_generic_from`] has it.
#[cold]
#[inline(never)]
unsafe fn zalloc_dry(hb: *mut init::HeapBox, size: usize, pg: *mut Page) -> *mut u8 {
    // SAFETY: forwarded contract; a swapped block is a whole block of `pg`,
    // whose `block_size` is its usable extent (the direct table never serves
    // an interior pointer).
    unsafe {
        if let Some(b) = swap_trip(hb, pg) {
            // Recycled blocks are not zero: `swap_trip` cleared the flag.
            ptr::write_bytes(b, 0, (*pg).block_size);
            return b;
        }
        zalloc_generic_from(hb, size)
    }
}

/// [`zalloc`]'s miss: the sentinel test, then the heap's generic path.
///
/// Every caller arrives having already asked the direct table, or knowing
/// the size is above it. This used to be `zalloc_slow`, which went through
/// `Heap::zalloc` and so asked the direct table again: dead for a size above
/// it, a size compare and a branch on every such `calloc`; and after a dry
/// page whose swap trip failed, a second pop of the same empty page.
///
/// The one test: the sentinel's heap has the deferred-hook flag permanently
/// set (`Heap::sentinel`), so "no heap yet" and "the hook is due" are one
/// read, and both leave (census 4, vein 7).
///
/// # Safety
/// `hb` is `heap_box_fast()` of the calling thread.
#[cold]
#[inline(never)]
// (`hb` first, unlike `malloc_slow`: calloc's size is the product it just
// computed, not an incoming register, and `size` first measured +1.06 Ir
// per calloc.)
unsafe fn zalloc_generic_from(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: a raw one-byte read of the TLS box's heap, real or sentinel;
    // `&mut Heap` is formed only when the flag is clear.
    unsafe {
        let h = (*hb).heap.get();
        if (*h).deferred_due {
            return zalloc_slow_rare(hb, size);
        }
        (*h).zalloc_generic(size)
    }
}

/// The rare half of [`zalloc_generic_from`]: no heap yet, or the
/// deferred-free hook is due.
///
/// # Safety
/// As [`zalloc_generic_from`].
#[cold]
#[inline(never)]
unsafe fn zalloc_slow_rare(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    if hb == init::empty_heap_box_ptr() {
        return zalloc_first(size);
    }
    // SAFETY: a non-sentinel box is this thread's live, initialised box.
    unsafe {
        let h = (*hb).heap.get();
        fire_deferred_if_due(h);
        (*h).zalloc(size)
    }
}

/// A fresh thread's first zeroing allocation: create the heap, then allocate.
/// Cold and out of line, as [`malloc_first`] is.
#[cold]
#[inline(never)]
fn zalloc_first(size: usize) -> *mut u8 {
    #[cfg(ra_shared_light_heap)]
    if let Some(p) = crate::shared_light::try_alloc(size, true) {
        return p;
    }
    let h = my_heap();
    if h.is_null() {
        return ptr::null_mut(); // heap creation failed: OOM ⇒ null
    }
    // SAFETY: own live heap.
    unsafe { (*h).zalloc(size) }
}

/// Make a just-popped block fully zero. Even "fresh zero" blocks carry the
/// free-list link in their first word (upstream `_mi_page_malloc_zero` zeroes
/// exactly that word); recycled blocks need the full memset.
///
/// # Safety
/// `p` must be a live block just returned by this allocator.
unsafe fn zero_block(p: *mut u8, is_zero: bool) {
    if is_zero {
        // SAFETY: every block has ≥ 8 usable bytes (min bin is 8).
        unsafe { p.cast::<usize>().write(0) };
    } else {
        // SAFETY: p is live with usable_size(p) bytes.
        unsafe { core::ptr::write_bytes(p, 0, usable_size(p)) };
    }
}

/// `calloc`: overflow-checked `count * size`, zeroed.
// `#[inline]`, and `zalloc` with it, so the C export (`rusty_alloc_override`'s
// `calloc`) IS the body. Without them the export was one instruction, a jump
// through the GOT to this function, on every `calloc` of an interposed
// program (census 4, vein 3). BOTH or neither: with only this one inline the
// export became the multiply and a jump to `zalloc` with the size moved
// into place, opscan calloc 84.01 -> 85.88.
#[inline]
pub fn calloc(count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => zalloc(total),
        None => ptr::null_mut(),
    }
}

/// `mi_mallocn`: overflow-checked `count * size`, NOT zeroed.
pub fn mallocn(count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => malloc(total),
        None => ptr::null_mut(),
    }
}

/// Small-size fast entry (`mi_malloc_small`): the caller promises ≤ 1 KiB.
/// An oversize request is a full `malloc`, not a `debug_assert!` — this is a
/// public entry, and `heap_malloc_small` already forwarded (OH-rusty_alloc-62).
pub fn malloc_small(size: usize) -> *mut u8 {
    malloc(size)
}

/// Zeroed small-size fast entry (`mi_zalloc_small`). As [`malloc_small`].
pub fn zalloc_small(size: usize) -> *mut u8 {
    zalloc(size)
}

/// `mi_malloc_aligned(size, alignment)`.
pub fn malloc_aligned(size: usize, align: usize) -> *mut u8 {
    malloc_aligned_at(size, align, 0)
}

/// [`malloc_aligned`] with its arguments in C's order, `(align, size)`: the
/// entry for `aligned_alloc` and `memalign`.
///
/// Through `malloc_aligned(size, align)` those exports opened by swapping
/// their two argument registers, three moves, and then jumped: the same
/// defect as `malloc`'s miss (census 4, vein 3), on the other side of the
/// call. Here the body is compiled for the registers the values arrive in.
pub fn malloc_aligned_c(align: usize, size: usize) -> *mut u8 {
    aligned_at_impl::<false>(size, align, 0)
}

/// `mi_malloc_aligned_at(size, alignment, offset)`: returns `p` with
/// `(p + offset) % alignment == 0`.
// NOTE (2026-08-21): marking this and `malloc_aligned` `#[inline]` — so the
// facts the C shims establish about `align` would travel with the call and let
// LLVM drop the peek's re-derivation — measured **+4.56 Ir/op** and was
// reverted. The export gains a frame worth more than the check it removes,
// the same result the `realloc_inline` twin produced.
pub fn malloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut u8 {
    aligned_at_impl::<false>(size, align, offset)
}

/// [`malloc_aligned`] for a caller that has ALREADY established that `align`
/// is a power of two: the C shims that validate it for EINVAL
/// (`posix_memalign`), and Rust's `GlobalAlloc`, whose `Layout` guarantees
/// it. The public entry re-tested it on every call — a `test; jne` after the
/// mask it needs anyway (callgrind, opscan `aligned`).
///
/// # Safety
/// `align` must be a power of two. (A violation is not memory-unsafe here —
/// the bound test still refuses a mask at or above half a segment — but the
/// block would not be aligned as asked.)
#[inline]
pub unsafe fn malloc_aligned_pow2(size: usize, align: usize) -> *mut u8 {
    debug_assert!(align.is_power_of_two(), "malloc_aligned_pow2: {align}");
    aligned_at_impl::<true>(size, align, 0)
}

/// The aligned fast path; `POW2` skips the power-of-two test for callers that
/// have proven it.
#[inline(always)]
fn aligned_at_impl<const POW2: bool>(size: usize, align: usize, offset: usize) -> *mut u8 {
    let hb = init::heap_box_fast();
    // SAFETY: raw reads only, exactly as `malloc` does — `hb` may be the
    // shared immortal sentinel, which must never see a `&mut` or a write. Its
    // `direct` entries point at the immortal empty page, whose `free` is null,
    // so the peek below simply fails and routes to the cold path. That is what
    // lets the "is this thread initialised?" test leave the hot path
    // altogether, rather than being a compare every aligned allocation pays.
    unsafe {
        // `align - 1` is computed ONCE and used three times: as the bound
        // test, as the power-of-two test, and as the mask the block address is
        // checked against. Testing `mask < SEGMENT_SIZE / 2` rather than
        // `align <= SEGMENT_SIZE / 2` also disposes of `align == 0` for free —
        // it makes the mask `usize::MAX`, which fails the bound — so the
        // wrapping subtraction below never runs on a degenerate alignment.
        let mask = align.wrapping_sub(1);
        if offset == 0
            && size <= SMALL_SIZE_MAX
            && mask < crate::types::SEGMENT_SIZE / 2
            && (POW2 || align & mask == 0)
        {
            let h = (*hb).heap.get();
            let w = crate::types::wsize_from_size(size);
            let p = (*h).direct[w];
            let b = (*p).free;
            if !b.is_null() && b.addr() & mask == 0 {
                let blk = crate::page::page_pop(p);
                if !blk.is_null() {
                    #[cfg(debug_assertions)]
                    {
                        // Raw-pointer RMW: `blk` is non-null, so `h` is this
                        // thread's REAL heap (the sentinel never yields).
                        (*h).stats.allocs += 1;
                    }
                    return blk;
                }
            }
        }
        malloc_aligned_slow(size, align, offset, hb)
    }
}

/// Everything the aligned peek could not serve. Cold and out of line so the
/// peek carries no register setup for it — the same shape as `malloc_slow`.
///
/// # Safety
/// `hb` must be the calling thread's TLS box: its real heap box, or the
/// shared sentinel.
#[cold]
#[inline(never)]
// (`size`, `align`, `offset` first, in the registers they arrive in: with the
// heap box first, `__rust_alloc` moved `size` out of its register at entry,
// on every allocation, to make room. See `malloc`.)
unsafe fn malloc_aligned_slow(
    size: usize,
    align: usize,
    offset: usize,
    hb: *mut init::HeapBox,
) -> *mut u8 {
    if hb != init::empty_heap_box_ptr() {
        // MEDIUM sizes get the peek here, in the COLD function, rather than
        // beside the small one in the hot entry.
        //
        // `direct[]` stops at SMALL_WSIZE_MAX, so a medium aligned request
        // reaches this point having never looked at a page — and then pays
        // `malloc_aligned_at_slow`'s validation and natural-fit search to
        // arrive at the bin's queue front anyway. `rptest` allocates
        // 8..4000 bytes aligned and took that road on 29% of its allocations.
        //
        // It belongs HERE and not in the hot entry: three shapes of that were
        // measured and every one taxed the small path the `aligned` scan
        // gates — a shared select +6.19 Ir/op, nested arms +2.50, a duplicated
        // `else if` +2.50. This placement leaves the hot entry byte-for-byte
        // unchanged and still catches the case one call earlier than before.
        //
        // Both sizes also get the SWAP (`malloc_dry`), which the hot entry's
        // peek has no arm for: a dry `free` with the page's own frees on
        // `local_free` went the whole generic way round, 120 instructions
        // for a small aligned request against 26 for a plain one. And a small
        // one looks at the class of its size ROUNDED UP to the alignment, whose
        // blocks can be aligned at all: 32 bytes at 64 looked at a 32-byte
        // page, failed, and searched for this one. It is the class
        // `malloc_aligned_at_slow` picks, so no request changes page.
        //
        // The block's own address is what is tested, so a class whose blocks
        // are not all aligned costs a miss, never a misaligned block.
        // SAFETY: raw reads on a non-sentinel box, as the hot entry does; a
        // queue's front page is live, and `direct` holds live pages or the
        // immortal empty one.
        unsafe {
            let mask = align.wrapping_sub(1);
            if offset == 0
                && size <= crate::types::MEDIUM_OBJ_SIZE_MAX
                && mask < crate::types::SEGMENT_SIZE / 2
                && align & mask == 0
            {
                let h = (*hb).heap.get();
                // A medium size keeps its own bin: rounding it cost the hit
                // more than the requests it would save.
                let p = if size > SMALL_SIZE_MAX {
                    (*h).pages[crate::bins::bin(size)].first
                } else {
                    let asize = (size + mask) & !mask;
                    if asize <= SMALL_SIZE_MAX {
                        (*h).direct[crate::types::wsize_from_size(asize)]
                    } else {
                        ptr::null_mut()
                    }
                };
                if !p.is_null() {
                    let b = (*p).free;
                    if !b.is_null() {
                        if b.addr() & mask == 0 {
                            let blk = crate::page::page_pop(p);
                            if !blk.is_null() {
                                #[cfg(debug_assertions)]
                                {
                                    (*h).stats.allocs += 1;
                                }
                                return blk;
                            }
                        }
                    } else if (*p).local_free.addr() & mask == 0
                        && !(*h).saw_remote_free
                        && let Some(b) = swap_trip(hb, p)
                    {
                        return b;
                    }
                }
            }
        }
        // Straight to the SLOW half. `Heap::malloc_aligned_at` would open with
        // the very same peek this function was called because it failed —
        // same guard, same heap, same page, same free list, and nothing has
        // run in between — so re-running it can only fail again.
        // SAFETY: a non-sentinel box is this thread's live, initialised box.
        return unsafe {
            (*(*hb).heap.get())
                .malloc_aligned_at_slow(size, align, offset)
                .0
        };
    }
    malloc_aligned_first(size, align, offset)
}

/// A fresh thread's first ALIGNED allocation: create the heap, then allocate.
/// Cold and out of line for the reason [`malloc_first`] is — the register
/// needs of heap creation are paid once per thread, not once per call.
#[cold]
#[inline(never)]
fn malloc_aligned_first(size: usize, align: usize, offset: usize) -> *mut u8 {
    let h = my_heap();
    if h.is_null() {
        return ptr::null_mut(); // heap creation failed: OOM ⇒ null
    }
    // SAFETY: own heap.
    unsafe {
        fire_deferred_if_due(h);
        (*h).malloc_aligned_at(size, align, offset).0
    }
}

/// `mi_zalloc_aligned`.
pub fn zalloc_aligned(size: usize, align: usize) -> *mut u8 {
    zalloc_aligned_at(size, align, 0)
}

/// `mi_zalloc_aligned_at`.
pub fn zalloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut u8 {
    // SIBLING CHECK: `zalloc` and `malloc_aligned_at` were both moved off
    // `my_heap` — the variant that CREATES the heap on finding the sentinel,
    // and so carries the once-per-thread initialisation and a null check on a
    // path taken once per allocation. This entry had the same shape and the
    // same defect. No benchmark in the corpus routes through it (`rptest`'s
    // calloc is unaligned), so it carries no measurement of its own; it is the
    // identical fix on identical code, worth −99,505 Ir on `rptest` where the
    // twin could be measured.
    let hb = init::heap_box_fast();
    if hb == init::empty_heap_box_ptr() {
        return zalloc_aligned_first(size, align, offset);
    }
    // SAFETY: a non-sentinel box is this thread's live, initialised box;
    // zero_block contract (zeroes [p, p+usable)).
    unsafe {
        let h = (*hb).heap.get();
        fire_deferred_if_due(h);
        let (p, is_zero) = (*h).malloc_aligned_at(size, align, offset);
        if !p.is_null() {
            zero_block(p, is_zero);
        }
        p
    }
}

/// A fresh thread's first aligned zeroing allocation. Cold and out of line.
#[cold]
#[inline(never)]
fn zalloc_aligned_first(size: usize, align: usize, offset: usize) -> *mut u8 {
    let h = my_heap();
    if h.is_null() {
        return ptr::null_mut(); // heap creation failed: OOM ⇒ null
    }
    // SAFETY: own heap; zero_block contract.
    unsafe {
        fire_deferred_if_due(h);
        let (p, is_zero) = (*h).malloc_aligned_at(size, align, offset);
        if !p.is_null() {
            zero_block(p, is_zero);
        }
        p
    }
}

/// `mi_calloc_aligned` (overflow-checked, zeroed).
pub fn calloc_aligned(count: usize, size: usize, align: usize) -> *mut u8 {
    calloc_aligned_at(count, size, align, 0)
}

/// `mi_calloc_aligned_at`.
pub fn calloc_aligned_at(count: usize, size: usize, align: usize, offset: usize) -> *mut u8 {
    match count.checked_mul(size) {
        Some(total) => zalloc_aligned_at(total, align, offset),
        None => ptr::null_mut(),
    }
}

/// `mi_realloc_aligned`: realloc that preserves the alignment constraint.
///
/// # Safety
/// As [`realloc`].
pub unsafe fn realloc_aligned(p: *mut u8, newsize: usize, align: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { realloc_aligned_at(p, newsize, align, 0) }
}

/// `mi_realloc_aligned_at`.
///
/// # Safety
/// As [`realloc`].
pub unsafe fn realloc_aligned_at(
    p: *mut u8,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    if p.is_null() {
        return malloc_aligned_at(newsize, align, offset);
    }
    // SAFETY: p live per contract.
    let usable = unsafe { usable_size(p) };
    if newsize <= usable
        && newsize >= usable / 2
        && crate::bins::is_aligned_at(p.addr(), offset, align)
    {
        stat_realloc(true);
        return p;
    }
    let np = malloc_aligned_at(newsize, align, offset);
    if np.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: both live and disjoint; prefix preserved, then p consumed.
    unsafe {
        core::ptr::copy_nonoverlapping(p, np, usable.min(newsize));
        free(p);
        stat_realloc(false);
    }
    np
}

/// `mi_rezalloc`: zero-preserving realloc — valid only on blocks that were
/// zero-initialized (`zalloc`/`calloc`/`rezalloc` lineage); grown space reads
/// zero.
///
/// # Safety
/// As [`realloc`]; additionally `p`'s content contract must hold.
pub unsafe fn rezalloc(p: *mut u8, newsize: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { rezalloc_aligned_at(p, newsize, 1, 0) }
}

/// `mi_recalloc` (count·size overflow-checked).
///
/// # Safety
/// As [`rezalloc`].
pub unsafe fn recalloc(p: *mut u8, newcount: usize, size: usize) -> *mut u8 {
    match newcount.checked_mul(size) {
        // SAFETY: forwarded contract.
        Some(total) => unsafe { rezalloc(p, total) },
        None => ptr::null_mut(),
    }
}

/// `mi_rezalloc_aligned`.
///
/// # Safety
/// As [`rezalloc`].
pub unsafe fn rezalloc_aligned(p: *mut u8, newsize: usize, align: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { rezalloc_aligned_at(p, newsize, align, 0) }
}

/// `mi_rezalloc_aligned_at` — the general zero-preserving realloc. A zalloc'd
/// block is zero across its FULL usable extent (the zalloc invariant), so
/// in-place keeps need nothing and moves zero exactly `[old_usable, new_usable)`.
///
/// # Safety
/// As [`rezalloc`].
pub unsafe fn rezalloc_aligned_at(
    p: *mut u8,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    if p.is_null() {
        return if align <= 1 {
            zalloc(newsize)
        } else {
            zalloc_aligned_at(newsize, align, offset)
        };
    }
    // SAFETY: p live per contract.
    let usable = unsafe { usable_size(p) };
    if newsize <= usable
        && newsize >= usable / 2
        && crate::bins::is_aligned_at(p.addr(), offset, align)
    {
        stat_realloc(true);
        return p;
    }
    let np = if align <= 1 {
        malloc(newsize)
    } else {
        malloc_aligned_at(newsize, align, offset)
    };
    if np.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: both live and disjoint; copy the zero-invariant prefix, zero
    // the fresh tail up to the new usable extent, consume p.
    unsafe {
        let keep = usable.min(newsize);
        core::ptr::copy_nonoverlapping(p, np, keep);
        let new_usable = usable_size(np);
        core::ptr::write_bytes(np.add(keep), 0, new_usable - keep);
        free(p);
        stat_realloc(false);
    }
    np
}

/// `mi_recalloc_aligned`.
///
/// # Safety
/// As [`rezalloc`].
pub unsafe fn recalloc_aligned(p: *mut u8, newcount: usize, size: usize, align: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { recalloc_aligned_at(p, newcount, size, align, 0) }
}

/// `mi_recalloc_aligned_at`.
///
/// # Safety
/// As [`rezalloc`].
pub unsafe fn recalloc_aligned_at(
    p: *mut u8,
    newcount: usize,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    match newcount.checked_mul(size) {
        // SAFETY: forwarded contract.
        Some(total) => unsafe { rezalloc_aligned_at(p, total, align, offset) },
        None => ptr::null_mut(),
    }
}

/// Free a block from this allocator, from ANY thread. Null is a no-op.
///
/// # Safety
/// `p` must be null or a pointer obtained from this allocator, not freed
/// before, with no live references into the block.
///
/// NOT `#[inline]`, and that was MEASURED rather than assumed. A call-count
/// profile showed the cdylib's exported `free` making a real call in here per
/// free (100,082 per 100,000) where upstream's `free` is one flat symbol, and
/// `malloc` next door already carried the attribute — a tidy-looking asymmetry.
/// Adding `#[inline]` here plus splitting the cold path out made every
/// deterministic workload SLOWER: batch_lifo 73.98 -> 74.98 Ir/op, perl
/// 1.0101 -> 1.0105, sqlite 1.0056 -> 1.0060. Reverted. The extra frame is
/// apparently cheaper than the register pressure of inlining this much fast
/// path into every call site.
///
/// RETESTED after M13 moved the general path out of line, on the theory that a
/// much smaller body would inline cheaply. Still a loss: perl 1.0044 -> 1.0055,
/// sqlite 1.0029 -> 1.0033. Three attempts, three refutations — treat this as
/// settled and do not try it a fourth time without a NEW mechanism.
pub unsafe fn free(p: *mut u8) {
    // SAFETY: forwarded contract.
    unsafe { free_inline(p) }
}

/// The body of [`free`], for the ONE caller that should carry it inline: the
/// LD_PRELOAD override's exported `free`, which otherwise pays a GOT-indirect
/// `jmp` thunk on every call. This is NOT the thrice-refuted "#[inline] on
/// `free`" — that inlined the body into every internal caller (realloc and
/// friends) and lost to the register pressure it created there. Internal
/// callers keep calling the outlined [`free`] above; only an export that IS
/// `free` and does nothing else should use this.
///
/// # Safety
/// As [`free`].
#[inline(always)]
pub unsafe fn free_inline(p: *mut u8) {
    // SAFETY: forwarded contract.
    unsafe { free_inline_impl::<true>(p) }
}

/// [`free_inline`] with the 2.2.5 test order (page flags, THEN owner), for
/// `rusty_alloc_api`'s `GlobalAlloc::dealloc`.
///
/// SPLIT BODY, TWO SYMBOLS, because the two kinds of caller want different
/// shapes. The owner-first order sends a cross-thread free into a FULL page
/// straight to `remote_free` (Endless Sky allocator Ir -514,197, opscan
/// `xthread` 77.09 -> 74.82), but its remote arm is a little more code, and
/// inlined into Rust's `__rust_dealloc` that tipped LLVM out of inlining the
/// shim into drop glue: `trees` +2.88 % whole-program (`__rust_dealloc` 46 ->
/// 4,099,351 Ir self), against `maps` -1.19 %. A Rust drop is rarely
/// cross-thread, so Rust keeps the smaller body.
///
/// # Safety
/// As [`free`].
#[inline(always)]
pub unsafe fn free_inline_flags_first(p: *mut u8) {
    // SAFETY: forwarded contract.
    unsafe { free_inline_impl::<false>(p) }
}

/// The body of [`free_inline`] and [`free_inline_flags_first`];
/// `OWNER_FIRST` picks the test order and folds at compile time.
///
/// # Safety
/// As [`free`].
#[inline(always)]
unsafe fn free_inline_impl<const OWNER_FIRST: bool>(p: *mut u8) {
    // REFUTED TWICE (2026-08-22): folding the null test into the segment mask, the
    // way mimalloc does (`lea -0x1(%rdi),%rsi; and mask,%rsi; jle` — a block is
    // never at offset 0, so masking `p - 1` picks the same segment, and NULL
    // becomes negative so the mask's own flags answer the null test). Written
    // in Rust as `(p.addr().wrapping_sub(1) & !(SEGMENT_SIZE-1)) as isize <= 0`
    // it measured +1.00 Ir/call, 24.000 -> 25.000. LLVM does not reuse the
    // `and`'s flags: it re-derives the whole thing as an unsigned range check
    // and then needs a `movabs` for the sign-cleared 64-bit mask, which no
    // longer fits a sign-extended immediate —
    //     lea -0x1(%rdi),%rsi ; cmp $0x2000000,%rsi ; jl ; movabs $0x7ff..,%rax ; and %rax,%rsi
    // five instructions where the plain form below is four. Counting
    // mimalloc's own `mov %rdi,%rdx` (it must preserve `p`), upstream pays
    // four here too — there was never a gap. Do not retry.
    // The asm form is blocked too, and by the LANGUAGE rather than by codegen:
    // fusing the two needs the masked value as an `out(reg)` operand AND a
    // `label` to jump to, and "using both label and output operands for inline
    // assembly" is unstable (rust#119364). A label-only block can express the
    // null test but not the fusion, which leaves it at the same two
    // instructions it already costs. Revisit if that feature stabilises.
    if p.is_null() {
        return;
    }
    debug_foreign_pointer_guard(p);
    let seg = segment_of(p);
    // SAFETY: forwarded contract; `seg` is `p`'s segment.
    unsafe { free_body::<OWNER_FIRST, false>(p, seg, ptr::null_mut()) }
}

/// The free fast path from the segment on. `KNOWN_PAGE` callers pass the
/// page they already resolved (`realloc_live`, which resolved it for its
/// usable size); the others pass null and the page is resolved here, in the
/// same place as before, AFTER the owner-id load (see the note on that order
/// below). Both are compile-time choices.
///
/// # Safety
/// As [`free`], `seg == segment_of(p)`, and with `KNOWN_PAGE`,
/// `known_pg == page_of(seg, p)`.
#[inline(always)]
unsafe fn free_body_classic<const OWNER_FIRST: bool, const KNOWN_PAGE: bool>(
    p: *mut u8,
    seg: *mut Segment,
    known_pg: *mut Page,
) {
    // SAFETY: p is ours per the contract → seg is a live segment header. The
    // OWNING heap is recovered from the page's xheap back-pointer (container-
    // of over the HeapBox's offset-0 delayed list) — correct even when the
    // thread has several first-class heaps. tid gates local vs remote.
    unsafe {
        // `ONE_THREAD` around the LOAD, not only the compare below: an
        // `Acquire` load whose value is never used is still an acquire, and
        // LLVM keeps it. On the ESP32-S3 that was an `l32i` and a `memw`
        // barrier on every free, paid for a comparison that had folded to
        // `true` — found reading the free path's disassembly for
        // `docs/plans/finished/region-alignment-dissolve.md`. On every other
        // target this is the load it always was.
        let owner_tid = if crate::ONE_THREAD {
            0
        } else {
            (*seg).thread_id.load(core::sync::atomic::Ordering::Acquire)
        };
        // The thread id is read BEFORE the page resolution on purpose: read
        // after it, LLVM assigned the id to the register holding the just-
        // computed page pointer, and every later page access had to be
        // re-derived as `slot + (-slice_offset)` — a `neg` plus two-register
        // addressing on the whole fast path.
        // On x86-64 this comparison is deferred to the branch itself (see the
        // `cmp {tid}, fs:0` below): `thread_id()` IS the fs base, so reading it
        // into a register and then comparing is two instructions where the
        // compare can take `fs:0` as its memory operand and be one. Rust
        // cannot express that — an `asm!` read must produce a register — so
        // the FUSED form is written where the branch is.
        // `ONE_THREAD` first: on a single-context build the owner can only be
        // this thread, the compare folds to `true`, and the remote arm below
        // -- `remote_free` and everything it reaches -- is dropped by the
        // linker. On every other target this is the compare it always was.
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux", not(miri))))]
        let local = crate::ONE_THREAD || owner_tid == init::thread_id();
        // ONE page resolution, then ONE flags byte answers every question the
        // free path used to ask with separate loads (M9 brick #3): huge-vs-
        // normal segment, single-block span, interior (aligned-at) pointer.
        // page_of works for both kinds: a huge segment's interior slices all
        // offset back to slot 1.
        let pg = if KNOWN_PAGE {
            known_pg
        } else {
            page_of(seg, p)
        };
        let flags = (*pg).flags.load(Ordering::Relaxed);
        // ONE test decides the whole shape of the free (upstream's
        // `page->flags.full_aligned == 0`). A clear byte means: binned page in
        // a Normal segment, queued, exact pointer — so the general path's
        // segment-kind match, bin compare, full-queue re-test and unalign are
        // all provably unnecessary and are skipped rather than re-derived.
        // The OWNER test comes before the flags test, so a cross-thread free
        // leaves here whatever its page's flags say. Flags-first sent every
        // remote free into a FULL page (the common cross-thread case: the
        // owner filled the page, another thread frees into it) through
        // `free_general`'s frame and second flags load just to reach the same
        // `remote_free` (Endless Sky: 173 k of 175 k general frees). A remote
        // free needs the flags only to unalign an interior pointer. Measured:
        // Endless Sky allocator Ir -514,197 (-0.90 %), opscan xthread 77.09 ->
        // 74.82, every local op unchanged. Inlining the unalign into this arm
        // instead cost EVERY free +3 Ir (small 52.26 -> 55.26), and a single
        // cold call for all remote frees kept only -43,649 of it.
        // SAFETY: reads the thread pointer at `fs:0` and compares it with the
        // segment's owner id — the same test as `owner_tid ==
        // init::thread_id()`, with the load folded into the compare's memory
        // operand. Reads only; no stack.
        if OWNER_FIRST {
            #[cfg(all(target_arch = "x86_64", target_os = "linux", not(miri)))]
            core::arch::asm!(
                "cmp {tid}, fs:0",
                "jne {remote}",
                tid = in(reg) owner_tid,
                remote = label {
                    // SAFETY: `pg` is the live page this free resolved; a
                    // non-owning thread hands the block to its owner.
                    unsafe {
                        if flags & pflags::HAS_ALIGNED != 0 {
                            return remote_free_flagged(pg, p, flags);
                        }
                        remote_free(pg, p.cast::<Block>())
                    };
                    return;
                },
                options(nostack, readonly),
            );
            // From here the free is LOCAL. On x86-64 that is decided by the
            // asm above, which jumps away on a mismatch; elsewhere by the
            // ordinary comparison below.
            #[cfg(not(all(target_arch = "x86_64", target_os = "linux", not(miri))))]
            if !local {
                if flags & pflags::HAS_ALIGNED != 0 {
                    return remote_free_flagged(pg, p, flags);
                }
                remote_free(pg, p.cast::<Block>());
                return;
            }
        }
        if flags & pflags::SLOW_FREE == 0 {
            if !OWNER_FIRST {
                // The 2.2.5 order: only a clear flags byte reaches the owner
                // test here; a remote free into a full page goes through
                // `free_general`.
                // SAFETY: as the owner-first arm above.
                #[cfg(all(target_arch = "x86_64", target_os = "linux", not(miri)))]
                core::arch::asm!(
                    "cmp {tid}, fs:0",
                    "jne {remote}",
                    tid = in(reg) owner_tid,
                    remote = label {
                        // SAFETY: as above.
                        unsafe { remote_free(pg, p.cast::<Block>()) };
                        return;
                    },
                    options(nostack, readonly),
                );
                #[cfg(not(all(target_arch = "x86_64", target_os = "linux", not(miri))))]
                if !local {
                    remote_free(pg, p.cast::<Block>());
                    return;
                }
            }
            free_local_plain(seg, pg, p);
            return;
        }
        if OWNER_FIRST {
            // The owner compare above already said "local", and `flags` is
            // in a register: `free_general` would load the flags again and
            // compare the owner again.
            return free_flagged_local(p, seg, pg, flags);
        }
        free_general(p, seg, pg, owner_tid);
    }
}

/// A LOCAL free into a flagged page (full, aligned, single-block, huge), for
/// the caller that has already established both facts.
///
/// Since the owner word, every free that is not a local free into a plain
/// page reaches [`free_body_classic`] through [`free_slow`], which compares
/// the segment's owner with this thread and tests the page's flags. It then
/// handed `free_general` the owner id to compare AGAIN, and `free_general`
/// loaded the flags AGAIN. This is `free_general`'s local half with neither:
/// 13 -> 9 instructions on every free of a large block and every free that
/// un-parks a full page (census 4, vein 1; a 2 MiB alloc/free pair 147 ->
/// 143, which is the three instructions the owner word had cost that path,
/// and one more).
///
/// # Safety
/// As [`free_general`], with the calling thread the owner of `seg` and
/// `flags` the page's flags as just loaded.
#[cold]
#[inline(never)]
unsafe fn free_flagged_local(p: *mut u8, seg: *mut Segment, pg: *mut Page, flags: u8) {
    // SAFETY: per contract; the two arms are `free_general`'s own.
    unsafe {
        let block = if flags & pflags::HAS_ALIGNED != 0 && flags & pflags::HUGE_SEGMENT == 0 {
            unalign(pg, p)
        } else {
            p
        };
        free_local_owned(seg, pg, block);
    }
}

/// Free `p`, a block of ours: the ONE-compare fast path, then the body above.
///
/// A local free into a plain page is decided by one word of the page
/// ([`Page::owner_plain`]): it equals this thread's id only for a plain page
/// of a segment this thread owns. Everything else — a cross-thread free, a
/// full or aligned or single-block page, an abandoned segment — reads as a
/// mismatch and takes [`free_slow`], which asks the two original questions.
/// `OWNER_FIRST` no longer shapes the inlined code (the cold arm is out of
/// line and tests the owner first), so both entries share this.
///
/// # Safety
/// As [`free_body_classic`].
#[inline(always)]
unsafe fn free_body<const OWNER_FIRST: bool, const KNOWN_PAGE: bool>(
    p: *mut u8,
    seg: *mut Segment,
    known_pg: *mut Page,
) {
    if crate::page::FAST_OWNER {
        // SAFETY: `p` is ours per the contract, so `seg` is its live segment
        // and the resolved slot its page; the word is read, never written.
        unsafe {
            let pg = if KNOWN_PAGE {
                known_pg
            } else {
                page_of(seg, p)
            };
            let owner = (*pg).owner_plain.load(Ordering::Relaxed);
            // `thread_id()` IS the fs base here, so the compare takes `fs:0`
            // as its memory operand (see `free_body_classic`).
            // Windows keeps the same value at `gs:[0x30]`; an `asm!` goto cannot
            // sit in an unwinding MSVC build's cleanup funclets, which this
            // inlines into (see `free_local_plain`), so there it is a load.
            #[cfg(any(
                all(target_arch = "x86_64", target_os = "linux", not(miri)),
                all(target_arch = "x86_64", windows, not(miri), panic = "abort")
            ))]
            core::arch::asm!(
                concat!("cmp {owner}, ", thread_id_operand!()),
                "jne {slow}",
                owner = in(reg) owner,
                slow = label {
                    // SAFETY: forwarded contract; `pg` is `p`'s page.
                    unsafe {
                        if KNOWN_PAGE {
                            free_slow_known(p, pg)
                        } else {
                            free_slow(p, seg, pg)
                        }
                    };
                    return;
                },
                options(nostack, readonly),
            );
            #[cfg(not(any(
                all(target_arch = "x86_64", target_os = "linux", not(miri)),
                all(target_arch = "x86_64", windows, not(miri), panic = "abort")
            )))]
            if owner != init::thread_id() {
                return if KNOWN_PAGE {
                    free_slow_known(p, pg)
                } else {
                    free_slow(p, seg, pg)
                };
            }
            debug_assert_eq!(
                (*pg).flags.load(Ordering::Relaxed) & pflags::SLOW_FREE,
                0,
                "free fast path: the owner word matched a flagged page"
            );
            debug_assert_eq!(
                (*seg).thread_id.load(Ordering::Relaxed),
                owner,
                "free fast path: the owner word outlived its segment's owner"
            );
            return free_local_plain(seg, pg, p);
        }
    }
    // SAFETY: forwarded contract.
    unsafe { free_body_classic::<OWNER_FIRST, KNOWN_PAGE>(p, seg, known_pg) }
}

/// The cold arm of [`free_body`]: not a local free into a plain page.
///
/// # Safety
/// As [`free_body_classic`], with `pg == page_of(seg, p)`.
#[cold]
#[inline(never)]
unsafe fn free_slow(p: *mut u8, seg: *mut Segment, pg: *mut Page) {
    // SAFETY: forwarded contract.
    unsafe { free_body_classic::<true, true>(p, seg, pg) }
}

/// [`free_slow`] for the caller that resolved the page long ago (a moving
/// `realloc`): it takes the block and its page and RECOMPUTES the segment.
///
/// Handed the segment, that caller had to keep it alive up to this call, and
/// the local fast path no longer reads it: a callee-saved register held
/// across the `memcpy` for the sake of this arm alone — a push, a pop, a
/// copy, and on the Rust entry the stack-alignment pair an even count of
/// pushes brings with it. 52.1 -> 48.1 Ir per Rust realloc (census 4,
/// vein 5).
///
/// A second symbol, not a change to [`free_slow`], and that is measured:
/// with ONE arm recomputing for everybody, `free`'s own cold arm — which
/// has the segment in a register already — paid for it. Opscan xthread
/// +3.00 Ir/op, huge +8.00, perl +1,831 allocator Ir.
///
/// # Safety
/// As [`free_body_classic`], with `pg == page_of(segment_of(p), p)`.
#[cold]
#[inline(never)]
unsafe fn free_slow_known(p: *mut u8, pg: *mut Page) {
    // SAFETY: forwarded contract.
    unsafe { free_slow(p, segment_of(p), pg) }
}

/// The tail of a local free into a plain page: push, decrement, and the one
/// branch both cold outcomes of the decrement share.
///
/// # Safety
/// `p` is a block of `pg`, a plain page of `seg`, owned by the calling
/// thread.
#[inline(always)]
unsafe fn free_local_plain(seg: *mut Segment, pg: *mut Page, p: *mut u8) {
    // SAFETY: per contract.
    unsafe {
        // Routing the whole free on ONE byte is only safe while that
        // byte agrees with the fields it summarises. These two check
        // exactly that, against INDEPENDENT representations: the
        // segment's own kind tag, and the page's bin. A desync (a page
        // built without its flag, a flag cleared by a stray write)
        // would otherwise send a huge or unqueued span down the binned
        // path and corrupt silently — so assert it where the decision
        // is actually made, not in a helper that may go uncalled.
        debug_assert_eq!(
            (*seg).kind,
            SegmentKind::Normal,
            "free fast path: HUGE_SEGMENT clear but segment is Huge"
        );
        debug_assert_ne!(
            (*pg).bin as usize,
            BIN_HUGE,
            "free fast path: SINGLE_BLOCK clear but bin is BIN_HUGE"
        );
        // Upstream's `mi_free_block_local` touches NO heap: the PAGE
        // owns `local_free`. The only parts of a fast-path free that
        // need the owning heap are the stats counter — which, like
        // upstream's `MI_STAT`, exists only in debug builds — and
        // retiring a page that just emptied, which is rare. So the
        // shipped fast path is push + decrement + ONE branch: both
        // cold outcomes of the decrement — 0 (page emptied, retire)
        // and negative (double free, abort) — share a single `<= 0`
        // test on its flags, and the shared handler is reached by a
        // tail jump. With no `call` left in the function, the fast
        // path needs no stack adjustment at all (the M16 lesson,
        // applied to the alignment push this time).
        // THE DECREMENT, AND WHY IT IS ASM.
        //
        // `used -= 1` followed by a test of the result is five
        // instructions from safe Rust — load, dec, store, test, branch
        // — because LLVM will not emit a memory-destination RMW when
        // the decremented value is also needed to drive a branch. It
        // even re-tests a value `dec` has already set the flags for.
        // mimalloc emits `subw $1, used; je`: TWO. That gap is 3 Ir on
        // every local free, `docs/opps.md` #6 measured it on four
        // workloads (sh6bench +366M, sh8bench +852M, alloc-test +200M,
        // cfrac +183M), and it was refuted TWICE from safe Rust — the
        // second time by deleting the return value entirely, which
        // produced byte-identical code because the caller then had to
        // re-read the field.
        //
        // It is not reachable from safe Rust by any arrangement of
        // this code. So it is written directly, as the one instruction
        // pair it is. `used` is a plain owner-only `u32` — no atomic,
        // no other thread may touch it — so a non-atomic RMW is
        // exactly right, and the flags `sub` leaves are precisely the
        // `<= 0` the two cold outcomes share: 0 means the page just
        // emptied, negative means the count wrapped and this is a
        // DOUBLE FREE.
        crate::page::page_link_local(pg, p.cast::<Block>());
        #[cfg(debug_assertions)]
        {
            (*owner_heap(pg)).stats.frees += 1;
        }
        // NOT on an MSVC target that unwinds. This function inlines
        // into `GlobalAlloc::dealloc`, so into every Rust drop,
        // including the drops a panic runs; on MSVC those are EH
        // cleanup FUNCLETS, and LLVM cannot place an `asm!` goto
        // (`callbr`) in a funclet: its successors lose the funclet
        // colouring and the verifier rejects the module ("Bogus
        // funclet pad use"). 2.2.1-2.2.4 failed to build in an
        // unwinding MSVC consumer with LTO that way (rusty_sloth;
        // docs/plans/msvc-funclet-asm-goto.md). Those builds take the
        // plain-Rust decrement below (+3 Ir per local free, opps #6),
        // which reaches every caller, not just `dealloc`. An MSVC
        // build with `panic = "abort"` has no funclets and keeps the
        // asm. Regression gate: the corpus's rusty_sloth row, built
        // `--release` (no small consumer reproduces it).
        #[cfg(all(
            target_arch = "x86_64",
            not(miri),
            not(all(target_env = "msvc", panic = "unwind"))
        ))]
        {
            // SAFETY: `pg` is a live page of this thread; `USED_OFFSET`
            // is `offset_of!(Page, used)`, checked against the real
            // layout by a unit test. The asm reads and writes only that
            // one `u32` and uses no stack.
            core::arch::asm!(
                // The offset is a `const` operand, not an address
                // computed into a register: passing `pg + USED_OFFSET`
                // as `in(reg)` costs a `lea` that mimalloc does not
                // pay, because x86 addressing carries the displacement
                // for free.
                "sub dword ptr [{pg} + {off}], 1",
                "jle {cold}",
                pg = in(reg) pg,
                off = const crate::page::USED_OFFSET,
                cold = label {
                    // Page emptied, or the count wrapped. The common
                    // outcome is "sole page in its queue, keep it warm",
                    // which needs only the page's own links.
                    //
                    // A `label` block does not inherit the enclosing
                    // `unsafe`; it is a separate item.
                    // SAFETY: `pg` is the live page this free resolved,
                    // owned by this thread.
                    //
                    // ONE test, not three: `used`, `next` and `prev`
                    // OR-ed are zero exactly when the page emptied
                    // (not a wrapped double free) and is its queue's
                    // only member. Three compare-and-branch pairs
                    // were 6 Ir on every free that empties a page —
                    // every free of an alloc/free loop cycling one
                    // block. `retire_or_abort` re-tests each case.
                    unsafe {
                        if ((*pg).used as usize | (*pg).next.addr() | (*pg).prev.addr())
                            == 0
                        {
                            return;
                        }
                        return retire_or_abort(pg);
                    }
                },
                options(nostack),
            );
        }
        // MSVC with `panic = "unwind"`: no goto (see the arm above),
        // but an `asm!` with an OUTPUT operand is allowed there, and
        // `sub` + `setle` is four instructions with the test, where
        // the plain decrement below is five (load, dec, store, test,
        // branch: LLVM will not emit a memory-destination RMW whose
        // result drives a branch). Measured with this arm forced on
        // Linux: see the note below the cfg.
        #[cfg(all(
            target_arch = "x86_64",
            not(miri),
            target_env = "msvc",
            panic = "unwind"
        ))]
        {
            let le: u8;
            // SAFETY: as the goto arm: `pg` is a live page of this
            // thread, `USED_OFFSET` is `offset_of!(Page, used)`, and
            // the asm touches only that `u32` and uses no stack.
            core::arch::asm!(
                "sub dword ptr [{pg} + {off}], 1",
                "setle {le}",
                pg = in(reg) pg,
                off = const crate::page::USED_OFFSET,
                le = out(reg_byte) le,
                options(nostack),
            );
            if le != 0 {
                // One test, as in the goto arm.
                if ((*pg).used as usize | (*pg).next.addr() | (*pg).prev.addr()) == 0 {
                    return;
                }
                retire_or_abort(pg);
            }
        }
        #[cfg(not(all(target_arch = "x86_64", not(miri))))]
        {
            let u = (*pg).used.wrapping_sub(1);
            (*pg).used = u;
            if (u as i32) <= 0 {
                // One test, as in the x86-64 arm above.
                if (u as usize | (*pg).next.addr() | (*pg).prev.addr()) == 0 {
                    return;
                }
                retire_or_abort(pg);
            }
        }
    }
}

/// Cold tail of a fast-path free whose decrement went non-positive: 0 means
/// the page just emptied (retire it), negative means the count wrapped — a
/// DOUBLE FREE — and the process aborts. Folding both into one function keeps
/// the hot path to a single rarely-taken branch AND removes the last `call`
/// from `free`'s body, which is what lets LLVM drop the alignment push from
/// the prologue (a `jmp` needs no aligned stack; a `call` does).
///
/// Takes ONLY `pg` (+ the already-computed count) and re-derives the segment,
/// for the same reason [`free_general`] takes only `p`. Passing `seg` in would
/// keep it LIVE across the whole fast path — it is otherwise dead the moment
/// `page_of` is done with it — just to serve the rare branch that actually
/// needs it. Re-deriving costs one mask here; keeping it alive costs a
/// register everywhere.
///
/// Re-reads `(*pg).used` here rather than taking it as an argument: passing
/// the value in would give it a use beyond the hot path's compare, which is
/// exactly what stops LLVM folding the decrement into a memory-destination
/// `dec` whose own flags feed the branch. The field still holds the
/// post-decrement value (owner-thread field, nothing ran in between), so the
/// cold reload observes the same number.
///
/// # Safety
/// `pg` must be a queued binned page owned by the calling thread on which
/// `page_push_local` just returned a non-positive count.
#[cold]
#[inline(never)]
unsafe fn retire_or_abort(pg: *mut Page) {
    // SAFETY: owner-thread page field, per the contract.
    if (unsafe { (*pg).used } as i32) < 0 {
        crate::page::double_free_abort();
    }
    // KEEP-ONE-WARM, decided from the PAGE rather than from the heap.
    //
    // `retire_emptied` declines to retire a page that is the sole member of
    // its queue, and it answered that with `q.first == pg && q.last == pg` —
    // which costs a segment mask, an ACQUIRE load of `xheap` plus the
    // container-of to reach the owning heap, a `bin` load and the queue's
    // address, all before the two compares that decide nothing needs doing.
    //
    // A QUEUED page is its queue's only element exactly when both of its own
    // links are null: `queue_push_front` writes `prev = null`, and `next` is
    // null only when it was pushed onto an empty queue. `retire_or_abort` is
    // reached only from the free fast path, whose `SLOW_FREE == 0` test has
    // already established the page is binned, in a Normal segment, and
    // QUEUED — so the equivalence holds here.
    //
    // Two loads and two tests, and the whole heap resolution is skipped on
    // what is the common outcome for any workload that cycles one live block
    // through a size class.
    // SAFETY: owner-thread page links, per the contract.
    if unsafe { (*pg).next.is_null() && (*pg).prev.is_null() } {
        return;
    }
    // SAFETY: forwarded contract; `pg` points into its own segment's header,
    // so masking it recovers that segment exactly as it would from a block.
    unsafe {
        let seg = segment_of(pg.cast());
        (*owner_heap(pg)).retire_emptied(seg, pg);
    }
}

/// A cross-thread free of a block on a page that holds aligned-at blocks:
/// hand the owner the block itself, not the interior pointer. Cold and out of
/// line, so the remote arm of the free fast path stays a direct
/// `remote_free` for every other block (inlining the unalign there cost every
/// free +3 Ir, local ones included).
///
/// # Safety
/// `pg` is the live page of `p`, and `flags` its flags byte.
#[cold]
#[inline(never)]
unsafe fn remote_free_flagged(pg: *mut Page, p: *mut u8, flags: u8) {
    let b = if flags & pflags::HAS_ALIGNED != 0 && flags & pflags::HUGE_SEGMENT == 0 {
        // SAFETY: an aligned-at block on a binned page, per the flags.
        unsafe { unalign(pg, p) }
    } else {
        p
    };
    // SAFETY: as `free_general`'s remote arm.
    unsafe { remote_free(pg, b.cast::<Block>()) }
}

/// Everything a free can be once the flags byte is NOT clear: an interior
/// (aligned-at) pointer, a huge segment, an unqueued single-block span, or a
/// page parked in the full queue. Counted at 1.57% of frees on `batch_lifo`.
///
/// Takes ONLY `p` and re-derives the segment, page and flags, even though
/// [`free`] already has all three. That is deliberate: `p` is already in the
/// argument register, so the cold call needs no setup at all, and the ~10
/// instructions of re-derivation are paid on 1.6% of frees. An earlier attempt
/// threaded all five values through instead and measured WORSE than not
/// splitting — the argument setup sat on the HOT path, which is exactly what
/// this signature avoids.
///
/// # Safety
/// As [`free`], and `(*page_of(segment_of(p), p)).flags & SLOW_FREE != 0`.
#[cold]
#[inline(never)]
unsafe fn free_general(p: *mut u8, seg: *mut Segment, pg: *mut Page, owner_tid: usize) {
    // SAFETY: forwarded contract from `free`.
    unsafe {
        // `seg` and `pg` come from the caller, which has just derived them.
        //
        // This function used to take ONLY `p` and re-derive everything, and
        // that was the right call when it was measured: at 1.6% of frees
        // (`batch_lifo`) the ~10 instructions of re-derivation were cheaper
        // than keeping values live across the fast path, and an attempt to
        // thread all five through measured worse.
        //
        // The frequency is what changed. On a CROSS-THREAD workload the flags
        // byte is rarely clear — a remote thread cannot un-park a page it does
        // not own, so every remote free to a full page lands here — and the
        // deterministic cross-thread proxy puts that at **74.6% of frees**,
        // not 1.6%. Only the two EXPENSIVE derivations are passed (a segment
        // mask and the `page_of` follow-back); the two atomic loads below are
        // one instruction each and stay, which is what keeps the call's
        // argument setup to two registers the caller already has live.
        // Acquire BEFORE reading page metadata, for the same reason `free`
        // does: it synchronizes with an abandoning thread's release, so the
        // flags we read cannot predate an adoption.
        debug_assert_eq!(seg, segment_of(p));
        debug_assert_eq!(pg, page_of(seg, p));
        // NOTE: passing the caller's `flags` byte in as a fourth argument
        // too, sparing the load below, measured FLAT — the argument costs what
        // the load saves. `seg` and `pg` are worth passing because they are
        // DERIVATIONS (a mask, a follow-back); a single atomic load is not.
        // `owner_tid` is HANDED IN: the fast path loaded it a moment ago and
        // still has it in a register, and the call that reaches here is cold,
        // so the argument costs nothing at the call site and saves an atomic
        // load on every general free. (Passing `flags` as well measured flat —
        // an atomic load is one instruction and so is the argument that
        // replaces it — and passing either into `free_local_at` is a large
        // regression: see the xmalloc-test campaign.)
        let flags = (*pg).flags.load(Ordering::Relaxed);
        // Interior-pointer recovery is needed only for aligned-at blocks in a
        // NORMAL segment; a huge segment's block is the exact pointer we
        // returned, and a plain binned page never adjusts.
        // REFUTED (2026-08-22): splitting the interior-pointer arm out as a
        // `#[cold]` tail, so the common path would reach its dispatch with
        // nothing live across a call. Byte-identical — `unalign` is not what
        // gives this function its frame. The disassembly says so directly: the
        // three `push`es survive the split because `remote_free` is INLINED
        // here, spin loop and all (there is a `pause` in the body), and its
        // CAS protocol is what holds the callee-saved registers. Outlining
        // THAT would put a call on the hot path of every cross-thread free,
        // which is the one workload where this function dominates. Left as it
        // was.
        let block = if flags & pflags::HAS_ALIGNED != 0 && flags & pflags::HUGE_SEGMENT == 0 {
            unalign(pg, p)
        } else {
            p
        };
        // On x86-64 the comparison IS the branch: `thread_id()` is the fs
        // base, so the compare can take `fs:0` as its memory operand instead
        // of loading it into a register first. Same fusion as the fast path's.
        #[cfg(all(target_arch = "x86_64", target_os = "linux", not(miri)))]
        {
            core::arch::asm!(
                "cmp {tid}, fs:0",
                "jne {remote}",
                tid = in(reg) owner_tid,
                remote = label {
                    // SAFETY: `pg` is the live page this free resolved.
                    unsafe { remote_free(pg, block.cast::<Block>()) };
                    return;
                },
                options(nostack, readonly),
            );
            // Fell through: this thread owns the page.
            free_local_owned(seg, pg, block);
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux", not(miri))))]
        if crate::ONE_THREAD || owner_tid == init::thread_id() {
            // Hand the already-resolved segment through (M9 brick #2).
            free_local_owned(seg, pg, block);
        } else {
            // Remote: the loom-modeled protocol (huge pages sit DELAYED, so
            // this lands on the owner's delayed list and the owner's
            // heartbeat performs the release + unlink).
            remote_free(pg, block.cast::<Block>());
        }
    }
}

/// [`usable_size`] when it is one load: `Some` for a block on a plain page,
/// `None` for one on a flagged page (an interior aligned block, a
/// single-block span, a huge segment), which needs the general answer.
///
/// For a caller that wants the common answer WITHOUT a call in its body:
/// `usable_size` reaches `usable_size_slow` on the flagged arm, and a call
/// with anything live across it is a frame on every path.
///
/// # Safety
/// `p` must be a live pointer from this allocator.
#[inline]
pub unsafe fn usable_size_plain(p: ptr::NonNull<u8>) -> Option<usize> {
    let p = p.as_ptr();
    let seg = segment_of(p);
    // SAFETY: as `usable_size`: the page metadata of a live block is stable
    // while it lives, and a page with none of the three flags holds whole
    // blocks of `block_size` bytes.
    unsafe {
        let pg = page_of(seg, p);
        let flags = (*pg).flags.load(Ordering::Relaxed);
        if flags & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT) == 0 {
            Some((*pg).block_size)
        } else {
            None
        }
    }
}

/// Usable size of a live block (≥ requested); 0 for null. Any thread.
///
/// # Safety
/// `p` must be null or a live pointer from this allocator.
#[inline]
pub unsafe fn usable_size(p: *const u8) -> usize {
    if p.is_null() {
        return 0;
    }
    let seg = segment_of(p.cast_mut());
    // SAFETY: page metadata of a live block is stable while it lives; for
    // interior (aligned-at) pointers the usable extent runs from p to the
    // block's end.
    unsafe {
        let pg = page_of(seg, p.cast_mut());
        // ONE flags load answers the whole question, the same way the free
        // fast path routes on one byte. The previous shape asked three
        // separate questions: `(*seg).kind == Huge` (a load from the SEGMENT,
        // a second cache line), then `unalign`, which loads the page flags
        // ITSELF only to discover there is nothing to unalign, then a
        // subtraction of a difference that is zero whenever it took that route.
        //
        // `HUGE_SEGMENT` mirrors `(*seg).kind == Huge` — the free fast path
        // already routes on that equivalence and asserts it in debug builds.
        let flags = (*pg).flags.load(Ordering::Relaxed);
        if flags & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT) == 0 {
            return (*pg).block_size;
        }
        debug_assert_eq!(
            flags & pflags::HUGE_SEGMENT != 0,
            (*seg).kind == SegmentKind::Huge,
            "usable_size: HUGE_SEGMENT flag disagrees with the segment kind"
        );
        usable_size_slow(pg, p, flags)
    }
}

/// The interior-pointer / single-block / huge tail of [`usable_size`], out of
/// line so the common answer is a load, a test and a load.
///
/// Splitting this out is not about the branch — it is about what the caller
/// has to SPEND to contain it. `usable_size` is inlined into `realloc`, so the
/// block arithmetic here landed in `realloc`'s body and its register needs
/// showed up in `realloc`'s prologue and epilogue, paid on every call
/// including the overwhelming majority that never reach this code.
///
/// # Safety
/// `pg` is `p`'s live page and `flags` is its flags byte, with at least one of
/// HAS_ALIGNED / SINGLE_BLOCK / HUGE_SEGMENT set.
#[cold]
#[inline(never)]
unsafe fn usable_size_slow(pg: *mut Page, p: *const u8, flags: u8) -> usize {
    // SAFETY: forwarded contract.
    unsafe {
        if flags & pflags::HUGE_SEGMENT != 0 {
            return (*pg).block_size;
        }
        let start = unalign(pg, p.cast_mut());
        (*pg).block_size - (p.addr() - start.addr())
    }
}

/// NOTE (2026-08-21): replacing this `copy_nonoverlapping` with a bounded
/// hand-rolled 32-byte-chunk copy — on the theory that the PLT call into
/// libc's `memcpy` dominates a 64- or 128-byte move — measured **+31.47 Ir/op**
/// on the `realloc` scan and was reverted. The call is not the cost: glibc's
/// AVX `memcpy` moves 64 bytes in a couple of wide load/store pairs, while the
/// chunk loop pays an increment, a compare and a branch per chunk plus an
/// overlapping tail. Do not retry without a new mechanism.
/// `realloc`: null → malloc; in-place when the block still fits and stays at
/// least half-used; else alloc-copy-free (works across threads — the free is
/// routed). Null on failure with the original untouched.
///
/// # Safety
/// `p` must be null or a live pointer from this allocator; invalidated on move.
///
/// **The null test is in front of the frame, and that is the whole reason
/// this is two functions.** In one body, LLVM placed the move arm's five
/// callee-saved pushes BEFORE `test %rdi,%rdi`, so `realloc(NULL, n)` paid ten
/// frame instructions to reach a tail call into `malloc`. That is not a corner
/// case: Lua's allocator routes every allocation through `realloc`, and in the
/// `lua` real-program instrument **480,342 of 540,393 calls had a null
/// pointer** (callgrind, per instruction). Here the null arm inlines `malloc`'s
/// fast path with no frame, and a live pointer costs one `jmp` into
/// [`realloc_live`] with its arguments already in place.
#[inline]
pub unsafe fn realloc(p: *mut u8, newsize: usize) -> *mut u8 {
    if p.is_null() {
        return malloc_impl::<false, true>(newsize);
    }
    // SAFETY: forwarded contract; `p` is non-null here.
    unsafe { realloc_live(ptr::NonNull::new_unchecked(p), newsize) }
}

/// [`realloc`] of a non-null pointer.
///
/// `NonNull`, not `*mut u8`, and it is measured: split out with a raw pointer,
/// LLVM no longer knew `p` was non-null in here, and the null tests inside the
/// inlined `usable_size` and `free_inline` came back — two `test; je` pairs
/// per moving realloc, opscan `realloc` +11.84 Ir/op. The `nonnull` parameter
/// attribute folds both away again.
///
/// # Safety
/// `p` must be a live pointer from this allocator; invalidated on move.
#[inline(never)]
unsafe fn realloc_live(p: ptr::NonNull<u8>, newsize: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { realloc_live_body(p, newsize) }
}

/// [`realloc`] for Rust's `GlobalAlloc`, whose `__rust_realloc` receives
/// `(ptr, old_size, align, new_size)`: the same body as [`realloc_live`]
/// behind a symbol that takes its arguments in THOSE registers.
///
/// Through `realloc(ptr, new_size)` the entry had to move `new_size` from the
/// fourth register to the second before it could jump, and it did so with a
/// branch-free select between `new_size` and `max(new_size, 16)`: eight
/// instructions in front of every Rust realloc. Here a word-aligned layout
/// is one compare and the jump (census 4, vein 5).
///
/// `old_size` and `align` are the layout's; this body does not read them.
///
/// # Safety
/// `p` must be a live pointer from this allocator, allocated with a layout
/// of at most [`crate::types::NATURAL_ALIGN`]; invalidated on move.
#[inline(never)]
pub unsafe fn realloc_rust(
    p: ptr::NonNull<u8>,
    _old_size: usize,
    _align: usize,
    newsize: usize,
) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { realloc_live_body(p, newsize) }
}

/// Whether [`realloc_live_body`] has its leaf: every target whose local free
/// is the one-compare form ([`free_body`]).
///
/// It was x86-64 Linux only, on the belief that the free's two cold exits had
/// to be `asm!` gotos for nothing to be live across a call. They have to be
/// TAIL CALLS, which plain Rust gives as well ([`free_moved`]).
const LEAF_MOVE: bool = crate::page::FAST_OWNER || crate::ONE_THREAD;

/// The body of [`realloc_live`] and [`realloc_rust`]: one body, two symbols,
/// because the two callers hold `newsize` in different registers.
///
/// **A LEAF for the small move, and that is the point of its shape** (census
/// 4, vein 4). A move of at most 64 bytes into a block the direct table can
/// hand over needs no call at all: the pop, the straight-line copy
/// ([`copy_small`]), the local free. Everything else it might have to do is
/// a call with the old block, its page and the new block live across it,
/// which is three callee-saved registers pushed and popped by EVERY realloc,
/// the in-place return and the 16-byte move included. So each of those is a
/// tail call to a function with a frame of its own:
///
/// - a flagged page (aligned, single-block, huge): [`realloc_flagged`];
/// - a copy above 64 bytes: [`realloc_move_out`] with `BIG`, which calls
///   `memcpy`;
/// - a new size above the direct table, or its page dry:
///   [`realloc_move_out`] without it;
/// - the free's two cold outcomes: [`free_moved`]'s own tail calls.
///
/// # Safety
/// As [`realloc_live`].
#[inline(always)]
unsafe fn realloc_live_body(p: ptr::NonNull<u8>, newsize: usize) -> *mut u8 {
    if !LEAF_MOVE {
        // SAFETY: forwarded contract.
        return unsafe { realloc_live_classic(p, newsize) };
    }
    let p = p.as_ptr();
    let seg = segment_of(p);
    // SAFETY: `p` is a live block of ours (contract), so `seg` is its live
    // segment and `pg` its page. A plain page's `block_size` is the block's
    // usable size. `direct` entries are live pages of this thread's heap or
    // the immortal empty page, as in `malloc`; a non-null pop is a fresh
    // block of at least `newsize >= copy` bytes, distinct from `p`.
    unsafe {
        let pg = page_of(seg, p);
        let flags = (*pg).flags.load(Ordering::Relaxed);
        if flags & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT) != 0 {
            return realloc_flagged(p, newsize);
        }
        let usable = (*pg).block_size;
        // The same two branches and the same copy lengths as the classic
        // body; see its notes.
        let copy = if newsize > usable {
            usable
        } else if newsize >= usable / 2 {
            stat_realloc(true);
            return p;
        } else {
            newsize
        };
        // Copies of 65..=128 bytes take the leaf too, on an arm of their own,
        // so that a shorter copy asks exactly the question it asked before.
        if copy > 64 {
            if copy > SMALL_COPY_MAX {
                return realloc_move_out::<true>(p, newsize, copy, pg);
            }
            return realloc_leaf::<true>(p, newsize, copy, pg);
        }
        realloc_leaf::<false>(p, newsize, copy, pg)
    }
}

/// The move of [`realloc_live_body`] as a leaf: pop a block of the new size
/// from this thread's direct table, copy, free the old block. `BIG`: the copy
/// is 65..=128 bytes (else at most 64), so it is two 64-byte copies with no
/// ladder above them.
///
/// # Safety
/// As [`realloc_move_at`], with `pg == page_of(segment_of(p), p)` a plain
/// page and `copy <= SMALL_COPY_MAX`.
#[inline(always)]
unsafe fn realloc_leaf<const BIG: bool>(
    p: *mut u8,
    newsize: usize,
    copy: usize,
    pg: *mut Page,
) -> *mut u8 {
    // SAFETY: as `realloc_live_body`: `direct` entries are live pages of this
    // thread's heap or the immortal empty page, and a non-null pop is a
    // fresh block of at least `newsize >= copy` bytes, distinct from `p`.
    unsafe {
        if newsize <= SMALL_SIZE_MAX {
            let hb = init::heap_box_fast();
            let h = (*hb).heap.get();
            let np = crate::page::page_pop((*h).direct[crate::types::wsize_from_size(newsize)]);
            if !np.is_null() {
                #[cfg(debug_assertions)]
                {
                    (*h).stats.allocs += 1;
                }
                if BIG {
                    core::ptr::copy_nonoverlapping(p, np, 64);
                    core::ptr::copy_nonoverlapping(p.add(copy - 64), np.add(copy - 64), 64);
                } else {
                    copy_small(p, np, copy);
                }
                stat_realloc(false);
                return free_moved(p, pg, np);
            }
        }
        if ONE_ORDER {
            realloc_move_out::<true>(p, newsize, copy, pg)
        } else {
            realloc_move_out::<BIG>(p, newsize, copy, pg)
        }
    }
}

/// [`realloc_live_body`] for a block on a flagged page, whose usable size is
/// not its page's block size. Out of line: it is the classic body, frame and
/// all.
///
/// # Safety
/// As [`realloc_live`].
#[cold]
#[inline(never)]
unsafe fn realloc_flagged(p: *mut u8, newsize: usize) -> *mut u8 {
    // SAFETY: forwarded contract; `p` is live, so non-null.
    unsafe { realloc_live_classic(ptr::NonNull::new_unchecked(p), newsize) }
}

/// The move [`realloc_live_body`] could not make as a leaf: allocate through
/// the whole of `malloc`, copy, free. `BIG` says to copy with `memcpy` and not
/// ask the ladder's question first: right for any length, chosen where most
/// are above 64 bytes.
///
/// # Safety
/// As [`realloc_move_at`], with `pg == page_of(segment_of(p), p)`.
#[inline(never)]
unsafe fn realloc_move_out<const BIG: bool>(
    p: *mut u8,
    newsize: usize,
    copy: usize,
    pg: *mut Page,
) -> *mut u8 {
    let np = malloc_impl::<false, false>(newsize);
    if np.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: as `realloc_move_at`.
    unsafe {
        if BIG {
            core::ptr::copy_nonoverlapping(p, np, copy);
        } else {
            copy_block(p, np, copy);
        }
        free_body::<true, true>(p, segment_of(p), pg);
        stat_realloc(false);
    }
    np
}

/// Free `p`, the block a realloc just moved out of, and return `np`: the
/// local free of [`free_body`] and [`free_local_plain`] with both cold
/// outcomes as TAIL calls that carry `np` through, so the caller keeps
/// nothing alive across them.
///
/// # Safety
/// `p` is a live block of ours, `pg == page_of(segment_of(p), p)` is a plain
/// page (no slow-free flag need be assumed: a flagged page's owner word is
/// 0 and takes the cold arm), and `np` is the value to return.
#[cfg(all(target_arch = "x86_64", any(target_os = "linux", windows), not(miri)))]
#[inline(always)]
unsafe fn free_moved(p: *mut u8, pg: *mut Page, np: *mut u8) -> *mut u8 {
    // SAFETY: per contract; the two `asm!` blocks are those of `free_body`
    // and `free_local_plain`, which document them.
    unsafe {
        let owner = (*pg).owner_plain.load(Ordering::Relaxed);
        core::arch::asm!(
            concat!("cmp {owner}, ", thread_id_operand!()),
            "jne {slow}",
            owner = in(reg) owner,
            slow = label {
                // SAFETY: forwarded contract.
                return unsafe { free_slow_ret(p, pg, np) };
            },
            options(nostack, readonly),
        );
        crate::page::page_link_local(pg, p.cast::<Block>());
        #[cfg(debug_assertions)]
        {
            (*owner_heap(pg)).stats.frees += 1;
        }
        core::arch::asm!(
            "sub dword ptr [{pg} + {off}], 1",
            "jle {cold}",
            pg = in(reg) pg,
            off = const crate::page::USED_OFFSET,
            cold = label {
                // SAFETY: `pg` is the live page this free resolved, owned by
                // this thread (the owner word matched).
                unsafe {
                    if ((*pg).used as usize | (*pg).next.addr() | (*pg).prev.addr()) == 0 {
                        return np;
                    }
                    return retire_ret(pg, np);
                }
            },
            options(nostack),
        );
        np
    }
}

/// [`free_moved`] in plain Rust, for the targets without the `asm!`: the same
/// two tail calls, a load and three instructions dearer.
///
/// # Safety
/// As the other definition.
#[cfg(not(all(target_arch = "x86_64", any(target_os = "linux", windows), not(miri))))]
#[inline(always)]
unsafe fn free_moved(p: *mut u8, pg: *mut Page, np: *mut u8) -> *mut u8 {
    // SAFETY: per contract; `used` is owner-only, and the owner word just
    // matched the calling thread.
    unsafe {
        // No owner word on a single-threaded build: the flags say "plain".
        let plain = if crate::page::FAST_OWNER {
            (*pg).owner_plain.load(Ordering::Relaxed) == init::thread_id()
        } else {
            (*pg).flags.load(Ordering::Relaxed) & pflags::SLOW_FREE == 0
        };
        if !plain {
            return free_slow_ret(p, pg, np);
        }
        crate::page::page_link_local(pg, p.cast::<Block>());
        #[cfg(debug_assertions)]
        {
            (*owner_heap(pg)).stats.frees += 1;
        }
        let used = (*pg).used.wrapping_sub(1);
        (*pg).used = used;
        if used.cast_signed() <= 0 {
            // One test for "emptied, and its queue's only page: keep it warm"
            // (see `free_local_plain`).
            if (used as usize | (*pg).next.addr() | (*pg).prev.addr()) == 0 {
                return np;
            }
            return retire_ret(pg, np);
        }
        np
    }
}

/// [`free_moved`]'s cold arm: not a local free into a plain page.
///
/// # Safety
/// As [`free_slow_known`].
#[cold]
#[inline(never)]
unsafe fn free_slow_ret(p: *mut u8, pg: *mut Page, np: *mut u8) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { free_slow_known(p, pg) };
    // `black_box`, and it is the reason this is a tail call at all. Returned
    // plainly, LLVM proves the result IS the third argument, rewrites the
    // caller to use its own copy, and the jump becomes a call with `np`
    // parked in a callee-saved register: a push and a pop on every realloc,
    // for the sake of this arm (`realloc_live` 44.9 -> 46.9 Ir per call).
    core::hint::black_box(np)
}

/// [`free_moved`]'s other cold arm: the page emptied and has neighbours, or
/// its count wrapped.
///
/// # Safety
/// As [`retire_or_abort`].
#[cold]
#[inline(never)]
unsafe fn retire_ret(pg: *mut Page, np: *mut u8) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { retire_or_abort(pg) };
    // As `free_slow_ret`: opaque, so the caller's jump stays a jump.
    core::hint::black_box(np)
}

/// [`realloc_live_body`] in one framed piece: the only body where the leaf
/// does not exist ([`LEAF_MOVE`]), and the flagged-page arm where it does.
///
/// # Safety
/// As [`realloc_live`].
#[inline(always)]
unsafe fn realloc_live_classic(p: ptr::NonNull<u8>, newsize: usize) -> *mut u8 {
    let p = p.as_ptr();
    // The segment and page are resolved ONCE, here, and handed to the free
    // of a moved block: through `usable_size` and then `free_inline` they
    // were resolved twice per moving realloc. The old block stays live until
    // that free, so its page cannot change in between.
    let seg = segment_of(p);
    // SAFETY: `p` is a live block of ours (contract), so `seg` is its live
    // segment and `pg` its page; `usable_size`'s own two arms.
    let (pg, usable) = unsafe {
        let pg = page_of(seg, p);
        let flags = (*pg).flags.load(Ordering::Relaxed);
        let usable =
            if flags & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT) == 0 {
                (*pg).block_size
            } else {
                usable_size_slow(pg, p, flags)
            };
        (pg, usable)
    };
    // NOTE: rewriting this as the one-compare unsigned range check
    // `newsize.wrapping_sub(usable >> 1) <= usable - (usable >> 1)` measured
    // FLAT — LLVM already emits that shape from the readable form.
    //
    // GROWTH first, on its own move path. A live realloc from a real program
    // almost always MOVES — lua's grow, and Python's shrink below half
    // (60,100 of its 60,669 took the second arm below) — and the two-sided
    // test compiled branch-free — `setbe`, `shr`, `setae`, `test`, `je` — so
    // every move paid all of it (callgrind, per instruction). As two
    // branches each move arm decides in one compare, and each knows its copy
    // length outright (`usable` for a growth, `newsize` for a shrink), so the
    // `min` goes too.
    //
    // ONE move tail, reached by both arms with their copy length (census 4,
    // vein 5). As two inlined copies of the tail, the shrink arm's length —
    // `newsize`, which arrives in the register `memcpy` wants the source in —
    // was parked in a callee-saved register for the whole function, and the
    // growth arm paid that register's push and pop and the alignment pair
    // that came with it.
    let copy = if newsize > usable {
        // A LARGE block grows where it is when what follows its span has
        // the room (`segment::span_grow`): no fresh span, no copy, and no
        // old span left behind in the wrong size.
        // SAFETY: `pg` is `p`'s live page; a single-block page that is
        // neither huge nor aligned is a large span of a Normal segment, and
        // the owner check makes this thread the one that may reshape it.
        if unsafe { large_grows_in_place(seg, pg, newsize) } {
            stat_realloc(true);
            return p;
        }
        // A growth copies the whole old block.
        usable
    } else if newsize >= usable / 2 {
        // Keep in place. NOTE: this counter costs a TLS heap lookup (a call
        // into ld.so's __tls_get_addr in a cdylib) on the most common realloc
        // outcome, so removing it was tried as a brick -- and measured FLAT on
        // the deterministic instrument (perl 1.0602 -> 1.0602, sqlite
        // 1.0305 -> 1.0305, unchanged to four digits). Reverted: an
        // unmeasurable gain does not justify losing a work-parity counter.
        stat_realloc(true);
        return p;
    } else {
        // A shrink below half: the copy is the new, smaller size.
        newsize
    };
    // NOTE (2026-08-21): moving everything below into an `#[inline(never)]`
    // `realloc_move(p, newsize, usable)` — so `realloc`'s prologue would not
    // carry the register needs of an inlined malloc, memcpy and free — cost
    // **+12.00 Ir/op** and was reverted. The argument setup plus the call and
    // return are paid on every MOVING realloc, and the scan is all moves; the
    // frame it saved was smaller than the call it added.
    // SAFETY: forwarded contract; `copy <= usable` and `copy <= newsize`.
    unsafe { realloc_move_at(p, newsize, copy, seg, pg) }
}

/// Whether the block on `pg` is a large one this thread owns and has just
/// been grown in place to `newsize` bytes.
///
/// # Safety
/// `pg` is the live page of a live block of ours in `seg`.
#[inline]
unsafe fn large_grows_in_place(seg: *mut Segment, pg: *mut Page, newsize: usize) -> bool {
    // SAFETY: caller contract.
    unsafe {
        let flags = (*pg).flags.load(Ordering::Relaxed);
        flags & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT)
            == pflags::SINGLE_BLOCK
            && newsize <= crate::types::LARGE_OBJ_SIZE_MAX
            && (*seg).thread_id.load(Ordering::Relaxed) == init::thread_id()
            && crate::segment::span_grow(seg, pg, newsize)
    }
}

/// Allocate, copy `copy` bytes and free `p`, for a caller that has resolved
/// `p`'s segment and page.
///
/// # Safety
/// `p` is a live block of ours with at least `copy` usable bytes,
/// `copy <= newsize`, `seg == segment_of(p)` and `pg == page_of(seg, p)`.
#[inline(always)]
unsafe fn realloc_move_at(
    p: *mut u8,
    newsize: usize,
    copy: usize,
    seg: *mut Segment,
    pg: *mut Page,
) -> *mut u8 {
    if LEAF_MOVE {
        // Reached from `realloc_flagged` only: the same three steps, already
        // compiled once. Inlined here they were 600 bytes of a wasm module.
        // SAFETY: forwarded contract.
        return unsafe { realloc_move_out::<true>(p, newsize, copy, pg) };
    }
    let np = malloc_impl::<false, false>(newsize);
    if np.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `p` is live and `copy` of its bytes are ours; `np` is a fresh
    // block of at least `newsize >= copy` bytes. `p` is freed once, through
    // the page resolved by the caller.
    unsafe {
        copy_block(p, np, copy);
        free_body::<true, true>(p, seg, pg);
        stat_realloc(false);
    }
    np
}

/// Copy the `n` live bytes of a block that is moving, without a call when
/// `n` is small.
///
/// The 2026-08-21 note above tried a 32-byte chunk LOOP against `memcpy` for
/// 64- and 128-byte moves and lost by 31 instructions: an increment, a
/// compare and a branch per chunk. This is the mechanism that note asked
/// for, and it has no loop: a range is copied as its first and its last
/// 16 bytes, which overlap wherever `n` is not exactly 32 — two loads and two
/// stores for every length from 16 to 32. The same with 8 bytes serves 8 to
/// 15, and with 32 bytes 33 to 64.
///
/// What it replaces is not `memcpy`'s copy, which is the same two loads and
/// two stores, but everything around it: the call, the size dispatch, the
/// return. Measured in the real-program gate: lua makes 300,003 reallocs
/// from a 16-byte block to a 32-byte one (a table's array part getting its
/// second element), and each paid about 16 instructions for that: 11.5
/// inside `memcpy` and the call around it (callgrind; census 4, vein 4).
///
/// # Safety
/// `src` is valid for `n` bytes of reads, `dst` for `n` bytes of writes, and
/// the two do not overlap.
#[inline(always)]
unsafe fn copy_block(src: *const u8, dst: *mut u8, n: usize) {
    // SAFETY: forwarded contract.
    unsafe {
        // The large copy leaves FIRST, in one compare: it is the path that
        // gains nothing here, so it pays the least for the question.
        if n <= 64 {
            copy_small(src, dst, n);
        } else {
            core::ptr::copy_nonoverlapping(src, dst, n);
        }
    }
}

/// The longest copy the realloc leaf makes in line, without `memcpy`.
///
/// It was 64. The rung above it, 65 to 128 bytes, is the copy of every
/// growth out of a 128-byte block or a 96- or 112-byte one, and it left the
/// frameless leaf for `realloc_move_out`: three pushes, three pops, the
/// register moves for the call and `memcpy`'s own size dispatch around the
/// same eight loads and eight stores this does in line
/// (`realloc_leaf::<true>`).
const SMALL_COPY_MAX: usize = 128;

/// Copy `n <= 64` bytes without a call or a loop.
///
/// # Safety
/// As [`copy_block`], with `n <= 64`.
#[inline(always)]
unsafe fn copy_small(src: *const u8, dst: *mut u8, n: usize) {
    debug_assert!(n <= 64, "copy_small: the ladder stops at 64 bytes");
    // SAFETY: per contract; every access below lies inside `[0, n)` of its
    // block, and unaligned reads and writes need no more than that.
    unsafe {
        // Each rung is two copies of a CONSTANT size, which is one load and
        // one store apiece (two for 32). Written as `[u8; 16]` values read
        // first and stored after, the second went through a stack slot: a
        // frame adjustment on every realloc and six moves instead of four
        // (`realloc_live` 46.0 -> 54.0 Ir per call on every path).
        if n > 32 {
            core::ptr::copy_nonoverlapping(src, dst, 32);
            core::ptr::copy_nonoverlapping(src.add(n - 32), dst.add(n - 32), 32);
        } else if n >= 16 {
            core::ptr::copy_nonoverlapping(src, dst, 16);
            core::ptr::copy_nonoverlapping(src.add(n - 16), dst.add(n - 16), 16);
        } else if n >= 8 {
            core::ptr::copy_nonoverlapping(src, dst, 8);
            core::ptr::copy_nonoverlapping(src.add(n - 8), dst.add(n - 8), 8);
        } else if n >= 4 {
            // Below a word only a shrink can ask (a block is at least 8
            // bytes): the same trick down to nothing, so the leaf has no
            // call for any length.
            core::ptr::copy_nonoverlapping(src, dst, 4);
            core::ptr::copy_nonoverlapping(src.add(n - 4), dst.add(n - 4), 4);
        } else if n >= 2 {
            core::ptr::copy_nonoverlapping(src, dst, 2);
            core::ptr::copy_nonoverlapping(src.add(n - 2), dst.add(n - 2), 2);
        } else if n == 1 {
            *dst = *src;
        }
    }
}

/// `mi_reallocn`: overflow-checked `count * size` realloc.
///
/// # Safety
/// As [`realloc`].
pub unsafe fn reallocn(p: *mut u8, count: usize, size: usize) -> *mut u8 {
    match count.checked_mul(size) {
        // SAFETY: forwarded contract.
        Some(total) => unsafe { realloc(p, total) },
        None => ptr::null_mut(),
    }
}

/// `mi_reallocf`: like realloc but frees `p` when reallocation fails.
///
/// # Safety
/// As [`realloc`]; `p` is always consumed.
pub unsafe fn reallocf(p: *mut u8, newsize: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    let np = unsafe { realloc(p, newsize) };
    if np.is_null() && !p.is_null() {
        // SAFETY: realloc failed → p still live and ours to free.
        unsafe { free(p) };
    }
    np
}

/// `mi_expand`: strictly in-place resize; null when impossible.
///
/// # Safety
/// `p` must be null or a live pointer from this allocator.
pub unsafe fn expand(p: *mut u8, newsize: usize) -> *mut u8 {
    if p.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: p live per contract.
    let usable = unsafe { usable_size(p) };
    if newsize <= usable {
        p
    } else {
        ptr::null_mut()
    }
}

/// `mi_is_in_heap_region`: best-effort diagnostic backed by the segment map.
pub fn is_in_heap_region(p: *const u8) -> bool {
    crate::segment_map::contains(p)
}

/// `mi_collect`: drain cross-thread frees and retire empty pages of the
/// calling thread's heap.
pub fn collect(force: bool) {
    // A light thread has no heap to collect; collect the shared one rather
    // than create a heap only to sweep it.
    #[cfg(ra_shared_light_heap)]
    if init::heap_box_fast() == init::empty_heap_box_ptr() && crate::shared_light::collect(force) {
        return;
    }
    let h = my_heap();
    if h.is_null() {
        return; // heapless thread: nothing to collect
    }
    // SAFETY: own heap.
    unsafe { (*h).collect(force) };
}

/// Snapshot of the CALLING thread's heap counters (per-heap by design —
/// work-parity gates run single-threaded where these are exact).
pub fn stats() -> crate::heap::Stats {
    let h = my_heap();
    if h.is_null() {
        return crate::heap::Stats::new(); // heapless thread: zero counters
    }
    // SAFETY: own heap.
    unsafe { (*h).stats }
}

// ---------------------------------------------------------------------------
// First-class heap operations (M6, plan §5.6): each takes an explicit
// HeapBox. Heaps allocate only on their owning thread (debug-asserted, the C
// contract); frees still route anywhere via the ownership machinery.
// ---------------------------------------------------------------------------

/// Resolve a HeapBox to its inner heap, asserting the owner-thread contract.
///
/// # Safety
/// `hb` must be a live heap owned by the calling thread.
#[inline]
unsafe fn heap_of(hb: *mut init::HeapBox) -> *mut Heap {
    // SAFETY: hb live per contract.
    unsafe {
        debug_assert_eq!(
            (*hb).owner_tid,
            init::thread_id(),
            "heap used off its owning thread"
        );
        (*hb).heap.get()
    }
}

/// `mi_heap_malloc`.
///
/// # Safety
/// `hb` live and owned by the calling thread.
pub unsafe fn heap_malloc(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        let h = heap_of(hb);
        fire_deferred_if_due(h);
        (*h).malloc(size).0
    }
}

/// `mi_heap_zalloc`.
///
/// # Safety
/// As [`heap_malloc`].
pub unsafe fn heap_zalloc(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        let h = heap_of(hb);
        fire_deferred_if_due(h);
        let (p, is_zero) = (*h).malloc(size);
        if !p.is_null() {
            zero_block(p, is_zero);
        }
        p
    }
}

/// `mi_heap_malloc_aligned_at` (the general form; offset 0 = `_aligned`).
///
/// # Safety
/// As [`heap_malloc`].
pub unsafe fn heap_malloc_aligned_at(
    hb: *mut init::HeapBox,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        let h = heap_of(hb);
        fire_deferred_if_due(h);
        (*h).malloc_aligned_at(size, align, offset).0
    }
}

/// `mi_heap_zalloc_aligned_at`.
///
/// # Safety
/// As [`heap_malloc`].
pub unsafe fn heap_zalloc_aligned_at(
    hb: *mut init::HeapBox,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe {
        let h = heap_of(hb);
        fire_deferred_if_due(h);
        let (p, is_zero) = (*h).malloc_aligned_at(size, align, offset);
        if !p.is_null() {
            zero_block(p, is_zero);
        }
        p
    }
}

/// `mi_heap_realloc` (grown heap-relatively; the free of a moved block still
/// routes by ownership, so cross-heap pointers are handled).
///
/// # Safety
/// As [`heap_malloc`]; `p` as [`realloc`].
pub unsafe fn heap_realloc(hb: *mut init::HeapBox, p: *mut u8, newsize: usize) -> *mut u8 {
    if p.is_null() {
        // SAFETY: forwarded contract.
        return unsafe { heap_malloc(hb, newsize) };
    }
    // SAFETY: p live per contract.
    let usable = unsafe { usable_size(p) };
    if newsize <= usable && newsize >= usable / 2 {
        // Debug-only counter (see `stat_realloc`): the release path returns `p`
        // with no heap touch at all.
        #[cfg(debug_assertions)]
        // SAFETY: hb live.
        unsafe {
            (*heap_of(hb)).stats.realloc_in_place += 1;
        }
        return p;
    }
    // SAFETY: forwarded contracts.
    unsafe {
        let np = heap_malloc(hb, newsize);
        if np.is_null() {
            return ptr::null_mut();
        }
        core::ptr::copy_nonoverlapping(p, np, usable.min(newsize));
        free(p);
        #[cfg(debug_assertions)]
        {
            (*heap_of(hb)).stats.realloc_moved += 1;
        }
        np
    }
}

/// [`heap_malloc`] with [`malloc`]'s fast path, for a caller that can take
/// it inline (`rusty_alloc-api`'s `Heap`, and through it `Vec::new_in(&heap)`).
///
/// `heap_malloc` is a call, a check of the deferred-free hook and then
/// `Heap::malloc`: 23 instructions an allocation plus the call, where the
/// global `malloc` is a pop from the direct table in its caller. Nothing about
/// a first-class heap needs the difference. Its box is the same structure as
/// a thread's, and here it arrives in a register, so this is `malloc_impl`
/// without the thread-local read: the pop, and on a miss the same two cold
/// symbols, which do the hook's check where `malloc` does it (measured on
/// `bench/rust-globalalloc`'s `vec_heap`; `docs/opps.md`, "The `Allocator`
/// route").
///
/// A medium size goes to [`malloc_medium`]'s twin, as in `malloc`.
///
/// # Safety
/// `hb` live and owned by the calling thread.
#[inline]
pub unsafe fn heap_malloc_fast(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { heap_malloc_impl::<true>(hb, size) }
}

/// The body of [`heap_malloc_fast`]. `DRY` as in [`malloc_impl`]: false at the
/// allocation inside a moving realloc, where the miss is a real call.
///
/// # Safety
/// As [`heap_malloc_fast`].
#[inline(always)]
unsafe fn heap_malloc_impl<const DRY: bool>(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: `hb` is a live box owned by this thread (contract), so its
    // `direct` entries are live pages of that heap or the immortal empty
    // page, on which `page_pop` returns null before its first store. Raw
    // reads only, as in `malloc`: no reference to the heap is formed here.
    // The cold symbols take any live owned box: they test the heap's own
    // `deferred_due` flag and call that heap's generic path; only the shared
    // sentinel, which `hb` is not, sends them to thread initialisation.
    unsafe {
        #[cfg(debug_assertions)]
        let _ = heap_of(hb);
        if size <= SMALL_SIZE_MAX {
            let w = crate::types::wsize_from_size(size);
            let h = (*hb).heap.get();
            let p = (*h).direct[w];
            let b = crate::page::page_pop(p);
            if !b.is_null() {
                #[cfg(debug_assertions)]
                {
                    (*h).stats.allocs += 1;
                }
                return b;
            }
            if DRY {
                return malloc_dry_hb_first(hb, size, p);
            }
        }
        // As in `malloc_impl`: one call for both misses at the `!DRY` site.
        malloc_medium_hb_first(hb, size)
    }
}

/// [`heap_zalloc`] with [`zalloc`]'s fast path: see [`heap_malloc_fast`].
///
/// # Safety
/// As [`heap_malloc_fast`].
#[inline]
pub unsafe fn heap_zalloc_fast(hb: *mut init::HeapBox, size: usize) -> *mut u8 {
    // SAFETY: as `heap_malloc_impl`; a popped block is a whole block of `p`,
    // whose `block_size` is its usable extent.
    unsafe {
        #[cfg(debug_assertions)]
        let _ = heap_of(hb);
        if size <= SMALL_SIZE_MAX {
            let w = crate::types::wsize_from_size(size);
            let h = (*hb).heap.get();
            let p = (*h).direct[w];
            let b = crate::page::page_pop(p);
            if !b.is_null() {
                #[cfg(debug_assertions)]
                {
                    (*h).stats.allocs += 1;
                }
                if (*p).free_is_zero {
                    b.cast::<usize>().write(0);
                } else {
                    ptr::write_bytes(b, 0, (*p).block_size);
                }
                return b;
            }
            return zalloc_dry(hb, size, p);
        }
        zalloc_generic_from(hb, size)
    }
}

/// [`heap_realloc`] in the shape of [`realloc_live_body`], for a block the
/// caller knows is live and was allocated with a layout of at most
/// [`crate::types::NATURAL_ALIGN`].
///
/// `heap_realloc` asks `usable_size` the general way, allocates through
/// `heap_malloc` and frees through `free`: 64.5 instructions a call on a
/// growing `Vec`, where the global route's three symbols average 50. This is
/// that route with the heap named instead of read from the thread: the same
/// two size tests, the same leaf for a move of at most 64 bytes, and the same
/// three tail calls for everything else, so the in-place return and the
/// small move push nothing.
///
/// A moved block is allocated from `hb`, which is the one thing the global
/// body cannot be reused for: it allocates from the thread's own heap, and a
/// block of a destroyable heap has to stay in it.
///
/// # Safety
/// `hb` live and owned by the calling thread; `p` a live block of this
/// allocator, invalidated on a move.
#[inline(never)]
pub unsafe fn heap_realloc_fast(
    hb: *mut init::HeapBox,
    p: ptr::NonNull<u8>,
    newsize: usize,
) -> *mut u8 {
    let p = p.as_ptr();
    if !LEAF_MOVE {
        // SAFETY: forwarded contract.
        return unsafe { heap_realloc(hb, p, newsize) };
    }
    let seg = segment_of(p);
    // SAFETY: as `realloc_live_body`, with `hb`'s direct table in place of
    // the thread's: `p` is live, so `seg` and `pg` are its segment and page;
    // a plain page's `block_size` is the block's usable size; a non-null pop
    // is a fresh block of at least `newsize >= copy` bytes, distinct from `p`.
    unsafe {
        #[cfg(debug_assertions)]
        let _ = heap_of(hb);
        let pg = page_of(seg, p);
        let flags = (*pg).flags.load(Ordering::Relaxed);
        if flags & (pflags::HAS_ALIGNED | pflags::SINGLE_BLOCK | pflags::HUGE_SEGMENT) != 0 {
            return heap_realloc_flagged(hb, p, newsize);
        }
        let usable = (*pg).block_size;
        let copy = if newsize > usable {
            usable
        } else if newsize >= usable / 2 {
            stat_realloc(true);
            return p;
        } else {
            newsize
        };
        // As `realloc_live_body`: 65..=128 bytes on a leaf arm of their own.
        if copy > 64 {
            if copy > SMALL_COPY_MAX {
                return heap_realloc_move_out::<true>(hb, p, newsize, copy, pg);
            }
            return heap_realloc_leaf::<true>(hb, p, newsize, copy, pg);
        }
        heap_realloc_leaf::<false>(hb, p, newsize, copy, pg)
    }
}

/// [`realloc_leaf`] from `hb`'s direct table.
///
/// # Safety
/// As [`heap_realloc_fast`], with `pg == page_of(segment_of(p), p)` a plain
/// page and `copy <= SMALL_COPY_MAX` (more than 64 exactly when `BIG`).
#[inline(always)]
unsafe fn heap_realloc_leaf<const BIG: bool>(
    hb: *mut init::HeapBox,
    p: *mut u8,
    newsize: usize,
    copy: usize,
    pg: *mut Page,
) -> *mut u8 {
    // SAFETY: as `heap_realloc_fast`.
    unsafe {
        if newsize <= SMALL_SIZE_MAX {
            let h = (*hb).heap.get();
            let np = crate::page::page_pop((*h).direct[crate::types::wsize_from_size(newsize)]);
            if !np.is_null() {
                #[cfg(debug_assertions)]
                {
                    (*h).stats.allocs += 1;
                }
                if BIG {
                    core::ptr::copy_nonoverlapping(p, np, 64);
                    core::ptr::copy_nonoverlapping(p.add(copy - 64), np.add(copy - 64), 64);
                } else {
                    copy_small(p, np, copy);
                }
                stat_realloc(false);
                return free_moved(p, pg, np);
            }
        }
        heap_realloc_move_out::<BIG>(hb, p, newsize, copy, pg)
    }
}

/// [`heap_realloc_fast`] for a block on a flagged page (aligned, single-block,
/// huge), whose usable size is not its page's block size: the general body.
///
/// # Safety
/// As [`heap_realloc_fast`].
#[cold]
#[inline(never)]
unsafe fn heap_realloc_flagged(hb: *mut init::HeapBox, p: *mut u8, newsize: usize) -> *mut u8 {
    // SAFETY: forwarded contract.
    unsafe { heap_realloc(hb, p, newsize) }
}

/// The move [`heap_realloc_fast`] could not make as a leaf:
/// [`realloc_move_out`], allocating from `hb`.
///
/// # Safety
/// As [`heap_realloc_fast`], with `pg == page_of(segment_of(p), p)` a plain
/// page and `copy` at most both the old block's usable size and `newsize`.
#[inline(never)]
unsafe fn heap_realloc_move_out<const BIG: bool>(
    hb: *mut init::HeapBox,
    p: *mut u8,
    newsize: usize,
    copy: usize,
    pg: *mut Page,
) -> *mut u8 {
    // SAFETY: forwarded contract.
    let np = unsafe { heap_malloc_impl::<false>(hb, newsize) };
    if np.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `np` is a fresh block of at least `newsize >= copy` bytes and
    // `p` a live one of at least `copy`; they cannot overlap. `p` is then
    // freed once, through the page already resolved.
    unsafe {
        if BIG {
            core::ptr::copy_nonoverlapping(p, np, copy);
        } else {
            copy_block(p, np, copy);
        }
        free_body::<true, true>(p, segment_of(p), pg);
        stat_realloc(false);
    }
    np
}

/// `mi_heap_collect`.
///
/// # Safety
/// As [`heap_malloc`].
pub unsafe fn heap_collect(hb: *mut init::HeapBox, force: bool) {
    // SAFETY: forwarded contract.
    unsafe { (*heap_of(hb)).collect(force) };
}

/// `mi_heap_contains_block`: whether `p` lies inside memory owned by `hb`
/// (segment walk; diagnostic).
///
/// # Safety
/// `hb` live and owned by the calling thread; `p` any pointer.
pub unsafe fn heap_contains_block(hb: *mut init::HeapBox, p: *const u8) -> bool {
    if p.is_null() {
        return false;
    }
    let target = segment_of(p.cast_mut());
    // SAFETY: walking our own segment lists under the owner thread.
    unsafe {
        let h = heap_of(hb);
        let mut seg = (*h).segments;
        while !seg.is_null() {
            if seg == target {
                return true;
            }
            seg = (*seg).next;
        }
        let mut seg = (*h).huge_segments;
        while !seg.is_null() {
            if seg == target {
                return true;
            }
            seg = (*seg).next;
        }
    }
    false
}

/// `mi_heap_check_owned`: contains + block-grid validity (diagnostic).
///
/// # Safety
/// As [`heap_contains_block`].
pub unsafe fn heap_check_owned(hb: *mut init::HeapBox, p: *const u8) -> bool {
    // SAFETY: forwarded contract.
    if !unsafe { heap_contains_block(hb, p) } {
        return false;
    }
    let seg = segment_of(p.cast_mut());
    // SAFETY: contains ⇒ live segment of ours.
    unsafe {
        if (*seg).kind == SegmentKind::Huge {
            return true;
        }
        let pg = page_of(seg, p.cast_mut());
        (*pg).block_size > 0
    }
}

/// `mi_check_owned`: any-heap ownership (segment-map + registry walk-free
/// approximation: the map answers region membership).
pub fn check_owned(p: *const u8) -> bool {
    is_in_heap_region(p)
}
