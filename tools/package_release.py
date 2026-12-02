"""Create the same release archives locally and on native GitHub runners."""
import argparse
import hashlib
from pathlib import Path
import zipfile


ROOT = Path(__file__).resolve().parents[1]
PLATFORMS = ("linux-x64", "windows-x64", "macos-arm64", "macos-x64", "cyd-esp32")


DESKTOP_PROGRAMS = ("kura-fetch", "kura-object", "kura-probe")
FIRMWARE_DOCS = ("cyd-firmware.md", "node-api.md", "object-protocol.md",
                 "images/cyd-traffic.png", "images/cyd-details.png")


def desktop_suffix(platform):
    return ".exe" if platform.startswith("windows") else ""


def required_files(platform):
    if platform == "cyd-esp32":
        return {"kura-cyd-node.bin", "kura-cyd-probe.bin", *FIRMWARE_DOCS, "SHA256SUMS"}
    return {"README.txt", "udp-client.md", "object-protocol.md", "SHA256SUMS",
            *(program + desktop_suffix(platform) for program in DESKTOP_PROGRAMS)}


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
        for doc in FIRMWARE_DOCS:
            entries[doc] = (ROOT / "docs" / doc).read_bytes()
        # Keep the source repository's extensive benchmark links accessible.
        entries["cyd-firmware.md"] = entries["cyd-firmware.md"].replace(
            b"](rust-backend.md)", b"](https://github.com/shiftz300/kura/blob/main/docs/rust-backend.md)"
        )
    else:
        suffix = desktop_suffix(platform)
        for program in DESKTOP_PROGRAMS:
            name = program + suffix
            entries[name] = (ROOT / "target/release" / name).read_bytes()
            executables.add(name)
        for doc in ("udp-client.md", "object-protocol.md"):
            entries[doc] = (ROOT / "docs" / doc).read_bytes()
        login = (
            "$env:KURA_OBJECT_KEY = [System.Net.NetworkCredential]::new('', (Read-Host 'Session key' -AsSecureString)).Password"
            if suffix else "read -rs KURA_OBJECT_KEY && export KURA_OBJECT_KEY"
        )
        shell = "PowerShell" if suffix else "Bash or zsh"
        logout = "Remove-Item Env:KURA_OBJECT_KEY" if suffix else "unset KURA_OBJECT_KEY"
        prefix = ".\\" if suffix else "./"
        entries["README.txt"] = (
            f"Kura desktop tools ({platform})\n\n"
            f"Download the node's published file into a new local file:\n"
            f"  {prefix}kura-fetch{suffix} 192.168.4.1:9042 recording.wav\n"
            f"Use the UDP address shown by your node. See udp-client.md for SHA-256 verification.\n\n"
            "Store and retrieve an object\n"
            "  Connect to USB serial at 115200 baud and send objects. Join Kura-CYD using the WPA2\n"
            "  passphrase printed on USB. Use the IP and port printed in OBJECT_READY below.\n"
            f"  In {shell}, run the next command, paste the 64 hex digits after key= and press Enter.\n"
            f"  {login}\n"
            f"  {prefix}kura-object{suffix} 192.168.4.1:9042 put recording input.wav\n"
            f"  {prefix}kura-object{suffix} 192.168.4.1:9042 stat recording\n"
            f"  {prefix}kura-object{suffix} 192.168.4.1:9042 get recording verified.wav\n"
            "  The download needs a new local filename. Send stop on USB when finished.\n"
            f"  {logout}\n"
            "  Starting a new object service issues a fresh session key. See object-protocol.md.\n\n"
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
    for platform in PLATFORMS:
        name = f"kura-{platform}.zip"
        with zipfile.ZipFile(output / name) as archive:
            files = archive.namelist()
            if len(files) != len(set(files)) or set(files) != required_files(platform):
                raise ValueError(f"unexpected contents in {name}: {files}")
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
