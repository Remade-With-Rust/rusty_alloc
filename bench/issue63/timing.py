"""timing.py FIXEXE: interleaved rounds of system / 2.6.0 / fix / system-b on the issue's cases."""
import sys, statistics
from pathlib import Path
sys.path.insert(0, r"E:\coding\fast-decomp-corpus")
import ab
arms = {"system": ab.BINS["system"], "2.6.0": ab.BINS["rusty"], "fix": Path(sys.argv[1]), "system-b": ab.BINS["system"]}
names = list(arms)
cases = [("ninja", 1, 7), ("ninja", 6, 7), ("openttd", 6, 5)]
binary = {c[0]: c[1] for c in ab.CASES}
out = Path(__file__).parent / "out"
for case, jobs, rounds in cases:
    rows = {a: [] for a in names}
    for a in names:
        ab.run_once(arms[a], binary[case], jobs, out / f"t-warm-{a}.json")
    for r in range(rounds):
        order = names[r % 4:] + names[:r % 4]
        for a in order:
            d = ab.run_once(arms[a], binary[case], jobs, out / f"t-{case}-{jobs}-{r}-{a}.json")
            rows[a].append((d["wall_seconds"]["total"], d["_cpu_over_wall"], d["_peak_commit"] / 2**20, d["_peak_ws"] / 2**20))
    print(f"== {case} j{jobs}, {rounds} rounds")
    base = [x[0] for x in rows["system"]]
    for a in names:
        t = [x[0] for x in rows[a]]
        ratios = [x / b for x, b in zip(t, base)]
        print(f"  {a:9} median {statistics.median(t):7.3f}s  min {min(t):7.3f}s  paired ratio {statistics.median(ratios):.3f}  faster {sum(1 for q in ratios if q < 1)}/{rounds}  cpu/wall {statistics.median(x[1] for x in rows[a]):.2f}  commit {statistics.median(x[2] for x in rows[a]):7.1f}  ws {statistics.median(x[3] for x in rows[a]):7.1f} MiB", flush=True)
