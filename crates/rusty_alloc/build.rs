//! One fact the source cannot see for itself: the optimisation level.
//!
//! `rusty_alloc::NO_UNWIND_PROVEN` tells `rusty_alloc_api` it may run its
//! `Allocator` methods without the guard that turns an unwind into an abort.
//! That is true only where `tools/no-unwind-scan.sh` counts zero panic sites,
//! and the count depends on how hard the optimiser worked: zero at
//! `opt-level` 2 and 3 (fat LTO and Cargo's default release profile both), not
//! at `s`, `z` or 1, where a few table indexes keep their bounds checks. There
//! is no `cfg` for the level, but Cargo hands it to a build script.
//!
//! Reads one environment variable, writes one `cfg`. No dependencies, no
//! files, no network.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(ra_opt_scanned)");
    println!("cargo::rustc-check-cfg=cfg(ra_os_census)");
    println!("cargo::rustc-check-cfg=cfg(ra_no_virtual_alloc2)");
    println!("cargo::rerun-if-env-changed=OPT_LEVEL");
    println!("cargo::rerun-if-changed=build.rs");
    if matches!(std::env::var("OPT_LEVEL").as_deref(), Ok("2" | "3")) {
        println!("cargo::rustc-cfg=ra_opt_scanned");
    }
}
