//! OS-call census: how many times each operating-system call was made.
//!
//! An instrument, not a feature. Built only under `--cfg ra_os_census`;
//! otherwise [`hit`] is empty and every call site compiles to nothing. A
//! system call removed is a deterministic instruction saving the clock cannot
//! resolve and no user-mode counter sees, so the Windows campaign
//! (`docs/plans/windows-veins.md`) counts calls instead: exact, the same on
//! every run, and assertable in a test.

#[cfg(ra_os_census)]
use core::sync::atomic::{AtomicUsize, Ordering};

/// One counter per call. Indexes into [`snapshot`]'s array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Call {
    /// `VirtualAlloc(MEM_RESERVE[|MEM_COMMIT])`: a new mapping.
    Reserve,
    /// `VirtualAlloc(MEM_COMMIT)` over a reserved range.
    Commit,
    /// `VirtualAlloc(MEM_RESET)`.
    Reset,
    /// `VirtualFree(MEM_RELEASE)`.
    Release,
    /// `VirtualFree(MEM_DECOMMIT)`.
    Decommit,
    /// `VirtualProtect`.
    Protect,
    /// One environment lookup (`GetEnvironmentVariableA`), or one block
    /// fetch-and-free for a single-walk scan.
    Env,
    /// `GetLargePageMinimum`.
    LargePageMinimum,
    /// `QueryPerformanceCounter`.
    Clock,
    /// Anything else made once per process or per thread (frequency, NUMA,
    /// shutdown probe, FLS).
    Other,
}

/// Number of [`Call`] kinds.
pub const KINDS: usize = Call::Other as usize + 1;

/// Names for printing, in [`Call`] order.
pub const NAMES: [&str; KINDS] = [
    "reserve",
    "commit",
    "reset",
    "release",
    "decommit",
    "protect",
    "env",
    "large_page_min",
    "clock",
    "other",
];

#[cfg(ra_os_census)]
static COUNTS: [AtomicUsize; KINDS] = [const { AtomicUsize::new(0) }; KINDS];

/// Count one call of kind `k`. Empty unless built with `--cfg ra_os_census`.
#[inline(always)]
pub fn hit(k: Call) {
    #[cfg(ra_os_census)]
    COUNTS[k as usize].fetch_add(1, Ordering::Relaxed);
    #[cfg(not(ra_os_census))]
    let _ = k;
}

/// Every counter, in [`Call`] order; all zero without the cfg.
pub fn snapshot() -> [usize; KINDS] {
    #[cfg(ra_os_census)]
    {
        core::array::from_fn(|i| COUNTS[i].load(Ordering::Relaxed))
    }
    #[cfg(not(ra_os_census))]
    {
        [0; KINDS]
    }
}

/// True when this build counts (so a test can skip otherwise).
pub const ENABLED: bool = cfg!(ra_os_census);
