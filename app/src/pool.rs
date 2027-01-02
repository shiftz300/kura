use crate::{
    checksum::Kind,
    session::{Session, available, dial, speed, targets},
    wire::*,
    worker::sync_group,
};
use kura::router::{Hint, Medium, Node, Policy, Write as Request};
use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    fs::{self, File},
    io::{self, IsTerminal, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

fn new_dir(path: &str) -> io::Result<std::path::PathBuf> {
    let path = Path::new(path);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let leaf = path
        .file_name()
        .ok_or_else(|| io::Error::other("expected a new directory name"))?;
    let absolute = fs::canonicalize(parent)?.join(leaf);
    match fs::symlink_metadata(&absolute) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(absolute),
        Ok(_) => Err(io::Error::other(format!(
            "{} already exists",
            path.display()
        ))),
        Err(e) => Err(e),
    }
}

pub fn local_row(kind: &str, path: &Path, id: u64) -> io::Result<String> {
    let rate = match kind {
        "ssd" => 200,
        "hdd" => 90,
        _ => return Err(io::Error::other("expected ssd or hdd")),
    };
    let name = path
        .to_str()
        .filter(|s| !s.chars().any(|c| c.is_whitespace() || c.is_control()))
        .ok_or_else(|| io::Error::other("volume paths must be UTF-8 without whitespace"))?;
    Ok(format!("{id} {kind} {rate}MB/s 0 - - - {name}"))
}

// Check all paths before creating anything. Never adopt, empty or replace
// an existing directory, even after a partially failed setup.
pub fn create(args: &[String]) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let protect = args.first().is_some_and(|a| a == "--protect");
    let Some((pool, pairs)) = args[usize::from(protect)..].split_first() else {
        return Err(crate::cli::invalid("create"));
    };
    if pairs.is_empty() || pairs.len() % 2 != 0 {
        return Err(crate::cli::invalid("create"));
    }
    check(
        !protect || pairs.len() >= 4,
        "--protect requires two different volumes",
    )?;
    let root = new_dir(pool)?;
    let mut seen = HashSet::from([root.clone()]);
    let mut paths = Vec::new();
    for pair in pairs.chunks_exact(2) {
        let path = new_dir(&pair[1])?;
        check(
            seen.insert(path.clone()),
            "pool and volume paths must be distinct",
        )?;
        local_row(&pair[0], &path, 0)?;
        paths.push((&pair[0], path));
    }
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let mut rows = String::new();
    for (kind, path) in paths {
        let id = crate::worker::init(path.to_str().unwrap())?;
        rows.push_str(&local_row(kind, &path, id)?);
        rows.push('\n');
    }
    crate::migration::replace(&root, &root.join("nodes"), rows.trim_end(), None)?;
    File::open(root.parent().unwrap())?.sync_all()?;
    if protect {
        crate::catalog::protect(pool, false)?;
    } else {
        drop(lock(pool)?);
    }
    println!("Created {pool} with {} volume(s)", pairs.len() / 2);
    Ok(())
}

pub fn status(pool: &str) -> io::Result<()> {
    let mut ok = true;
    let interactive = io::stdout().is_terminal();
    let targets = targets(pool)?;
    if interactive {
        let protected = Path::new(pool).join(".catalog-state").is_file();
        println!(
            "{pool}   {} volumes   metadata {}",
            targets.len(),
            if protected { "protected" } else { "local only" }
        );
        println!(
            "{:<20}  {:<4} {:<10} {:>12} {:>14} {:>14} {:>10}",
            "VOLUME", "TYPE", "STATE", "AVAILABLE", "SHA-256", "BLAKE3", "SYNC"
        );
    }
    for (id, result) in dial(&targets, true) {
        match result {
            Ok(s) if interactive => {
                let rate = |bps: u64| format!("{:.2} MB/s", bps as f64 / 1e6);
                let b3 = if s.indexed {
                    rate(s.node_for(Kind::Blake3).profile.bytes_per_second)
                } else {
                    "-".into()
                };
                let state = if s.draining() {
                    "draining"
                } else if s.node.writable && s.node.write_budget_bytes > 0 {
                    "ready"
                } else {
                    "read-only"
                };
                println!(
                    "{id:<20}  {:<4} {state:<10} {:>9.2} GB {:>14} {b3:>14} {:>7.2} ms",
                    if s.node.medium == Medium::Ssd {
                        "SSD"
                    } else {
                        "HDD"
                    },
                    s.node.available_bytes as f64 / 1e9,
                    rate(s.node.profile.bytes_per_second),
                    s.node.profile.sync_us.unwrap_or_default() as f64 / 1000.0
                );
            }
            Ok(s) => println!(
                "{} {:?} writable={} available={} budget={} Bps={} setup_us={} sync_us={} b3_Bps={}",
                id,
                s.node.medium,
                s.node.writable && !s.draining(),
                s.node.available_bytes,
                s.node.write_budget_bytes,
                s.node.profile.bytes_per_second,
                s.node.profile.setup_us,
                s.node.profile.sync_us.unwrap_or_default(),
                if s.indexed {
                    s.node_for(Kind::Blake3).profile.bytes_per_second
                } else {
                    0
                }
            ),
            Err(e) => {
                ok = false;
                if interactive {
                    println!("{id:<20}  -    offline    {e}");
                } else {
                    eprintln!("{id} unavailable: {e}");
                }
            }
        }
    }
    check(ok, "one or more nodes unavailable")
}

pub fn lock(pool: &str) -> io::Result<File> {
    let root = Path::new(pool);
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root.join(".writer"))?;
    lock.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => {
            io::Error::other("pool busy — stop the other writer or unmount first")
        }
        std::fs::TryLockError::Error(e) => e,
    })?;
    for sub in ["files", "pending"] {
        fs::create_dir_all(root.join(sub))?;
    }
    File::open(root)?.sync_all()?;
    Ok(lock)
}

