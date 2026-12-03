"""cgsum.py <callgrind out> [<second>]: allocator self instructions by function, and call counts."""
import re, subprocess, sys, collections
def load(path):
    txt = subprocess.run(["callgrind_annotate", "--threshold=100", path], capture_output=True, text=True).stdout
    by = collections.Counter(); total = 0
    for l in txt.splitlines():
        m = re.match(r"\s*([\d,]+) \(\s*[\d.]+%\)\s+(\S+?):(.+?)(?: \[.*)?$", l)
        if not m: continue
        ir = int(m[1].replace(",", "")); f, fn = m[2], m[3]
        if "rusty_alloc" not in l and "librusty" not in l: continue
        by[fn] += ir; total += ir
    calls = collections.Counter(); names = {}; cur = None
    for l in open(path, errors="replace"):
        if l.startswith("cfn="):
            m = re.match(r"cfn=\((\d+)\)(?: (.*))?", l)
            if m:
                if m[2]: names[m[1]] = m[2].strip()
                cur = names.get(m[1])
        elif l.startswith("calls=") and cur:
            calls[cur] += int(l.split("=")[1].split()[0])
    return by, total, calls
a = load(sys.argv[1]); b = load(sys.argv[2]) if len(sys.argv) > 2 else None
print(f"allocator self Ir: {a[1]:,}" + (f" -> {b[1]:,} ({b[1]-a[1]:+,})" if b else ""))
src = b or a
for fn, ir in src[0].most_common(26):
    old = a[0].get(fn, 0)
    c = next((v for k, v in src[2].items() if fn.split("::")[-1] in k), 0)
    print(f"  {ir:>12,} {'' if not b else f'{ir-old:+10,}'}  calls~{c:>9,}  {fn[:80]}")
if b:
    for k in ("clock_gettime", "schedule_purge", "purge_tick", "purge_aged", "span_free", "span_alloc", "retire_span", "fresh_page", "mprotect", "madvise"):
        ca = sum(v for n, v in a[2].items() if k in n); cb = sum(v for n, v in b[2].items() if k in n)
        print(f"  calls {k:16} {ca:>8,} -> {cb:>8,}")
