//! OS-call census driver for the Windows campaign (`docs/plans/windows-veins.md`).
//!
//! Build with `RUSTFLAGS="--cfg ra_os_census"`; run ONE scenario per process,
//! so `startup` is the process's first allocation:
//!
//! ```text
//! cargo run --release --example os_census -- startup
//! cargo run --release --example os_census -- huge
//! cargo run --release --example os_census -- huge-os
//! cargo run --release --example os_census -- threads
//! cargo run --release --example os_census -- overflow
//! ```
//!
//! Prints one line per phase: the OS calls that phase made, by kind. The
//! counts are exact; a scenario that is not the same on every run is a bug in
//! the scenario.

use std::fmt::Write as _;

use rusty_alloc::alloc::{free, malloc};
use rusty_alloc::prim::census::{self, KINDS, NAMES};

fn phase(name: &str, f: impl FnOnce()) {
    let before = census::snapshot();
    f();
    let after = census::snapshot();
    let mut line = format!("{name:<22}");
    let mut total = 0;
    for i in 0..KINDS {
        let d = after[i] - before[i];
        total += d;
        if d != 0 {
            let _ = write!(line, " {}={d}", NAMES[i]);
        }
    }
    println!("{line}  | total={total}");
}

fn touch(p: *mut u8, n: usize) {
    assert!(!p.is_null(), "allocation failed");
    // One byte per 4 KiB page, so commit-on-demand paths are exercised.
    let mut i = 0;
    while i < n {
        // SAFETY: p is a live block of n bytes.
        unsafe { p.add(i).write_volatile(1) };
        i += 4096;
    }
}

fn alloc_free(size: usize, reps: usize) {
    for _ in 0..reps {
        let p = malloc(size);
        touch(p, size);
        // SAFETY: p came from malloc above.
        unsafe { free(p) };
    }
}

fn main() {
    if !census::ENABLED {
        eprintln!("os_census: build with RUSTFLAGS=\"--cfg ra_os_census\"");
        std::process::exit(2);
    }
    let which = std::env::args().nth(1).unwrap_or_else(|| "startup".into());
    phase("first malloc", || alloc_free(64, 1));
    match which.as_str() {
        "startup" => {}
        "huge" => {
            for &(mib, reps) in &[(1usize, 100usize), (8, 100), (40, 50), (300, 10)] {
                phase(&format!("huge {mib} MiB x{reps}"), || {
                    alloc_free(mib << 20, reps)
                });
            }
            // Shrink and grow on the same chunks: what a larger block left
            // committed must not outlive it (the commit a smaller tenant
            // holds is checked by `commit_after`, below).
            phase("huge 300/40 MiB x10", || {
                for _ in 0..10 {
                    alloc_free(300 << 20, 1);
                    alloc_free(40 << 20, 1);
                }
            });
        }
        "huge-os" => {
            // Larger than an arena (1 GiB by default): straight from the OS,
            // through the aligned reservation. Only two pages touched each.
            phase("huge 2 GiB x3 (os)", || {
                for _ in 0..3 {
                    let n = 2usize << 30;
                    let p = malloc(n);
                    assert!(!p.is_null(), "allocation failed");
                    // SAFETY: p is a live block of n bytes.
                    unsafe {
                        p.write_volatile(1);
                        p.add(n - 1).write_volatile(1);
                        free(p);
                    }
                }
            });
        }
        "threads" => phase("64 threads x (small,64K)", || {
            for _ in 0..64 {
                std::thread::spawn(|| {
                    let a = malloc(64);
                    let b = malloc(64 << 10);
                    touch(b, 64 << 10);
                    // SAFETY: both came from malloc above.
                    unsafe {
                        free(a);
                        free(b);
                    }
                })
                .join()
                .unwrap();
            }
        }),
        "overflow" => {
            // 1.5 GiB of 256 KiB blocks: past the 1 GiB arena, into OS-backed
            // segments.
            let n = (3usize << 29) / (256 << 10);
            let mut v = Vec::with_capacity(n);
            phase("fill 1.5 GiB (256K)", || {
                for _ in 0..n {
                    let p = malloc(256 << 10);
                    touch(p, 256 << 10);
                    v.push(p as usize);
                }
            });
            phase("free 1.5 GiB", || {
                for &p in &v {
                    // SAFETY: every entry came from malloc above.
                    unsafe { free(p as *mut u8) };
                }
            });
        }
        other => panic!("unknown scenario {other}"),
    }
}
