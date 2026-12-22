#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# N10: Draft-then-publish release uploader for `.github/workflows/release.yml`.
#
# Rules:
# - Inspect existing release state FIRST:
#     * public (`isDraft == false`) -> FAIL; never modify a published release.
#     * draft  (`isDraft == true`)  -> finish incomplete upload (--clobber), verify
#                                      every expected dist asset, then publish.
#     * missing                     -> create as --draft, upload dist/* --clobber,
#                                      verify every expected dist asset, then publish.
# - An interrupted upload leaves the release as a draft so retrying finishes it
#   cleanly without ever exposing a partial live release.
set -euo pipefail

TAG="${TAG:-${GITHUB_REF_NAME:-}}"
TITLE="${TITLE:-}"
NOTES_FILE="${NOTES_FILE:-}"
DIST_DIR="${DIST_DIR:-dist}"
GH_BIN="${GH_BIN:-gh}"

if [[ -z "$TAG" ]]; then
  echo "::error::TAG must be set" >&2
  exit 1
fi
if [[ -z "$TITLE" ]]; then
  echo "::error::TITLE must be set" >&2
  exit 1
fi
if [[ -z "$NOTES_FILE" || ! -f "$NOTES_FILE" ]]; then
  echo "::error::Missing release notes file '$NOTES_FILE'" >&2
  exit 1
fi
if [[ ! -d "$DIST_DIR" ]]; then
  echo "::error::Missing dist directory '$DIST_DIR'" >&2
  exit 1
fi

shopt -s nullglob
dist_files=("$DIST_DIR"/*)
shopt -u nullglob
if [[ ${#dist_files[@]} -eq 0 ]]; then
  echo "::error::No release files found in '$DIST_DIR'" >&2
  exit 1
fi

# Inspect existing release state before touching anything.
# Distinguish a real "release not found" (404) from transient/auth lookup errors.
state_err="$(mktemp)"
trap 'rm -f "$state_err"' EXIT
state_output=""
if state_output="$("$GH_BIN" release view "$TAG" --json isDraft --jq '.isDraft' 2>"$state_err")"; then
  if [[ "$state_output" == "false" ]]; then
    echo "::error::Release $TAG is already published; never modify a published release" >&2
    exit 1
  elif [[ "$state_output" == "true" ]]; then
    echo "Existing incomplete draft release found for $TAG; finishing upload and publishing."
    "$GH_BIN" release upload "$TAG" "${dist_files[@]}" --clobber
  else
    echo "::error::Unexpected release state for $TAG: '$state_output'" >&2
    exit 1
  fi
else
  err_text="$(cat "$state_err")"
  if grep -qiE 'release not found|HTTP 404|Not Found' <<< "$err_text"; then
    echo "No existing release for $TAG; creating draft release."
    "$GH_BIN" release create "$TAG" \
      --draft \
      --verify-tag \
      --title "$TITLE" \
      --notes-file "$NOTES_FILE"
    "$GH_BIN" release upload "$TAG" "${dist_files[@]}" --clobber
  else
    echo "::error::Failed to query release state for $TAG: $err_text" >&2
    exit 1
  fi
fi

# Verify every expected dist file is present on the draft BEFORE publishing.
uploaded="$("$GH_BIN" release view "$TAG" --json assets --jq '.assets[].name')"
for f in "${dist_files[@]}"; do
  base="$(basename "$f")"
  if ! grep -qxF "$base" <<< "$uploaded"; then
    echo "::error::Release $TAG is missing expected uploaded asset $base" >&2
    exit 1
  fi
done

"$GH_BIN" release edit "$TAG" --draft=false
echo "Published release $TAG."
