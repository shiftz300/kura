"""Run the production downloader and UDP file worker through a loopback datagram relay."""
import argparse
import csv
import heapq
import math
from pathlib import Path
import random
import select
import socket
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

HEADER = struct.Struct("!4sIQQII")


def measure(args, src, dest):
    rng = random.Random(args.seed)
    with socket.socket(type=socket.SOCK_DGRAM) as relay, socket.socket(type=socket.SOCK_DGRAM) as server:
        relay.bind(("127.0.0.1", 0))
        server.bind(("127.0.0.1", 0))
        upstream = server.getsockname()
        client_addr = None
        queue = []
        serial_end = [0., 0.]
        enqueued = dropped = retries = 0
        requested, finished = {}, {}
        start = time.monotonic()
        with subprocess.Popen([args.build / "kura-udp-worker", args.source, src], stdin=server) as worker:
            try:
                with subprocess.Popen([args.build / "kura-get", "127.0.0.1", str(relay.getsockname()[1]),
                                       dest, str(args.window)]) as client:
                    try:
                        while client.poll() is None:
                            now = time.monotonic()
                            if worker.poll() is not None or now-start > args.timeout:
                                raise RuntimeError("worker exited or benchmark deadline expired")
                            while queue and queue[0][0] <= now:
                                _, _, peer, packet = heapq.heappop(queue)
                                relay.sendto(packet, peer)
                                _, op, _, _, ident, _ = HEADER.unpack_from(packet)
                                if op == 4:
                                    finished.setdefault(ident, time.monotonic())
                            wait = min(.005, max(0., queue[0][0]-now)) if queue else .005
                            if not select.select([relay], [], [], wait)[0]:
                                continue
                            packet, sender = relay.recvfrom(2048)
                            reply = sender == upstream
                            if not reply:
                                client_addr = sender
                            _, op, _, _, ident, _ = HEADER.unpack_from(packet)
                            now = time.monotonic()
                            if op == 3:
                                if ident in requested:
                                    retries += 1
                                requested.setdefault(ident, now)
                            if rng.random() < args.loss:
                                dropped += 1
                                continue
                            transit = max(0., args.rtt_ms/2+rng.uniform(-args.jitter_ms, args.jitter_ms))/1000
                            delay = (len(packet)+28)*8/(args.mbps*1e6) if args.mbps else 0.
                            serial_end[reply] = max(now, serial_end[reply])+delay
                            enqueued += 1
                            heapq.heappush(queue, (serial_end[reply]+transit, enqueued,
                                                   client_addr if reply else upstream, packet))
                        if client.returncode:
                            raise RuntimeError("download failed")
                    finally:
                        if client.poll() is None:
                            client.kill()
            finally:
                worker.terminate()
    if src.read_bytes() != dest.read_bytes() or finished.keys() != requested.keys():
        raise ValueError("incomplete or corrupt download")
    times = sorted((finished[i]-t)*1000 for i, t in requested.items())
    elapsed = max(finished.values())-min(requested.values())
    return [args.source, args.window, args.rtt_ms, args.mbps, args.jitter_ms, args.loss, args.seed,
            src.stat().st_size, dropped, retries, round(elapsed, 5),
            round(src.stat().st_size/(2**20*elapsed), 4), round(times[math.ceil(.99*len(times))-1], 3)]


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--build", type=Path, default=Path("build"))
    p.add_argument("--source", choices=["file", "memory"], default="file")
    p.add_argument("--window", type=int, choices=range(1, 17), default=6)
    p.add_argument("--rtt-ms", type=float, default=0)
    p.add_argument("--jitter-ms", type=float, default=0)
    p.add_argument("--mbps", type=float, default=0)
    p.add_argument("--loss", type=float, default=0)
    p.add_argument("--seed", type=int, default=19)
    p.add_argument("--timeout", type=float, default=120)
    args = p.parse_args()
    if not all(math.isfinite(n) and n >= 0 for n in (args.rtt_ms, args.jitter_ms, args.mbps, args.loss)) or args.loss >= 1:
        p.error("expected nonnegative finite link parameters and loss < 1")
    with TemporaryDirectory() as tmp:
        fixture = Path(tmp) / "source"
        subprocess.run([args.build / "kura-bench", fixture], check=True, stdout=subprocess.DEVNULL)
        output = csv.writer(sys.stdout, lineterminator="\n")
        output.writerow("source window rtt_ms mbps jitter_ms loss seed bytes dropped_datagrams read_retries transfer_s MiB_s request_p99_ms".split())
        output.writerow(measure(args, fixture, Path(tmp) / "received"))
