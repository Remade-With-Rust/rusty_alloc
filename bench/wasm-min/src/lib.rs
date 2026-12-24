//! The smallest consumer worth measuring: it grows a `Vec`, boxes a number and
//! frees both. What `--features ra` adds to it is the README's "bytes added"
//! number; `measure.sh` builds both and prints it.
#[cfg(feature = "ra")]
#[global_allocator]
static A: rusty_alloc_api::RustyAlloc = rusty_alloc_api::RustyAlloc;
#[no_mangle]
pub extern "C" fn run(n: u32) -> u32 {
    let mut v: Vec<u32> = Vec::new();
    for i in 0..n { v.push(i ^ n); }
    let b = Box::new(n);
    v.iter().fold(*b, |a, x| a.wrapping_add(*x))
}
