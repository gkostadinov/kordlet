//! Differential testing against v1's pure functions.
//!
//! [`PyFunc`] keeps one `python3 conformance/python/pure_shim.py` process and calls a named v1 function on JSON
//! input. [`differential`] is the property-test helper the domain packages use: proptest generates inputs, each
//! input goes to v1 and to the Rust port, and the two decisions must be equal.
//!
//! Decisions are compared as JSON: `{"value": <return value>}`, or `{"raises": "<exception class>"}` when v1 raises
//! (the message is context, not part of the decision). A crate that the test kit depends on is compiled twice in
//! its own tests, so this module's signatures name only JSON values, proptest strategies and closures.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use proptest::strategy::Strategy;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use serde_json::{Value, json};

use crate::scenario::python_executable;

/// The pure functions of each policy family (build plan 3.8).
pub fn policy_functions(policy: &str) -> &'static [&'static str] {
    match policy {
        "recovery" => &[
            "recovery.decide_recovery",
            "recovery.classify_failure",
            "recovery.billed_cost",
        ],
        "publication" => &[
            "publication.direct_push_allowed",
            "publication.merge_proof_verified",
            "controller.validate_plan",
        ],
        "eligibility" => &["controller.eligible"],
        "destination" => &["ci_recovery.validate_destination", "ci_recovery.caught_up_mechanically"],
        _ => &[],
    }
}

/// The repository root this test kit was built in.
pub fn repo_root() -> PathBuf {
    if let Some(root) = std::env::var_os("KORDLET_REPO_ROOT") {
        return PathBuf::from(root);
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A running pure-function shim.
pub struct PyFunc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PyFunc {
    /// Starts the shim of the repository at `root`.
    pub fn start(root: &Path) -> std::io::Result<PyFunc> {
        let mut child = Command::new(python_executable())
            .arg(root.join("conformance").join("python").join("pure_shim.py"))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| std::io::Error::other("no stdin"))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?);
        Ok(PyFunc { child, stdin, stdout })
    }

    /// Sends one request as is (`{"call": ..., "args": [...], "kwargs": {...}}` or an adapter's fields) and returns
    /// the decision.
    pub fn request(&mut self, request: &Value) -> std::io::Result<Value> {
        writeln!(self.stdin, "{request}")?;
        self.stdin.flush()?;
        let mut line = String::new();
        if self.stdout.read_line(&mut line)? == 0 {
            return Err(std::io::Error::other("the pure-function shim exited"));
        }
        let reply: Value = serde_json::from_str(&line).map_err(|e| std::io::Error::other(e.to_string()))?;
        if let Some(name) = reply.get("unknown") {
            return Err(std::io::Error::other(format!(
                "v1 function {name} is not callable through the shim"
            )));
        }
        if let Some(problem) = reply.get("invalid") {
            return Err(std::io::Error::other(format!(
                "the shim could not read the request: {problem}"
            )));
        }
        Ok(reply)
    }

    /// Calls `function(*args, **kwargs)`.
    pub fn call(&mut self, function: &str, args: Value, kwargs: Value) -> std::io::Result<Value> {
        self.request(&json!({"call": function, "args": args, "kwargs": kwargs}))
    }
}

impl Drop for PyFunc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The decision part of a reply: the value, or the exception class without its message.
pub fn decision(reply: &Value) -> Value {
    match reply.get("raises") {
        Some(class) => json!({"raises": class}),
        None => json!({"value": reply.get("value").cloned().unwrap_or(Value::Null)}),
    }
}

/// Runs a differential property test: for every generated request, v1's decision (through the shim) must equal
/// `rust_fn(request)`. The request is the shim's request (`{"args": [...], "kwargs": {...}}` or an adapter's
/// fields); `call` is filled in from `function`. `rust_fn` returns `{"value": ...}` or `{"raises": "<class>"}`.
///
/// The number of cases is `KORDLET_PYFUNC_CASES` (default 64). A difference fails with the shrunk input.
pub fn differential<S>(function: &str, strategy: S, rust_fn: impl Fn(&Value) -> Value)
where
    S: Strategy<Value = Value>,
{
    let cases = std::env::var("KORDLET_PYFUNC_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(64);
    let shim = std::cell::RefCell::new(PyFunc::start(&repo_root()).expect("start the pure-function shim"));
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&strategy, |input| {
        let mut request = input.clone();
        if let Value::Object(map) = &mut request {
            map.insert("call".to_string(), json!(function));
        }
        let reply = shim
            .borrow_mut()
            .request(&request)
            .map_err(|e| TestCaseError::fail(format!("v1 call failed: {e}")))?;
        let v1 = decision(&reply);
        let rust = rust_fn(&input);
        if v1 != rust {
            return Err(TestCaseError::fail(format!(
                "{function}: v1 decided {v1}, the port decided {rust}"
            )));
        }
        Ok(())
    });
    if let Err(e) = result {
        panic!("differential test of {function} failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_name_callable_functions() {
        for p in ["recovery", "publication", "eligibility", "destination"] {
            assert!(!policy_functions(p).is_empty(), "{p}");
        }
        assert!(policy_functions("other").is_empty());
        assert_eq!(
            decision(&json!({"raises": "ValueError", "message": "x"})),
            json!({"raises": "ValueError"})
        );
        assert_eq!(decision(&json!({"value": 3})), json!({"value": 3}));
    }
}
