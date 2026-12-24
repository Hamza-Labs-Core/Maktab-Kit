#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Checks printed pages that have a frame along their edges: the size of each
page, and that all four sides of its frame came out.

    check_frames.py FILE.pdf [--turned] WxH [WxH …]

The sizes are in points, one for each page. With --turned a page may also lie on
its side.
"""
import argparse
import sys

import pypdfium2 as pdfium
from PIL import Image

parser = argparse.ArgumentParser()
parser.add_argument("pdf")
parser.add_argument("sizes", nargs="+")
parser.add_argument("--turned", action="store_true")
args = parser.parse_args()
problems = []
document = pdfium.PdfDocument(args.pdf)
if len(document) != len(args.sizes):
    problems.append(f"{len(document)} pages, not {len(args.sizes)}")

for number, (page, size) in enumerate(zip(document, args.sizes), 1):
    wanted, got = [float(side) for side in size.split("x")], list(page.get_size())
    if args.turned:
        wanted, got = sorted(wanted), sorted(got)
    if any(abs(a - b) > 3 for a, b in zip(wanted, got)):
        problems.append(f"page {number}: size {got}, not {wanted}")
    # White where there is ink.
    ink = page.render(scale=1).to_pil().convert("L").point(lambda level: 255 if level < 128 else 0)
    box = ink.getbbox()
    if not box:
        problems.append(f"page {number}: empty")
        continue
    left, top, right, bottom = box
    edges = {"left": left, "top": top, "right": ink.width - right, "bottom": ink.height - bottom}
    lines = {
        "left": (left, top, left + 4, bottom),
        "top": (left, top, right, top + 4),
        "right": (right - 4, top, right, bottom),
        "bottom": (left, bottom - 4, right, bottom),
    }
    for side, line in lines.items():
        strip = ink.crop(line)
        flat = (1, strip.height) if side in ("left", "right") else (strip.width, 1)
        dots = list(strip.resize(flat, Image.Resampling.BOX).getdata())
        full = sum(dot > 0 for dot in dots) / len(dots)
        if full < 0.95 or not 10 <= edges[side] <= 90:
            problems.append(f"page {number}: {side} side {full:.0%}, {edges[side]} points from the edge")

for problem in problems:
    print(f"::error::{args.pdf}: {problem}")
print(f"{args.pdf}: {'FAILED' if problems else 'ok'}")
sys.exit(bool(problems))
