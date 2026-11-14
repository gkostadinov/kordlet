//! `kordlet hub [--root <dir>] [--machine <id>] <verb> ...`: the hub-v1 verb CLI (`BUILD_PLAN` P9-01).
//!
//! The reference's contract (R:agent-hub section 9): pretty JSON (`indent=2`) on stdout and exit 0; `{"error",
//! "command"}` on stderr and exit 2 (a held lock adds `holder`, `since`, `stale`); exit 3 with the fixed
//! "unavailable" message when the whole call takes longer than the bound (20 s); warnings on stderr before the
//! result. `--root` and `--machine` fall back to the configuration, and so does the expected channel id, which is
//! never a value from the repository. The private `transcripts` verb runs the configured local command with its
//! arguments untouched, under the same bound.
//!
//! The configuration is TOML at `$KORDLET_HUB_CONFIG`, else `~/.config/kordlet/hub.toml`:
//!
//! ```toml
//! root = "/path/to/the/hub"
//! machine = "laptop"
//! channel_id = "<the id in the tree's channel.json>"
//! state_dir = "/path/to/local/private/state"   # the read index; optional
//! transcripts = ["/usr/bin/python3", "/path/to/transcript_client.py"]   # optional
//! index = true    # the controller indexes the hub read-only (P9-02); off by default, and read by the
//!                 # controller only from the file its environment names in KORDLET_HUB_CONFIG
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::backend::{FsBackend, HubBackend};
use crate::fs::layout::{HubError, Json, obj, s};
use crate::verbs;

/// The whole-call bound of the reference's launcher.
pub const BOUND: Duration = Duration::from_secs(20);
/// What a call that hit the bound prints (as JSON, on stderr) with exit 3.
pub const UNAVAILABLE: &str =
    "Agent channel unavailable after 20 seconds. Continue independent work; do not create a local queue.";

/// The hub configuration of this machine.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HubConfig {
    pub root: Option<String>,
    pub machine: Option<String>,
    /// The `channel_id` the tree's `channel.json` must hold.
    pub channel_id: Option<String>,
    /// Where the read index lives (local, private).
    pub state_dir: Option<PathBuf>,
    /// The argv of the private transcript client.
    pub transcripts: Vec<String>,
    /// The whole-call bound; [`BOUND`] when not set.
    pub bound: Option<Duration>,
    /// Whether the controller indexes the hub read-only for mission control (`index = true`). Off unless asked for;
    /// the controller reads it only from a file its environment names (`KORDLET_HUB_CONFIG`), never from `$HOME`.
    pub index: bool,
}

impl HubConfig {
    /// Reads the TOML configuration.
    pub fn from_toml(text: &str) -> Result<HubConfig, String> {
        let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.message().to_string())?;
        let mut c = HubConfig::default();
        for (k, v) in &table {
            let text = || {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("`{k}` must be a string"))
            };
            match k.as_str() {
                "root" => c.root = Some(text()?),
                "machine" => c.machine = Some(text()?),
                "channel_id" => c.channel_id = Some(text()?),
                "state_dir" => c.state_dir = Some(PathBuf::from(text()?)),
                "transcripts" => {
                    c.transcripts = v
                        .as_array()
                        .and_then(|a| a.iter().map(|x| x.as_str().map(str::to_string)).collect())
                        .ok_or("`transcripts` must be a list of strings")?;
                }
                "index" => c.index = v.as_bool().ok_or("`index` must be true or false")?,
                "bound_s" => {
                    let s = v
                        .as_integer()
                        .filter(|s| (1..=600).contains(s))
                        .ok_or("`bound_s` is 1 to 600")?;
                    c.bound = Some(Duration::from_secs(s.unsigned_abs()));
                }
                other => return Err(format!("unknown key `{other}`")),
            }
        }
        Ok(c)
    }

    /// The configuration file of this machine, if any.
    pub fn locate() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("KORDLET_HUB_CONFIG") {
            return Some(PathBuf::from(p));
        }
        std::env::var_os("HOME").map(|h| Path::new(&h).join(".config/kordlet/hub.toml"))
    }

    /// Loads the configuration file; a missing file is the empty configuration.
    pub fn load(path: Option<&Path>) -> Result<HubConfig, String> {
        match path.map(std::fs::read_to_string) {
            Some(Ok(text)) => HubConfig::from_toml(&text),
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(HubConfig::default()),
            Some(Err(e)) => Err(e.to_string()),
            None => Ok(HubConfig::default()),
        }
    }
}

/// What one call printed and returned.
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn error_output(error: &HubError, command: &str, warnings: &[Json]) -> Output {
    let mut stderr: String = warnings.iter().map(|w| format!("{}\n", w.compact_ascii())).collect();
    if let HubError::Type(msg) = error {
        stderr.push_str(&format!("TypeError: {msg}\n"));
        return Output {
            code: 1,
            stdout: String::new(),
            stderr,
        };
    }
    let mut doc = obj(vec![("error", s(&error.to_string())), ("command", s(command))]);
    if let (
        HubError::Held {
            holder, since, stale, ..
        },
        Some(o),
    ) = (error, doc.as_obj_mut())
    {
        o.set("holder", holder.clone());
        o.set("since", since.clone());
        o.set("stale", Json::Bool(*stale));
    }
    stderr.push_str(&doc.compact_ascii());
    stderr.push('\n');
    Output {
        code: 2,
        stdout: String::new(),
        stderr,
    }
}

