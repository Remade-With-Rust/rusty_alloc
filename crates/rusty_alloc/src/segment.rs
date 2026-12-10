//! Segments: 32 MiB-aligned reservations sliced into 64 KiB slices (M3 subset
//! of upstream `segment.c`). The alignment IS the addressing scheme —
//! `ptr → segment` is a mask, `ptr → page` two shifts and a table walk.
//!
//! M3 adds SPAN RECLAMATION: freed page spans return to a per-segment
//! first-fit free list with left/right coalescing, so pages of any size class
//! can reuse the space (M2 leaked slices to their first size class forever).
//!
//! Span invariants (what makes coalescing O(1)):
//! - The carved region `[HEADER_SLICES, next_free_slice)` is partitioned into
//!   spans; every span's FIRST slot has `slice_offset == 0`, and slot
//!   `block_size > 0` ⟺ the span is a live page (0 ⟺ free span).
//! - Every span's LAST slot's `slice_offset` points back to its first slot, so
//!   the left neighbor of any span is found by one follow-back.
//! - Free spans link through `next`/`prev` into `Segment::free_spans`.
//!
//! Commit: a Normal segment on Windows or Unix commits its slices as the
//! bump cursor reaches them ([`LAZY_COMMIT`], `Segment::commit_end`); Huge
//! segments, and every segment on targets whose commit is a no-op, are
//! committed when reserved. Decommit/purge of free spans is the purge policy
//! work of M7.

use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::os;
use crate::page::Page;
use crate::prim::PrimError;
use crate::segment_map;
use crate::types::{SEGMENT_SIZE, SEGMENT_SLICE_SIZE, SLICES_PER_SEGMENT};

/// What a segment holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SegmentKind {
    /// Sliced segment holding small/medium/large pages.
    Normal = 0xA110C,
    /// Dedicated reservation for one huge block (> 16 MiB).
    Huge = 0x40BE,
}

/// Segment header — occupies slice 0 of the reservation.
pub struct Segment {
    /// Kind tag (doubles as a magic for `debug_checks`).
    pub kind: SegmentKind,
    /// Total reserved bytes (== SEGMENT_SIZE for Normal; the whole reservation
    /// for Huge — needed to free it).
    pub total_size: usize,
    /// Bump cursor: slices at/after this index have never been carved.
    pub next_free_slice: u32,
    /// Slices at/after this index are reserved only. Slices below it are
    /// committed, apart from free spans flagged `purged` and, under
    /// [`PAGE_LAZY_COMMIT`], the tail of a live page past its
    /// [`Page::lazy_end`] (which may also lie above this index: the cursor
    /// steps over such a tail). `SLICES_PER_SEGMENT` for a segment committed
    /// when it was reserved.
    pub commit_end: u32,
    /// Live pages carved from this segment.
    pub used_pages: u32,
    /// Owning thread id (`prim::thread_id`); 0 = abandoned. Gates the
    /// local-vs-remote routing in `alloc::free`.
    pub thread_id: AtomicUsize,
    /// The mapping's never-carved region is known zero (fresh OS memory).
    /// False for recycled arena chunks — bump-fresh spans then are NOT zero.
    pub mem_is_zero: bool,
    /// Any span of this segment was purged (decommitted) at some point, or a
    /// page was carved without committing all of it. The
    /// segment must be RE-COMMITTED in full before it goes back to an arena:
    /// the next tenant bump-allocates from it and would otherwise touch
    /// decommitted pages (Windows access violation — the M8 defect).
    pub purged_any: bool,
    /// A Huge segment whose tail past its block was given back when it was
    /// carved ([`huge_alloc`]): how many bytes from the segment's base are
    /// still committed. 0 = no such tail (and always 0 on a Normal segment).
    /// `restore_for_reuse` commits exactly the tail back. Committing the
    /// whole reservation instead is charged in full while the call runs,
    /// committed pages included: a freed 61 MiB block took the process's
    /// peak commit from 66 to 127 MiB.
    pub huge_trim: usize,
    /// `prim::clock_now` deadline after which this segment's purge candidates
    /// (free, unpurged spans of at least [`PURGE_MIN_SLICES`] slices) are
    /// purged; 0 = none scheduled. Set by the first candidate freed under a
    /// positive `purge_delay`, cleared when the candidates are purged
    /// ([`purge_scheduled`]).
    pub purge_expire: u64,
    /// This segment carries a PROT_NONE guard page (guarded allocation). The
    /// protection MUST be lifted before the memory is recycled through an
    /// arena, or the next tenant faults on a page it legitimately owns —
    /// the M8 P0. (OS-released memory is unmapped, so this only bites the
    /// arena path, which is exactly why "arenas off" was the one clean arm.)
    pub guarded: bool,
    /// Next segment in the owning heap's list (reused as the global
    /// abandoned-list link while abandoned).
    pub next: *mut Segment,
    /// Head of the free-span list (slots inside `pages`).
    pub free_spans: *mut Page,
    /// For each slice, the byte offset from THIS SEGMENT'S BASE to the `Page`
    /// that owns it.
    ///
    /// It is the same fact `Page::slice_offset` already carries, in the one
    /// form the free path can use in two instructions instead of five.
    /// Resolving a pointer to its page used to mean: multiply the slice index
    /// by `size_of::<Page>()` — 88, not a power of two, so a real `imul` —
    /// add it to the slot array to reach the slot, load the slot's
    /// `slice_offset`, and subtract it. Four dependent steps to reach a page
    /// whose address is a pure function of the slice index. Indexed by a
    /// `u32` array instead, the whole thing is
    /// `mov off(%seg,%idx,4); lea (%seg,%off)`.
    ///
    /// `free` runs this on every call, so those two instructions are the
    /// second-largest item in it. The table costs 2 KiB in a 32 MiB segment
    /// header that has ~20 KiB spare (0.006% of the segment) and is written
    /// only when a span is carved.
    ///
    /// It duplicates state, which is a real hazard, so `debug_validate_segment`
    /// checks the two agree on every slice of every span it walks.
    ///
    /// Since 2.4.1 the entries are the page POINTERS themselves, not `u32`
    /// offsets from the base: `mov off(%seg,%idx,4); lea (%seg,%off)` became
    /// one load, on every `free` and every other block-to-page resolution
    /// (census 4, vein 2). Twice the table (4 KiB of a 32 MiB segment's
    /// header on a 64-bit target, the same 2 KiB on a 32-bit one). The name
    /// is kept: it is still what each slice's owner is. One build keeps the
    /// offsets, for want of header room: see [`OwnerEntry`].
    pub page_off: [OwnerEntry; SLICES_PER_SEGMENT],
    /// One metadata slot per slice; a span's slot is its first slice.
    pub pages: [Page; SLICES_PER_SEGMENT],
}

/// Byte offset from a segment's base to its slot array — the base value stored
/// in [`Segment::page_off`].
pub const PAGES_OFFSET: usize = core::mem::offset_of!(Segment, pages);

/// The byte offset a slice owned by the span starting at `start` must record.
#[inline(always)]
pub const fn page_off_for(start: usize) -> usize {
    PAGES_OFFSET + start * core::mem::size_of::<Page>()
}

/// One [`Segment::page_off`] entry: the owning page's pointer, or, where the
/// header has no room for 8 bytes a slice, its `u32` byte offset from the
/// segment base (the 2.4.0 form, one `lea` dearer per resolution). The one
/// build without the room is `secure` + `blockmap`, whose page is 32 bytes
/// larger: see [`crate::page::OwnerWord`], which makes the same choice for
/// the same reason. The assertion below is what holds both to the budget.
#[cfg(not(all(feature = "secure", feature = "blockmap")))]
pub type OwnerEntry = *mut Page;
/// See the roomy definition: this build's header keeps the offsets.
#[cfg(all(feature = "secure", feature = "blockmap"))]
pub type OwnerEntry = u32;

/// The entry a slice owned by the span starting at `start` must record: that
/// span's page slot.
///
/// # Safety
/// `seg` is a live segment and `start < SLICES_PER_SEGMENT`.
#[inline(always)]
unsafe fn owner_entry(seg: *mut Segment, start: usize) -> OwnerEntry {
    #[cfg(not(all(feature = "secure", feature = "blockmap")))]
    // SAFETY: per contract, the slot lies inside the header.
    unsafe {
        seg.cast::<u8>().add(page_off_for(start)).cast::<Page>()
    }
    #[cfg(all(feature = "secure", feature = "blockmap"))]
    {
        let _ = seg;
        page_off_for(start) as u32
    }
}

/// [`owner_entry`] for a caller that holds the span's first slot: the slot
/// pointer is the entry (or, for the one build with `u32` entries, the
/// index still gives the offset).
///
/// # Safety
/// `head` is slot `start` of `seg`.
#[inline(always)]
unsafe fn head_entry(seg: *mut Segment, head: *mut Page, start: usize) -> OwnerEntry {
    #[cfg(not(all(feature = "secure", feature = "blockmap")))]
    {
        let _ = (seg, start);
        head
    }
    #[cfg(all(feature = "secure", feature = "blockmap"))]
    // SAFETY: forwarded contract.
    unsafe {
        let _ = head;
        owner_entry(seg, start)
    }
}

/// The page an owner-table entry of `seg` names.
///
/// # Safety
/// `e` was read from `seg`'s owner table.
#[inline(always)]
unsafe fn entry_page(seg: *mut Segment, e: OwnerEntry) -> *mut Page {
    #[cfg(not(all(feature = "secure", feature = "blockmap")))]
    {
        let _ = seg;
        e
    }
    #[cfg(all(feature = "secure", feature = "blockmap"))]
    // SAFETY: per contract, the offset names a slot inside the header.
    unsafe {
        seg.cast::<u8>().add(e as usize).cast::<Page>()
    }
}

const _: () = assert!(
    core::mem::size_of::<Segment>() <= SEGMENT_SLICE_SIZE,
    "segment header must fit in slice 0"
);

/// Normal segments commit their slices on demand instead of all 32 MiB when
/// reserved.
///
/// Measured on Windows before this (2.3.1, threads that each allocate 100
/// bytes and wait): commit charge 33 MiB with no extra thread, 65 with one,
/// 162 with four, 547 with sixteen, every one with a 4 MiB working set. Each
/// thread's first allocation claims a segment, and each segment charged its
/// whole 32 MiB. Linux charges `Committed_AS` the same way under
/// `overcommit_memory = 2` (`MAP_NORESERVE` is ignored there).
///
/// Only where commit is a real OS call: the fixed-region, wasm and miri prims
/// commit nothing, and a small-profile segment (64 KiB) is too small for the
/// syscalls to buy anything.
pub const LAZY_COMMIT: bool =
    cfg!(all(any(windows, unix), not(miri))) && !crate::FIXED_REGION && SEGMENT_SIZE >= 4 << 20;

/// The unit [`Page::lazy_end`] counts in, and the least a lazily committed
/// page commits: 16 KiB, a quarter of a slice. A medium page commits whole
/// slices; a small page, which is one slice, commits 16, 32 and then all 64.
pub const LAZY_UNIT: usize = SEGMENT_SLICE_SIZE / 4;

/// What a lazily carved span of `slices` slices has committed at the least:
/// a slice of a medium page, a unit of a small one.
pub const fn lazy_first(slices: usize) -> usize {
    if slices == 1 {
        LAZY_UNIT
    } else {
        SEGMENT_SLICE_SIZE
    }
}

/// A medium page commits its slices as its blocks are carved, instead of
/// all 512 KiB when its span is carved.
///
/// A page is carved for its first block and filled 4 KiB or four blocks at a
/// time, so most of a medium page's span is committed long before anything
/// is written to it, and for a size class that holds a handful of blocks it
/// never is. Measured on fast-decomp (issue 63, Windows, six threads):
/// committed and never touched inside medium pages was 23.2 MiB of the 84
/// committed on ninja and 33.5 MiB on OpenTTD
/// (`docs/plans/windows-commit-footprint.md`).
///
/// Windows only: it is where committed memory is charged whether or not it is
/// touched. Elsewhere a commit is an `mprotect` that changes no accounting
/// under the default overcommit, so the extra calls would buy nothing. Off
/// under `blockmap`, whose map lives at the END of the page's span.
pub const PAGE_LAZY_COMMIT: bool = cfg!(windows)
    && LAZY_COMMIT
    && !cfg!(feature = "blockmap")
    && crate::types::MEDIUM_PAGE_SLICES > 1;

/// The most a frontier commit extends `commit_end` past what it must: commits
/// double from the header up to this step, so the committed-but-uncarved tail
/// of a segment stays under the step.
///
/// 4 MiB where commit is not charged until touched. 256 KiB on Windows, where
/// it is: every thread's segment carried up to 4 MiB of commit nothing had
/// asked for, which on fast-decomp was 3.75 MiB of 32 on one thread and
/// 14.3 MiB of 84 on six (issue 63). The smaller step removed exactly that,
/// and costs a commit call per 256 KiB carved instead of per 4 MiB.
const COMMIT_STEP_MAX_SLICES: usize = if cfg!(windows) {
    (256 << 10) / SEGMENT_SLICE_SIZE
} else {
    (4 << 20) / SEGMENT_SLICE_SIZE
};

/// How many slices to commit at the creation of a segment for a heap that
/// already owns one, when it wants `slices` from it: a whole step.
///
/// A segment's commits double from the header, which is right for a heap's
/// FIRST segment: it may belong to a thread that allocates a hundred bytes.
/// A heap that is asking for another has just failed to find the span in
/// every segment it owns, so it has tens of megabytes carved, and its new
/// segment still crept up from 128 KiB: five more system calls to reach the
/// step it was always going to take (census 4, vein 10). The bound on
/// committed-but-uncarved memory is the one the step already states, 4 MiB;
/// it is only reached sooner.
pub fn later_segment_first(slices: usize) -> usize {
    if LAZY_COMMIT {
        slices.max(COMMIT_STEP_MAX_SLICES - HEADER_SLICES)
    } else {
        slices
    }
}

/// Slices reserved for the header.
pub const HEADER_SLICES: usize = 1;

/// Usable slices in a Normal segment.
pub const USABLE_SLICES: usize = SLICES_PER_SEGMENT - HEADER_SLICES;

// `LARGE_OBJ_SIZE_MAX` is the byte capacity of exactly this carved region —
// the routing constant and the geometry must never drift apart, or malloc
// would either send span-sized requests to dedicated huge segments (the
// segment tax, docs/plans/segment-tax.md) or ask `span_from_segments` for a
// span no segment can hold.
const _: () = assert!(crate::types::LARGE_OBJ_SIZE_MAX == USABLE_SLICES * SEGMENT_SLICE_SIZE);

/// Recover the owning segment from any pointer into it. `with_addr` keeps
/// provenance so the mask trick is miri-clean.
///
/// Two arms on one predicate. Hosted segments are `SEGMENT_SIZE`-aligned and
/// the mask recovers the base from the address. On a fixed region
/// (`crate::REGION_STRIDES`) segments stride from the region's BASE, so the
/// mask is applied to the offset from it: that is what lets a firmware's
/// region be `MAX_ALIGN_SIZE`-aligned rather than segment-aligned, and it
/// returns the gap the linker used to leave in front of the aligned static —
/// 24,148 bytes on the ESP32-S3 that measured it
/// (`docs/plans/finished/region-alignment-dissolve.md`).
#[cfg(not(all(target_arch = "wasm32", not(miri))))]
#[inline]
pub fn segment_of(p: *mut u8) -> *mut Segment {
    if crate::REGION_STRIDES {
        // COST, on the ESP32-S3 (the bench firmware's `dealloc`, which is
        // `free` inlined, objdump of the shipped image, 2026-09-09): the mask
        // is `l32r 0xffff0000; and` — two instructions — and this is
        // `l32r &REGION_BASE; l32i; sub; l32r 0xffff; and; sub`, of which the
        // page-index computation reuses the first `sub`, so the free path
        // grows from 36 to 39 instructions. The board prices that at 9-17 ns
        // per alloc/free pair (595 / 833 / 1011 / 1134 against 578 / 820 /
        // 997 / 1125 ns with `--cfg ra_aligned_region`, which is the mask),
        // for 24,144 bytes of stack returned on the firmware that asked.
        // (The esp LLVM backend materialises `0xffff` through the literal
        // pool rather than as an `extui`; that is one instruction of the
        // three and not worth a special case.)
        // `wrapping_sub`: a pointer below the base is foreign, and the answer
        // for a foreign pointer is garbage here exactly as the mask's is; the
        // `debug_checks` guard in `free` is what refuses those.
        let base = crate::prim::fixed::stride_base();
        let off = p.addr().wrapping_sub(base) & (SEGMENT_SIZE - 1);
        p.with_addr(p.addr().wrapping_sub(off)).cast()
    } else {
        // NOTE (2026-08-21): the GEP form `p.wrapping_sub(p.addr() &
        // (SEGMENT_SIZE - 1))` — proposed because `with_addr` is an integer
        // round-trip LLVM is conservative about — measured +1.00 Ir on EVERY
        // malloc and free (small 59.32 -> 60.32, batch_lifo 59.53 -> 60.53).
        // The round-trip is free here and the subtraction is not. Do not
        // retry.
        p.with_addr(p.addr() & !(SEGMENT_SIZE - 1)).cast()
    }
}

/// wasm: segments are SLICE-aligned, not SEGMENT_SIZE-aligned (F2,
/// docs/plans/segment-tax.md), so the mask cannot recover the base — the
/// slice-granular table in `segment_map` does. One load; this platform's
/// free path is plain Rust (the x86 asm fast path is cfg'd out) and
/// single-threaded, so the table lookup is the whole cost of dissolving the
/// alignment constraint that made every ragged reservation strand its tail.
#[cfg(all(target_arch = "wasm32", not(miri)))]
#[inline]
pub fn segment_of(p: *mut u8) -> *mut Segment {
    let base = crate::segment_map::base_of(p.addr());
    debug_assert!(
        base != 0,
        "segment_of: unmapped wasm address {:#x}",
        p.addr()
    );
    p.with_addr(base).cast()
}

/// Reserve backing memory for a segment of `want` bytes.
///
/// Native: an eagerly committed, SEGMENT_SIZE-aligned OS block, exactly as
/// always (on a fixed region, aligned on the region's own segment strides —
/// `crate::REGION_STRIDES`). wasm: the slice pool first — recycled memory at 64 KiB
/// granularity — then a fresh slice-aligned reservation sized to the SLICE
/// round of `want`, not the chunk round. This is where the segment tax
/// dies: a 33 MiB huge block reserves 33.06 MiB instead of 64 MiB, and on
/// free every slice of it becomes serviceable again.
///
/// `commit = false` reserves without committing (native only; wasm memory is
/// always committed).
fn reserve_backing(want: usize, commit: bool) -> Result<(*mut u8, usize, bool), PrimError> {
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    {
        let _ = commit;
        let size = os::page_align_up(want); // wasm page == slice == 64 KiB
        debug_assert!(size.is_multiple_of(SEGMENT_SLICE_SIZE));
        if let Some(addr) = crate::slice_pool::alloc_run(size / SEGMENT_SLICE_SIZE) {
            // Provenance: pool addresses were exposed when their blocks were
            // freed (`expose_provenance` at the free sites).
            return Ok((core::ptr::with_exposed_provenance_mut(addr), size, false));
        }
        let b = os::alloc_aligned(size, SEGMENT_SLICE_SIZE, true, false)?;
        Ok((b.ptr, b.size, b.is_zero))
    }
    #[cfg(not(all(target_arch = "wasm32", not(miri))))]
    {
        let b = os::alloc_aligned(want, SEGMENT_SIZE, commit, false)?;
        Ok((b.ptr, b.size, b.is_zero))
    }
}

/// Resolve a block pointer to its page slot (follows `slice_offset` back to
/// the span start).
///
/// # Safety
/// `p` must point into a live segment owned by this allocator.
#[inline]
pub unsafe fn page_of(seg: *mut Segment, p: *mut u8) -> *mut Page {
    // NOTE (2026-08-21): deriving this as `p.addr() & (SEGMENT_SIZE - 1)` —
    // the same value without the subtraction, since `seg` is `p` masked —
    // measured FLAT. LLVM already sees through the mask here.
    let idx = (p.addr() - seg.addr()) / SEGMENT_SLICE_SIZE;
    debug_assert!(
        idx < SLICES_PER_SEGMENT,
        "page_of: slice index out of range"
    );
    // SAFETY: `p` lies inside this 32 MiB segment (caller contract), so
    // `idx < SLICES_PER_SEGMENT` BY CONSTRUCTION — the offset cannot exceed
    // SEGMENT_SIZE and the divisor is SEGMENT_SLICE_SIZE. Indexing the array
    // with `[idx]` instead makes LLVM emit a bounds check it cannot discharge
    // (the bound is a property of the caller's contract, not of the
    // arithmetic), and this is the hottest function in the allocator: two
    // resolutions per free. `add` on the base pointer keeps the same
    // provenance and the same address, with the check kept under
    // `debug_checks`.
    unsafe {
        // ONE scale-4 load and an add. The table records, per slice, the byte
        // offset from this segment's base to the page that owns it, so the
        // slot address, the `imul` by `size_of::<Page>()` and the
        // `slice_offset` follow-back all disappear — see `Segment::page_off`.
        let tab: *const OwnerEntry = (&raw const (*seg).page_off).cast();
        let pg = entry_page(seg, *tab.add(idx));
        // The table is the only record of this (see `span_mark`), so the
        // check that is left is on its own shape: an entry names a span
        // START, a slot whose own slice names it too. Free in release.
        debug_assert!(
            {
                let base: *mut Page = (&raw mut (*seg).pages).cast();
                let head = (pg.addr().wrapping_sub(base.addr())) / core::mem::size_of::<Page>();
                head <= idx && entry_page(seg, *tab.add(head)) == pg
            },
            "page_of: the owner table names a slot that is not a span start"
        );
        pg
    }
}

