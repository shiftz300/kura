//! Authenticated KOW1 immutable-generation reads and compare-and-swap writes.
use crate::{publish, receive, staging_file};
use crc32fast::Hasher;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, BufWriter, Read, Seek, Write},
    net::{SocketAddr, UdpSocket},
    path::Path,
    time::{Duration, Instant},
};

const HEADER: usize = 48;
const TAG: usize = 16;
const CHUNK: usize = 1024;
pub const MAX_SIZE: u64 = 16 << 20;
const MAX_PACKET: usize = HEADER + 32 + CHUNK + TAG;
type Auth = Hmac<Sha256>;
#[repr(u8)]
#[derive(Clone, Copy)]
enum Op {
    Stat = 1,
    Read,
    Begin,
    Write,
    Commit,
    Abort,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub generation: u64,
    pub bytes: u64,
    pub crc32: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedObject {
    pub info: ObjectInfo,
    pub sha256: [u8; 32],
}

struct Reply {
    generation: u64,
    arg: u64,
    crc: u32,
    data: Vec<u8>,
}
impl Reply {
    fn info(&self) -> io::Result<ObjectInfo> {
        if self.generation == 0
            || self.arg > MAX_SIZE
            || !self.data.is_empty()
            || (self.arg == 0 && self.crc != 0)
        {
            return Err(invalid("invalid object metadata"));
        }
        Ok(ObjectInfo {
            generation: self.generation,
            bytes: self.arg,
            crc32: self.crc,
        })
    }
}

#[derive(Default)]
struct Request<'a> {
    tx: u64,
    generation: u64,
    arg: u64,
    crc: u32,
    data: &'a [u8],
}

