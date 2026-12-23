#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Publishes the Maktab Setup files of all three systems and the signed update
# feed to the GitHub release for a stable vX.Y.Z tag, all at once: the feed names
# every file, so none may be missing when the release becomes Latest.
# prepare_maktab_release.sh writes the files.
#
# Rules (S1, S10, Z4, M3):
# - Stable tags matching ^v[0-9]+\.[0-9]+\.[0-9]+$ ONLY (never publish
#   suffixed/prerelease tags, whether triggered by push or workflow_dispatch).
# - M3: Verify all six apps have a non-null post-new-kit version floor in
#   `suite-setup/floors.json` AND their live signed feeds verify >= floor.
# - Verify MaktabSetup-SHA256SUMS.txt actually matches the SHA-256 of
#   MaktabSetup-windows-x64.exe before uploading.
# - Inspect release state FIRST:
#     * missing -> create draft, upload assets, verify assets, publish
#     * draft   -> upload assets, verify assets, publish
#     * public  -> FAIL with error; never overwrite a live published release
# - Never mark an older version as Latest: compare TAG against current Latest.
set -euo pipefail

EVENT="${EVENT:-${GITHUB_EVENT_NAME:-}}"
TAG="${TAG:-${GITHUB_REF_NAME:-}}"
PUBLISH="${PUBLISH:-false}"
ASSETS_DIR="${ASSETS_DIR:-dist/release}"
GH_BIN="${GH_BIN:-gh}"
if [[ -z "${PYTHON_BIN:-}" ]]; then
  if command -v python3 >/dev/null 2>&1 && python3 -c "import sys" >/dev/null 2>&1; then
    PYTHON_BIN="python3"
  elif command -v python >/dev/null 2>&1 && python -c "import sys" >/dev/null 2>&1; then
    PYTHON_BIN="python"
  else
    echo "::error::python3 or python is required" >&2
    exit 1
  fi
fi
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FLOORS_FILE="${FLOORS_FILE:-$SCRIPT_DIR/../../suite-setup/floors.json}"

native_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -w "$1"
  else
    printf '%s' "$1"
  fi
}

if [[ -z "${GH_REPO:-}" ]]; then
  echo "::error::GH_REPO must be set" >&2
  exit 1
fi

if [[ "$EVENT" != "push" && "$EVENT" != "workflow_dispatch" ]]; then
  echo "::error::Unsupported event '$EVENT' (expected push or workflow_dispatch)" >&2
  exit 1
fi

if [[ "$EVENT" == "workflow_dispatch" && "$PUBLISH" != "true" ]]; then
  echo "Dry run (workflow_dispatch without publish=true); skipping release publish."
  exit 0
fi

