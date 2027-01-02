//! Explicit single-writer disaster recovery. Only receipts and names leave
//! the coordinator. Never execute a node configuration supplied by a volume.
use crate::{
    migration,
    pool::{self, Record},
    session::{self, Session},
    wire::*,
};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const COPY: &str = ".kura-catalog";
const STATE: &str = ".catalog-state";
const MAX: u64 = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    pool: u64,
    seq: u64,
}

impl Stamp {
    fn parse(s: &str) -> io::Result<Self> {
        let (pool, seq) = s
            .split_once(' ')
            .ok_or_else(|| io::Error::other("invalid catalog stamp"))?;
        Ok(Self {
            pool: number(pool)?,
            seq: number(seq)?,
        })
    }
    fn text(self) -> String {
        format!("{} {}", self.pool, self.seq)
    }
}

fn open_copy() -> io::Result<File> {
    let f = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(COPY)?;
    check(f.metadata()?.is_file(), "invalid catalog file")?;
    Ok(f)
}

fn hasher(stamp: Stamp) -> blake3::Hasher {
    let mut hash = blake3::Hasher::new();
    hash.update(stamp.text().as_bytes());
    hash.update(b"\n");
    hash
}

fn digest(stamp: Stamp, data: &[u8]) -> String {
    hasher(stamp).update(data).finalize().to_hex().to_string()
}

fn header(line: &str) -> io::Result<(Stamp, u64, &str)> {
    let mut fields = line.rsplitn(3, ' ');
    let hash = fields.next().unwrap_or("");
    let size = number(fields.next().unwrap_or(""))?;
    let stamp = Stamp::parse(fields.next().unwrap_or(""))?;
    check(
        size <= MAX_FILE && hash.len() == 64,
        "invalid catalog header",
    )?;
    Ok((stamp, size, hash))
}

fn read_body(r: &mut impl Read, h: &str) -> io::Result<(Stamp, Vec<u8>)> {
    let (stamp, size, hash) = header(h)?;
    let mut data = Vec::new();
    r.take(size).read_to_end(&mut data)?;
    check(
        data.len() as u64 == size && digest(stamp, &data) == hash,
        "catalog checksum mismatch",
    )?;
    Ok((stamp, data))
}

const MAX_LOG: usize = 4 << 20;
const MAX_FRAMES: usize = 1024;
// Space, 64 hexadecimal digits of the header digest, newline.
const FRAME_SUFFIX: usize = 66;
const MAX_FILE: u64 = MAX + MAX_LOG as u64 + 512;

struct History<'a> {
    stamp: Stamp,
    base: &'a [u8],
    changes: Vec<&'a [u8]>,
    valid: usize,
}

// The original snapshot is a valid zero-entry journal. A short final
// write has no commit. Never skip a complete corrupt frame or a gap.
fn history(data: &[u8]) -> io::Result<History<'_>> {
    let mut rest = data;
    let h = line(&mut rest)?;
    let (stamp, size, hash) = header(&h)?;
    check(
        size <= MAX && rest.len() >= size as usize,
        "short or oversized catalog snapshot",
    )?;
    let (base, tail) = rest.split_at(size as usize);
    check(digest(stamp, base) == hash, "catalog checksum mismatch")?;
    frames(stamp, base, tail, data.len())
}

fn frames<'a>(
    mut stamp: Stamp,
    base: &'a [u8],
    tail: &'a [u8],
    total: usize,
) -> io::Result<History<'a>> {
    check(tail.len() <= MAX_LOG, "oversized catalog journal")?;
    let mut rest = tail;
    let mut changes = Vec::new();
    while !rest.is_empty() {
        let mut next = rest;
        if !rest[..rest.len().min(512)].contains(&b'\n') {
            check(
                rest.len() < 512 && (b"APPEND ".starts_with(rest) || rest.starts_with(b"APPEND ")),
                "invalid journal tail",
            )?;
            break;
        }
        // Protect the length separately. A flipped size in a complete
        // header must not make later committed entries look truncated.
        let h = line(&mut next)?;
        let (h, checksum) = h
            .rsplit_once(' ')
            .ok_or_else(|| io::Error::other("missing journal header checksum"))?;
        check(
            blake3::hash(h.as_bytes()).to_hex().as_str() == checksum,
            "journal header checksum mismatch",
        )?;
        let (s, size, hash) = header(
            h.strip_prefix("APPEND ")
                .ok_or_else(|| io::Error::other("bad journal frame"))?,
        )?;
        check(
            s.pool == stamp.pool && stamp.seq.checked_add(1) == Some(s.seq),
            "catalog journal gap",
        )?;
        check(
            size > 0 && size <= MAX_LOG as u64 && changes.len() < MAX_FRAMES,
            "invalid journal size",
        )?;
        if next.len() < size as usize {
            break;
        }
        let (body, remaining) = next.split_at(size as usize);
        check(digest(s, body) == hash, "journal checksum mismatch")?;
        changes.push(body);
        stamp = s;
        rest = remaining;
    }
    Ok(History {
        stamp,
        base,
        changes,
        valid: total - rest.len(),
    })
}

