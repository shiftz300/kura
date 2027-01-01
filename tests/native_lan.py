"""Test a temporary mutually authenticated endpoint over a real LAN.

Example: python3 tests/native_lan.py fast-node /test slow-node /test
Uses SSH to provision scratch directories. No system services or shared keys.
The second host listens on the address of its SSH connection for this test.
"""
import argparse
import hashlib
import ipaddress
import os
from pathlib import Path
import shlex
import statistics
import subprocess as sp
import tempfile
import time
from contextlib import ExitStack, contextmanager
from lan import MIB, node, query

SSH = ["ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=5"]


def remote(host, root, script, *args, timeout=120):
    return sp.check_output(SSH + [host, shlex.join(["python3", "-c", script, root, *args])],
                           text=True, timeout=timeout).strip()


SERVER = r"""
from pathlib import Path
import os, subprocess as sp, sys
root = Path(sys.argv[1])
kura = root/'kura'
identity = root/'node-id'
if not identity.exists():
    sp.check_output([kura, "identity", identity])
peer = root/'trusted-client.der'
peer.write_bytes(bytes.fromhex(sys.stdin.readline().strip()))
ip = os.environ["SSH_CONNECTION"].split()[2]
addr = ("[" + ip + "]" if ":" in ip else ip) + ":0"
proc = sp.Popen([kura,"listen",root/'vol',addr,identity,peer],stdout=sp.PIPE,text=True)
try:
    banner = proc.stdout.readline().strip()
    assert banner.startswith("LISTEN "), banner
    print(banner, (identity/'cert.der').read_bytes().hex(), flush=True)
    sys.stdin.readline()
    stats=Path(f"/proc/{proc.pid}/status").read_text().splitlines()
    print("listener", *[line for line in stats if line.startswith(("VmRSS:","VmHWM:"))],flush=True)
finally:
    proc.terminate()
    proc.wait(timeout=15)
    print("listener closed",flush=True)
"""


@contextmanager
def listening(host, root, vol, client_cert):
    cmd = SSH + [host, shlex.join(["python3", "-c", SERVER, root])]
    with sp.Popen(cmd, stdin=sp.PIPE, stdout=sp.PIPE, text=True) as p:
        try:
            p.stdin.write(client_cert + "\n")
            p.stdin.flush()
            hello = p.stdout.readline().split()
            assert len(hello) == 4 and hello[0] == "LISTEN" and hello[2] == vol, hello
            yield hello[1], hello[3]
        finally:
            p.stdin.close()
            assert p.wait(timeout=20) == 0, "listener failed to stop"
            print(p.stdout.read().strip())


