"""probe.py <case> <jobs> <arm> [KEY=VAL ...]  -> peak working set / commit, parity, stderr tail"""
import os, sys
from pathlib import Path
sys.path.insert(0, r"E:\coding\fast-decomp-corpus")
import ab
case, jobs, arm = sys.argv[1], int(sys.argv[2]), sys.argv[3]
for kv in sys.argv[4:]:
    k, v = kv.split("=", 1); os.environ[k] = v
binary = {c[0]: c[1] for c in ab.CASES}[case]
exe = Path(arm) if arm.endswith(".exe") else ab.BINS[arm]
out = Path(__file__).parent / "out" / f"{case}-{jobs}-{Path(arm).stem}.json"
d = ab.run_once(exe, binary, jobs, out)
tag = " ".join(sys.argv[4:]) or "-"
print(f"{case} j{jobs} {Path(arm).stem:22} [{tag}] ws {d['_peak_ws']/2**20:8.1f} MiB  commit {d['_peak_commit']/2**20:8.1f} MiB  total {d['wall_seconds']['total']:.3f}s cpu/wall {d['_cpu_over_wall']:.2f}  out_bytes {d['output_bytes']}")
if os.environ.get("SHOWERR"):
    print(out.with_suffix(".err").read_text(errors="replace"))
