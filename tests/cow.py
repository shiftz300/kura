"""Run ./tests/cow.py KURA for protocol tests, --mount for Linux FUSE,
or --disposable-vm for isolated block tests with the block_fault.py prerequisites.
"""
import argparse
from contextlib import ExitStack
import hashlib
import os
from pathlib import Path
from statistics import median
import subprocess as sp
import tempfile
import time

import disaster as d


def protocol(root):
    pool, volumes, ids = d.prepare(root)
    method = d.run("cow", pool).splitlines()[1].split()[1]
    d.run("protect",pool)
    clone = d.run("clone",pool,"movie","duplicate")
    assert ("via reflink" if method=="reflink" else "via link") in clone
    d.run("clone",pool,"movie","duplicate",ok=False)
    d.run("clone",pool,"movie","../escape",ok=False)
    d.run("restore",root/"restore",pool/"nodes")
    d.run("get",root/"restore","duplicate",root/"dup")
    assert (root/"dup").read_bytes()==(root/"movie").read_bytes()
    key = "kura-0000000000000001"
    payload = bytearray((root / "movie").read_bytes())
    digest = (pool / "files/movie").read_text().split()[2]
    n = len(payload)
    for commit in (False, True):
        proc = sp.Popen([d.kura, "serve-shared", volumes[1], ids[1]],
                        stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.DEVNULL)
        with proc:
            assert proc.stdout.readline().startswith(b"KURA5 ")
            proc.stdin.write(f"BCOW 4 {n} {n} {n} 1 0 {digest} {key} movie\n".encode())
            proc.stdin.flush()
            assert proc.stdout.readline() == b"READY\n"
            buf = (13).to_bytes(8, "big") + (17).to_bytes(8, "big") + b"edit"
            proc.stdin.write(buf)
            proc.stdin.flush()
            assert proc.stdout.readline().strip() == hashlib.sha256(buf).hexdigest().encode()
            if commit:
                proc.stdin.write(b"COMMIT\n")
                proc.stdin.flush()
                done = proc.stdout.readline().decode().split()
                assert done[0] == "DONE" and done[3] == method, done
                new_hash = done[2]
            proc.stdin.close()
            proc.wait(timeout=10)
        assert (volumes[1] / key).exists() == commit
        assert (volumes[1] / "movie").read_bytes() == payload
        assert not any(p.name.startswith(".kura-") and p.name not in (".kura-id", ".kura-catalog") for p in volumes[1].iterdir())
    payload[13:17] = b"edit"
    (pool / "files/test").write_text(f"{ids[1]} {n} {new_hash} {key}\n")
    d.run("get", pool, "test", root / "out")
    assert (root / "out").read_bytes() == payload
    if method == "overlay":
        path = volumes[1] / key
        assert (path / "base").samefile(volumes[1] / "movie")
        manifest = (path / "map").read_bytes()
        (path / "map").write_bytes(manifest[:-1])
        d.run("get", pool, "test", root / "bad", ok=False)
        assert not (root / "bad").exists()
        (path / "map").write_bytes(manifest)
        with (path / "p0").open("r+b") as f:
            f.seek(13)
            f.write(b"oops")
        d.run("audit", pool, ok=False)
        d.run("get", pool, "test", root / "bad", ok=False)
    print(method, "abort, verified export and original isolation OK")


# Drop the worker's successful final clone response and leave the
# coordinator to recover solely from the pending receipt on the other disk.
PROXY = r"""#!/usr/bin/env python3
import subprocess as sp,sys
src, dst = sys.stdin.buffer, sys.stdout.buffer
with sp.Popen(sys.argv[-4:],stdin=sp.PIPE,stdout=sp.PIPE) as child:
    dst.write(child.stdout.readline())
    dst.flush()
    while request := src.readline():
        child.stdin.write(request)
        child.stdin.flush()
        if request.startswith((b'SNAPSHOT ',b'APPEND ')):
            dst.write(child.stdout.readline())
            dst.flush()
            child.stdin.write(src.read(int(request.split()[3])))
            child.stdin.flush()
        response=child.stdout.readline()
        if request == b'COMMIT\n':
            assert response == b'DONE\n'
            break
        dst.write(response)
        dst.flush()
    child.stdin.close()
    child.wait(timeout=10)
"""


