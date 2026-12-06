//! The only place a listener is bound: TCP, TLS, Unix socket and named pipe.
//!
//! Every server in the workspace (the axum API, the credential broker, local IPC) gets its listener here and serves
//! on it with [`Listener::serve`] or takes the bound socket apart with [`Listener::into_bound`].
//!
//! * [`tcp`]: plain HTTP. Loopback only unless the policy allows a wider bind; anything wider should be TLS or sit
//!   behind a reverse proxy.
//! * [`tls`]: rustls with the ring provider, TLS 1.2 or newer, HTTP/1.1.
//! * [`unix`]: a socket file with mode 0600 (or narrower) in a directory that only its owner can enter. A stale
//!   socket left by a crashed process is replaced; a live one is never taken over.
//! * [`pipe`]: a Windows named pipe that refuses remote clients and refuses to be a second instance of a name that
//!   someone else created first. Its explicit access list needs a security descriptor that only `kordlet-proc` can
//!   build (this crate contains no `unsafe`), so until that helper exists [`pipe`] fails closed instead of creating a
//!   pipe with the creator's default access list.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::client::{NetError, install_crypto_provider};
use crate::policy::NetPolicy;

/// How long a TLS server waits for open connections when it is told to stop.
const TLS_DRAIN: Duration = Duration::from_secs(10);

/// What kind of listener it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerKind {
    Tcp,
    Tls,
    Unix,
    Pipe,
}

/// A bound listener that a server serves on.
pub struct Listener {
    inner: Bound,
}

/// The parts of a bound listener, for a server that accepts by itself (local IPC, the broker).
pub enum Bound {
    /// A non-blocking TCP listener.
    Tcp(std::net::TcpListener),
    /// A non-blocking TCP listener and the TLS settings to accept with.
    Tls(std::net::TcpListener, Arc<rustls::ServerConfig>),
    /// A non-blocking Unix listener and the guard that removes its socket file when dropped.
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener, SocketFile),
    /// A named pipe.
    #[cfg(windows)]
    Pipe(PipeListener),
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener")
            .field("kind", &self.kind())
            .field("addr", &self.local_addr())
            .finish()
    }
}

impl Listener {
    pub fn kind(&self) -> ListenerKind {
        match &self.inner {
            Bound::Tcp(_) => ListenerKind::Tcp,
            Bound::Tls(..) => ListenerKind::Tls,
            #[cfg(unix)]
            Bound::Unix(..) => ListenerKind::Unix,
            #[cfg(windows)]
            Bound::Pipe(_) => ListenerKind::Pipe,
        }
    }

    /// The bound address of a TCP or TLS listener.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        match &self.inner {
            Bound::Tcp(l) | Bound::Tls(l, _) => l.local_addr().ok(),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// The socket file of a Unix listener.
    pub fn path(&self) -> Option<&Path> {
        match &self.inner {
            #[cfg(unix)]
            Bound::Unix(_, file) => Some(file.path()),
            _ => None,
        }
    }

    /// The bound socket, for a server that accepts by itself.
    pub fn into_bound(self) -> Bound {
        self.inner
    }

    /// Serves an axum application until the process ends.
    pub async fn serve(self, app: axum::Router) -> io::Result<()> {
        self.serve_with_shutdown(app, std::future::pending()).await
    }

    /// Serves an axum application until `shutdown` completes, then lets open requests finish. TCP and TLS handlers
    /// can extract the peer address with `axum::extract::ConnectInfo<SocketAddr>`.
    pub async fn serve_with_shutdown<F>(self, app: axum::Router, shutdown: F) -> io::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        match self.inner {
            Bound::Tcp(l) => {
                let l = tokio::net::TcpListener::from_std(l)?;
                axum::serve(l, app.into_make_service_with_connect_info::<SocketAddr>())
                    .with_graceful_shutdown(shutdown)
                    .await
            }
            Bound::Tls(l, cfg) => {
                let handle = axum_server::Handle::new();
                let stopper = handle.clone();
                tokio::spawn(async move {
                    shutdown.await;
                    stopper.graceful_shutdown(Some(TLS_DRAIN));
                });
                axum_server::from_tcp_rustls(l, axum_server::tls_rustls::RustlsConfig::from_config(cfg))?
                    .handle(handle)
                    .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                    .await
            }
            #[cfg(unix)]
            Bound::Unix(l, file) => {
                let l = tokio::net::UnixListener::from_std(l)?;
                let served = axum::serve(l, app).with_graceful_shutdown(shutdown).await;
                drop(file);
                served
            }
            #[cfg(windows)]
            Bound::Pipe(p) => axum::serve(p, app).with_graceful_shutdown(shutdown).await,
        }
    }
}

fn refused(error: NetError) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, error.to_string())
}

/// Binds a TCP listener under the policy: a loopback address, or any address when the policy allows it.
pub fn tcp(addr: SocketAddr, policy: NetPolicy) -> io::Result<Listener> {
    policy.check_listen(&addr).map_err(refused)?;
    let l = std::net::TcpListener::bind(addr)?;
    l.set_nonblocking(true)?;
    Ok(Listener { inner: Bound::Tcp(l) })
}

/// A UDP responder that echoes every datagram back to its sender until it is dropped: the egress canary's stand-in
/// for a remote host a datagram should never reach ([`udp_echo`]).
pub struct UdpEcho {
    addr: SocketAddr,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl UdpEcho {
    /// The address it answers on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for UdpEcho {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Binds a UDP echo responder at `addr` (loopback only unless the policy allows a wider bind; port 0 picks one).
pub fn udp_echo(addr: SocketAddr, policy: NetPolicy) -> io::Result<UdpEcho> {
    policy.check_listen(&addr).map_err(refused)?;
    let socket = std::net::UdpSocket::bind(addr)?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let addr = socket.local_addr()?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    let thread = std::thread::Builder::new()
        .name("kordlet-udp-echo".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            while !stopping.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ok((n, from)) = socket.recv_from(&mut buf) {
                    let _ = socket.send_to(&buf[..n], from);
                }
            }
        })?;
    Ok(UdpEcho {
        addr,
        stop,
        thread: Some(thread),
    })
}

