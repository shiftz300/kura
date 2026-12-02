"""Reset a connected CYD, collect one benchmark sweep at 115200 and exit."""
import argparse
from pathlib import Path
import time

import serial


def capture(port, output, timeout):
    # Configure handshake lines before opening so every sweep has one explicit reset.
    uart = serial.Serial(baudrate=115200, timeout=0.5)
    uart.port = port
    uart.dtr = False
    uart.rts = False
    with output.open("x", encoding="utf-8") as stream, uart:
        uart.rts = True
        time.sleep(0.12)
        uart.reset_input_buffer()
        uart.rts = False
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            line = uart.readline().decode("utf-8", errors="replace").strip()
            if not line:
                continue
            print(line, file=stream, flush=True)
            if "sweep=ok" in line:
                print(line)
                return
            if any(tag in line for tag in ("sweep=failed", "sweep failed", "mount failed", "Guru Meditation")):
                raise RuntimeError(line)
        raise TimeoutError(f"No completion marker within {timeout}s; see {output}")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("port")
    p.add_argument("log", type=Path)
    p.add_argument("--timeout", default=180, type=int)
    args = p.parse_args()
    capture(args.port, args.log, args.timeout)
