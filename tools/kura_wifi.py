#!/usr/bin/env python3
"""Configure a CYD over USB and print the active UDP service endpoint."""
import argparse
import getpass
import ipaddress
import os
import re
import sys
import time
import warnings


def start_request(mode, path=None, ssid="", password="", *, remember=False, saved=False):
    if remember or saved:
        if mode != "sta" or path is not None or (remember and saved):
            raise ValueError("--remember and --saved are for STA object service")
        if saved:
            return b"objects-saved\n"
    parts = [b"serve" if path is not None else b"objects"]
    if mode == "sta":
        parts[0] += b"-lan-save" if remember else b"-lan"
        name, secret = ssid.encode("utf-8"), password.encode("utf-8")
        if not 1 <= len(name) <= 32:
            raise ValueError("SSID must be 1–32 UTF-8 bytes")
        if not (8 <= len(secret) <= 63 or re.fullmatch(rb"[0-9A-Fa-f]{64}", secret)):
            raise ValueError("WPA2 password must be 8–63 bytes or a 64-digit hex PSK")
        parts.extend((name.hex().encode("ascii"), secret.hex().encode("ascii")))
    elif mode != "ap":
        raise ValueError("unknown Wi-Fi mode")
    if path is not None:
        data = path.encode("utf-8")
        if (not path.startswith("/") or len(data) > 255 or
                any(b < 32 or b == 127 for b in data)):
            raise ValueError("use an absolute SD file path of at most 255 UTF-8 bytes without control characters")
        parts.append(data)
    return b" ".join(parts) + b"\n"


def hidden_password():
    # getpass normally falls back to echoed stdin when no terminal is available.
    with warnings.catch_warnings():
        warnings.simplefilter("error", getpass.GetPassWarning)
        try:
            return getpass.getpass("Wi-Fi password (hidden): ")
        except getpass.GetPassWarning:
            raise ValueError("enter the Wi-Fi password in an interactive terminal") from None


def checked_endpoint(ip, port):
    try:
        host = ipaddress.IPv4Address(ip)
        num = int(port)
    except ValueError:
        raise ValueError("invalid endpoint in board reply") from None
    if not 1 <= num <= 65535 or host.is_unspecified or host.is_multicast:
        raise ValueError("invalid endpoint in board reply")
    return f"{host}:{num}"


def response_lines(uart, timeout):
    # Partial lines are possible if a USB read times out in the middle of output.
    deadline = time.monotonic() + timeout
    line = bytearray()
    while time.monotonic() < deadline:
        fragment = uart.read_until(b"\n", 1024)
        if not fragment:
            continue
        line.extend(fragment)
        if len(line) > 2048:
            raise ValueError("unexpectedly long board response")
        if line.endswith(b"\n"):
            yield bytes(line).rstrip(b"\r\n")
            line.clear()
    raise TimeoutError("USB reply timed out; check node firmware and service state before retrying")


def write_command(uart, request):
    if uart.write(request) != len(request):
        raise IOError("incomplete USB command")


def check_status(line):
    m = re.fullmatch(rb"command errno=([0-9]+)", line)
    if not m:
        return False
    code = int(m[1])
    if code:
        hints = {
            2: "file not found",
            16: "a service is already active; --stop-first explicitly ends it",
            19: "microSD is unavailable",
            22: "invalid command or arguments; check the node firmware version",
        }
        raise RuntimeError(f"board errno={code} ({hints.get(code, 'check card or wireless connection')})")
    return True


def synchronize(uart, timeout=8):
    # Start with a read-only query. If opening the port caused a boot, reissue
    # it once after the boot banner. No service-changing command is replayed.
    uart.reset_input_buffer()
    write_command(uart, b"stats\n")
    seen_node = False
    saw_boot = False
    for line in response_lines(uart, timeout):
        if line.startswith(b"Kura ready.") and not saw_boot:
            seen_node = False
            saw_boot = True
            write_command(uart, b"stats\n")
        elif line.startswith(b"NODE "):
            seen_node = True
        elif seen_node and check_status(line):
            return


def command_lines(uart, timeout):
    # A startup handshake buffered across reset can produce a second stats
    # response. Its terminal acknowledgement belongs to the read-only probe.
    stats_pending = False
    for line in response_lines(uart, timeout):
        if line.startswith(b"NODE "):
            stats_pending = True
        elif stats_pending and line.startswith(b"command errno="):
            stats_pending = False
        else:
            yield line


