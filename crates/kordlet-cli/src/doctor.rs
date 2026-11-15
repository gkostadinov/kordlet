//! `kordlet doctor`: checks the installation and the configuration.
//!
//! `kordlet doctor --config kordlet.toml` reads the configuration under the strict schema and then looks at the
//! machine: the data directory (local disk, free space against the floor), the admin socket path, the listeners, every
//! secret file the configuration refers to (a regular file, private, one line of 20 to 8,192 characters), passkeys, the
//! enrolled projects, the model providers that would send a key over plain HTTP, and the tools workers use (`git`,
//! `codex`, `claude`). It changes nothing and binds nothing.
//!
//! Each check is `ok`, `warn` or `fail`. A thing that is simply not set up yet (a secret file that does not exist, a
//! data directory that is not created, a tool that is not installed) is a warning, so the command can be run before an
//! installation is finished; a thing that is there and wrong (a secret file that others can read, a journal on a
//! network disk, free space under the floor, a listener the controller would refuse) is a failure. The exit code is 1
//! when any check failed, and with `--strict` also when any warned. Nothing printed names a secret's value or a value
//! from the configuration. v1's `doctor` (`swarmhub/__main__.py:117-132`) probed the same tools and credentials.

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_net::LiveGrant;
use kordlet_proc::run::{CollectSink, Runner, SystemRunner};
use kordlet_proc::{BoundedCommand, CancelToken, FsKind};
use serde_json::{Value, json};

use crate::admin::preflight::FreeProbe;
use crate::config::{Kordlet, SecretKind, SecretRef};

/// The longest a tool's `--version` may take, as v1's doctor allowed.
const PROBE_DEADLINE: Duration = Duration::from_secs(15);
/// The longest a Unix socket path can be on the platforms we run on (macOS allows 104 bytes including the NUL).
const SOCKET_PATH_MAX: usize = 100;

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Warn => "warn",
            Status::Fail => "fail",
        }
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
}

fn check(name: impl Into<String>, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name: name.into(),
        status,
        detail: detail.into(),
    }
}

/// What a tool probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tool {
    /// It ran; the first line of its version output.
    Found(String),
    /// It could not be started.
    Missing,
    /// It started and did not report a version.
    Broken(String),
}

/// Answers what kind of filesystem holds a path.
pub type FsKindProbe = Box<dyn Fn(&Path) -> io::Result<FsKind>>;

/// What the checks ask of the machine, so a test can answer instead of the real one.
pub struct Machine {
    pub free: FreeProbe,
    pub fs_kind: FsKindProbe,
    pub tool: Box<dyn Fn(&str) -> Tool>,
}

impl Machine {
    /// The real machine.
    pub fn system() -> Machine {
        Machine {
            free: Box::new(kordlet_proc::sysfacts::free_disk),
            fs_kind: Box::new(kordlet_proc::fs_kind),
            tool: Box::new(|name| probe_tool(&SystemRunner, name)),
        }
    }
}

/// Runs `<name> --version` with `runner`.
pub fn probe_tool(runner: &dyn Runner, name: &str) -> Tool {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let command = BoundedCommand::new([name, "--version"], cwd, PROBE_DEADLINE);
    let mut sink = CollectSink::default();
    match runner.run(&command, &mut sink, &CancelToken::new()) {
        Ok(result) if result.success() => {
            let text = String::from_utf8_lossy(&sink.stdout);
            let line = text.lines().next().unwrap_or("").trim();
            Tool::Found(line.chars().take(160).collect())
        }
        Ok(result) => Tool::Broken(match (result.exit_code, result.timed_out) {
            (_, true) => "it did not answer in time".to_string(),
            (Some(code), _) => format!("it exited with {code}"),
            (None, _) => "it was stopped".to_string(),
        }),
        Err(_) => Tool::Missing,
    }
}

fn nearest_existing(path: &Path) -> PathBuf {
    let mut at = path;
    while !at.exists() {
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => at = parent,
            _ => return PathBuf::from("."),
        }
    }
    at.to_path_buf()
}

