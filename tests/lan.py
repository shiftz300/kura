"""Run against two explicitly supplied scratch parents, via existing SSH aliases.

Example: python3 tests/lan.py fast-node /data/test slow-node /data/test
Both hosts need python3. Only isolated, temporary subdirectories are used.
"""
import argparse
import hashlib
import os
import shlex
import statistics
import subprocess as sp
import tempfile
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path

MIB = 1 << 20
REMOTE = r"""
import os, subprocess, sys, tempfile, time
from pathlib import Path
parent, length = sys.argv[1:]
assert Path(parent).is_absolute() and os.access(parent, os.W_OK)
with tempfile.TemporaryDirectory(prefix="kura-lan-", dir=parent) as name:
    root = Path(name)
    b = root / "kura"
    with b.open("xb") as f:
        payload = sys.stdin.buffer.read(int(length))
        assert len(payload) == int(length)
        f.write(payload)
    b.chmod(0o700)
    volume = root / "vol"
    node = subprocess.check_output([b, "init", volume], text=True).strip()
    print(root, node, flush=True)
    try:
        for raw in sys.stdin.buffer:
            op = raw.decode().strip()
            if op == "END":
                break
            if op == "FILES":
                print(" ".join(sorted(p.name for p in volume.iterdir() if p.name != ".kura-id")), flush=True)
            elif op == "LOCAL":
                buf = os.urandom(1024*1024)
                with tempfile.TemporaryFile(dir=root) as f:
                    start = time.monotonic()
                    for _ in range(32):
                        f.write(buf)
                    f.flush()
                    os.fsync(f.fileno())
                    elapsed = time.monotonic() - start
                    f.seek(0)
                    for _ in range(32):
                        assert f.read(len(buf)) == buf
                    print(32 * len(buf) / 1e6 / elapsed, flush=True)
            elif op == "FS":
                print(subprocess.check_output(["findmnt","-T",root,"-no","SOURCE,FSTYPE"],text=True).strip(),flush=True)
            else:
                raise ValueError(op)
    finally:
        print("finished", flush=True)
"""


def query(proc, op):
    proc.stdin.write((op + "\n").encode())
    proc.stdin.flush()
    data = proc.stdout.readline()
    if not data:
        raise RuntimeError(f"node lost during {op}")
    return data.decode().strip()


@contextmanager
def node(host, parent, build=Path("target")):
    if not host or host.startswith("-") or not all(c.isalnum() or c in "._-" for c in host):
        raise ValueError("use an SSH config alias")
    ssh = ["ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oConnectTimeout=5", host]
    arch = sp.check_output(ssh + ["uname -m"], timeout=15, text=True).strip()
    assert arch in {"x86_64", "aarch64"}
    binary = (build / f"{arch}-unknown-linux-musl/release/kura").read_bytes()
    with sp.Popen(ssh + [shlex.join(["python3", "-c", REMOTE, parent, str(len(binary))])],
                  stdin=sp.PIPE, stdout=sp.PIPE) as p:
        try:
            p.stdin.write(binary)
            p.stdin.flush()
            root, volume = p.stdout.readline().decode().split()
            assert volume.isdecimal()
            print(host, arch, query(p, "FS"), "temporary", root)
            yield p, root, volume
        finally:
            if p.poll() is None:
                p.stdin.close()
            if p.wait(timeout=30):
                raise RuntimeError(f"{host}: scratch worker failed")
            print(host, "scratch removed")


def compare_reuse(run, root, idx):
    # Same four payloads and destinations, alternating order between rounds.
    names = [f"tiny-{idx}-{i}" for i in range(4)]
    for name in names:
        (root / name).write_bytes(os.urandom(4096))
    run("put", "90", *names)
    one, many = [], []
    for seq in range(3):
        for batch in ([False, True] if seq % 2 == 0 else [True, False]):
            pairs = [(n, n+"-out") for n in names]
            if batch:
                many.append(run("get", *(s for pair in pairs for s in pair))[0])
            else:
                one.append(sum(run("get", *pair)[0] for pair in pairs))
            for n, out in pairs:
                assert (root / n).read_bytes() == (root / out).read_bytes()
                (root / out).unlink()
    print("four 4KiB files, median s separate vs batch",
          round(statistics.median(one), 3), round(statistics.median(many), 3))


