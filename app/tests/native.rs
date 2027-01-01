#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
};
use tempfile::tempdir;

const BIN: &str = env!("CARGO_BIN_EXE_kura");

struct Listener(Child);
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn mutual_tls_checks_both_peers_and_volume_before_storage_io() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let id = run(root, &["init", "volume"]);
    for label in ["node", "client", "other"] {
        run(root, &["identity", label]);
        assert_eq!(
            root.join(label)
                .join("key.der")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
    let mut server = Listener(
        Command::new(BIN)
            .current_dir(root)
            .args(["listen", "volume", "127.0.0.1:0", "node", "client/cert.der"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let banner = BufReader::new(server.0.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    let addr = banner.split_whitespace().nth(1).unwrap();
    assert!(banner.ends_with(&id));
    let configure = |vol: &str, local: &str, peer: &str| {
        let path = root.display();
        fs::write(
            root.join("nodes"),
            format!("{vol} ssd 100 0 - tls://{addr} {path}/{local} {path}/{peer}/cert.der\n"),
        )
        .unwrap();
    };
    fs::write(root.join("a"), b"one").unwrap();
    let reject = || {
        let out = Command::new(BIN)
            .current_dir(root)
            .args(["put", ".", "90", "a"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(!root.join("volume/a").exists());
        assert!(!root.join("files/a").exists());
    };
    configure(&id, "other", "node");
    reject();
    configure(&id, "client", "other");
    reject();
    configure("0", "client", "node");
    reject();
    configure(&id, "client", "node");
    assert!(run(root, &["status", "."]).contains("writable=true"));
    let payload = vec![0x65; 2_200_017];
    fs::write(root.join("b"), &payload).unwrap();
    run(root, &["put", ".", "90", "a", "b"]);
    run(root, &["get", ".", "b", "result-b", "a", "result-a"]);
    assert_eq!(fs::read(root.join("result-a")).unwrap(), b"one");
    assert_eq!(fs::read(root.join("result-b")).unwrap(), payload);
    assert_eq!(fs::read(root.join("volume/b")).unwrap(), payload);
}
