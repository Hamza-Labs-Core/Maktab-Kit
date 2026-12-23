#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""M3 publish gate: verify every app's post-new-kit floor is set in
`suite-setup/floors.json` AND its live signed `release.json` verifies under
its pinned Ed25519 key and has version >= floor.

Uses OpenSSL's Ed25519 verifier (zero third-party Python dependencies).
Set FLOORS_FEED_DIR in tests to read `<slug>.json` fixtures offline.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path

REQUIRED_APPS = ("bareed", "nosos", "jadawel", "wathaeq", "rosoom", "shara2e7")
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")
SEMVER_RE = re.compile(r"^([0-9]+)\.([0-9]+)\.([0-9]+)$")


def parse_semver(raw: str, label: str) -> tuple[int, int, int]:
    m = SEMVER_RE.fullmatch(raw.strip())
    if not m:
        raise SystemExit(f"invalid stable semver for {label}: {raw!r}")
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def find_openssl() -> str:
    for cand in (
        os.environ.get("OPENSSL_BIN"),
        "/opt/homebrew/opt/openssl@3/bin/openssl",
        "/usr/local/opt/openssl@3/bin/openssl",
        "openssl",
    ):
        if cand and (cand == "openssl" or Path(cand).is_file()):
            return cand
    return "openssl"


def verify_ed25519(body_bytes: bytes, sig_hex: str, pub_hex: str, slug: str) -> None:
    if len(sig_hex) != 128 or not re.fullmatch(r"[0-9a-fA-F]+", sig_hex):
        raise SystemExit(f"{slug}: malformed Ed25519 signature hex")
    if len(pub_hex) != 64 or not re.fullmatch(r"[0-9a-fA-F]+", pub_hex):
        raise SystemExit(f"{slug}: malformed Ed25519 public key hex")
    sig = bytes.fromhex(sig_hex)
    pub = bytes.fromhex(pub_hex)
    with tempfile.TemporaryDirectory(prefix="maktab-floor-verify-") as tmp:
        tmp_dir = Path(tmp)
        pub_path = tmp_dir / "pub.der"
        body_path = tmp_dir / "body.json"
        sig_path = tmp_dir / "body.sig"
        pub_path.write_bytes(ED25519_SPKI_PREFIX + pub)
        body_path.write_bytes(body_bytes)
        sig_path.write_bytes(sig)
        proc = subprocess.run(
            [
                find_openssl(),
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                str(pub_path),
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                str(body_path),
                "-sigfile",
                str(sig_path),
            ],
            capture_output=True,
        )
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", errors="replace").strip()
            raise SystemExit(f"{slug}: Ed25519 signature verification failed: {err}")


def fetch_feed(slug: str, url: str, feed_dir: str | None) -> bytes:
    if feed_dir:
        p = Path(feed_dir) / f"{slug}.json"
        if not p.is_file():
            raise SystemExit(f"{slug}: missing feed fixture {p}")
        return p.read_bytes()
    if not url.startswith("https://"):
        raise SystemExit(f"{slug}: non-HTTPS feed_url {url!r}")
    req = urllib.request.Request(url, headers={"User-Agent": "MaktabSetup-ReleaseGate/1.0"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        data = resp.read(65537)
    if len(data) > 65536:
        raise SystemExit(f"{slug}: feed exceeds 64 KiB")
    return data


def main() -> None:
    floors_path = Path(os.environ.get("FLOORS_FILE", "suite-setup/floors.json"))
    feed_dir = os.environ.get("FLOORS_FEED_DIR") or None
    if not floors_path.is_file():
        raise SystemExit(f"missing floors table: {floors_path}")
    table = json.loads(floors_path.read_text(encoding="utf-8"))
    apps = table.get("apps")
    if not isinstance(apps, dict):
        raise SystemExit("floors.json missing 'apps' object")

    for slug in REQUIRED_APPS:
        entry = apps.get(slug)
        if not isinstance(entry, dict):
            raise SystemExit(f"floors.json missing required app '{slug}'")
        floor_raw = entry.get("min_new_setup_version")
        if not isinstance(floor_raw, str) or not floor_raw.strip():
            raise SystemExit(
                f"M3: cannot publish Maktab Setup while '{slug}' floor (min_new_setup_version) is unset"
            )
        floor_ver = parse_semver(floor_raw, f"{slug} floor")
        pub_hex = entry.get("public_key_hex", "")
        feed_url = entry.get("feed_url", "")

        raw = fetch_feed(slug, feed_url, feed_dir)
        env = json.loads(raw.decode("utf-8"))
        body_str = env.get("body")
        sig_hex = env.get("signature")
        if not isinstance(body_str, str) or not isinstance(sig_hex, str):
            raise SystemExit(f"{slug}: malformed signed feed envelope")
        verify_ed25519(body_str.encode("utf-8"), sig_hex, pub_hex, slug)
        manifest = json.loads(body_str)
        live_raw = manifest.get("version")
        if not isinstance(live_raw, str):
            raise SystemExit(f"{slug}: signed feed missing 'version'")
        live_ver = parse_semver(live_raw, f"{slug} live feed")
        if live_ver < floor_ver:
            raise SystemExit(
                f"M3: live signed feed for '{slug}' is {live_raw}, below required new-setup floor {floor_raw}"
            )
        print(f"ok: {slug} live={live_raw} >= floor={floor_raw}")


if __name__ == "__main__":
    main()
