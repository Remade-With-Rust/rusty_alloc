"""rusty_alloc against the Windows heap on one real, threaded Rust program.

    python ab.py CORPUS_DIR ROUNDS NAME=EXE NAME=EXE ...

The program is fast-decomp, a third-party decompiler, run as `fast-decomp bench FILE --jobs N --json` over three Windows
executables. Each arm is the same source with another global allocator; the
README here says how to build them. The first arm is the baseline. Arms are
interleaved and the order rotates each round, so slow drift does not land on
one of them. Give the baseline twice (`system-b=...`) for the null arm: a
difference smaller than the one between the two copies is not a result.

Per run: the program's own total wall seconds, the process's processor time
(steadier than the wall on a shared machine, though not immune), and its peak commit
charge and peak working set as Windows counted them. `output_bytes` must be
the same in every arm, or the arms did different work and the run stops.
"""
import ctypes, hashlib, io, json, statistics, subprocess, sys, urllib.request, zipfile
from ctypes import wintypes
from pathlib import Path

FILES = {  # name: (sha256 of the executable, zip url, member)
    "ninja": ("68865c3276d449d746cea5065fdec2baf755d7813e161ab04205b0907b2629b8",
              "https://github.com/ninja-build/ninja/releases/download/v1.12.1/ninja-win.zip", "ninja.exe"),
    "openttd": ("d8ef27fb59b57a4a0de4829d7a985b44e879679d886ee804acded9b95fd23434",
                "https://cdn.openttd.org/openttd-releases/14.1/openttd-14.1-windows-win64.zip",
                "openttd-14.1-windows-win64/openttd.exe"),
    "godot": ("b554ba80fb2ad8f1817bc21242ac8adbb9e41f806c49ad5cc73603db71fee32f",
              "https://github.com/godotengine/godot/releases/download/4.3-stable/Godot_v4.3-stable_win64.exe.zip",
              "Godot_v4.3-stable_win64.exe"),
}
CASES = [("ninja", 1), ("ninja", 6), ("openttd", 6), ("godot", 6)]


class Counters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
        (n, ctypes.c_size_t) for n in ("peak_ws", "ws", "qpp", "qp", "qpn", "qn", "commit", "peak_commit")]


def fetch(corpus, name):
    sha, url, member = FILES[name]
    path = corpus / f"{name}.exe"
    if not path.exists():
        req = urllib.request.Request(url, headers={"User-Agent": "corpus-fetch"})
        data = zipfile.ZipFile(io.BytesIO(urllib.request.urlopen(req).read())).read(member)
        if hashlib.sha256(data).hexdigest() != sha:
            raise SystemExit(f"{name}: wrong hash")
        path.write_bytes(data)
    return path


def run(exe, target, jobs):
    p = subprocess.Popen([exe, "bench", str(target), "--jobs", str(jobs), "--json"],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    out = p.communicate()[0]
    c = Counters(cb=ctypes.sizeof(Counters))
    if not ctypes.windll.psapi.GetProcessMemoryInfo(wintypes.HANDLE(int(p._handle)), ctypes.byref(c), c.cb):
        raise ctypes.WinError()
    ft = [ctypes.c_uint64() for _ in range(4)]
    if not ctypes.windll.kernel32.GetProcessTimes(wintypes.HANDLE(int(p._handle)), *map(ctypes.byref, ft)):
        raise ctypes.WinError()
    if p.returncode:
        raise SystemExit(f"{exe} failed: {p.returncode}")
    d = json.loads(out)
    return d["wall_seconds"]["total"], (ft[2].value + ft[3].value) / 1e7, c.peak_commit / 2**20, c.peak_ws / 2**20, d["output_bytes"]


def main():
    corpus, rounds = Path(sys.argv[1]), int(sys.argv[2])
    arms = dict(a.split("=", 1) for a in sys.argv[3:])
    names = list(arms)
    # Two arms with one binary compare nothing. The null arm names the same
    # PATH twice; the same bytes under two paths is a build that ignored its
    # feature or its patch (2026-12-23: three "arms", one hash).
    seen = {}
    for path in {str(Path(a).resolve()) for a in arms.values()}:
        other = seen.setdefault(hashlib.sha256(Path(path).read_bytes()).hexdigest(), path)
        if other != path:
            raise SystemExit(f"the same program twice: {other} and {path}")
    for case, jobs in CASES:
        target, rows, work = fetch(corpus, case), {n: [] for n in names}, set()
        for r in range(rounds + 1):  # round 0 warms the file cache and is dropped
            k = r % len(names)
            for n in names[k:] + names[:k]:
                *row, out = run(arms[n], target, jobs)
                work.add(out)
                if r:
                    rows[n].append(row)
        if len(work) != 1:
            raise SystemExit(f"{case}: the arms did different work: {work}")
        print(f"{case}, {jobs} threads, {rounds} rounds, output {work.pop():,} bytes")
        base = rows[names[0]]
        for n in names:
            t, u, c, w = zip(*rows[n])
            ratio = [a / b[0] for a, b in zip(t, base)]
            cpu = statistics.median(a / b[1] for a, b in zip(u, base))
            cb = statistics.median(x[2] for x in base)
            print(f"  {n:10} time {statistics.median(t):7.3f} s  paired {statistics.median(ratio):.3f}x"
                  f"  faster {sum(q < 1 for q in ratio)}/{rounds}  cpu {cpu:.3f}x"
                  f"   commit {statistics.median(c):7.1f} MiB  {statistics.median(c) / cb:.2f}x"
                  f"   working set {statistics.median(w):7.1f} MiB", flush=True)


main()
