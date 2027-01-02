//! Move one file at a time. The mount and CLI share the same volume protocol.
use crate::{
    checksum::Kind,
    pool::{Record, lock, logical, record, walk},
    session::{Session, available, mb, mib, targets},
    wire::*,
};
use kura::router::{Hint, Medium, Policy, Write as Request};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Write},
    path::Path,
    sync::Mutex,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy)]
pub struct Options {
    pub ingress: u64,
    pub interval: u64,
    pub cold: u64,
    pub minimum: u64,
    pub promote: u64,
    pub cow: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> io::Result<Self> {
        let mut o = Self {
            ingress: 90 * MIB,
            interval: 60,
            cold: 86400,
            minimum: 64 * MIB,
            promote: 0,
            cow: false,
        };
        for a in args {
            match a.split_once('=') {
                Some(("--cow", "auto")) => o.cow = true,
                Some(("--cold-secs", n)) => o.cold = number(n)?,
                Some(("--min-mib", n)) => o.minimum = mib(n)?,
                Some(("--promote-mib", n)) => o.promote = mib(n)?,
                Some(("--interval-secs", n)) => o.interval = number(n)?,
                Some(("--ingress-mb", n)) => o.ingress = mb(n)?,
                Some(("--ingress-mib", n)) => o.ingress = mib(n)?,
                _ => return Err(io::Error::other("invalid pool option")),
            }
        }
        check(o.ingress > 0, "zero ingress")?;
        check(
            o.promote == 0 || (o.interval != 0 && o.cold != 0),
            "promotion requires background migration and a nonzero cooling time",
        )?;
        Ok(o)
    }
}

pub type Active = Mutex<HashSet<String>>;

pub fn key() -> io::Result<String> {
    Ok(format!(
        "kura-{:016x}",
        getrandom::u64().map_err(io::Error::other)?
    ))
}

pub fn replace(
    root: &Path,
    path: &Path,
    text: &str,
    times: Option<fs::FileTimes>,
) -> io::Result<()> {
    let parent = path.parent().unwrap();
    let mut f = tempfile::NamedTempFile::new_in(root)?;
    writeln!(f, "{text}")?;
    if let Some(t) = times {
        f.as_file().set_times(t)?;
    }
    f.as_file().sync_all()?;
    f.persist(path).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()
}

#[cfg(target_os = "linux")]
pub fn pick(sessions: &mut [Session], size: u64, ingress: u64) -> io::Result<&mut Session> {
    pick_for(sessions, size, ingress, Kind::Sha256, None)
}
fn pick_for(
    sessions: &mut [Session],
    size: u64,
    ingress: u64,
    kind: Kind,
    medium: Option<Medium>,
) -> io::Result<&mut Session> {
    let mut candidates = Vec::new();
    for s in &mut *sessions {
        if (kind == Kind::Blake3 && !s.indexed) || medium.is_some_and(|m| m != s.node.medium) {
            continue;
        }
        if s.refreshed.elapsed() >= Duration::from_secs(10) && s.refresh().is_err() {
            s.node.writable = false;
        }
        let digest = if medium.is_none() {
            s.write_kind(size)
        } else {
            kind
        };
        let node = s.node_for(digest);
        if medium == Some(Medium::Ssd) && node.daily_left < size {
            continue;
        }
        candidates.push(node);
    }
    let choice = Policy::default()
        .choose(
            &candidates,
            0,
            ingress,
            Request {
                bytes: size,
                sync: true,
                hint: Hint::Auto,
            },
        )
        .ok_or_else(|| io::Error::from(io::ErrorKind::StorageFull))?;
    Ok(sessions
        .iter_mut()
        .find(|s| s.node.id == choice.id)
        .unwrap())
}

fn cold(path: &Path, age: u64) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    // Zero disables cooling, including when filesystem timestamps are
    // rounded slightly ahead of the coordinator clock.
    if age == 0 {
        return Ok(meta.is_file());
    }
    Ok(meta.is_file()
        && SystemTime::now()
            .duration_since(meta.accessed()?.max(meta.modified()?))
            .is_ok_and(|t| t.as_secs() >= age))
}

fn forget_journal(root: &Path) -> io::Result<()> {
    fs::remove_file(root.join("moving"))?;
    File::open(root)?.sync_all()
}

// If a crash straddles the atomic receipt change, the receipt decides which
// copy to keep. Verify the survivor before discarding any other data.
pub fn journal(root: &Path) -> io::Result<Option<(String, Record, Record)>> {
    let journal = root.join("moving");
    let text = match fs::read_to_string(journal) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut lines = text.lines();
    let name = lines.next().unwrap_or("");
    logical(name)?;
    let a = Record::parse(lines.next().unwrap_or(""), name)?;
    let b = Record::parse(lines.next().unwrap_or(""), name)?;
    check(
        a.id != b.id && a.hash == b.hash && a.size == b.size,
        "invalid move journal",
    )?;
    check(lines.next().is_none(), "invalid move journal")?;
    Ok(Some((name.to_owned(), a, b)))
}

