#!/usr/bin/env python3
"""Build and run the native pager regression using synthetic HMDATA01 packs."""

import os
from pathlib import Path
import struct
import subprocess
import tempfile
import zlib


PAGE = 16384
PREFERRED = 0x180000000


def make_pack(path):
    data = bytearray(3 * PAGE)
    # A signed target (key 2, address diversity), followed by a plain target.
    signed = 0x80 | (1 << 63) | (2 << 50) | (1 << 50) | (1 << 52) | (0x1234 << 34)
    struct.pack_into("<QQ", data, PAGE, signed, 0x90)
    struct.pack_into("<Q", data, PAGE + 8192, 0x200)
    struct.pack_into("<I", data, PAGE + 0x104, 5)  # TestReadableFileGap load
    data[2 * PAGE:2 * PAGE + 8] = b"other!!!"

    # Two 80-byte mappings follow the 64-byte header. The first mapping
    # rebases two of its four 4 KiB regions. Leave one page unmapped.
    second = PAGE if path.name == "overlap" else 3 * PAGE
    start = 4095 if path.name == "chain" else 0
    struct.pack_into("<10Q", data, 64, PAGE, PAGE, PAGE, 0x103, 4096, PREFERRED, 224, 4, 232, 0)
    struct.pack_into("<10Q", data, 144, second, PAGE, 2 * PAGE, 0x303, 0, 0, 0, 0, 236, 0)
    struct.pack_into("<4H", data, 224, start, 65535, 0, 65535)
    struct.pack_into("<II", data, 232, zlib.crc32(data[PAGE:2 * PAGE]), zlib.crc32(data[2 * PAGE:]))
    struct.pack_into("<8s16sQQQQII", data, 0, b"HMDATA01", bytes([17]) * 16, PREFERRED,
                     0x20000, 2, len(data), PAGE, zlib.crc32(data[64:PAGE]))
    if path.name == "page":
        data[PAGE + 32] ^= 1
    if path.name == "index":
        data[64] ^= 1
    path.write_bytes(data)


def main():
    root = Path(__file__).resolve().parents[1]
    with tempfile.TemporaryDirectory() as temp:
        binary = Path(temp) / "pager"
        packs = [Path(temp) / name for name in ("ok", "page", "index", "overlap", "chain")]
        for path in packs:
            make_pack(path)
        subprocess.run([os.environ.get("CXX", "clang++"), "-std=c++17", "-pthread",
                        "-Inative/platform", "-Inative/include", "tests/native_data_pager.cpp",
                        "native/platform/data_pager.cpp",
                        "native/platform/data_pager_reclaim.cpp",
                        "native/platform/data_pager_stats.cpp",
                        "-o", binary], cwd=root, check=True)
        subprocess.run([binary, *packs], cwd=temp, check=True)


if __name__ == "__main__":
    main()