use crate::{checksum::Kind, wire::*};
use kura::router::{Medium, Node, Profile};
use std::{
    collections::HashSet,
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub struct Target {
    pub id: u64,
    pub medium: Medium,
    pub draining: bool,
    catalog: PathBuf,
    speed: u64,
    floor: u64,
    budget: u64,
    daily: u64,
    endpoint: Endpoint,
}

#[derive(Clone)]
enum Endpoint {
    Local {
        root: String,
    },
    Ssh {
        host: String,
        program: String,
        root: String,
    },
    Tls {
        addr: std::net::SocketAddr,
        identity: PathBuf,
        peer: PathBuf,
    },
}

impl Endpoint {
    fn transport(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Ssh { .. } => "ssh",
            Self::Tls { .. } => "tls",
        }
    }
}

pub fn mib(value: &str) -> io::Result<u64> {
    number(value)?
        .checked_mul(MIB)
        .ok_or_else(|| io::Error::other("size overflow"))
}

pub fn mb(value: &str) -> io::Result<u64> {
    number(value)?
        .checked_mul(1_000_000)
        .ok_or_else(|| io::Error::other("rate overflow"))
}

// Explicit rates are decimal. Keep existing unqualified configuration values
// byte-for-byte compatible with the estimates persisted in stats/.
pub fn speed(value: &str) -> io::Result<u64> {
    match value.strip_suffix("MB/s") {
        Some(n) => mb(n),
        None => mib(value),
    }
}

pub fn targets(pool: &str) -> io::Result<Vec<Target>> {
    parse_targets(pool, &fs::read_to_string(Path::new(pool).join("nodes"))?)
}

pub fn parse_targets(pool: &str, text: &str) -> io::Result<Vec<Target>> {
    let mut targets = Vec::new();
    let mut ids = HashSet::new();
    for entry in text.lines() {
        let entry = entry.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = entry.split_whitespace().collect();
        let [id, kind, rate, floor, budget, host, program, root] = fields[..] else {
            return Err(io::Error::other(
                "expected ID MEDIUM RATE FLOOR_MiB BUDGET_MiB HOST PROGRAM ROOT (e.g. 90MB/s)",
            ));
        };
        let id = number(id)?;
        check(ids.insert(id), "duplicate volume ID")?;
        let draining = kind.ends_with(":drain");
        let medium = match kind.strip_suffix(":drain").unwrap_or(kind) {
            "ssd" => Medium::Ssd,
            "hdd" => Medium::Hdd,
            _ => return Err(io::Error::other("unknown medium")),
        };
        let speed = speed(rate)?;
        check(speed > 0, "invalid initial speed")?;
        check(
            root.starts_with('/'),
            "absolute volume or certificate path required",
        )?;
        let endpoint = if host == "-" {
            Endpoint::Local { root: root.into() }
        } else if let Some(addr) = host.strip_prefix("tls://") {
            check(program.starts_with('/'), "absolute identity path required")?;
            Endpoint::Tls {
                addr: addr.parse().map_err(io::Error::other)?,
                identity: program.into(),
                peer: root.into(),
            }
        } else {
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
            Endpoint::Ssh {
                host: host.into(),
                program: program.into(),
                root: root.into(),
            }
        };
        let (budget, daily) = if let Some((hard, target)) = budget.split_once('@') {
            check(medium == Medium::Ssd, "daily write target is SSD-only")?;
            let value = target
                .strip_suffix("MB")
                .ok_or_else(|| io::Error::other("expected daily target in MB"))?;
            (hard, mb(value)?)
        } else {
            (budget, u64::MAX)
        };
        targets.push(Target {
            draining,
            daily,
            id,
            medium,
            catalog: Path::new(pool).to_owned(),
            speed,
            floor: mib(floor)?,
            budget: if budget == "-" {
                u64::MAX
            } else {
                mib(budget)?
            },
            endpoint,
        });
    }
    check(!targets.is_empty(), "empty node list")?;
    Ok(targets)
}

