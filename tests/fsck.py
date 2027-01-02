"""Offline consistency, refusal and recovery tests using disposable volumes."""
import argparse
import hashlib
import os
import pty
from pathlib import Path
import subprocess as sp
import tempfile

import disaster as d


def tree(root):
    def stamp(p):
        st = p.lstat()
        data = (os.readlink(p) if p.is_symlink() else
                hashlib.sha256(p.read_bytes()).digest() if p.is_file() else None)
        return st.st_ino, st.st_mtime_ns, data
    return {p: stamp(p) for p in root.rglob("*")}


def check(pool, code=0, *issues, mode=None):
    args = [d.kura, "fsck", pool] + ([mode] if mode else [])
    before = tree(pool.parent) if code != 2 and (mode != "--repair" or code) else None
    r = sp.run(args, capture_output=True, text=True, timeout=30)
    text = r.stdout + r.stderr
    assert r.returncode == code and all(s in text for s in issues), (args, issues, text)
    if before is not None:
        assert before == tree(pool.parent), args
    return text


def setup(root):
    for cmd in ["init", "create", "status", "put", "fsck", "audit"]:
        r = sp.run([d.kura, cmd, "--help"], cwd=root, check=True, capture_output=True)
        assert r.stdout == d.run("help", cmd).encode() and not list(root.iterdir())
    p, a, b = (root / n for n in ("catalog", "flash", "disk"))
    d.run("create", p, "ssd", a, "hdd", root, ok=False)
    d.run("create", p, "ssd", a, "hdd", a, ok=False)
    check(p, 2)
    assert not list(root.iterdir())
    d.run("create", "--protect", p, "ssd", a, "hdd", b)
    f = root / "123"
    f.write_bytes(b"123")
    d.run("put", p, "--", f)
    check(p, 0, "files=1")
    check(p, mode="--deep")
    (p / "files").rename(p / "old")
    check(p, 1, "bad-directory")
    d.run("audit", p, ok=False)
    print("help, preflight, defaults, missing directories OK")


def faults(root):
    p, (a, b), _ = d.prepare(root)
    d.run("protect", p)
    check(p)
    check(p, mode="--deep")
    name = "small file"
    obj = a / name
    original = obj.read_bytes()
    obj.write_bytes(bytes(len(original)))
    check(p)
    check(p, 1, "unverified", mode="--deep")
    assert "movie" in d.run("audit", p, ok=False)
    obj.write_bytes(b"x")
    check(p, 1, "size-mismatch")
    obj.unlink()
    check(p, 1, "missing\t")
    receipt = p / "files" / name
    raw = receipt.read_bytes()
    receipt.unlink()
    check(p, 1, "missing-receipt\tsmall file", mode="--deep")
    obj.write_bytes(original)
    check(p, 1, "orphan\t", mode="--repair")
    receipt.write_bytes(b"invalid")
    check(p, 1, "bad-receipt")
    receipt.write_bytes(raw)
    dup = p / "files/dup"
    dup.write_bytes(raw.strip() + b" small file\n")
    check(p, 1, "duplicate-key")
    dup.unlink()
    dup.symlink_to(receipt)
    check(p, 1, "unsafe-receipt")
    dup.unlink()
    obj.unlink()
    obj.symlink_to(root / name)
    check(p, 1, "invalid-object", mode="--repair")
    obj.unlink()
    obj.write_bytes(original)
    (a / ".trash").write_text("save")
    check(p, 1, "extra-entry", mode="--repair")
    (a / ".trash").unlink()
    a.rename(root / "gone")
    result = check(p, 1, "offline", "checked=1", mode="--deep")
    assert "missing\t" not in result
    (root / "gone").rename(a)
    copy = b / ".kura-catalog"
    old = copy.read_bytes()
    for bad in [old[:-1], old + b"partial", old[:-1] + b"!"]:
        copy.write_bytes(bad)
        check(p, 1, "bad-replica", mode="--repair")
    copy.write_bytes(old)
    added = root / "added"
    added.write_text("more")
    d.run("put", p, added)
    current = copy.read_bytes()
    copy.write_bytes(old)
    check(p, 1, "stale-replica")
    copy.write_bytes(current)
    check(p, mode="--deep")
    print("same-size corruption, length, lost pair, orphan, duplicate, symlinks, offline, damaged and stale metadata OK")


