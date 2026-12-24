# SPDX-License-Identifier: MPL-2.0
"""Give a Windows program the app's icon if it has none. Run before signing.

embed_icon.py App.exe App.ico

A program that already has an icon stays as it is. Its other resources, such as
the manifest and the version, always stay.
"""

import struct
import sys
from pathlib import Path

from check_icons import exe_icons
from pe_resources import update

RT_ICON, RT_GROUP_ICON = 3, 14


def main():
    program, icon = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).read_bytes()
    if exe_icons(program.read_bytes()):
        print(f"{program.name} has its own icon")
        return
    count = struct.unpack_from("<H", icon, 4)[0]
    group, images = icon[:6], []
    for i in range(count):
        # The file's entry ends in an offset, the program's in a resource id.
        entry = icon[6 + 16 * i : 6 + 16 * i + 12]
        size, start = struct.unpack_from("<II", icon, 6 + 16 * i + 8)
        images.append((RT_ICON, i + 1, icon[start : start + size]))
        group += entry + struct.pack("<H", i + 1)
    update(program, [*images, (RT_GROUP_ICON, 1, group)])
    print(f"{program.name} has the app's icon now")


if __name__ == "__main__":
    main()
