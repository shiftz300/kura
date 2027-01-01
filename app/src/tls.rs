//! Optional native LAN endpoint. An identity is local to one machine.
//! Exchange only cert.der using a trusted path; both peers pin the other.
use crate::{wire::*, worker};
use rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
    server::WebPkiClientVerifier,
};
use std::{
    fs::{self, File},
    io::{self, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::Duration,
};

const NAME: &str = "kura.local";
const MAX_SESSIONS: usize = 8;
const HANDSHAKE: Duration = Duration::from_secs(8);

// Use the same conventional TLS 1.3 provider as rcgen on the two
// statically linked musl targets. It does not offer post-quantum groups.
#[expect(
    deprecated,
    reason = "ring remains the small cross-platform provider in rustls 0.23"
)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

type Cert = CertificateDer<'static>;

pub fn identity(dir: &str) -> io::Result<()> {
    let id =
        rcgen::generate_simple_self_signed(vec![NAME.to_string()]).map_err(io::Error::other)?;
    let path = Path::new(dir);
    fs::DirBuilder::new().mode(0o700).create(path)?;
    for (name, data) in [
        ("key.der", id.signing_key.serialize_der()),
        ("cert.der", id.cert.der().to_vec()),
    ] {
        let mut f = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join(name))?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    File::open(path)?.sync_all()?;
    println!("Public certificate: {}", path.join("cert.der").display());
    Ok(())
}

fn certificate(path: &Path) -> io::Result<Cert> {
    Ok(CertificateDer::from(fs::read(path)?))
}

fn credentials(dir: &Path) -> io::Result<(Vec<Cert>, PrivateKeyDer<'static>)> {
    let key = dir.join("key.der");
    let meta = fs::symlink_metadata(&key)?;
    check(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "private key must be an owner-only regular file",
    )?;
    Ok((
        vec![certificate(&dir.join("cert.der"))?],
        PrivatePkcs8KeyDer::from(fs::read(key)?).into(),
    ))
}

fn trust(cert: &Cert) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).map_err(io::Error::other)?;
    Ok(roots)
}

fn configure(socket: &TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(HANDSHAKE))?;
    socket.set_write_timeout(Some(Duration::from_secs(120)))?;
    rustix::net::sockopt::set_socket_keepalive(socket, true)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::net::sockopt::*;
        set_tcp_keepidle(socket, Duration::from_secs(30))?;
        set_tcp_keepintvl(socket, Duration::from_secs(10))?;
        set_tcp_keepcnt(socket, 3)?;
    }
    Ok(())
}

pub fn connect(
    addr: SocketAddr,
    identity: &Path,
    peer: &Path,
    id: u64,
    op: &str,
    timeout: Option<Duration>,
) -> io::Result<Channel> {
    let (chain, key) = credentials(identity)?;
    let peer = certificate(peer)?;
    let cfg = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_root_certificates(trust(&peer)?)
        .with_client_auth_cert(chain, key)
        .map_err(io::Error::other)?;
    let mut socket = TcpStream::connect_timeout(&addr, timeout.unwrap_or(HANDSHAKE))?;
    configure(&socket)?;
    if timeout.is_some() {
        socket.set_read_timeout(timeout)?;
        socket.set_write_timeout(timeout)?;
    }
    let mut conn = ClientConnection::new(Arc::new(cfg), ServerName::try_from(NAME).unwrap())
        .map_err(io::Error::other)?;
    conn.complete_io(&mut socket)?;
    check(
        conn.peer_certificates().and_then(|c| c.first()) == Some(&peer),
        "unexpected server certificate",
    )?;
    socket.set_read_timeout(Some(timeout.unwrap_or(Duration::from_secs(120))))?;
    let mut stream = channel(StreamOwned::new(conn, socket));
    send(stream.get_mut(), &format!("{op} {id}"))?;
    Ok(stream)
}

fn accept(
    mut socket: TcpStream,
    config: Arc<ServerConfig>,
    peer: &Cert,
    id: &str,
) -> io::Result<()> {
    configure(&socket)?;
    let mut conn = ServerConnection::new(config).map_err(io::Error::other)?;
    conn.complete_io(&mut socket)?;
    check(
        conn.peer_certificates().and_then(|c| c.first()) == Some(peer),
        "unexpected client certificate",
    )?;
    // Idle mounts keep their streams. Only authenticated connections get here.
    socket.set_read_timeout(None)?;
    let mut stream = channel(StreamOwned::new(conn, socket));
    let header = line(&mut stream)?;
    let (op, requested) = header
        .split_once(' ')
        .ok_or_else(|| io::Error::other("missing volume ID"))?;
    check(
        requested == id && matches!(op, "serve" | "serve-shared"),
        "invalid volume or operation",
    )?;
    worker::handle(id, op == "serve-shared", stream, None)
}

pub fn listen(root: &str, bind: &str, identity: &str, allowed: &str) -> io::Result<()> {
    let addr: SocketAddr = bind.parse().map_err(io::Error::other)?;
    check(
        !addr.ip().is_unspecified(),
        "choose one local interface address",
    )?;
    let root = fs::canonicalize(root)?;
    let identity = fs::canonicalize(identity)?;
    check(
        !identity.starts_with(&root),
        "identity must be outside the volume",
    )?;
    let (chain, key) = credentials(&identity)?;
    let peer = certificate(Path::new(allowed))?;
    let provider = provider();
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(trust(&peer)?), provider.clone())
            .build()
            .map_err(io::Error::other)?;
    let cfg = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)
            .map_err(io::Error::other)?,
    );
    // Set cwd exactly once, before threads start. The protocol never takes a volume path.
    std::env::set_current_dir(root)?;
    let id = fs::read_to_string(".kura-id")?
        .trim()
        .parse::<u64>()
        .map_err(io::Error::other)?
        .to_string();
    let listener = TcpListener::bind(addr)?;
    println!("LISTEN {} {id}", listener.local_addr()?);
    io::stdout().flush()?;
    let slots = Arc::new(());
    for client in listener.incoming() {
        let socket = client?;
        if Arc::strong_count(&slots) > MAX_SESSIONS {
            continue;
        }
        let guard = slots.clone();
        let (cfg, peer, id) = (cfg.clone(), peer.clone(), id.clone());
        std::thread::Builder::new()
            .name("kura-volume".into())
            .spawn(move || {
                let _guard = guard;
                if let Err(e) = accept(socket, cfg, &peer, &id)
                    && e.kind() != io::ErrorKind::UnexpectedEof
                {
                    eprintln!("volume session: {e}");
                }
            })?;
    }
    Ok(())
}
