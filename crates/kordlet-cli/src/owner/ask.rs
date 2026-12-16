//! `kordlet ask`: asks a question that is answered from live state (`ARCHITECTURE.md` 4.11, T0).
//!
//! The command calls the controller's read surface (`GET /api/v2/ask`): the sidecar next to a v1 hub, later the
//! controller itself. The address and the bearer token come from `--url` and `--token-file`, else `KORDLET_URL` and
//! `KORDLET_TOKEN_FILE`, else the files the sidecar wrote in its data directory (`sidecar.json`, `sidecar-token`).
//! This module also holds what `kordlet status` and `kordlet stops` share: the endpoint, the request and the quoting.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde_json::Value;

/// Where to call and with which token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub token: String,
}

/// Adds `--url` and `--token-file` to an owner command.
pub fn with_endpoint_args(command: Command) -> Command {
    command
        .arg(
            Arg::new("url")
                .long("url")
                .value_name("URL")
                .help("Base URL of the controller or sidecar (default: KORDLET_URL, else the sidecar's address)"),
        )
        .arg(
            Arg::new("token-file")
                .long("token-file")
                .value_name("PATH")
                .help("File holding the bearer token (default: KORDLET_TOKEN_FILE, else the sidecar's token)"),
        )
}

/// The `ask` command.
pub fn command() -> Command {
    with_endpoint_args(
        Command::new("ask")
            .about("Ask a question about the work")
            .arg(
                Arg::new("question")
                    .value_name("QUESTION")
                    .help("The question")
                    .required(true),
            )
            .arg(
                Arg::new("json")
                    .long("json")
                    .action(ArgAction::SetTrue)
                    .help("Print JSON instead of text"),
            ),
    )
}

/// Resolves the endpoint of a command from its flags, the environment and the sidecar's files.
pub fn endpoint(matches: &ArgMatches, env: &dyn Fn(&str) -> Option<String>) -> Result<Endpoint, String> {
    let data_dir = crate::sidecar::default_data_dir(env);
    let url = match matches.get_one::<String>("url").cloned().or_else(|| env("KORDLET_URL")) {
        Some(url) => url,
        None => {
            let info = std::fs::read(data_dir.join(crate::sidecar::INFO_FILE))
                .map_err(|_| "no controller address: pass --url, set KORDLET_URL, or start the sidecar".to_string())?;
            let info: Value =
                serde_json::from_slice(&info).map_err(|_| "the sidecar's address file is not JSON".to_string())?;
            info.get("url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| "the sidecar's address file has no url".to_string())?
        }
    };
    let token_path: PathBuf = matches
        .get_one::<String>("token-file")
        .cloned()
        .or_else(|| env("KORDLET_TOKEN_FILE"))
        .map_or_else(|| data_dir.join(crate::sidecar::TOKEN_FILE), PathBuf::from);
    let token = read_token(&token_path)?;
    Ok(Endpoint {
        url: url.trim_end_matches('/').to_string(),
        token,
    })
}

fn read_token(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|_| format!("cannot read the token file {}", path.display()))?;
    let token = text.trim().to_string();
    if token.is_empty() {
        return Err(format!("the token file {} is empty", path.display()));
    }
    Ok(token)
}

/// Percent-encodes text for a query string.
pub fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// One authenticated GET: the status and the JSON body (`null` when the body is not JSON).
pub fn fetch(endpoint: &Endpoint, path_and_query: &str) -> Result<(u16, Value), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    runtime.block_on(async {
        let client = Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("owner command");
        let url = format!("{}{}", endpoint.url, path_and_query);
        let request = Request::get(&url)
            .and_then(|r| r.bearer(&endpoint.token))
            .map_err(|e| e.to_string())?
            .timeout(Duration::from_secs(15));
        let response = client.send(&grant, request).await.map_err(|e| e.to_string())?;
        Ok((response.status.as_u16(), response.json().unwrap_or(Value::Null)))
    })
}

/// The error text of a failed reply: v1's `{"error": text}` or v2's envelope `{"error": {"code", "message"}}`.
pub fn failure(status: u16, body: &Value) -> String {
    let error = body.get("error");
    let text = error
        .and_then(Value::as_str)
        .or_else(|| error.and_then(|e| e.get("message")).and_then(Value::as_str))
        .unwrap_or("the controller refused the request");
    match error.and_then(|e| e.get("code")).and_then(Value::as_str) {
        Some(code) => format!("{status} {code}: {text}"),
        None => format!("{status}: {text}"),
    }
}

