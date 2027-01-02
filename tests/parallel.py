"""Linux FUSE isolation. Gate one encrypted request on loopback, never a real disk."""
import argparse
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import socket
import statistics
import tempfile
import threading
import time

import disaster as d
import volumes


class Gate:
    """Forward TLS transparently, with a one-shot barrier in the request direction."""
    def __init__(self, addr):
        self.addr = ("127.0.0.1", int(addr.split(":")[1]))
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen()
        self.listener.settimeout(.2)
        self.endpoint = "tls://127.0.0.1:" + str(self.listener.getsockname()[1])
        self.trigger = threading.Event()
        self.resume = threading.Event()
        self.lock = threading.Lock()
        self.armed = False
        self.delay = 0
        self.thread = threading.Thread(target=self.accept, daemon=True)
        self.thread.start()

    def arm(self):
        self.trigger.clear()
        self.resume.clear()
        with self.lock:
            self.armed = True

    def accept(self):
        while True:
            try:
                a, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            b = socket.create_connection(self.addr)
            for sock in a, b:
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            for args in [(a, b, True), (b, a, False)]:
                threading.Thread(target=self.pipe, args=args, daemon=True).start()

    def pipe(self, src, dst, request):
        try:
            while data := src.recv(65536):
                if request:
                    with self.lock:
                        pause, self.armed = self.armed, False
                    if pause:
                        self.trigger.set()
                        self.resume.wait(timeout=10)
                    if self.delay:
                        time.sleep(self.delay)
                dst.sendall(data)
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    def close(self):
        self.resume.set()
        self.listener.close()
        self.thread.join(2)


def prepare(root, stack, payloads=()):
    p, paths, ids = d.prepare(root)
    local_rows = (p / "nodes").read_text().splitlines()
    for i, data in enumerate(payloads):
        (p / "nodes").write_text(local_rows[i] + "\n")
        src = root / f"data{i}"
        src.write_bytes(data)
        d.run("put", "--blake3", p, "100MB/s", src)
    for name in ("client", "server"):
        d.run("identity", root / name)
    rows, gates = [], []
    for path, vid, kind in zip(paths, ids, ("ssd", "hdd")):
        _, addr = stack.enter_context(volumes.listen(root, path, "127.0.0.1:0"))
        gate = Gate(addr)
        stack.callback(gate.close)
        gates.append(gate)
        rows.append(f"{vid} {kind} 120MB/s 0 - {gate.endpoint} {root}/client {root}/server/cert.der\n")
    (p / "nodes").write_text("".join(rows))
    d.run("protect", p)
    return p, gates


@contextmanager
def mount(root):
    with ExitStack() as stack:
        p, gates = prepare(root, stack)
        with d.mounted(p, root / "view") as proc:
            yield proc, gates
        d.run("fsck", p, "--deep")


def exercise(root, old):
    m = root / "view"
    expected = root / "small file"
    with mount(root) as (proc, gates), ExitStack() as stack:
        executor = stack.enter_context(ThreadPoolExecutor(4))
        movie = stack.enter_context((m / "movie").open("r+b", buffering=0))
        small = stack.enter_context((m / "small file").open("rb", buffering=0))
        fast_data = expected.read_bytes()

        def fast_write(label):
            with (m / label).open("wb", buffering=0) as f:
                f.write(fast_data)
                os.fsync(f.fileno())
            assert (m / label).read_bytes() == fast_data

        def block(action, label):
            gate = gates[1]
            gate.arm()
            slow = executor.submit(action)
            try:
                assert gate.trigger.wait(4), label
                start = time.monotonic()
                fast = [executor.submit(os.pread, small.fileno(), 4096, 0),
                        executor.submit(fast_write, label), executor.submit(os.statvfs, m)]
                _, pending = wait(fast, timeout=1)
                elapsed = (time.monotonic() - start) * 1000
                print(label, "completed during stall", len(fast)-len(pending), "of 3, ms", round(elapsed, 2))
                assert not slow.done()
                if not old:
                    assert not pending, label
            finally:
                gate.resume.set()
            assert fast[0].result(10) == fast_data[:4096]
            fast[1].result(10)
            assert fast[2].result(10).f_blocks
            return slow.result(10)

        original = (root / "movie").read_bytes()
        assert block(lambda: os.pread(movie.fileno(), 4096, 0), "during-read") == original[:4096]
        changed = b"modified"
        assert os.pwrite(movie.fileno(), changed, 1234) == len(changed)
        block(lambda: os.fsync(movie.fileno()), "during-sync")
        assert os.pread(movie.fileno(), 4096, 0) == original[:1234] + changed + original[1234+len(changed):4096]
        assert proc.poll() is None
        # A second write to the same inode must never leak into the
        # already uploading stage or be lost by its publication.
        if not old:
            os.pwrite(movie.fileno(), b"before", 256)
            gates[1].arm()
            first = executor.submit(os.fsync, movie.fileno())
            try:
                assert gates[1].trigger.wait(4)
                second = executor.submit(os.pwrite, movie.fileno(), b"after!", 256)
                assert not wait([second], timeout=.1).done
            finally:
                gates[1].resume.set()
            first.result(10)
            assert second.result(10) == 6
            os.fsync(movie.fileno())
            assert os.pread(movie.fileno(), 6, 256) == b"after!"
            print("same-inode writes stay ordered across fsync")