if [[ ! "$TAG" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "::error::Refusing to publish non-stable/suffixed tag '$TAG' (only vX.Y.Z tags may be published)" >&2
  exit 1
fi
TAG_MAJOR="${BASH_REMATCH[1]}"
TAG_MINOR="${BASH_REMATCH[2]}"
TAG_PATCH="${BASH_REMATCH[3]}"

# M3: Fail while any app's post-new-kit floor is unset or its live signed feed
# is below its floor.
FLOORS_FILE="$(native_path "$FLOORS_FILE")" "$PYTHON_BIN" "$(native_path "$SCRIPT_DIR/verify_suite_floors.py")"

EXE_PATH="$ASSETS_DIR/MaktabSetup-windows-x64.exe"
SUMS_PATH="$ASSETS_DIR/MaktabSetup-SHA256SUMS.txt"

ASSETS=(
  MaktabSetup-windows-x64.exe
  MaktabSetup-SHA256SUMS.txt
  MaktabSetup-linux-x64
  MaktabSetup-linux-x64.tar.gz
  MaktabSetup-macos-arm64.zip
  MaktabSetup-unix-SHA256SUMS.txt
  "MaktabSetup-${TAG#v}-windows-x64.exe"
  "MaktabSetup-${TAG#v}-linux-x64.tar.gz"
  "MaktabSetup-${TAG#v}-macos-arm64.tar.gz"
  release.json
)
FILES=()
for name in "${ASSETS[@]}"; do
  if [[ ! -s "$ASSETS_DIR/$name" ]]; then
    echo "::error::Missing required asset $ASSETS_DIR/$name" >&2
    exit 1
  fi
  FILES+=("$ASSETS_DIR/$name")
done

# Verify MaktabSetup-SHA256SUMS.txt content matches the actual SHA-256 of the exe.
"$PYTHON_BIN" - "$(native_path "$EXE_PATH")" "$(native_path "$SUMS_PATH")" <<'PY'
import hashlib, pathlib, sys
exe = pathlib.Path(sys.argv[1])
sums = pathlib.Path(sys.argv[2])
actual = hashlib.sha256(exe.read_bytes()).hexdigest().lower()
lines = [l.strip() for l in sums.read_text(encoding="utf-8").splitlines() if l.strip()]
expected = f"{actual} *MaktabSetup-windows-x64.exe"
if lines != [expected]:
    sys.stderr.write(f"::error::MaktabSetup-SHA256SUMS.txt mismatch: got {lines!r}, expected {[expected]!r}\n")
    sys.exit(1)
PY

# Helper: distinguish real GitHub "not found" (404 / no releases yet) from
# transient network, auth, rate-limit, or 5xx API failures (O4).
is_not_found_err() {
  grep -qiE 'release not found|HTTP 404|Not Found|no releases' <<< "$1"
}

err_tmp="$(mktemp)"
trap 'rm -f "$err_tmp"' EXIT

# Decide whether TAG should become Latest: NEVER mark an older version as Latest.
# O4: Fail on ANY lookup error or unexpected output; only a real 404 means
# "no releases yet" -> --latest.
latest_flag="--latest"
if current_latest="$("$GH_BIN" release view --json tagName --jq '.tagName' 2>"$err_tmp")"; then
  current_latest="${current_latest//$'\r'/}"
  if [[ "$current_latest" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
    CUR_MAJOR="${BASH_REMATCH[1]}"
    CUR_MINOR="${BASH_REMATCH[2]}"
    CUR_PATCH="${BASH_REMATCH[3]}"
    if (( TAG_MAJOR < CUR_MAJOR )) \
       || (( TAG_MAJOR == CUR_MAJOR && TAG_MINOR < CUR_MINOR )) \
       || (( TAG_MAJOR == CUR_MAJOR && TAG_MINOR == CUR_MINOR && TAG_PATCH < CUR_PATCH )); then
      latest_flag="--latest=false"
      echo "Current Latest release is $current_latest (> $TAG); publishing $TAG without moving Latest."
    fi
  else
    echo "::error::Unexpected Latest release tag '$current_latest' (expected vX.Y.Z)" >&2
    exit 1
  fi
else
  err_text="$(cat "$err_tmp")"
  if is_not_found_err "$err_text"; then
    echo "No prior releases exist yet (404); $TAG will become Latest."
  else
    echo "::error::Failed to query current Latest release: $err_text" >&2
    exit 1
  fi
fi

# Inspect existing release state before touching anything.
# O4: Fail on any lookup error; only a real 404 means the release does not exist.
state_output=""
if state_output="$("$GH_BIN" release view "$TAG" --json isDraft --jq '.isDraft' 2>"$err_tmp")"; then
  state_output="${state_output//$'\r'/}"
  if [[ "$state_output" == "false" ]]; then
    echo "::error::Release $TAG is already published; refusing to overwrite live release assets" >&2
    exit 1
  elif [[ "$state_output" == "true" ]]; then
    echo "Existing draft release found for $TAG; uploading assets and verifying before publish."
    "$GH_BIN" release upload "$TAG" "${FILES[@]}" --clobber
  else
    echo "::error::Unexpected release state for $TAG: '$state_output'" >&2
    exit 1
  fi
else
  err_text="$(cat "$err_tmp")"
  if is_not_found_err "$err_text"; then
    echo "No existing release for $TAG; creating draft release with assets."
    "$GH_BIN" release create "$TAG" \
      --draft \
      --verify-tag \
      --title "Maktab Setup $TAG" \
      --generate-notes
    "$GH_BIN" release upload "$TAG" "${FILES[@]}" --clobber
  else
    echo "::error::Failed to query release state for $TAG: $err_text" >&2
    exit 1
  fi
fi

# Verify the release is STILL a draft and carries EVERY asset BEFORE promotion.
draft_check="$("$GH_BIN" release view "$TAG" --json isDraft --jq '.isDraft' 2>"$err_tmp" || true)"
draft_check="${draft_check//$'\r'/}"
if [[ "$draft_check" == "false" ]]; then
  echo "::error::Release $TAG became public before draft asset verification completed" >&2
  exit 1
fi
assets="$("$GH_BIN" release view "$TAG" --json assets --jq '.assets[].name')"
assets="${assets//$'\r'/}"
echo "Draft release assets for $TAG:"
echo "$assets"
for name in "${ASSETS[@]}"; do
  if ! grep -qxF "$name" <<< "$assets"; then
    echo "::error::Release $TAG is missing required asset $name" >&2
    exit 1
  fi
done

# What people will download is what was tested and signed.
check_dir="$(mktemp -d)"
trap 'rm -rf "$err_tmp" "$check_dir"' EXIT
"$GH_BIN" release download "$TAG" --dir "$(native_path "$check_dir")"
for name in "${ASSETS[@]}"; do
  if ! cmp "$ASSETS_DIR/$name" "$check_dir/$name"; then
    echo "::error::Uploaded asset $name differs from the tested file" >&2
    exit 1
  fi
done

"$GH_BIN" release edit "$TAG" --draft=false "$latest_flag"
echo "Published Maktab Setup $TAG ($latest_flag)."