def lost_ack(root):
    pool, volumes, _ = d.prepare(root)
    config = pool / "nodes"
    original = config.read_text()
    d.run("protect", pool)
    proxy = root / "ssh"
    proxy.write_text(PROXY)
    proxy.chmod(0o700)
    config.write_text(original.replace(" - - " + str(volumes[1]), f" mock {d.kura} {volumes[1]}"))
    result = sp.run([d.kura, "clone", pool, "movie", "lost"], capture_output=True,
                    env=dict(os.environ, PATH=f"{root}:{os.environ['PATH']}"), timeout=30)
    assert result.returncode and b"Traceback" not in result.stderr, result.stderr
    assert (pool / "pending/lost").exists() and not (pool / "files/lost").exists()
    config.write_text(original)
    dest = root / "recovered"
    d.run("restore", dest, "--local", *volumes)
    d.run("clone", dest, "movie", "lost", ok=False)
    d.run("recover", dest, "lost")
    d.run("get", dest, "lost", root / "out")
    assert (root / "out").read_bytes() == (root / "movie").read_bytes()
    assert len(d.payloads(volumes[1])) == 2
    print("lost clone ACK, pending receipt recovery and no replay OK")


def remote(root):
    pool, volumes, ids = d.prepare(root)
    client, server = root / "client", root / "server"
    for path in (client, server):
        d.run("identity", path)
    listener = sp.Popen([d.kura, "listen", volumes[1], "127.0.0.1:0", server, client / "cert.der"],
                        stdout=sp.PIPE, text=True)
    try:
        addr = listener.stdout.readline().split()[1]
        config = pool / "nodes"
        rows = config.read_text().splitlines()
        rows[1] = f"{ids[1]} hdd 40MB/s 0 - tls://{addr} {client} {server}/cert.der"
        config.write_text("\n".join(rows) + "\n")
        d.run("cow", pool)
        d.run("protect", pool)
        d.run("clone", pool, "movie", "alternate")
        data = bytearray((root / "movie").read_bytes())
        mnt = root / "mnt"
        with d.mounted(pool, mnt, "--cow=auto"):
            with (mnt / "alternate").open("r+b", buffering=0) as f:
                f.seek(213)
                f.write(b"remote")
                os.fsync(f.fileno())
            assert (mnt / "movie").read_bytes() == data
            (mnt / "movie").unlink()
            data[213:219] = b"remote"
            assert (mnt / "alternate").read_bytes() == data
        with d.mounted(pool, mnt):
            with (mnt / "alternate").open("r+b", buffering=0) as f:
                f.write(b"flat")
                os.fsync(f.fileno())
            data[:4] = b"flat"
        key = (pool / "files/alternate").read_text().split()[3]
        assert (volumes[1] / key).read_bytes() == data
        d.run("audit", pool)
        print("TLS clone, independent edit, source unlink and default-mode flatten OK")
    finally:
        listener.terminate()
        listener.wait(timeout=10)


def io_bytes(proc):
    pid = proc.pid
    pids = {pid}
    for task in Path(f"/proc/{pid}/task").iterdir():
        pids.update(map(int, (task / "children").read_text().split()))
    return sum(int(dict(row.split(": ") for row in Path(f"/proc/{p}/io").read_text().splitlines())
                   ["write_bytes"]) for p in pids)


