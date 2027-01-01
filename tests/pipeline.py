"""Delay COMMIT on either volume and check CLI rates on a real terminal."""
from pathlib import Path
import os
import pty
import select
import subprocess as sp
import sys
import tempfile

DELAY = r"""#!/usr/bin/env python3
from pathlib import Path
import subprocess, sys, time
root = Path(__file__).parent
cmd = sys.argv[-4:]
assert cmd[1] == "serve"
with subprocess.Popen(cmd, stdin=subprocess.PIPE) as worker:
    src = sys.stdin.buffer
    while command := src.readline():
        op = command.split()[0]
        if op == b"COMMIT":
            end = time.monotonic() + 10
            while not (root / "files/second").exists():
                if time.monotonic() > end:
                    raise TimeoutError("batch stalled behind delayed commit")
                time.sleep(.01)
        worker.stdin.write(command)
        worker.stdin.flush()
        if op in (b"PUT", b"HPUT", b"BPUT", b"BHPUT"):
            left = int(command.split()[1])
            while left:
                data = src.read(min(left, 65536))
                assert data
                worker.stdin.write(data)
                left -= len(data)
            worker.stdin.flush()
    worker.stdin.close()
    assert worker.wait(timeout=10) == 0
"""


def exercise(kura, slow_flash=False):
    with tempfile.TemporaryDirectory(prefix="kura-pipeline-") as scratch:
        root = Path(scratch)
        proxy = root / "ssh"
        proxy.write_text(DELAY)
        proxy.chmod(0o700)
        env = dict(os.environ, PATH=scratch + os.pathsep + os.environ["PATH"])

        def run(*args):
            return sp.check_output([kura, *args], cwd=root, text=True, env=env, timeout=25).strip()

        s = run("init", "ssd")
        h = run("init", "hdd")
        # SSH configuration only accepts safe absolute tokens. Avoid assumptions
        # about the characters in the path of the executable under test.
        (root / "kura").symlink_to(kura)
        if slow_flash:
            # The first SSD commit cannot finish until the later large file
            # reaches HDD. The intervening small file must still stay on SSD.
            (root / "nodes").write_text(f"{s} ssd 100 0 9 test {root}/kura {root}/ssd\n"
                                        f"{h} hdd 20 0 - - - {root}/hdd\n")
            (root / "big").write_bytes(os.urandom(8 << 20))
            (root / "first").write_bytes(os.urandom(4096))
            (root / "second").write_bytes(os.urandom(2 << 20))
            run("put", ".", "90", "big", "first", "second")
            for name, volume in (("big", "ssd"), ("first", "ssd"), ("second", "hdd")):
                assert (root / volume / name).read_bytes() == (root / name).read_bytes()
            assert not list((root / "pending").iterdir())
            print("delayed SSD commit allows a later HDD transfer, small file remains on SSD")
            return
        # Force only the large file to HDD, leaving plenty of SSD write budget.
        (root / "nodes").write_text(f"{s} ssd 100 0 1 - - {root}/ssd\n"
                                    f"{h} hdd 10 0 - test {root}/kura {root}/hdd\n")
        (root / "big").write_bytes(os.urandom(2 << 20))
        for name in ("first", "second"):
            (root / name).write_bytes(os.urandom(4096))
        run("put", ".", "90", "big", "first", "second")
        for name, volume in (("big", "hdd"), ("first", "ssd"), ("second", "ssd")):
            assert (root / "files" / name).exists()
            assert (root / volume / name).read_bytes() == (root / name).read_bytes()
        assert not list((root / "pending").iterdir())
        print("two SSD commits before the first HDD sync OK")


def read_windows(kura):
    """Exercise both GET window limits, including a final single file."""
    with tempfile.TemporaryDirectory(prefix="kura-exports-") as scratch:
        root = Path(scratch)
        (root / "active").mkdir()
        (root / "kura").symlink_to(kura)
        proxy = root / "ssh"
        proxy.write_text("""#!/usr/bin/env python3
import os, subprocess, sys
from pathlib import Path
marker = Path('active')/str(os.getpid())
marker.touch(exist_ok=False)
try:
    assert len(list(marker.parent.iterdir())) <= 4, "too many open workers"
    sys.exit(subprocess.call(sys.argv[-4:]))
finally:
    marker.unlink()
""")
        proxy.chmod(0o700)
        env = dict(os.environ, PATH=scratch + os.pathsep + os.environ["PATH"])

        def run(*args):
            return sp.check_output([kura, *args], cwd=root, env=env, timeout=30, text=True).strip()

        nodes, names = [], []
        for i in range(6):
            volume = root / f"volume-{i}"
            vid = run("init", volume)
            name = f"sample-{i}-" + "z" * 233
            names.append(name)
            (root / name).write_bytes(bytes([i]) * (i * 4096))
            (root / "nodes").write_text(f"{vid} ssd 90MB/s 0 - - - {volume}\n")
            run("put", ".", "90MB/s", name)
            nodes.append(f"{vid} ssd 90MB/s 0 - test {root}/kura {volume}\n")
        (root / "nodes").write_text("".join(nodes))
        order = [0, 1, 2, 3] * 32 + [4, 5, 0, 1, 2]
        run("get", ".", *(v for i, n in enumerate(order) for v in (names[n], f"copy-{i}")))
        for i, n in enumerate(order):
            assert (root / f"copy-{i}").read_bytes() == (root / names[n]).read_bytes()
        assert not list((root / "active").iterdir())
        print("six volumes, 133 verified outputs, at most four open workers")


def rates(kura):
    with tempfile.TemporaryDirectory(prefix="kura-rates-") as scratch:
        root = Path(scratch)
        vid = sp.check_output([kura, "init", "vol"], cwd=root, text=True).strip()
        (root / "nodes").write_text(f"{vid} ssd 100MB/s 0 - - - {root}/vol\n")
        (root / "file").write_bytes(os.urandom(1_000_000))

        # Output here is just a few lines, much smaller than the PTY buffer.
        def terminal(*args):
            master, slave = pty.openpty()
            try:
                sp.run([kura, *args], cwd=root, stdout=slave, timeout=20, check=True)
                data = bytearray()
                while select.select([master], [], [], 0)[0]:
                    data.extend(os.read(master, 8192))
                output = data.decode()
                assert "MB/s" in output and "MiB/s" not in output, output
                return output
            finally:
                os.close(slave)
                os.close(master)

        assert "100.00 MB/s" in terminal("status", ".")
        assert "1.00 MB in" in terminal("put", ".", "90MB/s", "file")
        assert "1.00 MB in" in terminal("get", ".", "file", "copy")
        assert (root / "copy").read_bytes() == (root / "file").read_bytes()
        terminal("probe", ".")
        raw = sp.check_output([kura, "probe", "."], cwd=root, text=True)
        assert "write_including_sync_MiB_s=" in raw
        print("terminal MB/s and redirected probe compatibility OK")


if __name__ == "__main__":
    kura = Path(sys.argv[1]).resolve()
    exercise(kura)
    exercise(kura, slow_flash=True)
    read_windows(kura)
    rates(kura)