pub fn resume(pool: &str, mirror: &crate::catalog::Mirror) -> io::Result<()> {
    let root = Path::new(pool);
    let Some((name, a, b)) = journal(root)? else {
        return Ok(());
    };
    let current = record(pool, &name)?;
    let stale = if current == a {
        b
    } else {
        check(current == b, "move journal conflict")?;
        a
    };
    current
        .session(pool)?
        .checked(&current.key, &current.hash, false)?;
    mirror.checkpoint(crate::catalog::Change::Move(&name))?;
    stale
        .session(pool)?
        .checked(&stale.key, &stale.hash, true)?;
    forget_journal(root)?;
    mirror.checkpoint(crate::catalog::Change::Move(&name))
}

pub fn once(pool: &str, opts: Options) -> io::Result<()> {
    check(
        opts.promote == 0 && !opts.cow,
        "promotion and CoW options require a live mount",
    )?;
    let _lock = lock(pool)?;
    let mirror = crate::catalog::Mirror::open(pool)?;
    resume(pool, &mirror)?;
    let mut disks = Vec::new();
    cycle(
        pool,
        &mirror,
        opts,
        &Active::default(),
        &mut disks,
        &mut HashMap::new(),
        None,
    )
}

pub fn cycle(
    pool: &str,
    mirror: &crate::catalog::Mirror,
    opts: Options,
    active: &Active,
    disks: &mut Vec<Session>,
    sources: &mut HashMap<u64, Session>,
    hot: Option<(String, Record)>,
) -> io::Result<()> {
    let root = Path::new(pool);
    check(
        !root.join("moving").try_exists()?,
        "unfinished move, run migrate after unmount",
    )?;
    let nodes = targets(pool)?;
    let flash: HashSet<_> = nodes
        .iter()
        .filter(|t| t.medium == Medium::Ssd)
        .map(|t| t.id)
        .collect();
    if flash.is_empty() || !nodes.iter().any(|t| t.medium == Medium::Hdd) {
        return Ok(());
    }
    let files = root.join("files");
    let (name, old, medium) = if let Some((name, old)) = hot {
        if old.size > opts.promote
            || !nodes
                .iter()
                .any(|t| t.id == old.id && t.medium == Medium::Hdd)
            || active.lock().unwrap().contains(&name)
            || !record(pool, &name).is_ok_and(|r| r == old)
            || root.join("pending").join(&name).try_exists()?
            || cold(&files.join(&name), opts.cold)?
        {
            return Ok(());
        }
        (name, old, Medium::Ssd)
    } else {
        let mut candidate = None;
        walk(&files, "", &mut |name| {
            if active.lock().unwrap().contains(name)
                || !cold(&files.join(name), opts.cold)?
                || root.join("pending").join(name).try_exists()?
            {
                return Ok(false);
            }
            let r = record(pool, name)?;
            if flash.contains(&r.id) && r.size >= opts.minimum {
                candidate = Some((name.to_string(), r, Medium::Hdd));
                return Ok(true);
            }
            Ok(false)
        })?;
        let Some(c) = candidate else { return Ok(()) };
        c
    };
    if !disks.iter().any(|s| s.node.medium == medium) {
        let destinations: Vec<_> = nodes.into_iter().filter(|t| t.medium == medium).collect();
        disks.extend(available(&destinations, true));
    }
    let kind = Kind::parse(&old.hash)?;
    if kind == Kind::Blake3 && !disks.iter().any(|s| s.node.medium == medium && s.indexed) {
        return Err(io::Error::other(
            "indexed files require a KURA4 or newer target",
        ));
    }
    let dst = pick_for(disks, old.size, opts.ingress, kind, Some(medium))?;
    dst.migration = true;
    let src = old.reader(pool, sources)?;
    let new = Record {
        id: dst.node.id,
        key: key()?,
        ..old.clone()
    };
    src.begin_read(&old.key, old.size, false)?;
    dst.upload(&new.key, old.size, &mut src.channel, kind, None, |hash| {
        check(hash == old.hash, "migration checksum mismatch")?;
        // The destination has not published anything yet. Persist both names
        // before allowing the worker to commit, including across a lost ACK.
        let busy = active.lock().unwrap();
        check(
            !busy.contains(&name) && record(pool, &name)? == old,
            "migration source changed",
        )?;
        replace(
            root,
            &root.join("moving"),
            &format!("{name}\n{}\n{}", old.encode(), new.encode()),
            None,
        )?;
        mirror.checkpoint(crate::catalog::Change::Move(&name))
    })?;
    dst.checked(&new.key, &old.hash, false)?;
    let path = files.join(&name);
    {
        let busy = active.lock().unwrap();
        if busy.contains(&name)
            || !record(pool, &name).is_ok_and(|r| r == old)
            || cold(&path, opts.cold)? != (medium == Medium::Hdd)
        {
            drop(busy);
            dst.checked(&new.key, &new.hash, true)?;
            let _busy = active.lock().unwrap();
            forget_journal(root)?;
            return mirror.checkpoint(crate::catalog::Change::Move(&name));
        }
        let meta = fs::metadata(&path)?;
        let times = fs::FileTimes::new()
            .set_modified(meta.modified()?)
            .set_accessed(meta.accessed()?);
        replace(root, &path, &new.encode(), Some(times))?;
        mirror.checkpoint(crate::catalog::Change::Move(&name))?;
    }
    src.checked(&old.key, &old.hash, true)?;
    let _busy = active.lock().unwrap();
    forget_journal(root)?;
    mirror.checkpoint(crate::catalog::Change::Move(&name))?;
    eprintln!("moved {name} {} -> {} ({} bytes)", old.id, new.id, old.size);
    Ok(())
}
