//! P1-23: the `kordlet` binary as a process. A real controller is started from a `kordlet.toml`, answers HTTP, serves
//! its admin socket, refuses a second user of its data directory and stops on SIGTERM; `doctor` and the admin commands
//! are run as the owner would run them.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use kordlet_net::{Client, NetPolicy, Request};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_kordlet");
const ADMIN_TOKEN: &str = "admin-token-of-the-process-test-0123456789";

fn write_private(path: &Path, text: &str) {
    std::fs::write(path, text).expect("write");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
}

/// A directory with a configuration, its secret and a data directory.
struct Site {
    dir: tempfile::TempDir,
    config: PathBuf,
}

impl Site {
    fn new(extra: &str) -> Site {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join("keys")).expect("keys");
        write_private(&dir.path().join("keys/admin.key"), &format!("{ADMIN_TOKEN}\n"));
        let config = dir.path().join("kordlet.toml");
        let text = format!(
            "schema = 1\n[server]\nhost = \"127.0.0.1\"\nport = 0\ndata_dir = \"data\"\n\
             [secrets]\nadmin_token_file = \"keys/admin.key\"\n[limits]\ndisk_floor_mib = 0\n{extra}"
        );
        std::fs::write(&config, text).expect("config");
        Site { dir, config }
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn kordlet(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run kordlet")
    }

    /// An admin command for this site.
    fn admin(&self, verb: &[&str]) -> Output {
        let mut args = vec!["admin"];
        args.extend_from_slice(verb);
        args.extend_from_slice(&["--config", self.config.to_str().expect("UTF-8 path")]);
        self.kordlet(&args)
    }
}

/// A controller process that is killed when dropped.
struct Controller {
    child: Child,
    port: u16,
}

