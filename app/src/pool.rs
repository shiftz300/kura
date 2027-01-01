use crate::{
    checksum::Kind,
    session::{Session, available, dial, speed, targets},
    wire::*,
    worker::sync_group,
};
use kura::router::{Hint, Policy, Write as Request};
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

pub fn status(pool: &str) -> io::Result<()> {
    let mut ok = true;
    let interactive = io::stdout().is_terminal();
    for (id, result) in dial(&targets(pool)?, true) {
        match result {
            Ok(s) if interactive => {
                let b3 = if s.indexed {
                    format!(
                        "   BLAKE3 {:.2} MB/s",
                        s.node_for(Kind::Blake3).profile.bytes_per_second as f64 / 1e6
                    )
                } else {
                    String::new()
                };
                println!(
                    "{id} {:?}   writable={}   available {:.2} GB   budget {}\n  estimated SHA-256 {:.2} MB/s   setup {:.2} ms   sync {:.2} ms{b3}",
                    s.node.medium,
                    s.node.writable,
                    s.node.available_bytes as f64 / 1e9,
                    if s.node.write_budget_bytes == u64::MAX {
                        "unlimited".into()
                    } else {
                        format!("{:.2} GB", s.node.write_budget_bytes as f64 / 1e9)
                    },
                    s.node.profile.bytes_per_second as f64 / 1e6,
                    s.node.profile.setup_us as f64 / 1000.0,
                    s.node.profile.sync_us.unwrap_or_default() as f64 / 1000.0
                );
            }
            Ok(s) => println!(
                "{} {:?} writable={} available={} budget={} Bps={} setup_us={} sync_us={} b3_Bps={}",
                id,
                s.node.medium,
                s.node.writable,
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
                eprintln!("{id} unavailable: {e}");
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
    lock.try_lock().map_err(io::Error::other)?;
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

fn summary(op: &str, count: usize, bytes: u128, start: Instant) {
    if io::stdout().is_terminal() {
        let seconds = start.elapsed().as_secs_f64().max(1e-6);
        let mb = bytes as f64 / 1e6;
        let unit = if count == 1 { "file" } else { "files" };
        println!(
            "{op} {count} {unit}   {mb:.2} MB in {seconds:.3} s   {:.2} MB/s",
            mb / seconds
        );
    }
}

struct Job<'a> {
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
        self.report(id, &hash, [setup, transfer, sync, elapsed_us(start)], 1);
        Ok(())
    }

    fn report(&self, id: u64, hash: &str, times: [u64; 4], count: u64) {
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
            self.bytes,
            setup / count,
            transfer / count,
            sync / count,
            self.name
        );
    }
}

/// Pack only consecutive small files assigned to the same volume.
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
            hashes.push(kind.stream(&job.file, job.bytes, |_, data| out.write_all(data))?);
        }
        out.flush()?;
    }
    for hash in &hashes {
        expect(&mut session.channel, hash)?;
    }
    let transfer = elapsed_us(payload);
    let pending = pool.join("pending");
    let pending_dir = File::open(&pending)?;
    let mut receipts = Vec::with_capacity(jobs.len());
    for (job, hash) in jobs.iter().zip(&hashes) {
        receipts.push((job.name, job.receipt(&pending, id, hash, job.name)?));
    }
    sync_group(&receipts)?;
    for (i, (name, receipt)) in receipts.into_iter().enumerate() {
        if let Err(e) = receipt.persist_noclobber(pending.join(name)) {
            // Nothing can be published before COMMIT. Undo only receipts
            // created by this call under the catalog writer lock.
            for prepared in &jobs[..i] {
                fs::remove_file(pending.join(prepared.name))?;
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
    if session.node.write_budget_bytes != u64::MAX {
        session.node.write_budget_bytes -= bytes;
    }
    // Per-file telemetry cannot be inferred from a shared exchange.
    // Display amortized costs and keep the single-write profile independent.
    let names: Vec<_> = jobs.iter().map(|j| j.name).collect();
    publish(pool, &names)?;
    for (job, hash) in jobs.iter().zip(hashes) {
        job.report(id, &hash, [setup, transfer, sync, elapsed_us(start)], count);
    }
    Ok(())
}

fn basename(path: &str) -> io::Result<&str> {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    name_ok(name)?;
    Ok(name)
}

pub fn put(pool: &str, rate: &str, files: &[String], kind: Kind) -> io::Result<()> {
    let start = Instant::now();
    let count = files.len();
    let mut total = 0u128;
    let ingress = speed(rate)?;
    check(ingress > 0, "invalid ingress")?;
    let _lock = lock(pool)?;
    let root = Path::new(pool);
    let mut seen = HashSet::new();
    let policy = Policy::default();
    let mut bulk_left = 0u64;
    let mut queue = VecDeque::with_capacity(files.len());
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
        queue.push_back((path.as_str(), meta.len()));
        if meta.len() > policy.small_bytes {
            bulk_left = bulk_left.saturating_add(meta.len());
        }
    }
    drop(seen);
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
    std::thread::scope(|scope| -> io::Result<()> {
        let (tx, rx) = std::sync::mpsc::sync_channel(LIMIT);
        let mut running = 0;
        let mut sharing = 0u64;
        let mut delayed = false;
        while !queue.is_empty() || running != 0 {
            let mut backfill = false;
            while running < LIMIT
                && let Some(&(_, head)) = queue.front()
            {
                let now = elapsed_us(epoch);
                // Local paths consume no LAN share. Their learned rates
                // already include source reads, hashing and pipe overhead.
                let rate = (ingress / (sharing + 1)).max(1);
                for (i, slot) in idle.iter_mut().enumerate() {
                    if let Some(s) = slot {
                        if s.refreshed.elapsed().as_secs() >= 10 {
                            s.refresh()?;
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
                let route = |bytes| {
                    let request = Request {
                        bytes,
                        hint: Hint::Auto,
                        sync: true,
                    };
                    let choice = policy.choose_batch(&nodes, 0, request, bulk_left)?;
                    let slot = nodes.iter().position(|n| n.id == choice.id)?;
                    Some((slot, choice))
                };
                let Some((mut i, mut choice)) = route(head) else {
                    check(running != 0, "no eligible volume")?;
                    break;
                };
                let mut position = 0;
                if idle[i].is_none() {
                    // Do not divert small files off flash. If flash is slow
                    // to commit, let an idle volume take the next large file
                    // from one bounded lookahead window, under the same policy.
                    if head > policy.small_bytes || running == nodes.len() {
                        break;
                    }
                    let Some((pos, &(_, bytes))) = queue
                        .iter()
                        .take(PACK_FILES)
                        .enumerate()
                        .find(|(_, (_, size))| *size > policy.small_bytes)
                    else {
                        break;
                    };
                    let Some((other, next)) = route(bytes).filter(|(idx, _)| idle[*idx].is_some())
                    else {
                        break;
                    };
                    if !delayed {
                        backfill = true;
                        break;
                    }
                    (i, choice, position) = (other, next, pos);
                }
                let mut session = idle[i].take().unwrap();
                let job = Job::open(queue.remove(position).unwrap())?;
                if job.bytes > policy.small_bytes {
                    bulk_left = bulk_left.saturating_sub(job.bytes);
                }
                let initial = job.bytes;
                let mut bytes = initial;
                let mut jobs = vec![job];
                let limit = PACK_BYTES
                    .min(nodes[i].available_bytes)
                    .min(nodes[i].write_budget_bytes);
                if session.pack && bytes <= policy.small_bytes {
                    while jobs.len() < PACK_FILES
                        && queue
                            .front()
                            .is_some_and(|&(_, n)| n <= policy.small_bytes && bytes + n <= limit)
                    {
                        let item = Job::open(queue.pop_front().unwrap())?;
                        bytes += item.bytes;
                        jobs.push(item);
                    }
                }
                let extra_us =
                    ((bytes - initial) * 1_000_000).div_ceil(nodes[i].profile.bytes_per_second);
                if shares_ingress(&session) {
                    sharing += 1;
                    nodes[i].profile.bytes_per_second =
                        ingress.min(session.node_for(kind).profile.bytes_per_second);
                }
                total += u128::from(bytes);
                nodes[i].available_bytes -= bytes;
                if nodes[i].write_budget_bytes != u64::MAX {
                    nodes[i].write_budget_bytes -= bytes;
                }
                finish[i] = now
                    .saturating_add(u64::try_from(choice.eta_us).unwrap_or(u64::MAX))
                    .saturating_add(extra_us);
                running += 1;
                let done = tx.clone();
                scope.spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        import_group(root, &mut session, jobs, kind)
                    }))
                    .unwrap_or_else(|_| Err(io::Error::other("import panicked")));
                    let _ = done.send((i, session, result));
                });
            }
            let (i, session, result) = if backfill {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(done) => done,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        delayed = true;
                        continue;
                    }
                    Err(e) => return Err(io::Error::other(e)),
                }
            } else {
                rx.recv().map_err(io::Error::other)?
            };
            delayed = false;
            result?;
            sharing -= u64::from(shares_ingress(&session));
            idle[i] = Some(session);
            running -= 1;
        }
        Ok(())
    })?;
    drop(idle);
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
    let path = Path::new(pool).join("files").join(name);
    let mut text = String::new();
    let mut options = File::options();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW);
    }
    std::io::Read::read_to_string(&mut options.open(path)?, &mut text)?;
    Record::parse(&text, name)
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
    let mut out = io::stdout().lock();
    walk(&files, "", &mut |name| {
        let r = record(pool, name)?;
        writeln!(out, "{}\t{}\t{}\t{name}", r.id, r.size, r.hash)?;
        Ok(false)
    })?;
    Ok(())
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
    const READERS: usize = 4;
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
            if volumes.len() == READERS && !volumes.contains(&r.id) {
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
        if volumes.len() + unused > READERS {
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

pub fn recover(pool: &str, name: &str) -> io::Result<()> {
    let _lock = lock(pool)?;
    name_ok(name)?;
    let r = Record::parse(
        &fs::read_to_string(Path::new(pool).join("pending").join(name))?,
        name,
    )?;
    r.session(pool)?
        .fetch(&r.key, r.size, &r.hash, io::sink(), true)?;
    publish(Path::new(pool), &[name])
}
