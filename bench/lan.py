"""Run CYD-to-host UDP downloads on an existing Wi-Fi LAN. Requires pyserial."""
import argparse
import csv
from contextlib import ExitStack
import getpass
import hashlib
import json
from pathlib import Path
import socket
import struct
from threading import Event, Thread
import subprocess
import sys
import tempfile
import time

import serial


def fields(line):
    return dict(part.split("=", 1) for part in line.split() if "=" in part)


def command(uart, payload, timeout, observations=None):
    uart.write(payload + b"\n")
    uart.flush()
    ready = None
    deadline = time.monotonic()+timeout
    while time.monotonic() < deadline:
        line = uart.readline().decode("ascii", "replace").strip()
        if observations is not None and line.startswith(("PROFILE ", "PROFILE_ID ", "TIMING ")):
            observations.append(line)
        if line.startswith(("LAN_READY ", "BURST_DONE ")):
            ready = fields(line)
        if line.startswith("command errno="):
            if line != "command errno=0":
                raise RuntimeError(line)
            return ready
    raise TimeoutError("board command timed out")


def reset(uart):
    uart.rts = True
    time.sleep(.12)
    uart.reset_input_buffer()
    uart.rts = False
    deadline = time.monotonic()+8
    while time.monotonic() < deadline:
        if uart.readline().startswith(b"Kura ready."):
            return
    raise TimeoutError("board did not boot")


def expected(mib):
    pattern = bytearray()
    for i in range(4096):
        x = ((i ^ (i >> 16))*0x45d9f3b) & 0xffffffff
        pattern.append((x ^ (x >> 13)) & 255)
    digest = hashlib.sha256()
    for pos in range(0, mib*2**20, len(pattern)):
        for off in range(0, len(pattern), 1024):
            pattern[off:off+4] = (pos+off).to_bytes(4, "little")
        digest.update(pattern)
    return digest.digest()


def bursts(uart, info, dest):
    """Receive a paced unidirectional UDP train. USB carries control only."""
    with dest.open("x", newline="") as out:
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow("target_Mbit_s planned sent received duplicates bad lost_after_send elapsed_us sender_interval_Mbit_s receiver_interval_Mbit_s".split())
        for rate in (2, 4, 8, 12, 16, 24):
            with socket.socket(type=socket.SOCK_DGRAM) as sock:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 256*1024)
                sock.connect((info["ip"], int(info["port"])))
                ip, port = sock.getsockname()
                # Establish the return path for this exact UDP socket before
                # starting the independent downlink train (including host firewall state).
                sock.settimeout(2)
                hello = struct.pack("!4sIQQII", b"KUD1", 1, 0, 0, rate, 0)
                for _ in range(3):
                    sock.send(hello)
                    try:
                        response = sock.recv(2048)
                    except socket.timeout:
                        continue
                    if len(response) == 32 and struct.unpack_from("!4sI", response) == (b"KUD1", 2):
                        break
                else:
                    raise RuntimeError("no UDP return path for burst receiver")
                sock.settimeout(.2)
                done = Event()
                seen = set()
                invalid = duplicates = 0
                failures = []
                first_rx = last_rx = None
                def receive():
                    nonlocal invalid, duplicates, first_rx, last_rx
                    while True:
                        try:
                            msg = sock.recv(2048)
                        except socket.timeout:
                            if done.is_set():
                                return
                            continue
                        except OSError as exc:
                            failures.append(exc)
                            return
                        if len(msg) != 1024 or msg[:4] != b"KRB1" or msg[8:] != b"\x5a"*1016:
                            invalid += 1
                            continue
                        seq = struct.unpack_from("!I", msg, 4)[0]
                        if seq >= rate*2*1000000//8192:
                            invalid += 1
                        elif seq in seen:
                            duplicates += 1
                        else:
                            seen.add(seq)
                            now = time.monotonic()
                            if first_rx is None:
                                first_rx = now
                            last_rx = now
                reader = Thread(target=receive)
                reader.start()
                try:
                    ack = command(uart, f"burst {ip} {port} {rate}".encode(), 40)
                finally:
                    done.set()
                    reader.join()
                if failures:
                    raise failures[0]
                if not ack or len(seen) < 2 or invalid or len(seen) > int(ack["sent"]):
                    raise RuntimeError(f"burst ack={ack} good={len(seen)} invalid={invalid}")
                elapsed = int(ack["elapsed_us"])
                writer.writerow([rate, ack["packets"], ack["sent"], len(seen), duplicates, invalid,
                                 int(ack["sent"])-len(seen), elapsed, round(len(seen)*8192/elapsed, 4),
                                 round((len(seen)-1)*8192/(last_rx-first_rx)/1e6, 4)])
                out.flush()


