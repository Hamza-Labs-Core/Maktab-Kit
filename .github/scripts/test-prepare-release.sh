#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Runs prepare_maktab_release.sh on made-up files with a throwaway key, and
# checks that it writes nothing when a key or a file is missing.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
version="$(awk -F'"' '/^version =/{print $2; exit}' "$here/../../suite-setup/Cargo.toml")"

public_key() { # seed -> the matching public key
  python3 -c 'import sys; sys.stdout.buffer.write(bytes.fromhex("302e020100300506032b657004220420" + sys.stdin.read().strip()))' <<< "$1" > "$tmp/key.der"
  openssl pkey -inform DER -in "$tmp/key.der" -pubout -outform DER | tail -c 32 | od -An -tx1 | tr -d ' \n'
  rm "$tmp/key.der"
}
seed="$(openssl rand -hex 32)"
public_key "$seed" > "$tmp/release.pub"
public_key "$(openssl rand -hex 32)" > "$tmp/other.pub"
: > "$tmp/empty.pub"

files() {
  rm -rf "$tmp/files"
  mkdir "$tmp/files"
  for name in windows-x64.exe linux-x64 linux-x64.tar.gz macos-arm64.zip macos-arm64.tar.gz; do
    echo "$name" > "$tmp/files/MaktabSetup-$name"
  done
  (cd "$tmp/files" && sha256sum --binary MaktabSetup-windows-x64.exe > MaktabSetup-SHA256SUMS.txt)
}
prepare() { # tag seed public-key
  TAG="$1" RELEASE_SIGNING_KEY="$2" FEED_PUBLIC_KEY="$3" ASSETS_DIR="$tmp/files" \
    bash "$here/prepare_maktab_release.sh" > "$tmp/log" 2>&1
}
refuses() { # what, then the arguments of prepare
  local what="$1"; shift
  if prepare "$@"; then echo "::error::Prepared a release with $what"; exit 1; fi
  test ! -e "$tmp/files/release.json" || { echo "::error::Left a feed with $what"; exit 1; }
  echo "Refused $what: $(grep -m1 -v '^MaktabSetup.*OK$' "$tmp/log")"
}

files; refuses 'no signing key' "v$version" '' "$tmp/release.pub"
files; refuses 'no public key' "v$version" "$seed" "$tmp/missing.pub"
files; refuses 'an empty public key' "v$version" "$seed" "$tmp/empty.pub"
files; refuses "another key's public half" "v$version" "$seed" "$tmp/other.pub"
files; refuses 'another version' v999.0.0 "$seed" "$tmp/release.pub"
files; refuses 'a suffixed tag' "v$version-rc1" "$seed" "$tmp/release.pub"
files; rm "$tmp/files/MaktabSetup-macos-arm64.tar.gz"; refuses 'no Mac file' "v$version" "$seed" "$tmp/release.pub"
files; echo changed > "$tmp/files/MaktabSetup-windows-x64.exe"; refuses 'a changed Windows file' "v$version" "$seed" "$tmp/release.pub"

files
prepare "v$version" "$seed" "$tmp/release.pub" || { cat "$tmp/log"; exit 1; }
if grep -q "$seed" "$tmp/log"; then echo '::error::The log shows the signing key'; exit 1; fi
cd "$tmp/files"
sha256sum --check --strict MaktabSetup-unix-SHA256SUMS.txt
python3 - "$version" <<'PY'
import hashlib, json, pathlib, sys
version = sys.argv[1]
body = json.loads(json.loads(pathlib.Path("release.json").read_text())["body"])
assert body["version"] == version, body
names = {target: asset["filename"] for target, asset in body["assets"].items()}
assert names == {
    "windows-x64": f"MaktabSetup-{version}-windows-x64.exe",
    "linux-x64": f"MaktabSetup-{version}-linux-x64.tar.gz",
    "macos-arm64": f"MaktabSetup-{version}-macos-arm64.tar.gz",
}, names
for asset in body["assets"].values():
    data = pathlib.Path(asset["filename"]).read_bytes()
    assert (len(data), hashlib.sha256(data).hexdigest()) == (asset["size"], asset["sha256"]), asset
PY
echo "Prepared Maktab Setup $version with a feed for all three systems."
