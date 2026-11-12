//! The platform spike (work package P0-03).
//!
//! A declared dependency that is never called is not linked, so a compiling stub proves nothing about a target. This
//! binary calls what the product will call and prints one JSON line per check:
//!
//! * `sqlite`: open SQLite through rusqlite (bundled), run an FTS5 query and a JSON1 function.
//! * `tls`: complete a rustls handshake on the ring provider against a local server this binary starts itself.
//! * `host_facts`: read disk, load and memory facts through sysinfo.
//! * `process_tree`: start a child that starts a grandchild and kill the whole tree (a process group on POSIX; a Job
//!   Object with the child created suspended on Windows), then check the grandchild is gone.
//! * `clocks`: read the sleep-counting clock and the awake-only clock.
//!
//! The first line describes the build (`check: "target"`); the last line (`check: "summary"`) says whether every check
//! passed. The exit code is 0 when they all passed, 1 otherwise.
//!
//! The lines go to stdout and, with `--receipt <file>` (or the environment variable `KORDLET_SPIKE_RECEIPT`), also to
//! that file, so a run whose stdout is lost (a headless console on Windows, a service, a container) still leaves its
//! receipt behind to copy back.
//!
//! ```text
//! kordlet-spike [--receipt <f>]  run every check
//! kordlet-spike tree-child <f>   internal: start a grandchild, write its process id to <f>, wait
//! kordlet-spike tree-grandchild  internal: wait until killed
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a tree helper waits before it gives up by itself, so a failed kill never leaves a process behind for long.
const HELPER_LIFETIME: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("tree-child") => tree_child(args.get(1).map(PathBuf::from)),
        Some("tree-grandchild") => {
            std::thread::sleep(HELPER_LIFETIME);
            ExitCode::SUCCESS
        }
        _ => match parse_receipt(&args) {
            Ok(receipt) => {
                if let Some(path) = receipt {
                    match std::fs::File::create(&path) {
                        Ok(file) => {
                            let _ = RECEIPT.set(Mutex::new(file));
                        }
                        Err(err) => {
                            eprintln!("kordlet-spike: cannot create the receipt {}: {err}", path.display());
                            return ExitCode::from(2);
                        }
                    }
                }
                run_all()
            }
            Err(err) => {
                eprintln!("kordlet-spike: {err}");
                ExitCode::from(2)
            }
        },
    }
}

/// The receipt file, when one was asked for.
static RECEIPT: OnceLock<Mutex<std::fs::File>> = OnceLock::new();