/// Runs one verb against the file backend, without the bound.
pub fn run_unbounded(config: &HubConfig, root: &str, machine: &str, verb: &verbs::Verb) -> Output {
    let command = verb.name();
    let mut hub = match FsBackend::open(root, machine, config.channel_id.as_deref(), config.state_dir.as_deref()) {
        Ok(h) => h,
        Err(e) => return error_output(&e, command, &[]),
    };
    match hub.run(verb) {
        Ok(reply) => Output {
            code: 0,
            stdout: format!("{}\n", reply.value.pretty()),
            stderr: reply
                .warnings
                .iter()
                .map(|w| format!("{}\n", w.compact_ascii()))
                .collect(),
        },
        Err(e) => {
            let warnings = std::mem::take(&mut hub.warnings);
            error_output(&e, command, &warnings)
        }
    }
}

/// Runs one call (`argv` is the verb and its flags) and returns what it prints. `transcripts` is not handled here
/// (see [`main`]).
pub fn run(config: &HubConfig, root: Option<&str>, machine: Option<&str>, argv: &[String]) -> Output {
    let verb = match verbs::parse(argv) {
        Ok(v) => v,
        Err(e) if e.help => {
            return Output {
                code: 0,
                stdout: e.text(),
                stderr: String::new(),
            };
        }
        Err(e) => {
            return Output {
                code: 2,
                stdout: String::new(),
                stderr: e.text(),
            };
        }
    };
    let root = root.map(str::to_string).or_else(|| config.root.clone());
    let machine = machine.map(str::to_string).or_else(|| config.machine.clone());
    let missing: Vec<&str> = [("--root", root.is_none()), ("--machine", machine.is_none())]
        .into_iter()
        .filter(|(_, m)| *m)
        .map(|(n, _)| n)
        .collect();
    let (Some(root), Some(machine)) = (root, machine) else {
        return Output {
            code: 2,
            stdout: String::new(),
            stderr: format!(
                "usage: kordlet hub [--root ROOT] [--machine MACHINE] <verb> ...\nkordlet hub: error: the following arguments are required: {}\n",
                missing.join(", ")
            ),
        };
    };
    // The whole call is bounded: a hung share must not hang the caller. When the bound runs out the call is
    // cancelled, so whatever it has not written yet is never written after the caller was told "unavailable".
    let bound = config.bound.unwrap_or(BOUND);
    let (tx, rx) = std::sync::mpsc::channel();
    let config = config.clone();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = cancel.clone();
    let command = verb.name();
    std::thread::spawn(move || {
        crate::fs::layout::set_cancel(Some(flag));
        let _ = tx.send(run_unbounded(&config, &root, &machine, &verb));
    });
    match rx.recv_timeout(bound) {
        Ok(out) => out,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            Output {
                code: 3,
                stdout: String::new(),
                stderr: format!("{}\n", obj(vec![("error", s(UNAVAILABLE))]).compact_ascii()),
            }
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Output {
            code: 1,
            stdout: String::new(),
            stderr: format!(
                "{}\n",
                obj(vec![
                    ("error", s("internal error: the verb stopped without an answer")),
                    ("command", s(command))
                ])
                .compact_ascii()
            ),
        },
    }
}

/// Runs the private transcript client with the arguments untouched, its output passed through, under the bound.
pub fn transcripts(config: &HubConfig, args: &[String]) -> i32 {
    let Some((program, fixed)) = config.transcripts.split_first() else {
        let doc = obj(vec![
            ("error", s("No transcript client is configured")),
            ("command", s("transcripts")),
        ]);
        eprintln!("{}", doc.compact_ascii());
        return 2;
    };
    let mut child = match std::process::Command::new(program).args(fixed).args(args).spawn() {
        Ok(c) => c,
        Err(e) => {
            let doc = obj(vec![("error", s(&e.to_string())), ("command", s("transcripts"))]);
            eprintln!("{}", doc.compact_ascii());
            return 2;
        }
    };
    let deadline = Instant::now() + config.bound.unwrap_or(BOUND);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code().unwrap_or(1),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("{}", obj(vec![("error", s(UNAVAILABLE))]).compact_ascii());
                return 3;
            }
        }
    }
}

