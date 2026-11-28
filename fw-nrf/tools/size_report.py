#!/usr/bin/env python3
"""Flash/RAM contributors of a fw-nrf ELF. Usage: size_report.py <elf> [topN]
Uses the rustup llvm-tools (llvm-nm -S -C); attributes each symbol to a crate by its demangled path."""
import subprocess, sys, re, collections, os, glob
elf = sys.argv[1]; topn = int(sys.argv[2]) if len(sys.argv) > 2 else 25
sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
nm = glob.glob(sysroot + "/lib/rustlib/*/bin/llvm-nm")[0]
out = subprocess.check_output([nm, "-S", "-C", "--defined-only", elf], text=True)
def crate(n):
    s = n
    while s[:1] in "<&": s = s[1:]
    for p in ("dyn ", "mut ", "const ", "[", "("):
        if s.startswith(p): s = s[len(p):]
    m = re.match(r"([A-Za-z_][A-Za-z0-9_]*)::", s)
    if m: return m.group(1)
    m = re.match(r"([a-z]+)_", s)
    return "C:" + (m.group(1) if m else "other")
flash = collections.Counter(); ram = []; fsyms = []; cnt = collections.Counter()
for l in out.splitlines():
    p = l.split(None, 3)
    if len(p) < 4: continue
    addr, size, t, name = int(p[0], 16), int(p[1], 16), p[2], p[3]
    if t in "tTrRdD" and addr < 0x20000000 and size:
        flash[crate(name)] += size; fsyms.append((size, name))
    if t in "bBdD" and addr >= 0x20000000 and size: ram.append((size, name, t))
print("== flash by crate (symbols only; sum %d)" % sum(flash.values()))
for c, s in flash.most_common(topn): print("%8d %s" % (s, c))
print("== top flash symbols")
for s, n in sorted(fsyms, reverse=True)[:topn]: print("%8d %s" % (s, n[:150]))
print("== top RAM statics (sum %d)" % sum(r[0] for r in ram))
for s, n, t in sorted(ram, reverse=True)[:topn]: print("%8d %s %s" % (s, t, n[:120]))
def tot(pat): return sum(s for s, n in fsyms if re.search(pat, n))
print("== groups (flash)")
for k, pat in [("core::fmt", r"core::fmt|core::num::fmt|fmt::(Arguments|Formatter)|<.*as core::fmt::"),
  ("panic/unwrap", r"core::panicking|core::result::unwrap_failed|core::option::(unwrap|expect)|slice_(index|end|start)|panic_"),
  ("trouble_host", r"trouble_host"), ("nrf_sdc/mpsl", r"nrf_sdc|nrf_mpsl|^(sdc|mpsl|hci|ll)_"),
  ("crypto", r"sha2|p256|curve25519|ed25519|chacha|aes|poly1305|hmac|ecdsa|crypto|primeorder|crypto_bigint|subtle"),
  ("littlefs", r"littlefs|^lfs"), ("embassy", r"embassy_"), ("embermesh+meshcore+em_*", r"^<?(embermesh|meshcore|em_app|em_radio)")]:
    print("%8d %s" % (tot(pat), k))
