//! Local IPC with peer-credential checks before a request is read.
//!
//! Roles on one machine (worker and `fx`, `eval` and the controller, the admin CLI and the controller) talk over a
//! Unix socket in a 0700 directory, or a named pipe with an explicit DACL on Windows, never over a loopback TCP
//! port. The server reads the peer's credentials as soon as a connection is accepted and checks them against the
//! `PeerRule` (the user, and optionally that the peer's process is inside an expected process tree). A connection
//! that fails the rule is closed without reading a single byte of its request.
//!
//! The wire is one request and one response per connection, each a frame: a 4-byte big-endian length and that many
//! bytes of JSON. Frames above `MAX_FRAME` are refused.
//!
//! The Win32 calls that create pipe instances live in `kordlet_proc::windows` (this crate has no `unsafe`); naming,
//! the accept loop, the peer rule and the protocol are here.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use kordlet_proc::PeerCred;
use kordlet_proc::tree::ProcIdentity;
use serde_json::Value;

/// The largest request or response, in bytes.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// How long one side waits for the other to send or take a frame.
pub const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections served at the same time; more are closed unread.
pub const MAX_CONCURRENT: usize = 32;

/// Who may connect: a user id and, optionally, a process tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRule {
    /// The peer must run as this user (POSIX). On Windows the pipe's DACL decides the user and this is not checked.
    pub uid: Option<u32>,
    /// The peer's process must be this process or one of its descendants, by identity (pid and birth time).
    pub tree: Option<ProcIdentity>,
}

impl Default for PeerRule {
    /// The same user as this process, any process tree.
    fn default() -> Self {
        PeerRule::same_user()
    }
}

/// Why a peer was turned away.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the peer runs as another user")]
    User,
    #[error("the peer is outside the allowed process tree")]
    Tree,
    #[error("the peer's credentials cannot be read")]
    Unknown,
}

impl PeerRule {
    /// Only processes of the current user.
    pub fn same_user() -> Self {
        PeerRule {
            uid: Some(kordlet_proc::peer::current_uid()),
            tree: None,
        }
    }

    /// Only processes of the current user inside the tree rooted at `root`.
    pub fn in_tree(root: ProcIdentity) -> Self {
        PeerRule {
            uid: Some(kordlet_proc::peer::current_uid()),
            tree: Some(root),
        }
    }

    /// Checks a peer.
    pub fn check(&self, peer: &PeerCred) -> Result<(), Refusal> {
        #[cfg(unix)]
        if let Some(uid) = self.uid
            && uid != peer.uid
        {
            return Err(Refusal::User);
        }
        if let Some(root) = &self.tree
            && !kordlet_proc::tree::is_in_tree(peer.pid, root)
        {
            return Err(Refusal::Tree);
        }
        Ok(())
    }
}

/// Where a local server listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A Unix socket path.
    Unix(PathBuf),
    /// A named pipe, `\\.\pipe\<name>`.
    Pipe(String),
}

impl Endpoint {
    /// The platform's endpoint for a named service in a private directory: `<dir>/<name>.sock` on POSIX; on Windows a
    /// pipe whose name is derived from the directory, so two installs never collide.
    pub fn in_dir(dir: &Path, name: &str) -> Endpoint {
        if cfg!(windows) {
            let digest = kordlet_types::sha256(dir.to_string_lossy().as_bytes());
            let tag: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
            Endpoint::Pipe(format!("kordlet-{name}-{tag}"))
        } else {
            Endpoint::Unix(dir.join(format!("{name}.sock")))
        }
    }
}

/// Answers requests that passed the peer rule.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, peer: &PeerCred, req: Value) -> Value;
}

impl<F> Handler for F
where
    F: Fn(&PeerCred, Value) -> Value + Send + Sync + 'static,
{
    fn handle(&self, peer: &PeerCred, req: Value) -> Value {
        self(peer, req)
    }
}

/// Why a call failed.
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("cannot reach the local server: {0}")]
    Connect(io::Error),
    #[error("the local server closed the connection without an answer")]
    Refused,
    #[error("local IPC failed: {0}")]
    Io(io::Error),
    #[error("a frame is larger than {MAX_FRAME} bytes")]
    TooLarge,
    #[error("a frame is not valid JSON")]
    BadFrame,
    #[error("this endpoint kind is not available on this platform")]
    Unsupported,
}

/// Counters a server keeps.
#[derive(Debug, Default)]
pub struct IpcStats {
    pub accepted: AtomicU64,
    pub refused: AtomicU64,
    pub served: AtomicU64,
}

