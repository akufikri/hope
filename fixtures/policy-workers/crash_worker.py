#!/usr/bin/env python3
"""Fixture policy worker: answers hello, then crashes on the first policy.propose."""
import json
import struct
import sys


def read_msg():
    header = sys.stdin.buffer.read(4)
    if not header or len(header) < 4:
        return None
    (length,) = struct.unpack(">I", header)
    body = sys.stdin.buffer.read(length)
    if body is None or len(body) < length:
        return None
    return json.loads(body.decode("utf-8"))


def write_msg(obj):
    data = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(struct.pack(">I", len(data)) + data)
    sys.stdout.buffer.flush()


def main():
    req = read_msg()
    if req is None:
        return
    if req.get("method") == "hello":
        write_msg(
            {
                "version": 1,
                "request_id": req["request_id"],
                "result": {"worker": "fixture-crash-policy", "protocol": 1},
            }
        )
    # Crash without responding to any policy.propose request.
    sys.stderr.write("fixture crash worker: simulated crash\n")
    sys.stderr.flush()
    sys.exit(1)


if __name__ == "__main__":
    main()