fn publish(pool: &Path, names: &[&str]) -> io::Result<()> {
    let src = pool.join("pending");
    let dst = pool.join("files");
    for name in names {
        if let Err(err) = fs::hard_link(src.join(name), dst.join(name)) {
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
            // Recovery may resume after link() but before unlink(). Never replace
            // or accept an unrelated destination, even with identical contents.
            let a = fs::symlink_metadata(src.join(name))?;
            let b = fs::symlink_metadata(dst.join(name))?;
            check(
                a.is_file() && b.is_file() && (a.dev(), a.ino()) == (b.dev(), b.ino()),
                "conflicting committed receipt",
            )?;
        }
    }
    // No pending entry is unlinked until all new directory links are durable.
    File::open(dst)?.sync_all()?;
    for name in names {
        fs::remove_file(src.join(name))?;
    }
    File::open(src)?.sync_all()
}

fn elapsed_us(t: Instant) -> u64 {
    t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

fn file_unit(count: usize) -> &'static str {
    if count == 1 { "file" } else { "files" }
}

fn summary(op: &str, count: usize, bytes: u128, start: Instant) {
    if io::stdout().is_terminal() {
        let seconds = start.elapsed().as_secs_f64().max(1e-6);
        let mb = bytes as f64 / 1e6;
        let unit = file_unit(count);
        println!(
            "{op} {count} {unit}   {mb:.2} MB in {seconds:.3} s   {:.2} MB/s",
            mb / seconds
        );
    }
}

struct Job<'a> {
    path: &'a str,
    name: &'a str,
    file: File,
    bytes: u64,
    modified: SystemTime,
}

impl<'a> Job<'a> {
    fn open((path, size): (&'a str, u64)) -> io::Result<Self> {
        let name = basename(path)?;
        let file = File::open(path)?;
        let meta = file.metadata()?;
        check(
            meta.is_file() && meta.len() == size,
            "source changed since preflight",
        )?;
        Ok(Self {
            path,
            name,
            file,
            bytes: meta.len(),
            modified: meta.modified()?,
        })
    }

    fn receipt(
        &self,
        pending: &Path,
        id: u64,
        hash: &str,
        key: &str,
    ) -> io::Result<tempfile::NamedTempFile> {
        let current = self.file.metadata()?;
        check(
            current.len() == self.bytes && current.modified()? == self.modified,
            "source changed",
        )?;
        let mut receipt = tempfile::NamedTempFile::new_in(pending)?;
        if key == self.name {
            writeln!(receipt, "{id} {} {hash}", self.bytes)?;
        } else {
            writeln!(receipt, "{id} {} {hash} {key}", self.bytes)?;
        }
        Ok(receipt)
    }

    fn import(self, pool: &Path, session: &mut Session, kind: Kind) -> io::Result<()> {
        let (name, bytes) = (self.name, self.bytes);
        let id = session.node.id;
        let start = Instant::now();
        let upload = |session: &mut Session, key: &str| {
            session.upload(key, bytes, &self.file, kind, None, |hash| {
                let pending = pool.join("pending");
                let receipt = self.receipt(&pending, id, hash, key)?;
                receipt.as_file().sync_all()?;
                receipt
                    .persist_noclobber(pending.join(name))
                    .map_err(|e| e.error)?;
                File::open(pending)?.sync_all()
            })
        };
        // A legacy file can still occupy its original physical key after
        // FUSE rename. Only use a fresh key for a verified catalog collision.
        let (hash, setup, transfer, sync) = match upload(session, name) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let catalog = pool
                    .to_str()
                    .ok_or_else(|| io::Error::other("invalid catalog"))?;
                let tracked = walk(&pool.join("files"), "", &mut |path| {
                    let r = record(catalog, path)?;
                    Ok(path != name && r.id == id && r.key == name)
                })?;
                if !tracked {
                    return Err(e);
                }
                upload(session, &crate::migration::key()?)?
            }
            res => res?,
        };
        publish(pool, &[name])?;
        report(
            name,
            bytes,
            id,
            &hash,
            [setup, transfer, sync, elapsed_us(start)],
            1,
        );
        Ok(())
    }
}

fn report(name: &str, bytes: u64, id: u64, hash: &str, times: [u64; 4], count: u64) {
    let (algorithm, hex) = match hash.strip_prefix("b3:") {
        Some(hex) => ("blake3", hex),
        None => ("sha256", hash),
    };
    let [setup, transfer, sync, total] = times;
    let tag = if count > 1 {
        format!("pack={count} ")
    } else {
        String::new()
    };
    println!(
        "stored id={id} bytes={} {tag}setup_us={} transfer_us={} sync_us={} total_us={total} {algorithm}={hex} name={}",
        bytes,
        setup / count,
        transfer / count,
        sync / count,
        name
    );
}

/// Pack the selected small files assigned to the same volume.
/// No payload has been sent on EXISTS, so individual collision handling
/// remains safe. Never retry after starting a pack's data phase.
fn import_group(
    pool: &Path,
    session: &mut Session,
    jobs: Vec<Job<'_>>,
    kind: Kind,
) -> io::Result<()> {
    let count = jobs.len() as u64;
    if count == 1 {
        return jobs.into_iter().next().unwrap().import(pool, session, kind);
    }
    let start = Instant::now();
    let id = session.node.id;
    let algo = match kind {
        Kind::Blake3 => "blake3",
        Kind::Sha256 => "sha256",
    };
    let mut request = format!("PACK {count} {} {algo}\n", session.floor);
    let mut bytes = 0;
    for job in &jobs {
        request.push_str(&format!("{} {}\n", job.bytes, job.name));
        bytes += job.bytes;
    }
    check(
        session.pack
            && bytes <= session.node.available_bytes
            && bytes <= session.node.write_budget_bytes,
        "invalid batch reservation",
    )?;
    session.channel.get_mut().write_all(request.as_bytes())?;
    session.channel.get_mut().flush()?;
    match line(&mut session.channel)?.as_str() {
        "READY" => {}
        "EXISTS" => {
            return jobs
                .into_iter()
                .try_for_each(|job| job.import(pool, session, kind));
        }
        _ => return Err(io::Error::other("volume rejected batch")),
    }
    let setup = elapsed_us(start);
    let payload = Instant::now();
    let mut hashes = Vec::with_capacity(jobs.len());
    {
        let mut out = io::BufWriter::with_capacity(BLOCK, session.channel.get_mut());
        for job in &jobs {
            let digest = kind.stream(&job.file, job.bytes, |_, data| out.write_all(data))?;
            hashes.push((job.name, job.bytes, digest));
        }
        out.flush()?;
    }
    for (_, _, hash) in &hashes {
        expect(&mut session.channel, hash)?;
    }
    let transfer = elapsed_us(payload);
    let pending = pool.join("pending");
    let pending_dir = File::open(&pending)?;
    let mut receipts = Vec::with_capacity(jobs.len());
    session.commit_started = true;
    // Replace one input handle at a time with its pending receipt.
    for (job, (_, _, hash)) in jobs.into_iter().zip(&hashes) {
        receipts.push((job.name, job.receipt(&pending, id, hash, job.name)?));
    }
    sync_group(&receipts)?;
    for (i, (name, receipt)) in receipts.into_iter().enumerate() {
        if let Err(e) = receipt.persist_noclobber(pending.join(name)) {
            // Nothing can be published before COMMIT. Undo only receipts
            // created by this call under the catalog writer lock.
            for (name, _, _) in &hashes[..i] {
                fs::remove_file(pending.join(name))?;
            }
            pending_dir.sync_all()?;
            return Err(e.error);
        }
    }
    pending_dir.sync_all()?;
    let sync_start = Instant::now();
    send(session.channel.get_mut(), "COMMIT")?;
    let ack = line(&mut session.channel)?;
    session.set_free(number(
        ack.strip_prefix("DONE ")
            .ok_or_else(|| io::Error::other("batch commit not confirmed"))?,
    )?);
    let sync = elapsed_us(sync_start);
    session.charge(bytes);
    // Per-file telemetry cannot be inferred from a shared exchange.
    // Display amortized costs and keep the single-write profile independent.
    let names: Vec<_> = hashes.iter().map(|(name, _, _)| *name).collect();
    publish(pool, &names)?;
    let times = [setup, transfer, sync, elapsed_us(start)];
    for (name, bytes, hash) in hashes {
        report(name, bytes, id, &hash, times, count);
    }
    Ok(())
}

