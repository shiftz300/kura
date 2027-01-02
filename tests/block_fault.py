"""Optional Linux integration test for a disposable VM, outside normal CI.

Run as an unprivileged user with passwordless sudo, FUSE and tmpfs at /tmp.
Uses only newly allocated loop devices and unique device-mapper names.
"""
import os
from contextlib import contextmanager, ExitStack
from pathlib import Path
import secrets
import subprocess as sp
import sys
import tempfile

import disaster as dr


def admin(*args):
    return sp.check_output(["sudo", "-n", *args], text=True, timeout=20).strip()


@contextmanager
def device(root, filesystem="ext4"):
    if filesystem not in ("ext4", "btrfs"):
        raise ValueError("invalid test filesystem")
    name = "kurafault" + secrets.token_hex(12)
    size = (96 if filesystem == "ext4" else 256) << 20
    mount = root / name
    mount.mkdir()
    image = root / (name + ".img")
    with image.open("xb") as f:
        f.truncate(size)
    with ExitStack() as stack:
        loop = admin("losetup", "--find", "--show", image)
        backing = Path("/sys/block", Path(loop).name, "loop/backing_file")
        if not loop.startswith("/dev/loop") or backing.read_text().strip() != str(image):
            raise RuntimeError("unexpected loop backing file")
        stack.callback(admin, "losetup", "-d", loop)
        sectors = size // 512
        admin("dmsetup", "create", name, "--table", f"0 {sectors} linear {loop} 0")
        stack.callback(admin, "dmsetup", "remove", name)
        target = Path("/dev/mapper") / name
        dev = os.stat(loop).st_rdev
        mapping = f"0 {sectors} linear {os.major(dev)}:{os.minor(dev)} 0"
        if (Path("/sys/block", target.resolve().name, "dm/name").read_text().strip() != name
                or admin("dmsetup", "table", name) != mapping):
            raise RuntimeError("unexpected device mapping")
        admin("mkfs." + filesystem, "-q", target)
        admin("mount", "-o", "nodev,nosuid", target, mount)
        stack.callback(admin, "umount", mount)
        admin("chown", str(os.getuid()), mount)

        def fail():
            admin("sync", "-f", mount)
            admin("dmsetup", "suspend", name)
            try:
                admin("dmsetup", "load", name, "--table", f"0 {sectors} error")
            finally:
                admin("dmsetup", "resume", name)
            assert "error" in admin("dmsetup", "table", name)

        yield mount / "vol", fail


def exercise(lost, cow=False):
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="kura-device-") as t, ExitStack() as stack:
        root = Path(t)
        pool = root / "pool"
        pool.mkdir()
        mnt = root / "mnt"
        devices = [stack.enter_context(device(root)) for _ in range(2)]
        volumes = [vol for vol, _ in devices]
        ids = [dr.run("init", p).strip() for p in volumes]
        rows = [f"{ids[0]} ssd 160MB/s 0 - - - {volumes[0]}\n",
                f"{ids[1]} hdd 24MB/s 0 - - - {volumes[1]}\n"]
        for i, row in enumerate(rows):
            (pool / "nodes").write_text(row)
            source = root / f"item{i}"
            source.write_bytes(os.urandom(3 * 1024 * 1024 + 33))
            dr.run("put", "--blake3", pool, "90MB/s", source)
        (pool / "nodes").write_text("".join(rows))
        dr.run("protect", pool)
        dead, alive = f"item{lost}", f"item{1-lost}"
        if cow:
            with dr.mounted(pool, mnt, "--cow=auto"):
                for name in (dead, alive):
                    with (mnt / name).open("r+b", buffering=0) as f:
                        f.seek(19)
                        f.write(b"prior")
                        os.fsync(f.fileno())
            assert all((volumes[i] / (pool / f"files/item{i}").read_text().split()[3] / "base").exists()
                       for i in range(2))
        with dr.mounted(pool, mnt, *(["--cow=auto"] if cow else [])):
            physical = volumes[lost] / dead
            if cow:
                physical = volumes[lost] / (pool / "files" / dead).read_text().split()[3] / "base"
            with physical.open("rb") as f:
                os.fsync(f.fileno())
                os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            devices[lost][1]()
            dr.fails((mnt / dead).read_bytes)
            expected = bytearray((root / alive).read_bytes())
            if cow:
                expected[19:24] = b"prior"
            assert (mnt / alive).read_bytes() == expected
            for i in range(3):
                name = f"new{i}"
                (mnt / name).write_bytes(b"survives" * 1024)
                assert (mnt / name).read_bytes() == b"survives" * 1024
                assert (pool / "files" / name).read_text().split()[0] == ids[1-lost]
            with (mnt / alive).open("r+b", buffering=0) as f:
                f.seek(200)
                f.write(b"changed")
                os.fsync(f.fileno())
            dr.fails((mnt / dead).unlink)
            dr.fails(lambda: (mnt / dead).write_bytes(b"overwrite"))
        restored = root / "recovered"
        dr.run("restore", restored, "--local", volumes[1-lost])
        expected[200:207] = b"changed"
        dr.run("get", restored, alive, root / "verified")
        assert (root / "verified").read_bytes() == expected
        assert len(dr.run("list", restored).splitlines()) == 5
        assert len(dr.payloads(volumes[1-lost])) == 4
        print("dm-error on volume", lost, "healthy read, create, edit and restore OK")


if __name__ == "__main__":
    if not __debug__ or os.getuid() == 0 or len(sys.argv) != 3 or sys.argv[2] != "--disposable-vm":
        raise SystemExit("usage in a disposable VM only: python3 block_fault.py KURA --disposable-vm")
    sp.run(["systemd-detect-virt", "--vm", "--quiet"], check=True)
    if sp.check_output(["findmnt", "-nro", "FSTYPE", "-T", "/tmp"]).strip() != b"tmpfs":
        raise SystemExit("a tmpfs /tmp is required")
    dr.kura = Path(sys.argv[1]).resolve(strict=True)
    for index in (0, 1):
        exercise(index)
