//! One FUSE request loop and one optional cold-file mover in the same process.
use crate::{
    migration::{self, Active, Options, replace},
    pool::{self, Record, logical, record, touch},
    session::{Session as Link, available, targets},
    wire::{BLOCK, MAX_EXTENTS, MIB, check},
};
use fuser::*;
use kura::router::{Hint, Medium, Policy, Write as Placement};
use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fs::{self, File},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime},
};
use tempfile::NamedTempFile;

const TTL: Duration = Duration::ZERO;
const DIRECT: FopenFlags = FopenFlags::FOPEN_DIRECT_IO;
fn err(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}
fn file_times(f: &File) -> io::Result<fs::FileTimes> {
    let m = f.metadata()?;
    Ok(fs::FileTimes::new()
        .set_modified(m.modified()?)
        .set_accessed(m.accessed()?))
}
fn sync_parent(path: &Path) -> io::Result<()> {
    File::open(path.parent().unwrap())?.sync_all()
}

pub fn run(pool: &str, dir: &str, opts: Options) -> io::Result<()> {
    let pool = fs::canonicalize(pool)?;
    let dir = fs::canonicalize(dir)?;
    check(
        !pool.starts_with(&dir) && !dir.starts_with(&pool) && fs::read_dir(&dir)?.next().is_none(),
        "mountpoint must be empty and separate from the catalog",
    )?;
    let pool = pool.to_str().ok_or_else(|| err(libc::EINVAL))?;
    let _writer = pool::lock(pool)?;
    let mirror = Arc::new(crate::catalog::Mirror::open(pool)?);
    // A missing migration endpoint must not prevent mounting other files.
    // Keep both physical versions untouched until explicit recovery.
    let mut can_move = true;
    if let Err(e) = migration::resume(pool, &mirror) {
        let Some((name, a, b)) = migration::journal(Path::new(pool))? else {
            return Err(e);
        };
        let current = record(pool, &name)?;
        check(current == a || current == b, "move journal conflict")?;
        eprintln!("degraded mount: deferring move of {name}: {e}");
        can_move = false;
    }
    let active = Arc::new(Active::default());
    let (promote, rx) = mpsc::sync_channel(1);
    let state = State::new(pool, mirror.clone(), active.clone(), opts, promote)?;
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("kura".into()),
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoExec,
        MountOption::NoAtime,
    ];
    let session = Session::new(Mount(Mutex::new(state)), dir, &config)?;
    std::thread::scope(|scope| {
        if opts.interval > 0 && can_move {
            scope.spawn(move || {
                let mut disks = Vec::new();
                let mut sources = HashMap::new();
                loop {
                    let hot = match rx.recv_timeout(Duration::from_secs(opts.interval)) {
                        Ok(event) => Some(event),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if let Err(e) = migration::cycle(
                        pool,
                        &mirror,
                        opts,
                        &active,
                        &mut disks,
                        &mut sources,
                        hot,
                    ) {
                        eprintln!("migration: {e}");
                        disks.clear();
                        sources.clear();
                    }
                }
            });
        }
        session.run()
    })
}

struct Mount(Mutex<State>);
/// Bytes below keep come from the immutable base unless overwritten.
/// Bytes beyond keep are holes or local writes in the sparse staging file.
struct Delta {
    keep: u64,
    ranges: Vec<std::ops::Range<u64>>,
}
impl Delta {
    fn resize(&mut self, size: u64) {
        self.keep = self.keep.min(size);
        self.ranges.retain(|r| r.start < size);
        if let Some(last) = self.ranges.last_mut() {
            last.end = last.end.min(size);
        }
    }
    fn insert(&mut self, mut change: std::ops::Range<u64>) {
        if change.is_empty() {
            return;
        }
        let first = self.ranges.partition_point(|r| r.end < change.start);
        let end = self.ranges.partition_point(|r| r.start <= change.end);
        if first < end {
            change.start = change.start.min(self.ranges[first].start);
            change.end = change.end.max(self.ranges[end - 1].end);
        }
        self.ranges.splice(first..end, [change]);
    }
}
struct Open {
    count: u64,
    base: Option<Record>,
    stage: Option<NamedTempFile>,
    delta: Option<Delta>,
    dirty: bool,
    uncertain: bool,
}

// Only immutable version ranges are cached. A lone reader can grow its
// window to 1 MiB. Additional readers share up to seven 128 KiB windows.
const READ_STREAMS: usize = 8;
const TRACK_WINDOW: usize = 128 << 10;

struct Window {
    version: Record,
    next: u64,
    start: u64,
    bytes: Vec<u8>,
}

impl Window {
    // A request can straddle a window boundary. Reuse the cached prefix
    // instead of reading it twice on every unaligned refill.
    fn copy_prefix(&self, offset: u64, buf: &mut [u8]) -> usize {
        if offset < self.start || offset - self.start >= self.bytes.len() as u64 {
            return 0;
        }
        let at = (offset - self.start) as usize;
        let n = buf.len().min(self.bytes.len() - at);
        buf[..n].copy_from_slice(&self.bytes[at..at + n]);
        n
    }
}

