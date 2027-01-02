//! One immutable version per key. Layered keys are directories containing
//! hard links to the original bytes, bounded sparse patches and a checked
//! extent map. No component ever refers to another key or another volume.
use crate::{checksum::Stamp, wire::*};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    ops::Range,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
};

const LAYERS: usize = 16;
const LIMIT: u64 = 4 * MIB;
const MAP_LIMIT: u64 = 64 * 1024;

pub fn reflink(dst: &File, src: &File) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use rustix::io::Errno;
        match rustix::fs::ioctl_ficlone(dst, src) {
            Ok(()) => Ok(true),
            Err(Errno::OPNOTSUPP | Errno::NOTTY | Errno::INVAL | Errno::XDEV | Errno::NOSYS) => {
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dst, src);
        Ok(false)
    }
}

pub fn probe() -> io::Result<&'static str> {
    let tmp = tempfile::Builder::new()
        .prefix(".kura-probe-")
        .tempdir_in(".")?;
    let source = tmp.path().join("source");
    let mut f = File::create_new(&source)?;
    f.write_all(&[42; 4096])?;
    let dst = File::create_new(tmp.path().join("clone"))?;
    if reflink(&dst, &f)? {
        let mut value = [0];
        dst.read_exact_at(&mut value, 0)?;
        check(value == [42], "invalid clone")?;
        dst.write_all_at(&[1], 0)?;
        f.read_exact_at(&mut value, 0)?;
        check(value == [42], "non-private clone")?;
        return Ok("reflink");
    }
    match fs::hard_link(source, tmp.path().join("link")) {
        Ok(()) => Ok("overlay"),
        Err(e) if unsupported(&e) => Ok("copy"),
        Err(e) => Err(e),
    }
}

fn unsupported(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied | io::ErrorKind::TooManyLinks
    )
}

fn open_path(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
}

fn regular(path: &Path) -> io::Result<File> {
    let f = open_path(path)?;
    check(f.metadata()?.is_file(), "not a regular file")?;
    Ok(f)
}