// Open independent nodes concurrently, keeping the configuration order
// and limiting the number of concurrent handshakes on small machines.
pub fn dial(nodes: &[Target], shared: bool) -> Vec<(u64, io::Result<Session>)> {
    dial_with(nodes, |t| if shared { t.shared() } else { t.connect() })
}

// A stalled TLS replica must not hold a catalog sync for the full data
// transfer timeout. The limit applies per socket operation.
pub fn dial_metadata(nodes: &[Target]) -> Vec<(u64, io::Result<Session>)> {
    dial_with(nodes, |t| {
        t.start("serve-shared", Some(Duration::from_secs(5)))
    })
}

fn dial_with(
    nodes: &[Target],
    open: impl Fn(&Target) -> io::Result<Session> + Sync,
) -> Vec<(u64, io::Result<Session>)> {
    let mut out = Vec::with_capacity(nodes.len());
    for chunk in nodes.chunks(4) {
        if let [one] = chunk {
            out.push((one.id, open(one)));
            continue;
        }
        std::thread::scope(|scope| {
            let jobs: Vec<_> = chunk
                .iter()
                .map(|t| (t.id, scope.spawn(|| open(t))))
                .collect();
            for (id, job) in jobs {
                out.push((
                    id,
                    job.join()
                        .unwrap_or_else(|_| Err(io::Error::other("connection panicked"))),
                ));
            }
        });
    }
    out
}

pub fn available(nodes: &[Target], shared: bool) -> Vec<Session> {
    dial(nodes, shared)
        .into_iter()
        .filter_map(|(id, result)| result.map_err(|e| eprintln!("{id} unavailable: {e}")).ok())
        .collect()
}

// Advisory coordinator counters, not SMART data. The mount and background
// mover have different sessions but must see the same totals for a volume.
#[derive(Default)]
struct Usage {
    bytes: u64,
    estimated: u64,
    reflinks: u64,
    overlays: u64,
    copies: u64,
    commits: u64,
    migrated: u64,
    day: u64,
    today: u64,
    dirty: bool,
    last: u64,
}

type SharedUsage = std::sync::Arc<std::sync::Mutex<Usage>>;

impl Usage {
    fn load(path: &Path) -> Self {
        let mut usage = Self::default();
        if let Ok(text) = fs::read_to_string(path) {
            let values = text
                .split_whitespace()
                .map(str::parse::<u64>)
                .collect::<Result<Vec<_>, _>>();
            if let Ok([bytes, commits, migrated, day, today, extra @ ..]) = values.as_deref() {
                usage.bytes = *bytes;
                usage.estimated = *bytes;
                if let [estimated, reflinks, overlays, copies] = extra {
                    usage.estimated = *estimated;
                    usage.reflinks = *reflinks;
                    usage.overlays = *overlays;
                    usage.copies = *copies;
                }
                usage.commits = *commits;
                usage.migrated = *migrated;
                usage.day = *day;
                usage.today = *today;
            } else {
                eprintln!("ignoring invalid write counters {}", path.display());
            }
        }
        usage.last = now();
        usage
    }

    fn today(&self, time: u64) -> u64 {
        if time / 86400 == self.day {
            self.today
        } else {
            0
        }
    }

    fn save(&mut self, path: &Path) {
        if !self.dirty {
            return;
        }
        let write = || -> io::Result<()> {
            let dir = path.parent().unwrap();
            fs::create_dir_all(dir)?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            writeln!(
                tmp,
                "{} {} {} {} {} {} {} {} {}",
                self.bytes,
                self.commits,
                self.migrated,
                self.day,
                self.today,
                self.estimated,
                self.reflinks,
                self.overlays,
                self.copies
            )?;
            tmp.persist(path).map_err(|e| e.error)?;
            Ok(())
        };
        self.last = now();
        match write() {
            Ok(()) => self.dirty = false,
            Err(e) => eprintln!("could not save write counters: {e}"),
        }
    }
}

impl Target {
    fn usage_path(&self) -> PathBuf {
        self.stats_path(Kind::Sha256).with_extension("writes")
    }

