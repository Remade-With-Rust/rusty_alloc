//! Arenas v1 (M6 subset of upstream `arena.c`): pre-reserved OS regions carved
//! into SEGMENT-sized chunks that segment alloc/free recycles instead of
//! round-tripping the OS. Upstream arenas allocate at slice granularity; ours
//! are segment-granular (32 MiB chunks) — sufficient for the §5.9 API and the
//! `disallow_os_alloc` / programmatic-memory use cases; slice-granular arenas
//! are a post-v1 refinement.
//!
//! Chunk state is three atomic bitmaps: `used` (allocation), `dirty`
//! (ever-used → its memory is NOT zero — feeds the segment zero-tracking) and
//! `committed` (the chunk may be touched; a reserve-only arena commits each
//! chunk the first time it is claimed).

use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};

/// Word type of the chunk bitmaps.
///
/// `u32`, not `u64`: a bitmap's word width is a FREE CHOICE — the same total
/// bits either way — and 32-bit RISC-V (ESP32-C3/C6) and Xtensa (ESP32-S3)
/// have no 64-bit atomic at all. This is the one CORRECTNESS-path 64-bit
/// atomic the crate had (P3 of `docs/plans/small-metal.md`, §2.2), and
/// narrowing it keeps the claim/verify loop lock-free rather than routing it
/// through `portable-atomic`'s fallback lock.
type BitWord = u32;
type AtomicBitWord = AtomicU32;
/// Bits per bitmap word.
const WORD_BITS: usize = BitWord::BITS as usize;

use crate::os;
use crate::types::SEGMENT_SIZE;

const MAX_ARENAS: usize = 32;
const MAX_CHUNKS: usize = 1024; // 32 GiB per arena at 32 MiB chunks

/// One reserved region.
pub struct Arena {
    /// Base pointer (SEGMENT_SIZE-aligned). A POINTER, not an address:
    /// chunk derivation keeps provenance and the region stays reachable
    /// (the M4 reachability-follows-pointers lesson, recaught here by miri).
    pub base: *mut u8,
    /// Usable size in bytes at REGISTRATION (whole chunks). Adoption may
    /// extend an arena in place afterwards; the LIVE geometry is tracked by
    /// `chunks_live` and reported by [`arena_area`]. Kept as a plain public
    /// field deliberately: no pub fn returns an `Arena` (the table is
    /// private), so this field is unreachable from outside the crate and
    /// changing its shape would be a semver break with no beneficiary —
    /// cargo-semver-checks flagged exactly that when these briefly became
    /// private atomics.
    pub size: usize,
    /// Chunk count at registration. Same note as `size`.
    pub chunks: usize,
    /// LIVE chunk count: the registration value plus any in-place extensions
    /// by [`adopt_os_block`]. Atomic because extension races the lock-free
    /// scans: new chunks' `dirty` bits are published BEFORE the enlarged
    /// count (`Release`/`Acquire`), so a scanner that observes the count
    /// observes their state too; one holding the old value merely misses the
    /// new chunks for one scan. Every internal reader derives the live byte
    /// size as `chunks_live * SEGMENT_SIZE` rather than reading `size`.
    chunks_live: AtomicUsize,
    /// Only heaps created with this arena id may allocate from it.
    pub exclusive: bool,
    /// We own the mapping (false for `mi_manage_os_memory` memory).
    pub owned: bool,
    /// Advisory NUMA node (recorded; placement lands post-v1).
    pub numa_node: i32,
    used: [AtomicBitWord; MAX_CHUNKS / WORD_BITS],
    dirty: [AtomicBitWord; MAX_CHUNKS / WORD_BITS],
    /// The chunk's memory is committed in full. Clear in a reserve-only arena
    /// until a claim commits it (`commit_claimed`); set from the start for
    /// memory that arrives committed. A Normal segment claims its chunk
    /// without committing it and commits its slices as it carves them, so it
    /// returns the chunk with the bit cleared unless it ended fully committed
    /// and unpurged ([`chunk_free_marked`]). A free chunk with its bit set is
    /// usable as-is.
    committed: [AtomicBitWord; MAX_CHUNKS / WORD_BITS],
    /// The chunk was returned under a positive `purge_delay` and is still
    /// resident: [`purge_due`] purges it once it has stayed free for the
    /// delay. A bit left set on a chunk that was claimed again is stale and
    /// harmless: the pass skips chunks in use, and a purge of a free chunk is
    /// always safe.
    purge_pending: [AtomicBitWord; MAX_CHUNKS / WORD_BITS],
    /// When each pending chunk was returned, in wrapping milliseconds of
    /// `prim::clock_now` (as a free span's stamp in `segment`).
    freed_ms: [AtomicU32; MAX_CHUNKS],
    /// Wrapping milliseconds at which the earliest pending chunk falls due; 0
    /// when none is pending.
    purge_due_ms: AtomicU32,
    /// For a free chunk whose `committed` bit is clear: how many 4 KiB pages
    /// from its base are committed all the same, 0 when none are known to
    /// be. A Normal segment commits from its base as it carves, so the chunk
    /// it returns has a committed prefix, and the next tenant need not
    /// commit it again ([`chunk_claim_part`], [`chunk_release_part`]).
    /// Written only by the holder of the chunk's `used` bit.
    part: [AtomicU32; MAX_CHUNKS],
}

/// Milliseconds of `prim::clock_now`, wrapping in `u32`, never 0 (0 marks
/// "nothing pending" in [`Arena::purge_due_ms`]).
fn now_ms() -> u32 {
    ((crate::prim::clock_now() / 1_000_000) as u32).max(1)
}

/// The `purge_delay` option in milliseconds for the wrapping compares.
fn delay_ms() -> u32 {
    crate::options::get(15).clamp(0, i64::from(u32::MAX / 4)) as u32
}

/// Arm `a`'s deadline for `due` unless an earlier one is already armed.
impl Arena {
    /// The live chunk count, bounded by the tables' length.
    ///
    /// It never exceeds `MAX_CHUNKS` (registration and in-place extension
    /// both refuse more), but an atomic load says nothing to the optimiser,
    /// so every bitmap index derived from it carried a bounds check and a
    /// branch to `panic_bounds_check`: eleven of the panic sites an
    /// `Allocator` method can reach were these. The `min` is one compare and
    /// a conditional move per call, and it states the bound once.
    #[inline(always)]
    fn live_chunks(&self) -> usize {
        self.chunks_live.load(Ordering::Acquire).min(MAX_CHUNKS)
    }
}

fn arm(a: &Arena, due: u32) {
    let due = due.max(1);
    let mut cur = a.purge_due_ms.load(Ordering::Acquire);
    loop {
        // "Earlier" in wrapping time: `due` is before `cur` when `cur - due`
        // is a small forward distance.
        if cur != 0 && cur.wrapping_sub(due) > u32::MAX / 2 {
            return;
        }
        match a
            .purge_due_ms
            .compare_exchange_weak(cur, due, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return,
            Err(c) => cur = c,
        }
    }
}

/// Set bits `from..to` of a chunk bitmap.
fn set_bits(map: &[AtomicBitWord], from: usize, to: usize) {
    for j in from..to {
        // `get`, not `[]`: no bounds-check panic on an allocator path
        // (`tools/no-unwind-scan.sh`). The caller's range is in the map.
        if let Some(w) = map.get(j / WORD_BITS) {
            w.fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
        }
    }
}

/// Make chunks `start..start + n` of `a`, which the caller has just claimed,
/// usable: commit them if any is not committed yet. On failure the claim is
/// released and false returned.
///
/// The caller holds the run's `used` bits, so no other thread reads or writes
/// these `committed` bits until the run is freed.
///
/// # Safety
/// `a` is a live descriptor and `start..start + n` lies inside its live
/// chunks.
unsafe fn commit_claimed(a: *mut Arena, start: usize, n: usize) -> bool {
    // SAFETY: forwarded contract.
    unsafe { commit_claimed_part(a, start, n, n * SEGMENT_SIZE).is_some() }
}

