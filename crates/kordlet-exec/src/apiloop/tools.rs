//! The API tool loop's tools: `read`, `search`, `edit`, `run` (P5-03), executed in the session's workspace.
//!
//! Every path is confined to the workspace: an absolute path, a `..` that leaves it, or a path through any symbolic
//! link (inside or out, dangling or not) is refused, so `edit` can never write through a link `run` made. `search`
//! walks real files only, never a link, and stops after [`MAX_WALK`] entries. `edit` replaces one exact, unique
//! occurrence of a text (or creates a file). `read`, `search` and `edit` touch regular files only, opened without
//! following a link and without blocking on a FIFO, never a file with a second hard link (which could be a file
//! outside the workspace), and at most [`MAX_FILE`] bytes. Each is reached from the workspace's directory descriptor
//! one component at a time with `O_NOFOLLOW` (`kordlet_proc::fs::read_beneath`, `write_beneath`, which also makes the
//! directories of a new file that way), so a link swapped in after the path was checked is refused, not followed. The
//! sandbox profile's deny list names places outside the workspace, which these tools never reach. `run` executes an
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
/// The most directory entries one `search` looks at.
pub const MAX_WALK: usize = 50_000;
/// The largest file `search` reads.
pub const MAX_SEARCH_FILE: u64 = 4 * 1024 * 1024;
/// The largest file `read` and `edit` touch, and the largest file `edit` writes.
pub const MAX_FILE: u64 = 4 * 1024 * 1024;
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

/// The text of the regular file `path` beneath `root`, at most `max` bytes, reached from `root`'s descriptor one
/// component at a time without following a link (`kordlet_proc::fs::read_beneath`), or why not.
fn read_text(root: &Path, path: &Path, max: u64) -> Result<String, String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| "the path is outside the workspace".to_string())?;
    let bytes = kordlet_proc::fs::read_beneath(root, rel, max).map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|_| "the file is not text".to_string())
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
    // No component below the root may be a link: one pointing out leaks, and one pointing in can be swapped later.
    let mut probe = root.to_path_buf();
    for c in rel_path.components() {
        let Component::Normal(part) = c else { continue };
        probe.push(part);
        match std::fs::symlink_metadata(&probe) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{rel:?} goes through a symbolic link"));
            }
            Ok(_) => {}
            // Nothing exists from here on, so nothing below can be a link.
            Err(_) => break,
        }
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
        "read" => match confined(root, text("path")).and_then(|p| read_text(root, &p, MAX_FILE)) {
            Ok(content) => ToolOutcome {
                output: clip(&content),
                is_error: false,
                observed: None,
            },
            Err(why) => fail(why),
        },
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
            let mut seen = 0usize;
            'walk: while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else { continue };
                for e in entries.flatten() {
                    seen += 1;
                    if seen > MAX_WALK {
                        hits.push(format!("[search stopped after {MAX_WALK} entries; narrow the path]"));
                        break 'walk;
                    }
                    let p = e.path();
                    if p.file_name().is_some_and(|n| n == ".git") {
                        continue;
                    }
                    // The entry's own type: a link is never followed.
                    let Ok(kind) = e.file_type() else { continue };
                    if kind.is_dir() {
                        stack.push(p);
                    } else if kind.is_file()
                        && let Ok(content) = read_text(root, &p, MAX_SEARCH_FILE)
                    {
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
                    let current = match read_text(root, &path, MAX_FILE) {
                        Ok(current) => current,
                        Err(_) if std::fs::symlink_metadata(&path).is_err() => {
                            return fail("the file does not exist; leave `old` out to create it".into());
                        }
                        Err(why) => return fail(why),
                    };
                    match current.matches(old).count() {
                        1 => current.replacen(old, new, 1),
                        0 => return fail("`old` is not in the file".into()),
                        n => return fail(format!("`old` occurs {n} times; make it unique")),
                    }
                }
            };
            let rel = path.strip_prefix(root).unwrap_or(&path);
            match kordlet_proc::fs::write_beneath(root, rel, content.as_bytes(), MAX_FILE, true) {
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
                    let no_op = super::finish::is_no_op(&argv);
                    let out = format!(
                        "exit {code}{}\n{}{}",
                        if no_op {
                            " (shows nothing about the work; not evidence for finish)"
                        } else {
                            ""
                        },
                        String::from_utf8_lossy(&sink.stdout),
                        String::from_utf8_lossy(&sink.stderr)
                    );
                    ToolOutcome {
                        output: clip(&out),
                        is_error: code != 0,
                        observed: (!no_op).then(|| (super::finish::command_key(&argv), code)),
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
        {
            assert!(
                go("read", json!({"path": "link.txt"})).is_error,
                "a link out of the workspace"
            );
            // A dangling link out, and a link to a directory out: neither is written through or searched.
            std::os::unix::fs::symlink(tmp.path().join("later.txt"), root.join("dangling.txt")).unwrap();
            assert!(go("edit", json!({"path": "dangling.txt", "new": "x"})).is_error);
            assert!(!tmp.path().join("later.txt").exists(), "nothing was written outside");
            std::fs::create_dir_all(tmp.path().join("outside")).unwrap();
            std::fs::write(tmp.path().join("outside/o.txt"), "beta outside").unwrap();
            std::os::unix::fs::symlink(tmp.path().join("outside"), root.join("out")).unwrap();
            std::os::unix::fs::symlink(&root, root.join("src/loop")).unwrap();
            assert!(go("edit", json!({"path": "out/new.txt", "new": "x"})).is_error);
            assert!(
                go("read", json!({"path": "src/loop/a.txt"})).is_error,
                "a link inside is refused too"
            );
            let found = go("search", json!({"pattern": "beta"})).output;
            assert!(!found.contains("outside") && !found.contains("loop"), "{found}");
        }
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
        let ok = go("run", json!({"argv": ["rustc", "--print", "sysroot"]}));
        assert_eq!(ok.observed, Some(("rustc --print sysroot".to_string(), 0)));
        assert_eq!(
            go("run", json!({"argv": ["true"]})).observed,
            None,
            "a no-op is not evidence"
        );
        let bad = go("run", json!({"argv": ["rustc", "--no-such-flag"]}));
        assert!(bad.is_error && bad.observed.as_ref().is_some_and(|o| o.1 != 0));
        assert_eq!(ToolName::for_session(true), [ToolName::Read, ToolName::Search]);
    }
}
