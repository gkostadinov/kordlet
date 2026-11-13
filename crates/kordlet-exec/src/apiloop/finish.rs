//! The strict `finish` of the API tool loop (P5-03).
//!
//! A session ends only through a `finish` call: `{summary, commands: [...]}`. Where the phase demands evidence
//! (`FinishCheck::NeedsCommand`: an implementation or a repair), every command the finish names must have been run in
//! this session through the `run` tool and exited 0 after the session's last edit, and it must name at least one. A
//! command that shows nothing (`true`, `echo`, `sh -c true`, ...) is not evidence. Where the phase names its own check
//! commands, each of them must be among the observed ones. Commands are keyed by their argv ([`command_key`]), so
//! `["make test"]` and `["make", "test"]` are different commands. A model that claims success without an observed
//! command is told so and does not finish.

use serde_json::{Value, json};

/// What a phase's finish must show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishCheck {
    /// A summary is enough (a judge, a concierge answer).
    None,
    /// At least one named command, each observed in the session with exit code 0.
    NeedsCommand,
}

/// The key a command is observed and named by: its argv joined with spaces, each argument that holds whitespace, a
/// quote or a backslash single-quoted (shell style), so no two argvs share a key.
pub fn command_key(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if !a.is_empty()
                && !a
                    .chars()
                    .any(|c| c.is_whitespace() || c == '\'' || c == '"' || c == '\\')
            {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a command shows nothing about the work: a no-op, a print, a sleep, or a shell running only those.
pub fn is_no_op(argv: &[String]) -> bool {
    const NO_OP: [&str; 11] = [
        "true", ":", "echo", "printf", "sleep", "exit", "yes", "env", "test", "[", "cat",
    ];
    let Some(first) = argv.first() else {
        return true;
    };
    let name = first.rsplit('/').next().unwrap_or(first);
    if NO_OP.contains(&name) {
        return true;
    }
    if matches!(name, "sh" | "bash" | "zsh" | "dash") {
        // `sh -c <script>`: a script whose every command is a no-op shows nothing either.
        if let Some(script) = argv.iter().skip_while(|a| a.as_str() != "-c").nth(1) {
            return script
                .split([';', '&', '|', '\n'])
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .all(|c| {
                    let words: Vec<String> = c.split_whitespace().map(str::to_string).collect();
                    is_no_op(&words)
                });
        }
    }
    false
}

/// Checks a `finish` call against the commands the session ran since its last edit (keyed by [`command_key`]) and the
/// phase's own check commands (`required`, same keys); answers the session's result.
pub fn check_finish(
    check: &FinishCheck,
    input: &Value,
    observed: &[(String, i32)],
    required: &[String],
) -> Result<Value, String> {
    let summary = input.get("summary").and_then(Value::as_str).unwrap_or("").trim();
    if summary.is_empty() {
        return Err("a finish needs a summary".into());
    }
    let named: Vec<&str> = input
        .get("commands")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if *check == FinishCheck::NeedsCommand {
        if named.is_empty() {
            return Err("this phase needs a command that shows the result; run one and name it".into());
        }
        for cmd in &named {
            match observed.iter().rev().find(|(c, _)| c == cmd) {
                None => return Err(format!("`{cmd}` was not run in this session since the last edit")),
                Some((_, code)) if *code != 0 => return Err(format!("`{cmd}` exited {code}")),
                Some(_) => {}
            }
        }
        for req in required {
            if !named.iter().any(|n| n == req) {
                return Err(format!("this phase checks with `{req}`; run it and name it"));
            }
        }
    }
    Ok(json!({"summary": summary, "commands": named}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claimed_command_must_have_run_and_passed() {
        let ran = vec![("make test".to_string(), 0), ("make lint".to_string(), 2)];
        let input = |cmds: Value| json!({"summary": "fixed", "commands": cmds});
        let needs = FinishCheck::NeedsCommand;
        assert!(check_finish(&needs, &input(json!(["make test"])), &ran, &[]).is_ok());
        assert_eq!(
            check_finish(&needs, &input(json!(["make lint"])), &ran, &[]).unwrap_err(),
            "`make lint` exited 2"
        );
        assert!(check_finish(&needs, &input(json!(["cargo test"])), &ran, &[]).is_err());
        assert!(check_finish(&needs, &input(json!([])), &ran, &[]).is_err());
        assert!(check_finish(&FinishCheck::None, &input(json!([])), &[], &[]).is_ok());
        assert!(check_finish(&FinishCheck::None, &json!({"summary": " "}), &[], &[]).is_err());
        // The phase's own check must be among the named commands.
        assert!(check_finish(&needs, &input(json!(["make test"])), &ran, &["cargo test".into()]).is_err());
    }

    #[test]
    fn argv_keys_do_not_collide_and_no_ops_are_not_evidence() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(command_key(&v(&["make", "test"])), "make test");
        assert_ne!(command_key(&v(&["make test"])), command_key(&v(&["make", "test"])));
        for no_op in [
            &["true"][..],
            &["/bin/echo", "ok"],
            &["sh", "-c", "true; echo done"],
            &["bash", "-c", "exit 0"],
        ] {
            assert!(is_no_op(&v(no_op)), "{no_op:?}");
        }
        for real in [&["cargo", "test"][..], &["sh", "-c", "make test && echo ok"]] {
            assert!(!is_no_op(&v(real)), "{real:?}");
        }
    }
}
