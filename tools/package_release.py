"""Create the same release archives locally and on native GitHub runners."""
import argparse
import hashlib
from pathlib import Path
import zipfile


ROOT = Path(__file__).resolve().parents[1]
PLATFORMS = ("linux-x64", "linux-arm64", "windows-x64", "macos-arm64", "macos-x64", "cyd-esp32")


DESKTOP_PROGRAMS = ("kura",)
DESKTOP_DOCS = ("udp-client.md", "object-protocol.md", "pool.md", "lan-routing.md",
                "validation.md", "results/mac-mixed-pool.csv", "results/mac-mixed-followup.csv",
                "results/interleaved-reads.csv", "results/mac-ordered-import.csv")
FIRMWARE_DOCS = ("cyd-firmware.md", "node-api.md", "object-protocol.md",
                 "images/cyd-traffic.png", "images/cyd-details.png",
                 "images/cyd-network.png", "images/cyd-keyboard.png")


def desktop_suffix(platform):
    return ".exe" if platform.startswith("windows") else ""


def required_files(platform):
    common = {"LICENSE", "kura_wifi.py", "SHA256SUMS"}
    if platform == "cyd-esp32":
        return common | {"kura-cyd-node.bin", "kura-cyd-probe.bin", *FIRMWARE_DOCS}
    return common | {"README.txt", *DESKTOP_DOCS,
                     *(program + desktop_suffix(platform) for program in DESKTOP_PROGRAMS)}


def sums(entries):
    return "".join(
        f"{hashlib.sha256(data).hexdigest()}  {name}\n"
        for name, data in sorted(entries.items())
    ).encode("ascii")


def package(platform, output):
    output.mkdir(parents=True, exist_ok=True)
    entries = {"LICENSE": (ROOT / "LICENSE").read_bytes(),
               "kura_wifi.py": (ROOT / "tools/kura_wifi.py").read_bytes()}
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
        for doc in DESKTOP_DOCS:
            entries[doc] = (ROOT / "docs" / doc).read_bytes()
        login = (
            "$env:KURA_OBJECT_KEY = [System.Net.NetworkCredential]::new('', (Read-Host 'Session key' -AsSecureString)).Password"
            if suffix else "read -rs KURA_OBJECT_KEY && export KURA_OBJECT_KEY"
        )
        python = "py -3" if suffix else "python3"
        shell = "PowerShell" if suffix else "Bash or zsh"
        logout = "Remove-Item Env:KURA_OBJECT_KEY" if suffix else "unset KURA_OBJECT_KEY"
        prefix = ".\\" if suffix else "./"
        storage = "" if suffix else (
            "Storage pools (KURA5)\n"
            "  Unmount protected pools and upgrade all participants together. See pool.md.\n"
            "  ./kura create --protect ./pool ssd ./flash hdd ./disk  (new directories)\n"
            "  ./kura status POOL\n"
            "  Linux mount owner: ./kura volume POOL  (see pool.md for add, drain and remove)\n"
            "  ./kura wear POOL\n"
            "  ./kura cow POOL\n"
            "  ./kura clone POOL SOURCE NEW_NAME  (same volume, while unmounted)\n"
            "  See pool.md before enabling --cow=auto on a Linux mount.\n"
            "  After upgrading all workers, ./kura protect POOL copies metadata to each volume.\n"
            "  Use ./kura audit POOL to verify files. File contents have one copy.\n"
            "  Unmounted pools: ./kura fsck POOL [--deep]  (read only, see ./kura help fsck)\n"
            "  ./kura put POOL FILE...\n"
            "  ./kura get POOL NAME NEW_FILE\n"
            "  The input rate guides file placement. Terminal output reports actual MB/s.\n"
            "  See validation.md and the CSV files in results/ for LAN measurements.\n\n"
        )
        entries["README.txt"] = (
            f"Kura ({platform})\n\n"
            f"Run {prefix}kura{suffix} --help for commands. See pool.md for Unix storage pools and Linux FUSE.\n\n"
            f"{storage}"
            "Connect the CYD over USB. Replace PORT with its serial port (such as COM3 or\n"
            "/dev/cu.usbserial-1340). Close any serial monitor using that port. In your Python 3\n"
            "environment install the USB helper dependency once:\n"
            f"  {python} -m pip install pyserial\n\n"
            "Choose one network mode to start object storage:\n"
            f"  {python} kura_wifi.py PORT --mode sta\n"
            "    The node joins an existing 2.4 GHz Wi-Fi network. Enter the SSID and passphrase\n"
            "    at the prompts. Keep the computer on a network that can reach the node.\n"
            f"  {python} kura_wifi.py PORT --mode ap\n"
            "    The node creates Kura-CYD. Join it with the temporary WPA2 passphrase shown on USB.\n"
            "Use the host and port reported by the helper in place of HOST:PORT below.\n\n"
            "Store and retrieve an object\n"
            f"  In {shell}, run the next command, paste the 64 hex digits after KURA_OBJECT_KEY= and press Enter.\n"
            f"  {login}\n"
            f"  {prefix}kura{suffix} object HOST:PORT put recording input.wav\n"
            f"  {prefix}kura{suffix} object HOST:PORT stat recording\n"
            f"  {prefix}kura{suffix} object HOST:PORT get recording verified.wav\n"
            "  The download needs a new local filename. Send stop on USB when finished.\n"
            f"  {logout}\n"
            "  Starting a new object service issues a fresh session key. See object-protocol.md.\n\n"
            "Download a single read-only file from the card\n"
            "  Add --file to either network mode. Use --stop-first to replace an active service:\n"
            f"  {python} kura_wifi.py PORT --mode sta --file /music/sample.wav --stop-first\n"
            f"  {prefix}kura{suffix} fetch HOST:PORT sample.wav\n"
            "  See udp-client.md for SHA-256 verification.\n\n"
            f"Benchmark a local directory with a disposable 8 MiB file:\n"
            f"  {prefix}kura{suffix} probe . 65536\n"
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
