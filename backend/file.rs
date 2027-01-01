//! Desktop adapter for ordinary buffered filesystem I/O. Operating-system
//! page caching is part of the measured path.
use crate::{Capabilities, DeviceError, Storage};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt};
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

pub struct FileDevice {
    file: File,
    caps: Capabilities,
}
impl FileDevice {
    /// Open an existing regular file without changing its contents or length.
    pub fn open(path: impl AsRef<Path>, writable: bool) -> io::Result<Self> {
        Self::from_file(
            OpenOptions::new().read(true).write(writable).open(path)?,
            writable,
        )
    }
    /// Create a new fixed-extent resource. Existing paths are refused.
    /// A sizing error can leave the newly created file at the requested path.
    pub fn create_new(path: impl AsRef<Path>, extent: u64) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.set_len(extent)?;
        Self::from_file(file, true)
    }

    #[cfg(feature = "probe")]
    pub fn scratch_in(directory: impl AsRef<Path>, extent: u64) -> io::Result<Self> {
        let file = tempfile::tempfile_in(directory)?;
        file.set_len(extent)?;
        Self::from_file(file, true)
    }
    /// Use an existing regular file without reopening its path. The caller
    /// supplies a readable handle with write access when requested, and
    /// must not use append mode for positioned writes.
    pub fn from_file(file: File, writable: bool) -> io::Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other("expected a regular file"));
        }
        #[cfg(unix)]
        let preferred = usize::try_from(meta.blksize()).unwrap_or(4096).max(1);
        #[cfg(windows)]
        let preferred = 4096; // Initial software hint; buffered I/O accepts arbitrary offsets.
        Ok(Self {
            file,
            caps: Capabilities {
                extent: meta.len(),
                alignment: 1,
                max_transfer: i32::MAX as usize,
                preferred,
                writable,
                sync: writable,
            },
        })
    }

    fn check_range(&self, offset: u64, len: usize) -> Result<(), DeviceError<io::Error>> {
        if len > self.caps.max_transfer
            || offset > self.caps.extent
            || len as u64 > self.caps.extent - offset
        {
            return Err(DeviceError {
                confirmed: 0,
                error: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "transfer outside fixed file extent or device call limit",
                ),
            });
        }
        Ok(())
    }
}

fn retry_interrupted(
    mut call: impl FnMut() -> io::Result<usize>,
) -> Result<usize, DeviceError<io::Error>> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(DeviceError {
                    confirmed: 0,
                    error,
                });
            }
            Ok(n) => return Ok(n),
        }
    }
}
impl Storage for FileDevice {
    type Error = io::Error;
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    fn read(&mut self, off: u64, dst: &mut [u8]) -> Result<usize, DeviceError<Self::Error>> {
        self.check_range(off, dst.len())?;
        #[cfg(unix)]
        {
            retry_interrupted(|| self.file.read_at(dst, off))
        }
        #[cfg(windows)]
        {
            retry_interrupted(|| self.file.seek_read(dst, off))
        }
    }
    fn write(&mut self, off: u64, src: &[u8]) -> Result<usize, DeviceError<Self::Error>> {
        if !self.caps.writable {
            return Err(DeviceError {
                confirmed: 0,
                error: io::Error::new(io::ErrorKind::PermissionDenied, "read-only file adapter"),
            });
        }
        self.check_range(off, src.len())?;
        #[cfg(unix)]
        {
            retry_interrupted(|| self.file.write_at(src, off))
        }
        #[cfg(windows)]
        {
            retry_interrupted(|| self.file.seek_write(src, off))
        }
    }
    fn sync(&mut self) -> io::Result<()> {
        if !self.caps.sync {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "commit unavailable on a read-only file adapter",
            ));
        }
        self.file.sync_all()
    }
}
