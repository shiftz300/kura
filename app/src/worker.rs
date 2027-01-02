use crate::{
    checksum::{Cache, Index, Kind, Stamp, Verified},
    cow::Version,
    wire::*,
};
use kura_backend::{Access, Backend, Request, file::FileDevice};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufRead, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

const MARKER: &str = ".kura-id";

pub fn init(root: &str) -> io::Result<u64> {
    let id = getrandom::u64().map_err(io::Error::other)?;
    fs::DirBuilder::new().mode(0o700).create(root)?;
    let mut marker = File::options()
        .write(true)
        .create_new(true)
        .open(Path::new(root).join(MARKER))?;
    writeln!(marker, "{id}")?;
    marker.sync_all()?;
    File::open(root)?.sync_all()?;
    let parent = Path::new(root)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()?;
    Ok(id)
}

fn free(dir: &File) -> io::Result<u64> {
    let fs = rustix::fs::fstatvfs(dir)?;
    if fs.f_flag.contains(rustix::fs::StatVfsMountFlags::RDONLY)
        || rustix::fs::access(".", rustix::fs::Access::WRITE_OK).is_err()
    {
        return Ok(0);
    }
    Ok(fs.f_bavail.saturating_mul(fs.f_frsize))
}

pub fn serve(root: &str, id: &str, shared: bool, catalog: Option<&str>) -> io::Result<()> {
    // This single-threaded subprocess stays anchored to the original directory.
    let staging = catalog.map(File::open).transpose()?;
    std::env::set_current_dir(root)?;
    handle(
        id,
        shared,
        channel(Pipes(io::stdin(), io::stdout())),
        staging,
    )
}

