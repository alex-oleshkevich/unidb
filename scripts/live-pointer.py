"""Holds a virtual pointer open: without a pointer device the compositor sends no clicks to windows.

With X1 Y1 X2 Y2 it drags instead: sway reports no movement of its own cursor while a button is held.
"""

import json
import os
import socket
import struct
import subprocess
import sys
import time


def message(object_id, opcode, body=b""):
    return struct.pack("=IHH", object_id, opcode, 8 + len(body)) + body


def text(value):
    raw = value.encode() + b"\0"
    return struct.pack("=I", len(raw)) + raw + b"\0" * (-len(raw) % 4)


def drag(x1, y1, x2, y2):
    output = json.loads(subprocess.check_output(["swaymsg", "-t", "get_outputs"]))[0]["rect"]

    def send(opcode, *values):
        now = int(time.monotonic() * 1000) & 0xFFFFFFFF
        body = struct.pack(f"={len(values) + 1}I", now, *values)
        wayland.sendall(message(POINTER, opcode, body) + message(POINTER, FRAME))
        time.sleep(0.03)

    def move(x, y):
        send(MOVE_TO, x, y, output["width"], output["height"])

    move(x1, y1)
    send(BUTTON, LEFT, 1)
    for step in range(1, STEPS + 1):
        move(x1 + (x2 - x1) * step // STEPS, y1 + (y2 - y1) * step // STEPS)
    send(BUTTON, LEFT, 0)


MOVE_TO, BUTTON, FRAME = 1, 2, 4
LEFT, STEPS = 0x110, 20
NAME = "zwlr_virtual_pointer_manager_v1"
REGISTRY, SYNC, MANAGER, POINTER = 2, 3, 4, 5

wayland = socket.socket(socket.AF_UNIX)
wayland.connect(f"{os.environ['XDG_RUNTIME_DIR']}/{os.environ['WAYLAND_DISPLAY']}")
wayland.sendall(message(1, 1, struct.pack("=I", REGISTRY)) + message(1, 0, struct.pack("=I", SYNC)))

data = b""
while chunk := wayland.recv(65536):
    data += chunk
    while len(data) >= 8 and len(data) >= (size := struct.unpack_from("=H", data, 6)[0]):
        sender, opcode = struct.unpack_from("=IH", data)
        body, data = data[8:size], data[size:]
        if sender == REGISTRY and opcode == 0 and NAME.encode() in body:
            number = struct.unpack_from("=I", body)[0]
            wayland.sendall(
                message(REGISTRY, 0, struct.pack("=I", number) + text(NAME) + struct.pack("=II", 1, MANAGER))
                + message(MANAGER, 0, struct.pack("=II", 0, POINTER))
            )
            if len(sys.argv) > 1:
                drag(*map(int, sys.argv[1:]))
                sys.exit()
