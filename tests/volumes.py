"""Online membership, capacity balancing and failure injection on isolated Linux FUSE mounts."""
import argparse
from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import subprocess as sp
import tempfile
import time

import disaster as d


def until(test, timeout=20):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if test():
            return
        time.sleep(.05)
    raise TimeoutError("layout did not converge")


def control(pool, *args, ok=True):
    return d.run("volume", pool, *args, ok=ok)


def layout(pool, ids):
    owners = [p.read_text().split()[0] for p in (pool / "files").rglob("*") if p.is_file()]
    return [owners.count(i) for i in ids]


def seed(root, paths, count=12, kind="ssd"):
    pool = root / "pool"
    pool.mkdir()
    ids = [d.run("init", p).strip() for p in paths]
    rows = [f"{vid} {kind} 120MB/s 0 - - - {p}" for vid, p in zip(ids, paths)]
    (pool / "nodes").write_text(rows[0] + "\n")
    files = []
    for i in range(count):
        file = root / f"file{i}"
        file.write_bytes(os.urandom(1 << 20))
        files.append(file)
    d.run("put", "--blake3", pool, "110MB/s", *files)
    (pool / "nodes").write_text("\n".join(rows[:2]) + "\n")
    d.run("protect", pool)
    return pool, ids, rows, files


def expand(root, paths):
    pool, ids, rows, files = seed(root, paths)
    mnt = root / "mnt"
    with d.mounted(pool, mnt, "--interval-secs=30", "--cow=auto") as proc:
        before = (pool / "nodes").read_bytes()
        control(pool, "add", *rows[0].split(), ok=False)
        control(pool, "add", *rows[2].replace(ids[2], "42", 1).split(), ok=False)
        (paths[2] / "foreign").write_bytes(b"untouched")
        control(pool, "add", *rows[2].split(), ok=False)
        assert (paths[2] / "foreign").read_bytes() == b"untouched"
        (paths[2] / "foreign").unlink()
        assert before == (pool / "nodes").read_bytes()
        control(pool, "remove", ids[0], ok=False)
        with (mnt / files[0].name).open("rb", buffering=0) as held:
            control(pool, "add", *rows[2].split())
            assert (paths[2] / ".kura-catalog").is_file()
            assert held.read() == files[0].read_bytes()
            until(lambda: layout(pool, ids) == [4, 4, 4] and not (pool / "moving").exists())
            assert (pool / "files/file0").read_text().split()[0] == ids[0]
            print("online capacity 2 -> 3, 12/0/0 -> 4/4/4, open file pinned")
            control(pool, "drain", ids[0])
            control(pool, "remove", ids[0], ok=False)
            (mnt / "temp").write_bytes(b"still live")
            assert (pool / "files/temp").read_text().split()[0] != ids[0]
            (mnt / "temp").unlink()
            until(lambda: layout(pool, ids)[0] == 1)
            assert "state=draining" in control(pool, "status")
            control(pool, "cancel", ids[0])
            assert ":drain" not in (pool / "nodes").read_text()
            control(pool, "drain", ids[0])
        until(lambda: layout(pool, ids)[0] == 0 and not (pool / "moving").exists())
        (paths[0] / "orphan").write_bytes(b"unreferenced")
        control(pool, "remove", ids[0], ok=False)
        assert (paths[0] / "orphan").read_bytes() == b"unreferenced"
        (paths[0] / "orphan").unlink()
        control(pool, "remove", ids[0])
        until(lambda: layout(pool, ids) == [0, 6, 6] and not (pool / "moving").exists())
        assert not d.payloads(paths[0]) and ids[0] not in (pool / "nodes").read_text()
        assert proc.poll() is None and mnt.is_mount()
        assert all((mnt / f.name).read_bytes() == f.read_bytes() for f in files)
        assert sum(len(d.payloads(p)) for p in paths) == len(files)
        print("cancel, resume drain, refuse orphan, remove -> 0/6/6, single copies, same mount OK")
    restored = root / "restored"
    d.run("restore", restored, "--local", *paths[1:])
    assert ids[0] not in (restored / ".catalog-members").read_text()
    assert len(d.run("audit", restored).splitlines()) == len(files)
    assert (paths[1] / ".kura-catalog").read_bytes() == (paths[2] / ".kura-catalog").read_bytes()
    control(pool, "status", ok=False)