pub fn basename(path: &str) -> io::Result<&str> {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    name_ok(name)?;
    Ok(name)
}

fn file_limit() -> usize {
    use rustix::process::{Resource, getrlimit};
    getrlimit(Resource::Nofile)
        .current
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(usize::MAX)
}

// Allow for stdin/out, the catalog lock, runtime files, two pipe ends per
// session and a few directories / temporary handles per concurrent writer.
// The caps are local to this command. Never change the process limits.
fn pack_limit(volumes: usize, writers: usize) -> usize {
    let slots = volumes.min(writers).max(1);
    let reserve = 16 + 2 * volumes + 4 * slots;
    let available = file_limit().saturating_sub(reserve);
    // A soft limit is not a count of free handles. Leave half of the
    // remaining space for inherited descriptors and transient allocations.
    (available / (2 * slots)).clamp(1, PACK_FILES)
}

#[derive(Default)]
struct ImportQueue<'a> {
    files: VecDeque<(&'a str, u64)>,
    bulk_left: u64,
    // Number and total size of the small files before the first large one.
    leading: usize,
    leading_bytes: u64,
    small_deadline: Option<u64>,
    policy: Policy,
}

#[derive(Debug, PartialEq, Eq)]
enum Dispatch {
    Start {
        volume: usize,
        input: usize,
        eta_us: u128,
    },
    // A deadline only wakes the scheduler. It never cancels an active write.
    Wait(Option<u64>),
}

impl<'a> ImportQueue<'a> {
    fn preflight(root: &Path, files: &'a [String]) -> io::Result<Self> {
        let mut seen = HashSet::new();
        let mut pending = Self {
            files: VecDeque::with_capacity(files.len()),
            ..Self::default()
        };
        for path in files {
            let name = basename(path)?;
            check(
                seen.insert(name)
                    && !root.join("files").join(name).try_exists()?
                    && !root.join("pending").join(name).try_exists()?,
                "duplicate, committed or pending name",
            )?;
            let meta = fs::metadata(path)?;
            check(meta.is_file(), "source must be regular")?;
            pending.push(path, meta.len());
        }

        Ok(pending)
    }

    fn push(&mut self, path: &'a str, bytes: u64) {
        self.files.push_back((path, bytes));
        if bytes > self.policy.small_bytes {
            self.bulk_left = self.bulk_left.saturating_add(bytes);
        } else if self.bulk_left == 0 {
            self.leading += 1;
            self.leading_bytes += bytes;
        }
    }

