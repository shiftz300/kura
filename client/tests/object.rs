use hmac::{Hmac, KeyInit, Mac};
use kura_client::object::ObjectClient;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    thread,
    time::Duration,
};
const SECRET: [u8; 32] = [0x56; 32];
const KEY: &[u8] = b"sample";
type Auth = Hmac<Sha256>;

fn bind() -> (UdpSocket, ObjectClient) {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    let c = ObjectClient::connect(s.local_addr().unwrap(), &SECRET).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    (s, c)
}
fn u64_at(b: &[u8], n: usize) -> u64 {
    u64::from_be_bytes(b[n..n + 8].try_into().unwrap())
}
fn tag(b: &[u8]) -> Vec<u8> {
    let mut h = Auth::new_from_slice(&SECRET).unwrap();
    h.update(b);
    h.finalize().into_bytes()[..16].to_vec()
}
fn request(s: &UdpSocket, op: u8) -> (Vec<u8>, SocketAddr) {
    let mut b = [0; 1200];
    let (n, peer) = s.recv_from(&mut b).unwrap();
    assert_eq!(&b[..4], b"KOW1");
    assert_eq!(b[4], op);
    assert_eq!(b[5], 0);
    assert_eq!(b[7], 0);
    assert_eq!(b[46..48], [0; 2]);
    assert_eq!(usize::from(b[6]), KEY.len());
    assert_eq!(&b[48..48 + KEY.len()], KEY);
    assert_ne!(u64_at(&b, 8), 0);
    assert_eq!(
        n,
        64 + KEY.len() + u16::from_be_bytes(b[44..46].try_into().unwrap()) as usize
    );
    assert_eq!(tag(&b[..n - 16]), b[n - 16..n]);
    (b[..n].to_vec(), peer)
}
fn response(q: &[u8], status: u8, generation: u64, arg: u64, crc: u32, data: &[u8]) -> Vec<u8> {
    let mut b = q[..48 + KEY.len()].to_vec();
    b[4] += 128;
    b[5] = status;
    b[24..32].copy_from_slice(&generation.to_be_bytes());
    b[32..40].copy_from_slice(&arg.to_be_bytes());
    b[40..44].copy_from_slice(&crc.to_be_bytes());
    b[44..46].copy_from_slice(&(data.len() as u16).to_be_bytes());
    b.extend_from_slice(data);
    b.extend(tag(&b));
    b
}

#[test]
fn put_reuses_transaction_and_request_ids_then_verifies_committed_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("source");
    let data: Vec<u8> = (0..1041).map(|i| (i * 31) as u8).collect();
    fs::write(&input, &data).unwrap();
    let crc = crc32fast::hash(&data);
    let (s, mut client) = bind();
    thread::scope(|scope| {
        scope.spawn(|| {
            let (q, p) = request(&s, 1);
            s.send_to(&response(&q, 0, 31, 0, 0, &[]), p).unwrap();
            let (q, p) = request(&s, 3);
            let tx = u64_at(&q, 16);
            assert_ne!(tx, 0);
            assert_eq!(u64_at(&q, 24), 31);
            assert_eq!(u64_at(&q, 32), 1041);
            assert_eq!(&q[40..44], &crc.to_be_bytes());
            s.send_to(&response(&q, 0, 0, 0, 0, &[]), p).unwrap();
            for offset in [0usize, 1024] {
                let (q, p) = request(&s, 4);
                assert_eq!(u64_at(&q, 16), tx);
                assert_eq!(u64_at(&q, 32), offset as u64);
                let end = (offset + 1024).min(data.len());
                assert_eq!(&q[48 + KEY.len()..q.len() - 16], &data[offset..end]);
                if offset == 0 {
                    // Server has applied this write; lose only its first ACK.
                    assert_eq!(request(&s, 4), (q.clone(), p));
                }
                s.send_to(&response(&q, 0, 0, end as u64, 0, &[]), p)
                    .unwrap();
            }
            let (q, p) = request(&s, 5);
            assert_eq!(u64_at(&q, 16), tx);
            assert_eq!(request(&s, 5), (q.clone(), p)); // lost COMMIT confirmation
            s.send_to(&response(&q, 0, 32, 1041, crc, &[]), p).unwrap();
            for offset in [0usize, 1024] {
                let (q, p) = request(&s, 2);
                assert_eq!(u64_at(&q, 24), 32);
                let end = (offset + 1024).min(data.len());
                assert_eq!(&q[40..44], &((end - offset) as u32).to_be_bytes());
                s.send_to(
                    &response(&q, 0, 32, offset as u64, 0, &data[offset..end]),
                    p,
                )
                .unwrap();
            }
        });
        let o = client.put("sample", &input).unwrap();
        assert_eq!(o.info.bytes, 1041);
        assert_eq!(o.info.generation, 32);
        assert_eq!(o.info.crc32, crc);
        assert_eq!(o.sha256, <[u8; 32]>::from(Sha256::digest(&data)));
        assert_eq!(client.retries(), 2);
    });
}

