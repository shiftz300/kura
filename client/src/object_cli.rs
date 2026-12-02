use kura_client::object::{ObjectClient, ObjectInfo, VerifiedObject};
use std::{env, io, net::ToSocketAddrs, path::PathBuf, process::ExitCode};

const USAGE: &str = "kura-object HOST:PORT stat KEY\nkura-object HOST:PORT get KEY NEW_FILE\nkura-object HOST:PORT put KEY INPUT\nKURA_OBJECT_KEY must contain the 64 hexadecimal digits issued by the node over USB.";
fn metadata(info: ObjectInfo) {
    print!(
        "generation={} bytes={} crc32={:08x}",
        info.generation, info.bytes, info.crc32
    );
}
fn verified(object: VerifiedObject) {
    metadata(object.info);
    print!(" sha256=");
    for b in object.sha256 {
        print!("{b:02x}");
    }
}
fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let address = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or_else(|| io::Error::other(USAGE))?;
    if address == "--help" || address == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    let op = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or_else(|| io::Error::other(USAGE))?;
    let key = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or_else(|| io::Error::other(USAGE))?;
    let file = match op.as_str() {
        "get" | "put" => Some(PathBuf::from(
            args.next().ok_or_else(|| io::Error::other(USAGE))?,
        )),
        "stat" => None,
        _ => return Err(io::Error::other(USAGE)),
    };
    if args.next().is_some() {
        return Err(io::Error::other(USAGE));
    }
    let hex = env::var("KURA_OBJECT_KEY")
        .ok()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("expected 64 hex digits in KURA_OBJECT_KEY"))?;
    let mut secret = [0; 32];
    for (i, b) in secret.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    let addr = address
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other("no address found"))?;
    let mut peer = ObjectClient::connect(addr, &secret)?;
    match (op.as_str(), file) {
        ("stat", _) => match peer.stat(&key)? {
            Some(info) => {
                print!("exists=true ");
                metadata(info)
            }
            None => print!("exists=false"),
        },
        ("get", Some(path)) => verified(peer.get(&key, &path)?),
        ("put", Some(path)) => verified(peer.put(&key, &path)?),
        _ => unreachable!(),
    };
    println!(" retries={}", peer.retries());
    Ok(())
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kura-object: {e}");
            ExitCode::FAILURE
        }
    }
}
