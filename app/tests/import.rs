#![cfg(unix)]
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_kura");

struct Pool {
    dir: TempDir,
    ssd: String,
    hdd: String,
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

impl Pool {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let init = |name: &str| {
            success(
                Command::new(BIN)
                    .arg("init")
                    .arg(dir.path().join(name))
                    .output()
                    .unwrap(),
            )
            .trim()
            .to_string()
        };
        let p = Self {
            ssd: init("flash"),
            hdd: init("disk"),
            dir,
        };
        p.configure("-", "-");
        p
    }

    fn configure(&self, flash_limit: &str, disk_limit: &str) {
        self.write(
            "nodes",
            format!(
                "{} ssd 200 0 {} - - {}\n{} hdd 90 0 {} - - {}\n",
                self.ssd,
                flash_limit,
                self.path("flash").display(),
                self.hdd,
                disk_limit,
                self.path("disk").display()
            ),
        );
    }

    fn cmd(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .current_dir(self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }
    fn fail(&self, args: &[&str]) {
        let out = self.cmd(args);
        assert!(!out.status.success(), "{out:?}");
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
        fs::write(self.path(name), bytes).unwrap()
    }
    fn verify(&self, name: &str, node: &str) {
        let expected = fs::read(self.path(name)).unwrap();
        let stored = self.path(node).join(name);
        let contents =
            fs::read(&stored).unwrap_or_else(|err| panic!("{}: {err}", stored.display()));
        assert_eq!(contents, expected);
        let output = format!("out-{name}");
        success(self.cmd(&["get", ".", name, &output]));
        assert_eq!(fs::read(self.path(&output)).unwrap(), expected);
        self.fail(&["get", ".", name, &output]);
    }
}

#[test]
fn explicit_decimal_rates_and_legacy_config() {
    let p = Pool::new();
    p.write(
        "nodes",
        format!(
            "{} ssd 115MB/s 0 - - - {}\n{} hdd 40 0 - - - {}\n",
            p.ssd,
            p.path("flash").display(),
            p.hdd,
            p.path("disk").display()
        ),
    );
    let status = success(p.cmd(&["status", "."]));
    assert!(status.contains(" Bps=115000000 "));
    assert!(status.contains(" Bps=41943040 "));
    p.write("audio", b"hello");
    for invalid in ["0MB/s", "18446744073709551615MB/s", "90Mb/s"] {
        p.fail(&["put", ".", invalid, "audio"]);
    }
    success(p.cmd(&["put", ".", "117MB/s", "audio"]));
    p.verify("audio", "flash");
    success(p.cmd(&["migrate", ".", "--ingress-mb=117"]));
    success(p.cmd(&["migrate", ".", "--ingress-mib=90"]));
    p.fail(&["migrate", ".", "--ingress-mb=0"]);
}

#[test]
fn batch_round_trip_and_restart() {
    let p = Pool::new();
    p.write("small file", b"hello");
    // At 90 MiB/s, 4 MiB is right on the 20% preference boundary after
    // learning the first SSD commit. Exercise that boundary with fixed
    // costs in placement.rs and keep this real I/O test unambiguous.
    p.write("large", vec![17; (8 << 20) + 71]);
    p.write("empty", []);
    let result = success(p.cmd(&["put", ".", "90", "small file", "large", "empty"]));
    assert_eq!(result.lines().count(), 3);
    p.verify("small file", "flash");
    p.verify("large", "disk");
    p.verify("empty", "flash");
    assert_eq!(fs::read_dir(p.path("pending")).unwrap().count(), 0);
    p.write("small file", b"later");
    p.fail(&["put", ".", "90", "small file"]);
    assert_eq!(fs::read(p.path("flash/small file")).unwrap(), b"hello");
}

#[test]
fn blake3_batch_is_verified_across_recovery_and_migration() {
    let p = Pool::new();
    p.configure("-", "0");
    let data = vec![0x55; (2 << 20) + 29];
    let digest = blake3::hash(&data);
    p.write("media", &data);
    p.write("tail", b"small");
    let out = success(p.cmd(&["put", "--blake3", ".", "90", "media", "tail"]));
    assert!(out.contains(&format!("blake3={digest} name=media")));
    assert!(p.path("flash/tail").is_file());
    assert!(
        fs::read_to_string(p.path("files/media"))
            .unwrap()
            .contains(&format!("b3:{digest}"))
    );
    fs::rename(p.path("files/media"), p.path("pending/media")).unwrap();
    success(p.cmd(&["recover", ".", "media"]));
    p.configure("-", "-");
    success(p.cmd(&["migrate", ".", "--min-mib=1", "--cold-secs=0"]));
    assert!(!p.path("flash/media").exists());
    assert!(success(p.cmd(&["list", "."])).contains(&format!(
        "{}\t{}\tb3:{digest}\tmedia",
        p.hdd,
        data.len()
    )));
    success(p.cmd(&["get", ".", "media", "out", "tail", "out-tail"]));
    assert_eq!(fs::read(p.path("out")).unwrap(), data);
    assert_eq!(fs::read(p.path("out-tail")).unwrap(), b"small");
}

#[test]
fn budget_is_reserved_across_the_batch() {
    let p = Pool::new();
    p.configure("1", "0");
    p.write("a", vec![0; 1 << 20]);
    p.write("b", [1]);
    p.fail(&["put", ".", "90", "a", "b"]);
    p.verify("a", "flash");
    assert!(!p.path("files/b").exists());
    assert!(!p.path("flash/b").exists());
    assert!(!p.path("disk/b").exists());
}

#[test]
fn locks_and_foreign_data_are_respected() {
    let p = Pool::new();
    p.write("a", b"new");
    p.write("flash/a", b"old");
    p.fail(&["init", "flash"]);
    p.fail(&["put", ".", "90", "a"]);
    assert_eq!(fs::read(p.path("flash/a")).unwrap(), b"old");
    assert!(!p.path("files/a").exists());
    let lock = File::open(p.path(".writer")).unwrap();
    lock.try_lock().unwrap();
    p.write("b", [9]);
    p.fail(&["put", ".", "90", "b"]);
    assert!(!p.path("files/b").exists());
    // A parallel test may be between fork and exec, briefly retaining
    // the file description. Release explicitly before starting another writer.
    lock.unlock().unwrap();
    drop(lock);
    let marker = File::open(p.path("flash/.kura-id")).unwrap();
    marker.try_lock().unwrap();
    success(p.cmd(&["put", ".", "90", "b"]));
    marker.unlock().unwrap();
    drop(marker);
    p.verify("b", "disk");
}

#[test]
fn lost_ack_recovery_is_pinned_and_idempotent_after_link() {
    let p = Pool::new();
    p.write("a", "data");
    success(p.cmd(&["put", ".", "90", "a"]));
    fs::rename(p.path("files/a"), p.path("pending/a")).unwrap();
    p.fail(&["get", ".", "a", "copy"]);
    p.fail(&["put", ".", "90", "a"]);
    p.write("flash/a", "bad!");
    p.fail(&["recover", ".", "a"]);
    assert!(!p.path("files/a").exists());
    p.write("flash/a", "data");
    success(p.cmd(&["recover", ".", "a"]));
    fs::hard_link(p.path("files/a"), p.path("pending/a")).unwrap();
    success(p.cmd(&["recover", ".", "a"]));
    assert!(!p.path("pending/a").exists());
    p.verify("a", "flash");
}

#[test]
fn corrupt_read_and_wrong_volume_never_publish() {
    let p = Pool::new();
    p.write("asset", "original");
    success(p.cmd(&["put", ".", "90", "asset"]));
    p.write("flash/asset", "tampered");
    p.fail(&["get", ".", "asset", "out"]);
    assert!(!p.path("out").exists());
    p.write("flash/asset", "original");
    p.write("flash/.kura-id", "wrong\n");
    p.write("disk/asset", "original");
    p.fail(&["get", ".", "asset", "out"]);
    assert!(!p.path("out").exists());
}

#[test]
fn incomplete_and_uncommitted_streams_are_discarded() {
    let p = Pool::new();
    for payload in ["a", "abcd"] {
        let mut child = Command::new(BIN)
            .current_dir(p.dir.path())
            .args(["serve", "flash", &p.ssd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut replies = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(replies.next().unwrap().unwrap().starts_with("KURA5 "));
        write!(input, "PUT 4 0 item\n{payload}").unwrap();
        assert_eq!(replies.next().unwrap().unwrap(), "READY");
        drop(input);
        assert!(!child.wait().unwrap().success());
        assert_eq!(fs::read_dir(p.path("flash")).unwrap().count(), 1);
    }
}

#[test]
fn refuses_traversal_duplicate_names_and_remote_shell_tokens() {
    let p = Pool::new();
    p.write("a", "data");
    p.fail(&["put", ".", "90", "a", "./a"]);
    p.fail(&["get", ".", "../nodes", "out"]);
    assert!(!p.path("out").exists());
    for arg in ["PUT 0 0 ../escape", "GET 0 .kura-id", "PUT 0 0 /absolute"] {
        let mut child = Command::new(BIN)
            .current_dir(p.dir.path())
            .args(["serve", "disk", &p.hdd])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{arg}").unwrap();
        assert!(!child.wait().unwrap().success());
    }
    assert!(!p.path("escape").exists());
    p.write("nodes", "1 hdd 80 0 - host /bin/kura;bad /data\n");
    p.fail(&["status", "."]);
}

#[test]
fn list_is_local_and_volume_space_floor_is_enforced() {
    let p = Pool::new();
    assert_eq!(success(p.cmd(&["list", "."])), "");
    p.write(
        "nodes",
        format!(
            "{} ssd 100 1000000000 - - - {}\n",
            p.ssd,
            p.path("flash").display()
        ),
    );
    p.write("file", "text");
    p.fail(&["put", ".", "90", "file"]);
    p.configure("-", "-");
    success(p.cmd(&["put", ".", "90", "file"]));
    fs::rename(p.path("flash"), p.path("detached")).unwrap();
    let text = success(p.cmd(&["list", "."]));
    assert!(text.starts_with(&format!("{}\t4\t", p.ssd)) && text.ends_with("\tfile\n"));
    p.fail(&["get", ".", "file", "out"]);
}

#[test]
fn learned_throughput_is_used_after_exit_and_stale_data_is_ignored() {
    let p = Pool::new();
    p.write("sample", vec![23; 4 << 20]);
    p.configure("-", "0");
    success(p.cmd(&["put", ".", "90", "sample"]));
    let stats = format!("stats/{}", p.ssd);
    let saved = fs::read_to_string(p.path(&stats)).unwrap();
    let fields: Vec<_> = saved.split_whitespace().collect();
    let initial = 200 * 1024 * 1024;
    assert_ne!(fields[3], initial.to_string());
    p.write("sample-b3", vec![1; 4 << 20]);
    success(p.cmd(&["put", "--blake3", ".", "90", "sample-b3"]));
    let b3 = fs::read_to_string(p.path(&format!("{stats}.b3"))).unwrap();
    let learned = b3.split_whitespace().nth(3).unwrap();
    assert_ne!(learned, initial.to_string());
    assert_eq!(fs::read_to_string(p.path(&stats)).unwrap(), saved);
    assert!(success(p.cmd(&["status", "."])).contains(&format!("b3_Bps={learned}\n")));
    assert!(
        success(p.cmd(&["status", "."]))
            .lines()
            .next()
            .unwrap()
            .contains(&format!("Bps={} ", fields[3]))
    );
    assert_eq!(fields[6], "local");
    for bad in [
        String::from("bad record"),
        format!("1 {initial} 1 5 10 20"),
        saved.replace("local", "tls"),
    ] {
        p.write(&stats, bad);
        assert!(
            success(p.cmd(&["status", "."]))
                .lines()
                .next()
                .unwrap()
                .contains(&format!("Bps={initial} "))
        );
    }
}

#[test]
fn migrate_cold_file_only_after_verified_publication() {
    let p = Pool::new();
    p.write("a file", b"payload");
    success(p.cmd(&["put", ".", "90", "a file"]));
    success(p.cmd(&["migrate", ".", "--min-mib=0"]));
    assert!(p.path("flash/a file").exists());
    p.write("flash/a file", "damaged");
    let relocate = ["migrate", ".", "--cold-secs=0", "--min-mib=0"];
    p.fail(&relocate);
    assert_eq!(fs::read_dir(p.path("disk")).unwrap().count(), 1);
    assert!(p.path("flash/a file").exists());
    p.write("flash/a file", "payload");
    success(p.cmd(&relocate));
    assert!(!p.path("flash/a file").exists());
    assert!(!p.path("moving").exists());
    assert!(success(p.cmd(&["list", "."])).starts_with(&p.hdd));
    success(p.cmd(&["get", ".", "a file", "copy"]));
    assert_eq!(fs::read(p.path("copy")).unwrap(), b"payload");
}

#[test]
fn resume_selects_the_committed_side_and_never_discards_the_only_good_copy() {
    for switched in [true, false] {
        let p = Pool::new();
        p.write("item", "original");
        success(p.cmd(&["put", ".", "90", "item"]));
        let a = fs::read_to_string(p.path("files/item")).unwrap();
        let hash = a.split_whitespace().last().unwrap();
        let b = format!("{} 8 {hash} new", p.hdd);
        p.write("disk/new", if switched { "tampered" } else { "original" });
        p.write("moving", format!("item\n{} item\n{b}\n", a.trim()));
        if switched {
            p.write("files/item", &b);
            p.fail(&["migrate", "."]);
            assert!(p.path("flash/item").exists() && p.path("moving").exists());
            p.write("disk/new", "original");
        }
        success(p.cmd(&["migrate", "."]));
        assert_eq!(p.path("disk/new").exists(), switched);
        assert_eq!(p.path("flash/item").exists(), !switched);
        assert!(!p.path("moving").exists());
    }
}

#[test]
fn zero_cooling_ignores_clock_skew_but_normal_cooling_does_not() {
    let p = Pool::new();
    p.write("future", "payload");
    success(p.cmd(&["put", ".", "90", "future"]));
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    File::options()
        .write(true)
        .open(p.path("files/future"))
        .unwrap()
        .set_modified(future)
        .unwrap();
    success(p.cmd(&["migrate", ".", "--min-mib=0", "--cold-secs=1"]));
    assert!(p.path("flash/future").exists());
    success(p.cmd(&["migrate", ".", "--min-mib=0", "--cold-secs=0"]));
    assert!(!p.path("flash/future").exists());
    success(p.cmd(&["get", ".", "future", "result"]));
    assert_eq!(fs::read(p.path("result")).unwrap(), b"payload");
}

#[test]
fn reused_name_keeps_the_renamed_file_intact() {
    let p = Pool::new();
    p.configure("-", "0");
    p.write("a", "original");
    success(p.cmd(&["put", ".", "90", "a"]));
    let receipt = fs::read_to_string(p.path("files/a")).unwrap();
    p.write("files/a", format!("{} a\n", receipt.trim()));
    fs::rename(p.path("files/a"), p.path("files/b")).unwrap();
    p.write("a", "replacement");
    success(p.cmd(&["put", ".", "90", "a"]));
    success(p.cmd(&["get", ".", "a", "new"]));
    success(p.cmd(&["get", ".", "b", "old"]));
    assert_eq!(fs::read(p.path("new")).unwrap(), b"replacement");
    assert_eq!(fs::read(p.path("old")).unwrap(), b"original");
}

#[test]
fn broken_file_does_not_desynchronize_the_volume_stream() {
    let p = Pool::new();
    p.write("flash/short", b"x");
    p.write("flash/healthy", b"abc");
    let mut worker = Command::new(BIN)
        .current_dir(p.dir.path())
        .args(["serve-shared", "flash", &p.ssd])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = worker.stdin.take().unwrap();
    input
        .write_all(b"READ 0 5 short\nGET 5 short\nREAD 0 3 healthy\nGET 3 healthy\n")
        .unwrap();
    drop(input);
    let output = success(worker.wait_with_output().unwrap());
    let (hello, rest) = output.split_once('\n').unwrap();
    assert!(hello.starts_with("KURA5 "));
    assert_eq!(rest, "ERROR\nERROR\nDATA\nabcDATA 3\nabc");
}

#[test]
fn batch_get_keeps_outputs_separate_and_rejects_ambiguous_pairs() {
    let p = Pool::new();
    p.write("a", "one");
    p.write("b", "two");
    p.write("c", vec![7; 4 << 20]);
    success(p.cmd(&["put", ".", "90", "a", "c", "b"]));
    p.fail(&["get", ".", "a", "out", "b"]);
    p.fail(&["get", ".", "a", "out", "b", "out"]);
    assert!(!p.path("out").exists());
    success(p.cmd(&["get", ".", "a", "aa", "b", "bb", "c", "cc"]));
    for n in ["a", "b", "c"] {
        assert_eq!(
            fs::read(p.path(n)).unwrap(),
            fs::read(p.path(&n.repeat(2))).unwrap()
        );
    }
}

#[test]
fn patch_requires_intact_base_and_explicit_commit() {
    use sha2::{Digest, Sha256};
    let p = Pool::new();
    let src = b"abcdef";
    p.write("flash/original", src);
    let digest = |payload: &[u8]| {
        Sha256::digest(payload)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let request = |hash: &str, start: u64, end: u64, commit: bool| {
        let mut worker = Command::new(BIN)
            .current_dir(p.dir.path())
            .args(["serve-shared", "flash", &p.ssd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut pipe = worker.stdin.take().unwrap();
        let mut reader = BufReader::new(worker.stdout.take().unwrap()).lines();
        assert!(reader.next().unwrap().unwrap().starts_with("KURA5 "));
        writeln!(pipe, "PATCH 6 3 9 1 0 {hash} version original").unwrap();
        let status = reader.next().unwrap().unwrap();
        if status == "READY" {
            let mut buf = start.to_be_bytes().to_vec();
            buf.extend(end.to_be_bytes());
            buf.extend(b"xx");
            pipe.write_all(&buf).unwrap();
            if start == 5 && end == 7 {
                assert_eq!(reader.next().unwrap().unwrap(), digest(&buf));
                if commit {
                    writeln!(pipe, "COMMIT").unwrap();
                    assert!(
                        reader
                            .next()
                            .unwrap()
                            .unwrap()
                            .ends_with(&digest(b"abc\0\0xx\0\0"))
                    );
                }
            }
        }
        drop(pipe);
        worker.wait().unwrap();
        status
    };
    let hash = digest(src);
    assert_eq!(request(&"0".repeat(64), 5, 7, true), "ERROR");
    assert_eq!(request(&hash, 5, 7, false), "READY");
    assert_eq!(request(&hash, 8, 10, false), "READY");
    assert_eq!(fs::read_dir(p.path("flash")).unwrap().count(), 2);
    assert_eq!(request(&hash, 5, 7, true), "READY");
    assert_eq!(fs::read(p.path("flash/original")).unwrap(), src);
    assert_eq!(fs::read(p.path("flash/version")).unwrap(), b"abc\0\0xx\0\0");
}

#[cfg(target_os = "linux")]
#[test]
fn local_clone_is_scoped_and_has_an_aligned_stream_fallback() {
    let p = Pool::new();
    let data = vec![123; (1 << 20) + 19];
    let digest = format!("b3:{}", blake3::hash(&data));
    let start = |authorize: bool| {
        let mut child = Command::new(BIN);
        child
            .current_dir(p.dir.path())
            .args(["serve-shared", "flash", &p.ssd]);
        if authorize {
            child.args(["--stage-dir", "."]);
        }
        let mut child = child
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut replies = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(replies.next().unwrap().unwrap().starts_with("KURA5 "));
        (child.stdin.take().unwrap(), replies, child)
    };
    p.write(".edit-good", &data);
    let size = data.len();
    for (allowed, src) in [
        (false, ".edit-good"),
        (true, ".edit-../escape"),
        (true, "bad"),
    ] {
        let (mut input, mut replies, mut child) = start(allowed);
        writeln!(input, "BCLONE {src} {size} 0 denied").unwrap();
        drop(input);
        assert!(replies.next().is_none());
        assert!(!child.wait().unwrap().success());
        assert!(!p.path("flash/denied").exists());
    }
    let (mut input, mut replies, mut child) = start(true);
    let mut reply = || replies.next().unwrap().unwrap();
    // No stage found and a symlink both fall back to a verified stream.
    std::os::unix::fs::symlink(".edit-good", p.path(".edit-link")).unwrap();
    for (src, name) in [
        (".edit-missing", "missing"),
        (".edit-link", "link"),
        (".edit-good", "version"),
    ] {
        writeln!(input, "BCLONE {src} {size} 0 {name}").unwrap();
        match reply().as_str() {
            "CLONED" => {
                assert_eq!(src, ".edit-good");
                assert_eq!(reply(), digest);
                writeln!(input, "ABORT").unwrap();
                assert_eq!(reply(), "ABORTED");
                assert!(!p.path("flash/version").exists());
            }
            "READY" => {
                input.write_all(&data).unwrap();
                assert_eq!(reply(), digest);
                writeln!(input, "COMMIT").unwrap();
                assert!(reply().starts_with("DONE "));
                assert_eq!(fs::read(p.path(&format!("flash/{name}"))).unwrap(), data);
            }
            s => panic!("unexpected clone response {s}"),
        }
        writeln!(input, "STAT").unwrap();
        reply().parse::<u64>().unwrap();
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    assert!(fs::read_dir(p.path("flash")).unwrap().all(|e| {
        !e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".kura-stage-")
    }));
}

#[test]
fn import_reservation_allows_only_reads_of_published_files() {
    let p = Pool::new();
    p.configure("-", "0");
    p.write("baseline", "previous");
    success(p.cmd(&["put", ".", "90", "baseline"]));
    let open = |op: &str| {
        Command::new(BIN)
            .current_dir(p.dir.path())
            .args([op, "flash", &p.ssd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut importer = open("serve");
    let mut out = BufReader::new(importer.stdout.take().unwrap()).lines();
    let mut pipe = importer.stdin.take().unwrap();
    assert!(out.next().unwrap().unwrap().starts_with("KURA5 "));
    writeln!(pipe, "PUT 12345 0 incoming").unwrap();
    assert_eq!(out.next().unwrap().unwrap(), "READY");
    pipe.write_all(b"first few bytes").unwrap();
    assert!(!open("serve").wait_with_output().unwrap().status.success());
    p.fail(&["get", ".", "incoming", "premature"]);
    assert!(!p.path("premature").exists());
    success(p.cmd(&["get", ".", "baseline", "restored"]));
    assert_eq!(fs::read(p.path("restored")).unwrap(), b"previous");
    let mut other = open("serve-shared");
    writeln!(other.stdin.as_mut().unwrap(), "PUT 1 0 concurrent").unwrap();
    let results = other.wait_with_output().unwrap();
    assert!(!results.status.success());
    assert!(!String::from_utf8(results.stdout).unwrap().contains("READY"));
    assert!(!p.path("flash/concurrent").exists());
    drop(pipe);
    assert!(!importer.wait().unwrap().success());
    assert!(!p.path("flash/incoming").exists());
    assert!(open("serve").wait_with_output().unwrap().status.success());
}

#[test]
fn packed_receipts_are_distinct_and_queued_get_stops_at_corruption() {
    let p = Pool::new();
    p.configure("1", "0");
    let names: Vec<_> = (0..36).map(|i| format!("part-{i}")).collect();
    let mut args = vec!["put", ".", "90"];
    for (i, name) in names.iter().enumerate() {
        p.write(name, vec![i as u8; i * 128]);
        args.push(name);
    }
    let output = success(p.cmd(&args));
    assert_eq!(output.matches("pack=32 ").count(), 32);
    assert_eq!(output.matches("pack=4 ").count(), 4);
    for name in &names {
        assert_eq!(
            fs::read(p.path(name)).unwrap(),
            fs::read(p.path("flash").join(name)).unwrap()
        );
    }
    p.write("flash/part-2", vec![0u8; 256]);
    p.fail(&[
        "get", ".", "part-0", "a", "part-1", "b", "part-2", "c", "part-3", "d",
    ]);
    assert_eq!(fs::read(p.path("a")).unwrap(), b"");
    assert_eq!(fs::read(p.path("b")).unwrap(), vec![1u8; 128]);
    assert!(!p.path("c").exists() && !p.path("d").exists());
    p.verify("part-3", "flash");
}

#[test]
fn grouping_sidecars_respects_the_budget_for_earlier_files() {
    let p = Pool::new();
    p.configure("-", "0");
    p.write("preview", vec![8; 400 * 1024]);
    p.write("photo", vec![3; 2400 * 1024]);
    p.write("notes", vec![9; 400 * 1024]);
    let out = success(p.cmd(&["put", ".", "90MB/s", "preview", "photo", "notes"]));
    assert_eq!(out.matches("pack=2 ").count(), 2);
    for name in ["preview", "photo", "notes"] {
        p.verify(name, "flash");
    }
    // A three-MiB budget fits the first two inputs, but not all three.
    // Skipping over 'photo' must not consume its share of flash.
    p.configure("3", "0");
    for (src, copy) in [("preview", "a"), ("photo", "b"), ("notes", "c")] {
        fs::copy(p.path(src), p.path(copy)).unwrap();
    }
    p.fail(&["put", "--blake3", ".", "90MB/s", "a", "b", "c"]);
    p.verify("a", "flash");
    p.verify("b", "flash");
    assert!(!p.path("files/c").exists());
    assert!(!p.path("flash/c").exists());
}

#[test]
fn packed_import_checks_budget_and_never_replaces_a_foreign_key() {
    let p = Pool::new();
    p.configure("1", "0");
    for n in ["a", "b", "c"] {
        p.write(n, vec![1; 400 * 1024]);
    }
    p.fail(&["put", "--blake3", ".", "90", "a", "b", "c"]);
    p.verify("a", "flash");
    p.verify("b", "flash");
    assert!(!p.path("files/c").exists());
    p.write("flash/c", "foreign");
    p.write("d", "tail");
    p.fail(&["put", ".", "90", "c", "d"]);
    assert_eq!(fs::read(p.path("flash/c")).unwrap(), b"foreign");
    assert!(!p.path("files/c").exists() && !p.path("files/d").exists());
    assert!(fs::read_dir(p.path("pending")).unwrap().next().is_none());
}

#[test]
fn concurrent_reads_publish_ordered_prefix_and_cancel_on_other_volume_error() {
    let p = Pool::new();
    p.configure("-", "0");
    p.write("first", "published");
    p.write("bad", "original");
    success(p.cmd(&["put", ".", "90", "first", "bad"]));
    p.configure("0", "-");
    let later: Vec<_> = (0..20).map(|i| format!("later-{i}")).collect();
    let mut args = vec!["put", "--blake3", ".", "90"];
    for n in &later {
        p.write(n, vec![42; 131072]);
        args.push(n);
    }
    success(p.cmd(&args));
    p.write("flash/bad", "tampered");
    let mut pairs = vec!["get", ".", "first", "one", "bad", "two"];
    let dest: Vec<_> = later.iter().map(|n| format!("out-{n}")).collect();
    for (n, out) in later.iter().zip(&dest) {
        pairs.extend([n.as_str(), out.as_str()]);
    }
    p.fail(&pairs);
    assert_eq!(fs::read(p.path("one")).unwrap(), b"published");
    assert!(!p.path("two").exists() && dest.iter().all(|n| !p.path(n).exists()));
    p.write("flash/bad", "original");
    fs::remove_file(p.path("one")).unwrap();
    success(p.cmd(&pairs));
    assert_eq!(fs::read(p.path("two")).unwrap(), b"original");
    assert!(
        dest.iter()
            .all(|n| fs::read(p.path(n)).unwrap() == vec![42; 131072])
    );
}

#[test]
fn pack_rejects_bad_limits_paths_and_duplicates_before_ready() {
    let p = Pool::new();
    for manifest in [
        "PACK 0 0 blake3\n",
        "PACK 33 0 sha256\n",
        "PACK 2 0 unknown\n",
        "PACK 2 0 sha256\n0 a\n0 a\n",
        "PACK 2 0 blake3\n1 a\n1 ../escape\n",
        "PACK 2 0 sha256\n1048577 a\n1 b\n",
        "PACK 5 0 sha256\n1048576 a\n1048576 b\n1048576 c\n1048576 d\n1 e\n",
        "PACK 2 18446744073709551615 blake3\n1 a\n1 b\n",
    ] {
        let mut worker = Command::new(BIN)
            .current_dir(p.dir.path())
            .args(["serve", "flash", &p.ssd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        worker
            .stdin
            .as_mut()
            .unwrap()
            .write_all(manifest.as_bytes())
            .unwrap();
        let out = worker.wait_with_output().unwrap();
        assert!(!out.status.success(), "{manifest}");
        assert_eq!(String::from_utf8(out.stdout).unwrap().lines().count(), 1);
        assert_eq!(fs::read_dir(p.path("flash")).unwrap().count(), 1);
    }
    assert!(!p.path("escape").exists());
}

#[test]
fn counters_cover_grouped_writes_migration_and_ssd_only_fallback() {
    let p = Pool::new();
    p.configure("-@0MB", "-");
    p.write("a", vec![1; 1000]);
    p.write("b", vec![2; 2000]);
    success(p.cmd(&["put", ".", "400MB/s", "a", "b"]));
    assert!(success(p.cmd(&["wear", "."])).contains("Ssd written_MB=0.003000 commits=1"));
    p.write("bulk", vec![3; 2_000_000]);
    success(p.cmd(&["put", ".", "400MB/s", "bulk"]));
    p.verify("bulk", "disk");
    success(p.cmd(&["migrate", ".", "--min-mib=0", "--cold-secs=0"]));
    let report = success(p.cmd(&["wear", "."]));
    assert!(
        report.contains("Hdd written_MB=2.001000 commits=2 migrated_MB=0.001000")
            || report.contains("Hdd written_MB=2.002000 commits=2 migrated_MB=0.002000"),
        "{report}"
    );
    fs::rename(p.path("disk"), p.path("off")).unwrap();
    p.write("spare", vec![4; 2_000_000]);
    success(p.cmd(&["put", "--blake3", ".", "400MB/s", "spare"]));
    p.verify("spare", "flash");
    assert!(success(p.cmd(&["wear", "."])).contains("Ssd written_MB=2.003000 commits=2"));
    p.configure("1@0MB", "-");
    p.write("limited", vec![5; 2_000_000]);
    p.fail(&["put", ".", "400MB/s", "limited"]);
    assert!(!p.path("flash/limited").exists());
    fs::rename(p.path("off"), p.path("disk")).unwrap();
    p.configure("-", "-@100MB");
    p.fail(&["status", "."]);
}

#[test]
fn soft_target_counts_across_commands_and_resets_by_utc_day() {
    let p = Pool::new();
    p.configure("-@3MB", "-");
    // Keep the initial paths deterministic even on a slow CI filesystem.
    let nodes = fs::read_to_string(p.path("nodes")).unwrap();
    p.write("nodes", nodes.replace(" hdd 90 ", " hdd 1 "));
    for name in ["first", "second", "nextday"] {
        p.write(name, vec![1; 2_000_000]);
    }
    success(p.cmd(&["put", ".", "400MB/s", "first"]));
    p.verify("first", "flash");
    success(p.cmd(&["put", ".", "400MB/s", "second"]));
    p.verify("second", "disk");
    p.write(
        &format!("stats/{}.writes", p.ssd),
        "2000000 1 0 1 2000000\n",
    );
    success(p.cmd(&["put", ".", "400MB/s", "nextday"]));
    p.verify("nextday", "flash");
    let report = success(p.cmd(&["wear", "."]));
    assert!(
        report.contains("written_MB=4.000000 commits=2 migrated_MB=0.000000 today_MB=2.000000"),
        "{report}"
    );
}

#[test]
fn persistent_drain_keeps_existing_files_readable_and_excludes_new_placement() {
    let p = Pool::new();
    p.write("held", b"old");
    success(p.cmd(&["put", ".", "100MB/s", "held"]));
    let original = fs::read_to_string(p.path("nodes")).unwrap();
    p.write("original", &original);
    p.write("nodes", original.replace(" ssd ", " ssd:drain "));
    success(p.cmd(&["protect", "."]));
    p.verify("held", "flash");
    p.fail(&["clone", ".", "held", "branch"]);
    p.write("fresh", b"new");
    success(p.cmd(&["put", ".", "100MB/s", "fresh"]));
    p.verify("fresh", "disk");
    success(p.cmd(&["restore", "rebuilt", "original"]));
    let rows = fs::read_to_string(p.path("rebuilt/nodes")).unwrap();
    assert!(rows.contains("ssd:drain"));
    success(p.cmd(&["audit", "rebuilt"]));
}
