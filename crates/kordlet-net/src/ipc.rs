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
//!
//! Every read and write is bounded by the listener's I/O timeout (`IO_TIMEOUT` unless set): socket timeouts on POSIX,
//! and on Windows, whose synchronous pipe handles have none, a watchdog that cancels the pending I/O
//! (`CancelIoEx`). The handler's own time is not bounded here.
//!
//! The payload is JSON (`serde_json::Value`) and the handler sees the checked peer: this differs from the
//! `Request`/`Response` signature of BUILD_PLAN 3.4, which names HTTP types; the change is recorded for the
//! orchestrator. A listener bound elsewhere (`kordlet_net::listen`) is served through `LocalListener::from_unix` or
//! `from_pipe`, so the socket and DACL rules live in one place.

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
    /// The peer must be exactly this process, by identity (pid and birth time): none of its descendants.
    pub process: Option<ProcIdentity>,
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
    #[error("the peer is not the allowed process")]
    Process,
    #[error("the peer's credentials cannot be read")]
    Unknown,
}

impl PeerRule {
    /// Only processes of the current user.
    pub fn same_user() -> Self {
        PeerRule {
            uid: Some(kordlet_proc::peer::current_uid()),
            tree: None,
            process: None,
        }
    }

    /// Only processes of the current user inside the tree rooted at `root`.
    pub fn in_tree(root: ProcIdentity) -> Self {
        PeerRule {
            uid: Some(kordlet_proc::peer::current_uid()),
            tree: Some(root),
            process: None,
        }
    }

    /// Only processes running as `uid` inside the tree rooted at `root`: a server of another OS user (the custody
    /// process) serving one session's tree.
    pub fn tree_of(uid: u32, root: ProcIdentity) -> Self {
        PeerRule {
            uid: Some(uid),
            tree: Some(root),
            process: None,
        }
    }