def restart(root):
    paths = [root / f"v{i}" for i in range(2)]
    pool, ids, rows, files = seed(root, paths, count=2)
    mnt = root / "mnt"
    backup = root / "original"
    backup.write_bytes((pool / "nodes").read_bytes())
    # A pending receipt must prevent retirement even after all published
    # records moved. Do not let the mover silently resolve this decision.
    pending = pool / "pending/file0"
    (pool / "files/file0").rename(pending)
    with d.mounted(pool, mnt):
        control(pool, "drain", ids[0])
        control(pool, "drain", ids[1], ok=False)
        until(lambda: layout(pool, ids) == [0, 1])
        control(pool, "remove", ids[0], ok=False)
        assert "pending=1" in control(pool, "status")
    restored = root / "restored"
    d.run("restore", restored, backup)
    assert "ssd:drain" in (restored / "nodes").read_text()
    put = root / "later"
    put.write_bytes(b"new")
    d.run("put", restored, "90MB/s", put)
    assert (restored / "files/later").read_text().split()[0] == ids[1]
    d.run("recover", restored, "file0")
    with d.mounted(restored, mnt):
        until(lambda: layout(restored, ids) == [0, 3] and not (restored / "moving").exists())
        control(restored, "remove", ids[0])
        assert (mnt / "file0").read_bytes() == files[0].read_bytes()
        control(restored, "drain", ids[1], ok=False)
    assert len(d.run("audit", restored).splitlines()) == 3
    print("drain survives catalog restore, pending and last member protected, offline CLI respects drain OK")


@contextmanager
def listen(root, volume, addr):
    p = sp.Popen([d.kura, "listen", volume, addr, root / "server", root / "client/cert.der"],
                 stdout=sp.PIPE, stderr=sp.DEVNULL, text=True)
    try:
        yield p, p.stdout.readline().split()[1]
    finally:
        if p.poll() is None:
            p.terminate()
            p.wait(timeout=10)


def network(root):
    paths = [root / f"v{i}" for i in range(3)]
    pool, ids, rows, files = seed(root, paths, count=6)
    mnt = root / "mnt"
    for label in ("client", "server"):
        d.run("identity", root / label)
    with ExitStack() as stack:
        server, addr = stack.enter_context(listen(root, paths[2], "127.0.0.1:0"))
        stack.enter_context(d.mounted(pool, mnt, "--interval-secs=30"))
        control(pool, "add", ids[2], "ssd", "100MB/s", "0", "-", "tls://" + addr,
                root / "client", root / "server/cert.der")
        until(lambda: layout(pool, ids)==[2, 2, 2] and not (pool / "moving").exists())
        victim = next(f for f in files if (pool / "files" / f.name).read_text().split()[0] == ids[2])
        server.terminate()
        server.wait(timeout=10)
        control(pool, "drain", ids[2])
        control(pool, "remove", ids[2], ok=False)
        control(pool, "rejoin", ids[2], ok=False)
        d.fails((mnt / victim.name).read_bytes)
        (mnt / "live").write_bytes(b"degraded")
        assert (mnt / "live").read_bytes() == b"degraded"
        stack.enter_context(listen(root, paths[2], addr))
        control(pool, "rejoin", ids[2])
        until(lambda: layout(pool, ids)[2] == 0 and not (pool / "moving").exists())
        control(pool, "remove", ids[2])
        assert all((mnt / f.name).read_bytes() == f.read_bytes() for f in files)
    assert len(d.run("audit", pool).splitlines()) == 7
    print("live TLS addition, disconnect, degraded write, authenticated rejoin and drain OK")


# Simulate disappearance of the source exactly after the receipt switch.
# The fake SSH transport is used only by this temporary mount.
CUT = r"""#!/usr/bin/env python3
from pathlib import Path
import subprocess, sys
root = Path(__file__).parent
if (root / 'down').exists():
    sys.exit(1)
with subprocess.Popen(sys.argv[-4:], stdin=subprocess.PIPE) as proc:
    src = sys.stdin.buffer
    while command := src.readline():
        op = command.split()[0]
        if op == b'SNAPSHOT' and (root / 'reject').exists():
            (root / 'refused').touch()
            break
        if op == b'RETIRE' and not (root / 'cut').exists():
            (root / 'down').touch()
            (root / 'cut').touch()
            break
        proc.stdin.write(command)
        proc.stdin.flush()
        if op in (b'SNAPSHOT', b'APPEND'):
            buf = src.read(int(command.split()[3]))
            proc.stdin.write(buf)
            proc.stdin.flush()
    proc.stdin.close()
    proc.wait(timeout=10)
"""