/// [`commit_claimed`] for a tenant that will use only the run's first
/// `bytes` bytes (a huge block): where the run is not committed already,
/// only that much is committed, and only the chunks it covers whole are
/// marked. Returns how many bytes from the run's start are sure to be
/// committed, which is all of it when it was committed already; `None` when
/// the OS refuses (the claim is then released).
///
/// # Safety
/// As [`commit_claimed`]; `0 < bytes <= n * SEGMENT_SIZE`, a multiple of the
/// OS page size.
unsafe fn commit_claimed_part(
    a: *mut Arena,
    start: usize,
    n: usize,
    bytes: usize,
) -> Option<usize> {
    let whole = n * SEGMENT_SIZE;
    if !crate::OS_PAGES {
        return Some(whole); // memory there is committed whatever the bits say
    }
    // The run's end, bounded by the tables' length for the optimiser (the
    // contract already puts it inside the arena's live chunks; see
    // `Arena::live_chunks`).
    let end = start.saturating_add(n).min(MAX_CHUNKS);
    // SAFETY: live descriptor (caller contract).
    let all = unsafe {
        (start..end).all(|j| {
            (*a).committed[j / WORD_BITS].load(Ordering::Acquire) & (1 << (j % WORD_BITS)) != 0
        })
    };
    if all {
        return Some(whole);
    }
    let bytes = bytes.min(whole);
    // What the run already has committed from its start: the chunks marked
    // committed, then the prefix stamped on the first that is not
    // (`chunk_release_prefix`, `chunk_release_part`). A stamp only ever
    // UNDER-states (a purge that decommits clears it; a release that does
    // not know clears it), so committing from here never skips a page that
    // needs it. Only the missing part is committed, and nothing at all when
    // the last tenant left enough: a huge block freed and allocated again at
    // the same size used to commit its whole reach every time
    // (`bench/os-census.sh`, huge 40 MiB x50: commit=51 -> 1).
    // SAFETY: live descriptor (caller contract); `j < end <= MAX_CHUNKS`.
    let have = unsafe {
        let mut have = 0usize;
        for j in start..end {
            if (*a).committed[j / WORD_BITS].load(Ordering::Acquire) & (1 << (j % WORD_BITS)) != 0 {
                have += SEGMENT_SIZE;
            } else {
                have += (*a).part[j].load(Ordering::Relaxed) as usize * 4096;
                break;
            }
        }
        have
    };
    if have >= bytes {
        return Some(have.min(whole));
    }
    // SAFETY: the run lies inside the arena's reservation (caller contract)
    // and is ours alone while its `used` bits are set. Committing a chunk
    // that already is committed keeps its contents on both platforms.
    unsafe {
        let p = (*a).base.add(start * SEGMENT_SIZE);
        if os::commit(p.add(have), bytes - have).is_err() {
            for j in start..end {
                (*a).used[j / WORD_BITS].fetch_and(!(1 << (j % WORD_BITS)), Ordering::AcqRel);
            }
            return None;
        }
        set_bits(
            &(*a).committed,
            start,
            (start + bytes / SEGMENT_SIZE).min(end),
        );
    }
    Some(bytes)
}

static ARENAS: [AtomicPtr<Arena>; MAX_ARENAS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_ARENAS];
static ARENA_COUNT: AtomicUsize = AtomicUsize::new(0);

/// The first arena's descriptor, in static storage.
///
/// Every process registers an arena at its first allocation (the default 1
/// GiB reservation), and its descriptor was one more committed OS mapping:
/// a `VirtualAlloc` (an `mmap` on Unix) at every start, rounded up to whole
/// pages: 12 KiB of commit for an ~8.6 KB struct (`bench/os-census.sh`,
/// startup: reserve=3 -> 2). A zeroed static is the same zeroed memory with
/// no call, and charges only its own size. Only the first: a second static
/// would be charged to every process that never grows an arena, a memory
/// trade for a call most processes never make.
///
/// Hosted targets only. A firmware's region is counted in single kilobytes
/// (`docs/plans/finished/small-metal.md`) and a wasm module's statics are
/// initial linear memory, so there every descriptor keeps its own pages.
mod first_descriptor {
    use super::Arena;

    #[cfg(all(any(unix, windows), not(miri)))]
    mod imp {
        use super::Arena;
        use core::cell::UnsafeCell;
        use core::mem::MaybeUninit;
        use core::sync::atomic::{AtomicBool, Ordering};

        struct Slot(UnsafeCell<MaybeUninit<Arena>>);
        // SAFETY: the slot is handed to one registration at a time (`TAKEN`)
        // and is then shared exactly as an OS-mapped descriptor is: through
        // `ARENAS`, whose fields are atomics or written before publication.
        unsafe impl Sync for Slot {}

        static SLOT: Slot = Slot(UnsafeCell::new(MaybeUninit::zeroed()));
        static TAKEN: AtomicBool = AtomicBool::new(false);

        pub(super) fn take() -> Option<*mut Arena> {
            TAKEN
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
                .then(|| SLOT.0.get().cast::<Arena>())
        }

        /// # Safety
        /// `a` came from [`take`] and was never published.
        pub(super) unsafe fn give_back(a: *mut Arena) {
            // Zeroed again, so the next `take` hands out fresh memory as
            // the contract says.
            // SAFETY: per contract nothing else can reach `a`.
            unsafe { a.write_bytes(0, 1) };
            TAKEN.store(false, Ordering::Release);
        }
    }

    #[cfg(not(all(any(unix, windows), not(miri))))]
    mod imp {
        use super::Arena;

        pub(super) fn take() -> Option<*mut Arena> {
            None
        }

        /// # Safety
        /// Never called: [`take`] never hands one out.
        pub(super) unsafe fn give_back(_: *mut Arena) {}
    }

    /// The static descriptor, zeroed, if no registration holds it.
    pub(super) fn take() -> Option<*mut Arena> {
        imp::take()
    }

    /// Return the static descriptor from a registration that failed.
    ///
    /// # Safety
    /// `a` came from [`take`] and was never published.
    pub(super) unsafe fn give_back(a: *mut Arena) {
        // SAFETY: forwarded contract.
        unsafe { imp::give_back(a) }
    }
}

/// Register a region as an arena. `base` must be SEGMENT_SIZE-aligned and
/// `size` a whole number of chunks; `committed` says the whole region is
/// committed already. Returns the arena id.
fn arena_register(
    base: *mut u8,
    size: usize,
    exclusive: bool,
    owned: bool,
    numa_node: i32,
    committed: bool,
) -> Result<i32, ()> {
    let chunks = size / SEGMENT_SIZE;
    if chunks == 0 || chunks > MAX_CHUNKS || !base.addr().is_multiple_of(SEGMENT_SIZE) {
        return Err(());
    }
    // Arena descriptor lives in static storage (the first) or its own OS pages
    // (the rest); never in the allocator.
    let (a, desc): (*mut Arena, Option<os::OsBlock>) = match first_descriptor::take() {
        Some(a) => (a, None),
        None => {
            let d = os::alloc_aligned(core::mem::size_of::<Arena>(), os::page_size(), true, false)
                .map_err(|_| ())?;
            (d.ptr.cast(), Some(d))
        }
    };
    // SAFETY: fresh zeroed memory either way (a zeroed static nobody else has
    // claimed, or a fresh mapping); the bitmap words' zero bit-pattern is
    // valid, so only the scalar fields need writing.
    unsafe {
        (*a).base = base;
        (*a).size = size;
        (*a).chunks = chunks;
        (*a).chunks_live.store(chunks, Ordering::Release);
        (*a).exclusive = exclusive;
        (*a).owned = owned;
        (*a).numa_node = numa_node;
        if crate::OS_PAGES && committed {
            set_bits(&(*a).committed, 0, chunks);
        }
    }
    // CAS so `ARENA_COUNT` never exceeds `MAX_ARENAS` (no transient `ARENAS[32]`
    // window for `arena_area`, and the overflow path frees the descriptor
    // instead of leaking it).
    loop {
        let id = ARENA_COUNT.load(Ordering::Acquire);
        if id >= MAX_ARENAS {
            match desc {
                Some(d) => {
                    // SAFETY: `d` is the descriptor mapping allocated above
                    // and never published (no `ARENAS` slot names it).
                    let _ = unsafe { os::free(d) };
                }
                // SAFETY: `a` is the static descriptor `take` handed out
                // above, never published.
                None => unsafe { first_descriptor::give_back(a) },
            }
            return Err(());
        }
        if ARENA_COUNT
            .compare_exchange(id, id + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            ARENAS[id].store(a, Ordering::Release);
            return Ok(id as i32);
        }
    }
}