    fn usage(&self) -> SharedUsage {
        use std::{
            collections::HashMap,
            sync::{Arc, LazyLock, Mutex},
        };
        // A kura process serves one catalog. Keep one counter per known
        // volume, even if its connection temporarily disappears.
        static TOTALS: LazyLock<Mutex<HashMap<PathBuf, SharedUsage>>> =
            LazyLock::new(Mutex::default);
        let path = self.usage_path();
        let mut map = TOTALS.lock().unwrap();
        map.entry(path)
            .or_insert_with_key(|p| Arc::new(Mutex::new(Usage::load(p))))
            .clone()
    }
}

pub fn cow(pool: &str) -> io::Result<()> {
    let mut ok = true;
    for (id, result) in dial(&targets(pool)?, true) {
        let result = result.and_then(|mut s| {
            send(s.channel.get_mut(), "COW")?;
            let mode = line(&mut s.channel)?;
            check(
                matches!(mode.as_str(), "reflink" | "overlay" | "copy"),
                "invalid CoW response",
            )?;
            Ok(mode)
        });
        match result {
            Ok(mode) => println!("{id} {mode}"),
            Err(e) => {
                ok = false;
                eprintln!("{id} probe failed: {e}");
            }
        }
    }
    check(ok, "some CoW probes failed")
}

pub fn wear(pool: &str) -> io::Result<()> {
    for t in targets(pool)? {
        let u = Usage::load(&t.usage_path());
        let today = u.today(now());
        let limit = if t.daily == u64::MAX {
            "-".into()
        } else {
            format!("{:.2}", t.daily as f64 / 1e6)
        };
        println!(
            "{} {:?} written_MB={:.6} commits={} migrated_MB={:.6} today_MB={:.6} target_MB={limit} estimated_MB={:.6} reflinks={} overlays={} copies={}",
            t.id,
            t.medium,
            u.bytes as f64 / 1e6,
            u.commits,
            u.migrated as f64 / 1e6,
            today as f64 / 1e6,
            u.estimated as f64 / 1e6,
            u.reflinks,
            u.overlays,
            u.copies
        );
    }
    Ok(())
}

pub const CHECK_WINDOW: usize = 12;

pub struct Session {
    usage: SharedUsage,
    charged: bool,
    pub channel: Channel,
    // Close both pipes before waiting, including on a partially consumed GET.
    _reap: Option<Reap>,
    pub node: Node,
    pub floor: u64,
    pub refreshed: Instant,
    target: Target,
    shared: bool,
    pub capacity: u64,
    // node.profile is the original SHA-256 path. Keep BLAKE3 independent
    // without duplicating capacity, queue or admission state.
    b3_profile: Profile,
    save_at: [Option<Instant>; 2],
    dirty: [bool; 2],
    pub migration: bool,
    pub indexed: bool,
    pub pack: bool,
    // Set before the first commit decision of a CLI group. A lost
    // acknowledgement can never trigger a retry on a different volume.
    pub commit_started: bool,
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
    fn stats_path(&self, kind: Kind) -> PathBuf {
        let stats = self.catalog.join("stats").join(self.id.to_string());
        match kind {
            Kind::Sha256 => stats,
            Kind::Blake3 => stats.with_extension("b3"),
        }
    }

    // The configured medium and seed rate form part of the calibration.
    fn learned(&self, kind: Kind) -> Option<Profile> {
        let record = fs::read_to_string(self.stats_path(kind)).ok()?;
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
        match fields.next() {
            Some(tag) if tag != self.endpoint.transport() => return None,
            None if matches!(self.endpoint, Endpoint::Tls { .. }) => return None,
            _ => {}
        }
        (profile.bytes_per_second != 0).then_some(profile)
    }

    pub fn connect(&self) -> io::Result<Session> {
        self.start("serve", None)
    }

    pub fn shared(&self) -> io::Result<Session> {
        self.start("serve-shared", None)
    }

