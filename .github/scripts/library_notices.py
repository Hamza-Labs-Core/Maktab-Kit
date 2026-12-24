# SPDX-License-Identifier: MPL-2.0
"""Write the licenses of the Rust libraries built into an app.

    python library_notices.py --from FOLDER:PACKAGE [--from ...] \
        --title Jadawel --output LIBRARY-LICENSES.txt [--first FILE]

Reads each FOLDER's Cargo.lock and takes what PACKAGE includes on Windows,
macOS and Linux. Build tools and macros run in the compiler and are left out.
Fails when a library has no license text: add it by hand, with its source, in
`.github/library-notices` (docs/RELEASING.md, "Licenses of the libraries").
Fonts, icons and other files an app bundles are not here; the app ships their
licenses itself.
"""
import argparse
import json
import re
import subprocess
import sys
from fnmatch import fnmatch
from pathlib import Path

TARGETS = ["x86_64-pc-windows-msvc", "aarch64-apple-darwin", "x86_64-unknown-linux-gnu"]
HERE = Path(__file__).resolve().parents[1] / "library-notices"
MPL = Path(__file__).resolve().parents[2] / "LICENSE"
OURS = re.compile(r"github\.com/Hamza-Labs-Core/", re.I)
SLINT = "LicenseRef-Slint-Royalty-free-2.0"
NAME = re.compile(r"(un)?licen[cs]e|copying|copyright|notice", re.I)
# Not in the app.
SKIP = {"tests", "test", "benches", "examples", "scripts", "docs", "autotests"}
LINE = "\n" + "=" * 72 + "\n"


def cargo(folder, *args):
    run = subprocess.run(
        ["cargo", *args, "--locked"], cwd=folder, stdout=subprocess.PIPE, encoding="utf-8"
    )
    if run.returncode:
        sys.exit(f"cargo {' '.join(args)} failed in {folder}")
    return run.stdout


def clean(text):
    lines = text.lstrip("\ufeff").splitlines()
    return "\n".join(line.rstrip() for line in lines).strip()


def read(path):
    return clean(path.read_text(encoding="utf-8", errors="replace"))


def license_files(folder):
    """The license files of a library, also those of code inside it."""
    found = []
    for path in sorted(folder.rglob("*"), key=lambda p: p.relative_to(folder).as_posix()):
        inside = path.relative_to(folder).parts[:-1]
        if not path.is_file() or SKIP & {part.lower() for part in inside}:
            continue
        named = NAME.match(path.name) and path.suffix not in {".rs", ".c", ".h", ".py"}
        if named or (inside and inside[-1].lower() == "licenses"):
            found.append(path)
    return found


def texts(package, by_hand):
    """The license texts to pass on for one library; empty if there is none."""
    terms = package["license"] or ""
    folder = Path(package["manifest_path"]).parent
    if SLINT in terms:
        return [read(p) for p in folder.glob(f"LICENSES/{SLINT}.*")]
    files = license_files(folder)
    top = [p for p in files if p.parent == folder]
    if (package["source"] or "").startswith("git+"):
        # The license of a repository with several libraries is at its top.
        at = folder
        while not top and at.parent != at and not (at / ".git").exists():
            at = at.parent
            top = [p for p in sorted(at.iterdir()) if p.is_file() and NAME.match(p.name)]
        files += [p for p in top if p not in files]
    if package.get("license_file"):
        named = folder / package["license_file"]
        if named.is_file() and named not in files:
            files.append(named)
            top.append(named)
    # With a choice of licenses, take MIT if its text is there.
    mit = [p for p in top if "mit" in p.name.lower()]
    if mit and " AND " not in terms and re.search(r"\bMIT\b", terms):
        dropped = {p for p in top if p not in mit and not re.match("copyright|notice", p.name, re.I)}
        files = [p for p in files if p not in dropped]
        top = [p for p in top if p not in dropped]
    found = [text for text in map(read, files) if text]
    # A file that only names a license, or a broken link to one, is no text.
    if sum(len(read(p)) for p in top) >= 400:
        return found
    # The most exact name wins: `accesskit_winit` before `accesskit_*`.
    fits = [
        (pattern == package["name"], len(pattern), entry)
        for entry in by_hand
        for pattern in entry["crates"]
        if fnmatch(package["name"], pattern)
    ]
    if not fits:
        return []
    entry = max(fits, key=lambda fit: fit[:2])[2]
    return [read(HERE / name) for name in entry["files"]] + found


