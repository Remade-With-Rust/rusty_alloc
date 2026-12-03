//! Measurement only. One wrapper both allocator arms sit under: it counts what the program
//! REQUESTS (live bytes, peak, sizes), and walks the address space at the peak and at exit to
//! see what the process COMMITTED. Nothing here calls either allocator's internals.

#![allow(unsafe_code, clippy::all, clippy::pedantic)]
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub struct Probe<A>(pub A);

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LIVE_N: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static REALLOCS: AtomicUsize = AtomicUsize::new(0);
/// Live bytes and live count by log2(size) bucket, and the same at the peak.
static BY_LOG: [AtomicUsize; 48] = [const { AtomicUsize::new(0) }; 48];
static N_BY_LOG: [AtomicUsize; 48] = [const { AtomicUsize::new(0) }; 48];
static PEAK_BY_LOG: [AtomicUsize; 48] = [const { AtomicUsize::new(0) }; 48];
static PEAK_N_BY_LOG: [AtomicUsize; 48] = [const { AtomicUsize::new(0) }; 48];
/// Next live level at which the address space is walked again.
static NEXT_SNAP: AtomicUsize = AtomicUsize::new(1 << 20);
static SNAPPING: AtomicBool = AtomicBool::new(false);
static SNAP: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];

#[inline]
fn bucket(size: usize) -> usize {
    (usize::BITS - size.max(1).leading_zeros()) as usize - 1
}

#[inline]
fn add(size: usize) {
    CALLS.fetch_add(1, Relaxed);
    LIVE_N.fetch_add(1, Relaxed);
    BY_LOG[bucket(size)].fetch_add(size, Relaxed);
    N_BY_LOG[bucket(size)].fetch_add(1, Relaxed);
    let live = LIVE.fetch_add(size, Relaxed) + size;
    if live > PEAK.load(Relaxed) {
        PEAK.fetch_max(live, Relaxed);
        if live >= NEXT_SNAP.load(Relaxed) && !SNAPPING.swap(true, Relaxed) {
            // 3 % steps: the walk is a few hundred system calls.
            NEXT_SNAP.store(live + live / 32 + (256 << 10), Relaxed);
            snapshot(live);
            SNAPPING.store(false, Relaxed);
        }
    }
}

