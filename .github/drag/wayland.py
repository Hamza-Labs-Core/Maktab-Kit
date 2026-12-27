# SPDX-License-Identifier: MPL-2.0
"""Drag from a separate GTK file source with Sway's virtual pointer."""
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import time


def source(files):
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gdk, Gtk

    window = Gtk.Window(title="Kit source")
    window.set_decorated(False)
    window.set_default_size(300, 300)
    area = Gtk.EventBox()
    window.add(area)
    area.drag_source_set(Gdk.ModifierType.BUTTON1_MASK,
                         [Gtk.TargetEntry.new("text/uri-list", 0, 0)], Gdk.DragAction.COPY)

    def send(widget, context, data, info, timestamp):
        data.set_uris([file.as_uri() for file in files])

    area.connect("drag-data-get", send)
    window.show_all()
    Gtk.main()


def pointer():
    # Independent Wayland client. Object IDs 1..4 are the display, registry,
    # virtual pointer manager and pointer. Only the registry sends us events.
    sock = socket.socket(socket.AF_UNIX)
    sock.settimeout(5)
    sock.connect(os.path.join(os.environ["XDG_RUNTIME_DIR"], os.environ["WAYLAND_DISPLAY"]))

    def request(obj, opcode, *args):
        body = b"".join(a if isinstance(a, bytes) else struct.pack("=I", a) for a in args)
        sock.sendall(struct.pack("=IHH", obj, opcode, len(body) + 8) + body)

    request(1, 1, 2)  # get_registry
    with sock.makefile("rb") as stream:
        while True:
            obj, opcode, size = struct.unpack("=IHH", stream.read(8))
            body = stream.read(size - 8)
            if obj == 2 and opcode == 0:
                name, length = struct.unpack_from("=II", body)
                if body[8:8 + length] == b"zwlr_virtual_pointer_manager_v1\0":
                    request(2, 0, name, body[4:8 + ((length + 3) & ~3)], 1, 3)
                    break
    request(3, 0, 0, 4)  # create_virtual_pointer on the default seat

    def event(opcode, *args):
        request(4, opcode, int(time.monotonic() * 1000) & 0xffffffff, *args)
        request(4, 4)  # frame
        time.sleep(0.25)

    return event


def wait_for_windows():
    ipc = next(Path(os.environ["XDG_RUNTIME_DIR"]).glob("sway-ipc.*.sock"))

    def windows(node):
        yield node
        for child in node["nodes"] + node["floating_nodes"]:
            yield from windows(child)

    for _ in range(100):
        tree = json.loads(subprocess.check_output(["swaymsg", "-s", ipc, "-r", "-t", "get_tree"]))
        rects = {w["name"]: w["rect"] for w in windows(tree) if w["name"] in ("Kit source", "Kit drops")}
        if len(rects) == 2:
            print(rects, flush=True)
            return
        time.sleep(0.1)
    raise AssertionError(f"windows did not open: {rects}")


def run():
    files = [Path(os.environ["XDG_RUNTIME_DIR"]) / name for name in ("كتاب #1.pdf", "two.pdf")]
    for file in files:
        file.touch()
    event = pointer()
    sender = subprocess.Popen([sys.executable, __file__, "source", *files])
    try:
        with subprocess.Popen([sys.argv[1], *files], stdout=subprocess.PIPE, text=True) as target:
            try:
                def move(x, y):
                    event(1, x, y, 1000, 600)

                def expect(line):
                    for actual in target.stdout:
                        print(actual.strip(), flush=True)
                        if line == actual.strip():
                            return
                    raise AssertionError(f"missing {line}")

                wait_for_windows()
                move(120, 200)
                event(2, 0x110, 1)  # BTN_LEFT down
                move(190, 200)
                move(550, 180)
                expect("over 50 80")
                move(620, 250)
                expect("over 120 150")
                move(400, 250)
                expect("left")
                move(700, 220)
                expect("over 200 120")
                event(2, 0x110, 0)
                expect("drop 200 120")
                assert target.wait(timeout=5) == 0
            finally:
                if target.poll() is None:
                    target.kill()
    finally:
        sender.terminate()
        sender.wait()


if __name__ == "__main__":
    if sys.argv[1] == "source":
        source([Path(arg) for arg in sys.argv[2:]])
    else:
        run()