    fn retry(&mut self, inputs: Vec<(&'a str, u64)>) {
        self.small_deadline = None;
        for (path, size) in inputs.into_iter().rev() {
            if size > self.policy.small_bytes {
                self.bulk_left = self.bulk_left.saturating_add(size);
                self.leading = 0;
                self.leading_bytes = 0;
            } else {
                self.leading += 1;
                self.leading_bytes += size;
            }
            self.files.push_front((path, size));
        }
    }

    fn remove(&mut self, position: usize) -> (&'a str, u64) {
        let input = self.files.remove(position).unwrap();
        if input.1 > self.policy.small_bytes {
            self.bulk_left = self.bulk_left.saturating_sub(input.1);
        }
        if position < self.leading {
            self.leading -= 1;
            self.leading_bytes -= input.1;
        } else if position == self.leading {
            // The first large input just left. Extend the known prefix
            // without scanning thumbnails that have already been counted.
            for &(_, size) in self.files.range(position..) {
                if size > self.policy.small_bytes {
                    break;
                }
                self.leading += 1;
                self.leading_bytes += size;
            }
        }
        input
    }

    fn plan(&mut self, nodes: &[Node], finish: &[u64], now: u64) -> Dispatch {
        let Some(&(_, head)) = self.files.front() else {
            return Dispatch::Wait(None);
        };
        let request = |bytes| Request {
            bytes,
            hint: Hint::Auto,
            sync: true,
        };
        let slot = |id| nodes.iter().position(|n| n.id == id).unwrap();
        let route = |bytes| {
            self.policy
                .choose_batch(nodes, 0, request(bytes), self.bulk_left)
        };
        let Some(mut choice) = route(head) else {
            return Dispatch::Wait(None);
        };
        let mut volume = slot(choice.id);
        let mut input = 0;
        if nodes[volume].queue_us != 0 && head <= self.policy.small_bytes {
            // Wait once per blocked head, even if a whole directory of
            // thumbnails precedes the next large file. Keep the earlier
            // inputs' capacity and budget available on their preferred disk.
            let busy = nodes[volume];
            if self.bulk_left == 0
                || nodes.iter().all(|n| n.queue_us != 0)
                || self.leading_bytes > busy.available_bytes.min(busy.write_budget_bytes)
            {
                return Dispatch::Wait(None);
            }
            let until = *self
                .small_deadline
                .get_or_insert_with(|| now.saturating_add(100_000));
            if now < until {
                return Dispatch::Wait(Some(until));
            }
            let pos = self.leading;
            let bytes = self.files[pos].1;
            let Some(next) = route(bytes) else {
                return Dispatch::Wait(None);
            };
            choice = next;
            volume = slot(choice.id);
            input = pos;
        }
        if nodes[volume].queue_us != 0 {
            // Wait up to the predicted finish plus the time this file would
            // save on that volume. A stalled commit cannot monopolize a tail
            // that also fits on an idle disk.
            let Some(free) = self.policy.choose(
                nodes.iter().filter(|n| n.queue_us == 0),
                0,
                u64::MAX,
                request(self.files[input].1),
            ) else {
                return Dispatch::Wait(None);
            };
            let service = choice
                .eta_us
                .saturating_sub(u128::from(nodes[volume].queue_us));
            let grace = u64::try_from(free.eta_us.saturating_sub(service)).unwrap_or(u64::MAX);
            let until = finish[volume].saturating_add(grace);
            if now < until {
                return Dispatch::Wait(Some(until));
            }
            choice = free;
            volume = slot(free.id);
        }
        // Keep a spinning disk on longer transfers while flash is busy.
        // A larger file must fit the same route, with enough other work
        // left to overlap it. Never reorder a tight session budget.
        let size = self.files[input].1;
        let disk = nodes[volume];
        if disk.medium == Medium::Hdd
            && size > self.policy.small_bytes
            && self.bulk_left <= disk.available_bytes.min(disk.write_budget_bytes)
            && nodes
                .iter()
                .any(|n| n.medium == Medium::Ssd && n.queue_us > 0)
            && let Some((pos, &(_, n))) = self
                .files
                .iter()
                .enumerate()
                .skip(input + 1)
                .take(PACK_FILES)
                .find(|(_, (_, n))| *n >= size.saturating_mul(2) && *n <= self.bulk_left / 3)
            && let Some(larger) = route(n).filter(|c| c.id == choice.id)
        {
            choice = larger;
            input = pos;
        }
        Dispatch::Start {
            volume,
            input,
            eta_us: choice.eta_us,
        }
    }

    fn take(
        &mut self,
        position: usize,
        node: &Node,
        pack_files: usize,
    ) -> io::Result<(Vec<Job<'a>>, u64)> {
        if position == 0 {
            self.small_deadline = None;
        }
        let job = Job::open(self.remove(position))?;
        let mut bytes = job.bytes;
        let mut jobs = vec![job];
        if pack_files > 1 && bytes <= self.policy.small_bytes {
            let mut room = node.available_bytes.min(node.write_budget_bytes) - bytes;
            let mut skipped = 0;
            // Collect nearby small sidecars for flash, leaving room for
            // skipped inputs under both the space and session limits.
            while jobs.len() < pack_files
                && skipped + jobs.len() < 2 * PACK_FILES
                && let Some(&(_, n)) = self.files.get(skipped)
            {
                if n > room {
                    break;
                }
                room -= n;
                if n > self.policy.small_bytes {
                    if node.medium != Medium::Ssd {
                        break;
                    }
                    skipped += 1;
                } else {
                    if bytes + n > PACK_BYTES {
                        break;
                    }
                    let item = Job::open(self.remove(skipped))?;
                    bytes += item.bytes;
                    jobs.push(item);
                }
            }
        }
        Ok((jobs, bytes))
    }
}

pub fn put(pool: &str, rate: &str, files: &[String], kind: Kind) -> io::Result<()> {
    let start = Instant::now();
    let count = files.len();
    let mut total = 0u128;
    let mut ssd_count = 0;
    let mut ssd_bytes = 0u128;
    let ingress = speed(rate)?;
    check(ingress > 0, "invalid ingress")?;
    let _lock = lock(pool)?;
    let mirror = crate::catalog::Mirror::open(pool)?;
    let root = Path::new(pool);
    let mut queue = ImportQueue::preflight(root, files)?;
    let mut sessions = available(&targets(pool)?, false);
    if kind == Kind::Blake3 {
        sessions.retain(|s| s.indexed);
        check(
            !sessions.is_empty(),
            "--blake3 needs a KURA4 or newer volume",
        )?;
    }
    // A mixed pool shares the LAN only among remote paths. For a pool
    // of local disks the argument still estimates the shared source rate.
    let networked = sessions.iter().any(|s| !s.local());
    let shares_ingress = |s: &Session| !networked || !s.local();
    let mut nodes: Vec<_> = sessions.iter().map(|s| s.node_for(kind)).collect();
    let mut idle: Vec<_> = sessions.into_iter().map(Some).collect();
    let mut finish = vec![0u64; idle.len()];
    let epoch = Instant::now();
    // An idle volume can accept another file while a slower disk is still
    // syncing. Never queue two writers on one stream or replay a failed job.
    const LIMIT: usize = 4;
    let pack_files = pack_limit(idle.len(), LIMIT);
    let result = std::thread::scope(|scope| -> io::Result<()> {
        let mut failed = None;
        let (tx, rx) = std::sync::mpsc::sync_channel(LIMIT);
        let mut running = 0;
        let mut sharing = 0u64;
        while !queue.files.is_empty() || running != 0 {
            let mut wake = None;
            while running < LIMIT && !queue.files.is_empty() {
                let now = elapsed_us(epoch);
                // Local paths consume no LAN share. Their learned rates
                // already include source reads, hashing and pipe overhead.
                let rate = (ingress / (sharing + 1)).max(1);
                for (i, slot) in idle.iter_mut().enumerate() {
                    if let Some(s) = slot {
                        if s.refreshed.elapsed().as_secs() >= 10
                            && let Err(e) = s.refresh()
                        {
                            eprintln!("volume {} offline: {e}", s.node.id);
                            s.node.writable = false;
                        }
                        nodes[i] = s.node_for(kind);
                        if shares_ingress(s) {
                            let path = &mut nodes[i].profile.bytes_per_second;
                            *path = rate.min(*path);
                        }
                    } else {
                        nodes[i].queue_us = finish[i].saturating_sub(now).max(1);
                    }
                }
                let (i, position, eta_us) = match queue.plan(&nodes, &finish, now) {
                    Dispatch::Start {
                        volume,
                        input,
                        eta_us,
                    } => (volume, input, eta_us),
                    Dispatch::Wait(deadline) => {
                        check(running != 0, "no eligible volume")?;
                        wake = deadline;
                        break;
                    }
                };
                let mut session = idle[i].take().unwrap();
                let max_files = if session.pack { pack_files } else { 1 };
                let (jobs, bytes) = queue.take(position, &nodes[i], max_files)?;
                let initial = jobs[0].bytes;
                let extra_us =
                    ((bytes - initial) * 1_000_000).div_ceil(nodes[i].profile.bytes_per_second);
                if shares_ingress(&session) {
                    sharing += 1;
                    nodes[i].profile.bytes_per_second =
                        ingress.min(session.node_for(kind).profile.bytes_per_second);
                }
                total += u128::from(bytes);
                if nodes[i].medium == Medium::Ssd {
                    ssd_count += jobs.len();
                    ssd_bytes += u128::from(bytes);
                }
                nodes[i].available_bytes -= bytes;
                if nodes[i].daily_left != u64::MAX {
                    nodes[i].daily_left = nodes[i].daily_left.saturating_sub(bytes);
                }
                if nodes[i].write_budget_bytes != u64::MAX {
                    nodes[i].write_budget_bytes -= bytes;
                }
                finish[i] = now
                    .saturating_add(u64::try_from(eta_us).unwrap_or(u64::MAX))
                    .saturating_add(extra_us);
                running += 1;
                let done = tx.clone();
                session.commit_started = false;
                scope.spawn(move || {
                    let retry = jobs.iter().map(|j| (j.path, j.bytes)).collect::<Vec<_>>();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        import_group(root, &mut session, jobs, kind)
                    }))
                    .unwrap_or_else(|_| Err(io::Error::other("import panicked")));
                    let _ = done.send((i, session, result, retry));
                });
            }
            let (i, session, result, retry) = if let Some(deadline) = wake {
                let remaining = deadline.saturating_sub(elapsed_us(epoch));
                match rx.recv_timeout(Duration::from_micros(remaining)) {
                    Ok(done) => done,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(e) => return Err(io::Error::other(e)),
                }
            } else {
                rx.recv().map_err(io::Error::other)?
            };
            sharing -= u64::from(shares_ingress(&session));
            if let Err(e) = result {
                // Never replay a possibly committed job. Unstarted inputs
                // can still make progress on independent volumes.
                nodes[i].writable = false;
                eprintln!("volume {} suspended: {e}", nodes[i].id);
                use io::ErrorKind::*;
                if !session.commit_started
                    && matches!(
                        e.kind(),
                        BrokenPipe
                            | ConnectionReset
                            | ConnectionAborted
                            | NotConnected
                            | UnexpectedEof
                            | TimedOut
                            | WouldBlock
                    )
                    && nodes.iter().any(|n| n.writable)
                {
                    for (_, n) in &retry {
                        total -= u128::from(*n);
                        if nodes[i].medium == Medium::Ssd {
                            ssd_count -= 1;
                            ssd_bytes -= u128::from(*n);
                        }
                    }
                    queue.retry(retry);
                } else {
                    failed.get_or_insert(e);
                }
            } else {
                idle[i] = Some(session);
            }
            running -= 1;
        }
        failed.map_or(Ok(()), Err)
    });
    drop(idle);
    let checkpoint = mirror.checkpoint(crate::catalog::Change::Batch(files));
    result?;
    checkpoint?;
    if io::stdout().is_terminal()
        && nodes.iter().any(|n| n.medium == Medium::Ssd)
        && nodes.iter().any(|n| n.medium == Medium::Hdd)
    {
        let hdd_count = count - ssd_count;
        println!(
            "SSD {:.2} MB ({ssd_count} {})   HDD {:.2} MB ({hdd_count} {})",
            ssd_bytes as f64 / 1e6,
            file_unit(ssd_count),
            (total - ssd_bytes) as f64 / 1e6,
            file_unit(hdd_count)
        );
    }
    summary("Stored", count, total, start);
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    pub id: u64,
    pub size: u64,
    pub hash: String,
    pub key: String,
}