def start_service(uart, request, mode, file_mode, stop_first=False, timeout=60):
    synchronize(uart)
    if stop_first:
        write_command(uart, b"stop\n")
        for line in command_lines(uart, 15):
            if check_status(line):
                break
    write_command(uart, request)
    ap_password = object_key = endpoint = None
    for line in command_lines(uart, timeout):
        if line.startswith(b"Kura ready."):
            raise RuntimeError("board restarted while configuring; check service state")
        if mode == "ap" and line.startswith(b"SSID=Kura-CYD WPA2="):
            # Accept only node-generated credentials; never echo command text.
            match = re.fullmatch(rb"SSID=Kura-CYD WPA2=([0-9a-fA-F]{32})(?: IP=([0-9.]+) udp_port=([0-9]+) file=.*)?", line)
            if match:
                ap_password = match[1].decode("ascii")
                if file_mode and match[2]:
                    endpoint = checked_endpoint(match[2].decode("ascii"), match[3])
        elif line.startswith(b"FILE_READY " if file_mode else b"OBJECT_READY "):
            fields = dict(part.split(b"=", 1) for part in line.split()[1:] if b"=" in part)
            if b"ip" not in fields or b"port" not in fields:
                raise ValueError("board omitted the UDP endpoint")
            endpoint = checked_endpoint(fields[b"ip"].decode("ascii"), fields[b"port"])
            if not file_mode:
                key = fields.get(b"key", b"")
                if not re.fullmatch(rb"[0-9a-fA-F]{64}", key):
                    raise ValueError("board omitted the object session key")
                object_key = key.decode("ascii")
        elif line.startswith(b"WIFI_SETTINGS errno="):
            code = int(line.split(b"=", 1)[1])
            if code:
                print(f"Connected, but could not save Wi-Fi settings (errno={code}).", file=sys.stderr)
            else:
                print("Wi-Fi settings saved.", file=sys.stderr)
        elif check_status(line):
            if not endpoint or (not file_mode and not object_key) or (mode == "ap" and not ap_password):
                raise RuntimeError("board acknowledged the command without complete connection details")
            return endpoint, ap_password, object_key


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("port", help="USB serial device, e.g. /dev/cu.usbserial-... or COM3")
    parser.add_argument("--mode", choices=("sta", "ap"), required=True,
                        help="sta joins your current 2.4 GHz WLAN; ap creates the Kura-CYD access point")
    parser.add_argument("--file", metavar="/PATH", help="publish one existing SD file instead of the object store")
    profiles = parser.add_mutually_exclusive_group()
    profiles.add_argument("--remember", action="store_true", help="save this STA network to CYD after a successful connection")
    profiles.add_argument("--saved", action="store_true", help="start the STA object service using the saved network")
    parser.add_argument("--stop-first", action="store_true",
                        help="stop the active service before switching; disconnects its clients and expires its key")
    args = parser.parse_args()
    if (args.remember or args.saved) and (args.mode != "sta" or args.file is not None):
        parser.error("--remember and --saved are for STA object service")

    try:
        import serial
    except ImportError:
        parser.exit(1, "Install pyserial with python -m pip install pyserial\n")
    try:
        if args.saved:
            req = start_request("sta", saved=True)
        elif args.mode == "sta":
            req = start_request("sta", args.file, input("2.4 GHz Wi-Fi SSID: "), hidden_password(),
                                remember=args.remember)
        else:
            req = start_request("ap", args.file)
        options = {"exclusive": True} if os.name == "posix" else {}
        uart = serial.Serial(port=None, baudrate=115200, timeout=0.15, write_timeout=3, **options)
        uart.port = args.port
        uart.dtr = False
        uart.rts = False
        with uart:
            endpoint, ap_password, key = start_service(uart, req, args.mode, args.file is not None, args.stop_first)
        if ap_password:
            print(f"Wi-Fi SSID: Kura-CYD\nTemporary WPA2 password: {ap_password}")
        print(f"UDP endpoint: {endpoint}")
        if key:
            print(f"KURA_OBJECT_KEY={key}")
        return 0
    except (OSError, EOFError, RuntimeError, ValueError) as exc:
        print(f"kura-wifi: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("kura-wifi: interrupted; check service state", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())
