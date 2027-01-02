# Kura

Kura combines local and LAN-attached SSDs and HDDs into one Linux filesystem. The same binary mounts the pool, serves volumes, and manages files.

**Experimental. One writer per pool, one copy per file.** `--protect` replicates only the catalog. Healthy disks remain usable after a disk failure. Keep independent backups to recover lost files.

## Architecture

```mermaid
---
config:
  flowchart:
    nodeSpacing: 10
    rankSpacing: 28
    padding: 6
---
flowchart LR
    fs[Linux FUSE] <--> k["kura mount<br/>Catalog · Routing<br/>Rebalancing"]
    add[kura volume add] -.-> k
    k <--> local[Local SSD]
    k <--> lan["HDD via mTLS or SSH"]
    k -.-> more["New disks or hosts"]
    classDef default fill:none,stroke:#81909e
```

Kura places whole files using measured throughput, queue depth, sync latency, free space, and write budgets. Kura can serve files from different volumes in parallel and move cold files to HDDs.

**Scale out** by adding a disk to an existing host or connecting a new host without remounting. By default, Kura rebalances files in the background. Each file must fit on one volume.

## Quick start

Run from the repository root with stable Rust on Linux or macOS. The demo simulates two volumes on one disk.

```sh
cargo build --locked --release -p kura
export PATH="$PWD/target/release:$PATH"
demo=$(mktemp -d)
kura create --protect "$demo/pool" ssd "$demo/flash" hdd "$demo/disk"
kura put "$demo/pool" README.md
kura status "$demo/pool"
kura get "$demo/pool" README.md "$demo/copy"
cmp README.md "$demo/copy"
kura fsck "$demo/pool" --deep
```

Linux requires FUSE 3 and access to `/dev/fuse`. The mount runs in the foreground. Unmount from another terminal.

```sh
mkdir "$demo/mnt"
printf 'POOL="%s"\n' "$demo/pool"
printf 'fusermount3 -u "%s"\n' "$demo/mnt"
kura mount "$demo/pool" "$demo/mnt"
```

## Add a LAN volume

In another terminal, set `POOL` to the printed path. Use the same Kura version on both hosts. Verify the SSH host `nas` and its disk mount at `/data` first.

```sh
export PATH="$PWD/target/release:$PATH"
id=$(ssh nas /opt/kura/kura init /data/kura-volume) &&
  kura volume "$POOL" add "$id" hdd 90MB/s 1024 - nas /opt/kura/kura /data/kura-volume
kura volume "$POOL"
```

`init` requires a new directory. This reserves 1 GiB and seeds the speed estimate at 90 MB/s. Kura also supports persistent [mutual TLS connections](docs/pool.md).

## Operations

| Task | Command |
| --- | --- |
| Check live files | `kura audit POOL` |
| Inspect write budgets and usage | `kura wear POOL` |
| Drain a disk before unplugging it | `kura volume POOL drain ID`, then wait for `kura volume POOL remove ID` to succeed |
| Check an unmounted pool | `kura fsck POOL` for structure, `--deep` for contents and protected history |
| Finish verified, interrupted imports or moves | `kura fsck POOL --repair` after reviewing the findings |

Back up `POOL/nodes`. Failover is manual. Isolate the old writer before running `kura restore NEW_POOL /backup/nodes`, then verify the rebuilt catalog before mounting.

## Development

Run `cargo test --locked --workspace --all-features`. On Linux, `python3 tests/parallel.py target/release/kura --rounds 5` tests cross-volume isolation and benchmarks a local TLS pool. [Performance results](docs/validation.md) separate simulated latency from physical LAN measurements.

- [Pool administration](docs/pool.md) · [Placement and scaling](docs/lan-routing.md) · [Builds and releases](docs/release.md)
- [Embedded storage and CYD firmware](docs/embedded.md) · [Rust backend](docs/rust-backend.md)

Mounting and live volume management require Linux. macOS can serve volumes and run offline pool commands. Windows supports `fetch`, `object`, and `probe`. Detailed guides are in Chinese.

[Apache-2.0](LICENSE)
