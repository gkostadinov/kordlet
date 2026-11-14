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
//! controller_url = "https://controller.example:8443"   # where `controller` mode sends verbs (P9-03)
//! token_file = "/path/to/local/private/worker.token"  # this machine's token for it (owner-only file)
//! authority = true   # the controller holds the hub (stage H4); off by default, read like `index`
//! ```
//!
//! **Backends.** The shim says where a verb is served (`KORDLET_HUB_BACKEND`): `file` (or unset) runs it on the
//! tree; `controller` sends it to the controller's hub endpoint and prints its answer. When that answer cannot be
//! had (no endpoint or token configured, a token file others can read, the controller unreachable or refusing),
//! the call prints why and exits 75, "nothing was done": the shim then runs a read or append verb on the original
//! code and fails an exclusive one with exit 3.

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
    /// The controller's base URL for `controller` mode.
    pub controller_url: Option<String>,
    /// The file holding this machine's token for the controller (owner-only).
    pub token_file: Option<PathBuf>,
    /// Whether the controller holds the hub (stage H4): it serves the verbs, mirrors the share and imports legacy
    /// writes. Off unless asked for; read only like `index`.
    pub authority: bool,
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
                "authority" => c.authority = v.as_bool().ok_or("`authority` must be true or false")?,
                "controller_url" => {
                    let url = text()?;
                    if !(url.starts_with("https://") || url.starts_with("http://")) {
                        return Err("`controller_url` is an http or https URL".into());
                    }
                    c.controller_url = Some(url);
                }
                "token_file" => c.token_file = Some(PathBuf::from(text()?)),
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

/// What the reference prints for a verb that failed.
pub(crate) fn error_output(error: &HubError, command: &str, warnings: &[Json]) -> Output {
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

/// What the reference prints for a verb that answered.
pub(crate) fn reply_output(reply: &crate::backend::Reply) -> Output {
    Output {
        code: 0,
        stdout: format!("{}\n", reply.value.pretty()),
        stderr: reply
            .warnings
            .iter()
            .map(|w| format!("{}\n", w.compact_ascii()))
            .collect(),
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
        Ok(reply) => reply_output(&reply),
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

/// Where a verb is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    File,
    Controller,
    /// A value that is neither, or not text: never the file backend by accident.
    Refused,
}

/// Where the verb is served, as the shim says (`KORDLET_HUB_BACKEND`): `file` (the default when unset) or
/// `controller`.
pub fn route(backend: Option<&std::ffi::OsStr>) -> Route {
    match backend.map(|b| b.to_str()) {
        None | Some(Some("" | "file")) => Route::File,
        Some(Some("controller")) => Route::Controller,
        Some(_) => Route::Refused,
    }
}

/// Exit 3 with the reference's fixed message: the channel did not answer, and what the call did is not known.
pub fn unavailable() -> Output {
    Output {
        code: 3,
        stdout: String::new(),
        stderr: format!("{}\n", obj(vec![("error", s(UNAVAILABLE))]).compact_ascii()),
    }
}

/// Exit 75 with the reason: nothing was done (the shim's fallback rule applies).
pub fn nothing_done(reason: &str) -> Output {
    Output {
        code: crate::shim::NOTHING_DONE,
        stdout: String::new(),
        stderr: format!(
            "{}\n",
            obj(vec![("error", s(&format!("{reason}; nothing was done")))]).compact_ascii()
        ),
    }
}

/// What a route answers without running anything: `None` for the file backend, exit 75 otherwise.
pub fn backend_output(backend: Option<&std::ffi::OsStr>) -> Option<Output> {
    match route(backend) {
        Route::File => None,
        _ => Some(nothing_done("The controller's hub backend cannot be reached")),
    }
}

/// Reads the token file: it must exist, be readable by its owner only (on Unix) and hold one token.
pub fn read_token(path: &Path) -> Result<String, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path).map_err(|_| "the token file cannot be read".to_string())?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("the token file is readable by others".into());
        }
    }
    let text = std::fs::read_to_string(path).map_err(|_| "the token file cannot be read".to_string())?;
    let token = text.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err("the token file does not hold one token".into());
    }
    Ok(token.to_string())
}

/// Plain HTTP is allowed only to the host and port of an `http://` URL the configuration names.
pub fn http_host(url: &str) -> Option<(String, Option<u16>)> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (host, after) = v6.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        },
    };
    Some((host.to_string(), port.and_then(|p| p.parse().ok())))
}

