use crate::wire::*;
use kura_backend::{Access, Backend, Request, file::FileDevice};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufRead, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    time::Instant,
};

const MARKER: &str = ".kura-id";

pub fn init(root: &str) -> io::Result<()> {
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
    println!("{id}");
    Ok(())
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

pub fn serve(root: &str, id: &str, shared: bool) -> io::Result<()> {
    // This single-threaded subprocess stays anchored to the original directory.
    std::env::set_current_dir(root)?;
    let dir = File::open(".")?;
    let marker = File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(MARKER)?;
    if shared {
        marker.try_lock_shared()
    } else {
        marker.try_lock()
    }
    .map_err(io::Error::other)?;
    expect(&mut io::BufReader::new(&marker), id)?;
    let mut input = io::stdin().lock();
    let mut out = io::stdout().lock();
    let stat = rustix::fs::fstatvfs(&dir)?;
    let capacity = stat.f_blocks.saturating_mul(stat.f_frsize);
    send(
        &mut out,
        &format!("{VERSION} {id} {} {capacity}", free(&dir)?),
    )?;
    while !input.fill_buf()?.is_empty() {
        let request = line(&mut input)?;
        if request == "STAT" {
            send(&mut out, &free(&dir)?.to_string())?;
        } else if let Some(args) = request.strip_prefix("READ ") {
            let mut fields = args.splitn(3, ' ');
            let offset = number(fields.next().unwrap_or(""))?;
            let n = number(fields.next().unwrap_or(""))?;
            check(n <= BLOCK as u64, "range too large")?;
            let name = fields.next().unwrap_or("");
            name_ok(name)?;
            let mut buf = vec![0; n as usize];
            // A failed range has emitted no payload. Fail this request only,
            // keeping the volume session aligned for other open files.
            if let Err(e) = regular(name)
                .and_then(|file| std::os::unix::fs::FileExt::read_exact_at(&file, &mut buf, offset))
            {
                eprintln!("read {name}: {e}");
                send(&mut out, "ERROR")?;
                continue;
            }
            send(&mut out, "DATA")?;
            out.write_all(&buf)?;
            out.flush()?;
        } else if request.starts_with("CHECK ") || request.starts_with("RETIRE ") {
            let mut fields = request.splitn(3, ' ');
            let retire = fields.next() == Some("RETIRE");
            let expected = fields.next().unwrap_or("");
            let name = fields.next().unwrap_or("");
            name_ok(name)?;
            if retire && !Path::new(name).try_exists()? {
                send(&mut out, "OK")?;
                continue;
            }
            let digest =
                regular(name).and_then(|file| stream(&file, file.metadata()?.len(), |_, _| Ok(())));
            if !digest.is_ok_and(|actual| actual == expected) {
                send(&mut out, "ERROR")?;
                continue;
            }
            if retire {
                fs::remove_file(name)?;
                dir.sync_all()?;
            }
            send(&mut out, "OK")?;
        } else if let Some(args) = request
            .strip_prefix("GET ")
            .or_else(|| request.strip_prefix("RECOVER "))
        {
            let (length, name) = args
                .split_once(' ')
                .ok_or_else(|| io::Error::other("missing file length"))?;
            let expected = number(length)?;
            name_ok(name)?;
            let Ok(file) = regular(name) else {
                send(&mut out, "ERROR")?;
                continue;
            };
            // Reject a stale length before sending any bytes. Otherwise a
            // failed edit leaves binary payload in the next reply header.
            let size = file.metadata()?.len();
            if size != expected {
                send(&mut out, "ERROR")?;
                continue;
            }
            if request.starts_with("RECOVER ") {
                file.sync_all()?;
                dir.sync_all()?;
            }
            send(&mut out, &format!("DATA {size}"))?;
            check(
                io::copy(&mut std::io::Read::take(file, size), &mut out)? == size,
                "file changed during read",
            )?;
            out.flush()?;
        } else if let Some(args) = request.strip_prefix("PATCH ") {
            patch(&dir, &mut input, &mut out, args)?;
        } else if let Some(args) = request.strip_prefix("PUT ") {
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
                send(&mut out, "EXISTS")?;
                continue;
            }
            receive(&dir, &mut input, &mut out, name, size)?;
        } else {
            return Err(io::Error::other("unknown command"));
        }
    }
    Ok(())
}

fn receive(
    dir: &File,
    input: &mut impl BufRead,
    out: &mut impl Write,
    name: &str,
    size: u64,
) -> io::Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix(".kura-stage-")
        .tempfile_in(".")?;
    tmp.as_file().set_len(size)?;
    let epoch = Instant::now();
    let device = FileDevice::open(tmp.path(), true)?;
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
    send(out, "READY")?;
    let hash = stream(&mut *input, size, |off, data| {
        backend.write_all_at(off, data).map_err(io::Error::other)
    })?;
    send(out, &hash)?;
    // The coordinator has durably recorded the expected digest before COMMIT.
    expect(input, "COMMIT")?;
    backend.sync().map_err(io::Error::other)?;
    tmp.persist_noclobber(name).map_err(|e| e.error)?;
    dir.sync_all()?;
    send(out, &format!("DONE {}", free(dir)?))
}

fn regular(name: &str) -> io::Result<File> {
    name_ok(name)?;
    check(
        fs::symlink_metadata(name)?.is_file(),
        "expected regular file",
    )?;
    File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(name)
}

/// Prepare an unpublished copy on the original volume. Verify the base even
/// on reflink-capable volumes so a corrupted old version cannot be blessed.
fn patch(dir: &File, input: &mut impl BufRead, out: &mut impl Write, args: &str) -> io::Result<()> {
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
    let prepare = || -> io::Result<tempfile::NamedTempFile> {
        let file = regular(source)?;
        check(file.metadata()?.len() == base_len, "stale base size")?;
        check(!Path::new(key).try_exists()?, "key exists")?;
        let space = free(dir)?;
        check(space > floor && size <= space - floor, "insufficient space")?;
        let tmp = tempfile::Builder::new()
            .prefix(".kura-stage-")
            .tempfile_in(".")?;
        #[cfg(target_os = "linux")]
        let cloned = rustix::fs::ioctl_ficlone(tmp.as_file(), &file).is_ok();
        #[cfg(not(target_os = "linux"))]
        let cloned = false;
        let hash = stream(file, base_len, |offset, b| {
            if !cloned && offset < keep {
                let n = (keep - offset).min(b.len() as u64) as usize;
                tmp.as_file().write_all_at(&b[..n], offset)?;
            }
            Ok(())
        })?;
        check(hash == expected, "stale base digest")?;
        // Truncate before growing back: discarded bytes must remain zero.
        tmp.as_file().set_len(keep)?;
        tmp.as_file().set_len(size)?;
        Ok(tmp)
    };
    let tmp = match prepare() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("patch {source}: {e}");
            return send(out, "ERROR");
        }
    };
    send(out, "READY")?;
    let mut previous = 0;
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
        while pos < end {
            let n = (end - pos).min(BLOCK as u64) as usize;
            input.read_exact(&mut buf[..n])?;
            payload.update(&buf[..n]);
            tmp.as_file().write_all_at(&buf[..n], pos)?;
            pos += n as u64;
        }
        previous = end;
    }
    send(out, &hex_digest(payload))?;
    expect(input, "COMMIT")?;
    tmp.as_file().sync_all()?;
    let digest = stream(tmp.reopen()?, size, |_, _| Ok(()))?;
    tmp.persist_noclobber(key).map_err(|e| e.error)?;
    dir.sync_all()?;
    send(out, &format!("DONE {} {digest}", free(dir)?))
}
