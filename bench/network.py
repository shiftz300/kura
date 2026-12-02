"""Ordered windowed range reads through a real loopback TCP stream.

Optional client-side delivery model: each request's earliest completion is
send+RTT+jitter. A per-connection serializer accounts for payload bandwidth
and a seeded extra RTT on a fraction of responses. This is application-level
delay injection, not a packet-loss or congestion-control emulator.
"""
import argparse
from collections import deque
from concurrent.futures import ThreadPoolExecutor
import csv
import math
from pathlib import Path
import random
import socket
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import time


def exact(sock, count):
    data = bytearray()
    while len(data) < count:
        block = sock.recv(count - len(data))
        if not block:
            raise EOFError("peer disconnected before complete response")
        data.extend(block)
    return data


def client(listener, args, expected, seed):
    rng = random.Random(seed)
    start = time.perf_counter()
    with socket.create_connection(listener.getsockname(), timeout=15) as sock:
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if exact(sock, 12) != struct.pack("!4sQ", b"KUR1", len(expected)):
            raise ValueError("missing READY")
        ready = time.perf_counter()
        pending = deque()
        latencies = []
        next_offset = 0
        available = ready
        while next_offset < len(expected) or pending:
            while next_offset < len(expected) and len(pending) < args.depth:
                sent = time.perf_counter()
                sock.sendall(struct.pack("!QI", next_offset, args.chunk))
                pending.append((sent, next_offset))
                next_offset += args.chunk
            sent, offset = pending.popleft()
            payload = exact(sock, args.chunk)
            received = time.perf_counter()
            propagation = max(0, args.rtt_ms + rng.uniform(-args.jitter_ms, args.jitter_ms))
            recovery = args.rtt_ms if rng.random() < args.stall_rate else 0
            serialization = args.chunk * 8 / (args.mbps * 1e6) if args.mbps else 0
            available = max(available, sent + propagation / 1000) + serialization + recovery / 1000
            if available > received:
                time.sleep(available - received)
            completed = time.perf_counter()
            if payload != expected[offset:offset + args.chunk]:
                raise ValueError(f"content mismatch at {offset}")
            latencies.append(completed - sent)
        end = time.perf_counter()
    return ready - start, ready, end, latencies


def run(args, layer, fixture, data):
    with socket.socket() as listener, ThreadPoolExecutor(args.clients) as threads:
        listener.bind(("127.0.0.1", 0))
        listener.listen(args.clients)
        listener.settimeout(15)
        futures = [threads.submit(client, listener, args, data, i) for i in range(args.clients)]
        procs = []
        try:
            for _ in futures:
                conn, _ = listener.accept()
                with conn:
                    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    procs.append(subprocess.Popen([args.build / "kura-range-worker", layer, fixture],
                                                  stdin=conn, stdout=conn))
            results = [f.result() for f in futures]
            for proc in procs:
                if proc.wait(timeout=5):
                    raise RuntimeError("range worker failed")
        finally:
            for proc in procs:
                if proc.poll() is None:
                    proc.kill()
                proc.wait()
    elapsed = max(r[2] for r in results) - min(r[1] for r in results)
    latency = sorted(v for r in results for v in r[3])
    def percentile(p):
        return round(1000 * latency[math.ceil(p * len(latency)) - 1], 3)
    return [layer, args.clients, args.chunk, args.depth, args.rtt_ms, args.mbps,
            args.jitter_ms, args.stall_rate, len(data)*args.clients,
            round(elapsed, 6), round(args.clients / elapsed, 3),
            round(max(r[0] for r in results) * 1000, 3),
            round(max(r[3][0] for r in results) * 1000, 3), percentile(.5), percentile(.95),
            percentile(.99), round(latency[-1]*1000, 3)]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--build", type=Path, default=Path("build"))
    p.add_argument("--chunk", type=int, choices=[512, 2048, 8192, 16384], default=8192)
    p.add_argument("--depth", type=int, choices=range(1, 33), default=4)
    p.add_argument("--clients", type=int, choices=range(1, 9), default=1)
    p.add_argument("--rtt-ms", type=float, default=0)
    p.add_argument("--mbps", type=float, default=0)
    p.add_argument("--jitter-ms", type=float, default=0)
    p.add_argument("--stall-rate", type=float, default=0)
    args = p.parse_args()
    if not all(math.isfinite(v) and v >= 0 for v in
               (args.rtt_ms, args.mbps, args.jitter_ms, args.stall_rate)) or args.stall_rate > 1:
        p.error("link parameters must be finite and nonnegative, stall-rate <= 1")
    with TemporaryDirectory() as temp:
        fixture = Path(temp) / "KURA.BIN"
        subprocess.run([args.build / "kura-bench", fixture], check=True, stdout=subprocess.DEVNULL)
        data = memoryview(fixture.read_bytes())
        writer = csv.writer(sys.stdout, lineterminator="\n")
        writer.writerow("source clients chunk depth rtt_ms mbps jitter_ms stall_rate bytes wall_s MiB_s ready_ms first_ms p50_ms p95_ms p99_ms max_ms".split())
        for layer in ("memory", "file"):
            writer.writerow(run(args, layer, fixture, data))


if __name__ == "__main__":
    main()