/// The page slot that owns slice `idx`: its span's first slot.
///
/// # Safety
/// `seg` is a live segment and `idx` a carved slice of it.
#[inline(always)]
pub unsafe fn slice_owner(seg: *mut Segment, idx: usize) -> *mut Page {
    // SAFETY: per contract, the entry lies inside the header.
    unsafe {
        let tab: *const OwnerEntry = (&raw const (*seg).page_off).cast();
        entry_page(seg, *tab.add(idx))
    }
}

/// Payload start of the page whose slot index is `idx`.
///
/// # Safety
/// `idx` must be a span-start slice of a live segment.
#[inline]
pub unsafe fn page_area(seg: *mut Segment, idx: usize) -> *mut u8 {
    // SAFETY: stays within the segment reservation by the idx contract.
    unsafe { seg.cast::<u8>().add(idx * SEGMENT_SLICE_SIZE) }
}

/// Slot index of a page within its segment.
///
/// # Safety
/// `page` must be a slot inside `seg`'s table.
#[inline]
pub unsafe fn page_index(seg: *mut Segment, page: *mut Page) -> usize {
    // From the SLOT pointer this is `(page - base) / size_of::<Page>()`, and
    // `size_of::<Page>()` is 88 — `8 * 11`, not a power of two — so LLVM emits
    // `movabs $0x2e8ba2e8ba2e8ba3; mul; shr`, a 3-instruction magic multiply
    // with a 10-byte immediate. That is `docs/opps.md` #1, and it appeared at
    // all five call sites.
    //
    // `Page::area` is `seg + idx * SEGMENT_SLICE_SIZE` (written by `span_mark`
    // for every carved span, free or allocated, and by `huge_alloc` for its
    // one slot), and SEGMENT_SLICE_SIZE **is** a power of two. Recovering the
    // index through the payload pointer is therefore a shift.
    //
    // SAFETY: both point into the same header per the contract.
    unsafe {
        let idx = ((*page).area.addr() - seg.addr()) / SEGMENT_SLICE_SIZE;
        // (A Huge segment keeps `page_off` alone: its interior slots' offsets
        // are not written, see `huge_alloc`.)
        debug_assert!(
            (*seg).kind == SegmentKind::Huge || {
                let base: *mut Page = (&raw mut (*seg).pages).cast();
                idx == (page.addr() - base.addr()) / core::mem::size_of::<Page>()
            },
            "page_index: Page::area disagrees with the slot-pointer form"
        );
        idx
    }
}

/// Spin until no page of `seg` has a remote free IN FLIGHT.
///
/// **This closes a use-after-free.** `remote_free` claims `XFLAG_FREEING`
/// BEFORE pushing a block onto the owner's delayed list and holds it until it
/// restores `XFLAG_DELAYED` afterwards. The owner, draining that very push,
/// can free the block, retire the page, empty the segment and release it to an
/// arena — where the next tenant `memset`s the whole header, including the
/// `xthread_free` atomic the remote is about to CAS. Miri caught exactly that:
/// an atomic store in `remote_free` racing `huge_alloc`'s header scrub.
///
/// The window is bounded, which is why a barrier suffices rather than an epoch
/// scheme: before the remote sets FREEING it has not pushed yet, so the owner
/// cannot have drained it, so `used > 0` and no retire is possible. Every
/// dangerous instant therefore has FREEING observably set.
///
/// Cost is a 512-slot scan, paid only when a segment is actually released.
///
/// # Safety
/// `seg` must be a live segment header.
unsafe fn wait_no_remote_in_flight(seg: *mut Segment) {
    use crate::page::{XFLAG_FREEING, XMASK};
    // SAFETY: the page table is inside the live header; atomics only.
    unsafe {
        let base: *mut Page = (&raw mut (*seg).pages).cast();
        // Only the CARVED region can hold a page with a remote free in flight.
        // Slots at/after `next_free_slice` were never carved, so their
        // `xthread_free` is still 0 (`& XMASK == XFLAG_NORMAL`, never
        // `XFLAG_FREEING`) — scanning them is guaranteed-idle work. Bounding to
        // `[HEADER_SLICES, next_free_slice)` turns a fixed 512-slot sweep into
        // one proportional to how much of the segment was ever used: a segment
        // that carved 10 slices scans 10, not 512. (A Huge segment sets
        // `next_free_slice = SLICES_PER_SEGMENT`, so it is unaffected — correct,
        // since its one page occupies the whole reservation.)
        //
        // A Huge segment's one page is slot 1, so slot 1 is the only one
        // scanned there. Its other slots are never read by anything but this
        // scan (every slice resolves to slot 1 through `page_off`), and a
        // recycled chunk no longer scrubs them (`scrub_recycled`): sweeping
        // them read stale bytes, and cost 511 atomic loads per huge free.
        let end = if (*seg).kind == SegmentKind::Huge {
            HEADER_SLICES + 1
        } else {
            (*seg).next_free_slice as usize
        };
        for i in HEADER_SLICES..end {
            let pg = base.add(i);
            while (*pg)
                .xthread_free
                .load(core::sync::atomic::Ordering::Acquire)
                & XMASK
                == XFLAG_FREEING
            {
                core::hint::spin_loop();
            }
        }
    }
}

/// Scrub what the next tenant of a RECYCLED chunk could read before it writes
/// it: the owner table (so an uncarved slice resolves exactly as on fresh
/// memory) and the first `slots` page slots. The rest of `pages` is left as
/// it was.
///
/// This used to zero the whole `Segment`, 512 slots of 88 bytes: 45 KB
/// written, and its pages first-touched, on every thread's first segment and
/// every huge allocation once the arena had warmed up. That was 47 k of the
/// 53.5 k instructions of a 64 MiB malloc/free pair and almost all of what a
/// thread's life cost over glibc (`docs/opps.md`, vein census 2026-10-07). A
/// Normal segment's slots are zeroed instead as the bump cursor first carves
/// them; a Huge segment reads only slots 0 and 1.
///
/// # Safety
/// `seg` is the base of a mapping at least `size_of::<Segment>()` long that
/// no one else is using.
///
/// `owner_table` is false for a Huge segment, which overwrites every entry of
/// the owner table but the first a few lines later: zeroing it first was a
/// 2 KB memset that bought nothing.
unsafe fn scrub_recycled(seg: *mut Segment, slots: usize, owner_table: bool) {
    // SAFETY: per contract, both ranges lie inside the header.
    unsafe {
        let tab = (&raw mut (*seg).page_off).cast::<OwnerEntry>();
        // Through `fill_owner`, not `write_bytes` (census 4, vein 2). At the
        // default geometry the table is 4 KiB, which `memset` clears with
        // `rep stosb`: 4,115 instructions per recycled segment (callgrind
        // counts each repetition), and a short-lived thread's first
        // allocation claims one. On the short-lived-threads workload that
        // was 819,000 of 3.75M instructions; it had been half that until the
        // entries became pointers. The paired fill clears the same bytes in
        // about 450.
        //
        // The whole table still, deliberately: entries past what the last
        // tenant carved are zero already, but nothing here can prove what
        // the last tenant was (a huge block's payload, a caller's own
        // memory), and a stale entry is what turns a dangling `free` from a
        // fault into a write through a live page.
        //
        // `black_box` on the value is what keeps it a fill. Given a constant
        // zero, LLVM recognises the loop and calls `memset` again: measured,
        // 4,115 Ir before and after.
        let zero: OwnerEntry = core::mem::zeroed();
        if owner_table {
            fill_owner(tab, SLICES_PER_SEGMENT, core::hint::black_box(zero));
        } else {
            *tab = zero;
        }
        core::ptr::write_bytes((&raw mut (*seg).pages).cast::<Page>(), 0, slots);
    }
}

/// Reserve a Normal segment — from an arena when one qualifies (respecting a
/// heap's `arena_id` restriction), else fresh OS memory — and register it in
/// the segment map. Under [`LAZY_COMMIT`] only the header is committed here.
pub fn segment_alloc(arena_id: i32) -> Result<*mut Segment, PrimError> {
    segment_alloc_for(arena_id, 0)
}

/// [`segment_alloc`] for a caller about to carve `first` slices from the new
/// segment: the header and those slices are committed in ONE call.
///
/// A segment is only ever created because a span is wanted from it, so the
/// header's commit was always followed, a few instructions later, by a
/// second commit of the very next slices (`commit_frontier` from
/// `span_alloc`): two system calls on adjacent ranges at every segment's
/// birth, which is every process's start and every thread's first
/// allocation (census 4, vein 10; the pair is visible in a syscall trace as
/// `mprotect(seg, 64K)` then `mprotect(seg + 64K, 64K)`). Nothing more is
/// committed than those two calls committed between them.
///
/// If the OS refuses the larger range the header alone is tried, and the
/// span's own commit then fails or succeeds as it did before.
pub fn segment_alloc_for(arena_id: i32, first: usize) -> Result<*mut Segment, PrimError> {
    let mut init = (HEADER_SLICES + first).min(SLICES_PER_SEGMENT);
    let claim = if LAZY_COMMIT {
        crate::arena::chunk_claim_part(arena_id)
    } else {
        crate::arena::chunk_alloc(arena_id).map(|(p, zero)| (p, zero, SEGMENT_SIZE))
    };
    // `had`: whole slices already committed from the base. A chunk that held
    // a segment comes back with the prefix its tenant committed
    // (`segment_free`), and a thread that takes it over commits none of that
    // again: the short-lived-threads probe made three `mprotect` calls a
    // thread to commit memory the previous thread had left committed.
    let (ptr_, size, mem_zero, had) = match claim {
        Some((p, zero, got)) => (p, SEGMENT_SIZE, zero, got / SEGMENT_SLICE_SIZE),
        None => {
            if arena_id >= 0 {
                return Err(0); // exclusive-arena heap and its arena is full
            }
            let (p, sz, zero) = reserve_backing(SEGMENT_SIZE, !LAZY_COMMIT)?;
            (
                p,
                sz,
                zero,
                if LAZY_COMMIT { 0 } else { SLICES_PER_SEGMENT },
            )
        }
    };
    let committed = had == SLICES_PER_SEGMENT;
    if had >= init {
        init = had;
    } else {
        // The header is written next, so it is committed first. On refusal
        // the memory goes back untouched: its chunk keeps a clear
        // `committed` bit, a fresh reservation is released whole.
        // SAFETY: `ptr_` is the base of a reservation of `SEGMENT_SIZE`
        // bytes this call owns; both ranges lie inside it.
        let mut ok = unsafe { os::commit(ptr_, init * SEGMENT_SLICE_SIZE) }.is_ok();
        if !ok && init > HEADER_SLICES {
            init = HEADER_SLICES;
            // SAFETY: as above.
            ok = unsafe { os::commit(ptr_, init * SEGMENT_SLICE_SIZE) }.is_ok();
        }
        if !ok {
            crate::stats::commit_failed();
            if !crate::arena::chunk_free_marked(ptr_, false) {
                let block = os::OsBlock {
                    ptr: ptr_,
                    size,
                    is_large: false,
                    is_zero: false,
                };
                // SAFETY: the reservation obtained above, never published.
                let _ = unsafe { os::free(block) };
            }
            return Err(0);
        }
    }
    let seg: *mut Segment = ptr_.cast();
    // SAFETY: 32 MiB mapping (fresh or recycled arena chunk); header written
    // in full. A recycled chunk's stale bytes are all overwritten here and
    // page slots are re-initialized by span_mark on every carve.
    unsafe {
        // Recycled chunks carry stale page slots. Only the owner table and the
        // header slot are scrubbed here; each later slot is zeroed when the
        // bump cursor first carves it (`span_alloc`). Every scalar field is
        // assigned below.
        if !mem_zero {
            scrub_recycled(seg, HEADER_SLICES, true);
        }
        (*seg).kind = SegmentKind::Normal;
        (*seg).total_size = size;
        (*seg).next_free_slice = HEADER_SLICES as u32;
        (*seg).commit_end = if committed { SLICES_PER_SEGMENT } else { init } as u32;
        (*seg).used_pages = 0;
        (*seg).thread_id = AtomicUsize::new(crate::init::thread_id());
        (*seg).mem_is_zero = mem_zero;
        (*seg).purged_any = false;
        (*seg).huge_trim = 0;
        (*seg).purge_expire = 0;
        (*seg).guarded = false;
        (*seg).next = ptr::null_mut();
        (*seg).free_spans = ptr::null_mut();
    }
    segment_map::register(seg);
    Ok(seg)
}

/// Make a dead segment's memory fit for a next tenant: lift guard-page
/// protection and re-commit purged spans (see `purged_any` / `guarded`).
/// Recycled memory is handed out as-is, so skipping this re-tenants an
/// inaccessible page (the M8 P0). Returns whether the memory is usable; when
/// the OS refuses either step (Windows refuses `MEM_COMMIT` once the system's
/// commit is exhausted), the caller must not recycle the segment, and the
/// failure is counted in [`crate::stats::commit_failures`].
///
/// # Safety
/// `seg` must be a live segment with no live blocks or references into it.
unsafe fn restore_for_reuse(seg: *mut Segment) -> bool {
    // SAFETY: per contract; the range lies inside the segment's reservation.
    unsafe {
        if !((*seg).purged_any || (*seg).guarded) {
            return true;
        }
        let base = seg.cast::<u8>().add(HEADER_SLICES * SEGMENT_SLICE_SIZE);
        let bytes = (*seg).total_size - HEADER_SLICES * SEGMENT_SLICE_SIZE;
        // What is not committed: all of it after a purge, or only the tail
        // a huge block never had (`Segment::huge_trim`).
        let trim = (*seg).huge_trim;
        let (cbase, cbytes) = if trim != 0 {
            (seg.cast::<u8>().add(trim), (*seg).total_size - trim)
        } else {
            (base, bytes)
        };
        // Commit BEFORE lifting the guard. A purged guarded segment (purging
        // on, `huge_free`) has its guard page decommitted with the rest, and
        // Windows' `VirtualProtect` refuses decommitted pages, so the old
        // order failed on every such free and retired the chunk in place
        // (`recommit_tests::a_freed_guarded_object_recycles_its_chunk_with_purging_on`).
        // Once all of it is committed the protect succeeds either way.
        //
        // And only a GUARDED segment needs it. The guard page
        // (`Heap::alloc_guarded`) is the one place a segment's protection is
        // ever lowered, and it sets `guarded`; a commit leaves its range
        // read-write on every backend. An unguarded segment got here because
        // it was purged, and on Windows that is nearly every arena huge free
        // (the lazy-commit tail trim sets `purged_any`): one `VirtualProtect`
        // per free that changed nothing (`bench/os-census.sh`, huge 40 MiB:
        // protect=50 -> 0).
        if os::commit(cbase, cbytes).is_err()
            || ((*seg).guarded && os::protect(base, bytes, false).is_err())
        {
            crate::stats::commit_failed();
            return false;
        }
        (*seg).purged_any = false;
        (*seg).huge_trim = 0;
        (*seg).guarded = false;
        true
    }
}

/// Release an empty Normal segment (caller has unlinked it from the heap):
/// back to its arena when it came from one, else to the OS.
///
/// # Safety
/// `seg` must be a live Normal segment with `used_pages == 0` and no live
/// blocks or references into it.
pub unsafe fn segment_free(seg: *mut Segment) -> Result<(), PrimError> {
    // SAFETY: seg is live per the contract; this only reads atomics.
    unsafe { wait_no_remote_in_flight(seg) };
    segment_map::unregister(seg);
    // Under a positive `purge_delay` the chunk goes back resident and marked
    // pending, so the arena purges it once it has stayed free for the delay
    // and a segment claimed again inside the window refaults nothing. Under
    // `0` its spans were purged as they were freed; under `< 0` nothing is.
    let pending = crate::OS_PAGES && crate::options::get(15) > 0;
    if LAZY_COMMIT {
        // Nothing to restore: guard pages live only in Huge segments, and
        // purged or never-committed slices are recorded on the chunk instead
        // of committed back, so the next tenant commits only what it carves.
        // SAFETY: seg is live per the contract; reading its header.
        // A segment with no hole below `commit_end` hands its chunk back
        // with that prefix recorded; one with a purged span or a short page
        // in it, as uncommitted (its holes are not tracked on the chunk).
        // SAFETY: seg is live per the contract; reading its header.
        let (end, clean) = unsafe {
            debug_assert!(!(*seg).guarded, "guard page in a Normal segment");
            ((*seg).commit_end as usize, !(*seg).purged_any)
        };
        let released = if clean && end == SLICES_PER_SEGMENT {
            crate::arena::chunk_release(seg.cast(), 1, Some(true), pending)
        } else if clean {
            crate::arena::chunk_release_part(seg.cast(), end * SEGMENT_SLICE_SIZE, pending)
        } else {
            crate::arena::chunk_release(seg.cast(), 1, Some(false), pending)
        };
        if released {
            return Ok(());
        }
    }
    // SAFETY: seg is live and empty per the contract.
    let usable = LAZY_COMMIT || unsafe { restore_for_reuse(seg) };
    if !usable {
        // The memory could not be made accessible and committed again, so it
        // must not be re-tenanted. Outside an arena, releasing it to the OS
        // (below) needs neither; inside one, it cannot be released alone, so
        // it stays marked used for the life of the process.
        if crate::arena::owns(seg.cast()) {
            return Ok(());
        }
    } else if crate::arena::chunk_release(seg.cast(), 1, None, pending) {
        return Ok(());
    }
    // wasm: the slice pool is the free list (F2) — `expose_provenance` so a
    // later `reserve_backing` may reconstruct a pointer to this range.
    #[cfg(all(target_arch = "wasm32", not(miri)))]
    // SAFETY: seg is live per the contract; reading total_size.
    unsafe {
        if usable
            && crate::slice_pool::free_range(
                seg.cast::<u8>().expose_provenance(),
                (*seg).total_size,
            )
        {
            return Ok(());
        }
    }
    // SAFETY: per contract; reconstruct the OsBlock we allocated with.
    unsafe {
        let block = os::OsBlock {
            ptr: seg.cast(),
            size: (*seg).total_size,
            is_large: false,
            is_zero: false,
        };
        os::free(block)
    }
}

/// Store `owner` into `n >= 1` consecutive owner-table entries.
///
/// # Safety
/// `[ent, ent + n)` are entries of one segment's owner table, owned by the
/// caller.
#[cfg(not(all(
    target_arch = "x86_64",
    not(all(feature = "secure", feature = "blockmap")),
    not(miri)
)))]
#[inline(always)]
unsafe fn fill_owner(ent: *mut OwnerEntry, n: usize, owner: OwnerEntry) {
    // SAFETY: per contract.
    unsafe {
        let mut e = ent;
        let mut j = 0;
        while j < n {
            *e = owner;
            e = e.add(1);
            j += 1;
        }
    }
}

/// [`fill_owner`] on x86-64 with pointer entries: TWO entries a store, and
/// no loop for the count's low bits.
///
/// Every entry gets the same value, so a store may overlap one already
/// made. A run of eight or more is filled eight entries a pass (four
/// 16-byte stores), and whatever is left over is covered by one more block
/// of eight that ENDS at the run's end; shorter runs are two or four stores
/// placed the same way, from both ends. 7 instructions per 8 entries, where
/// the scalar loop LLVM kept for this (it does not vectorise it, with or
/// without `slice::fill`: that form measured lua +2,072, sqlite +215) is one
/// store and a share of the loop per entry.
///
/// The pair is loaded from two real entries, not built from an integer, so
/// the pointers the table hands back keep their provenance.
///
/// # Safety
/// As the scalar definition.
#[cfg(all(
    target_arch = "x86_64",
    not(all(feature = "secure", feature = "blockmap")),
    not(miri)
))]
#[inline(always)]
unsafe fn fill_owner(ent: *mut OwnerEntry, n: usize, owner: OwnerEntry) {
    use core::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_storeu_si128};
    debug_assert!(n >= 1);
    // SAFETY: per contract, every store below lies inside `[ent, ent + n)`:
    // each branch is taken only when `n` covers the widest store it makes.
    // SSE2 is part of the x86-64 baseline.
    unsafe {
        if n < 2 {
            *ent = owner;
            return;
        }
        let pair = [owner, owner];
        let v = _mm_loadu_si128(pair.as_ptr().cast::<__m128i>());
        let end = ent.add(n);
        if n < 4 {
            _mm_storeu_si128(ent.cast(), v);
            _mm_storeu_si128(end.sub(2).cast(), v);
            return;
        }
        if n < 8 {
            _mm_storeu_si128(ent.cast(), v);
            _mm_storeu_si128(ent.add(2).cast(), v);
            _mm_storeu_si128(end.sub(4).cast(), v);
            _mm_storeu_si128(end.sub(2).cast(), v);
            return;
        }
        let last = end.sub(8);
        let mut p = ent;
        while p < last {
            _mm_storeu_si128(p.cast(), v);
            _mm_storeu_si128(p.add(2).cast(), v);
            _mm_storeu_si128(p.add(4).cast(), v);
            _mm_storeu_si128(p.add(6).cast(), v);
            p = p.add(8);
        }
        _mm_storeu_si128(last.cast(), v);
        _mm_storeu_si128(last.add(2).cast(), v);
        _mm_storeu_si128(last.add(4).cast(), v);
        _mm_storeu_si128(last.add(6).cast(), v);
    }
}