fn secret_check(grant: &LiveGrant, secret: &SecretRef) -> Check {
    let name = format!("secret {}", secret.key);
    let meta = match std::fs::symlink_metadata(&secret.path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return check(name, Status::Warn, "not created yet");
        }
        Err(e) => return check(name, Status::Fail, format!("cannot be inspected ({})", e.kind())),
    };
    match secret.kind {
        SecretKind::Token => match kordlet_secrets::file::read_file(grant, &secret.path) {
            Ok(_) => check(name, Status::Ok, "private, one line, usable"),
            Err(e) => check(name, Status::Fail, e.to_string()),
        },
        SecretKind::Certificate | SecretKind::PrivateKey => {
            if !meta.is_file() {
                return check(name, Status::Fail, "must be a regular file");
            }
            #[cfg(unix)]
            if secret.kind == SecretKind::PrivateKey {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o077 != 0 {
                    return check(
                        name,
                        Status::Fail,
                        "the private key must not be readable by others (chmod 600)",
                    );
                }
            }
            check(name, Status::Ok, "present")
        }
    }
}

/// Every finding for a configuration file on a machine.
pub fn diagnose(path: &Path, machine: &Machine) -> Vec<Check> {
    let mut out = Vec::new();
    let config = match Kordlet::load(path) {
        Ok(config) => {
            out.push(check("config", Status::Ok, "read under the strict schema"));
            config
        }
        Err(e) => {
            out.push(check("config", Status::Fail, e.to_string()));
            return out;
        }
    };
    if !config.passthrough.is_empty() {
        out.push(check(
            "passthrough",
            Status::Warn,
            format!(
                "{} key(s) are kept under [passthrough] and not read: {}",
                config.passthrough.len(),
                config.passthrough.join(", ")
            ),
        ));
    }
    if !config.unknown_flags.is_empty() {
        out.push(check(
            "flags",
            Status::Warn,
            format!(
                "{} flag(s) are not known to this release and are ignored: {}",
                config.unknown_flags.len(),
                config.unknown_flags.join(", ")
            ),
        ));
    }
    // A key sent over plain HTTP crosses the wire readable; the schema allows it (`allow_http`) for a trusted
    // network, so it is a warning, not a failure.
    if let Ok(providers) =
        kordlet_exec::apiloop::transport::ApiProviders::from_section(config.domain_config().get("model_providers"))
    {
        for (id, provider) in &providers.providers {
            if provider.key_file.is_some() && provider.allow_http.is_some() {
                out.push(check(
                    format!("model provider {id}"),
                    Status::Warn,
                    "sends its key in cleartext over plain HTTP (allow_http with a key_file)",
                ));
            }
        }
    }
    let data = &config.server.data_dir;
    out.push(match (machine.fs_kind)(data) {
        Ok(FsKind::Local) if data.is_dir() => check("data directory", Status::Ok, "a directory on a local disk"),
        Ok(FsKind::Local) if data.exists() => check("data directory", Status::Fail, "exists and is not a directory"),
        Ok(FsKind::Local) => check(
            "data directory",
            Status::Warn,
            "does not exist yet; it is created at start",
        ),
        Ok(FsKind::Network | FsKind::Fuse) => check(
            "data directory",
            Status::Fail,
            "is on a network or user-space filesystem; the journal needs a local disk",
        ),
        Err(e) => check(
            "data directory",
            Status::Fail,
            format!("cannot be inspected ({})", e.kind()),
        ),
    });
    let floor = config.limits.disk_floor_mib * 1024 * 1024;
    out.push(match (machine.free)(&nearest_existing(data)) {
        Ok(free) if free < floor => check(
            "disk space",
            Status::Fail,
            format!(
                "{} MiB free, under the {} MiB floor: the controller refuses new work",
                free >> 20,
                floor >> 20
            ),
        ),
        Ok(free) if free < floor * 2 => check(
            "disk space",
            Status::Warn,
            format!("{} MiB free, within twice the {} MiB floor", free >> 20, floor >> 20),
        ),
        Ok(free) => check("disk space", Status::Ok, format!("{} MiB free", free >> 20)),
        Err(e) => check("disk space", Status::Warn, format!("could not be read ({})", e.kind())),
    });
    if !cfg!(windows) {
        let socket = config.server.run_dir.join("admin.sock");
        let length = socket.as_os_str().len();
        out.push(if length > SOCKET_PATH_MAX {
            check(
                "admin socket",
                Status::Warn,
                format!("its path is {length} bytes and Unix sockets allow about {SOCKET_PATH_MAX}; set server.run_dir shorter"),
            )
        } else {
            check("admin socket", Status::Ok, "its path fits a Unix socket")
        });
    }
    let addr = config.server.addr;
    out.push(if !addr.ip().is_loopback() && !config.server.listen_beyond_loopback {
        check(
            "listener",
            Status::Fail,
            "binds beyond loopback while listen_beyond_loopback is false; the controller would refuse to start",
        )
    } else if !addr.ip().is_loopback() {
        check(
            "listener",
            Status::Ok,
            "binds beyond loopback in plain HTTP: keep TLS or a reverse proxy in front",
        )
    } else {
        check("listener", Status::Ok, "loopback")
    });
    if let Some(listener) = &config.server.worker_listener {
        out.push(check(
            "worker listener",
            Status::Ok,
            format!("TLS on port {}", listener.addr.port()),
        ));
    }
    let grant = LiveGrant::issue("doctor");
    for secret in config.secret_refs() {
        out.push(secret_check(&grant, &secret));
    }
    out.push(match config.auth_settings() {
        Ok(settings) if settings.enabled => check("passkeys", Status::Ok, "on"),
        Ok(_) => check(
            "passkeys",
            Status::Warn,
            "off: set auth.rp_id and auth.origin to sign in with a passkey",
        ),
        Err(e) => check("passkeys", Status::Fail, e.to_string()),
    });
    let projects = config.project_ids();
    out.push(if projects.is_empty() {
        check("projects", Status::Warn, "none enrolled")
    } else {
        check(
            "projects",
            Status::Ok,
            format!("{} enrolled: {}", projects.len(), projects.join(", ")),
        )
    });
    let mut tools = vec!["git".to_string()];
    tools.extend(config.harnesses());
    for name in tools {
        out.push(match (machine.tool)(&name) {
            Tool::Found(version) => check(name, Status::Ok, version),
            Tool::Missing => check(name, Status::Warn, "not found on PATH (workers run it)"),
            Tool::Broken(why) => check(name, Status::Warn, format!("did not report a version: {why}")),
        });
    }
    out.push(check(
        "kordlet",
        Status::Ok,
        format!("version {}", env!("CARGO_PKG_VERSION")),
    ));
    out
}