def mounted(root, vol, mode, auto=True):
    pool = root / "pool"
    pool.mkdir()
    mnt = root / "view"
    source = root / "file"
    data = bytearray(os.urandom(32 << 20))
    source.write_bytes(data)
    vid = d.run("init", vol).strip()
    nodes = pool / "nodes"
    nodes.write_text(f"{vid} ssd 200MB/s 0 - - - {vol}\n")
    method = d.run("cow", pool).strip().split()[1]
    if mode == "btrfs":
        assert method == "reflink"
    if mode == "ext4":
        assert method == "overlay"
    d.run("put", "--blake3", pool, "100MB/s", source)
    original = (vol / "file").stat().st_ino
    other = root / "other"
    second = d.run("init", other).strip()
    with nodes.open("a") as f:
        f.write(f"{second} hdd 30MB/s 0 - - - {other}\n")
    d.run("protect", pool)
    receipt = pool / "files/file"

    def current():
        return vol / receipt.read_text().split()[3]

    ms, writes = [], []
    opts = ["--cow=auto"] if auto else []
    with d.mounted(pool, mnt, *opts) as proc:
        path = mnt / "file"
        for i, offset in enumerate([0, 128, 262000, 8 << 20, len(data)-4096]):
            patch = os.urandom(4096)
            data[offset:offset + 4096] = patch
            before = io_bytes(proc)
            start = time.monotonic()
            with path.open("r+b", buffering=0) as f:
                f.seek(offset)
                assert f.write(patch) == len(patch)
                os.fsync(f.fileno())
            ms.append(round((time.monotonic() - start) * 1000, 3))
            writes.append(io_bytes(proc) - before)
            assert path.read_bytes() == data
            if auto and method == "overlay":
                assert (current() / "base").stat().st_ino == original
                assert len(list(current().glob("p*"))) == i+1
            else:
                assert current().is_file()
            assert d.payloads(vol) == {current().name}
    usage = d.run("wear", pool).splitlines()[0]
    if auto:
        field = {"reflink":"reflinks", "overlay":"overlays", "copy":"copies"}[method]
        assert f"{field}=5" in usage, usage
    print(mode, auto, method, "5 edits ms", ms, "median", median(ms), "write_bytes", writes, usage)
    rebuilt = root / "rebuilt"
    d.run("restore", rebuilt, nodes)
    d.run("audit", rebuilt)
    d.run("get", rebuilt, "file", root / "verified")
    assert (root / "verified").read_bytes() == data
    if not auto:
        return
    d.run("clone", rebuilt, "file", "branch")
    with d.mounted(rebuilt, mnt, "--cow=auto"):
        branch = mnt / "branch"
        assert branch.read_bytes() == data
        with branch.open("r+b", buffering=0) as f:
            f.seek(27)
            f.write(b"independent")
            os.fsync(f.fileno())
        changed = data.copy()
        changed[27:38] = b"independent"
        assert branch.read_bytes() == changed
        branch.unlink()
        receipt = rebuilt / "files/file"
        path = mnt / "file"
        assert path.read_bytes() == data
        if method == "overlay":
            for i in range(12):
                with path.open("r+b", buffering=0) as f:
                    f.seek(i)
                    f.write(b"Q")
                    data[i] = 81
                    os.fsync(f.fileno())
                assert current().is_file() == (i == 11)
            assert path.read_bytes() == data
            with path.open("r+b", buffering=0) as f:
                f.write(b"Z")
                data[0] = 90
            assert current().is_dir()
            os.truncate(path, len(data)-31)
            del data[-31:]
            assert current().is_file() and path.read_bytes() == data
            with path.open("r+b", buffering=0) as f:
                f.write(b"X")
                data[0] = 88
            assert current().is_dir()
    d.run("migrate", rebuilt, "--cold-secs=0", "--min-mib=0")
    assert not d.payloads(vol) and len(d.payloads(other)) == 1
    d.run("get", rebuilt, "file", root / "migrated")
    assert (root / "migrated").read_bytes() == data
    print(mode, "restore, re-open and verified single-file migration OK")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("kura", type=Path)
    parser.add_argument("--mount", action="store_true")
    parser.add_argument("--disposable-vm", action="store_true")
    args = parser.parse_args()
    d.kura = args.kura.resolve(strict=True)
    with tempfile.TemporaryDirectory() as t:
        protocol(Path(t))
    with tempfile.TemporaryDirectory() as t:
        lost_ack(Path(t))
    if args.mount or args.disposable_vm:
        with tempfile.TemporaryDirectory() as t:
            remote(Path(t))
    if args.mount:
        with tempfile.TemporaryDirectory() as t:
            mounted(Path(t), Path(t) / "vol", "local")
    if args.disposable_vm:
        import block_fault as bf
        if not __debug__ or os.getuid() == 0:
            raise SystemExit("requires a disposable VM and non-root user")
        sp.run(["systemd-detect-virt", "--vm", "--quiet"], check=True)
        if sp.check_output(["findmnt", "-nro", "FSTYPE", "-T", "/tmp"]).strip() != b"tmpfs":
            raise SystemExit("tmpfs /tmp required")
        for mode, auto in (("ext4", False), ("ext4", True), ("btrfs", True)):
            with tempfile.TemporaryDirectory(dir="/tmp") as t, ExitStack() as stack:
                vol, _ = stack.enter_context(bf.device(Path(t), mode))
                mounted(Path(t), vol, mode, auto)
        for failed in (0, 1):
            bf.exercise(failed, cow=True)
