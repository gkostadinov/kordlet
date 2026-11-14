//! `kordlet mcp --config <file>`: the stdio bridge of the `brain-v1` MCP profile (`swarmhub/brain_mcp.py`, BUILD_PLAN
//! P10-07). An existing Codex or Claude brain starts it as its MCP server; it speaks MCP on standard input and output
//! and answers each tool with the controller's v1 API under the brain's own token, so the controller's scope rules
//! decide what the brain may do.
//!
//! The private client file is v1's: `{"controller": "<https URL, or http on loopback>", "token_file": "<path>",
//! "ca_file": "<optional PEM>", "allow_insecure_http": false}`. A request line over 256 KiB stops the bridge rather than
//! being read as several calls.
//!
//! With `--profile kordlet` the token is a registrar's (the owner's, a worker's or a brain's with
//! `participants:register`). The bridge registers one participant at start (`POST /api/v2/participants`, with the
//! client file's optional `machine`, `label` and `projects`), keeps its token in memory only, and forwards each line
//! to the controller's MCP endpoint (`/api/v2/mcp`) under it, carrying the session the controller names.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgMatches, Command};
use kordlet_api::mcp::server::{Dispatch, MAX_LINE, MAX_RESPONSE, Session};
use kordlet_api::mcp::tools_v1::Call;
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde_json::{Value, json};

/// The `mcp` command.
pub fn command() -> Command {
    Command::new("mcp")
        .about("Bridge MCP over stdio to the controller")
        .arg(
            Arg::new("config")
                .long("config")
                .value_name("FILE")
                .required(true)
                .help("Private client JSON with controller and token_file"),
        )
        .arg(
            Arg::new("profile")
                .long("profile")
                .value_name("NAME")
                .value_parser(["brain-v1", "kordlet"])
                .default_value("brain-v1")
                .help("MCP profile to expose"),
        )
}

/// The controller address and policy from v1's client file; `Err` names the problem without echoing values.
pub fn client_config(config: &Value, dir: &Path) -> Result<(String, NetPolicy), String> {
    let base = config
        .get("controller")
        .and_then(Value::as_str)
        .ok_or("the client file has no controller")?
        .trim_end_matches('/')
        .to_string();
    let invalid = || "Invalid controller address".to_string();
    let (scheme, rest) = base.split_once("://").ok_or_else(invalid)?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split('/').next().unwrap_or_default();
    if !matches!(scheme.as_str(), "http" | "https") || authority.contains('@') || rest.contains(['?', '#']) {
        return Err(invalid());
    }
    // `host`, `host:port`, `[v6]` or `[v6]:port`; a port that is there must be a number.
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']').ok_or_else(invalid)?;
        let port = match after {
            "" => None,
            p => Some(
                p.strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .ok_or_else(invalid)?,
            ),
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p.parse::<u16>().map_err(|_| invalid())?)),
            None => (authority, None),
        }
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        return Err(invalid());
    }
    let base = format!("{scheme}://{rest}");
    let mut policy = NetPolicy::new().with_max_body(MAX_RESPONSE + 1);
    if scheme == "http" {
        let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
        if !loopback && config.get("allow_insecure_http") != Some(&Value::Bool(true)) {
            return Err("Remote controller requires TLS or a local SSH tunnel".into());
        }
        policy = policy.allow_http(&host, port);
    }
    if let Some(ca) = config.get("ca_file").and_then(Value::as_str) {
        let pem = std::fs::read(beside(dir, ca)).map_err(|_| "the CA file cannot be read".to_string())?;
        policy = policy.with_ca_pem(pem);
    }
    Ok((base, policy))
}

/// A path named in the client file: `~/` is the home folder, and a relative path is beside the client file (an MCP
/// host starts the bridge in a folder of its own choosing).
pub fn beside(dir: &Path, path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => dir.join(path),
    }
}

/// The controller's v1 API under the brain's token.
struct Http {
    base: String,
    token: String,
    client: Client,
    runtime: tokio::runtime::Runtime,
}

const UNAVAILABLE: &str = "Controller unavailable or returned invalid JSON; mutation outcome may be unknown. Reuse the idempotency key when checking/retrying a submission";

