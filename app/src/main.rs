//! One executable for user commands, the mount, and local, SSH or TLS volumes.
#![forbid(unsafe_code)]

#[cfg(unix)]
mod catalog;
#[cfg(unix)]
mod checksum;
#[cfg(unix)]
mod cow;
mod fetch;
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

fn help() {
    println!(
        "kura {}\n  kura fetch [--sha256 HEX] HOST:PORT NEW_FILE\n  kura object HOST:PORT stat|get|put KEY [FILE]\n  kura probe DIRECTORY [max-call-bytes]",
        env!("CARGO_PKG_VERSION")
    );
    #[cfg(unix)]
    println!(
        "  kura init NEW_VOLUME\n  kura identity NEW_DIR\n  kura listen VOLUME IP:PORT IDENTITY CLIENT_CERT\n  kura status|list|audit|wear|cow POOL\n  kura protect POOL [--degraded]\n  kura restore NEW_POOL NODES_FILE\n  kura restore NEW_POOL --local VOLUME...\n  kura put [--blake3] POOL RATE FILE...  (e.g. 90MB/s)\n  kura get POOL NAME NEW_DEST [NAME NEW_DEST ...]\n  kura clone POOL SOURCE NEW_NAME\n  kura recover POOL NAME\n  kura migrate POOL [options]"
    );
    #[cfg(target_os = "linux")]
    println!("  kura mount POOL DIRECTORY [options] [--promote-mib=N] [--cow=auto]");
    #[cfg(unix)]
    println!("  --cold-secs=N --min-mib=N --interval-secs=N --ingress-mb=N (MB/s)");
}

fn main() -> io::Result<()> {
    match env::args_os().nth(1).as_deref().and_then(|s| s.to_str()) {
        None | Some("--help" | "-h") => {
            help();
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("kura {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("fetch") => fetch::run(),
        Some("object") => object::run(),
        Some("probe") => probe::run(),
        #[cfg(unix)]
        Some(_) => {
            let args: Vec<_> = env::args_os()
                .skip(1)
                .map(|a| {
                    a.into_string()
                        .map_err(|_| io::Error::other("expected UTF-8"))
                })
                .collect::<io::Result<_>>()?;
            match args.as_slice() {
                [op, dir] if op == "identity" => tls::identity(dir),
                [op, dir, addr, identity, peer] if op == "listen" => {
                    tls::listen(dir, addr, identity, peer)
                }
                [op, root] if op == "init" => worker::init(root),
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
                [op, flag, p, rate, files @ ..]
                    if op == "put" && flag == "--blake3" && !files.is_empty() =>
                {
                    pool::put(p, rate, files, checksum::Kind::Blake3)
                }
                [op, p, rate, files @ ..]
                    if op == "put" && p != "--blake3" && !files.is_empty() =>
                {
                    pool::put(p, rate, files, checksum::Kind::Sha256)
                }
                [op, p, pairs @ ..] if op == "get" => pool::get(p, pairs),
                [op, p, source, name] if op == "clone" => pool::clone_file(p, source, name),
                [op, p, name] if op == "recover" => pool::recover(p, name),
                _ => Err(io::Error::other(
                    "invalid command or arguments, see kura --help",
                )),
            }
        }
        #[cfg(not(unix))]
        _ => Err(io::Error::other("unsupported command, see kura --help")),
    }
}
