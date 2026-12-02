use kura_client::download;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    thread,
    time::Duration,
};

const TOKEN: u64 = 0x1234;
const INFO: u32 = 2;
const DATA: u32 = 4;

fn server() -> UdpSocket {
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    sock
}

fn request(sock: &UdpSocket) -> ([u8; 32], SocketAddr) {
    let mut bytes = [0; 33];
    let (n, peer) = sock.recv_from(&mut bytes).unwrap();
    assert_eq!(n, 32);
    assert_eq!(&bytes[..4], b"KUD1");
    (bytes[..32].try_into().unwrap(), peer)
}

fn reply(
    sock: &UdpSocket,
    (mut header, addr): ([u8; 32], SocketAddr),
    op: u32,
    token: u64,
    payload: &[u8],
) {
    header[4..8].copy_from_slice(&op.to_be_bytes());
    header[8..16].copy_from_slice(&token.to_be_bytes());
    let mut bytes = header.to_vec();
    bytes.extend_from_slice(payload);
    sock.send_to(&bytes, addr).unwrap();
}

fn hello(sock: &UdpSocket, size: usize) {
    let (mut h, peer) = request(sock);
    assert_eq!(u32::from_be_bytes(h[4..8].try_into().unwrap()), 1);
    h[16..24].copy_from_slice(&(size as u64).to_be_bytes());
    h[28..32].copy_from_slice(&1024u32.to_be_bytes());
    reply(sock, (h, peer), INFO, TOKEN, &[]);
}

fn range(h: &[u8; 32]) -> std::ops::Range<usize> {
    assert_eq!(u32::from_be_bytes(h[4..8].try_into().unwrap()), 3);
    let offset = u64::from_be_bytes(h[16..24].try_into().unwrap()) as usize;
    let n = u32::from_be_bytes(h[28..32].try_into().unwrap()) as usize;
    assert!((1..=1024).contains(&n));
    offset..offset + n
}

#[test]
fn verifies_reordered_duplicate_and_retried_blocks_with_a_short_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("copy");
    let source: Vec<u8> = (0..6 * 1024 + 19)
        .map(|i| ((i / 1024 + 1) ^ i) as u8)
        .collect();
    let sha = Sha256::digest(&source).into();
    let sock = server();
    let addr = sock.local_addr().unwrap();
    thread::scope(|s| {
        s.spawn(|| {
            request(&sock); // lose the first HELLO
            hello(&sock, source.len());
            let mut requests: Vec<_> = (0..6).map(|_| request(&sock)).collect();
            requests.sort_by_key(|(h, _)| range(h).start);
            let first = requests[0];
            for req in requests.drain(1..).rev() {
                let bytes = &source[range(&req.0)];
                reply(&sock, req, DATA, TOKEN, bytes);
                reply(&sock, req, DATA, TOKEN, bytes);
            }
            reply(&sock, first, DATA, TOKEN + 1, &[7; 1024]);
            let repeated = request(&sock);
            assert_eq!(first, repeated);
            reply(&sock, repeated, DATA, TOKEN, &source[range(&repeated.0)]);
            let tail = request(&sock);
            reply(&sock, tail, DATA, TOKEN, &source[range(&tail.0)]);
        });
        let result = download(addr, &dest, Some(sha)).unwrap();
        assert_eq!(result.bytes, source.len() as u64);
        assert_eq!(result.sha256, sha);
        assert_eq!(result.retries, 2);
    });
    assert_eq!(fs::read(&dest).unwrap(), source);
    assert_eq!(tmp.path().read_dir().unwrap().count(), 1);
}

#[test]
fn hash_mismatch_and_media_error_leave_no_visible_file() {
    for remote_error in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("file");
        let sock = server();
        let addr = sock.local_addr().unwrap();
        let worker = thread::spawn(move || {
            hello(&sock, 3);
            let (mut hdr, peer) = request(&sock);
            if remote_error {
                hdr[28..32].copy_from_slice(&3u32.to_be_bytes());
                reply(&sock, (hdr, peer), 5, TOKEN, &[]);
            } else {
                reply(&sock, (hdr, peer), DATA, TOKEN, b"bad");
            }
        });
        let err = download(addr, &dest, Some([0; 32])).unwrap_err();
        worker.join().unwrap();
        assert!(err.to_string().contains(if remote_error {
            "media error"
        } else {
            "integrity"
        }));
        assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn refuses_concurrent_destination_and_can_publish_an_empty_file() {
    for race in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("object");
        let sock = server();
        let addr = sock.local_addr().unwrap();
        thread::scope(|s| {
            s.spawn(|| {
                let (mut header, peer) = request(&sock);
                if race {
                    fs::write(&dest, b"old").unwrap();
                }
                header[28..32].copy_from_slice(&1024u32.to_be_bytes());
                reply(&sock, (header, peer), INFO, TOKEN, &[]);
            });
            let result = download(addr, &dest, None);
            if race {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::AlreadyExists);
                assert_eq!(fs::read(&dest).unwrap(), b"old");
            } else {
                assert_eq!(result.unwrap().bytes, 0);
                assert!(fs::read(&dest).unwrap().is_empty());
            }
        });
        assert_eq!(tmp.path().read_dir().unwrap().count(), 1);
    }
}