def included(folder, root):
    """Every library `root` includes on any system, except the app's own parts."""
    data = json.loads(cargo(folder, "metadata", "--format-version", "1"))
    packages = {(p["name"], p["version"]): p for p in data["packages"]}
    used = set()
    for target in TARGETS:
        tree = cargo(
            folder, "tree", "-p", root, "-e", "normal,no-proc-macro",
            "--target", target, "--prefix", "none",
        )
        for line in tree.splitlines():
            match = re.match(r"(\S+) v(\S+)", line)
            if match and "(proc-macro)" not in line:
                used.add(match.groups())
    if not used:
        sys.exit(f"{root} includes nothing in {folder}")
    return {key: packages[key] for key in used}


def write(title, packages, by_hand, first=""):
    """The whole file, and the libraries that have no text."""
    shared, slint, ours, missing = {}, [], {}, []
    for (name, version), package in sorted(packages.items()):
        own = not package["source"] or OURS.search(package["source"])
        if own:
            if package["source"]:
                ours[name] = package["source"].removeprefix("git+").split("?")[0].split("#")[0]
            continue
        found = texts(package, by_hand)
        if not found or not package["license"] and not package.get("license_file"):
            missing.append(f"{name} {version} ({package['license'] or 'no license named'}), {package['repository']}")
            continue
        label = f"{name} {version}"
        if SLINT in (package["license"] or ""):
            slint.append(label)
        if package["license"] == "MPL-2.0":
            label += f" (source code: {package['repository']})"
        for text in dict.fromkeys(found):
            shared.setdefault(text, []).append(label)
    out = f"Licenses of the software in {title}\n"
    if first:
        out += LINE + first + "\n"
    out += LINE + "The Rust standard library, https://www.rust-lang.org\n\n" + read(HERE / "rust.txt") + "\n"
    if slint:
        out += LINE + "Made with Slint, https://slint.dev, under the Slint Royalty-free License 2.0.\n"
    if ours:
        out += LINE + "Under the Mozilla Public License 2.0, printed at the end. Source code:\n\n"
        out += "".join(f"{name}: {url}\n" for name, url in sorted(ours.items()))
    for text, names in sorted(shared.items(), key=lambda item: item[1]):
        out += LINE + "Used by: " + ", ".join(names) + "\n\n" + text + "\n"
    out += LINE + "Mozilla Public License 2.0\n\n" + read(MPL) + "\n"
    return out, missing


def main():
    args = argparse.ArgumentParser()
    args.add_argument("--from", dest="roots", action="append", required=True, metavar="FOLDER:PACKAGE")
    args.add_argument("--title", required=True)
    args.add_argument("--output", required=True, type=Path)
    args.add_argument("--first", type=Path, help="a file to print before the libraries")
    args = args.parse_args()
    packages = {}
    for root in args.roots:
        folder, package = root.rsplit(":", 1)
        packages.update(included(folder, package))
    by_hand = json.loads((HERE / "missing.json").read_text(encoding="utf-8"))
    out, missing = write(args.title, packages, by_hand, read(args.first) if args.first else "")
    for library in missing:
        print(f"::error::No license text: {library}. Add it in Maktab-Kit's .github/library-notices")
    if missing:
        sys.exit(1)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(out, encoding="utf-8", newline="\n")
    print(f"{args.output}: {len(packages)} packages, {len(out) // 1024} KB")


if __name__ == "__main__":
    main()
