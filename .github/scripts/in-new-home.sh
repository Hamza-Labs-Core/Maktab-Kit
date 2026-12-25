#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Runs a command in an empty home folder, for tests that install apps.
set -euo pipefail
: "${RUNNER_TEMP:?Runner only}"
home=$(mktemp -d "$RUNNER_TEMP/home.XXXXXXXX")
home=$(cd "$home" && pwd -P)
touch "$home/.trial"
mkdir -m 700 "$home/tmp" "$home/run"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$home" CFFIXED_USER_HOME="$home" TMPDIR="$home/tmp"
export XDG_DATA_HOME="$home/.local/share" XDG_STATE_HOME="$home/.local/state"
export XDG_CACHE_HOME="$home/.cache" XDG_RUNTIME_DIR="$home/run"
exec "$@"