#[derive(Default)]
pub struct Replica {
    // One session may append many changes without rereading the snapshot.
    last: Option<(Stamp, std::fs::Metadata, usize, usize)>,
}

fn load(file: &File) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut data)?;
    check(data.len() as u64 <= MAX_FILE, "catalog too large")?;
    Ok(data)
}

// A new metadata session checks the snapshot once, streaming it through
// the digest. Only the bounded journal needs to be buffered for LOGINFO.
fn inspect(
    file: &File,
    fingerprint: Option<&mut blake3::Hasher>,
) -> io::Result<(Stamp, usize, usize)> {
    let mut input = io::BufReader::new(file);
    let h = line(&mut input)?;
    let (stamp, size, hash) = header(&h)?;
    check(size <= MAX, "oversized catalog snapshot")?;
    let mut state = hasher(stamp);
    let read = io::copy(&mut input.by_ref().take(size), &mut state)?;
    check(
        read == size && state.finalize().to_hex().as_str() == hash,
        "catalog checksum mismatch",
    )?;
    let mut tail = Vec::new();
    input.take(MAX_LOG as u64 + 1).read_to_end(&mut tail)?;
    let view = frames(stamp, &[], &tail, tail.len())?;
    if let Some(fingerprint) = fingerprint {
        check(view.valid == tail.len(), "incomplete catalog journal")?;
        fingerprint.update(hash.as_bytes()).update(&tail);
    }
    // Force a new snapshot before writing past an incomplete final entry.
    let used = if view.valid == tail.len() {
        view.valid
    } else {
        MAX_LOG
    };
    Ok((view.stamp, view.changes.len(), used))
}

// Validate a replica locally. The coordinator needs only its generation
// and a fingerprint of the checked snapshot digest and complete journal.
pub fn replica_info() -> io::Result<String> {
    let file = match open_copy() {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok("NONE".into()),
        Err(e) => return Err(e),
    };
    file.try_lock_shared().map_err(io::Error::other)?;
    let mut fingerprint = blake3::Hasher::new();
    let (stamp, ..) = inspect(&file, Some(&mut fingerprint))?;
    Ok(format!("{} {}", stamp.text(), fingerprint.finalize()))
}

pub fn generation(root: &Path) -> io::Result<Option<(u64, u64)>> {
    let path = root.join(STATE);
    if !path.try_exists()? {
        return Ok(None);
    }
    let state = fs::read_to_string(path)?;
    let (s, config) = state
        .trim()
        .split_once(" log1 ")
        .unwrap_or((state.trim(), ""));
    let stamp = Stamp::parse(s)?;
    if !config.is_empty() {
        check(
            config
                == blake3::hash(&fs::read(root.join("nodes"))?)
                    .to_hex()
                    .as_str(),
            "configuration changed since last snapshot",
        )?;
    }
    Ok(Some((stamp.pool, stamp.seq)))
}

