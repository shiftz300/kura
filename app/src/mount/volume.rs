//! Local control channel of the existing mount. Only the mounting UID can
//! issue requests, and membership changes run between mover transactions.
use super::*;
use crate::{
    session,
    wire::{number, send},
};
use std::{
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    sync::Weak,
};

fn address(pool: &Path) -> io::Result<SocketAddr> {
    let digest = blake3::hash(pool.as_os_str().as_encoded_bytes());
    SocketAddr::from_abstract_name(format!(
        "kura-{}-{digest}",
        rustix::process::geteuid().as_raw()
    ))
}

fn owner(stream: &UnixStream) -> io::Result<()> {
    check(
        rustix::net::sockopt::socket_peercred(stream)?.uid == rustix::process::geteuid(),
        "wrong mount owner",
    )
}

pub fn command(pool: &str, args: &[String]) -> io::Result<()> {
    let request = match args {
        [] if io::stdout().is_terminal() => "summary".to_owned(),
        [] => "status".to_owned(),
        [op, kind, dir] if op == "add" => {
            let path = fs::canonicalize(dir)?;
            let marker = path.join(".kura-id");
            let meta = fs::symlink_metadata(&marker)?;
            check(
                meta.is_file() && meta.len() <= 32,
                "expected a volume initialized by kura init",
            )?;
            let id = number(fs::read_to_string(marker)?.trim())?;
            format!("add {}", pool::local_row(kind, &path, id)?)
        }
        _ => args.join(" "),
    };
    check(
        request.len() < 4096
            && args
                .iter()
                .all(|s| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control())),
        "invalid volume command",
    )?;
    let mut stream = UnixStream::connect_addr(&address(&fs::canonicalize(pool)?)?)
        .map_err(|e| io::Error::other(format!("no running mount for this user: {e}")))?;
    owner(&stream)?;
    send(&mut stream, &request)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    match answer.strip_prefix("OK ") {
        Some(text) => {
            print!("{text}");
            Ok(())
        }
        None => Err(io::Error::other(
            answer
                .trim()
                .strip_prefix("ERR ")
                .unwrap_or("mount disconnected; check volume status before retrying")
                .to_owned(),
        )),
    }
}

