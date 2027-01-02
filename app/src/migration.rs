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
    pub balance: u64,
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
            balance: 10,
        };
        for a in args {
            match a.split_once('=') {
                Some(("--balance-percent", n)) => {
                    o.balance = number(n)?;
                    check(o.balance <= 100, "invalid balance percent")?;
                }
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
pub fn pick<'a>(
    sessions: impl Iterator<Item = &'a mut Session>,
    size: u64,
    ingress: u64,
) -> io::Result<u64> {
    pick_for(sessions, size, ingress, Kind::Sha256, None)
}
fn pick_for<'a>(
    sessions: impl Iterator<Item = &'a mut Session>,
    size: u64,
    ingress: u64,
    kind: Kind,
    medium: Option<Medium>,
) -> io::Result<u64> {
    let mut candidates = Vec::new();
    for s in sessions {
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
    Ok(choice.id)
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
    if !disks
        .iter()
        .any(|s| s.node.medium == medium && !s.draining())
    {
        let destinations: Vec<_> = nodes
            .into_iter()
            .filter(|t| t.medium == medium && !t.draining)
            .collect();
        disks.extend(available(&destinations, true));
    }
    let kind = Kind::parse(&old.hash)?;
    if kind == Kind::Blake3 && !disks.iter().any(|s| s.node.medium == medium && s.indexed) {
        return Err(io::Error::other(
            "indexed files require a KURA4 or newer target",
        ));
    }
    let id = pick_for(disks.iter_mut(), old.size, opts.ingress, kind, Some(medium))?;
    let dst = disks.iter_mut().find(|s| s.node.id == id).unwrap();
    let src = old.reader(pool, sources)?;
    relocate(
        pool,
        mirror,
        active,
        &name,
        &old,
        src,
        dst,
        Some((opts.cold, medium == Medium::Hdd)),
    )
}

// Both tier migration and layout changes use the same durable move log.
#[allow(clippy::too_many_arguments)]
fn relocate(
    pool: &str,
    mirror: &crate::catalog::Mirror,
    active: &Active,
    name: &str,
    old: &Record,
    src: &mut Session,
    dst: &mut Session,
    cooling: Option<(u64, bool)>,
) -> io::Result<()> {
    let root = Path::new(pool);
    check(!root.join("moving").try_exists()?, "unfinished move")?;
    let kind = Kind::parse(&old.hash)?;
    dst.migration = true;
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
            !busy.contains(name) && record(pool, name)? == *old,
            "migration source changed",
        )?;
        replace(
            root,
            &root.join("moving"),
            &format!("{name}\n{}\n{}", old.encode(), new.encode()),
            None,
        )?;
        mirror.checkpoint(crate::catalog::Change::Move(name))
    })?;
    dst.checked(&new.key, &old.hash, false)?;
    let path = root.join("files").join(name);
    {
        let busy = active.lock().unwrap();
        if busy.contains(name)
            || !record(pool, name).is_ok_and(|r| r == *old)
            || if let Some((age, want)) = cooling {
                cold(&path, age)? != want
            } else {
                false
            }
        {
            drop(busy);
            dst.checked(&new.key, &new.hash, true)?;
            let _busy = active.lock().unwrap();
            forget_journal(root)?;
            return mirror.checkpoint(crate::catalog::Change::Move(name));
        }
        let meta = fs::metadata(&path)?;
        let times = fs::FileTimes::new()
            .set_modified(meta.modified()?)
            .set_accessed(meta.accessed()?);
        replace(root, &path, &new.encode(), Some(times))?;
        mirror.checkpoint(crate::catalog::Change::Move(name))?;
    }
    src.checked(&old.key, &old.hash, true)?;
    let _busy = active.lock().unwrap();
    forget_journal(root)?;
    mirror.checkpoint(crate::catalog::Change::Move(name))?;
    eprintln!("moved {name} {} -> {} ({} bytes)", old.id, new.id, old.size);
    Ok(())
}

// Load is attributed to Kura receipts, not other applications using the
// filesystem. Capacity and free space come from the actual volume sessions.
#[cfg(target_os = "linux")]
#[derive(Default, Clone, Copy)]
pub struct Load {
    pub files: u64,
    pub bytes: u64,
    pub pending: u64,
}

