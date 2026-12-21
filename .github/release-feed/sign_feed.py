#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Sign and verify a Maktab / Bareed-compatible release.json update feed.

Uses OpenSSL's Ed25519 implementation (no third-party Python packages needed)
so `.github/workflows/release.yml` stays fast and dependency-free.

The signing seed (64 hex chars = 32 bytes) is read from the environment
variable named by `--key-env` (default: `RELEASE_SIGNING_KEY`), never passed
on the command line.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TARGETS = ("windows-x64", "macos-arm64", "linux-x64")
MAX_ASSET_BYTES = 100 * 1024 * 1024
# Fixed RFC 8410 ASN.1 DER prefixes for raw 32-byte Ed25519 keys.
ED25519_PKCS8_PREFIX = bytes.fromhex("302e020100300506032b657004220420")
ED25519_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def find_asset(dist: Path, app: str, version: str, target: str) -> Path:
    if target == "windows-x64":
        candidates = [dist / f"{app}Setup-{version}-{target}.exe"]
    else:
        candidates = [
            dist / f"{app}-{version}-{target}.tar.gz",
            dist / f"{app}Setup-{version}-{target}.tar.gz",
        ]
    for path in candidates:
        if path.is_file():
            return path
    names = ", ".join(p.name for p in candidates)
    raise SystemExit(f"missing release asset for {target} (expected {names})")


def parse_hex_bytes(raw: str, expected_len: int, label: str) -> bytes:
    cleaned = raw.strip()
    if len(cleaned) != expected_len * 2 or not re.fullmatch(r"[0-9a-fA-F]+", cleaned):
        raise SystemExit(f"{label} must be {expected_len * 2} hexadecimal characters")
    return bytes.fromhex(cleaned)


def derive_public_key_der(priv_der_path: Path) -> bytes:
    proc = subprocess.run(
        [
            "openssl",
            "pkey",
            "-inform",
            "DER",
            "-in",
            str(priv_der_path),
            "-pubout",
            "-outform",
            "DER",
        ],
        check=True,
        capture_output=True,
    )
    spki = proc.stdout
    if len(spki) != len(ED25519_SPKI_PREFIX) + 32 or not spki.startswith(ED25519_SPKI_PREFIX):
        raise SystemExit("unexpected OpenSSL SPKI output for Ed25519 public key")
    return spki


def sign_and_verify(
    body_bytes: bytes,
    seed: bytes,
    expected_pub: bytes | None,
) -> tuple[str, str]:
    with tempfile.TemporaryDirectory(prefix="maktab-feed-sign-") as tmp:
        tmp_dir = Path(tmp)
        priv_path = tmp_dir / "priv.der"
        pub_path = tmp_dir / "pub.der"
        body_path = tmp_dir / "body.json"
        sig_path = tmp_dir / "body.sig"

        priv_path.write_bytes(ED25519_PKCS8_PREFIX + seed)
        os.chmod(priv_path, 0o600)
        spki = derive_public_key_der(priv_path)
        actual_pub = spki[len(ED25519_SPKI_PREFIX) :]
        if expected_pub is not None and actual_pub != expected_pub:
            raise SystemExit(
                "RELEASE_SIGNING_KEY does not match the committed public key file"
            )
        pub_path.write_bytes(spki)
        body_path.write_bytes(body_bytes)

        subprocess.run(
            [
                "openssl",
                "pkeyutl",
                "-sign",
                "-inkey",
                str(priv_path),
                "-keyform",
                "DER",
                "-rawin",
                "-in",
                str(body_path),
                "-out",
                str(sig_path),
            ],
            check=True,
        )
        sig_bytes = sig_path.read_bytes()
        if len(sig_bytes) != 64:
            raise SystemExit(f"expected 64-byte Ed25519 signature, got {len(sig_bytes)}")

        # Immediately self-verify the signature with the public key.
        subprocess.run(
            [
                "openssl",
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
            check=True,
            capture_output=True,
        )
        return sig_bytes.hex(), actual_pub.hex()


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate and sign release.json")
    parser.add_argument("--dist", required=True, help="Directory holding release assets")
    parser.add_argument("--app", required=True, help="English app name (e.g. Nosos)")
    parser.add_argument("--version", required=True, help="Release version (x.y.z)")
    parser.add_argument("--output", required=True, help="Output path for release.json")
    parser.add_argument(
        "--public-key",
        default="",
        help="Optional path to 64-hex-char Ed25519 public key file to cross-check",
    )
    parser.add_argument(
        "--key-env",
        default="RELEASE_SIGNING_KEY",
        help="Environment variable holding the 64-hex-char Ed25519 seed",
    )
    parser.add_argument(
        "--published",
        type=int,
        default=0,
        help="Optional Unix timestamp override (defaults to current UTC time)",
    )
    args = parser.parse_args()

    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", args.version):
        raise SystemExit(f"invalid version '{args.version}'; expected x.y.z")

    raw_seed = os.environ.get(args.key_env, "")
    if not raw_seed.strip():
        raise SystemExit(f"{args.key_env} environment variable is empty")
    seed = parse_hex_bytes(raw_seed, 32, args.key_env)

    expected_pub: bytes | None = None
    if args.public_key:
        pub_text = Path(args.public_key).read_text(encoding="utf-8")
        expected_pub = parse_hex_bytes(pub_text, 32, args.public_key)

    dist = Path(args.dist)
    assets: dict[str, dict[str, object]] = {}
    for target in TARGETS:
        asset_path = find_asset(dist, args.app, args.version, target)
        size = asset_path.stat().st_size
        if size <= 0 or size > MAX_ASSET_BYTES:
            raise SystemExit(
                f"invalid size for {asset_path.name}: {size} bytes (max {MAX_ASSET_BYTES})"
            )
        assets[target] = {
            "filename": asset_path.name,
            "sha256": sha256_file(asset_path),
            "size": size,
        }

    published = args.published if args.published > 0 else int(time.time())
    manifest = {
        "assets": assets,
        "published": published,
        "version": args.version,
    }
    body = json.dumps(manifest, separators=(",", ":"), sort_keys=True)
    sig_hex, pub_hex = sign_and_verify(body.encode("utf-8"), seed, expected_pub)

    envelope = {"body": body, "signature": sig_hex}
    out_path = Path(args.output)
    out_path.write_text(
        json.dumps(envelope, separators=(",", ":"), sort_keys=True) + "\n",
        encoding="utf-8",
    )
    print(f"signed {out_path} for {args.app} {args.version} (pubkey={pub_hex})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
