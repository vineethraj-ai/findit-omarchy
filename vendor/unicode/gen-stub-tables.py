#!/usr/bin/env python3
"""W1-D stub table generator (stdlib only).

Emits vendor/unicode/{nfkd.bin,casefold.bin,VERSION,SHA256SUMS} in the layout
described in FORMAT.md, over a reduced code point range (Latin-1 through
Cyrillic, Latin Extended Additional, general punctuation, letterlike symbols,
kana, alphabetic presentation forms, halfwidth/fullwidth forms). The full
generator is Scripts/gen-unicode-tables.py (W1-I); its output supersedes this.

Usage: python3 vendor/unicode/gen-stub-tables.py [outdir]
"""
import hashlib
import os
import struct
import sys
import unicodedata

RANGES = [
    (0x0080, 0x024F),  # Latin-1 Supplement, Latin Extended-A/B
    (0x0250, 0x02FF),  # IPA, spacing modifier letters
    (0x0300, 0x036F),  # combining diacritical marks (no entries; kept for completeness)
    (0x0370, 0x03FF),  # Greek and Coptic
    (0x0400, 0x052F),  # Cyrillic (+ supplement)
    (0x1E00, 0x1EFF),  # Latin Extended Additional
    (0x2000, 0x206F),  # General punctuation
    (0x2100, 0x214F),  # Letterlike symbols
    (0x2160, 0x218F),  # Number forms
    (0x3000, 0x30FF),  # CJK symbols, Hiragana, Katakana
    (0xFB00, 0xFB4F),  # Alphabetic presentation forms (ligatures)
    (0xFF00, 0xFFEF),  # Halfwidth and fullwidth forms
]


def cps():
    for lo, hi in RANGES:
        for cp in range(lo, hi + 1):
            yield cp


def nfkd_entries():
    out = {}
    for cp in cps():
        s = chr(cp)
        d = unicodedata.normalize("NFKD", s)
        if d != s:
            out[cp] = [ord(ch) for ch in d]
    return out


def casefold_entries():
    out = {}
    for cp in cps():
        s = chr(cp)
        f = s.casefold()
        if len(f) != 1:
            f = s.lower()
        if len(f) == 1 and f != s:
            out[cp] = [ord(f)]
    return out


def encode(entries):
    index = []
    data = []
    for cp in sorted(entries):
        seq = entries[cp]
        index.append((cp, len(data)))
        data.append(len(seq))
        data.extend(seq)
    buf = bytearray(b"FUNI")
    buf += struct.pack("<III", 1, len(index), 0)
    for cp, off in index:
        buf += struct.pack("<II", cp, off)
    for v in data:
        buf += struct.pack("<I", v)
    return bytes(buf)


def main():
    outdir = sys.argv[1] if len(sys.argv) > 1 else os.path.dirname(os.path.abspath(__file__))
    files = {"nfkd.bin": encode(nfkd_entries()), "casefold.bin": encode(casefold_entries())}
    sums = []
    for name, blob in files.items():
        with open(os.path.join(outdir, name), "wb") as f:
            f.write(blob)
        sums.append("%s  %s" % (hashlib.sha256(blob).hexdigest(), name))
    with open(os.path.join(outdir, "VERSION"), "w") as f:
        f.write(unicodedata.unidata_version + "\n")
    with open(os.path.join(outdir, "SHA256SUMS"), "w") as f:
        f.write("\n".join(sums) + "\n")
    print("unicode", unicodedata.unidata_version, {k: len(v) for k, v in files.items()})


if __name__ == "__main__":
    main()
