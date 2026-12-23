# SPDX-License-Identifier: MPL-2.0
"""Give a Windows program the app's icon if it has none. Run before signing.

embed_icon.py App.exe App.ico

A program that already has an icon stays as it is. Its other resources, such as
the manifest and the version, always stay.
"""

import ctypes
import struct
import sys
from pathlib import Path

from check_icons import exe_icons

RT_ICON, RT_GROUP_ICON, ENGLISH = 3, 14, 0x409


def main():
    program, icon = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).read_bytes()
    if exe_icons(program.read_bytes()):
        print(f"{program.name} has its own icon")
        return
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.BeginUpdateResourceW.restype = ctypes.c_void_p
    kernel.BeginUpdateResourceW.argtypes = [ctypes.c_wchar_p, ctypes.c_int]
    kernel.UpdateResourceW.argtypes = [
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_ushort,
        ctypes.c_char_p,
        ctypes.c_uint32,
    ]
    kernel.EndUpdateResourceW.argtypes = [ctypes.c_void_p, ctypes.c_int]

    def check(result):
        if not result:
            raise ctypes.WinError(ctypes.get_last_error())
        return result

    update = check(kernel.BeginUpdateResourceW(str(program), False))
    count = struct.unpack_from("<H", icon, 4)[0]
    group = icon[:6]
    for i in range(count):
        # The file's entry ends in an offset, the program's in a resource id.
        entry = icon[6 + 16 * i : 6 + 16 * i + 12]
        size, start = struct.unpack_from("<II", icon, 6 + 16 * i + 8)
        image = icon[start : start + size]
        check(kernel.UpdateResourceW(update, RT_ICON, i + 1, ENGLISH, image, size))
        group += entry + struct.pack("<H", i + 1)
    check(kernel.UpdateResourceW(update, RT_GROUP_ICON, 1, ENGLISH, group, len(group)))
    check(kernel.EndUpdateResourceW(update, False))
    print(f"{program.name} has the app's icon now")


if __name__ == "__main__":
    main()
