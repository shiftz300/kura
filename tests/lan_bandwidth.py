"""Bounded TCP goodput measurement on the private SSH route, with no disk I/O.

All rates use decimal MB/s. Only the two SSH endpoints can take part.
Each listener also requires a fresh random token carried over SSH.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import ipaddress
import json
import os
import secrets
import shlex
import socket
import statistics
import subprocess as sp
import threading
import time

CHUNK = 256 * 1024
SSH = ['ssh', '-T', '-oBatchMode=yes', '-oStrictHostKeyChecking=yes', '-oConnectTimeout=5']

PEER = r"""
import ipaddress, os, secrets, socket, sys, threading, time
origin, _, here, _ = os.environ["SSH_CONNECTION"].split()
if not (ipaddress.ip_address(here).is_private and ipaddress.ip_address(origin).is_private):
    raise ValueError("requires private addresses")
n, direction, duration, chunk = sys.argv[1:]
n, duration, chunk = int(n), float(duration), int(chunk)
if not (1 <= n <= 4 and 1 <= duration <= 60):
    raise ValueError("bad measurement bounds")
token = bytes.fromhex(sys.stdin.readline().strip())
data = os.urandom(chunk)
def transfer(conn):
    with conn:
        if conn.recv(1) != b'G':
            raise ValueError('bad start')
        if direction == 'down':
            finish = time.monotonic() + duration
            while time.monotonic() < finish:
                conn.sendall(data)
            conn.shutdown(socket.SHUT_WR)
        else:
            buf = bytearray(chunk)
            while conn.recv_into(buf):
                pass
            conn.sendall(b"K")
threads = []
print(here, origin, flush=True)
port = int(sys.stdin.readline())
with socket.socket(socket.AF_INET6 if ':' in here else socket.AF_INET) as listener:
    if not port:
        listener.bind((here, 0))
        listener.listen(n)
        listener.settimeout(10)
        print(listener.getsockname()[1], flush=True)
    for _ in range(n):
        if port:
            conn = socket.create_connection((origin, port), timeout=12)
            conn.sendall(token)
        else:
            conn, who = listener.accept()
            conn.settimeout(12)
            if origin != who[0] or not secrets.compare_digest(conn.recv(len(token), socket.MSG_WAITALL), token):
                raise ValueError("unexpected peer")
            conn.sendall(b"K")
        t = threading.Thread(target=transfer, args=(conn,))
        t.start()
        threads.append(t)
for t in threads:
    t.join()
"""


@contextmanager
def streams(host, count, direction, seconds, callback):
    if not host or host.startswith("-") or not all(c.isalnum() or c in "._-" for c in host):
        raise ValueError("use an SSH config alias")
    token = secrets.token_bytes(32)
    command = shlex.join(['python3', '-c', PEER, str(count), direction, str(seconds), str(CHUNK)])
    with sp.Popen(SSH + [host, command], stdin=sp.PIPE, stdout=sp.PIPE, text=True) as p:
        p.stdin.write(token.hex() + '\n')
        p.stdin.flush()
        address, origin = p.stdout.readline().split()
        if not (ipaddress.ip_address(address).is_private and ipaddress.ip_address(origin).is_private):
            raise ValueError("requires private addresses")
        with ExitStack() as stack:
            if callback:
                listener = stack.enter_context(socket.socket(socket.AF_INET6 if ':' in origin else socket.AF_INET))
                listener.settimeout(12)
                listener.bind((origin, 0))
                listener.listen(count)
                p.stdin.write(str(listener.getsockname()[1]) + '\n')
            else:
                p.stdin.write("0\n")
            p.stdin.close()
            if not callback:
                port = int(p.stdout.readline())
            sockets = []
            for _ in range(count):
                if callback:
                    sock, who = listener.accept()
                    conn = stack.enter_context(sock)
                    conn.settimeout(12)
                    if who[0] != address or not secrets.compare_digest(conn.recv(len(token), socket.MSG_WAITALL), token):
                        raise ValueError("unexpected peer")
                else:
                    conn = stack.enter_context(socket.create_connection((address, port), timeout=12))
                    conn.sendall(token)
                    if conn.recv(1) != b'K':
                        raise ValueError('bad handshake')
                sockets.append(conn)
            yield sockets
        if p.wait(timeout=15) != 0:
            raise RuntimeError("throughput peer failed")


def measure(hosts, count, direction, seconds, callback=()):
    data = os.urandom(CHUNK)
    start = threading.Event()

    def transfer(conn):
        buf = bytearray(CHUNK)
        total = 0
        start.wait()
        conn.sendall(b'G')
        if direction == "up":
            while time.monotonic() < begin + seconds:
                conn.sendall(data)
                total += len(data)
            conn.shutdown(socket.SHUT_WR)
            if conn.recv(1) != b'K':
                raise ValueError('unfinished upload')
        else:
            while received := conn.recv_into(buf):
                total += received
        end = time.monotonic()
        if not total or end - begin < seconds * 0.98:
            raise RuntimeError("reference transfer ended early")
        return total, end

    with ExitStack() as stack:
        sockets = [conn for h in hosts for conn in stack.enter_context(streams(h, count, direction, seconds, h in callback))]
        with ThreadPoolExecutor(len(sockets)) as pool:
            jobs = [pool.submit(transfer, s) for s in sockets]
            begin = time.monotonic()
            start.set()
            samples = [f.result(timeout=seconds + 20) for f in jobs]
    elapsed = max(s[1] for s in samples) - begin
    total = sum(s[0] for s in samples)
    return dict(direction=direction, streams=count, seconds=round(elapsed, 3),
                MB_s=round(total/1e6/elapsed, 2),
                flows_MB_s=[round(s[0]/1e6/elapsed, 2) for s in samples])


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("ssd")
    p.add_argument("hdd")
    p.add_argument("--seconds", type=int, choices=range(1,61), default=8)
    p.add_argument("--rounds", type=int, default=1)
    p.add_argument("--connect-from", action="append", default=[], help="let this peer initiate the TCP connection")
    p.add_argument("--pair-only", action="store_true")
    args = p.parse_args()
    if args.rounds < 1:
        p.error("give a positive round count")
    pairs = [("pair", [args.ssd, args.hdd], 1), ("parallel", [args.ssd, args.hdd], 2)]
    if not args.pair_only:
        pairs = [("ssd", [args.ssd], 1), ("hdd", [args.hdd], 1)] + pairs
    results = {}
    for i in range(args.rounds):
        for name, hosts, count in (pairs if i % 2 == 0 else reversed(pairs)):
            for direction in ("up", "down"):
                sample = measure(hosts, count, direction, args.seconds, args.connect_from)
                print(json.dumps(dict(test=name, round=i, **sample)), flush=True)
                results.setdefault(name+"_"+direction, []).append(sample["MB_s"])
    print(json.dumps({"median_MB_s": {k: round(statistics.median(v), 2) for k,v in results.items()}}))


if __name__ == "__main__":
    main()
