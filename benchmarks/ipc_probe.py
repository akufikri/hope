#!/usr/bin/env python3
"""Measure synthetic coordinator hello round trips, not build critical-path overhead."""

import argparse
import json
import math
import os
import socket
import statistics
import struct
import sys
import time

MAX_FRAME_BYTES = 1024 * 1024


def read_exact(sock, length):
    chunks = []
    remaining = length
    while remaining:
        chunk = sock.recv(remaining)
        if not chunk:
            raise EOFError("coordinator closed an incomplete frame")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def distribution(values):
    ordered = sorted(values)
    def nearest_rank(fraction):
        return ordered[math.ceil(len(ordered) * fraction) - 1] / 1_000_000
    return {
        "count": len(ordered),
        "p50_ms": statistics.median(ordered) / 1_000_000,
        "p95_ms": nearest_rank(0.95),
        "p99_ms": nearest_rank(0.99),
    }


def measure(socket_path, count, payload_bytes, timeout=2.0):
    """Measure JSON encoding, wire round trip and JSON decoding separately."""
    if not 1 <= count <= 10000 or not 0 <= payload_bytes <= 65536:
        raise ValueError("count must be 1..10000 and payload bytes must be 0..65536")
    encode_ns, round_trip_ns, decode_ns = [], [], []
    request_sizes, response_sizes = [], []
    padding = "x" * payload_bytes
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        start = time.perf_counter_ns()
        sock.connect(str(socket_path))
        connect_ns = time.perf_counter_ns() - start
        for index in range(count):
            request_id = "h132-ipc-%s-%s" % (os.getpid(), index)
            request = {"version": 1, "request_id": request_id, "method": "hello",
                       "params": {"client": "hope-ipc-probe", "protocol_version": 1,
                                  "capabilities": [padding]}}
            start = time.perf_counter_ns()
            payload = json.dumps(request, separators=(",", ":")).encode("utf-8")
            encoded = time.perf_counter_ns()
            sock.sendall(struct.pack(">I", len(payload)) + payload)
            length = struct.unpack(">I", read_exact(sock, 4))[0]
            if not 0 < length <= MAX_FRAME_BYTES:
                raise ValueError("invalid response frame length: %s" % length)
            reply_bytes = read_exact(sock, length)
            received = time.perf_counter_ns()
            response = json.loads(reply_bytes)
            decoded = time.perf_counter_ns()
            if (response.get("version") != 1 or response.get("request_id") != request_id
                    or "error" in response or "result" not in response):
                raise ValueError("invalid or unsuccessful hello response")
            encode_ns.append(encoded - start)
            round_trip_ns.append(received - encoded)
            decode_ns.append(decoded - received)
            request_sizes.append(len(payload))
            response_sizes.append(length)
    return {
        "kind": "synthetic_hello",
        "payload_padding_bytes": payload_bytes,
        "request_bytes_min": min(request_sizes),
        "request_bytes_max": max(request_sizes),
        "response_bytes_min": min(response_sizes),
        "response_bytes_max": max(response_sizes),
        "connect_ms": connect_ns / 1_000_000,
        "client_encode": distribution(encode_ns),
        "wire_and_server_round_trip": distribution(round_trip_ns),
        "client_decode": distribution(decode_ns),
        "critical_path_overhead_percent": None,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True, help="coordinator Unix socket")
    parser.add_argument("--count", type=int, default=100)
    parser.add_argument("--payload-bytes", type=int, default=0)
    args = parser.parse_args(argv)
    try:
        result = measure(args.socket, args.count, args.payload_bytes)
    except (OSError, ValueError, EOFError, json.JSONDecodeError) as exc:
        print("ipc probe failed: %s" % exc, file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