    /// Only the one process `id`, running as `uid`: never a descendant of it (an agent the process spawned), and
    /// never a later process that reused its pid.
    pub fn process_of(uid: u32, id: ProcIdentity) -> Self {
        PeerRule {
            uid: Some(uid),
            tree: None,
            process: Some(id),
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
        if let Some(id) = &self.process
            && (peer.pid != id.pid || !kordlet_proc::tree::alive(id))
        {
            return Err(Refusal::Process);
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

/// The longest Unix socket path every supported POSIX system binds: macOS's `sun_path` holds 104 bytes with its NUL
/// (Linux's 108).
pub const MAX_UNIX_PATH: usize = 103;

/// A short tag of a directory: the first 8 bytes of the SHA-256 of its path, in hex.
fn dir_tag(dir: &Path) -> String {
    let digest = kordlet_types::sha256(dir.to_string_lossy().as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

impl Endpoint {
    /// The platform's endpoint for a named service in a private directory: `<dir>/<name>.sock` on POSIX; on Windows a
    /// pipe whose name is derived from the directory, so two installs never collide.
    ///
    /// A socket path longer than [`MAX_UNIX_PATH`] cannot be bound, so for a deep `dir` the socket goes into a short
    /// directory named by the tag of `dir` inside the user's own home instead: `$HOME/.kordlet-sockets/<tag>/`. The
    /// server and its clients derive the same path from `dir`, and binding makes that directory private (0700). There
    /// is deliberately no shared fallback such as `/tmp`, where another user could squat the name or a cleaner could
    /// delete the socket: without a usable home the path stays as it is, and binding it fails as it always did.
    pub fn in_dir(dir: &Path, name: &str) -> Endpoint {
        Endpoint::in_dir_with_home(dir, name, std::env::var_os("HOME").map(PathBuf::from).as_deref())
    }

    /// [`Endpoint::in_dir`] with the home directory given.
    fn in_dir_with_home(dir: &Path, name: &str, home: Option<&Path>) -> Endpoint {
        if cfg!(windows) {
            Endpoint::Pipe(format!("kordlet-{name}-{}", dir_tag(dir)))
        } else {
            let file = format!("{name}.sock");
            let fits = |p: &Path| p.as_os_str().len() <= MAX_UNIX_PATH;
            let own = dir.join(&file);
            if fits(&own) {
                return Endpoint::Unix(own);
            }
            let tag = dir_tag(dir);
            let home = home
                .filter(|h| h.is_absolute())
                .map(|h| h.join(".kordlet-sockets").join(&tag).join(&file))
                .filter(|p| fits(p));
            Endpoint::Unix(home.unwrap_or(own))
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
    io_timeout: Duration,
    /// Whether dropping the listener removes its socket file (only when this module bound it). Pipes have no file.
    #[cfg_attr(not(unix), allow(dead_code))]
    owns_path: bool,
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
    Ok(LocalListener::new(inner, endpoint.clone(), true))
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
    fn new(inner: Inner, endpoint: Endpoint, owns_path: bool) -> Self {
        LocalListener {
            inner,
            endpoint,
            stop: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(IpcStats::default()),
            io_timeout: IO_TIMEOUT,
            owns_path,
        }
    }

    /// Serves on a Unix listener that was bound elsewhere (by `kordlet_net::listen::unix`, which keeps the socket
    /// file and removes it). The listener is switched to blocking accepts.
    #[cfg(unix)]
    pub fn from_unix(listener: std::os::unix::net::UnixListener, path: &Path) -> io::Result<Self> {
        listener.set_nonblocking(false)?;
        Ok(LocalListener::new(
            Inner::Unix(listener),
            Endpoint::Unix(path.to_path_buf()),
            false,
        ))
    }

    /// Serves on a named pipe whose first instance was created elsewhere (by `kordlet_net::listen::pipe`, with its
    /// DACL); later instances are created here with `PIPE_SDDL`.
    #[cfg(windows)]
    pub fn from_pipe(first: std::os::windows::io::OwnedHandle, name: &str) -> Self {
        LocalListener::new(
            Inner::Pipe { first: Some(first) },
            Endpoint::Pipe(name.to_string()),
            false,
        )
    }

    /// How long one side waits for the other to send or take a frame (default `IO_TIMEOUT`).
    pub fn set_io_timeout(&mut self, timeout: Duration) {
        self.io_timeout = timeout.max(Duration::from_millis(1));
    }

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
        if let (Endpoint::Unix(path), Inner::Unix(_), true) = (&self.endpoint, &self.inner, self.owns_path) {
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
        // The slot is given back however the connection ends: a handler that panics, or a thread that never starts
        // (the guard is dropped with the closure).
        let slot = Slot::take(&active);
        let (handler, stats, timeout) = (handler.clone(), listener.stats.clone(), listener.io_timeout);
        let spawned = std::thread::Builder::new()
            .name("kordlet-ipc-conn".into())
            .spawn(move || {
                let _slot = slot;
                let stream = conn.stream;
                if let Ok(req) = bounded(&stream, timeout, |s| read_frame(s)) {
                    let resp = handler.handle(&peer, req);
                    let sent = bounded(&stream, timeout, |s| {
                        write_frame(s, &resp)?;
                        finish_write(s).map_err(IpcError::Io)
                    });
                    if sent.is_ok() {
                        stats.served.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        if spawned.is_err() {
            tracing::warn!("cannot start a thread for a local IPC connection");
        }
    }
}

/// One of the `MAX_CONCURRENT` connection slots, given back on drop.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(active: &Arc<AtomicUsize>) -> Slot {
        active.fetch_add(1, Ordering::SeqCst);
        Slot(active.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs one I/O step on a connection within `timeout`. POSIX sockets carry their own timeouts; a Windows pipe
/// handle has none, so a watchdog cancels its pending I/O when the step overruns.
fn bounded<T>(
    stream: &Stream,
    timeout: Duration,
    step: impl FnOnce(&mut &Stream) -> Result<T, IpcError>,
) -> Result<T, IpcError> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let handle = stream.as_raw_handle() as usize;
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let dog = std::thread::Builder::new()
            .name("kordlet-ipc-watchdog".into())
            .spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(timeout) {
                    kordlet_proc::windows::cancel_io(handle as std::os::windows::io::RawHandle);
                }
            })
            .map_err(IpcError::Io)?;
        let out = step(&mut &*stream);
        drop(done);
        let _ = dog.join();
        out
    }
    #[cfg(not(windows))]
    {
        // The socket's own timeouts bound the step, set for this step: a caller that waits longer than `IO_TIMEOUT`
        // for an answer (`call_within`) is not cut off by the timeout the connection started with.
        // macOS refuses to set a timeout (EINVAL) once the peer has closed; the timeout already set (`IO_TIMEOUT` at
        // connect, or the listener's) still bounds the step, which then sees the close. Any other error stops it.
        let closed = |r: io::Result<()>| match r {
            Err(e) if e.kind() != io::ErrorKind::InvalidInput => Err(IpcError::Io(e)),
            _ => Ok(()),
        };
        closed(stream.set_read_timeout(Some(timeout)))?;
        closed(stream.set_write_timeout(Some(timeout)))?;
        step(&mut &*stream)
    }
}

/// Makes sure the peer can read what was written before the server end is closed: `FlushFileBuffers` on a Windows
/// pipe (it returns once the client has read everything), nothing on a socket.
fn finish_write(stream: &mut &Stream) -> io::Result<()> {
    #[cfg(windows)]
    {
        stream.sync_all()
    }
    #[cfg(not(windows))]
    {
        stream.flush()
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
            stream.set_read_timeout(Some(listener.io_timeout)).ok()?;
            stream.set_write_timeout(Some(listener.io_timeout)).ok()?;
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

/// Whether the directory of a Unix socket is the caller's own and private (owned by this user, no access for group or
/// others): a socket anyone could have put there is never trusted with a request.
#[cfg(unix)]
fn private_socket_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let meta = std::fs::metadata(parent)?;
    if meta.uid() != kordlet_proc::peer::current_uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the socket's directory is not this user's private directory",
        ));
    }
    Ok(())
}

fn connect(endpoint: &Endpoint) -> Result<Stream, IpcError> {
    match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            private_socket_dir(path).map_err(IpcError::Connect)?;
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

/// Calls a local server: one request, one response. Each direction waits at most `IO_TIMEOUT`.
pub fn call(endpoint: &Endpoint, req: &Value) -> Result<Value, IpcError> {
    call_within(endpoint, req, IO_TIMEOUT)
}

/// [`call`] for a server whose answer takes longer than `IO_TIMEOUT` (a model turn the server carries to a provider):
/// the request is sent within `IO_TIMEOUT`, and the response waited for at most `wait`.
pub fn call_within(endpoint: &Endpoint, req: &Value, wait: Duration) -> Result<Value, IpcError> {
    let stream = connect(endpoint)?;
    bounded(&stream, IO_TIMEOUT, |s| write_frame(s, req))?;
    match bounded(&stream, wait, |s| read_frame(s)) {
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

    #[cfg(unix)]
    #[test]
    fn a_deep_directory_gets_a_short_private_socket_that_server_and_client_agree_on() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a".repeat(60)).join("b".repeat(60)).join("run");
        // A short stand-in for the home directory, so the test never writes to the real one.
        let home = tempfile::Builder::new().prefix("kh").tempdir_in("/tmp").unwrap();
        let at = |dir: &Path, name: &str| Endpoint::in_dir_with_home(dir, name, Some(home.path()));
        let ep = at(&deep, "admin");
        let Endpoint::Unix(path) = &ep else {
            panic!("a socket path")
        };
        assert!(path.as_os_str().len() <= MAX_UNIX_PATH, "{}", path.display());
        assert!(
            path.starts_with(home.path().join(".kordlet-sockets")),
            "{}",
            path.display()
        );
        // Derived from the directory alone: the same directory gives the same path, another gives another.
        assert_eq!(at(&deep, "admin"), ep);
        assert_ne!(at(&deep.join("x"), "admin"), ep);
        // A short directory keeps its own socket; without a usable home nothing moves to a shared place like /tmp.
        assert_eq!(
            at(Path::new("/srv/k/run"), "admin"),
            Endpoint::Unix("/srv/k/run/admin.sock".into())
        );
        for no_home in [None, Some(Path::new("relative/home"))] {
            assert_eq!(
                Endpoint::in_dir_with_home(&deep, "admin", no_home),
                Endpoint::Unix(deep.join("admin.sock"))
            );
        }
        // It binds, serves, and is private.
        let listener = bind(&ep).unwrap();
        let stopper = listener.stopper();
        let server = std::thread::spawn(move || serve(listener, PeerRule::same_user(), |_: &PeerCred, req: Value| req));
        assert_eq!(call(&ep, &json!({"op": "status"})).unwrap(), json!({"op": "status"}));
        let Endpoint::Unix(path) = &ep else { unreachable!() };
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        stopper.stop();
        server.join().unwrap();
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

    // The exact-process rule admits that one process only: the test itself is served, and the test refused when the
    // rule names its parent, although the test is inside its parent's tree.
    #[cfg(unix)]
    #[test]
    fn only_the_named_process_is_served_never_a_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let uid = kordlet_proc::peer::current_uid();
        let me = kordlet_proc::tree::current().unwrap();
        let (ep, stopper, _, calls, server) = start(dir.path(), "me", PeerRule::process_of(uid, me));
        assert!(call(&ep, &json!(1)).is_ok());
        stopper.stop();
        server.join().unwrap();
        let parent = kordlet_proc::tree::process(me.pid).unwrap().ppid;
        let parent = kordlet_proc::tree::identity(parent).unwrap();
        assert!(PeerRule::in_tree(parent).check(&PeerCred { uid, pid: me.pid }).is_ok());
        let (ep, stopper, stats, _, server) = start(dir.path(), "parent", PeerRule::process_of(uid, parent));
        let answer = call(&ep, &json!(1));
        assert!(matches!(answer, Err(IpcError::Refused)), "{answer:?}");
        stopper.stop();
        server.join().unwrap();
        assert_eq!(stats.refused.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let reborn = ProcIdentity {
            start: me.start + 1,
            ..me
        };
        assert_eq!(
            PeerRule::process_of(uid, reborn).check(&PeerCred { uid, pid: me.pid }),
            Err(Refusal::Process),
            "a pid reused by a later process"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_peer_of_another_user_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let other = PeerRule {
            uid: Some(kordlet_proc::peer::current_uid().wrapping_add(1)),
            tree: None,
            process: None,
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
        // While tests run in parallel, a process forked by another test can hold a copy of the closed listener for a
        // moment, so the liveness probe may briefly see it as live; the stale socket is replaced once that copy closes.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let again = loop {
            match bind(&ep) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => break other.unwrap(),
            }
        };
        drop(again);
        std::fs::write(path, "not a socket").unwrap();
        assert_eq!(bind(&ep).err().map(|e| e.kind()), Some(io::ErrorKind::AlreadyExists));
    }

    /// Opens a raw connection that sends nothing.
    fn silent(ep: &Endpoint) -> Stream {
        connect(ep).unwrap()
    }

    /// Whether the server closed a silent connection within `limit`: a read sees end of file or an error.
    fn closed_by_server(stream: &Stream, limit: Duration) -> bool {
        let started = kordlet_proc::continuous_us();
        let mut byte = [0u8; 1];
        let result = bounded(stream, limit, |s| s.read(&mut byte).map_err(IpcError::Io));
        let quick = kordlet_proc::continuous_us() - started < limit.as_micros() as u64;
        quick && matches!(result, Ok(0) | Err(_))
    }

    #[test]
    fn a_refused_peer_is_closed_without_sending_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (ep, stopper, stats, calls, server) = start(dir.path(), "mute", PeerRule::in_tree(stranger()));
        // The client never writes, so the refusal cannot depend on reading its request.
        let stream = silent(&ep);
        assert!(
            closed_by_server(&stream, Duration::from_secs(5)),
            "the refused peer was kept open"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        stopper.stop();
        server.join().unwrap();
        assert_eq!(stats.refused.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_silent_client_is_dropped_after_the_io_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "slow");
        let mut listener = bind(&ep).unwrap();
        listener.set_io_timeout(Duration::from_millis(300));
        let stopper = listener.stopper();
        let server = std::thread::spawn(move || serve(listener, PeerRule::same_user(), |_: &PeerCred, v: Value| v));
        let stream = silent(&ep);
        assert!(
            closed_by_server(&stream, Duration::from_secs(5)),
            "a silent client pinned the server"
        );
        assert_eq!(call(&ep, &json!("still serving")).unwrap(), json!("still serving"));
        stopper.stop();
        server.join().unwrap();
    }

    // `call_within` waits for the answer exactly as long as it is told, on every platform: a wait shorter than the
    // handler's time gives up at the wait, not at the connection's `IO_TIMEOUT`, and a longer one gets the answer.
    #[test]
    fn a_call_waits_for_its_answer_as_long_as_it_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "within");
        let listener = bind(&ep).unwrap();
        let stopper = listener.stopper();
        let server = std::thread::spawn(move || {
            serve(listener, PeerRule::same_user(), |_: &PeerCred, v: Value| {
                std::thread::sleep(Duration::from_millis(1500));
                v
            })
        });
        let started = std::time::Instant::now();
        assert!(call_within(&ep, &json!("short"), Duration::from_millis(300)).is_err());
        assert!(
            started.elapsed() < Duration::from_millis(1400),
            "the wait was not applied: {:?}",
            started.elapsed()
        );
        assert_eq!(
            call_within(&ep, &json!("long"), Duration::from_secs(8)).unwrap(),
            json!("long")
        );
        stopper.stop();
        server.join().unwrap();
    }

    #[test]
    fn a_panicking_handler_never_uses_up_the_connection_slots() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), "panic");
        let listener = bind(&ep).unwrap();
        let (stopper, stats) = (listener.stopper(), listener.stats());
        let server = std::thread::spawn(move || {
            serve(listener, PeerRule::same_user(), |_: &PeerCred, v: Value| {
                if v == json!("boom") {
                    panic!("handler failure (expected by the test)");
                }
                v
            })
        });
        for _ in 0..(MAX_CONCURRENT + 2) {
            assert!(call(&ep, &json!("boom")).is_err());
        }
        // Give the panicking threads a moment to unwind and hand their slots back.
        let mut answer = None;
        for _ in 0..100 {
            match call(&ep, &json!("fine")) {
                Ok(v) => {
                    answer = Some(v);
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert_eq!(
            answer,
            Some(json!("fine")),
            "the server stopped answering after handler panics"
        );
        stopper.stop();
        server.join().unwrap();
        assert!(stats.refused.load(Ordering::SeqCst) < MAX_CONCURRENT as u64);
    }

    #[cfg(unix)]
    #[test]
    fn a_listener_bound_elsewhere_is_served_and_its_socket_is_left_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("outer.sock");
        let raw = std::os::unix::net::UnixListener::bind(&path).unwrap();
        raw.set_nonblocking(true).unwrap();
        let listener = LocalListener::from_unix(raw, &path).unwrap();
        let stopper = listener.stopper();
        let server = std::thread::spawn(move || serve(listener, PeerRule::same_user(), |_: &PeerCred, v: Value| v));
        assert_eq!(call(&Endpoint::Unix(path.clone()), &json!(7)).unwrap(), json!(7));
        stopper.stop();
        server.join().unwrap();
        assert!(path.exists(), "the socket file belongs to whoever bound it");
    }

    // A client never sends a request to a socket whose directory others may write: one anyone could have put there.
    #[cfg(unix)]
    #[test]
    fn a_socket_in_a_directory_others_may_use_is_not_called() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let open = dir.path().join("open");
        std::fs::create_dir(&open).unwrap();
        let path = open.join("s.sock");
        let raw = std::os::unix::net::UnixListener::bind(&path).unwrap();
        raw.set_nonblocking(true).unwrap();
        let listener = LocalListener::from_unix(raw, &path).unwrap();
        let (stopper, stats) = (listener.stopper(), listener.stats());
        let server = std::thread::spawn(move || serve(listener, PeerRule::same_user(), |_: &PeerCred, v: Value| v));
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            call(&Endpoint::Unix(path.clone()), &json!(1)),
            Err(IpcError::Connect(_))
        ));
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            call(&Endpoint::Unix(path.clone()), &json!(1)).unwrap(),
            json!(1),
            "the control"
        );
        stopper.stop();
        server.join().unwrap();
        assert_eq!(stats.served.load(Ordering::SeqCst), 1);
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