fn valid_key(key: &str) -> bool {
    (1..=32).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn nonce() -> io::Result<u64> {
    loop {
        let n = getrandom::u64().map_err(|e| io::Error::other(e.to_string()))?;
        if n != 0 {
            return Ok(n);
        }
    }
}

fn remote_error(status: u8) -> io::Error {
    let (kind, msg) = match status {
        1 => (io::ErrorKind::InvalidInput, "invalid request"),
        2 => (io::ErrorKind::NotFound, "object missing"),
        3 => (io::ErrorKind::ResourceBusy, "writer busy"),
        4 => (
            io::ErrorKind::InvalidData,
            "stale generation or transaction",
        ),
        5 => (io::ErrorKind::InvalidData, "unexpected write offset"),
        6 => (io::ErrorKind::InvalidData, "integrity check failed"),
        7 => (io::ErrorKind::Other, "media failure"),
        8 => (io::ErrorKind::InvalidInput, "object too large"),
        9 => (io::ErrorKind::StorageFull, "storage full"),
        _ => (io::ErrorKind::InvalidData, "unknown reply status"),
    };
    io::Error::new(kind, format!("KOW1 status {status}: {msg}"))
}

/// One connected UDP peer and its USB-issued 32-byte key. Calls are serialized.
pub struct ObjectClient {
    socket: UdpSocket,
    mac: Auth,
    id: u64,
    retries: u64,
}

impl ObjectClient {
    pub fn connect(peer: SocketAddr, session_key: &[u8; 32]) -> io::Result<Self> {
        let socket = UdpSocket::bind(if peer.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        })?;
        socket.connect(peer)?;
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        Ok(Self {
            socket,
            mac: Auth::new_from_slice(session_key).unwrap(),
            id: nonce()?,
            retries: 0,
        })
    }
    pub fn retries(&self) -> u64 {
        self.retries
    }
    fn call(&mut self, op: Op, key: &str, q: Request<'_>) -> io::Result<Reply> {
        if !valid_key(key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid object key",
            ));
        }
        let id = self.id;
        self.id = self.id.wrapping_add(1).max(1);
        let mut packet = [0; MAX_PACKET];
        packet[..4].copy_from_slice(b"KOW1");
        packet[4] = op as u8;
        packet[6] = key.len() as u8;
        packet[8..16].copy_from_slice(&id.to_be_bytes());
        packet[16..24].copy_from_slice(&q.tx.to_be_bytes());
        packet[24..32].copy_from_slice(&q.generation.to_be_bytes());
        packet[32..40].copy_from_slice(&q.arg.to_be_bytes());
        packet[40..44].copy_from_slice(&q.crc.to_be_bytes());
        packet[44..46].copy_from_slice(&(q.data.len() as u16).to_be_bytes());
        let at = HEADER + key.len();
        let end = at + q.data.len();
        packet[HEADER..at].copy_from_slice(key.as_bytes());
        packet[at..end].copy_from_slice(q.data);
        let mut m = self.mac.clone();
        m.update(&packet[..end]);
        packet[end..end + TAG].copy_from_slice(&m.finalize().into_bytes()[..TAG]);

        let mut buf = [0; MAX_PACKET + 1];
        // The CYD may stream and hash a full 16 MiB generation before replying.
        // COMMIT invalidates the reader; switching objects can evict it between
        // any two requests. Even a 1 KiB READ or BEGIN may scan the full object.
        let waits_ms: &[u64] = match op {
            Op::Stat | Op::Commit => &[1000, 5000, 18000, 36000],
            Op::Read | Op::Begin => &[150, 450, 4400, 20000, 35000],
            Op::Write | Op::Abort => &[150, 300, 600, 1200, 1200, 1200],
        };
        let cutoff = Instant::now() + Duration::from_millis(waits_ms.iter().sum());
        for (attempt, &wait_ms) in waits_ms.iter().enumerate() {
            if Instant::now() >= cutoff {
                break;
            }
            if attempt > 0 {
                self.retries += 1;
            }
            if self.socket.send(&packet[..end + TAG])? != end + TAG {
                return Err(io::Error::other("short UDP send"));
            }
            let deadline = cutoff.min(Instant::now() + Duration::from_millis(wait_ms));
            while let Some(n) = receive(&self.socket, deadline, &mut buf)? {
                if n < at + TAG
                    || n > MAX_PACKET
                    || &buf[..4] != b"KOW1"
                    || buf[4] != (op as u8) + 128
                    || buf[6] as usize != key.len()
                    || buf[7] != 0
                    || buf[46..48] != [0; 2]
                    || buf[8..24] != packet[8..24]
                    || buf[HEADER..at] != *key.as_bytes()
                {
                    continue;
                }
                let payload_len = u16::from_be_bytes(buf[44..46].try_into().unwrap()) as usize;
                if n != at + payload_len + TAG || payload_len > CHUNK {
                    continue;
                }
                let mut m = self.mac.clone();
                m.update(&buf[..n - TAG]);
                if m.verify_truncated_left(&buf[n - TAG..n]).is_err() {
                    continue;
                }
                if buf[5] != 0 {
                    if payload_len != 0 {
                        continue;
                    }
                    if matches!(op, Op::Write) && buf[5] == 5 && attempt + 1 < waits_ms.len() {
                        break;
                    }
                    return Err(remote_error(buf[5]));
                }
                return Ok(Reply {
                    generation: u64::from_be_bytes(buf[24..32].try_into().unwrap()),
                    arg: u64::from_be_bytes(buf[32..40].try_into().unwrap()),
                    crc: u32::from_be_bytes(buf[40..44].try_into().unwrap()),
                    data: buf[at..at + payload_len].to_vec(),
                });
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no authenticated KOW1 reply for operation {}", op as u8),
        ))
    }
    pub fn stat(&mut self, key: &str) -> io::Result<Option<ObjectInfo>> {
        match self.call(Op::Stat, key, Request::default()) {
            Ok(reply) => reply.info().map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn read_to(
        &mut self,
        key: &str,
        info: ObjectInfo,
        writer: &mut impl Write,
    ) -> io::Result<[u8; 32]> {
        let mut sha = Sha256::new();
        let mut crc = Hasher::new();
        for offset in (0..info.bytes).step_by(CHUNK) {
            let n = (info.bytes - offset).min(CHUNK as u64) as usize;
            let r = self.call(
                Op::Read,
                key,
                Request {
                    generation: info.generation,
                    arg: offset,
                    crc: n as u32,
                    ..Default::default()
                },
            )?;
            if r.generation != info.generation || r.arg != offset || r.data.len() != n {
                return Err(invalid("wrong READ range or generation"));
            }
            writer.write_all(&r.data)?;
            sha.update(&r.data);
            crc.update(&r.data);
        }
        if crc.finalize() != info.crc32 {
            return Err(invalid("download CRC mismatch"));
        }
        Ok(sha.finalize().into())
    }
    /// Stream a single generation into a new file, verify CRC and sync/read back SHA-256.
    pub fn get(&mut self, key: &str, destination: &Path) -> io::Result<VerifiedObject> {
        let info = self.stat(key)?.ok_or_else(|| remote_error(2))?;
        let mut tmp = staging_file(destination)?;
        let mut writer = BufWriter::new(tmp.as_file_mut());
        let sha256 = self.read_to(key, info, &mut writer)?;
        writer.flush()?;
        drop(writer);
        publish(tmp, destination, sha256)?;
        Ok(VerifiedObject { info, sha256 })
    }
    /// Use the generation observed by STAT to create or replace. Verify the
    /// committed version by authenticated readback and comparison with the source SHA.
    pub fn put(&mut self, key: &str, path: &Path) -> io::Result<VerifiedObject> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let bytes = meta.len();
        if !meta.is_file() || bytes > MAX_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected regular file of at most 16 MiB",
            ));
        }
        let mut sha = Sha256::new();
        let mut crc = Hasher::new();
        let mut buf = [0; CHUNK];
        for offset in (0..bytes).step_by(CHUNK) {
            let n = (bytes - offset).min(CHUNK as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            sha.update(&buf[..n]);
            crc.update(&buf[..n]);
        }
        let expected: [u8; 32] = sha.finalize().into();
        let crc = crc.finalize();
        file.rewind()?;
        let old = self.stat(key)?.map_or(0, |o| o.generation);
        let tx = nonce()?;
        let begin = self.call(
            Op::Begin,
            key,
            Request {
                tx,
                generation: old,
                arg: bytes,
                crc,
                ..Default::default()
            },
        );
        match begin {
            Ok(r) if r.data.is_empty() => (),
            Ok(_) => {
                let _ = self.call(
                    Op::Abort,
                    key,
                    Request {
                        tx,
                        ..Default::default()
                    },
                );
                return Err(invalid("invalid BEGIN acknowledgement"));
            }
            Err(e) => {
                if e.kind() == io::ErrorKind::TimedOut {
                    let _ = self.call(
                        Op::Abort,
                        key,
                        Request {
                            tx,
                            ..Default::default()
                        },
                    );
                }
                return Err(e);
            }
        }
        let send_file = (|| {
            let mut sent = Sha256::new();
            for offset in (0..bytes).step_by(CHUNK) {
                let n = (bytes - offset).min(CHUNK as u64) as usize;
                file.read_exact(&mut buf[..n])?;
                let reply = self.call(
                    Op::Write,
                    key,
                    Request {
                        tx,
                        arg: offset,
                        data: &buf[..n],
                        ..Default::default()
                    },
                )?;
                if reply.arg != offset + n as u64 || !reply.data.is_empty() {
                    return Err(invalid("wrong WRITE acknowledgement"));
                }
                sent.update(&buf[..n]);
            }
            if <[u8; 32]>::from(sent.finalize()) != expected || file.read(&mut buf[..1])? != 0 {
                return Err(invalid("source changed during transfer"));
            }
            Ok(())
        })();
        if let Err(e) = send_file {
            let _ = self.call(
                Op::Abort,
                key,
                Request {
                    tx,
                    ..Default::default()
                },
            );
            return Err(e);
        }
        let reply = self
            .call(
                Op::Commit,
                key,
                Request {
                    tx,
                    ..Default::default()
                },
            )
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("COMMIT could not be confirmed; query STAT before retrying: {e}"),
                )
            })?;
        let info = reply.info()?;
        if info.generation == old || info.bytes != bytes || info.crc32 != crc {
            return Err(invalid("unexpected committed metadata"));
        }
        let actual = self.read_to(key, info, &mut io::sink()).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "committed generation {} could not be verified: {e}",
                    info.generation
                ),
            )
        })?;
        if actual != expected {
            return Err(invalid("committed object SHA-256 differs from source"));
        }
        Ok(VerifiedObject {
            info,
            sha256: actual,
        })
    }
}
