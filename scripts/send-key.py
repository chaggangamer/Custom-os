"""Sends one key press and release through a QMP unix socket.

Usage: python3 -I scripts/send-key.py SOCKET [QCODE]

The socket must already be served by QEMU (-qmp unix:...,server=on,wait=off).
Reads and writes only that socket.
"""
import json
import socket
import sys

path = sys.argv[1]
qcode = sys.argv[2] if len(sys.argv) > 2 else "a"

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.settimeout(10)
sock.connect(path)
stream = sock.makefile("rw", newline="\n")


def send(command, **arguments):
    stream.write(json.dumps({"execute": command, "arguments": arguments}) + "\n")
    stream.flush()


def read_response():
    # The peer is the QEMU this script spawned, but fail closed anyway: cap
    # the number of skipped non-response lines and their length.
    for _ in range(64):
        line = stream.readline()
        if not line:
            raise SystemExit("QMP socket closed before a response arrived")
        if len(line) > 64 * 1024:
            raise SystemExit("QMP response line is implausibly large")
        message = json.loads(line)
        if "QMP" in message:
            # The server greeting; keep waiting for an actual response.
            continue
        if "return" in message or "error" in message:
            if "error" in message:
                raise SystemExit(f"QMP error: {message['error']}")
            return message
    raise SystemExit("QMP kept streaming non-responses")


# The server greets first; then the capability negotiation answers; then
# each input-send-event answers with an empty return.
send("qmp_capabilities")
read_response()
for down in (True, False):
    send(
        "input-send-event",
        events=[
            {
                "type": "key",
                "data": {"down": down, "key": {"type": "qcode", "data": qcode}},
            }
        ],
    )
    read_response()

stream.close()
sock.close()