def rollback(root):
    from unittest.mock import patch
    paths = [root / f"v{i}" for i in range(3)]
    pool, ids, _, _ = seed(root, paths, count=1)
    original = (pool / "nodes").read_bytes()
    proxy = root / "ssh"
    proxy.write_text(CUT)
    proxy.chmod(0o700)
    (root / "reject").touch()
    mnt = root / "mnt"
    with patch.dict(os.environ, PATH=f"{root}:{os.environ['PATH']}"), d.mounted(pool, mnt):
        control(pool, "add", ids[2], "ssd", "100MB/s", "0", "-", "mock", d.kura, paths[2], ok=False)
        assert (root / "refused").exists() and (pool / "nodes").read_bytes() == original
        (mnt / "after").write_bytes(b"old routes work")
        assert not d.payloads(paths[2])
    rebuilt = root / "rebuilt"
    d.run("restore", rebuilt, "--local", *paths[:2])
    assert ids[2] not in (rebuilt / ".catalog-members").read_text()
    assert len(d.run("audit", rebuilt).splitlines()) == 2
    print("new replica rejected snapshot, original membership restored and writes verified")


def limited(root):
    paths = [root / f"v{i}" for i in range(3)]
    pool = root / "pool"
    pool.mkdir()
    ids = [d.run("init", path).strip() for path in paths]
    rows = [f"{vid} ssd 120MB/s 0 - - - {path}" for vid, path in zip(ids, paths)]
    (pool / "nodes").write_text(rows[0] + "\n" + rows[1].replace(" 0 - - - ", " 0 1 - - ") + "\n")
    d.run("protect", pool)
    data = bytearray(os.urandom(2 << 20))
    mnt = root / "mnt"
    with d.mounted(pool, mnt, "--cow=auto"):
        (mnt / "file").write_bytes(data)
        with (mnt / "file").open("r+b", buffering=0) as f:
            f.seek(8)
            f.write(b"change")
            os.fsync(f.fileno())
        data[8:14] = b"change"
        control(pool, "drain", ids[0])
        until(lambda: "drain waiting" in control(pool, "status"))
        control(pool, "remove", ids[0], ok=False)
        assert (mnt / "file").read_bytes() == data
        control(pool, "add", *rows[2].split())
        until(lambda: layout(pool, ids) == [0, 0, 1] and not (pool / "moving").exists())
        control(pool, "remove", ids[0])
        assert (mnt / "file").read_bytes() == data
        assert (paths[2] / (pool / "files/file").read_text().split()[3]).is_file()
    assert len(d.run("audit", pool).splitlines()) == 1
    print("insufficient budget, add during drain, edited file verified on new member")


def concurrent(root):
    paths = [root / f"v{i}" for i in range(3)]
    pool, ids, rows, files = seed(root, paths, count=72)
    mnt = root / "mnt"
    with d.mounted(pool, mnt, "--interval-secs=2"):
        control(pool, "add", *rows[2].split())
        until(lambda: layout(pool,ids)[2] > 0)
        for i in range(24):
            name = mnt / f"sidecar-{i}"
            with name.open("wb", buffering=0) as f:
                f.write(bytes([i])*4096)
                os.fsync(f.fileno())
            assert name.read_bytes() == bytes([i])*4096
        until(lambda: min(layout(pool,ids))>=20 and not (pool / "moving").exists(), timeout=45)
        for source in files:
            assert (mnt / source.name).read_bytes()==source.read_bytes()
        for i in range(24):
            assert (mnt / f"sidecar-{i}").read_bytes()==bytes([i])*4096
    assert sum(len(d.payloads(p)) for p in paths)==96
    assert len(d.run("audit",pool).splitlines())==96
    print("multiple move batches and 24 foreground fsync writes, all 96 single copies verified")


def interrupted(root):
    from unittest.mock import patch
    paths = [root / f"v{i}" for i in range(2)]
    pool, ids, rows, files = seed(root, paths, count=1)
    mnt = root / "mnt"
    proxy = root / "ssh"
    proxy.write_text(CUT)
    proxy.chmod(0o700)
    config = pool / "nodes"
    config.write_text(config.read_text().replace(f" - - {paths[0]}", f" mock {d.kura} {paths[0]}"))
    with patch.dict(os.environ, PATH=f"{root}:{os.environ['PATH']}"), d.mounted(pool, mnt):
        control(pool, "drain", ids[0])
        until(lambda: (root / "cut").exists())
        assert (pool / "moving").exists() and layout(pool,ids)==[0,1]
        assert sum(len(d.payloads(p)) for p in paths)==2
        assert (mnt / "file0").read_bytes()==files[0].read_bytes()
        control(pool, "remove", ids[0], ok=False)
        (mnt / "during").write_bytes(b"available")
        (root / "down").unlink()
        control(pool, "rejoin", ids[0])
        assert not (pool / "moving").exists() and not d.payloads(paths[0])
        control(pool, "remove", ids[0])
        assert (mnt / "during").read_bytes()==b"available"
    assert len(d.run("audit", pool).splitlines()) == 2
    print("lost source before RETIRE; journal blocked removal, rejoin verified survivor and cleaned old key")