def patch_check(config, key, source):
    # Exercise the real node over SSH, including the local-copy fallback on ext4.
    vid, _, _, _, _, host, exe, volume = config.split()
    args = ["ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=5", host, exe, "serve-shared", volume, vid]
    off = 5*MIB + 73
    data = os.urandom(4096)
    payload = off.to_bytes(8,"big") + (off+len(data)).to_bytes(8,"big") + data
    old_digest = hashlib.sha256(source).hexdigest()
    output = source[:off] + data + source[off+len(data):]
    new_digest = hashlib.sha256(output).hexdigest()
    with sp.Popen(args, stdin=sp.PIPE, stdout=sp.PIPE) as p:
        assert p.stdout.readline().startswith(f"KURA5 {vid} ".encode())
        start = time.monotonic()
        command = f"PATCH {len(source)} {len(source)} {len(source)} 1 {512*MIB} {old_digest} new-version {key}"
        assert query(p, command) == "READY"
        p.stdin.write(payload)
        p.stdin.flush()
        assert p.stdout.readline().decode().strip() == hashlib.sha256(payload).hexdigest()
        reply = query(p, "COMMIT")
        assert reply.startswith("DONE ") and reply.endswith(new_digest)
        print("node patch seconds", round(time.monotonic()-start, 3))
        assert query(p, f"CHECK {old_digest} {key}") == "OK"
        assert query(p, f"GET {len(output)} new-version") == f"DATA {len(output)}"
        assert p.stdout.read(len(output)) == output
        print("verified original digest and complete patched file")


def compare_batches(args, current):
    # Same old workers for both coordinators. Alternate the order and
    # start each batch with a fresh catalog and the same seed speeds.
    previous = args.compare_build.resolve()
    with ExitStack() as resources:
        root = Path(resources.enter_context(tempfile.TemporaryDirectory()))
        config = []
        for host, parent, medium in [(args.ssd, args.ssd_parent, "ssd"),
                                     (args.hdd, args.hdd_parent, "hdd")]:
            _, remote, vid = resources.enter_context(node(host, parent, previous))
            config.append(f"{vid} {medium} 95 512 256 {host} {remote}/kura {remote}/vol\n")
        builds = {"previous": previous / "release/kura", "current": current}
        data = os.urandom(32 * MIB + 17)
        payloads = [data[:4096], data, data[::-1]] + [data[:4096]] * 4
        times = {label: [] for label in builds}
        for i in range(3):
            for label in (list(builds) if i % 2 == 0 else list(reversed(builds))):
                pool = root / f"{label}-{i}"
                pool.mkdir()
                (pool / "nodes").write_text("".join(config))
                names = [f"{label}-{i}-{j}" for j in range(len(payloads))]
                for name, payload in zip(names, payloads):
                    (pool / name).write_bytes(payload)
                t = time.monotonic()
                sp.check_output([builds[label], "put", pool, "90", *names], cwd=pool, timeout=90)
                elapsed = time.monotonic() - t
                locations = [(pool / "files" / n).read_text().split()[0] for n in names]
                assert set(locations) == {row.split()[0] for row in config}
                times[label].append(elapsed)
                print("batch", i, label, "seconds", round(elapsed, 3),
                      "SSD file count", locations.count(config[0].split()[0]), flush=True)
                pairs = [v for n in names for v in [n, n + "-out"]]
                sp.check_output([builds[label], "get", pool, *pairs], cwd=pool, timeout=90)
                for n, payload in zip(names, payloads):
                    assert (pool / (n + "-out")).read_bytes() == payload
                    (pool / n).unlink()
                    (pool / (n + "-out")).unlink()
        for label, samples in times.items():
            print(label, "mixed MB/s median",
                  round(sum(map(len, payloads)) / 1e6 / statistics.median(samples), 2))


