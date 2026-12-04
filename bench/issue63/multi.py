import sys, statistics
from pathlib import Path
sys.path.insert(0, r"E:\coding\fast-decomp-corpus")
import ab
case, jobs, rounds = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
arms = sys.argv[4:]
binary = {c[0]: c[1] for c in ab.CASES}[case]
rows = {a: [] for a in arms}
for r in range(rounds):
    for a in arms[r % len(arms):] + arms[:r % len(arms)]:
        exe = ab.BINS[a] if a in ab.BINS else Path(f"E:/coding/fd-i63/bin/{a}.exe")
        d = ab.run_once(exe, binary, jobs, Path(__file__).parent / "out" / f"m-{a}.json")
        rows[a].append((d["_peak_commit"] / 2**20, d["_peak_ws"] / 2**20, d["wall_seconds"]["total"]))
for a in arms:
    c = sorted(x[0] for x in rows[a]); w = sorted(x[1] for x in rows[a]); t = sorted(x[2] for x in rows[a])
    print(f"{case} j{jobs} {a:10} commit med {statistics.median(c):7.1f} [{c[0]:.0f}..{c[-1]:.0f}]  ws med {statistics.median(w):7.1f}  time med {statistics.median(t):.3f} min {t[0]:.3f}", flush=True)
