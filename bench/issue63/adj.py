"""For each large span, at the moment it is freed: was the slice after it the cursor or free? (An upper bound on growth in place.)"""
import sys, collections
ev = [tuple(map(int, l.split())) for l in open(sys.argv[1])]
SEG = 512
live = {}      # slice -> span start
spans = {}
cursor = collections.defaultdict(int)
res = collections.Counter(); mib = collections.Counter()
for k, a, n in ev:
    if k in (0, 1):
        sl = n & 0xFFFFF
        spans[a] = sl
        for s in range(a, a + sl): live[s] = a
        cursor[a // SEG] = max(cursor[a // SEG], a + sl)
    elif k == 2 and a in spans:
        sl = spans.pop(a)
        for s in range(a, a + sl): live.pop(s, None)
        if sl >= 2 and sl != 8 or sl > 8:
            nxt = a + sl
            if nxt % SEG == 0: w = "segment end"
            elif nxt >= cursor[a // SEG]: w = "cursor follows"
            elif nxt not in live:
                run = 0
                while nxt + run not in live and nxt + run < cursor[a // SEG]: run += 1
                w = "free span follows, at least as long" if run >= sl else "free span follows, shorter"
            else: w = "live span follows"
            res[w] += 1; mib[w] += sl / 16
tot = sum(mib.values())
for w, c in res.most_common(): print(f"  {w:38} {c:5} spans {mib[w]:8.1f} MiB {100 * mib[w] / tot:5.1f} %")
