#!/usr/bin/env python3
"""Verify CYD AP/STA switches over one USB session using both production UDP clients."""
import argparse
import csv
import hashlib
import json
import os
from contextlib import contextmanager
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import kura_wifi as wifi

MARKER_PATH = "/KURA/objects/OWNER.KUR"
MARKER = b"Kura managed objects v1\n"


def stats(uart):
    wifi.write_command(uart, b"stats\n")
    snapshot = None
    for line in wifi.response_lines(uart, 8):
        if line.startswith(b"NODE "):
            snapshot = json.loads(line[5:])
        elif wifi.check_status(line) and snapshot is not None:
            return snapshot


def stop(uart):
    wifi.write_command(uart, b"stop\n")
    for line in wifi.command_lines(uart, 15):
        if wifi.check_status(line):
            return


def host_network(hook, action, password=None):
    if hook is not None:
        values = {"ssid": "Kura-CYD", "password": password} if action == "join" else {}
        subprocess.run([hook, action], input=json.dumps(values), text=True, check=True, timeout=120)
    elif action == "join":
        print(f"Connect the host to Kura-CYD with this boot's password: {password}")
        input("Press Enter once the host can reach the board: ")
    else:
        input("Restore the host's previous network, then press Enter: ")


@contextmanager
def service(uart, mode, request, file_mode, hook, expected_ap_password):
    endpoint, ap_password, key = wifi.start_service(uart, request, mode, file_mode)
    try:
        if mode == "ap":
            if expected_ap_password is not None and expected_ap_password != ap_password:
                raise RuntimeError("AP password changed within the same boot")
            host_network(hook, "join", ap_password)
        yield endpoint, key, ap_password
    finally:
        try:
            stop(uart)
        finally:
            if mode == "ap":
                host_network(hook, "restore")


def run_client(program, parts, session_key=None):
    env = os.environ.copy()
    if session_key:
        env["KURA_OBJECT_KEY"] = session_key
    result = subprocess.run([program, *parts], env=env, check=True, text=True,
                            stdout=subprocess.PIPE, timeout=180)
    return dict(part.split("=", 1) for part in result.stdout.split() if "=" in part)


def verify(args, uart, out, tmp, requests, name):
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(["step", "mode", "protocol", "operation", "object", "bytes", "sha256", "elapsed_ms"])
    out.flush()
    wifi.synchronize(uart)
    initial = stats(uart)
    if initial["online"]:
        raise RuntimeError("a service is active; stop it before running the matrix")
    elapsed_board = initial["time_us"]
    generation = None
    previous_session_key = boot_password = None
    for step, mode in enumerate(args.modes, 1):
        def record(protocol, operation, key, data, started):
            elapsed = round((time.monotonic() - started) * 1000, 2)
            writer.writerow([step, mode, protocol, operation, key, len(data), hashlib.sha256(data).hexdigest(), elapsed])
            out.flush()
            print(f"{step} {mode} {protocol} {operation} verified", flush=True)

        destination = tmp / f"object-{step}"
        payload = secrets.token_bytes(args.bytes)
        sha = hashlib.sha256(payload).hexdigest()
        source = tmp / "source"
        source.write_bytes(payload)
        with service(uart, mode, requests[mode][0], False, args.host_hook, boot_password) as (endpoint, session_key, password):
            if previous_session_key == session_key:
                raise RuntimeError("object session key was reused")
            previous_session_key = session_key
            if password is not None:
                boot_password = password
            def obj(*parts):
                return run_client(args.object_client, [endpoint, *parts], session_key)
            info = obj("stat", name)
            if ((generation is None and info.get("exists") != "false") or
                    (generation is not None and info.get("generation") != generation)):
                raise RuntimeError("unexpected object generation before PUT")
            started = time.monotonic()
            put = obj("put", name, source)
            if put.get("sha256") != sha or put["generation"] == generation:
                raise RuntimeError("PUT verification failed")
            generation = put["generation"]
            record("KOW1", "put", name, payload, started)
            started = time.monotonic()
            get = obj("get", name, destination)
            if get.get("generation") != generation or get.get("sha256") != sha or destination.read_bytes() != payload:
                raise RuntimeError("GET verification failed")
            record("KOW1", "get", name, payload, started)
        with service(uart, mode, requests[mode][1], True, args.host_hook, boot_password) as (endpoint, _, _password):
            path = tmp / f"marker-{step}"
            started = time.monotonic()
            run_client(args.file_client, ["--sha256", hashlib.sha256(MARKER).hexdigest(), endpoint, path])
            if path.read_bytes() != MARKER:
                raise RuntimeError("KUD1 ownership marker differs from expected bytes")
            record("KUD1", "fetch", MARKER_PATH, MARKER, started)
        now = stats(uart)
        if now["online"] or now["time_us"] <= elapsed_board or now["epoch_us"] != initial["epoch_us"]:
            raise RuntimeError("node restarted, monitoring epoch changed, or service did not stop")
        elapsed_board = now["time_us"]


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("port", help="USB serial port of a CYD running cyd_monitor")
    ap.add_argument("csv", type=Path, help="new results file")
    ap.add_argument("--modes", choices=("sta", "ap"), nargs="+", default=["sta", "ap", "sta"])
    ap.add_argument("--bytes", type=int, default=8193, help="object size per PUT (default: 8193)")
    suffix = ".exe" if os.name == "nt" else ""
    ap.add_argument("--object-client", type=Path, default=ROOT / "target/release" / ("kura-object" + suffix))
    ap.add_argument("--file-client", type=Path, default=ROOT / "target/release" / ("kura-fetch" + suffix))
    ap.add_argument("--host-hook", type=Path, help="explicit executable for host AP join/restore; reads JSON from stdin")
    args = ap.parse_args()
    if not 1 <= args.bytes <= 16 * 1024 * 1024:
        ap.error("--bytes must be 1 to 16777216")
    for path in [args.object_client, args.file_client] + ([args.host_hook] if args.host_hook else []):
        if not path.is_file():
            ap.error(f"executable file missing: {path}")
    if args.host_hook:
        args.host_hook = args.host_hook.resolve()
    args.object_client = args.object_client.resolve()
    args.file_client = args.file_client.resolve()
    try:
        import serial
    except ImportError:
        ap.exit(1, "Install pyserial with python -m pip install pyserial\n")
    ssid = password = ""
    if "sta" in args.modes:
        ssid = input("2.4 GHz Wi-Fi SSID: ")
        password = wifi.hidden_password()
    requests = {m: (wifi.start_request(m, None, ssid, password), wifi.start_request(m, MARKER_PATH, ssid, password))
                for m in set(args.modes)}
    options = {"exclusive": True} if os.name == "posix" else {}
    uart = serial.Serial(port=None, baudrate=115200, timeout=0.15, write_timeout=3, **options)
    uart.port = args.port
    uart.dtr = uart.rts = False
    name = "wifi-" + secrets.token_hex(8)
    with args.csv.open("x", newline="") as out, tempfile.TemporaryDirectory() as tmp, uart:
        verify(args, uart, out, Path(tmp), requests, name)


if __name__ == "__main__":
    try:
        main()
    except (OSError, EOFError, RuntimeError, ValueError, subprocess.SubprocessError) as exc:
        sys.exit(f"wifi_modes: {exc}")
