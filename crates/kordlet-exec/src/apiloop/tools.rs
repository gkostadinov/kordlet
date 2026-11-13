//! The API tool loop's tools: `read`, `search`, `edit`, `run` (P5-03), executed in the session's workspace.
//!
//! Every path is confined to the workspace: an absolute path, a `..` that leaves it, or a symbolic link that points
//! out of it is refused. `edit` replaces one exact, unique occurrence of a text (or creates a file). `run` executes an
//! argv (no shell) under the session's bounded runner and reports the exit code, which `finish` can require. Outputs
//! are clipped. A read-only session gets `read` and `search` only.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kordlet_proc::CancelToken;
use kordlet_proc::run::{BoundedCommand, CollectSink, Runner};
use serde_json::{Value, json};

/// The most bytes a tool's output carries back to the model.
pub const MAX_OUTPUT: usize = 32 * 1024;
/// The longest a `run` takes.
pub const RUN_DEADLINE: Duration = Duration::from_secs(600);

/// A tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolName {
    Read,
    Search,
    Edit,
    Run,
}

impl ToolName {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolName::Read => "read",
            ToolName::Search => "search",
            ToolName::Edit => "edit",
            ToolName::Run => "run",
        }
    }

    /// The tools of a session: read-only, or all four.
    pub fn for_session(read_only: bool) -> Vec<ToolName> {
        if read_only {
            vec![ToolName::Read, ToolName::Search]
        } else {
            vec![ToolName::Read, ToolName::Search, ToolName::Edit, ToolName::Run]
        }
    }

    /// The tool's JSON schema, as both API families take it (`finish` is added by the transport).
    pub fn schema(self) -> Value {
        match self {
            ToolName::Read => {
                json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]})
            }
            ToolName::Search => json!({"type": "object", "properties": {"pattern": {"type": "string"},
                "path": {"type": "string"}}, "required": ["pattern"]}),
            ToolName::Edit => json!({"type": "object", "properties": {"path": {"type": "string"},
                "old": {"type": "string"}, "new": {"type": "string"}}, "required": ["path", "new"]}),
            ToolName::Run => json!({"type": "object", "properties": {"argv": {"type": "array",
                "items": {"type": "string"}}}, "required": ["argv"]}),
        }
    }
}

fn clip(text: &str) -> String {
    if text.len() <= MAX_OUTPUT {
        return text.to_string();
    }
    let mut end = MAX_OUTPUT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[clipped at {MAX_OUTPUT} bytes]", &text[..end])
}

/// A path inside the workspace, or why not.
pub fn confined(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel.is_empty() || rel_path.is_absolute() {
        return Err(format!("{rel:?} is not a path inside the workspace"));
    }
    let mut out = root.to_path_buf();
    for c in rel_path.components() {
        match c {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(format!("{rel:?} leaves the workspace")),
        }
    }
    // A link (the file or a parent) that points out of the workspace is refused.
    let root_real = root.canonicalize().map_err(|e| e.to_string())?;
    let mut probe = out.clone();
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p.to_path_buf(),
            None => break,
        }
    }
    let real = probe.canonicalize().map_err(|e| e.to_string())?;
    if !real.starts_with(&root_real) {
        return Err(format!("{rel:?} resolves outside the workspace"));
    }
    Ok(out)
}

/// What a tool did: its output for the model, whether it failed, and for `run` the command and its exit code.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutcome {
    pub output: String,
    pub is_error: bool,
    pub observed: Option<(String, i32)>,
}

fn fail(why: String) -> ToolOutcome {
    ToolOutcome {
        output: why,
        is_error: true,
        observed: None,
    }
}