fn managed(key: &str) -> bool {
    key.strip_prefix("kura-")
        .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

struct Layer {
    data: File,
    spans: Vec<Range<u64>>,
}

pub struct Version {
    pub base: File,
    size: u64,
    pos: u64,
    layers: Vec<Layer>,
    map: String,
    manifest: Option<File>,
    used: u64,
}

impl Version {
    pub fn open(key: &str) -> io::Result<Self> {
        name_ok(key)?;
        let path = Path::new(key);
        let base = open_path(path)?;
        let meta = base.metadata()?;
        if meta.is_dir() {
            check(managed(key), "not a managed version")?;
            return Self::layered(path);
        }
        check(meta.is_file(), "not a regular file")?;
        let size = meta.len();
        Ok(Self {
            base,
            size,
            pos: 0,
            layers: Vec::new(),
            map: String::new(),
            manifest: None,
            used: 0,
        })
    }

    fn layered(path: &Path) -> io::Result<Self> {
        let base = regular(&path.join("base"))?;
        let size = base.metadata()?.len();
        let mut manifest = String::new();
        let map_file = regular(&path.join("map"))?;
        (&map_file)
            .take(MAP_LIMIT + 1)
            .read_to_string(&mut manifest)?;
        check(manifest.len() as u64 <= MAP_LIMIT, "oversized extent map")?;
        let (hash, map) = manifest
            .split_once('\n')
            .ok_or_else(|| io::Error::other("missing map digest"))?;
        check(
            blake3::hash(map.as_bytes()).to_hex().as_str() == hash,
            "invalid extent map",
        )?;
        let mut lines = map.lines();
        check(
            lines.next() == Some(format!("KURA-COW1 {size}").as_str()),
            "wrong base length",
        )?;
        let mut layers: Vec<Layer> = Vec::new();
        let mut used = 0;
        for (i, line) in lines.enumerate() {
            check(i < MAX_EXTENTS, "too many edits")?;
            let mut fields = line.split(' ');
            let depth = number(fields.next().unwrap_or(""))?;
            let off = number(fields.next().unwrap_or(""))?;
            let end = number(fields.next().unwrap_or(""))?;
            check(
                fields.next().is_none() && depth < LAYERS as u64 && off < end && end <= size,
                "invalid extent",
            )?;
            if depth == layers.len() as u64 {
                let data = regular(&path.join(format!("p{depth}")))?;
                check(data.metadata()?.len() == size, "wrong patch length")?;
                layers.push(Layer {
                    data,
                    spans: Vec::new(),
                });
            }
            check(depth + 1 == layers.len() as u64, "invalid layer order")?;
            let layer = layers.last_mut().unwrap();
            check(
                layer.spans.last().is_none_or(|r| r.end <= off),
                "overlapping extents",
            )?;
            layer.spans.push(off..end);
            used += end - off;
            check(used <= LIMIT, "oversized overlay")?;
        }
        check(!layers.is_empty(), "empty overlay")?;
        Ok(Self {
            base,
            size,
            pos: 0,
            layers,
            map: map.into(),
            manifest: Some(map_file),
            used,
        })
    }

    pub fn checked_layout(key: &str) -> io::Result<u64> {
        let version = Self::open(key)?;
        let count = fs::read_dir(key)?.try_fold(0usize, |n, item| item.map(|_| n + 1))?;
        check(
            count == 2 + version.layers.len(),
            "extra files in layered version",
        )?;
        Ok(version.len())
    }

    pub fn plain(&self) -> bool {
        self.layers.is_empty()
    }
    pub fn len(&self) -> u64 {
        self.size
    }

    pub fn stamps(&self) -> io::Result<Vec<Stamp>> {
        std::iter::once(&self.base)
            .chain(self.layers.iter().map(|l| &l.data))
            .chain(self.manifest.iter())
            .map(|f| f.metadata().map(|m| Stamp::from(&m)))
            .collect()
    }

    pub fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        check(
            off <= self.size && buf.len() as u64 <= self.size - off,
            "range outside version",
        )?;
        self.base.read_exact_at(buf, off)?;
        let end = off + buf.len() as u64;
        for layer in &self.layers {
            let first = layer.spans.partition_point(|r| r.end <= off);
            for r in &layer.spans[first..] {
                if r.start >= end {
                    break;
                }
                let start = r.start.max(off);
                layer.data.read_exact_at(
                    &mut buf[(start - off) as usize..(r.end.min(end) - off) as usize],
                    start,
                )?;
            }
        }
        Ok(())
    }

    pub fn sync(&self) -> io::Result<()> {
        self.base.sync_all()?;
        if let Some(m) = &self.manifest {
            m.sync_all()?;
        }
        for layer in &self.layers {
            layer.data.sync_all()?;
        }
        Ok(())
    }

    pub fn retire(&self, key: &str, dir: &File) -> io::Result<()> {
        if self.plain() {
            fs::remove_file(key)?;
        } else {
            // Hide the entire key before unlinking any layer. Never recurse
            // into unknown files or unlink a component of a visible version.
            let old = format!(".retired-{}", crate::migration::key()?);
            rename(Path::new(key), &old)?;
            dir.sync_all()?;
            let old = Path::new(&old);
            for i in 0..self.layers.len() {
                fs::remove_file(old.join(format!("p{i}")))?;
            }
            fs::remove_file(old.join("base"))?;
            fs::remove_file(old.join("map"))?;
            fs::remove_dir(old)?;
        }
        dir.sync_all()
    }

    pub fn stage(
        &self,
        source: &str,
        key: &str,
        count: u64,
        bytes: u64,
    ) -> io::Result<Option<Overlay>> {
        if !managed(key)
            || self.layers.len() >= LAYERS
            || bytes == 0
            || bytes > LIMIT.min(self.size / 8).saturating_sub(self.used)
            || self.layers.iter().map(|l| l.spans.len()).sum::<usize>() + count as usize
                > MAX_EXTENTS
        {
            return Ok(None);
        }
        let tmp = tempfile::Builder::new()
            .prefix(".kura-cow-")
            .tempdir_in(".")?;
        let link = |path: &Path, name: &str, expected: &File| -> io::Result<()> {
            let target = tmp.path().join(name);
            fs::hard_link(path, &target)?;
            let actual = fs::symlink_metadata(target)?;
            let meta = expected.metadata()?;
            check(
                actual.is_file() && (actual.dev(), actual.ino()) == (meta.dev(), meta.ino()),
                "changed overlay source",
            )
        };
        let path = Path::new(source);
        let base = if self.plain() {
            path.to_owned()
        } else {
            path.join("base")
        };
        if let Err(e) = link(&base, "base", &self.base) {
            if unsupported(&e) {
                return Ok(None);
            }
            return Err(e);
        }
        for (i, layer) in self.layers.iter().enumerate() {
            let name = format!("p{i}");
            link(&path.join(&name), &name, &layer.data)?;
        }
        let depth = self.layers.len();
        let data = File::create_new(tmp.path().join(format!("p{depth}")))?;
        data.set_len(self.size)?;
        let map = if self.plain() {
            format!("KURA-COW1 {}\n", self.size)
        } else {
            self.map.clone()
        };
        Ok(Some(Overlay {
            tmp,
            data,
            map,
            depth,
        }))
    }
}

