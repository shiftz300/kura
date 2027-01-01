"""End-to-end Kura client benchmark. Two isolated real volumes, no live inputs.

Run from a Mac checkout. The node helpers create and remove dedicated temporary
directories on the two Linux filesystems. Report payload rates in MB/s including process
startup, connections, checksums, sync and publication. The extra client SHA-256
comparison and per-file cache eviction requests are outside the timed interval.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from functools import lru_cache
import hashlib
import ipaddress
import json
import math
import os
from pathlib import Path
import random
import resource
import shutil
import statistics
import subprocess as sp
import tempfile
import threading
import time

from lan import MIB, node, query
from lan_bandwidth import measure
from native_lan import listening, remote

COLD = r"""
import os, sys
from pathlib import Path
volume = Path(sys.argv[1])/'vol'
n = 0
for f in volume.iterdir():
    if not f.name.startswith(sys.argv[2]): continue
    with f.open('rb') as src:
        os.posix_fadvise(src.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    n += 1
print(n)
"""

INFO = r"""
import json, os, shutil, sys
print(json.dumps([os.environ["SSH_CONNECTION"].split()[2],shutil.disk_usage(sys.argv[1]).free]))
"""


@lru_cache(maxsize=None)
def manifest(case):
    rng = random.Random(2921)
    if case == "source":
        # Use only sizes, never the contents or paths of local source files.
        tree = sp.check_output(["git", "ls-tree", "-rl", "9583adf901dbfceb4021b9b2b4f290ba196ed716"])
        blobs = [int(row.split(None, 4)[3]) for row in tree.splitlines() if b" blob " in row]
        if not blobs or len(blobs) > 2048:
            raise ValueError("unexpected source manifest")
        return [(f"source-{i:04}.bin", n) for i, n in enumerate(blobs)]
    if case == "video":
        return [("capture.mov", 768*MIB+4017)]
    if case == "sustained":
        return [(f"camera-{i:02}.mov", rng.randrange(128, 289)*MIB+rng.randrange(65536))
                for i in range(16)]
    if case == "bulk":
        return [(f"clip-{i:02}.mov", n*MIB+rng.randrange(4096))
                for i, n in enumerate([128, 96, 192, 144, 112, 128, 80, 144])]
    if case == "catalog":
        # A directory-ordered backup of cached contact sheets and sidecars
        # before the media originals, as produced by a sorted file walk.
        rows = [(f"preview-{i:03}.webp", rng.randrange(44*1024, 204*1024)) for i in range(256)]
        rows.extend((f"rating-{i:03}.json", rng.randrange(512, 8192)) for i in range(256))
        rows.extend((f"take-{i:02}.mov", rng.randrange(24*MIB, 61*MIB)) for i in range(8))
        return rows
    if case == "photos":
        # Keep a camera original beside its rendered copy and small sidecars.
        rows = []
        for i in range(20):
            rows.extend([
                (f"shot-{i:02}.raw", rng.randrange(11*MIB, 29*MIB)),
                (f"shot-{i:02}.jpg", rng.randrange(2*MIB, 6*MIB)),
                (f"shot-{i:02}.xmp", rng.randrange(1024, 25*1024)),
                (f"thumb-{i:02}.jpg", rng.randrange(48*1024, 224*1024)),
            ])
        return rows
    if case == "gallery":
        # An exported gallery has many more small companions per MB than
        # a camera backup. Interleave them in the order an exporter writes.
        rows = []
        for i in range(96):
            rows.extend([
                (f"image-{i:03}.jpg", rng.randrange(900_000, 4_500_000)),
                (f"preview-{i:03}.webp", rng.randrange(30_000, 130_000)),
                (f"image-{i:03}.json", rng.randrange(900, 9000)),
            ])
        return rows
    if case in ("project","duplex"):
        rows = []
        for i in range(8):
            rows.append((f"take-{i}.wav", rng.randrange(40, 73)*MIB+44))
            for j in range(2):
                rows.append((f"still-{i}-{j}.raw", rng.randrange(3, 13)*MIB+31))
            for j in range(4):
                rows.append((f"preview-{i}-{j}.jpg", rng.randrange(64*1024, 384*1024)))
            for j in range(12):
                rows.append((f"edit-{i}-{j}.json", rng.randrange(1, 32*1024)))
        return rows
    if case == "small":
        return [(f"asset-{i}.bin", rng.randrange(1, 64*1024)) for i in range(256)]
    raise ValueError(case)


def inputs(work, case):
    rng = random.Random(9001)
    result = {}
    for name, size in manifest(case):
        digest = hashlib.sha256()
        with (work / name).open("xb") as f:
            left = size
            while left:
                chunk = rng.randbytes(min(left, MIB))
                digest.update(chunk)
                f.write(chunk)
                left -= len(chunk)
        result[name] = size, digest.digest()
    return result


def verify(path, expected):
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for b in iter(lambda: f.read(MIB), b""):
            digest.update(b)
    if digest.digest() != expected:
        raise ValueError(f"bad export {path.name}")


def percentile(values, pct):
    return round(sorted(values)[max(0, math.ceil(len(values)*pct)-1)], 2)


def rate(value):
    """Pass through explicit decimal rates and legacy A/B seed values."""
    n = value.removesuffix("MB/s")
    if not n.isascii() or not n.isdecimal() or int(n) < 1:
        raise argparse.ArgumentTypeError("use a positive rate such as 100MB/s")
    return value


def mac_octets(interface, direction):
    lines = sp.check_output(["netstat", "-b", "-n", "-I", interface], text=True).splitlines()
    field = lines[0].split().index("Obytes" if direction == "put" else "Ibytes")
    for row in lines[1:]:
        values = row.split()
        if values[0] == interface and values[2].startswith("<Link#"):
            return time.monotonic(), int(values[field])
    raise ValueError("no link counters for requested Mac interface")


def timed(cmd, directory, total, interface=None):
    samples = []
    stop = threading.Event()
    if interface:
        samples.append(mac_octets(interface, cmd[1]))

        def poll():
            while not stop.wait(1):
                samples.append(mac_octets(interface, cmd[1]))

        sampler = threading.Thread(target=poll)
        sampler.start()
    cpu = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    try:
        result = sp.run(cmd, cwd=directory, capture_output=True, text=True, timeout=300)
        elapsed = time.monotonic() - start
    finally:
        if interface:
            stop.set()
            sampler.join()
            samples.append(mac_octets(interface, cmd[1]))
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if result.returncode:
        raise RuntimeError(f"{cmd[1]} exited {result.returncode} {result.stderr[-300:]}")
    if result.stderr:
        raise RuntimeError(result.stderr[-300:])
    spent = after.ru_utime+after.ru_stime-cpu.ru_utime-cpu.ru_stime
    stats = dict(seconds=round(elapsed, 4), MB_s=round(total/1e6/elapsed, 2), cpu_cores=round(spent/elapsed, 2))
    if interface and len(samples) > 6:
        # Includes headers and any unrelated traffic on this interface.
        # Payload MB/s above always uses file sizes, never these counters.
        rates = [
            round((end - begin) / 1e6 / (finish - start), 2)
            for (start, begin), (finish, end) in zip(samples, samples[5:])
            if finish - start >= 5
        ]
        stats["interface_MB"] = round((samples[-1][1]-samples[0][1])/1e6, 2)
        stats["interface_5s_MB_s"] = rates
    return stats, result.stdout


def connect(stack, args, root, build, required):
    kura = build / "release/kura"
    pool, identity = root/'pool', root/'client'
    pool.mkdir(parents=True)
    sp.check_output([kura, "identity", identity])
    public = (identity / "cert.der").read_bytes().hex()
    volumes = {}
    rows = []
    for host, parent, medium, speed, mode in [
        (args.ssd, args.ssd_dir, "ssd", args.fast_rate, args.fast_transport),
        (args.hdd, args.hdd_dir, "hdd", args.slow_rate, args.slow_transport),
    ]:
        worker, folder, vid = stack.enter_context(node(host, parent, build))
        address, free = json.loads(remote(host, folder, INFO))
        if not ipaddress.ip_address(address).is_private or free < required + 1024*MIB:
            raise ValueError("require a private address and free space for test data plus 1 GiB")
        if mode == "tls":
            addr, cert = stack.enter_context(listening(host, folder, vid, public))
            peer = root / (medium+".der")
            peer.write_bytes(bytes.fromhex(cert))
            endpoint = f"tls://{addr} {identity} {peer}"
        else:
            endpoint = f"{host} {folder}/kura {folder}/vol"
        rows.append(f"{vid} {medium} {speed} 512 - {endpoint}\n")
        volumes[vid] = (host, folder, medium, worker)
    (pool/'nodes').write_text("".join(rows))
    sp.check_output([kura, 'status', pool], timeout=30)
    return kura, pool, volumes


def overlap(ctx, root, files, names, prefix, flags, total, args, emit):
    """Back up a new project while retrieving older audio from the same pool."""
    kura, pool, volumes = ctx
    older = ["preview-0-0.jpg", "take-0.wav", "take-1.wav", "take-2.wav"]
    old_names = ["old-"+prefix+n for n in older]
    for n, original in zip(old_names, older):
        os.link(root/(prefix+original), root/n)
    rate = str(args.ingress)
    read_size = sum(files[n][0] for n in older)
    timed([kura, "put", *flags, pool, rate, *old_names], root, read_size)
    assert sum(int(remote(h, d, COLD, "old-"+prefix)) for h,d,_,_ in volumes.values()) == len(older)
    with ThreadPoolExecutor(2) as executor:
        start = time.monotonic()
        upload = executor.submit(timed,[kura,"put",*flags,pool,rate,*names],root,total)
        while not any((pool/'files'/name).is_file() for name in names[:3]):
            if upload.done():
                upload.result()
                raise RuntimeError("write ended before overlap")
            if time.monotonic()-start > 60:
                raise TimeoutError("no receipt after 60s")
            time.sleep(.02)
        pairs = [v for n in old_names for v in (n,'read-'+n)]
        then = time.monotonic()
        download = executor.submit(timed,[kura,"get",pool,*pairs],root,read_size)
        while not (root/("read-"+old_names[0])).exists() and not download.done():
            time.sleep(.01)
        first = time.monotonic()-then
        up, _ = upload.result()
        down, _ = download.result()
        elapsed = time.monotonic()-start
    assert then-start < up['seconds']
    for name, src in zip(old_names, older):
        verify(root/("read-"+name),files[src][1])
    assert not list((pool/'pending').iterdir())
    emit("duplex",dict(seconds=round(elapsed,4), upload_MB_s=up["MB_s"],download_MB_s=down["MB_s"],
                       read_bytes=read_size, first_preview_ms=round(first*1000),
                       read_seconds=down["seconds"], write_seconds=up["seconds"],
                       combined_MB_s=round((total+read_size)/elapsed/1e6,2)))
    pairs = [v for n in names for v in (n,'check-'+n)]
    timed([kura,"get",pool,*pairs],root,total)
    for name, (_, expected) in files.items():
        verify(root/("check-"+prefix+name),expected)


def exercise(ctx, work, files, prefix, label, case, i, args, record):
    kura, pool, vols = ctx
    total = sum(size for size, _ in files.values())
    meta = dict(build=label, case=case, trial=i, files=len(files), bytes=total)

    def emit(phase, stats):
        record(dict(**meta, phase=phase, **stats))

    with tempfile.TemporaryDirectory(dir=work) as scratch:
        root = Path(scratch)
        names = []
        for name in files:
            os.link(work / name, root / (prefix+name))
            names.append(prefix+name)
        flags = [] if args.sha256 else ['--blake3']
        if case == "duplex":
            return overlap(ctx, root, files, names, prefix, flags, total, args, emit)
        stats, output = timed([kura, "put", *flags, pool, str(args.ingress), *names], root, total, args.interface)
        details = [dict(v.split("=", 1) for v in row.split()[1:]) for row in output.splitlines()]
        assert len(details) == len(names)
        stats['by_volume'] = {}
        for vid, (_, _, medium, worker) in vols.items():
            rows = [r for r in details if r["id"] == vid]
            physical = set(query(worker, "FILES").split())
            assert set(r["name"] for r in rows) == {n for n in physical if n.startswith(prefix)}
            if not rows:
                continue
            stats["by_volume"][medium] = dict(
                files=len(rows), small=sum(int(r["bytes"]) <= MIB for r in rows),
                MB=round(sum(int(r["bytes"]) for r in rows) / 1e6, 2),
                sync_ms=round(sum(int(r['sync_us']) for r in rows) / 1000, 2),
                payload_ms=round(sum(int(r['transfer_us']) for r in rows) / 1000, 2))
            if args.detail:
                # A PACK prints one row per file with the same pack size.
                # Count each shared commit only once.
                widths = Counter(int(r.get("pack", 1)) for r in rows)
                assert all(width > 0 and count % width == 0 for width, count in widths.items())
                stats["by_volume"][medium]["commits"] = sum(
                    count // width for width, count in widths.items())
                stats["by_volume"][medium]["packed_files"] = len(rows) - widths[1]
                categories = {}
                for r in rows:
                    n = int(r["bytes"])
                    category = "small" if n <= MIB else "medium" if n < 32*MIB else "large"
                    categories.setdefault(category, []).append(r)
                for key, sources in categories.items():
                    group = dict(files=len(sources), MB=round(sum(int(r["bytes"]) for r in sources)/1e6, 2))
                    for phase in ("setup", "transfer", "sync"):
                        costs = [int(r[phase+"_us"])/1000 for r in sources]
                        group[phase+"_ms"] = round(sum(costs), 2)
                        group[phase+"_p95_ms"] = percentile(costs, .95)
                    stats["by_volume"][medium][key+"_costs"] = group
        assert {r["name"] for r in details} == set(names)
        assert not list((pool / "pending").iterdir())
        stats["files_sec"] = round(len(names)/stats['seconds'], 2)
        stats['large_placement'] = ''.join(vols[(pool/'files'/n).read_text().split()[0]][2][0]
                                           for n in names if (root/n).stat().st_size > MIB)
        emit("put", stats)
        phases = ["cold"] if args.cold_only else ["cold", "hot"]
        if args.compare_reads:
            phases = ["parallel", "cold"] if i % 2 else ["cold", "parallel"]
        for phase in phases:
            if phase != "hot":
                with ThreadPoolExecutor(2) as threads:
                    dropped = [threads.submit(remote, host, folder, COLD, prefix)
                               for host, folder, _, _ in vols.values()]
                    assert sum(int(job.result()) for job in dropped) == len(names)
            def retrieve(group):
                pairs = [v for n in group for v in [n, "out-"+n]]
                return timed([kura, "get", pool, *pairs], root, total, args.interface)[0]
            if phase == "parallel":
                groups = {}
                for name in names:
                    vid = (pool/'files'/name).read_text().split()[0]
                    groups.setdefault(vid, []).append(name)
                start = time.monotonic()
                with ThreadPoolExecutor(2) as threads:
                    list(threads.map(retrieve, groups.values()))
                elapsed = time.monotonic()-start
                stats = dict(seconds=round(elapsed, 4), MB_s=round(total/1e6/elapsed,2))
            else:
                stats = retrieve(names)
            stats["files_sec"] = round(len(names)/stats['seconds'], 2)
            for name, (_, expected) in files.items():
                path = root / ("out-"+prefix+name)
                verify(path, expected)
                path.unlink()
            emit(phase, stats)


def print_summary(rows):
    """Compare medians of verified operations against the relevant direction."""
    samples = {}
    for r in rows:
        if "direction" in r:
            k = ("TCP", r["direction"])
        elif r["phase"] == "duplex":
            for label in ("upload", "download", "combined"):
                samples.setdefault((r["build"], label), []).append(r[label+"_MB_s"])
            continue
        else:
            k = (r["build"], r["phase"])
        samples.setdefault(k, []).append(r["MB_s"])
    mid = {k: statistics.median(data) for k, data in samples.items()}
    for (version, op), rate in mid.items():
        ref = mid.get(("TCP", "up" if op == "put" else "down"))
        share = f" ({100*rate/ref:.0f}% of TCP)" if ref and op in ("put", "cold", "hot", "parallel") else ""
        print(f"{rows[0]['case']} {version} {op} median {rate:.2f} MB/s{share}", flush=True)


def main():
    if not __debug__:
        raise RuntimeError("validation requires Python assertions")
    p = argparse.ArgumentParser(description=__doc__)
    for name in ("ssd", "ssd_dir", "hdd", "hdd_dir"):
        p.add_argument(name)
    p.add_argument("--build", type=Path, default=Path("target"))
    p.add_argument("--against", type=Path, help="a second target directory for alternating A/B tests")
    p.add_argument("--fast-transport", choices=("ssh","tls"), default="ssh")
    p.add_argument("--slow-transport", choices=("ssh","tls"), default="tls")
    for flag, seed in [("--fast-rate", "75"), ("--slow-rate", "36"), ("--ingress", "75")]:
        p.add_argument(flag, type=rate, default=seed,
                       help="use e.g. 90MB/s with KURA5 or a legacy integer for older builds")
    p.add_argument("--rounds", type=int, default=1)
    p.add_argument("--cases", nargs="+", choices=("bulk", "project", "photos", "gallery", "catalog", "small", "video", "source", "duplex", "sustained"),
                   default=["bulk","project","small","video"])
    p.add_argument("--sha256", action="store_true")
    p.add_argument("--cold-only", action="store_true")
    p.add_argument("--detail", action="store_true", help="break down transfer and sync costs by file size")
    p.add_argument("--summary", action="store_true", help="also show median MB/s at the end of each workload")
    p.add_argument("--compare-reads", action="store_true", help="also time separate simultaneous get commands, one per volume")
    p.add_argument("--reference-seconds", type=int, default=0, help="bracket each round with TCP measurements")
    p.add_argument("--interface", help="optional Mac interface for system-wide 5-second transfer samples")
    p.add_argument("--connect-from", action="append", default=[], help="peer initiating a reference connection")
    p.add_argument("--reset-stats", action="store_true")
    args = p.parse_args()
    if args.rounds < 1 or not 0 <= args.reference_seconds <= 60:
        p.error("invalid rounds or reference duration")
    rows = []

    def record(row):
        print(json.dumps(row), flush=True)
        if args.summary:
            rows.append(row)

    def reference(case, trial, side):
        if not args.reference_seconds:
            return
        for direction in ("up", "down"):
            info = measure([args.ssd, args.hdd], 1, direction, args.reference_seconds, args.connect_from)
            record(dict(case=case, trial=trial, phase=side, **info))
    versions = {"new": args.build.resolve()}
    if args.against:
        versions["base"] = args.against.resolve()
    sizes = [sum(n for _,n in manifest(c)) * (2 if c == "duplex" else 1) for c in args.cases]
    with ExitStack() as stack:
        work = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="kura-lan-")))
        if shutil.disk_usage(work).free < 2*max(sizes) + 1024*MIB:
            raise ValueError("insufficient local scratch space")
        contexts = {k: connect(stack, args, work/k, build, sum(sizes)*args.rounds*len(versions))
                    for k, build in versions.items()}
        for seq, case in enumerate(args.cases):
            with tempfile.TemporaryDirectory(dir=work) as d:
                files = inputs(Path(d), case)
                for i in range(args.rounds):
                    reference(case, i, "before")
                    order = list(contexts)
                    if args.against and (i+seq)%2 == 0:
                        order.reverse()
                    for k in order:
                        if args.reset_stats:
                            stats = contexts[k][1]/"stats"
                            if stats.exists():
                                for f in stats.iterdir():
                                    f.unlink()
                        exercise(contexts[k], Path(d), files, f"x{seq}-{i}-", k, case, i, args, record)
                    reference(case, i, "after")
                if args.summary:
                    print_summary(rows)
                    rows.clear()


if __name__ == "__main__":
    main()
