//! Trap listeners: loopback endpoints that record every connection made to them, so a test can prove that no
//! socket was opened (a disabled router, a missing grant).
//!
//! Rule R7 lets only `kordlet-net` bind sockets, and its listeners are not built yet, so a trap is a small child
//! process (the Python interpreter conformance already needs) that binds `127.0.0.1:0`, reports its port on its
//! first line and appends one line per connection to a log file. The test kit only reads that file.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::scenario::python_executable;

const TRAP_SERVER: &str = r#"
import json, socket, sys, threading
log = sys.argv[1]
server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(("127.0.0.1", 0))
server.listen(16)
print(json.dumps({"port": server.getsockname()[1]}), flush=True)
lock = threading.Lock()
def handle(conn):
    try:
        conn.settimeout(2)
        first = b""
        try:
            first = conn.recv(65536)
        except OSError:
            pass
        with lock, open(log, "a", encoding="utf-8") as out:
            out.write(json.dumps({"bytes": len(first)}) + "\n")
    finally:
        conn.close()
while True:
    conn, _ = server.accept()
    threading.Thread(target=handle, args=(conn,), daemon=True).start()
"#;

/// A child process serving one small loopback server.
pub(crate) struct PythonServer {
    child: Child,
    port: u16,
}

impl PythonServer {
    /// Writes `code` to `<dir>/<name>.py`, starts it with `args` and reads the port from its first line.
    pub(crate) fn start(dir: &Path, name: &str, code: &str, args: &[&str]) -> std::io::Result<PythonServer> {
        std::fs::create_dir_all(dir)?;
        let script = dir.join(format!("{name}.py"));
        std::fs::write(&script, code)?;
        let log = std::fs::File::create(dir.join(format!("{name}.stderr")))?;
        let mut child = Command::new(python_executable())
            .arg(&script)
            .args(args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log))
            .spawn()?;
        let stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line)?;
        let port = serde_json::from_str::<serde_json::Value>(&line)
            .ok()
            .and_then(|v| v["port"].as_u64())
            .and_then(|p| u16::try_from(p).ok());
        match port {
            Some(port) => Ok(PythonServer { child, port }),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                Err(std::io::Error::other(format!("{name} did not report a port")))
            }
        }
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PythonServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A loopback listener that counts connections.
pub struct Trap {
    server: PythonServer,
    log: PathBuf,
}

impl Trap {
    /// Starts a trap; its files live in `dir`.
    pub fn start(dir: &Path) -> std::io::Result<Trap> {
        let log = dir.join("trap-hits.jsonl");
        std::fs::create_dir_all(dir)?;
        std::fs::write(&log, "")?;
        let server = PythonServer::start(dir, "trap", TRAP_SERVER, &[&log.to_string_lossy()])?;
        Ok(Trap { server, log })
    }

    /// The address to point the code under test at.
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.server.port()))
    }

    /// An `http://` URL with the given path.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr())
    }

    /// How many connections the trap has seen.
    pub fn hits(&self) -> usize {
        std::fs::read_to_string(&self.log)
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trap_starts_without_hits() {
        let dir = tempfile::tempdir().expect("temp dir");
        let Ok(trap) = Trap::start(dir.path()) else {
            eprintln!("python3 is not available; skipping");
            return;
        };
        assert_eq!(trap.hits(), 0);
        assert!(trap.url("/x").starts_with("http://127.0.0.1:"));
    }
}
