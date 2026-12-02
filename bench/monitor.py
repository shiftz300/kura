"""Compare identical SHA-verified UDP transfers with off/stats/screen modes."""
import argparse
import csv
import getpass
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import time

import serial
from lan import command, expected, fields, reset


def record(uart, request, prefix):
    uart.write(request + b"\n")
    end = time.monotonic() + 4
    record = None
    while time.monotonic() < end:
        line = uart.readline()
        if line.startswith(prefix):
            record = json.loads(line[len(prefix):])
        if line.startswith(b"command errno="):
            if line.strip() != b"command errno=0" or not record or record["v"] != 1:
                raise ValueError("invalid metrics response")
            return record
    raise TimeoutError(f"{request!r} timed out")


def snapshot(uart):
    return record(uart, b"stats", b"NODE ")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("port")
    ap.add_argument("output", type=Path)
    ap.add_argument("--build", type=Path, default=Path("build"))
    ap.add_argument("--mib", type=int, choices=[8, 16], default=8)
    ap.add_argument("--runs", type=int, choices=range(1, 10), default=3)
    ap.add_argument("--source", choices=["ram", "sd"], default="sd")
    ap.add_argument("--verify-client", type=Path, help="also test the cross-platform release downloader")
    ap.add_argument("--ram-control", type=Path, help="also run one off/stats/screen triplet from RAM")
    args = ap.parse_args()
    if args.ram_control and (args.source != "sd" or args.ram_control == args.output):
        ap.error("--ram-control needs an SD run and a distinct output path")
    credentials = " ".join(getpass.getpass(k).encode().hex() for k in ("Wi-Fi SSID: ", "Wi-Fi passphrase: "))
    run(args, credentials)
    if args.ram_control:
        args.source, args.output, args.runs, args.verify_client = "ram", args.ram_control, 1, None
        run(args, credentials)


def run(args, credentials):
    uart = serial.Serial(baudrate=115200, timeout=.25)
    uart.port = args.port
    uart.dtr = uart.rts = False
    digest = expected(args.mib)
    with uart, args.output.open("x", newline="") as out, tempfile.TemporaryDirectory() as tmp:
        writer = None
        reset(uart)
        try:
            info = command(uart, f"lanbench {args.source} {args.mib} 4 {credentials}".encode(), 70)
            if args.source == "sd":
                meta = record(uart, b"info /KURALAN.BIN", b"FILE ")
                if meta["directory"] or meta["bytes"] != args.mib * 2**20:
                    raise ValueError("published file metadata does not match the fixture")
            for view in ("details", "live"):
                command(uart, f"view {view}".encode(), 3)
                limit = time.monotonic() + 2
                while snapshot(uart)["view"] != view:
                    if time.monotonic() >= limit:
                        raise TimeoutError("display task failed to acknowledge view change")
                    time.sleep(.04)
            if args.verify_client:
                dest = Path(tmp) / "client"
                subprocess.run([args.verify_client, "--sha256", digest.hex(),
                                f"{info['ip']}:{info['port']}", dest], check=True, timeout=240)
                if hashlib.sha256(dest.read_bytes()).digest() != digest:
                    raise ValueError("cross-platform client verification failed")
            modes = ["off", "stats", "screen"]
            for trial in range(args.runs):
                for mode in modes[trial % 3:] + modes[:trial % 3]:
                    command(uart, f"monitor {mode}".encode(), 4)
                    before = snapshot(uart)
                    dest = Path(tmp) / f"{trial}-{mode}"
                    proc = subprocess.run([args.build / "kura-get", "--stats", info["ip"], info["port"],
                                           dest, "6"], capture_output=True, text=True, check=True, timeout=180)
                    after = snapshot(uart)
                    with dest.open("rb") as f:
                        if hashlib.sha256(f.read()).digest() != digest:
                            raise ValueError("file digest mismatch")
                    result = fields(proc.stdout)
                    n = int(result["bytes"])
                    if (n != args.mib * 2**20 or after["mode"] != mode or
                        mode != "off" and not (after["tx_bytes"] >= n and after["rx_bytes"] > 0 and
                            (args.source == "ram" or after["sd_bytes"] >= n))):
                        raise ValueError(f"counter mismatch for {mode}: {after}")
                    if mode != "off":
                        if (after["send_errors"] or after["tx_packets"] > after["rx_packets"] or
                            after["tx_bytes"] > 1056*after["tx_packets"] or
                            args.source == "ram" and after["sd_bytes"]):
                            raise ValueError("unexpected UDP or SD accounting")
                    if mode == "screen" and (after["frames"] <= before["frames"] or
                        after["display_core"] == after["service_core"]):
                        raise ValueError("display did not run on a separate core")
                    dt = (after["time_us"] - before["time_us"]) / 1e6
                    row = dict(trial=trial+1, source=args.source, window=6, MiB=args.mib,
                               MiB_s=round(args.mib/float(result["seconds"]),4),
                               rssi_dBm=info["rssi"], channel=info["channel"],
                               fps=round((after["frames"]-before["frames"])/dt,2),
                               retries=result["retries"], read_p99_ms=result["read_p99_ms"],
                               read_max_ms=result["read_max_ms"], sha256=digest.hex(), **after)
                    if writer is None:
                        writer = csv.DictWriter(out, fieldnames=list(row), lineterminator="\n")
                        writer.writeheader()
                    writer.writerow(row)
                    out.flush()
                    print(f'{mode} {row["MiB_s"]} MiB/s, p99 {row["read_p99_ms"]} ms, {row["fps"]} FPS',flush=True)
        finally:
            command(uart, b"stop", 15)
            command(uart, b"monitor screen", 5)


if __name__ == "__main__":
    main()