    fn open(&self, op: &str, timeout: Option<Duration>) -> io::Result<(Channel, Option<Reap>)> {
        let (mut cmd, root) = match &self.endpoint {
            Endpoint::Tls {
                addr,
                identity,
                peer,
            } => {
                return Ok((
                    crate::tls::connect(*addr, identity, peer, self.id, op, timeout)?,
                    None,
                ));
            }
            Endpoint::Local { root } => (Command::new(env::current_exe()?), root),
            Endpoint::Ssh {
                host,
                program,
                root,
            } => {
                let mut ssh = Command::new("ssh");
                ssh.args([
                    "-T",
                    "-oBatchMode=yes",
                    "-oStrictHostKeyChecking=yes",
                    "-oConnectTimeout=5",
                    "-oServerAliveInterval=10",
                    "-oServerAliveCountMax=3",
                    "-oClearAllForwardings=yes",
                    host,
                    program,
                ]);
                (ssh, root)
            }
        };
        cmd.arg(op).arg(root).arg(self.id.to_string());
        #[cfg(target_os = "linux")]
        if op == "serve-shared" && matches!(self.endpoint, Endpoint::Local { .. }) {
            cmd.arg("--stage-dir").arg(&self.catalog);
        }
        // On systems without pipe2(O_CLOEXEC), simultaneous Command::spawn
        // calls can leak a sibling's pipe ends through exec. That sibling
        // would never see EOF when reaped first. Only serialize creation
        // of the pipes and process, leaving all handshakes concurrent.
        static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let mut child = {
            let _guard = SPAWN.lock().unwrap_or_else(|e| e.into_inner());
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?
        };
        let io = channel(Pipes(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
        ));
        Ok((io, Some(Reap(child))))
    }
    fn start(&self, op: &str, timeout: Option<Duration>) -> io::Result<Session> {
        let (channel, reap) = self.open(op, timeout)?;
        let seed = Profile {
            bytes_per_second: self.speed,
            setup_us: 1_000,
            sync_us: Some(if self.medium == Medium::Ssd {
                1_000
            } else {
                10_000
            }),
        };
        let mut state = Session {
            usage: self.usage(),
            charged: false,
            channel,
            _reap: reap,
            floor: self.floor,
            target: self.clone(),
            shared: op == "serve-shared",
            capacity: 0,
            b3_profile: seed,
            save_at: [None; 2],
            dirty: [false; 2],
            migration: false,
            indexed: false,
            pack: false,
            commit_started: false,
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
                write_load: 0,
                daily_left: u64::MAX,
                profile: seed,
            },
        };
        let hello = line(&mut state.channel)?;
        let (version, details) = hello
            .split_once(' ')
            .ok_or_else(|| io::Error::other("invalid hello"))?;
        check(
            matches!(version, VERSION | "KURA4" | "KURA3" | "KURA2"),
            "unsupported protocol",
        )?;
        state.pack = version == VERSION;
        state.indexed = state.pack || version == "KURA4";
        #[cfg(target_os = "linux")]
        {
            state.patch_supported = version != "KURA2";
        }
        let free = details
            .strip_prefix(&format!("{} ", self.id))
            .ok_or_else(|| io::Error::other("wrong volume"))?;
        let (free, total) = free.split_once(' ').unwrap_or((free, free));
        state.capacity = number(total)?.saturating_sub(self.floor);
        state.set_free(number(free)?);
        state.node.profile = self.learned(Kind::Sha256).unwrap_or(seed);
        if state.indexed {
            state.b3_profile = self.learned(Kind::Blake3).unwrap_or(seed);
        }
        Ok(state)
    }
}

impl Session {
    pub fn node_for(&self, kind: Kind) -> Node {
        let mut n = self.node;
        n.writable &= !self.target.draining;
        if kind == Kind::Blake3 {
            n.profile = self.b3_profile;
        }
        let u = self.usage.lock().unwrap();
        n.write_load = match n.medium {
            Medium::Ssd => (u128::from(u.estimated) << 32)
                .div_ceil(u128::from(self.capacity.max(1)))
                .min(u128::from(u64::MAX)) as u64,
            Medium::Hdd => u.commits,
        };
        if self.target.daily != u64::MAX {
            n.daily_left = self.target.daily.saturating_sub(u.today(now()));
        }
        n
    }