impl Dispatch for Http {
    fn call(&mut self, call: &Call) -> Result<Value, String> {
        let url = format!("{}{}", self.base, call.path);
        let request = match call.method {
            "GET" => Request::get(&url),
            "DELETE" => Request::delete(&url),
            _ => Request::post(&url),
        }
        .and_then(|r| r.bearer(&self.token))
        .map_err(|_| UNAVAILABLE.to_string())?;
        let request = match &call.body {
            Some(body) => request.json(body),
            None => request,
        }
        .timeout(Duration::from_secs(45));
        let grant = LiveGrant::issue("brain MCP bridge");
        let response = self
            .runtime
            .block_on(self.client.send(&grant, request))
            .map_err(|_| UNAVAILABLE.to_string())?;
        let status = response.status.as_u16();
        if status >= 400 {
            return Err(format!(
                "Controller rejected the request (HTTP {status}); check granted scope and project access"
            ));
        }
        if response.body.len() > MAX_RESPONSE {
            return Err("Controller response exceeded the bridge limit; request a run summary".into());
        }
        match response.json::<Value>() {
            Ok(v @ (Value::Object(_) | Value::Array(_))) => Ok(v),
            _ => Err(UNAVAILABLE.into()),
        }
    }

    fn secrets(&self) -> Vec<String> {
        vec![self.token.clone()]
    }
}

/// The `kordlet` profile: each line goes to the controller's MCP endpoint under the participant's token.
///
/// The bridge outlives what the controller holds: a session the controller lost (a restart, two idle hours) or a
/// participant that expired is restored once per request, without the MCP client noticing. It registers again with
/// the registrar token when the participant token is refused, and replays the client's own `initialize` and
/// `notifications/initialized` when the session is gone, then sends the request again.
struct Forward {
    base: String,
    url: String,
    registrar: String,
    config: Value,
    token: String,
    session: Option<String>,
    /// The client's `initialize` line, replayed to open a new session.
    init: Option<Vec<u8>>,
    client: Client,
    runtime: tokio::runtime::Runtime,
}

/// What the controller answered one line: its status and its JSON, if any.
type Sent = Option<(u16, Option<Value>)>;

impl Forward {
    fn send(&mut self, line: &[u8]) -> Sent {
        let mut request = Request::post(&self.url).and_then(|r| r.bearer(&self.token)).ok()?;
        if let Some(session) = &self.session {
            request = request.header("mcp-session-id", session).ok()?;
        }
        let request = request
            .header("content-type", "application/json")
            .ok()?
            .body(line.to_vec())
            .timeout(Duration::from_secs(60));
        let grant = LiveGrant::issue("kordlet MCP bridge");
        let response = self.runtime.block_on(self.client.send(&grant, request)).ok()?;
        if let Some(session) = response.headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
            self.session = Some(session.to_string());
        }
        Some((response.status.as_u16(), response.json::<Value>().ok()))
    }

    /// Opens a new session by replaying the client's handshake; answers whether it worked.
    fn reopen(&mut self) -> bool {
        self.session = None;
        let Some(init) = self.init.clone() else {
            return false;
        };
        let opened = matches!(self.send(&init), Some((200, _))) && self.session.is_some();
        let ready = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        opened && matches!(self.send(ready), Some((202, _)))
    }

    /// The controller's answer to one line, `None` for a notification it accepted.
    fn forward(&mut self, line: &[u8]) -> Option<Value> {
        let failed =
            |text: String| Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32603, "message": text}}));
        let initializing = serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_string))
            .as_deref()
            == Some("initialize");
        if initializing {
            self.init = Some(line.to_vec());
            self.session = None;
        }
        let mut sent = self.send(line);
        for _ in 0..2 {
            match sent {
                Some((401, _)) => {
                    match register(&self.base, &self.registrar, &self.config, &self.client, &self.runtime) {
                        Ok(token) => {
                            self.token = token;
                            if !initializing && !self.reopen() {
                                return failed("The controller lost this session and it could not be reopened".into());
                            }
                            sent = self.send(line);
                        }
                        Err(why) => return failed(why),
                    }
                }
                Some((404, _)) if !initializing => {
                    if !self.reopen() {
                        return failed("The controller lost this session and it could not be reopened".into());
                    }
                    sent = self.send(line);
                }
                _ => break,
            }
        }
        match sent {
            None => failed(UNAVAILABLE.into()),
            Some((202, _)) => None,
            // Only a JSON-RPC answer passes; a REST error envelope becomes one.
            Some((_, Some(v @ Value::Array(_)))) => Some(v),
            Some((_, Some(v))) if v.get("jsonrpc").and_then(Value::as_str) == Some("2.0") => Some(v),
            Some((status, _)) => failed(format!(
                "Controller rejected the request (HTTP {status}); check granted scope and project access"
            )),
        }
    }
}