pub fn handle(id: &str, shared: bool, mut input: Channel, staging: Option<File>) -> io::Result<()> {
    let dir = File::open(".")?;
    let marker = File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(MARKER)?;
    // Keep the identity pinned even while a CLI import is running. Published
    // versions are immutable, so pure readers need no writer reservation.
    marker.try_lock_shared().map_err(io::Error::other)?;
    let mut reserved = !shared;
    if reserved {
        dir.try_lock().map_err(io::Error::other)?;
    }
    expect(&mut io::BufReader::new(&marker), id)?;
    let stat = rustix::fs::fstatvfs(&dir)?;
    let capacity = stat.f_blocks.saturating_mul(stat.f_frsize);
    send(
        input.get_mut(),
        &format!("{VERSION} {id} {} {capacity}", free(&dir)?),
    )?;
    // Only local range readers need a larger pipe. The kernel allocates
    // payload pages on demand. Keep the default if a quota prevents growth.
    #[cfg(target_os = "linux")]
    let mut tune_reader = staging.is_some();
    let mut cache = Cache::default();
    let mut replica = crate::catalog::Replica::default();
    while !input.fill_buf()?.is_empty() {
        // This permission only covers the immediate post-patch cleanup.
        let previous = cache.retire.take();
        let request = line(&mut input)?;
        // A mount and its mover can write together under the catalog lock.
        // Any mutating command needs the shared directory reservation and
        // cannot enter while an independent importer owns it exclusively.
        if !reserved
            && !matches!(
                request.split(' ').next(),
                Some(
                    "LOGINFO"
                        | "HISTORY"
                        | "CATINFO"
                        | "CATALOG"
                        | "STAT"
                        | "GET"
                        | "READ"
                        | "CHECK"
                        | "INVENTORY"
                        | "RECOVER"
                )
            )
        {
            dir.try_lock_shared().map_err(io::Error::other)?;
            reserved = true;
        }
        if matches!(
            request.split(' ').next(),
            Some("LOGINFO" | "HISTORY" | "CATINFO" | "CATALOG" | "SNAPSHOT" | "APPEND")
        ) {
            replica.serve(&dir, &mut input, &request)?;
        } else if request == "INVENTORY" {
            inventory(&mut input)?;
        } else if let Some(args) = request.strip_prefix("CLONE ") {
            let (floor, args) = args
                .split_once(' ')
                .ok_or_else(|| io::Error::other("missing clone reserve"))?;
            check(free(&dir)? > number(floor)?, "insufficient space for clone")?;
            crate::cow::clone_version(&dir, &mut input, args)?;
        } else if matches!(request.as_str(), "FRESH" | "EMPTY") {
            let mut empty = true;
            for item in fs::read_dir(".")? {
                let item = item?;
                if item.file_name() == MARKER {
                    continue;
                }
                if request == "EMPTY"
                    && item.file_name() == ".kura-catalog"
                    && item.file_type()?.is_file()
                {
                    continue;
                }
                empty = false;
                break;
            }
            send(input.get_mut(), if empty { "EMPTY" } else { "OCCUPIED" })?;
        } else if request == "COW" {
            let method = crate::cow::probe()?;
            send(input.get_mut(), method)?;
        } else if request == "STAT" {
            send(input.get_mut(), &free(&dir)?.to_string())?;
        } else if let Some(args) = request.strip_prefix("READ ") {
            let mut fields = args.splitn(3, ' ');
            let offset = number(fields.next().unwrap_or(""))?;
            let n = number(fields.next().unwrap_or(""))?;
            check(n <= MIB, "range too large")?;
            let name = fields.next().unwrap_or("");
            name_ok(name)?;
            #[cfg(target_os = "linux")]
            if tune_reader && n >= 128 << 10 {
                tune_reader = false;
                let _ = rustix::pipe::fcntl_setpipe_size(io::stdout(), BLOCK);
            }
            // Keep the short header and its first data bytes in one write.
            const HEADER: &[u8] = b"DATA\n";
            let mut buf = vec![0; HEADER.len() + n as usize];
            let (header, data) = buf.split_at_mut(HEADER.len());
            header.copy_from_slice(HEADER);
            // A failed range has emitted no payload. Fail this request only,
            // keeping the volume session aligned for other open files.
            if let Err(e) = Version::open(name).and_then(|v| v.read_at(data, offset)) {
                eprintln!("read {name}: {e}");
                send(input.get_mut(), "ERROR")?;
                continue;
            }
            input.get_mut().write_all(&buf)?;
            input.get_mut().flush()?;
        } else if request.starts_with("CHECK ") || request.starts_with("RETIRE ") {
            let mut fields = request.splitn(3, ' ');
            let retire = fields.next() == Some("RETIRE");
            let expected = fields.next().unwrap_or("");
            let name = fields.next().unwrap_or("");
            name_ok(name)?;
            if retire && !Path::new(name).try_exists()? {
                send(input.get_mut(), "OK")?;
                continue;
            }
            let verified = Version::open(name).and_then(|mut v| {
                let size = v.len();
                let stamps = v.stamps()?;
                if !(retire && previous.is_some_and(|p| p.matches(name, expected, &stamps))) {
                    let digest = Kind::parse(expected)?.stream(&mut v, size, |_, _| Ok(()))?;
                    check(digest == expected, "version checksum mismatch")?;
                }
                Ok(v)
            });
            let Ok(version) = verified else {
                send(input.get_mut(), "ERROR")?;
                continue;
            };
            if retire {
                version.retire(name, &dir)?;
            }
            send(input.get_mut(), "OK")?;
        } else if let Some(args) = request
            .strip_prefix("GET ")
            .or_else(|| request.strip_prefix("RECOVER "))
        {
            let (length, name) = args
                .split_once(' ')
                .ok_or_else(|| io::Error::other("missing file length"))?;
            let expected = number(length)?;
            name_ok(name)?;
            let Ok(file) = Version::open(name) else {
                send(input.get_mut(), "ERROR")?;
                continue;
            };
            // Reject a stale length before sending any bytes. Otherwise a
            // failed edit leaves binary payload in the next reply header.
            let size = file.len();
            if size != expected {
                send(input.get_mut(), "ERROR")?;
                continue;
            }
            if request.starts_with("RECOVER ") {
                file.sync()?;
                dir.sync_all()?;
            }
            send(input.get_mut(), &format!("DATA {size}"))?;
            let mut file = file;
            let mut left = size;
            let mut buf = vec![0; left.min(BLOCK as u64) as usize];
            while left != 0 {
                let n = left.min(buf.len() as u64) as usize;
                file.read_exact(&mut buf[..n])?;
                input.get_mut().write_all(&buf[..n])?;
                left -= n as u64;
            }
            input.get_mut().flush()?;
        } else if let Some(args) = request
            .strip_prefix("PATCH ")
            .or_else(|| request.strip_prefix("BPATCH "))
            .or_else(|| request.strip_prefix("BCOW "))
        {
            let kind = if request.starts_with('B') {
                Kind::Blake3
            } else {
                Kind::Sha256
            };
            let (changed, args) = if request.starts_with("BCOW ") {
                let (n, args) = args
                    .split_once(' ')
                    .ok_or_else(|| io::Error::other("missing patch length"))?;
                (Some(number(n)?), args)
            } else {
                (None, args)
            };
            patch(&dir, &mut input, args, kind, &mut cache, changed)?;
        } else if let Some(args) = request.strip_prefix("PACK ") {
            receive_pack(&dir, &mut input, args)?;
        } else if let Some(args) = request
            .strip_prefix("PUT ")
            .or_else(|| request.strip_prefix("BPUT "))
            .or_else(|| request.strip_prefix("HPUT "))
            .or_else(|| request.strip_prefix("BHPUT "))
            .or_else(|| request.strip_prefix("BCLONE "))
        {
            let (stage, args) = if request.starts_with("BCLONE ") {
                let dir = staging
                    .as_ref()
                    .ok_or_else(|| io::Error::other("local staging only"))?;
                let (name, rest) = args
                    .split_once(' ')
                    .ok_or_else(|| io::Error::other("missing stage"))?;
                name_ok(name.strip_prefix(".edit-").unwrap_or(""))?;
                (Input::Clone(dir, name), rest)
            } else if request.starts_with("HPUT ") || request.starts_with("BHPUT ") {
                (Input::Rotating, args)
            } else {
                (Input::Stream, args)
            };
            let mut fields = args.splitn(3, ' ');
            let size = number(fields.next().unwrap_or(""))?;
            let reserve = number(fields.next().unwrap_or(""))?;
            let name = fields.next().unwrap_or("");
            name_ok(name)?;
            let available = free(&dir)?;
            check(
                available > 0
                    && size
                        .checked_add(reserve)
                        .is_some_and(|need| available >= need),
                "insufficient disk space",
            )?;
            if fs::symlink_metadata(name).is_ok() {
                send(input.get_mut(), "EXISTS")?;
                continue;
            }
            let kind = if request.starts_with('B') {
                Kind::Blake3
            } else {
                Kind::Sha256
            };
            receive(&dir, &mut input, name, size, kind, stage, &mut cache)?;
        } else {
            return Err(io::Error::other("unknown command"));
        }
    }
    Ok(())
}

