//! Public commands only. Worker protocol entry points stay out of user help.
use std::io;

struct Help {
    name: &'static str,
    args: &'static str,
    detail: &'static str,
}

const fn cmd(name: &'static str, args: &'static str, detail: &'static str) -> Help {
    Help { name, args, detail }
}

const COMMANDS: &[(&str, &[Help])] = &[
    #[cfg(unix)]
    (
        "Start here",
        &[
            cmd(
                "create",
                "[--protect] POOL ssd|hdd NEW_DIR [...]",
                "Create a local pool and new, empty volume directories.\n  kura create --protect ./pool ssd /mnt/ssd/kura hdd /mnt/hdd/kura",
            ),
            cmd(
                "status",
                "POOL",
                "Show volume availability and estimated transfer rates.",
            ),
            #[cfg(target_os = "linux")]
            cmd(
                "mount",
                "POOL EMPTY_DIR [options]",
                "Mount in the foreground. Use fusermount3 -u EMPTY_DIR to stop.\n  --cow=auto           allow same-volume overlays on partial edits\n  --ingress-mb=N       shared input estimate in MB/s\n  --interval-secs=N    background cycle, default 60 (0 disables)\n  --balance-percent=N  relative imbalance, default 10 (0 disables)\n  --cold-secs=N        minimum idle age, default 86400\n  --min-mib=N          minimum cold file size, default 64\n  --promote-mib=N      promote frequently edited files up to N MiB",
            ),
            #[cfg(target_os = "linux")]
            cmd(
                "volume",
                "POOL [ACTION]",
                "Manage a live mount as its owner. Default action is status.\n  status | balance\n  add ssd|hdd INITIALIZED_DIR\n  add ID MEDIUM RATE FLOOR_MiB BUDGET HOST PROGRAM ROOT\n  drain ID | cancel ID | remove ID | rejoin ID\nWait for remove to succeed before unplugging a volume.",
            ),
        ],
    ),
    #[cfg(unix)]
    (
        "Files",
        &[
            cmd(
                "put",
                "[--blake3] POOL [RATE] FILE...",
                "Import new files. RATE defaults to 90MB/s. Use -- before a numeric filename.",
            ),
            cmd(
                "get",
                "POOL NAME NEW_DEST [...]",
                "Export and verify one or more NAME NEW_DEST pairs.",
            ),
            cmd(
                "list",
                "POOL",
                "List published paths, volume IDs, lengths and digests.",
            ),
            cmd(
                "clone",
                "POOL SOURCE NEW_NAME",
                "Clone on the same volume while unmounted.",
            ),
        ],
    ),
    #[cfg(unix)]
    (
        "Health and recovery",
        &[
            cmd(
                "fsck",
                "POOL [--deep | --repair]",
                "Check the unmounted catalog and volume inventories without writing.\n  --deep    also verify contents on the storage nodes\n  --repair  verify first, then finish safe pending imports and moves\nOrphans and damaged files are never automatically removed.\nExit 0 clean, 1 findings or incomplete scan, 2 cannot run.",
            ),
            cmd(
                "audit",
                "POOL",
                "Verify published file contents, including on a live pool. For a stable full check, unmount and use fsck --deep.",
            ),
            cmd(
                "protect",
                "POOL [--degraded]",
                "Copy metadata to volumes. Use --degraded only with an intact primary catalog.",
            ),
            cmd(
                "restore",
                "NEW_POOL NODES_FILE | NEW_POOL --local VOLUME...",
                "Rebuild a new catalog from replicas. Isolate the old writer first.",
            ),
            cmd(
                "recover",
                "POOL NAME",
                "Verify a pending import on its original volume and publish it.",
            ),
        ],
    ),
    #[cfg(unix)]
    (
        "Storage",
        &[
            cmd(
                "init",
                "NEW_VOLUME",
                "Initialize a new volume directory and print its ID.",
            ),
            cmd("identity", "NEW_DIR", "Create a TLS identity."),
            cmd(
                "listen",
                "VOLUME IP:PORT IDENTITY CLIENT_CERT",
                "Serve one volume over mutual TLS.",
            ),
            cmd(
                "migrate",
                "POOL [--cold-secs=N] [--min-mib=N] [--ingress-mb=N]",
                "Resume an interrupted move and run one cold migration cycle while unmounted.",
            ),
            cmd(
                "wear",
                "POOL",
                "Show logical writes, estimated data writes and daily targets.",
            ),
            cmd(
                "cow",
                "POOL",
                "Probe clone support using temporary files on each volume.",
            ),
        ],
    ),
    (
        "Tools",
        &[
            cmd(
                "fetch",
                "[--sha256 HEX] HOST:PORT NEW_FILE",
                "Download a read-only file from a device.",
            ),
            cmd(
                "object",
                "HOST:PORT stat|get|put KEY [FILE]",
                "Access a device object. Set KURA_OBJECT_KEY to the 64 hex digits issued over USB.",
            ),
            cmd(
                "probe",
                "DIRECTORY [max-call-bytes]",
                "Benchmark an exclusive scratch file. The default transfer cap is 65536 bytes.",
            ),
        ],
    ),
];

pub fn help(topic: Option<&str>) -> io::Result<()> {
    if let Some(topic) = topic {
        let h = COMMANDS
            .iter()
            .flat_map(|(_, rows)| *rows)
            .find(|h| h.name == topic)
            .ok_or_else(|| {
                io::Error::other(format!("unknown command {topic:?} — run kura --help"))
            })?;
        println!("kura {} {}\n\n{}", h.name, h.args, h.detail);
    } else {
        println!(
            "kura {}    kura <command> --help\n",
            env!("CARGO_PKG_VERSION")
        );
        for (group, items) in COMMANDS {
            let names = items.iter().map(|h| h.name).collect::<Vec<_>>().join("  ");
            println!("{group:21} {names}");
        }
        #[cfg(unix)]
        println!(
            "\nLocal example\n  kura create ./pool ssd ./flash\n  kura put ./pool photo.jpg\n  kura status ./pool"
        );
    }
    Ok(())
}

pub fn invalid(op: &str) -> io::Error {
    if let Some(h) = COMMANDS
        .iter()
        .flat_map(|(_, rows)| *rows)
        .find(|h| h.name == op)
    {
        io::Error::other(format!("usage — kura {} {}", h.name, h.args))
    } else {
        io::Error::other(format!("unknown command {op:?} — run kura --help"))
    }
}
