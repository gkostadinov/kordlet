//! `kordlet mcp --config <file>`: the stdio bridge of the `brain-v1` MCP profile (`swarmhub/brain_mcp.py`, BUILD_PLAN
//! P10-07). An existing Codex or Claude brain starts it as its MCP server; it speaks MCP on standard input and output
//! and answers each tool with the controller's v1 API under the brain's own token, so the controller's scope rules
//! decide what the brain may do.
//!
//! The private client file is v1's: `{"controller": "<https URL, or http on loopback>", "token_file": "<path>",
//! "ca_file": "<optional PEM>", "allow_insecure_http": false}`. A request line over 256 KiB stops the bridge rather than
//! being read as several calls.

use std::io::{BufRead, Write};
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
                .value_parser(["brain-v1"])
                .default_value("brain-v1")
                .help("MCP profile to expose"),
        )
}

/// The controller address and policy from v1's client file; `Err` names the problem without echoing values.
pub fn client_config(config: &Value) -> Result<(String, NetPolicy), String> {
    let base = config
        .get("controller")
        .and_then(Value::as_str)
        .ok_or("the client file has no controller")?
        .trim_end_matches('/')
        .to_string();
    let (scheme, rest) = base.split_once("://").ok_or("Invalid controller address")?;
    let authority = rest.split('/').next().unwrap_or_default();
    if !matches!(scheme, "http" | "https")
        || authority.is_empty()
        || authority.contains('@')
        || rest.contains(['?', '#'])
    {
        return Err("Invalid controller address".into());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (h.to_string(), p.parse::<u16>().ok()),
        _ => (authority.to_string(), None),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let mut policy = NetPolicy::new().with_max_body(MAX_RESPONSE + 1);
    if scheme == "http" {
        let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
        if !loopback && config.get("allow_insecure_http") != Some(&Value::Bool(true)) {
            return Err("Remote controller requires TLS or a local SSH tunnel".into());
        }
        policy = policy.allow_http(&host, port);
    }
    if let Some(ca) = config.get("ca_file").and_then(Value::as_str) {
        let pem = std::fs::read(ca).map_err(|_| "the CA file cannot be read".to_string())?;
        policy = policy.with_ca_pem(pem);
    }
    Ok((base, policy))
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
    let Ok((base, policy)) = client_config(&config) else {
        return unavailable();
    };
    let token = config
        .get("token_file")
        .and_then(Value::as_str)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let (Some(token), Ok(runtime)) = (
        token,
        tokio::runtime::Builder::new_current_thread().enable_all().build(),
    ) else {
        return unavailable();
    };
    let mut http = Http {
        base,
        token,
        client: Client::new(policy),
        runtime,
    };
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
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
        assert!(client_config(&json!({"controller": "https://hub.example:8443/"})).is_ok());
        assert!(client_config(&json!({"controller": "http://127.0.0.1:8787"})).is_ok());
        assert!(client_config(&json!({"controller": remote})).is_err());
        assert!(client_config(&json!({"controller": remote, "allow_insecure_http": true})).is_ok());
        for bad in [
            "ftp://x",
            "https://user:pw@hub.example",
            "https://hub.example/?q=1",
            "hub.example",
        ] {
            assert!(client_config(&json!({"controller": bad})).is_err(), "{bad}");
        }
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