/// Write the span markers for a span at `idx` of `len` slices: its length
/// and payload in the first slot, and every slice's owner-table entry
/// pointing at that slot.
///
/// **One record, not two** (census 4, vein 9). Until 2.4.1 each interior
/// slot also carried `slice_offset`, the distance back to the first slot:
/// the same fact, 96 bytes apart, written beside every table entry. Its
/// release readers were two, both cold (the coalesce-left in `span_free`,
/// one resume in `adopt_segment`), and both read the table now. The loop
/// below was a table store and a strided `u16` store with its own counter,
/// 4.7 instructions a slice, and it is the bulk of `span_free` wherever free
/// spans grow long: lua, 241,627 of that function's 311,993 Ir. As a plain
/// fill LLVM writes two entries a store.
///
/// What is NOT dropped is the marking of every slice of a FREE span, which
/// was assessed and declined in 2026-08 for the validator's sake and stays
/// declined for a second reason: it is what makes a dangling `free` into
/// freed memory resolve to a dead slot and abort. Marked only at its ends,
/// a free span's interior entries would keep naming whichever slot owned
/// them last, and that slot can be a LIVE page again.
///
/// Interior slices below `from` are NOT rewritten: the caller knows they
/// already point back to `idx` in both representations. That holds for every
/// slice of every span in a normal segment (this is their only writer, and
/// `debug_validate_segment` checks it), so a span taken from the FRONT of a
/// free span, or a freed span that did not merge into its left neighbour,
/// starts where its interiors already point. Rewriting them was the largest
/// loop in both `span_alloc` and `span_free`, and it stored values that were
/// already there: 31 of 31 interior slices, twice, per 2 MiB allocate-and-free
/// (opscan `huge`, callgrind per instruction). `from == 1` marks everything.
///
/// # Safety
/// `[idx, idx+len)` must lie in the carved region of `seg` under the heap lock;
/// `from >= 1`, and slices `idx+1 .. idx+min(from, len)` must already point
/// back to `idx`.
unsafe fn span_mark(seg: *mut Segment, head: *mut Page, idx: usize, len: usize, from: usize) {
    debug_assert!(from >= 1, "span_mark: slot 0 is the head, not an interior");
    // SAFETY: caller contract keeps every index in bounds.
    unsafe {
        // `head` is `pages[idx]`, handed in because every caller already
        // holds it. Indexing again was a multiply by `size_of::<Page>()`
        // (96, not a power of two) and a bounds check, at each of the three
        // uses below and again in each caller afterwards (census 4, vein 9).
        debug_assert_eq!(
            head,
            (&raw mut (*seg).pages).cast::<Page>().add(idx),
            "span_mark: `head` is not slot `idx`"
        );
        (*head).slice_count = len as u16;
        // Cache the payload start now, while `idx` is an integer — a shift, no
        // division. The refill path then reads `(*p).area` instead of
        // recovering it with `page_index` (see `Page::area`).
        (*head).area = seg.cast::<u8>().add(idx * SEGMENT_SLICE_SIZE);
        // Interior slices, walked with RUNNING values rather than recomputed
        // indices. `(*seg).pages[idx + j]` costs a multiply by `size_of::<Page>()`
        // — which is 88, not a power of two — and `j * slot_stride()` costs a
        // second; both become adds when the loop carries the slot pointer and
        // the byte offset it is about to store. Every span carved and every
        // span released walks this loop, and a workload that churns spans
        // walks it constantly.
        // Every slice of this span resolves to the span's own slot, so the
        // table entry is one constant written across the run.
        //
        // And with pointer entries that constant is `head` itself, which
        // the caller handed in: `owner_entry` rebuilt the same address from
        // the index, a multiply by `size_of::<Page>()` and an add, at every
        // span carved and every span freed (census 4, vein 2).
        let owner = head_entry(seg, head, idx);
        let tab: *mut OwnerEntry = (&raw mut (*seg).page_off).cast();
        *tab.wrapping_add(idx) = owner;
        // NOTE (2026-09-24, REFUTED): splitting the owner-table stores into
        // their own `slice::fill` pass, away from the stride-88 `slice_offset`
        // stores, made both loops cheaper (151 -> 92 + 43 instructions for a
        // 32-slice span) and the function DEARER: each loop brings its own
        // unroll setup and scalar remainder. Opscan `huge` +28.00, perl +340,
        // lua -8,327, sqlite -862 allocator Ir — a sign flip by span length,
        // not a win. Same verdict as the fill `huge_alloc` measured flat.
        if from < len {
            fill_owner(tab.add(idx + from), len - from, owner);
        }
    }
}

// ASSESSED AND DECLINED 2026-08-21 — `span_mark_free` writing only the span's
// FIRST and LAST slot instead of every interior one.
//
// The reasoning holds: interior `slice_offset`s are read by exactly one
// function, `page_of`, which is only ever called on a pointer to a LIVE block,
// and coalescing follows back only from a neighbour's LAST slot. Free spans
// get long once they coalesce — ~16 interior slices per call on `sh8bench` —
// so this was the largest line in both `span_alloc` and `span_free`.
//
// It was not landed. `debug_validate_segment` asserts the STRONGER invariant —
// every span, free or live, has every interior slice pointing back — and that
// walk is the net which caught the M8 parallel-gate race that `adopt_segment`
// documents. Landing this meant weakening a validated layout invariant of an
// allocator to buy ~20M Ir on a benchmark whose own noise floor is ~100M: a
// change we could not measure where it matters, paid for in the one property
// this code most needs to keep. If it is ever wanted, it needs the invariant
// re-specified deliberately — free spans validated on bounds, live spans on
// interiors — not weakened as a side effect of an optimisation.

/// Mark `[idx, idx+len)` as a FREE span and push it on the free list.
///
/// # Safety
/// As [`span_mark`]; the span must not be in the free list already.
unsafe fn span_mark_free(seg: *mut Segment, slot: *mut Page, idx: usize, len: usize, from: usize) {
    // SAFETY: caller contract.
    unsafe {
        span_mark(seg, slot, idx, len, from);
        (*slot).block_size = 0; // free marker
        (*slot).prev = ptr::null_mut();
        (*slot).next = (*seg).free_spans;
        if !(*seg).free_spans.is_null() {
            (*(*seg).free_spans).prev = slot;
        }
        (*seg).free_spans = slot;
    }
}

/// Unlink a free span from the free list.
///
/// # Safety
/// `span` must be a free-span start slot currently linked in `seg`'s list.
unsafe fn span_list_remove(seg: *mut Segment, span: *mut Page) {
    // SAFETY: caller contract.
    unsafe {
        if (*span).prev.is_null() {
            (*seg).free_spans = (*span).next;
        } else {
            (*(*span).prev).next = (*span).next;
        }
        if !(*span).next.is_null() {
            (*(*span).next).prev = (*span).prev;
        }
        (*span).next = ptr::null_mut();
        (*span).prev = ptr::null_mut();
    }
}

/// `debug_checks`: verify the carved region is exactly TILED by spans, every
/// span start is marked, and the free-span list is consistent. Layout
/// corruption shows up here instead of as a wild pointer later.
///
/// # Safety
/// `seg` must be a live segment the caller is already operating on.
pub unsafe fn debug_validate_segment(seg: *mut Segment, where_: &str) {
    #[cfg(feature = "debug_checks")]
    {
        // SAFETY: caller is operating on this live segment already.
        unsafe {
            let end = (*seg).next_free_slice as usize;
            let mut idx = HEADER_SLICES;
            let mut spans = 0usize;
            while idx < end {
                let slot: *mut Page = &raw mut (*seg).pages[idx];
                assert_eq!(
                    slice_owner(seg, idx),
                    slot,
                    "{where_}: slice {idx} is not a span start (layout not tiled)"
                );
                let len = (*slot).slice_count as usize;
                assert!(
                    len > 0 && idx + len <= end,
                    "{where_}: slice {idx} has bad slice_count {len} (end {end})"
                );
                // Interior slices must point back to this start.
                for j in 1..len {
                    assert_eq!(
                        slice_owner(seg, idx + j),
                        slot,
                        "{where_}: slice {} lost its back-pointer",
                        idx + j
                    );
                }
                spans += 1;
                assert!(
                    spans <= SLICES_PER_SEGMENT,
                    "{where_}: span walk did not terminate"
                );
                idx += len;
            }
            assert_eq!(idx, end, "{where_}: spans do not tile the carved region");
            // Free-span list: every node is a free span start inside the region.
            let mut s = (*seg).free_spans;
            let mut n = 0usize;
            while !s.is_null() {
                let i = page_index(seg, s);
                assert!(
                    i >= HEADER_SLICES && i < end,
                    "{where_}: free span {i} out of region"
                );
                assert_eq!(
                    slice_owner(seg, i),
                    s,
                    "{where_}: free span {i} not a start"
                );
                assert_eq!((*s).block_size, 0, "{where_}: free span {i} marked live");
                n += 1;
                assert!(
                    n <= SLICES_PER_SEGMENT,
                    "{where_}: free-span list is cyclic"
                );
                s = (*s).next;
            }
        }
    }
    #[cfg(not(feature = "debug_checks"))]
    {
        let _ = (seg, where_);
    }
}

/// Allocate a span of `slices` from the segment: first-fit over reclaimed
/// spans, else bump. Returns (span-start slot, span-is-fresh-zero) or null.
///
/// # Safety
/// `seg` must be a live Normal segment under the heap lock.
pub unsafe fn span_alloc(seg: *mut Segment, slices: usize) -> (*mut Page, bool) {
    // SAFETY: forwarded contract.
    unsafe { span_alloc_impl(seg, slices, 0) }
}

/// [`span_alloc`] for a page that commits as it fills
/// ([`PAGE_LAZY_COMMIT`]): only the span's first slice (of a small page, its
/// first [`LAZY_UNIT`]) is sure to be committed on return, and
/// [`Page::lazy_end`] says how much is. The caller
/// commits further with [`page_commit_to`] before writing past them.
///
/// # Safety
/// As [`span_alloc`].
pub unsafe fn span_alloc_lazy(seg: *mut Segment, slices: usize) -> (*mut Page, bool) {
    // SAFETY: forwarded contract.
    unsafe { span_alloc_first(seg, slices, lazy_first(slices)) }
}

/// [`span_alloc`] committing only the span's first `first` bytes where the
/// span is not already committed ([`PAGE_LAZY_COMMIT`]; elsewhere this is
/// `span_alloc`). `first` is [`lazy_first`] for a page, or, for a large
/// block, its size rounded up to OS pages: a span is whole slices, and a
/// 70 KiB block otherwise commits 128. On return [`Page::lazy_end`] is
/// non-zero if the span is short, and then exactly `first` bytes of it are
/// sure to be backed.
///
/// # Safety
/// As [`span_alloc`]; `0 < first <= slices * SEGMENT_SLICE_SIZE`, a multiple
/// of the OS page size.
pub unsafe fn span_alloc_first(
    seg: *mut Segment,
    slices: usize,
    first: usize,
) -> (*mut Page, bool) {
    // SAFETY: forwarded contract.
    unsafe { span_alloc_impl(seg, slices, if PAGE_LAZY_COMMIT { first } else { 0 }) }
}

/// The shortest free span that is purged: two slices (128 KiB), or a medium
/// page where that is shorter.
///
/// It was a medium page (eight slices, 512 KiB), on the reasoning that a
/// system call costs more than a few slices return. Measured on fast-decomp
/// with the purge delay in force (issue 63, six threads, medians): OpenTTD's
/// peak 403 MiB at eight slices, 390 at four, 392 at two, 398 at one;
/// Godot's 1,165 at eight, 1,143 at two, 1,111 at one; run time the same in
/// every arm. Free spans of two to seven slices are what a heap is left with
/// between its live pages, and under a delay only those that stay free are
/// purged. One slice stays exempt: it is every small page a size class
/// retires and takes back.
const PURGE_MIN_SLICES: usize = if crate::types::MEDIUM_PAGE_SLICES > 2 {
    2
} else {
    crate::types::MEDIUM_PAGE_SLICES
};

/// Whether memory this platform has decommitted reads as zero once it is
/// committed again: Linux `MADV_DONTNEED` on private anonymous memory, the
/// Darwin remap (`prim::unix::decommit`), Windows `MEM_DECOMMIT` and a later
/// `MEM_COMMIT`. Not miri's mock, whose decommit leaves the bytes as they are.
const DECOMMIT_ZEROES: bool = cfg!(all(any(unix, windows), not(miri)));

/// Whether a purge done with `decommits` leaves the span reading as zero
/// (a reset, `MADV_FREE` / `MEM_RESET`, leaves it undefined).
#[inline]
const fn purge_zeroes(decommits: bool) -> bool {
    decommits && DECOMMIT_ZEROES
}

/// What [`Page::lazy_end`] holds on a short LARGE span: only that it is
/// short. Its committed extent is its `block_size`.
const LAZY_LARGE: u8 = u8::MAX;

/// The body of [`span_alloc`] and [`span_alloc_first`]: `lazy_bytes` is the
/// latter's `first`, or 0 for a span committed whole.
///
/// # Safety
/// As [`span_alloc_first`].
#[inline(always)]
unsafe fn span_alloc_impl(
    seg: *mut Segment,
    slices: usize,
    lazy_bytes: usize,
) -> (*mut Page, bool) {
    let whole = slices * SEGMENT_SLICE_SIZE;
    // A request for all of it is not lazy.
    let lazy = lazy_bytes != 0 && lazy_bytes < whole;
    // A large block's exact extent, as against a page's first slice or unit.
    let large = lazy && lazy_bytes > SEGMENT_SLICE_SIZE;
    // How many bytes of a span that is not known to be committed are
    // committed here.
    let first = if lazy { lazy_bytes } else { whole };
    // SAFETY: caller contract — seg is live under the owner.
    unsafe { debug_validate_segment(seg, "span_alloc:enter") };
    // SAFETY: heap lock held; list and indices maintained by the invariants
    // in the module docs.
    unsafe {
        // First fit over reclaimed spans: recycled memory, not zero, unless
        // it was purged by a decommit and nothing has written it since
        // (`free_is_zero` on a free span's slot, set where it is purged).
        let mut s = (*seg).free_spans;
        while !s.is_null() {
            let len = (*s).slice_count as usize;
            if len >= slices {
                let idx = page_index(seg, s);
                // Re-commit what is TAKEN, before anything changes; the
                // remainder keeps the flags of the span it is split from.
                // (Until 2.6.0 the whole free span was re-committed here, so
                // taking one slice from a purged 6 MiB span committed 6 MiB.)
                //
                // A failed re-commit is a failed allocation, never a span
                // handed out unbacked: Windows has no overcommit, so
                // `MEM_COMMIT` fails when the system's commit is exhausted,
                // and the page layer's first store would then fault on
                // reserved memory (an access violation in `page_extend`,
                // `docs/plans/recommit-failure-ignored.md`). The span stays
                // on the free list, still marked purged; null sends the
                // caller to another segment, and a fresh one fails its own
                // commit cleanly.
                let (was_purged, was_partly) = ((*s).purged, (*s).partly);
                // A span decommitted whole reads as zero once committed:
                // `calloc` of it zeroes nothing, as of fresh memory, where it
                // used to write every byte of a large block back to zero.
                let mut was_zero = false;
                if was_purged {
                    was_zero = !was_partly && (*s).free_is_zero;
                    let area = page_area(seg, idx);
                    if os::commit(area, first).is_err() {
                        crate::stats::commit_failed();
                        return (ptr::null_mut(), false);
                    }
                }
                span_list_remove(seg, s);
                if len > slices {
                    // The remainder starts at a new slice: re-mark all of it.
                    let rest = s.add(slices);
                    span_mark_free(seg, rest, idx + slices, len - slices, 1);
                    // It has been free as long as the span it came from, and
                    // is backed exactly as that span was.
                    (*rest).capacity = (*s).capacity;
                    (*rest).purged = was_purged;
                    (*rest).partly = was_partly;
                    (*rest).free_is_zero = was_zero;
                }
                // The FRONT of a free span: its interiors already point here.
                span_mark(seg, s, idx, slices, slices);
                (*s).purged = false;
                (*s).partly = false;
                (*s).lazy_end = if !(was_purged && lazy) {
                    0
                } else if large {
                    LAZY_LARGE
                } else {
                    (first / LAZY_UNIT) as u8
                };
                (*seg).used_pages += 1;
                return (s, was_zero);
            }
            s = (*s).next;
        }
        // Bump (never-carved region — zero iff the mapping came fresh from
        // the OS; recycled arena chunks are dirty).
        let idx = (*seg).next_free_slice as usize;
        if idx + slices > SLICES_PER_SEGMENT {
            return (ptr::null_mut(), false);
        }
        // Commit ahead of the cursor before anything is carved. A refusal is
        // a failed span, exactly as a refused re-commit above.
        //
        // A lazy span takes what is already committed at the cursor, and one
        // slice when nothing is: `commit_frontier` then adds no read-ahead.
        let mut lazy_end = 0;
        if LAZY_COMMIT && large {
            // A large block: commit from what the frontier already covers
            // to the block's last OS page, and step `commit_end` past the
            // span. The rest of its last slice stays reserved.
            let have = (*seg).commit_end as usize;
            if idx + slices > have {
                let from = have.max(idx) * SEGMENT_SLICE_SIZE;
                let end = idx * SEGMENT_SLICE_SIZE + first;
                if end > from && os::commit(seg.cast::<u8>().add(from), end - from).is_err() {
                    crate::stats::commit_failed();
                    return (ptr::null_mut(), false);
                }
                (*seg).commit_end = (idx + slices) as u32;
                lazy_end = LAZY_LARGE;
                (*seg).purged_any = true;
            }
        } else if LAZY_COMMIT && lazy && slices == 1 {
            // A small page: whole if its slice is already committed, else
            // its first unit. `commit_end` steps past the slice: the rest
            // of it is this page's to commit.
            if idx >= (*seg).commit_end as usize {
                if os::commit(page_area(seg, idx), LAZY_UNIT).is_err() {
                    crate::stats::commit_failed();
                    return (ptr::null_mut(), false);
                }
                (*seg).commit_end = (idx + 1) as u32;
                lazy_end = 1;
                (*seg).purged_any = true;
            }
        } else if LAZY_COMMIT {
            let need = if lazy { 1 } else { slices };
            if idx + need > (*seg).commit_end as usize
                && !commit_frontier(seg, idx, idx + need, !lazy)
            {
                return (ptr::null_mut(), false);
            }
            if lazy {
                let got = (*seg).commit_end as usize - idx;
                if got < slices {
                    lazy_end = (got * (SEGMENT_SLICE_SIZE / LAZY_UNIT)) as u8;
                    // The segment now has a hole below its cursor.
                    (*seg).purged_any = true;
                }
            }
        }
        // First carve of these slots in this tenancy: on a recycled chunk
        // they still hold the previous tenant's bytes (`scrub_recycled` left
        // them), and a stale `free_is_zero` or `xthread_free` would be read
        // as this page's. On fresh OS memory they are already zero.
        let start: *mut Page = (&raw mut (*seg).pages).cast::<Page>().add(idx);
        if !(*seg).mem_is_zero {
            ptr::write_bytes(start, 0, slices);
        }
        (*seg).next_free_slice = (idx + slices) as u32;
        (*seg).used_pages += 1;
        // Never-carved slices: mark all of them.
        span_mark(seg, start, idx, slices, 1);
        (*start).lazy_end = lazy_end;
        (start, (*seg).mem_is_zero)
    }
}

/// Grow a live LARGE block in place to hold `bytes` bytes, if what follows
/// its span is the bump cursor or a free span with the room. Returns whether
/// it did; on false nothing has changed, and the caller moves the block.
///
/// A large block that grows is a buffer being appended to, and until now it
/// moved every time: a fresh span, a copy of the whole block, and the old
/// span left free behind it, the wrong size for the next growth. Measured on
/// fast-decomp's OpenTTD run (issue 63), by bytes of large span freed: the
/// cursor followed 12 %, a free span at least as long 23 %, a shorter free
/// span 24 %. Those are the cases this serves, without the copy.
///
/// The block's size becomes `bytes` rounded up to OS pages where a span
/// commits short ([`PAGE_LAZY_COMMIT`]), else its whole slices.
///
/// # Safety
/// `page` is a live single-block span start of the Normal segment `seg`,
/// neither huge nor an aligned placement, and the caller is the thread that
/// owns `seg`; `bytes` is more than the block's size and at most
/// `LARGE_OBJ_SIZE_MAX`.
#[cold]
pub unsafe fn span_grow(seg: *mut Segment, page: *mut Page, bytes: usize) -> bool {
    // SAFETY: caller contract; every index below is inside the segment, and
    // every range committed is inside the grown span.
    unsafe {
        debug_validate_segment(seg, "span_grow:enter");
        let idx = page_index(seg, page);
        let old = (*page).slice_count as usize;
        let need = bytes.div_ceil(SEGMENT_SLICE_SIZE);
        if idx + need > SLICES_PER_SEGMENT {
            return false;
        }
        let area = (*page).area;
        // What is backed now, and what will be: to the last OS page where a
        // span commits short, to the last slice otherwise.
        let short = (*page).lazy_end != 0;
        let have = if short {
            (*page).block_size
        } else {
            old * SEGMENT_SLICE_SIZE
        };
        let want = if PAGE_LAZY_COMMIT {
            os::page_align_up(bytes)
        } else {
            need * SEGMENT_SLICE_SIZE
        };
        let next = idx + old;
        if need > old {
            if next == (*seg).next_free_slice as usize {
                // The cursor follows: the span takes never-carved slices.
                // Read-ahead may have committed some of them already.
                let from = if short {
                    have
                } else {
                    ((*seg).commit_end as usize)
                        .clamp(next, idx + need)
                        .saturating_sub(idx)
                        * SEGMENT_SLICE_SIZE
                };
                if want > from && LAZY_COMMIT && os::commit(area.add(from), want - from).is_err() {
                    crate::stats::commit_failed();
                    return false;
                }
                let first: *mut Page = (&raw mut (*seg).pages).cast::<Page>().add(next);
                if !(*seg).mem_is_zero {
                    ptr::write_bytes(first, 0, need - old);
                }
                (*seg).next_free_slice = (idx + need) as u32;
                if LAZY_COMMIT && (idx + need) as u32 > (*seg).commit_end {
                    (*seg).commit_end = (idx + need) as u32;
                }
            } else {
                // A free span follows, or nothing that helps.
                let f: *mut Page = (&raw mut (*seg).pages).cast::<Page>().add(next);
                if next > (*seg).next_free_slice as usize || (*f).block_size != 0 {
                    return false;
                }
                let flen = (*f).slice_count as usize;
                if old + flen < need {
                    return false;
                }
                // Back what is not known to be: our own short tail, and a
                // neighbour flagged for re-commit. A neighbour that is backed
                // is not committed again (the call would be charged in full
                // while it ran), and the block then has all of its slices.
                let (f_purged, f_partly) = ((*f).purged, (*f).partly);
                let whole = need * SEGMENT_SLICE_SIZE;
                let (from, to, want) = if f_purged {
                    (
                        if short {
                            have
                        } else {
                            old * SEGMENT_SLICE_SIZE
                        },
                        want,
                        want,
                    )
                } else if short {
                    (have, old * SEGMENT_SLICE_SIZE, whole)
                } else {
                    (0, 0, whole)
                };
                if to > from && os::commit(area.add(from), to - from).is_err() {
                    crate::stats::commit_failed();
                    return false;
                }
                span_list_remove(seg, f);
                if old + flen > need {
                    // The remainder starts at a new slice: re-mark all of
                    // it. It has been free as long as the span it came from,
                    // and is backed exactly as that span was.
                    let rest = f.add(need - old);
                    let stamp = (*f).capacity;
                    let zero = f_purged && !f_partly && (*f).free_is_zero;
                    span_mark_free(seg, rest, idx + need, old + flen - need, 1);
                    (*rest).capacity = stamp;
                    (*rest).purged = f_purged;
                    (*rest).partly = f_partly;
                    (*rest).free_is_zero = zero;
                }
                // The taken slot is an interior slice of ours now.
                (*f).purged = false;
                (*f).partly = false;
                span_mark(seg, page, idx, need, old);
                (*page).block_size = want;
                (*page).lazy_end = if want < need * SEGMENT_SLICE_SIZE {
                    (*seg).purged_any = true;
                    LAZY_LARGE
                } else {
                    0
                };
                (*page).free_is_zero = false;
                debug_validate_segment(seg, "span_grow:exit");
                return true;
            }
            span_mark(seg, page, idx, need, old);
        } else if want > have && os::commit(area.add(have), want - have).is_err() {
            // Room in its own last slice, which a short span left reserved.
            crate::stats::commit_failed();
            return false;
        }
        (*page).block_size = if LAZY_COMMIT {
            want
        } else {
            need * SEGMENT_SLICE_SIZE
        };
        (*page).lazy_end = if LAZY_COMMIT && want < need * SEGMENT_SLICE_SIZE {
            (*seg).purged_any = true;
            LAZY_LARGE
        } else {
            0
        };
        (*page).free_is_zero = false;
        debug_validate_segment(seg, "span_grow:exit");
        true
    }
}