def compare(host, root, vol):
    kura = Path("target/release/kura").resolve()
    with tempfile.TemporaryDirectory() as scratch:
        d = Path(scratch)
        identity = d / "identity"
        sp.check_output([kura, "identity", identity])
        crt = (identity / "cert.der").read_bytes().hex()
        with listening(host, root, vol, crt) as (addr, server_cert):
            peer = d / "server.der"
            peer.write_bytes(bytes.fromhex(server_cert))
            rows = {
                "ssh": f"{host} {root}/kura {root}/vol",
                "tls": f"tls://{addr} {identity} {peer}",
            }
            for tag, endpoint in rows.items():
                pool = d / tag
                pool.mkdir()
                (pool / 'nodes').write_text(f"{vol} hdd 90 512 256 {endpoint}\n")

            def run(tag, op, *args):
                start = time.monotonic()
                out = sp.check_output([kura, op, d/tag, *args], cwd=d, text=True, timeout=90)
                elapsed = time.monotonic() - start
                return elapsed, out

            for tag in rows:
                print(tag, run(tag, "status")[1].strip())
            for length in [4096, 32*MIB+17]:
                data = os.urandom(length)
                digest = hashlib.sha256(data).hexdigest()
                times = {tag: [] for tag in rows}
                for i in range(3):
                    for tag in (list(rows) if i % 2 == 0 else list(reversed(rows))):
                        name = f"{tag}-{length}-{i}"
                        (d/name).write_bytes(data)
                        put, details = run(tag, "put", "90", name)
                        fields = dict(part.split("=", 1) for part in details.split()[1:])
                        assert fields["sha256"] == digest and fields["id"] == vol
                        get, _ = run(tag, "get", name, "result")
                        assert (d/"result").read_bytes() == data
                        (d/"result").unlink()
                        (d/name).unlink()
                        times[tag].append([put, get, int(fields["transfer_us"])/1e6,
                                           int(fields["sync_us"])/1e6])
                for tag, samples in times.items():
                    values = [round(statistics.median(column)*1000, 2) for column in zip(*samples)]
                    print(tag, length, "ms median put/get/transfer/sync", values, flush=True)
                    print("  seconds per round", samples)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("fast", "fast_parent", "slow", "slow_parent"):
        parser.add_argument(name)
    parser.add_argument("--only", choices=("compare", "mount", "batch", "tracks"))
    parser.add_argument("--against", type=Path, help="previous target directory for --only tracks")
    parser.add_argument("--rounds", type=int, help="passes per mount build for --only tracks")
    a = parser.parse_args()
    if a.only != "tracks" and (a.against or a.rounds is not None):
        parser.error("--against and --rounds require --only tracks")
    if a.rounds is not None and a.rounds < 1:
        parser.error("expected at least one round")
    with node(a.slow, a.slow_parent) as (worker, remote_dir, vol):
        ip = remote(a.slow, remote_dir, "import os;print(os.environ['SSH_CONNECTION'].split()[2])")
        assert ipaddress.ip_address(ip).is_private, "use a private LAN address"
        if a.only in (None, "compare"):
            compare(a.slow, remote_dir, vol)
        if a.only != "compare":
            prior = set(query(worker, "FILES").split())
            with node(a.fast, a.fast_parent) as (_, d, fast_id):
                key = remote(a.fast, d, CREATE, timeout=15)
                with listening(a.slow, remote_dir, vol, key) as (addr, peer):
                    if a.only == "tracks":
                        rounds = a.rounds or 3
                        with ExitStack() as stack:
                            prior_client = []
                            if a.against:
                                _, old, _ = stack.enter_context(node(a.fast, a.fast_parent, a.against))
                                prior_client.append(old)
                            print(remote(a.fast, d, TRACKS, vol, addr, peer, str(rounds),
                                         *prior_client, timeout=120 + 120*rounds))
                        return
                    if a.only == "batch":
                        print(remote(a.fast, d, BATCH, fast_id, vol, addr, peer, timeout=240))
                        return
                    print(remote(a.fast, d, MOUNT, fast_id, vol, addr, peer))
            assert set(query(worker, "FILES").split()) == prior, "retained old HDD version"
            print("one final version, no HDD leftovers")

CREATE = r"""
from pathlib import Path
import subprocess as sp, sys
d=Path(sys.argv[1])
sp.check_output([d/'kura','identity',d/'client'])
print((d/'client/cert.der').read_bytes().hex())
"""

BATCH = r"""
from pathlib import Path
import os, shutil, statistics, subprocess as sp, sys, tempfile, time
base = Path(sys.argv[1])
s, h, addr, peer = sys.argv[2:]
kura = base / "kura"
(base / "peer.der").write_bytes(bytes.fromhex(peer))
ssd = f"{s} ssd 250 512 512 - - {base}/vol\n"
hdd = f"{h} hdd 40 512 512 tls://{addr} {base}/client {base}/peer.der\n"
size = 16 * (1 << 20) + 17
payload = os.urandom(size)
src = base / "original"
src.write_bytes(payload)
cases = {
    "ssd-sha": (6, ssd, []),
    "ssd-b3": (6, ssd, ["--blake3"]),
    "mixed-b3": (6, ssd + hdd, ["--blake3"]),
    "long-b3": (12, ssd + hdd, ["--blake3"]),
}
assert shutil.disk_usage(base).free > (3 << 30)
assert shutil.disk_usage("/dev/shm").free > (512 << 20)
rates = {key: [] for key in cases}
for i in range(3):
    order = list(cases)
    if i % 2: order.reverse()
    for label in order:
        count, config, flags = cases[label]
        pool = base / f"{label}-{i}"
        pool.mkdir()
        (pool / "nodes").write_text(config)
        names = [f"{label}-{i}-{j}" for j in range(count)]
        for n in names:
            os.link(src, pool / n)
        names.append(f"{label}-{i}-tail")
        (pool / names[-1]).write_bytes(payload[:4096])
        start = time.monotonic()
        sp.check_output([kura, "put", *flags, pool, "90", *names], cwd=pool, timeout=90)
        elapsed = time.monotonic() - start
        loc = [(pool / "files" / n).read_text().split()[0] for n in names]
        assert loc[-1] == s
        rate = (count * size + 4096) / 1e6 / elapsed
        rates[label].append(rate)
        print(label, i, "MB/s", round(rate,2), "file placement",
              "".join("S" if vol == s else "H" for vol in loc))
        # Read back to tmpfs so checking does not rewrite the SSD dataset.
        with tempfile.TemporaryDirectory(dir="/dev/shm", prefix="kura-check-") as out:
            dest = Path(out)
            pairs = [v for name in names for v in (name, dest / name)]
            sp.check_output([kura, "get", pool, *pairs], timeout=90)
            for n in names:
                assert (dest / n).read_bytes() == (payload[:4096] if n == names[-1] else payload)
for key, samples in rates.items():
    print(key, "median MB/s", round(statistics.median(samples),2))
print("all exports match, small tails on SSD")
"""

