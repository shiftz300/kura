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

fn digest(stamp: Stamp, data: &[u8]) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(stamp.text().as_bytes());
    hash.update(b"\n");
    hash.update(data);
    hash.finalize().to_hex().to_string()
}

fn header(line: &str) -> io::Result<(Stamp, u64, &str)> {
    let mut fields = line.rsplitn(3, ' ');
    let hash = fields.next().unwrap_or("");
    let size = number(fields.next().unwrap_or(""))?;
    let stamp = Stamp::parse(fields.next().unwrap_or(""))?;
    check(size <= MAX && hash.len() == 64, "invalid catalog header")?;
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

// The metadata file is outside the data-key namespace. The volume marker
// binds this session to the right disk even when a mountpoint disappears.
pub fn serve(dir: &File, io: &mut Channel, request: &str) -> io::Result<()> {
    if request == "CATALOG" || request == "CATINFO" {
        let file = match open_copy() {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return send(io.get_mut(), "NONE"),
            Err(e) => return Err(e),
        };
        check(file.metadata()?.len() <= MAX + 512, "catalog too large")?;
        let mut reader = io::BufReader::new(file);
        let h = line(&mut reader)?;
        let (stamp, size, _) = header(&h)?;
        check(
            reader.get_ref().metadata()?.len() == h.len() as u64 + 1 + size,
            "incomplete catalog",
        )?;
        if request == "CATINFO" {
            return send(io.get_mut(), &stamp.text());
        }
        send(io.get_mut(), &h)?;
        io::copy(&mut reader, io.get_mut())?;
        return io.get_mut().flush();
    }
    let h = request
        .strip_prefix("SNAPSHOT ")
        .ok_or_else(|| io::Error::other("invalid snapshot"))?;
    let (stamp, _, _) = header(h)?;
    match open_copy() {
        Ok(file) => {
            let old = line(&mut io::BufReader::new(file))?;
            let prior = header(&old)?.0;
            if prior.pool != stamp.pool || prior.seq >= stamp.seq {
                return send(io.get_mut(), "CONFLICT");
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    send(io.get_mut(), "READY")?;
    let (_, body) = read_body(io, h)?;
    let mut tmp = tempfile::NamedTempFile::new_in(".")?;
    writeln!(tmp, "{h}")?;
    tmp.write_all(&body)?;
    tmp.as_file().sync_all()?;
    tmp.persist(COPY).map_err(|e| e.error)?;
    dir.sync_all()?;
    send(io.get_mut(), "SAVED")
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
        for row in fs::read_to_string(root.join(".catalog-members"))?.lines() {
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
    send(link.channel.get_mut(), "CATALOG")?;
    let h = line(&mut link.channel)?;
    if h == "NONE" {
        return Ok(None);
    }
    read_body(&mut link.channel, &h).map(Some)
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
    Mirror::connect(pool, mode)?.save(pool, mode)
}

// One set of metadata links for the lifetime of the writer lock. A failed
// peer gets no further traffic until the next mount or CLI invocation.
#[derive(Default)]
pub struct Mirror {
    links: Option<std::sync::Mutex<Vec<Session>>>,
    count: usize,
}

impl Mirror {
    pub fn open(pool: &str) -> io::Result<Self> {
        Self::connect(pool, Mode::Write)
    }

    // Only an explicit protect command may initialize a new catalog ID.
    fn connect(pool: &str, mode: Mode) -> io::Result<Self> {
        let root = Path::new(pool);
        let path = root.join(STATE);
        let stamp = if path.try_exists()? {
            Some(Stamp::parse(fs::read_to_string(&path)?.trim())?)
        } else if mode != Mode::Write {
            None
        } else {
            return Ok(Self::default());
        };
        let targets = session::targets(pool)?;
        let count = targets.len();
        if stamp.is_none() {
            check(count >= 2, "protection needs two distinct volumes")?;
        }
        let mut links = Vec::new();
        for (id, conn) in session::dial_metadata(&targets) {
            let result = conn.and_then(|mut link| {
                send(link.channel.get_mut(), "CATINFO")?;
                let info = line(&mut link.channel)?;
                let prior = if info == "NONE" {
                    None
                } else {
                    Some(Stamp::parse(&info)?)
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
                    links.push(link)
                }
                Err(e) => eprintln!("metadata degraded: volume {id}: {e}"),
            }
        }
        check(!links.is_empty(), "no available metadata volumes")?;
        if stamp.is_none() {
            check(
                links.len() == count || mode == Mode::ProtectDegraded,
                "connect all volumes for initial protection or explicitly use --degraded",
            )?;
            let first = Stamp {
                pool: getrandom::u64().map_err(io::Error::other)?,
                seq: 0,
            };
            migration::replace(root, &path, &first.text(), None)?;
        }
        Ok(Self {
            links: Some(std::sync::Mutex::new(links)),
            count,
        })
    }

    pub fn checkpoint(&self, pool: &str) -> io::Result<()> {
        self.save(pool, Mode::Write)
    }

    fn save(&self, pool: &str, mode: Mode) -> io::Result<()> {
        let Some(links) = &self.links else {
            return Ok(());
        };
        let mut links = links
            .lock()
            .map_err(|_| io::Error::other("catalog checkpoint interrupted"))?;
        let root = Path::new(pool);
        let path = root.join(STATE);
        let mut stamp = Stamp::parse(fs::read_to_string(&path)?.trim())?;
        stamp.seq = stamp
            .seq
            .checked_add(1)
            .ok_or_else(|| io::Error::other("catalog revision overflow"))?;
        let data = snapshot(root)?;
        migration::replace(root, &path, &stamp.text(), None)?;
        let h = format!(
            "SNAPSHOT {} {} {}",
            stamp.text(),
            data.len(),
            digest(stamp, &data)
        );
        links.retain_mut(|link| {
            let result = (|| -> io::Result<()> {
                send(link.channel.get_mut(), &h)?;
                let reply = line(&mut link.channel)?;
                check(reply == "READY", &format!("snapshot refused: {reply}"))?;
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
                links.len(),
                self.count
            );
        }
        check(
            !links.is_empty() && (mode != Mode::Protect || links.len() == self.count),
            "catalog not fully replicated; retain coordinator and retry protect",
        )
    }
}

fn decode(root: &Path, data: &[u8]) -> io::Result<HashMap<u64, String>> {
    let text = std::str::from_utf8(data).map_err(io::Error::other)?;
    let mut routes = HashMap::new();
    for row in text.lines() {
        let parts: Vec<_> = row.split('\t').collect();
        let (path, body) = match parts.as_slice() {
            ["N", route] => {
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
        check(!path.try_exists()?, "duplicate catalog entry")?;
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
    let routes = decode(root, &data)?;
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
    }
    let targets = session::targets(pool)?;
    check(
        targets.iter().all(|t| routes.contains_key(&t.id)),
        "unrecognized volume in recovery config",
    )?;
    File::open(&config)?.sync_all()?;
    migration::replace(root, &root.join(STATE), &stamp.text(), None)?;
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

pub fn audit(pool: &str) -> io::Result<()> {
    let mut links: HashMap<_, _> = session::available(&session::targets(pool)?, true)
        .into_iter()
        .map(|s| (s.node.id, s))
        .collect();
    let mut missing = HashSet::new();
    let files = Path::new(pool).join("files");
    if files.try_exists()? {
        pool::walk(&files, "", &mut |name| {
            let r = pool::record(pool, name)?;
            let status = match links.get_mut(&r.id) {
                None => "offline",
                Some(s) => {
                    if s.checked(&r.key, &r.hash, false).is_ok() {
                        "ok"
                    } else {
                        "unverified"
                    }
                }
            };
            if status != "ok" {
                missing.insert(r.id);
            }
            println!("{status}\t{}\t{}\t{name}", r.id, r.size);
            Ok(false)
        })?;
    }
    check(
        missing.is_empty(),
        "some files are offline or failed verification",
    )
}
