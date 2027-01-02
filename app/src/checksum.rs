//! File digests and a bounded, disposable index for immutable file versions.
//! The receipt is authoritative. None of these entries need crash recovery.
use crate::wire::{BLOCK, check, hex_digest};
use blake3::hazmat::{self, ChainingValue, HasherExt, Mode};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::{self, Read, Seek},
    ops::Range,
    os::unix::fs::{FileExt, MetadataExt},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Sha256,
    Blake3,
}

impl Kind {
    pub fn parse(s: &str) -> io::Result<Self> {
        let (kind, hex) = match s.strip_prefix("b3:") {
            Some(hex) => (Self::Blake3, hex),
            None => (Self::Sha256, s),
        };
        check(
            hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid file digest",
        )?;
        Ok(kind)
    }

    pub fn stream(
        self,
        mut input: impl Read,
        size: u64,
        mut accept: impl FnMut(u64, &[u8]) -> io::Result<()>,
    ) -> io::Result<String> {
        let mut buf = vec![0; size.min(BLOCK as u64) as usize];
        let mut sha = Sha256::new();
        let mut b3 = blake3::Hasher::new();
        let mut off = 0;
        while off < size {
            let n = (size - off).min(BLOCK as u64) as usize;
            input.read_exact(&mut buf[..n])?;
            match self {
                Self::Sha256 => sha.update(&buf[..n]),
                Self::Blake3 => {
                    b3.update(&buf[..n]);
                }
            }
            accept(off, &buf[..n])?;
            off += n as u64;
        }
        Ok(match self {
            Self::Sha256 => hex_digest(sha),
            Self::Blake3 => format!("b3:{}", b3.finalize()),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(m: &Metadata) -> Self {
        Self {
            dev: m.dev(),
            inode: m.ino(),
            bytes: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}

pub struct Verified {
    key: String,
    digest: String,
    stamps: Vec<Stamp>,
}
impl Verified {
    pub fn new(key: &str, digest: &str, stamps: Vec<Stamp>) -> Self {
        Self {
            key: key.into(),
            digest: digest.into(),
            stamps,
        }
    }
    pub fn matches(&self, key: &str, digest: &str, stamps: &[Stamp]) -> bool {
        self.key == key && self.digest == digest && self.stamps == stamps
    }
}

// Each aligned BLOCK is one complete BLAKE3 subtree, except the short
// rightmost subtree. Inputs that fit in one block use the normal hasher.
const _: () = assert!(BLOCK.is_power_of_two() && BLOCK >= blake3::CHUNK_LEN);
const MAX_BLOCKS: usize = (1 << 20) / size_of::<ChainingValue>();

fn subtree(offset: u64, bytes: &[u8]) -> ChainingValue {
    blake3::Hasher::new()
        .set_input_offset(offset)
        .update(bytes)
        .finalize_non_root()
}

fn branch(blocks: &[ChainingValue]) -> ChainingValue {
    if blocks.len() == 1 {
        return blocks[0];
    }
    let (l, r) = blocks.split_at(blocks.len().next_power_of_two() / 2);
    hazmat::merge_subtrees_non_root(&branch(l), &branch(r), Mode::Hash)
}

#[derive(Default)]
pub struct Index(Vec<ChainingValue>);

pub trait Blocks {
    fn block(&self, data: &mut [u8], off: u64) -> io::Result<()>;
    fn length(&self) -> io::Result<u64>;
}

impl Blocks for File {
    fn block(&self, data: &mut [u8], off: u64) -> io::Result<()> {
        self.read_exact_at(data, off)
    }
    fn length(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }
}

impl Blocks for crate::cow::Version {
    fn block(&self, data: &mut [u8], off: u64) -> io::Result<()> {
        self.read_at(data, off)
    }
    fn length(&self) -> io::Result<u64> {
        Ok(self.len())
    }
}

impl Index {
    fn eligible(size: u64) -> bool {
        size > BLOCK as u64 && size <= MAX_BLOCKS as u64 * BLOCK as u64
    }

    fn root(&self) -> String {
        let (l, r) = self.0.split_at(self.0.len().next_power_of_two() / 2);
        format!(
            "b3:{}",
            hazmat::merge_subtrees_root(&branch(l), &branch(r), Mode::Hash)
        )
    }

    /// Read a complete file. For indexed inputs also retain its subtree values.
    pub fn scan(file: &File, size: u64, kind: Kind) -> io::Result<(String, Option<Self>)> {
        if kind != Kind::Blake3 || !Self::eligible(size) {
            let mut input = file;
            input.rewind()?;
            return Ok((kind.stream(input, size, |_, _| Ok(()))?, None));
        }
        let mut index = Self::default();
        let digest = index.revise(file, size, 0, &[])?;
        Ok((digest, Some(index)))
    }

    /// Reuse the verified prefix of a clone or an immutable overlay base.
    /// Growth and partial truncation change the end block.
    fn revise(
        &mut self,
        file: &impl Blocks,
        size: u64,
        keep: u64,
        edits: &[Range<u64>],
    ) -> io::Result<String> {
        let count = size.div_ceil(BLOCK as u64) as usize;
        let prior = self.0.len();
        self.0.reserve_exact(count.saturating_sub(prior));
        self.0.resize(count, [0; 32]);
        let mut buf = vec![0; BLOCK];
        let mut ranges = edits.iter().peekable();
        for (i, cv) in self.0.iter_mut().enumerate() {
            let start = i as u64 * BLOCK as u64;
            let end = (start + BLOCK as u64).min(size);
            while ranges.peek().is_some_and(|range| range.end <= start) {
                ranges.next();
            }
            if i < prior
                && start + BLOCK as u64 <= keep
                && ranges.peek().is_none_or(|range| range.start >= end)
            {
                continue;
            }
            let bytes = &mut buf[..(end - start) as usize];
            file.block(bytes, start)?;
            *cv = subtree(start, bytes);
        }
        Ok(self.root())
    }

    /// Check any base block whose digest will be replaced. An unchanged
    /// stamp alone cannot detect silent corruption in the untouched bytes
    /// of a partially edited block. Other retained blocks keep their old CV.
    pub fn verify_changes(
        &self,
        file: &impl Blocks,
        keep: u64,
        edits: &[Range<u64>],
    ) -> io::Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let size = file.length()?;
        let mut buf = vec![0; BLOCK];
        let mut next = 0;
        let tail = keep - keep % BLOCK as u64..keep;
        for range in edits.iter().chain([&tail]) {
            let end = range.end.min(keep);
            if range.start >= end {
                continue;
            }
            let first = (range.start / BLOCK as u64).max(next);
            for i in first..end.div_ceil(BLOCK as u64) {
                let off = i * BLOCK as u64;
                let data = &mut buf[..size.saturating_sub(off).min(BLOCK as u64) as usize];
                file.block(data, off)?;
                check(
                    !data.is_empty() && self.0.get(i as usize) == Some(&subtree(off, data)),
                    "changed base block",
                )?;
                next = i + 1;
            }
        }
        Ok(())
    }

    pub fn overlay(
        mut self,
        input: &mut crate::cow::Version,
        kind: Kind,
        keep: u64,
        edits: &[Range<u64>],
    ) -> io::Result<(String, Option<Self>)> {
        let size = input.len();
        if kind != Kind::Blake3 || !Self::eligible(size) {
            return Ok((kind.stream(input, size, |_, _| Ok(()))?, None));
        }
        let digest = self.revise(input, size, keep, edits)?;
        Ok((digest, Some(self)))
    }

    pub fn finish(
        self,
        file: &File,
        size: u64,
        keep: u64,
        edits: &[Range<u64>],
        kind: Kind,
    ) -> io::Result<(String, Option<Self>)> {
        if kind != Kind::Blake3 || !Self::eligible(size) {
            return Self::scan(file, size, kind);
        }
        let mut index = self;
        let digest = index.revise(file, size, keep, edits)?;
        Ok((digest, Some(index)))
    }
}

#[derive(Default)]
pub struct Cache {
    // Only keep the most recently edited version in this volume session.
    pub current: Option<(Verified, Index)>,
    pub retire: Option<Verified>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn check_unchanged_bytes_in_a_partially_replaced_block() {
        let file = tempfile::tempfile().unwrap();
        let len = 3 * BLOCK as u64 + 51;
        file.set_len(len).unwrap();
        let (_, index) = Index::scan(&file, len, Kind::Blake3).unwrap();
        let index = index.unwrap();
        let edits = [7..9, 19..500, 3 * BLOCK as u64 + 7..len];
        index.verify_changes(&file, len, &edits).unwrap();
        file.write_all_at(b"x", 600).unwrap();
        assert!(index.verify_changes(&file, len, &edits).is_err());
        file.write_all_at(b"\0", 600).unwrap();
        file.write_all_at(b"x", len - 1).unwrap();
        assert!(index.verify_changes(&file, len, &[]).is_err());
        index.verify_changes(&file, 3 * BLOCK as u64, &[]).unwrap();
    }

    #[test]
    fn indexed_edits_match_the_standard_file_digest() {
        let mut data = vec![0u8; BLOCK * 20 + 21];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i.wrapping_mul(13) >> 7) as u8;
        }
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&data).unwrap();
        for blocks in [1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 19] {
            for extra in [0, 1, 1023, 1024, 1025, BLOCK - 1] {
                let len = blocks * BLOCK + extra;
                let (hash, index) = Index::scan(&file, len as u64, Kind::Blake3).unwrap();
                assert_eq!(hash, format!("b3:{}", blake3::hash(&data[..len])));
                if let Some(index) = index {
                    let start = BLOCK - 9;
                    let end = (start + 1234).min(len);
                    file.write_all_at(&vec![99; end - start], start as u64)
                        .unwrap();
                    let mut copy = data[..len].to_vec();
                    copy[start..end].fill(99);
                    let edits = std::iter::once(start as u64..end as u64).collect::<Vec<_>>();
                    let (new, _) = index
                        .finish(&file, len as u64, len as u64, &edits, Kind::Blake3)
                        .unwrap();
                    assert_eq!(new, format!("b3:{}", blake3::hash(&copy)));
                    file.write_all_at(&data[start..end], start as u64).unwrap();
                }
            }
        }
    }
}