/// The origin of a base URL (`scheme://host[:port]`), which a v2 mutation sends as `Origin`.
pub fn origin_of(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let host = rest.split('/').next().unwrap_or(rest);
    format!("{scheme}://{host}")
}

/// A fresh idempotency key for one invocation of a command.
pub fn new_key() -> String {
    let mut bytes = [0u8; 12];
    let _ = getrandom_fill(&mut bytes);
    format!("cli-{}", hex_of(&bytes))
}

fn getrandom_fill(bytes: &mut [u8]) -> Result<(), ()> {
    use kordlet_types::Entropy;
    kordlet_secrets::sign::OsEntropy.fill(bytes);
    Ok(())
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One authenticated v2 mutation (a POST): JSON body, an idempotency key and the endpoint's origin (or
/// `KORDLET_ORIGIN` when passkeys pin another one).
pub fn send(endpoint: &Endpoint, path: &str, body: &Value, key: &str) -> Result<(u16, Value), String> {
    let origin = std::env::var("KORDLET_ORIGIN").unwrap_or_else(|_| origin_of(&endpoint.url));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    runtime.block_on(async {
        let client = Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("owner command");
        let url = format!("{}{}", endpoint.url, path);
        let request = Request::post(&url)
            .and_then(|r| r.bearer(&endpoint.token))
            .and_then(|r| r.header("origin", &origin))
            .and_then(|r| r.header("idempotency-key", key))
            .map_err(|e| e.to_string())?
            .json(body)
            .timeout(Duration::from_secs(30));
        let response = client.send(&grant, request).await.map_err(|e| e.to_string())?;
        Ok((response.status.as_u16(), response.json().unwrap_or(Value::Null)))
    })
}

/// One authenticated v2 mutation with a raw body (a file: its media type is the `Content-Type`) or none, by `POST`
/// or `DELETE`, with an idempotency key and the endpoint's origin.
pub fn send_raw(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<(&str, Vec<u8>)>,
    key: &str,
) -> Result<(u16, Value), String> {
    let origin = std::env::var("KORDLET_ORIGIN").unwrap_or_else(|_| origin_of(&endpoint.url));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("no runtime: {e}"))?;
    runtime.block_on(async {
        let client = Client::new(NetPolicy::new());
        let grant = LiveGrant::issue("owner command");
        let url = format!("{}{}", endpoint.url, path);
        let request = if method == "DELETE" {
            Request::delete(&url)
        } else {
            Request::post(&url)
        }
        .and_then(|r| r.bearer(&endpoint.token))
        .and_then(|r| r.header("origin", &origin))
        .and_then(|r| r.header("idempotency-key", key))
        .and_then(|r| r.header("accept", "application/json"))
        .map_err(|e| e.to_string())?;
        let request = match body {
            Some((content_type, bytes)) => request
                .header("content-type", content_type)
                .map_err(|e| e.to_string())?
                .body(bytes),
            None => request,
        }
        .timeout(Duration::from_secs(60));
        let response = client.send(&grant, request).await.map_err(|e| e.to_string())?;
        Ok((response.status.as_u16(), response.json().unwrap_or(Value::Null)))
    })
}

/// The text of an answer card: its markdown, then where it came from.
pub fn render_answer(card: &Value) -> String {
    let text = card.get("text").and_then(Value::as_str).unwrap_or_default();
    let source = match card.get("tier").and_then(Value::as_str) {
        Some(tier) => format!("\n\nAnswered from live state ({tier})."),
        None => String::new(),
    };
    format!("{text}{source}")
}

/// Runs the `ask` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    let question = matches.get_one::<String>("question").cloned().unwrap_or_default();
    answer(matches, &env, &format!("/api/v2/ask?q={}", encode(&question)))
}

