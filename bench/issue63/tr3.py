"""Decompose a trace from trace_on.py at the moment of peak commit.

usage: tr3.py <trace file> [probe stderr file]
"""
import collections
import re
import sys

ev = [tuple(map(int, l.split())) for l in open(sys.argv[1])]
PPS = 16  # 4 KiB pages per 64 KiB slice
SEG = 512  # slices per segment
MIB = 256  # pages per MiB

committed = set()
spans = {}  # global slice -> [slices, kind, ext pages]
carved = set()  # slices ever carved and not yet released with their segment
huge = {}  # segment page index -> block pages
peak = (0, None)


def snapshot(i):
    return (len(committed), i, set(committed), {k: list(v) for k, v in spans.items()}, set(carved), dict(huge))


count = collections.Counter()
for i, (k, a, n) in enumerate(ev):
    count[k] += 1
    if k in (0, 1):
        slices, flag = n & 0xFFFFF, n >> 20
        kind = "small" if slices == 1 else "medium" if (slices == 8 and flag == 1) else "large"
        spans[a] = [slices, kind, 0]
        carved.update(range(a, a + slices))
    elif k == 2:
        spans.pop(a, None)
    elif k == 4:
        if a in spans:
            spans[a][2] = n
    elif k == 5:
        committed.update(range(a, a + n))
        if len(committed) > peak[0]:
            peak = snapshot(i)
    elif k == 6:
        committed.difference_update(range(a, a + n))
        # a whole chunk given back: its slices are no longer carved
        if n >= SEG * PPS - PPS:
            base = (a // PPS) // SEG * SEG
            carved.difference_update(range(base, base + SEG))
            huge.pop(base * PPS, None)
    elif k == 7:
        huge[a] = n

n_commit, at, com, sp, carv, hg = peak
print(f"events {len(ev)} {dict(count)}; peak commit {n_commit / MIB:.2f} MiB at event {at}")
rows = collections.OrderedDict()


def add(name, pages, spans_n=0, carved_pages=0):
    r = rows.setdefault(name, [0, 0, 0])
    r[0] += spans_n
    r[1] += pages
    r[2] += carved_pages


seen = set()
for gs, (slices, kind, ext) in sp.items():
    pages = set(range(gs * PPS, (gs + slices) * PPS))
    c = len(pages & com)
    seen |= pages
    if kind == "large":
        add("large blocks", c, 1, c)
    else:
        add(f"{kind} pages", c, 1, min(ext, c))
live_slices = set()
for gs, (slices, _, _) in sp.items():
    live_slices.update(range(gs, gs + slices))
free_pages = set()
for s in carv - live_slices:
    free_pages.update(range(s * PPS, (s + 1) * PPS))
add("free spans, still committed", len(free_pages & com))
seen |= free_pages
segs = {s // SEG * SEG for s in carv}
hdr = set()
for b in segs:
    hdr.update(range(b * PPS, (b + 1) * PPS))
add("segment headers", len(hdr & com))
seen |= hdr
hpages = set()
for base, blk in hg.items():
    # the block and its header slice
    hpages.update(range(base, base + PPS + blk))
add("huge blocks", len(hpages & com - seen), len(hg), len(hpages & com - seen))
seen |= hpages
ahead = set()
for b in segs:
    ahead.update(range(b * PPS, (b + SEG) * PPS))
add("ahead of the cursor", len((ahead - seen) & com))
seen |= ahead
add("elsewhere (idle chunks, huge tails)", len(com - seen))

print(f"{'line':38} {'spans':>6} {'committed':>10} {'in blocks':>10} {'not':>8}")
tot = [0, 0]
for name, (n, pages, cv) in rows.items():
    has = name.endswith("pages") or name.endswith("blocks")
    print(f"{name:38} {n or '':>6} {pages / MIB:10.2f} " + (f"{cv / MIB:10.2f} {(pages - cv) / MIB:8.2f}" if has else ""))
    tot[0] += pages
print(f"{'sum':38} {'':>6} {tot[0] / MIB:10.2f}   (segments {len(segs)}, huge {len(hg)})")

if len(sys.argv) > 2:
    txt = open(sys.argv[2], errors="replace").read()
    b = collections.Counter()
    for m in re.finditer(r"2\^(\d+)\s+(\d+)\s+([\d.]+)", txt):
        e, n, mib = int(m[1]), int(m[2]), float(m[3])
        cls = "small (to 8 KiB)" if e < 13 else "medium (to 64 KiB)" if e < 16 else "large (to 32 MiB)" if e < 25 else "huge"
        b[cls] += mib
    m = re.search(r"last walk near peak: requested ([\d.]+) MiB", txt)
    print("requested at the probe's last peak walk:", m[1] if m else "?", "MiB:", ", ".join(f"{k} {v:.2f}" for k, v in b.items()))

# Free spans still committed at the peak: contiguous runs, and what was being committed.
fs = sorted(s for s in (carv - live_slices) if (s * PPS) in com)
runs = []
for s in fs:
    if runs and s == runs[-1][0] + runs[-1][1] and s // SEG == runs[-1][0] // SEG:
        runs[-1][1] += 1
    else:
        runs.append([s, 1])
h = collections.Counter()
for _, n in runs:
    b = "1 slice" if n == 1 else "2-7" if n < 8 else "8-63 (0.5-4 MiB)" if n < 64 else "64-255 (4-16 MiB)" if n < 256 else "256+"
    h[b] += n
print("free committed runs by length (MiB):", ", ".join(f"{k}: {v / 16:.1f}" for k, v in sorted(h.items())), f"| {len(runs)} runs")
k, a, n = ev[at]
print(f"the commit that set the peak: {n / MIB:.2f} MiB; largest free committed run {max((r[1] for r in runs), default=0) / 16:.1f} MiB")
big = [(i, n) for i, (k, a, n) in enumerate(ev[:at + 1]) if k == 5 and n >= 4 * MIB]
print("commits of 4 MiB and more before the peak:", len(big), "totalling", f"{sum(n for _, n in big) / MIB:.0f} MiB")