/// Runs one tool call in the workspace `root`.
pub fn run_tool(root: &Path, name: &str, input: &Value, runner: &Arc<dyn Runner>, cancel: &CancelToken) -> ToolOutcome {
    let text = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("");
    match name {
        "read" => {
            match confined(root, text("path")).and_then(|p| std::fs::read_to_string(p).map_err(|e| e.to_string())) {
                Ok(content) => ToolOutcome {
                    output: clip(&content),
                    is_error: false,
                    observed: None,
                },
                Err(why) => fail(why),
            }
        }
        "search" => {
            let pattern = text("pattern");
            if pattern.is_empty() {
                return fail("search needs a pattern".into());
            }
            let base = if text("path").is_empty() { "." } else { text("path") };
            let start = match confined(root, base) {
                Ok(p) => p,
                Err(why) => return fail(why),
            };
            let mut hits = Vec::new();
            let mut stack = vec![start];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else { continue };
                for e in entries.flatten() {
                    let p = e.path();
                    if p.file_name().is_some_and(|n| n == ".git") {
                        continue;
                    }
                    if p.is_dir() {
                        stack.push(p);
                    } else if let Ok(content) = std::fs::read_to_string(&p) {
                        for (n, line) in content.lines().enumerate() {
                            if line.contains(pattern) {
                                let rel = p.strip_prefix(root).unwrap_or(&p).display().to_string();
                                hits.push(format!("{rel}:{}: {line}", n + 1));
                            }
                        }
                    }
                }
            }
            hits.sort();
            ToolOutcome {
                output: clip(&hits.join("\n")),
                is_error: false,
                observed: None,
            }
        }
        "edit" => {
            let path = match confined(root, text("path")) {
                Ok(p) => p,
                Err(why) => return fail(why),
            };
            let new = text("new");
            let old = input.get("old").and_then(Value::as_str);
            let content = match old {
                None => new.to_string(),
                Some(old) => {
                    let Ok(current) = std::fs::read_to_string(&path) else {
                        return fail("the file does not exist; leave `old` out to create it".into());
                    };
                    match current.matches(old).count() {
                        1 => current.replacen(old, new, 1),
                        0 => return fail("`old` is not in the file".into()),
                        n => return fail(format!("`old` occurs {n} times; make it unique")),
                    }
                }
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, content) {
                Ok(()) => ToolOutcome {
                    output: "edited".into(),
                    is_error: false,
                    observed: None,
                },
                Err(e) => fail(e.to_string()),
            }
        }
        "run" => {
            let argv: Vec<String> = input
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            if argv.is_empty() || argv.iter().any(|a| a.contains('\0')) {
                return fail("run needs an argv".into());
            }
            let command = BoundedCommand::new(argv.iter().cloned(), root, RUN_DEADLINE);
            let mut sink = CollectSink::default();
            match runner.run(&command, &mut sink, cancel) {
                Ok(result) => {
                    let code = if result.timed_out {
                        124
                    } else {
                        result.exit_code.unwrap_or(-1)
                    };
                    let out = format!(
                        "exit {code}\n{}{}",
                        String::from_utf8_lossy(&sink.stdout),
                        String::from_utf8_lossy(&sink.stderr)
                    );
                    ToolOutcome {
                        output: clip(&out),
                        is_error: code != 0,
                        observed: Some((argv.join(" "), code)),
                    }
                }
                Err(e) => fail(format!("the command could not run: {e:?}")),
            }
        }
        other => fail(format!("unknown tool `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_stay_inside_the_workspace_and_run_reports_its_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "alpha\nbeta\n").unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), root.join("link.txt")).unwrap();
        let runner: Arc<dyn Runner> = Arc::new(kordlet_proc::run::SystemRunner);
        let cancel = CancelToken::new();
        let go = |name: &str, input: Value| run_tool(&root, name, &input, &runner, &cancel);
        assert_eq!(go("read", json!({"path": "src/a.txt"})).output, "alpha\nbeta\n");
        for bad in ["../secret.txt", "/etc/hosts", ""] {
            assert!(go("read", json!({"path": bad})).is_error, "{bad}");
        }
        #[cfg(unix)]
        assert!(
            go("read", json!({"path": "link.txt"})).is_error,
            "a link out of the workspace"
        );
        assert!(
            go("search", json!({"pattern": "beta"}))
                .output
                .contains("src/a.txt:2: beta")
        );
        assert!(!go("edit", json!({"path": "src/a.txt", "old": "beta", "new": "gamma"})).is_error);
        assert!(go("edit", json!({"path": "src/a.txt", "old": "nope", "new": "x"})).is_error);
        assert!(
            std::fs::read_to_string(root.join("src/a.txt"))
                .unwrap()
                .contains("gamma")
        );
        let ok = go("run", json!({"argv": ["git", "--version"]}));
        assert_eq!(ok.observed.as_ref().map(|o| o.1), Some(0));
        let bad = go("run", json!({"argv": ["git", "no-such-command"]}));
        assert!(bad.is_error && bad.observed.as_ref().is_some_and(|o| o.1 != 0));
        assert_eq!(ToolName::for_session(true), [ToolName::Read, ToolName::Search]);
    }
}