#[derive(Default)]
struct ReadAhead {
    recent: VecDeque<Window>,
    // One optional authenticated stream per mount, never one per open file.
    // Only READ is issued on it. The primary link stays at a clean command
    // boundary even when an application seeks, writes or closes mid-reply.
    dialer: Option<std::thread::JoinHandle<()>>,
    opening: Option<(u64, mpsc::Receiver<Link>)>,
    spare: Option<Link>,
    pending: VecDeque<(Record, u64, usize)>,
    retry_after: Option<Instant>,
}

impl ReadAhead {
    fn cancel(&mut self) {
        self.opening = None;
        self.spare = None;
        self.pending.clear();
        self.retry_after = Some(Instant::now() + Duration::from_secs(2));
    }

    fn forget(&mut self, old: Option<&Record>) {
        if let Some(old) = old {
            self.recent.retain(|w| &w.version != old);
            let owner = self
                .spare
                .as_ref()
                .map(|s| s.node.id)
                .or_else(|| self.opening.as_ref().map(|(id, _)| *id));
            if self.recent.is_empty()
                || owner.is_some_and(|id| !self.recent.iter().any(|w| w.version.id == id))
            {
                self.opening = None;
                self.spare = None;
                self.pending.clear();
            } else if self.pending.iter().any(|(r, _, _)| r == old) {
                self.cancel();
            }
        }
    }

