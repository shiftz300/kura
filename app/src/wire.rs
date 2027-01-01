use sha2::{Digest, Sha256};
use std::io::{self, BufRead, Read, Write};

pub const MIB: u64 = 1 << 20;
pub const MAX_EXTENTS: usize = 1024;
pub const BLOCK: usize = 256 << 10;
pub const VERSION: &str = "KURA3";

pub fn check(ok: bool, why: &str) -> io::Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::other(why))
    }
}

pub fn number(s: &str) -> io::Result<u64> {
    s.parse().map_err(io::Error::other)
}

pub fn name_ok(name: &str) -> io::Result<()> {
    check(
        !name.is_empty()
            && name.len() <= 255
            && !name.starts_with('.')
            && !name.contains('/')
            && !name.chars().any(char::is_control),
        "invalid flat filename",
    )
}

pub fn line(input: &mut impl BufRead) -> io::Result<String> {
    let mut s = String::new();
    input.take(512).read_line(&mut s)?;
    check(s.pop() == Some('\n'), "truncated or oversized control line")?;
    Ok(s)
}

pub fn expect(input: &mut impl BufRead, what: &str) -> io::Result<()> {
    check(line(input)? == what, "unexpected protocol reply")
}

/// Read exactly the declared length, leaving the following command untouched.
pub fn stream(
    mut input: impl Read,
    size: u64,
    mut accept: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<String> {
    let mut buf = vec![0; size.min(BLOCK as u64) as usize];
    let mut hash = Sha256::new();
    let mut off = 0;
    while off < size {
        let n = (size - off).min(BLOCK as u64) as usize;
        input.read_exact(&mut buf[..n])?;
        hash.update(&buf[..n]);
        accept(off, &buf[..n])?;
        off += n as u64;
    }
    Ok(hex_digest(hash))
}

pub fn hex_digest(hash: Sha256) -> String {
    let mut digest = String::with_capacity(64);
    for b in hash.finalize() {
        use std::fmt::Write;
        write!(digest, "{b:02x}").unwrap();
    }
    digest
}

pub fn send(out: &mut impl Write, s: &str) -> io::Result<()> {
    writeln!(out, "{s}")?;
    out.flush()
}