    pub fn charge(&mut self, bytes: u64) {
        self.account(bytes, bytes, "");
    }

    pub fn account(&mut self, bytes: u64, estimated: u64, method: &str) {
        if self.node.write_budget_bytes != u64::MAX {
            self.node.write_budget_bytes -= bytes;
        }
        self.charged = true;
        let mut u = self.usage.lock().unwrap();
        let time = now();
        u.today = u.today(time).saturating_add(estimated);
        u.estimated = u.estimated.saturating_add(estimated);
        match method {
            "reflink" => u.reflinks = u.reflinks.saturating_add(1),
            "overlay" => u.overlays = u.overlays.saturating_add(1),
            "copy" => u.copies = u.copies.saturating_add(1),
            _ => {}
        }
        u.day = time / 86400;
        u.bytes = u.bytes.saturating_add(bytes);
        u.commits = u.commits.saturating_add(1);
        if self.migration {
            u.migrated = u.migrated.saturating_add(bytes);
        }
        u.dirty = true;
        if time.saturating_sub(u.last) >= 60 {
            u.save(&self.target.usage_path());
        }
    }

    pub fn draining(&self) -> bool {
        self.target.draining
    }

    #[cfg(target_os = "linux")]
    pub fn set_draining(&mut self, draining: bool) {
        self.target.draining = draining;
    }

    #[cfg(target_os = "linux")]
    pub fn check_empty(&mut self, adding: bool) -> io::Result<()> {
        send(
            self.channel.get_mut(),
            if adding { "FRESH" } else { "EMPTY" },
        )?;
        check(
            line(&mut self.channel)? == "EMPTY",
            "volume is not empty or needs a newer worker",
        )
    }

    pub fn local(&self) -> bool {
        matches!(self.target.endpoint, Endpoint::Local { .. })
    }

    // Retry only idempotent reads before any bytes are returned to the caller.
    // Reconnect to the same authenticated volume and retain the write budget.
    fn read_request<T>(
        &mut self,
        mut read: impl FnMut(&mut Self) -> io::Result<T>,
    ) -> io::Result<T> {
        use io::ErrorKind::*;
        match read(self) {
            Err(e)
                if self.shared
                    && matches!(
                        e.kind(),
                        UnexpectedEof
                            | BrokenPipe
                            | ConnectionReset
                            | ConnectionAborted
                            | NotConnected
                            | TimedOut
                            | WouldBlock
                    ) =>
            {
                let mut replacement = self.target.shared()?;
                replacement.node.write_budget_bytes = self.node.write_budget_bytes;
                replacement.node.profile = self.node.profile;
                replacement.b3_profile = self.b3_profile;
                replacement.migration = self.migration;
                replacement.dirty = std::mem::take(&mut self.dirty);
                replacement.save_at = self.save_at;
                *self = replacement;
                read(self)
            }
            result => result,
        }
    }

    // Never pipeline destructive RETIRE requests. Twelve maximum-length
    // CHECK commands fit in a 4 KiB window; the replies are at most 72 bytes.
    pub fn check_many<'a>(
        &mut self,
        items: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> io::Result<[bool; CHECK_WINDOW]> {
        use std::fmt::Write;
        let mut request = String::new();
        let mut count = 0;
        for (key, hash) in items {
            name_ok(key)?;
            check(count < CHECK_WINDOW, "too many checks")?;
            writeln!(request, "CHECK {hash} {key}").unwrap();
            count += 1;
        }
        let mut results = [false; CHECK_WINDOW];
        self.channel.get_mut().write_all(request.as_bytes())?;
        self.channel.get_mut().flush()?;
        for ok in &mut results[..count] {
            *ok = match line(&mut self.channel)?.as_str() {
                "OK" => true,
                "ERROR" => false,
                _ => return Err(io::Error::other("invalid check reply")),
            };
        }
        Ok(results)
    }

