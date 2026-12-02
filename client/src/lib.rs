//! A six-request KUD1 downloader for one immutable file publication.
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs,
    io::{self, BufWriter, Read, Seek, Write},
    net::{SocketAddr, UdpSocket},
    path::Path,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const HEADER: usize = 32;
const BLOCK: usize = 1024;
const WINDOW: usize = 6;
const MAX_SENDS: u32 = 6;
const START_RTO: u64 = 150;
const MAX_RTO: u64 = 1200;
const HELLO: u32 = 1;
const INFO: u32 = 2;
const READ: u32 = 3;
const DATA: u32 = 4;
const ERROR: u32 = 5;

#[derive(Debug)]
pub struct Download {
    pub bytes: u64,
    pub retries: u64,
    pub sha256: [u8; 32],
}

#[derive(Clone, Copy)]
struct Header {
    op: u32,
    generation: u64,
    offset: u64,
    id: u32,
    value: u32,
}

impl Header {
    fn encode(self) -> [u8; HEADER] {
        let mut out = [0; HEADER];
        out[..4].copy_from_slice(b"KUD1");
        out[4..8].copy_from_slice(&self.op.to_be_bytes());
        out[8..16].copy_from_slice(&self.generation.to_be_bytes());
        out[16..24].copy_from_slice(&self.offset.to_be_bytes());
        out[24..28].copy_from_slice(&self.id.to_be_bytes());
        out[28..].copy_from_slice(&self.value.to_be_bytes());
        out
    }

    fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER || &buf[..4] != b"KUD1" {
            return None;
        }
        Some(Self {
            op: u32::from_be_bytes(buf[4..8].try_into().ok()?),
            generation: u64::from_be_bytes(buf[8..16].try_into().ok()?),
            offset: u64::from_be_bytes(buf[16..24].try_into().ok()?),
            id: u32::from_be_bytes(buf[24..28].try_into().ok()?),
            value: u32::from_be_bytes(buf[28..32].try_into().ok()?),
        })
    }
}

