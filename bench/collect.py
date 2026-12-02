"""Convert UART sweeps to CSV, keeping run identity and rejecting incomplete logs."""
import argparse
import csv
from pathlib import Path
import sys

HEADER = "layer,op,chunk,ops,bytes,io_ns,first_ns,p50_ns,p95_ns,p99_ns,max_ns,sync_ns".split(",")


def rows(path):
    lines = path.read_text().splitlines()
    if not any("sweep=ok" in line for line in lines) or not any(line == ",".join(HEADER) for line in lines):
        raise ValueError(f"incomplete sweep in {path}")
    found = set()
    for line in lines:
        fields = line.split(",")
        if len(fields) != len(HEADER) or fields == HEADER:
            continue
        numbers = list(map(int, fields[2:]))
        chunk, ops, size, io_ns, first, p50, p95, p99, maximum, sync = numbers
        if chunk * ops != size or not (0 <= p50 <= p95 <= p99 <= maximum) or io_ns <= 0:
            raise ValueError(f"invalid sample in {path}: {line}")
        key = tuple(fields[:3])
        if key in found:
            raise ValueError(f"duplicate sample in {path}: {key}")
        found.add(key)
        yield [path.stem, *fields, round(size * 1e9 / (2**20 * io_ns), 4),
               round(size * 1e9 / (2**20 * (io_ns + sync)), 4)]
    if not found:
        raise ValueError(f"empty sweep in {path}")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("logs", nargs="+", type=Path)
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["run", *HEADER, "MiB_s", "MiB_s_including_sync"])
    for path in p.parse_args().logs:
        writer.writerows(rows(path))