/// The loopback listener a confined session's own network namespace gets for one of its ports
/// (`kordlet_proc::sandbox::linux::NetnsHooks::listen`): bound on `127.0.0.1:<port>` by the sandbox helper's child,
/// inside the new namespace, before it restricts itself, and handed to the forwarder ([`forward_loopback`]).
#[cfg(unix)]
pub fn session_loopback(port: u16) -> io::Result<std::os::fd::OwnedFd> {
    match tcp(SocketAddr::from(([127, 0, 0, 1], port)), NetPolicy::new())?.into_bound() {
        Bound::Tcp(l) => Ok(std::os::fd::OwnedFd::from(l)),
        _ => Err(io::Error::other("not a TCP listener")),
    }
}

/// The most connections [`forward_loopback`] relays at once; more wait in the listen queue.
pub const FORWARD_MAX_CONNECTIONS: usize = 128;

/// How long [`forward_loopback`] waits for the worker's side of a connection.
#[cfg(unix)]
const FORWARD_CONNECT_WAIT: Duration = Duration::from_secs(10);

/// How long [`forward_loopback`] waits for more from the session once the worker's side of a connection closed.
#[cfg(unix)]
const FORWARD_IDLE_AFTER_CLOSE: Duration = Duration::from_secs(60);

/// Serves loopback listeners bound in a confined session's own network namespace ([`session_loopback`]) from this
/// process, which stays in the worker's namespace: every connection accepted on one is relayed, both ways, to its
/// paired port on this namespace's loopback (`127.0.0.1`), the egress proxy the session's environment names. A
/// connection the worker's side refuses is closed. Bytes are relayed as they come; nothing is read into or kept. Runs
/// until a listener fails, and returns that error.
#[cfg(unix)]
pub fn forward_loopback(
    _grant: &crate::grant::LiveGrant,
    listeners: Vec<(std::os::fd::OwnedFd, u16)>,
) -> io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let active = Arc::new(AtomicUsize::new(0));
    let (failed, failure) = std::sync::mpsc::channel::<io::Error>();
    for (fd, port) in listeners {
        let listener = std::net::TcpListener::from(fd);
        listener.set_nonblocking(false)?;
        let target = SocketAddr::from(([127, 0, 0, 1], port));
        let (active, failed) = (active.clone(), failed.clone());
        std::thread::Builder::new()
            .name("kordlet-forward".into())
            .spawn(move || {
                loop {
                    while active.load(Ordering::SeqCst) >= FORWARD_MAX_CONNECTIONS {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let inside = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e)
                            if e.kind() == io::ErrorKind::Interrupted
                                || e.kind() == io::ErrorKind::ConnectionAborted =>
                        {
                            continue;
                        }
                        Err(e) => {
                            let _ = failed.send(e);
                            return;
                        }
                    };
                    active.fetch_add(1, Ordering::SeqCst);
                    let done = active.clone();
                    let spawned = std::thread::Builder::new()
                        .name("kordlet-forward-conn".into())
                        .spawn(move || {
                            relay_one(inside, target);
                            done.fetch_sub(1, Ordering::SeqCst);
                        });
                    if spawned.is_err() {
                        // The connection was moved into the closure that did not start; it is closed with it.
                        active.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            })?;
    }
    drop(failed);
    match failure.recv() {
        Ok(error) => Err(error),
        Err(_) => Err(io::Error::other("no listener to forward")),
    }
}

/// Relays one connection both ways until each side has closed its half; closes `inside` when the target refuses.
#[cfg(unix)]
fn relay_one(inside: std::net::TcpStream, target: SocketAddr) {
    use std::net::Shutdown;
    let Ok(outside) = std::net::TcpStream::connect_timeout(&target, FORWARD_CONNECT_WAIT) else {
        return;
    };
    let _ = inside.set_nodelay(true);
    let _ = outside.set_nodelay(true);
    let (Ok(mut inside_read), Ok(mut outside_write)) = (inside.try_clone(), outside.try_clone()) else {
        return;
    };
    let upstream = std::thread::Builder::new()
        .name("kordlet-forward-up".into())
        .spawn(move || {
            let _ = io::copy(&mut inside_read, &mut outside_write);
            let _ = outside_write.shutdown(Shutdown::Write);
        });
    let (mut outside_read, mut inside_write) = (outside, inside);
    let _ = io::copy(&mut outside_read, &mut inside_write);
    let _ = inside_write.shutdown(Shutdown::Write);
    // The worker's side is done: what the session still sends goes on, but a side left open and idle no longer holds
    // the relay (the timeout is the socket's, so it reaches the other thread's read too).
    let _ = inside_write.set_read_timeout(Some(FORWARD_IDLE_AFTER_CLOSE));
    match upstream {
        Ok(up) => {
            let _ = up.join();
        }
        Err(_) => {
            let _ = inside_write.shutdown(Shutdown::Both);
        }
    }
}

/// TLS settings of a listener: a certificate chain and its private key, both PEM.
#[derive(Clone)]
pub struct TlsConfig {
    cert_chain_pem: Vec<u8>,
    key_pem: Vec<u8>,
}

impl std::fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsConfig")
            .field("cert_chain_pem", &self.cert_chain_pem.len())
            .field("key_pem", &"<private>")
            .finish()
    }
}