/// Return a page's span to the segment, coalescing with free neighbors.
/// Freed spans NEVER rejoin the bump frontier: `[next_free_slice, …)` is the
/// virgin-zero region and bump allocations report `fresh = true` — giving
/// recycled slices back to it would let dirty memory skip zalloc's memset
/// (caught by the spans G1c gate, 2026-08-05).
/// The page must already be unlinked from heap queues.
///
/// Returns how many spans were purged back to the OS: the freed one under
/// `purge_delay = 0`, or every due candidate when a positive delay had
/// expired ([`schedule_purge`]).
///
/// # Safety
/// `page` must be a live span-start of `seg` with no live blocks, under the
/// heap lock.
pub unsafe fn span_free(seg: *mut Segment, page: *mut Page) -> usize {
    // SAFETY: forwarded contract.
    unsafe { span_free_impl::<true>(seg, page) }
}

/// [`span_free`] for a heap that is being torn down: a freed span is not
/// stamped or scheduled for a delayed purge (`purge_delay = 0` still purges
/// at once). The dying thread's segment is next either freed whole, its
/// chunk going back to the arena on a delay of its own, or abandoned, and an
/// abandoned segment's free spans are all purged as it is published
/// ([`purge_free_spans`]). The schedule bought nothing in either case, and
/// cost a clock read per coalesced span plus a forced pass that purged them
/// one by one (the short-lived-threads probe: four clock reads and two
/// `madvise` a thread).
///
/// # Safety
/// As [`span_free`].
pub unsafe fn span_free_unscheduled(seg: *mut Segment, page: *mut Page) -> usize {
    // SAFETY: forwarded contract.
    unsafe { span_free_impl::<false>(seg, page) }
}

/// The body of [`span_free`] and [`span_free_unscheduled`].
///
/// # Safety
/// As [`span_free`].
#[inline(always)]
unsafe fn span_free_impl<const SCHEDULE: bool>(seg: *mut Segment, page: *mut Page) -> usize {
    // SAFETY: caller contract — seg is live under the owner.
    unsafe { debug_validate_segment(seg, "span_free:enter") };
    // SAFETY: heap lock held; boundary reads follow the span invariants.
    unsafe {
        let mut idx = page_index(seg, page);
        let mut len = (*page).slice_count as usize;
        // Where the freed span sat before any merge: its interiors already
        // point back to `freed_idx` (see `span_mark`).
        let (freed_idx, freed_len) = (idx, len);
        // A page freed before it was committed whole: its span is not backed
        // throughout, which is what the `purged` flag says of a free span.
        let freed_short = PAGE_LAZY_COMMIT && (*page).lazy_end != 0;
        (*page).lazy_end = 0;
        (*seg).used_pages -= 1;
        // Scrub page state so a stale slot can't masquerade as live.
        (*page).block_size = 0;
        (*page).free = ptr::null_mut();
        (*page).local_free = ptr::null_mut();
        (*page).used = 0;
        (*page).capacity = 0;
        (*page).reserved = 0;
        // `blockmap`: the map pointer is page state like the rest — leave it
        // and the next tenant of this slot inherits a map it never carved.
        #[cfg(feature = "blockmap")]
        {
            (*page).payload = ptr::null_mut();
        }
        (*page).flags.store(0, Ordering::Relaxed);
        crate::page::page_owner_clear(page);
        (*page).free_is_zero = false;

        // Merge right: the slot at idx+len (if carved) is a span START.
        // Whether any free neighbour merged in below is still purged. Only a
        // span's FIRST slot carries the flag (`span_recommit` reads nothing
        // else), so a merge that is not re-purged as a whole must carry its
        // parts' flags onto the merged start, or a decommitted neighbour ends
        // up behind a clear flag and is reused unbacked: the write fault of
        // `docs/plans/recommit-failure-ignored.md`, mechanism B. A spurious
        // flag costs only a re-commit of committed memory.
        let mut merged_purged = freed_short;
        // The merged span's first slot: ours, unless a left neighbour takes
        // us in.
        let mut head = page;
        let right = idx + len;
        if right < (*seg).next_free_slice as usize {
            // A span starts right after ours, and a span start's own slice
            // names it: one load, where `pages[right]` is the multiply.
            let rslot: *mut Page = slice_owner(seg, right);
            debug_assert_eq!(
                rslot,
                (&raw mut (*seg).pages).cast::<Page>().add(right),
                "right neighbor not a span start"
            );
            if (*rslot).block_size == 0 {
                span_list_remove(seg, rslot);
                len += (*rslot).slice_count as usize;
                merged_purged |= (*rslot).purged;
            }
        }
        // Merge left: follow the left slot back to its span start.
        if idx > HEADER_SLICES {
            let lslot_idx = idx - 1;
            // The left neighbour's last slice names its first slot, and a
            // span start's index is a shift of its `area` (`page_index`).
            let lstart = slice_owner(seg, lslot_idx);
            let lstart_idx = page_index(seg, lstart);
            if (*lstart).block_size == 0 {
                span_list_remove(seg, lstart);
                len += idx - lstart_idx;
                idx = lstart_idx;
                head = lstart;
                merged_purged |= (*lstart).purged;
                // The merged span holds the one just freed, which held
                // blocks: not zero, whatever the left one was. (Without a
                // left merge the head is the freed page, scrubbed above, and
                // a right neighbour's slot becomes an interior one.)
                (*lstart).free_is_zero = false;
            }
        }
        // Re-mark only what does not already point to `idx`: with no left
        // merge the freed span itself starts here and only an absorbed right
        // neighbour moves; after a left merge the left span is already right
        // and everything from the freed span on moves.
        let from = if idx == freed_idx {
            freed_len
        } else {
            freed_idx - idx
        };
        span_mark_free(seg, head, idx, len, from);
        // PURGE the coalesced free span (the RSS lever): return its pages to
        // the OS. Only worthwhile for multi-slice spans — a syscall costs
        // more than the pages a single 64 KiB slice returns. The span is
        // marked `purged` so reuse re-commits it; skipping that recommit is
        // an access violation on Windows (MEM_DECOMMIT), which is how this
        // was caught (2026-08-05).
        // Length FIRST: it is in a register, the option is a table load, a
        // bounds test and a sentinel test — and most freed spans are short, so
        // most frees never need the option at all.
        //
        // `purge_delay = 0` purges here. A positive delay only schedules: the
        // span is purged once it has stayed free past the segment's deadline,
        // so a span reused inside the window is never purged and refaulted.
        // Purging at once turned a loop that frees and re-allocates a 1 MiB
        // buffer from 0.7 to 207 us per iteration, every page refaulted
        // (`docs/plans/free-slot-purge.md`).
        let delay = if len >= PURGE_MIN_SLICES {
            crate::options::get(15)
        } else {
            -1
        };
        if delay == 0 {
            let area = page_area(seg, idx);
            let bytes = len * SEGMENT_SLICE_SIZE;
            let decommits = crate::options::is_enabled(5); // purge_decommits
            if os::purge(area, bytes, decommits).is_ok() {
                (*head).purged = true;
                (*head).partly = false;
                (*head).free_is_zero = purge_zeroes(decommits);
                (*seg).purged_any = true;
                return 1;
            }
        }
        // Not re-purged as a whole (purging off by now, the span too small,
        // the purge failed or is only scheduled): the merged span is backed
        // only if every part was. Never cleared here: the start may already
        // be flagged. It is `partly` backed at least: the span just freed
        // held live blocks, so it stays a purge candidate. (Before 2.6.1 a
        // resident span that merged with a purged neighbour was flagged
        // purged and never purged again until it was reused.)
        if merged_purged {
            (*head).purged = true;
            (*head).partly = true;
            (*seg).purged_any = true;
        }
        if SCHEDULE && crate::OS_PAGES && delay > 0 {
            return schedule_purge(seg, head, delay as u64);
        }
        0
    }
}

/// When a free span became free, in milliseconds of `prim::clock_now`,
/// truncated to `u32` and compared with wrapping arithmetic (a free span's
/// age is far below 49 days). Kept in the span-start slot's `capacity`, which
/// no reader looks at while the span is free (every reader runs on a live
/// page, and a span taken from the free list has it re-initialised), so
/// `Page` keeps its 88 bytes. A free span whose slot was never stamped reads
/// 0: free since long ago, the right answer for a span freed while purging
/// was off.
#[inline]
fn now_ms(now_ns: u64) -> u32 {
    (now_ns / 1_000_000) as u32
}

/// The `purge_delay` option as a millisecond count the wrapping age compare
/// can use.
pub fn delay_ms() -> u32 {
    crate::options::get(15).clamp(0, i64::from(u32::MAX / 2)) as u32
}

/// The purge candidate whose first slot is `head` was just freed under a positive
/// `purge_delay` of `delay_ms`: stamp when, then start the segment's deadline
/// if none is running, or, if it has passed, purge the candidates that are
/// due. Returns how many spans were purged.
///
/// Only a span that has stayed free for the whole delay is purged, so the one
/// just freed never is: a loop that frees and re-allocates a span within the
/// delay never refaults it, however long the loop runs.
///
/// # Safety
/// `seg` is a live Normal segment under its owner; `head` a free span start in it.
#[cold]
unsafe fn schedule_purge(seg: *mut Segment, head: *mut Page, delay_ms: u64) -> usize {
    let now = crate::prim::clock_now();
    // SAFETY: caller contract.
    unsafe {
        (*head).capacity = now_ms(now);
        let exp = (*seg).purge_expire;
        if exp == 0 {
            (*seg).purge_expire = now
                .saturating_add(delay_ms.saturating_mul(1_000_000))
                .max(1);
            0
        } else if now >= exp {
            purge_candidates(seg, Some(now))
        } else {
            0
        }
    }
}

/// Purge `seg`'s due candidates if its deadline has passed at `now`, or all
/// of them when `now` is `None` (a forced collect). Returns how many spans
/// were purged.
///
/// # Safety
/// `seg` is a live Normal segment under its owner.
pub unsafe fn purge_scheduled(seg: *mut Segment, now: Option<u64>) -> usize {
    // SAFETY: caller contract.
    unsafe {
        let exp = (*seg).purge_expire;
        if exp == 0 || now.is_some_and(|t| t < exp) {
            return 0;
        }
        purge_candidates(seg, now)
    }
}

/// Purge the candidates of `seg` that have been free for more than
/// `min_age_ms` at `now`, whatever the segment's own deadline says, and clear
/// that deadline if none is left. For [`crate::heap::Heap::purge_tick`], whose
/// `min_age_ms` is the time since it last looked: a span is given back only
/// if it was already free then and has not been taken since, so a heap that
/// frees its spans, idles past the delay and takes them back (a frame, a
/// request) never purges what it is about to reuse. Returns how many spans
/// were purged.
///
/// # Safety
/// `seg` is a live Normal segment under its owner.
pub unsafe fn purge_aged(seg: *mut Segment, now: u64, min_age_ms: u32) -> usize {
    // SAFETY: caller contract; free spans hold no live blocks.
    unsafe {
        let decommits = crate::options::is_enabled(5); // purge_decommits
        let now = now_ms(now);
        let (mut n, mut left) = (0, false);
        let mut s = (*seg).free_spans;
        while !s.is_null() {
            let len = (*s).slice_count as usize;
            if (!(*s).purged || (*s).partly) && len >= PURGE_MIN_SLICES {
                let area = page_area(seg, page_index(seg, s));
                // Strictly older: stamps are whole milliseconds, and a span
                // freed in the millisecond of the last look was freed after it.
                if now.wrapping_sub((*s).capacity) > min_age_ms
                    && os::purge(area, len * SEGMENT_SLICE_SIZE, decommits).is_ok()
                {
                    (*s).purged = true;
                    (*s).partly = false;
                    (*s).free_is_zero = purge_zeroes(decommits);
                    (*seg).purged_any = true;
                    n += 1;
                } else {
                    left = true;
                }
            }
            s = (*s).next;
        }
        if !left {
            (*seg).purge_expire = 0;
        }
        n
    }
}

/// Purge the candidates of `seg` (free, unpurged spans of at least
/// [`PURGE_MIN_SLICES`] slices, the spans `purge_delay = 0` purges as they
/// are freed) that have been free for the whole delay at `now`, or all of
/// them when `now` is `None`; then set the deadline to when the next one left
/// falls due, or clear it. Each purged span is marked so reuse re-commits it.
/// Returns how many were purged.
///
/// # Safety
/// `seg` is a live Normal segment under its owner.
unsafe fn purge_candidates(seg: *mut Segment, now: Option<u64>) -> usize {
    // SAFETY: caller contract; free spans hold no live blocks.
    unsafe {
        let delay = delay_ms();
        let decommits = crate::options::is_enabled(5); // purge_decommits
        let mut next = u64::MAX;
        let mut n = 0;
        let mut s = (*seg).free_spans;
        while !s.is_null() {
            let len = (*s).slice_count as usize;
            if (!(*s).purged || (*s).partly) && len >= PURGE_MIN_SLICES {
                // Milliseconds this span must still wait; none when forced.
                let wait = now.map_or(0, |t| {
                    delay.saturating_sub(now_ms(t).wrapping_sub((*s).capacity))
                });
                if let (Some(t), true) = (now, wait > 0) {
                    next = next.min(t.saturating_add(u64::from(wait) * 1_000_000));
                } else {
                    let area = page_area(seg, page_index(seg, s));
                    if os::purge(area, len * SEGMENT_SLICE_SIZE, decommits).is_ok() {
                        (*s).purged = true;
                        (*s).partly = false;
                        (*s).free_is_zero = purge_zeroes(decommits);
                        (*seg).purged_any = true;
                        n += 1;
                    }
                }
            }
            s = (*s).next;
        }
        (*seg).purge_expire = if next == u64::MAX { 0 } else { next.max(1) };
        n
    }
}

/// Purge every FREE span of `seg` — used when a dying thread abandons it.
///
/// An abandoned segment is orphaned until some other thread happens to adopt
/// it, and until then it holds every page it ever touched RESIDENT. Measured:
/// 25 orphans accumulated across 8 waves of thread churn and a full 2048-block
/// allocation burst adopted only 4 of them. At 32 MiB each, that is the RSS
/// tail FFAI saw — max 403 MB against mimalloc's 134, with a 4.4x run-to-run
/// spread because whether anything adopts is pure scheduling.
///
/// Deliberately NOT gated on `purge_delay`. That option governs a LIVE heap's
/// own free spans, where the pages are likely to be reused shortly and a
/// syscall would be wasted. An abandoned segment has no owner to reuse them —
/// holding them costs memory for an unbounded time and buys nothing. Upstream
/// draws the same distinction with `abandoned_page_purge`.
///
/// Each purged span is marked so reuse re-commits it (skipping that is an
/// access violation on Windows), exactly as `span_free` does.
///
/// # Safety
/// `seg` must be a live Normal segment whose free-span list is stable — i.e.
/// the caller still owns it, which is true right up to the abandon publish.
pub unsafe fn purge_free_spans(seg: *mut Segment) {
    // SAFETY: caller still owns the segment; free spans have no live blocks.
    unsafe {
        let decommits = crate::options::is_enabled(5); // purge_decommits
        let mut s = (*seg).free_spans;
        while !s.is_null() {
            let next = (*s).next;
            if !(*s).purged || (*s).partly {
                let idx = page_index(seg, s);
                let len = (*s).slice_count as usize;
                if len > 0 {
                    let area = page_area(seg, idx);
                    let bytes = len * SEGMENT_SLICE_SIZE;
                    if os::purge(area, bytes, decommits).is_ok() {
                        (*s).purged = true;
                        (*s).partly = false;
                        (*s).free_is_zero = purge_zeroes(decommits);
                        (*seg).purged_any = true;
                    }
                }
            }
            s = next;
        }
    }
}

/// Commit a live, lazily committed page far enough to hold `bytes` of
/// blocks from its area's start ([`PAGE_LAZY_COMMIT`]). Returns whether that
/// much is backed; on refusal, counted in [`crate::stats::commit_failures`],
/// the page is unchanged.
///
/// # Safety
/// `page` is a live span start under its owner, with `lazy_end != 0` and
/// `bytes` no more than its span.
#[cold]
pub unsafe fn page_commit_to(page: *mut Page, bytes: usize) -> bool {
    // SAFETY: caller contract; the range lies inside the page's span.
    unsafe {
        // In `LAZY_UNIT`s from the span's start.
        let have = (*page).lazy_end as usize;
        let slices = (*page).slice_count as usize;
        let all = slices * (SEGMENT_SLICE_SIZE / LAZY_UNIT);
        debug_assert!(have != 0 && have < all);
        let need = bytes.div_ceil(LAZY_UNIT).min(all);
        if need <= have {
            return true;
        }
        // A medium page commits whole slices. A small page doubles what it
        // has, so one that fills pays two calls after its first unit.
        let want = if slices == 1 {
            need.max(2 * have).min(all)
        } else {
            need.next_multiple_of(SEGMENT_SLICE_SIZE / LAZY_UNIT)
        };
        let base = (*page).area.add(have * LAZY_UNIT);
        if os::commit(base, (want - have) * LAZY_UNIT).is_err() {
            crate::stats::commit_failed();
            return false;
        }
        (*page).lazy_end = if want == all { 0 } else { want as u8 };
        true
    }
}

/// Commit `seg` from the cursor `idx` up to at least slice `need`
/// (`need > commit_end`). With `ahead`, the committed range doubles, by at
/// most [`COMMIT_STEP_MAX_SLICES`] beyond `need`, falling back to exactly
/// `need` if the OS refuses the larger range. Returns false, counted in
/// [`crate::stats::commit_failures`], when even that is refused; `commit_end`
/// is then unchanged.
///
/// The range starts at the cursor when that is above `commit_end`: the
/// slices between are the uncommitted tail of a lazily committed page, and
/// stay that page's to commit.
///
/// # Safety
/// `seg` is a live Normal segment under its owner; `idx` is its bump cursor
/// and `idx < need <= SLICES_PER_SEGMENT`.
#[cold]
unsafe fn commit_frontier(seg: *mut Segment, idx: usize, need: usize, ahead: bool) -> bool {
    // SAFETY: caller contract; every range lies inside the reservation.
    unsafe {
        let have = (*seg).commit_end as usize;
        let from = have.max(idx);
        debug_assert!(need > from && need <= SLICES_PER_SEGMENT);
        let want = if ahead {
            need.max(from + have.min(COMMIT_STEP_MAX_SLICES))
                .min(SLICES_PER_SEGMENT)
        } else {
            need
        };
        let base = seg.cast::<u8>().add(from * SEGMENT_SLICE_SIZE);
        let end = if os::commit(base, (want - from) * SEGMENT_SLICE_SIZE).is_ok() {
            want
        } else if want > need && os::commit(base, (need - from) * SEGMENT_SLICE_SIZE).is_ok() {
            need
        } else {
            crate::stats::commit_failed();
            return false;
        };
        (*seg).commit_end = end as u32;
        true
    }
}