// Stream one bounded line per physical key. The fast path uses directory
// metadata only for ordinary files and never follows a symlink.
fn inventory(input: &mut Channel) -> io::Result<()> {
    let mut out = io::BufWriter::with_capacity(32 * 1024, input.get_mut());
    let meta = crate::catalog::replica_info().unwrap_or_else(|_| "INVALID".into());
    writeln!(out, "INVENTORY {meta}")?;
    for item in fs::read_dir(".")? {
        let item = item?;
        let name = item.file_name();
        if name == MARKER || name == ".kura-catalog" {
            continue;
        }
        let Some(key) = name.to_str().filter(|s| name_ok(s).is_ok()) else {
            let label: String = name.to_string_lossy().escape_default().take(420).collect();
            writeln!(out, "EXTRA {label}")?;
            continue;
        };
        let size = item.file_type().and_then(|ty| {
            if ty.is_file() {
                Ok(item.metadata()?.len())
            } else if ty.is_dir() {
                Version::checked_layout(key)
            } else {
                Err(io::Error::other("unexpected object type"))
            }
        });
        match size {
            Ok(n) => writeln!(out, "FILE {n} {key}")?,
            Err(_) => writeln!(out, "INVALID {key}")?,
        }
    }
    writeln!(out, "END")?;
    out.flush()
}

// Only a locally launched worker receives a directory handle. Never accept
// a caller-selected path from the network. An unavailable clone is a normal
// streaming PUT, including on cross-device mounts and non-CoW filesystems.
#[cfg(target_os = "linux")]
fn clone_stage(dir: &File, name: &str, out: &File, size: u64) -> io::Result<()> {
    use rustix::fs::{OFlags, openat};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let src = File::from(openat(dir, name, flags, rustix::fs::Mode::empty())?);
    let meta = src.metadata()?;
    check(meta.is_file() && meta.len() == size, "invalid stage")?;
    rustix::fs::ioctl_ficlone(out, &src)?;
    Ok(())
}

