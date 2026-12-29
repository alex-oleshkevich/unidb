"""Holds a virtual pointer open: without a pointer device the compositor sends no clicks to windows."""

import os
import socket
import struct


def message(object_id, opcode, body=b""):
    return struct.pack("=IHH", object_id, opcode, 8 + len(body)) + body


def text(value):
    raw = value.encode() + b"\0"
    return struct.pack("=I", len(raw)) + raw + b"\0" * (-len(raw) % 4)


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
