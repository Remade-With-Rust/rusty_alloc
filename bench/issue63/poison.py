"""Poison run: each mutation must make at least one test fail.

usage: poison.py <repo root> [name regex]

Each entry is (name, file, text to find exactly once, replacement, cargo test
arguments). A mutation the suite stays green under is a rule nothing guards.
"""
import re
import subprocess
import sys

root = sys.argv[1]
SEG, PAGE, HEAP, ALLOC = (root + "/crates/rusty_alloc/src/" + f for f in ("segment.rs", "page.rs", "heap.rs", "alloc.rs"))
LIB = ["--lib", "commit_footprint_tests"]
HEAPS = ["--test", "heaps"]
M = [
    ("reuse commits nothing", SEG,
     "                    if os::commit(area, first).is_err() {\n                        crate::stats::commit_failed();\n                        return (ptr::null_mut(), false);\n                    }\n",
     "", LIB),
    ("remainder forgets it is purged", SEG,
     "                    (*rest).purged = was_purged;", "                    (*rest).purged = false;", LIB),
    ("partly span is not a candidate for a scheduled purge", SEG,
     "            if (!(*s).purged || (*s).partly) && len >= PURGE_MIN_SLICES {\n                // Milliseconds this span must still wait; none when forced.",
     "            if !(*s).purged && len >= PURGE_MIN_SLICES {\n                // Milliseconds this span must still wait; none when forced.", LIB),
    ("partly span is not a candidate for the heap's look", SEG,
     "            if (!(*s).purged || (*s).partly) && len >= PURGE_MIN_SLICES {\n                let area = page_area(seg, page_index(seg, s));",
     "            if !(*s).purged && len >= PURGE_MIN_SLICES {\n                let area = page_area(seg, page_index(seg, s));", LIB),
    ("merge is not flagged partly", SEG,
     "            (*head).purged = true;\n            (*head).partly = true;\n            (*seg).purged_any = true;",
     "            (*head).purged = true;\n            (*seg).purged_any = true;", LIB),
    ("frontier commits from the old frontier", SEG,
     "        let from = have.max(idx);", "        let from = have;", LIB),
    ("a short page is freed as backed", SEG,
     "        let freed_short = PAGE_LAZY_COMMIT && (*page).lazy_end != 0;",
     "        let freed_short = false;", LIB),
    ("short reuse claims the whole span", SEG,
     "                (*s).lazy_end = if !(was_purged && lazy) {", "                (*s).lazy_end = if true {", LIB),
    ("page commit commits nothing", SEG,
     "        if os::commit(base, (want - have) * LAZY_UNIT).is_err() {\n            crate::stats::commit_failed();\n            return false;\n        }\n",
     "", LIB),
    ("a small page's first unit is not committed", SEG,
     "                if os::commit(page_area(seg, idx), LAZY_UNIT).is_err() {\n                    crate::stats::commit_failed();\n                    return (ptr::null_mut(), false);\n                }\n",
     "", LIB),
    ("a small page takes the whole slice as one unit", SEG,
     "                lazy_end = 1;\n", "                lazy_end = 0;\n", LIB),
    ("a large block's pages are not committed", SEG,
     "if end > from && os::commit(seg.cast::<u8>().add(from), end - from).is_err() {", "if false {", LIB),
    ("extend does not commit", PAGE,
     "            if end > (*page).lazy_end as usize * crate::segment::LAZY_UNIT\n                && !crate::segment::page_commit_to(page, end)\n            {\n                return;\n            }\n",
     "", LIB),
    ("extend carves a full batch on a short page", PAGE,
     "            let take = take.min(chunk.max(1));\n", "", LIB),
    ("realloc never grows a large block in place", ALLOC,
     "&& crate::segment::span_grow(seg, pg, newsize)", "&& false", LIB),
    ("any thread may grow a large block", ALLOC,
     "&& (*seg).thread_id.load(Ordering::Relaxed) == init::thread_id()\n            && crate::segment::span_grow", "&& crate::segment::span_grow", LIB),
    ("growth into the cursor commits nothing", SEG,
     "if want > from && LAZY_COMMIT && os::commit(area.add(from), want - from).is_err() {", "if false {", LIB),
    ("growth into the cursor leaves the cursor behind", SEG,
     "                (*seg).next_free_slice = (idx + need) as u32;\n", "", LIB),
    ("growth into a free span commits nothing", SEG,
     "if to > from && os::commit(area.add(from), to - from).is_err() {", "if false {", LIB),
    ("growth takes a live neighbour", SEG,
     "if next > (*seg).next_free_slice as usize || (*f).block_size != 0 {", "if next > (*seg).next_free_slice as usize {", LIB),
    ("growth takes a free span that is too short", SEG,
     "if old + flen < need {", "if false {", LIB),
    ("the remainder after growth forgets it is purged", SEG,
     "(*rest).purged = f_purged;", "(*rest).purged = false;", LIB),
    ("growth inside the last slice commits nothing", SEG,
     "} else if want > have && os::commit(area.add(have), want - have).is_err() {", "} else if false {", LIB),
    ("the heap purges at first sight", HEAP,
     "segment::purge_aged(s, now, since)", "segment::purge_aged(s, now, 0)", LIB),
    ("a span freed just after the last look is purged", SEG,
     "if now.wrapping_sub((*s).capacity) > min_age_ms", "if now.wrapping_sub((*s).capacity) + 3 > min_age_ms", LIB),
    ("the heap never ticks", HEAP,
     "            if self.purge_next != 0 {\n                self.purge_tick();\n            }\n", "", LIB),
    ("retire does not record the deadline", HEAP,
     "            if due != 0 && (self.purge_next == 0 || due < self.purge_next) {\n                self.purge_next = due;\n            }\n",
     "", LIB),
    ("a short large block reports its whole span", HEAP,
     "            (*p).block_size = if segment::PAGE_LAZY_COMMIT && (*p).lazy_end != 0 {",
     "            (*p).block_size = if false {", LIB),
    ("the large cache hands out a short span for a longer block", HEAP,
     "                && (!segment::PAGE_LAZY_COMMIT || (*c).block_size >= size)\n", "", LIB),
    ("every small page of a class is lazy", HEAP,
     "                    let first = self.bins_seen & bit == 0;", "                    let first = true;", LIB),
    ("two slices are not a purge candidate", SEG,
     "const PURGE_MIN_SLICES: usize = if crate::types::MEDIUM_PAGE_SLICES > 2 {\n    2\n",
     "const PURGE_MIN_SLICES: usize = if crate::types::MEDIUM_PAGE_SLICES > 2 {\n    3\n", LIB),
    ("a trimmed huge block's chunks go back as committed", SEG,
     "            {\n                (*seg).purged_any = true;\n                (*seg).huge_trim = used;",
     "            {\n                (*seg).huge_trim = used;", HEAPS),
    ("a huge block's tail is restored from the wrong place", SEG,
     "(seg.cast::<u8>().add(trim), (*seg).total_size - trim)", "(seg.cast::<u8>().add(trim), 4096)", HEAPS),
    ("a huge block is visited from the reservation's end", HEAP,
     "            let block = (*pg).area;", "            let block = seg.cast::<u8>().add((*seg).total_size - bsize);", HEAPS),
]
only = sys.argv[2] if len(sys.argv) > 2 else ""
bad = 0
for name, path, old, new, args in M:
    if only and not re.search(only, name):
        continue
    src = open(path, newline="", encoding="utf-8").read()
    assert src.count(old) == 1, (name, src.count(old))
    open(path, "w", newline="", encoding="utf-8").write(src.replace(old, new))
    try:
        r = subprocess.run(["cargo", "test", "-q", "-p", "rusty_alloc", *args], cwd=root, capture_output=True, text=True)
    finally:
        open(path, "w", newline="", encoding="utf-8").write(src)
    out = r.stdout + r.stderr
    code = r.returncode
    if re.search(r"^error(\[|:)", out, re.M) and "could not compile" in out:
        how, code = "DID NOT COMPILE", 0
    else:
        failed = sorted(set(re.findall(r"---- (\S+) stdout ----", out)))
        how = ", ".join(f.split("::")[-1] for f in failed) if failed else "crash"
    verdict = "caught" if code != 0 else "MISSED"
    bad += code == 0
    print(f"{verdict:7} {name}: {how}", flush=True)
print("missed:", bad)