fn write_stream(
    tmp: &File,
    input: &mut Channel,
    size: u64,
    kind: Kind,
    _rotating: bool,
) -> io::Result<String> {
    let epoch = Instant::now();
    let device = FileDevice::from_file(tmp.try_clone()?, true)?;
    let mut backend = Backend::open(
        device,
        Request {
            access: Access::ReadWriteSync,
            max_transfer: BLOCK,
            latency_ns: None,
        },
        || epoch.elapsed().as_nanos() as u64,
    )
    .map_err(io::Error::other)?;
    kind.stream(input, size, |off, data| {
        backend.write_all_at(off, data).map_err(io::Error::other)?;
        // Allow Linux to start writeback while the next window arrives.
        // The hint applies only to complete ranges of this new temporary
        // file. It cannot replace the final file and directory syncs.
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{Advice, fadvise};
            let window = if size >= 32 * MIB { 8 * MIB } else { MIB };
            let end = off + data.len() as u64;
            if (size >= 32 * MIB || _rotating && size >= 2 * MIB)
                && end.is_multiple_of(window)
                && end < size
            {
                let _ = fadvise(
                    tmp,
                    end - window,
                    std::num::NonZeroU64::new(window),
                    Advice::DontNeed,
                );
            }
        }
        Ok(())
    })
}

// Small files still need individual durability. Give
// the filesystem up to four outstanding fsyncs to commit together.
pub(super) fn sync_group<T: Sync>(files: &[(T, tempfile::NamedTempFile)]) -> io::Result<()> {
    let sync = |part: &[(T, tempfile::NamedTempFile)]| {
        part.iter().try_for_each(|(_, f)| f.as_file().sync_all())
    };
    if files.len() < 4 {
        return sync(files);
    }
    std::thread::scope(|scope| {
        let mut parts = files.chunks(files.len().div_ceil(4));
        let first = parts.next().unwrap();
        let handles: Vec<_> = parts.map(|part| scope.spawn(move || sync(part))).collect();
        let result = sync(first);
        for h in handles {
            h.join()
                .map_err(|_| io::Error::other("file sync panicked"))??;
        }
        result
    })
}

// A pack coalesces control exchanges, not file identities. Each file
// keeps its own checksum, sync barrier, physical key and recovery receipt.
fn receive_pack(dir: &File, input: &mut Channel, args: &str) -> io::Result<()> {
    let mut fields = args.splitn(3, ' ');
    let count = number(fields.next().unwrap_or(""))?;
    let floor = number(fields.next().unwrap_or(""))?;
    let kind = match fields.next() {
        Some("sha256") => Kind::Sha256,
        Some("blake3") => Kind::Blake3,
        _ => return Err(io::Error::other("invalid batch digest")),
    };
    check(
        (2..=PACK_FILES as u64).contains(&count),
        "invalid batch count",
    )?;
    let mut names = Vec::with_capacity(count as usize);
    let mut total = 0;
    for _ in 0..count {
        let header = line(input)?;
        let (len, name) = header
            .split_once(' ')
            .ok_or_else(|| io::Error::other("missing batch filename"))?;
        let size = number(len)?;
        name_ok(name)?;
        check(
            size <= MIB && total + size <= PACK_BYTES,
            "invalid batch size",
        )?;
        check(
            !names.iter().any(|(n, _)| n == name),
            "duplicate batch filename",
        )?;
        total += size;
        names.push((name.to_owned(), size));
    }
    if names
        .iter()
        .any(|(name, _)| fs::symlink_metadata(name).is_ok())
    {
        return send(input.get_mut(), "EXISTS");
    }
    let available = free(dir)?;
    check(
        available > 0 && available >= floor && total <= available - floor,
        "insufficient space for batch",
    )?;
    send(input.get_mut(), "READY")?;
    let mut staged = Vec::with_capacity(names.len());
    let mut hashes = String::new();
    for (name, size) in names {
        let tmp = tempfile::Builder::new()
            .prefix(".kura-stage-")
            .tempfile_in(".")?;
        tmp.as_file().set_len(size)?;
        let hash = write_stream(tmp.as_file(), input, size, kind, false)?;
        hashes.push_str(&hash);
        hashes.push('\n');
        staged.push((name, tmp));
    }
    input.get_mut().write_all(hashes.as_bytes())?;
    input.get_mut().flush()?;
    // Only the hidden staging files are flushed here. Overlap the remote
    // flush with the coordinator's durable receipt preparation. No physical
    // key becomes visible until both sync and COMMIT succeed.
    sync_group(&staged)?;
    expect(input, "COMMIT")?;
    for (name, tmp) in staged {
        tmp.persist_noclobber(name).map_err(|e| e.error)?;
    }
    dir.sync_all()?;
    send(input.get_mut(), &format!("DONE {}", free(dir)?))
}