impl Read for Version {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (self.size - self.pos).min(buf.len() as u64) as usize;
        if n > 0 {
            self.read_at(&mut buf[..n], self.pos)?;
            self.pos += n as u64;
        }
        Ok(n)
    }
}

fn rename(source: &Path, key: &str) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(
        CWD,
        source,
        CWD,
        key,
        RenameFlags::NOREPLACE,
    )?)
}

pub struct Overlay {
    tmp: tempfile::TempDir,
    pub data: File,
    map: String,
    depth: usize,
}

impl Overlay {
    pub fn finish(&mut self, edits: &[Range<u64>]) -> io::Result<Version> {
        use std::fmt::Write;
        for r in edits {
            writeln!(self.map, "{} {} {}", self.depth, r.start, r.end).unwrap();
        }
        self.data.sync_all()?;
        let mut file = File::create_new(self.tmp.path().join("map"))?;
        writeln!(
            file,
            "{}\n{}",
            blake3::hash(self.map.as_bytes()).to_hex(),
            self.map.trim_end()
        )?;
        file.sync_all()?;
        File::open(self.tmp.path())?.sync_all()?;
        Version::layered(self.tmp.path())
    }

    pub fn publish(self, key: &str) -> io::Result<()> {
        rename(self.tmp.path(), key)?;
        let _ = self.tmp.keep();
        Ok(())
    }
}

// The only accepted source is a managed volume key. A clone never receives
// a caller-chosen host path or writes to a published inode. On filesystems
// without reflink the worker can share immutable inodes until the next edit.
pub fn clone_version(dir: &File, io: &mut Channel, args: &str) -> io::Result<()> {
    use crate::checksum::Kind;
    let mut parts = args.splitn(4, ' ');
    let size = number(parts.next().unwrap_or(""))?;
    let expected = parts.next().unwrap_or("");
    let kind = Kind::parse(expected)?;
    let key = parts.next().unwrap_or("");
    let source = parts.next().unwrap_or("");
    check(
        managed(key) && !Path::new(key).try_exists()?,
        "invalid clone destination",
    )?;
    let original = Version::open(source)?;
    check(original.len() == size, "wrong clone size")?;
    let tmp = tempfile::Builder::new()
        .prefix(".kura-clone-")
        .tempdir_in(".")?;
    let path = tmp.path().join("version");
    let method;
    let digest = if original.plain() {
        let dst = File::create_new(&path)?;
        if reflink(&dst, &original.base)? {
            method = "reflink";
        } else {
            fs::remove_file(&path)?;
            fs::hard_link(source, &path)?;
            method = "link";
        }
        let file = regular(&path)?;
        check(file.metadata()?.len() == size, "clone size changed")?;
        file.sync_all()?;
        kind.stream(file, size, |_, _| Ok(()))?
    } else {
        fs::create_dir(&path)?;
        let parent = Path::new(source);
        for entry in ["base", "map"]
            .into_iter()
            .map(String::from)
            .chain((0..original.layers.len()).map(|i| format!("p{i}")))
        {
            fs::hard_link(parent.join(&entry), path.join(entry))?;
        }
        let version = Version::layered(&path)?;
        version.sync()?;
        File::open(&path)?.sync_all()?;
        method = "link";
        kind.stream(version, size, |_, _| Ok(()))?
    };
    check(digest == expected, "corrupt clone source")?;
    send(io.get_mut(), &format!("READY {method}"))?;
    expect(io, "COMMIT")?;
    rename(&path, key)?;
    dir.sync_all()?;
    send(io.get_mut(), "DONE")
}