/// A bound local endpoint, ready to serve.
pub struct LocalListener {
    inner: Inner,
    endpoint: Endpoint,
    stop: Arc<AtomicBool>,
    stats: Arc<IpcStats>,
}

enum Inner {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener),
    #[cfg(windows)]
    Pipe {
        first: Option<std::os::windows::io::OwnedHandle>,
    },
}

/// Stops a server from another thread.
#[derive(Clone)]
pub struct Stopper {
    endpoint: Endpoint,
    stop: Arc<AtomicBool>,
}

impl Stopper {
    /// Makes `serve` return after the connection it is accepting.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept with a connection that is closed at once.
        let _ = connect(&self.endpoint);
    }
}

/// The DACL of a pipe: the creating user and SYSTEM only.
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;OW)(A;;GA;;;SY)";

/// Binds a local endpoint. On POSIX the socket's directory is made private (0700) and the socket 0600; a stale socket
/// file nobody listens on is replaced, a live one is refused.
pub fn bind(endpoint: &Endpoint) -> io::Result<LocalListener> {
    let inner = match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => Inner::Unix(bind_unix(path)?),
        #[cfg(windows)]
        Endpoint::Pipe(name) => Inner::Pipe {
            first: Some(kordlet_proc::windows::pipe_create(name, PIPE_SDDL, true)?),
        },
        #[allow(unreachable_patterns)]
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this endpoint kind is not available here",
            ));
        }
    };
    Ok(LocalListener {
        inner,
        endpoint: endpoint.clone(),
        stop: Arc::new(AtomicBool::new(false)),
        stats: Arc::new(IpcStats::default()),
    })
}

#[cfg(unix)]
fn bind_unix(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the socket path has no directory"))?;
    kordlet_proc::private_dir(parent)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "another server listens on this socket",
                ));
            }
            std::fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a file that is not a socket is in the way",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

impl LocalListener {
    /// A handle that stops `serve`.
    pub fn stopper(&self) -> Stopper {
        Stopper {
            endpoint: self.endpoint.clone(),
            stop: self.stop.clone(),
        }
    }

    /// The server's counters.
    pub fn stats(&self) -> Arc<IpcStats> {
        self.stats.clone()
    }

