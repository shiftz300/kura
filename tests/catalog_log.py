"""Incremental catalog regression. --mount requires Linux FUSE, --against runs a paired benchmark."""
import argparse
import os
from pathlib import Path
from statistics import median
import tempfile
from time import perf_counter_ns

import disaster as dr


def put(root, pool, name):
    path = root / name
    path.write_bytes(os.urandom(128))
    dr.run("put", pool, "100MB/s", path)


def replay(root):
    pool, volumes, _ = dr.prepare(root)
    dr.run("protect", pool)
    a, b = [v / ".kura-catalog" for v in volumes]
    base = a.read_bytes()
    put(root, pool, "first")
    one = a.read_bytes()
    put(root, pool, "second")
    two = a.read_bytes()
    assert one.startswith(base + b"APPEND ") and two.startswith(one + b"APPEND ")
    assert two == b.read_bytes()
    # A short final record preserves the last complete revision.
    for i, end in enumerate([len(one) + 5, len(two) - 1]):
        a.write_bytes(two[:end])
        dest = root / f"prefix{i}"
        dr.run("restore", dest, "--local", volumes[0])
        assert (dest / "files/first").exists() and not (dest / "files/second").exists()
    dr.run("restore", root / "latest", pool / "nodes")
    assert len(dr.run("audit", root / "latest").splitlines()) == 4
    # Missing, repeated, corrupted frame and damaged length field.
    bad = bytearray(two)
    bad[len(one)-2] ^= 1
    header = bytearray(two)
    length = len(base) + sum(len(part) + 1 for part in two[len(base):].split(b" ", 3)[:3])
    header[length] = ord("9")
    for data in (base + two[len(one):], one + two[len(base):], bad, header):
        a.write_bytes(data)
        dr.run("restore", root / "rejected", "--local", volumes[0], ok=False)
        assert not (root / "rejected").exists()
    a.write_bytes(one)
    put(root, pool, "heal")
    assert a.read_bytes() == b.read_bytes() and b"APPEND " not in a.read_bytes()
    # Simulate a stopped writer between local publication and replication.
    (pool / ".catalog-open").touch()
    (pool / "files/sub").mkdir()
    put(root, pool, "next")
    assert b"APPEND " not in a.read_bytes()
    dest = root / "healed"
    dr.run("restore", dest, pool / "nodes")
    assert (dest / "files/sub").is_dir()
    assert len(dr.run("audit", dest).splitlines()) == 6
    print("incremental append, short tail, gap, duplicates, corruption and resync OK")


def expand(root):
    pool, volumes, ids = dr.prepare(root)
    dr.run("protect", pool)
    old = [(pool / "files" / name).read_bytes() for name in ("small file", "movie")]
    with (pool / "nodes").open("a") as nodes:
        for i in range(2, 8):
            vol = root / f"extra{i}"
            vid = dr.run("init", vol).strip()
            nodes.write(f"{vid} ssd 500MB/s 0 - - - {vol}\n")
            volumes.append(vol)
            ids.append(vid)
    assert "8/8" in dr.run("protect", pool)
    volumes[0].rename(root / "offline")
    # Large enough to require multiple groups. No concurrent writers per volume.
    inputs = [root / f"item{i:03}" for i in range(128)]
    for source in inputs:
        source.write_bytes(os.urandom(65536))
    dr.run("put", pool, "500MB/s", *inputs)
    receipts = pool / "files"
    assert old == [(receipts / name).read_bytes() for name in ("small file", "movie")]
    owners = {(receipts / s.name).read_text().split()[0] for s in inputs}
    assert owners & set(ids[2:]) and ids[0] not in owners
    assert len({(v / ".kura-catalog").read_bytes() for v in volumes[1:]}) == 1
    dest = root / "rebuilt"
    dr.run("restore", dest, pool / "nodes")
    audit = dr.run("audit", dest, ok=False).splitlines()
    assert len(audit) == 130 and sum(row.startswith("ok\t") for row in audit) == 129
    assert sum(len(dr.payloads(v)) for v in volumes[1:]) == 129
    (root / "offline").rename(volumes[0])
    assert "8/8" in dr.run("protect", dest)
    assert len(dr.run("audit", dest).splitlines()) == 130
    print("2 -> 8 local volumes, 1 offline, 128 new writes, rejoin, 130 verified files OK")


def compact(root):
    pool, volumes, _ = dr.prepare(root)
    dr.run("protect", pool)
    path = volumes[0] / ".kura-catalog"
    mnt = root / "mnt"
    with dr.mounted(pool, mnt):
        (mnt / "a").mkdir()
        (mnt / "a/child").write_bytes(b"nested")
        (mnt / "a").rename(mnt / "b")
        (mnt / "small file").rename(mnt / "renamed")
        (mnt / "tmp").write_bytes(b"value")
        (mnt / "tmp").replace(mnt / "b/child")
        assert path.read_bytes().count(b"APPEND ") == 6
        dr.run("restore", root / "before", pool / "nodes")
        dr.run("get", root / "before", "b/child", root / "out", "renamed", root / "old")
        assert (root / "out").read_bytes() == b"value"
        assert (root / "old").read_bytes() == (root / "small file").read_bytes()
        for _ in range(509):
            (mnt / "empty").mkdir()
            (mnt / "empty").rmdir()
        assert path.read_bytes().count(b"APPEND ") == 1024
        (mnt / "marker").mkdir()
        assert b"APPEND " not in path.read_bytes()
        (mnt / "marker").rmdir()
        assert path.read_bytes().count(b"APPEND ") == 1
    dr.run("restore", root / "after", pool / "nodes")
    assert not (root / "after/files/marker").exists()
    assert len(dr.run("audit", root / "after").splitlines()) == 3
    print("directory rename, overwrite, 1024-frame rollover and post-compaction replay OK")


def benchmark(root, binary, count):
    dr.kura = binary
    pool, volumes, _ = dr.prepare(root)
    inputs = [root / f"seed{i:04}" for i in range(count-2)]
    for path in inputs:
        path.write_bytes(b"x")
    dr.run("put", pool, "100MB/s", *inputs)
    dr.run("protect", pool)
    path = volumes[0] / ".kura-catalog"
    mnt = root / "mnt"
    times, sizes = [], []
    with dr.mounted(pool, mnt):
        a, b = mnt / "one", mnt / "two"
        a.mkdir()
        for _ in range(40):
            before = path.stat()
            start = perf_counter_ns()
            a.rename(b)
            times.append((perf_counter_ns() - start) / 1e6)
            after = path.stat()
            sizes.append(after.st_size - (before.st_size if before.st_ino == after.st_ino else 0))
            a, b = b, a
    dr.run("restore", root / "check", pool / "nodes")
    assert (root / "check/files/one").is_dir()
    assert len(dr.run("audit", root / "check").splitlines()) == count
    print(binary.name, count, "files, 40 renames", round(median(times), 3), "ms median,",
          sum(sizes), "catalog bytes written per volume", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("kura", type=Path)
    parser.add_argument("--mount", action="store_true")
    parser.add_argument("--against", type=Path)
    args = parser.parse_args()
    dr.kura = args.kura.resolve()
    for test in [replay, expand] + ([compact] if args.mount else []):
        with tempfile.TemporaryDirectory(prefix="kura-log-") as t:
            test(Path(t))
    if args.against:
        for count in (100, 2000):
            for i in range(3):
                pair = [args.against.resolve(), args.kura.resolve()]
                for binary in (pair if i % 2 == 0 else reversed(pair)):
                    with tempfile.TemporaryDirectory(prefix="kura-bench-") as t:
                        benchmark(Path(t), binary, count)
