"""Simulate loss of either volume and the coordinator, using disposable roots.
Run with --mount on Linux to also interrupt live authenticated FUSE sessions.
"""
import argparse
from contextlib import contextmanager
import os
from pathlib import Path
import subprocess as sp
import tempfile
import time


def run(*args, ok=True):
    r = sp.run([kura, *args], stdout=sp.PIPE, stderr=sp.PIPE, text=True, timeout=30)
    assert (r.returncode == 0) == ok, (args, r.stdout[-200:], r.stderr[-600:])
    return r.stdout


def prepare(root):
    pool = root / "pool"
    pool.mkdir()
    paths = [root / "flash", root / "disk"]
    ids = [run("init", path).strip() for path in paths]
    rows = [f"{ids[0]} ssd 250MB/s 0 16 - - {paths[0]}\n",
            f"{ids[1]} hdd 40MB/s 0 - - - {paths[1]}\n"]
    for i, name in enumerate(["small file", "movie"]):
        (pool / "nodes").write_text(rows[i])
        source = root / name
        source.write_bytes(os.urandom(8192 if i == 0 else 2*1024*1024+97))
        run("put", "--blake3", pool, "100MB/s", source)
    (pool / "nodes").write_text("".join(rows))
    return pool, paths, ids


def payloads(path):
    return {x.name for x in path.iterdir() if not x.name.startswith(".")}


def degraded_start(root):
    pool, paths, _ = prepare(root)
    paths[0].rename(root / "missing")
    run("protect", pool, ok=False)
    assert not (pool / ".catalog-state").exists()
    assert "1/2" in run("protect", pool, "--degraded")
    restored = root / "restored"
    run("restore", restored, pool / "nodes")
    assert len(run("list", restored).splitlines()) == 2
    run("get", restored, "movie", root / "copy")
    assert (root / "copy").read_bytes() == (root / "movie").read_bytes()
    (root / "missing").rename(paths[0])
    assert "2/2" in run("protect", restored)
    assert len(run("audit", restored).splitlines()) == 2
    print("already degraded pool: initialize with one survivor and resync OK")


def disaster(root, lost):
    pool, paths, ids = prepare(root)
    run("protect", pool)
    copies = [p / ".kura-catalog" for p in paths]
    assert copies[0].read_bytes() == copies[1].read_bytes()
    assert copies[0].stat().st_size < 2048
    config = root / "trusted"
    config.write_bytes((pool / "nodes").read_bytes())
    names = ["small file", "movie"]
    dead, kept = names[lost], names[1-lost]
    surviving = paths[1-lost]
    paths[lost].rename(root / "off")
    # The old mountpoint may reappear as a different, empty disk.
    run("init", paths[lost])
    run("status", pool, ok=False)
    assert f"offline\t{ids[lost]}" in run("audit", pool, ok=False)
    run("get", pool, dead, root / "none", ok=False)
    assert not (root / "none").exists()
    run("put", pool, "100MB/s", root / dead, ok=False)
    source = root / "new"
    source.write_bytes(os.urandom(120003))
    run("put", pool, "100MB/s", source)
    assert payloads(surviving) == {kept, "new"}
    assert not payloads(paths[lost]) and payloads(root / "off") == {dead}
    pool.rename(root / "lost-catalog")
    # No other information about the missing machine is needed locally.
    dest = root / "rebuilt"
    run("restore", dest, "--local", surviving)
    run("restore", dest, "--local", surviving, ok=False)
    assert len(run("list", dest).splitlines()) == 3
    run("get", dest, kept, root / "good", "new", root / "read-new")
    assert (root / "good").read_bytes() == (root / kept).read_bytes()
    assert (root / "read-new").read_bytes() == source.read_bytes()
    extra = root / "extra"
    extra.write_bytes(b"after restore")
    run("put", dest, "100MB/s", extra)
    # A stale member returning must not roll back the newer catalog.
    paths[lost].rename(root / "empty")
    (root / "off").rename(paths[lost])
    full = root / "rejoined"
    run("restore", full, config)
    assert len(run("audit", full).splitlines()) == 4
    forbidden = root / "stale-write"
    forbidden.write_bytes(b"must never publish")
    run("put", root / "lost-catalog", "100MB/s", forbidden, ok=False)
    assert not any((p / forbidden.name).exists() for p in paths)
    run("protect", full)
    assert copies[0].read_bytes() == copies[1].read_bytes()
    run("get", full, dead, root / "back")
    assert (root / "back").read_bytes() == (root / dead).read_bytes()
    broken = bytearray(copies[0].read_bytes())
    broken[-1] ^= 1
    copies[0].write_bytes(broken)
    run("restore", root / "bad", "--local", paths[0], ok=False)
    assert not (root / "bad").exists()
    run("restore", root / "good-copy", config)
    assert len(run("audit", root / "good-copy").splitlines()) == 4
    print("lost", paths[lost].name, "and catalog: offline names, healthy writes, restore, rejoin, checksum OK")