impl Controller {
    fn start(site: &Site) -> Controller {
        let log = File::create(site.dir.path().join("controller.log")).expect("log file");
        let mut child = Command::new(BIN)
            .args(["controller", "--config", site.config.to_str().expect("UTF-8 path")])
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .expect("start the controller");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            let _ = tx.send(lines.next());
            // Keep reading so the child never blocks on a full pipe.
            for _ in lines {}
        });
        let line = match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Some(Ok(line))) => line,
            other => {
                let _ = child.kill();
                let log = std::fs::read_to_string(site.dir.path().join("controller.log")).unwrap_or_default();
                panic!("the controller printed no address ({other:?}): {log}");
            }
        };
        let port = line
            .rsplit(':')
            .next()
            .and_then(|p| p.trim().parse().ok())
            .unwrap_or_else(|| panic!("no port in {line:?}"));
        assert!(line.starts_with("Kordlet controller listening on 127.0.0.1:"), "{line}");
        Controller { child, port }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    #[cfg(unix)]
    fn terminate(&mut self) -> std::process::ExitStatus {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill").args(["-TERM", &pid]).status().expect("kill");
        assert!(sent.success());
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the controller did not stop on SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn get(url: &str, bearer: Option<&str>) -> (u16, String) {
    let client = Client::new(NetPolicy::new());
    let mut request = Request::get(url).expect("a url");
    if let Some(token) = bearer {
        request = request.bearer(token).expect("a token");
    }
    let response = client
        .send(&kordlet_testkit::sut::test_grant(), request)
        .await
        .expect("an answer");
    (
        response.status.as_u16(),
        String::from_utf8_lossy(&response.body).into_owned(),
    )
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("JSON on stdout ({e}): {}", String::from_utf8_lossy(&output.stdout)))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_configured_controller_serves_http_and_the_admin_socket() {
    let site = Site::new("");
    let controller = Controller::start(&site);
    let (status, body) = get(&controller.url("/api/v1/auth/status"), None).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        serde_json::from_str::<Value>(&body).is_ok_and(|v| v.is_object()),
        "{body}"
    );
    // The administrator token is read from its secret file; an unknown route answers after authentication.
    let (status, body) = get(&controller.url("/nope"), Some(ADMIN_TOKEN)).await;
    assert_eq!((status, body.contains("Unknown route")), (404, true), "{body}");
    let (status, _) = get(
        &controller.url("/nope"),
        Some("a-token-that-is-not-the-admin-token-0123456789"),
    )
    .await;
    assert_ne!(status, 404, "a wrong token is refused before routing");
    let (status, _) = get(&controller.url("/nope"), None).await;
    assert_ne!(status, 404);

    // pause, resume and redact-event go over the admin socket to the one writer.
    let paused = site.admin(&["pause"]);
    assert!(paused.status.success(), "{}", stderr(&paused));
    assert_eq!(stdout_json(&paused)["ok"], json!(true));
    let resumed = site.admin(&["resume"]);
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    let redacted = site.admin(&["redact-event", "1", "--reason", "a test redaction"]);
    assert!(redacted.status.success(), "{}", stderr(&redacted));
    assert_eq!(stdout_json(&redacted)["ok"], json!(true));
    let refused = site.admin(&["redact-event", "99999", "--reason", "no such event"]);
    assert!(!refused.status.success());

    // An online backup works beside the running controller and verifies.
    let out = site.dir.path().join("backup-1");
    let backup = site.admin(&["backup", "--output", out.to_str().expect("UTF-8 path")]);
    assert!(backup.status.success(), "{}", stderr(&backup));
    assert!(out.join("manifest.json").is_file() && out.join("journal.db").is_file());
    assert!(stdout_json(&backup)["files"].as_u64().is_some_and(|n| n >= 1));

    // The data directory has one user: a second controller and an offline command are refused.
    let second = site.kordlet(&["controller", "--config", site.config.to_str().expect("UTF-8 path")]);
    assert!(!second.status.success());
    assert!(
        stderr(&second).contains("another controller or admin command"),
        "{}",
        stderr(&second)
    );
    let rebuild = site.admin(&["rebuild"]);
    assert!(!rebuild.status.success());
    assert!(
        stderr(&rebuild).contains("another controller or admin command"),
        "{}",
        stderr(&rebuild)
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_stops_cleanly_on_sigterm_and_leaves_its_data_for_offline_commands() {
    let site = Site::new("");
    let mut controller = Controller::start(&site);
    let (status, _) = get(&controller.url("/api/v1/auth/status"), None).await;
    assert_eq!(status, 200);
    assert!(site.admin(&["pause"]).status.success());
    let exit = controller.terminate();
    assert!(exit.success(), "a SIGTERM is a clean stop: {exit:?}");
    // The lock is gone and the journal is whole: the offline commands work.
    let rebuild = site.admin(&["rebuild"]);
    assert!(rebuild.status.success(), "{}", stderr(&rebuild));
    let rebuilt = stdout_json(&rebuild);
    assert_eq!(rebuilt["equal_to_live"], json!(true), "{rebuilt}");
    assert!(rebuilt["events"].as_i64().is_some_and(|n| n >= 1), "{rebuilt}");
    // With the controller gone, the admin socket says so.
    let pause = site.admin(&["pause"]);
    assert!(!pause.status.success());
    assert!(stderr(&pause).contains("admin socket"), "{}", stderr(&pause));
}

#[test]
fn a_controller_with_a_bad_configuration_never_touches_its_data_directory() {
    const CANARY: &str = "CANARY-pasted-secret-0123456789";
    let site = Site::new("");
    let broken = std::fs::read_to_string(&site.config)
        .expect("read")
        .replace("port = 0", &format!("port = \"{CANARY}\""));
    std::fs::write(&site.config, broken).expect("write");
    let out = site.kordlet(&["controller", "--config", site.config.to_str().expect("UTF-8 path")]);
    assert!(!out.status.success());
    let text = stderr(&out) + &String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains(CANARY), "{text}");
    assert!(text.contains("kordlet.toml"), "{text}");
    assert!(!site.data().exists(), "nothing was created");

    let site = Site::new("");
    std::fs::remove_file(site.dir.path().join("keys/admin.key")).expect("remove");
    let out = site.kordlet(&["controller", "--config", site.config.to_str().expect("UTF-8 path")]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("secrets.admin_token_file: Secret not found"),
        "{}",
        stderr(&out)
    );
    assert!(
        !site.data().exists(),
        "a missing secret stops the start before any state is written"
    );
}

#[cfg(unix)]
#[test]
fn a_secret_that_others_can_read_stops_the_controller() {
    use std::os::unix::fs::PermissionsExt;
    let site = Site::new("");
    let key = site.dir.path().join("keys/admin.key");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    let out = site.kordlet(&["controller", "--config", site.config.to_str().expect("UTF-8 path")]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("Secret file must be private"), "{}", stderr(&out));
}

#[test]
fn doctor_reads_the_example_configuration() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/kordlet.example.toml");
    let out = Command::new(BIN)
        .args(["doctor", "--config", example.to_str().expect("UTF-8 path")])
        .output()
        .expect("run doctor");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}{}", stderr(&out));
    assert!(text.contains("[ok  ] config"), "{text}");
    assert!(
        text.contains("[warn] secret secrets.admin_token_file: not created yet"),
        "{text}"
    );
    assert!(!text.contains("[fail]"), "{text}");
    let strict = Command::new(BIN)
        .args(["doctor", "--strict", "--config", example.to_str().expect("UTF-8 path")])
        .output()
        .expect("run doctor");
    assert!(!strict.status.success(), "--strict turns warnings into a failure");
    let json = Command::new(BIN)
        .args(["doctor", "--json", "--config", example.to_str().expect("UTF-8 path")])
        .output()
        .expect("run doctor");
    let report = stdout_json(&json);
    assert_eq!(report["ok"], json!(true));
    assert!(report["checks"].as_array().is_some_and(|c| c.len() > 5));
}

