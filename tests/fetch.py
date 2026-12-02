"""Exercise the real UDP server and downloader across a loopback datagram relay."""
from pathlib import Path
import select
import socket
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

HEADER = struct.Struct("!4sIQQII")


def run(build, src, out, mode):
    data = src.read_bytes()
    with socket.socket(type=socket.SOCK_DGRAM) as proxy, socket.socket(type=socket.SOCK_DGRAM) as server:
        server.bind(("127.0.0.1", 0))
        proxy.bind(("127.0.0.1", 0))
        upstream = server.getsockname()
        client = None
        seen = set()
        held = delayed_original = None
        with subprocess.Popen([build / "kura-udp-worker", "file", src], stdin=server) as worker:
            try:
                argv = [build / "kura-get"]
                if mode == "loss":
                    argv.append("--trace-attempts")
                argv.extend(["127.0.0.1", str(proxy.getsockname()[1]), out])
                with subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as cli:
                    try:
                        deadline = time.monotonic() + 12
                        while cli.poll() is None:
                            assert worker.poll() is None and time.monotonic() < deadline
                            if not select.select([proxy], [], [], .02)[0]:
                                continue
                            packet, sender = proxy.recvfrom(2048)
                            magic, op, token, off, ident, value = HEADER.unpack_from(packet)
                            assert magic == b"KUD1"
                            key = op, ident
                            first = key not in seen
                            seen.add(key)
                            if sender != upstream:
                                client = sender
                                if mode == "loss" and first and (op == 1 or key == (3, 2)):
                                    continue
                                # Deliver a late first-attempt DATA once request 5 times out.
                                if mode == "loss" and op == 3 and ident == (1 << 29) + 5 and delayed_original:
                                    proxy.sendto(delayed_original, client)
                                    delayed_original = None
                                    continue
                                proxy.sendto(packet, upstream)
                            elif client:
                                if mode == "timeout" and op == 4:
                                    continue
                                if mode == "stale" and op == 4:
                                    packet = HEADER.pack(magic, 5, token, off, ident, 1)
                                if mode == "loss" and op == 4 and first:
                                    if ident == 1:
                                        # A valid-looking stale reply and a truncated reply.
                                        proxy.sendto(HEADER.pack(magic, 4, token+1, off, ident, value)
                                                     + bytes(value), client)
                                        proxy.sendto(packet[:-1], client)
                                        continue
                                    if ident == 5:
                                        delayed_original = packet
                                        continue
                                    if ident == 3:
                                        held = packet
                                        continue
                                    if ident == 4:
                                        proxy.sendto(packet, client)
                                        if held:
                                            proxy.sendto(held, client)
                                            held = None
                                proxy.sendto(packet, client)
                        if mode == "loss":
                            assert cli.returncode == 0 and out.read_bytes() == data
                            stdout, stderr = cli.communicate()
                            stats = dict(pair.split("=") for pair in stdout.split())
                            retries = [dict(pair.split("=") for pair in line.split()[1:])
                                       for line in stderr.splitlines() if line.startswith("READ_RETRY ")]
                            assert {"1", "2"} <= {row["id"] for row in retries}
                            assert all(int(row["rto_ms"]) > 0 for row in retries)
                            winners = [dict(pair.split("=") for pair in line.split()[1:])
                                       for line in stderr.splitlines() if line.startswith("RETRIED_DATA ")]
                            assert {row["id"] for row in winners} == {row["id"] for row in retries}
                            assert any(row["id"] == "5" and row["attempt"] == "0" for row in winners)
                            assert all(int(row["attempt"]) >= 1 for row in winners if row["id"] in {"1","2"})
                            assert int(stats["hello_retries"]) >= 1
                            assert int(stats["retries"]) == int(stats["hello_retries"]) + len(retries)
                        return cli.returncode
                    finally:
                        if cli.poll() is None:
                            cli.kill()
            finally:
                worker.terminate()


def high_offset(build, src):
    boundary = 1 << 32
    marker = b"large-offset"
    with src.open("wb") as f:
        f.seek(boundary)
        f.write(marker)
    with socket.socket(type=socket.SOCK_DGRAM) as server, socket.socket(type=socket.SOCK_DGRAM) as client:
        server.bind(("127.0.0.1", 0))
        client.settimeout(3)
        client.connect(server.getsockname())
        with subprocess.Popen([build / "kura-udp-worker", "file", src], stdin=server) as worker:
            try:
                client.send(HEADER.pack(b"KUD1", 1, 0, 0, 12, 0))
                info = HEADER.unpack(client.recv(1024))
                assert info[1] == 2 and info[3] == boundary+len(marker)
                token = info[2]
                client.send(HEADER.pack(b"KUD1", 3, token, boundary, 13, len(marker)))
                data = client.recv(1024)
                assert HEADER.unpack_from(data) == (b"KUD1", 4, token, boundary, 13, len(marker))
                assert data[HEADER.size:] == marker
                client.send(HEADER.pack(b"KUD1", 3, token, boundary+1, 14, len(marker)))
                assert HEADER.unpack(client.recv(1024)) == (b"KUD1", 5, token, boundary+1, 14, 2)
            finally:
                worker.terminate()


if __name__ == "__main__":
    build = Path(sys.argv[1])
    with TemporaryDirectory() as tmp:
        src = Path(tmp) / "source"
        out = Path(tmp) / "dest"
        src.write_bytes(bytes(range(256)) * 1025 + b"tail")
        assert run(build, src, out, "loss") == 0
        src.write_bytes(b"changed")
        assert run(build, src, out, "normal") != 0 and out.read_bytes() != src.read_bytes()
        out.unlink()
        for mode in ("timeout", "stale"):
            assert run(build, src, out, mode) != 0 and list(Path(tmp).iterdir()) == [src]
        src.write_bytes(b"")
        assert run(build, src, out, "normal") == 0 and out.stat().st_size == 0
        high_offset(build, src)
    print("UDP verified 64-bit offsets, loss, reordering, duplicates, stale generation, timeout, empty file and atomic publication")