impl Replica {
    pub fn serve(&mut self, dir: &File, io: &mut Channel, request: &str) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let file = match open_copy() {
            Ok(f) => Some(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if matches!(request, "LOGINFO" | "HISTORY" | "CATINFO" | "CATALOG") {
            let Some(file) = file else {
                return send(io.get_mut(), "NONE");
            };
            file.try_lock_shared().map_err(io::Error::other)?;
            if request == "LOGINFO" {
                let (stamp, frames, bytes) = inspect(&file, None)?;
                self.last = Some((stamp, file.metadata()?, frames, bytes));
                return send(io.get_mut(), &format!("{} {frames} {bytes}", stamp.text()));
            }
            let data = load(&file)?;
            let view = history(&data)?;
            let stamp = view.stamp;
            let exact = view.valid == data.len();
            if request == "HISTORY" {
                if !exact {
                    eprintln!(
                        "ignoring incomplete journal tail after revision {}",
                        stamp.seq
                    );
                }
                let bytes = &data[..view.valid];
                send(
                    io.get_mut(),
                    &format!(
                        "{}{} {} {}",
                        if exact { "" } else { "PREFIX " },
                        stamp.text(),
                        bytes.len(),
                        digest(stamp, bytes)
                    ),
                )?;
                io.get_mut().write_all(bytes)?;
                return io.get_mut().flush();
            }
            check(exact && view.changes.is_empty(), "upgrade catalog reader")?;
            if request == "CATINFO" {
                return send(io.get_mut(), &stamp.text());
            }
            io.get_mut().write_all(&data)?;
            return io.get_mut().flush();
        }
        let (op, h) = request
            .split_once(' ')
            .ok_or_else(|| io::Error::other("invalid metadata operation"))?;
        let (stamp, size, _) = header(h)?;
        check(size <= MAX, "oversized catalog operation")?;
        if let Some(f) = &file {
            f.try_lock().map_err(io::Error::other)?;
            let m = f.metadata()?;
            let current = fs::symlink_metadata(COPY)?;
            check(
                (m.dev(), m.ino()) == (current.dev(), current.ino()),
                "catalog replaced",
            )?;
        }
        let (frames, bytes) = if op == "APPEND" {
            let Some((prior, old, n, used)) = &self.last else {
                return send(io.get_mut(), "CONFLICT");
            };
            let Some(f) = &file else {
                return send(io.get_mut(), "CONFLICT");
            };
            let m = f.metadata()?;
            let bytes = used + request.len() + FRAME_SUFFIX + size as usize;
            if prior.pool != stamp.pool
                || prior.seq.checked_add(1) != Some(stamp.seq)
                || (old.dev(), old.ino(), old.len(), old.modified()?)
                    != (m.dev(), m.ino(), m.len(), m.modified()?)
                || *n >= MAX_FRAMES
                || bytes > MAX_LOG
                || size == 0
            {
                return send(io.get_mut(), "CONFLICT");
            }
            (*n + 1, bytes)
        } else {
            check(op == "SNAPSHOT", "invalid catalog operation")?;
            if let Some(f) = &file {
                let prior = inspect(f, None)?.0;
                if prior.pool != stamp.pool || prior.seq >= stamp.seq {
                    return send(io.get_mut(), "CONFLICT");
                }
            }
            (0, 0)
        };
        send(io.get_mut(), "READY")?;
        let (_, body) = read_body(io, h)?;
        let meta = if op == "APPEND" {
            let mut out = File::options()
                .append(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(COPY)?;
            let old = file.as_ref().unwrap().metadata()?;
            let m = out.metadata()?;
            check(
                (old.dev(), old.ino(), old.len()) == (m.dev(), m.ino(), m.len()),
                "journal replaced",
            )?;
            let mut buf = io::BufWriter::new(&mut out);
            writeln!(
                buf,
                "{request} {}",
                blake3::hash(request.as_bytes()).to_hex()
            )?;
            buf.write_all(&body)?;
            buf.flush()?;
            drop(buf);
            out.sync_data()?;
            out.metadata()?
        } else {
            let mut tmp = tempfile::NamedTempFile::new_in(".")?;
            writeln!(tmp, "{h}")?;
            tmp.write_all(&body)?;
            tmp.as_file().sync_all()?;
            let out = if file.is_some() {
                tmp.persist(COPY)
            } else {
                tmp.persist_noclobber(COPY)
            }
            .map_err(|e| e.error)?;
            dir.sync_all()?;
            out.metadata()?
        };
        self.last = Some((stamp, meta, frames, bytes));
        send(io.get_mut(), "SAVED")
    }
}

fn snapshot(root: &Path) -> io::Result<Vec<u8>> {
    fn walk(dir: &Path, prefix: &str, kind: &str, out: &mut Vec<u8>) -> io::Result<()> {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let leaf = item
                .file_name()
                .into_string()
                .map_err(|_| io::Error::other("invalid receipt name"))?;
            if kind == "P" && leaf.starts_with('.') {
                continue;
            }
            let path = format!("{prefix}{leaf}");
            pool::logical(&path)?;
            if item.file_type()?.is_dir() && kind == "F" {
                writeln!(out, "D\t{path}")?;
                walk(&item.path(), &format!("{path}/"), kind, out)?;
            } else {
                check(item.file_type()?.is_file(), "invalid receipt")?;
                // Scanning a protected catalog must not warm every cold file.
                let r = pool::read_record(&item.path(), &path)?;
                writeln!(out, "{kind}\t{path}\t{}", r.encode())?;
            }
            check(out.len() as u64 <= MAX, "catalog exceeds snapshot limit")?;
        }
        Ok(())
    }
    let mut data = Vec::new();
    let mut seen = HashSet::new();
    // Store routing parameters but no executable paths, hosts or secrets.
    for row in fs::read_to_string(root.join("nodes"))?
        .lines()
        .map(str::trim)
    {
        if !row.is_empty() && !row.starts_with('#') {
            seen.insert(number(row.split_whitespace().next().unwrap())?);
            writeln!(
                data,
                "N\t{}",
                row.split_whitespace().take(5).collect::<Vec<_>>().join(" ")
            )?;
        }
    }
    // A restore on one machine may only know paths to local members.
    // Keep the other IDs so later recovery can reattach their original volumes.
    if root.join(".catalog-members").try_exists()? {
        for row in fs::read_to_string(root.join(".catalog-members"))?
            .lines()
            .filter(|r| !r.trim().is_empty())
        {
            let id = number(row.split_whitespace().next().unwrap_or(""))?;
            if seen.insert(id) {
                writeln!(data, "N\t{row}")?;
            }
        }
    }
    walk(&root.join("files"), "", "F", &mut data)?;
    walk(&root.join("pending"), "", "P", &mut data)?;
    if let Some((name, a, b)) = migration::journal(root)? {
        writeln!(data, "M\t{name}\t{}\t{}", a.encode(), b.encode())?;
    }
    check(data.len() as u64 <= MAX, "catalog exceeds snapshot limit")?;
    Ok(data)
}

fn fetch(link: &mut Session) -> io::Result<Option<(Stamp, Vec<u8>)>> {
    send(link.channel.get_mut(), "HISTORY")?;
    let h = line(&mut link.channel)?;
    if h == "NONE" {
        return Ok(None);
    }
    let h = if let Some(h) = h.strip_prefix("PREFIX ") {
        eprintln!(
            "volume {}: incomplete journal tail, using last complete revision",
            link.node.id
        );
        h
    } else {
        &h
    };
    let (stamp, data) = read_body(&mut link.channel, h)?;
    let log = history(&data)?;
    check(
        log.stamp == stamp && log.valid == data.len(),
        "invalid history",
    )?;
    Ok(Some((stamp, data)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Write,
    Protect,
    ProtectDegraded,
}

pub fn protect(pool: &str, degraded: bool) -> io::Result<()> {
    let _guard = pool::lock(pool)?;
    let mode = if degraded {
        Mode::ProtectDegraded
    } else {
        Mode::Protect
    };
    Mirror::connect(pool, mode)?.save(mode, None)
}

pub enum Change<'a> {
    #[cfg(target_os = "linux")]
    Path(&'a str),
    #[cfg(target_os = "linux")]
    Rename(&'a str, &'a str),
    Batch(&'a [String]),
    Recover(&'a str),
    Move(&'a str),
}

fn delta(root: &Path, change: Change<'_>) -> io::Result<Vec<u8>> {
    fn entry(root: &Path, name: &str, pending: bool, out: &mut Vec<u8>) -> io::Result<()> {
        pool::logical(name)?;
        let path = root
            .join(if pending { "pending" } else { "files" })
            .join(name);
        if !path.try_exists()? {
            let op = if pending { "U" } else { "X" };
            writeln!(out, "{op}\t{name}")
        } else if !pending && path.is_dir() {
            writeln!(out, "D\t{name}")
        } else {
            let op = if pending { "P" } else { "F" };
            let r = pool::read_record(&path, name)?;
            writeln!(out, "{op}\t{name}\t{}", r.encode())
        }
    }
    let mut out = Vec::new();
    match change {
        #[cfg(target_os = "linux")]
        Change::Path(name) => entry(root, name, false, &mut out)?,
        #[cfg(target_os = "linux")]
        Change::Rename(from, to) => writeln!(out, "R\t{from}\t{to}")?,
        Change::Batch(paths) => {
            for path in paths {
                let name = pool::basename(path)?;
                entry(root, name, false, &mut out)?;
                if root.join("pending").join(name).try_exists()? {
                    entry(root, name, true, &mut out)?;
                }
                if out.len() >= MAX_LOG {
                    break;
                }
            }
        }
        Change::Recover(name) => {
            entry(root, name, false, &mut out)?;
            entry(root, name, true, &mut out)?;
        }
        Change::Move(name) => {
            entry(root, name, false, &mut out)?;
            if let Some((path, a, b)) = migration::journal(root)? {
                writeln!(out, "M\t{path}\t{}\t{}", a.encode(), b.encode())?;
            } else {
                writeln!(out, "C")?;
            }
        }
    }
    Ok(out)
}

// A persistent marker covers the gap between publishing local receipts and
// sending their delta. After an unclean exit the next sync must be a snapshot.
const OPEN: &str = ".catalog-open";

#[derive(Default)]
pub struct Mirror {
    writer: Option<std::sync::Mutex<Writer>>,
}

struct Writer {
    links: Vec<Session>,
    count: usize,
    root: std::path::PathBuf,
    stamp: Stamp,
    config: String,
    frames: usize,
    bytes: usize,
    full: bool,
}

impl Drop for Writer {
    fn drop(&mut self) {
        if !self.full && !std::thread::panicking() {
            let _ = fs::remove_file(self.root.join(OPEN));
        }
    }
}

impl Mirror {
    pub fn open(pool: &str) -> io::Result<Self> {
        if !Path::new(pool).join(STATE).try_exists()? {
            return Ok(Self::default());
        }
        Self::connect(pool, Mode::Write)
    }

    fn connect(pool: &str, mode: Mode) -> io::Result<Self> {
        Self::configured(
            pool,
            mode,
            &fs::read_to_string(Path::new(pool).join("nodes"))?,
        )
    }

    fn configured(pool: &str, mode: Mode, nodes: &str) -> io::Result<Self> {
        let root = Path::new(pool);
        let path = root.join(STATE);
        if mode == Mode::Write && !path.try_exists()? {
            return Ok(Self::default());
        }
        let config = blake3::hash(nodes.as_bytes()).to_hex().to_string();
        let mut full = mode != Mode::Write || root.join(OPEN).try_exists()?;
        let stamp = if path.try_exists()? {
            let state = fs::read_to_string(&path)?;
            let (stamp, saved) = state
                .trim()
                .split_once(" log1 ")
                .unwrap_or((state.trim(), ""));
            full |= saved != config;
            Some(Stamp::parse(stamp)?)
        } else if mode != Mode::Write {
            None
        } else {
            return Ok(Self::default());
        };
        let targets = session::parse_targets(pool, nodes)?;
        let count = targets.len();
        if stamp.is_none() {
            check(count >= 2, "protection needs two distinct volumes")?;
        }
        let mut links = Vec::new();
        let mut frames = 0;
        let mut bytes = 0;
        for (id, conn) in session::dial_metadata(&targets) {
            let result = conn.and_then(|mut link| {
                send(link.channel.get_mut(), "LOGINFO")?;
                let info = line(&mut link.channel)?;
                let prior = if info == "NONE" {
                    None
                } else {
                    let mut fields = info.rsplitn(3, ' ');
                    let used = number(fields.next().unwrap_or(""))?;
                    let n = number(fields.next().unwrap_or(""))?;
                    check(
                        used <= MAX_LOG as u64 && n <= MAX_FRAMES as u64,
                        "invalid journal stats",
                    )?;
                    bytes = bytes.max(used as usize);
                    frames = frames.max(n as usize);
                    Some(Stamp::parse(fields.next().unwrap_or(""))?)
                };
                Ok((link, prior))
            });
            match result {
                Ok((link, prior)) => {
                    if let Some(prior) = prior {
                        let current = stamp.ok_or_else(|| {
                            io::Error::other("existing metadata found, use restore")
                        })?;
                        check(
                            prior.pool == current.pool,
                            "volume belongs to another catalog",
                        )?;
                        check(
                            prior.seq <= current.seq,
                            "stale coordinator, restore newest metadata first",
                        )?;
                    }
                    full |= prior != stamp;
                    links.push(link)
                }
                Err(e) => eprintln!("metadata degraded: volume {id}: {e}"),
            }
        }
        check(!links.is_empty(), "no available metadata volumes")?;
        let stamp = if let Some(stamp) = stamp {
            stamp
        } else {
            check(
                links.len() == count || mode == Mode::ProtectDegraded,
                "connect all volumes for initial protection or explicitly use --degraded",
            )?;
            let first = Stamp {
                pool: getrandom::u64().map_err(io::Error::other)?,
                seq: 0,
            };
            migration::replace(root, &path, &first.text(), None)?;
            first
        };
        if !root.join(OPEN).try_exists()? {
            File::create_new(root.join(OPEN))?.sync_all()?;
            File::open(root)?.sync_all()?;
        }
        Ok(Self {
            writer: Some(std::sync::Mutex::new(Writer {
                links,
                count,
                root: root.to_owned(),
                stamp,
                config,
                frames,
                bytes,
                full,
            })),
        })
    }

    // Called under the mount's foreground lock, between complete moves.
    // Validate membership before replacing nodes. On failure advance the
    // revision again with the original routes, never rewind the counter.
    #[cfg(target_os = "linux")]
    pub fn reconfigure(
        &self,
        pool: &str,
        old: &str,
        next: &str,
        required: Option<u64>,
    ) -> io::Result<()> {
        let root = Path::new(pool);
        let path = root.join("nodes");
        let persist = |text: &str| {
            migration::replace(root, &path, text.strip_suffix('\n').unwrap_or(text), None)
        };
        check(
            fs::read_to_string(&path)? == old,
            "nodes changed outside the mount",
        )?;
        let Some(current) = &self.writer else {
            return persist(next);
        };
        let fresh = Self::configured(pool, Mode::Write, next)?;
        let mut incoming = fresh
            .writer
            .ok_or_else(|| io::Error::other("missing catalog state"))?
            .into_inner()
            .map_err(|_| io::Error::other("catalog interrupted"))?;
        incoming.full = true;
        let accepted =
            |w: &Writer| required.is_none_or(|id| w.links.iter().any(|s| s.node.id == id));
        check(
            accepted(&incoming),
            "new member did not accept metadata connection",
        )?;
        persist(next)?;
        {
            let mut live = current.lock().unwrap();
            live.full = true;
            std::mem::swap(&mut *live, &mut incoming);
        }
        let result = self.save(Mode::Write, None).and_then(|_| {
            check(
                accepted(&current.lock().unwrap()),
                "new member did not acknowledge catalog",
            )
        });
        if let Err(e) = result {
            persist(old)?;
            {
                let mut live = current.lock().unwrap();
                incoming.stamp = live.stamp;
                live.full = true;
                std::mem::swap(&mut *live, &mut incoming);
            }
            self.save(Mode::Write, None)?;
            return Err(e);
        }
        Ok(())
    }

    pub fn checkpoint(&self, change: Change<'_>) -> io::Result<()> {
        self.save(Mode::Write, Some(change))
    }

    fn save(&self, mode: Mode, change: Option<Change<'_>>) -> io::Result<()> {
        let Some(writer) = &self.writer else {
            return Ok(());
        };
        let mut w = writer
            .lock()
            .map_err(|_| io::Error::other("catalog checkpoint interrupted"))?;
        let mut full = w.full || w.frames >= MAX_FRAMES || w.bytes >= MAX_LOG;
        w.full = true;
        let mut data = Vec::new();
        if !full && let Some(change) = change {
            data = delta(&w.root, change)?;
            full = data.is_empty() || w.bytes + data.len() + 512 > MAX_LOG;
        }
        if full {
            data = snapshot(&w.root)?;
        }
        let mut stamp = w.stamp;
        stamp.seq = stamp
            .seq
            .checked_add(1)
            .ok_or_else(|| io::Error::other("catalog revision overflow"))?;
        migration::replace(
            &w.root,
            &w.root.join(STATE),
            &format!("{} log1 {}", stamp.text(), w.config),
            None,
        )?;
        w.stamp = stamp;
        let op = if full { "SNAPSHOT" } else { "APPEND" };
        let h = format!(
            "{op} {} {} {}",
            stamp.text(),
            data.len(),
            digest(stamp, &data)
        );
        w.links.retain_mut(|link| {
            let result = (|| -> io::Result<()> {
                send(link.channel.get_mut(), &h)?;
                expect(&mut link.channel, "READY")?;
                link.channel.get_mut().write_all(&data)?;
                link.channel.get_mut().flush()?;
                expect(&mut link.channel, "SAVED")
            })();
            if let Err(e) = result {
                eprintln!("metadata degraded: volume {}: {e}", link.node.id);
                return false;
            }
            true
        });
        if mode != Mode::Write {
            println!(
                "catalog revision {} on {}/{} volumes",
                stamp.seq,
                w.links.len(),
                w.count
            );
        }
        check(
            !w.links.is_empty() && (mode != Mode::Protect || w.links.len() == w.count),
            "catalog not fully replicated; retain coordinator and retry protect",
        )?;
        if full {
            w.frames = 0;
            w.bytes = 0;
        } else {
            w.frames += 1;
            w.bytes += h.len() + FRAME_SUFFIX + data.len();
        }
        w.full = false;
        Ok(())
    }
}

fn decode(root: &Path, data: &[u8], delta: bool) -> io::Result<HashMap<u64, String>> {
    let text = std::str::from_utf8(data).map_err(io::Error::other)?;
    let mut routes = HashMap::new();
    for row in text.lines() {
        let parts: Vec<_> = row.split('\t').collect();
        let (path, body) = match parts.as_slice() {
            ["C"] if delta => {
                if root.join("moving").try_exists()? {
                    fs::remove_file(root.join("moving"))?;
                }
                continue;
            }
            [op @ ("U" | "X"), name] if delta => {
                pool::logical(name)?;
                if *op == "U" {
                    name_ok(name)?;
                }
                let path = root
                    .join(if *op == "U" { "pending" } else { "files" })
                    .join(name);
                if path.try_exists()? {
                    if path.is_dir() {
                        fs::remove_dir(&path)?;
                    } else {
                        fs::remove_file(&path)?;
                    }
                    File::open(path.parent().unwrap())?.sync_all()?;
                }
                continue;
            }
            ["R", from, to] if delta => {
                pool::logical(from)?;
                pool::logical(to)?;
                let src = root.join("files").join(from);
                let dst = root.join("files").join(to);
                fs::rename(&src, &dst)?;
                File::open(src.parent().unwrap())?.sync_all()?;
                File::open(dst.parent().unwrap())?.sync_all()?;
                continue;
            }
            ["N", route] if !delta => {
                let fields: Vec<_> = route.split_whitespace().collect();
                check(fields.len() == 5, "invalid route")?;
                let id = number(fields[0])?;
                check(
                    routes.insert(id, route.to_string()).is_none(),
                    "duplicate route",
                )?;
                continue;
            }
            ["D", name] => {
                pool::logical(name)?;
                let p = root.join("files").join(name);
                fs::create_dir(&p)?;
                File::open(p.parent().unwrap())?.sync_all()?;
                continue;
            }
            [k @ ("F" | "P"), name, body] => {
                pool::logical(name)?;
                if *k == "P" {
                    name_ok(name)?
                }
                let r = Record::parse(body, name)?;
                let path = root
                    .join(if *k == "P" { "pending" } else { "files" })
                    .join(name);
                // publish() may have linked the receipt but not yet removed
                // its pending name when the coordinator stopped.
                let published = root.join("files").join(name);
                if *k == "P" && published.try_exists()? {
                    check(
                        pool::read_record(&published, name)? == r,
                        "pending receipt conflict",
                    )?;
                    fs::hard_link(published, &path)?;
                    File::open(root.join("pending"))?.sync_all()?;
                    continue;
                }
                (path, r.encode())
            }
            ["M", name, a, b] => {
                pool::logical(name)?;
                let a = Record::parse(a, name)?;
                let b = Record::parse(b, name)?;
                (
                    root.join("moving"),
                    format!("{name}\n{}\n{}", a.encode(), b.encode()),
                )
            }
            _ => return Err(io::Error::other("bad catalog entry")),
        };
        check(delta || !path.try_exists()?, "duplicate catalog entry")?;
        migration::replace(root, &path, &body, None)?;
    }
    if let Some((name, a, b)) = migration::journal(root)? {
        let r = pool::record(root.to_str().unwrap(), &name)?;
        check(r == a || r == b, "move conflicts with receipt")?;
    }
    Ok(routes)
}

pub fn restore(dest: &str, sources: &[String]) -> io::Result<()> {
    let dst = Path::new(dest);
    check(
        !dst.try_exists()?,
        "restore requires a new catalog directory",
    )?;
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = tempfile::Builder::new()
        .prefix(".restore-")
        .tempdir_in(parent)?;
    let root = tmp.path();
    let pool = root
        .to_str()
        .ok_or_else(|| io::Error::other("invalid catalog path"))?;
    let config = root.join("nodes");
    let mut local = Vec::new();
    if let [flag, volumes @ ..] = sources
        && flag == "--local"
        && !volumes.is_empty()
    {
        let mut initial = String::new();
        for vol in volumes {
            let dir = fs::canonicalize(vol)?;
            let path = dir
                .to_str()
                .ok_or_else(|| io::Error::other("invalid path"))?;
            check(
                !path.chars().any(char::is_whitespace),
                "volume path has whitespace",
            )?;
            let id = number(fs::read_to_string(dir.join(".kura-id"))?.trim())?;
            initial.push_str(&format!("{id} ssd 1 0 - - - {path}\n"));
            local.push((id, path.to_owned()));
        }
        fs::write(&config, initial)?;
    } else if let [file] = sources {
        fs::copy(file, &config)?;
    } else {
        return Err(io::Error::other(
            "supply a trusted nodes file or --local VOLUME...",
        ));
    }
    let mut best: Option<(Stamp, Vec<u8>)> = None;
    for (id, result) in session::dial_metadata(&session::targets(pool)?) {
        let mut link = match result {
            Ok(link) => link,
            Err(e) => {
                eprintln!("volume {id} unavailable: {e}");
                continue;
            }
        };
        let (stamp, data) = match fetch(&mut link) {
            Ok(Some(copy)) => copy,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("unusable metadata on {id}: {e}");
                continue;
            }
        };
        if let Some((prior, body)) = &best {
            check(prior.pool == stamp.pool, "mixed catalog identities")?;
            check(
                prior.seq != stamp.seq || *body == data,
                "divergent metadata at same revision",
            )?;
            if prior.seq >= stamp.seq {
                continue;
            }
        }
        best = Some((stamp, data));
    }
    let (stamp, data) = best.ok_or_else(|| io::Error::other("no readable catalog copy"))?;
    let _lock = pool::lock(pool)?;
    let log = history(&data)?;
    let routes = decode(root, log.base, false)?;
    for change in log.changes {
        decode(root, change, true)?;
    }
    let members = routes.values().cloned().collect::<Vec<_>>().join("\n");
    migration::replace(root, &root.join(".catalog-members"), &members, None)?;
    if !local.is_empty() {
        let mut rows = String::new();
        for (id, path) in local {
            let route = routes
                .get(&id)
                .ok_or_else(|| io::Error::other("volume absent from snapshot"))?;
            rows.push_str(&format!("{route} - - {path}\n"));
        }
        fs::write(&config, rows)?;
    } else {
        // Keep endpoints from the trusted file, but never re-enable placement
        // on an evacuating disk just because that file predates the drain.
        let text = fs::read_to_string(&config)?;
        let mut rows = String::new();
        for row in text.lines() {
            let mut fields = row.split_whitespace().collect::<Vec<_>>();
            if fields.len() == 8 && !row.trim_start().starts_with('#') {
                let id = number(fields[0])?;
                if let Some(medium) = routes.get(&id).and_then(|r| r.split_whitespace().nth(1))
                    && (medium.ends_with(":drain") || fields[1].ends_with(":drain"))
                {
                    fields[1] = medium;
                }
                rows.push_str(&fields.join(" "));
            } else {
                rows.push_str(row);
            }
            rows.push('\n');
        }
        if rows != text {
            migration::replace(root, &config, rows.trim_end_matches('\n'), None)?;
        }
    }
    let targets = session::targets(pool)?;
    check(
        targets.iter().all(|t| routes.contains_key(&t.id)),
        "unrecognized volume in recovery config",
    )?;
    File::open(&config)?.sync_all()?;
    let config_hash = blake3::hash(&fs::read(&config)?);
    migration::replace(
        root,
        &root.join(STATE),
        &format!("{} log1 {}", stamp.text(), config_hash.to_hex()),
        None,
    )?;
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        root,
        rustix::fs::CWD,
        dst,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    File::open(parent)?.sync_all()?;
    println!(
        "restored catalog revision {}; verify with kura audit before use",
        stamp.seq
    );
    Ok(())
}

// Replay a single verified history in memory for offline comparison. Borrow
// the frame text until replay finishes. No restore directory or fsync per row.
#[derive(Default)]
pub struct Index {
    pub files: std::collections::BTreeMap<String, Option<Record>>,
    pub pending: HashMap<String, Record>,
    pub moving: Option<(String, Record, Record)>,
}

pub fn index(link: &mut Session, expected: (u64, u64)) -> io::Result<Index> {
    let (stamp, data) = fetch(link)?.ok_or_else(|| io::Error::other("no metadata copy"))?;
    check((stamp.pool, stamp.seq) == expected, "different generation")?;
    let log = history(&data)?;
    let mut view = Index::default();
    for frame in std::iter::once(log.base).chain(log.changes) {
        for row in std::str::from_utf8(frame)
            .map_err(io::Error::other)?
            .lines()
        {
            let fields: Vec<_> = row.split('\t').collect();
            match fields.as_slice() {
                ["N", _] => (),
                ["F", name, body] => {
                    view.files
                        .insert((*name).into(), Some(Record::parse(body, name)?));
                }
                ["D", name] => {
                    view.files.insert((*name).into(), None);
                }
                ["X", name] => {
                    view.files.remove(*name);
                }
                ["P", name, body] => {
                    view.pending
                        .insert((*name).into(), Record::parse(body, name)?);
                }
                ["U", name] => {
                    view.pending.remove(*name);
                }
                ["C"] => view.moving = None,
                ["M", name, a, b] => {
                    view.moving = Some((
                        (*name).into(),
                        Record::parse(a, name)?,
                        Record::parse(b, name)?,
                    ))
                }
                ["R", from, to] => {
                    let item = view
                        .files
                        .remove(*from)
                        .ok_or_else(|| io::Error::other("missing rename source"))?;
                    if item.is_none() {
                        let prefix = format!("{from}/");
                        let children: Vec<_> = view
                            .files
                            .range(prefix.clone()..)
                            .take_while(|(p, _)| p.starts_with(&prefix))
                            .map(|(p, _)| p.clone())
                            .collect();
                        for path in children {
                            let child = view.files.remove(&path).unwrap();
                            view.files
                                .insert(format!("{to}/{}", &path[prefix.len()..]), child);
                        }
                    }
                    view.files.insert((*to).into(), item);
                }
                _ => return Err(io::Error::other("invalid catalog row")),
            }
        }
    }
    Ok(view)
}

// Preserve the original output order while batching checks on each
// volume. The bound limits both receipt memory and protocol backpressure.
pub fn audit(pool: &str) -> io::Result<()> {
    use std::io::IsTerminal;
    let mut links: HashMap<_, _> = session::available(&session::targets(pool)?, true)
        .into_iter()
        .map(|s| (s.node.id, s))
        .collect();
    let files = Path::new(pool).join("files");
    let interactive = io::stdout().is_terminal();
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut total = 0;
    let mut errors = 0;
    let mut flush = |rows: &mut Vec<(String, Record)>| -> io::Result<()> {
        let mut result = ["offline"; 128];
        let mut indices = HashMap::<u64, Vec<usize>>::new();
        for (i, (_, r)) in rows.iter().enumerate() {
            indices.entry(r.id).or_default().push(i);
        }
        for (id, group) in indices {
            let Some(link) = links.get_mut(&id) else {
                continue;
            };
            for batch in group.chunks(session::CHECK_WINDOW) {
                let check = link.check_many(batch.iter().map(|&i| {
                    let r = &rows[i].1;
                    (r.key.as_str(), r.hash.as_str())
                }));
                let Ok(passed) = check else {
                    links.remove(&id);
                    break;
                };
                for (&i, ok) in batch.iter().zip(passed) {
                    result[i] = if ok { "ok" } else { "unverified" };
                }
            }
        }
        for ((name, r), status) in rows.drain(..).zip(result) {
            total += 1;
            errors += usize::from(status != "ok");
            if !interactive || status != "ok" {
                writeln!(out, "{status}\t{}\t{}\t{name}", r.id, r.size)?;
            }
        }
        Ok(())
    };
    let mut rows = Vec::with_capacity(128);
    pool::walk(&files, "", &mut |name| {
        rows.push((name.into(), pool::record(pool, name)?));
        if rows.len() == 128 {
            flush(&mut rows)?;
        }
        Ok(false)
    })?;
    flush(&mut rows)?;
    if interactive {
        writeln!(out, "{total} files checked, {errors} failed")?;
    }
    out.flush()?;
    check(errors == 0, "some files are offline or failed verification")
}
