use kura_backend::{Access, Backend, Capabilities, DeviceError, Fault, Request, Storage};
use std::cell::Cell;

struct Medium<'a> {
    now: &'a Cell<u64>,
    small: &'a Cell<bool>,
    caps: Capabilities,
    reads: usize,
    writes: usize,
    fail: bool,
}
impl Medium<'_> {
    fn call(&self, n: usize, small: bool) {
        let ns = if small && n > 1024 {
            100 * n as u64
        } else {
            512 + n as u64
        };
        self.now.set(self.now.get() + ns);
    }
}
impl Storage for Medium<'_> {
    type Error = u8;
    fn capabilities(&self) -> Capabilities {
        self.caps
    }
    fn read(&mut self, off: u64, dst: &mut [u8]) -> Result<usize, DeviceError<u8>> {
        self.reads += 1;
        self.call(dst.len(), self.small.get());
        for (i, b) in dst.iter_mut().enumerate() {
            *b = ((off + i as u64) ^ (off >> 32)) as u8;
        }
        Ok(dst.len())
    }
    fn write(&mut self, _: u64, src: &[u8]) -> Result<usize, DeviceError<u8>> {
        self.writes += 1;
        self.call(src.len(), true);
        if self.fail && self.writes == 2 {
            return Err(DeviceError {
                confirmed: 2,
                error: 17,
            });
        }
        Ok(src.len())
    }
    fn sync(&mut self) -> Result<(), u8> {
        Err(31)
    }
}
fn medium<'a>(time: &'a Cell<u64>, small: &'a Cell<bool>) -> Medium<'a> {
    Medium {
        now: time,
        small,
        caps: Capabilities {
            extent: 1u64 << 35,
            alignment: 1,
            max_transfer: 16384,
            preferred: 4096,
            writable: true,
            sync: true,
        },
        reads: 0,
        writes: 0,
        fail: false,
    }
}
fn request(access: Access) -> Request {
    Request {
        access,
        max_transfer: 8192,
        latency_ns: None,
    }
}

#[test]
fn learn_directions_independently_and_relearn_changed_media_cost() {
    let now = Cell::new(0);
    let small = Cell::new(false);
    let mut b = Backend::open(medium(&now, &small), request(Access::ReadWriteSync), || {
        now.get()
    })
    .unwrap();
    let mut data = [0; 16384];
    for _ in 0..32 {
        b.read_exact_at((1u64 << 32) + 19, &mut data).unwrap();
        b.write_all_at(0, &data).unwrap();
    }
    assert_eq!(data[0], 18);
    assert_eq!(data[200], 218);
    assert_eq!(b.read_tuning().recommended(), Some(8192));
    assert_eq!(b.write_tuning().recommended(), Some(1024));
    small.set(true);
    for _ in 0..320 {
        b.read_exact_at(0, &mut data).unwrap();
    }
    assert_eq!(b.read_tuning().recommended(), Some(1024));
    assert_eq!(b.sync(), Err(Fault::Device(31)));
}

#[test]
fn limits_latency_and_permissions_are_enforced() {
    let now = Cell::new(0);
    let small = Cell::new(false);
    let mut m = medium(&now, &small);
    m.caps.alignment = 512;
    m.caps.max_transfer = 5000;
    let mut req = request(Access::Read);
    req.latency_ns = Some(4700);
    let mut b = Backend::open(m, req, || now.get()).unwrap();
    assert_eq!(b.capabilities().max_transfer, 4608);
    assert!(!b.capabilities().writable && !b.capabilities().sync);
    assert_eq!(
        b.read_tuning().candidates().collect::<Vec<_>>(),
        [1024, 4096, 4608]
    );
    assert_eq!(
        b.write_all_at(0, &[1; 512]).unwrap_err().reason,
        Fault::Unsupported
    );
    assert_eq!(
        b.read_exact_at(1, &mut [0; 512]).unwrap_err().reason,
        Fault::Unaligned
    );
    assert_eq!(
        b.read_exact_at(b.extent(), &mut [0; 512])
            .unwrap_err()
            .reason,
        Fault::OutOfRange
    );
    assert_eq!(now.get(), 0);
    for _ in 0..20 {
        b.read_exact_at(0, &mut [0; 16384]).unwrap();
    }
    assert_eq!(b.read_tuning().recommended(), Some(4096));
    let mut m = medium(&now, &small);
    m.caps.sync = false;
    assert!(matches!(
        Backend::open(m, request(Access::ReadWriteSync), || 0),
        Err(Fault::Unsupported)
    ));
}

