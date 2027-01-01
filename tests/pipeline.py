"""Exercise the batch scheduler with real workers and one delayed COMMIT.

Only this temporary coordinator sees the SSH stand-in. The disk cannot
complete until the SSD has published two files on the same connection.
"""
from pathlib import Path
import os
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
                    raise TimeoutError("batch stalled behind HDD sync")
                time.sleep(.01)
        worker.stdin.write(command)
        worker.stdin.flush()
        if op == b"PUT":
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


def exercise(kura):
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
        # Force only the large file to HDD, leaving plenty of SSD write budget.
        (root / "nodes").write_text(f"{s} ssd 100 0 1 - - {root}/ssd\n"
                                    f"{h} hdd 10 0 - test {root}/kura {root}/hdd\n")
        # SSH configuration only accepts safe absolute tokens. Avoid assumptions
        # about the characters in the path of the executable under test.
        (root / "kura").symlink_to(kura)
        (root / "big").write_bytes(os.urandom(2 << 20))
        for name in ("first", "second"):
            (root / name).write_bytes(os.urandom(4096))
        run("put", ".", "90", "big", "first", "second")
        for name, volume in (("big", "hdd"), ("first", "ssd"), ("second", "ssd")):
            assert (root / "files" / name).exists()
            assert (root / volume / name).read_bytes() == (root / name).read_bytes()
        assert not list((root / "pending").iterdir())
        print("two SSD commits before the first HDD sync OK")


if __name__ == "__main__":
    exercise(Path(sys.argv[1]).resolve())
