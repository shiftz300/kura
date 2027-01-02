//! Bounded FUSE dispatch and one background mover in the same process.
mod volume;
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
pub use volume::command as volume;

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
    if let Err(e) = migration::resume(pool, &mirror) {
        let Some((name, a, b)) = migration::journal(Path::new(pool))? else {
            return Err(e);
        };
        let current = record(pool, &name)?;
        check(current == a || current == b, "move journal conflict")?;
        eprintln!("degraded mount: deferring move of {name}: {e}");
    }
    let active = Arc::new(Active::default());
    let (promote, rx) = mpsc::sync_channel(1);
    let state = State::new(pool, mirror.clone(), active.clone(), opts, promote)?;
    let mut config = Config::default();
    // A blocked disk must leave dispatch capacity for the other volumes,
    // including volumes added after mount.
    config.n_threads = Some(DISPATCHERS);
    config.mount_options = vec![
        MountOption::FSName("kura".into()),
        MountOption::DefaultPermissions,
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoExec,
        MountOption::NoAtime,
    ];
    let listener = volume::listen(pool)?;
    let nodes = fs::read_to_string(Path::new(pool).join("nodes"))?;
    let state = Arc::new(Mutex::new(state));
    let weak = Arc::downgrade(&state);
    let session = Session::new(Mount(state, std::sync::Condvar::new()), dir, &config)?;
    std::thread::scope(|scope| {
        scope.spawn(move || volume::run(listener, weak, pool, opts, rx, nodes));
        session.run()
    })
}

struct Mount(Arc<Mutex<State>>, std::sync::Condvar);
/// Bytes below keep come from the immutable base unless overwritten.
/// Bytes beyond keep are holes or local writes in the sparse staging file.
#[derive(Clone)]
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
const DISPATCHERS: usize = 4;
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
    // One optional authenticated stream per cached volume, never one per open file.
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

// One command stream per volume. A range reader never needs the mount
// lock to finish or send its reply. Other commands may lock state then I/O,
// never in reverse order.
struct Volume {
    id: u64,
    space: (u64, u64),
    io: Arc<Mutex<VolumeIo>>,
}

struct VolumeIo {
    link: Link,
    ahead: ReadAhead,
}

