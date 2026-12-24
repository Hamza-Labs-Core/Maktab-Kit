# SPDX-License-Identifier: MPL-2.0
"""A cache entry with paths into other folders, for test-installer-cache.ps1.

make_test_entry.py entry.tar outside-folder installer-name
"""

import io
import sys
import tarfile
from pathlib import PureWindowsPath


def main():
    entry, outside, installer = sys.argv[1:4]
    outside = PureWindowsPath(outside)
    drive = outside.drive[0].lower()
    # The names are written as they are: \udcff is the byte 0xFF.
    raw = {"format": tarfile.GNU_FORMAT, "encoding": "utf-8", "errors": "surrogateescape"}
    with tarfile.open(entry, "w", **raw) as tar:

        def add(name, **fields):
            info = tarfile.TarInfo(name)
            data = b"" if fields else b"x"
            info.size = len(data)
            for field, value in fields.items():
                setattr(info, field, value)
            tar.addfile(info, io.BytesIO(data))

        add(f"../../simplysign-installer/{installer}")
        add("../above.txt")
        add(f"{outside.as_posix()}/drive.txt")
        add(f"/{drive}{outside.as_posix()[2:]}/root.txt")
        add(f"{outside}\\backslash.txt")
        add("link", type=tarfile.SYMTYPE, linkname=outside.as_posix())
        add("link/through.txt")
        add("a/\udcff", type=tarfile.DIRTYPE, mode=0o755)
        add("a/\udcff/../../../byte.txt")


if __name__ == "__main__":
    main()