def interrupted(root):
    p, (a, b), ids = d.prepare(root)
    name = "small file"
    receipt = p / "files" / name
    d.run("protect", p)
    entry = p / "pending" / name
    os.link(receipt, entry)
    check(p, 1, "pending\t")
    check(p, mode="--repair")
    assert receipt.is_file() and not entry.exists()
    receipt.rename(entry)
    obj = a / name
    original = obj.read_bytes()
    obj.write_bytes(bytes(len(original)))
    check(p, 1, "unverified", mode="--repair")
    obj.write_bytes(original)
    check(p, mode="--repair")
    raw = receipt.read_text().strip()
    dst = ids[1] + " " + " ".join(raw.split()[1:3]) + " moving-key"
    (p / "moving").write_text(f"{name}\n{raw} {name}\n{dst}\n")
    spare = b / "moving-key"
    spare.write_bytes(original)
    check(p, 1, "unfinished-move")
    b.rename(root / "off")
    check(p, 1, "offline", mode="--repair")
    (root / "off").rename(b)
    check(p, mode="--repair")
    assert not spare.exists() and not (p / "moving").exists()
    assert obj.read_bytes() == original
    check(p, mode="--repair")
    # Terminate between the atomic receipt switch and the next checkpoint.
    (p / "moving").write_text(f"{name}\n{raw} {name}\n{dst}\n")
    spare.write_bytes(original)
    d.run("protect", p)
    receipt.write_text(dst + "\n")
    check(p, 1, "unfinished-move", mode="--deep")
    check(p, mode="--repair")
    assert not obj.exists() and spare.read_bytes() == original
    print("linked and unpublished imports, corrupt pending data, both sides of move commit and repeat repair OK")


def live(root):
    p, paths, _ = d.prepare(root)
    d.run("protect", p)
    new, view = root / "new", root / "mnt"
    vid = d.run("init", new).strip()
    with d.mounted(p, view, "--cow=auto"):
        check(p, 2, "unmount")
        check(p, 2, "unmount", mode="--repair")
        assert len(d.run("audit", p).splitlines()) == 2
        with (view / "movie").open("r+b") as f:
            f.seek(12345)
            f.write(b"change")
            f.flush()
            os.fsync(f.fileno())
        (view / "dir").mkdir()
        (view / "dir/test").write_bytes(b"text")
        (view / "dir").rename(view / "renamed")
    check(p, mode="--deep")
    with d.mounted(p, view):
        d.run("volume", p, "add", "ssd", new)
        assert vid in d.run("volume", p)
        master, slave = pty.openpty()
        try:
            sp.run([d.kura, "volume", p], stdout=slave, timeout=15, check=True)
            table = os.read(master, 4096).decode()
            assert "VOLUME" in table and vid in table and "online" in table, table
        finally:
            os.close(master)
            os.close(slave)
    check(p)
    check(p, mode="--deep")
    layers = [f for v in [*paths, new] for f in v.iterdir() if f.is_dir()]
    for path in layers:
        (path / "junk").write_text("extra")
        check(p, 1, "invalid-object")
    print(f"live refusal, audit, volume add, directory rename and CoW OK ({len(layers)} overlays)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("kura", type=Path)
    parser.add_argument("--mount", action="store_true")
    args = parser.parse_args()
    d.kura = args.kura.resolve()
    for test in [setup, faults, interrupted] + ([live] if args.mount else []):
        with tempfile.TemporaryDirectory() as tmp:
            test(Path(tmp))