    fn prepare(&mut self, link: &Link) {
        if self.spare.is_some() || self.retry_after.is_some_and(|t| Instant::now() < t) {
            return;
        }
        if let Some((_, rx)) = &self.opening {
            match rx.try_recv() {
                Ok(peer) => {
                    self.opening = None;
                    self.spare = Some(peer);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.cancel(),
            }
        } else if self.dialer.as_ref().is_none_or(|t| t.is_finished())
            && let Some((task, rx)) = link.stream_peer()
        {
            // Closing the last file drops the receiver. If the handshake
            // finishes afterwards the unused connection closes automatically.
            self.dialer = Some(task);
            self.opening = Some((link.node.id, rx));
        }
    }

    fn schedule(&mut self, r: &Record, offset: u64, n: usize) {
        if n == 0 || self.pending.len() >= READ_STREAMS {
            return;
        }
        if let Some(peer) = self.spare.as_mut()
            && peer.node.id == r.id
        {
            if peer.start_range(&r.key, offset, n).is_ok() {
                self.pending.push_back((r.clone(), offset, n));
            } else {
                self.cancel();
            }
        }
    }

    // A DATA response has no tag. Only consume it for the exact request at
    // the head. Close the speculative stream if the access order changes.
    fn queued(&mut self, r: &Record, at: u64, min: usize, limit: u64) -> Option<usize> {
        let i = self.pending.iter().position(|(v, _, _)| v == r)?;
        let (_, offset, n) = self.pending.front()?;
        if i != 0 || *offset != at || *n < min || *n as u64 > limit - at {
            self.cancel();
            return None;
        }
        self.pending.pop_front().map(|(_, _, n)| n)
    }

    fn read(
        &mut self,
        r: &Record,
        offset: u64,
        buf: &mut [u8],
        limit: u64,
        link: &mut Link,
    ) -> io::Result<()> {
        let end = offset + buf.len() as u64;
        debug_assert!(!buf.is_empty() && end <= limit && limit <= r.size);
        // The window stays out of the cache until every byte has arrived.
        let mut w = match self.recent.iter().position(|w| &w.version == r) {
            Some(i) => self.recent.remove(i).unwrap(),
            None => {
                if self.recent.len() == READ_STREAMS {
                    self.recent.pop_back();
                    self.cancel();
                }
                Window {
                    version: r.clone(),
                    start: 0,
                    next: u64::MAX,
                    bytes: Vec::new(),
                }
            }
        };
        let done = w.copy_prefix(offset, buf);
        if done < buf.len() {
            let at = offset + done as u64;
            let tail = &mut buf[done..];
            let sequential = offset == w.next;
            let single = self.recent.is_empty();
            let cap = if single { MIB as usize } else { TRACK_WINDOW };
            // Short reads stay on the existing stream. Amortize a second
            // TLS handshake only when enough sequential data remains.
            let min_remaining = if single { 8 * MIB } else { BLOCK as u64 };
            let queued = self.queued(r, at, tail.len(), limit);
            if sequential
                && tail.len() <= cap
                && (self.opening.is_some() || limit - end >= min_remaining)
            {
                self.prepare(link);
            }
            let ready = self.spare.as_ref().is_some_and(|s| s.node.id == r.id);
            // While a second connection is opening, do not make every
            // track block on its own synchronous refill in the same round.
            let direct =
                !single && (self.opening.as_ref().is_some_and(|(id, _)| *id == r.id) || ready);
            let want = queued.unwrap_or_else(|| {
                let target = if sequential && !direct {
                    (tail.len().max(w.bytes.len()) * 2).clamp(64 << 10, cap)
                } else {
                    tail.len()
                };
                (target.max(tail.len()) as u64).min(limit - at) as usize
            });
            w.start = at;
            if want > tail.len() || queued.is_some() {
                w.bytes.reserve_exact(want.saturating_sub(w.bytes.len()));
                w.bytes.resize(want, 0);
                let hit = queued.is_some()
                    && self
                        .spare
                        .as_mut()
                        .is_some_and(|peer| peer.finish_range(&mut w.bytes).is_ok());
                if !hit {
                    if queued.is_some() {
                        self.cancel();
                    }
                    link.range(&r.key, at, &mut w.bytes)?;
                }
                tail.copy_from_slice(&w.bytes[..tail.len()]);
            } else {
                w.bytes.clear();
                link.range(&r.key, at, tail)?;
            }
            if sequential && ready && tail.len() <= cap {
                let next = at + want as u64;
                let amount = (cap as u64).min(limit - next);
                self.schedule(r, next, amount as usize);
            }
        }
        w.next = end;
        self.recent.push_front(w);
        Ok(())
    }
}

struct State {
    pool: String,
    root: PathBuf,
    active: Arc<Active>,
    links: Vec<Link>,
    opts: Options,
    promote: mpsc::SyncSender<(String, Record)>,
    // One candidate, regardless of the size of the catalog.
    last_edit: Option<(Record, Instant, bool)>,
    next: u64,
    paths: HashMap<INodeNo, (String, u64)>,
    ids: HashMap<String, INodeNo>,
    open: HashMap<String, Open>,
    ahead: ReadAhead,
    mirror: Arc<crate::catalog::Mirror>,
}

impl State {
    fn new(
        pool: &str,
        mirror: Arc<crate::catalog::Mirror>,
        active: Arc<Active>,
        opts: Options,
        promote: mpsc::SyncSender<(String, Record)>,
    ) -> io::Result<Self> {
        let links = available(&targets(pool)?, true);
        check(!links.is_empty(), "no storage nodes")?;
        Ok(Self {
            pool: pool.into(),
            root: Path::new(pool).join("files"),
            active,
            links,
            opts,
            promote,
            last_edit: None,
            next: 2,
            paths: HashMap::from([(INodeNo::ROOT, (String::new(), 1))]),
            ids: HashMap::from([(String::new(), INodeNo::ROOT)]),
            open: HashMap::new(),
            ahead: ReadAhead::default(),
            mirror,
        })
    }
    fn path(&self, ino: INodeNo) -> io::Result<String> {
        self.paths
            .get(&ino)
            .map(|e| e.0.clone())
            .ok_or_else(|| err(libc::ENOENT))
    }
    fn child(&self, parent: INodeNo, name: &OsStr) -> io::Result<String> {
        let parent = self.path(parent)?;
        let leaf = name.to_str().ok_or_else(|| err(libc::EINVAL))?;
        if leaf.contains('/') {
            return Err(err(libc::EINVAL));
        }
        logical(leaf).map_err(|_| err(libc::EINVAL))?;
        Ok(if parent.is_empty() {
            leaf.into()
        } else {
            format!("{parent}/{leaf}")
        })
    }
    fn lookup(&mut self, name: String) -> io::Result<FileAttr> {
        let ino = self.ids.get(&name).copied().unwrap_or(INodeNo(self.next));
        let attr = self.attr(ino, &name)?;
        if ino.0 == self.next {
            self.next += 1;
            self.ids.insert(name.clone(), ino);
        }
        self.paths.entry(ino).or_insert((name, 0)).1 += 1;
        Ok(attr)
    }
    fn forget(&mut self, ino: INodeNo, n: u64) {
        if ino == INodeNo::ROOT {
            return;
        }
        if let Some((name, refs)) = self.paths.get_mut(&ino) {
            *refs = refs.saturating_sub(n);
            if *refs == 0 && !self.open.contains_key(name) {
                self.ids.remove(name);
                self.paths.remove(&ino);
            }
        }
    }
    fn attr(&self, ino: INodeNo, name: &str) -> io::Result<FileAttr> {
        let staged = self.open.get(name).and_then(|h| h.stage.as_ref());
        let meta = match staged {
            Some(file) => file.as_file().metadata()?,
            None => fs::symlink_metadata(self.root.join(name))?,
        };
        let dir = meta.is_dir();
        if !dir && !meta.is_file() {
            return Err(err(libc::EIO));
        }
        let size = if dir {
            0
        } else if staged.is_some() {
            meta.len()
        } else {
            record(&self.pool, name)?.size
        };
        Ok(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: meta.accessed()?,
            mtime: meta.modified()?,
            ctime: meta.modified()?,
            crtime: SystemTime::UNIX_EPOCH,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o700 } else { 0o600 },
            nlink: if dir { 2 } else { 1 },
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }
    fn link(&mut self, id: u64) -> io::Result<&mut Link> {
        self.links
            .iter_mut()
            .find(|s| s.node.id == id)
            .ok_or_else(|| err(libc::EHOSTDOWN))
    }
    fn guard(&self, name: &str) -> io::Result<()> {
        if migration::journal(Path::new(&self.pool))?
            .is_some_and(|(p, _, _)| Path::new(&p).starts_with(name))
        {
            return Err(err(libc::EBUSY));
        }
        Ok(())
    }
    fn vacant(&self, name: &str) -> io::Result<()> {
        self.guard(name)?;
        if self.root.join(name).try_exists()?
            || self.open.contains_key(name)
            || Path::new(&self.pool)
                .join("pending")
                .join(name)
                .try_exists()?
        {
            return Err(err(libc::EEXIST));
        }
        Ok(())
    }
    fn open(&mut self, name: &str, create: bool, truncate: bool) -> io::Result<()> {
        if create {
            self.vacant(name)?;
        }
        if !self.open.contains_key(name) {
            let mut active = self.active.lock().unwrap();
            let base = if create {
                None
            } else {
                let r = record(&self.pool, name)?;
                if !self.links.iter().any(|s| s.node.id == r.id) {
                    self.links
                        .push(r.session(&self.pool).map_err(|_| err(libc::EHOSTDOWN))?);
                }
                touch(&self.pool, name);
                Some(r)
            };
            self.open.insert(
                name.into(),
                Open {
                    count: 0,
                    base,
                    stage: None,
                    delta: None,
                    dirty: false,
                    uncertain: false,
                },
            );
            active.insert(name.into());
        }
        self.open.get_mut(name).unwrap().count += 1;
        if (create || truncate)
            && let Err(e) = self.resize(name, 0)
        {
            self.close(name);
            return Err(e);
        }
        Ok(())
    }
    // Stage only mutations. A read-only open never downloads a whole file.
    fn stage(&mut self, name: &str, blank: bool) -> io::Result<&File> {
        if self.open.get(name).is_some_and(|h| h.uncertain) {
            return Err(err(libc::EIO));
        }
        let h = self.open.get(name).ok_or_else(|| err(libc::EBADF))?;
        if h.stage.is_none() {
            self.guard(name)?;
            let mut tmp = tempfile::Builder::new()
                .prefix(".edit-")
                .tempfile_in(&self.pool)?;
            let mut delta = None;
            if blank && let Some(r) = &h.base {
                require_online(&mut self.links, r)?;
            }
            if !blank && let Some(r) = h.base.clone() {
                let session = self.link(r.id)?;
                if r.size >= MIB && session.patch_supported {
                    tmp.as_file().set_len(r.size)?;
                    delta = Some(Delta {
                        keep: r.size,
                        ranges: Vec::new(),
                    });
                } else {
                    session.fetch(&r.key, r.size, &r.hash, tmp.as_file_mut(), false)?;
                }
            }
            let h = self.open.get_mut(name).unwrap();
            h.stage = Some(tmp);
            h.delta = delta;
        }
        Ok(self.open[name].stage.as_ref().unwrap().as_file())
    }
    fn resize(&mut self, name: &str, size: u64) -> io::Result<()> {
        self.stage(name, size == 0)?.set_len(size)?;
        let h = self.open.get_mut(name).unwrap();
        if let Some(delta) = &mut h.delta {
            delta.resize(size);
            if delta.keep == 0 {
                h.delta = None;
            }
        }
        h.dirty = true;
        Ok(())
    }
    fn read(&mut self, name: &str, offset: u64, n: u32) -> io::Result<Vec<u8>> {
        let h = self.open.get(name).ok_or_else(|| err(libc::EBADF))?;
        let len = if let Some(tmp) = &h.stage {
            tmp.as_file().metadata()?.len()
        } else {
            h.base.as_ref().unwrap().size
        };
        let mut buf = vec![0; len.saturating_sub(offset).min(n.into()) as usize];
        if buf.is_empty() {
            return Ok(buf);
        }
        if let Some(delta) = &h.delta {
            let r = h.base.as_ref().unwrap();
            let end = offset + buf.len() as u64;
            let first = delta.ranges.partition_point(|r| r.end <= offset);
            let source = self
                .links
                .iter_mut()
                .find(|s| s.node.id == r.id)
                .ok_or_else(|| err(libc::EHOSTDOWN))?;
            // Coalesce gaps into a single base read for scattered updates.
            // Skip it entirely if the requested base bytes are all staged.
            let old_end = end.min(delta.keep);
            let covered = delta
                .ranges
                .get(first)
                .is_some_and(|r| r.start <= offset && r.end >= old_end);
            if offset < old_end && !covered {
                self.ahead.read(
                    r,
                    offset,
                    &mut buf[..(old_end - offset) as usize],
                    delta.keep,
                    source,
                )?;
            }
            let stage = h.stage.as_ref().unwrap().as_file();
            for span in delta.ranges[first..]
                .iter()
                .take_while(|span| span.start < end)
            {
                let a = span.start.max(offset);
                let b = span.end.min(end);
                stage.read_exact_at(&mut buf[(a - offset) as usize..(b - offset) as usize], a)?;
            }
        } else if let Some(tmp) = &h.stage {
            tmp.as_file().read_exact_at(&mut buf, offset)?;
        } else {
            let r = h.base.as_ref().unwrap();
            let link = self
                .links
                .iter_mut()
                .find(|s| s.node.id == r.id)
                .ok_or_else(|| err(libc::EHOSTDOWN))?;
            self.ahead.read(r, offset, &mut buf, r.size, link)?;
        }
        Ok(buf)
    }
    // Bound extent metadata even for a long sequence of scattered writes.
    // Build a verified full version before abandoning the sparse overlay.
    fn materialize(&mut self, name: &str) -> io::Result<()> {
        let mut full = tempfile::Builder::new()
            .prefix(".edit-")
            .tempfile_in(&self.pool)?;
        let r = self.open[name].base.clone().unwrap();
        self.link(r.id)?
            .fetch(&r.key, r.size, &r.hash, full.as_file_mut(), false)?;
        let h = self.open.get_mut(name).unwrap();
        let delta = h.delta.as_ref().unwrap();
        let stage = h.stage.as_ref().unwrap().as_file();
        full.as_file().set_len(delta.keep)?;
        full.as_file().set_len(stage.metadata()?.len())?;
        let mut buf = vec![0; BLOCK];
        for span in &delta.ranges {
            let mut pos = span.start;
            while pos < span.end {
                let n = (span.end - pos).min(BLOCK as u64) as usize;
                stage.read_exact_at(&mut buf[..n], pos)?;
                full.as_file().write_all_at(&buf[..n], pos)?;
                pos += n as u64;
            }
        }
        h.stage = Some(full);
        h.delta = None;
        Ok(())
    }
    fn write(&mut self, name: &str, offset: u64, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| err(libc::EFBIG))?;
        if self
            .open
            .get(name)
            .and_then(|h| h.delta.as_ref())
            .is_some_and(|d| d.ranges.len() >= MAX_EXTENTS)
        {
            self.materialize(name)?;
        }
        self.stage(name, false)?.write_all_at(data, offset)?;
        let h = self.open.get_mut(name).unwrap();
        if let Some(delta) = &mut h.delta {
            delta.insert(offset..end);
        }
        h.dirty = true;
        Ok(())
    }
    fn retire(&mut self, r: &Record) {
        if let Err(e) = self
            .link(r.id)
            .and_then(|s| s.checked(&r.key, &r.hash, true))
        {
            eprintln!("retained old version {} on {}: {e}", r.key, r.id);
        }
    }
    // Repeated slow partial HDD updates are a signal that a cold file
    // is in use again. Only consider moving it if a full SSD upload
    // fits the configured limits and beats the observed patch time.
    fn note_edit(&mut self, old: &Record, next: &Record, elapsed: Duration) {
        let candidates: Vec<_> = self
            .links
            .iter()
            .filter(|s| s.indexed && s.node.medium == Medium::Ssd)
            .map(|s| s.node_for(s.write_kind(next.size)))
            .filter(|n| n.daily_left >= next.size)
            .collect();
        let request = Placement {
            bytes: next.size,
            hint: Hint::Latency,
            sync: true,
        };
        if Policy::default()
            .choose(&candidates, 0, self.opts.ingress, request)
            .is_none_or(|ssd| ssd.eta_us >= elapsed.as_micros())
        {
            self.last_edit = None;
            return;
        }
        let repeated = self
            .last_edit
            .as_ref()
            .is_some_and(|(r, when, _)| r == old && when.elapsed() < Duration::from_secs(300));
        self.last_edit = Some((next.clone(), Instant::now(), repeated));
    }
    fn commit(&mut self, name: &str) -> io::Result<()> {
        let h = self.open.get(name).ok_or_else(|| err(libc::EBADF))?;
        if h.uncertain {
            return Err(err(libc::EIO));
        }
        if !h.dirty {
            return Ok(());
        }
        let stage = h.stage.as_ref().unwrap();
        let file = stage.reopen()?;
        let stage_name = stage.path().file_name().and_then(OsStr::to_str);
        let size = file.metadata()?.len();
        let old = h.base.clone();
        let path = self.root.join(name);
        let key = migration::key()?;
        let mut slow_patch = None;
        let (id, hash) = if let Some(r) = &old {
            check(record(&self.pool, name)? == *r, "stale edit")?;
            let dst = self
                .links
                .iter_mut()
                .find(|s| s.node.id == r.id)
                .ok_or_else(|| err(libc::EHOSTDOWN))?;
            dst.commit_started = false;
            let result = if let Some(delta) = &h.delta {
                let started = Instant::now();
                let result = dst.patch(r, &key, &file, delta.keep, &delta.ranges, self.opts.cow);
                if dst.node.medium == Medium::Hdd
                    && size >= MIB
                    && size <= self.opts.promote
                    && delta.keep == size
                    && r.size == size
                    && delta.ranges.iter().map(|x| x.end - x.start).sum::<u64>() <= BLOCK as u64
                {
                    slow_patch = Some(started.elapsed());
                }
                result
            } else {
                dst.upload(&key, size, file, dst.write_kind(size), stage_name, |_| {
                    Ok(())
                })
                .and_then(|(hash, ..)| {
                    dst.checked(&key, &hash, false)?;
                    Ok(hash)
                })
            };
            if dst.commit_started && result.is_err() {
                // A kernel flush after a lost ACK must not publish another key.
                self.open.get_mut(name).unwrap().uncertain = true;
                eprintln!("unconfirmed edit {name} on {} key {key}", r.id);
            }
            (r.id, result?)
        } else {
            check(!path.try_exists()?, "new file conflict")?;
            // Retry only a new file whose worker could never have received
            // COMMIT. Existing files and ambiguous commits stay pinned.
            loop {
                let dst = migration::pick(&mut self.links, size, self.opts.ingress)?;
                let id = dst.node.id;
                let mut committing = false;
                let result = dst.upload(
                    &key,
                    size,
                    stage.reopen()?,
                    dst.write_kind(size),
                    stage_name,
                    |_| {
                        committing = true;
                        Ok(())
                    },
                );
                match result {
                    Ok((hash, ..)) => break (id, hash),
                    Err(e) => {
                        eprintln!("suspending failed volume {id}: {e}");
                        self.links.retain(|s| s.node.id != id);
                        if committing || self.links.is_empty() {
                            self.open.get_mut(name).unwrap().uncertain = committing;
                            return Err(e);
                        }
                    }
                }
            }
        };
        let next = Record {
            id,
            key,
            hash,
            size,
        };
        // The volume has committed. Never repeat this upload if publishing
        // the local receipt fails and the kernel sends another flush.
        self.open.get_mut(name).unwrap().uncertain = true;
        let m = file_times(self.open[name].stage.as_ref().unwrap().as_file())?;
        replace(Path::new(&self.pool), &path, &next.encode(), Some(m))?;
        if let (Some(base), Some(elapsed)) = (&old, slow_patch) {
            self.note_edit(base, &next, elapsed);
        }
        let h = self.open.get_mut(name).unwrap();
        if h.delta.is_some() || size >= MIB {
            h.stage = None;
            h.delta = None;
        }
        self.ahead.forget(h.base.as_ref());
        h.base = Some(next);
        h.uncertain = false;
        h.dirty = false;
        self.mirror.checkpoint(crate::catalog::Change::Path(name))?;
        if let Some(r) = old {
            self.retire(&r);
        }
        Ok(())
    }
    fn close(&mut self, name: &str) {
        let Some(h) = self.open.get_mut(name) else {
            return;
        };
        h.count -= 1;
        if h.count != 0 {
            return;
        }
        let h = self.open.remove(name).unwrap();
        self.ahead.forget(h.base.as_ref());
        if h.dirty
            && let Some(file) = h.stage
        {
            let path = file.into_temp_path().keep();
            eprintln!("uncommitted local edit {name}: {path:?}");
            if let (Ok(path), Some(delta), Some(r)) = (path, h.delta, h.base.as_ref()) {
                use std::io::Write;
                let save = || -> io::Result<()> {
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut out = File::options()
                        .mode(0o600)
                        .create_new(true)
                        .write(true)
                        .open(path.with_extension("ranges"))?;
                    writeln!(out, "{name}\n{}\n{}", r.encode(), delta.keep)?;
                    for span in delta.ranges {
                        writeln!(out, "{} {}", span.start, span.end)?;
                    }
                    out.sync_all()
                };
                if let Err(e) = save() {
                    eprintln!("failed to save edit ranges: {e}");
                }
            }
        }
        self.active.lock().unwrap().remove(name);
        if !h.dirty
            && let Some((r, _, true)) = &self.last_edit
            && Some(r) == h.base.as_ref()
        {
            let _ = self.promote.try_send((name.into(), r.clone()));
            self.last_edit = None;
        }
        if let Some(&ino) = self.ids.get(name) {
            self.forget(ino, 0);
        }
    }
    fn remove(&mut self, name: &str, dir: bool) -> io::Result<()> {
        let active = self.active.lock().unwrap();
        self.guard(name)?;
        if active.iter().any(|p| Path::new(p).starts_with(name)) {
            return Err(err(libc::EBUSY));
        }
        let path = self.root.join(name);
        let stale = if dir {
            fs::remove_dir(&path)?;
            None
        } else {
            let old = record(&self.pool, name)?;
            require_online(&mut self.links, &old)?;
            fs::remove_file(&path)?;
            Some(old)
        };
        sync_parent(&path)?;
        if let Some(ino) = self.ids.remove(name) {
            self.paths.remove(&ino);
        }
        self.mirror.checkpoint(crate::catalog::Change::Path(name))?;
        drop(active);
        if let Some(r) = stale {
            self.retire(&r)
        }
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str, flags: RenameFlags) -> io::Result<()> {
        if from == to {
            return Ok(());
        }
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return Err(err(libc::ENOTSUP));
        }
        let active = self.active.lock().unwrap();
        self.guard(from)?;
        self.guard(to)?;
        if active
            .iter()
            .any(|p| Path::new(p).starts_with(from) || Path::new(p).starts_with(to))
        {
            return Err(err(libc::EBUSY));
        }
        let src = self.root.join(from);
        let dst = self.root.join(to);
        if Path::new(&self.pool)
            .join("pending")
            .join(to)
            .try_exists()?
            || dst.try_exists()? && flags.contains(RenameFlags::RENAME_NOREPLACE)
        {
            return Err(err(libc::EEXIST));
        }
        let prior = if dst.is_file() {
            let old = record(&self.pool, to)?;
            require_online(&mut self.links, &old)?;
            Some(old)
        } else {
            None
        };
        // Legacy receipts derive their physical key from the old basename.
        if src.is_file() {
            let r = record(&self.pool, from)?;
            require_online(&mut self.links, &r)?;
            if r.key == from {
                let m = src.metadata()?;
                replace(
                    Path::new(&self.pool),
                    &src,
                    &r.encode(),
                    Some(
                        fs::FileTimes::new()
                            .set_modified(m.modified()?)
                            .set_accessed(m.accessed()?),
                    ),
                )?;
            }
        }
        fs::rename(&src, &dst)?;
        if let Some(ino) = self.ids.remove(to) {
            self.paths.remove(&ino);
        }
        for (ino, (path, _)) in &mut self.paths {
            if path == from || path.strip_prefix(from).is_some_and(|p| p.starts_with('/')) {
                self.ids.remove(path);
                path.replace_range(..from.len(), to);
                self.ids.insert(path.clone(), *ino);
            }
        }
        sync_parent(&dst)?;
        sync_parent(&src)?;
        self.mirror
            .checkpoint(crate::catalog::Change::Rename(from, to))?;
        drop(active);
        if let Some(r) = prior {
            self.retire(&r)
        }
        Ok(())
    }
}

