# SPDX-License-Identifier: MPL-2.0
"""Fail unless a built program really carries its icon. Nothing is started.

check_icons.py Setup.exe [App.ico]   every size, or exactly the sizes of App.ico
check_icons.py "Maktab Setup.app"    the icon named in Info.plist
"""

import plistlib
import struct
import sys
from pathlib import Path

SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
PNG = b"\x89PNG\r\n\x1a\n"


def icon_size(image):
    """The real width and height of one icon image, not what its entry says."""
    if image[:8] == PNG:
        return struct.unpack(">II", image[16:24])
    size, width, height = struct.unpack("<Iii", image[:12])
    if size != 40:
        raise ValueError("unknown icon image")
    return width, height // 2


def exe_icons(data):
    """The sizes in each icon group of a Windows program, the first group first."""
    pe = struct.unpack_from("<I", data, 0x3C)[0]
    if data[:2] != b"MZ" or data[pe : pe + 4] != b"PE\0\0":
        raise ValueError("not a Windows program")
    count, optional = struct.unpack_from("<H12xH", data, pe + 6)
    plus = struct.unpack_from("<H", data, pe + 24)[0] == 0x20B
    root = struct.unpack_from("<I", data, pe + 24 + (112 if plus else 96) + 16)[0]
    sections = [
        struct.unpack_from("<IIII", data, pe + 24 + optional + 40 * i + 8) for i in range(count)
    ]

    def at(rva):
        for size, start, raw_size, raw in sections:
            if start <= rva < start + max(size, raw_size):
                return rva - start + raw
        raise ValueError("broken resources")

    if not root:
        return []
    base = at(root)

    def entries(offset):
        named, ids = struct.unpack_from("<HH", data, base + offset + 12)
        for i in range(named + ids):
            name, child = struct.unpack_from("<II", data, base + offset + 16 + 8 * i)
            yield name, child

    def content(child):
        while child & 0x80000000:
            child = next(entries(child & 0x7FFFFFFF))[1]
        rva, size = struct.unpack_from("<II", data, base + child)
        start = at(rva)
        return data[start : start + size]

    kinds = {
        kind: [(name, content(child)) for name, child in entries(offset & 0x7FFFFFFF)]
        for kind, offset in entries(0)
        if kind in (3, 14)
    }
    images = dict(kinds.get(3, []))
    groups = []
    for _, group in kinds.get(14, []):
        found = []
        for i in range(struct.unpack_from("<H", group, 4)[0]):
            image = images[struct.unpack_from("<H", group, 6 + 14 * i + 12)[0]]
            found.append(icon_size(image)[0])
        groups.append(sorted(found))
    return groups


def ico_sizes(data):
    sizes = []
    for i in range(struct.unpack_from("<H", data, 4)[0]):
        length, start = struct.unpack_from("<II", data, 6 + 16 * i + 8)
        sizes.append(icon_size(data[start : start + length])[0])
    return sorted(sizes)


def icns_sizes(data):
    if data[:4] != b"icns" or struct.unpack(">I", data[4:8])[0] != len(data):
        raise ValueError("not a Mac icon")
    sizes, offset = set(), 8
    while offset < len(data):
        length = struct.unpack(">I", data[offset + 4 : offset + 8])[0]
        image = data[offset + 8 : offset + length]
        if image[:8] == PNG:
            sizes.add(icon_size(image)[0])
        offset += length
    return sorted(sizes)


def app_icon(app):
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    name = info.get("CFBundleIconFile")
    if not name:
        raise ValueError("Info.plist names no icon")
    path = app / "Contents/Resources" / name
    return icns_sizes((path if path.suffix else path.with_suffix(".icns")).read_bytes())


def main():
    path = Path(sys.argv[1])
    if path.is_dir():
        found = app_icon(path)
        missing = {128, 256, 512, 1024} - set(found)
    else:
        groups = exe_icons(path.read_bytes())
        if not groups:
            raise ValueError("no icon: Windows shows its default program icon")
        found = groups[0]
        wanted = ico_sizes(Path(sys.argv[2]).read_bytes()) if len(sys.argv) > 2 else SIZES
        missing = set(wanted) - set(found)
    if missing:
        raise ValueError(f"icon sizes {sorted(missing)} are missing, found {found}")
    print(f"{path.name}: icon sizes {', '.join(map(str, found))}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, KeyError, ValueError, StopIteration, struct.error) as error:
        sys.exit(f"::error::{sys.argv[1]}: {error}")