#[test]
fn doctor_fails_on_a_broken_configuration_and_names_the_place() {
    let site = Site::new("[policy]\nrouterr = {}\n");
    let out = site.kordlet(&["doctor", "--config", site.config.to_str().expect("UTF-8 path")]);
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("[fail] config") && text.contains("policy.routerr"),
        "{text}"
    );
}

#[test]
fn preflight_prints_every_term_and_its_verdict_matches_the_exit_code() {
    let dir = tempfile::tempdir().expect("temp dir");
    let data = dir.path().join("data");
    let out = Command::new(BIN)
        .args([
            "admin",
            "preflight",
            "--json",
            "--data-dir",
            data.to_str().expect("UTF-8 path"),
        ])
        .output()
        .expect("run preflight");
    let report = stdout_json(&out);
    assert_eq!(out.status.success(), report["ok"] == json!(true), "{report}");
    assert_eq!(report["floor"], json!(1536u64 * 1024 * 1024));
    assert_eq!(report["terms"]["reserve"], json!(64u64 * 1024 * 1024));
    assert_eq!(report["flip"], json!(false));
    let flip = Command::new(BIN)
        .args([
            "admin",
            "preflight",
            "--flip",
            "--json",
            "--data-dir",
            data.to_str().expect("UTF-8 path"),
        ])
        .output()
        .expect("run preflight");
    assert_eq!(stdout_json(&flip)["flip"], json!(true));
    assert!(!data.exists(), "a preflight creates nothing");
}