# Only intercept the mock SSD's exclusive PUT. Shared metadata sessions
# and the healthy HDD still use unmodified workers.
PROXY = r"""#!/usr/bin/env python3
import os, sys, subprocess as sp
from pathlib import Path
root = Path(__file__).parent
cmd = sys.argv[-4:]
if cmd[1] == 'serve-shared':
    os.execv(cmd[0], cmd)
src, dst = sys.stdin.buffer, sys.stdout.buffer
with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.DEVNULL) as child:
    def reply():
        dst.write(child.stdout.readline())
        dst.flush()
    reply()
    request = src.readline()
    assert request.startswith(b'PUT ')
    child.stdin.write(request)
    child.stdin.flush()
    reply()
    child.stdin.write(src.read(int(request.split()[1])))
    child.stdin.flush()
    if os.environ['CUT'] == 'after':
        reply()
        decision = src.readline()
        assert decision == b'COMMIT\n'
        child.stdin.write(decision)
        child.stdin.flush()
        assert child.stdout.readline().startswith(b'DONE ')
    (root / 'interrupted').touch()
    child.stdin.close()
    child.wait(timeout=10)
"""


def disconnect(root, phase):
    pool, paths, _ = prepare(root)
    run("protect", pool)
    config = pool / "nodes"
    original = config.read_text()
    config.write_text(original.replace(" - - " + str(paths[0]), f" mock {kura} {paths[0]}"))
    proxy = root / "ssh"
    proxy.write_text(PROXY)
    proxy.chmod(0o700)
    src = root / "item"
    src.write_bytes(os.urandom(7001))
    env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", CUT=phase)
    result = sp.run([kura, "put", pool, "100MB/s", src], env=env, capture_output=True, timeout=30)
    assert (root / "interrupted").exists() and b"Traceback" not in result.stderr, result.stderr
    assert (result.returncode == 0) == (phase == "before"), result.stderr
    assert [i for i, p in enumerate(paths) if (p / "item").exists()] == [int(phase == "before")]
    config.write_text(original)
    dest = root / "rebuilt"
    run("restore", dest, config)
    if phase == "after":
        assert (dest / "pending/item").exists() and not (dest / "files/item").exists()
        run("put", dest, "100MB/s", src, ok=False)
        run("recover", dest, "item")
        # Also exercise restore between link and unlink of a published receipt.
        os.link(dest / "files/item", dest / "pending/item")
        run("protect", dest)
        dest = root / "again"
        run("restore", dest, config)
        run("recover", dest, "item")
    run("get", dest, "item", root / "out")
    assert (root / "out").read_bytes() == src.read_bytes()
    assert not list((dest / "pending").iterdir())
    print("connection lost", phase, "commit: one copy, verified recovery OK")


@contextmanager
def mounted(pool, directory, *options):
    directory.mkdir(exist_ok=True)
    with tempfile.TemporaryFile() as log:
        proc = sp.Popen([kura, "mount", pool, directory, "--interval-secs=0", *options], stderr=log)
        try:
            for _ in range(200):
                if directory.is_mount():
                    break
                if proc.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(log.read()[-500:])
                time.sleep(.05)
            assert directory.is_mount()
            yield proc
        finally:
            if directory.is_mount():
                sp.run(["fusermount3", "-u", directory], check=True, timeout=20)
            assert proc.wait(timeout=20) == 0


def fails(fn):
    try:
        fn()
    except OSError:
        return
    raise AssertionError("operation on missing data succeeded")