#[cfg(target_os = "linux")]
pub fn inventory(pool: &str) -> io::Result<HashMap<u64, Load>> {
    let mut loads = HashMap::<u64, Load>::new();
    let root = Path::new(pool);
    walk(&root.join("files"), "", &mut |name| {
        let r = record(pool, name)?;
        let v = loads.entry(r.id).or_default();
        v.files += 1;
        v.bytes = v.bytes.saturating_add(r.size);
        Ok(false)
    })?;
    for item in fs::read_dir(root.join("pending"))? {
        let item = item?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| io::Error::other("invalid pending name"))?;
        if name.starts_with('.') {
            continue;
        }
        let r = crate::pool::read_record(&item.path(), &name)?;
        loads.entry(r.id).or_default().pending += 1;
    }
    Ok(loads)
}

// Equalize the fraction used on same-tier volumes. A whole-file move
// must strictly shrink the gap even if it crosses the ideal midpoint.
#[cfg(any(target_os = "linux", test))]
fn improves(a: u64, ca: u64, b: u64, cb: u64, size: u64, percent: u64) -> bool {
    if ca == 0 || cb == 0 || size == 0 || percent == 0 {
        return false;
    }
    let (x, y) = (
        u128::from(a) * u128::from(cb),
        u128::from(b) * u128::from(ca),
    );
    let gap = x.saturating_sub(y);
    gap > (x / 100) * u128::from(percent) + ((x % 100) * u128::from(percent)) / 100
        && gap.saturating_mul(2)
            > (u128::from(ca) + u128::from(cb)).saturating_mul(u128::from(size))
}

#[cfg(target_os = "linux")]
pub struct Transfer {
    pub name: String,
    pub old: Record,
    pub dst: u64,
}

