#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Fails unless two folders of gallery screenshots are the same, pixel for pixel.

    compare.py <before> <after> <out>

Every PNG in <before> must be in <after>, with the same size and the same
pixels: there is no tolerance. For each pair this writes <out>/diff/<name>,
with every changed pixel magenta over a pale grey copy of the first, and
<out>/report.md with the changed-pixel count of each pair.
"""
import sys
from pathlib import Path

from PIL import Image, ImageChops


def main() -> int:
    before, after, out = (Path(a) for a in sys.argv[1:4])
    (out / "diff").mkdir(parents=True, exist_ok=True)
    names = sorted(p.name for p in before.glob("*.png"))
    rows, bad = [], []
    if not names:
        bad.append("no screenshots in " + str(before))
    for extra in sorted(p.name for p in after.glob("*.png") if p.name not in names):
        bad.append(f"{extra}: only drawn by the new commit")
    for name in names:
        if not (after / name).is_file():
            bad.append(f"{name}: not drawn by the new commit")
            continue
        a, b = Image.open(before / name).convert("RGB"), Image.open(after / name).convert("RGB")
        if a.size != b.size:
            bad.append(f"{name}: sizes {a.size} and {b.size}")
            continue
        r, g, bl = ImageChops.difference(a, b).point(lambda v: 255 if v else 0).split()
        mask = ImageChops.lighter(ImageChops.lighter(r, g), bl)
        changed = sum(1 for v in mask.getdata() if v)
        total = a.size[0] * a.size[1]
        box = mask.getbbox()
        where = "none" if box is None else f"x {box[0]}–{box[2]}, y {box[1]}–{box[3]}"
        rows.append(f"| {name} | {a.size[0]}x{a.size[1]} | {changed} | {100.0 * changed / total:.4f}% | {where} |")
        print(f"{name}: {changed} of {total} pixels changed, {where}")
        if changed:
            pale = Image.blend(a.convert("L").convert("RGB"), Image.new("RGB", a.size, "white"), 0.6)
            pale.paste((255, 0, 255), mask=mask)
            pale.save(out / "diff" / name)
            bad.append(f"{name}: {changed} pixels changed ({where})")
    same = len(rows) - sum(1 for b in bad if "pixels changed" in b)
    report = [
        "# Apps on the kit's defaults are unchanged",
        "",
        f"The gallery drawn at `{sys.argv[4] if len(sys.argv) > 4 else 'before'}` and at "
        f"`{sys.argv[5] if len(sys.argv) > 5 else 'after'}`: {same} of {len(names)} screenshots are identical pixel for pixel.",
        "",
        "| Screenshot | Size | Changed pixels | Changed | Where |",
        "|---|---|---|---|---|",
        *rows,
        "",
    ]
    if bad:
        report += ["## Not identical", "", *[f"- {b}" for b in bad], ""]
    (out / "report.md").write_text("\n".join(report), encoding="utf-8")
    for b in bad:
        print("::error::" + b)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
