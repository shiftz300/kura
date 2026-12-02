"""Summarize a tagged CYD profile JSONL from bench/lan.py, one row per download."""
import argparse
import csv
import json
from pathlib import Path
import sys


def summarize(run):
    ids = run["ids"].values()
    board = run["board"]
    retried = [item for item in ids if item.get("expired_ms")]
    # A retransmission can itself be refused after the original DATA was sent.
    # Count attempts for mailbox loss, but logical IDs for the winning response.
    expired = sum(len(item["expired_ms"]) for item in retried)
    if expired != run["retries"]:
        raise ValueError("inconsistent number of expired attempts")
    original_won = sum(item["winning_attempt"] == 0 for item in retried)
    first_refused = sum(item["refused_mask"] & 1 for item in ids)
    accepted = board["accepted"]
    unknown = board["blocks"] + expired - board["reads"] - board["refused"]
    return [run["source"], run["window"], run["trial"], run["seconds"], expired, len(retried),
            first_refused, board["refused"] - first_refused, original_won, len(retried) - original_won,
            unknown, accepted, board["send_errors"], run["timing"]["queue_to_send_done"]["max_us"]]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jsonl", type=Path)
    args = parser.parse_args()
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow("source window trial seconds retries retried_ids first_refused later_refused "
                    "original_won resend_won sent_minus_received_and_refused accepted send_errors "
                    "queue_to_send_max_us".split())
    with args.jsonl.open() as data:
        for line in data:
            writer.writerow(summarize(json.loads(line)))
