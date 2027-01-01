"""Interrupt grouped imports and verify recovery of individual receipts."""
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile

PROXY = r"""#!/usr/bin/env python3
import os, sys, subprocess as sp
from pathlib import Path
cmd = sys.argv[-4:]
phase = os.environ['CUT']
src, dst = sys.stdin.buffer, sys.stdout.buffer

def reply(line):
    dst.write(line)
    dst.flush()

with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.DEVNULL) as child:
    reply(child.stdout.readline())
    header = src.readline()
    assert header.startswith(b'PACK ')
    count = int(header.split()[1])
    rows = [src.readline() for _ in range(count)]
    child.stdin.write(header + b''.join(rows))
    child.stdin.flush()
    reply(child.stdout.readline())
    size = sum(int(row.split()[0]) for row in rows)
    data = bytearray(src.read(size))
    assert len(data) == size
    if phase == 'corrupt':
        data[-1] ^= 1
    child.stdin.write(data)
    child.stdin.flush()
    hashes = [child.stdout.readline() for _ in rows]
    if phase == 'changed':
        Path('second').write_bytes(b'changed during upload')
    reply(b''.join(hashes))
    decision = src.readline()
    # The worker can flush staging immediately after returning its hashes,
    # but it has not received the commit decision. No key is visible yet.
    assert not any(p for p in Path(cmd[2]).iterdir() if not p.name.startswith('.'))
    assert not list(Path('files').iterdir())
    if phase in ('corrupt', 'changed'):
        assert not decision
    else:
        assert decision == b'COMMIT\n'
        for row, digest in zip(rows, hashes):
            size, name = row.decode().strip().split(' ', 1)
            assert (Path('pending')/name).read_text().split() == [cmd[3], size, digest.decode().strip()]
        if phase == 'partial':
            # Simulate an unrelated writer appearing after READY but before
            # the group commits. The second persist_noclobber must fail.
            (Path(cmd[2])/'second').write_bytes(b'foreign file')
            child.stdin.write(decision)
            child.stdin.flush()
            assert not child.stdout.readline()
        elif phase == 'after':
            child.stdin.write(decision)
            child.stdin.flush()
            assert child.stdout.readline().startswith(b'DONE ')
    child.stdin.close()
    child.wait(timeout=10)
"""


def test(kura, cut):
    with tempfile.TemporaryDirectory(prefix="kura-pack-") as work:
        d = Path(work)
        env = dict(os.environ, PATH=work+os.pathsep+os.environ['PATH'], CUT=cut)
        (d/'ssh').write_text(PROXY)
        (d/'ssh').chmod(0o700)
        (d/'kura').symlink_to(kura)

        def run(*args, success=True):
            p = sp.run([kura, *args], cwd=d, env=env, capture_output=True, timeout=30)
            assert (p.returncode == 0) == success, (args, p.stderr)
            assert b"Traceback" not in p.stderr, p.stderr
            return p.stdout.decode().strip()

        vid = run("init", "volume")
        (d/'nodes').write_text(f"{vid} ssd 100 0 - mock {d}/kura {d}/volume\n")
        items = {"first": os.urandom(32000), "second": os.urandom(75000),
                 "zero": b"", "fourth": os.urandom(3000)}
        for n, payload in items.items():
            (d/n).write_bytes(payload)
        run("put", "--blake3", ".", "90", *items, success=False)
        assert not list((d/'files').iterdir())
        pending = {f.name for f in (d/'pending').iterdir()}
        assert pending == (set(items) if cut in ("before", "partial", "after") else set())
        physical = {f.name for f in (d/'volume').iterdir()} - {".kura-id"}
        if cut == "partial":
            assert physical == {"first", "second"}
            assert (d/'volume'/'second').read_bytes() == b'foreign file'
        else:
            assert physical == (set(items) if cut == "after" else set())
        (d/'nodes').write_text(f"{vid} ssd 100 0 - - - {d}/volume\n")
        for name in pending:
            run("recover", ".", name, success=cut == "after" or (cut == "partial" and name == "first"))
        if cut == "partial":
            assert {f.name for f in (d/'files').iterdir()} == {"first"}
            assert {f.name for f in (d/'pending').iterdir()} == set(items) - {"first"}
            run("get", ".", "first", "out")
            assert (d/'out').read_bytes() == items["first"]
            assert (d/'volume'/'second').read_bytes() == b'foreign file'
        if cut == "after":
            assert not list((d/'pending').iterdir())
            run("get", ".", *[v for name in items for v in [name, name + "-out"]])
            for name, data in items.items():
                assert (d/(name+"-out")).read_bytes() == data
        if cut == "before":
            assert not list((d/'files').iterdir())
            assert {f.name for f in (d/'pending').iterdir()} == pending
        print("verified pack", cut)


if __name__ == "__main__":
    for cut in ("corrupt", "changed", "before", "partial", "after"):
        test(Path(sys.argv[1]).resolve(), cut)