/// `mi_reserve_os_memory_ex`: reserve fresh OS memory as an arena, committed
/// up front when `commit` is set, else chunk by chunk as segments claim it.
/// Returns the arena id.
#[allow(clippy::result_unit_err)] // C error-code mapping at the FFI edge
pub fn reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
) -> Result<i32, ()> {
    // A fixed-region target has no OS to reserve from; an arena there could
    // only be carved out of the one region and would serve the same bytes
    // through one more table -- and a range managed from outside would carve
    // its chunks on absolute segment boundaries, where this target's segments
    // stride from the region's base (`crate::FIXED_REGION`). Refused, so the
    // arena layer -- its 32-slot registry, the chunk scan on every segment
    // allocation, the reserve-on-miss path -- has no reachable entry and
    // leaves the image (`firmware-what-is-left.md` §3).
    if crate::FIXED_REGION {
        return Err(());
    }
    // Unsatisfiable size (e.g. usize::MAX) is Err, not `chunks * SEGMENT_SIZE`
    // overflow (OH-rusty_alloc-12).
    let chunks = size.div_ceil(SEGMENT_SIZE);
    let Some(total) = chunks.checked_mul(SEGMENT_SIZE) else {
        return Err(());
    };
    // Uncommitted, the reservation charges nothing: on Linux it is PROT_NONE +
    // MAP_NORESERVE, outside the overcommit heuristic, and on Windows it is
    // MEM_RESERVE, outside the commit limit. Until 2.3.0 it was always
    // committed, so the 1 GiB default arena charged 1 GiB of commit to every
    // process on Windows (measured: 1027 MiB with a 4 MiB working set) and a
    // Linux box with about 1 GiB of RAM refused it outright
    // (`__vm_enough_memory`) and logged a line at every process start.
    // An arena holds its memory for the life of the process, so a plain
    // reservation need not be trimmed to its aligned part (the registration
    // failure below is the one path that frees it, and leaves at most one
    // segment's worth of address space reserved).
    let b = if commit || allow_large {
        os::alloc_aligned(total, SEGMENT_SIZE, commit, allow_large)
    } else {
        os::reserve_aligned_forever(total, SEGMENT_SIZE)
    }
    .map_err(|_| ())?;
    match arena_register(b.ptr, total, exclusive, true, -1, commit) {
        Ok(id) => Ok(id),
        Err(()) => {
            // SAFETY: `b` is the reservation made two lines up; a refused
            // register never recorded it, so nothing else can reach it.
            let _ = unsafe { os::free(b) };
            Err(())
        }
    }
}

/// `mi_manage_os_memory_ex`: adopt caller-provided memory (never freed by us).
/// The SEGMENT_SIZE-aligned interior is used; ragged edges are ignored.
#[allow(clippy::result_unit_err)] // C error-code mapping at the FFI edge
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "mirrors mi_manage_os_memory_ex's C signature 1:1; grouping the \
              flags into a struct would break the ABI parity this crate exists for"
)]
pub fn manage_os_memory_ex(
    start: *mut u8,
    size: usize,
    _is_committed: bool,
    _is_large: bool,
    _is_zero: bool,
    numa_node: i32,
    exclusive: bool,
) -> Result<i32, ()> {
    // As `reserve_os_memory_ex`: no arenas on a one-region target.
    if crate::FIXED_REGION {
        return Err(());
    }
    // Null / overflowing ranges are Err, not `addr + size` debug overflow or a
    // registry covering the address space (OH-rusty_alloc-15). Whether the
    // range is real memory is the OS's answer (`range_is_reserved`, below),
    // not an address floor's.
    if start.is_null() {
        return Err(());
    }
    let Some(end) = start.addr().checked_add(size) else {
        return Err(());
    };
    let Some(lo_raw) = start.addr().checked_add(SEGMENT_SIZE - 1) else {
        return Err(());
    };
    let lo_addr = lo_raw & !(SEGMENT_SIZE - 1);
    let hi = end & !(SEGMENT_SIZE - 1);
    if hi <= lo_addr {
        return Err(());
    }
    let lo = start.with_addr(lo_addr);
    let span = hi - lo_addr;
    // A window we already named is live heap, not caller memory
    // (OH-rusty_alloc-202). An unmapped lie must not become an arena
    // (OH-rusty_alloc-201) — the next default malloc would write a Segment
    // there.
    if crate::segment_map::contains(lo) || !crate::os::range_is_reserved(lo, span) {
        return Err(());
    }
    // Conservative: treat managed memory as dirty (not-zero) — the dirty
    // bitmap starts clear, so mark it at first alloc instead; simplest is to
    // pre-mark every chunk dirty.
    // Caller memory is taken as committed (the C API's `is_committed` is not
    // honoured): the arena never commits what it does not own.
    let id = arena_register(lo, hi - lo_addr, exclusive, false, numa_node, true)?;
    let a = ARENAS[id as usize].load(Ordering::Acquire);
    // SAFETY: freshly registered arena descriptor.
    unsafe {
        let chunks = (*a).live_chunks();
        for w in 0..chunks.div_ceil(WORD_BITS) {
            let bits = if (w + 1) * WORD_BITS <= chunks {
                BitWord::MAX
            } else {
                ((1 as BitWord) << (chunks % WORD_BITS)) - 1
            };
            (*a).dirty[w].store(bits, Ordering::Relaxed);
        }
    }
    Ok(id)
}

/// Whether reserving a large default arena up front pays for itself.
///
/// **False on wasm — but not for the reason a first reading suggests.** The
/// arena plays two roles: it is a cheap ADDRESS-SPACE RESERVATION that keeps
/// segment churn off the OS, and it is the FREE LIST that `segment_free` /
/// `huge_free` return chunks to. On wasm the first role is actively harmful —
/// `memory.grow` backs every byte immediately, so a 1 GiB "reservation" costs
/// 1 GiB of real linear memory before the first `malloc` returns (measured by
/// `bench/wasm-selftest.mjs`: 1056.06 MiB -> 64.00 MiB, 6.79 ms -> 1.75 ms).
/// The second role is INDISPENSABLE there: `prim::free` is a no-op, so the
/// arena is the only recycling layer that exists, and v1.1.4 shipped with
/// both roles disabled — every freed segment reached the no-op `free` and
/// 32 MiB of linear memory became permanently unreachable, one whole segment
/// per >16 MiB alloc/free cycle (measured: 20 cycles of one 20 MiB `Vec`
/// leaked exactly +640 MiB).
///
/// So on wasm the default arena stays OFF and the free-list role is served
/// incrementally instead: [`adopt_os_block`] registers each OS-allocated
/// block as arena chunks at the moment it is FREED, growing the recyclable
/// pool to the workload's peak footprint and never beyond it — no up-front
/// commit, no leak. Upstream reaches for a milder lever (`arena.c` divides
/// the reserve by 4 where virtual reserve is unsupported); adopt-on-free
/// dominates both.
const DEFAULT_ARENA_PAYS: bool = !cfg!(all(target_arch = "wasm32", not(miri)));

/// Reserve ANOTHER default-sized arena (`mi_option_arena_reserve`, 1 GiB by
/// default), called when every existing arena is full — this is what keeps
/// segment churn off the OS (without it, malloc-large pays a
/// VirtualAlloc/munmap round-trip per cycle, measured 3–4× slower on the
/// Tier-A gate).
///
/// Returns true when the caller should rescan the arena table. Until v1.1.4
/// this was one-shot behind a `TRIED` flag: the FIRST miss reserved the
/// default arena and every later exhaustion fell through to raw OS segments
/// forever — correct but 3–4× slower on exactly the workloads arenas exist
/// for, and the flag was a swap on EVERY chunk_alloc. Now reserving is
/// miss-driven: the fast path pays nothing, and a workload that outgrows one
/// reserve gets another (upstream does the same; `MAX_ARENAS` bounds the
/// total). A failed reserve latches off so an OOM-adjacent process does not
/// hammer the OS on every allocation.
fn reserve_default_arena_on_miss() -> bool {
    // 0 = idle, 1 = a thread is reserving, 2 = failed permanently.
    static RESERVE: AtomicUsize = AtomicUsize::new(0);
    if !DEFAULT_ARENA_PAYS {
        return false;
    }
    let reserve = crate::options::get_size(23); // arena_reserve (KiB-scaled)
    if reserve < SEGMENT_SIZE {
        return false;
    }
    match RESERVE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            let ok = reserve_os_memory_ex(reserve, false, false, false).is_ok();
            RESERVE.store(if ok { 0 } else { 2 }, Ordering::Release);
            ok
        }
        Err(1) => {
            // Another thread is reserving right now: wait it out, then rescan
            // — its fresh arena serves this miss too. Do NOT reserve again.
            while RESERVE.load(Ordering::Acquire) == 1 {
                core::hint::spin_loop();
            }
            RESERVE.load(Ordering::Acquire) == 0
        }
        Err(_) => false,
    }
}

