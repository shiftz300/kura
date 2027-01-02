"""Kill only a temporary migration coordinator at real protocol boundaries.

The per-test SSH stand-in runs the actual worker on a second local directory.
It pauses one request, leaving both on-disk volumes and the journal untouched.
"""
import hashlib
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time

# Emulate ssh's stdio wiring. The child inherits stdout, so only the input
# direction needs forwarding. Skip payload bytes without parsing them as lines.
PROXY = r"""#!/usr/bin/env python3
import os, subprocess, sys
from pathlib import Path
root = Path(__file__).parent
cmd = sys.argv[-4:]
assert cmd[1] == "serve-shared"
# A disconnect before COMMIT intentionally sends EOF to the worker.
errors = subprocess.DEVNULL if os.environ["PAUSE_AT"] == "COMMIT" else None
with subprocess.Popen(cmd, stdin=subprocess.PIPE, stderr=errors) as child:
    src = sys.stdin.buffer
    while command := src.readline():
        op = command.split()[0].decode()
        if op == os.environ['PAUSE_AT']:
            (root / "paused").touch()
            assert not src.read(1)
            break
        child.stdin.write(command)
        child.stdin.flush()  # worker must reply READY before the payload can arrive
        if op in ("PUT", "HPUT", "BPUT", "BHPUT", "SNAPSHOT", "APPEND"):
            left = int(command.split()[3 if op in ("SNAPSHOT", "APPEND") else 1])
            while left:
                block = src.read(min(left, 65536))
                assert block
                left -= len(block)
                child.stdin.write(block)
        child.stdin.flush()
    child.stdin.close()
    child.wait(timeout=10)
(root / (cmd[3]+".done")).touch()
"""


def wait_for(check):
    for _ in range(500):
        if check():
            return
        time.sleep(0.02)
    raise TimeoutError("test worker did not reach expected protocol boundary")


def exercise(kura, op, protected):
    with tempfile.TemporaryDirectory(prefix="kura-interrupt-") as scratch:
        base = Path(scratch)
        catalog = base / "catalog"
        catalog.mkdir()
        flash, disk = base / "ssd", base / "hdd"

        def run(*args):
            return sp.check_output([kura, *args], text=True, timeout=20).strip()

        s, h = run("init", flash), run("init", disk)
        config = catalog / "nodes"
        config.write_text(f"{s} ssd 100 0 - - - {flash}\n")
        data = os.urandom(2 * 1024 * 1024 + 13)
        src = base / "payload"
        src.write_bytes(data)
        run("put", catalog, "90", src)
        if protected:
            config.write_text(f"{s} ssd 100 0 - - - {flash}\n{h} hdd 80 0 - - - {disk}\n")
            run("protect", catalog)
        proxy = base / "ssh"
        proxy.write_text(PROXY)
        proxy.chmod(0o700)
        config.write_text(f"{s} ssd 100 0 - local {kura} {flash}\n"
                          f"{h} hdd 80 0 - local {kura} {disk}\n")
        env = dict(os.environ, PAUSE_AT=op, PATH=f"{base}:{os.environ['PATH']}")
        with sp.Popen([kura, "migrate", catalog, "--cold-secs=0", "--min-mib=0"], env=env) as proc:
            try:
                wait_for(lambda: (base / "paused").exists() or proc.poll() is not None)
                assert proc.poll() is None
                assert (catalog / "moving").is_file()
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=5)
        wait_for(lambda: all((base / f"{i}.done").exists() for i in [s, h]))
        config.write_text(f"{s} ssd 100 0 - - - {flash}\n{h} hdd 80 0 - - - {disk}\n")
        if protected:
            # Recover exclusively from the replicated metadata, including
            # the move that was in flight when the writer was terminated.
            catalog = base / "rebuilt"
            run("restore", catalog, config)
            assert (catalog / "moving").is_file()
        expected = h if op == "RETIRE" else s
        assert run("list", catalog).split()[0] == expected
        run("migrate", catalog)  # recovery only, test file below default size
        assert not (catalog / "moving").exists()
        run("get", catalog, src.name, base / "restored")
        assert (base / "restored").read_bytes() == data
        files = [f for d in (flash, disk) for f in d.iterdir() if f.name not in (".kura-id", ".kura-catalog")]
        assert len(files) == 1
        assert files[0].parent == (disk if expected == h else flash)
        assert hashlib.sha256(files[0].read_bytes()).digest() == hashlib.sha256(data).digest()
        print(f"SIGKILL before {op} ({protected=}): one verified copy on {files[0].parent.name}")


if __name__ == "__main__":
    for step in ("COMMIT", "CHECK", "RETIRE"):
        for protected in (False, True):
            exercise(Path(sys.argv[1]).resolve(), step, protected)