def eviction(root):
    # Keep more active readers than cache slots. Each volume has distinct
    # data and gets a partial edit while other volumes are serving reads.
    p, m = root / "pool", root / "view"
    p.mkdir()
    rows = []
    payloads = [os.urandom(1 << 20) for _ in range(8)]
    for i, payload in enumerate(payloads):
        volume = root / f"volume{i}"
        vid = d.run("init", volume).strip()
        rows.append(f"{vid} ssd 120MB/s 0 - - - {volume}\n")
        (p / "nodes").write_text(rows[-1])
        src = root / f"source{i}"
        src.write_bytes(payload)
        d.run("put", "--blake3", p, "120MB/s", src)
    (p / "nodes").write_text("".join(rows))
    d.run("protect", p)
    barrier = threading.Barrier(len(rows), timeout=12)

    def stream(i):
        with (m / f"source{i}").open("r+b", buffering=0) as f:
            data = bytearray(payloads[i])
            for step in range(32):
                barrier.wait()
                offset = step * 32768
                assert os.pread(f.fileno(), 32768, offset) == data[offset:offset+32768]
                if step == 12:
                    data[offset:offset+4096] = bytes([i]) * 4096
                    assert os.pwrite(f.fileno(), data[offset:offset+4096], offset) == 4096
                    os.fsync(f.fileno())
            assert f.read() == data

    with d.mounted(p, m, "--cow=auto"), ThreadPoolExecutor(len(rows)) as workers:
        list(workers.map(stream, range(len(rows))))
    d.run("fsck", p, "--deep")
    print("eight volumes, concurrent edits, cache eviction and deep verification OK")


def workload(root, payloads):
    """Two parallel readers, then random HDD reads mixed with synchronous writes."""
    with ExitStack() as stack:
        p, gates = prepare(root, stack, payloads)
        view = root / "view"
        with ExitStack() as readers:
            proc = readers.enter_context(d.mounted(p, view))
            handles = [readers.enter_context((view / f"data{i}").open("rb", buffering=0))
                       for i in range(2)]
            pool = readers.enter_context(ThreadPoolExecutor(2))

            def ticks():
                return sum(map(int, Path(f"/proc/{proc.pid}/stat").read_text().split()[13:15]))

            before = ticks()
            time.sleep(1)
            idle = ticks() - before
            rss = int(Path(f"/proc/{proc.pid}/status").read_text().split("VmRSS:")[1].split()[0])
            for gate in gates:
                gate.delay = .001

            def read(i, offsets, length):
                for pos in offsets:
                    data = os.pread(handles[i].fileno(), length, pos)
                    assert data == payloads[i][pos:pos+length]

            def dual(offsets, length):
                start = time.monotonic()
                futures = [pool.submit(read, i, offsets, length) for i in range(2)]
                for future in futures:
                    future.result(30)
                return 2 * length * len(offsets) / 1e6 / (time.monotonic()-start)

            offsets = [(i * 37 % 128) * 65536 for i in range(128)]
            random_rate = dual(offsets, 65536)
            sequential = dual(range(0, len(payloads[0]), 1 << 20), 1 << 20)

            def writes():
                times = []
                for i in range(32):
                    start = time.monotonic()
                    with (view / f"save{i}").open("wb", buffering=0) as f:
                        f.write(payloads[0][:4096])
                        os.fsync(f.fileno())
                    times.append(1000 * (time.monotonic() - start))
                return sorted(times)

            start = time.monotonic()
            background = pool.submit(read, 1, offsets * 3, 65536)
            lat = writes()
            background.result(30)
            mixed = time.monotonic() - start
            for gate in gates:
                gate.delay = 0
        d.run("fsck", p, "--deep")
        return dict(random_MBps=random_rate, seq_MBps=sequential, mixed_s=mixed,
                    sync_p50_ms=statistics.median(lat), sync_p95_ms=lat[30],
                    idle_ticks=idle, rss_KiB=rss)


def compare(args):
    binaries = [args.kura.resolve()]
    if args.baseline:
        binaries.insert(0, args.baseline.resolve())
    samples = {path: [] for path in binaries}
    payloads = [os.urandom(8 << 20) for _ in range(2)]
    for i in range(args.rounds):
        for path in binaries[::1 if i % 2 == 0 else -1]:
            d.kura = path
            with tempfile.TemporaryDirectory() as tmp:
                result = workload(Path(tmp), payloads)
                print(path.name, i, {k: round(v, 3) for k, v in result.items()})
                samples[path].append(result)
    for path, rows in samples.items():
        print("median", path.name,
              {k: round(statistics.median(r[k] for r in rows), 3) for k in rows[0]})


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("kura", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--rounds", type=int, default=0, help="also run the two-volume benchmark")
    args = parser.parse_args()
    for path in [args.baseline, args.kura]:
        if path:
            d.kura = path.resolve()
            print("Testing", d.kura.name)
            with tempfile.TemporaryDirectory() as tmp:
                exercise(Path(tmp), path == args.baseline)
    with tempfile.TemporaryDirectory() as tmp:
        eviction(Path(tmp))
    if args.rounds > 0:
        compare(args)