enum Input<'a> {
    Stream,
    Rotating,
    Clone(&'a File, &'a str),
}

fn receive(
    dir: &File,
    input: &mut Channel,
    name: &str,
    size: u64,
    kind: Kind,
    source: Input<'_>,
    cache: &mut Cache,
) -> io::Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix(".kura-stage-")
        .tempfile_in(".")?;
    let cloned = match source {
        Input::Clone(dir, name) => {
            #[cfg(target_os = "linux")]
            {
                clone_stage(dir, name, tmp.as_file(), size).is_ok()
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (dir, name);
                false
            }
        }
        _ => false,
    };
    tmp.as_file().set_len(size)?;
    let (hash, index) = if cloned {
        send(input.get_mut(), "CLONED")?;
        Index::scan(tmp.as_file(), size, kind)?
    } else {
        send(input.get_mut(), "READY")?;
        let hash = write_stream(
            tmp.as_file(),
            input,
            size,
            kind,
            matches!(source, Input::Rotating),
        )?;
        (hash, None)
    };
    send(input.get_mut(), &hash)?;
    // The coordinator writes pending/ while this volume syncs staging.
    // A clone may be aborted after verification, so leave that path lazy.
    if !cloned {
        tmp.as_file().sync_all()?;
    }
    let decision = line(input)?;
    if cloned && decision == "ABORT" {
        return send(input.get_mut(), "ABORTED");
    }
    check(decision == "COMMIT", "expected COMMIT")?;
    if cloned {
        tmp.as_file().sync_all()?;
    }
    let published = tmp.persist_noclobber(name).map_err(|e| e.error)?;
    dir.sync_all()?;
    if let Some(index) = index {
        let stamp = Stamp::from(&published.metadata()?);
        cache.current = Some((Verified::new(name, &hash, vec![stamp]), index));
    }
    send(input.get_mut(), &format!("DONE {}", free(dir)?))
}