/// Allocate a dedicated huge segment for one block of `size` bytes, placed so
/// `(block + offset) % align == 0` (align ≤ SEGMENT_SIZE/2). Returns
/// (segment, block ptr).
pub fn huge_alloc(
    size: usize,
    align: usize,
    offset: usize,
    arena_id: i32,
) -> Result<(*mut Segment, *mut u8), PrimError> {
    // A garbage alignment is EINVAL, not a `debug_assert!`: this is a safe
    // `pub fn`, and the mask arithmetic below is only sound for a power of
    // two. Cold path (dedicated segment), so the two compares are free.
    if !align.is_power_of_two() || align > SEGMENT_SIZE / 2 {
        return Err(22);
    }
    let header = SEGMENT_SLICE_SIZE;
    // Worst-case room for placing the block within the reservation. Hosted,
    // the area is slice-aligned, so only larger alignments — or offsets that
    // shift the placement off the natural boundary — need slack. On a fixed
    // region it is only `REGION_ALIGN`-aligned in absolute terms, because
    // segments stride from a `MAX_ALIGN_SIZE`-aligned base
    // (`crate::REGION_STRIDES`), so anything coarser needs the slack there.
    // `is_multiple_of` on a RUNTIME `align` is a modulo, i.e. a `div`.
    // `bins::is_aligned_to` is the mask, and its conservative direction is the
    // safe one here: a `false` makes this reserve the extra slack it would have
    // reserved for a misaligned offset anyway.
    let natural = if crate::REGION_STRIDES {
        crate::prim::fixed::REGION_ALIGN
    } else {
        SEGMENT_SLICE_SIZE
    };
    let extra = if align > natural || !crate::bins::is_aligned_to(offset, align) {
        align
    } else {
        0
    };
    // An unsatisfiable reservation (`malloc(usize::MAX)`) is an error, not a
    // `header + size` debug overflow or a wrapped small reservation.
    let Some(raw) = header.checked_add(size).and_then(|s| s.checked_add(extra)) else {
        return Err(0);
    };
    let want = os::page_align_up(raw);
    if want < raw {
        return Err(0);
    }
    // Huge blocks recycle through arenas too (contiguous chunks) — without
    // this, every huge alloc/free cycle is an OS round-trip (the Tier-A
    // malloc-large gate measured 3–4× slower before this path).
    //
    // `arena_id` is the OWNING HEAP's, exactly as `segment_alloc` above uses
    // it. It used to be a hardcoded `-1`, which meant an exclusive-arena heap
    // — the whole point of which is that its memory comes from ONE region —
    // silently took its huge blocks from the default arena or straight from
    // the OS. Upstream passes `heap->arena_id` here
    // (`mi_segment_huge_page_alloc`, oracle segment.c:1671/1683); we did not.
    // See `tests/heaps.rs::exclusive_arena_confines_huge_allocations`.
    let chunks = want.div_ceil(SEGMENT_SIZE);
    let Some(chunk_bytes) = chunks.checked_mul(SEGMENT_SIZE) else {
        return Err(0);
    };
    // Where committed memory is charged untouched (`PAGE_LAZY_COMMIT`), ask
    // the arena to commit what the block can reach, not the whole run: a
    // huge block takes whole 32 MiB chunks, so a 33 MiB block committed 64.
    // The block ends at most `extra` past the header plus its size rounded up
    // to a slice (its `block_size`, below).
    let reach = if PAGE_LAZY_COMMIT {
        header
            .saturating_add(extra)
            .saturating_add(crate::prim::align_up(size.max(1), SEGMENT_SLICE_SIZE))
            .min(chunk_bytes)
    } else {
        chunk_bytes
    };
    let (bptr, total, mem_zero, committed) =
        match crate::arena::chunk_alloc_n_part(arena_id, chunks, reach) {
            Some((p, zero, got)) => (p, chunk_bytes, zero, got),
            None => {
                if arena_id >= 0 {
                    return Err(0); // exclusive-arena heap and its arena is full
                }
                let (p, sz, zero) = reserve_backing(want, true)?;
                (p, sz, zero, sz)
            }
        };
    let seg: *mut Segment = bptr.cast();
    // SAFETY: header scalars fully written below; a recycled chunk's owner
    // table and the two slots a huge segment uses (0, and 1 for its page) are
    // scrubbed. Slots 2.. only get `slice_offset` below and are read by
    // nothing else (every slice resolves to slot 1 through `page_off`, and
    // `wait_no_remote_in_flight` scans slot 1 alone for a Huge segment).
    unsafe {
        if !mem_zero {
            scrub_recycled(seg, HEADER_SLICES + 1, false);
        }
    }
    let b = os::OsBlock {
        ptr: bptr,
        size: total,
        is_large: false,
        is_zero: mem_zero,
    };
    segment_map::register_range(seg.addr(), b.size);
    // SAFETY: fresh zeroed reservation ≥ header + size + extra.
    unsafe {
        (*seg).kind = SegmentKind::Huge;
        (*seg).total_size = b.size;
        (*seg).next_free_slice = SLICES_PER_SEGMENT as u32;
        (*seg).commit_end = SLICES_PER_SEGMENT as u32;
        (*seg).used_pages = 1;
        (*seg).thread_id = AtomicUsize::new(crate::init::thread_id());
        (*seg).mem_is_zero = b.is_zero;
        (*seg).purged_any = false;
        (*seg).huge_trim = 0;
        (*seg).purge_expire = 0;
        (*seg).guarded = false;
        (*seg).next = ptr::null_mut();
        (*seg).free_spans = ptr::null_mut();
        let area = b.ptr.add(header);
        // (block + offset) aligned: round (area + offset) up, subtract offset.
        // `area + offset + align` can wrap for a caller-chosen offset; that is
        // an unsatisfiable request, not a block placed by wrapped arithmetic.
        let Some(addr) = crate::bins::aligned_at_from(area.addr(), offset, align) else {
            // SAFETY: the reservation is registered and unused; no block escaped.
            let _ = huge_free(seg);
            return Err(0);
        };
        if addr < area.addr() {
            // SAFETY: as the overflow arm.
            let _ = huge_free(seg);
            return Err(0);
        }
        let block = area.with_addr(addr);
        debug_assert!(block.addr() >= area.addr() && (block.addr() + offset).is_multiple_of(align));
        // The single page lives in slot 1; every reachable interior slice
        // offsets back to it (only slices 1..512 are addressable via the mask
        // trick, and aligned offsets stay < SEGMENT_SIZE/2 by the contract).
        let page: *mut Page = &raw mut (*seg).pages[1];
        // The block's usable size is what was ASKED for, rounded up to a
        // slice — upstream's `psize` (`mi_segment_huge_page_alloc`, oracle
        // segment.c:1599) — and NOT the reservation. The reservation is
        // chunk-rounded (`chunks * SEGMENT_SIZE` through an arena), so a 33 MB
        // request holds a 64 MiB chunk pair and a 64 MB one holds 96 MiB.
        // This field used to report that whole extent, and `usable_size` is
        // the copy length of every `realloc` that MOVES: growing a 33 MB block
        // copied — and first-touched, on both sides — 64 MiB, and a 64 MB
        // block 96 MiB. Measured from a consumer at **1.41x / 1.23x mimalloc,
        // 0/6 pairs** for exactly those two steps, at parity for every step
        // below the segment size (`docs/plans/youslowbro.md` §3). `zalloc` on
        // a recycled chunk zeroes `usable_size` bytes and paid the same tax.
        // The capacity is still `total_size`, and nothing reads past
        // `block_size`; `usable_size` now agrees with `mi_usable_size` here.
        let capacity = b.size - (block.addr() - seg.addr());
        (*page).block_size = crate::prim::align_up(size.max(1), SEGMENT_SLICE_SIZE).min(capacity);
        // The tail the block does not reach (`PAGE_LAZY_COMMIT`). Either the
        // arena committed only `committed` bytes of the run, or the run came
        // committed whole (recycled chunks) and the tail is given back here.
        // `purged_any` and `huge_trim` make `huge_free` commit that tail
        // again, and only it, before the chunks are recycled. A refused
        // decommit changes nothing: the tail stays committed.
        if PAGE_LAZY_COMMIT {
            let used = os::page_align_up(block.addr() - seg.addr() + (*page).block_size);
            debug_assert!(used <= committed, "a huge block reaches past its commit");
            if committed < b.size {
                (*seg).purged_any = true;
                (*seg).huge_trim = committed;
                // More than this block can reach came committed: a larger
                // block left it (`arena::chunk_release_prefix`). Give the
                // excess back, as for a run that came committed whole, so a
                // shrinking sequence holds no more commit than before; a
                // block of the same size inherits exactly its reach and
                // makes no call at all.
                if committed > reach
                    && used < committed
                    && os::decommit(seg.cast::<u8>().add(used), committed - used).is_ok()
                {
                    (*seg).huge_trim = used;
                }
            } else if used < b.size
                && os::decommit(seg.cast::<u8>().add(used), b.size - used).is_ok()
            {
                (*seg).purged_any = true;
                (*seg).huge_trim = used;
            }
        }
        (*page).used = 1;
        (*page).capacity = 1;
        (*page).reserved = 1;
        (*page).slice_count = (SLICES_PER_SEGMENT - 1) as u16;
        // `header == SEGMENT_SLICE_SIZE`, so this is exactly `page_area(seg, 1)`.
        // Huge segments build their one slot by hand instead of through
        // `span_mark`, which is the only other writer of this field — so this
        // was the single page in the allocator whose `area` stayed null.
        // `page_index` and `unalign` both read it now, and both are reachable
        // for a huge block (`SINGLE_BLOCK` is set, so `unalign` does not take
        // its early return).
        (*page).area = area;
        debug_assert_eq!(
            (*page).area,
            page_area(seg, 1),
            "huge: area != page_area(1)"
        );
        (*page).flags.store(
            crate::page::pflags::HUGE_SEGMENT | crate::page::pflags::SINGLE_BLOCK,
            Ordering::Relaxed,
        );
        crate::page::page_owner_assert_clear(page);
        (*page).free_is_zero = b.is_zero;
        // Every slice of a huge segment resolves to slot 1, so the owner table
        // is one value repeated across the run, and it is the ONLY record of
        // that: the interior slots' `slice_offset` used to be written too, 511
        // stores 88 bytes apart that touched the whole 45 KB slot array, and
        // their one reader was the `page_of` debug cross-check (which now
        // skips Huge segments). Nothing else reads a Huge segment's slots past
        // slot 1. With the strided stores gone, this is a contiguous 2 KB fill.
        let owner = owner_entry(seg, 1);
        let tab: *mut OwnerEntry = (&raw mut (*seg).page_off).cast();
        let mut j = 1;
        while j < SLICES_PER_SEGMENT {
            *tab.add(j) = owner;
            j += 1;
        }
        Ok((seg, block))
    }
}

/// Free a huge segment (the whole reservation).
///
/// # Safety
/// `seg` must be a live Huge segment with no live references into it.
pub unsafe fn huge_free(seg: *mut Segment) -> Result<(), PrimError> {
    // SAFETY: per contract; reconstruct the OsBlock we allocated with.
    unsafe {
        // SAME BARRIER AS `segment_free`, and this is the path that actually
        // raced: a huge segment recycles through `chunk_free_n` WITHOUT going
        // through `segment_free`, so guarding only there left the hole open.
        // Every route by which memory can reach an arena needs it.
        wait_no_remote_in_flight(seg);
        segment_map::unregister_range(seg.addr(), (*seg).total_size);
        // Arena-backed huge blocks recycle their contiguous chunks — but the
        // memory must be handed back in a USABLE state: lift any guard-page
        // protection and restore commitment first. Skipping this recycles an
        // inaccessible page into the next tenant (the M8 P0).
        //
        // When that restore fails, the memory must not be recycled at all:
        // released to the OS if it is a reservation of its own, retired in
        // place (left marked used) if it is chunks of an arena.
        // Only chunk-multiple segments can reach an arena and need the
        // restore; a ragged one is released whole (or pooled, on wasm).
        let chunked = (*seg).total_size.is_multiple_of(SEGMENT_SIZE);
        // With purging on, a freed huge block gives its pages back BEFORE its
        // chunks rejoin the arena, exactly as `span_free` does for a span.
        // It never did: arena memory is committed once and handed out as-is,
        // so a dead 150 MB tensor stayed resident for the life of the process
        // whatever `purge_delay` said — the unexplained ~150 MB of
        // `docs/plans/huge-free-retention.md` (Whisper small's embedding is
        // 152 MiB). Marked `purged_any`, so `restore_for_reuse` below
        // re-commits it (checked since 2.2.3) and the next tenant gets
        // demand-zero pages, not a decommitted range. A segment outside an
        // arena is released whole below and needs none of this.
        //
        // That is under `purge_delay = 0`. A positive delay returns the
        // chunks resident and pending instead, for the arena to purge once
        // they have stayed free that long (`arena::purge_due`): a loop that
        // frees and re-allocates a huge buffer then refaults nothing.
        let delay = crate::options::get(15);
        // Part of the run was never committed, so the arena has it marked
        // uncommitted; the restore below commits it, and the release says so.
        let was_short = (*seg).huge_trim != 0;
        if chunked && delay == 0 && crate::arena::owns(seg.cast()) {
            let base = seg.cast::<u8>().add(HEADER_SLICES * SEGMENT_SLICE_SIZE);
            let bytes = (*seg).total_size - HEADER_SLICES * SEGMENT_SLICE_SIZE;
            if os::purge(base, bytes, crate::options::is_enabled(5)).is_ok() {
                (*seg).purged_any = true;
                // Nothing is committed now: restore all of it.
                (*seg).huge_trim = 0;
            }
        }
        // A run whose tail past the block is not committed (`huge_trim`, the
        // lazy-commit trim) goes back AS IT IS: its committed prefix recorded
        // for the next tenant, the tail left uncommitted. It used to be
        // committed whole here, so the arena could mark the run committed in
        // full, and given back again by the next `huge_alloc`: a commit and
        // a decommit per cycle over memory nothing touched, and the freed run
        // charged its whole tail while it waited to be purged
        // (`bench/os-census.sh`, huge 40 MiB x50: commit=51 decommit=49).
        // A guarded run still takes the restore: its guard page must be
        // lifted, and Windows' `VirtualProtect` refuses a range that is not
        // all committed.
        let keep_prefix = chunked && (*seg).huge_trim != 0 && !(*seg).guarded;
        let usable = !chunked || keep_prefix || restore_for_reuse(seg);
        if chunked {
            let n = (*seg).total_size / SEGMENT_SIZE;
            let pending = crate::OS_PAGES && delay > 0;
            if !usable {
                if crate::arena::owns(seg.cast()) {
                    return Ok(());
                }
            } else if keep_prefix {
                if crate::arena::chunk_release_prefix(seg.cast(), n, (*seg).huge_trim, pending) {
                    return Ok(());
                }
            } else if crate::arena::chunk_release(
                seg.cast(),
                n,
                if was_short { Some(true) } else { None },
                pending,
            ) {
                return Ok(());
            }
        }
        // wasm: ragged (slice-granular) huge reservations recycle through
        // the slice pool — the F2 fix itself. Chunk-multiple ones only
        // reach here when no arena owns them, and the pool takes those too.
        #[cfg(all(target_arch = "wasm32", not(miri)))]
        if usable
            && crate::slice_pool::free_range(
                seg.cast::<u8>().expose_provenance(),
                (*seg).total_size,
            )
        {
            return Ok(());
        }
        let block = os::OsBlock {
            ptr: seg.cast(),
            size: (*seg).total_size,
            is_large: false,
            is_zero: false,
        };
        os::free(block)
    }
}

#[cfg(all(test, feature = "std"))]
mod recommit_tests {
    use super::*;
    use crate::alloc::{collect, free, malloc, stats};
    use crate::os::test_hooks::fail_next_commits;
    use crate::types::MEDIUM_PAGE_SLICES;

    /// A purged span whose re-commit FAILS must not be handed out.
    ///
    /// The MATA desktop app died with an access violation writing a heap
    /// address in `page_extend` (2026-10-04, `secure` on, `purge_delay = 0`,
    /// the machine at 98.5 % of its commit limit). `span_recommit` dropped
    /// the result of `os::commit`, and on Windows that call fails when the
    /// system's commit is exhausted, so a span whose re-commit failed was
    /// carved anyway and the page layer's first store hit reserved memory
    /// (`docs/plans/recommit-failure-ignored.md`, mechanism A).
    ///
    /// Without the fix the second allocation below lands back in the purged
    /// span: on Windows, where the purge is a real `MEM_DECOMMIT`, writing it
    /// is that access violation; everywhere, the "not in the purged span"
    /// assertion fails. The last step checks the span still knows it is
    /// purged, so a later re-commit that succeeds makes it usable again.
    #[test]
    fn a_failed_recommit_is_a_failed_span_not_an_unbacked_one() {
        // Serialised with each other (they set the PROCESS-WIDE `purge_delay`)
        // and with the arena adoption tests (they allocate segments, which
        // can take a chunk from an arena one of those tests just adopted).
        let _g = crate::arena::adopt_tests::lock();
        // A span `span_free` will purge: at least MEDIUM_PAGE_SLICES slices.
        let span = SEGMENT_SLICE_SIZE * MEDIUM_PAGE_SLICES + SEGMENT_SLICE_SIZE;
        crate::options::set(15, 0); // purge_delay: purge at once
        let pin = malloc(span);
        let p1 = malloc(span);
        assert!(!pin.is_null() && !p1.is_null());
        assert_eq!(
            segment_of(pin),
            segment_of(p1),
            "setup: the pin must keep p1's segment alive"
        );
        // SAFETY: live blocks of `span` bytes.
        unsafe {
            core::ptr::write_bytes(pin, 1, span);
            core::ptr::write_bytes(p1, 1, span);
        }
        let purges = stats().purges;
        // SAFETY: p1 is live and freed once.
        unsafe { free(p1) };
        collect(true);
        assert!(stats().purges > purges, "setup: p1's span was not purged");

        let failures = crate::stats::commit_failures();
        fail_next_commits(1);
        let p2 = malloc(span);
        fail_next_commits(0);
        assert!(
            !p2.is_null(),
            "a failed re-commit must move on, not fail outright here"
        );
        assert_eq!(
            crate::stats::commit_failures(),
            failures + 1,
            "the re-commit was attempted, failed, and was counted"
        );
        let in_p1 = (p1.addr()..p1.addr() + span).contains(&p2.addr());
        assert!(!in_p1, "a span whose re-commit failed was handed out");
        // SAFETY: p2 is a live block of `span` bytes; the write is the check.
        unsafe { core::ptr::write_bytes(p2, 2, span) };

        // The span kept its `purged` mark, so with commit available again
        // whichever allocation reaches it re-commits it before use.
        let p3 = malloc(span);
        assert!(!p3.is_null());
        // SAFETY: live block of `span` bytes.
        unsafe { core::ptr::write_bytes(p3, 3, span) };

        // SAFETY: all live, each freed once.
        unsafe {
            free(p3);
            free(p2);
            free(pin);
        }
        crate::options::set(15, -1); // restore the shipped default
    }

    /// Two adjacent purge-eligible spans in one segment, pinned live on the
    /// left so nothing merges past them. Returns `(pin, a, b, span)` with `b`
    /// immediately right of `a`.
    fn adjacent_pair() -> (*mut u8, *mut u8, *mut u8, usize) {
        let span = SEGMENT_SLICE_SIZE * MEDIUM_PAGE_SLICES + SEGMENT_SLICE_SIZE;
        let pin = malloc(span);
        let a = malloc(span);
        let b = malloc(span);
        assert!(!pin.is_null() && !a.is_null() && !b.is_null());
        let seg = segment_of(a);
        assert!(
            segment_of(pin) == seg && segment_of(b) == seg,
            "setup: one segment"
        );
        // SAFETY: live blocks of this segment.
        unsafe {
            let pa = page_of(seg, a);
            let pb = page_of(seg, b);
            assert_eq!(
                page_index(seg, pa) + (*pa).slice_count as usize,
                page_index(seg, pb),
                "setup: b must be a's right neighbour"
            );
            core::ptr::write_bytes(a, 1, span);
            core::ptr::write_bytes(b, 1, span);
        }
        (pin, a, b, span)
    }

    /// Frees `b` with purging on, so its span is purged (decommitted on
    /// Windows), and checks that it was.
    fn purge_right(b: *mut u8) {
        let seg = segment_of(b);
        // SAFETY: `b` is live and freed once; its slot is read after.
        unsafe {
            let ib = page_index(seg, page_of(seg, b));
            free(b);
            collect(true);
            assert!((*seg).pages[ib].purged, "setup: b's span was not purged");
        }
    }

    /// After `a` merged with the purged `b`: the merged span must still say
    /// purged, and reusing the whole of it must be backed. On Windows the
    /// write is the check (a decommitted page faults); the flag assertion
    /// fails first everywhere.
    fn merged_span_is_backed(a: *mut u8, a_idx: usize, span: usize) {
        let seg = segment_of(a);
        // SAFETY: `seg` is pinned live; slot reads only.
        unsafe {
            assert!(
                (*seg).pages[a_idx].purged,
                "a merge kept a clear flag over a purged neighbour: the next tenant gets unbacked memory"
            );
        }
        let whole = 2 * span;
        let c = malloc(whole);
        assert!(!c.is_null());
        assert_eq!(c, a, "setup: the merged span should be reused first-fit");
        // SAFETY: a live block of `whole` bytes.
        unsafe {
            core::ptr::write_bytes(c, 3, whole);
            free(c);
        }
    }