MOUNT = r"""
from pathlib import Path
import hashlib, os, subprocess as sp, sys, time
root = Path(sys.argv[1])
s,h,addr,peer=sys.argv[2:]
kura=root/"kura"
catalog=root/"catalog"
mount=root/"mnt"
catalog.mkdir()
mount.mkdir()
(root/'peer.der').write_bytes(bytes.fromhex(peer))
(catalog/'nodes').write_text(f"{s} ssd 250 512 512 - - {root}/vol\n{h} hdd 10 512 512 tls://{addr} {root}/client {root}/peer.der\n")
def run(cmd,*args):
    return sp.check_output([kura,cmd,catalog,*args],text=True,timeout=30).strip()
print(run("status"))
p=sp.Popen([kura,"mount",catalog,mount,"--cold-secs=0","--min-mib=4","--interval-secs=1"])
def wait(check):
    for _ in range(300):
        assert p.poll() is None
        if check(): return
        time.sleep(.1)
    raise TimeoutError("volume condition timed out")
try:
    wait(mount.is_mount)
    data=bytearray(os.urandom(16*1024*1024+31))
    path=mount/"large"
    def entry():
        return (catalog/"files"/"large").read_text().split()
    with path.open("w+b",buffering=0) as f:
        f.write(data)
        os.fsync(f.fileno())
        assert entry()[0]==s and entry()[2].startswith("b3:")
        source=entry()[3]
        time.sleep(2.1)
        assert entry()[0]==s
    wait(lambda:entry()[0]==h and not (catalog/"moving").exists())
    assert not (root/'vol'/source).exists()
    rates=[]
    for _ in range(3):
        t=time.monotonic()
        assert path.read_bytes()==data
        rates.append(round(len(data)/1e6/(time.monotonic()-t),2))
    print("native remote read MB/s",rates)
    with path.open("rb", buffering=0) as f:
        for start in [0,4096,8192,13245,7*1024*1024,16384,len(data)-100,33]:
            f.seek(start)
            assert f.read(4096)==data[start:start+4096]
    edits=[]
    for i in range(3):
        off=300000*i+632
        sample=os.urandom(4096)
        data[off:off+4096]=sample
        start=time.monotonic()
        with path.open("r+b",buffering=0) as f:
            f.seek(off)
            f.write(sample)
            os.fsync(f.fileno())
        edits.append(round(time.monotonic()-start,3))
        assert entry()[0]==h and path.read_bytes()==data
    print("HDD 4KiB fsync seconds",edits)
finally:
    if mount.is_mount():
        sp.run(["fusermount3","-u",mount],check=True,timeout=10)
    if p.wait(timeout=30)!=0: raise RuntimeError("mount failed")
run("get","large",root/"restored")
assert (root/"restored").read_bytes()==data
print("native FUSE SSD-to-HDD background move and edited export verified")
p=sp.Popen([kura,"mount",catalog,mount,"--promote-mib=32","--cold-secs=600","--interval-secs=60"])
try:
    wait(mount.is_mount)
    def patch(f,i):
        off=700000*i+4321
        sample=os.urandom(4096)
        data[off:off+4096]=sample
        f.seek(off)
        f.write(sample)
        os.fsync(f.fileno())
    with path.open("r+b",buffering=0) as f:
        patch(f,1)
    assert entry()[0]==h
    with path.open("r+b",buffering=0) as f:
        patch(f,2)
        time.sleep(.25)
        assert entry()[0]==h and not (catalog/"moving").exists()
        f.seek(0)
        assert f.read()==data
    t=time.monotonic()
    wait(lambda:entry()[0]==s and not (catalog/"moving").exists())
    print("HDD to SSD promotion seconds",round(time.monotonic()-t,3))
    assert path.read_bytes()==data
    times=[]
    for i in range(3,8):
        t=time.monotonic()
        with path.open("r+b",buffering=0) as f:
            patch(f,i)
        times.append(round((time.monotonic()-t)*1000,2))
        assert entry()[0]==s and path.read_bytes()==data
    print("promoted SSD 4KiB fsync ms",times)
    stats=Path(f"/proc/{p.pid}/status").read_text().splitlines()
    print("mount", *[line for line in stats if line.startswith(("VmRSS:","VmHWM:"))],flush=True)
finally:
    if mount.is_mount():
        sp.run(["fusermount3","-u",mount],check=True,timeout=10)
    if p.wait(timeout=30)!=0: raise RuntimeError("mount failed")
run("get","large",root/"edited")
assert (root/"edited").read_bytes()==data
assert sorted(x.name for x in (root/"vol").iterdir())==sorted([".kura-id",entry()[3]])
print("promotion, active-file guard and final export verified")
"""