#[test]
fn get_refuses_existing_destination_and_invalid_crc_and_ignores_spurious_replies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("destination");
    for outcome in ["crc", "race", "success"] {
        let (s, mut cl) = bind();
        thread::scope(|scope| {
            scope.spawn(|| {
                let (q, p) = request(&s, 1);
                let crc = crc32fast::hash(b"abc");
                let reported_crc = if outcome == "crc" { 0 } else { crc };
                let good = response(&q, 0, 87, 3, reported_crc, &[]);
                let mut bad = good.clone();
                bad[24] = 11;
                s.send_to(&bad, p).unwrap();
                // Mismatched correlation ID carrying a valid MAC.
                let mut other = q.clone();
                other[8] ^= 0xaa;
                s.send_to(&response(&other, 0, 22, 0, 0, &[]), p).unwrap();
                s.send_to(&good, p).unwrap();
                let (q, p) = request(&s, 2);
                assert_eq!(u64_at(&q, 24), 87);
                if outcome == "race" {
                    fs::write(&path, b"previous").unwrap();
                }
                s.send_to(&response(&q, 0, 87, 0, 0, b"abc"), p).unwrap();
            });
            let got = cl.get("sample", &path);
            match outcome {
                "crc" => {
                    assert_eq!(got.unwrap_err().kind(), ErrorKind::InvalidData);
                    assert!(!path.exists());
                }
                "race" => {
                    assert_eq!(got.unwrap_err().kind(), ErrorKind::AlreadyExists);
                    assert_eq!(fs::read(&path).unwrap(), b"previous");
                }
                _ => {
                    assert_eq!(got.unwrap().info.bytes, 3);
                    assert_eq!(fs::read(&path).unwrap(), b"abc");
                }
            }
        });
        if path.exists() {
            fs::remove_file(&path).unwrap();
        }
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }
}

#[test]
fn write_times_out_after_six_identical_requests_if_peer_does_not_authenticate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source");
    fs::write(&path, b"abc").unwrap();
    let (s, mut cl) = bind();
    let worker = thread::spawn(move || {
        let (q, p) = request(&s, 1);
        s.send_to(&response(&q, 2, 0, 0, 0, &[]), p).unwrap();
        let (q, p) = request(&s, 3);
        s.send_to(&response(&q, 0, 0, 0, 0, &[]), p).unwrap();
        let first = request(&s, 4);
        for i in 0..6 {
            let (q, p) = if i == 0 {
                first.clone()
            } else {
                let next = request(&s, 4);
                assert_eq!(first, next);
                next
            };
            let mut wrong = response(&q, 0, 0, 3, 0, &[]);
            *wrong.last_mut().unwrap() ^= 1;
            s.send_to(&wrong, p).unwrap();
        }
        let (q, p) = request(&s, 6);
        s.send_to(&response(&q, 0, 0, 0, 0, &[]), p).unwrap();
    });
    assert_eq!(
        cl.put("sample", &path).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
    assert_eq!(cl.retries(), 5);
    worker.join().unwrap();
}

#[test]
fn cold_begin_can_return_a_conflict_after_a_full_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input");
    fs::write(&path, b"abc").unwrap();
    let (s, mut c) = bind();
    let worker = thread::spawn(move || {
        let (q, p) = request(&s, 1);
        s.send_to(&response(&q, 0, 7, 16 << 20, 42, &[]), p)
            .unwrap();
        let (q, p) = request(&s, 3);
        assert_eq!(u64_at(&q, 24), 7);
        assert_eq!(request(&s, 3), (q.clone(), p));
        thread::sleep(Duration::from_millis(5200));
        s.send_to(&response(&q, 4, 0, 0, 0, &[]), p).unwrap();
    });
    let err = c.put("sample", &path).unwrap_err();
    assert!(err.to_string().contains("status 4"), "{err}");
    worker.join().unwrap();
}

#[test]
fn first_read_after_commit_can_wait_for_a_cold_generation_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input");
    let data = b"abc";
    let crc = crc32fast::hash(data);
    fs::write(&path, data).unwrap();
    let (s, mut c) = bind();
    let worker = thread::spawn(move || {
        let (q, p) = request(&s, 1);
        s.send_to(&response(&q, 2, 0, 0, 0, &[]), p).unwrap();
        let (q, p) = request(&s, 3);
        s.send_to(&response(&q, 0, 0, 0, 0, &[]), p).unwrap();
        let (q, p) = request(&s, 4);
        s.send_to(&response(&q, 0, 0, 3, 0, &[]), p).unwrap();
        let (q, p) = request(&s, 5);
        s.send_to(&response(&q, 0, 9, 3, crc, &[]), p).unwrap();
        let (q, p) = request(&s, 2);
        assert_eq!(u64_at(&q, 24), 9);
        assert_eq!(request(&s, 2), (q.clone(), p));
        thread::sleep(Duration::from_millis(5200));
        s.send_to(&response(&q, 0, 9, 0, 0, data), p).unwrap();
    });
    let o = c.put("sample", &path).unwrap();
    assert_eq!(o.info.generation, 9);
    assert_eq!(o.sha256, <[u8; 32]>::from(Sha256::digest(data)));
    worker.join().unwrap();
}

#[test]
fn cold_stat_accepts_a_reply_later_than_the_chunk_retry_budget() {
    let (s, mut c) = bind();
    let worker = thread::spawn(move || {
        let (q, p) = request(&s, 1);
        thread::sleep(Duration::from_millis(5200));
        s.send_to(&response(&q, 0, 17, 16 << 20, 42, &[]), p)
            .unwrap();
    });
    assert_eq!(c.stat("sample").unwrap().unwrap().bytes, 16 << 20);
    assert_eq!(c.retries(), 1);
    worker.join().unwrap();
}

#[test]
fn generation_conflict_does_not_overwrite_or_begin_another_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty");
    fs::write(&path, []).unwrap();
    let (s, mut cl) = bind();
    let server = thread::spawn(move || {
        let (q, p) = request(&s, 1);
        s.send_to(&response(&q, 2, 0, 0, 0, &[]), p).unwrap();
        let (q, p) = request(&s, 3);
        assert_eq!(u64_at(&q, 24), 0);
        assert_eq!(u64_at(&q, 32), 0);
        s.send_to(&response(&q, 4, 0, 0, 0, &[]), p).unwrap();
    });
    assert_eq!(
        cl.put("sample", &path).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    server.join().unwrap();
}
