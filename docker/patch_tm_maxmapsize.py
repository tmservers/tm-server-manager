#!/usr/bin/env python3
"""
Remove the ~7 MB map size limit ("Map size exceeds the limit.") from the
Trackmania 2020 dedicated server (TrackmaniaServer.exe / TrackmaniaServer).

The limit is the engine global `MaxChallengeSizeForNetwork` (default 0x006FF400
= 7,337,984 bytes). This script:
  1. sets that global's initial value to 0x7FFFFFFF (~2 GiB) - this also lifts
     the cap used by the network-side size validation, while keeping it
     overflow-safe;
  2. turns the "Map size exceeds the limit." pre-check into an unconditional
     jump (map is always accepted);
  3. turns the size check in the map file loader ("...ERROR: Load failed. Map
     size exceeds the limit.") into an unconditional jump.

Patch sites are located by byte patterns, not fixed offsets, so the script
may keep working on future server builds. It refuses to patch if a pattern is
not found exactly once. Already-patched binaries are detected and left as is.

Usage:
    python patch_tm_maxmapsize.py <TrackmaniaServer(.exe)> [-o OUTPUT]
Without -o the file is patched in place and a <file>.bak backup is written.
"""
import argparse
import re
import shutil
import struct
import sys

NEW_LIMIT = 0x7FFFFFFF
ORIG_LIMIT = 0x006FF400


def sections(d):
    """Return [(va, file_offset, size)] for PE32+ or ELF64."""
    out = []
    if d[:2] == b"MZ":
        pe = struct.unpack_from("<I", d, 0x3C)[0]
        nsec = struct.unpack_from("<H", d, pe + 6)[0]
        optsz = struct.unpack_from("<H", d, pe + 20)[0]
        base = struct.unpack_from("<Q", d, pe + 24 + 24)[0]
        so = pe + 24 + optsz
        for _ in range(nsec):
            vsz, va, rsz, raw = struct.unpack_from("<IIII", d, so + 8)
            out.append((base + va, raw, rsz))
            so += 40
        return "pe", out
    if d[:4] == b"\x7fELF":
        shoff = struct.unpack_from("<Q", d, 0x28)[0]
        shentsz, shnum = struct.unpack_from("<HH", d, 0x3A)
        for i in range(shnum):
            h = struct.unpack_from("<IIQQQQIIQQ", d, shoff + i * shentsz)
            if h[1] != 8 and h[3]:  # skip SHT_NOBITS / non-allocated
                out.append((h[3], h[4], h[5]))
        return "elf", out
    raise SystemExit("not a PE or ELF binary")


def off2va(secs, off):
    for va, raw, sz in secs:
        if raw <= off < raw + sz:
            return va + off - raw
    raise ValueError(hex(off))


def va2off(secs, va):
    for v, raw, sz in secs:
        if v <= va < v + sz:
            return raw + va - v
    raise ValueError(hex(va))


def pat(s):
    """'8B 05 ?? 76' -> compiled bytes regex"""
    return re.compile(b"".join(b"." if t == "??" else re.escape(bytes([int(t, 16)]))
                               for t in s.split()), re.S)


# Each entry: name, original pattern, patched pattern, offset of the patched
# bytes inside the match, original bytes, new bytes, and (optionally) the
# offset of a rip-relative mov that loads the limit global (to locate it).
SITES = {
    "pe": [
        ("pre-check 'Map size exceeds the limit.'",
         "8B 05 ?? ?? ?? ?? 48 39 86 E8 00 00 00 76 ?? 48 8D 05",
         "8B 05 ?? ?? ?? ?? 48 39 86 E8 00 00 00 EB ?? 48 8D 05",
         13, b"\x76", b"\xEB", 0),
        ("map loader size check",
         "8B 45 50 41 39 47 20 76 ?? 65 48 8B 04 25 58 00 00 00",
         "8B 45 50 41 39 47 20 EB ?? 65 48 8B 04 25 58 00 00 00",
         7, b"\x76", b"\xEB", None),
    ],
    "elf": [
        ("pre-check 'Map size exceeds the limit.'",
         "8B 05 ?? ?? ?? ?? 49 39 87 E8 00 00 00 76 ?? 48 8D 35",
         "8B 05 ?? ?? ?? ?? 49 39 87 E8 00 00 00 EB ?? 48 8D 35",
         13, b"\x76", b"\xEB", 0),
        ("map loader size check",
         "41 39 5E 20 0F 86 ?? ?? ?? ?? 48 83 3D",
         "41 39 5E 20 90 E9 ?? ?? ?? ?? 48 83 3D",
         4, b"\x0F\x86", b"\x90\xE9", None),
    ],
}


def find_one(d, orig, patched, name):
    m = [x.start() for x in pat(orig).finditer(d)]
    p = [x.start() for x in pat(patched).finditer(d)]
    if len(m) == 1 and not p:
        return m[0], False
    if len(p) == 1 and not m:
        return p[0], True
    raise SystemExit(f"[!] {name}: pattern matched {len(m)} unpatched / {len(p)} "
                     f"patched times (need exactly 1) - unsupported build, aborting")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("binary")
    ap.add_argument("-o", "--output")
    a = ap.parse_args()

    d = bytearray(open(a.binary, "rb").read())
    kind, secs = sections(d)
    print(f"[*] {a.binary}: {kind.upper()}, {len(d)} bytes")

    global_off = None
    changes = 0
    for name, orig, patched, at, old, new, movoff in SITES[kind]:
        pos, done = find_one(d, orig, patched, name)
        site = pos + at
        if movoff is not None:  # rip-relative 'mov eax, [rip+disp32]' (6 bytes)
            ins = pos + movoff
            disp = struct.unpack_from("<i", d, ins + 2)[0]
            global_off = va2off(secs, off2va(secs, ins) + 6 + disp)
        if done:
            print(f"[=] {name} @ VA {off2va(secs, site):#x}: already patched")
            continue
        assert d[site:site + len(old)] == old
        d[site:site + len(new)] = new
        changes += 1
        print(f"[+] {name} @ VA {off2va(secs, site):#x} (file {site:#x}): "
              f"{old.hex(' ')} -> {new.hex(' ')}")

    cur = struct.unpack_from("<I", d, global_off)[0]
    gva = off2va(secs, global_off)
    if cur == NEW_LIMIT:
        print(f"[=] MaxChallengeSizeForNetwork @ VA {gva:#x}: already {NEW_LIMIT:#x}")
    else:
        if cur != ORIG_LIMIT:
            print(f"[!] MaxChallengeSizeForNetwork is {cur:#x} (expected {ORIG_LIMIT:#x}),"
                  f" patching anyway")
        struct.pack_into("<I", d, global_off, NEW_LIMIT)
        changes += 1
        print(f"[+] MaxChallengeSizeForNetwork @ VA {gva:#x} (file {global_off:#x}): "
              f"{cur:#x} ({cur:,} bytes) -> {NEW_LIMIT:#x}")

    if not changes:
        print("[=] nothing to do")
        return
    out = a.output or a.binary
    if not a.output:
        shutil.copy2(a.binary, a.binary + ".bak")
        print(f"[*] backup written to {a.binary}.bak")
    open(out, "wb").write(d)
    if out != a.binary:
        shutil.copymode(a.binary, out)
    print(f"[*] wrote {out} ({changes} change(s))")


if __name__ == "__main__":
    main()
