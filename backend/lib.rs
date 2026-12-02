//! Bounded, single-owner storage sessions. The driver reports confirmed bytes;
//! only an explicit successful sync acknowledges the adapter's commit barrier.
#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(feature = "std")]
pub mod file;
pub mod tuning;

use tuning::Tuner;

#[derive(Clone, Copy, Debug)]
pub struct Capabilities {
    pub extent: u64,
    /// Required alignment of logical offsets and lengths, in bytes.
    pub alignment: usize,
    pub max_transfer: usize,
    /// Preferred transfer size from the driver or filesystem.
    pub preferred: usize,
    pub writable: bool,
    pub sync: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    ReadWrite,
    ReadWriteSync,
}

#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub access: Access,
    /// Upper bound for an individual driver call; the backend allocates no data buffer.
    pub max_transfer: usize,
    /// Soft wall-time target per driver call, including ordinary scheduling delay.
    pub latency_ns: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fault<E> {
    InvalidLimits,
    Unsupported,
    OutOfRange,
    Unaligned,
    NoProgress,
    InvalidCount,
    Device(E),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure<E> {
    pub confirmed: usize,
    pub reason: Fault<E>,
}

impl<E: core::fmt::Display> core::fmt::Display for Fault<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let message = match self {
            Self::InvalidLimits => "invalid storage transfer limits",
            Self::Unsupported => "requested access or commit barrier unavailable",
            Self::OutOfRange => "transfer outside resource extent",
            Self::Unaligned => "unaligned storage transfer",
            Self::NoProgress => "device completed zero bytes",
            Self::InvalidCount => "device reported more bytes than requested",
            Self::Device(e) => return write!(f, "device error: {e}"),
        };
        f.write_str(message)
    }
}
impl<E: core::error::Error + 'static> core::error::Error for Fault<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        if let Self::Device(e) = self {
            Some(e)
        } else {
            None
        }
    }
}
impl<E: core::fmt::Display> core::fmt::Display for Failure<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} after {} confirmed bytes",
            self.reason, self.confirmed
        )
    }
}
impl<E: core::error::Error + 'static> core::error::Error for Failure<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(&self.reason)
    }
}

#[derive(Debug)]
pub struct DeviceError<E> {
    pub confirmed: usize,
    pub error: E,
}

/// An exclusively held, readable, fixed-extent resource. Short transfers are
/// allowed. On error the count is the prefix confirmed by this call.
pub trait Storage {
    type Error;
    fn capabilities(&self) -> Capabilities;
    fn read(&mut self, offset: u64, dst: &mut [u8]) -> Result<usize, DeviceError<Self::Error>>;
    fn write(&mut self, offset: u64, src: &[u8]) -> Result<usize, DeviceError<Self::Error>>;
    fn sync(&mut self) -> Result<(), Self::Error>;
}

pub struct Backend<D, C> {
    device: D,
    clock_ns: C,
    caps: Capabilities,
    read: Tuner,
    write: Tuner,
}

impl<D: Storage, C: FnMut() -> u64> Backend<D, C> {
    /// Negotiate once per open resource. Reopen on media change. The caller
    /// supplies a monotonic nanosecond clock, including on bare metal.
    pub fn open(device: D, request: Request, clock_ns: C) -> Result<Self, Fault<D::Error>> {
        let mut caps = device.capabilities();
        if request.access != Access::Read && !caps.writable
            || request.access == Access::ReadWriteSync && !caps.sync
        {
            return Err(Fault::Unsupported);
        }
        if caps.alignment == 0 || !caps.extent.is_multiple_of(caps.alignment as u64) {
            return Err(Fault::InvalidLimits);
        }
        let limit = request.max_transfer.min(caps.max_transfer);
        caps.max_transfer = limit - limit % caps.alignment;
        caps.writable = request.access != Access::Read;
        caps.sync &= caps.writable;
        let tuner = Tuner::new(
            caps.alignment,
            caps.preferred,
            caps.max_transfer,
            request.latency_ns,
        )
        .ok_or(Fault::InvalidLimits)?;
        Ok(Self {
            device,
            clock_ns,
            caps,
            read: tuner.clone(),
            write: tuner,
        })
    }

