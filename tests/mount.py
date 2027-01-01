"""Linux FUSE integration test. Two temporary volumes, no root or system services."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager

kura = Path(sys.argv[1]).resolve()
base = Path(tempfile.mkdtemp(prefix="kura-fuse-"))
catalog, mount = base / "catalog", base / "mnt"
catalog.mkdir()
mount.mkdir()


def run(*args):
    return subprocess.check_output([kura, *args], text=True, timeout=20).strip()


def wait_for(test, process):
    for _ in range(100):
        if process.poll() is not None:
            raise RuntimeError(f"mount exited {process.returncode}")
        if test():
            return
        time.sleep(0.1)
    raise TimeoutError("FUSE condition not met")


@contextmanager
def mounted(interval):
    proc = subprocess.Popen([kura, "mount", catalog, mount, "--cold-secs=0",
                             "--min-mib=1", f"--interval-secs={interval}"])
    try:
        wait_for(mount.is_mount, proc)
        print("mounted", proc.pid, flush=True)
        yield proc
    finally:
        if mount.is_mount():
            subprocess.run(["fusermount3", "-u", mount], check=True, timeout=10)
        if proc.wait(timeout=15):
            raise RuntimeError("unclean mount exit")


def exercise():
    flash, disk = base / "flash", base / "disk"
    s = run("init", flash)
    h = run("init", disk)
    (catalog / "nodes").write_text(f"{s} ssd 300 0 - - - {flash}\n{h} hdd 8 0 - - - {disk}\n")
    payload = os.urandom(2 * 1024 * 1024 + 13)
    legacy = base / "legacy"
    legacy.write_text("old")
    run("put", catalog, "90", legacy)
    with mounted(0):
        assert (mount / "legacy").read_text() == "old"
        folder = mount / "nested"
        folder.mkdir()
        (mount / "legacy").rename(folder / "moved")
        assert (folder / "moved").read_text() == "old"
        path = folder / "测试 file"
        with path.open("w+b", buffering=0) as f:
            f.write(b"abcdef")
            os.fsync(f.fileno())
            f.seek(2)
            f.write(b"XYZ")
            f.truncate(5)
            f.seek(0)
            assert f.read() == b"abXYZ"
        assert path.read_bytes() == b"abXYZ"
        assert sorted(x.name for x in folder.iterdir()) == ["moved", "测试 file"]
        path.replace(folder / "moved")
        assert (folder / "moved").read_bytes() == b"abXYZ"
        (folder / "moved").unlink()
        folder.rmdir()
        (mount / "large").write_bytes(payload)
        assert (mount / "large").read_bytes() == payload
        assert (catalog / "files/large").read_text().split()[0] == s
    with mounted(1) as proc:
        receipt = catalog / "files/large"
        with (mount / "large").open("rb") as f:
            f.seek(12345)
            assert f.read(400000) == payload[12345:412345]
            time.sleep(2.2)
            assert receipt.read_text().split()[0] == s
        wait_for(lambda: receipt.read_text().split()[0] == h and not (catalog / "moving").exists(), proc)
        assert (mount / "large").read_bytes() == payload
        assert sorted(i.name for i in flash.iterdir()) == [".kura-id"]
        print("migration + open guard OK", flush=True)
    run("get", catalog, "large", base / "result")
    assert (base / "result").read_bytes() == payload
    assert run("list", catalog).endswith("\tlarge")
    print("remount + verified export OK")


def members(proc):
    # Account for all local kura workers in this mount, not unrelated processes.
    pids = {proc.pid}
    for task in Path(f"/proc/{proc.pid}/task").iterdir():
        pids.update(map(int, (task / "children").read_text().split()))
    return pids


def sample_usage(proc):
    def read_group():
        ticks = 0
        rss = {}
        for pid in members(proc):
            fields = Path(f"/proc/{pid}/stat").read_text().split()
            ticks += int(fields[13]) + int(fields[14])
            rss[pid] = int(fields[23]) * os.sysconf("SC_PAGE_SIZE") // 1024
        return ticks, rss

    before, start = read_group()
    t = time.monotonic()
    time.sleep(5)
    after, end = read_group()
    assert set(end) == set(start)
    cpu = 100 * (after - before) / os.sysconf("SC_CLK_TCK") / (time.monotonic() - t)
    print("idle 5s RSS KiB", end, "total", sum(end.values()), "one-core CPU %", round(cpu, 3))


def full_write_cost():
    import statistics

    def write_bytes(proc):
        total = 0
        for pid in members(proc):
            lines = Path(f"/proc/{pid}/io").read_text().splitlines()
            total += int(dict(s.split(": ") for s in lines)["write_bytes"])
        return total

    data = os.urandom(32 * 1024 * 1024 + 17)
    rates, writes = [], []
    with mounted(0) as proc:
        for i in range(3):
            path = mount / f"full-{i}"
            before = write_bytes(proc)
            t = time.monotonic()
            with path.open("wb", buffering=0) as f:
                assert f.write(data) == len(data)
                os.fsync(f.fileno())
            rates.append(round(len(data) / 1e6 / (time.monotonic() - t), 2))
            writes.append(round((write_bytes(proc) - before) / 1e6, 2))
            assert path.read_bytes() == data
    for i in range(3):
        dest = base / f"export-{i}"
        run("get", catalog, f"full-{i}", dest)
        assert dest.read_bytes() == data
        dest.unlink()
    print("full FUSE write MB/s", rates, "median", statistics.median(rates),
          "mount + workers /proc write_bytes MB", writes)


def random_write_cost():
    import statistics
    source = base / "media"
    data = bytearray(os.urandom(32 * 1024 * 1024))
    source.write_bytes(data)
    run("put", catalog, "90", source)
    times, writes, reads = [], [], []
    with mounted(0) as proc:
        def traffic():
            counts = dict(line.split(": ") for line in Path(f"/proc/{proc.pid}/io").read_text().splitlines())
            return int(counts["wchar"]), int(counts["rchar"])

        for i in range(5):
            offset = 3 * 1024 * 1024 * (1+i) + 123
            patch = os.urandom(4096)
            data[offset:offset+len(patch)] = patch
            w0, r0 = traffic()
            t = time.monotonic()
            with (mount / "media").open("r+b", buffering=0) as f:
                f.seek(offset)
                f.write(patch)
                os.fsync(f.fileno())
            times.append(round((time.monotonic()-t)*1000,2))
            w, r = traffic()
            writes.append(w-w0)
            reads.append(r-r0)
            assert (mount / "media").read_bytes() == data
        print("32 MiB file, 4 KiB offset write and fsync ms", times, "median", statistics.median(times))
        print("mount process wchar/rchar median", statistics.median(writes),statistics.median(reads))
    run("get", catalog, "media", base / "export-media")
    assert (base / "export-media").read_bytes() == data


def edit_overlay():
    original = base / "overlay"
    data = bytearray(os.urandom(2 * 1024 * 1024))
    original.write_bytes(data)
    run("put", catalog, "90", original)
    with mounted(0):
        with (mount / "overlay").open("r+b", buffering=0) as f:
            def update(off, b):
                f.seek(off)
                assert f.write(b) == len(b)
                data.extend(bytes(max(0, off - len(data))))
                data[off:off+len(b)] = b

            def verify():
                f.seek(0)
                assert f.read() == data

            for pos in [65536, 312, 4096, 60000, 8862, 0, 60001, 1000000]:
                update(pos, os.urandom(5500))
            verify()
            cut = 1024 * 1024 + 300
            f.truncate(cut)
            del data[cut:]
            f.truncate(cut + 12000)
            data.extend(bytes(12000))
            update(cut + 54000, b"tail")
            verify()
            os.fsync(f.fileno())
            verify()
            # Trigger the bounded extent fallback and edit the resulting version.
            for i in range(1026):
                update(i * 100, b"x")
            verify()
            os.fsync(f.fileno())
            verify()
            f.truncate(12345)
            del data[12345:]
            os.fsync(f.fileno())
            verify()
    run("get", catalog, "overlay", base / "verified-overlay")
    assert (base / "verified-overlay").read_bytes() == data
    print("overlaps, shrink/grow, holes, multi-sync and fragmented fallback OK")


def stress():
    import concurrent.futures
    import random
    import statistics

    rng = random.Random(20270101)
    oracle = bytearray()
    with mounted(0) as proc:
        path = mount / "edits"
        path.write_bytes(b"")
        # Re-open repeatedly so sparse writes, readback and truncation span
        # many independently published versions.
        for i in range(48):
            with path.open("r+b", buffering=0) as f:
                if i % 5 == 3:
                    n = rng.randrange(0, 160000)
                    f.truncate(n)
                    del oracle[n:]
                    oracle.extend(bytes(n - len(oracle)))
                else:
                    off = rng.randrange(0, 160000)
                    patch = rng.randbytes(rng.randrange(1, 4096))
                    f.seek(off)
                    assert f.write(patch) == len(patch)
                    oracle.extend(bytes(max(0, off - len(oracle))))
                    oracle[off:off+len(patch)] = patch
                os.fsync(f.fileno())
                f.seek(0)
                assert f.read() == oracle, i
            assert path.read_bytes() == oracle, i
        print("48 random rewrites, holes and truncations OK")
        folder = mount / "concurrent"
        folder.mkdir()

        def one(i):
            data = i.to_bytes(4, "little") * 1024
            p = folder / str(i)
            t = time.monotonic()
            with p.open("xb") as f:
                f.write(data)
                f.flush()
                os.fsync(f.fileno())
            elapsed = 1000 * (time.monotonic() - t)
            assert p.read_bytes() == data
            return elapsed

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as workers:
            lat = sorted(workers.map(one, range(128)))
        assert {x.name for x in folder.iterdir()} == {str(i) for i in range(128)}
        print("4 clients, 128 x 4KiB create+fsync+close ms p50/p95/p99",
              [round(v, 2) for v in [statistics.median(lat), lat[121], lat[126]]])
        for item in list(folder.iterdir()):
            item.unlink()
        folder.rmdir()
        # Two handles must see each other's writes, including after one closes.
        with path.open("r+b", buffering=0) as a, path.open("r+b", buffering=0) as b:
            a.write(b"ABC")
            assert b.read(3) == b"ABC"
            b.write(b"DEF")
            os.fsync(b.fileno())
            assert a.read(3) == b"DEF"
        oracle[:6] = b"ABCDEF"
        assert path.read_bytes() == oracle
        sample_usage(proc)
    with mounted(0):
        assert (mount / "edits").read_bytes() == oracle
        (mount / "edits").unlink()
    print("shared handles, remount OK")


def stale_index():
    receipt = catalog / "files" / "indexed"
    data = bytearray(os.urandom(2 * 1024 * 1024 + 79))
    with mounted(0):
        path = mount / "indexed"
        path.write_bytes(data)
        with path.open("r+b", buffering=0) as f:
            f.seek(1300)
            f.write(b"first")
            data[1300:1305] = b"first"
            os.fsync(f.fileno())
        before = receipt.read_bytes()
        node, _, digest, key = before.decode().split()
        assert digest.startswith("b3:")
        # Earlier I/O tests update the learned rates. Locate the exact
        # committed version even if placement moved to the other volume.
        volumes = [base / "flash", base / "disk"]
        selected, = [v for v in volumes if (v / ".kura-id").read_text().strip() == node]
        physical = selected / key
        assert [v / key for v in volumes if (v / key).exists()] == [physical]
        assert physical.read_bytes() == data
        # Same length, same mtime, different block from the next write.
        st = physical.stat()
        time.sleep(.02)
        with physical.open("r+b") as raw:
            raw.seek(-2, 2)
            raw.write(bytes([data[-2] ^ 1]))
        os.utime(physical, ns=(st.st_atime_ns, st.st_mtime_ns))
        try:
            with path.open("r+b", buffering=0) as f:
                f.write(b"unexpected")
                os.fsync(f.fileno())
                raise AssertionError("edited a corrupt version from the index")
        except OSError:
            pass
        assert receipt.read_bytes() == before
        assert physical.exists() and physical.read_bytes()[:10] == data[:10]
        physical.write_bytes(data)
    run("get", catalog, "indexed", base / "verified-indexed")
    assert (base / "verified-indexed").read_bytes() == data
    print("same-size corruption invalidates the edit index OK")


def reconnect():
    nodes = catalog / "nodes"
    previous = nodes.read_text()
    volume = base / "reconnect-volume"
    vol = run("init", volume)
    for label in ["server", "client", "foreign"]:
        run("identity", base / label)

    def start(address, who):
        proc = subprocess.Popen([kura, "listen", volume, address, base / who,
                                 base / "client/cert.der"], stdout=subprocess.PIPE, text=True)
        hello = proc.stdout.readline().split()
        assert len(hello) == 3 and hello[0] == "LISTEN" and hello[2] == vol, hello
        return proc, hello[1]

    def stop(proc):
        proc.terminate()
        proc.wait(timeout=10)

    server, addr = start("127.0.0.1:0", "server")
    try:
        nodes.write_text(f"{vol} ssd 100 0 3 tls://{addr} {base}/client {base}/server/cert.der\n")
        payload = os.urandom(2 << 20)
        with mounted(0):
            path = mount / "resume"
            path.write_bytes(payload)
            with path.open("rb", buffering=0) as reader:
                assert reader.read(4096) == payload[:4096]
                stop(server)
                server, _ = start(addr, "foreign")
                reader.seek(524288)
                try:
                    reader.read(4096)
                    raise AssertionError("accepted a replacement certificate")
                except OSError:
                    pass
                stop(server)
                server, _ = start(addr, "server")
                reader.seek(524288)
                assert reader.read(4096) == payload[524288:528384]
            assert path.read_bytes() == payload
            try:
                with (mount / "too-large").open("wb", buffering=0) as f:
                    f.write(payload)
                    os.fsync(f.fileno())
                    raise AssertionError("reconnection reset the write budget")
            except OSError:
                pass
            assert not (catalog / "files/too-large").exists()
            assert path.read_bytes() == payload
        run("get", catalog, "resume", base / "verified-resume")
        assert (base / "verified-resume").read_bytes() == payload
        print("TLS restart, certificate rejection and retained budget OK")
    finally:
        stop(server)
        nodes.write_text(previous)


def interleaved_ranges():
    """Exercise real loopback TLS with queued reads and a sparse local edit."""
    from contextlib import ExitStack
    nodes = catalog / "nodes"
    original = nodes.read_text()
    root = base / "read-server"
    volume = run("init", root)
    client = base / "reader-id"
    server = base / "source-id"
    run("identity", client)
    run("identity", server)
    peer = base / "reader-peer.der"
    cert = (server / "cert.der").read_bytes()
    peer.write_bytes(cert)
    stored = [bytearray(os.urandom((2 << 20) + i * 37)) for i in range(9)]
    paths = [base / f"voice-{n}" for n in range(len(stored))]
    for path, body in zip(paths, stored):
        path.write_bytes(body)
    nodes.write_text(f"{volume} hdd 60MB/s 0 - - - {root}\n")
    run("put", "--blake3", catalog, "90MB/s", *paths)
    paths = [mount / p.name for p in paths]

    def listen(addr):
        proc = subprocess.Popen([kura, "listen", root, addr, server, client / "cert.der"],
                                stdout=subprocess.PIPE, text=True)
        hello = proc.stdout.readline().split()
        assert len(hello) == 3 and hello[0] == "LISTEN" and hello[2] == volume
        return proc, hello[1]

    def connections():
        # One accept loop and one thread per authenticated session.
        return len(list(Path(f"/proc/{listener.pid}/task").iterdir())) - 1

    def cycle(streams, begin, end, step):
        for at in range(begin, end, step):
            for i, f in enumerate(streams):
                chunk = min(step, end-at)
                assert os.pread(f.fileno(), chunk, at) == stored[i][at:at+chunk]

    listener, addr = listen("127.0.0.1:0")
    try:
        nodes.write_text(f"{volume} hdd 60MB/s 0 - tls://{addr} {client} {peer}\n")
        with mounted(0) as proc:
            assert paths[0].read_bytes() == stored[0]
            assert connections() == 1
            with ExitStack() as stack:
                streams = [stack.enter_context(p.open("r+b", buffering=0)) for p in paths[:8]]
                cycle(streams, 0, 192 << 10, 24 << 10)
                wait_for(lambda: connections() == 2, proc)
                # Consume a different stream first. All eight pending
                # replies have the same size but contain different bytes.
                for i in reversed(range(8)):
                    start = 192 << 10
                    assert os.pread(streams[i].fileno(), 65536, start) == stored[i][start:start+65536]
                cycle(streams, 256 << 10, 711123, 8191)
                f = streams[0]
                edit = os.urandom(9131)
                at = 714234
                assert os.pwrite(f.fileno(), edit, at) == len(edit)
                stored[0][at:at+len(edit)] = edit
                cycle(streams, 711123, 848292, 17123)
                end = 851029
                f.truncate(end)
                f.truncate(end+131072)
                stored[0] = stored[0][:end] + bytearray(131072)
                cycle([f], 848292, len(stored[0]), 8193)
                os.fsync(f.fileno())
                assert os.pread(f.fileno(), len(stored[0]), 0) == stored[0]
                # A ninth version evicts a slot without invalidating other files.
                assert paths[8].read_bytes() == stored[8]
                cycle(streams, 0, 64000, 13999)
            wait_for(lambda: connections() == 1, proc)
        with mounted(0) as proc, ExitStack() as stack:
            handles = [stack.enter_context(p.open("rb", buffering=0)) for p in paths[:3]]
            cycle(handles, 0, 192 << 10, 24 << 10)
            wait_for(lambda: connections() == 2, proc)
            listener.terminate()
            listener.wait(timeout=10)
            listener, _ = listen(addr)
            cycle(handles, 192 << 10, len(stored[0]), 24 << 10)
            wait_for(lambda: connections() >= 1, proc)
        with mounted(0), ExitStack() as stack:
            # An established stream remains usable if the optional second
            # connection cannot open. Do not fall back to an untrusted peer.
            peer.unlink()
            try:
                streams = [stack.enter_context(p.open("rb", buffering=0)) for p in paths[:3]]
                cycle(streams, 0, len(stored[0]), 24 << 10)
                assert connections() == 1
            finally:
                peer.write_bytes(cert)
        for i, path in enumerate(paths):
            dest = base / ("verified-" + path.name)
            run("get", catalog, path.name, dest)
            assert dest.read_bytes() == stored[i]
        print("interleaved ranges, seek, overlay, reconnect and one-link fallback OK")
    finally:
        listener.terminate()
        listener.wait(timeout=10)
        nodes.write_text(original)


def isolation():
    flash = base / "flash"
    (catalog / "nodes").write_text((catalog / "nodes").read_text().splitlines()[0] + "\n")
    source = base / "source"
    source.write_bytes(b"original")
    other = base / "other"
    other.write_bytes(b"healthy")
    run("put", catalog, "90", source, other)
    errors = []
    with mounted(0):
        (mount / "source").rename(mount / "renamed")
        (flash / "source").write_bytes(b"x")
        try:
            (mount / "renamed").read_bytes()
            errors.append("short file returned success")
        except OSError:
            pass
        try:
            assert (mount / "other").read_bytes() == b"healthy"
        except OSError as e:
            errors.append(f"unrelated read failed: {e}")
        try:
            with (mount / "renamed").open("r+b", buffering=0) as f:
                f.write(b"Y")
            errors.append("edit accepted a damaged base")
        except OSError:
            pass
        try:
            assert (mount / "other").read_bytes() == b"healthy"
        except OSError as e:
            errors.append(f"second unrelated read failed: {e}")
        (flash / "source").write_bytes(b"original")
    source.write_bytes(b"replacement")
    try:
        run("put", catalog, "90", source)
        run("get", catalog, "source", base / "new")
        assert (base / "new").read_bytes() == b"replacement"
    except subprocess.CalledProcessError:
        errors.append("original name cannot be reused after rename")
    run("get", catalog, "renamed", base / "old")
    assert (base / "old").read_bytes() == b"original"
    assert not errors, errors
    print("isolation and name reuse OK")


try:
    exercise()
    full_write_cost()
    random_write_cost()
    edit_overlay()
    stress()
    stale_index()
    reconnect()
    interleaved_ranges()
    isolation()
finally:
    if not mount.is_mount():
        shutil.rmtree(base)
    else:
        print(f"volume still mounted at {mount}", file=sys.stderr)