/// Allocate one chunk, committed. `restrict_id >= 0` → only that arena; else
/// any NON-exclusive arena (reserving the default arena on first miss).
/// Returns (chunk ptr, chunk-is-zero).
pub fn chunk_alloc(restrict_id: i32) -> Option<(*mut u8, bool)> {
    chunk_alloc_ex(restrict_id, true).map(|(p, zero, _)| (p, zero))
}

/// Claim one chunk WITHOUT committing it, for a Normal segment, which commits
/// its slices as it carves them (`segment::LAZY_COMMIT`). Returns (chunk ptr,
/// chunk-is-zero, chunk-is-committed-in-full); the caller commits whatever it
/// touches unless the last is true.
pub fn chunk_claim(restrict_id: i32) -> Option<(*mut u8, bool, bool)> {
    chunk_alloc_ex(restrict_id, false).map(|(p, zero, got)| (p, zero, got == SEGMENT_SIZE))
}

/// [`chunk_claim`] returning how many bytes from the chunk's base are
/// committed: all of it, none, or the prefix its last tenant left
/// ([`chunk_release_part`]). The caller commits what it touches past that.
pub fn chunk_claim_part(restrict_id: i32) -> Option<(*mut u8, bool, usize)> {
    chunk_alloc_ex(restrict_id, false)
}

fn chunk_alloc_ex(restrict_id: i32, commit: bool) -> Option<(*mut u8, bool, usize)> {
    // No arenas on a one-region target: every segment comes straight from the
    // region. Folding this here is what removes the registry scan from the
    // segment-allocation path on a chip.
    if crate::FIXED_REGION {
        return None;
    }
    if restrict_id < 0 && crate::options::is_enabled(27) {
        return None; // disallow_arena_alloc
    }
    match chunk_alloc_inner(restrict_id, commit) {
        Ok(Some(r)) => return Some(r),
        // The OS refused to commit a claimed chunk. Another reservation would
        // be refused the same way at its first claim, so stop here rather
        // than reserve up to MAX_ARENAS more on the way to the same answer.
        Err(CommitRefused) => return None,
        Ok(None) => {}
    }
    // Exhausted (or empty) table. An exclusive-arena heap gets no default
    // arena; otherwise reserve one more and rescan once.
    if restrict_id >= 0 || !reserve_default_arena_on_miss() {
        return None;
    }
    chunk_alloc_inner(restrict_id, commit).ok().flatten()
}

/// A claimed chunk could not be committed; the claim was released.
struct CommitRefused;

#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
fn chunk_alloc_inner(
    restrict_id: i32,
    commit: bool,
) -> Result<Option<(*mut u8, bool, usize)>, CommitRefused> {
    let n = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
    for id in 0..n {
        if restrict_id >= 0 && id != restrict_id as usize {
            continue;
        }
        let a = ARENAS[id].load(Ordering::Acquire);
        if a.is_null() {
            continue;
        }
        // SAFETY: arena descriptors are live for the process.
        unsafe {
            if restrict_id < 0 && (*a).exclusive {
                continue;
            }
            let chunks = (*a).live_chunks();
            let words = chunks.div_ceil(WORD_BITS);
            for w in 0..words {
                loop {
                    let cur = (*a).used[w].load(Ordering::Acquire);
                    let limit = if (w + 1) * WORD_BITS <= chunks {
                        WORD_BITS
                    } else {
                        chunks % WORD_BITS
                    };
                    let free_bits = !cur
                        & if limit == WORD_BITS {
                            BitWord::MAX
                        } else {
                            ((1 as BitWord) << limit) - 1
                        };
                    if free_bits == 0 {
                        break;
                    }
                    let bit = free_bits.trailing_zeros() as usize;
                    if (*a).used[w]
                        .compare_exchange_weak(
                            cur,
                            cur | (1 << bit),
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                    {
                        continue;
                    }
                    let idx = w * WORD_BITS + bit;
                    // Before the dirty bit: a refused commit leaves the chunk
                    // untouched, and still zero.
                    // Bytes committed from the base: all, or the prefix the
                    // last tenant recorded (a full commit supersedes it).
                    let committed = if commit {
                        if !commit_claimed(a, idx, 1) {
                            return Err(CommitRefused);
                        }
                        SEGMENT_SIZE
                    } else if (*a).committed[w].load(Ordering::Acquire) & (1 << bit) != 0 {
                        SEGMENT_SIZE
                    } else {
                        (*a).part[idx].load(Ordering::Relaxed) as usize * 4096
                    };
                    let was_dirty =
                        (*a).dirty[w].fetch_or(1 << bit, Ordering::AcqRel) & (1 << bit) != 0;
                    let p = (*a).base.add(idx * SEGMENT_SIZE);
                    return Ok(Some((p, !was_dirty, committed)));
                }
            }
        }
    }
    Ok(None)
}

static MULTI_LOCK: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Allocate `n` CONTIGUOUS chunks (huge blocks). Single spinlock for the
/// multi-bit search; the single-chunk path stays lock-free.
#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
pub fn chunk_alloc_n(restrict_id: i32, n: usize) -> Option<(*mut u8, bool)> {
    chunk_alloc_n_part(restrict_id, n, n.saturating_mul(SEGMENT_SIZE)).map(|(p, zero, _)| (p, zero))
}

/// [`chunk_alloc_n`] for a tenant that will use only the first `bytes` bytes
/// of the run: a run that is not committed already has only that much
/// committed. The third value is how many bytes from the start are sure to
/// be committed (all of the run when it already was).
pub fn chunk_alloc_n_part(
    restrict_id: i32,
    n: usize,
    bytes: usize,
) -> Option<(*mut u8, bool, usize)> {
    if crate::FIXED_REGION {
        return None;
    }
    if n == 0 {
        // Zero chunks is None, not `run == 0` on a used bit handing out a
        // pointer with no claim (OH-rusty_alloc-22).
        return None;
    }
    if n == 1 {
        return chunk_alloc(restrict_id).map(|(p, zero)| (p, zero, SEGMENT_SIZE));
    }
    if restrict_id < 0 && crate::options::is_enabled(27) {
        return None;
    }
    match chunk_alloc_n_inner(restrict_id, n, bytes) {
        Ok(Some(r)) => return Some(r),
        Err(CommitRefused) => return None, // as in `chunk_alloc`
        Ok(None) => {}
    }
    // A fresh default arena is `arena_reserve` (1 GiB) rounded up to whole
    // chunks, as `reserve_os_memory_ex` reserves it: a longer run can never
    // come from it. Reserving one anyway cost a descriptor and a reservation
    // per such allocation (`bench/os-census.sh`, huge 2 GiB x3: two of every
    // five reserves), took an arena slot for good (`MAX_ARENAS`), and the
    // request went to the OS regardless.
    if restrict_id >= 0
        || n > crate::options::get_size(23).div_ceil(SEGMENT_SIZE)
        || !reserve_default_arena_on_miss()
    {
        return None;
    }
    chunk_alloc_n_inner(restrict_id, n, bytes).ok().flatten()
}

#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
fn chunk_alloc_n_inner(
    restrict_id: i32,
    n: usize,
    bytes: usize,
) -> Result<Option<(*mut u8, bool, usize)>, CommitRefused> {
    while MULTI_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let result = (|| {
        let count = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
        for id in 0..count {
            if restrict_id >= 0 && id != restrict_id as usize {
                continue;
            }
            let a = ARENAS[id].load(Ordering::Acquire);
            if a.is_null() {
                continue;
            }
            // SAFETY: live descriptor; index arithmetic bounded by chunks.
            unsafe {
                if restrict_id < 0 && (*a).exclusive {
                    continue;
                }
                let chunks = (*a).live_chunks();
                if n > chunks {
                    continue;
                }
                let mut run = 0usize;
                let mut idx = 0usize;
                // The bitmap word under the cursor, loaded once per word, not
                // once per bit: the scan was an atomic load per chunk, ~166 Ir
                // per huge allocation (`docs/opps.md` vein census). A cached
                // word only steers the scan; every claim below is verified
                // against the live word, so a stale copy cannot double-assign.
                let mut cur_w = usize::MAX;
                let mut used_w: BitWord = 0;
                while idx < chunks {
                    let w = idx / WORD_BITS;
                    if w != cur_w {
                        cur_w = w;
                        used_w = (*a).used[w].load(Ordering::Acquire);
                        if used_w == BitWord::MAX {
                            // Nothing free in this word: the run ends here.
                            run = 0;
                            idx = (w + 1) * WORD_BITS;
                            continue;
                        }
                    }
                    let bit = used_w & (1 << (idx % WORD_BITS));
                    run = if bit == 0 { run + 1 } else { 0 };
                    if run == n {
                        let start = idx + 1 - n;
                        // A run inside ONE word is claimed with one `fetch_or`
                        // of its mask (and its dirty bits with another), not
                        // one locked RMW per chunk for each. Same contract as
                        // the per-chunk path below: on conflict, roll back
                        // exactly the bits this claim set and rescan past the
                        // lowest conflicting chunk.
                        if start / WORD_BITS == w {
                            let lo = start % WORD_BITS;
                            let ones: BitWord = if n >= WORD_BITS {
                                BitWord::MAX
                            } else {
                                ((1 as BitWord) << n) - 1
                            };
                            let mask = ones << lo;
                            let prev = (*a).used[w].fetch_or(mask, Ordering::AcqRel);
                            if prev & mask != 0 {
                                (*a).used[w].fetch_and(!(mask & !prev), Ordering::AcqRel);
                                run = 0;
                                idx = w * WORD_BITS + (prev & mask).trailing_zeros() as usize + 1;
                                cur_w = usize::MAX; // reload the live word
                                continue;
                            }
                            let Some(got) = commit_claimed_part(a, start, n, bytes) else {
                                return Err(CommitRefused);
                            };
                            let dirty_prev = (*a).dirty[w].fetch_or(mask, Ordering::AcqRel);
                            let p = (*a).base.add(start * SEGMENT_SIZE);
                            return Ok(Some((p, dirty_prev & mask == 0, got)));
                        }
                        // CLAIM-AND-VERIFY. MULTI_LOCK excludes other
                        // multi-chunk claims but NOT the lock-free
                        // single-chunk path, which can take one of these
                        // chunks between our scan and our claim. fetch_or
                        // reports the previous bit: on conflict, roll back
                        // exactly what we claimed and rescan past the thief.
                        // Without this, two segments land on ONE address —
                        // the parallel-test corruption found in M8.
                        let mut conflict = None;
                        for j in start..=idx {
                            let prev = (*a).used[j / WORD_BITS]
                                .fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
                            if prev & (1 << (j % WORD_BITS)) != 0 {
                                conflict = Some(j);
                                break;
                            }
                        }
                        if let Some(c) = conflict {
                            for j in start..c {
                                (*a).used[j / WORD_BITS]
                                    .fetch_and(!(1 << (j % WORD_BITS)), Ordering::AcqRel);
                            }
                            run = 0;
                            idx = c + 1;
                            cur_w = usize::MAX; // reload the live word
                            continue;
                        }
                        let Some(got) = commit_claimed_part(a, start, n, bytes) else {
                            return Err(CommitRefused);
                        };
                        let mut any_dirty = false;
                        for j in start..=idx {
                            any_dirty |= (*a).dirty[j / WORD_BITS]
                                .fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel)
                                & (1 << (j % WORD_BITS))
                                != 0;
                        }
                        let p = (*a).base.add(start * SEGMENT_SIZE);
                        return Ok(Some((p, !any_dirty, got)));
                    }
                    idx += 1;
                }
            }
        }
        Ok(None)
    })();
    MULTI_LOCK.store(false, Ordering::Release);
    result
}