/// Registers the bridge's participant with the registrar `token`; answers the participant's token.
fn register(
    base: &str,
    token: &str,
    config: &Value,
    client: &Client,
    runtime: &tokio::runtime::Runtime,
) -> Result<String, String> {
    let mut body = serde_json::Map::new();
    let label = config
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("Kordlet MCP bridge");
    body.insert("label".into(), json!(label));
    for key in ["machine", "projects", "card_id"] {
        if let Some(v) = config.get(key) {
            body.insert(key.into(), v.clone());
        }
    }
    let request = Request::post(&format!("{base}/api/v2/participants"))
        .and_then(|r| r.bearer(token))
        .map_err(|_| UNAVAILABLE.to_string())?
        .json(&Value::Object(body))
        .timeout(Duration::from_secs(30));
    let grant = LiveGrant::issue("kordlet MCP bridge");
    let response = runtime
        .block_on(client.send(&grant, request))
        .map_err(|_| UNAVAILABLE.to_string())?;
    let answer: Value = response.json().map_err(|_| UNAVAILABLE.to_string())?;
    if response.status.as_u16() != 201 {
        let why = answer["error"]["message"].as_str().unwrap_or("refused");
        return Err(format!("the controller refused the registration: {why}"));
    }
    answer["token"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| UNAVAILABLE.to_string())
}

/// Forwards lines from `input` to `forward` and writes the answers, until the input ends or a line is too long.
fn serve_forward<R: BufRead, W: Write>(forward: &mut dyn FnMut(&[u8]) -> Option<Value>, input: &mut R, output: &mut W) {
    loop {
        let mut line = Vec::new();
        let read = std::io::Read::take(&mut *input, MAX_LINE as u64 + 1).read_until(b'\n', &mut line);
        match read {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.len() > MAX_LINE {
            let _ = writeln!(
                output,
                "{}",
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Request exceeded bridge limit"}})
            );
            let _ = output.flush();
            return;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let answer = match serde_json::from_slice::<Value>(&line) {
            Ok(_) => forward(&line),
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Invalid JSON"}})),
        };
        if let Some(answer) = answer {
            let _ = writeln!(output, "{answer}");
            let _ = output.flush();
        }
    }
}

/// Reads requests from `input` and writes answers to `output` until the input ends or a line is too long.
pub fn serve<R: BufRead, W: Write>(session: &mut Session, dispatch: &mut dyn Dispatch, input: &mut R, output: &mut W) {
    loop {
        let mut line = Vec::new();
        let read = std::io::Read::take(&mut *input, MAX_LINE as u64 + 1).read_until(b'\n', &mut line);
        match read {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.len() > MAX_LINE {
            let _ = writeln!(
                output,
                "{}",
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32600, "message": "Request exceeded bridge limit"}})
            );
            let _ = output.flush();
            return;
        }
        let answer = match serde_json::from_slice::<Value>(&line) {
            Ok(message) => session.handle(&message, dispatch),
            Err(_) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Invalid JSON"}})),
        };
        if let Some(answer) = answer {
            let _ = writeln!(output, "{answer}");
            let _ = output.flush();
        }
    }
}