    pub fn checked(&mut self, key: &str, hash: &str, retire: bool) -> io::Result<()> {
        name_ok(key)?;
        let op = if retire { "RETIRE" } else { "CHECK" };
        send(self.channel.get_mut(), &format!("{op} {hash} {key}"))?;
        expect(&mut self.channel, "OK")
    }

    // Speculation never launches another process or changes the foreground
    // session's credentials, timeouts, or write allowance.
    #[cfg(target_os = "linux")]
    pub fn stream_peer(
        &self,
    ) -> Option<(std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<Self>)> {
        if !self.indexed || !matches!(self.target.endpoint, Endpoint::Tls { .. }) {
            return None;
        }
        let (ready, rx) = std::sync::mpsc::sync_channel(1);
        let target = self.target.clone();
        let task = std::thread::Builder::new()
            .name("kura-read-dial".into())
            .spawn(move || {
                if let Ok(peer) = target.start("serve-shared", Some(Duration::from_millis(500))) {
                    let _ = ready.send(peer);
                }
            })
            .ok()?;
        Some((task, rx))
    }

    #[cfg(target_os = "linux")]
    pub fn start_range(&mut self, key: &str, offset: u64, len: usize) -> io::Result<()> {
        name_ok(key)?;
        check(len <= MIB as usize, "range too large")?;
        send(
            self.channel.get_mut(),
            &format!("READ {offset} {len} {key}"),
        )
    }

    #[cfg(target_os = "linux")]
    pub fn finish_range(&mut self, buf: &mut [u8]) -> io::Result<()> {
        expect(&mut self.channel, "DATA")?;
        self.channel.read_exact(buf)
    }

    #[cfg(target_os = "linux")]
    pub fn range(&mut self, key: &str, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_request(|link| {
            let limit = if link.indexed { MIB as usize } else { BLOCK };
            for (i, chunk) in buf.chunks_mut(limit).enumerate() {
                link.start_range(key, offset + (i * limit) as u64, chunk.len())?;
                link.finish_range(chunk)?;
            }
            Ok(())
        })
    }

    pub fn set_free(&mut self, free: u64) {
        self.refreshed = Instant::now();
        self.node.available_bytes = free.saturating_sub(self.floor);
        self.node.writable = free > 0 && free >= self.floor;
    }

    pub fn refresh(&mut self) -> io::Result<()> {
        self.refreshed = Instant::now();
        let free = self.read_request(|link| {
            send(link.channel.get_mut(), "STAT")?;
            number(&line(&mut link.channel)?)
        })?;
        self.set_free(free);
        Ok(())
    }

    pub fn begin_read(&mut self, name: &str, size: u64, recovery: bool) -> io::Result<()> {
        name_ok(name)?;
        let cmd = if recovery { "RECOVER" } else { "GET" };
        self.read_request(|link| {
            send(link.channel.get_mut(), &format!("{cmd} {size} {name}"))?;
            expect(&mut link.channel, &format!("DATA {size}"))
        })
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
        self.read_body(size, hash, |bytes| dest.write_all(bytes))
    }

    /// Send a bounded run of GET requests together. Existing workers already
    /// return one length-delimited response per request, in order.
    pub fn queue_reads(&mut self, records: &[&crate::pool::Record]) -> io::Result<()> {
        let mut request = String::new();
        for r in records {
            name_ok(&r.key)?;
            request.push_str(&format!("GET {} {}\n", r.size, r.key));
        }
        check(
            request.len() <= 4096 && !records.is_empty(),
            "invalid GET window",
        )?;
        self.read_request(|s| {
            s.channel.get_mut().write_all(request.as_bytes())?;
            s.channel.get_mut().flush()?;
            expect(&mut s.channel, &format!("DATA {}", records[0].size))
        })
    }