def window_trials(windows, runs):
    for trial in range(1, runs+1):
        order = windows if trial % 2 else reversed(windows)
        for depth in order:
            yield trial, depth


def finish_profile(uart, stats, stderr, meta, output):
    # Let late datagrams work through the receiver before disarming the observer.
    time.sleep(.15)
    lines = []
    command(uart, b"profile end", 30, lines)
    times, ids, summary = {}, {}, {}
    for line in lines:
        data = fields(line)
        if line.startswith("TIMING "):
            stage = data.pop("stage")
            times[stage] = {k: int(v) for k, v in data.items()}
        elif line.startswith("PROFILE_ID "):
            ident = int(data.pop("id"))
            ids[ident] = {k: int(v) for k, v in data.items()}
        else:
            summary = {k: int(v) for k, v in data.items()}
    if not summary or not times:
        raise RuntimeError("board profile missing")
    blocks = summary["blocks"]
    for line in stderr.splitlines():
        if line.startswith(("READ_RETRY ", "RETRIED_DATA ")):
            data = fields(line)
            ident = int(data["id"])
            if not 1 <= ident <= blocks:
                raise ValueError("retry ID outside benchmark range")
            item = ids.setdefault(ident, {"received": 1, "refused": 0,
                                         "received_mask": 1, "refused_mask": 0})
            if line.startswith("READ_RETRY "):
                item.setdefault("expired_ms", []).append(int(data["rto_ms"]))
            else:
                item["winning_attempt"] = int(data["attempt"])
                item["completion_ms"] = int(data["elapsed_ms"])
    for item in ids.values():
        if item.get("expired_ms"):
            winner = item["winning_attempt"]
            if winner > len(item["expired_ms"]) or not (item["received_mask"] & (1 << winner)):
                raise ValueError("accepted reply was not observed on the board")
    retries = sum(len(item.get("expired_ms", ())) for item in ids.values())
    if (retries + int(stats["hello_retries"]) != int(stats["retries"]) or
            blocks + sum(item["received"]-1 for item in ids.values()) != summary["reads"] or
            sum(item["refused"] for item in ids.values()) + summary["unclassified"] != summary["refused"]):
        raise ValueError("per-ID observations disagree with transfer totals")
    if (times["queue_to_recv"]["count"] != summary["reads"] or
            times["queue_to_send_done"]["count"] != summary["reads"]):
        raise ValueError("incomplete mailbox timing coverage")
    record = dict(meta, bytes=int(stats["bytes"]), seconds=float(stats["seconds"]),
                  hello_retries=int(stats["hello_retries"]), retries=retries,
                  board=summary, timing=times, ids=ids)
    output.write(json.dumps(record, separators=(",", ":"))+"\n")
    output.flush()
    print(f'Board READs {summary["reads"]}, queue refusals {summary["refused"]}, '
          f'client READ retries {retries}', file=sys.stderr, flush=True)


