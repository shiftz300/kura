//! One executable for user commands, the mount, and local, SSH or TLS volumes.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod catalog;
#[cfg(unix)]
mod checksum;
mod cli;
#[cfg(unix)]
mod cow;
mod fetch;
#[cfg(unix)]
mod fsck;
#[cfg(unix)]
mod migration;
#[cfg(target_os = "linux")]
mod mount;
mod object;
#[cfg(unix)]
mod pool;
mod probe;
#[cfg(unix)]
mod session;
#[cfg(unix)]
mod tls;
#[cfg(unix)]
mod wire;
#[cfg(unix)]
mod worker;

use std::{env, io};

fn main() -> std::process::ExitCode {
    let mut args = env::args_os().skip(1);
    let cmd = args.next();
    let op = cmd.as_deref().and_then(|s| s.to_str()).unwrap_or("");
    let next = args.next();
    let topic = next.as_deref().and_then(|s| s.to_str());
    let result = match op {
        "" | "--help" | "-h" => cli::help(None),
        "help" => cli::help(topic),
        "--version" | "-V" => {
            println!("kura {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ if matches!(topic, Some("--help" | "-h")) => cli::help(Some(op)),
        #[cfg(unix)]
        "fsck" => match utf8_args(2).and_then(fsck::run) {
            Ok(clean) => return std::process::ExitCode::from(u8::from(!clean)),
            Err(e) => Err(e),
        },
        _ => dispatch(op),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kura {op} — {e}");
            std::process::ExitCode::from(if op == "fsck" { 2 } else { 1 })
        }
    }
}

#[cfg(unix)]
fn utf8_args(skip: usize) -> io::Result<Vec<String>> {
    env::args_os()
        .skip(skip)
        .map(|a| {
            a.into_string()
                .map_err(|_| io::Error::other("expected UTF-8"))
        })
        .collect()
}

fn dispatch(command: &str) -> io::Result<()> {
    match command {
        "fetch" => fetch::run(),
        "object" => object::run(),
        "probe" => probe::run(),
        #[cfg(unix)]
        _ => {
            let args = utf8_args(1)?;
            match args.as_slice() {
                [op, rest @ ..] if op == "create" => pool::create(rest),
                [op, dir] if op == "identity" => tls::identity(dir),
                [op, dir, addr, identity, peer] if op == "listen" => {
                    tls::listen(dir, addr, identity, peer)
                }
                [op, root] if op == "init" => worker::init(root).map(|id| println!("{id}")),
                [op, root, id] if op == "serve" || op == "serve-shared" => {
                    worker::serve(root, id, op == "serve-shared", None)
                }
                #[cfg(target_os = "linux")]
                [op, root, id, flag, dir] if op == "serve-shared" && flag == "--stage-dir" => {
                    worker::serve(root, id, true, Some(dir))
                }
                [op, p, rest @ ..] if op == "migrate" => {
                    migration::once(p, migration::Options::parse(rest)?)
                }
                #[cfg(target_os = "linux")]
                [op, p, rest @ ..] if op == "volume" => mount::volume(p, rest),
                #[cfg(target_os = "linux")]
                [op, p, dir, rest @ ..] if op == "mount" => {
                    mount::run(p, dir, migration::Options::parse(rest)?)
                }
                [op, p] if op == "protect" => catalog::protect(p, false),
                [op, p, flag] if op == "protect" && flag == "--degraded" => {
                    catalog::protect(p, true)
                }
                [op, p] if op == "cow" => session::cow(p),
                [op, p] if op == "wear" => session::wear(p),
                [op, p] if op == "audit" => catalog::audit(p),
                [op, p, sources @ ..] if op == "restore" => catalog::restore(p, sources),
                [op, p] if op == "list" => pool::list(p),
                [op, p] if op == "status" => pool::status(p),
                [op, rest @ ..] if op == "put" => {
                    let (kind, args) = match rest {
                        [flag, rest @ ..] if flag == "--blake3" => (checksum::Kind::Blake3, rest),
                        _ => (checksum::Kind::Sha256, rest),
                    };
                    let [pool, first, more @ ..] = args else {
                        return Err(cli::invalid(op));
                    };
                    let (rate, files) = if first == "--" {
                        ("90MB/s", more)
                    } else if !more.is_empty()
                        && (first.parse::<u64>().is_ok() || first.ends_with("MB/s"))
                    {
                        (first.as_str(), more)
                    } else {
                        ("90MB/s", &args[1..])
                    };
                    if files.is_empty() {
                        return Err(cli::invalid(op));
                    }
                    pool::put(pool, rate, files, kind)
                }
                [op, p, pairs @ ..] if op == "get" => pool::get(p, pairs),
                [op, p, source, name] if op == "clone" => pool::clone_file(p, source, name),
                [op, p, name] if op == "recover" => pool::recover(p, name),
                _ => Err(cli::invalid(command)),
            }
        }
        #[cfg(not(unix))]
        _ => Err(cli::invalid(command)),
    }
}