impl Record {
    pub fn parse(text: &str, name: &str) -> io::Result<Self> {
        let mut fields = text.trim_end_matches('\n').splitn(4, ' ');
        let id = number(fields.next().unwrap_or(""))?;
        let size = number(fields.next().unwrap_or(""))?;
        let hash = fields.next().unwrap_or("");
        Kind::parse(hash)?;
        let key = fields.next().unwrap_or(name);
        name_ok(key)?;
        Ok(Self {
            id,
            size,
            hash: hash.into(),
            key: key.into(),
        })
    }

    pub fn encode(&self) -> String {
        format!("{} {} {} {}", self.id, self.size, self.hash, self.key)
    }

    pub fn reader<'a>(
        &self,
        pool: &str,
        sessions: &'a mut HashMap<u64, Session>,
    ) -> io::Result<&'a mut Session> {
        Ok(match sessions.entry(self.id) {
            Entry::Occupied(link) => link.into_mut(),
            Entry::Vacant(slot) => slot.insert(self.session(pool)?),
        })
    }

    pub fn session(&self, pool: &str) -> io::Result<Session> {
        targets(pool)?
            .into_iter()
            .find(|t| t.id == self.id)
            .ok_or_else(|| io::Error::other("original volume missing"))?
            .shared()
    }
}

pub fn logical(name: &str) -> io::Result<()> {
    for part in name.split('/') {
        check(
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.len() <= 255
                && !part.chars().any(char::is_control),
            "invalid path",
        )?;
    }
    Ok(())
}

pub fn record(pool: &str, name: &str) -> io::Result<Record> {
    logical(name)?;
    read_record(&Path::new(pool).join("files").join(name), name)
}

pub fn read_record(path: &Path, name: &str) -> io::Result<Record> {
    let (f, meta) = open_receipt(path)?;
    parse_receipt(f, &meta, name)
}

