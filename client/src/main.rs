use std::{env, io, net::ToSocketAddrs, path::PathBuf, time::Instant};

const USAGE: &str = "kura-fetch [--sha256 HEX] HOST:PORT NEW_FILE";

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let mut address = args.next();
    if address
        .as_deref()
        .is_some_and(|a| a == "--help" || a == "-h")
    {
        println!("{USAGE}");
        return Ok(());
    }
    let expected = if address.as_deref().is_some_and(|a| a == "--sha256") {
        let hex = args
            .next()
            .and_then(|s| s.into_string().ok())
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| io::Error::other("expected 64 hexadecimal SHA-256 digits"))?;
        let mut digest = [0; 32];
        for (i, byte) in digest.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
        }
        address = args.next();
        Some(digest)
    } else {
        None
    };
    let address = address
        .and_then(|s| s.into_string().ok())
        .ok_or_else(|| io::Error::other(USAGE))?;
    let dest = PathBuf::from(args.next().ok_or_else(|| io::Error::other(USAGE))?);
    if args.next().is_some() {
        return Err(io::Error::other(USAGE));
    }
    let peer = address
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other("no address found"))?;
    let start = Instant::now();
    let received = kura_client::download(peer, &dest, expected)?;
    print!(
        "bytes={} seconds={:.6} retries={} sha256=",
        received.bytes,
        start.elapsed().as_secs_f64(),
        received.retries
    );
    for b in received.sha256 {
        print!("{b:02x}");
    }
    println!();
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kura-fetch: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
