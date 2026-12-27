#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail
cargo build --locked -p maktab-kit --example wayland-drops
export XDG_RUNTIME_DIR
XDG_RUNTIME_DIR=$(mktemp -d)
unset DISPLAY WAYLAND_DISPLAY
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
export GDK_BACKEND=wayland SLINT_BACKEND=winit-software
cat > "$XDG_RUNTIME_DIR/config" <<'EOF'
output * mode 2000x1200 scale 2
default_border none
for_window [title="^Kit source$"] floating enable, border none, move position 50 100
for_window [title="^Kit drops$"] floating enable, border none, move position 500 100
EOF
sway -c "$XDG_RUNTIME_DIR/config" &
pid=$!
trap 'kill "$pid" || true' EXIT
for _ in {1..100}; do
    for display in "$XDG_RUNTIME_DIR"/wayland-*; do
        if [[ -S "$display" ]]; then
            export WAYLAND_DISPLAY="${display##*/}"
            timeout 30s /usr/bin/python3 .github/drag/wayland.py target/debug/examples/wayland-drops
            exit 0
        fi
    done
    sleep 0.1
done
echo "No Wayland socket" >&2
exit 1