#[inline]
fn sub(size: usize) {
    LIVE.fetch_sub(size, Relaxed);
    LIVE_N.fetch_sub(1, Relaxed);
    BY_LOG[bucket(size)].fetch_sub(size, Relaxed);
    N_BY_LOG[bucket(size)].fetch_sub(1, Relaxed);
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for Probe<A> {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { self.0.alloc(l) };
        if !p.is_null() {
            add(l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { self.0.alloc_zeroed(l) };
        if !p.is_null() {
            add(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        sub(l.size());
        unsafe { self.0.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { self.0.realloc(p, l, new) };
        if !q.is_null() {
            REALLOCS.fetch_add(1, Relaxed);
            sub(l.size());
            add(new);
        }
        q
    }
}

#[repr(C)]
struct Mbi {
    base: usize,
    alloc_base: usize,
    alloc_protect: u32,
    partition: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[repr(C)]
#[derive(Default)]
struct Pmc {
    cb: u32,
    faults: u32,
    peak_ws: usize,
    ws: usize,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    pagefile: usize,
    peak_pagefile: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualQuery(addr: usize, mbi: *mut Mbi, len: usize) -> usize;
    fn GetCurrentProcess() -> isize;
    fn K32GetProcessMemoryInfo(h: isize, pmc: *mut Pmc, cb: u32) -> i32;
}

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_PRIVATE: u32 = 0x20000;

/// One reservation (an `AllocationBase`): bytes reserved, bytes committed, committed runs.
#[derive(Clone, Copy, Default)]
struct Resv {
    base: usize,
    size: usize,
    committed: usize,
    runs: usize,
}

struct Walk {
    priv_commit: usize,
    priv_reserve: usize,
    other_commit: usize,
    /// Committed private bytes in reservations of at least 1 MiB / under 1 MiB.
    big_commit: usize,
    small_commit: usize,
    n_resv: usize,
    top: [Resv; 24],
}

/// Walk the whole user address space. No allocation: fixed storage only.
fn walk() -> Walk {
    let mut w = Walk {
        priv_commit: 0,
        priv_reserve: 0,
        other_commit: 0,
        big_commit: 0,
        small_commit: 0,
        n_resv: 0,
        top: [Resv::default(); 24],
    };
    let mut cur = Resv::default();
    let flush = |w: &mut Walk, r: Resv| {
        if r.size == 0 {
            return;
        }
        w.n_resv += 1;
        if r.size >= 1 << 20 {
            w.big_commit += r.committed;
        } else {
            w.small_commit += r.committed;
        }
        // Keep the 24 largest by committed bytes.
        let mut min = 0;
        for i in 0..w.top.len() {
            if w.top[i].committed < w.top[min].committed {
                min = i;
            }
        }
        if r.committed > w.top[min].committed {
            w.top[min] = r;
        }
    };
    let mut addr = 0x10000usize;
    let mut mbi = Mbi {
        base: 0,
        alloc_base: 0,
        alloc_protect: 0,
        partition: 0,
        region_size: 0,
        state: 0,
        protect: 0,
        kind: 0,
    };
    // SAFETY: VirtualQuery writes one MEMORY_BASIC_INFORMATION into `mbi`.
    while unsafe { VirtualQuery(addr, &mut mbi, size_of::<Mbi>()) } != 0 {
        if mbi.state & (MEM_COMMIT | MEM_RESERVE) != 0 {
            if mbi.kind == MEM_PRIVATE {
                if mbi.alloc_base != cur.base {
                    flush(&mut w, cur);
                    cur = Resv { base: mbi.alloc_base, ..Resv::default() };
                }
                cur.size += mbi.region_size;
                if mbi.state == MEM_COMMIT {
                    cur.committed += mbi.region_size;
                    cur.runs += 1;
                    w.priv_commit += mbi.region_size;
                } else {
                    w.priv_reserve += mbi.region_size;
                }
            } else if mbi.state == MEM_COMMIT {
                w.other_commit += mbi.region_size;
            }
        }
        let next = mbi.base.wrapping_add(mbi.region_size);
        if next <= addr {
            break;
        }
        addr = next;
    }
    flush(&mut w, cur);
    w
}

fn snapshot(live: usize) {
    let w = walk();
    SNAP[0].store(live, Relaxed);
    SNAP[1].store(w.priv_commit, Relaxed);
    SNAP[2].store(w.priv_reserve, Relaxed);
    SNAP[3].store(w.big_commit, Relaxed);
    SNAP[4].store(w.small_commit, Relaxed);
    SNAP[5].store(w.n_resv, Relaxed);
    SNAP[6].store(LIVE_N.load(Relaxed), Relaxed);
    for i in 0..48 {
        PEAK_BY_LOG[i].store(BY_LOG[i].load(Relaxed), Relaxed);
        PEAK_N_BY_LOG[i].store(N_BY_LOG[i].load(Relaxed), Relaxed);
    }
}

fn mib(x: usize) -> f64 {
    x as f64 / (1 << 20) as f64
}

pub fn report() {
    if std::env::var_os("FD_PROBE").is_none() {
        return;
    }
    #[cfg(feature = "trace")]
    {
        unsafe extern "C" {
            fn ra_trace_dump();
        }
        unsafe { ra_trace_dump() };
    }
    let w = walk();
    let mut pmc = Pmc::default();
    pmc.cb = size_of::<Pmc>() as u32;
    // SAFETY: fills `pmc`, whose `cb` says how large it is.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
    eprintln!("[probe] calls {}  reallocs {}", CALLS.load(Relaxed), REALLOCS.load(Relaxed));
    eprintln!(
        "[probe] peak requested {:.2} MiB   at exit: live {:.2} MiB in {} blocks",
        mib(PEAK.load(Relaxed)),
        mib(LIVE.load(Relaxed)),
        LIVE_N.load(Relaxed)
    );
    eprintln!(
        "[probe] process: peak commit {:.2} MiB  peak working set {:.2} MiB",
        mib(pmc.peak_pagefile),
        mib(pmc.peak_ws)
    );
    eprintln!(
        "[probe] last walk near peak: requested {:.2} MiB in {} blocks | private commit {:.2} MiB (reservations >=1 MiB: {:.2}, smaller: {:.2}) | private reserved-only {:.2} MiB | {} reservations",
        mib(SNAP[0].load(Relaxed)),
        SNAP[6].load(Relaxed),
        mib(SNAP[1].load(Relaxed)),
        mib(SNAP[3].load(Relaxed)),
        mib(SNAP[4].load(Relaxed)),
        mib(SNAP[2].load(Relaxed)),
        SNAP[5].load(Relaxed)
    );
    eprintln!(
        "[probe] walk at exit: private commit {:.2} MiB (>=1 MiB: {:.2}, smaller: {:.2}) | reserved-only {:.2} MiB | image+mapped commit {:.2} MiB | {} reservations",
        mib(w.priv_commit),
        mib(w.big_commit),
        mib(w.small_commit),
        mib(w.priv_reserve),
        mib(w.other_commit),
        w.n_resv
    );
    eprintln!("[probe] requested at the peak walk, by size (log2 bucket: blocks, MiB):");
    for i in 0..48 {
        let n = PEAK_N_BY_LOG[i].load(Relaxed);
        if n != 0 {
            eprintln!("[probe]   2^{i:<2} {n:>9} {:>10.3}", mib(PEAK_BY_LOG[i].load(Relaxed)));
        }
    }
    let mut top = w.top;
    top.sort_by(|a, b| b.committed.cmp(&a.committed));
    eprintln!("[probe] reservations at exit by committed bytes (base, reserved MiB, committed MiB, runs):");
    for r in top.iter().filter(|r| r.committed != 0).take(16) {
        eprintln!(
            "[probe]   {:#014x} {:>9.2} {:>9.2} {:>5}",
            r.base,
            mib(r.size),
            mib(r.committed),
            r.runs
        );
    }
}
