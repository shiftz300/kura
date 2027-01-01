use crate::wire::*;
use kura::router::{Medium, Node, Profile};
use std::{
    env, fs,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub struct Target {
    pub id: u64,
    pub medium: Medium,
    pub stats: PathBuf,
    speed: u64,
    floor: u64,
    budget: u64,
    host: String,
    program: String,
    root: String,
}

pub fn mib(value: &str) -> io::Result<u64> {
    number(value)?
        .checked_mul(MIB)
        .ok_or_else(|| io::Error::other("size overflow"))
}

pub fn targets(pool: &str) -> io::Result<Vec<Target>> {
    let mut targets = Vec::new();
    for entry in fs::read_to_string(std::path::Path::new(pool).join("nodes"))?.lines() {
        let entry = entry.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = entry.split_whitespace().collect();
        let [id, kind, speed, floor, budget, host, program, root] = fields[..] else {
            return Err(io::Error::other(
                "expected ID MEDIUM MiB/s FLOOR_MiB BUDGET_MiB HOST PROGRAM ROOT",
            ));
        };
        let id = number(id)?;
        check(
            !targets.iter().any(|t: &Target| t.id == id),
            "duplicate volume ID",
        )?;
        let medium = match kind {
            "ssd" => Medium::Ssd,
            "hdd" => Medium::Hdd,
            _ => return Err(io::Error::other("unknown medium")),
        };
        let speed = mib(speed)?;
        check(speed > 0, "invalid initial speed")?;
        check(root.starts_with('/'), "absolute root required")?;
        if host != "-" {
            // SSH passes a command string to a remote shell. Only simple tokens are allowed.
            let simple = |s: &str| {
                s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            };
            check(
                !host.starts_with('-') && simple(host),
                "use an SSH config alias",
            )?;
            for path in [program, root] {
                check(
                    path.starts_with('/') && path.split('/').all(simple),
                    "unsafe remote path",
                )?;
            }
        }
        targets.push(Target {
            id,
            medium,
            stats: Path::new(pool).join("stats").join(id.to_string()),
            speed,
            floor: mib(floor)?,
            budget: if budget == "-" {
                u64::MAX
            } else {
                mib(budget)?
            },
            host: host.into(),
            program: program.into(),
            root: root.into(),
        });
    }
    check(!targets.is_empty(), "empty node list")?;
    Ok(targets)
}

pub struct Session {
    pub input: BufReader<ChildStdout>,
    pub output: ChildStdin,
    // Close both pipes before waiting, including on a partially consumed GET.
    _reap: Reap,
    pub node: Node,
    pub floor: u64,
    pub refreshed: Instant,
    stats: PathBuf,
    seed: u64,
    pub capacity: u64,
    save_at: Option<Instant>,
    dirty: bool,
    pub migration: bool,
    #[cfg(target_os = "linux")]
    pub patch_supported: bool,
}

struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.wait();
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Target {
    // The configured medium and seed rate form part of the calibration.
    fn learned(&self) -> Option<Profile> {
        let record = fs::read_to_string(&self.stats).ok()?;
        let mut fields = record.split_whitespace();
        let mut next = || fields.next()?.parse::<u64>().ok();
        let stamp = next()?;
        if now().checked_sub(stamp)? > 7 * 86400
            || next()? != self.speed
            || next()? != u64::from(self.medium == Medium::Ssd)
        {
            return None;
        }
        let profile = Profile {
            bytes_per_second: next()?,
            setup_us: next()?,
            sync_us: Some(next()?),
        };
        (profile.bytes_per_second != 0).then_some(profile)
    }

    pub fn connect(&self) -> io::Result<Session> {
        self.start("serve")
    }

    pub fn shared(&self) -> io::Result<Session> {
        self.start("serve-shared")
    }

    fn start(&self, op: &str) -> io::Result<Session> {
        let mut cmd = if self.host == "-" {
            Command::new(env::current_exe()?)
        } else {
            let mut ssh = Command::new("ssh");
            ssh.args([
                "-T",
                "-oBatchMode=yes",
                "-oStrictHostKeyChecking=yes",
                "-oConnectTimeout=5",
                "-oServerAliveInterval=10",
                "-oServerAliveCountMax=3",
                "-oClearAllForwardings=yes",
                &self.host,
                &self.program,
            ]);
            ssh
        };
        let mut child = cmd
            .arg(op)
            .arg(&self.root)
            .arg(self.id.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut state = Session {
            input: BufReader::new(child.stdout.take().unwrap()),
            output: child.stdin.take().unwrap(),
            _reap: Reap(child),
            floor: self.floor,
            stats: self.stats.clone(),
            seed: self.speed,
            capacity: 0,
            save_at: None,
            dirty: false,
            migration: false,
            #[cfg(target_os = "linux")]
            patch_supported: false,
            refreshed: Instant::now(),
            node: Node {
                id: self.id,
                medium: self.medium,
                writable: true,
                expires_ms: u64::MAX,
                queue_us: 0,
                available_bytes: 0,
                write_budget_bytes: self.budget,
                profile: Profile {
                    bytes_per_second: self.speed,
                    setup_us: 1_000,
                    sync_us: Some(if self.medium == Medium::Ssd {
                        1_000
                    } else {
                        10_000
                    }),
                },
            },
        };
        let hello = line(&mut state.input)?;
        #[cfg(target_os = "linux")]
        {
            state.patch_supported = hello.starts_with(&format!("{VERSION} "));
        }
        let free = hello
            .strip_prefix(&format!("{VERSION} {} ", self.id))
            .or_else(|| hello.strip_prefix(&format!("KURA2 {} ", self.id)))
            .ok_or_else(|| io::Error::other("wrong volume or protocol"))?;
        let (free, total) = free.split_once(' ').unwrap_or((free, free));
        state.capacity = number(total)?.saturating_sub(self.floor);
        state.set_free(number(free)?);
        state.node.profile = self.learned().unwrap_or(state.node.profile);
        Ok(state)
    }
}

impl Session {
    pub fn checked(&mut self, key: &str, hash: &str, retire: bool) -> io::Result<()> {
        name_ok(key)?;
        let op = if retire { "RETIRE" } else { "CHECK" };
        send(&mut self.output, &format!("{op} {hash} {key}"))?;
        expect(&mut self.input, "OK")
    }

    #[cfg(target_os = "linux")]
    pub fn range(&mut self, key: &str, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        name_ok(key)?;
        for (i, chunk) in buf.chunks_mut(BLOCK).enumerate() {
            send(
                &mut self.output,
                &format!("READ {} {} {key}", offset + (i * BLOCK) as u64, chunk.len()),
            )?;
            expect(&mut self.input, "DATA")?;
            self.input.read_exact(chunk)?;
        }
        Ok(())
    }

    pub fn set_free(&mut self, free: u64) {
        self.refreshed = Instant::now();
        self.node.available_bytes = free.saturating_sub(self.floor);
        self.node.writable = free > 0 && free >= self.floor;
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        send(&mut self.output, "STAT")?;
        let free = number(&line(&mut self.input)?)?;
        self.set_free(free);
        Ok(())
    }

    pub fn begin_read(&mut self, name: &str, size: u64, recovery: bool) -> io::Result<()> {
        name_ok(name)?;
        let cmd = if recovery { "RECOVER" } else { "GET" };
        send(&mut self.output, &format!("{cmd} {size} {name}"))?;
        expect(&mut self.input, &format!("DATA {size}"))
    }

    pub fn fetch(
        &mut self,
        name: &str,
        size: u64,
        hash: &str,
        mut dest: impl Write,
        recovery: bool,
    ) -> io::Result<()> {
        self.begin_read(name, size, recovery)?;
        let actual = stream(&mut self.input, size, |_, bytes| dest.write_all(bytes))?;
        check(actual == hash, "readback checksum mismatch")
    }

    fn checkpoint(&mut self) {
        self.save_at = Some(Instant::now());
        if let Err(e) = self.save_profile() {
            eprintln!("profile save failed: {e}");
        } else {
            self.dirty = false;
        }
    }
    fn save_profile(&self) -> io::Result<()> {
        let dir = self.stats.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let p = self.node.profile;
        writeln!(
            file,
            "{} {} {} {} {} {}",
            now(),
            self.seed,
            u8::from(self.node.medium == Medium::Ssd),
            p.bytes_per_second,
            p.setup_us,
            p.sync_us.unwrap_or(0)
        )?;
        file.persist(&self.stats).map_err(|e| e.error)?;
        Ok(())
    }

    /// The caller durably records the intended transaction or validates a
    /// migration against the original digest before allowing publication.
    pub fn upload(
        &mut self,
        name: &str,
        bytes: u64,
        input: impl Read,
        before_commit: impl FnOnce(&str) -> io::Result<()>,
    ) -> io::Result<(String, u64, u64, u64)> {
        name_ok(name)?;
        check(
            self.node.writable
                && bytes <= self.node.available_bytes
                && bytes <= self.node.write_budget_bytes,
            "write exceeds capacity or budget",
        )?;

        let start = Instant::now();
        let out = &mut self.output;
        send(out, &format!("PUT {bytes} {} {name}", self.floor))?;
        match line(&mut self.input)?.as_str() {
            "READY" => {}
            "EXISTS" => return Err(io::ErrorKind::AlreadyExists.into()),
            _ => return Err(io::Error::other("volume rejected PUT")),
        }
        let setup = elapsed_us(start);
        let payload = Instant::now();
        let hash = stream(input, bytes, |_, b| out.write_all(b))?;
        out.flush()?;
        expect(&mut self.input, &hash)?;
        let transfer = elapsed_us(payload);
        before_commit(&hash)?;
        let sync_start = Instant::now();
        send(out, "COMMIT")?;
        let ack = line(&mut self.input)?;
        let free = number(
            ack.strip_prefix("DONE ")
                .ok_or_else(|| io::Error::other("commit not confirmed"))?,
        )?;
        let sync = elapsed_us(sync_start);
        self.set_free(free);

        let node = &mut self.node;
        if node.write_budget_bytes != u64::MAX {
            node.write_budget_bytes -= bytes;
        }
        // Migration timings include the source read. They do not describe
        // foreground writes, and must not overwrite the interactive profile.
        if !self.migration {
            node.profile.observe_setup(setup);
            node.profile.observe_sync(sync);
            if bytes >= 4 * MIB {
                node.profile.observe_transfer(bytes, transfer);
            }
            self.dirty = true;
            if self.save_at.is_none_or(|t| t.elapsed().as_secs() >= 30) {
                self.checkpoint();
            }
        }
        Ok((hash, setup, transfer, sync))
    }
}
fn elapsed_us(t: Instant) -> u64 {
    t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.dirty {
            self.checkpoint();
        }
    }
}

#[cfg(target_os = "linux")]
impl Session {
    pub fn patch(
        &mut self,
        base: &crate::pool::Record,
        key: &str,
        file: &fs::File,
        keep: u64,
        ranges: &[std::ops::Range<u64>],
    ) -> io::Result<String> {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::FileExt;
        let size = file.metadata()?.len();
        check(
            self.patch_supported && self.node.id == base.id && ranges.len() <= MAX_EXTENTS,
            "invalid patch target",
        )?;
        check(
            self.node.writable
                && size <= self.node.available_bytes
                && size <= self.node.write_budget_bytes,
            "patch exceeds capacity or budget",
        )?;
        let request = format!(
            "PATCH {} {keep} {size} {} {} {} {key} {}",
            base.size,
            ranges.len(),
            self.floor,
            base.hash,
            base.key
        );
        send(&mut self.output, &request)?;
        expect(&mut self.input, "READY")?;
        let mut payload = Sha256::new();
        let mut buf = vec![0; BLOCK];
        for range in ranges {
            let mut pos = range.start;
            let mut header = [0u8; 16];
            header[..8].copy_from_slice(&pos.to_be_bytes());
            header[8..].copy_from_slice(&range.end.to_be_bytes());
            payload.update(header);
            self.output.write_all(&header)?;
            while pos < range.end {
                let n = (range.end - pos).min(BLOCK as u64) as usize;
                file.read_exact_at(&mut buf[..n], pos)?;
                payload.update(&buf[..n]);
                self.output.write_all(&buf[..n])?;
                pos += n as u64;
            }
        }
        self.output.flush()?;
        expect(&mut self.input, &hex_digest(payload))?;
        send(&mut self.output, "COMMIT")?;
        let ack = line(&mut self.input)?;
        let (free, digest) = ack
            .strip_prefix("DONE ")
            .and_then(|s| s.split_once(' '))
            .ok_or_else(|| io::Error::other("patch commit not confirmed"))?;
        check(
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid digest",
        )?;
        self.set_free(number(free)?);
        // Charge the full version conservatively: fallback copies can be physical.
        if self.node.write_budget_bytes != u64::MAX {
            self.node.write_budget_bytes -= size;
        }
        Ok(digest.into())
    }
}