/// Prepare an unpublished copy on the original volume. Verify the base even
/// on reflink-capable volumes so a corrupted old version cannot be blessed.
fn patch(
    dir: &File,
    input: &mut Channel,
    args: &str,
    kind: Kind,
    cache: &mut Cache,
    changed: Option<u64>,
) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut parts = args.splitn(8, ' ');
    let mut next = || {
        parts
            .next()
            .ok_or_else(|| io::Error::other("incomplete PATCH"))
    };
    let base_len = number(next()?)?;
    let keep = number(next()?)?;
    let size = number(next()?)?;
    let count = number(next()?)?;
    let floor = number(next()?)?;
    let expected = next()?;
    let key = next()?;
    let source = next()?;
    name_ok(source)?;
    name_ok(key)?;
    check(
        keep <= base_len.min(size) && count <= MAX_EXTENTS as u64,
        "invalid patch limits",
    )?;
    let mut prepare = || -> io::Result<_> {
        let mut file = Version::open(source)?;
        check(file.len() == base_len, "stale base size")?;
        let base_kind = Kind::parse(expected)?;
        check(!Path::new(key).try_exists()?, "key exists")?;
        let space = free(dir)?;
        let needed = if keep == size && size == base_len {
            changed.unwrap_or(size)
        } else {
            size
        };
        check(
            space > floor && needed <= space - floor,
            "insufficient space",
        )?;
        let tmp = tempfile::Builder::new()
            .prefix(".kura-stage-")
            .tempfile_in(".")?;
        let cloned = file.plain() && crate::cow::reflink(tmp.as_file(), &file.base)?;
        let overlay = if !cloned
            && keep == size
            && size == base_len
            && size >= MIB
            && let Some(bytes) = changed
        {
            file.stage(source, key, count, bytes)?
        } else {
            None
        };
        if !cloned && overlay.is_none() {
            check(size <= space - floor, "insufficient space for full copy")?;
        }
        // Creating a hard link updates ctime. Take the verification stamps
        // after linking, then verify all input before accepting the patch.
        let stamps = file.stamps()?;

        let index = if cloned {
            match cache.current.take() {
                Some((verified, index)) if verified.matches(source, expected, &stamps) => {
                    Some(index)
                }
                _ => {
                    let (hash, index) = Index::scan(&file.base, base_len, base_kind)?;
                    check(hash == expected, "stale base digest")?;
                    index
                }
            }
        } else if overlay.is_some() {
            // One complete verification per update, then reuse untouched
            // blocks for publication. Hard-link counts change at retirement,
            // so the next patch will revalidate its own immutable input.
            let (hash, index) = Index::default().overlay(&mut file, base_kind, 0, &[])?;
            check(hash == expected, "stale overlay digest")?;
            index
        } else {
            let hash = base_kind.stream(&mut file, base_len, |offset, b| {
                if offset < keep {
                    let n = (keep - offset).min(b.len() as u64) as usize;
                    tmp.as_file().write_all_at(&b[..n], offset)?;
                }
                Ok(())
            })?;
            check(hash == expected, "stale base digest")?;
            None
        };
        check(file.stamps()? == stamps, "source changed during patch")?;
        // Truncate before growing back: discarded bytes must remain zero.
        if overlay.is_none() {
            tmp.as_file().set_len(keep)?;
            tmp.as_file().set_len(size)?;
        }
        Ok((tmp, index.unwrap_or_default(), stamps, cloned, overlay))
    };
    let (tmp, index, stamps, cloned, mut overlay) = match prepare() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("patch {source}: {e}");
            return send(input.get_mut(), "ERROR");
        }
    };
    send(input.get_mut(), "READY")?;
    let mut edits = Vec::with_capacity(count as usize);
    let out = overlay.as_ref().map_or(tmp.as_file(), |o| &o.data);
    let mut previous = 0;
    let mut total = 0;
    let mut payload = Sha256::new();
    let mut buf = vec![0; BLOCK];
    for _ in 0..count {
        let mut header = [0u8; 16];
        input.read_exact(&mut header)?;
        payload.update(header);
        let mut pos = u64::from_be_bytes(header[..8].try_into().unwrap());
        let end = u64::from_be_bytes(header[8..].try_into().unwrap());
        check(
            pos >= previous && pos < end && end <= size,
            "invalid patch range",
        )?;
        total += end - pos;
        check(changed.is_none_or(|n| total <= n), "oversized change")?;
        edits.push(pos..end);
        while pos < end {
            let n = (end - pos).min(BLOCK as u64) as usize;
            input.read_exact(&mut buf[..n])?;
            payload.update(&buf[..n]);
            out.write_all_at(&buf[..n], pos)?;
            pos += n as u64;
        }
        previous = end;
    }
    drop(buf);
    check(
        changed.is_none_or(|n| total == n),
        "incorrect change length",
    )?;
    if let Err(e) = index.verify_changes(&Version::open(source)?, keep, &edits) {
        eprintln!("patch {source}: {e}");
        return send(input.get_mut(), "ERROR");
    }
    send(input.get_mut(), &hex_digest(payload))?;
    expect(input, "COMMIT")?;
    let (digest, next, method) = if let Some(layer) = overlay.as_mut() {
        let mut version = layer.finish(&edits)?;
        let (digest, _) = index.overlay(&mut version, kind, keep, &edits)?;
        (digest, None, "overlay")
    } else {
        tmp.as_file().sync_all()?;
        let (digest, next) = index.finish(&tmp.reopen()?, size, keep, &edits, kind)?;
        (digest, next, if cloned { "reflink" } else { "copy" })
    };
    check(
        Version::open(source)?.stamps()? == stamps,
        "source changed before patch publish",
    )?;
    if changed.is_some() {
        check(free(dir)? >= floor, "patch would exceed space reserve")?;
    }
    if let Some(layer) = overlay {
        layer.publish(key)?;
        cache.current = None;
    } else {
        let published = tmp.persist_noclobber(key).map_err(|e| e.error)?;
        let stamp = Stamp::from(&published.metadata()?);
        cache.current = next.map(|i| (Verified::new(key, &digest, vec![stamp]), i));
    }
    dir.sync_all()?;
    cache.retire = Some(Verified::new(source, expected, stamps));
    let mut ack = format!("DONE {} {digest}", free(dir)?);
    if changed.is_some() {
        ack.push(' ');
        ack.push_str(method);
    }
    send(input.get_mut(), &ack)
}