def mixed(root):
    paths=[root / f"v{i}" for i in range(3)]
    pool, ids, rows, files=seed(root,paths,count=3,kind="hdd")
    mnt=root / "mnt"
    with d.mounted(pool,mnt,"--balance-percent=0"):
        control(pool, "add", *rows[2].replace("hdd","ssd").split())
        (mnt / "small").write_bytes(b"new")
        assert (pool / "files/small").read_text().split()[0]==ids[2]
        assert layout(pool, ids)==[3,0,1]
        control(pool,"balance")
        until(lambda:layout(pool,ids)==[0,0,4])
        for name in files:
            assert (mnt / name.name).read_bytes()==name.read_bytes()
        control(pool, "drain", ids[2])
        until(lambda:layout(pool,ids)[2]==0 and not (pool/"moving").exists())
        control(pool,"remove",ids[2])
        assert (mnt/"small").read_bytes()==b"new"
    assert len(d.run("audit",pool).splitlines())==4
    print("HDD -> SSD small files, manual balance with timer off, SSD evacuation to HDD OK")


def block_test(root, paths, fail):
    pool, ids, rows, files = seed(root, paths)
    mnt = root / "mnt"
    with d.mounted(pool, mnt, "--interval-secs=60"):
        control(pool, "add", *rows[2].split())
        until(lambda: layout(pool, ids)[2] > 0)
        owner = next(f for f in files if (pool / "files" / f.name).read_text().split()[0] == ids[2])
        key = (pool / "files" / owner.name).read_text().split()[3]
        with (paths[2] / key).open("rb") as f:
            os.fsync(f.fileno())
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        fail()
        d.fails((mnt / owner.name).read_bytes)
        (mnt / "live").write_bytes(b"survivor")
        assert (mnt / "live").read_bytes() == b"survivor"
        control(pool, "drain", ids[2])
        control(pool, "remove", ids[2], ok=False)
        for f in files:
            if (pool / "files" / f.name).read_text().split()[0] != ids[2]:
                assert (mnt / f.name).read_bytes() == f.read_bytes()
    dest = root / "restored"
    d.run("restore", dest, "--local", *paths[:2])
    rows = d.run("audit", dest, ok=False).splitlines()
    assert len(rows)==13
    assert sum(row.startswith("offline\t") for row in rows)==layout(dest, ids)[2]
    assert not any(row.startswith("unverified") for row in rows)
    print("dm-error on newly added ext4 volume during balance, remaining receipts verified",layout(dest,ids))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("kura", type=Path)
    parser.add_argument("--disposable-vm", action="store_true")
    args = parser.parse_args()
    d.kura = args.kura.resolve(strict=True)
    for test in (expand, restart, network, mixed, interrupted, rollback, limited, concurrent):
        with tempfile.TemporaryDirectory(prefix="kura-volume-") as t:
            root = Path(t)
            if test is expand:
                test(root,[root / f"v{i}" for i in range(3)])
            else:
                test(root)
    if args.disposable_vm:
        import block_fault as bf
        if not __debug__ or os.getuid()==0:
            raise SystemExit("disposable Linux VM and an unprivileged user required")
        sp.run(["systemd-detect-virt", "--vm", "--quiet"], check=True)
        if sp.check_output(["findmnt", "-nro", "FSTYPE", "-T", "/tmp"]).strip()!=b"tmpfs":
            raise SystemExit("tmpfs /tmp required")
        for test in (expand,block_test):
            with tempfile.TemporaryDirectory(dir="/tmp") as t, ExitStack() as stack:
                devices=[stack.enter_context(bf.device(Path(t))) for _ in range(3)]
                paths=[p for p,_ in devices]
                if test is expand:
                    test(Path(t), paths)
                else:
                    test(Path(t),paths,devices[2][1])