/// The live arena whose chunks contain `addr`, with `addr`'s byte offset into
/// it and its live chunk count. The one copy of the table scan that
/// [`chunk_free_n`], [`chunk_free`] and [`owns`] each used to carry.
#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
fn find_arena(addr: usize) -> Option<(*mut Arena, usize, usize)> {
    if crate::FIXED_REGION {
        return None; // nothing came from an arena, so nothing returns to one
    }
    let count = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
    for id in 0..count {
        let a = ARENAS[id].load(Ordering::Acquire);
        if a.is_null() {
            continue;
        }
        // SAFETY: live descriptor; only its base and live-chunk count are read.
        unsafe {
            let chunks = (*a).live_chunks();
            let Some(span) = chunks.checked_mul(SEGMENT_SIZE) else {
                continue;
            };
            let Some(end_addr) = (*a).base.addr().checked_add(span) else {
                continue;
            };
            if addr >= (*a).base.addr() && addr < end_addr {
                return Some((a, addr - (*a).base.addr(), chunks));
            }
        }
    }
    None
}

/// Free `n` contiguous chunks. True when the address belonged to an arena.
pub fn chunk_free_n(p: *mut u8, n: usize) -> bool {
    chunk_release(p, n, None, false)
}

/// Return `n` chunks starting at `p` to their arena. `committed` records
/// whether their memory is now committed in full (`None` leaves the bits as
/// they are); `pending` returns them resident, for [`purge_due`] to purge
/// once they have stayed free for `purge_delay` (a positive delay), instead
/// of the caller purging them now. True when the address belonged to an
/// arena.
pub fn chunk_release(p: *mut u8, n: usize, committed: Option<bool>, pending: bool) -> bool {
    chunk_release_ex(p, n, committed, pending, None)
}

/// Return one chunk whose first `bytes` bytes are committed and whose rest is
/// not (`bytes` below the chunk, a multiple of 4 KiB). `pending` as in
/// [`chunk_release`]. True when the address was an arena's.
pub fn chunk_release_part(p: *mut u8, bytes: usize, pending: bool) -> bool {
    chunk_release_ex(p, 1, Some(false), pending, Some(bytes))
}

/// [`chunk_release_part`] for a run of `n` chunks: the first `bytes` bytes
/// (a multiple of 4 KiB) are committed and the rest is not. The chunks it
/// covers whole go back committed, the one it ends in with that prefix
/// recorded, and the rest uncommitted, so the next tenant commits only what
/// it reaches and does not already have ([`commit_claimed_part`]).
///
/// A huge block's run, whose tail past the block was never committed (or was
/// given back): it used to be committed whole again at every free so that
/// this could say "committed in full", and given back again at the next
/// allocation. Two calls per cycle for memory nothing touched
/// (`bench/os-census.sh`, huge 40 MiB x50: commit=51 decommit=49).
pub fn chunk_release_prefix(p: *mut u8, n: usize, bytes: usize, pending: bool) -> bool {
    chunk_release_ex(p, n, None, pending, Some(bytes))
}

/// [`chunk_release`]. With `prefix`, the run's committed bytes from its start
/// set the `committed` bits and `part` stamps instead of `committed` (whole
/// chunks committed, the chunk the prefix ends in stamped, the rest neither);
/// without it every `part` stamp is cleared.
fn chunk_release_ex(
    p: *mut u8,
    n: usize,
    committed: Option<bool>,
    pending: bool,
    prefix: Option<usize>,
) -> bool {
    // Zero / overflowing `n` is false, not `start..start+n` OOB on the bitmap
    // (OH-rusty_alloc-25).
    if n == 0 {
        return false;
    }
    let Some((a, off, chunks)) = find_arena(p.addr()) else {
        return false;
    };
    // Interior pointers are false, not a successful free of the containing
    // chunk (OH-rusty_alloc-27).
    if !off.is_multiple_of(SEGMENT_SIZE) {
        return false;
    }
    let start = off / SEGMENT_SIZE;
    let Some(end) = start.checked_add(n) else {
        return false;
    };
    if end > chunks {
        return false;
    }
    // SAFETY: live descriptor; `start..end` lies inside its live chunks,
    // still claimed by the caller, so no other thread reads or writes their
    // `committed` bits or stamps until the `used` release below publishes
    // them.
    unsafe {
        if let Some(bytes) = prefix {
            // Per chunk: covered whole (committed, no stamp), the one the
            // prefix ends in (its pages stamped), or past it (neither). The
            // stamps are written before the `used` release below publishes
            // the chunks.
            for (k, j) in (start..end).enumerate() {
                let lo = k * SEGMENT_SIZE;
                let whole = bytes >= lo + SEGMENT_SIZE;
                if crate::OS_PAGES {
                    let w = &(*a).committed[j / WORD_BITS];
                    if whole {
                        w.fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
                    } else {
                        w.fetch_and(!(1 << (j % WORD_BITS)), Ordering::AcqRel);
                    }
                }
                let pages = if whole {
                    0
                } else {
                    (bytes.saturating_sub(lo) / 4096) as u32
                };
                (*a).part[j].store(pages, Ordering::Relaxed);
            }
        } else {
            if let (true, Some(full)) = (crate::OS_PAGES, committed) {
                for j in start..end {
                    let w = &(*a).committed[j / WORD_BITS];
                    if full {
                        w.fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
                    } else {
                        w.fetch_and(!(1 << (j % WORD_BITS)), Ordering::AcqRel);
                    }
                }
            }
            for j in start..end {
                (*a).part[j].store(0, Ordering::Relaxed);
            }
        }
        let due = if crate::OS_PAGES && pending {
            let now = now_ms();
            for j in start..end {
                (*a).freed_ms[j].store(now, Ordering::Relaxed);
                (*a).purge_pending[j / WORD_BITS].fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
            }
            Some(now.wrapping_add(delay_ms()))
        } else {
            None
        };
        for j in start..end {
            (*a).used[j / WORD_BITS].fetch_and(!(1 << (j % WORD_BITS)), Ordering::AcqRel);
        }
        // Armed only once the chunks read as free. Armed before that, a pass
        // that came due in between took the deadline, skipped the chunks as
        // in use, and left them pending with no deadline: resident until some
        // later release armed the arena again, and a forced pass skips an
        // arena that has none.
        if let Some(due) = due {
            arm(&*a, due);
        }
    }
    true
}