/// Runs the `mcp` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let unavailable = || {
        eprintln!("Kordlet MCP configuration unavailable; inspect the private client config and credential file");
        ExitCode::FAILURE
    };
    let path = matches.get_one::<String>("config").cloned().unwrap_or_default();
    let Ok(config) = std::fs::read(&path)
        .map_err(|_| ())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
    else {
        return unavailable();
    };
    let dir = Path::new(&path).parent().unwrap_or(Path::new("."));
    let Ok((base, policy)) = client_config(&config, dir) else {
        return unavailable();
    };
    let grant = LiveGrant::issue("brain MCP bridge");
    // v1's `read_secret`: a private regular file, not a symlink, of one line of 20 to 8,192 characters.
    let token = config
        .get("token_file")
        .and_then(Value::as_str)
        .and_then(|p| kordlet_secrets::file::read_file(&grant, &beside(dir, p)).ok())
        .and_then(|t| t.expose_str().map(str::to_string));
    let (Some(token), Ok(runtime)) = (
        token,
        tokio::runtime::Builder::new_current_thread().enable_all().build(),
    ) else {
        return unavailable();
    };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if matches.get_one::<String>("profile").map(String::as_str) == Some("kordlet") {
        let client = Client::new(policy);
        let participant = match register(&base, &token, &config, &client, &runtime) {
            Ok(t) => t,
            Err(why) => {
                eprintln!("Kordlet MCP bridge: {why}");
                return ExitCode::FAILURE;
            }
        };
        let mut forward = Forward {
            url: format!("{base}/api/v2/mcp"),
            base,
            registrar: token,
            config,
            token: participant,
            session: None,
            init: None,
            client,
            runtime,
        };
        serve_forward(&mut |line| forward.forward(line), &mut stdin.lock(), &mut stdout.lock());
        return ExitCode::SUCCESS;
    }
    let mut http = Http {
        base,
        token,
        client: Client::new(policy),
        runtime,
    };
    serve(&mut Session::new(), &mut http, &mut stdin.lock(), &mut stdout.lock());
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_file_allows_tls_or_loopback_http_only() {
        // A private-network address, built at run time so no address is written in the source.
        let remote = format!("http://{}:8787", [10, 0, 0, 5].map(|o: u8| o.to_string()).join("."));
        let here = Path::new(".");
        let check = |c: Value| client_config(&c, here);
        assert!(check(json!({"controller": "https://hub.example:8443/"})).is_ok());
        assert!(check(json!({"controller": "http://127.0.0.1:8787"})).is_ok());
        assert!(check(json!({"controller": "HTTP://LocalHost:8787"})).is_ok());
        assert!(check(json!({"controller": "http://[::1]"})).is_ok());
        assert!(check(json!({"controller": "http://[::1]:8787/"})).is_ok());
        assert!(check(json!({"controller": remote})).is_err());
        assert!(check(json!({"controller": remote, "allow_insecure_http": true})).is_ok());
        for bad in [
            "ftp://x",
            "https://user:pw@hub.example",
            "https://hub.example/?q=1",
            "hub.example",
            "http://localhost:port",
            "http://[::1",
            "http://[::1]8787",
            "https://:8443",
        ] {
            assert!(check(json!({"controller": bad})).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_token_file_is_read_as_v1_reads_a_secret_beside_the_client_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("brain.token");
        std::fs::write(&token, "brain-token-0123456789abcdef\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let grant = LiveGrant::issue("test");
        let read = |name: &str| kordlet_secrets::file::read_file(&grant, &beside(dir.path(), name));
        assert_eq!(
            read("brain.token").unwrap().expose_str(),
            Some("brain-token-0123456789abcdef")
        );
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read("brain.token").is_err(), "a token others may read is refused");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&token, dir.path().join("link.token")).unwrap();
        assert!(read("link.token").is_err(), "a symlink is refused");
        std::fs::write(dir.path().join("short.token"), "short").unwrap();
        std::fs::set_permissions(dir.path().join("short.token"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read("short.token").is_err(), "fewer than 20 characters is refused");
    }

    #[test]
    fn the_kordlet_bridge_forwards_json_lines_and_answers_bad_ones_itself() {
        let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\nnot json\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        let mut seen = Vec::new();
        let mut out = Vec::new();
        serve_forward(
            &mut |line| {
                let v: Value = serde_json::from_slice(line).unwrap();
                seen.push(v.clone());
                v.get("id").map(|id| json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            },
            &mut input.as_bytes(),
            &mut out,
        );
        assert_eq!(
            seen.len(),
            2,
            "the blank line and the bad line never reach the controller"
        );
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "an accepted notification has no answer");
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[1]["error"]["code"], -32700);
    }

    struct Echo;

    impl Dispatch for Echo {
        fn call(&mut self, call: &Call) -> Result<Value, String> {
            Ok(json!({"path": call.path}))
        }
    }

    #[test]
    fn the_stdio_loop_answers_requests_and_stops_on_an_oversized_line() {
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","clientInfo":{}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"run_status","arguments":{"run_id":"run-1"}}}"#,
            "not json",
        ]
        .join("\n");
        let mut out = Vec::new();
        serve(&mut Session::new(), &mut Echo, &mut input.as_bytes(), &mut out);
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines[1]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("/api/v1/runs/run-1")
        );
        assert_eq!(lines[2]["error"]["code"], -32700);
        let long = format!("{}\n", "x".repeat(MAX_LINE + 10));
        let mut out = Vec::new();
        serve(&mut Session::new(), &mut Echo, &mut long.as_bytes(), &mut out);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("Request exceeded bridge limit")
        );
    }
}
