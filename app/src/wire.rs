use sha2::{Digest, Sha256};
use std::io::{self, BufRead, Read, Write};

pub const MIB: u64 = 1 << 20;
pub const MAX_EXTENTS: usize = 1024;
pub const BLOCK: usize = 256 << 10;
pub const VERSION: &str = "KURA5";
pub const PACK_FILES: usize = 32;
pub const PACK_BYTES: u64 = 4 * MIB;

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
    if input.take(512).read_line(&mut s)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    check(s.pop() == Some('\n'), "truncated or oversized control line")?;
    Ok(s)
}

pub fn expect(input: &mut impl BufRead, what: &str) -> io::Result<()> {
    check(line(input)? == what, "unexpected protocol reply")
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
    out.write_all(format!("{s}\n").as_bytes())?;
    out.flush()
}

// A single buffered reader owns each duplex transport. Only read through
// the buffer, even directly after a command, since payload may be prefetched.
pub trait Duplex: Read + Write + Send {}
impl<T: Read + Write + Send> Duplex for T {}
pub type Channel = io::BufReader<Box<dyn Duplex>>;

pub fn channel(io: impl Duplex + 'static) -> Channel {
    io::BufReader::with_capacity(32 * 1024, Box::new(io))
}

pub struct Pipes<R, W>(pub R, pub W);
impl<R: Read, W> Read for Pipes<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
impl<R, W: Write> Write for Pipes<R, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.flush()
    }
}