/// Where the verb is served, as the shim says (`KORDLET_HUB_BACKEND`): `file` (the default when unset) or
/// `controller`. The controller backend is not served by this build, so `controller` answers exit 75 (the shim's
/// "nothing was done": a read or append verb then runs the original code, an exclusive one exits 3). A value that is
/// neither, or not text, fails the same way: never the file backend by accident.
pub fn backend_output(backend: Option<&std::ffi::OsStr>) -> Option<Output> {
    match backend.map(|b| b.to_str()) {
        None => None,
        Some(Some("" | "file")) => None,
        Some(_) => Some(Output {
            code: crate::shim::NOTHING_DONE,
            stdout: String::new(),
            stderr: format!(
                "{}\n",
                obj(vec![(
                    "error",
                    s("The controller's hub backend cannot be reached; nothing was done")
                )])
                .compact_ascii()
            ),
        }),
    }
}

/// The CLI entry: prints what the call prints and returns its exit code.
pub fn main(config: &HubConfig, root: Option<&str>, machine: Option<&str>, argv: &[String]) -> i32 {
    use std::io::Write;
    if argv.first().map(String::as_str) == Some("transcripts") {
        return transcripts(config, &argv[1..]);
    }
    let backend = std::env::var_os("KORDLET_HUB_BACKEND");
    let out = backend_output(backend.as_deref()).unwrap_or_else(|| run(config, root, machine, argv));
    let _ = std::io::stderr().write_all(out.stderr.as_bytes());
    let _ = std::io::stdout().write_all(out.stdout.as_bytes());
    out.code
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configuration_names_the_channel_and_rejects_unknown_keys() {
        let c = HubConfig::from_toml(
            "root = \"/hub\"\nmachine = \"laptop\"\nchannel_id = \"example-v1\"\ntranscripts = [\"py\", \"client.py\"]\nbound_s = 5\nindex = true\n",
        )
        .unwrap();
        assert_eq!(c.channel_id.as_deref(), Some("example-v1"));
        assert_eq!(c.bound, Some(Duration::from_secs(5)));
        assert!(c.index);
        assert!(
            !HubConfig::from_toml("root = \"/hub\"\n").unwrap().index,
            "off unless asked for"
        );
        assert!(HubConfig::from_toml("nope = 1\n").is_err());
        assert_eq!(
            HubConfig::load(Some(Path::new("/nonexistent/hub.toml"))).unwrap(),
            HubConfig::default()
        );
    }

    #[test]
    fn a_tree_without_the_configured_channel_is_refused_and_nothing_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("channel.json"), "{\"channel_id\": \"other\"}\n").unwrap();
        let root = tmp.path().to_string_lossy().into_owned();
        let argv = vec!["register".to_string()];
        for channel in [None, Some("example-v1".to_string())] {
            let config = HubConfig {
                channel_id: channel,
                ..HubConfig::default()
            };
            let out = run(&config, Some(&root), Some("laptop"), &argv);
            assert_eq!(out.code, 2);
            assert_eq!(
                out.stderr,
                "{\"error\": \"Shared channel unavailable or wrong mount; refusing a local shadow queue\", \"command\": \"register\"}\n"
            );
        }
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1, "nothing was created");
        let out = run(&HubConfig::default(), None, Some("laptop"), &argv);
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains("required: --root"));
    }

    #[test]
    fn the_controller_backend_does_nothing_until_it_is_served() {
        use std::ffi::OsStr;
        assert_eq!(backend_output(None), None);
        assert_eq!(backend_output(Some(OsStr::new("file"))), None);
        let out = backend_output(Some(OsStr::new("controller"))).unwrap();
        assert_eq!(out.code, crate::shim::NOTHING_DONE);
        assert!(out.stderr.contains("nothing was done"));
        assert!(
            backend_output(Some(OsStr::new("anything else"))).is_some(),
            "an unknown backend is not the file backend"
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(
                backend_output(Some(OsStr::from_bytes(b"\xff"))).is_some(),
                "nor is a value that is not text"
            );
        }
    }

    #[test]
    fn a_call_that_hits_the_bound_reports_unavailable_and_writes_nothing_afterwards() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("channel.json"), "{\"channel_id\": \"example-v1\"}\n").unwrap();
        for d in ["registry", "messages"] {
            std::fs::create_dir(root.join(d)).unwrap();
        }
        std::fs::write(
            root.join("registry/a1.json"),
            "{\"id\": \"a1\", \"machine\": \"m1\", \"heartbeat_at\": \"2026-01-01T00:00:00+00:00\", \"status\": \"active\"}\n",
        )
        .unwrap();
        // Another client holds the messages lock for longer than the bound.
        std::fs::create_dir(root.join("messages/.mutation")).unwrap();
        let config = HubConfig {
            channel_id: Some("example-v1".into()),
            bound: Some(Duration::from_secs(1)),
            ..HubConfig::default()
        };
        let argv: Vec<String> = ["send", "--agent", "a1", "--to", "all", "--text", "hi"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let started = Instant::now();
        let out = run(&config, Some(&root.to_string_lossy()), Some("m1"), &argv);
        assert_eq!(out.code, 3);
        assert!(out.stderr.contains("Agent channel unavailable"));
        assert!(started.elapsed() < Duration::from_secs(3));
        // The other client lets go: the cancelled call must not publish now.
        std::fs::remove_dir(root.join("messages/.mutation")).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let left: Vec<_> = std::fs::read_dir(root.join("messages"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
