//! The improver's read-only trace tree (`ARCHITECTURE.md` 7.4, 7.6, P7-02). A frozen safety surface (F6).
//!
//! A virtual tree served through API-loop tools. The one exception is the improver on a worker's harness login
//! (`crate::improver::bundle`, owner decision 2026-11-16): the same tree is then sent as the read-only files of a
//! workspace model call to a worker in the controller's model-call allowlist, which deletes them after the call. Gate
//! and sealed cases are never in it, either way:
//!
//! ```text
//! /corpus/dev/<case>/{task.md, kit/, transcript.jsonl, diff.patch, checks.json, review.json, owner_actions.json,
//!                     timeline.json}
//! /archive/<variant>/...
//! /weaknesses/...
//! ```
//!
//! Only the `dev` split is mounted: gate and sealed cases never appear. Paths are absolute, `/`-separated and
//! normalised; `..` and anything outside the three roots are refused. The tools are `list`, `read` and `search`;
//! the only write-backs the improver has are `kit.propose` and `gate.decide`, both through the controller
//! ([`write_back_allowed`]).

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// The roots of the tree.
pub const ROOTS: &[&str] = &["/corpus/dev/", "/archive/", "/weaknesses/"];
/// The longest text a read answers.
pub const MAX_READ: usize = 64 * 1024;
/// The most search hits answered.
pub const MAX_HITS: usize = 200;
/// The longest line a search hit shows.
pub const MAX_HIT_LINE: usize = 500;

/// The tree.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TraceFs {
    files: BTreeMap<String, Vec<u8>>,
}

/// Why a path was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TraceError {
    #[error("not a path of the trace tree")]
    Outside,
    #[error("no such file")]
    Missing,
}

/// The normal form of a path, if it lies under one of the roots.
pub fn normalise(path: &str) -> Result<String, TraceError> {
    if !path.starts_with('/') || path.contains('\0') || path.contains('\\') {
        return Err(TraceError::Outside);
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(TraceError::Outside),
            s => parts.push(s),
        }
    }
    let out = format!("/{}", parts.join("/"));
    let dir = format!("{out}/");
    if ROOTS.iter().any(|r| dir.starts_with(r) || *r == dir) {
        Ok(out)
    } else {
        Err(TraceError::Outside)
    }
}

impl TraceFs {
    pub fn new() -> TraceFs {
        TraceFs::default()
    }

    /// Mounts a file. A path outside the roots (a gate or sealed case) is refused.
    pub fn mount(&mut self, path: &str, bytes: impl Into<Vec<u8>>) -> Result<(), TraceError> {
        let p = normalise(path)?;
        self.files.insert(p, bytes.into());
        Ok(())
    }

    /// The entries directly under a directory.
    pub fn list(&self, dir: &str) -> Result<Vec<String>, TraceError> {
        let d = normalise(dir)?;
        let prefix = format!("{d}/");
        let mut out: Vec<String> = self
            .files
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix))
            .map(|rest| match rest.split_once('/') {
                Some((name, _)) => format!("{name}/"),
                None => rest.to_string(),
            })
            .collect();
        out.dedup();
        Ok(out)
    }

    /// A file's text, clipped.
    pub fn read(&self, path: &str) -> Result<String, TraceError> {
        let p = normalise(path)?;
        let bytes = self.files.get(&p).ok_or(TraceError::Missing)?;
        let text = String::from_utf8_lossy(bytes);
        let mut end = text.len().min(MAX_READ);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(text[..end].to_string())
    }

    /// Lines containing `needle` under a directory, as `path:line: text`.
    pub fn search(&self, dir: &str, needle: &str) -> Result<Vec<String>, TraceError> {
        let d = normalise(dir)?;
        let prefix = format!("{d}/");
        let mut hits = Vec::new();
        for (path, bytes) in self.files.range(prefix.clone()..) {
            if !path.starts_with(&prefix) {
                break;
            }
            for (n, line) in String::from_utf8_lossy(bytes).lines().enumerate() {
                if !needle.is_empty() && line.contains(needle) {
                    let shown: String = line.chars().take(MAX_HIT_LINE).collect();
                    hits.push(format!("{path}:{}: {shown}", n + 1));
                    if hits.len() >= MAX_HITS {
                        return Ok(hits);
                    }
                }
            }
        }
        Ok(hits)
    }

    /// The API-loop tool schemas the improver gets for the tree.
    pub fn tool_schemas() -> Vec<(&'static str, Value)> {
        vec![
            (
                "trace_list",
                json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            ),
            (
                "trace_read",
                json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            ),
            (
                "trace_search",
                json!({"type": "object", "properties": {"path": {"type": "string"},
                "text": {"type": "string"}}, "required": ["path", "text"]}),
            ),
        ]
    }

    /// Runs one tree tool; answers its output and whether it failed.
    pub fn run_tool(&self, name: &str, input: &Value) -> (String, bool) {
        let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or("");
        let out = match name {
            "trace_list" => self.list(s("path")).map(|v| v.join("\n")),
            "trace_read" => self.read(s("path")),
            "trace_search" => self.search(s("path"), s("text")).map(|v| v.join("\n")),
            _ => return (format!("unknown tool `{name}`"), true),
        };
        match out {
            Ok(text) => (text, false),
            Err(e) => (e.to_string(), true),
        }
    }
}