#[test]
fn import_v1_dry_run_reports_without_writing_and_translates_the_configuration() {
    let dir = tempfile::tempdir().expect("temp dir");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../kordlet-compat-v1/tests/p1_13_v1_db.py");
    let v1 = dir.path().join("v1data");
    let python = std::env::var("KORDLET_PYTHON").unwrap_or_else(|_| "python3".to_string());
    let built = Command::new(python)
        .arg(script)
        .arg("build")
        .arg(&v1)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(built.status.success(), "{}", stderr(&built));
    let db = v1.join("controller.sqlite3");
    let controller_json = dir.path().join("controller.json");
    std::fs::write(
        &controller_json,
        serde_json::to_vec(&json!({
            "token_file": "keys/controller.key", "data_dir": "data",
            "projects": {"demo": {"authorization": "Fixture scope"}}, "future_key": 1,
        }))
        .expect("json"),
    )
    .expect("write");
    let out = dir.path().join("kordlet.toml");
    let dry = Command::new(BIN)
        .args([
            "admin",
            "import-v1",
            "--dry-run",
            "--db",
            db.to_str().expect("UTF-8 path"),
            "--controller-json",
            controller_json.to_str().expect("UTF-8 path"),
            "--write-config",
            out.to_str().expect("UTF-8 path"),
        ])
        .output()
        .expect("run import-v1");
    assert!(dry.status.success(), "{}", stderr(&dry));
    let report = stdout_json(&dry);
    assert_eq!(report["dry_run"], json!(true));
    assert!(
        report["import"]["v1_events"].as_u64().is_some_and(|n| n > 0),
        "{report}"
    );
    assert_eq!(report["config"]["passthrough"], json!(["future_key"]));
    assert!(!out.exists(), "a dry run writes no configuration");
    // Translated for real (no database given: only the configuration), the result is one the controller accepts.
    let translated = Command::new(BIN)
        .args([
            "admin",
            "import-v1",
            "--controller-json",
            controller_json.to_str().expect("UTF-8 path"),
            "--write-config",
            out.to_str().expect("UTF-8 path"),
        ])
        .output()
        .expect("run import-v1");
    assert!(translated.status.success(), "{}", stderr(&translated));
    let report = stdout_json(&translated);
    assert!(
        report.get("import").is_none(),
        "without --db nothing is imported: {report}"
    );
    assert_eq!(report["config"]["written"], json!(out.to_string_lossy()));
    let doctor = Command::new(BIN)
        .args(["doctor", "--config", out.to_str().expect("UTF-8 path")])
        .output()
        .expect("run doctor");
    let text = String::from_utf8_lossy(&doctor.stdout);
    assert!(doctor.status.success(), "{text}{}", stderr(&doctor));
    assert!(
        text.contains("[ok  ] config") && text.contains("projects: 1 enrolled: demo"),
        "{text}"
    );
    assert!(text.contains("[warn] passthrough"), "{text}");
    // It is never overwritten.
    let again = Command::new(BIN)
        .args([
            "admin",
            "import-v1",
            "--controller-json",
            controller_json.to_str().expect("UTF-8 path"),
            "--write-config",
            out.to_str().expect("UTF-8 path"),
        ])
        .output()
        .expect("run import-v1");
    assert!(!again.status.success());
    assert!(stderr(&again).contains("already exists"), "{}", stderr(&again));
}

/// P10-07: `kordlet mcp --profile kordlet` registers a participant with its registrar token and speaks MCP on stdio
/// against a real controller: the handshake, the profile's tools, a note that stays a note, and a card of its project.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kordlet_mcp_bridge_registers_and_forwards_to_a_real_controller() {
    use std::io::Write;
    let site = Site::new(
        "[projects.demo]\nauthorization = \"Bridge test project\"\nallowed_harnesses = [\"claude\", \"codex\"]\n",
    );
    let controller = Controller::start(&site);
    let client = site.dir.path().join("mcp-client.json");
    write_private(
        &client,
        &json!({"controller": controller.url(""), "token_file": "keys/admin.key", "machine": "test-mac",
            "label": "bridge test"})
        .to_string(),
    );
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "clientInfo": {"name": "test"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "memory_note",
            "arguments": {"project": "demo", "subject": "bridge", "text": "the bridge forwards notes"}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "card_create",
            "arguments": {"project": "demo", "title": "From the bridge", "description": "Made over MCP",
                "lane": "backlog", "idempotency_key": "bridge-key-0001"}}}),
    ];
    let mut child = Command::new(BIN)
        .args(["mcp", "--profile", "kordlet", "--config", client.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the bridge");
    {
        let mut stdin = child.stdin.take().unwrap();
        for line in &lines {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let answers: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(answers.len(), 4, "stderr: {}", stderr(&output));
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "kordlet");
    // The kordlet profile, effect_request included.
    let tools = answers[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    assert!(tools.iter().any(|tool| tool["name"] == "card_computer_use"));
    let note: Value = serde_json::from_str(answers[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(note["fact"], false, "{}", answers[2]);
    let card: Value = serde_json::from_str(answers[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(card["project"], "demo", "{}", answers[3]);
    let (status, body) = get(&controller.url("/api/v2/memory/notes"), Some(ADMIN_TOKEN)).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("the bridge forwards notes"));
}
