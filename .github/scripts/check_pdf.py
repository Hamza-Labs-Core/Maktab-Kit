#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Reads PDFs with Poppler and PDFium, which share no code with the writer.

    check_pdf.py FILE.pdf [--lines expected.txt] [--size W H] [--pages N]
                 [--title T] [--language L] [--links N] [--outline N]
                 [--png FOLDER] [--any-order] [--own-fonts]

`expected.txt` has the lines of each page in reading order, with a form feed
between pages; with --any-order the lines may come in another order, as the
cells of a table do. Every font must be embedded, as a subset, with its letters;
--own-fonts is for pages taken from a PDF that brought its own fonts.
"""
import argparse
import pathlib
import re
import subprocess
import sys
import unicodedata

parser = argparse.ArgumentParser()
parser.add_argument("pdf", type=pathlib.Path)
parser.add_argument("--lines", type=pathlib.Path)
parser.add_argument("--size", nargs=2, type=float)
parser.add_argument("--pages", type=int)
parser.add_argument("--title")
parser.add_argument("--language")
parser.add_argument("--links", type=int)
parser.add_argument("--outline", type=int)
parser.add_argument("--png", type=pathlib.Path)
parser.add_argument("--any-order", action="store_true")
parser.add_argument("--own-fonts", action="store_true")
args = parser.parse_args()
problems = []


def check(ok, what):
    if not ok:
        problems.append(what)


def run(*command):
    done = subprocess.run(command, capture_output=True, check=False)
    check(done.returncode == 0, f"{command[0]}: {done.stderr.decode(errors='replace')}")
    check(not done.stderr.strip(), f"{command[0]} warns: {done.stderr.decode(errors='replace')}")
    return done.stdout.decode("utf-8", errors="replace")


def plain(text):
    """Letters in one form, without direction marks and extra spaces."""
    text = re.sub("[\u200e\u200f\u202a-\u202e\u2066-\u2069\ufeff]", "", text)
    return re.sub(r"\s+", " ", unicodedata.normalize("NFC", text)).strip()


def same_letters(text, reader):
    """Arabic words without what the readers get wrong in every program's files:
    both put a vowel mark before its letter, and PDFium also turns around the
    letters of a ligature such as lam-alef. Its words keep their letters, sorted."""
    text = re.sub("[\u064b-\u0652]", "", text)
    if reader == "pdfium":
        text = re.sub("[\u0600-\u06ff]+", lambda word: "".join(sorted(word[0])), text)
    return text


def bare(text):
    """Letters and digits only. Inside an Arabic line Poppler drops the space
    after a number, and both readers move the signs beside numbers and Latin
    words to the other side."""
    return "".join(c for c in text if c.isalnum())


def turned(word):
    """The word, and the word with one or two pairs of neighbours turned round:
    Poppler does that to the letters of a ligature, one glyph for two letters."""
    once = {word[:i] + word[i + 1] + word[i] + word[i + 2:] for i in range(len(word) - 1)}
    twice = {w[:i] + w[i + 1] + w[i] + w[i + 2:] for w in once for i in range(len(w) - 1)}
    return {word} | once | twice


def reads(line, text, reader):
    """Whether a reader gives this line. Lines without Arabic must be exact."""
    if line in text or not re.search("[\u0600-\u06ff]", line):
        return line in text
    if bare(line) in bare(text):
        return True
    words = [bare(word) for word in line.split()]
    if reader == "poppler":
        return all(any(way in bare(text) for way in turned(word)) for word in words)
    # PDFium also puts Latin words inside an Arabic line in the opposite order.
    latin = sum(bool(re.search("[A-Za-z]", word)) for word in words)
    return reader == "pdfium" and latin > 1 and all(word in bare(text) for word in words)


info = dict(
    (key.strip(), value.strip())
    for key, _, value in (line.partition(":") for line in run("pdfinfo", str(args.pdf)).splitlines())
)
if args.pages:
    check(info.get("Pages") == str(args.pages), f"pages: {info.get('Pages')}")
if args.title:
    check(plain(info.get("Title", "")) == plain(args.title), f"title: {info.get('Title')}")

for line in run("pdffonts", str(args.pdf)).splitlines()[2:]:
    if args.own_fonts:
        break
    embedded, subset, letters = line.split()[-5:-2]
    check((embedded, subset, letters) == ("yes",) * 3, f"font: {line}")
    check("Type 3" not in line, f"font drawn as pictures: {line}")

import pypdfium2 as pdfium
import pypdfium2.raw as raw

document = pdfium.PdfDocument(args.pdf)
if args.language:
    size = raw.FPDFCatalog_GetLanguage(document, None, 0) if hasattr(raw, "FPDFCatalog_GetLanguage") else 0
    check(f"/Lang({args.language})".encode() in args.pdf.read_bytes().replace(b" ", b"") or size, "language")
if args.outline is not None:
    check(len(list(document.get_toc())) == args.outline, "outline")
links = 0
for page in document:
    if args.size:
        got = page.get_size()
        check(all(abs(a - b) < 0.5 for a, b in zip(got, args.size)), f"page size: {got}")
    start = raw.ctypes.c_int(0)
    link = raw.FPDF_LINK()
    while raw.FPDFLink_Enumerate(page, start, link):
        links += 1
if args.links is not None:
    check(links == args.links, f"links: {links}")

if args.lines:
    pages = args.lines.read_text(encoding="utf-8").split("\f")
    check(len(pages) == len(document), "expected.txt has other pages")
    poppler = run("pdftotext", "-layout", "-enc", "UTF-8", str(args.pdf), "-").split("\f")
    for number, lines in enumerate(pages):
        readers = {
            "poppler": plain(poppler[number]),
            "pdfium": plain(document[number].get_textpage().get_text_range()),
        }
        for reader, text in readers.items():
            at = 0
            text = same_letters(text, reader)
            for line in filter(None, map(plain, lines.splitlines())):
                line = same_letters(line, reader)
                if not reads(line, text, reader):
                    problems.append(f"{reader}, page {number + 1}, missing: {line}\n    in: {text}")
                    continue
                found = bare(text).find(bare(line), at)
                if found >= 0:
                    at = found + len(bare(line))
                elif not args.any_order and bare(line) in bare(text):
                    problems.append(f"{reader}, page {number + 1}, out of order: {line}\n    in: {text}")

if args.png:
    args.png.mkdir(parents=True, exist_ok=True)
    for number, page in enumerate(document, 1):
        page.render(scale=2).to_pil().save(args.png / f"{args.pdf.stem}-{number}.png")

sys.stdout.reconfigure(encoding="utf-8")
for problem in problems:
    print(f"::error::{args.pdf.name}: {problem}")
print(f"{args.pdf.name}: {'FAILED' if problems else 'ok'}")
sys.exit(bool(problems))
