//! The strict `finish` of the API tool loop (P5-03).
//!
//! A session ends only through a `finish` call: `{summary, commands: [...]}`. Where the phase demands evidence
//! (`FinishCheck::NeedsCommand`: an implementation or a repair), every command the finish names must have been run in
//! this session through the `run` tool and exited 0, and it must name at least one. A model that claims success
//! without an observed command is told so and does not finish.

use serde_json::{Value, json};

/// What a phase's finish must show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishCheck {
    /// A summary is enough (a judge, a concierge answer).
    None,
    /// At least one named command, each observed in the session with exit code 0.
    NeedsCommand,
}

/// Checks a `finish` call against the commands the session ran; answers the session's result.
pub fn check_finish(check: &FinishCheck, input: &Value, observed: &[(String, i32)]) -> Result<Value, String> {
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
                None => return Err(format!("`{cmd}` was not run in this session")),
                Some((_, code)) if *code != 0 => return Err(format!("`{cmd}` exited {code}")),
                Some(_) => {}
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
        assert!(check_finish(&FinishCheck::NeedsCommand, &input(json!(["make test"])), &ran).is_ok());
        assert_eq!(
            check_finish(&FinishCheck::NeedsCommand, &input(json!(["make lint"])), &ran).unwrap_err(),
            "`make lint` exited 2"
        );
        assert!(check_finish(&FinishCheck::NeedsCommand, &input(json!(["cargo test"])), &ran).is_err());
        assert!(check_finish(&FinishCheck::NeedsCommand, &input(json!([])), &ran).is_err());
        assert!(check_finish(&FinishCheck::None, &input(json!([])), &[]).is_ok());
        assert!(check_finish(&FinishCheck::None, &json!({"summary": " "}), &[]).is_err());
    }
}