def run(args, uart, credentials, writer, out, profile):
    raw_pending = args.burst_csv
    raw_error = None
    cases = []
    if args.source != "sd":
        cases.append(("ram", "0"))
    if args.source != "ram":
        cases.extend(("sd", c) for c in args.cache)
    for mib in args.mib:
        reference = expected(mib)
        for mode, cache in cases:
            reset(uart)
            with tempfile.TemporaryDirectory() as tmp:
                try:
                    print(f"Preparing {mode} {mib} MiB, cache {cache} KiB", file=sys.stderr, flush=True)
                    info = command(uart, f"lanbench {mode} {mib} {cache if mode == 'sd' else 4} ".encode()+credentials, 65)
                    if not info or int(info["bytes"]) != mib*2**20 or int(info["cache"]) != int(cache.rstrip("p"))*1024:
                        raise ValueError("unexpected published test resource")
                    print(f"Associated on channel {info['channel']}, RSSI {info['rssi']} dBm",
                          file=sys.stderr, flush=True)
                    for trial, depth in window_trials(args.window, args.runs):
                        dest = Path(tmp)/f"received-{trial}-{depth}"
                        if profile:
                            command(uart, b"profile start", 5)
                        option = "--trace-attempts" if profile else "--stats"
                        proc = subprocess.run([args.build/"kura-get", option, info["ip"], info["port"],
                                               dest, str(depth)], text=True, capture_output=True,
                                              timeout=165)
                        if proc.returncode:
                            raise RuntimeError(f"UDP download failed: {proc.stderr.strip()}")
                        stats = fields(proc.stdout)
                        digest = hashlib.sha256()
                        with dest.open("rb") as f:
                            for chunk in iter(lambda: f.read(65536), b""):
                                digest.update(chunk)
                        if digest.digest() != reference or dest.stat().st_size != mib*2**20:
                            raise ValueError("received data failed independent SHA-256 check")
                        seconds = float(stats["seconds"])
                        rate = mib/seconds
                        layout = "memory" if mode == "ram" else "paged" if cache.endswith("p") else "single"
                        if profile:
                            finish_profile(uart, stats, proc.stderr,
                                           dict(source=mode, cache=cache, window=depth, trial=trial), profile)
                        writer.writerow([mode, mib, int(cache.rstrip("p")), layout, depth, trial, info["channel"], info["rssi"],
                                         info["free_heap"], stats["bytes"], seconds, round(rate, 4),
                                         round(rate * 2**20 * 8 / 1e6, 4), stats["retries"]])
                        out.flush()
                        print(f"{mode} {mib} MiB {cache} KiB window {depth} run {trial}: {rate:.3f} MiB/s, "
                              f"retries={stats['retries']}", file=sys.stderr, flush=True)
                    if raw_pending:
                        try:
                            bursts(uart, info, raw_pending)
                        except (OSError, RuntimeError) as exc:
                            print(f"Downlink train failed: {exc}", file=sys.stderr, flush=True)
                            raw_error = exc
                        raw_pending = None
                finally:
                    command(uart, b"stop", 30)
    if raw_error:
        raise RuntimeError("downlink train incomplete; file results saved") from raw_error


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("serial_port")
    parser.add_argument("csv", type=Path)
    parser.add_argument("--build", type=Path, default=Path("build"))
    parser.add_argument("--mib", choices=(8, 16), nargs="+", type=int, default=[8, 16])
    parser.add_argument("--cache", choices=("4", "64", "64p"), nargs="+", default=["4", "64"])
    parser.add_argument("--source", choices=("both", "ram", "sd"), default="both")
    parser.add_argument("--profile", type=Path, help="write timing and retry IDs as JSONL (profile firmware)")
    parser.add_argument("--burst-csv", type=Path, help="also measure paced downlink at 2–24 Mbit/s")
    parser.add_argument("--window", choices=range(1, 17), type=int, nargs="+", default=[6])
    parser.add_argument("--runs", choices=range(1, 9), type=int, default=3)
    args = parser.parse_args()
    if len(set(args.window)) != len(args.window):
        parser.error("each window depth may appear only once")
    ssid = getpass.getpass("Wi-Fi SSID (hidden): ").encode()
    password = getpass.getpass("Wi-Fi passphrase (hidden): ").encode()
    if not 1 <= len(ssid) <= 32 or not 8 <= len(password) <= 64:
        parser.error("invalid SSID/passphrase length")
    credentials = (ssid.hex()+" "+password.hex()).encode()
    uart = serial.Serial(baudrate=115200, timeout=.25)
    uart.port = args.serial_port
    uart.dtr = False
    uart.rts = False
    with ExitStack() as stack:
        out = stack.enter_context(args.csv.open("x", newline=""))
        profile = stack.enter_context(args.profile.open("x")) if args.profile else None
        stack.enter_context(uart)
        writer = csv.writer(out, lineterminator="\n")
        writer.writerow("source MiB cache_KiB layout window trial channel rssi_dBm free_heap bytes seconds MiB_s Mbit_s retries".split())
        run(args, uart, credentials, writer, out, profile)


if __name__ == "__main__":
    main()
