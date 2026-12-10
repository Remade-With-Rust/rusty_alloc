import subprocess, ctypes, sys
from ctypes import wintypes
k = ctypes.WinDLL("kernel32"); ps = ctypes.WinDLL("psapi")
class PMC(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("pf", wintypes.DWORD)] + [(n, ctypes.c_size_t) for n in ("peakws", "ws", "a", "b", "c", "d", "pagefile", "peakpagefile")]
k.OpenProcess.restype = wintypes.HANDLE
ps.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(PMC), wintypes.DWORD]
def faults(exe, mode):
    p = subprocess.Popen([exe, mode], stdout=subprocess.PIPE, text=True)
    h = k.OpenProcess(0x1000 | 0x0400, False, p.pid)
    p.communicate()
    m = PMC(); m.cb = ctypes.sizeof(PMC)
    ps.GetProcessMemoryInfo(h, ctypes.byref(m), m.cb)
    return m.pf
arms = sys.argv[1].split(",")
for mode in sys.argv[2:]:
    rows = {a: [] for a in arms}
    for r in range(5):
        for a in arms[r % len(arms):] + arms[:r % len(arms)]:
            rows[a].append(faults(f"E:/coding/fd-i63/microbench/mb-{a}.exe", mode))
    print(f"{mode:11} faults min/med: " + "   ".join(f"{a} {min(v):>8,}/{sorted(v)[2]:>8,}" for a, v in rows.items()), flush=True)
