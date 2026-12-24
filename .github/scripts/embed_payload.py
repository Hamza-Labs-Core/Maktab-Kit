# SPDX-License-Identifier: MPL-2.0
"""Put the app into a setup program that was built without it. Run before signing.

embed_payload.py Empty.exe payload.tgz Setup.exe

Empty.exe was built with MAKTAB_SETUP_PAYLOAD_LATER and stays as it is. Nothing
of it runs here: the job that signs has the secrets, and builds nothing.
"""

import shutil
import sys
import time
from pathlib import Path

from pe_resources import read, update

RT_RCDATA, PAYLOAD = 10, 1
TRIES = 3


def main():
    empty, payload, setup = (Path(arg).resolve() for arg in sys.argv[1:4])
    data = payload.read_bytes()
    if data[:2] != b"\x1f\x8b":
        sys.exit(f"::error::{payload.name} is not a .tgz")
    if read(empty, RT_RCDATA, PAYLOAD) is not None:
        sys.exit(f"::error::{empty.name} has an app already")
    for left in reversed(range(TRIES)):
        shutil.copyfile(empty, setup)
        try:
            update(setup, [(RT_RCDATA, PAYLOAD, data)])
            break
        except OSError as error:
            # A virus scanner may hold a file that was just written.
            if not left:
                raise
            print(f"{setup.name}: {error}; trying again")
            time.sleep(5)
    if read(setup, RT_RCDATA, PAYLOAD) != data:
        sys.exit(f"::error::{setup.name} did not get the app")
    print(f"{setup.name} has the app now, {len(data)} bytes")


if __name__ == "__main__":
    main()
