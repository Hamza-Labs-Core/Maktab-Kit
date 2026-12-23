#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Completes the files of a Maktab Setup release in ASSETS_DIR: checksums, copies
# under versioned names, and the signed update feed (release.json).
#
# Needs the five tested files in ASSETS_DIR, the 64-hex Ed25519 seed in
# RELEASE_SIGNING_KEY and its public key in packaging/release.pub. Without any
# of them it fails and writes nothing.
set -euo pipefail

TAG="${TAG:-${GITHUB_REF_NAME:-}}"
ASSETS_DIR="${ASSETS_DIR:-dist/release}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
FEED_PUBLIC_KEY="${FEED_PUBLIC_KEY:-$root/packaging/release.pub}"
fail() { echo "::error::$1" >&2; exit 1; }

[[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "'$TAG' is not a vX.Y.Z tag"
version="${TAG#v}"
crate="$(awk -F'"' '/^version =/{print $2; exit}' "$root/suite-setup/Cargo.toml")"
[[ "$version" == "$crate" ]] || fail "Tag $TAG does not match Maktab Setup $crate"
[[ -n "${RELEASE_SIGNING_KEY:-}" ]] || fail "The RELEASE_SIGNING_KEY secret is not set"
[[ -s "$FEED_PUBLIC_KEY" ]] || fail "packaging/release.pub is missing or empty"

windows=MaktabSetup-windows-x64.exe
linux=MaktabSetup-linux-x64
mac=MaktabSetup-macos-arm64
cd "$ASSETS_DIR"
for file in "$windows" MaktabSetup-SHA256SUMS.txt "$linux" "$linux.tar.gz" "$mac.zip" "$mac.tar.gz"; do
  [[ -s "$file" ]] || fail "$file is missing or empty"
done
sha256sum --check --strict MaktabSetup-SHA256SUMS.txt

# The website links to the names without a version. The feed names the version,
# so an update can never fetch a file of another release.
cp "$windows" "MaktabSetup-$version-windows-x64.exe"
cp "$linux.tar.gz" "MaktabSetup-$version-linux-x64.tar.gz"
mv "$mac.tar.gz" "MaktabSetup-$version-macos-arm64.tar.gz"
python3 "$root/.github/release-feed/sign_feed.py" --dist . --app Maktab \
  --version "$version" --public-key "$FEED_PUBLIC_KEY" --output release.json
sha256sum --binary "$linux" "$linux.tar.gz" "$mac.zip" > MaktabSetup-unix-SHA256SUMS.txt
ls -l