impl TlsConfig {
    pub fn from_pem(cert_chain_pem: Vec<u8>, key_pem: Vec<u8>) -> Self {
        TlsConfig {
            cert_chain_pem,
            key_pem,
        }
    }

    pub fn from_files(cert_chain: &Path, key: &Path) -> io::Result<Self> {
        Ok(Self::from_pem(std::fs::read(cert_chain)?, std::fs::read(key)?))
    }

    /// The rustls server settings: ring provider, TLS 1.3 and 1.2 only, no client certificates, HTTP/1.1.
    pub fn server_config(&self) -> io::Result<Arc<rustls::ServerConfig>> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};

        install_crypto_provider();
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("the TLS {what} is not valid"));
        let certs = CertificateDer::pem_slice_iter(&self.cert_chain_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid("certificate chain"))?;
        if certs.is_empty() {
            return Err(invalid("certificate chain"));
        }
        let key = PrivateKeyDer::from_pem_slice(&self.key_pem).map_err(|_| invalid("private key"))?;
        let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|_| invalid("protocol selection"))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|_| invalid("certificate and key pair"))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }
}

/// Binds a TLS listener (TLS 1.2 or newer).
pub fn tls(addr: SocketAddr, cfg: TlsConfig) -> io::Result<Listener> {
    let server = cfg.server_config()?;
    let l = std::net::TcpListener::bind(addr)?;
    l.set_nonblocking(true)?;
    Ok(Listener {
        inner: Bound::Tls(l, server),
    })
}

/// Removes a Unix socket file when dropped, if it is still a socket.
#[cfg(unix)]
#[derive(Debug)]
pub struct SocketFile {
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl SocketFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for SocketFile {
    fn drop(&mut self) {
        use std::os::unix::fs::FileTypeExt;
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Binds a Unix socket with the given mode (0600 or narrower) in a directory that only its owner can use. A missing
/// directory is created with mode 0700; an existing one must already be private, owned by this user and not a
/// symbolic link. (Ancestors are not checked here; the symlink-ancestor check belongs to `kordlet-proc`'s `fs`.)
#[cfg(unix)]
pub fn unix(path: &Path, mode: u32) -> io::Result<Listener> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};

    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg.to_string());
    if mode & !0o600 != 0 {
        return Err(invalid("a Unix socket may be readable and writable by its owner only"));
    }
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => return Err(invalid("a Unix socket needs a private directory")),
    };
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let dir_meta = std::fs::symlink_metadata(&dir)?;
    if dir_meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the directory of a Unix socket must not be a symbolic link",
        ));
    }
    if !dir_meta.is_dir() || dir_meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the directory of a Unix socket must have mode 0700",
        ));
    }
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another server owns this socket",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => std::fs::remove_file(path)?,
            Err(e) => return Err(e),
        },
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the socket path holds something that is not a socket",
            ));
        }
    }
    let l = UnixListener::bind(path)?;
    let file = SocketFile {
        path: path.to_path_buf(),
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    // The socket file is ours, so its owner is this process's user: the directory must belong to the same user.
    if std::fs::symlink_metadata(path)?.uid() != dir_meta.uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the directory of a Unix socket must belong to this user",
        ));
    }
    l.set_nonblocking(true)?;
    Ok(Listener {
        inner: Bound::Unix(l, file),
    })
}

/// Unix sockets are not used on this operating system; local IPC uses named pipes.
#[cfg(not(unix))]
pub fn unix(path: &Path, mode: u32) -> io::Result<Listener> {
    let _ = (path, mode);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        NetError::Unsupported.to_string(),
    ))
}

/// A named pipe server that hands out one connected instance per accept.
#[cfg(windows)]
pub struct PipeListener {
    name: String,
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
impl PipeListener {
    fn instance(name: &str, first: bool) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(name)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Waits for a client and returns its connected instance; a fresh instance takes its place first, so no client
    /// ever finds the name missing.
    pub async fn accept(&mut self) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        let fresh = Self::instance(&self.name, false)?;
        match self.next.connect().await {
            Ok(()) => Ok(std::mem::replace(&mut self.next, fresh)),
            Err(e) => {
                self.next = fresh;
                Err(e)
            }
        }
    }
}

#[cfg(windows)]
impl axum::serve::Listener for PipeListener {
    type Io = tokio::net::windows::named_pipe::NamedPipeServer;
    type Addr = ();

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match PipeListener::accept(self).await {
                Ok(io) => return (io, ()),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(())
    }
}

/// Checks a pipe name and its access list.
#[cfg(windows)]
fn check_pipe_args(name: &str, dacl: &str) -> io::Result<()> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg.to_string());
    if !name.starts_with(r"\\.\pipe\") || name.len() <= r"\\.\pipe\".len() || name.len() > 256 {
        return Err(invalid(r"a pipe name must be \\.\pipe\<name>"));
    }
    if !dacl.starts_with("D:") {
        return Err(invalid("a pipe access list must be an SDDL DACL"));
    }
    Ok(())
}

/// Creates a named pipe (`\\.\pipe\<name>`) with the access list `dacl` (SDDL, `D:...`) that refuses remote clients
/// and fails if the name exists already, so another process cannot squat it. Must be called inside a tokio runtime.
///
/// Applying `dacl` needs a security descriptor built from SDDL by `kordlet-proc` (this crate contains no `unsafe`).
/// Until that helper exists this function fails closed with [`io::ErrorKind::Unsupported`] after checking its
/// arguments: the default access list of a named pipe lets Everyone and the anonymous account read, which is weaker
/// than any access list a caller would ask for.
#[cfg(windows)]
pub fn pipe(name: &str, dacl: &str) -> io::Result<Listener> {
    check_pipe_args(name, dacl)?;
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a named pipe with an explicit access list needs the security-descriptor helper of kordlet-proc",
    ))
}

