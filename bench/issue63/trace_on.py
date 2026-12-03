"""TEMPORARY instrumentation, never to land: an event trace of spans, page
extends and OS commits, dumped at exit. Backs the files up first; restore with
`trace_on.py <root> off`.

Events are (kind, a, n):
  0 bump    a = global slice (addr >> 16), n = slices | lazy kind << 20
  1 reuse   the same
  2 free    a = global slice, n = slices
  4 extend  a = global slice of the page, n = carved bytes / 4096 (ceil)
  5 commit  a = addr >> 12, n = pages
  6 uncommit a = addr >> 12, n = pages
  7 huge    a = addr >> 12 of the segment, n = block bytes / 4096
"""
import shutil
import sys

root = sys.argv[1]
src = root + "/crates/rusty_alloc/src/"
bak = root + "/bench/issue63/.bak/"
FILES = ["segment.rs", "page.rs", "os.rs"]
if len(sys.argv) > 2 and sys.argv[2] == "off":
    for f in FILES:
        shutil.copyfile(bak + f, src + f)
    print("restored")
    sys.exit(0)
import os

os.makedirs(bak, exist_ok=True)
for f in FILES:
    shutil.copyfile(src + f, bak + f)


def edit(p, pairs):
    s = open(p, newline="", encoding="utf-8").read()
    for old, new in pairs:
        assert s.count(old) == 1, (p, old[:70], s.count(old))
        s = s.replace(old, new)
    open(p, "w", newline="", encoding="utf-8").write(s)


edit(src + "segment.rs", [
("""                span_mark(seg, s, idx, slices, slices);
                (*s).purged = false;""",
"""                span_mark(seg, s, idx, slices, slices);
                crate::os::trace_ev(1, (seg.addr() >> 16) + idx, slices | (usize::from(lazy) + usize::from(large)) << 20);
                (*s).purged = false;"""),
("""        span_mark(seg, start, idx, slices, 1);
        (*start).lazy_end = lazy_end;""",
"""        span_mark(seg, start, idx, slices, 1);
        crate::os::trace_ev(0, (seg.addr() >> 16) + idx, slices | (usize::from(lazy) + usize::from(large)) << 20);
        (*start).lazy_end = lazy_end;"""),
("""        let (freed_idx, freed_len) = (idx, len);""",
"""        let (freed_idx, freed_len) = (idx, len);
        crate::os::trace_ev(2, (seg.addr() >> 16) + idx, len);"""),
("""        Ok((seg, block))""",
"""        crate::os::trace_ev(7, seg.addr() >> 12, (*page).block_size >> 12);
        Ok((seg, block))"""),
])
edit(src + "page.rs", [
("""        (*page).capacity = (capacity + take) as u32;""",
"""        (*page).capacity = (capacity + take) as u32;
        crate::os::trace_ev(4, area.addr() >> 16, ((capacity + take) * bsize).div_ceil(4096));"""),
])
edit(src + "os.rs", [
("""    let r = unsafe { prim::commit(ptr, page_align_up(size)) };""",
"""    let r = unsafe { prim::commit(ptr, page_align_up(size)) };
    if r.is_ok() {
        trace_ev(5, ptr.addr() >> 12, page_align_up(size) >> 12);
    }"""),
("""pub unsafe fn decommit(ptr: *mut u8, size: usize) -> Result<bool, PrimError> {
    // SAFETY: forwarded contract.
    unsafe { prim::decommit(ptr, page_align_up(size)) }
}""",
"""pub unsafe fn decommit(ptr: *mut u8, size: usize) -> Result<bool, PrimError> {
    // SAFETY: forwarded contract.
    let r = unsafe { prim::decommit(ptr, page_align_up(size)) };
    if r.is_ok() {
        trace_ev(6, ptr.addr() >> 12, page_align_up(size) >> 12);
    }
    r
}

const TRACE_CAP: usize = 1 << 20;
static TRACE: [core::sync::atomic::AtomicU64; 2 * TRACE_CAP] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 2 * TRACE_CAP];
static TRACE_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// TEMPORARY: record one event.
#[allow(missing_docs)]
#[inline]
pub fn trace_ev(kind: u64, a: usize, n: usize) {
    use core::sync::atomic::Ordering::Relaxed;
    let i = TRACE_N.fetch_add(1, Relaxed);
    if i < TRACE_CAP {
        TRACE[2 * i + 1].store(n as u64, Relaxed);
        TRACE[2 * i].store((kind << 56) | a as u64 | (1 << 63), Relaxed);
    }
}

/// TEMPORARY: write the trace to `RA_TRACE_FILE`.
#[allow(missing_docs)]
#[unsafe(no_mangle)]
pub extern "C" fn ra_trace_dump() {
    use core::sync::atomic::Ordering::Relaxed;
    use std::io::Write;
    let n = TRACE_N.load(Relaxed).min(TRACE_CAP);
    let mut out = std::string::String::new();
    for i in 0..n {
        let v = TRACE[2 * i].load(Relaxed);
        if v >> 63 == 0 {
            continue;
        }
        let v = v & !(1 << 63);
        out.push_str(&std::format!("{} {} {}\\n", v >> 56, v & ((1 << 56) - 1), TRACE[2 * i + 1].load(Relaxed)));
    }
    if let Ok(p) = std::env::var("RA_TRACE_FILE") {
        let _ = std::fs::File::create(p).and_then(|mut f| f.write_all(out.as_bytes()));
    }
    std::eprintln!("[trace] {} events (cap {})", TRACE_N.load(Relaxed), TRACE_CAP);
}"""),
])
print("trace on")
