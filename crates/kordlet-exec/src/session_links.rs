//! Truthful local resume metadata, with no invented desktop URL scheme.
//!
//! Port of `swarmhub/session_links.py:11-81`. [`session_record`] builds copyable instructions for the original
//! worker's user and worktree. It never starts a CLI, opens an app, reads a saved transcript or makes a session
//! appear on another device; it is called with the worker's actual trusted working directory, never a model-reported
//! path. What differs per CLI (the resume command, the flag that turns saving off, the hint) is data of the
//! provider's [`CliSpec`].

use serde::Serialize;
use serde_json::Value;

use crate::registry::{CliSpec, Registry};

/// Why a record cannot be made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LinkError(pub String);

fn invalid<T>(what: &str) -> Result<T, LinkError> {
    Err(LinkError(format!("Invalid {what}")))
}

/// `[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}` (`session_links.valid_session_id`).
pub fn valid_session_id(value: &str) -> bool {
    let n = value.chars().count();
    (1..=160).contains(&n)
        && value.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

/// `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}` (`config.identifier`).
pub fn identifier(value: &str, name: &str) -> Result<String, LinkError> {
    let n = value.chars().count();
    let ok = (1..=96).contains(&n)
        && value.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if ok { Ok(value.to_string()) } else { invalid(name) }
}

/// Whether the saved session of an invocation persists (`session_links.command_persistent`): it does unless the
/// actual argument list, enrollment arguments and isolation flags included, carries the CLI's flag that turns
/// saving off, alone or as `flag=value`. The first element is the program and is not looked at. This records the
/// requested persistence policy, not proof that local history will exist forever.
pub fn command_persistent(cli: &CliSpec, argv: &[String]) -> Result<bool, LinkError> {
    if argv.is_empty() {
        return invalid("harness invocation");
    }
    let flag = cli.persistence_off_flag.as_str();
    Ok(!argv[1..]
        .iter()
        .any(|a| a == flag || a.strip_prefix(flag).is_some_and(|rest| rest.starts_with('='))))
}

/// `shlex.quote`.
pub fn posix_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `PureWindowsPath(path).is_absolute()`: a drive and a root, or a UNC `\\host\share`.
fn is_windows_absolute(path: &str) -> bool {
    let chars: Vec<char> = path.chars().collect();
    let sep = |c: char| c == '\\' || c == '/';
    if chars.len() >= 3 && chars[0].is_alphabetic() && chars[1] == ':' && sep(chars[2]) {
        return true;
    }
    if chars.len() >= 2 && sep(chars[0]) && sep(chars[1]) {
        let rest: String = chars[2..].iter().collect();
        let mut parts = rest.split(['\\', '/']);
        return parts.next().is_some_and(|h| !h.is_empty()) && parts.next().is_some_and(|s| !s.is_empty());
    }
    false
}

/// The copyable resume instructions of one saved session. Serialises to v1's shape.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ResumeRecord {
    pub harness: String,
    pub id: String,
    pub session_id: String,
    pub cwd: String,
    pub machine: String,
    pub worker_id: String,
    pub stage: String,
    pub persistent: bool,
    pub resumable: bool,
    pub resume_argv: Vec<String>,
    pub copy_command: Option<String>,
    /// `powershell` or `posix`.
    pub shell: String,
    pub desktop_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation_url: Option<String>,
}

impl ResumeRecord {
    /// The v1 wire shape.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// What a worker knows about the session it ran.
#[derive(Debug, Clone)]
pub struct SessionFacts<'a> {
    /// v1's name of the CLI.
    pub harness: &'a str,
    pub session_id: &'a str,
    /// The worker's actual working directory.
    pub cwd: &'a str,
    pub machine: &'a str,
    pub worker: &'a str,
    pub stage: &'a str,
    /// Whether the invocation saved the session; see [`command_persistent`].
    pub persistent: bool,
    /// `windows`, `win32`, `nt`, `posix`, `linux`, `darwin` or `macos`; `None` reads it from the directory.
    pub platform: Option<&'a str>,
}