/// The receipt path from `--receipt <file>`, or else from `KORDLET_SPIKE_RECEIPT`.
fn parse_receipt(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut receipt = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--receipt" => {
                receipt = Some(PathBuf::from(iter.next().ok_or("--receipt needs a file")?));
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Ok(receipt.or_else(|| {
        std::env::var_os("KORDLET_SPIKE_RECEIPT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }))
}

/// One check: its JSON detail, or why it failed.
type Check = fn() -> Result<Value, String>;

fn run_all() -> ExitCode {
    emit(json!({
        "check": "target",
        "ok": true,
        "detail": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "family": std::env::consts::FAMILY,
            "pointer_width": usize::BITS,
            "crt_static": cfg!(target_feature = "crt-static"),
            "target_env": target_env(),
            "spike_version": env!("CARGO_PKG_VERSION"),
        }
    }));
    let checks: [(&str, Check); 5] = [
        ("sqlite", check_sqlite),
        ("tls", check_tls),
        ("host_facts", check_host_facts),
        ("process_tree", check_process_tree),
        ("clocks", check_clocks),
    ];
    let mut failed = Vec::new();
    for (name, check) in checks {
        let started = Instant::now();
        let result = check();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(detail) => emit(json!({"check": name, "ok": true, "elapsed_ms": elapsed_ms, "detail": detail})),
            Err(error) => {
                failed.push(name);
                emit(json!({"check": name, "ok": false, "elapsed_ms": elapsed_ms, "error": error}));
            }
        }
    }
    emit(json!({"check": "summary", "ok": failed.is_empty(), "failed": failed}));
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn emit(line: Value) {
    // The receipt is written first: it exists for runs whose stdout is lost, so a closed stdout must not prevent it.
    if let Some(file) = RECEIPT.get() {
        let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // Flushed per line, so a crash later in the run still leaves the earlier lines.
        if writeln!(file, "{line}").and_then(|()| file.flush()).is_err() {
            let _ = writeln!(std::io::stderr(), "kordlet-spike: cannot write the receipt");
        }
    }
    // A stdout error (a pipe closed early, as over an SSH session or a headless console) is ignored instead of
    // panicking like `println!`; the exit code stays driven by the check results.
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
}

fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        ""
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// SQLite: FTS5 and JSON1.

fn check_sqlite() -> Result<Value, String> {
    let e = |what: &str| {
        let what = what.to_string();
        move |err: rusqlite::Error| format!("{what}: {err}")
    };
    let db = rusqlite::Connection::open_in_memory().map_err(e("open"))?;
    let version: String = db
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .map_err(e("sqlite_version"))?;
    db.execute_batch(
        "CREATE VIRTUAL TABLE notes USING fts5(title, body);
         INSERT INTO notes(title, body) VALUES
           ('lease', 'a worker holds the lease until it expires'),
           ('recovery', 'the controller retries a failed step'),
           ('board', 'cards move between lanes');",
    )
    .map_err(e("fts5 setup"))?;
    let hits: Vec<String> = {
        let mut stmt = db
            .prepare("SELECT title FROM notes WHERE notes MATCH ?1 ORDER BY rank")
            .map_err(e("fts5 prepare"))?;
        stmt.query_map(["lease OR retries"], |r| r.get::<_, String>(0))
            .map_err(e("fts5 query"))?
            .collect::<Result<_, _>>()
            .map_err(e("fts5 rows"))?
    };
    if hits.len() != 2 {
        return Err(format!("fts5: expected 2 hits, got {hits:?}"));
    }
    let extracted: String = db
        .query_row(
            "SELECT json_extract(?1, '$.run.stage')",
            [r#"{"run":{"stage":"implement"}}"#],
            |r| r.get(0),
        )
        .map_err(e("json_extract"))?;
    if extracted != "implement" {
        return Err(format!("json1: json_extract returned {extracted:?}"));
    }
    let array_len: i64 = db
        .query_row("SELECT json_array_length(json_array(1, 2, 3))", [], |r| r.get(0))
        .map_err(e("json_array_length"))?;
    let options: Vec<String> = {
        let mut stmt = db.prepare("PRAGMA compile_options").map_err(e("compile_options"))?;
        stmt.query_map([], |r| r.get::<_, String>(0))
            .map_err(e("compile_options query"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e("compile_options rows"))?
            .into_iter()
            .filter(|o| o.contains("FTS5") || o.contains("JSON") || o.starts_with("THREADSAFE"))
            .collect()
    };
    Ok(json!({
        "sqlite_version": version,
        "fts5_hits": hits,
        "json_extract": extracted,
        "json_array_length": array_len,
        "compile_options": options,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------
// rustls on ring: a handshake with a server started here.

fn check_tls() -> Result<Value, String> {
    use std::io::{Read, Write};
    use std::sync::Arc;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};

    // The product installs the ring provider explicitly at start; a second install in one process is refused, which
    // is fine here.
    let installed_default = rustls::crypto::ring::default_provider().install_default().is_ok();
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).map_err(|err| format!("rcgen: {err}"))?;
    let cert_der: CertificateDer<'static> = certified.cert.der().clone();
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certified.key_pair.serialize_der()));

    let server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("server versions: {err}"))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .map_err(|err| format!("server cert: {err}"))?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der).map_err(|err| format!("root store: {err}"))?;
    let client_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("client versions: {err}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|err| format!("bind: {err}"))?;
    let addr = listener.local_addr().map_err(|err| format!("local_addr: {err}"))?;
    let server_config = Arc::new(server_config);
    let server = std::thread::spawn(move || -> Result<(), String> {
        let (tcp, _) = listener.accept().map_err(|err| format!("accept: {err}"))?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|err| err.to_string())?;
        let conn = rustls::ServerConnection::new(server_config).map_err(|err| format!("server conn: {err}"))?;
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let mut buf = [0u8; 5];
        tls.read_exact(&mut buf).map_err(|err| format!("server read: {err}"))?;
        if &buf != b"hello" {
            return Err(format!("server got {buf:?}"));
        }
        tls.write_all(b"world").map_err(|err| format!("server write: {err}"))?;
        tls.conn.send_close_notify();
        tls.flush().map_err(|err| format!("server flush: {err}"))?;
        Ok(())
    });

    let tcp = std::net::TcpStream::connect(addr).map_err(|err| format!("connect: {err}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|err| err.to_string())?;
    let name = ServerName::try_from("localhost").map_err(|err| format!("server name: {err}"))?;
    let conn =
        rustls::ClientConnection::new(Arc::new(client_config), name).map_err(|err| format!("client conn: {err}"))?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.write_all(b"hello").map_err(|err| format!("client write: {err}"))?;
    let mut buf = [0u8; 5];
    tls.read_exact(&mut buf).map_err(|err| format!("client read: {err}"))?;
    if &buf != b"world" {
        return Err(format!("client got {buf:?}"));
    }
    let version = tls.conn.protocol_version().map(|v| format!("{v:?}"));
    let suite = tls.conn.negotiated_cipher_suite().map(|s| format!("{:?}", s.suite()));
    server.join().map_err(|_| "server thread panicked".to_string())??;
    Ok(json!({
        "provider": "ring",
        "installed_default": installed_default,
        "protocol_version": version,
        "cipher_suite": suite,
        "bytes_exchanged": 10,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------
// Host facts through sysinfo.

fn check_host_facts() -> Result<Value, String> {
    use sysinfo::{Disks, System};

    let mut system = System::new();
    system.refresh_memory();
    let load = System::load_average();
    let disks = Disks::new_with_refreshed_list();
    let disk_facts: Vec<Value> = disks
        .list()
        .iter()
        .take(8)
        .map(|d| {
            json!({
                "file_system": d.file_system().to_string_lossy(),
                "total_bytes": d.total_space(),
                "available_bytes": d.available_space(),
                "removable": d.is_removable(),
            })
        })
        .collect();
    if system.total_memory() == 0 {
        return Err("total memory reads as 0".to_string());
    }
    // No disk listed is reported, not failed: a minimal container can show none, and that says nothing about the
    // target.
    // Mount points and disk names are left out on purpose: they can carry user or machine names.
    Ok(json!({
        "memory_total_bytes": system.total_memory(),
        "memory_available_bytes": system.available_memory(),
        "swap_total_bytes": system.total_swap(),
        "load_average": [load.one, load.five, load.fifteen],
        "cpu_count": System::physical_core_count(),
        "disk_count": disks.list().len(),
        "disks": disk_facts,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------
// Process tree: start a child that starts a grandchild, then kill the whole tree.

/// The helper started as the child: starts the grandchild, writes its process id to `pid_file`, then waits.
fn tree_child(pid_file: Option<PathBuf>) -> ExitCode {
    let Some(pid_file) = pid_file else {
        eprintln!("tree-child: missing the process-id file");
        return ExitCode::from(2);
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("tree-child: current_exe: {err}");
            return ExitCode::FAILURE;
        }
    };
    let grandchild = std::process::Command::new(exe)
        .arg("tree-grandchild")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn();
    let grandchild = match grandchild {
        Ok(child) => child,
        Err(err) => {
            eprintln!("tree-child: spawn: {err}");
            return ExitCode::FAILURE;
        }
    };
    let tmp = pid_file.with_extension("tmp");
    if std::fs::write(&tmp, grandchild.id().to_string())
        .and_then(|()| std::fs::rename(&tmp, &pid_file))
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    std::thread::sleep(HELPER_LIFETIME);
    ExitCode::SUCCESS
}

/// Waits for the child to report its grandchild's process id.
fn read_pid_file(path: &Path, deadline: Duration) -> Result<u32, String> {
    let started = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            return text.trim().parse().map_err(|err| format!("pid file: {err}"));
        }
        if started.elapsed() > deadline {
            return Err("the child did not report a grandchild in time".to_string());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A scratch directory removed when dropped, on every path out of a check.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Result<ScratchDir, String> {
        let dir = std::env::temp_dir().join(format!("kordlet-spike-{}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|err| format!("scratch dir: {err}"))?;
        Ok(ScratchDir(dir))
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn check_process_tree() -> Result<Value, String> {
    use std::os::unix::process::CommandExt;

    let dir = ScratchDir::new()?;
    let pid_file = dir.join("grandchild.pid");
    let exe = std::env::current_exe().map_err(|err| format!("current_exe: {err}"))?;
    let mut child = std::process::Command::new(exe)
        .arg("tree-child")
        .arg(&pid_file)
        .stdin(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|err| format!("spawn child: {err}"))?;
    let child_pid = child.id();
    let grandchild_pid = match read_pid_file(&pid_file, Duration::from_secs(10)) {
        Ok(pid) => pid,
        Err(err) => {
            // The child may already have started the grandchild without writing its pid yet: kill the whole group.
            // SAFETY: signals the process group whose leader is our own child, created above with `process_group(0)`.
            unsafe { libc::killpg(child_pid as libc::pid_t, libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };
    // SAFETY: plain libc calls with integer arguments.
    let grandchild_pgid = unsafe { libc::getpgid(grandchild_pid as libc::pid_t) };
    let same_group = grandchild_pgid == child_pid as libc::pid_t;
    // SAFETY: signals the process group whose leader is our own child, created above with `process_group(0)`.
    let rc = unsafe { libc::killpg(child_pid as libc::pid_t, libc::SIGKILL) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("killpg: {err}"));
    }
    let status = child.wait().map_err(|err| format!("wait child: {err}"))?;
    if !same_group {
        // The group kill proved nothing about the grandchild: it was not in the group (or had already exited, so
        // getpgid failed). Kill it directly so nothing is left behind, and fail the check rather than pass vacuously.
        // SAFETY: plain libc call with integer arguments.
        unsafe { libc::kill(grandchild_pid as libc::pid_t, libc::SIGKILL) };
        return Err(format!(
            "the grandchild was not in the child's process group (getpgid returned {grandchild_pgid})"
        ));
    }
    let gone_after_ms = wait_gone_posix(grandchild_pid, Duration::from_secs(5))?;
    Ok(json!({
        "method": "process_group",
        "grandchild_in_child_group": true,
        "child_signal": std::os::unix::process::ExitStatusExt::signal(&status),
        "grandchild_gone_after_ms": gone_after_ms,
    }))
}

/// Waits until `pid` no longer exists. An orphan is reaped by init, or by us when we are init (in a container), or it
/// shows as a zombie, which counts as gone.
#[cfg(unix)]
fn wait_gone_posix(pid: u32, deadline: Duration) -> Result<u64, String> {
    let started = Instant::now();
    loop {
        // SAFETY: plain libc calls with integer arguments; a null status pointer is allowed.
        unsafe {
            libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG);
        }
        // SAFETY: signal 0 only checks for existence.
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
        if !alive || is_zombie(pid) {
            return Ok(started.elapsed().as_millis() as u64);
        }
        if started.elapsed() > deadline {
            return Err(format!("grandchild still alive after {} ms", deadline.as_millis()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
        .unwrap_or(false)
}

#[cfg(windows)]
fn check_process_tree() -> Result<Value, String> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, OpenProcess, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, ResumeThread, STARTUPINFOW,
        WaitForSingleObject,
    };

    struct Owned(HANDLE);
    impl Drop for Owned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the handle was returned by a successful Win32 call and is closed once.
                unsafe { CloseHandle(self.0) };
            }
        }
    }
    let last = || std::io::Error::last_os_error().to_string();

    let dir = ScratchDir::new()?;
    let pid_file = dir.join("grandchild.pid");
    let exe = std::env::current_exe().map_err(|err| format!("current_exe: {err}"))?;

    // SAFETY: null attributes and name create an anonymous job object.
    let job = Owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) });
    if job.0.is_null() {
        return Err(format!("CreateJobObjectW: {}", last()));
    }
    // SAFETY: the structure is plain data; zeroed is a valid value.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: passes a pointer to a live structure of the size given.
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(format!("SetInformationJobObject: {}", last()));
    }

    let quote = |s: &std::ffi::OsStr| {
        let mut w: Vec<u16> = Vec::new();
        w.push(u16::from(b'"'));
        w.extend(s.encode_wide());
        w.push(u16::from(b'"'));
        w
    };
    let mut command_line: Vec<u16> = quote(exe.as_os_str());
    command_line.extend(" tree-child ".encode_utf16());
    command_line.extend(quote(pid_file.as_os_str()));
    command_line.push(0);
    let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();

    // SAFETY: plain data structures; zeroed is a valid initial value and `cb` is set as the API requires.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live buffer or structure; the command line is mutable and NUL-terminated.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            FALSE,
            CREATE_SUSPENDED | CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut info,
        )
    };
    if ok == 0 {
        return Err(format!("CreateProcessW: {}", last()));
    }
    let process = Owned(info.hProcess);
    let thread = Owned(info.hThread);
    // SAFETY: both handles are live; the child is still suspended, so nothing it starts can escape the job.
    if unsafe { AssignProcessToJobObject(job.0, process.0) } == 0 {
        let err = last();
        // SAFETY: the job holds nothing yet; terminate the suspended child directly.
        unsafe { windows_sys::Win32::System::Threading::TerminateProcess(process.0, 1) };
        return Err(format!("AssignProcessToJobObject: {err}"));
    }
    // SAFETY: the thread handle is live.
    if unsafe { ResumeThread(thread.0) } == u32::MAX {
        unsafe { TerminateJobObject(job.0, 1) };
        return Err(format!("ResumeThread: {}", last()));
    }
    let grandchild_pid = match read_pid_file(&pid_file, Duration::from_secs(10)) {
        Ok(pid) => pid,
        Err(err) => {
            // SAFETY: the job handle is live.
            unsafe { TerminateJobObject(job.0, 1) };
            return Err(err);
        }
    };
    // SAFETY: opens a handle to the grandchild for waiting, querying and a cleanup kill.
    let grandchild = Owned(unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            FALSE,
            grandchild_pid,
        )
    });
    if grandchild.0.is_null() {
        unsafe { TerminateJobObject(job.0, 1) };
        return Err(format!("OpenProcess(grandchild): {}", last()));
    }
    let mut in_job = 0;
    // SAFETY: live handles and a pointer to a local.
    let queried = unsafe { IsProcessInJob(grandchild.0, job.0, &mut in_job) } != 0;
    if !queried || in_job == 0 {
        let err = if queried { "no".to_string() } else { last() };
        // SAFETY: the job handle is live; the grandchild is killed directly since the job may not hold it.
        unsafe {
            TerminateJobObject(job.0, 1);
            windows_sys::Win32::System::Threading::TerminateProcess(grandchild.0, 1);
        }
        return Err(format!("the grandchild is not in the job (IsProcessInJob: {err})"));
    }

    let started = Instant::now();
    // SAFETY: the job handle is live.
    if unsafe { TerminateJobObject(job.0, 137) } == 0 {
        return Err(format!("TerminateJobObject: {}", last()));
    }
    // SAFETY: live handles.
    let child_done = unsafe { WaitForSingleObject(process.0, 5000) } == WAIT_OBJECT_0;
    let grandchild_done = unsafe { WaitForSingleObject(grandchild.0, 5000) } == WAIT_OBJECT_0;
    let gone_after_ms = started.elapsed().as_millis() as u64;
    if !child_done || !grandchild_done {
        return Err(format!(
            "tree still alive: child_done={child_done} grandchild_done={grandchild_done}"
        ));
    }
    Ok(json!({
        "method": "job_object",
        "created_suspended": true,
        "grandchild_in_job": true,
        "grandchild_gone_after_ms": gone_after_ms,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------
// Clocks: the sleep-counting clock and the awake-only clock, in microseconds.

#[cfg(unix)]
fn clock_us(id: libc::clockid_t) -> Result<u64, String> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writes into a local timespec.
    if unsafe { libc::clock_gettime(id, &mut ts) } != 0 {
        return Err(format!("clock_gettime({id}): {}", std::io::Error::last_os_error()));
    }
    Ok(ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000)
}

#[cfg(target_vendor = "apple")]
fn clock_pair() -> Result<(u64, u64, &'static str, &'static str), String> {
    // On Darwin CLOCK_MONOTONIC is mach_continuous_time (counts sleep); CLOCK_UPTIME_RAW is mach_absolute_time.
    Ok((
        clock_us(libc::CLOCK_MONOTONIC)?,
        clock_us(libc::CLOCK_UPTIME_RAW)?,
        "CLOCK_MONOTONIC (mach_continuous_time)",
        "CLOCK_UPTIME_RAW (mach_absolute_time)",
    ))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn clock_pair() -> Result<(u64, u64, &'static str, &'static str), String> {
    Ok((
        clock_us(libc::CLOCK_BOOTTIME)?,
        clock_us(libc::CLOCK_MONOTONIC)?,
        "CLOCK_BOOTTIME",
        "CLOCK_MONOTONIC",
    ))
}

#[cfg(windows)]
fn clock_pair() -> Result<(u64, u64, &'static str, &'static str), String> {
    use windows_sys::Win32::System::WindowsProgramming::{QueryInterruptTime, QueryUnbiasedInterruptTime};
    let mut continuous = 0u64;
    let mut awake = 0u64;
    // SAFETY: both write into locals; the values are in 100 ns units.
    unsafe { QueryInterruptTime(&mut continuous) };
    if unsafe { QueryUnbiasedInterruptTime(&mut awake) } == 0 {
        return Err(format!(
            "QueryUnbiasedInterruptTime: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok((
        continuous / 10,
        awake / 10,
        "QueryInterruptTime",
        "QueryUnbiasedInterruptTime",
    ))
}

fn check_clocks() -> Result<Value, String> {
    let (c1, a1, continuous_source, awake_source) = clock_pair()?;
    let (c2, a2, _, _) = clock_pair()?;
    if c2 < c1 || a2 < a1 {
        return Err(format!(
            "a clock went backwards: continuous {c1}->{c2}, awake {a1}->{a2}"
        ));
    }
    if c1 == 0 || a1 == 0 {
        return Err("a clock reads 0".to_string());
    }
    Ok(json!({
        "continuous_source": continuous_source,
        "awake_source": awake_source,
        "continuous_us": c2,
        "awake_us": a2,
        // Time spent asleep since boot, as far as the two clocks can tell; 0 on a machine that never slept.
        "slept_us": c2.saturating_sub(a2),
    }))
}