    /// Where it listens.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let (Endpoint::Unix(path), Inner::Unix(_)) = (&self.endpoint, &self.inner) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Serves requests on a listener until its `Stopper` is used; peer credentials are checked before a request is read.
pub fn serve(l: impl Into<LocalListener>, rule: PeerRule, handler: impl Handler) {
    let mut listener: LocalListener = l.into();
    let handler: Arc<dyn Handler> = Arc::new(handler);
    let active = Arc::new(AtomicUsize::new(0));
    let rule = Arc::new(rule);
    loop {
        if listener.stop.load(Ordering::SeqCst) {
            return;
        }
        let Some(conn) = accept(&mut listener) else {
            if listener.stop.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if listener.stop.load(Ordering::SeqCst) {
            return;
        }
        listener.stats.accepted.fetch_add(1, Ordering::Relaxed);
        let verdict = kordlet_proc::peer_of(&conn.stream)
            .map_err(|_| Refusal::Unknown)
            .and_then(|peer| {
                rule.check(&peer)?;
                Ok(peer)
            });
        let peer = match verdict {
            Ok(peer) => peer,
            Err(refusal) => {
                listener.stats.refused.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%refusal, "local IPC connection refused before reading its request");
                conn.close();
                continue;
            }
        };
        if active.load(Ordering::SeqCst) >= MAX_CONCURRENT {
            listener.stats.refused.fetch_add(1, Ordering::Relaxed);
            conn.close();
            continue;
        }
        active.fetch_add(1, Ordering::SeqCst);
        let (handler, active, stats) = (handler.clone(), active.clone(), listener.stats.clone());
        let spawned = std::thread::Builder::new()
            .name("kordlet-ipc-conn".into())
            .spawn(move || {
                let mut stream = conn.stream;
                if let Ok(req) = read_frame(&mut stream) {
                    let resp = handler.handle(&peer, req);
                    if write_frame(&mut stream, &resp).is_ok() {
                        stats.served.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let _ = stream.flush();
                active.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            tracing::warn!("cannot start a thread for a local IPC connection");
        }
    }
}

/// An accepted connection.
struct Conn {
    #[cfg(unix)]
    stream: std::os::unix::net::UnixStream,
    #[cfg(windows)]
    stream: std::fs::File,
}

impl Conn {
    fn close(self) {
        #[cfg(unix)]
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        drop(self);
    }
}

fn accept(listener: &mut LocalListener) -> Option<Conn> {
    match &mut listener.inner {
        #[cfg(unix)]
        Inner::Unix(l) => {
            let (stream, _) = l.accept().ok()?;
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
            stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
            Some(Conn { stream })
        }
        #[cfg(windows)]
        Inner::Pipe { first } => {
            let Endpoint::Pipe(name) = &listener.endpoint else {
                return None;
            };
            let instance = match first.take() {
                Some(h) => h,
                None => kordlet_proc::windows::pipe_create(name, PIPE_SDDL, false).ok()?,
            };
            kordlet_proc::windows::pipe_accept(&instance).ok()?;
            Some(Conn {
                stream: std::fs::File::from(instance),
            })
        }
    }
}

fn connect(endpoint: &Endpoint) -> Result<Stream, IpcError> {
    match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let s = std::os::unix::net::UnixStream::connect(path).map_err(IpcError::Connect)?;
            s.set_read_timeout(Some(IO_TIMEOUT)).map_err(IpcError::Io)?;
            s.set_write_timeout(Some(IO_TIMEOUT)).map_err(IpcError::Io)?;
            Ok(s)
        }
        #[cfg(windows)]
        Endpoint::Pipe(name) => {
            let full = format!(r"\\.\pipe\{name}");
            let mut last = None;
            // All instances busy (ERROR_PIPE_BUSY, 231), or none for a moment between an accept and the next
            // instance (ERROR_FILE_NOT_FOUND, 2): the server creates the next one right after an accept.
            for attempt in 0..40 {
                match std::fs::OpenOptions::new().read(true).write(true).open(&full) {
                    Ok(f) => return Ok(f),
                    Err(e) if e.raw_os_error() == Some(231) || (e.raw_os_error() == Some(2) && attempt < 6) => {
                        last = Some(e);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => return Err(IpcError::Connect(e)),
                }
            }
            Err(IpcError::Connect(last.unwrap_or_else(|| io::Error::other("pipe busy"))))
        }
        #[allow(unreachable_patterns)]
        _ => Err(IpcError::Unsupported),
    }
}

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = std::fs::File;

/// Calls a local server: one request, one response.
pub fn call(endpoint: &Endpoint, req: &Value) -> Result<Value, IpcError> {
    let mut stream = connect(endpoint)?;
    write_frame(&mut stream, req)?;
    match read_frame(&mut stream) {
        Err(IpcError::Io(e))
            if matches!(
                e.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            ) =>
        {
            Err(IpcError::Refused)
        }
        other => other,
    }
}

/// Writes one frame.
pub fn write_frame(w: &mut impl Write, value: &Value) -> Result<(), IpcError> {
    let bytes = serde_json::to_vec(value).map_err(|_| IpcError::BadFrame)?;
    if bytes.len() > MAX_FRAME {
        return Err(IpcError::TooLarge);
    }
    let mut frame = Vec::with_capacity(bytes.len() + 4);
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);
    match w.write_all(&frame).and_then(|_| w.flush()) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) => {
            Err(IpcError::Refused)
        }
        Err(e) => Err(IpcError::Io(e)),
    }
}