def main():
    a = argparse.ArgumentParser(description=__doc__)
    for name in ["ssd", "ssd_parent", "hdd", "hdd_parent"]:
        a.add_argument(name)
    a.add_argument("--compare-build", type=Path, help="KURA3 target directory for a paired batch test")
    args = a.parse_args()
    kura = Path("target/release/kura").resolve()
    if args.compare_build:
        return compare_batches(args, kura)
    with ExitStack() as resources:
        root = Path(resources.enter_context(tempfile.TemporaryDirectory()))
        pool = root / "catalog"
        pool.mkdir()
        nodes, configs = [], []
        for host, parent, medium in [(args.ssd, args.ssd_parent, "ssd"), (args.hdd, args.hdd_parent, "hdd")]:
            proc, remote, vid = resources.enter_context(node(host, parent))
            nodes.append(proc)
            configs.append(f"{vid} {medium} 95 512 256 {host} {remote}/kura {remote}/vol\n")
            print(host, "local 33.55 MB with fsync, MB/s", [round(float(query(proc, "LOCAL")), 2) for _ in range(3)])

        def run(cmd, *argv):
            start = time.monotonic()
            text = sp.check_output([kura, cmd, pool, *argv], cwd=root, timeout=120, text=True)
            elapsed = time.monotonic() - start
            print(cmd, round(elapsed, 3), "s", text.strip())
            return elapsed, text

        conf = pool / "nodes"
        data = os.urandom(32 * MIB + 17)
        digest = hashlib.sha256(data).hexdigest()
        for idx, line in enumerate(configs):
            conf.write_text(line)
            rates, uploads, gets = [], [], []
            for seq in range(3):
                name = f"sample-{idx}-{seq}"
                (root / name).write_bytes(data)
                elapsed, text = run("put", "90", name)
                uploads.append(len(data) / 1e6 / elapsed)
                fields = dict(pair.split("=", 1) for pair in text.split()[1:])
                assert fields["id"] == line.split()[0] and fields["sha256"] == digest
                rates.append(len(data) / int(fields["total_us"]))
                elapsed, _ = run("get", name, "export")
                gets.append(len(data) / 1e6 / elapsed)
                assert (root / "export").read_bytes() == data
                (root / "export").unlink()
                (root / name).unlink()
            learned = (pool / "stats" / line.split()[0]).read_text().split()[3]
            assert f"Bps={learned} " in run("status")[1]
            print(line.split()[1], "median MB/s put(session), put(wall), get(wall)",
                  round(statistics.median(rates), 2), round(statistics.median(uploads), 2),
                  round(statistics.median(gets), 2))

            compare_reuse(run,root,idx)
            patch_check(line, f"sample-{idx}-0", data)

        conf.write_text("".join(configs))
        assert "sample-0-0" in query(nodes[0], "FILES")
        run("migrate", "--min-mib=1", "--cold-secs=0")
        records = run("list")[1].splitlines()
        moved = [r.split("\t") for r in records if r.startswith(configs[1].split()[0]+"\t") and "sample-0-" in r]
        assert len(moved) == 1
        name = moved[0][-1]
        assert name not in query(nodes[0], "FILES").split()
        assert (pool / "files" / name).read_text().split()[3] in query(nodes[1], "FILES").split()
        assert not (pool / "moving").exists()
        run("get", name, "restored")
        assert (root / "restored").read_bytes() == data
        print("round trips, history, migration, cleanup and digest verified")
        # Both volumes are eligible now. Observe actual policy decisions
        # without assuming that a 50/50 split will minimize completion time.
        batch = {"small": data[:4096], "first": data, "second": data[::-1]}
        for name, payload in batch.items():
            (root / name).write_bytes(payload)
        elapsed, _ = run("put", "90", *batch)
        print("mixed batch wall MB/s", round(sum(map(len, batch.values())) / 1e6 / elapsed, 2))
        for name, payload in batch.items():
            run("get", name, "out-" + name)
            assert (root / ("out-" + name)).read_bytes() == payload
        print("mixed batch verified")


if __name__ == "__main__":
    main()