    /// Mechanism B (`docs/plans/recommit-failure-ignored.md`): a freed span
    /// merges with a PURGED right neighbour, and re-purging the merged span
    /// FAILS. The merged start is the freed span's slot, whose flag is clear,
    /// so without carrying the neighbour's flag the decommitted half is
    /// handed out as if it were backed.
    #[test]
    fn a_failed_repurge_of_a_merge_keeps_the_span_purged() {
        // Serialised with each other (they set the PROCESS-WIDE `purge_delay`)
        // and with the arena adoption tests (they allocate segments, which
        // can take a chunk from an arena one of those tests just adopted).
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, 0); // purge_delay: purge at once
        let (pin, a, b, span) = adjacent_pair();
        let seg = segment_of(a);
        // SAFETY: `a` is live.
        let ia = unsafe { page_index(seg, page_of(seg, a)) };
        purge_right(b);
        crate::os::test_hooks::fail_next_purges(1);
        // SAFETY: `a` is live and freed once.
        unsafe { free(a) };
        collect(true);
        crate::os::test_hooks::fail_next_purges(0);
        merged_span_is_backed(a, ia, span);
        // SAFETY: live, freed once.
        unsafe { free(pin) };
        crate::options::set(15, -1);
    }

    /// The same merge with purging switched OFF at runtime after the
    /// neighbour was purged: the merged span is not re-purged at all.
    #[test]
    fn a_merge_after_purging_is_turned_off_keeps_the_span_purged() {
        // Serialised with each other (they set the PROCESS-WIDE `purge_delay`)
        // and with the arena adoption tests (they allocate segments, which
        // can take a chunk from an arena one of those tests just adopted).
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, 0);
        let (pin, a, b, span) = adjacent_pair();
        let seg = segment_of(a);
        // SAFETY: `a` is live.
        let ia = unsafe { page_index(seg, page_of(seg, a)) };
        purge_right(b);
        crate::options::set(15, -1); // purging off from here
        // SAFETY: `a` is live and freed once; `collect` flushes the large
        // cache, so its span reaches `span_free` and merges.
        unsafe { free(a) };
        collect(true);
        merged_span_is_backed(a, ia, span);
        // SAFETY: live, freed once.
        unsafe { free(pin) };
    }

    /// The `secure` guard-page route (`docs/plans/recommit-failure-ignored.md`,
    /// "still open"): a guarded object, freed with purging on, must give its
    /// chunk back to the arena usable, not retire it.
    ///
    /// A guarded object lives in a dedicated huge segment whose page after
    /// the object is no-access. `huge_free` purges the whole segment, guard
    /// page included, then `restore_for_reuse` lifts the guard and
    /// re-commits. With the protect FIRST, Windows refuses it:
    /// `VirtualProtect` fails on pages the purge just decommitted. The
    /// restore then reports failure, the chunk is retired in place for the
    /// life of the process, and the failure is counted as a refused commit,
    /// which is the counter that tells mechanism A apart.
    #[test]
    #[cfg(not(miri))] // guard pages need real OS protection
    fn a_freed_guarded_object_recycles_its_chunk_with_purging_on() {
        let _g = crate::arena::adopt_tests::lock();
        let h = crate::init::create_heap(0, true, -1);
        // SAFETY: heap ours on this thread; each block is ours, freed once.
        unsafe {
            (*(*h).heap.get()).guarded_set_size_bound(1, 64 * 1024);
            (*(*h).heap.get()).guarded_set_sample_rate(1, 0x1234);
        }
        // Both purge forms: decommit (the default) and reset, which keeps
        // the range committed and so has to cope with the no-access page.
        for decommits in [1, 0] {
            crate::options::set(5, decommits); // purge_decommits
            crate::options::set(15, 0);
            // SAFETY: as above.
            unsafe { free_one_guarded(h, decommits) };
            crate::options::set(15, -1);
        }
        crate::options::set(5, 1);
        // SAFETY: heap ours, no live blocks.
        unsafe { crate::init::heap_destroy(h) };
    }

    /// One guarded 4 KiB object from `h`, written and freed; the free must not
    /// count a refused commit.
    ///
    /// # Safety
    /// `h` is a live heap of this thread with guarded sampling on.
    unsafe fn free_one_guarded(h: *mut crate::init::HeapBox, decommits: i64) {
        // SAFETY: caller contract; the block is ours, freed once.
        unsafe {
            let p = crate::alloc::heap_malloc(h, 4096);
            assert!(!p.is_null());
            let seg = segment_of(p);
            assert!((*seg).guarded, "setup: the object was not guarded");
            assert!(
                crate::arena::owns(seg.cast()),
                "setup: the guarded segment is not arena memory"
            );
            p.write_bytes(0xA7, 4096);
            let failures = crate::stats::commit_failures();
            free(p);
            assert_eq!(
                crate::stats::commit_failures(),
                failures,
                "purge_decommits = {decommits}: the guarded chunk could not be restored, so it was retired"
            );
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod lazy_commit_tests {
    use super::*;
    use crate::os::test_hooks::fail_next_commits;

    /// One exclusive reserve-only arena of one chunk for these tests: the
    /// arena table holds 32 per process and is never emptied.
    fn arena() -> i32 {
        static ID: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        *ID.get_or_init(|| {
            crate::arena::reserve_os_memory_ex(SEGMENT_SIZE, false, false, true)
                .expect("32 MiB reserve-only arena")
        })
    }

    /// Carve `slices` slices from `seg` and write every byte of them: on
    /// Windows a reserved page faults on touch and on Linux a PROT_NONE one
    /// does, so an uncommitted slice crashes the test here.
    ///
    /// # Safety
    /// `seg` is a live Normal segment this test owns.
    unsafe fn carve_and_touch(seg: *mut Segment, slices: usize) -> *mut Page {
        // SAFETY: caller contract.
        unsafe {
            let (pg, _) = span_alloc(seg, slices);
            assert!(!pg.is_null(), "span of {slices} slices refused");
            // Live, as the page layer would mark it: `span_free` reads a
            // zero `block_size` on a neighbour as a free span to merge.
            (*pg).block_size = SEGMENT_SLICE_SIZE;
            ptr::write_bytes((*pg).area, 0xA5, slices * SEGMENT_SLICE_SIZE);
            pg
        }
    }

    /// A segment commits its header when claimed and then only what its bump
    /// cursor reaches, doubling; it hands its chunk back marked uncommitted,
    /// and a tenant that carved the whole segment hands it back committed.
    #[test]
    fn a_segment_commits_what_it_carves_and_its_chunk_remembers() {
        if !LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        let id = arena();
        // SAFETY: segments from our own exclusive arena, used by this thread
        // alone, freed empty.
        unsafe {
            // Start from a chunk with nothing committed, whatever an earlier
            // test left in it.
            let (p, _, _) = crate::arena::chunk_claim(id).expect("the arena's chunk");
            assert!(crate::arena::chunk_free_marked(p, false));
            let seg = segment_alloc(id).expect("segment from the arena");
            assert_eq!(
                (*seg).commit_end as usize,
                HEADER_SLICES,
                "claimed with more than its header"
            );
            let pg = carve_and_touch(seg, 3);
            assert_eq!(
                (*seg).commit_end,
                4,
                "the first carve commits max(need, double)"
            );
            let pg2 = carve_and_touch(seg, 1);
            assert_eq!((*seg).commit_end, 8, "committed past need by doubling");
            span_free(seg, pg);
            span_free(seg, pg2);
            segment_free(seg).expect("free");

            // The chunk remembers the committed prefix, and only that.
            let (p, _, got) = crate::arena::chunk_claim_part(id).expect("the chunk came back");
            assert_eq!(p, seg.cast(), "the arena has one chunk");
            assert_eq!(
                got,
                8 * SEGMENT_SLICE_SIZE,
                "the chunk did not keep its tenant's committed prefix"
            );
            assert!(crate::arena::chunk_release_part(p, got, false));
            // And the next tenant takes it as committed: no commit to carve
            // inside it, every byte of it writable.
            let before = crate::os::test_hooks::committed_bytes();
            let seg = segment_alloc(id).expect("a tenant of the prefix");
            assert_eq!((*seg).commit_end, 8, "the prefix was not taken over");
            let pg = carve_and_touch(seg, 7);
            assert_eq!(
                crate::os::test_hooks::committed_bytes(),
                before,
                "the committed prefix was committed again"
            );
            span_free(seg, pg);
            segment_free(seg).expect("free");
            // A segment with a purged span in it hands its chunk back with
            // nothing recorded (its holes are not tracked on the chunk).
            let seg = segment_alloc(id).expect("a tenant with a hole");
            let pg = carve_and_touch(seg, 2);
            (*seg).purged_any = true;
            span_free(seg, pg);
            segment_free(seg).expect("free");
            let (p, _, got) = crate::arena::chunk_claim_part(id).expect("the chunk came back");
            assert_eq!(
                got, 0,
                "a chunk with a hole came back with a committed prefix"
            );
            assert!(crate::arena::chunk_free_marked(p, false));

            // The whole segment, carved: the chunk returns committed in full,
            // and the next tenant commits nothing.
            let seg = segment_alloc(id).expect("second tenant");
            let pg = carve_and_touch(seg, USABLE_SLICES);
            assert_eq!((*seg).commit_end as usize, SLICES_PER_SEGMENT);
            span_free(seg, pg);
            segment_free(seg).expect("free");
            let seg = segment_alloc(id).expect("third tenant");
            assert_eq!(
                (*seg).commit_end as usize,
                SLICES_PER_SEGMENT,
                "a fully committed chunk was committed again"
            );
            segment_free(seg).expect("free");
            let (p, _, committed) = crate::arena::chunk_claim(id).expect("the chunk came back");
            assert!(committed, "an untouched tenant lost the chunk's commit");
            // Leave it uncommitted for the next test, as a fresh arena would be.
            assert!(crate::arena::chunk_free_marked(p, false));
        }
    }

    /// A refused frontier commit is a failed span: nothing is carved, the
    /// committed prefix is unchanged, the failure is counted, and the next
    /// attempt with commit available succeeds; a refused doubled range falls
    /// back to exactly the slices needed.
    #[test]
    fn a_refused_frontier_commit_is_a_failed_span() {
        if !LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        let id = arena();
        // SAFETY: as above.
        unsafe {
            let seg = segment_alloc(id).expect("segment from the arena");
            let (cursor, end) = ((*seg).next_free_slice, (*seg).commit_end);
            let failures = crate::stats::commit_failures();
            fail_next_commits(2);
            let (pg, _) = span_alloc(seg, 2);
            fail_next_commits(0);
            assert!(pg.is_null(), "a span was carved over uncommitted memory");
            assert_eq!((*seg).next_free_slice, cursor, "the cursor moved");
            assert_eq!((*seg).commit_end, end, "the committed prefix moved");
            assert_eq!((*seg).used_pages, 0);
            assert!(
                crate::stats::commit_failures() > failures,
                "the refusal was not counted"
            );

            // With commit available the span is carved. Then one refusal of
            // a carve that would commit past its need (slices 2..4 for a
            // need of 3): the doubled range fails, exactly `need` succeeds.
            let pg = carve_and_touch(seg, 1);
            assert_eq!((*seg).commit_end, 2);
            fail_next_commits(1);
            let pg2 = carve_and_touch(seg, 1);
            fail_next_commits(0);
            assert_eq!(
                (*seg).commit_end,
                3,
                "the fallback commits exactly what is needed"
            );
            span_free(seg, pg);
            span_free(seg, pg2);
            segment_free(seg).expect("free");
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod purge_delay_tests {
    use super::*;
    use crate::types::MEDIUM_PAGE_SLICES;

    /// One exclusive reserve-only arena of one chunk (see `lazy_commit_tests`).
    fn arena() -> i32 {
        static ID: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        *ID.get_or_init(|| {
            crate::arena::reserve_os_memory_ex(SEGMENT_SIZE, false, false, true)
                .expect("reserve-only arena")
        })
    }

    /// A purge candidate (`MEDIUM_PAGE_SLICES + 1` slices) freed between two
    /// live spans, so it cannot merge, under `purge_delay = delay_ms`.
    /// Returns (segment, the candidate's slot index, the two pins).
    ///
    /// # Safety
    /// The caller holds the options lock and frees everything it is given.
    unsafe fn freed_candidate(delay_ms: i64) -> (*mut Segment, usize, [*mut Page; 2]) {
        let n = MEDIUM_PAGE_SLICES + 1;
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            let seg = segment_alloc(arena()).expect("segment");
            let (a, _) = span_alloc(seg, 1);
            let (v, _) = span_alloc(seg, n);
            let (b, _) = span_alloc(seg, 1);
            assert!(!a.is_null() && !v.is_null() && !b.is_null());
            // Live, as the page layer would mark them: `span_free` reads a
            // zero `block_size` on a neighbour as a free span to merge.
            for pg in [a, v, b] {
                (*pg).block_size = SEGMENT_SLICE_SIZE;
            }
            ptr::write_bytes((*v).area, 0x5A, n * SEGMENT_SLICE_SIZE);
            let idx = page_index(seg, v);
            crate::options::set(15, delay_ms);
            assert_eq!(span_free(seg, v), 0, "a delayed purge ran at once");
            (seg, idx, [a, b])
        }
    }

    /// # Safety
    /// As [`freed_candidate`]'s results.
    unsafe fn release(seg: *mut Segment, pins: [*mut Page; 2]) {
        crate::options::set(15, -1);
        // SAFETY: the pins are live spans of `seg`, freed once; then empty.
        unsafe {
            for p in pins {
                span_free(seg, p);
            }
            segment_free(seg).expect("free");
        }
    }

    /// Freed under a delay, the span is scheduled, not purged, and a reuse
    /// inside the window takes it back unpurged: no refault.
    #[test]
    fn a_span_reused_inside_the_delay_is_not_purged() {
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers.
        unsafe {
            let (seg, idx, pins) = freed_candidate(60_000);
            assert_ne!((*seg).purge_expire, 0, "no deadline was set");
            assert!(!(*seg).pages[idx].purged);
            let (v, _) = span_alloc(seg, MEDIUM_PAGE_SLICES + 1);
            assert_eq!(page_index(seg, v), idx, "the freed span was not reused");
            assert!(!(*v).purged, "a span reused inside the window was purged");
            (*v).block_size = SEGMENT_SLICE_SIZE;
            assert_eq!(
                purge_scheduled(seg, None),
                0,
                "a reused span is not a candidate"
            );
            span_free(seg, v);
            release(seg, pins);
        }
    }

    /// Once the deadline has passed, a purge pass purges the candidate and
    /// clears the deadline; before it, an unforced pass does nothing and a
    /// forced one purges at once.
    #[test]
    #[cfg_attr(miri, ignore)] // real time: the mock prim's clock counts calls
    fn an_expired_deadline_purges_and_a_forced_pass_does_not_wait() {
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers.
        unsafe {
            let (seg, idx, pins) = freed_candidate(1);
            std::thread::sleep(std::time::Duration::from_millis(5));
            assert_eq!(purge_scheduled(seg, Some(crate::prim::clock_now())), 1);
            assert!(
                (*seg).pages[idx].purged,
                "the expired candidate was not purged"
            );
            assert_eq!((*seg).purge_expire, 0, "the deadline was not cleared");
            release(seg, pins);

            let (seg, idx, pins) = freed_candidate(60_000);
            let now = crate::prim::clock_now();
            assert_eq!(
                purge_scheduled(seg, Some(now)),
                0,
                "purged before its deadline"
            );
            assert!(!(*seg).pages[idx].purged);
            assert_eq!(purge_scheduled(seg, None), 1, "a forced pass waited");
            assert!((*seg).pages[idx].purged);
            release(seg, pins);
        }
    }

    /// The deadline passing does not purge a span freed a moment ago: only a
    /// span free for the whole delay is due. A is freed, the delay passes, B
    /// is freed in the same segment: A is purged, B is not, and the deadline
    /// is re-armed for B.
    #[test]
    #[cfg_attr(miri, ignore)] // real time: the mock prim's clock counts calls
    fn an_expired_deadline_spares_a_span_freed_just_now() {
        let _g = crate::arena::adopt_tests::lock();
        let n = MEDIUM_PAGE_SLICES + 1;
        // SAFETY: a segment of our own exclusive arena, this thread only;
        // every span is freed once and the segment freed empty.
        unsafe {
            let seg = segment_alloc(arena()).expect("segment");
            let mut spans = [ptr::null_mut(); 5]; // pin, A, pin, B, pin
            for (k, slot) in spans.iter_mut().enumerate() {
                let (pg, _) = span_alloc(seg, if k % 2 == 1 { n } else { 1 });
                assert!(!pg.is_null());
                (*pg).block_size = SEGMENT_SLICE_SIZE;
                *slot = pg;
            }
            let (ia, ib) = (page_index(seg, spans[1]), page_index(seg, spans[3]));
            crate::options::set(15, 2);
            assert_eq!(span_free(seg, spans[1]), 0);
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert_eq!(span_free(seg, spans[3]), 1, "the expired A was not purged");
            assert!(
                (*seg).pages[ia].purged,
                "A, free past the delay, was not purged"
            );
            assert!(!(*seg).pages[ib].purged, "B, freed just now, was purged");
            assert_ne!(
                (*seg).purge_expire,
                0,
                "the deadline was not re-armed for B"
            );
            crate::options::set(15, -1);
            for k in [0, 2, 4] {
                span_free(seg, spans[k]);
            }
            segment_free(seg).expect("free");
        }
    }

    /// The loop the delay exists for, through the heap: a 1 MiB buffer freed
    /// and allocated again 200 times under a 10 s delay purges nothing (under
    /// `purge_delay = 0` every free purged and every reuse refaulted), and a
    /// forced collect afterwards still gives the span back.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes per round: too slow under miri
    fn a_large_buffer_loop_under_a_delay_never_purges_until_collected() {
        use crate::alloc::{collect, free, malloc, stats};
        let _g = crate::arena::adopt_tests::lock();
        let size = (MEDIUM_PAGE_SLICES + 8) * SEGMENT_SLICE_SIZE;
        if size > crate::types::LARGE_OBJ_SIZE_MAX {
            return; // a huge block in this geometry: released, not purged
        }
        crate::options::set(15, 10_000);
        let pin = malloc(64);
        let before = stats().purges;
        for i in 0..200u8 {
            let p = malloc(size);
            assert!(!p.is_null());
            // SAFETY: a live block of `size` bytes, freed once.
            unsafe {
                p.write_bytes(i, size);
                free(p);
            }
        }
        assert_eq!(stats().purges, before, "the loop purged under a delay");
        collect(true);
        assert!(
            stats().purges > before,
            "a forced collect did not purge the span"
        );
        crate::options::set(15, -1);
        // SAFETY: live, freed once.
        unsafe { free(pin) };
    }

    /// The same loop for a huge buffer (a dedicated segment, released to the
    /// arena on every free): under a delay its chunks go back pending and
    /// resident, so 20 rounds purge nothing; a forced collect then purges
    /// them through the arena pass.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes per round: too slow under miri
    fn a_huge_buffer_loop_under_a_delay_never_purges_until_collected() {
        use crate::alloc::{collect, free, malloc, stats};
        let _g = crate::arena::adopt_tests::lock();
        let size = crate::types::LARGE_OBJ_SIZE_MAX + SEGMENT_SIZE / 2;
        crate::options::set(15, 10_000);
        let before = stats().purges;
        for i in 0..20u8 {
            let p = malloc(size);
            assert!(!p.is_null());
            assert!(
                crate::arena::owns(p),
                "setup: the huge block is not arena memory"
            );
            // SAFETY: a live block of `size` bytes, freed once; one byte per
            // OS page is enough to make it resident.
            unsafe {
                let mut o = 0;
                while o < size {
                    p.add(o).write(i);
                    o += 4096;
                }
                free(p);
            }
        }
        assert_eq!(stats().purges, before, "the huge loop purged under a delay");
        collect(true);
        assert!(
            stats().purges > before,
            "a forced collect did not purge the chunks"
        );
        crate::options::set(15, -1);
    }
}

#[cfg(all(test, feature = "std"))]
mod free_slot_tests {
    use super::*;
    use crate::alloc::{collect, free, malloc, stats};
    use crate::types::{MEDIUM_OBJ_SIZE_MAX, MEDIUM_PAGE_SLICES};

    /// A medium page full of `bs`-byte blocks, every byte written, then all
    /// freed but the first (the pin). `None` when this geometry has no such
    /// page (the block would not be medium, or not span two OS pages).
    fn pinned_page(bs: usize) -> Option<Vec<*mut u8>> {
        let page_bytes = MEDIUM_PAGE_SLICES * SEGMENT_SLICE_SIZE;
        if bs > MEDIUM_OBJ_SIZE_MAX || bs < 2 * os::page_size() {
            return None;
        }
        let first = malloc(bs);
        assert!(!first.is_null());
        // As many as the page holds: `reserved`, not `page_bytes / bs`,
        // because `blockmap` keeps its map after the blocks.
        // SAFETY: a page lookup on a live block.
        let k = unsafe { (*page_of(segment_of(first), first)).reserved as usize };
        assert!(k <= page_bytes / bs);
        let mut blocks = vec![first];
        blocks.extend((1..k).map(|_| malloc(bs)));
        let seg = segment_of(blocks[0]);
        // SAFETY: live blocks of `bs` bytes; page lookups on live blocks.
        unsafe {
            let pg = page_of(seg, blocks[0]);
            assert!(
                blocks
                    .iter()
                    .all(|&b| !b.is_null() && page_of(segment_of(b), b) == pg),
                "setup: the blocks did not share one page"
            );
            for &b in &blocks {
                b.write_bytes(0xAB, bs);
            }
            for &b in &blocks[1..] {
                free(b);
            }
        }
        Some(blocks)
    }

    /// One live block pins a medium page; a forced collect gives back every
    /// other slot's pages past the first, once, and the slots stay usable.
    #[test]
    fn a_pinned_medium_page_gives_back_its_free_slots() {
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, 0);
        let bs = 32 * 1024;
        let Some(blocks) = pinned_page(bs) else {
            crate::options::set(15, -1);
            return;
        };
        let before = stats().purges;
        collect(true);
        let purged = stats().purges - before;
        assert!(
            purged as usize >= blocks.len() - 1,
            "{purged} of {} free slots purged",
            blocks.len() - 1
        );
        // Linux and macOS give back zero pages; Windows' MEM_RESET leaves
        // the contents undefined, so only the count is checked there.
        // (miri's mock prim keeps contents too.)
        #[cfg(all(unix, not(miri)))]
        if crate::options::is_enabled(5) {
            for &b in &blocks[1..] {
                // SAFETY: the slot is free but still mapped and accessible:
                // the purge keeps it so, which is what this reads.
                let tail = unsafe { b.add(bs - 1).read_volatile() };
                assert_eq!(tail, 0, "a purged slot kept its contents");
            }
        }
        let before = stats().purges;
        collect(true);
        assert_eq!(stats().purges, before, "a purged slot was purged again");
        // The slots are ordinary free blocks: allocate and fill them all.
        let again: Vec<*mut u8> = (1..blocks.len()).map(|_| malloc(bs)).collect();
        // Every one comes back from the pinned page, i.e. the free list
        // survived the purge whole. A purge that reached a block's first OS
        // page would zero its link on Linux and end the list there: the
        // slots past it would leak and these would come from a new page.
        let mut sorted = again.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), again.len(), "a slot was handed out twice");
        // SAFETY: page lookups on live blocks.
        unsafe {
            let pg = page_of(segment_of(blocks[0]), blocks[0]);
            assert!(
                again.iter().all(|&b| page_of(segment_of(b), b) == pg),
                "a purged slot was lost from the free list"
            );
        }
        // SAFETY: live blocks, each written in full and freed once.
        unsafe {
            for &b in &again {
                assert!(!b.is_null());
                b.write_bytes(0xCD, bs);
                assert_eq!(b.add(bs - 1).read(), 0xCD);
            }
            for &b in again.iter().chain(&blocks[..1]) {
                free(b);
            }
        }
        crate::options::set(15, -1);
    }

    /// Under a positive delay an unforced collect only stamps a free slot;
    /// a later one past the delay purges it; a forced one never waits.
    #[test]
    #[cfg_attr(miri, ignore)] // real time: the mock prim's clock counts calls
    fn a_free_slot_waits_out_the_delay() {
        let _g = crate::arena::adopt_tests::lock();
        let bs = 16 * 1024;
        crate::options::set(15, 60_000);
        let Some(blocks) = pinned_page(bs) else {
            crate::options::set(15, -1);
            return;
        };
        let before = stats().purges;
        collect(false);
        assert_eq!(
            stats().purges,
            before,
            "an unforced collect purged inside the delay"
        );
        crate::options::set(15, 2);
        std::thread::sleep(std::time::Duration::from_millis(20));
        collect(false);
        let purged = stats().purges - before;
        assert!(
            purged as usize >= blocks.len() - 1,
            "only {purged} slots purged after the delay"
        );
        crate::options::set(15, -1);
        // SAFETY: the pin is live, freed once.
        unsafe { free(blocks[0]) };
    }

    /// Purging off: the free slots are left alone.
    #[test]
    fn no_slot_is_purged_with_purging_off() {
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, -1);
        let Some(blocks) = pinned_page(32 * 1024) else {
            return;
        };
        let before = stats().purges;
        collect(true);
        assert_eq!(stats().purges, before);
        // SAFETY: the pin is live, freed once.
        unsafe { free(blocks[0]) };
    }
}

