#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Weaves the cashmere pictures of the title bars, ui/cashmere/*.jpg.

    python tools/cashmere.py            write the pictures
    python tools/cashmere.py --check    compare them with a new weave

Everything is computed here, from a fixed seed: a plain weave with thick and
thin threads, dark fibres and loose pale hairs, seen from some distance, with
soft light over it. One cloth, which fits itself at all four sides, is dyed in
a light and a dark colour for each app.

The cloth is woven at two pixels for a logical one, and the pictures for the
other scales are made smaller from it, as the software renderer would only
leave pixels out. Needs numpy and Pillow.
"""
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

FOLDER = Path(__file__).resolve().parent.parent / "ui" / "cashmere"
# In logical pixels. Wide, so that the light does not visibly repeat.
WIDTH, HEIGHT = 2000, 40
SCALES = (100, 125, 150, 175, 200)
QUALITY = 92
# Light and dark wool: soft, slightly dusty dyes near each app's colour.
APPS = {
    "bareed": ("#c3b7d6", "#4b3478"),
    "nosos": ("#b2c0da", "#27437f"),
    "jadawel": ("#adcbbd", "#1f5c47"),
    "shara2e7": ("#e3c2a8", "#7a4320"),
    "rosoom": ("#accbd1", "#1d5866"),
    "wathaeq": ("#ddb2b2", "#762c3e"),
}


def noise(rng, width, height):
    """Smooth noise that wraps around: `sx` and `sy` are how far it reaches along
    and across a line at `angle`."""
    fy, fx = np.fft.fftfreq(height)[:, None], np.fft.rfftfreq(width)[None]

    def make(sx, sy, angle=0):
        r = np.deg2rad(angle)
        u, v = fx * np.cos(r) + fy * np.sin(r), -fx * np.sin(r) + fy * np.cos(r)
        grain = np.fft.rfft2(rng.standard_normal((height, width)))
        n = np.fft.irfft2(grain * np.exp(-2 * np.pi**2 * ((u * sx) ** 2 + (v * sy) ** 2)), s=(height, width))
        n -= n.mean()
        return n / n.std()

    return make


def weave(width, height, seed):
    """The cloth from close by, in grey levels around 0."""
    rng = np.random.default_rng(seed)
    nz = noise(rng, width, height)
    y, x = np.mgrid[0:height, 0:width].astype(float)
    f, g = round(0.21 * height) / height, round(0.2 * width) / width  # weft rows and warp threads
    row = np.cos(2 * np.pi * f * y + 1.1 * nz(14, 4))
    col = np.cos(2 * np.pi * g * x + 1.1 * nz(4, 14))
    show = np.clip(0.75 + 0.55 * nz(26, 16), 0, 1.7)  # the nap hides the weave in places
    slub = 0.6 * nz(26, 1.1) + 0.4 * nz(1.2, 18)  # thick and thin threads
    patch = nz(7, 4.5) + 0.55 * nz(20, 9) + 0.3 * nz(150, 60)
    dark = nz(1.25, 0.85)  # dark fibres
    dark = np.where(dark > 0.55, dark - 0.55, 0) * np.clip(1 + 0.3 * nz(9, 6), 0.3, 1.8) * (1 - 0.35 * row)
    # Loose pale fibres, wrapped at the edges.
    hair = Image.new("L", (width * 2, height * 2))
    draw = ImageDraw.Draw(hair)
    for _ in range(width * height // 190):
        px, py = rng.uniform(0, width * 2), rng.uniform(0, height * 2)
        turn, bend = rng.normal(0, 0.75), rng.normal(0, 0.05)
        length, grey = int(rng.uniform(6, 20)), int(rng.uniform(50, 220))
        points = []
        for _ in range(length):
            points.append((px, py))
            px += 2.4 * np.cos(turn)
            py += 2.4 * np.sin(turn)
            turn += bend
        for ox in (-2 * width, 0, 2 * width):
            for oy in (-2 * height, 0, 2 * height):
                draw.line([(a + ox, b + oy) for a, b in points], fill=grey, width=2)
    hair = np.asarray(hair.resize((width, height), Image.BOX), float) / 255
    v = show * (3.6 * row + 2.0 * col + 3.0 * row * col) + 1.3 * slub + 3.0 * patch + 4.6 * nz(0.8, 0.65)
    v += 1.9 * nz(4, 1.3, 24) + 1.9 * nz(4, 1.3, -32) - 15 * dark + 15 * hair
    v -= v.mean()
    return np.where(v < 0, -46 * np.tanh(-v / 46), 34 * np.tanh(v / 34))


def cloth(width, height, seed=5, away=3):
    """The same cloth from further away, lying softly in uneven light."""
    v = weave(width * away, height * away, seed).reshape(height, away, width, away).mean((1, 3))
    v *= 3.4 / v.std()
    nz = noise(np.random.default_rng(seed + 1), width, height)
    v += 4.6 * nz(150, 48, -24) + 1.2 * nz(60, 26, -24)
    return np.where(v < 0, -40 * np.tanh(-v / 40), 32 * np.tanh(v / 32))


def rgb(text):
    return np.array([int(text[i : i + 2], 16) for i in (1, 3, 5)], float)


def dye(v, colour, dark):
    """Shadows keep their colour, as in dyed wool; light fibres are paler, not brighter."""
    v = v[..., None]
    wool = rgb(colour) * (1 + v / 200 * (1.5 if dark else 1.0))
    pale = np.clip(v / (150 if dark else 90), 0, 0.4)
    return np.clip(wool * (1 - pale) + pale * rgb("#b9b4b8" if dark else "#f4efe8"), 0, 255)


def smaller(image, scale):
    """The dyed cloth at this scale. It goes on past its edges, so that they still fit."""
    if scale == 200:
        return image
    height, width = image.shape[:2]
    around = np.pad(image, ((height, height), (height, height), (0, 0)), mode="wrap")
    size = (WIDTH * scale // 100, HEIGHT * scale // 100)
    box = (height, height, height + width, height + height)
    parts = [Image.fromarray(around[..., c].astype("float32")).resize(size, Image.LANCZOS, box) for c in range(3)]
    return np.stack([np.asarray(p, float) for p in parts], -1)


def main():
    check = sys.argv[1:] == ["--check"]
    if sys.argv[1:] and not check:
        sys.exit(__doc__)
    FOLDER.mkdir(parents=True, exist_ok=True)
    grey = cloth(WIDTH * 2, HEIGHT * 2)
    worst = 0.0
    for app, colours in APPS.items():
        for theme, colour in zip(("light", "dark"), colours):
            dyed = dye(grey, colour, theme == "dark")
            for scale in SCALES:
                image = np.clip(np.rint(smaller(dyed, scale)), 0, 255).astype("uint8")
                path = FOLDER / f"{app}-{theme}-{scale}.jpg"
                if check:
                    old = np.asarray(Image.open(path).convert("RGB"), float)
                    if old.shape != image.shape:
                        sys.exit(f"{path.name} has another size than the script makes")
                    # JPEG changes a picture a little; another cloth or dye does more.
                    worst = max(worst, float(np.sqrt(np.mean((old - image) ** 2))))
                    if worst > 3:
                        sys.exit(f"{path.name} is not what the script makes: {worst:.1f} levels apart")
                else:
                    Image.fromarray(image).save(path, quality=QUALITY, subsampling=0, optimize=True)
    print(f"checked, at most {worst:.2f} levels apart" if check else f"written to {FOLDER}")


if __name__ == "__main__":
    main()