def live(root, lost):
    pool, paths, ids = prepare(root)
    client, server = root / "client", root / "server"
    for d in (client, server):
        run("identity", d)
    proc = sp.Popen([kura, "listen", paths[lost], "127.0.0.1:0", server,
                     client / "cert.der"], stdout=sp.PIPE, text=True)
    try:
        addr = proc.stdout.readline().split()[1]
        rows = (pool / "nodes").read_text().splitlines()
        rows[lost] = " ".join(rows[lost].split()[:5]) + f" tls://{addr} {client} {server}/cert.der"
        (pool / "nodes").write_text("\n".join(rows)+"\n")
        run("protect", pool)
        names = ["small file", "movie"]
        dead, kept = names[lost], names[1-lost]
        d = root / "view"
        with mounted(pool, d):
            (d / "sub").mkdir()
            (d / "sub/test").write_bytes(b"payload")
            owner = (pool / "files/sub/test").read_text().split()[0]
            (d / "sub/test").rename(d / "sub/renamed")
            proc.terminate()
            proc.wait(timeout=10)
            # After a live failure even the next preferred-SSD write must work.
            (d / "fresh").write_bytes(b"survives")
            assert (d / "fresh").read_bytes() == b"survives"
            assert (d / dead).stat().st_size == (root / dead).stat().st_size
            fails((d / dead).read_bytes)
            fails((d / dead).unlink)
            fails(lambda: (d / dead).write_bytes(b"overwrite"))
            fails(lambda: (d / kept).replace(d / dead))
            assert (d / kept).read_bytes() == (root / kept).read_bytes()
            with (d / kept).open("r+b",buffering=0) as f:
                f.seek(19)
                f.write(b"changed")
                os.fsync(f.fileno())
            expected = bytearray((root / kept).read_bytes())
            expected[19:26] = b"changed"
            assert (d / kept).read_bytes() == expected
            (d / "empty").mkdir()
            (d / "remove").write_bytes(b"discard")
            (d / "remove").unlink()
            assert not (d / "remove").exists()
        rebuilt = root / "rebuild"
        run("restore", rebuilt, "--local", paths[1-lost])
        assert (rebuilt / "files/empty").is_dir()
        assert not (rebuilt / "files/remove").exists()
        assert (rebuilt / "files/sub/renamed").is_file()
        with mounted(rebuilt, d):
            assert (d / kept).read_bytes() == expected
            assert (d / "fresh").read_bytes() == b"survives"
            if owner != ids[lost]:
                assert (d / "sub/renamed").read_bytes() == b"payload"
            fails((d / dead).read_bytes)
            (d / "after").write_bytes(b"ok")
        assert not list((rebuilt / "pending").iterdir())
        print("live FUSE: lost",paths[lost].name,"during mount, read/write/edit and remount OK")
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=10)


def interrupted_move(root):
    pool, paths, ids = prepare(root)
    name = "small file"
    receipt = (pool / "files" / name).read_text().strip()
    dst = ids[1]+" "+" ".join(receipt.split()[1:3])+" moving-key"
    (pool / "moving").write_text(f"{name}\n{receipt} {name}\n{dst}\n")
    run("protect", pool)
    paths[0].rename(root / "missing")
    run("restore", root / "from-journal", pool / "nodes")
    pool = root / "from-journal"
    with mounted(pool, root / "view"):
        d = root / "view"
        assert (d / "movie").read_bytes() == (root / "movie").read_bytes()
        (d / "another").write_bytes(b"ok")
        fails((d / name).unlink)
        assert (pool / "moving").is_file()
    (root / "missing").rename(paths[0])
    run("migrate", pool)
    assert not (pool / "moving").exists()
    assert len(run("audit", pool).splitlines()) == 3
    print("offline migration endpoint: deferred, unrelated I/O and safe resume OK")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("kura", type=Path)
    parser.add_argument("--mount", action="store_true")
    args = parser.parse_args()
    kura = args.kura.resolve()
    with tempfile.TemporaryDirectory(prefix="kura-single-") as tmp:
        degraded_start(Path(tmp))
    for phase in ("before", "after"):
        with tempfile.TemporaryDirectory(prefix="kura-cut-") as tmp:
            disconnect(Path(tmp), phase)
    for check in [disaster, live] if args.mount else [disaster]:
        for i in (0, 1):
            with tempfile.TemporaryDirectory(prefix="kura-dr-") as tmp:
                check(Path(tmp), i)
    if args.mount:
        with tempfile.TemporaryDirectory(prefix="kura-dr-") as tmp:
            interrupted_move(Path(tmp))