impl Volume {
    fn space(link: &Link) -> (u64, u64) {
        if link.draining() {
            return (0, 0);
        }
        let free = if link.node.writable {
            link.node.available_bytes.min(link.node.write_budget_bytes)
        } else {
            0
        };
        (link.capacity / 4096, free / 4096)
    }
    fn new(link: Link) -> Self {
        Self {
            id: link.node.id,
            space: Self::space(&link),
            io: Arc::new(Mutex::new(VolumeIo {
                link,
                ahead: ReadAhead::default(),
            })),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, VolumeIo> {
        self.io.lock().unwrap()
    }
}

struct State {
    pool: String,
    root: PathBuf,
    active: Arc<Active>,
    links: Vec<Volume>,
    opts: Options,
    promote: mpsc::SyncSender<(String, Record)>,
    // One candidate, regardless of the size of the catalog.
    last_edit: Option<(Record, Instant, bool)>,
    next: u64,
    paths: HashMap<INodeNo, (String, u64)>,
    ids: HashMap<String, INodeNo>,
    open: HashMap<String, Open>,
    cached: VecDeque<u64>,
    // Only present while a dispatcher is doing I/O outside state.
    committing: HashMap<INodeNo, u64>,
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
            links: links.into_iter().map(Volume::new).collect(),
            opts,
            promote,
            last_edit: None,
            next: 2,
            paths: HashMap::from([(INodeNo::ROOT, (String::new(), 1))]),
            ids: HashMap::from([(String::new(), INodeNo::ROOT)]),
            open: HashMap::new(),
            cached: VecDeque::new(),
            committing: HashMap::new(),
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
        // One descriptor pins the same receipt for attributes and length.
        // Already open handles have a pinned version or an editable stage.
        let handle = self.open.get(name);
        let (meta, size) = if let Some(file) = handle.and_then(|h| h.stage.as_ref()) {
            let meta = file.as_file().metadata()?;
            let size = meta.len();
            (meta, size)
        } else if let Some(base) = handle.and_then(|h| h.base.as_ref()) {
            let meta = fs::symlink_metadata(self.root.join(name))?;
            check(meta.is_file(), "invalid receipt")?;
            (meta, base.size)
        } else {
            let (file, meta) = crate::pool::open_receipt(&self.root.join(name))?;
            let size = if meta.is_dir() {
                0
            } else {
                crate::pool::parse_receipt(file, &meta, name)?.size
            };
            (meta, size)
        };
        let dir = meta.is_dir();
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
    fn volume(&self, id: u64) -> io::Result<&Volume> {
        self.links
            .iter()
            .find(|v| v.id == id)
            .ok_or_else(|| err(libc::EHOSTDOWN))
    }
    // Limit retained windows and speculative TLS peers independently of
    // volume count. The current reader owns a dispatcher, so at most three
    // other readers can be busy and at least one cache is evictable.
    fn cache(&mut self, id: u64) {
        if self.cached.front() == Some(&id) {
            return;
        }
        if let Some(i) = self.cached.iter().position(|&v| v == id) {
            self.cached.remove(i);
        } else if self.cached.len() == DISPATCHERS {
            let victim = self
                .cached
                .iter()
                .rposition(|&other| {
                    let Ok(v) = self.volume(other) else {
                        return true;
                    };
                    let Ok(mut io) = v.io.try_lock() else {
                        return false;
                    };
                    io.ahead = ReadAhead::default();
                    true
                })
                .expect("one dispatcher is reserving a cache");
            self.cached.remove(victim);
        }
        self.cached.push_front(id);
    }
    fn forget_version(&self, r: Option<&Record>) {
        if let Some(r) = r
            && let Ok(v) = self.volume(r.id)
        {
            v.lock().ahead.forget(Some(r));
        }
    }
    fn destination(&self, size: u64) -> io::Result<Option<u64>> {
        // Never wait on a set of volumes under the namespace lock. A
        // transiently busy volume is not evidence of a full filesystem.
        let mut ready: Vec<_> = self
            .links
            .iter()
            .filter(|v| !self.committing.values().any(|&id| id == v.id))
            .filter_map(|v| v.io.try_lock().ok())
            .collect();
        let selected = migration::pick(
            ready.iter_mut().map(|v| &mut v.link),
            size,
            self.opts.ingress,
        );
        if selected.is_err() && ready.len() < self.links.len() {
            return Ok(None);
        }
        selected.map(Some)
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
                if !self.links.iter().any(|s| s.id == r.id) {
                    self.links.push(Volume::new(
                        r.session(&self.pool).map_err(|_| err(libc::EHOSTDOWN))?,
                    ));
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
                self.require_online(r)?;
            }
            if !blank && let Some(r) = h.base.clone() {
                let session = &mut self.volume(r.id)?.lock().link;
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
    // Bound extent metadata even for a long sequence of scattered writes.
    // Build a verified full version before abandoning the sparse overlay.
    fn materialize(&mut self, name: &str) -> io::Result<()> {
        let mut full = tempfile::Builder::new()
            .prefix(".edit-")
            .tempfile_in(&self.pool)?;
        let r = self.open[name].base.clone().unwrap();
        self.volume(r.id)?
            .lock()
            .link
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
            .volume(r.id)
            .and_then(|v| v.lock().link.checked(&r.key, &r.hash, true))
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
            .filter_map(|v| {
                let io = v.io.try_lock().ok()?;
                let s = &io.link;
                (s.indexed && s.node.medium == Medium::Ssd)
                    .then(|| s.node_for(s.write_kind(next.size)))
            })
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
    fn publish(
        &mut self,
        name: &str,
        next: Record,
        slow_patch: Option<Duration>,
    ) -> io::Result<()> {
        let path = self.root.join(name);
        let old = self.open[name].base.clone();
        let size = next.size;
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
        h.base = Some(next);
        h.uncertain = false;
        h.dirty = false;
        self.forget_version(old.as_ref());
        self.mirror.checkpoint(crate::catalog::Change::Path(name))?;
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
        self.forget_version(h.base.as_ref());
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
            self.require_online(&old)?;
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
            self.require_online(&old)?;
            Some(old)
        } else {
            None
        };
        // Legacy receipts derive their physical key from the old basename.
        if src.is_file() {
            let r = record(&self.pool, from)?;
            self.require_online(&r)?;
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

impl State {
    fn require_online(&self, r: &Record) -> io::Result<()> {
        let link = &mut self.volume(r.id)?.lock().link;
        link.refresh().map_err(|_| err(libc::EHOSTDOWN))?;
        if !link.node.writable {
            return Err(err(libc::EROFS));
        }
        // A failed device can still report free space from the kernel cache.
        // Verify the physical key before dropping its only directory entry.
        link.checked(&r.key, &r.hash, false)
            .map_err(|_| err(libc::EIO))
    }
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
    fn range(&self, ino: INodeNo, offset: u64, n: u32) -> io::Result<Vec<u8>> {
        loop {
            let mut s = self.file(ino);
            let name = s.path(ino)?;
            let h = s.open.get(&name).ok_or_else(|| err(libc::EBADF))?;
            let len = match &h.stage {
                Some(tmp) => tmp.as_file().metadata()?.len(),
                None => h.base.as_ref().unwrap().size,
            };
            let size = len.saturating_sub(offset).min(n.into()) as usize;
            if size == 0 {
                return Ok(Vec::new());
            }
            let end = offset + size as u64;
            let mut overlay = Vec::new();
            let limit = if let Some(tmp) = &h.stage {
                let stage = tmp.as_file();
                let Some(delta) = &h.delta else {
                    let mut buf = vec![0; size];
                    stage.read_exact_at(&mut buf, offset)?;
                    return Ok(buf);
                };
                // Snapshot only the overlapping local changes. A concurrent
                // write can modify the stage as soon as we release state.
                let first = delta.ranges.partition_point(|r| r.end <= offset);
                let old_end = end.min(delta.keep);
                let covered = delta
                    .ranges
                    .get(first)
                    .is_some_and(|r| r.start <= offset && r.end >= old_end);
                if offset >= old_end || covered {
                    let mut buf = vec![0; size];
                    stage.read_exact_at(&mut buf, offset)?;
                    return Ok(buf);
                }
                for span in delta.ranges[first..].iter().take_while(|r| r.start < end) {
                    let a = span.start.max(offset);
                    let b = span.end.min(end);
                    let mut bytes = vec![0; (b - a) as usize];
                    stage.read_exact_at(&mut bytes, a)?;
                    overlay.push(((a - offset) as usize, bytes));
                }
                delta.keep
            } else {
                len
            };
            let r = h.base.as_ref().unwrap();
            let volume = s.volume(r.id)?.io.clone();
            let Ok(mut io) = volume.try_lock() else {
                // Never queue behind a range request while holding state.
                // A concurrent commit or rejoin may change the version or
                // session while waiting. Resolve both again after waking.
                drop(s);
                drop(volume.lock().unwrap());
                continue;
            };
            let r = r.clone();
            s.cache(r.id);
            drop(s);
            let mut buf = vec![0; size];
            let VolumeIo { link, ahead } = &mut *io;
            let result = ahead.read(
                &r,
                offset,
                &mut buf[..(end.min(limit) - offset) as usize],
                limit,
                link,
            );
            drop(io);
            self.1.notify_all();
            result?;
            for (at, bytes) in overlay {
                buf[at..at + bytes.len()].copy_from_slice(&bytes);
            }
            return Ok(buf);
        }
    }

    fn file(&self, ino: INodeNo) -> std::sync::MutexGuard<'_, State> {
        self.1
            .wait_while(self.state(), |s| s.committing.contains_key(&ino))
            .unwrap()
    }

    fn sync(&self, ino: INodeNo) -> io::Result<()> {
        let mut s = self.file(ino);
        let name = s.path(ino)?;
        loop {
            let h = s.open.get(&name).ok_or_else(|| err(libc::EBADF))?;
            check(!h.uncertain, "unconfirmed commit")?;
            if !h.dirty {
                return Ok(());
            }
            let stage = h.stage.as_ref().unwrap();
            let size = stage.as_file().metadata()?.len();
            let id = if let Some(old) = &h.base {
                check(record(&s.pool, &name)? == *old, "stale edit")?;
                old.id
            } else {
                check(!s.root.join(&name).try_exists()?, "new file conflict")?;
                let Some(id) = s.destination(size)? else {
                    // A read can finish between probing and sleeping. Bound
                    // that missed wakeup without holding any session lock.
                    let (guard, _) = self.1.wait_timeout(s, Duration::from_millis(5)).unwrap();
                    s = self
                        .1
                        .wait_while(guard, |s| s.committing.contains_key(&ino))
                        .unwrap();
                    continue;
                };
                id
            };
            if s.committing.values().any(|&v| v == id) {
                s = self
                    .1
                    .wait_while(s, |s| {
                        s.committing.contains_key(&ino) || s.committing.values().any(|&v| v == id)
                    })
                    .unwrap();
                continue;
            }
            let key = migration::key()?;
            let file = stage.reopen()?;
            let local = stage
                .path()
                .file_name()
                .and_then(OsStr::to_str)
                .map(str::to_owned);
            let old = h.base.clone();
            let delta = h.delta.clone();
            let opts = s.opts;
            let volume = s.volume(id)?.io.clone();

            // Freeze this inode's stage until the receipt has been published.
            // The volume lock must be released BEFORE reacquiring state.
            s.committing.insert(ino, id);
            drop(s);
            let mut io = volume.lock().unwrap();
            let dst = &mut io.link;
            dst.commit_started = false;
            let mut slow_patch = None;
            let result = if let (Some(r), Some(delta)) = (&old, delta) {
                let started = Instant::now();
                let result = dst.patch(r, &key, &file, delta.keep, &delta.ranges, opts.cow);
                if dst.node.medium == Medium::Hdd
                    && size >= MIB
                    && size <= opts.promote
                    && delta.keep == size
                    && r.size == size
                    && delta.ranges.iter().map(|x| x.end - x.start).sum::<u64>() <= BLOCK as u64
                {
                    slow_patch = Some(started.elapsed());
                }
                result
            } else {
                dst.upload(
                    &key,
                    size,
                    file,
                    dst.write_kind(size),
                    local.as_deref(),
                    |_| Ok(()),
                )
                .and_then(|(hash, ..)| {
                    if old.is_some() {
                        dst.checked(&key, &hash, false)?;
                    }
                    Ok(hash)
                })
            };
            let started = dst.commit_started;
            drop(io);
            s = self.state();
            s.committing.remove(&ino);
            self.1.notify_all();
            let hash = match result {
                Ok(hash) => hash,
                Err(e) => {
                    if started {
                        s.open.get_mut(&name).unwrap().uncertain = true;
                        eprintln!("unconfirmed commit {name} on {id} key {key}");
                    }
                    // Only a brand new file before COMMIT may be rerouted.
                    if old.is_none() {
                        eprintln!("suspending failed volume {id}: {e}");
                        s.links.retain(|v| v.id != id);
                        s.cached.retain(|v| *v != id);
                        if !started && !s.links.is_empty() {
                            continue;
                        }
                    }
                    return Err(e);
                }
            };
            s.publish(
                &name,
                Record {
                    id,
                    key,
                    hash,
                    size,
                },
                slow_patch,
            )?;
            drop(s);
            // Only retire after the local and protected receipts are durable.
            // Neither the namespace nor another volume needs to wait for it.
            if let Some(r) = old
                && let Err(e) = volume.lock().unwrap().link.checked(&r.key, &r.hash, true)
            {
                eprintln!("retained old version {} on {}: {e}", r.key, r.id);
            }
            return Ok(());
        }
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
        let mut s = self.file(ino);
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
                    drop(s);
                    let res = res.and_then(|_| self.sync(ino));
                    s = self.file(ino);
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
        let mut s = self.file(ino);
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
        match self.range(ino, off, n) {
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
        let mut s = self.file(ino);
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
        let mut s = self.file(ino);
        done(reply, s.path(ino).map(|n| s.close(&n)))
    }
    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let mut s = self.state();
        let mut total = 0;
        let mut free = 0;
        for v in &mut s.links {
            if let Ok(mut io) = v.io.try_lock() {
                let link = &mut io.link;
                if link.refreshed.elapsed().as_secs() >= 10 && link.refresh().is_err() {
                    link.node.writable = false;
                }
                v.space = Volume::space(link);
            }
            total += v.space.0;
            free += v.space.1;
        }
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