    pub fn read_body(
        &mut self,
        size: u64,
        hash: &str,
        mut accept: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let actual =
            Kind::parse(hash)?.stream(&mut self.channel, size, |_, bytes| accept(bytes))?;
        check(actual == hash, "readback checksum mismatch")
    }

    fn checkpoint(&mut self, kind: Kind) {
        self.save_at[kind as usize] = Some(Instant::now());
        if let Err(e) = self.save_profile(kind) {
            eprintln!("profile save failed: {e}");
        } else {
            self.dirty[kind as usize] = false;
        }
    }
    fn save_profile(&self, kind: Kind) -> io::Result<()> {
        let path = self.target.stats_path(kind);
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        let p = self.node_for(kind).profile;
        writeln!(
            file,
            "{} {} {} {} {} {} {}",
            now(),
            self.target.speed,
            u8::from(self.node.medium == Medium::Ssd),
            p.bytes_per_second,
            p.setup_us,
            p.sync_us.unwrap_or(0),
            self.target.endpoint.transport()
        )?;
        file.persist(path).map_err(|e| e.error)?;
        Ok(())
    }

    /// The caller durably records the intended transaction or validates a
    /// migration against the original digest before allowing publication.
    pub fn upload(
        &mut self,
        name: &str,
        bytes: u64,
        input: impl Read,
        kind: Kind,
        stage: Option<&str>,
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
        check(
            kind == Kind::Sha256 || self.indexed,
            "target needs KURA4 or newer to receive a BLAKE3 file",
        )?;
        let stage = stage.filter(|_| self.local() && self.shared && kind == Kind::Blake3);
        let request = if let Some(tmp) = stage {
            format!("BCLONE {tmp} {bytes} {} {name}", self.floor)
        } else {
            // The shorter writeback window is useful on a rotating disk
            // even for medium-sized files. Older workers use normal PUT.
            let eager = self.pack
                && self.node.medium == Medium::Hdd
                && (2 * MIB..32 * MIB).contains(&bytes);
            let op = match (kind, eager) {
                (Kind::Sha256, false) => "PUT",
                (Kind::Blake3, false) => "BPUT",
                (Kind::Sha256, true) => "HPUT",
                (Kind::Blake3, true) => "BHPUT",
            };
            format!("{op} {bytes} {} {name}", self.floor)
        };
        send(self.channel.get_mut(), &request)?;
        let cloned = match line(&mut self.channel)?.as_str() {
            "CLONED" if stage.is_some() => true,
            "READY" => false,
            "EXISTS" => return Err(io::ErrorKind::AlreadyExists.into()),
            _ => return Err(io::Error::other("volume rejected PUT")),
        };
        let setup = elapsed_us(start);
        let payload = Instant::now();
        let hash = kind.stream(input, bytes, |_, b| {
            if !cloned {
                self.channel.get_mut().write_all(b)?;
            }
            Ok(())
        })?;
        self.channel.get_mut().flush()?;
        if line(&mut self.channel)? != hash {
            if cloned {
                send(self.channel.get_mut(), "ABORT")?;
                expect(&mut self.channel, "ABORTED")?;
            }
            return Err(io::Error::other("upload checksum mismatch"));
        }
        let transfer = elapsed_us(payload);
        self.commit_started = true;
        before_commit(&hash)?;
        let sync_start = Instant::now();
        send(self.channel.get_mut(), "COMMIT")?;
        let ack = line(&mut self.channel)?;
        let free = number(
            ack.strip_prefix("DONE ")
                .ok_or_else(|| io::Error::other("commit not confirmed"))?,
        )?;
        let sync = elapsed_us(sync_start);
        self.set_free(free);

        self.account(bytes, bytes, if cloned { "reflink" } else { "" });
        let node = &mut self.node;
        // Migration timings include the source read. They do not describe
        // foreground writes, and must not overwrite the interactive profile.
        if !self.migration {
            let profile = match kind {
                Kind::Sha256 => &mut node.profile,
                Kind::Blake3 => &mut self.b3_profile,
            };
            profile.observe_setup(setup);
            profile.observe_sync(sync);
            if bytes >= 4 * MIB {
                profile.observe_transfer(bytes, transfer);
            }
            self.dirty[kind as usize] = true;
            if self.save_at[kind as usize].is_none_or(|t| t.elapsed().as_secs() >= 30) {
                self.checkpoint(kind);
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
        if self.charged {
            self.usage.lock().unwrap().save(&self.target.usage_path());
        }
        for kind in [Kind::Sha256, Kind::Blake3] {
            if self.dirty[kind as usize] {
                self.checkpoint(kind);
            }
        }
    }
}

impl Session {
    pub fn write_kind(&self, size: u64) -> Kind {
        if self.indexed && size >= MIB {
            Kind::Blake3
        } else {
            Kind::Sha256
        }
    }

    #[cfg(target_os = "linux")]
    pub fn patch(
        &mut self,
        base: &crate::pool::Record,
        key: &str,
        file: &fs::File,
        keep: u64,
        ranges: &[std::ops::Range<u64>],
        cow: bool,
    ) -> io::Result<String> {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::FileExt;
        let size = file.metadata()?.len();
        check(
            self.patch_supported && self.node.id == base.id && ranges.len() <= MAX_EXTENTS,
            "invalid patch target",
        )?;
        let kind = self.write_kind(size);
        let changed = ranges.iter().map(|r| r.end - r.start).sum::<u64>();
        let extended = cow && kind == Kind::Blake3;
        let needed = if extended && keep == size && size == base.size {
            changed
        } else {
            size
        };
        // A commit reports free space before the old version is retired.
        // Recheck a negative cached result instead of rejecting the next edit.
        if !self.node.writable || needed > self.node.available_bytes {
            self.refresh()?;
        }
        check(
            self.node.writable
                && needed <= self.node.available_bytes
                && size <= self.node.write_budget_bytes,
            "patch exceeds capacity or budget",
        )?;
        let op = if extended {
            format!("BCOW {changed}")
        } else if kind == Kind::Sha256 {
            "PATCH".into()
        } else {
            "BPATCH".into()
        };
        let request = format!(
            "{op} {} {keep} {size} {} {} {} {key} {}",
            base.size,
            ranges.len(),
            self.floor,
            base.hash,
            base.key
        );
        send(self.channel.get_mut(), &request)?;
        expect(&mut self.channel, "READY")?;
        let mut payload = Sha256::new();
        let mut buf = vec![0; BLOCK];
        for range in ranges {
            let mut pos = range.start;
            let mut header = [0u8; 16];
            header[..8].copy_from_slice(&pos.to_be_bytes());
            header[8..].copy_from_slice(&range.end.to_be_bytes());
            payload.update(header);
            self.channel.get_mut().write_all(&header)?;
            while pos < range.end {
                let n = (range.end - pos).min(BLOCK as u64) as usize;
                file.read_exact_at(&mut buf[..n], pos)?;
                payload.update(&buf[..n]);
                self.channel.get_mut().write_all(&buf[..n])?;
                pos += n as u64;
            }
        }
        self.channel.get_mut().flush()?;
        expect(&mut self.channel, &hex_digest(payload))?;
        self.commit_started = true;
        send(self.channel.get_mut(), "COMMIT")?;
        let ack = line(&mut self.channel)?;
        let (free, digest) = ack
            .strip_prefix("DONE ")
            .and_then(|s| s.split_once(' '))
            .ok_or_else(|| io::Error::other("patch commit not confirmed"))?;
        let (digest, method) = if extended {
            digest
                .split_once(' ')
                .ok_or_else(|| io::Error::other("missing patch method"))?
        } else {
            (digest, "")
        };
        let estimated = match method {
            "reflink" | "overlay" => changed,
            "copy" | "" => size,
            _ => return Err(io::Error::other("invalid patch method")),
        };
        check(Kind::parse(digest)? == kind, "invalid digest")?;
        self.set_free(number(free)?);
        self.account(size, estimated, method);
        Ok(digest.into())
    }
}