/// The exit code a set of findings earns.
pub fn exit_code(checks: &[Check], strict: bool) -> ExitCode {
    let worst = checks.iter().map(|c| c.status).max().unwrap_or(Status::Ok);
    if worst == Status::Fail || (strict && worst == Status::Warn) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn render(checks: &[Check]) -> String {
    let mut out = String::new();
    for c in checks {
        out.push_str(&format!("[{:<4}] {}: {}\n", c.status.label(), c.name, c.detail));
    }
    let count = |s: Status| checks.iter().filter(|c| c.status == s).count();
    out.push_str(&format!(
        "{} ok, {} warning(s), {} failure(s)\n",
        count(Status::Ok),
        count(Status::Warn),
        count(Status::Fail)
    ));
    out
}

fn to_json(checks: &[Check], ok: bool) -> Value {
    json!({
        "ok": ok,
        "checks": checks.iter().map(|c| json!({"name": c.name, "status": c.status.label(), "detail": c.detail})).collect::<Vec<_>>(),
    })
}

/// The `doctor` command.
pub fn command() -> Command {
    Command::new("doctor")
        .about("Check the installation and the configuration")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("PATH")
                .help("Path of kordlet.toml"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the findings as JSON"),
        )
        .arg(
            Arg::new("strict")
                .long("strict")
                .action(ArgAction::SetTrue)
                .help("Also exit 1 when a check warns, for example before an installation is finished"),
        )
}

/// Runs the `doctor` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let Some(path) = matches.get_one::<String>("config") else {
        eprintln!("kordlet doctor: --config is required");
        return ExitCode::FAILURE;
    };
    let checks = diagnose(Path::new(path), &Machine::system());
    let code = exit_code(&checks, matches.get_flag("strict"));
    if matches.get_flag("json") {
        let ok = code == ExitCode::SUCCESS;
        match serde_json::to_string_pretty(&to_json(&checks, ok)) {
            Ok(text) => println!("{text}"),
            Err(e) => eprintln!("kordlet doctor: {e}"),
        }
    } else {
        print!("{}", render(&checks));
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../examples/kordlet.example.toml");

    fn machine(free_mib: u64) -> Machine {
        Machine {
            free: Box::new(move |_| Ok(free_mib << 20)),
            fs_kind: Box::new(|_| Ok(FsKind::Local)),
            tool: Box::new(|name| {
                if name == "claude" {
                    Tool::Missing
                } else {
                    Tool::Found(format!("{name} 1.0.0"))
                }
            }),
        }
    }

    fn setup(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("kordlet.toml");
        std::fs::write(&path, text).expect("write");
        (dir, path)
    }

    fn status_of(checks: &[Check], name: &str) -> Status {
        checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no check {name}: {checks:?}"))
            .status
    }

    #[cfg(unix)]
    fn private(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, text).expect("write");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }

    #[cfg(not(unix))]
    fn private(path: &Path, text: &str) {
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn the_example_configuration_has_warnings_but_no_failure() {
        let (_dir, path) = setup(EXAMPLE);
        let checks = diagnose(&path, &machine(100_000));
        assert_eq!(status_of(&checks, "config"), Status::Ok);
        assert!(checks.iter().all(|c| c.status != Status::Fail), "{checks:?}");
        assert_eq!(
            status_of(&checks, "secret secrets.admin_token_file"),
            Status::Warn,
            "not created yet"
        );
        assert_eq!(status_of(&checks, "data directory"), Status::Warn);
        assert_eq!(status_of(&checks, "claude"), Status::Warn);
        assert_eq!(status_of(&checks, "codex"), Status::Ok);
        assert_eq!(status_of(&checks, "passkeys"), Status::Ok);
        assert_eq!(status_of(&checks, "projects"), Status::Ok);
        assert_eq!(exit_code(&checks, false), ExitCode::SUCCESS);
        assert_eq!(
            exit_code(&checks, true),
            ExitCode::FAILURE,
            "--strict fails on warnings"
        );
    }

    #[test]
    fn a_broken_configuration_is_one_failure_with_its_place() {
        let (_dir, path) = setup("[secrets]\nadmin_token_file = \"a\"\n[server]\nprot = 1\n");
        let checks = diagnose(&path, &machine(100_000));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Fail);
        assert!(checks[0].detail.contains("unknown field"), "{}", checks[0].detail);
        assert_eq!(exit_code(&checks, false), ExitCode::FAILURE);
        let missing = diagnose(Path::new("/nonexistent/kordlet.toml"), &machine(1));
        assert!(missing[0].detail.contains("no such file"), "{}", missing[0].detail);
    }

    #[test]
    fn secrets_that_exist_are_judged_and_never_printed() {
        let (dir, path) = setup(
            "[secrets]\nadmin_token_file = \"admin.key\"\n[workers.w1]\ntoken_file = \"w1.key\"\n\
             [brains.b]\ntoken_file = \"b.key\"\n",
        );
        private(&dir.path().join("admin.key"), "CANARY-admin-token-0123456789-abcdef\n");
        private(&dir.path().join("w1.key"), "short\n");
        let checks = diagnose(&path, &machine(100_000));
        assert_eq!(status_of(&checks, "secret secrets.admin_token_file"), Status::Ok);
        assert_eq!(status_of(&checks, "secret workers.w1.token_file"), Status::Fail);
        assert_eq!(status_of(&checks, "secret brains.b.token_file"), Status::Warn);
        let text = render(&checks) + &to_json(&checks, false).to_string();
        assert!(!text.contains("CANARY"), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path().join("admin.key"), std::fs::Permissions::from_mode(0o644))
                .expect("chmod");
            let checks = diagnose(&path, &machine(100_000));
            let admin = checks
                .iter()
                .find(|c| c.name == "secret secrets.admin_token_file")
                .unwrap();
            assert_eq!(
                (admin.status, admin.detail.as_str()),
                (Status::Fail, "Secret file must be private (chmod 600)")
            );
        }
    }

    #[test]
    fn disk_space_is_judged_against_the_configured_floor() {
        let (_dir, path) = setup("[secrets]\nadmin_token_file = \"a\"\n[limits]\ndisk_floor_mib = 1024\n");
        assert_eq!(status_of(&diagnose(&path, &machine(500)), "disk space"), Status::Fail);
        assert_eq!(status_of(&diagnose(&path, &machine(1500)), "disk space"), Status::Warn);
        assert_eq!(status_of(&diagnose(&path, &machine(5000)), "disk space"), Status::Ok);
    }

    #[test]
    fn the_data_directory_must_be_a_local_directory() {
        let (dir, path) = setup("[secrets]\nadmin_token_file = \"a\"\n[server]\ndata_dir = \"state\"\n");
        let mut remote = machine(100_000);
        remote.fs_kind = Box::new(|_| Ok(FsKind::Network));
        assert_eq!(status_of(&diagnose(&path, &remote), "data directory"), Status::Fail);
        std::fs::write(dir.path().join("state"), "a file").expect("write");
        assert_eq!(
            status_of(&diagnose(&path, &machine(100_000)), "data directory"),
            Status::Fail
        );
        std::fs::remove_file(dir.path().join("state")).expect("remove");
        std::fs::create_dir(dir.path().join("state")).expect("dir");
        assert_eq!(
            status_of(&diagnose(&path, &machine(100_000)), "data directory"),
            Status::Ok
        );
    }

    #[test]
    fn a_listener_beyond_loopback_needs_the_switch() {
        let (_dir, path) = setup("[secrets]\nadmin_token_file = \"a\"\n[server]\nhost = \"0.0.0.0\"\n");
        assert_eq!(status_of(&diagnose(&path, &machine(100_000)), "listener"), Status::Fail);
        let (_dir, path) =
            setup("[secrets]\nadmin_token_file = \"a\"\n[server]\nhost = \"0.0.0.0\"\nlisten_beyond_loopback = true\n");
        assert_eq!(status_of(&diagnose(&path, &machine(100_000)), "listener"), Status::Ok);
    }

    #[test]
    fn passthrough_keys_and_a_long_socket_path_are_warnings() {
        let long = "x".repeat(120);
        let (_dir, path) = setup(&format!(
            "[secrets]\nadmin_token_file = \"a\"\n[server]\nrun_dir = \"{long}\"\n[passthrough]\nfuture = 1\n"
        ));
        let checks = diagnose(&path, &machine(100_000));
        assert_eq!(status_of(&checks, "passthrough"), Status::Warn);
        if !cfg!(windows) {
            assert_eq!(status_of(&checks, "admin socket"), Status::Warn);
        }
    }

    // A key file with allow_http sends the key over plain HTTP: allowed, but doctor warns, naming only the provider.
    #[test]
    fn a_key_sent_over_plain_http_is_a_warning() {
        let provider = |id: &str, endpoint: &str, extra: &str| {
            format!(
                "[policy.model_providers.{id}]\npreset = \"openai-compatible\"\nendpoint = \"{endpoint}\"\n\
                 model = \"m\"\nkey_file = \"/keys/{id}.key\"\nroles_allowed = [\"consolidator\"]\n{extra}"
            )
        };
        let (_dir, path) = setup(&format!(
            "[secrets]\nadmin_token_file = \"a\"\n{}{}",
            provider("plain", "http://models.example.net:8000", "allow_http = true\n"),
            provider("tls", "https://models.example.net", "")
        ));
        let checks = diagnose(&path, &machine(100_000));
        assert_eq!(status_of(&checks, "config"), Status::Ok, "{checks:?}");
        let plain = checks
            .iter()
            .find(|c| c.name == "model provider plain")
            .expect("warned");
        assert_eq!(plain.status, Status::Warn);
        assert!(!plain.detail.contains("example.net"), "{plain:?}");
        assert!(checks.iter().all(|c| c.name != "model provider tls"), "{checks:?}");
    }

    #[test]
    fn a_tool_probe_reads_the_first_line_of_the_version() {
        use kordlet_proc::RunResult;
        use kordlet_proc::run::{Scripted, ScriptedRunner};
        let done = |code: i32| RunResult {
            exit_code: Some(code),
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
        };
        let runner = ScriptedRunner::new([
            Scripted {
                stdout: b"git version 2.50.0\nmore\n".to_vec(),
                stderr: Vec::new(),
                result: done(0),
            },
            Scripted {
                stdout: Vec::new(),
                stderr: Vec::new(),
                result: done(3),
            },
        ]);
        assert_eq!(
            probe_tool(&runner, "git"),
            Tool::Found("git version 2.50.0".to_string())
        );
        assert_eq!(
            probe_tool(&runner, "codex"),
            Tool::Broken("it exited with 3".to_string())
        );
        assert_eq!(
            probe_tool(&runner, "claude"),
            Tool::Missing,
            "no scripted answer stands for a missing tool"
        );
        let calls = runner.calls();
        assert_eq!(calls[0], ["git", "--version"]);
    }

    #[test]
    fn a_missing_config_flag_fails() {
        let matches = command().get_matches_from(["doctor"]);
        assert_eq!(run(&matches), ExitCode::FAILURE);
    }

    #[test]
    fn the_output_has_one_line_per_check_and_a_summary() {
        let checks = vec![
            check("a", Status::Ok, "fine"),
            check("b", Status::Warn, "hmm"),
            check("c", Status::Fail, "bad"),
        ];
        let text = render(&checks);
        assert!(
            text.starts_with("[ok  ] a: fine\n[warn] b: hmm\n[fail] c: bad\n"),
            "{text}"
        );
        assert!(text.ends_with("1 ok, 1 warning(s), 1 failure(s)\n"), "{text}");
        let json = to_json(&checks, false);
        assert_eq!(json["checks"][2]["status"], json!("fail"));
        assert_eq!(json["ok"], json!(false));
    }
}