fn send(socket: &UdpSocket, header: Header) -> io::Result<()> {
    loop {
        match socket.send(&header.encode()) {
            Ok(HEADER) => return Ok(()),
            Ok(_) => return Err(io::Error::other("short UDP send")),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

// Keep the absolute deadline even when unrelated or malformed messages arrive.
fn receive(socket: &UdpSocket, deadline: Instant, buf: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(None);
        };
        socket.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        match socket.recv(buf) {
            Ok(n) => return Ok(Some(n)),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            #[cfg(windows)]
            Err(e) if e.raw_os_error() == Some(10040) => continue, // WSAEMSGSIZE
            Err(e) => return Err(e),
        }
    }
}

fn backoff(rto: u64, sends: u32) -> Duration {
    Duration::from_millis((rto << (sends - 1)).min(MAX_RTO))
}

fn handshake(socket: &UdpSocket) -> io::Result<(Header, u64)> {
    let id = getrandom::u32().map_err(|e| io::Error::other(e.to_string()))?;
    let mut buf = [0; HEADER + BLOCK + 1];
    for sends in 1..=MAX_SENDS {
        send(
            socket,
            Header {
                op: HELLO,
                generation: 0,
                offset: 0,
                id,
                value: 0,
            },
        )?;
        let deadline = Instant::now() + backoff(START_RTO, sends);
        while let Some(n) = receive(socket, deadline, &mut buf)? {
            if let Some(h) = Header::parse(&buf[..n])
                && h.op == INFO
                && n == HEADER
                && h.id == id
                && h.generation != 0
                && h.value == BLOCK as u32
            {
                return Ok((h, u64::from(sends - 1)));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "no KUD1 publication replied",
    ))
}

struct Pending {
    header: Header,
    sends: u32,
    sent: Instant,
    deadline: Instant,
    payload: Option<[u8; BLOCK]>,
}

fn stream(
    socket: &UdpSocket,
    info: Header,
    output: &mut impl Write,
    retries: &mut u64,
) -> io::Result<[u8; 32]> {
    let mut slots: VecDeque<Pending> = VecDeque::with_capacity(WINDOW);
    let mut issued = 0u64;
    let mut rto = START_RTO;
    let mut buf = [0u8; HEADER + BLOCK + 1];
    let mut hash = Sha256::new();
    while issued < info.offset || !slots.is_empty() {
        let now = Instant::now();
        while slots.len() < WINDOW && issued < info.offset {
            let len = (info.offset - issued).min(BLOCK as u64) as u32;
            // Offset and generation disambiguate delayed replies even after an ID wrap.
            let id = ((issued / BLOCK as u64) % u64::from(u32::MAX)) as u32 + 1;
            slots.push_back(Pending {
                header: Header {
                    op: READ,
                    generation: info.generation,
                    offset: issued,
                    id,
                    value: len,
                },
                sends: 0,
                sent: now,
                deadline: now,
                payload: None,
            });
            issued += u64::from(len);
        }
        let mut earliest = None;
        for slot in slots.iter_mut().filter(|s| s.payload.is_none()) {
            if slot.deadline <= now {
                if slot.sends == MAX_SENDS {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("READ timed out at offset {}", slot.header.offset),
                    ));
                }
                send(socket, slot.header)?;
                if slot.sends != 0 {
                    *retries += 1;
                }
                slot.sends += 1;
                slot.sent = Instant::now();
                slot.deadline = slot.sent + backoff(rto, slot.sends);
            }
            earliest = Some(earliest.map_or(slot.deadline, |t: Instant| t.min(slot.deadline)));
        }
        let Some(n) = receive(
            socket,
            earliest.expect("uncommitted head awaits a reply"),
            &mut buf,
        )?
        else {
            continue;
        };
        let Some(h) = Header::parse(&buf[..n]) else {
            continue;
        };
        if h.generation != info.generation {
            continue;
        }
        let Some(slot) = slots
            .iter_mut()
            .find(|s| s.header.id == h.id && s.header.offset == h.offset && s.payload.is_none())
        else {
            continue;
        };
        if h.op == ERROR && n == HEADER {
            let reason = match h.value {
                1 => "publication changed",
                2 => "range refused",
                3 => "media error",
                _ => "unknown remote error",
            };
            return Err(io::Error::other(format!("{reason} at offset {}", h.offset)));
        }
        if h.op != DATA || h.value != slot.header.value || n != HEADER + h.value as usize {
            continue;
        }
        let mut block = [0; BLOCK];
        block[..n - HEADER].copy_from_slice(&buf[HEADER..n]);
        slot.payload = Some(block);
        if slot.sends == 1 {
            let ms = slot.sent.elapsed().as_millis().min(MAX_RTO as u128) as u64;
            rto = (7 * rto + (3 * ms + 20).min(MAX_RTO)).div_ceil(8);
        }
        while slots.front().is_some_and(|s| s.payload.is_some()) {
            let slot = slots.pop_front().unwrap();
            let block = slot.payload.unwrap();
            let bytes = &block[..slot.header.value as usize];
            output.write_all(bytes)?;
            hash.update(bytes);
        }
    }
    Ok(hash.finalize().into())
}

/// Download to an exclusively created sibling temporary file, sync and hash-check
/// its contents, then publish without replacing an existing destination. Supply a
/// trusted SHA-256 to verify the remote contents against an independent reference.
pub fn download(peer: SocketAddr, dest: &Path, expected: Option<[u8; 32]>) -> io::Result<Download> {
    let mut tmp = staging_file(dest)?;
    let socket = UdpSocket::bind(if peer.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })?;
    socket.connect(peer)?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    let (info, mut retries) = handshake(&socket)?;
    let mut out = BufWriter::with_capacity(65536, tmp.as_file_mut());
    let sha256 = stream(&socket, info, &mut out, &mut retries)?;
    out.flush()?;
    drop(out);
    if expected.is_some_and(|h| h != sha256) || tmp.as_file().metadata()?.len() != info.offset {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "download integrity mismatch",
        ));
    }
    publish(tmp, dest, sha256)?;
    Ok(Download {
        bytes: info.offset,
        retries,
        sha256,
    })
}

fn staging_file(dest: &Path) -> io::Result<NamedTempFile> {
    match fs::symlink_metadata(dest) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination exists",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    NamedTempFile::new_in(parent)
}

fn publish(mut tmp: NamedTempFile, dest: &Path, sha256: [u8; 32]) -> io::Result<()> {
    let file = tmp.as_file_mut();
    file.sync_all()?;
    file.rewind()?;
    let mut saved = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        saved.update(&buf[..n]);
    }
    if <[u8; 32]>::from(saved.finalize()) != sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local file verification failed",
        ));
    }
    tmp.persist_noclobber(dest)?;
    Ok(())
}

pub mod object;
