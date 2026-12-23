#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Composes side-by-side contact sheets of all rendered setup windows.

Usage:
    compose_setup_gallery.py <root-dir> <out-dir>

Expects subdirectories per app under <root-dir> (e.g. bareed, nosos, jadawel,
wathaeq, rosoom, shara2e7, and optionally maktab) containing PNG shots such as
`install-en-light.png`, `install-en-dark.png`, `install-ar-light.png`,
`install-ar-dark.png`, and `compact-en-dark.png`.
"""
from __future__ import annotations

import sys
from pathlib import Path
from PIL import Image, ImageDraw

ORDER = ["maktab-suite", "bareed", "nosos", "jadawel", "wathaeq", "rosoom", "shara2e7"]
SHEETS = [
    ("side-by-side-en-light.png", "install-en-light.png", (241, 244, 249), (24, 28, 36)),
    ("side-by-side-en-dark.png", "install-en-dark.png", (15, 18, 24), (236, 240, 247)),
    ("side-by-side-ar-light.png", "install-ar-light.png", (241, 244, 249), (24, 28, 36)),
    ("side-by-side-ar-dark.png", "install-ar-dark.png", (15, 18, 24), (236, 240, 247)),
    ("side-by-side-compact-dark.png", "compact-en-dark.png", (15, 18, 24), (236, 240, 247)),
    ("side-by-side-compact-light.png", "compact-en-light.png", (241, 244, 249), (24, 28, 36)),
]


def compose(items: list[tuple[str, Path]], out_path: Path, bg: tuple[int, int, int], fg: tuple[int, int, int]) -> None:
    if not items:
        return
    loaded = [(label, Image.open(p).convert("RGB")) for label, p in items]
    cols = 2 if len(loaded) <= 4 else 3
    pad = 24
    header = 26
    cell_w = max(im.width for _, im in loaded)
    cell_h = max(im.height for _, im in loaded) + header
    rows = (len(loaded) + cols - 1) // cols
    canvas = Image.new("RGB", (pad + cols * (cell_w + pad), pad + rows * (cell_h + pad)), bg)
    draw = ImageDraw.Draw(canvas)
    for idx, (label, im) in enumerate(loaded):
        r, c = divmod(idx, cols)
        x = pad + c * (cell_w + pad)
        y = pad + r * (cell_h + pad)
        draw.text((x, y + 4), label.upper(), fill=fg)
        canvas.paste(im, (x, y + header))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_path)
    print(f"wrote {out_path} ({canvas.width}x{canvas.height}, {len(loaded)} apps)")


def main() -> int:
    root = Path(sys.argv[1])
    out = Path(sys.argv[2])
    apps = [name for name in ORDER if (root / name).is_dir()]
    for sheet_name, shot_name, bg, fg in SHEETS:
        items = [(a, root / a / shot_name) for a in apps if (root / a / shot_name).is_file()]
        compose(items, out / sheet_name, bg, fg)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