# The Linux mount reads immutable files from the same TLS volume on every
# pass. Alternating clients keeps file placement and the worker constant.
TRACKS = r"""
from contextlib import ExitStack
from pathlib import Path
import hashlib, json, os, random, subprocess as sp, sys, time
root = Path(sys.argv[1])
vol, addr, peer, rounds, *previous = sys.argv[2:]
catalog, mount = root/"tracks", root/"mounted"
catalog.mkdir()
mount.mkdir()
(root/"peer.der").write_bytes(bytes.fromhex(peer))
(catalog/"nodes").write_text(f"{vol} hdd 40MB/s 512 512 tls://{addr} {root}/client {root}/peer.der\n")
versions = {"new": root/"kura"}
if previous:
    versions["base"] = Path(previous[0])/"kura"

rng = random.Random(679)
names = [f"track-{i}.wav" for i in range(8)] + ["video.mov"]
sizes = [(8 << 20) + 37] * 8 + [(64 << 20) + 37]
hashes = {}
for name, size in zip(names, sizes):
    digest = hashlib.sha256()
    with (root/name).open("xb") as f:
        for pos in range(0, size, 1 << 20):
            data = rng.randbytes(min(1 << 20, size - pos))
            digest.update(data)
            f.write(data)
    hashes[name] = digest.digest()
sp.check_output([root/"kura", "put", "--blake3", catalog, "115MB/s", *names],
                cwd=root, timeout=90)
for name in names:
    (root/name).unlink()

def read_files(selection, size, chunk):
    with ExitStack() as stack:
        files = [stack.enter_context((mount/x).open("rb", buffering=0)) for x in selection]
        digests = [hashlib.sha256() for _ in files]
        waits = []
        start = time.monotonic()
        for pos in range(0, size, chunk):
            t = time.monotonic()
            for f, digest in zip(files, digests):
                block = f.read(chunk)
                assert len(block) == min(size-pos, chunk)
                digest.update(block)
            waits.append((time.monotonic()-t)*1000)
        elapsed = time.monotonic()-start
        assert [d.digest() for d in digests] == [hashes[n] for n in selection]
        waits.sort()
        total = len(files)*size
        return dict(tracks=len(files), chunk=chunk, bytes=total, seconds=round(elapsed, 5),
                    MB_s=round(total/elapsed/1e6, 2),
                    round_p95_ms=round(waits[(len(waits)*95-1)//100], 3),
                    round_p99_ms=round(waits[(len(waits)*99-1)//100], 3),
                    round_max_ms=round(waits[-1], 3))

for trial in range(int(rounds)):
    order = list(versions)
    if trial % 2 == 0:
        order.reverse()
    for label in order:
        p = sp.Popen([versions[label], "mount", catalog, mount, "--interval-secs=0"])
        try:
            for _ in range(200):
                if mount.is_mount():
                    break
                assert p.poll() is None
                time.sleep(.05)
            else:
                raise TimeoutError("mount failed")
            # Warm the server cache outside the timed interval.
            for name, size in zip(names, sizes):
                read_files([name], size, 1 << 20)
            for n, chunk in [(1, 128 << 10), (2, 4096), (4, 24 << 10), (8, 24 << 10)]:
                result = read_files(names[:n], sizes[0], chunk)
                print(json.dumps(dict(build=label, trial=trial, **result)), flush=True)
            result = read_files(names[-1:], sizes[-1], 128 << 10)
            print(json.dumps(dict(build=label, trial=trial, **result)), flush=True)
            stats = Path(f"/proc/{p.pid}/status").read_text().splitlines()
            peak = next(int(x.split()[1]) for x in stats if x.startswith("VmHWM:"))
            print(label, trial, "mount peak RSS MB", round(peak*1024/1e6, 2))
        finally:
            if mount.is_mount():
                sp.run(["fusermount3", "-u", mount], check=True, timeout=10)
            if p.wait(timeout=20):
                raise RuntimeError("mount did not exit cleanly")
print("interleaved reads verified")
"""


if __name__ == "__main__":
    main()
