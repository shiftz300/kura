use crate::{
    checksum::Kind,
    session::{Session, available, dial, mib, targets},
    wire::*,
};
use kura::router::{Hint, Policy, Write as Request};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    time::Instant,
};

pub fn status(pool: &str) -> io::Result<()> {
    let mut ok = true;
    for (id, result) in dial(&targets(pool)?, true) {
        match result {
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

fn publish(pool: &Path, name: &str) -> io::Result<()> {
    let src = pool.join("pending");
    let dst = pool.join("files");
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
    File::open(dst)?.sync_all()?;
    fs::remove_file(src.join(name))?;
    File::open(src)?.sync_all()
}

fn elapsed_us(t: Instant) -> u64 {
    t.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

struct Job<'a> {
    name: &'a str,
    file: File,
    bytes: u64,
}

impl<'a> Job<'a> {
    fn open(path: &'a str) -> io::Result<Self> {
        let name = basename(path)?;
        let file = File::open(path)?;
        let meta = file.metadata()?;
        check(meta.is_file(), "source must be a regular file")?;
        Ok(Self {
            name,
            file,
            bytes: meta.len(),
        })
    }

    fn import(self, pool: &Path, session: &mut Session, kind: Kind) -> io::Result<()> {
        let Self { name, file, bytes } = self;
        let id = session.node.id;
        let initial = file.metadata()?;
        let start = Instant::now();
        let upload = |session: &mut Session, key: &str| {
            session.upload(key, bytes, &file, kind, None, |hash| {
                let current = file.metadata()?;
                check(
                    current.len() == bytes && current.modified()? == initial.modified()?,
                    "source changed",
                )?;

                // Record the destination before authorizing publication. A lost ACK never
                // causes a retry on a different node.
                let pending = pool.join("pending");
                let mut receipt = tempfile::NamedTempFile::new_in(&pending)?;
                if key == name {
                    writeln!(receipt, "{id} {bytes} {hash}")?;
                } else {
                    writeln!(receipt, "{id} {bytes} {hash} {key}")?;
                }
                receipt.as_file().sync_all()?;
                receipt
                    .persist_noclobber(pending.join(name))
                    .map_err(|e| e.error)?;
                File::open(pending)?.sync_all()?;

                Ok(())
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
        publish(pool, name)?;
        let (algorithm, hex) = match hash.strip_prefix("b3:") {
            Some(hex) => ("blake3", hex),
            None => ("sha256", hash.as_str()),
        };
        println!(
            "stored id={id} bytes={bytes} setup_us={setup} transfer_us={transfer} sync_us={sync} total_us={} {algorithm}={hex} name={name}",
            elapsed_us(start)
        );
        Ok(())
    }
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
    let ingress = mib(rate)?;
    check(ingress > 0, "invalid ingress")?;
    let _lock = lock(pool)?;
    let root = Path::new(pool);
    let mut seen = HashSet::new();
    let policy = Policy::default();
    let mut bulk_left = 0u64;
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
        if meta.len() > policy.small_bytes {
            bulk_left = bulk_left.saturating_add(meta.len());
        }
    }
    let mut sessions = available(&targets(pool)?, false);
    if kind == Kind::Blake3 {
        sessions.retain(|s| s.indexed);
        check(!sessions.is_empty(), "--blake3 needs a KURA4 volume")?;
    }
    // A mixed pool shares the LAN only among remote paths. For a pool
    // of local disks the argument still estimates the shared source rate.
    let networked = sessions.iter().any(|s| !s.local());
    let shares_ingress = |s: &Session| !networked || !s.local();
    let mut nodes: Vec<_> = sessions.iter().map(|s| s.node_for(kind)).collect();
    let mut idle: Vec<_> = sessions.into_iter().map(Some).collect();
    let mut finish = vec![0u64; idle.len()];
    let epoch = Instant::now();
    let mut files = files.iter().map(|p| Job::open(p));
    let mut next = files.next().transpose()?;
    // An idle volume can accept another file while a slower disk is still
    // syncing. Never queue two writers on one stream or replay a failed job.
    const LIMIT: usize = 4;
    std::thread::scope(|scope| -> io::Result<()> {
        let (tx, rx) = std::sync::mpsc::sync_channel(LIMIT);
        let mut running = 0;
        let mut sharing = 0u64;
        while next.is_some() || running != 0 {
            while running < LIMIT
                && let Some(job) = next.as_ref()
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
                let request = Request {
                    bytes: job.bytes,
                    hint: Hint::Auto,
                    sync: true,
                };
                let choice = policy.choose_batch(&nodes, 0, request, bulk_left);
                let Some(choice) = choice else {
                    check(running != 0, "no eligible volume")?;
                    break;
                };
                let i = nodes.iter().position(|n| n.id == choice.id).unwrap();
                let Some(mut session) = idle[i].take() else {
                    // Avoid forcing a small file onto a slow disk just
                    // because the preferred volume is finishing a request.
                    break;
                };
                let job = next.take().unwrap();
                if job.bytes > policy.small_bytes {
                    bulk_left = bulk_left.saturating_sub(job.bytes);
                }
                if shares_ingress(&session) {
                    sharing += 1;
                    nodes[i].profile.bytes_per_second =
                        ingress.min(session.node_for(kind).profile.bytes_per_second);
                }
                nodes[i].available_bytes -= job.bytes;
                if nodes[i].write_budget_bytes != u64::MAX {
                    nodes[i].write_budget_bytes -= job.bytes;
                }
                finish[i] = now.saturating_add(u64::try_from(choice.eta_us).unwrap_or(u64::MAX));
                running += 1;
                let done = tx.clone();
                scope.spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        job.import(root, &mut session, kind)
                    }))
                    .unwrap_or_else(|_| Err(io::Error::other("import panicked")));
                    let _ = done.send((i, session, result));
                });
                next = files.next().transpose()?;
            }
            let (i, session, result) = rx.recv().map_err(io::Error::other)?;
            result?;
            sharing -= u64::from(shares_ingress(&session));
            idle[i] = Some(session);
            running -= 1;
        }
        Ok(())
    })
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

/// One connection per referenced volume, scoped to this invocation. Each
/// destination is published independently after validating its receipt.
pub fn get(pool: &str, pairs: &[String]) -> io::Result<()> {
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
    for pair in pairs.chunks_exact(2) {
        export(pool, &pair[0], Path::new(&pair[1]), &mut sessions)?;
    }
    Ok(())
}

fn export(
    pool: &str,
    name: &str,
    dest: &Path,
    sessions: &mut HashMap<u64, Session>,
) -> io::Result<()> {
    let r = record(pool, name)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    r.reader(pool, sessions)?
        .fetch(&r.key, r.size, &r.hash, temp.as_file_mut(), false)?;
    touch(pool, name);
    temp.as_file().sync_all()?;
    temp.persist_noclobber(dest).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()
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
    publish(Path::new(pool), name)
}