/// Builds the record (`session_links.session_record`). An unknown CLI, a session id that is not the bounded
/// grammar, a machine, worker or stage that is not an identifier, a directory that is not absolute on its worker
/// or has control characters, or a platform that does not match the directory is refused.
pub fn session_record(registry: &Registry, facts: &SessionFacts<'_>) -> Result<ResumeRecord, LinkError> {
    let Some(cli) = registry.by_harness(facts.harness).and_then(|s| s.cli.as_ref()) else {
        return invalid("harness session ID");
    };
    if !valid_session_id(facts.session_id) {
        return invalid("harness session ID");
    }
    let machine = identifier(facts.machine, "session machine")?;
    let worker = identifier(facts.worker, "session worker")?;
    let stage = identifier(facts.stage, "session stage")?;
    let cwd = facts.cwd;
    let n = cwd.chars().count();
    if !(1..=4096).contains(&n) || cwd.chars().any(|c| (c as u32) < 32 || c as u32 == 127) {
        return invalid("session working directory");
    }
    let windows_path = is_windows_absolute(cwd);
    if !windows_path && !cwd.starts_with('/') {
        return Err(LinkError(
            "Session working directory must be absolute on its worker".into(),
        ));
    }
    let windows = match facts.platform {
        None => windows_path,
        Some("windows" | "win32" | "nt") => true,
        Some("posix" | "linux" | "darwin" | "macos") => false,
        Some(_) => return Err(LinkError("Unknown session platform".into())),
    };
    if windows != windows_path {
        return Err(LinkError(
            "Session platform does not match the worker's directory".into(),
        ));
    }
    let resumable = facts.persistent && stage != "evidence_answer";
    let mut record = ResumeRecord {
        harness: facts.harness.to_string(),
        id: facts.session_id.to_string(),
        session_id: facts.session_id.to_string(),
        cwd: cwd.to_string(),
        machine: machine.clone(),
        worker_id: worker,
        stage: stage.clone(),
        persistent: facts.persistent,
        resumable,
        resume_argv: Vec::new(),
        copy_command: None,
        shell: if windows { "powershell" } else { "posix" }.to_string(),
        desktop_hint: String::new(),
        documentation_url: None,
    };
    if !resumable {
        record.desktop_hint = if stage == "evidence_answer" {
            "This context-only session was not saved for resuming."
        } else {
            "This harness invocation disabled saved sessions; no resume command is available."
        }
        .to_string();
        return Ok(record);
    }
    let argv: Vec<String> = cli
        .resume_argv
        .iter()
        .map(|a| a.replace("{id}", facts.session_id))
        .collect();
    record.copy_command = Some(if windows {
        format!(
            "Set-Location -LiteralPath {}; if ($?) {{ & {} }}",
            ps_quote(cwd),
            argv.iter().map(|a| ps_quote(a)).collect::<Vec<_>>().join(" ")
        )
    } else {
        format!(
            "cd -- {} && {}",
            posix_quote(cwd),
            argv.iter().map(|a| posix_quote(a)).collect::<Vec<_>>().join(" ")
        )
    });
    record.resume_argv = argv;
    record.desktop_hint = cli.resume_hint.replace("{machine}", &machine);
    record.documentation_url = cli.documentation_url.clone();
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn golden() -> Value {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../conformance/fixtures/golden/session_links.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn str_arg<'a>(kw: &'a Value, key: &str) -> Option<&'a str> {
        kw.get(key).and_then(Value::as_str)
    }

    /// Every case of v1's golden file: the same value, or a refusal where v1 raised.
    #[test]
    fn session_record_matches_v1_golden_cases() {
        let registry = Registry::builtin();
        let file = golden();
        let group = &file["groups"][0];
        assert_eq!(group["function"], "swarmhub.session_links.session_record");
        let mut checked = 0;
        for case in group["cases"].as_array().unwrap() {
            let kw = &case["kwargs"];
            let result = match kw.get("persistent") {
                Some(Value::Bool(persistent)) => session_record(
                    &registry,
                    &SessionFacts {
                        harness: str_arg(kw, "harness").unwrap_or(""),
                        session_id: str_arg(kw, "session_id").unwrap_or(""),
                        cwd: str_arg(kw, "cwd").unwrap_or(""),
                        machine: str_arg(kw, "machine").unwrap_or(""),
                        worker: str_arg(kw, "worker").unwrap_or(""),
                        stage: str_arg(kw, "stage").unwrap_or(""),
                        persistent: *persistent,
                        platform: str_arg(kw, "platform"),
                    },
                ),
                // A non-boolean persistence cannot be expressed: the type refuses it, as v1 did.
                _ => Err(LinkError("persistence must be explicit".into())),
            };
            match (case["expect"].get("value"), result) {
                (Some(want), Ok(got)) => assert_eq!(&got.to_json(), want, "{}", case["name"]),
                (None, Err(_)) => {}
                (want, got) => panic!("{}: expected {want:?}, got {got:?}", case["name"]),
            }
            checked += 1;
        }
        assert!(checked >= 20, "{checked}");
    }

    #[test]
    fn command_persistent_and_session_ids_match_v1_golden_cases() {
        let registry = Registry::builtin();
        let file = golden();
        for case in file["groups"][1]["cases"].as_array().unwrap() {
            let args = case["args"].as_array().unwrap();
            let cli = registry
                .by_harness(args[0].as_str().unwrap())
                .and_then(|s| s.cli.as_ref());
            let argv: Option<Vec<String>> = args[1]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .unwrap_or(None);
            let got = match (cli, argv) {
                (Some(cli), Some(argv)) => command_persistent(cli, &argv).ok(),
                _ => None,
            };
            let want = case["expect"].get("value").and_then(Value::as_bool);
            assert_eq!(got, want, "{}", case["name"]);
        }
        for case in file["groups"][2]["cases"].as_array().unwrap() {
            let id = case["args"][0].as_str().unwrap_or("");
            assert_eq!(
                Some(valid_session_id(id)),
                case["expect"]["value"].as_bool(),
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn quoting_keeps_a_hostile_path_one_word() {
        assert_eq!(posix_quote("a b"), "'a b'");
        assert_eq!(posix_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(posix_quote(""), "''");
        assert_eq!(posix_quote("/a/b-c_d.e"), "/a/b-c_d.e");
        assert_eq!(ps_quote("C:\\x's"), "'C:\\x''s'");
        assert_eq!(json!(posix_quote("$(touch x)")), json!("'$(touch x)'"));
    }

    #[test]
    fn an_evidence_answer_never_has_a_resume_command() {
        let registry = Registry::builtin();
        let facts = SessionFacts {
            harness: "claude",
            session_id: "abc",
            cwd: "/w",
            machine: "host-a",
            worker: "worker-1",
            stage: "evidence_answer",
            persistent: true,
            platform: None,
        };
        let record = session_record(&registry, &facts).unwrap();
        assert!(!record.resumable && record.copy_command.is_none() && record.resume_argv.is_empty());
    }
}
