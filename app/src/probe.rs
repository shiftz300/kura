//! Exercise the negotiated data path on the filesystem selected by the user.
use kura_backend::{Access, Backend, Request, Storage, file::FileDevice};
use std::{
    env,
    ffi::OsString,
    io::{self, IsTerminal},
    path::Path,
    time::{Duration, Instant},
};

fn pattern(dst: &mut [u8], offset: u64) {
    for (i, word) in dst.chunks_mut(8).enumerate() {
        let value = (offset / 8 + i as u64)
            .wrapping_mul(0x9e3779b97f4a7c15)
            .rotate_left(21);
        word.copy_from_slice(&value.to_le_bytes()[..word.len()]);
    }
}

fn bench(dir: &Path, cap: usize) -> io::Result<()> {
    const EXTENT: u64 = 8 << 20;
    const BATCH: usize = 128 << 10;
    if cap == 0 || cap > BATCH {
        return Err(io::Error::other("max-call-bytes must be 1..=131072"));
    }
    let dev = FileDevice::scratch_in(dir, EXTENT)?;
    let caps = dev.capabilities();
    let start = Instant::now();
    let request = Request {
        access: Access::ReadWriteSync,
        max_transfer: cap,
        latency_ns: None,
    };
    let mut backend = Backend::open(dev, request, || start.elapsed().as_nanos() as u64)
        .map_err(io::Error::other)?;
    println!(
        "extent={} alignment={} fs_hint={} candidates={:?}",
        caps.extent,
        caps.alignment,
        caps.preferred,
        backend.read_tuning().candidates().collect::<Vec<_>>()
    );
    let mut buf = vec![0; BATCH];
    let mut expected = vec![0; BATCH];
    // Keep the existing keys and scale for scripts that parse the probe.
    let rate = |elapsed: Duration| {
        let per_second = EXTENT as f64 / elapsed.as_secs_f64();
        if io::stdout().is_terminal() {
            format!("={:.2} MB/s", per_second / 1_000_000.)
        } else {
            format!("_MiB_s={:.2}", per_second / 1_048_576.)
        }
    };
    for writing in [true, false] {
        let mut calls = Vec::new();
        let mut elapsed = Duration::ZERO;
        for off in (0..EXTENT).step_by(BATCH) {
            pattern(&mut expected, off);
            let start = Instant::now();
            let result = if writing {
                backend.write_all_at(off, &expected)
            } else {
                backend.read_exact_at(off, &mut buf)
            };
            let delta = start.elapsed();
            result.map_err(|e| io::Error::other(format!("offset={off}: {e:?}")))?;
            elapsed += delta;
            calls.push(delta);
            if !writing && buf != expected {
                return Err(io::Error::other(format!("verification failed at {off}")));
            }
        }
        calls.sort_unstable();
        let (op, tune) = if writing {
            ("write", backend.write_tuning())
        } else {
            ("read", backend.read_tuning())
        };
        println!(
            "{op} bytes={EXTENT} selected={:?} io{} batch_p99_us={}",
            tune.recommended(),
            rate(elapsed),
            calls[(calls.len() * 99).div_ceil(100) - 1].as_micros()
        );
        if writing {
            let start = Instant::now();
            backend
                .sync()
                .map_err(|e| io::Error::other(format!("sync: {e:?}")))?;
            let sync = start.elapsed();
            println!(
                "sync_us={} write_including_sync{}",
                sync.as_micros(),
                rate(elapsed + sync)
            );
        }
    }
    println!("verified_bytes={EXTENT}");
    Ok(())
}

pub fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(2);
    let dir = args
        .next()
        .ok_or_else(|| io::Error::other("usage: kura probe DIRECTORY [max-call-bytes]"))?;
    let cap = args
        .next()
        .unwrap_or_else(|| OsString::from("65536"))
        .to_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| io::Error::other("invalid max-call-bytes"))?;
    if args.next().is_some() {
        return Err(io::Error::other("unexpected argument"));
    }
    bench(Path::new(&dir), cap)
}