/// Creates a named pipe with the default access list of the creator's token. Only for this crate's tests, which
/// exercise the accept loop and the squat protection until [`pipe`] can apply an explicit access list.
#[cfg(all(windows, test))]
fn pipe_with_default_dacl(name: &str) -> io::Result<Listener> {
    check_pipe_args(name, "D:")?;
    if tokio::runtime::Handle::try_current().is_err() {
        return Err(io::Error::other("a named pipe must be created inside a tokio runtime"));
    }
    let next = PipeListener::instance(name, true)?;
    Ok(Listener {
        inner: Bound::Pipe(PipeListener {
            name: name.to_string(),
            next,
        }),
    })
}

/// Named pipes exist only on Windows.
#[cfg(not(windows))]
pub fn pipe(name: &str, dacl: &str) -> io::Result<Listener> {
    let _ = (name, dacl);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        NetError::Unsupported.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Client, Request};
    use crate::grant::test_grant;

    /// A loopback listener standing in for one bound in a session's namespace, and its port.
    #[cfg(unix)]
    fn namespace_stand_in() -> (std::os::fd::OwnedFd, u16) {
        let fd = session_loopback(0).unwrap();
        let listener = std::net::TcpListener::from(fd);
        let port = listener.local_addr().unwrap().port();
        (std::os::fd::OwnedFd::from(listener), port)
    }

    // SANDBOX-NETNS-01: the forwarder relays a connection made to a session's namespace listener to its paired port on
    // the worker's loopback, both ways and with each side's close passed on, for several connections.
    #[cfg(unix)]
    #[test]
    fn the_forwarder_relays_each_connection_to_its_port_on_the_workers_loopback() {
        use std::io::{Read as _, Write as _};
        let upstream = match tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new())
            .unwrap()
            .into_bound()
        {
            Bound::Tcp(l) => l,
            _ => unreachable!(),
        };
        upstream.set_nonblocking(false).unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in upstream.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut got = Vec::new();
                let _ = stream.read_to_end(&mut got);
                got.splice(0..0, b"proxy:".iter().copied());
                let _ = stream.write_all(&got);
            }
        });
        let (fd, port) = namespace_stand_in();
        std::thread::spawn(move || forward_loopback(&test_grant(), vec![(fd, upstream_port)]));
        for word in ["first", "second"] {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            client.write_all(word.as_bytes()).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let mut back = String::new();
            client.read_to_string(&mut back).unwrap();
            assert_eq!(back, format!("proxy:{word}"));
        }
    }

    // SANDBOX-NETNS-01: when nothing answers on the worker's side the forwarder closes the session's connection at
    // once, as a refused connection would end, and goes on serving.
    #[cfg(unix)]
    #[test]
    fn the_forwarder_closes_a_connection_the_workers_side_refuses() {
        use std::io::Read as _;
        let closed_port = {
            let l = tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            l.local_addr().unwrap().port()
        };
        let (fd, port) = namespace_stand_in();
        std::thread::spawn(move || forward_loopback(&test_grant(), vec![(fd, closed_port)]));
        for _ in 0..2 {
            let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut buf = [0u8; 8];
            match client.read(&mut buf) {
                Ok(n) => assert_eq!(n, 0, "closed"),
                Err(e) => assert!(
                    !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut),
                    "still open: {e}"
                ),
            }
        }
    }

    // SANDBOX-REVIEW-02: the egress canary's probes. A datagram to the echo responder comes back, one to a port nobody
    // answers on does not; a TCP connection to a bound listener is accepted, one to a closed port is not. The echo
    // stops when dropped.
    #[test]
    fn the_canarys_datagram_and_stream_probes_answer_only_where_something_listens() {
        let g = test_grant();
        let echo = udp_echo(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
        let wait = Duration::from_secs(2);
        // The echo answers from its own thread, which a busy machine can leave unscheduled past one 2 s wait (a
        // card's Test beside a build, 2026-12-06), so an open port gets five tries; a closed one never answers.
        assert!(
            (0..5).any(|_| crate::client::udp_round_trip(&g, echo.addr(), wait)),
            "a datagram to the echo comes back"
        );
        let gone = echo.addr();
        drop(echo);
        // A loopback port just freed can be taken at once by another test's socket (and a TCP connect can pick it as
        // its own source port and meet itself): one closed port that answers is that race, a probe that answers on
        // each of three is the bug.
        let freed = |open: SocketAddr, again: &dyn Fn() -> SocketAddr| [open, again(), again()];
        let udp_freed = || {
            let e = udp_echo(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            e.addr()
        };
        assert!(
            freed(gone, &udp_freed)
                .into_iter()
                .any(|a| !crate::client::udp_round_trip(&g, a, Duration::from_millis(300))),
            "a datagram probe reports closed where nothing answers"
        );
        assert!(
            udp_echo(SocketAddr::from(([0, 0, 0, 0], 0)), NetPolicy::new()).is_err(),
            "loopback only unless the policy allows more"
        );
        let listener = tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
        let open = listener.local_addr().unwrap();
        assert!(crate::client::tcp_reaches(&g, open, wait));
        drop(listener);
        let tcp_freed = || {
            let l = tcp(SocketAddr::from(([127, 0, 0, 1], 0)), NetPolicy::new()).unwrap();
            l.local_addr().unwrap()
        };
        assert!(
            freed(open, &tcp_freed)
                .into_iter()
                .any(|a| !crate::client::tcp_reaches(&g, a, wait)),
            "a stream probe reports closed where nothing listens"
        );
    }
    use axum::Router;
    use axum::extract::ConnectInfo;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::routing::get;
    use bytes::Bytes;
    use futures_util::StreamExt as _;
    use tokio::sync::oneshot;

    fn app() -> Router {
        Router::new()
            .route(
                "/json",
                get(|| async { ([(header::CONTENT_TYPE, "application/json")], r#"{"ok":true}"#) }),
            )
            .route(
                "/jsonp",
                get(|| async { ([(header::CONTENT_TYPE, "application/jsonp")], "{}") }),
            )
            .route(
                "/redirect",
                get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/json")], "") }),
            )
            .route("/big", get(|| async { "x".repeat(4096) }))
            .route(
                "/stream",
                get(|| async {
                    let chunks = vec![
                        Ok::<_, io::Error>(Bytes::from(vec![b'y'; 2048])),
                        Ok(Bytes::from(vec![b'z'; 2048])),
                    ];
                    axum::body::Body::from_stream(futures_util::stream::iter(chunks))
                }),
            )
            .route("/teapot", get(|| async { StatusCode::IM_A_TEAPOT }))
            .route("/big404", get(|| async { (StatusCode::NOT_FOUND, "x".repeat(4096)) }))
            .route(
                "/ticks",
                get(|| async {
                    // A keep-alive comment first, so the headers leave at once, then five ticks a second apart.
                    let hello =
                        futures_util::stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b": hi\n\n")) });
                    let ticks = futures_util::stream::unfold(0u32, |n| async move {
                        if n == 5 {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        Some((
                            Ok::<_, io::Error>(Bytes::from(format!("id: {n}\ndata: tick {n}\n\n"))),
                            n + 1,
                        ))
                    });
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from_stream(hello.chain(ticks)),
                    )
                }),
            )
            .route(
                "/events",
                get(|headers: HeaderMap| async move {
                    let from = headers
                        .get("last-event-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("none")
                        .to_string();
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!(": hello\nid: 1\ndata: from {from}\n\nid: 2\nevent: tick\ndata: two\n\n"),
                    )
                }),
            )
            .route(
                "/canary/redirect",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(
                            header::LOCATION,
                            "https://user:CANARY-7f3a@evil.example.com/CANARY-7f3a",
                        )],
                        CANARY_BODY,
                    )
                }),
            )
            .route(
                "/canary/status",
                get(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        [("x-canary", "CANARY-7f3a")],
                        CANARY_BODY,
                    )
                }),
            )
            .route(
                "/canary/text",
                get(|| async { ([(header::CONTENT_TYPE, "text/plain; charset=CANARY-7f3a")], CANARY_BODY) }),
            )
            .route(
                "/canary/json",
                get(|| async { ([(header::CONTENT_TYPE, "application/json")], CANARY_BODY) }),
            )
            .route(
                "/canary/big",
                get(|| async { ([("x-canary", "CANARY-7f3a")], CANARY_BODY.repeat(64)) }),
            )
            .route(
                "/peer",
                get(|ConnectInfo(addr): ConnectInfo<SocketAddr>| async move { addr.ip().to_string() }),
            )
    }

    /// A marker planted in response bodies, headers and `Location`; no error may repeat it.
    const CANARY: &str = "CANARY-7f3a";
    const CANARY_BODY: &str = "{not json: CANARY-7f3a, token=CANARY-7f3a}";

    async fn serve(l: Listener) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(l.serve_with_shutdown(app(), async {
            let _ = rx.await;
        }));
        tx
    }

    async fn local_server() -> (String, oneshot::Sender<()>) {
        let l = tcp("127.0.0.1:0".parse().expect("addr"), NetPolicy::new()).expect("bind");
        let addr = l.local_addr().expect("addr");
        let stop = serve(l).await;
        // A host network filter (LuLu, Little Snitch) may hold the first connection of a freshly built test binary
        // for seconds while it decides; one connection before the test keeps that out of every timeout measured.
        let _ = tokio::net::TcpStream::connect(addr).await;
        (format!("http://{addr}"), stop)
    }

    #[tokio::test]
    async fn a_plain_listener_serves_json_and_knows_the_peer() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let g = test_grant();
        let req = Request::get(&format!("{base}/json"))
            .expect("url")
            .expect("application/json");
        let resp = client.send(&g, req).await.expect("send");
        assert!(resp.is_success());
        assert_eq!(resp.json::<serde_json::Value>().expect("json")["ok"], true);
        let peer = client
            .send(&g, Request::get(&format!("{base}/peer")).expect("url"))
            .await
            .expect("send");
        assert_eq!(&peer.body[..], b"127.0.0.1");
    }

    #[tokio::test]
    async fn redirects_are_refused() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let result = client
            .send(&test_grant(), Request::get(&format!("{base}/redirect")).expect("url"))
            .await;
        assert!(matches!(result, Err(NetError::Redirect { status: 302 })), "{result:?}");
    }

    #[tokio::test]
    async fn content_types_must_match_exactly() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let req = Request::get(&format!("{base}/jsonp"))
            .expect("url")
            .expect("application/json");
        let result = client.send(&test_grant(), req).await;
        assert!(matches!(result, Err(NetError::ContentType { .. })), "{result:?}");
    }

    #[tokio::test]
    async fn an_oversize_body_is_refused_or_cut_and_reported() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let g = test_grant();
        for path in ["big", "stream"] {
            let url = format!("{base}/{path}");
            let refused = client.send(&g, Request::get(&url).expect("url").max_body(1024)).await;
            assert!(
                matches!(refused, Err(NetError::BodyTooLarge { limit: 1024 })),
                "{path}: {refused:?}"
            );
            let cut = client
                .send(&g, Request::get(&url).expect("url").max_body(1024).allow_truncated())
                .await
                .expect("send");
            assert!(cut.truncated, "{path}");
            assert_eq!(cut.body.len(), 1024, "{path}");
            let whole = client.send(&g, Request::get(&url).expect("url")).await.expect("send");
            assert!(!whole.truncated);
            assert_eq!(whole.body.len(), 4096);
        }
    }

    #[tokio::test]
    async fn errors_from_a_response_never_repeat_what_the_server_sent() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let g = test_grant();
        let get = |path: &str| Request::get(&format!("{base}{path}?q={CANARY}")).expect("url");
        let mut errors = Vec::new();
        errors.push(client.send(&g, get("/canary/redirect")).await.expect_err("redirect"));
        errors.push(
            client
                .send(&g, get("/canary/status"))
                .await
                .expect("send")
                .error_for_status()
                .expect_err("status"),
        );
        errors.push(
            client
                .send(&g, get("/canary/big").max_body(64))
                .await
                .expect_err("oversize"),
        );
        errors.push(
            client
                .send(&g, get("/canary/text").expect("application/json"))
                .await
                .expect_err("content type"),
        );
        errors.push(
            client
                .send(&g, get("/canary/json").expect("application/json"))
                .await
                .expect("send")
                .json::<serde_json::Value>()
                .expect_err("decode"),
        );
        let mut parser_error = crate::sse::SseParser::new(16, 64);
        let (_, error) = parser_error.feed_partial(format!("data: {CANARY}{CANARY}\n").as_bytes());
        errors.push(NetError::Sse(error.expect("too long")));
        assert_eq!(errors.len(), 6);
        assert!(matches!(errors[0], NetError::Redirect { status: 302 }));
        assert!(matches!(errors[1], NetError::Status { status: 500 }));
        assert!(matches!(errors[2], NetError::BodyTooLarge { limit: 64 }));
        assert!(matches!(errors[3], NetError::ContentType { .. }));
        assert!(matches!(errors[4], NetError::Decode));
        for error in &errors {
            let text = format!("{error} {error:?}");
            assert!(!text.contains(CANARY), "{text}");
            assert!(!text.contains("evil.example.com"), "{text}");
            assert!(!text.contains("127.0.0.1"), "{text}");
        }
    }

    /// Run only as a child of `the_environment_never_selects_a_proxy`, with proxy variables set in its environment.
    #[tokio::test]
    #[ignore = "a child of the_environment_never_selects_a_proxy"]
    async fn proxy_environment_child() {
        let Ok(target) = std::env::var("KORDLET_NET_TEST_TARGET") else {
            return;
        };
        let resp = Client::new(NetPolicy::new())
            .send(
                &test_grant(),
                Request::get(&target).expect("url").timeout(Duration::from_secs(10)),
            )
            .await
            .expect("a direct request");
        assert_eq!(
            &resp.body[..],
            br#"{"ok":true}"#,
            "the answer came from the target, not the proxy"
        );
    }

    /// A loopback listener that counts every request and answers each one itself, as a proxy would.
    async fn counting_proxy() -> (String, Arc<std::sync::atomic::AtomicUsize>, oneshot::Sender<()>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { "proxied" }
        });
        let l = tcp("127.0.0.1:0".parse().expect("addr"), NetPolicy::new()).expect("bind");
        let addr = l.local_addr().expect("addr");
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(l.serve_with_shutdown(app, async {
            let _ = rx.await;
        }));
        (format!("http://{addr}"), hits, tx)
    }

    #[tokio::test]
    async fn the_environment_never_selects_a_proxy() {
        use std::sync::atomic::Ordering;
        let (base, _stop) = local_server().await;
        let (proxy, hits, _stop_proxy) = counting_proxy().await;
        let target = format!("{base}/json");
        let child = {
            let _spawning = spawn_or_socket_lock();
            let mut cmd = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
            cmd.args([
                "--exact",
                "listen::tests::proxy_environment_child",
                "--ignored",
                "--nocapture",
            ])
            .env("KORDLET_NET_TEST_TARGET", &target)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
            for name in [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
            ] {
                cmd.env(name, &proxy);
            }
            cmd.spawn().expect("spawn the child test")
        };
        let out = child.wait_with_output().await.expect("child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout.contains("1 passed"), "the child test ran: {stdout}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "proxy variables in the environment are ignored"
        );

        let configured = Client::try_new(NetPolicy::new().with_proxy(&proxy).expect("proxy")).expect("client");
        let resp = configured
            .send(&test_grant(), Request::get(&target).expect("url"))
            .await
            .expect("send");
        assert_eq!(&resp.body[..], b"proxied");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "a configured proxy carries the request");
    }

    #[tokio::test]
    async fn other_statuses_are_returned_to_the_caller() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let resp = client
            .send(&test_grant(), Request::get(&format!("{base}/teapot")).expect("url"))
            .await
            .expect("send");
        assert_eq!(resp.status.as_u16(), 418);
        assert!(matches!(resp.error_for_status(), Err(NetError::Status { status: 418 })));
    }

    #[tokio::test]
    async fn a_large_error_body_is_classified_by_its_status() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let g = test_grant();
        let resp = client
            .send(&g, Request::get(&format!("{base}/big404")).expect("url").max_body(1024))
            .await
            .expect("send");
        assert_eq!(resp.status.as_u16(), 404);
        assert!(resp.truncated);
        assert_eq!(resp.body.len(), 1024);
        assert!(matches!(resp.error_for_status(), Err(NetError::Status { status: 404 })));
        let head = Request::new(http::Method::HEAD, &format!("{base}/big"))
            .expect("url")
            .max_body(1024);
        let resp = client.send(&g, head).await.expect("head");
        assert!(resp.is_success());
        assert!(resp.body.is_empty());
    }

    #[tokio::test]
    async fn an_event_stream_outlives_the_request_timeout() {
        let (base, _stop) = local_server().await;
        // A 3 s request timeout against 5 s of events: with 1 s against 2 s, a machine busy enough (a card's Test beside
        // builds, 2026-12-06) took longer than the timeout to deliver even the headers.
        let policy = NetPolicy::new()
            .with_timeout(Duration::from_secs(3))
            .with_sse_idle_timeout(Duration::from_secs(10));
        let client = Client::new(policy);
        let mut events = client
            .sse(&test_grant(), Request::get(&format!("{base}/ticks")).expect("url"))
            .await
            .expect("sse");
        let mut seen = Vec::new();
        while let Some(event) = events.next().await {
            seen.push(event.expect("no timeout while the server keeps sending").data);
        }
        assert_eq!(seen.len(), 5, "5 s of events through a 3 s request timeout: {seen:?}");
        assert_eq!(events.last_event_id(), "4");
        let idle = Client::new(NetPolicy::new().with_sse_idle_timeout(Duration::from_millis(100)));
        let mut events = idle
            .sse(&test_grant(), Request::get(&format!("{base}/ticks")).expect("url"))
            .await
            .expect("sse");
        assert!(matches!(events.next().await, Some(Err(NetError::Timeout))));
    }

    #[tokio::test]
    async fn an_event_stream_is_read_and_resumed_with_last_event_id() {
        let (base, _stop) = local_server().await;
        let client = Client::new(NetPolicy::new());
        let g = test_grant();
        let url = format!("{base}/events");
        let mut events = client.sse(&g, Request::get(&url).expect("url")).await.expect("sse");
        let first = events.next().await.expect("event").expect("ok");
        assert_eq!(
            (first.event.as_str(), first.data.as_str(), first.id.as_str()),
            ("message", "from none", "1")
        );
        let second = events.next().await.expect("event").expect("ok");
        assert_eq!((second.event.as_str(), second.data.as_str()), ("tick", "two"));
        assert!(events.next().await.is_none());
        let again = events.resume(Request::get(&url).expect("url"));
        let mut resumed = client.sse(&g, again).await.expect("sse");
        assert_eq!(resumed.next().await.expect("event").expect("ok").data, "from 2");
        let wrong = client
            .sse(&g, Request::get(&format!("{base}/json")).expect("url"))
            .await;
        assert!(matches!(wrong, Err(NetError::ContentType { .. })));
    }

    #[tokio::test]
    async fn a_tls_listener_serves_a_client_that_trusts_its_authority() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("cert");
        let cfg = TlsConfig::from_pem(cert.cert.pem().into_bytes(), cert.key_pair.serialize_pem().into_bytes());
        assert!(!format!("{cfg:?}").contains("PRIVATE"));
        let l = tls("127.0.0.1:0".parse().expect("addr"), cfg).expect("bind");
        assert_eq!(l.kind(), ListenerKind::Tls);
        let port = l.local_addr().expect("addr").port();
        let _stop = serve(l).await;
        let url = format!("https://localhost:{port}/json");
        let trusting = Client::new(NetPolicy::new().with_ca_pem(cert.cert.pem().into_bytes()));
        let resp = trusting
            .send(&test_grant(), Request::get(&url).expect("url"))
            .await
            .expect("send");
        assert_eq!(&resp.body[..], br#"{"ok":true}"#);
        let stranger = Client::new(NetPolicy::new());
        assert!(
            stranger
                .send(&test_grant(), Request::get(&url).expect("url"))
                .await
                .is_err()
        );
        let other = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("cert");
        let other_ca = Client::new(NetPolicy::new().with_ca_pem(other.cert.pem().into_bytes()));
        let refused = other_ca.send(&test_grant(), Request::get(&url).expect("url")).await;
        assert!(
            refused.is_err(),
            "a server signed by another authority is refused: {refused:?}"
        );
    }

    #[test]
    fn invalid_tls_material_is_refused() {
        let bad = TlsConfig::from_pem(b"nope".to_vec(), b"nope".to_vec());
        let error = tls("127.0.0.1:0".parse().expect("addr"), bad).expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_plain_listener_stays_on_loopback_unless_allowed() {
        let error = tcp("0.0.0.0:0".parse().expect("addr"), NetPolicy::new()).expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let wide = NetPolicy::new().allow_listen_beyond_loopback();
        let l = tcp("0.0.0.0:0".parse().expect("addr"), wide).expect("bind");
        assert_eq!(l.kind(), ListenerKind::Tcp);
    }

    /// Serialises every test that spawns a child process with every test that creates a socket whose liveness a
    /// test later checks. On macOS std marks a new socket close-on-exec only after `socket()` returns, so a child
    /// forked in that window keeps the socket open and a dropped "stale" listener still answers.
    static SPAWN_OR_SOCKET: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn spawn_or_socket_lock() -> std::sync::MutexGuard<'static, ()> {
        SPAWN_OR_SOCKET
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[tokio::test]
    async fn a_trap_sees_no_connection_from_a_refused_request() {
        let dir = tempfile::tempdir().expect("dir");
        let trap = {
            let _spawning = spawn_or_socket_lock();
            kordlet_testkit::trap::Trap::start(dir.path())
                .expect("the trap listener needs python3, which the conformance suite also needs")
        };
        let client = Client::new(NetPolicy::new());
        assert_eq!(trap.hits(), 0, "building a client connects nowhere");
        let port = trap.addr().port();
        for url in [
            format!("http://user:secret@localhost:{port}/"),
            format!("ftp://127.0.0.1:{port}/"),
            format!("http://127.0.0.1:{port}/#fragment"),
        ] {
            let result = client.send(&test_grant(), Request::get(&url).expect("url")).await;
            assert!(matches!(result, Err(NetError::Policy(_))), "{result:?}");
        }
        assert_eq!(trap.hits(), 0, "a refused request connects nowhere");
        let req = Request::get(&trap.url("/"))
            .expect("url")
            .timeout(Duration::from_secs(5));
        let reached = client.send(&test_grant(), req).await;
        assert!(reached.is_err(), "the trap does not answer HTTP");
        assert_eq!(trap.hits(), 1, "a granted request reaches the trap");
    }

    #[test]
    fn pipes_exist_only_on_windows() {
        #[cfg(not(windows))]
        assert_eq!(
            pipe(r"\\.\pipe\kordlet-test", "D:P(A;;GA;;;OW)")
                .expect_err("unsupported")
                .kind(),
            io::ErrorKind::Unsupported
        );
        #[cfg(windows)]
        {
            assert_eq!(
                pipe("not-a-pipe", "D:P(A;;GA;;;OW)").expect_err("bad name").kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                pipe(r"\\.\pipe\kordlet-test", "O:BA").expect_err("not a DACL").kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_explicit_pipe_access_list_fails_closed() {
        let error = pipe(r"\\.\pipe\kordlet-test-dacl", "D:P(A;;GA;;;OW)").expect_err("fails closed");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn axum_serves_on_a_named_pipe_that_cannot_be_squatted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::windows::named_pipe::ClientOptions;

        let name = format!(r"\\.\pipe\kordlet-test-{}", std::process::id());
        let l = pipe_with_default_dacl(&name).expect("pipe");
        assert_eq!(l.kind(), ListenerKind::Pipe);
        assert!(
            pipe_with_default_dacl(&name).is_err(),
            "a second first instance is refused"
        );
        let stop = serve(l).await;
        for _ in 0..2 {
            let mut conn = loop {
                match ClientOptions::new().open(&name) {
                    Ok(c) => break c,
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            };
            conn.write_all(b"GET /json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let mut answer = Vec::new();
            conn.read_to_end(&mut answer).await.expect("read");
            let answer = String::from_utf8_lossy(&answer);
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert!(answer.ends_with(r#"{"ok":true}"#), "{answer}");
        }
        let _ = stop.send(());
    }

    #[cfg(unix)]
    mod unix_sockets {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener as StdUnixListener;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).expect("meta").permissions().mode() & 0o777
        }

        #[test]
        fn a_unix_listener_is_0600_in_a_0700_directory() {
            let _sockets = spawn_or_socket_lock();
            let root = tempfile::tempdir().expect("dir");
            let path = root.path().join("run").join("k.sock");
            let l = unix(&path, 0o600).expect("bind");
            assert_eq!(l.kind(), ListenerKind::Unix);
            assert_eq!(l.path(), Some(path.as_path()));
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().expect("dir")), 0o700);
            drop(l);
            assert!(!path.exists(), "the socket file is removed with the listener");
        }

        #[test]
        fn wider_modes_and_shared_directories_are_refused() {
            let root = tempfile::tempdir().expect("dir");
            let shared = root.path().join("shared");
            std::fs::create_dir(&shared).expect("dir");
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            let error = unix(&shared.join("k.sock"), 0o600).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            let private = root.path().join("private");
            for wide in [0o660, 0o666, 0o700, 0o4600] {
                let error = unix(&private.join("k.sock"), wide).expect_err("refused");
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{wide:o}");
            }
            assert!(
                unix(Path::new("k.sock"), 0o600).is_err(),
                "a bare name has no private directory"
            );
        }

        #[test]
        fn a_symlinked_socket_directory_is_refused() {
            let root = tempfile::tempdir().expect("dir");
            let real = root.path().join("real");
            std::fs::create_dir(&real).expect("dir");
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            let link = root.path().join("link");
            std::os::unix::fs::symlink(&real, &link).expect("symlink");
            let error = unix(&link.join("k.sock"), 0o600).expect_err("refused");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(!real.join("k.sock").exists());
        }

        #[test]
        fn a_stale_socket_is_replaced_and_a_live_one_is_kept() {
            let _sockets = spawn_or_socket_lock();
            let root = tempfile::tempdir().expect("dir");
            let dir = root.path().join("run");
            std::fs::create_dir(&dir).expect("dir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
            let path = dir.join("k.sock");
            drop(StdUnixListener::bind(&path).expect("stale"));
            assert!(path.exists());
            let replaced = unix(&path, 0o600).expect("replaced");
            let error = unix(&path, 0o600).expect_err("live");
            assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
            drop(replaced);
            std::fs::write(&path, b"not a socket").expect("file");
            let error = unix(&path, 0o600).expect_err("not a socket");
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert!(path.exists(), "a file that is not a socket is never removed");
        }

        #[tokio::test]
        async fn axum_serves_on_a_unix_listener() {
            let root = tempfile::tempdir().expect("dir");
            let path = root.path().join("run").join("api.sock");
            let l = unix(&path, 0o600).expect("bind");
            let stop = serve(l).await;
            let mut conn = tokio::net::UnixStream::connect(&path).await.expect("connect");
            conn.write_all(b"GET /json HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let mut answer = Vec::new();
            conn.read_to_end(&mut answer).await.expect("read");
            let answer = String::from_utf8_lossy(&answer);
            assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
            assert!(answer.ends_with(r#"{"ok":true}"#), "{answer}");
            let _ = stop.send(());
        }
    }
}