fn require_online(links: &mut [Link], r: &Record) -> io::Result<()> {
    let link = links
        .iter_mut()
        .find(|s| s.node.id == r.id)
        .ok_or_else(|| err(libc::EHOSTDOWN))?;
    link.refresh().map_err(|_| err(libc::EHOSTDOWN))?;
    if !link.node.writable {
        return Err(err(libc::EROFS));
    }
    // A failed device can still report free space from the kernel cache.
    // Verify the physical key before dropping its only directory entry.
    link.checked(&r.key, &r.hash, false)
        .map_err(|_| err(libc::EIO))
}

fn done(reply: ReplyEmpty, r: io::Result<()>) {
    match r {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(e.into()),
    }
}

impl Mount {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
    fn sync(&self, ino: INodeNo) -> io::Result<()> {
        let mut s = self.state();
        let name = s.path(ino)?;
        s.commit(&name)
    }
}

impl Filesystem for Mount {
    fn init(&mut self, _: &Request, cfg: &mut KernelConfig) -> io::Result<()> {
        let _ = cfg.set_max_write(BLOCK as u32);
        let _ = cfg.add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC);
        Ok(())
    }
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let mut s = self.state();
        match s.child(parent, name).and_then(|p| s.lookup(p)) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e.into()),
        }
    }
    fn forget(&self, _: &Request, ino: INodeNo, n: u64) {
        self.state().forget(ino, n)
    }
    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let s = self.state();
        match s.path(ino).and_then(|p| s.attr(ino, &p)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e.into()),
        }
    }
    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        c: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let mut s = self.state();
        let result = (|| {
            let name = s.path(ino)?;
            if c.uid.is_some() || c.gid.is_some() || c.mode.is_some() {
                return Err(err(libc::ENOTSUP));
            }
            if let Some(size) = c.size {
                let temp = !s.open.contains_key(&name);
                if temp {
                    s.open(&name, false, false)?;
                }
                let res = s.resize(&name, size);
                if temp {
                    let res = res.and_then(|_| s.commit(&name));
                    s.close(&name);
                    res?;
                } else {
                    res?;
                }
            }
            if c.atime.is_some() || c.mtime.is_some() {
                let time = |t| match t {
                    TimeOrNow::SpecificTime(v) => v,
                    TimeOrNow::Now => SystemTime::now(),
                };
                let mut t = fs::FileTimes::new();
                if let Some(a) = c.atime {
                    t = t.set_accessed(time(a));
                }
                if let Some(m) = c.mtime {
                    t = t.set_modified(time(m));
                }
                if let Some(tmp) = s.open.get(&name).and_then(|h| h.stage.as_ref()) {
                    tmp.as_file().set_times(t)?;
                } else {
                    File::open(s.root.join(&name))?.set_times(t)?;
                }
            }
            s.attr(ino, &name)
        })();
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e.into()),
        }
    }
    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let s = self.state();
        let r = (|| -> io::Result<()> {
            let dir = s.path(ino)?;
            let parent = Path::new(&dir)
                .parent()
                .and_then(|p| s.ids.get(p.to_str()?))
                .copied()
                .unwrap_or(INodeNo::ROOT);
            let mut pos = 0;
            let mut add = |id, kind, name: &str| {
                pos += 1;
                pos > offset && reply.add(id, pos, kind, name)
            };
            if add(ino, FileType::Directory, ".") || add(parent, FileType::Directory, "..") {
                return Ok(());
            }
            for e in fs::read_dir(s.root.join(&dir))? {
                let e = e?;
                let name = s.child(ino, &e.file_name())?;
                let kind = if e.file_type()?.is_dir() {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                };
                let id = s.ids.get(&name).copied().unwrap_or(INodeNo(0));
                if add(id, kind, e.file_name().to_str().unwrap()) {
                    return Ok(());
                }
            }
            for (p, h) in &s.open {
                let (parent, leaf) = p.rsplit_once('/').unwrap_or(("", p));
                if h.base.is_none() && parent == dir && add(s.ids[p], FileType::RegularFile, leaf) {
                    break;
                }
            }
            Ok(())
        })();
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e.into()),
        }
    }
    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let mut s = self.state();
        let result = (|| {
            let p = s.child(parent, name)?;
            s.vacant(&p)?;
            let path = s.root.join(&p);
            let active = s.active.lock().unwrap();
            fs::create_dir(&path)?;
            sync_parent(&path)?;
            s.mirror.checkpoint(crate::catalog::Change::Path(&p))?;
            drop(active);
            s.lookup(p)
        })();
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e.into()),
        }
    }
    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let mut s = self.state();
        done(
            reply,
            s.child(parent, name).and_then(|n| s.remove(&n, true)),
        )
    }
    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let mut s = self.state();
        done(
            reply,
            s.child(parent, name).and_then(|n| s.remove(&n, false)),
        )
    }
    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let mut s = self.state();
        done(
            reply,
            (|| {
                let from = s.child(parent, name)?;
                let to = s.child(newparent, newname)?;
                s.rename(&from, &to, flags)
            })(),
        )
    }
    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let mut s = self.state();
        let res = (|| {
            let n = s.child(parent, name)?;
            s.open(&n, true, true)?;
            s.lookup(n)
        })();
        match res {
            Ok(a) => reply.created(&TTL, &a, Generation(0), FileHandle(a.ino.0), DIRECT),
            Err(e) => reply.error(e.into()),
        }
    }
    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let mut s = self.state();
        match s
            .path(ino)
            .and_then(|p| s.open(&p, false, flags.0 & libc::O_TRUNC != 0))
        {
            Ok(()) => reply.opened(FileHandle(ino.0), DIRECT),
            Err(e) => reply.error(e.into()),
        }
    }
    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        off: u64,
        n: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let mut s = self.state();
        match s.path(ino).and_then(|p| s.read(&p, off, n)) {
            Ok(b) => reply.data(&b),
            Err(e) => reply.error(e.into()),
        }
    }
    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        off: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let mut s = self.state();
        match s.path(ino).and_then(|p| s.write(&p, off, data)) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e.into()),
        }
    }
    fn flush(&self, _: &Request, ino: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        done(reply, self.sync(ino))
    }
    fn fsync(&self, _: &Request, ino: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        done(reply, self.sync(ino))
    }
    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let mut s = self.state();
        done(reply, s.path(ino).map(|n| s.close(&n)))
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let mut s = self.state();
        for link in &mut s.links {
            if link.refreshed.elapsed().as_secs() >= 10 && link.refresh().is_err() {
                link.node.writable = false;
            }
        }
        let total = s.links.iter().map(|l| l.capacity / 4096).sum();
        let free = s
            .links
            .iter()
            .filter(|l| l.node.writable)
            .map(|l| l.node.available_bytes.min(l.node.write_budget_bytes) / 4096)
            .sum();
        reply.statfs(total, free, free, 0, 0, 4096, 255, 4096)
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;

    fn record(id: u64) -> Record {
        Record {
            id,
            size: 4 * MIB,
            hash: "0".repeat(64),
            key: "take".to_string(),
        }
    }

    #[test]
    fn a_range_straddling_the_window_reuses_only_its_prefix() {
        let w = Window {
            version: record(1),
            next: 17,
            start: 11,
            bytes: vec![1, 2, 3, 4, 5],
        };
        let mut buf = [0; 4];
        assert_eq!(w.copy_prefix(10, &mut buf), 0);
        assert_eq!(w.copy_prefix(16, &mut buf), 0);
        assert_eq!(w.copy_prefix(u64::MAX, &mut buf), 0);
        assert_eq!(w.copy_prefix(14, &mut buf), 2);
        assert_eq!(buf, [4, 5, 0, 0]);
    }

    #[test]
    fn reads_cannot_consume_a_different_version_or_skip_a_reply() {
        let mut ahead = ReadAhead::default();
        let a = record(1);
        let b = record(2);
        let mut edited = a.clone();
        edited.hash = "1".repeat(64);
        ahead.pending.push_back((a.clone(), 10, 19));
        ahead.pending.push_back((b.clone(), 10, 19));
        assert_eq!(ahead.queued(&edited, 10, 19, 29), None);
        assert_eq!(ahead.pending.len(), 2);
        assert_eq!(ahead.queued(&b, 10, 19, 29), None);
        assert!(ahead.pending.is_empty());
        for (pos, need, end) in [(11, 7, 30), (10, 20, 31), (10, 7, 28)] {
            ahead.pending.push_back((a.clone(), 10, 19));
            assert_eq!(ahead.queued(&a, pos, need, end), None);
            assert!(ahead.pending.is_empty());
        }
        ahead.pending.push_back((a.clone(), 10, 19));
        assert_eq!(ahead.queued(&a, 10, 7, 29), Some(19));
        assert!(ahead.pending.is_empty());
    }
}