/// The controller routes the eval token may call that change anything: exactly the two write-backs.
pub const WRITE_BACKS: &[(&str, &str)] = &[
    ("POST", "/api/v2/learning/kit.propose"),
    ("POST", "/api/v2/learning/gate.decide"),
];

/// Whether the eval token may call `method path`: any read (`GET`, `HEAD`) of the learning API, and only the two
/// write-backs that change anything.
pub fn write_back_allowed(method: &str, path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    // No dot segments or escapes: the path is matched as written, so nothing may normalise it into another route.
    if path.contains("..") || path.contains('%') || path.contains("//") || path.contains('\\') {
        return false;
    }
    match method {
        "GET" | "HEAD" => path.starts_with("/api/v2/learning/"),
        _ => WRITE_BACKS.iter().any(|(m, p)| *m == method && *p == path),
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_is_read_only_dev_only_and_confined() {
        let mut fs = TraceFs::new();
        fs.mount("/corpus/dev/c1/task.md", "Add a CSV export.").unwrap();
        fs.mount("/corpus/dev/c1/checks.json", "{\"t1\": \"pass\"}").unwrap();
        fs.mount("/archive/v1/kit.toml", "id = \"x\"").unwrap();
        assert_eq!(fs.mount("/corpus/gate/c9/task.md", "hidden"), Err(TraceError::Outside));
        assert_eq!(
            fs.mount("/corpus/sealed/c9/task.md", "hidden"),
            Err(TraceError::Outside)
        );
        assert_eq!(fs.list("/corpus/dev").unwrap(), ["c1/"]);
        assert_eq!(fs.list("/corpus/dev/c1").unwrap(), ["checks.json", "task.md"]);
        assert_eq!(fs.read("/corpus/dev/c1/task.md").unwrap(), "Add a CSV export.");
        for bad in [
            "/corpus/dev/../gate/c9/task.md",
            "corpus/dev/c1/task.md",
            "/etc/passwd",
            "/",
        ] {
            assert!(fs.read(bad).is_err(), "{bad}");
        }
        assert_eq!(fs.search("/corpus", "CSV").unwrap_err(), TraceError::Outside);
        assert_eq!(
            fs.search("/corpus/dev", "CSV").unwrap(),
            ["/corpus/dev/c1/task.md:1: Add a CSV export."]
        );
        let (out, err) = fs.run_tool("trace_read", &json!({"path": "/archive/v1/kit.toml"}));
        assert!(!err && out.contains("id"));
        assert!(fs.run_tool("trace_write", &json!({})).1);
    }

    #[test]
    fn the_eval_token_may_change_nothing_but_the_two_write_backs() {
        assert!(write_back_allowed("POST", "/api/v2/learning/kit.propose"));
        assert!(write_back_allowed("POST", "/api/v2/learning/gate.decide"));
        assert!(write_back_allowed("GET", "/api/v2/learning/variants"));
        for (m, p) in [
            ("POST", "/api/v2/cards"),
            ("POST", "/api/v2/learning/promote"),
            ("DELETE", "/api/v2/learning/kit.propose"),
            ("PUT", "/api/v2/learning/gate.decide"),
            ("GET", "/api/v2/cards"),
            ("POST", "/api/v2/runs/r1/retry"),
            ("GET", "/api/v2/learning/../cards"),
            ("GET", "/api/v2/learning/%2e%2e/cards"),
        ] {
            assert!(!write_back_allowed(m, p), "{m} {p}");
        }
    }
}