// Plan a bounded group using projected byte counts. Copy one at a time
// so a new control request can invalidate the rest between commits.
#[cfg(target_os = "linux")]
pub fn plan(
    pool: &str,
    opts: Options,
    active: &Active,
    disks: &mut Vec<Session>,
    draining: bool,
) -> io::Result<std::collections::VecDeque<Transfer>> {
    let members = targets(pool)?;
    let mut queue = std::collections::VecDeque::new();
    if members.len() < 2 {
        return Ok(queue);
    }
    // A two-tier pair has no same-medium load comparisons or destination
    // ties. Avoid an extra full receipt walk on every background tick.
    let pair = !draining && members.len() == 2 && members[0].medium != members[1].medium;
    let mut loads = if pair {
        HashMap::new()
    } else {
        inventory(pool)?
    };
    if draining
        && !members
            .iter()
            .any(|m| m.draining && loads.get(&m.id).is_some_and(|l| l.files > 0))
    {
        return Ok(queue);
    }
    let missing: Vec<_> = members
        .iter()
        .filter(|t| !disks.iter().any(|s| s.node.id == t.id))
        .cloned()
        .collect();
    disks.extend(available(&missing, true));
    let mut unavailable = HashSet::new();
    for disk in disks.iter_mut() {
        if disk.refresh().is_err() {
            unavailable.insert(disk.node.id);
            disk.node.writable = false;
        }
    }
    let capacity: HashMap<_, _> = disks
        .iter()
        .map(|d| (d.node.id, d.capacity.max(1)))
        .collect();
    let mut reserved = HashMap::<u64, u64>::new();
    let mut candidates = Vec::with_capacity(disks.len());
    let root = Path::new(pool);
    let mut blocked = false;
    walk(&root.join("files"), "", &mut |name| {
        let old = record(pool, name)?;
        let Some(src) = disks.iter().find(|s| s.node.id == old.id) else {
            return Ok(false);
        };
        if pair
            && (src.node.medium == Medium::Ssd
                || old.size > Policy::default().small_bytes
                || old.size >= opts.minimum)
        {
            return Ok(false);
        }
        if unavailable.contains(&old.id)
            || src.draining() != draining
            || (!draining && !src.node.writable)
            || active.lock().unwrap().contains(name)
            || root.join("pending").join(name).try_exists()?
        {
            return Ok(false);
        }
        let kind = Kind::parse(&old.hash)?;
        candidates.clear();
        for dst in disks.iter() {
            if dst.node.id == old.id || dst.draining() || (kind == Kind::Blake3 && !dst.indexed) {
                continue;
            }
            let mut n = dst.node_for(kind);
            let bytes = reserved.get(&n.id).copied().unwrap_or(0);
            n.available_bytes = n.available_bytes.saturating_sub(bytes);
            n.write_budget_bytes = n.write_budget_bytes.saturating_sub(bytes);
            n.daily_left = n.daily_left.saturating_sub(bytes);
            if !draining {
                if n.daily_left < old.size {
                    continue;
                }
                if src.node.medium != n.medium {
                    // Never promote a small file eligible for immediate cooling.
                    if n.medium == Medium::Ssd
                        && old.size <= Policy::default().small_bytes
                        && old.size < opts.minimum
                    {
                        candidates.push(n);
                    }
                    continue;
                }
                let used = |id| loads.get(&id).map_or(0, |v| v.bytes);
                if !improves(
                    used(old.id),
                    src.capacity,
                    used(n.id),
                    dst.capacity,
                    old.size,
                    opts.balance,
                ) {
                    continue;
                }
            }
            candidates.push(n);
        }
        let policy = Policy::default();
        let req = Request {
            bytes: old.size,
            sync: true,
            hint: Hint::Auto,
        };
        let choice = if draining {
            policy.choose(
                candidates.iter().filter(|n| n.medium == src.node.medium),
                0,
                opts.ingress,
                req,
            )
        } else {
            None
        }
        .or_else(|| policy.choose(&candidates, 0, opts.ingress, req));
        if let Some(preferred) = choice {
            // Include the impact of earlier reservations in the batch.
            // Among eligible peers of the chosen tier, fill the least
            // occupied first. Use the normal wear/ETA choice to break ties.
            let dst = candidates
                .iter()
                .filter(|n| {
                    n.medium == preferred.medium
                        && n.writable
                        && n.available_bytes >= old.size
                        && n.write_budget_bytes >= old.size
                        && n.profile.sync_us.is_some()
                        && (n.daily_left >= old.size || preferred.id == n.id)
                })
                .min_by_key(|n| {
                    let capacity = capacity[&n.id];
                    let projected = loads
                        .get(&n.id)
                        .map_or(0, |l| l.bytes)
                        .saturating_add(old.size);
                    (
                        (u128::from(projected) << 48) / u128::from(capacity),
                        n.id != preferred.id,
                        n.id,
                    )
                })
                .unwrap();
            *reserved.entry(dst.id).or_default() += old.size;
            let from = loads.entry(old.id).or_default();
            from.bytes = from.bytes.saturating_sub(old.size);
            let to = loads.entry(dst.id).or_default();
            to.bytes = to.bytes.saturating_add(old.size);
            queue.push_back(Transfer {
                name: name.to_owned(),
                old,
                dst: dst.id,
            });
            return Ok(queue.len() >= 32);
        }
        blocked |= draining;
        Ok(false)
    })?;
    check(
        !blocked || !queue.is_empty(),
        "drain waiting for eligible destination, free space or budget",
    )?;
    Ok(queue)
}

#[cfg(target_os = "linux")]
pub fn transfer(
    pool: &str,
    mirror: &crate::catalog::Mirror,
    active: &Active,
    disks: &mut [Session],
    sources: &mut HashMap<u64, Session>,
    job: Transfer,
) -> io::Result<()> {
    let Transfer { name, old, dst } = job;
    if active.lock().unwrap().contains(&name)
        || !record(pool, &name).is_ok_and(|r| r == old)
        || Path::new(pool).join("pending").join(&name).try_exists()?
    {
        return Ok(());
    }
    let dst = disks
        .iter_mut()
        .find(|s| s.node.id == dst && !s.draining())
        .ok_or_else(|| io::Error::other("target removed"))?;
    let src = old.reader(pool, sources)?;
    relocate(pool, mirror, active, &name, &old, src, dst, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn balance_converges_without_bouncing_whole_files() {
        assert!(improves(60, 100, 0, 100, 10, 10));
        assert!(!improves(10, 100, 0, 100, 10, 10));
        assert!(!improves(50, 100, 46, 100, 1, 10));
        assert!(improves(50, 100, 50, 200, 10, 10));
        assert!(!improves(50, 100, 100, 200, 10, 10));
        assert!(!improves(100, 100, 0, 100, 1, 0));
    }
}