#[test]
fn errors_preserve_the_confirmed_prefix_without_retrying_writes() {
    let now = Cell::new(0);
    let small = Cell::new(false);
    let mut m = medium(&now, &small);
    m.fail = true;
    let mut b = Backend::open(m, request(Access::ReadWrite), || now.get()).unwrap();
    let err = b.write_all_at(0, &[1; 8192]).unwrap_err();
    assert_eq!(err.reason, Fault::Device(17));
    assert_eq!(err.confirmed, 1026);
}

#[cfg(feature = "probe")]
#[test]
fn desktop_reopen_verify_and_refuse_existing_file() {
    use kura_backend::file::FileDevice;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("object");
    let dev = FileDevice::create_new(&path, 37).unwrap();
    let mut b = Backend::open(dev, request(Access::ReadWriteSync), || 0).unwrap();
    b.write_all_at(31, b"kura!!").unwrap();
    b.sync().unwrap();
    drop(b);
    assert!(FileDevice::create_new(&path, 0).is_err());
    let mut b = Backend::open(
        FileDevice::open(&path, false).unwrap(),
        request(Access::Read),
        || 0,
    )
    .unwrap();
    let mut out = [0; 6];
    b.read_exact_at(31, &mut out).unwrap();
    assert_eq!(&out, b"kura!!");
}

#[test]
fn small_requests_learn_without_probing_outside_the_requested_bytes() {
    let clock = Cell::new(0);
    let costs = Cell::new(false);
    let mut b = Backend::open(medium(&clock, &costs), request(Access::Read), || {
        clock.get()
    })
    .unwrap();
    for _ in 0..10 {
        b.read_exact_at(0, &mut [0; 1024]).unwrap();
    }
    assert_eq!(b.read_tuning().recommended(), Some(1024));
    assert_eq!(clock.get(), 10 * (512 + 1024));
    assert_eq!(b.write_tuning().recommended(), None);
}

#[test]
fn sd_hint_learns_full_4k_requests_with_a_larger_staging_buffer() {
    let now = Cell::new(0);
    let costs = Cell::new(false);
    let mut dev = medium(&now, &costs);
    dev.caps.alignment = 512;
    dev.caps.preferred = 2048;
    let mut req = request(Access::Read);
    req.max_transfer = 16384;
    let mut backend = Backend::open(dev, req, || now.get()).unwrap();
    for _ in 0..30 {
        backend.read_exact_at(0, &mut [0; 4096]).unwrap();
    }
    assert_eq!(backend.read_tuning().recommended(), Some(4096));
}

#[cfg(feature = "probe")]
#[test]
fn files_keep_their_extent_and_report_the_prefix_on_external_truncation() {
    use kura_backend::file::FileDevice;
    use std::io::ErrorKind;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("extent");
    let mut dev = FileDevice::create_new(&path, 8).unwrap();
    assert_eq!(dev.write(0, b"12345678").unwrap(), 8);
    assert_eq!(dev.write(8, b"").unwrap(), 0);
    for offset in [7, u64::MAX] {
        let err = dev.write(offset, b"ab").unwrap_err();
        assert_eq!(err.confirmed, 0);
        assert_eq!(err.error.kind(), ErrorKind::InvalidInput);
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"12345678");
    let mut reader = FileDevice::open(&path, false).unwrap();
    assert_eq!(
        reader.write(0, b"x").unwrap_err().error.kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(reader.sync().unwrap_err().kind(), ErrorKind::Unsupported);
    let mut session = Backend::open(reader, request(Access::Read), || 0).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(3)
        .unwrap();
    let mut buf = [0; 8];
    let failed = session.read_exact_at(0, &mut buf).unwrap_err();
    assert_eq!(failed.confirmed, 3);
    assert!(matches!(failed.reason, Fault::NoProgress));
    assert_eq!(&buf[..3], b"123");
}
