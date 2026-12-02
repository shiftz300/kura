"""Create the same release archives locally and on native GitHub runners."""
import argparse
import hashlib
from pathlib import Path
import zipfile


ROOT = Path(__file__).resolve().parents[1]
PLATFORMS = ("linux-x64", "windows-x64", "macos-arm64", "macos-x64", "cyd-esp32")


def sums(entries):
    return "".join(
        f"{hashlib.sha256(data).hexdigest()}  {name}\n"
        for name, data in sorted(entries.items())
    ).encode("ascii")


def package(platform, output):
    output.mkdir(parents=True, exist_ok=True)
    entries = {}
    executables = set()
    if platform == "cyd-esp32":
        firmware = {
            "kura-cyd-node.bin": ROOT / "firmware/cyd-node/.pio/build/cyd_monitor/firmware.bin",
            "kura-cyd-probe.bin": ROOT / "boards/cyd/target/xtensa-esp32-none-elf/release/kura-cyd.bin",
        }
        for name, path in firmware.items():
            data = path.read_bytes()
            if data[:1] != b"\xe9" or not 24 < len(data) <= 0x300000:
                raise ValueError(f"invalid ESP32 app image: {path}")
            entries[name] = data
        for doc in ("cyd-firmware.md", "node-api.md", "images/cyd-traffic.png", "images/cyd-details.png"):
            entries[doc] = (ROOT / "docs" / doc).read_bytes()
        # Keep the source repository's extensive benchmark links accessible.
        entries["cyd-firmware.md"] = entries["cyd-firmware.md"].replace(
            b"](rust-backend.md)", b"](https://github.com/shiftz300/kura/blob/main/docs/rust-backend.md)"
        )
    else:
        suffix = ".exe" if platform.startswith("windows") else ""
        for program in ("kura-fetch", "kura-probe"):
            name = program + suffix
            entries[name] = (ROOT / "target/release" / name).read_bytes()
            executables.add(name)
        entries["udp-client.md"] = (ROOT / "docs/udp-client.md").read_bytes()
        prefix = ".\\" if suffix else "./"
        entries["README.txt"] = (
            f"Kura desktop tools ({platform})\n\n"
            f"Download the node's published file into a new local file:\n"
            f"  {prefix}kura-fetch{suffix} 192.168.4.1:9042 recording.wav\n"
            f"Use the UDP address shown by your node. See udp-client.md for SHA-256 verification.\n\n"
            f"Benchmark a local directory with a disposable 8 MiB file:\n"
            f"  {prefix}kura-probe{suffix} . 65536\n"
        ).encode()
    entries["SHA256SUMS"] = sums(entries)
    dest = output / f"kura-{platform}.zip"
    with zipfile.ZipFile(dest, "w") as archive:
        for name, data in sorted(entries.items()):
            # ZipInfo's fixed date and explicit Unix mode also apply on Windows runners.
            info = zipfile.ZipInfo(name)
            info.create_system = 3
            info.external_attr = (0o100755 if name in executables else 0o100644) << 16
            archive.writestr(info, data, compress_type=zipfile.ZIP_DEFLATED)
    print(dest)


def collect(output):
    names = {f"kura-{p}.zip" for p in PLATFORMS}
    actual = {p.name for p in output.iterdir() if p.name != "SHA256SUMS"}
    if names != actual:
        raise ValueError(f"package mismatch: missing={names-actual}, unexpected={actual-names}")
    for name in names:
        with zipfile.ZipFile(output / name) as archive:
            data = {n: archive.read(n) for n in archive.namelist() if n != "SHA256SUMS"}
            if sums(data) != archive.read("SHA256SUMS"):
                raise ValueError(f"checksum mismatch in {name}")
    (output / "SHA256SUMS").write_bytes(sums({n: (output/n).read_bytes() for n in names}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=(*PLATFORMS, "collect"))
    parser.add_argument("--output", type=Path, default=ROOT/"dist")
    args = parser.parse_args()
    if args.platform == "collect":
        collect(args.output)
    else:
        package(args.platform, args.output)