pub fn open_receipt(path: &Path) -> io::Result<(File, fs::Metadata)> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    #[cfg(target_os = "linux")]
    let flags = flags | libc::O_NOATIME;
    let f = File::options().read(true).custom_flags(flags).open(path)?;
    let meta = f.metadata()?;
    Ok((f, meta))
}

pub fn parse_receipt(mut f: File, meta: &fs::Metadata, name: &str) -> io::Result<Record> {
    check(meta.is_file(), "invalid receipt type")?;
    let size = meta.len();
    check(size <= 512, "oversized receipt")?;
    let mut text = [0; 512];
    let buf = &mut text[..size as usize];
    std::io::Read::read_exact(&mut f, buf)?;
    Record::parse(std::str::from_utf8(buf).map_err(io::Error::other)?, name)
}

pub fn walk(
    dir: &Path,
    prefix: &str,
    visit: &mut impl FnMut(&str) -> io::Result<bool>,
) -> io::Result<bool> {
    for ent in fs::read_dir(dir)? {
        let ent = ent?;
        let item = ent
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("invalid name"))?;
        let name = if prefix.is_empty() {
            item
        } else {
            format!("{prefix}/{item}")
        };
        let kind = ent.file_type()?;
        if if kind.is_dir() {
            walk(&ent.path(), &name, visit)?
        } else {
            kind.is_file() && visit(&name)?
        } {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn list(pool: &str) -> io::Result<()> {
    let root = Path::new(pool);
    check(root.join("nodes").is_file(), "missing pool configuration")?;
    let files = root.join("files");
    if !files.try_exists()? {
        return Ok(());
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    let interactive = io::stdout().is_terminal();
    walk(&files, "", &mut |name| {
        let r = record(pool, name)?;
        if interactive {
            writeln!(
                out,
                "{:>10.3} MB  {:<20}  {name}",
                r.size as f64 / 1e6,
                r.id
            )?;
        } else {
            writeln!(out, "{}\t{}\t{}\t{name}", r.id, r.size, r.hash)?;
        }
        Ok(false)
    })?;
    out.flush()
}

pub fn touch(pool: &str, name: &str) {
    let _ = File::options()
        .write(true)
        .open(Path::new(pool).join("files").join(name))
        .and_then(|f| f.set_times(fs::FileTimes::new().set_accessed(std::time::SystemTime::now())));
}

/// Reuse up to four connections across windows. Each destination is
/// published independently after validating its receipt.
pub fn get(pool: &str, pairs: &[String]) -> io::Result<()> {
    // Include the pipes, queued temporaries and files awaiting publication.
    let max_readers = (file_limit() / 24).clamp(1, 4);
    let start = Instant::now();
    let count = pairs.len() / 2;
    let mut total = 0u128;
    check(
        !pairs.is_empty() && pairs.len().is_multiple_of(2),
        "expected NAME NEW_DEST pairs",
    )?;
    let mut seen = HashSet::new();
    for pair in pairs.chunks_exact(2) {
        logical(&pair[0])?;
        let dest = Path::new(&pair[1]);
        check(
            seen.insert(dest) && !dest.try_exists()?,
            "destination exists or repeated",
        )?;
    }
    let mut sessions = HashMap::new();
    let mut pairs = pairs.chunks_exact(2).peekable();
    while pairs.peek().is_some() {
        let mut window = Vec::new();
        let mut volumes = HashSet::new();
        while window.len() < 128
            && let Some(pair) = pairs.peek()
        {
            let r = match record(pool, &pair[0]) {
                Ok(r) => r,
                Err(_) if !window.is_empty() => break, // publish the earlier prefix first
                Err(e) => return Err(e),
            };
            if volumes.len() == max_readers && !volumes.contains(&r.id) {
                break;
            }
            volumes.insert(r.id);
            let dest = Path::new(&pair[1]);
            total += u128::from(r.size);
            window.push(Export {
                name: &pair[0],
                dest,
                parent: dest
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
                record: r,
            });
            pairs.next();
        }
        // Idle SSH workers also cost memory. Drop unused connections before
        // opening the next window if the combined set would exceed the cap.
        let unused = sessions.keys().filter(|id| !volumes.contains(*id)).count();
        if volumes.len() + unused > max_readers {
            sessions.retain(|id, _| volumes.contains(id));
        }
        export_window(pool, &window, &mut sessions)?;
    }
    drop(sessions);
    summary("Retrieved", count, total, start);
    Ok(())
}

struct Export<'a> {
    name: &'a str,
    dest: &'a Path,
    parent: &'a Path,
    record: Record,
}

type TempResult = io::Result<tempfile::NamedTempFile>;

// Limit each request to 12 names (under 4 KiB even for long keys) and
// 4 MiB of replies. Request a larger file on its own, so the transport
// cannot run ahead by several full videos while another volume is busy.
fn read_batch_len(sizes: impl IntoIterator<Item = u64>) -> usize {
    let mut count = 0;
    let mut bytes = 0u64;
    for size in sizes.into_iter().take(12) {
        if count > 0 && bytes.saturating_add(size) > 4 * MIB {
            break;
        }
        bytes += size;
        count += 1;
    }
    count
}

#[test]
fn queued_reads_bound_both_control_and_payload() {
    assert_eq!(read_batch_len([0; 13]), 12);
    assert_eq!(read_batch_len([MIB, 3 * MIB, 1]), 2);
    assert_eq!(read_batch_len([1, 4 * MIB]), 1);
    assert_eq!(read_batch_len([u64::MAX, 1]), 1);
    assert_eq!(read_batch_len([0, 0, 50 * MIB]), 2);
}

// At most two completed files per reader can wait in its output queue.
fn fetch_volume(
    session: &mut Session,
    mut jobs: &[&Export<'_>],
    send: &mpsc::SyncSender<TempResult>,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !jobs.is_empty() {
        let count = read_batch_len(jobs.iter().map(|j| j.record.size));
        let (chunk, rest) = jobs.split_at(count);
        jobs = rest;
        let records: Vec<_> = chunk.iter().map(|job| &job.record).collect();
        session.queue_reads(&records)?;
        for (i, job) in chunk.iter().enumerate() {
            let r = &job.record;
            if i > 0 {
                expect(&mut session.channel, &format!("DATA {}", r.size))?;
            }
            let mut tmp = tempfile::NamedTempFile::new_in(job.parent)?;
            session.read_body(r.size, &r.hash, |bytes| {
                if stop.load(Ordering::Relaxed) {
                    return Err(io::Error::other("export stopped"));
                }
                tmp.write_all(bytes)
            })?;
            send.send(Ok(tmp))
                .map_err(|_| io::Error::other("export stopped"))?;
        }
    }
    Ok(())
}

fn export_window(
    pool: &str,
    window: &[Export<'_>],
    sessions: &mut HashMap<u64, Session>,
) -> io::Result<()> {
    // One file has no other read or publication to overlap with. Keep its
    // data path on the caller's thread, including the final partial window.
    if let [job] = window {
        let r = &job.record;
        let mut tmp = tempfile::NamedTempFile::new_in(job.parent)?;
        r.reader(pool, sessions)?
            .fetch(&r.key, r.size, &r.hash, tmp.as_file_mut(), false)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(job.dest).map_err(|e| e.error)?;
        File::open(job.parent)?.sync_all()?;
        touch(pool, job.name);
        return Ok(());
    }
    let mut by_volume = HashMap::<_, Vec<_>>::new();
    for job in window {
        by_volume.entry(job.record.id).or_default().push(job);
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let stop = &stop;
        let mut readers = HashMap::new();
        let mut workers = Vec::new();
        for (id, jobs) in by_volume {
            let (tx, rx) = mpsc::sync_channel(2);
            readers.insert(id, rx);
            let existing = sessions.remove(&id);
            workers.push((
                id,
                scope.spawn(move || {
                    let opened = existing
                        .map(Ok)
                        .unwrap_or_else(|| jobs[0].record.session(pool));
                    match opened.and_then(|mut link| {
                        fetch_volume(&mut link, &jobs, &tx, stop)?;
                        Ok(link)
                    }) {
                        Ok(link) => Some(link),
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            None
                        }
                    }
                }),
            ));
        }
        let result = export_in_order(pool, window, &readers);
        stop.store(true, Ordering::Relaxed);
        // Close every receiver before waiting, including on checksum and
        // path errors. Otherwise a later volume may be blocked in send().
        drop(readers);
        for (id, worker) in workers {
            if let Some(link) = worker
                .join()
                .map_err(|_| io::Error::other("export reader panicked"))?
            {
                sessions.insert(id, link);
            }
        }
        result
    })
}

fn export_in_order(
    pool: &str,
    mut jobs: &[Export<'_>],
    readers: &HashMap<u64, mpsc::Receiver<TempResult>>,
) -> io::Result<()> {
    while !jobs.is_empty() {
        let mut staged = Vec::new();
        let mut bytes = 0u64;
        let mut read_error = None;
        while let Some(job) = jobs.first() {
            if !staged.is_empty()
                && (staged.len() >= 12 || bytes.saturating_add(job.record.size) > 8 * MIB)
            {
                break;
            }
            match readers[&job.record.id]
                .recv()
                .map_err(io::Error::other)
                .and_then(|r| r)
            {
                Ok(tmp) => staged.push((job, tmp)),
                Err(e) => {
                    read_error = Some(e);
                    break;
                }
            }
            bytes += job.record.size;
            jobs = &jobs[1..];
        }
        // A corrupt response on one volume cannot publish any later file.
        sync_group(&staged)?;
        let mut parents = HashSet::new();
        let publication = staged
            .into_iter()
            .try_for_each(|(job, tmp)| -> io::Result<()> {
                tmp.persist_noclobber(job.dest).map_err(|e| e.error)?;
                parents.insert(job.parent);
                touch(pool, job.name);
                Ok(())
            });
        for parent in parents {
            File::open(parent)?.sync_all()?;
        }
        publication?;
        if let Some(e) = read_error {
            return Err(e);
        }
    }
    Ok(())
}

// A clone is published like an import. A missing final ACK leaves a
// recoverable receipt, never a second request to another volume.
pub fn clone_file(pool: &str, source: &str, name: &str) -> io::Result<()> {
    name_ok(name)?;
    let _lock = lock(pool)?;
    let root = Path::new(pool);
    let pending = root.join("pending");
    check(
        !root.join("files").join(name).try_exists()? && !pending.join(name).try_exists()?,
        "clone destination exists",
    )?;
    let mirror = crate::catalog::Mirror::open(pool)?;
    let original = record(pool, source)?;
    let mut session = original.session(pool)?;
    check(
        !session.draining()
            && session.node.writable
            && original.size <= session.node.write_budget_bytes,
        "clone exceeds session budget",
    )?;
    let cloned = Record {
        key: crate::migration::key()?,
        ..original.clone()
    };
    send(
        session.channel.get_mut(),
        &format!(
            "CLONE {} {} {} {} {}",
            session.floor, original.size, original.hash, cloned.key, original.key
        ),
    )?;
    let ready = line(&mut session.channel)?;
    let method = match ready.as_str() {
        "READY reflink" => "reflink",
        "READY link" => "link",
        _ => return Err(io::Error::other("clone unavailable")),
    };
    let mut receipt = tempfile::NamedTempFile::new_in(&pending)?;
    writeln!(receipt, "{}", cloned.encode())?;
    receipt.as_file().sync_all()?;
    receipt
        .persist_noclobber(pending.join(name))
        .map_err(|e| e.error)?;
    File::open(&pending)?.sync_all()?;
    mirror.checkpoint(crate::catalog::Change::Recover(name))?;
    send(session.channel.get_mut(), "COMMIT")?;
    expect(&mut session.channel, "DONE")?;
    session.account(cloned.size, 0, method);
    publish(root, &[name])?;
    mirror.checkpoint(crate::catalog::Change::Recover(name))?;
    println!("cloned {name} on {} via {method}", cloned.id);
    Ok(())
}

pub fn recover(pool: &str, name: &str) -> io::Result<()> {
    let _lock = lock(pool)?;
    let mirror = crate::catalog::Mirror::open(pool)?;
    recover_locked(pool, name, &mirror)
}

pub fn recover_locked(pool: &str, name: &str, mirror: &crate::catalog::Mirror) -> io::Result<()> {
    name_ok(name)?;
    let r = read_record(&Path::new(pool).join("pending").join(name), name)?;
    r.session(pool)?
        .fetch(&r.key, r.size, &r.hash, io::sink(), true)?;
    publish(Path::new(pool), &[name])?;
    mirror.checkpoint(crate::catalog::Change::Recover(name))
}

#[cfg(test)]
mod scheduling {
    use super::*;
    use kura::router::Profile;
    fn volumes() -> [Node; 2] {
        let flash = Node {
            id: 1,
            medium: Medium::Ssd,
            profile: Profile {
                bytes_per_second: 100 * MIB,
                setup_us: 0,
                sync_us: Some(0),
            },
            writable: true,
            write_load: 0,
            daily_left: u64::MAX,
            expires_ms: u64::MAX,
            available_bytes: 512 * MIB,
            write_budget_bytes: u64::MAX,
            queue_us: 10_000,
        };
        let mut disk = Node {
            id: 2,
            medium: Medium::Hdd,
            queue_us: 0,
            ..flash
        };
        disk.profile.bytes_per_second = 10 * MIB;
        [flash, disk]
    }

    #[test]
    fn overdue_import_still_checks_idle_volume_limits() {
        let mut batch = ImportQueue::default();
        batch.push("video", 2 * MIB);
        let [flash, disk] = volumes();
        let finish = [50_000, 0];
        // The disk needs 200 ms, flash needs 20 ms. Recheck 180 ms
        // after the original expected completion, even with no new events.
        assert_eq!(
            batch.plan(&[flash, disk], &finish, 40_000),
            Dispatch::Wait(Some(230_000))
        );
        let busy = Node {
            queue_us: 1,
            ..flash
        };
        assert_eq!(
            batch.plan(&[busy, disk], &finish, 230_000),
            Dispatch::Start {
                volume: 1,
                input: 0,
                eta_us: 200_000
            }
        );
        for blocked in [
            Node {
                available_bytes: 2 * MIB - 1,
                ..disk
            },
            Node {
                write_budget_bytes: 2 * MIB - 1,
                ..disk
            },
            Node {
                writable: false,
                ..disk
            },
        ] {
            assert_eq!(
                batch.plan(&[busy, blocked], &finish, 250_000),
                Dispatch::Wait(None)
            );
        }
    }

    #[test]
    fn waiting_for_other_completions_does_not_reset_the_small_file_timer() {
        let mut q = ImportQueue::default();
        q.push("small", 4096);
        q.push("movie", 8 * MIB);
        let mut disks = volumes();
        disks[0].write_budget_bytes = MIB;
        assert_eq!(
            q.plan(&disks, &[100_000, 0], 10_000),
            Dispatch::Wait(Some(110_000))
        );
        assert_eq!(
            q.plan(&disks, &[100_000, 0], 80_000),
            Dispatch::Wait(Some(110_000))
        );
        assert!(matches!(
            q.plan(&disks, &[100_000, 0], 110_000),
            Dispatch::Start {
                volume: 1,
                input: 1,
                ..
            }
        ));
        disks[0].queue_us = 0;
        assert!(matches!(
            q.plan(&disks, &[100_000, 0], 110_001),
            Dispatch::Start {
                volume: 0,
                input: 0,
                ..
            }
        ));
    }

    #[test]
    fn a_long_small_prefix_keeps_its_space_and_budget_during_backfill() {
        let mut q = ImportQueue::default();
        for _ in 0..513 {
            q.push("thumb", 4096);
        }
        q.push("large", 12 * MIB);
        q.push("notes", 512);
        q.push("movie", 20 * MIB);
        let mut nodes = volumes();
        let required = 513 * 4096;
        for (space, budget) in [(required - 1, required), (required, required - 1)] {
            nodes[0].available_bytes = space;
            nodes[0].write_budget_bytes = budget;
            assert_eq!(q.plan(&nodes, &[0, 0], 0), Dispatch::Wait(None));
        }
        nodes[0].available_bytes = required;
        nodes[0].write_budget_bytes = required;
        assert_eq!(q.plan(&nodes, &[0, 0], 0), Dispatch::Wait(Some(100_000)));
        assert!(matches!(
            q.plan(&nodes, &[0, 0], 100_000),
            Dispatch::Start {
                volume: 1,
                input: 513,
                ..
            }
        ));
        assert_eq!(q.remove(513), ("large", 12 * MIB));
        assert_eq!(q.bulk_left, 20 * MIB);
        assert_eq!((q.leading, q.leading_bytes), (514, required + 512));
        assert_eq!(q.plan(&nodes, &[0, 0], 100_001), Dispatch::Wait(None));
        q.remove(0);
        assert_eq!((q.leading, q.leading_bytes), (513, required + 512 - 4096));
        assert_eq!(q.files[q.leading].0, "movie");
    }

    #[test]
    fn out_of_order_removals_preserve_the_first_bulk_position() {
        let mut q = ImportQueue::default();
        for (name, n) in [("a", 1), ("b", 2 * MIB), ("c", 3), ("d", 4 * MIB), ("e", 5)] {
            q.push(name, n);
        }
        // Reserve a larger file first, then take a sidecar beyond the head.
        q.remove(3);
        q.remove(2);
        assert_eq!((q.leading, q.leading_bytes, q.bulk_left), (1, 1, 2 * MIB));
        q.remove(1);
        assert_eq!((q.leading, q.leading_bytes, q.bulk_left), (2, 6, 0));
        q.remove(0);
        q.remove(0);
        assert_eq!((q.leading, q.leading_bytes), (0, 0));
    }

    #[test]
    fn prefer_a_larger_transfer_only_with_backlog_and_spare_room() {
        let mut q = ImportQueue::default();
        q.push("jpg", 3 * MIB);
        q.push("raw", 20 * MIB);
        let mut disks = volumes();
        disks[1].profile.bytes_per_second = 40 * MIB;
        let pick = |q: &mut ImportQueue<'_>, nodes: &[Node]| match q.plan(nodes, &[10_000, 0], 0) {
            Dispatch::Start {
                volume: 1, input, ..
            } => input,
            other => panic!("expected an idle disk, got {other:?}"),
        };
        assert_eq!(pick(&mut q, &disks), 0);
        q.push("capture", 80 * MIB);
        assert_eq!(pick(&mut q, &disks), 1);
        disks[1].write_budget_bytes = 40 * MIB;
        assert_eq!(pick(&mut q, &disks), 0);
        disks[1].write_budget_bytes = u64::MAX;
        disks[1].available_bytes = 40 * MIB;
        assert_eq!(pick(&mut q, &disks), 0);
    }
}