/// Calls the ask route and prints the answer; shared by `ask` and `status`.
pub fn answer(matches: &ArgMatches, env: &dyn Fn(&str) -> Option<String>, path: &str) -> ExitCode {
    let endpoint = match endpoint(matches, env) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            eprintln!("kordlet: {error}");
            return ExitCode::from(2);
        }
    };
    match fetch(&endpoint, path) {
        Ok((200, card)) => {
            if matches.get_flag("json") {
                println!("{}", serde_json::to_string_pretty(&card).unwrap_or_default());
            } else {
                println!("{}", render_answer(&card));
            }
            ExitCode::SUCCESS
        }
        Ok((status, body)) => {
            eprintln!("kordlet: {}", failure(status, &body));
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("kordlet: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(args: &[&str]) -> ArgMatches {
        let mut all = vec!["ask"];
        all.extend_from_slice(args);
        command().get_matches_from(all)
    }

    #[test]
    fn the_command_takes_a_question_and_the_endpoint_flags() {
        let m = parse(&[
            "how is it going?",
            "--url",
            "http://127.0.0.1:1/",
            "--token-file",
            "/t",
            "--json",
        ]);
        assert_eq!(
            m.get_one::<String>("question").map(String::as_str),
            Some("how is it going?")
        );
        assert!(m.get_flag("json"));
        command().debug_assert();
    }

    #[test]
    fn the_endpoint_comes_from_flags_then_the_environment_then_the_sidecars_files() {
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "secret-token\n").unwrap();
        let flags = parse(&[
            "q",
            "--url",
            "http://127.0.0.1:9/",
            "--token-file",
            token.to_str().unwrap(),
        ]);
        let none = |_: &str| None::<String>;
        assert_eq!(
            endpoint(&flags, &none).unwrap(),
            Endpoint {
                url: "http://127.0.0.1:9".into(),
                token: "secret-token".into()
            }
        );
        // The environment fills what the flags leave out.
        let env_dir = dir.path().to_str().unwrap().to_string();
        let env = move |key: &str| match key {
            "KORDLET_URL" => Some("http://127.0.0.1:7".to_string()),
            "KORDLET_TOKEN_FILE" => Some(format!("{env_dir}/token")),
            _ => None,
        };
        let from_env = endpoint(&parse(&["q"]), &env).unwrap();
        assert_eq!(from_env.url, "http://127.0.0.1:7");
        assert_eq!(from_env.token, "secret-token");
        // The sidecar's own files are the last resort.
        let data = dir.path().join("sidecar");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join(crate::sidecar::INFO_FILE), r#"{"url": "http://127.0.0.1:5"}"#).unwrap();
        std::fs::write(data.join(crate::sidecar::TOKEN_FILE), "side-token").unwrap();
        let data_dir = data.to_str().unwrap().to_string();
        let env = move |key: &str| (key == "KORDLET_DATA_DIR").then(|| data_dir.clone());
        let found = endpoint(&parse(&["q"]), &env).unwrap();
        assert_eq!(found.url, "http://127.0.0.1:5");
        assert_eq!(found.token, "side-token");
    }

    #[test]
    fn a_missing_address_or_token_is_said_plainly() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_str().unwrap().to_string();
        let env = move |key: &str| (key == "KORDLET_DATA_DIR").then(|| data_dir.clone());
        let error = endpoint(&parse(&["q"]), &env).unwrap_err();
        assert!(error.contains("no controller address"), "{error}");
        let with_url = parse(&["q", "--url", "http://127.0.0.1:1"]);
        let error = endpoint(&with_url, &env).unwrap_err();
        assert!(error.contains("token file"), "{error}");
        std::fs::write(dir.path().join(crate::sidecar::TOKEN_FILE), "  \n").unwrap();
        assert!(endpoint(&with_url, &env).unwrap_err().contains("empty"));
    }

    #[test]
    fn queries_are_percent_encoded() {
        assert_eq!(encode("what's stuck? é"), "what%27s%20stuck%3F%20%C3%A9");
        assert_eq!(encode("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn an_answer_prints_its_text_and_its_source() {
        let card = json!({"tier": "T0", "text": "**1 task in flight**"});
        assert_eq!(
            render_answer(&card),
            "**1 task in flight**\n\nAnswered from live state (T0)."
        );
        assert_eq!(render_answer(&json!({})), "");
        assert_eq!(
            failure(403, &json!({"error": "Workspace owner authentication required"})),
            "403: Workspace owner authentication required"
        );
        assert_eq!(failure(500, &Value::Null), "500: the controller refused the request");
    }
}
