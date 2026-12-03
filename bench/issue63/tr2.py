import sys, collections
ev = [tuple(map(int, l.split())) for l in open(sys.argv[1])]
print("events", len(ev), "(cap 262144)", dict(collections.Counter(k for k, *_ in ev)))
span = {}   # (seg, idx) -> [slices, ext_4k]
commit = collections.defaultdict(int); front = collections.defaultdict(int)
peak = (0,)
def totals():
    sl = sum(v[0] for v in span.values()); ex = sum(min(v[1], v[0] * 16) for v in span.values())
    return sl, ex
cur_sl = 0
for j, (k, s, i, n) in enumerate(ev):
    if k in (0, 1):
        span[(s, i)] = [n, 0]; cur_sl += n
        if k == 0: front[s] = i + n
    elif k == 2:
        v = span.pop((s, i), None)
        if v: cur_sl -= v[0]
    elif k == 3: commit[s] = i + n
    elif k == 4:
        if (s, i) in span: span[(s, i)][1] = n
    if cur_sl > peak[0]:
        peak = (cur_sl, j, {k2: list(v) for k2, v in span.items()}, dict(front), dict(commit))
mb = lambda sl: sl * 65536 / 2**20
sl, j, sp, fr, cm = peak
by = collections.defaultdict(lambda: [0, 0, 0])
for (s, i), (n, e) in sp.items():
    cls = "small page (1 slice)" if n == 1 else "medium page (8 slices)" if n == 8 else "large span"
    # a large span is one block: its trace 'ext' is the block size
    b = by[cls]; b[0] += 1; b[1] += n * 16; b[2] += min(e, n * 16)
print(f"at span peak (event {j}): {len(sp)} spans, {mb(sl):.2f} MiB carved; segments {len(fr)}; frontier {mb(sum(fr.values())):.2f} MiB; committed {mb(sum(cm.values())):.2f} MiB")
print(f"{'kind':24} {'spans':>6} {'carved MiB':>11} {'in blocks MiB':>14} {'unused MiB':>11}")
T = [0, 0, 0]
for cls, (c, a, e) in sorted(by.items()):
    print(f"{cls:24} {c:6} {a/256:11.2f} {e/256:14.2f} {(a-e)/256:11.2f}")
    T[0] += c; T[1] += a; T[2] += e
print(f"{'total':24} {T[0]:6} {T[1]/256:11.2f} {T[2]/256:14.2f} {(T[1]-T[2])/256:11.2f}")
print(f"header slices: {len(fr)} x 64 KiB; committed beyond frontier {mb(sum(cm.values()) - sum(fr.values())):.2f} MiB; free spans under frontier {mb(sum(fr.values()) - sl) - len(fr)*0.0625:.2f} MiB")