    /// Device capabilities narrowed to the permissions and aligned call limit of this session.
    pub fn capabilities(&self) -> Capabilities {
        self.caps
    }
    pub fn extent(&self) -> u64 {
        self.caps.extent
    }
    pub fn read_tuning(&self) -> &Tuner {
        &self.read
    }
    pub fn write_tuning(&self) -> &Tuner {
        &self.write
    }

    pub fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> Result<(), Failure<D::Error>> {
        self.check(offset, dst.len())?;
        let len = dst.len();
        transfer(
            &mut self.device,
            &mut self.clock_ns,
            &mut self.read,
            len,
            self.caps.alignment,
            |d, pos, n| d.read(offset + pos as u64, &mut dst[pos..pos + n]),
        )
    }
    pub fn write_all_at(&mut self, offset: u64, src: &[u8]) -> Result<(), Failure<D::Error>> {
        if !self.caps.writable {
            return Err(Failure {
                confirmed: 0,
                reason: Fault::Unsupported,
            });
        }
        self.check(offset, src.len())?;
        transfer(
            &mut self.device,
            &mut self.clock_ns,
            &mut self.write,
            src.len(),
            self.caps.alignment,
            |d, pos, n| d.write(offset + pos as u64, &src[pos..pos + n]),
        )
    }
    pub fn sync(&mut self) -> Result<(), Fault<D::Error>> {
        if !self.caps.sync {
            return Err(Fault::Unsupported);
        }
        self.device.sync().map_err(Fault::Device)
    }

    fn check(&self, offset: u64, len: usize) -> Result<(), Failure<D::Error>> {
        if offset > self.caps.extent || len as u64 > self.caps.extent - offset {
            return Err(Failure {
                confirmed: 0,
                reason: Fault::OutOfRange,
            });
        }
        if !offset.is_multiple_of(self.caps.alignment as u64)
            || !len.is_multiple_of(self.caps.alignment)
        {
            return Err(Failure {
                confirmed: 0,
                reason: Fault::Unaligned,
            });
        }
        Ok(())
    }
}

fn transfer<D: Storage>(
    device: &mut D,
    clock: &mut impl FnMut() -> u64,
    tuner: &mut Tuner,
    len: usize,
    alignment: usize,
    mut io: impl FnMut(&mut D, usize, usize) -> Result<usize, DeviceError<D::Error>>,
) -> Result<(), Failure<D::Error>> {
    let mut pos = 0;
    while pos < len {
        let (n, sampling) = tuner.next(len - pos);
        let start = sampling.then(&mut *clock);
        let result = io(device, pos, n);
        let elapsed = start.map(|start| clock().saturating_sub(start));
        let (count, error) = match result {
            Ok(c) => (c, None),
            Err(e) => (e.confirmed, Some(e.error)),
        };
        if count > n {
            return Err(Failure {
                confirmed: pos,
                reason: Fault::InvalidCount,
            });
        }
        pos += count;
        if let Some(e) = error {
            return Err(Failure {
                confirmed: pos,
                reason: Fault::Device(e),
            });
        }
        if count == 0 {
            return Err(Failure {
                confirmed: pos,
                reason: Fault::NoProgress,
            });
        }
        if !count.is_multiple_of(alignment) {
            return Err(Failure {
                confirmed: pos,
                reason: Fault::Unaligned,
            });
        }
        if count == n {
            tuner.observe(n, elapsed);
        }
    }
    Ok(())
}

/// Borrow a driver exclusively for a session. If negotiation fails or the
/// session ends, the owner can retry on the same initialized hardware.
impl<D: Storage + ?Sized> Storage for &mut D {
    type Error = D::Error;
    fn capabilities(&self) -> Capabilities {
        (**self).capabilities()
    }
    fn read(&mut self, offset: u64, dst: &mut [u8]) -> Result<usize, DeviceError<Self::Error>> {
        (**self).read(offset, dst)
    }
    fn write(&mut self, offset: u64, src: &[u8]) -> Result<usize, DeviceError<Self::Error>> {
        (**self).write(offset, src)
    }
    fn sync(&mut self) -> Result<(), Self::Error> {
        (**self).sync()
    }
}
