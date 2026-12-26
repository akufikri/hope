#!/usr/bin/env python3
"""Fixture policy worker: returns one stale proposal first, then a valid one."""
import json
import struct
import sys

calls = 0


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


def reply(req, result):
    write_msg({"version": 1, "request_id": req["request_id"], "result": result})


def main():
    global calls
    while True:
        req = read_msg()
        if req is None:
            return
        method = req.get("method")
        if method == "hello":
            reply(req, {"worker": "fixture-stale-policy", "protocol": 1})
        elif method == "policy.propose":
            calls += 1
            params = req.get("params") or {}
            snapshot = params.get("snapshot") or {}
            candidates = params.get("candidates") or []
            proposals = []
            generation = snapshot.get("generation", 0)
            available = snapshot.get("available_memory_bytes") or 0
            if snapshot.get("pressure") != "critical":
                active = snapshot.get("active_reservations") or 0
                heavy_active = snapshot.get("heavy_reservations") or 0
                for candidate in candidates:
                    memory = candidate.get("memory_bytes", 0)
                    if memory == 0:
                        # Unknown demand (Blood convention): run alone with all
                        # available memory, only while idle.
                        if active != 0 or heavy_active != 0 or available <= 0:
                            continue
                        memory = available
                    elif memory > available:
                        continue
                    use_generation = generation - 1 if calls == 1 and generation > 0 else generation
                    proposals.append(
                        {
                            "snapshot_generation": use_generation,
                            "candidate_id": "stale-" + str(calls),
                            "session_id": candidate.get("session_id"),
                            "memory_bytes": memory,
                            "cpu_units": candidate.get("cpu_units", 0),
                            "disk_bytes": candidate.get("disk_bytes", 0),
                        }
                    )
                    break
            reply(req, {"proposals": proposals})
        elif method == "shutdown":
            reply(req, {"shutdown": True})
            return
        else:
            write_msg(
                {
                    "version": 1,
                    "request_id": req.get("request_id", ""),
                    "error": {"code": "HOPE_UNKNOWN_METHOD", "message": "unknown method"},
                }
            )


if __name__ == "__main__":
    main()
