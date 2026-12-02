//! Maps a block device into a bounded byte extent. All filesystem policy and
//! all SPI/HAL ownership stay outside the transfer-size tuner.
#![no_std]
use core::ops::Range;
use embedded_sdmmc_types::blockdevice::{Block, BlockDevice, BlockIdx};
use kura_backend::{Capabilities, DeviceError, Storage};

#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    Media(E),
    Range,
    ReadOnly,
    NoSync,
}

pub struct Sectors<'a, D> {
    card: D,
    range: Range<u32>,
    writable: bool,
    scratch: &'a mut [Block],
}
impl<'a, D: BlockDevice> Sectors<'a, D> {
    /// Expose a whole card for reading only.
    pub fn read_only(card: D, scratch: &'a mut [Block]) -> Result<Self, Error<D::Error>> {
        let blocks = card.num_blocks().map_err(Error::Media)?.0;
        Self::bind(card, scratch, 0..blocks, blocks, false)
    }
    /// The application owns and authorizes this specific raw sector range.
    /// The underlying BlockDevice contract has no commit barrier.
    pub fn writable_region(
        card: D,
        scratch: &'a mut [Block],
        range: Range<u32>,
    ) -> Result<Self, Error<D::Error>> {
        let blocks = card.num_blocks().map_err(Error::Media)?.0;
        Self::bind(card, scratch, range, blocks, true)
    }
    fn bind(
        card: D,
        scratch: &'a mut [Block],
        range: Range<u32>,
        blocks: u32,
        writable: bool,
    ) -> Result<Self, Error<D::Error>> {
        if scratch.is_empty() || range.start > range.end || range.end > blocks {
            return Err(Error::Range);
        }
        Ok(Self {
            card,
            scratch,
            range,
            writable,
        })
    }
    fn index(&self, off: u64, len: usize) -> Result<BlockIdx, DeviceError<Error<D::Error>>> {
        let caps = self.capabilities();
        if !off.is_multiple_of(512)
            || !len.is_multiple_of(512)
            || off > caps.extent
            || len as u64 > caps.extent - off
            || len > caps.max_transfer
        {
            return Err(DeviceError {
                confirmed: 0,
                error: Error::Range,
            });
        }
        Ok(BlockIdx(self.range.start + (off / 512) as u32))
    }
}
impl<D: BlockDevice> Storage for Sectors<'_, D> {
    type Error = Error<D::Error>;
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            extent: u64::from(self.range.end - self.range.start) * 512,
            alignment: 512,
            preferred: 2048,
            max_transfer: self.scratch.len() * 512,
            writable: self.writable,
            sync: false,
        }
    }
    fn read(&mut self, off: u64, dst: &mut [u8]) -> Result<usize, DeviceError<Self::Error>> {
        let idx = self.index(off, dst.len())?;
        if dst.is_empty() {
            return Ok(0);
        }
        let sectors = &mut self.scratch[..dst.len() / 512];
        self.card.read(sectors, idx).map_err(|e| DeviceError {
            confirmed: 0,
            error: Error::Media(e),
        })?;
        for (dst, src) in dst.chunks_exact_mut(512).zip(sectors) {
            dst.copy_from_slice(&src.contents);
        }
        Ok(dst.len())
    }
    fn write(&mut self, off: u64, src: &[u8]) -> Result<usize, DeviceError<Self::Error>> {
        if !self.writable {
            return Err(DeviceError {
                confirmed: 0,
                error: Error::ReadOnly,
            });
        }
        let idx = self.index(off, src.len())?;
        if src.is_empty() {
            return Ok(0);
        }
        let sectors = &mut self.scratch[..src.len() / 512];
        for (dst, src) in sectors.iter_mut().zip(src.chunks_exact(512)) {
            dst.contents.copy_from_slice(src);
        }
        self.card.write(sectors, idx).map_err(|e| DeviceError {
            confirmed: 0,
            error: Error::Media(e),
        })?;
        Ok(src.len())
    }
    fn sync(&mut self) -> Result<(), Self::Error> {
        Err(Error::NoSync)
    }
}

impl<E: core::fmt::Display> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Media(e) => write!(f, "block device: {e}"),
            Self::Range => f.write_str("invalid sector range or transfer size"),
            Self::ReadOnly => f.write_str("read-only sector range"),
            Self::NoSync => f.write_str("sector driver has no commit barrier"),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for Error<E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        if let Self::Media(e) = self {
            Some(e)
        } else {
            None
        }
    }
}
