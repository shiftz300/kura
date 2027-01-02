//! Explicit maintenance only. Never create a missing catalog, infer a path
//! from an unclaimed key, or treat an unreachable volume as an empty one.
use crate::{
    catalog, migration,
    pool::{self, Record},
    session::{self, Session},
    wire::*,
};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
};

#[derive(Default)]
struct Report {
    issues: usize,
    checked: usize,
    bytes: u128,
}

impl Report {
    fn problem(&mut self, code: &str, detail: impl std::fmt::Display) {
        self.issues += 1;
        println!("{code}\t{detail}");
    }
}

struct Expected {
    name: String,
    hash: String,
    size: u64,
    optional: bool,
    seen: bool,
}

type Keys = HashMap<String, Expected>;

#[derive(Default)]
struct Scan {
    volumes: HashMap<u64, Keys>,
    index: Option<catalog::Index>,
    pending: Vec<String>,
    moving: Option<String>,
    report: Report,
    count: usize,
}

fn same_link(a: &Path, b: &Path) -> bool {
    match (a.symlink_metadata(), b.symlink_metadata()) {
        (Ok(a), Ok(b)) => a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

impl Scan {
    fn register(&mut self, name: &str, r: Record, optional: bool) {
        let keys = self.volumes.entry(r.id).or_default();
        match keys.entry(r.key) {
            Entry::Occupied(v) => self.report.problem(
                "duplicate-key",
                format_args!("{}\t{}\t{}\t{name}", r.id, v.key(), v.get().name),
            ),
            Entry::Vacant(v) => {
                v.insert(Expected {
                    name: name.into(),
                    hash: r.hash,
                    size: r.size,
                    optional,
                    seen: false,
                });
            }
        }
    }

    fn receipts(&mut self, root: &Path, dir: &Path, prefix: &str, pending: bool) -> io::Result<()> {
        if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            self.report.problem("bad-directory", dir.display());
            return Ok(());
        }
        for item in fs::read_dir(dir)? {
            let item = item?;
            let leaf = item.file_name();
            let Some(leaf) = leaf.to_str() else {
                self.report
                    .problem("invalid-name", format_args!("{leaf:?}"));
                continue;
            };
            let name = format!("{prefix}{leaf}");
            if pool::logical(&name).is_err() || (pending && name_ok(&name).is_err()) {
                self.report
                    .problem("invalid-receipt-name", format_args!("{name:?}"));
                continue;
            }
            let ty = item.file_type()?;
            if ty.is_dir() && !pending {
                if let Some(index) = &mut self.index
                    && index.files.remove(&name) != Some(None)
                {
                    self.report.problem("directory-diverged", &name);
                }
                self.receipts(root, &item.path(), &format!("{name}/"), false)?;
                continue;
            }
            if !ty.is_file() {
                self.report.problem("unsafe-receipt", name);
                continue;
            }
            let r = match pool::read_record(&item.path(), &name) {
                Ok(r) => r,
                Err(e) => {
                    self.report
                        .problem("bad-receipt", format_args!("{name}\t{e}"));
                    continue;
                }
            };
            if let Some(view) = &mut self.index {
                if pending {
                    if view.pending.remove(&name).is_some_and(|p| p != r) {
                        self.report.problem("pending-diverged", &name);
                    }
                    // A crash can leave the exact published receipt in pending.
                    if view.files.get(&name).and_then(Option::as_ref) == Some(&r) {
                        view.files.remove(&name);
                    }
                } else {
                    let prior = view.files.remove(&name).flatten();
                    // A crash after the receipt swap can leave the replica
                    // one step behind. Only the exact logged A -> B is valid.
                    let swapped = view.moving.as_ref().is_some_and(|(path, a, b)| {
                        path == &name && prior.as_ref() == Some(a) && b == &r
                    });
                    if prior.as_ref() != Some(&r) && !swapped {
                        self.report.problem("receipt-diverged", &name);
                    }
                }
            }
            if pending {
                let published = root.join("files").join(&name);
                self.pending.push(name.clone());
                if same_link(&published, &item.path()) {
                    continue;
                }
                if published.try_exists()? {
                    self.report.problem("pending-conflict", &name);
                }
            } else {
                self.count += 1;
            }
            self.register(&name, r, false);
        }
        Ok(())
    }

    fn moves(&mut self, root: &Path) {
        match migration::journal(root) {
            Ok(Some((name, a, b))) => {
                if let Some(view) = &mut self.index
                    && view
                        .moving
                        .take()
                        .is_some_and(|(path, x, y)| path != name || x != a || y != b)
                {
                    self.report.problem("move-diverged", &name);
                }
                let matches = |r: &Record| {
                    self.volumes
                        .get(&r.id)
                        .and_then(|k| k.get(&r.key))
                        .is_some_and(|v| v.name == name && v.hash == r.hash && v.size == r.size)
                };
                if self.pending.contains(&name) || matches(&a) == matches(&b) {
                    self.report.problem("move-conflict", name);
                    return;
                }
                let spare = if matches(&a) { b } else { a };
                // The unused key may not have been committed yet, or may
                // already have been retired. If present it must verify too.
                self.register(&name, spare, true);
                self.moving = Some(name);
            }
            Err(e) => self.report.problem("bad-move", e),
            Ok(None) => {}
        }
    }

    fn findings(&self) -> usize {
        self.report.issues + self.pending.len() + usize::from(self.moving.is_some())
    }
}

fn check_replica(
    id: u64,
    expected: Option<(u64, u64)>,
    info: &str,
    report: &mut Report,
) -> io::Result<Option<String>> {
    if info == "INVALID" {
        report.problem("bad-replica", id);
        return Ok(None);
    }
    if info == "NONE" {
        if expected.is_some() {
            report.problem("missing-replica", id);
        }
        return Ok(None);
    }
    let mut parts = info.split(' ');
    let pool = number(parts.next().unwrap_or(""))?;
    let rev = number(parts.next().unwrap_or(""))?;
    let fingerprint = parts.next().unwrap_or("");
    check(
        fingerprint.len() == 64 && parts.next().is_none(),
        "invalid replica response",
    )?;
    let code = match expected {
        None => "unexpected-replica",
        Some((p, _)) if pool != p => "foreign-replica",
        Some((_, r)) if rev < r => "stale-replica",
        Some((_, r)) if rev > r => "newer-replica",
        _ => return Ok(Some(fingerprint.into())),
    };
    report.problem(code, format_args!("{id}\trevision={rev}"));
    Ok(None)
}

fn inspect(
    link: &mut Session,
    keys: &mut Keys,
    generation: Option<(u64, u64)>,
    deep: bool,
    report: &mut Report,
) -> io::Result<Option<String>> {
    let id = link.node.id;
    send(link.channel.get_mut(), "INVENTORY")?;
    let first = line(&mut link.channel)?;
    let meta = first
        .strip_prefix("INVENTORY ")
        .ok_or_else(|| io::Error::other("upgrade the volume worker"))?;
    let fingerprint = check_replica(id, generation, meta, report)?;
    loop {
        let row = line(&mut link.channel)?;
        if row == "END" {
            break;
        }
        if let Some(name) = row.strip_prefix("EXTRA ") {
            report.problem("extra-entry", format_args!("{id}\t{name}"));
            continue;
        }
        let (size, key) = if let Some(key) = row.strip_prefix("INVALID ") {
            (None, key)
        } else {
            let (len, key) = row
                .strip_prefix("FILE ")
                .and_then(|s| s.split_once(' '))
                .ok_or_else(|| io::Error::other("bad inventory row"))?;
            (Some(number(len)?), key)
        };
        name_ok(key)?;
        let Some(v) = keys.get_mut(key) else {
            report.problem(
                if size.is_some() {
                    "orphan"
                } else {
                    "unknown-entry"
                },
                format_args!("{id}\t{key}"),
            );
            continue;
        };
        check(!v.seen, "duplicate inventory row")?;
        v.seen = true;
        match size {
            None => report.problem("invalid-object", format_args!("{id}\t{}\t{key}", v.name)),
            Some(n) if n != v.size => report.problem(
                "size-mismatch",
                format_args!("{id}\t{}\texpected={} actual={n}", v.name, v.size),
            ),
            Some(_) => {
                report.checked += 1;
                report.bytes += u128::from(v.size);
                continue;
            }
        }
        v.hash.clear();
    }
    for (key, v) in keys.iter() {
        if !v.seen && !v.optional {
            report.problem("missing", format_args!("{id}\t{}\t{key}", v.name));
        }
    }
    if deep {
        let mut entries = keys.iter().filter(|(_, v)| v.seen && !v.hash.is_empty());
        let mut batch = Vec::with_capacity(session::CHECK_WINDOW);
        loop {
            batch.clear();
            batch.extend(entries.by_ref().take(session::CHECK_WINDOW));
            if batch.is_empty() {
                break;
            }
            let passed =
                link.check_many(batch.iter().map(|(key, v)| (key.as_str(), v.hash.as_str())))?;
            for ((key, v), ok) in batch.iter().zip(passed) {
                if !ok {
                    report.problem("unverified", format_args!("{id}\t{}\t{key}", v.name));
                }
            }
        }
    }
    Ok(fingerprint)
}

fn scan(pool: &str, deep: bool) -> io::Result<Scan> {
    let root = Path::new(pool);
    let targets = session::targets(pool)?;
    let mut s = Scan::default();
    let generation = if trusted_file(&root.join(".catalog-state"), 512)? {
        match catalog::generation(root) {
            Ok(v) => v,
            Err(e) => {
                s.report.problem("bad-catalog-state", e);
                None
            }
        }
    } else {
        None
    };
    if deep && let Some(stamp) = generation {
        // Read just one copy of the metadata. Each worker separately
        // verifies its own copy and reports a compact history fingerprint.
        s.index = targets
            .iter()
            .find_map(|t| catalog::index(&mut t.shared().ok()?, stamp).ok());
        if s.index.is_none() {
            s.report
                .problem("unverified-history", "no readable matching revision");
        }
    }
    s.receipts(root, &root.join("files"), "", false)?;
    s.receipts(root, &root.join("pending"), "", true)?;
    if trusted_file(&root.join("moving"), 4096)? {
        s.moves(root);
    }
    for item in fs::read_dir(root)? {
        let name = item?.file_name();
        if name.as_encoded_bytes().starts_with(b".tmp") {
            s.report
                .problem("temporary-entry", format_args!("{name:?}"));
        } else if name.as_encoded_bytes().starts_with(b".edit-") {
            s.report.problem("unsaved-edit", format_args!("{name:?}"));
        }
    }
    if let Some(view) = s.index.take() {
        for path in view.files.keys().chain(view.pending.keys()) {
            s.report.problem("missing-receipt", path);
        }
        if let Some((name, ..)) = view.moving {
            s.report.problem("missing-move", name);
        }
    }
    if trusted_file(&root.join(".catalog-open"), 512)? && s.pending.is_empty() && s.moving.is_none()
    {
        s.report.problem(
            "unclean-catalog",
            "inspect the primary before running protect",
        );
    }
    let known: HashSet<_> = targets.iter().map(|t| t.id).collect();
    for (id, keys) in &s.volumes {
        if !known.contains(id) {
            s.report
                .problem("unknown-volume", format_args!("{id}\tkeys={}", keys.len()));
        }
    }
    let mut fingerprints = HashSet::new();
    // At most four independent sessions, with no file payloads crossing
    // the network. Do not classify unreported keys on an interrupted scan.
    for group in targets.chunks(4) {
        std::thread::scope(|scope| {
            let mut tasks = Vec::new();
            for t in group {
                let mut keys = s.volumes.remove(&t.id).unwrap_or_default();
                tasks.push(scope.spawn(move || {
                    let mut report = Report::default();
                    let fingerprint = match t.shared() {
                        Err(e) => {
                            report.problem(
                                "offline",
                                format_args!("{}\tkeys={}\t{e}", t.id, keys.len()),
                            );
                            None
                        }
                        Ok(mut link) => {
                            match inspect(&mut link, &mut keys, generation, deep, &mut report) {
                                Ok(v) => v,
                                Err(e) => {
                                    report.problem("incomplete", format_args!("{}\t{e}", t.id));
                                    None
                                }
                            }
                        }
                    };
                    (report, fingerprint)
                }));
            }
            for task in tasks {
                let (r, fp) = task
                    .join()
                    .map_err(|_| io::Error::other("scan worker stopped"))?;
                s.report.issues += r.issues;
                s.report.checked += r.checked;
                s.report.bytes += r.bytes;
                if let Some(fp) = fp {
                    fingerprints.insert(fp);
                }
            }
            Ok::<_, io::Error>(())
        })?;
    }
    if fingerprints.len() > 1 {
        s.report
            .problem("divergent-replicas", "same revision, different history");
    }
    for name in &s.pending {
        println!("pending\t{name}");
    }
    if let Some(name) = &s.moving {
        println!("unfinished-move\t{name}");
    }
    println!(
        "fsck {}  files={}  checked={}  MB={:.2}  issues={}",
        if deep { "deep" } else { "quick" },
        s.count,
        s.report.checked,
        s.report.bytes as f64 / 1e6,
        s.findings()
    );
    Ok(s)
}

fn trusted_file(path: &Path, max: u64) -> io::Result<bool> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        Ok(m) => {
            check(
                m.is_file() && m.len() <= max,
                &format!("unsafe file {}", path.display()),
            )?;
            Ok(true)
        }
    }
}