/// Sends one call to the controller and returns its answer, or exit 75 when there is none.
pub fn run_controller(
    config: &HubConfig,
    root: Option<&str>,
    machine: Option<&str>,
    argv: &[String],
    grant: &kordlet_net::LiveGrant,
) -> Output {
    let root = root.map(str::to_string).or_else(|| config.root.clone());
    let machine = machine.map(str::to_string).or_else(|| config.machine.clone());
    let (Some(root), Some(machine)) = (root, machine) else {
        // The usage error, as the file backend prints it; nothing is sent.
        return run(config, None, None, argv);
    };
    let (Some(url), Some(token_file)) = (&config.controller_url, &config.token_file) else {
        return nothing_done("No controller endpoint is configured for the hub");
    };
    let token = match read_token(token_file) {
        Ok(t) => t,
        Err(e) => return nothing_done(&format!("The hub token cannot be used: {e}")),
    };
    let bound = config.bound.unwrap_or(BOUND);
    let remote = crate::controller_backend::Remote {
        url: url.clone(),
        token,
        allow_http: http_host(url),
        timeout: bound.saturating_sub(Duration::from_secs(2)).max(Duration::from_secs(1)),
    };
    let request = crate::controller_backend::VerbRequest {
        machine,
        root,
        host: crate::fs::registry::hostname(),
        argv: argv.to_vec(),
    };
    match crate::controller_backend::call_remote(grant, &remote, &request) {
        Ok(answer) => Output {
            code: answer.code,
            stdout: answer.stdout,
            stderr: answer.stderr,
        },
        Err(crate::controller_backend::RemoteError::NothingSent(_)) => {
            nothing_done("The controller's hub backend cannot be reached")
        }
        // The verb may have been recorded: never "nothing done", so the shim does not run it a second time.
        Err(crate::controller_backend::RemoteError::Unknown(_)) => unavailable(),
    }
}

/// The CLI entry: prints what the call prints and returns its exit code.
pub fn main(config: &HubConfig, root: Option<&str>, machine: Option<&str>, argv: &[String]) -> i32 {
    main_with(config, root, machine, argv, None)
}

/// The CLI entry with the grant `controller` mode sends under (issued by the `kordlet hub` entry point).
pub fn main_with(
    config: &HubConfig,
    root: Option<&str>,
    machine: Option<&str>,
    argv: &[String],
    grant: Option<&kordlet_net::LiveGrant>,
) -> i32 {
    use std::io::Write;
    if argv.first().map(String::as_str) == Some("transcripts") {
        return transcripts(config, &argv[1..]);
    }
    let backend = std::env::var_os("KORDLET_HUB_BACKEND");
    let out = match (route(backend.as_deref()), grant) {
        (Route::File, _) => run(config, root, machine, argv),
        (Route::Controller, Some(grant)) => run_controller(config, root, machine, argv, grant),
        _ => nothing_done("The controller's hub backend cannot be reached"),
    };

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
    fn controller_mode_answers_75_unless_it_has_an_answer_from_the_controller() {
        let c = HubConfig::from_toml(
            "controller_url = \"http://127.0.0.1:1\"\ntoken_file = \"/nonexistent/token\"\nauthority = true\n",
        )
        .unwrap();
        assert!(c.authority);
        assert!(!HubConfig::default().authority, "off unless asked for");
        assert!(HubConfig::from_toml("controller_url = \"ftp://h\"\n").is_err());
        assert_eq!(
            http_host("http://127.0.0.1:8080/x"),
            Some(("127.0.0.1".to_string(), Some(8080)))
        );
        assert_eq!(http_host("http://[::1]:9/"), Some(("::1".to_string(), Some(9))));
        assert_eq!(
            http_host("https://controller.example/"),
            None,
            "https needs no exception"
        );
        assert_eq!(route(Some(std::ffi::OsStr::new("controller"))), Route::Controller);

        let tmp = tempfile::tempdir().unwrap();
        let token = tmp.path().join("token");
        std::fs::write(&token, "worker-token-0123456789\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_token(&token).is_err(), "a token others can read is not used");
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(read_token(&token).unwrap(), "worker-token-0123456789");

        let grant = kordlet_testkit::sut::test_grant();
        let argv = vec!["agents".to_string()];
        let unconfigured = run_controller(&HubConfig::default(), Some("/hub"), Some("m1"), &argv, &grant);
        assert_eq!(unconfigured.code, crate::shim::NOTHING_DONE);
        let unreachable = HubConfig {
            token_file: Some(token),
            bound: Some(Duration::from_secs(3)),
            ..c
        };
        let out = run_controller(&unreachable, Some("/hub"), Some("m1"), &argv, &grant);
        assert_eq!(out.code, crate::shim::NOTHING_DONE, "{out:?}");
        assert!(out.stderr.contains("nothing was done"));
        assert!(out.stdout.is_empty());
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