/// Purge the chunks returned under a positive `purge_delay` that have stayed
/// free for the whole delay, or all of them when `force` (a forced collect).
/// Each is claimed through its `used` bit first, so no tenant can receive a
/// chunk mid-purge; a chunk in use is skipped. A decommit clears the chunk's
/// `committed` bit, so the next tenant commits what it touches. Returns how
/// many chunks were purged.
///
/// While the pass holds a chunk, a concurrent `chunk_alloc` sees it used. If
/// it was the last free chunk, that claim reserves another arena instead:
/// address space only, and only in that window.
#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
pub fn purge_due(force: bool) -> usize {
    if !crate::OS_PAGES {
        return 0;
    }
    let count = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
    let mut now = 0u32;
    let mut purged = 0;
    for id in 0..count {
        let a = ARENAS[id].load(Ordering::Acquire);
        if a.is_null() {
            continue;
        }
        // SAFETY: arena descriptors are live for the process; every chunk
        // touched is held through its `used` bit while it is touched.
        unsafe {
            let due = (*a).purge_due_ms.load(Ordering::Acquire);
            if due == 0 {
                continue;
            }
            if now == 0 {
                now = now_ms();
            }
            if !force && due.wrapping_sub(now) < u32::MAX / 2 && due != now {
                continue; // not yet due
            }
            // One pass per arena at a time: whoever clears the deadline runs
            // it, and re-arms it for what is left.
            if (*a)
                .purge_due_ms
                .compare_exchange(due, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let delay = delay_ms();
            let decommits = crate::options::is_enabled(5); // purge_decommits
            let chunks = (*a).live_chunks();
            let mut next: Option<u32> = None;
            for w in 0..chunks.div_ceil(WORD_BITS) {
                let mut pend = (*a).purge_pending[w].load(Ordering::Acquire);
                while pend != 0 {
                    let bit = pend.trailing_zeros() as usize;
                    pend &= pend - 1;
                    let j = w * WORD_BITS + bit;
                    let m: BitWord = 1 << bit;
                    if !force {
                        let age = now.wrapping_sub((*a).freed_ms[j].load(Ordering::Relaxed));
                        if age < delay {
                            let at = now.wrapping_add(delay - age);
                            next = Some(next.map_or(at, |n: u32| {
                                if at.wrapping_sub(n) > u32::MAX / 2 {
                                    at
                                } else {
                                    n
                                }
                            }));
                            continue;
                        }
                    }
                    if (*a).used[w].fetch_or(m, Ordering::AcqRel) & m != 0 {
                        continue; // in use: its tenant owns it now
                    }
                    let p = (*a).base.add(j * SEGMENT_SIZE);
                    if os::purge(p, SEGMENT_SIZE, decommits).is_ok() {
                        if decommits {
                            (*a).committed[w].fetch_and(!m, Ordering::AcqRel);
                            (*a).part[j].store(0, Ordering::Relaxed);
                        }
                        purged += 1;
                    }
                    (*a).purge_pending[w].fetch_and(!m, Ordering::AcqRel);
                    (*a).used[w].fetch_and(!m, Ordering::AcqRel);
                }
            }
            if let Some(at) = next {
                arm(&*a, at);
            }
        }
    }
    purged
}

/// Whether `p` lies inside any arena's live chunks — the question
/// [`chunk_free`] answers as a side effect, asked without freeing anything.
///
/// A segment whose memory cannot be made usable again must not be returned
/// to its arena (a chunk whose `committed` bit is set is handed out as-is),
/// and a chunk inside an arena's reservation cannot be released
/// to the OS on its own either. Such a segment is retired in place, and this
/// is how the release path tells the two cases apart.
pub fn owns(p: *const u8) -> bool {
    find_arena(p.addr()).is_some()
}

/// Return a chunk to its arena. True when the address belonged to one.
pub fn chunk_free(p: *mut u8) -> bool {
    chunk_free_n(p, 1)
}

/// Return a chunk claimed with [`chunk_claim`], recording whether its memory
/// is now committed in full. A false `fully_committed` clears the chunk's
/// `committed` bit, so the next tenant commits what it touches instead of
/// trusting memory that was never committed or was decommitted. True when
/// the address belonged to an arena.
pub fn chunk_free_marked(p: *mut u8, fully_committed: bool) -> bool {
    chunk_release(p, 1, Some(fully_committed), false)
}

/// Adopt an OS block that cannot be returned to the host, making its memory
/// recyclable through this module. This is the free list `prim/wasm.rs`'s
/// no-op `free` depends on: [`crate::os::free`] calls it (only) on platforms
/// where `prim::FREE_RETURNS_MEMORY` is false, at the moment a segment or
/// huge block is released. Without it every such release strands its whole
/// mapping — v1.1.4 leaked one 32 MiB segment per >16 MiB alloc/free cycle on
/// wasm this way.
///
/// The block becomes `size / SEGMENT_SIZE` chunks, all free, all pre-marked
/// dirty (they held live data; a future tenant must not treat them as zero —
/// the same rule [`manage_os_memory_ex`] applies to adopted host memory).
///
/// **Coalescing:** consecutive `memory.grow` reservations are address-
/// contiguous, so a freed block usually lands exactly at the end of a
/// previously adopted arena. When it does — and the arena is ours,
/// non-exclusive, and has bitmap headroom — the arena is EXTENDED in place
/// rather than a new one registered: the new chunks' dirty bits are published
/// before the enlarged `chunks`/`size` counts (`Release`/`Acquire`), so a
/// scanner never sees a chunk whose state it cannot trust. Extension is what
/// keeps the fixed `MAX_ARENAS` table from filling: the common
/// grow-free-grow-free pattern collapses into ONE arena that tracks the peak
/// footprint, instead of one slot per 32 MiB forever.
///
/// **Not on Windows** ([`EXTEND_IN_PLACE`]): two `VirtualAlloc` reservations
/// can sit back to back, and one `MEM_COMMIT` cannot span them. An arena
/// extended across the seam hands out multi-chunk runs whose commit fails
/// with `ERROR_INVALID_ADDRESS`. Only the adoption tests adopt on Windows;
/// one of them extended another's arena across two reservations, and a huge
/// block that later claimed the run over the seam fell back to the OS
/// (`segment::purge_delay_tests`, a CI flake under `ra_shared_light_heap`).
///
/// Returns the arena id (existing on extension, fresh on registration), or
/// `None` for a block this module cannot recycle — not chunk-aligned, not a
/// whole number of chunks, or the table is full — in which case the caller
/// falls through to `prim::free` and, on a no-return platform, the block is
/// lost (which is why [`crate::os::alloc_aligned`] rounds segment-aligned
/// requests up to whole chunks there).
///
/// Registration allocates the descriptor through [`os::alloc_aligned`]; that
/// is an ALLOCATION, never a free, so it cannot re-enter this function.
/// Whether [`adopt_os_block`] may extend an arena with an adjacent block.
/// False on Windows, where adjacent reservations stay separate (see there).
const EXTEND_IN_PLACE: bool = !cfg!(windows);

#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
pub(crate) fn adopt_os_block(ptr: *mut u8, size: usize) -> Option<i32> {
    let addr = ptr.addr();
    if size == 0 || !addr.is_multiple_of(SEGMENT_SIZE) || !size.is_multiple_of(SEGMENT_SIZE) {
        return None;
    }
    let n = size / SEGMENT_SIZE;
    // Serialise against other adopters and the multi-chunk allocator; the
    // lock-free single-chunk paths are ordered by the Release publication
    // below. (On wasm, the only platform whose os::free reaches here, there
    // is exactly one thread anyway.)
    while MULTI_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let id = (|| {
        if !EXTEND_IN_PLACE {
            return None;
        }
        let count = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
        for id in 0..count {
            let a = ARENAS[id].load(Ordering::Acquire);
            if a.is_null() {
                continue;
            }
            // SAFETY: live descriptor; extension writes stay inside the
            // fixed-size bitmap arrays per the MAX_CHUNKS bound.
            unsafe {
                if (*a).exclusive || !(*a).owned {
                    continue;
                }
                let chunks = (*a).live_chunks();
                if (*a).base.addr() + chunks * SEGMENT_SIZE != addr || chunks + n > MAX_CHUNKS {
                    continue;
                }
                // Dirty bits FIRST, counts after: a reader that observes the
                // new count must observe the new chunks as dirty.
                // An OS block arrives committed.
                for j in chunks..chunks + n {
                    (*a).dirty[j / WORD_BITS].fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
                    if crate::OS_PAGES {
                        (*a).committed[j / WORD_BITS]
                            .fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
                    }
                    (*a).used[j / WORD_BITS].fetch_and(!(1 << (j % WORD_BITS)), Ordering::AcqRel);
                }
                (*a).chunks_live.store(chunks + n, Ordering::Release);
                return Some(id as i32);
            }
        }
        None
    })();
    MULTI_LOCK.store(false, Ordering::Release);
    if id.is_some() {
        return id;
    }
    // No adjacent arena: register the block as its own. Chunks start free;
    // pre-mark them dirty exactly as manage_os_memory_ex does.
    let id = arena_register(ptr, size, false, true, -1, true).ok()?;
    let a = ARENAS[id as usize].load(Ordering::Acquire);
    // SAFETY: freshly registered live descriptor.
    unsafe {
        for j in 0..n {
            (*a).dirty[j / WORD_BITS].fetch_or(1 << (j % WORD_BITS), Ordering::AcqRel);
        }
    }
    Some(id)
}

/// `mi_arena_area`: the arena's base and size, or null.
pub fn arena_area(id: i32) -> (*mut u8, usize) {
    // Index by the table bound, not a count that can race past it
    // (`ARENAS` is `MAX_ARENAS` slots).
    if crate::FIXED_REGION || id < 0 || (id as usize) >= MAX_ARENAS {
        return (ptr::null_mut(), 0);
    }
    let a = ARENAS[id as usize].load(Ordering::Acquire);
    if a.is_null() {
        return (ptr::null_mut(), 0);
    }
    // SAFETY: live descriptor.
    unsafe {
        let chunks = (*a).live_chunks();
        ((*a).base, chunks.checked_mul(SEGMENT_SIZE).unwrap_or(0))
    }
}

/// Debug print of arena occupancy (mi_debug_show_arenas / mi_arenas_print).
///
/// std-only: each line is built as an owned string (P3, §2.5). The occupancy
/// itself is readable without it — `arena_area` and the chunk counters are not
/// gated; only the human formatting is.
#[cfg(feature = "std")]
#[allow(clippy::needless_range_loop)] // indexed scan over a fixed atomic table
pub fn arenas_print(out: &mut dyn FnMut(&str)) {
    let n = ARENA_COUNT.load(Ordering::Acquire).min(MAX_ARENAS);
    if n == 0 {
        out("arenas: none\n");
        return;
    }
    for id in 0..n {
        let a = ARENAS[id].load(Ordering::Acquire);
        if a.is_null() {
            continue;
        }
        // SAFETY: live descriptor.
        unsafe {
            let chunks = (*a).live_chunks();
            let mut used = 0usize;
            for w in 0..chunks.div_ceil(WORD_BITS) {
                used += (*a).used[w].load(Ordering::Relaxed).count_ones() as usize;
            }
            let mut line = heapless_fmt(
                id,
                (*a).base.addr(),
                chunks * SEGMENT_SIZE,
                used,
                chunks,
                (*a).exclusive,
            );
            out(line.as_str());
            line.clear();
        }
    }
}

// Tiny fixed formatting helper (no allocation inside the allocator's own
// diagnostics).
#[cfg(feature = "std")]
fn heapless_fmt(
    id: usize,
    base: usize,
    size: usize,
    used: usize,
    chunks: usize,
    excl: bool,
) -> std::string::String {
    std::format!(
        "arena {id}: base {base:#x} size {} MiB, {used}/{chunks} chunks used{}\n",
        size / (1024 * 1024),
        if excl { " (exclusive)" } else { "" }
    )
}

#[cfg(test)]
pub(crate) mod adopt_tests {
    use super::*;

    /// One lock for all adoption tests. They are the only adopters on native
    /// (adoption runs on wasm), but their OS blocks can be ADJACENT — on
    /// Windows, VirtualAlloc handed two concurrently-running tests
    /// contiguous reservations, the second test's adoption coalesced into
    /// the first test's arena exactly as designed, and the first test's
    /// "exactly two chunks" assertion failed. The production behaviour was
    /// correct; the tests' isolation assumption was not. Serialising them
    /// removes the concurrency half; the assertions below are additionally
    /// written to survive LANDING in a shared or pre-extended arena, because
    /// arenas are never unregistered and an earlier test's arena can adopt a
    /// later test's adjacent block.
    ///
    /// Visible to the crate: tests elsewhere that allocate whole segments (and so may
    /// take a chunk from an arena one of these tests just adopted, before it
    /// drains it) take this lock too. `segment::recommit_tests` does.
    pub fn lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drain `chunk_alloc(id)` (bounded by the table's capacity), returning
    /// every chunk obtained. The caller inspects the subset that lies in its
    /// own block and frees everything.
    fn drain(id: i32) -> Vec<(*mut u8, bool)> {
        let mut held = Vec::new();
        while let Some(got) = chunk_alloc(id) {
            held.push(got);
            assert!(held.len() <= MAX_CHUNKS, "drain exceeded arena capacity");
        }
        held
    }

    fn free_all(held: &[(*mut u8, bool)]) {
        for &(p, _) in held {
            assert!(chunk_free(p), "drained chunk did not free back");
        }
    }

    /// The wasm leak, replayed natively: a chunk-granular OS block is
    /// adopted, and the SAME memory comes back from chunk_alloc — restricted
    /// to the adopted arena's id, tolerating extra chunks in case this block
    /// coalesced into an earlier test's arena.
    #[test]
    fn adopted_block_recycles_through_chunk_alloc() {
        let _g = lock();
        let b = os::alloc_aligned(2 * SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("64 MiB test reservation");
        let id = adopt_os_block(b.ptr, 2 * SEGMENT_SIZE).expect("adoptable block");
        let ours = [b.ptr.addr(), b.ptr.addr() + SEGMENT_SIZE];

        for round in 0..3 {
            let held = drain(id);
            let mut got: Vec<usize> = held
                .iter()
                .map(|&(p, _)| p.addr())
                .filter(|a| ours.contains(a))
                .collect();
            got.sort_unstable();
            assert_eq!(got, ours, "round {round}: adopted chunks not recycled");
            // Adoption must pre-mark chunks dirty: the block held live data,
            // so a tenant that trusted a zero claim would read stale bytes.
            for &(p, zero) in &held {
                if ours.contains(&p.addr()) {
                    assert!(!zero, "adopted chunk claimed to be zero");
                }
            }
            free_all(&held);
        }
        // Deliberately NOT os::free'd: arenas hold their memory for the
        // process lifetime, which is the adoption contract.
    }

    /// A block that lands exactly at an adopted arena's end EXTENDS it —
    /// same id, larger live area — because on wasm consecutive `memory.grow`
    /// blocks are contiguous and one growing arena is what keeps the fixed
    /// MAX_ARENAS table from filling. On Windows it registers a second arena
    /// instead ([`EXTEND_IN_PLACE`]).
    #[test]
    fn adjacent_adoption_extends_in_place() {
        let _g = lock();
        let b = os::alloc_aligned(3 * SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("96 MiB test reservation");
        let first = adopt_os_block(b.ptr, SEGMENT_SIZE).expect("first block");
        // SAFETY: one chunk into the same live reservation.
        let mid = unsafe { b.ptr.add(SEGMENT_SIZE) };
        let second = adopt_os_block(mid, 2 * SEGMENT_SIZE).expect("adjacent block");
        let mut held = drain(first);
        if EXTEND_IN_PLACE {
            // The arena ending at `mid` is unique (regions never overlap), so
            // wherever the first chunk landed — a fresh arena, or coalesced
            // into an earlier test's — the second adoption must land in that
            // same one.
            assert_eq!(
                first, second,
                "adjacent block registered a new arena instead of extending"
            );
            let (base, sz) = arena_area(first);
            assert!(
                base.addr() <= b.ptr.addr() && base.addr() + sz >= b.ptr.addr() + 3 * SEGMENT_SIZE,
                "extension did not publish the enlarged area"
            );
        } else {
            // Windows: a separate arena, whose area is exactly the block.
            assert_ne!(first, second, "adjacent block extended an arena on Windows");
            assert_eq!(arena_area(second), (mid, 2 * SEGMENT_SIZE));
            held.extend(drain(second));
        }
        let ours = [
            b.ptr.addr(),
            b.ptr.addr() + SEGMENT_SIZE,
            b.ptr.addr() + 2 * SEGMENT_SIZE,
        ];
        let mut got: Vec<usize> = held
            .iter()
            .map(|&(p, _)| p.addr())
            .filter(|a| ours.contains(a))
            .collect();
        got.sort_unstable();
        assert_eq!(got, ours, "extended arena did not serve all three chunks");
        for &(p, zero) in &held {
            if ours.contains(&p.addr()) {
                assert!(!zero, "extended chunk claimed to be zero");
            }
        }
        free_all(&held);
    }

    /// Blocks the arena cannot recycle are refused, so os::free falls through
    /// to the prim rather than corrupting the chunk map.
    #[test]
    fn ragged_blocks_are_refused() {
        let _g = lock();
        let b = os::alloc_aligned(SEGMENT_SIZE, SEGMENT_SIZE, true, false)
            .expect("32 MiB test reservation");
        // SAFETY: interior pointer / in-range sizes of a live reservation.
        unsafe {
            let misaligned = b.ptr.add(os::page_size());
            assert!(adopt_os_block(misaligned, SEGMENT_SIZE - os::page_size()).is_none());
            assert!(adopt_os_block(b.ptr, SEGMENT_SIZE / 2).is_none());
            assert!(adopt_os_block(b.ptr, 0).is_none());
        }
        let freed = os::OsBlock {
            ptr: b.ptr,
            size: b.size,
            is_large: false,
            is_zero: false,
        };
        // SAFETY: our unfreed reservation with no live references.
        unsafe { os::free(freed).expect("native free") };
    }
}

#[cfg(all(test, feature = "std"))]
mod commit_tests {
    use super::*;
    use crate::os::test_hooks::fail_next_commits;

    fn is_committed(id: i32, p: *mut u8) -> bool {
        let a = ARENAS[id as usize].load(Ordering::Acquire);
        // SAFETY: live descriptor; `p` is one of its chunks.
        unsafe {
            let j = (p.addr() - (*a).base.addr()) / SEGMENT_SIZE;
            (*a).committed[j / WORD_BITS].load(Ordering::Acquire) & (1 << (j % WORD_BITS)) != 0
        }
    }

    /// A reserve-only arena commits a chunk at its first claim, and the chunk
    /// is usable end to end: on Windows an uncommitted page faults on touch
    /// and on Linux a PROT_NONE one does, so writing the first and last byte
    /// would crash this test if the commit were missing.
    #[test]
    fn reserve_only_arena_commits_on_claim() {
        let id = reserve_os_memory_ex(2 * SEGMENT_SIZE, false, false, true)
            .expect("64 MiB reserve-only arena");
        let (base, _) = arena_area(id);
        assert!(
            !is_committed(id, base),
            "reserve-only arena started committed"
        );

        let (p, zero) = chunk_alloc(id).expect("first claim");
        assert!(zero, "a never-used chunk is zero");
        assert!(is_committed(id, p), "claim did not record the commit");
        // SAFETY: a claimed 32 MiB chunk of our own arena.
        unsafe {
            p.write(0xA5);
            p.add(SEGMENT_SIZE - 1).write(0x5A);
        }
        assert!(chunk_free(p));

        // The bit survives the free, and the chunk comes back dirty.
        let (q, zero) = chunk_alloc(id).expect("second claim");
        assert_eq!(q, p, "the free chunk was not reused");
        assert!(!zero, "a reused chunk claimed to be zero");
        assert!(is_committed(id, q));
        assert!(chunk_free(q));
    }

    /// A refused commit releases the claim, leaves the chunk zero, and says
    /// so with None, so the caller falls back instead of touching it.
    #[test]
    fn refused_commit_releases_the_claim() {
        let id = reserve_os_memory_ex(SEGMENT_SIZE, false, false, true)
            .expect("32 MiB reserve-only arena");
        fail_next_commits(1);
        assert!(
            chunk_alloc(id).is_none(),
            "claim succeeded without a commit"
        );
        let (p, zero) = chunk_alloc(id).expect("the released chunk is claimable");
        assert!(zero, "a refused claim marked the chunk dirty");
        assert!(is_committed(id, p));
        assert!(chunk_free(p));

        // The multi-chunk path releases its whole run the same way.
        let id2 = reserve_os_memory_ex(2 * SEGMENT_SIZE, false, false, true)
            .expect("64 MiB reserve-only arena");
        fail_next_commits(1);
        assert!(
            chunk_alloc_n(id2, 2).is_none(),
            "run claimed without a commit"
        );
        let (p, zero) = chunk_alloc_n(id2, 2).expect("the released run is claimable");
        assert!(zero);
        assert!(chunk_free_n(p, 2));
    }

    fn is_pending(id: i32, p: *mut u8) -> bool {
        let a = ARENAS[id as usize].load(Ordering::Acquire);
        // SAFETY: live descriptor; `p` is one of its chunks.
        unsafe {
            let j = (p.addr() - (*a).base.addr()) / SEGMENT_SIZE;
            (*a).purge_pending[j / WORD_BITS].load(Ordering::Acquire) & (1 << (j % WORD_BITS)) != 0
        }
    }

    /// Claim the arena's one chunk. Another test's pass may hold it for the
    /// length of a purge, so a failed claim is retried for a while.
    fn claim_only_chunk(id: i32) -> *mut u8 {
        for _ in 0..5_000 {
            if let Some((p, _)) = chunk_alloc(id) {
                return p;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the arena's one chunk never became free");
    }

    /// A chunk returned pending stays resident and committed until it has
    /// been free for `purge_delay`; a forced pass purges it at once, and a
    /// decommit leaves it marked uncommitted for its next tenant.
    ///
    /// Asserted on the chunk's state, not on what one `purge_due` call
    /// returns: the heaps of tests running in parallel make passes of their
    /// own, and whichever pass gets there first does the work.
    #[test]
    #[cfg_attr(miri, ignore)] // real time: the mock prim's clock counts calls
    fn a_pending_chunk_is_purged_after_the_delay_or_when_forced() {
        // The tests that set the process-wide `purge_delay` share this lock.
        let _g = adopt_tests::lock();
        let id = reserve_os_memory_ex(SEGMENT_SIZE, true, false, true).expect("committed arena");
        crate::options::set(15, 60_000);
        // Not due: an unforced pass leaves it alone. Another test's forced
        // pass may purge it in between, so one round of a few must hold; a
        // pass that ignored the delay would fail every round.
        let mut held = None;
        for _ in 0..50 {
            let p = claim_only_chunk(id);
            // SAFETY: a claimed chunk of our own arena; `chunk_alloc`
            // committed it.
            unsafe { p.write_bytes(0x5A, 4096) };
            assert!(chunk_release(p, 1, None, true));
            purge_due(false);
            if is_pending(id, p) && is_committed(id, p) {
                held = Some(p);
                break;
            }
        }
        let p = held.expect("a pending chunk was purged before its delay");

        // Forced: purged now. Decommit is the default `purge_decommits`.
        // Bounded, because a pass already under way has the arena's deadline.
        for _ in 0..5_000 {
            purge_due(true);
            if !is_pending(id, p) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!is_pending(id, p), "a forced pass did not purge the chunk");
        assert_eq!(
            is_committed(id, p),
            !crate::options::is_enabled(5),
            "a decommitted chunk kept its committed bit"
        );

        // Due: freed under a 1 ms delay, purged by unforced passes after it,
        // every time, whoever's pass meets the release half-way.
        crate::options::set(15, 1);
        for round in 0..20 {
            let q = claim_only_chunk(id);
            assert_eq!(q, p, "the arena has one chunk");
            // SAFETY: as above; `chunk_alloc` committed it again.
            unsafe { q.write_bytes(0xA5, 4096) };
            assert!(chunk_release(q, 1, None, true));
            for _ in 0..5_000 {
                std::thread::sleep(std::time::Duration::from_millis(1));
                purge_due(false);
                if !is_pending(id, q) {
                    break;
                }
            }
            assert!(
                !is_pending(id, q),
                "an expired pending chunk was not purged (round {round})"
            );
        }
        crate::options::set(15, -1);
    }
}