pub(super) fn listen(pool: &str) -> io::Result<UnixListener> {
    let socket = UnixListener::bind_addr(&address(Path::new(pool))?)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

#[derive(Default)]
struct Mover {
    disks: Vec<Link>,
    sources: HashMap<u64, Link>,
    queue: VecDeque<migration::Transfer>,
    burst: bool,
    last_error: String,
}

fn row_id(row: &str) -> Option<u64> {
    row.split_whitespace().next()?.parse().ok()
}

impl Mover {
    fn status(&self, pool: &str, state: &Weak<Mutex<State>>, compact: bool) -> io::Result<String> {
        use std::fmt::Write;
        let nodes = targets(pool)?;
        let loads = migration::inventory(pool)?;
        let journal = migration::journal(Path::new(pool))?;
        let health = session::dial_metadata(&nodes);
        let mount = state.upgrade().ok_or_else(|| err(libc::ENODEV))?;
        // Do not hold the foreground lock while formatting or waiting for
        // worker processes to exit. Count open versions once across all IDs.
        let mut counts = HashMap::<u64, usize>::new();
        {
            let s = mount.lock().unwrap();
            for r in s.open.values().filter_map(|h| h.base.as_ref()) {
                *counts.entry(r.id).or_default() += 1;
            }
        }
        let mut result = String::new();
        if compact {
            writeln!(
                result,
                "{:<20} {:<4} {:<8} {:<8} {:>7} {:>11} {:>5} {:>7} {:>6} {:>6}",
                "VOLUME",
                "TYPE",
                "STATE",
                "LINK",
                "FILES",
                "MB",
                "OPEN",
                "PENDING",
                "MOVING",
                "QUEUED"
            )
            .unwrap();
        }
        for (t, (_, conn)) in nodes.iter().zip(health) {
            let n = loads.get(&t.id).copied().unwrap_or_default();
            let opened = counts.get(&t.id).copied().unwrap_or_default();
            let moving = journal
                .as_ref()
                .is_some_and(|(_, a, b)| a.id == t.id || b.id == t.id);
            let mode = if t.draining { "draining" } else { "active" };
            let connected = conn.is_ok();
            let queued = self.queue.iter().filter(|job| job.old.id == t.id).count();
            if compact {
                let link = if connected { "online" } else { "offline" };
                writeln!(result,"{:<20} {:<4?} {mode:<8} {link:<8} {:>7} {:>11.2} {opened:>5} {:>7} {:>6} {queued:>6}",
                    t.id,t.medium,n.files,n.bytes as f64/1e6,n.pending,if moving{"yes"}else{"-"}).unwrap();
                continue;
            }
            writeln!(result,
                "{} {:?} state={mode} online={connected} files={} bytes={} pending={} open={opened} moving={moving} queued={queued}",
                t.id,t.medium,n.files,n.bytes,n.pending
            ).unwrap();
        }
        if !self.last_error.is_empty() {
            writeln!(result, "mover: {}", self.last_error).unwrap();
        }
        Ok(result)
    }

    fn request(
        &mut self,
        pool: &str,
        config: &mut String,
        state: &Weak<Mutex<State>>,
        args: &[&str],
    ) -> io::Result<String> {
        let root = Path::new(pool);
        check(
            fs::read_to_string(root.join("nodes"))? == *config,
            "nodes edited outside mount; restore the file or remount",
        )?;
        if matches!(args, ["status" | "summary"]) {
            return self.status(pool, state, args == ["summary"]);
        }
        if args == ["balance"] {
            self.queue.clear();
            self.burst = true;
            self.last_error.clear();
            return Ok("balance scheduled".into());
        }
        let (op, id) = match args {
            ["add", id, _, _, _, _, _, _, _] => ("add", number(id)?),
            [op @ ("drain" | "cancel" | "remove" | "rejoin"), id] => (*op, number(id)?),
            _ => {
                return Err(io::Error::other(
                    "expected status, balance, add <nodes row>, or drain|cancel|remove|rejoin ID",
                ));
            }
        };
        let mut next = String::new();
        let old = session::parse_targets(pool, config)?;
        let existing = old.iter().find(|t| t.id == id);
        if op == "add" {
            check(existing.is_none(), "duplicate volume ID")?;
            let saved = root.join(".catalog-members");
            let known = saved.try_exists()?
                && fs::read_to_string(saved)?
                    .lines()
                    .any(|row| row_id(row) == Some(id));
            check(
                !(known || migration::inventory(pool)?.contains_key(&id)),
                "volume ID already referenced by catalog",
            )?;
            next.push_str(config);
            if !next.ends_with('\n') {
                next.push('\n');
            }
            next.push_str(&args[1..].join(" "));
            next.push('\n');
        } else {
            let member = existing.ok_or_else(|| io::Error::other("unknown volume"))?;
            match op {
                "drain" => check(
                    !member.draining && old.iter().any(|t| t.id != id && !t.draining),
                    "already draining or last active volume",
                )?,
                "remove" | "cancel" => check(member.draining, "drain the volume first")?,
                _ => {}
            }
            for row in config.lines() {
                if row_id(row) == Some(id) && op != "rejoin" {
                    if op == "remove" {
                        continue;
                    }
                    let mut cols: Vec<_> = row.split_whitespace().collect();
                    cols[1] = match (member.medium, op == "drain") {
                        (Medium::Ssd, true) => "ssd:drain",
                        (Medium::Hdd, true) => "hdd:drain",
                        (Medium::Ssd, false) => "ssd",
                        (Medium::Hdd, false) => "hdd",
                    };
                    next.push_str(&cols.join(" "));
                } else {
                    next.push_str(row);
                }
                next.push('\n');
            }
        }
        let proposed = session::parse_targets(pool, &next)?;
        check(proposed.iter().any(|t| !t.draining), "no active volumes")?;
        if op == "drain" {
            let others = proposed
                .iter()
                .filter(|t| !t.draining)
                .cloned()
                .collect::<Vec<_>>();
            check(
                session::dial_metadata(&others).iter().any(|(_, r)| {
                    r.as_ref()
                        .is_ok_and(|l| l.node.writable && l.node.write_budget_bytes != 0)
                }),
                "no other writable volume",
            )?;
        }
        let mut fresh = None;
        if op == "add" || op == "rejoin" {
            let t = proposed.iter().find(|t| t.id == id).unwrap();
            let mut link = t.shared()?;
            if op == "add" {
                check(
                    !t.draining && link.node.writable && link.node.write_budget_bytes > 0,
                    "new volume not writable",
                )?;
                link.check_empty(true)?;
            }
            fresh = Some(link);
        }
        let mount = state.upgrade().ok_or_else(|| err(libc::ENODEV))?;
        let mut s = mount.lock().unwrap();
        if matches!(op, "remove" | "rejoin") {
            check(
                !s.committing.values().any(|&v| v == id),
                "volume is committing a file, retry after sync",
            )?;
        }
        if op == "remove" {
            let counts = migration::inventory(pool)?.remove(&id).unwrap_or_default();
            check(
                counts.files == 0 && counts.pending == 0,
                "volume still has files or pending receipts",
            )?;
            check(
                !s.open
                    .values()
                    .any(|v| v.base.as_ref().is_some_and(|r| r.id == id)),
                "volume still in use",
            )?;
            check(
                !migration::journal(root)?.is_some_and(|(_, a, b)| a.id == id || b.id == id),
                "volume has an unfinished move",
            )?;
            let mut link = existing.unwrap().shared()?;
            link.check_empty(false)?;
            // A restored partial catalog may also carry fallback routes.
            let saved = root.join(".catalog-members");
            if saved.try_exists()? {
                let kept = fs::read_to_string(&saved)?
                    .lines()
                    .filter(|r| row_id(r) != Some(id))
                    .collect::<Vec<_>>()
                    .join("\n");
                replace(root, &saved, &kept, None)?;
            }
        }
        s.mirror
            .reconfigure(pool, config, &next, fresh.as_ref().map(|_| id))?;
        *config = next;
        if op == "remove" || op == "rejoin" {
            s.cached.retain(|v| *v != id);
            if let Some(link) = &mut fresh
                && let Some(prev) = s.links.iter().find(|l| l.id == id)
            {
                link.node.write_budget_bytes = prev.lock().link.node.write_budget_bytes;
            }
            s.links.retain(|l| l.id != id);
            self.disks.retain(|l| l.node.id != id);
            self.sources.remove(&id);
        }
        if let Some(link) = fresh {
            s.links.push(Volume::new(link));
        }
        if matches!(op, "drain" | "cancel") {
            if let Ok(v) = s.volume(id) {
                v.lock().link.set_draining(op == "drain");
            }
            for link in self.disks.iter_mut().filter(|l| l.node.id == id) {
                link.set_draining(op == "drain");
            }
        }
        self.queue.clear();
        self.last_error.clear();
        self.burst = op == "drain"
            || (matches!(op, "add" | "remove" | "rejoin")
                && s.opts.interval > 0
                && s.opts.balance > 0);
        if op == "rejoin"
            && migration::journal(root)?.is_some_and(|(_, a, b)| a.id == id || b.id == id)
            && let Err(e) = migration::resume(pool, &s.mirror)
        {
            self.last_error = format!("rejoined {id}, move recovery deferred: {e}");
            return Ok(self.last_error.clone());
        }
        Ok(format!("{op} {id} accepted"))
    }
}

fn receive(stream: &UnixStream) -> io::Result<String> {
    owner(stream)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut line = String::new();
    BufReader::new(stream).take(4097).read_line(&mut line)?;
    check(
        line.pop() == Some('\n') && !line.chars().any(char::is_control),
        "invalid request",
    )?;
    Ok(line)
}

pub(super) fn run(
    listener: UnixListener,
    state: Weak<Mutex<State>>,
    pool: &str,
    opts: Options,
    rx: mpsc::Receiver<(String, Record)>,
    mut config: String,
) {
    let mut mover = Mover::default();
    let mut next = Instant::now();
    let mut cold = next;
    let interval = Duration::from_secs(opts.interval);
    let deadline = |now: Instant| {
        now.checked_add(interval)
            .unwrap_or_else(|| now + Duration::from_secs(365 * 86400))
    };
    let mut tick = true;
    let mut draining = false;
    loop {
        if let Ok((mut stream, _)) = listener.accept() {
            let result = receive(&stream).and_then(|req| {
                let args = req.split_whitespace().collect::<Vec<_>>();
                let answer = mover.request(pool, &mut config, &state, &args)?;
                tick |= !matches!(args.as_slice(), ["status" | "summary"]);
                Ok(answer)
            });
            match result {
                Ok(answer) => {
                    let _ = writeln!(stream, "OK {}", answer.trim_end());
                }
                Err(e) => {
                    let _ = writeln!(stream, "ERR {e}");
                }
            }
        }
        if tick {
            draining =
                session::parse_targets(pool, &config).is_ok_and(|n| n.iter().any(|t| t.draining));
            let now = Instant::now();
            next = if draining || mover.burst {
                now
            } else {
                deadline(now)
            };
            cold = deadline(now);
            tick = false;
        }
        let delay = if mover.queue.is_empty() { 200 } else { 25 };
        let hot = match rx.recv_timeout(Duration::from_millis(delay)) {
            Ok(msg) => Some(msg),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let now = Instant::now();
        let due =
            now >= next && (draining || mover.burst || (opts.interval > 0 && opts.balance > 0));
        let cooling = opts.interval > 0 && now >= cold;
        if !due && !cooling && hot.is_none() {
            continue;
        }
        let Some(mount) = state.upgrade() else { break };
        let (mirror, active) = {
            let s = mount.lock().unwrap();
            (s.mirror.clone(), s.active.clone())
        };
        drop(mount);
        if due {
            next = if draining {
                now + Duration::from_secs(3)
            } else {
                deadline(now)
            };
        }
        if cooling {
            cold = deadline(now);
        }
        let work = || -> io::Result<()> {
            check(
                fs::read_to_string(Path::new(pool).join("nodes"))? == config,
                "nodes changed outside mount",
            )?;
            check(
                migration::journal(Path::new(pool))?.is_none(),
                "move deferred, rejoin missing member",
            )?;
            if due {
                if mover.queue.is_empty() {
                    let mut policy = opts;
                    if policy.balance == 0 {
                        policy.balance = 10;
                    }
                    mover.queue =
                        migration::plan(pool, policy, &active, &mut mover.disks, draining)?;
                }
                mover.burst = false;
                if let Some(job) = mover.queue.pop_front() {
                    let size = job.old.size;
                    migration::transfer(
                        pool,
                        &mirror,
                        &active,
                        &mut mover.disks,
                        &mut mover.sources,
                        job,
                    )?;
                    mover.burst = true;
                    // Yield between files. Larger transfers allow more time
                    // for foreground work; no queued data is held in RAM.
                    let pause = (size.saturating_mul(1000) / opts.ingress).clamp(25, 1000);
                    next = Instant::now() + Duration::from_millis(pause);
                    return Ok(());
                }
            }
            if !draining && (cooling || hot.is_some()) {
                migration::cycle(
                    pool,
                    &mirror,
                    opts,
                    &active,
                    &mut mover.disks,
                    &mut mover.sources,
                    hot,
                )?;
            }
            Ok(())
        };
        match work() {
            Ok(()) => mover.last_error.clear(),
            Err(e) => {
                mover.queue.clear();
                mover.disks.clear();
                mover.sources.clear();
                mover.burst = false;
                mover.last_error = e.to_string();
                eprintln!("mover: {e}");
            }
        }
    }
}