pub fn run(args: Vec<String>) -> io::Result<bool> {
    let (pool, deep, repair) = match args.as_slice() {
        [p] if !p.starts_with("--") => (p, false, false),
        [p, flag] if flag == "--deep" || flag == "--repair" => (p, true, flag == "--repair"),
        _ => return Err(crate::cli::invalid("fsck")),
    };
    let root = Path::new(pool);
    let path = root.join(".writer");
    check(
        trusted_file(&path, 4096)? && trusted_file(&root.join("nodes"), 16 << 20)?,
        "missing pool lock or nodes file; check the coordinator directory",
    )?;
    // pool::lock creates missing subdirectories. A checker must not do so.
    let lock = File::open(path)?;
    (if repair {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    })
    .map_err(|_| {
        io::Error::other("pool busy — unmount before fsck, or use kura audit for a live check")
    })?;
    trusted_file(&root.join(".catalog-members"), 16 << 20)?;
    let s = scan(pool, deep)?;
    if s.findings() == 0 {
        return Ok(true);
    }
    if s.report.issues > 0 {
        eprintln!(
            "Unresolved findings. Preserve the catalog and all volume data. No repairs performed."
        );
        return Ok(false);
    }
    if !repair {
        eprintln!("Run kura fsck {pool:?} --repair to verify and finish pending operations.");
        return Ok(false);
    }
    let mirror = catalog::Mirror::open(pool)?;
    if s.moving.is_some() {
        migration::resume(pool, &mirror)?;
    }
    for name in s.pending {
        pool::recover_locked(pool, &name, &mirror)?;
    }
    drop(mirror);
    Ok(scan(pool, true)?.findings() == 0)
}