/// Reads one frame.
pub fn read_frame(r: &mut impl Read) -> Result<Value, IpcError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).map_err(IpcError::Io)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(IpcError::TooLarge);
    }
    let mut bytes = vec![0u8; len];
    r.read_exact(&mut bytes).map_err(IpcError::Io)?;
    serde_json::from_slice(&bytes).map_err(|_| IpcError::BadFrame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn endpoint(dir: &Path, name: &str) -> Endpoint {
        Endpoint::in_dir(&dir.join("run"), &format!("{name}-{}", std::process::id()))
    }

    /// Serves `rule` on a fresh endpoint; returns the endpoint, the stopper, the stats, the handler's call count and
    /// the server thread.
    fn start(
        dir: &Path,
        name: &str,
        rule: PeerRule,
    ) -> (
        Endpoint,
        Stopper,
        Arc<IpcStats>,
        Arc<AtomicU64>,
        std::thread::JoinHandle<()>,
    ) {
        let ep = endpoint(dir, name);
        let listener = bind(&ep).unwrap();
        let (stopper, stats) = (listener.stopper(), listener.stats());
        let calls = Arc::new(AtomicU64::new(0));
        let seen = calls.clone();
        let server = std::thread::spawn(move || {
            serve(listener, rule, move |peer: &PeerCred, req: Value| {
                seen.fetch_add(1, Ordering::SeqCst);
                json!({"echo": req, "pid": peer.pid})
            })
        });
        (ep, stopper, stats, calls, server)
    }

    #[test]
    fn a_peer_of_the_same_user_is_served() {
        let dir = tempfile::tempdir().unwrap();
        let (ep, stopper, stats, calls, server) = start(dir.path(), "same", PeerRule::same_user());
        let answer = call(&ep, &json!({"verb": "status"})).unwrap();
        assert_eq!(answer["echo"]["verb"], "status");
        assert_eq!(answer["pid"], std::process::id());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        stopper.stop();
        server.join().unwrap();
        assert_eq!(stats.served.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_peer_inside_the_allowed_tree_is_served() {
        let dir = tempfile::tempdir().unwrap();
        let me = kordlet_proc::tree::current().unwrap();
        let (ep, stopper, _, calls, server) = start(dir.path(), "tree", PeerRule::in_tree(me));
        assert!(call(&ep, &json!(1)).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        stopper.stop();
        server.join().unwrap();
    }

    /// A live process that is neither this process nor one of its ancestors.
    fn stranger() -> ProcIdentity {
        let rows = kordlet_proc::tree::processes().unwrap();
        let me = std::process::id();
        let mut ancestors = std::collections::BTreeSet::from([me]);
        let mut current = me;
        for _ in 0..64 {
            match rows.iter().find(|r| r.pid == current) {
                Some(r) if r.ppid != r.pid && r.ppid != 0 => {
                    ancestors.insert(r.ppid);
                    current = r.ppid;
                }
                _ => break,
            }
        }
        rows.iter()
            .find(|r| !ancestors.contains(&r.pid) && r.pid > 1 && !r.zombie && r.start > 0)
            .map(|r| r.identity())
            .expect("some unrelated process exists")
    }

    #[test]
    fn a_call_from_outside_the_allowed_tree_is_refused_before_its_request_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let (ep, stopper, stats, calls, server) = start(dir.path(), "outside", PeerRule::in_tree(stranger()));
        let err = call(&ep, &json!({"verb": "pause"})).unwrap_err();
        assert!(matches!(err, IpcError::Refused), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "the handler ran for a refused peer");
        stopper.stop();
        server.join().unwrap();
        assert_eq!(stats.refused.load(Ordering::SeqCst), 1);
        assert_eq!(stats.served.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_peer_of_another_user_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let other = PeerRule {
            uid: Some(kordlet_proc::peer::current_uid().wrapping_add(1)),
            tree: None,
        };
        let (ep, stopper, stats, calls, server) = start(dir.path(), "user", other);
        assert!(matches!(call(&ep, &json!(1)), Err(IpcError::Refused)));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        stopper.stop();
        server.join().unwrap();
        assert_eq!(stats.refused.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_is_private_and_a_live_one_is_not_taken_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (ep, stopper, _, _, server) = start(dir.path(), "private", PeerRule::same_user());
        let Endpoint::Unix(path) = &ep else { unreachable!() };
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(bind(&ep).err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
        stopper.stop();
        server.join().unwrap();
        // The server removed its socket on the way out; a stale socket file left by a crash is replaced.
        assert!(!path.exists());
        let stale = std::os::unix::net::UnixListener::bind(path).unwrap();
        drop(stale);
        assert!(path.exists());
        let again = bind(&ep).unwrap();
        drop(again);
        std::fs::write(path, "not a socket").unwrap();
        assert_eq!(bind(&ep).err().map(|e| e.kind()), Some(io::ErrorKind::AlreadyExists));
    }

    #[test]
    fn frames_round_trip_and_oversize_frames_are_refused() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"a": [1, 2, 3]})).unwrap();
        assert_eq!(&buf[..4], &(buf.len() as u32 - 4).to_be_bytes());
        assert_eq!(read_frame(&mut &buf[..]).unwrap(), json!({"a": [1, 2, 3]}));
        let huge = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert!(matches!(read_frame(&mut &huge[..]), Err(IpcError::TooLarge)));
        let mut bad = 3u32.to_be_bytes().to_vec();
        bad.extend_from_slice(b"{x}");
        assert!(matches!(read_frame(&mut &bad[..]), Err(IpcError::BadFrame)));
        assert!(matches!(read_frame(&mut &[0u8, 0][..]), Err(IpcError::Io(_))));
    }

    #[test]
    fn calling_an_endpoint_nobody_serves_fails_to_connect() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            call(&endpoint(dir.path(), "nobody"), &json!(1)),
            Err(IpcError::Connect(_))
        ));
    }
}