/// Issue 63: what a segment commits, and when it gives memory back.
#[cfg(all(test, feature = "std"))]
mod commit_footprint_tests {
    use super::*;
    use crate::os::test_hooks::{committed_bytes, fail_next_commits};
    use crate::types::MEDIUM_PAGE_SLICES;

    /// One exclusive reserve-only arena of one chunk (see `lazy_commit_tests`).
    fn arena() -> i32 {
        static ID: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        *ID.get_or_init(|| {
            crate::arena::reserve_os_memory_ex(SEGMENT_SIZE, false, false, true)
                .expect("reserve-only arena")
        })
    }

    /// Mark `pg` live the way the page layer would (`span_free` reads a zero
    /// `block_size` on a neighbour as a free span to merge) and write every
    /// byte of its first `slices` slices: an unbacked slice faults here.
    ///
    /// # Safety
    /// `pg` is a span this test owns, with at least `slices` slices backed.
    unsafe fn live_and_touch(pg: *mut Page, slices: usize, fill: u8) {
        // SAFETY: caller contract.
        unsafe {
            (*pg).block_size = SEGMENT_SLICE_SIZE;
            ptr::write_bytes((*pg).area, fill, slices * SEGMENT_SLICE_SIZE);
        }
    }

    /// A pinned span, a span of `n` slices purged while free, and a second
    /// pin, in that order from the segment's start.
    ///
    /// # Safety
    /// The caller holds the options lock and frees what it is given.
    unsafe fn purged_between_pins(n: usize) -> (*mut Segment, usize, [*mut Page; 2]) {
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            let seg = segment_alloc(arena()).expect("segment");
            let (a, _) = span_alloc(seg, 1);
            let (v, _) = span_alloc(seg, n);
            let (b, _) = span_alloc(seg, 1);
            assert!(!a.is_null() && !v.is_null() && !b.is_null());
            live_and_touch(a, 1, 1);
            live_and_touch(v, n, 2);
            live_and_touch(b, 1, 3);
            let idx = page_index(seg, v);
            crate::options::set(15, 0); // purge at once
            assert_eq!(span_free(seg, v), 1, "setup: the span was not purged");
            assert!((*seg).pages[idx].purged && !(*seg).pages[idx].partly);
            (seg, idx, [a, b])
        }
    }

    /// # Safety
    /// As [`purged_between_pins`]'s results, with every other span freed.
    unsafe fn release(seg: *mut Segment, pins: [*mut Page; 2]) {
        crate::options::set(15, -1);
        // SAFETY: the pins are live spans of `seg`, freed once; then empty.
        unsafe {
            for p in pins {
                span_free(seg, p);
            }
            segment_free(seg).expect("free");
        }
    }

    /// Taking two slices from a purged 40-slice span commits two slices. It
    /// used to re-commit all forty. The remainder stays purged, and is
    /// committed when it is taken in its turn.
    #[test]
    fn taking_part_of_a_purged_span_commits_only_what_is_taken() {
        if !LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers.
        unsafe {
            let (seg, idx, pins) = purged_between_pins(40);
            crate::options::set(15, -1); // nothing below purges by itself
            let before = committed_bytes();
            let (p, fresh) = span_alloc(seg, 2);
            assert_eq!(page_index(seg, p), idx, "first fit took another span");
            // Decommitted whole, so it reads as zero once committed again.
            assert_eq!(
                fresh,
                purge_zeroes(crate::options::is_enabled(5)),
                "a decommitted span's zero state was misreported"
            );
            assert_eq!(
                committed_bytes() - before,
                2 * SEGMENT_SLICE_SIZE,
                "the commit was not the two slices taken"
            );
            live_and_touch(p, 2, 4);
            let rest = &raw mut (*seg).pages[idx + 2];
            assert_eq!((*rest).slice_count, 38);
            assert!(
                (*rest).purged && !(*rest).partly,
                "the remainder lost its purged flag: it would be reused unbacked"
            );
            // The remainder, taken whole: committed now, and writable.
            let before = committed_bytes();
            let (q, _) = span_alloc(seg, 38);
            assert_eq!(page_index(seg, q), idx + 2);
            assert_eq!(committed_bytes() - before, 38 * SEGMENT_SLICE_SIZE);
            live_and_touch(q, 38, 5);
            span_free(seg, p);
            span_free(seg, q);
            release(seg, pins);
        }
    }

    /// A refused commit of the part taken is a failed span: null, and the
    /// span is still free and still flagged.
    #[test]
    fn a_refused_partial_recommit_is_a_failed_span() {
        if !LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers.
        unsafe {
            let (seg, idx, pins) = purged_between_pins(40);
            crate::options::set(15, -1);
            let used = (*seg).used_pages;
            // The free-list take, then the bump the heap would fall back to.
            fail_next_commits(1);
            let (p, _) = span_alloc(seg, 2);
            assert!(
                p.is_null() || page_index(seg, p) != idx,
                "took an unbacked span"
            );
            if !p.is_null() {
                // The first fit failed and the walk ended at the cursor.
                live_and_touch(p, 2, 6);
                span_free(seg, p);
            }
            assert_eq!((*seg).used_pages, used);
            let v = &raw mut (*seg).pages[idx];
            assert!((*v).purged, "a failed commit cleared the purged flag");
            assert_eq!((*v).block_size, 0, "the span is not free any more");
            assert_eq!((*v).slice_count, 40);
            fail_next_commits(0);
            let (p, _) = span_alloc(seg, 40);
            assert_eq!(page_index(seg, p), idx);
            live_and_touch(p, 40, 7);
            span_free(seg, p);
            release(seg, pins);
        }
    }

    /// A resident span that merges with a purged neighbour is flagged purged
    /// (reuse must re-commit) and `partly` (it is still a purge candidate).
    /// Without `partly` its memory stayed resident until the span was reused.
    #[test]
    fn a_resident_span_merged_with_a_purged_one_is_purged_later() {
        if !crate::OS_PAGES || USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers.
        unsafe {
            let (seg, idx, pins) = purged_between_pins(40);
            crate::options::set(15, -1);
            let (p, _) = span_alloc(seg, MEDIUM_PAGE_SLICES);
            assert_eq!(page_index(seg, p), idx);
            live_and_touch(p, MEDIUM_PAGE_SLICES, 8);
            // Freed under a long delay: scheduled, and merged with the purged
            // remainder to its right.
            crate::options::set(15, 60_000);
            assert_eq!(span_free(seg, p), 0, "a delayed purge ran at once");
            let v = &raw mut (*seg).pages[idx];
            assert_eq!((*v).slice_count, 40, "the spans did not merge");
            assert!((*v).purged, "the merge is not flagged for re-commit");
            assert!((*v).partly, "the merge is not a purge candidate");
            assert_ne!((*seg).purge_expire, 0, "no deadline was started");
            // Not due: nothing happens. Forced: the whole span goes.
            assert_eq!(purge_scheduled(seg, Some(crate::prim::clock_now())), 0);
            assert!((*v).partly);
            assert_eq!(purge_scheduled(seg, None), 1, "the candidate was skipped");
            assert!((*v).purged && !(*v).partly);
            assert_eq!((*seg).purge_expire, 0);
            // And it is usable: all forty slices, written.
            crate::options::set(15, -1);
            let (q, _) = span_alloc(seg, 40);
            assert_eq!(page_index(seg, q), idx);
            live_and_touch(q, 40, 9);
            span_free(seg, q);
            release(seg, pins);
        }
    }

    /// A lazily carved span has its first slice, says how many it has, and
    /// is committed further on request; what follows it in the segment is
    /// committed from the cursor, not from the old frontier.
    #[test]
    fn a_lazy_span_commits_as_it_is_asked_to() {
        if !PAGE_LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        let n = MEDIUM_PAGE_SLICES;
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let before = committed_bytes();
            let (p, _) = span_alloc_lazy(seg, n);
            assert!(!p.is_null());
            assert_eq!(
                (*p).lazy_end as usize * LAZY_UNIT,
                SEGMENT_SLICE_SIZE,
                "a fresh lazy span is one slice"
            );
            assert_eq!(committed_bytes() - before, SEGMENT_SLICE_SIZE);
            assert!((*seg).purged_any, "the hole is not recorded on the segment");
            live_and_touch(p, 1, 1);
            // Within what it has: nothing to do.
            let before = committed_bytes();
            assert!(page_commit_to(p, SEGMENT_SLICE_SIZE));
            assert_eq!(committed_bytes(), before);
            // One byte into the third slice: three slices.
            assert!(page_commit_to(p, 2 * SEGMENT_SLICE_SIZE + 1));
            assert_eq!((*p).lazy_end as usize * LAZY_UNIT, 3 * SEGMENT_SLICE_SIZE);
            assert_eq!(committed_bytes() - before, 2 * SEGMENT_SLICE_SIZE);
            live_and_touch(p, 3, 2);
            // A refusal changes nothing.
            fail_next_commits(1);
            assert!(!page_commit_to(p, n * SEGMENT_SLICE_SIZE));
            assert_eq!((*p).lazy_end as usize * LAZY_UNIT, 3 * SEGMENT_SLICE_SIZE);
            // The next span starts past the uncommitted tail and is backed.
            let before = committed_bytes();
            let (q, _) = span_alloc(seg, 2);
            assert_eq!(page_index(seg, q), page_index(seg, p) + n);
            assert!(
                committed_bytes() - before <= (2 + COMMIT_STEP_MAX_SLICES) * SEGMENT_SLICE_SIZE,
                "the bump committed the lazy span's tail with its own slices"
            );
            live_and_touch(q, 2, 3);
            // All of it.
            assert!(page_commit_to(p, n * SEGMENT_SLICE_SIZE));
            assert_eq!((*p).lazy_end, 0, "a whole span still reads as short");
            live_and_touch(p, n, 4);
            span_free(seg, p);
            span_free(seg, q);
            segment_free(seg).expect("free");
        }
    }

    /// A small page carved lazily has a quarter of its slice, doubles as it
    /// is asked for more, and leaves the next span its own commit.
    #[test]
    fn a_lazy_small_span_commits_a_unit_then_doubles() {
        if !PAGE_LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let before = committed_bytes();
            let (p, _) = span_alloc_lazy(seg, 1);
            assert!(!p.is_null());
            assert_eq!((*p).lazy_end, 1, "a fresh lazy small span is one unit");
            assert_eq!(committed_bytes() - before, LAZY_UNIT);
            assert!((*seg).purged_any, "the hole is not recorded on the segment");
            (*p).block_size = 64;
            ptr::write_bytes((*p).area, 1, LAZY_UNIT);
            // The next span is not this one's tail: it commits its own.
            let (q, _) = span_alloc(seg, 2);
            assert_eq!(page_index(seg, q), page_index(seg, p) + 1);
            live_and_touch(q, 2, 2);
            // One byte past the unit: doubled, not all.
            let before = committed_bytes();
            assert!(page_commit_to(p, LAZY_UNIT + 1));
            assert_eq!((*p).lazy_end, 2);
            assert_eq!(committed_bytes() - before, LAZY_UNIT);
            ptr::write_bytes((*p).area, 3, 2 * LAZY_UNIT);
            // A refusal changes nothing.
            fail_next_commits(1);
            assert!(!page_commit_to(p, 2 * LAZY_UNIT + 1));
            assert_eq!((*p).lazy_end, 2);
            // One byte more: the rest of the slice.
            assert!(page_commit_to(p, 2 * LAZY_UNIT + 1));
            assert_eq!((*p).lazy_end, 0, "a whole small span still reads as short");
            ptr::write_bytes((*p).area, 4, SEGMENT_SLICE_SIZE);
            // Freed whole, it is a backed span; freed short, it is not, and
            // taking it whole commits it.
            span_free(seg, p);
            let idx = page_index(seg, p);
            assert!(!(*seg).pages[idx].purged);
            let (p, _) = span_alloc(seg, 1);
            assert_eq!(page_index(seg, p), idx);
            live_and_touch(p, 1, 5);
            span_free(seg, p);
            span_free(seg, q);
            // A lazy small span over slices already committed is whole.
            let (r, _) = span_alloc_lazy(seg, 1);
            assert_eq!((*r).lazy_end, 0, "a committed slice was taken as short");
            live_and_touch(r, 1, 6);
            span_free(seg, r);
            segment_free(seg).expect("free");
        }
    }

    /// Through the heap: the first page of a small class commits as it
    /// fills, every block is writable to its last byte, and the class's
    /// later pages are whole from the start.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes
    fn a_small_class_fills_without_touching_unbacked_memory() {
        use crate::alloc::{free, malloc};
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, -1);
        // The largest small class, a middle one and a tiny one: sizes no
        // other test on this thread has used.
        for size in [crate::types::SMALL_OBJ_SIZE_MAX, 1_100, 48] {
            // Three pages' worth.
            let count = 3 * SEGMENT_SLICE_SIZE / size + 3;
            let mut blocks = Vec::with_capacity(count);
            for i in 0..count {
                let p = malloc(size);
                assert!(!p.is_null(), "size {size}: allocation {i} failed");
                // SAFETY: a live block of `size` bytes; its page is ours.
                unsafe {
                    p.write_bytes(i as u8, size);
                    let pg = page_of(segment_of(p), p);
                    let backed = match (*pg).lazy_end {
                        0 => (*pg).slice_count as usize * SEGMENT_SLICE_SIZE,
                        n => n as usize * LAZY_UNIT,
                    };
                    assert!(
                        (*pg).capacity as usize * (*pg).block_size <= backed,
                        "size {size}: block {i}: carved past {backed} committed bytes"
                    );
                    if i == 0 && (*pg).lazy_end != 0 {
                        assert!(
                            (*pg).capacity as usize * (*pg).block_size <= LAZY_UNIT,
                            "size {size}: the first trip carved past the first unit"
                        );
                    }
                }
                blocks.push(p);
            }
            if PAGE_LAZY_COMMIT {
                // SAFETY: live blocks; their page slots are this thread's.
                let (first, last) = unsafe {
                    (
                        (*page_of(segment_of(blocks[0]), blocks[0])).lazy_end,
                        (*page_of(segment_of(blocks[count - 1]), blocks[count - 1])).lazy_end,
                    )
                };
                assert_eq!(first, 0, "size {size}: a full page is still short");
                assert_eq!(last, 0, "size {size}: a later page of the class is lazy");
            }
            for (i, p) in blocks.iter().enumerate() {
                // SAFETY: live, `size` bytes, freed once.
                unsafe {
                    assert_eq!(p.read(), i as u8, "size {size}: block {i} was overwritten");
                    assert_eq!(p.add(size - 1).read(), i as u8);
                    free(*p);
                }
            }
        }
    }

    /// A large block is usable to the last byte of the size it reports, when
    /// it is carved, when it comes back from the one-span cache for a larger
    /// request of the same slice count, and when it grows in place.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes
    fn a_large_block_is_backed_to_its_reported_size() {
        use crate::alloc::{free, malloc, realloc, usable_size};
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, 10_000); // keep the one-span cache in play
        for size in [70_000usize, 200_001, (1 << 20) + 5, 3 * SEGMENT_SLICE_SIZE] {
            if size > crate::types::LARGE_OBJ_SIZE_MAX {
                continue;
            }
            let slices = size.div_ceil(SEGMENT_SLICE_SIZE);
            let p = malloc(size);
            assert!(!p.is_null());
            // SAFETY: live blocks, written within the size the allocator
            // reports for them, freed once.
            unsafe {
                let u = usable_size(p);
                assert!(u >= size && u <= slices * SEGMENT_SLICE_SIZE);
                p.write_bytes(1, u);
                if PAGE_LAZY_COMMIT && !size.is_multiple_of(SEGMENT_SLICE_SIZE) {
                    let pg = page_of(segment_of(p), p);
                    // Short only when carved fresh; a recycled span is whole.
                    if (*pg).lazy_end != 0 {
                        assert_eq!(u, crate::os::page_align_up(size));
                    }
                }
                // The cache: a lone large free, then a request for the last
                // byte of the same slice count.
                free(p);
                let bigger = slices * SEGMENT_SLICE_SIZE;
                let q = malloc(bigger);
                assert!(!q.is_null());
                assert!(usable_size(q) >= bigger);
                q.write_bytes(2, usable_size(q));
                // Growing by one byte at a time never lands on unbacked
                // memory, in place or moved.
                let mut r = malloc(size);
                assert!(!r.is_null());
                for extra in 1..=3 {
                    r = realloc(r, usable_size(r) + extra);
                    assert!(!r.is_null());
                    r.write_bytes(3, usable_size(r));
                }
                free(r);
                free(q);
            }
        }
        crate::options::set(15, -1);
    }

    /// A free span of two slices is purged when its delay runs out; one slice
    /// is not a candidate.
    #[test]
    fn a_two_slice_span_is_purged_and_one_slice_is_not() {
        if !crate::OS_PAGES || USABLE_SLICES < 64 || MEDIUM_PAGE_SLICES <= 2 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let mut spans = [ptr::null_mut(); 5];
            for (i, n) in [1usize, 2, 1, 1, 1].into_iter().enumerate() {
                let (p, _) = span_alloc(seg, n);
                assert!(!p.is_null());
                live_and_touch(p, n, i as u8);
                spans[i] = p;
            }
            let (two, one) = (page_index(seg, spans[1]), page_index(seg, spans[3]));
            crate::options::set(15, 60_000);
            assert_eq!(span_free(seg, spans[1]), 0);
            assert_ne!((*seg).purge_expire, 0, "two slices started no deadline");
            assert_eq!(span_free(seg, spans[3]), 0);
            assert_eq!(
                purge_scheduled(seg, None),
                1,
                "not exactly the two-slice span"
            );
            assert!((*seg).pages[two].purged);
            assert!(!(*seg).pages[one].purged, "a single slice was purged");
            crate::options::set(15, -1);
            for i in [0, 2, 4] {
                span_free(seg, spans[i]);
            }
            segment_free(seg).expect("free");
        }
    }

    /// A page freed while short is a free span that must be re-committed and
    /// can still be purged; taken again lazily it is short again, and taken
    /// whole it is backed whole.
    #[test]
    fn a_short_page_freed_is_recommitted_before_reuse() {
        if !PAGE_LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        let n = MEDIUM_PAGE_SLICES;
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let (a, _) = span_alloc(seg, 1);
            live_and_touch(a, 1, 1);
            let (p, _) = span_alloc_lazy(seg, n);
            let idx = page_index(seg, p);
            live_and_touch(p, 1, 2);
            let (b, _) = span_alloc(seg, 1);
            live_and_touch(b, 1, 3);
            assert_ne!((*p).lazy_end, 0);
            span_free(seg, p);
            let v = &raw mut (*seg).pages[idx];
            assert!(
                (*v).purged && (*v).partly,
                "a short span was freed as backed"
            );
            assert_eq!((*v).lazy_end, 0);
            // Lazily again: one slice, the rest for later.
            let (p, _) = span_alloc_lazy(seg, n);
            assert_eq!(page_index(seg, p), idx);
            assert_eq!((*p).lazy_end as usize * LAZY_UNIT, SEGMENT_SLICE_SIZE);
            assert!(!(*p).purged && !(*p).partly);
            live_and_touch(p, 1, 4);
            span_free(seg, p);
            // Whole: every slice written.
            let (p, _) = span_alloc(seg, n);
            assert_eq!(page_index(seg, p), idx);
            assert_eq!((*p).lazy_end, 0);
            live_and_touch(p, n, 5);
            span_free(seg, p);
            assert!(!(*v).purged, "a fully backed span was freed as short");
            // A forced purge takes a short span too.
            let (p, _) = span_alloc_lazy(seg, n);
            live_and_touch(p, 1, 6);
            crate::options::set(15, 60_000);
            span_free(seg, p);
            if crate::OS_PAGES {
                assert_eq!(purge_scheduled(seg, None), 1);
                assert!((*v).purged && !(*v).partly);
            }
            release(seg, [a, b]);
        }
    }

    /// Through the heap: a medium page commits as it fills, every block it
    /// hands out is writable to its last byte, and a refused commit along the
    /// way costs nothing but the page it was for.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes
    fn a_medium_page_fills_without_touching_unbacked_memory() {
        use crate::alloc::{free, malloc};
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, -1);
        // Every medium class boundary, and one in the middle.
        for size in [
            crate::types::SMALL_OBJ_SIZE_MAX + 1,
            20_000,
            40_000,
            crate::types::MEDIUM_OBJ_SIZE_MAX,
        ] {
            // Three pages' worth, so pages are carved, filled and left full.
            let count = 3 * MEDIUM_PAGE_SLICES * SEGMENT_SLICE_SIZE / size + 3;
            let mut blocks = Vec::with_capacity(count);
            for i in 0..count {
                if i == count / 2 {
                    fail_next_commits(1);
                }
                let p = malloc(size);
                assert!(!p.is_null(), "size {size}: allocation {i} failed");
                // SAFETY: a live block of `size` bytes.
                unsafe { p.write_bytes(i as u8, size) };
                blocks.push(p);
            }
            fail_next_commits(0);
            if PAGE_LAZY_COMMIT {
                // SAFETY: a live block; its page slot is this thread's.
                let short = unsafe { (*page_of(segment_of(blocks[0]), blocks[0])).lazy_end };
                assert_eq!(short, 0, "size {size}: a full page is still short");
            }
            for (i, p) in blocks.iter().enumerate() {
                // SAFETY: live, `size` bytes, freed once below.
                unsafe {
                    assert_eq!(p.read(), i as u8, "size {size}: block {i} was overwritten");
                    assert_eq!(p.add(size - 1).read(), i as u8);
                    free(*p);
                }
            }
        }
    }

    /// A medium page never has blocks carved past what it has committed, and
    /// its first trip carves no more than a slice.
    #[test]
    fn a_short_medium_page_carves_only_what_is_backed() {
        use crate::alloc::{free, malloc};
        if !PAGE_LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, -1);
        let size = 23_000;
        let mut blocks = Vec::new();
        for i in 0..12u8 {
            let p = malloc(size);
            assert!(!p.is_null());
            // SAFETY: a live block of `size` bytes; its page is this thread's.
            unsafe {
                p.write_bytes(i, size);
                let pg = page_of(segment_of(p), p);
                assert_eq!((*pg).slice_count as usize, MEDIUM_PAGE_SLICES);
                let backed = match (*pg).lazy_end {
                    0 => MEDIUM_PAGE_SLICES * SEGMENT_SLICE_SIZE,
                    n => n as usize * LAZY_UNIT,
                };
                assert!(
                    (*pg).capacity as usize * size <= backed,
                    "block {i}: {} blocks carved over {backed} committed bytes",
                    (*pg).capacity
                );
                if i == 0 && (*pg).lazy_end != 0 {
                    assert!(
                        (*pg).capacity as usize * size <= SEGMENT_SLICE_SIZE,
                        "the first trip carved past the first slice"
                    );
                }
            }
            blocks.push(p);
        }
        for p in blocks {
            // SAFETY: live, freed once.
            unsafe { free(p) };
        }
    }

    /// The heap's look (`purge_aged`) takes a span that is only partly
    /// backed, as the scheduled purge does, and spares a span younger than
    /// the age it is asked for.
    #[test]
    #[cfg_attr(miri, ignore)] // ages a span by sleeping: the mock clock does not move
    fn the_heaps_look_takes_a_partly_backed_span_and_spares_a_young_one() {
        if !crate::OS_PAGES || USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers.
        unsafe {
            let (seg, idx, pins) = purged_between_pins(40);
            crate::options::set(15, -1);
            let (p, _) = span_alloc(seg, MEDIUM_PAGE_SLICES);
            assert_eq!(page_index(seg, p), idx);
            live_and_touch(p, MEDIUM_PAGE_SLICES, 8);
            crate::options::set(15, 60_000);
            assert_eq!(span_free(seg, p), 0);
            let v = &raw mut (*seg).pages[idx];
            assert!(
                (*v).purged && (*v).partly,
                "setup: not a partly backed span"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            let now = crate::prim::clock_now();
            assert_eq!(
                purge_aged(seg, now, 1_000),
                0,
                "a span 5 ms old was taken as 1 s old"
            );
            assert!((*v).partly);
            assert_ne!(
                (*seg).purge_expire,
                0,
                "a candidate is left and the deadline is gone"
            );
            assert_eq!(
                purge_aged(seg, now, 1),
                1,
                "a partly backed span was skipped"
            );
            assert!((*v).purged && !(*v).partly);
            assert_eq!(
                (*seg).purge_expire,
                0,
                "nothing is left and the deadline still runs"
            );
            crate::options::set(15, -1);
            let (q, _) = span_alloc(seg, 40);
            assert_eq!(page_index(seg, q), idx);
            live_and_touch(q, 40, 9);
            span_free(seg, q);
            release(seg, pins);
        }
    }

    /// A second exclusive arena of one chunk, for the tests that put a heap
    /// of their own in it and destroy the heap when they are done.
    fn heap_arena() -> i32 {
        static ID: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        *ID.get_or_init(|| {
            crate::arena::reserve_os_memory_ex(SEGMENT_SIZE, false, false, true)
                .expect("reserve-only arena")
        })
    }

    /// A span purged by a decommit is reported zero when it is taken, and
    /// every byte of it is zero; its remainder keeps the state; a span that
    /// merged a written neighbour, or was purged by a reset, is not zero.
    #[test]
    fn a_decommitted_span_is_reported_zero_and_is() {
        if !DECOMMIT_ZEROES || USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: as documented on the helpers; spans are read within their
        // committed extent.
        unsafe {
            let (seg, idx, pins) = purged_between_pins(8);
            crate::options::set(15, -1);
            assert!(
                (*seg).pages[idx].free_is_zero,
                "a decommitted span is not marked zero"
            );
            let (p, fresh) = span_alloc(seg, 3);
            assert_eq!(page_index(seg, p), idx);
            assert!(fresh, "a decommitted span was reported recycled");
            for off in (0..3 * SEGMENT_SLICE_SIZE).step_by(509) {
                assert_eq!(
                    (*p).area.add(off).read(),
                    0,
                    "byte {off} of a zero span is not zero"
                );
            }
            let rest = &raw mut (*seg).pages[idx + 3];
            assert!((*rest).free_is_zero, "the remainder lost the zero state");
            live_and_touch(p, 3, 0x77);
            // Take the zero remainder too and write it; then free the first
            // span with an immediate decommit (zero again), and free the
            // written one, which merges into it from the RIGHT: the merged
            // span holds written memory and must not read as zero.
            let (r2, fresh) = span_alloc(seg, 5);
            assert_eq!(page_index(seg, r2), idx + 3);
            assert!(fresh, "the zero remainder was reported recycled");
            live_and_touch(r2, 5, 0x66);
            crate::options::set(15, 0);
            assert_eq!(span_free(seg, p), 1);
            crate::options::set(15, -1);
            assert!(
                (*seg).pages[idx].free_is_zero,
                "setup: the left span is not zero"
            );
            assert_eq!(span_free(seg, r2), 0);
            assert_eq!(
                (*seg).pages[idx].slice_count,
                8,
                "setup: the spans did not merge"
            );
            assert!(
                !(*seg).pages[idx].free_is_zero,
                "a written span came back zero"
            );
            let (q, fresh) = span_alloc(seg, 8);
            assert_eq!(page_index(seg, q), idx);
            assert!(!fresh, "a span holding written memory was reported zero");
            live_and_touch(q, 8, 1);
            // Purged by a reset (`purge_decommits` off): contents undefined.
            crate::options::set(5, 0);
            crate::options::set(15, 0);
            assert_eq!(span_free(seg, q), 1);
            assert!(
                !(*seg).pages[idx].free_is_zero,
                "a reset span was marked zero"
            );
            crate::options::set(5, 1);
            crate::options::set(15, -1);
            let (r, fresh) = span_alloc(seg, 8);
            assert!(!fresh, "a reset span was reported zero");
            live_and_touch(r, 8, 2);
            span_free(seg, r);
            release(seg, pins);
        }
    }

    /// A span carved as a large block of `bytes` bytes would be: short where
    /// spans commit short, whole elsewhere, live, and filled with `fill`.
    ///
    /// # Safety
    /// `seg` is a live segment this test owns.
    unsafe fn large(seg: *mut Segment, bytes: usize, fill: u8) -> *mut Page {
        let slices = bytes.div_ceil(SEGMENT_SLICE_SIZE);
        // SAFETY: caller contract.
        unsafe {
            let (p, _) = span_alloc_first(seg, slices, crate::os::page_align_up(bytes));
            assert!(!p.is_null());
            (*p).block_size = if (*p).lazy_end != 0 {
                crate::os::page_align_up(bytes)
            } else {
                slices * SEGMENT_SLICE_SIZE
            };
            (*p).reserved = 1;
            (*p).capacity = 1;
            (*p).used = 1;
            ptr::write_bytes((*p).area, fill, (*p).block_size);
            p
        }
    }

    /// The first `n` bytes of `p`'s block are all `fill`, and all of the
    /// block can be written.
    ///
    /// # Safety
    /// `p` is a live span this test owns, backed for its `block_size`.
    unsafe fn kept_and_writable(p: *mut Page, n: usize, fill: u8, refill: u8) {
        // SAFETY: caller contract.
        unsafe {
            let a = (*p).area;
            assert!((*p).block_size >= n);
            for off in [0, n / 2, n - 1] {
                assert_eq!(a.add(off).read(), fill, "byte {off} of the block was lost");
            }
            ptr::write_bytes(a, refill, (*p).block_size);
        }
    }

    /// A large block followed by the cursor grows where it is: the same
    /// page, more slices, its bytes kept, and the next span after it.
    #[test]
    fn a_large_block_grows_into_the_cursor() {
        if USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let (a, _) = span_alloc(seg, 1);
            live_and_touch(a, 1, 1);
            let size = 3 * SEGMENT_SLICE_SIZE - 5_000;
            let p = large(seg, size, 2);
            let idx = page_index(seg, p);
            let area = (*p).area;
            let grown = 6 * SEGMENT_SLICE_SIZE + 9_000;
            assert!(
                span_grow(seg, p, grown),
                "the cursor follows and it did not grow"
            );
            assert_eq!((*p).area, area);
            assert_eq!((*p).slice_count, 7);
            assert_eq!((*seg).next_free_slice as usize, idx + 7);
            assert!((*p).block_size >= grown);
            assert_eq!(
                slice_owner(seg, idx + 6),
                p,
                "a grown slice does not name its page"
            );
            kept_and_writable(p, size, 2, 3);
            // The span carved next starts after the grown one, and is backed.
            let (b, _) = span_alloc(seg, 2);
            assert_eq!(page_index(seg, b), idx + 7);
            live_and_touch(b, 2, 4);
            // Now a live span follows: no room, nothing changed.
            let before = ((*p).slice_count, (*p).block_size);
            assert!(!span_grow(seg, p, 9 * SEGMENT_SLICE_SIZE));
            assert_eq!(((*p).slice_count, (*p).block_size), before);
            kept_and_writable(p, grown, 3, 5);
            span_free(seg, b);
            span_free(seg, p);
            span_free(seg, a);
            segment_free(seg).expect("free");
        }
    }

    /// A refused commit is a block that did not grow, and is as it was.
    #[test]
    fn a_refused_commit_leaves_a_growing_block_as_it_was() {
        if !LAZY_COMMIT || USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let size = 3 * SEGMENT_SLICE_SIZE - 5_000;
            let p = large(seg, size, 2);
            let before = ((*p).slice_count, (*p).block_size, (*seg).next_free_slice);
            fail_next_commits(1);
            assert!(
                !span_grow(seg, p, 40 * SEGMENT_SLICE_SIZE),
                "grew over a refused commit"
            );
            fail_next_commits(0);
            assert_eq!(
                ((*p).slice_count, (*p).block_size, (*seg).next_free_slice),
                before
            );
            kept_and_writable(p, size, 2, 3);
            assert!(span_grow(seg, p, 40 * SEGMENT_SLICE_SIZE));
            kept_and_writable(p, size, 3, 4);
            span_free(seg, p);
            segment_free(seg).expect("free");
        }
    }

    /// A large block followed by a free span grows into it: a backed one is
    /// taken as it is, a purged one is committed for what is taken, and what
    /// is left stays a free span in the state it was in.
    #[test]
    fn a_large_block_grows_into_a_free_span() {
        if !LAZY_COMMIT || USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        for purged in [false, true] {
            // SAFETY: a segment of our own exclusive arena, this thread only.
            unsafe {
                crate::options::set(15, -1);
                let seg = segment_alloc(arena()).expect("segment");
                let size = 3 * SEGMENT_SLICE_SIZE;
                let p = large(seg, size, 2);
                let idx = page_index(seg, p);
                let (x, _) = span_alloc(seg, 10);
                live_and_touch(x, 10, 9);
                let (pin, _) = span_alloc(seg, 1);
                live_and_touch(pin, 1, 9);
                crate::options::set(15, if purged { 0 } else { -1 });
                assert_eq!(span_free(seg, x), usize::from(purged));
                crate::options::set(15, -1);
                // More than it and the block together hold: no growth, and
                // the free span is as it was.
                assert!(
                    !span_grow(seg, p, 14 * SEGMENT_SLICE_SIZE),
                    "grew into a free span too short for it"
                );
                assert_eq!((*p).slice_count, 3);
                let free = &raw mut (*seg).pages[idx + 3];
                assert_eq!(((*free).block_size, (*free).slice_count), (0, 10));
                // Into part of it.
                let before = committed_bytes();
                let grown = 5 * SEGMENT_SLICE_SIZE + 100;
                assert!(
                    span_grow(seg, p, grown),
                    "a free span follows and it did not grow"
                );
                assert_eq!((*p).slice_count, 6);
                let got = committed_bytes() - before;
                if purged {
                    assert!(
                        got >= grown - size && got <= 3 * SEGMENT_SLICE_SIZE,
                        "committed {got} bytes to take three slices of a purged span"
                    );
                } else {
                    assert_eq!(got, 0, "a backed neighbour was committed again");
                }
                let rest = &raw mut (*seg).pages[idx + 6];
                assert_eq!((*rest).block_size, 0, "the remainder is not a free span");
                assert_eq!((*rest).slice_count, 7);
                assert_eq!((*rest).purged, purged, "the remainder changed state");
                assert_eq!(slice_owner(seg, idx + 5), p);
                kept_and_writable(p, size, 2, 3);
                // Into all of the rest: no remainder, and the pin is next.
                assert!(span_grow(seg, p, 13 * SEGMENT_SLICE_SIZE));
                assert_eq!((*p).slice_count, 13);
                assert_eq!(page_index(seg, pin), idx + 13);
                kept_and_writable(p, grown, 3, 4);
                // And no further.
                assert!(!span_grow(seg, p, 14 * SEGMENT_SLICE_SIZE));
                kept_and_writable(p, 13 * SEGMENT_SLICE_SIZE, 4, 5);
                span_free(seg, p);
                span_free(seg, pin);
                segment_free(seg).expect("free");
            }
        }
    }

    /// A block carved short grows inside its own last slice by committing
    /// more of it.
    #[test]
    fn a_short_large_block_grows_inside_its_last_slice() {
        if !PAGE_LAZY_COMMIT {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        // SAFETY: a segment of our own exclusive arena, this thread only.
        unsafe {
            crate::options::set(15, -1);
            let seg = segment_alloc(arena()).expect("segment");
            let p = large(seg, 70_000, 2);
            assert_ne!((*p).lazy_end, 0, "setup: the block is not short");
            let (pin, _) = span_alloc(seg, 1);
            live_and_touch(pin, 1, 9);
            let before = committed_bytes();
            assert!(span_grow(seg, p, 100_000));
            assert_eq!((*p).slice_count, 2);
            assert_eq!((*p).block_size, crate::os::page_align_up(100_000));
            assert_eq!(
                committed_bytes() - before,
                crate::os::page_align_up(100_000) - crate::os::page_align_up(70_000)
            );
            assert_ne!((*p).lazy_end, 0);
            kept_and_writable(p, 70_000, 2, 3);
            assert!(span_grow(seg, p, 2 * SEGMENT_SLICE_SIZE));
            assert_eq!((*p).lazy_end, 0, "a whole span still reads as short");
            kept_and_writable(p, 100_000, 3, 4);
            assert!(
                !span_grow(seg, p, 2 * SEGMENT_SLICE_SIZE + 1),
                "grew into a live span"
            );
            span_free(seg, p);
            span_free(seg, pin);
            segment_free(seg).expect("free");
        }
    }

    /// Through `realloc`: a large block at the cursor of its heap's segment
    /// keeps its address as it grows, and every byte.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes
    fn realloc_grows_a_large_block_where_it_is() {
        use crate::alloc::{heap_malloc, realloc, usable_size};
        if USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, -1);
        // A heap of its own in an arena of its own: its first large block is
        // carved at the cursor of a fresh segment.
        let h = crate::init::create_heap(0, true, heap_arena());
        // SAFETY: the heap is this thread's; blocks are written within their
        // sizes and die with the heap.
        unsafe {
            let mut size = 100_000;
            let p = heap_malloc(h, size);
            assert!(!p.is_null());
            p.write_bytes(7, size);
            let mut q = p;
            for round in 0..6u8 {
                let bigger = size * 2 + 123;
                q = realloc(q, bigger);
                assert_eq!(q, p, "round {round}: a block at the cursor moved to grow");
                assert!(usable_size(q) >= bigger);
                assert_eq!(q.read(), 7 + round);
                assert_eq!(q.add(size - 1).read(), 7 + round);
                q.write_bytes(8 + round, bigger);
                size = bigger;
            }
            crate::init::heap_destroy(h);
        }
    }

    /// Only the thread that owns a block's segment may reshape its span: a
    /// `realloc` from another thread moves the block, as it always did.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes, and a second thread
    fn realloc_from_another_thread_moves_a_large_block() {
        use crate::alloc::{free, heap_malloc, realloc};
        if USABLE_SLICES < 64 {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        crate::options::set(15, -1);
        let h = crate::init::create_heap(0, true, heap_arena());
        let size = 100_000;
        // SAFETY: the heap is this thread's; the block is live until the
        // other thread's `realloc` takes it over, and that thread frees what
        // it gets back.
        unsafe {
            let p = heap_malloc(h, size);
            assert!(!p.is_null());
            p.write_bytes(7, size);
            let addr = p.addr();
            let moved = std::thread::spawn(move || {
                let p = core::ptr::with_exposed_provenance_mut::<u8>(addr);
                let q = realloc(p, 3 * size);
                assert!(!q.is_null());
                assert_eq!(q.read(), 7);
                assert_eq!(q.add(size - 1).read(), 7);
                let moved = q.addr() != addr;
                free(q);
                moved
            })
            .join()
            .expect("the other thread");
            let _ = p.expose_provenance();
            assert!(
                moved,
                "another thread grew a block in a segment it does not own"
            );
            crate::init::heap_destroy(h);
        }
    }

    /// Two large blocks freed in a row, so the second is not kept as the
    /// one-span cache and its span is retired and scheduled.
    fn retire_a_large_span(size: usize) {
        use crate::alloc::{free, malloc};
        let a = malloc(size);
        let b = malloc(size);
        assert!(!a.is_null() && !b.is_null());
        // SAFETY: live blocks of `size` bytes, freed once.
        unsafe {
            a.write_bytes(1, size);
            b.write_bytes(2, size);
            free(a);
            free(b);
        }
    }

    /// A heap that freed large spans and went on to other work gives them
    /// back when it carves a span, once it has seen them free for a whole
    /// delay. Before, that took another large free in the same segment or
    /// 10,000 generic trips.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes, and sleeps
    fn a_heap_purges_what_it_has_seen_free_for_a_delay() {
        use crate::alloc::{free, malloc, stats};
        if !crate::OS_PAGES {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        let size = 24 * SEGMENT_SLICE_SIZE;
        if size > crate::types::LARGE_OBJ_SIZE_MAX {
            return;
        }
        crate::options::set(15, 1);
        retire_a_large_span(size);
        let before = stats().purges;
        std::thread::sleep(std::time::Duration::from_millis(20));
        // A fresh page of a class this thread has not touched: one span
        // carve, no large free, no collect. The heap sees the span free.
        let p = malloc(3_333);
        assert!(!p.is_null());
        assert_eq!(
            stats().purges,
            before,
            "purged at first sight: a span freed before a pause is the one a loop takes back"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
        // Another class, another carve: free then, free now, a delay apart.
        let q = malloc(5_555);
        assert!(!q.is_null());
        assert!(
            stats().purges > before,
            "a span left free across two looks a delay apart was not purged"
        );
        crate::options::set(15, -1);
        // SAFETY: live, freed once.
        unsafe {
            free(p);
            free(q);
        }
    }

    /// The loop the observation rule exists for: free, pause longer than the
    /// delay, take the same memory back. Nothing is purged, so nothing is
    /// refaulted, however many rounds it runs.
    #[test]
    #[cfg_attr(miri, ignore)] // megabytes of writes, and sleeps
    fn a_loop_that_pauses_and_reuses_purges_nothing() {
        use crate::alloc::{free, malloc, stats};
        if !crate::OS_PAGES {
            return;
        }
        let _g = crate::arena::adopt_tests::lock();
        let size = 24 * SEGMENT_SLICE_SIZE;
        if size > crate::types::LARGE_OBJ_SIZE_MAX {
            return;
        }
        crate::options::set(15, 2);
        let pin = malloc(64);
        // The first round carves; the rest reuse what it freed.
        retire_a_large_span(size);
        let before = stats().purges;
        for round in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(12));
            retire_a_large_span(size);
            assert_eq!(
                stats().purges,
                before,
                "round {round}: memory about to be reused was purged"
            );
        }
        crate::options::set(15, -1);
        // SAFETY: live, freed once.
        unsafe { free(pin) };
    }
}
