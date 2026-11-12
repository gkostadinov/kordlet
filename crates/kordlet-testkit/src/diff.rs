//! `kordlet-testkit diff`: replays read requests against a v1 and a v2 controller and reports differences
//! (`ARCHITECTURE.md` 11.2, milestone M0: "zero unexplained differences on v1 read routes").
//!
//! ```text
//! kordlet-testkit diff --v1 <url> --v2 <url> --routes <file> [--v1-token-file <path>] [--v2-token-file <path>] [--json]
//! ```
//!
//! The routes file is TOML. Every `[[route]]` is a GET replayed against both controllers; the JSON bodies are compared
//! and every difference is either explained (the route says why) or unexplained, and only unexplained ones fail the
//! run:
//!
//! ```toml
//! ignore = ["server_time"]                      # paths whose differences never count, for every route
//!
//! [[route]]
//! path = "/api/v1/runs"
//! name = "runs"                                  # optional label
//! ignore = ["runs.*.updated_at"]                 # this route only; `*` matches one key or index
//! sort = ["runs"]                                # arrays compared as sets
//! explain = [{ path = "runs.*.metrics", reason = "v2 records first-token latency" }]
//! expect_status = 200                            # default 200: both must answer it
//! ```
//!
//! The exit code is 0 when no route has an unexplained difference or an error, 1 when one has, 2 on bad usage. Values in
//! the report pass the secret redaction and are clipped, so a report can be pasted into an issue.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use kordlet_net::{Client, LiveGrant, NetPolicy, Request};
use serde::Deserialize;
use serde_json::Value;

/// One difference between the two bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    /// Dotted path from the root; array indexes are numbers.
    pub path: String,
    pub kind: DiffKind,
    /// The v1 value, clipped and redacted; empty when v1 has none.
    pub v1: String,
    pub v2: String,
}

/// How two values differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// Both have the path and the values differ.
    Changed,
    /// Only v1 has it.
    MissingInV2,
    /// Only v2 has it.
    ExtraInV2,
}

/// What a route file says about one route.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RouteSpec {
    pub path: String,
    pub name: Option<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub sort: Vec<String>,
    #[serde(default)]
    pub explain: Vec<Explain>,
    pub expect_status: Option<u16>,
}

/// A difference the route accepts, and why.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Explain {
    pub path: String,
    pub reason: String,
}

/// The routes file.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RoutesFile {
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default, rename = "route")]
    pub routes: Vec<RouteSpec>,
}

impl RoutesFile {
    /// Parses and checks a routes file: at least one route, each path an absolute path.
    pub fn parse(text: &str) -> Result<RoutesFile, String> {
        let file: RoutesFile = toml::from_str(text).map_err(|e| e.message().to_string())?;
        if file.routes.is_empty() {
            return Err("the routes file names no [[route]]".to_string());
        }
        for route in &file.routes {
            if !route.path.starts_with('/') || route.path.contains('#') || route.path.contains(char::is_whitespace) {
                return Err(format!(
                    "route path `{}` must be an absolute path without spaces or a fragment",
                    route.path
                ));
            }
        }
        Ok(file)
    }
}

/// Whether a dotted pattern (`*` matches one segment) matches a path.
pub fn path_matches(pattern: &str, path: &[String]) -> bool {
    let parts: Vec<&str> = pattern.split('.').collect();
    parts.len() == path.len() && parts.iter().zip(path).all(|(p, s)| *p == "*" || p == s)
}

fn shown(value: &Value) -> String {
    let text = serde_json::to_string(value).unwrap_or_default();
    let clipped: String = text.chars().take(80).collect();
    let clipped = if text.chars().count() > 80 {
        format!("{clipped}…")
    } else {
        clipped
    };
    kordlet_secrets::redact(&clipped).into_owned()
}

fn same_number(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || (x.is_f64() || y.is_f64()) && x.as_f64() == y.as_f64(),
        _ => false,
    }
}

struct Walker<'a> {
    sort: &'a [String],
    out: Vec<Diff>,
}

impl Walker<'_> {
    fn emit(&mut self, path: &[String], kind: DiffKind, v1: Option<&Value>, v2: Option<&Value>) {
        self.out.push(Diff {
            path: path.join("."),
            kind,
            v1: v1.map(shown).unwrap_or_default(),
            v2: v2.map(shown).unwrap_or_default(),
        });
    }

    fn walk(&mut self, path: &mut Vec<String>, a: &Value, b: &Value) {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                for (key, left) in x {
                    path.push(key.clone());
                    match y.get(key) {
                        Some(right) => self.walk(path, left, right),
                        None => self.emit(path, DiffKind::MissingInV2, Some(left), None),
                    }
                    path.pop();
                }
                for (key, right) in y {
                    if !x.contains_key(key) {
                        path.push(key.clone());
                        self.emit(path, DiffKind::ExtraInV2, None, Some(right));
                        path.pop();
                    }
                }
            }
            (Value::Array(x), Value::Array(y)) => {
                let order = |list: &[Value]| {
                    let mut list = list.to_vec();
                    if self.sort.iter().any(|p| path_matches(p, path)) {
                        list.sort_by_key(|v| serde_json::to_string(v).unwrap_or_default());
                    }
                    list
                };
                let (x, y) = (order(x), order(y));
                for i in 0..x.len().max(y.len()) {
                    path.push(i.to_string());
                    match (x.get(i), y.get(i)) {
                        (Some(left), Some(right)) => self.walk(path, left, right),
                        (Some(left), None) => self.emit(path, DiffKind::MissingInV2, Some(left), None),
                        (None, Some(right)) => self.emit(path, DiffKind::ExtraInV2, None, Some(right)),
                        (None, None) => {}
                    }
                    path.pop();
                }
            }
            _ if a == b || same_number(a, b) => {}
            _ => self.emit(path, DiffKind::Changed, Some(a), Some(b)),
        }
    }
}

/// Every difference between two bodies, with arrays at `sort` paths compared as sets.
pub fn compare(v1: &Value, v2: &Value, sort: &[String]) -> Vec<Diff> {
    let mut walker = Walker { sort, out: Vec::new() };
    walker.walk(&mut Vec::new(), v1, v2);
    walker.out
}

/// How a route came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Identical,
    /// Only differences the route explains (their reasons) or that the file ignores (zero count in `ignored`).
    Explained {
        reasons: Vec<String>,
        ignored: usize,
    },
    Unexplained(Vec<Diff>),
    /// A request failed or answered an unexpected status.
    Error(String),
}

/// One route's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteResult {
    pub name: String,
    pub path: String,
    pub outcome: Outcome,
}

/// Sorts differences into ignored, explained and unexplained for one route.
pub fn judge(diffs: Vec<Diff>, global_ignore: &[String], route: &RouteSpec) -> Outcome {
    if diffs.is_empty() {
        return Outcome::Identical;
    }
    let mut ignored = 0;
    let mut reasons: Vec<String> = Vec::new();
    let mut unexplained = Vec::new();
    for diff in diffs {
        let path: Vec<String> = if diff.path.is_empty() {
            Vec::new()
        } else {
            diff.path.split('.').map(str::to_string).collect()
        };
        if global_ignore
            .iter()
            .chain(&route.ignore)
            .any(|p| path_matches(p, &path))
        {
            ignored += 1;
        } else if let Some(explain) = route.explain.iter().find(|e| path_matches(&e.path, &path)) {
            if !reasons.contains(&explain.reason) {
                reasons.push(explain.reason.clone());
            }
        } else {
            unexplained.push(diff);
        }
    }
    if unexplained.is_empty() {
        Outcome::Explained { reasons, ignored }
    } else {
        Outcome::Unexplained(unexplained)
    }
}

/// What the command was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub v1: String,
    pub v2: String,
    pub routes: String,
    pub v1_token_file: Option<String>,
    pub v2_token_file: Option<String>,
    pub json: bool,
}

/// Reads the command line.
pub fn parse_args(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<Options, String> {
    let mut values: BTreeMap<&str, String> = BTreeMap::new();
    let mut json = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--json" => json = true,
            flag @ ("--v1" | "--v2" | "--routes" | "--v1-token-file" | "--v2-token-file") => {
                let value = iter.next().ok_or_else(|| format!("{flag} needs a value"))?;
                values.insert(&flag[2..], value.clone());
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let need = |key: &str| values.get(key).cloned().ok_or_else(|| format!("--{key} is required"));
    Ok(Options {
        v1: need("v1")?,
        v2: need("v2")?,
        routes: need("routes")?,
        v1_token_file: values
            .get("v1-token-file")
            .cloned()
            .or_else(|| env("KORDLET_DIFF_V1_TOKEN_FILE")),
        v2_token_file: values
            .get("v2-token-file")
            .cloned()
            .or_else(|| env("KORDLET_DIFF_V2_TOKEN_FILE")),
        json,
    })
}

fn token(path: &Option<String>) -> Result<Option<String>, String> {
    match path {
        None => Ok(None),
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|_| format!("cannot read the token file {path}"))?;
            Ok(Some(text.trim().to_string()))
        }
    }
}

async fn get(
    client: &Client,
    grant: &LiveGrant,
    base: &str,
    path: &str,
    token: &Option<String>,
) -> Result<(u16, Value), String> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let mut request = Request::get(&url)
        .map_err(|e| e.to_string())?
        .timeout(Duration::from_secs(30));
    if let Some(token) = token {
        request = request.bearer(token).map_err(|e| e.to_string())?;
    }
    let response = client.send(grant, request).await.map_err(|e| e.to_string())?;
    Ok((response.status.as_u16(), response.json().unwrap_or(Value::Null)))
}

/// Replays every route against both controllers and judges the answers.
pub async fn run_routes(file: &RoutesFile, v1: (&str, Option<String>), v2: (&str, Option<String>)) -> Vec<RouteResult> {
    let client = Client::new(NetPolicy::new());
    let grant = LiveGrant::issue("test diff");
    let mut results = Vec::new();
    for route in &file.routes {
        let name = route.name.clone().unwrap_or_else(|| route.path.clone());
        let outcome = match (
            get(&client, &grant, v1.0, &route.path, &v1.1).await,
            get(&client, &grant, v2.0, &route.path, &v2.1).await,
        ) {
            (Err(e), _) => Outcome::Error(format!("v1: {e}")),
            (_, Err(e)) => Outcome::Error(format!("v2: {e}")),
            (Ok((s1, b1)), Ok((s2, b2))) => {
                let expected = route.expect_status.unwrap_or(200);
                if s1 != expected || s2 != expected {
                    Outcome::Error(format!(
                        "expected status {expected}, v1 answered {s1} and v2 answered {s2}"
                    ))
                } else {
                    judge(compare(&b1, &b2, &route.sort), &file.ignore, route)
                }
            }
        };
        results.push(RouteResult {
            name,
            path: route.path.clone(),
            outcome,
        });
    }
    results
}

/// Whether the run passes: nothing unexplained and no error.
pub fn passes(results: &[RouteResult]) -> bool {
    results
        .iter()
        .all(|r| matches!(r.outcome, Outcome::Identical | Outcome::Explained { .. }))
}

/// The report as text.
pub fn render(results: &[RouteResult]) -> String {
    let mut out = Vec::new();
    let (mut identical, mut explained, mut unexplained, mut errors) = (0, 0, 0, 0);
    for r in results {
        match &r.outcome {
            Outcome::Identical => {
                identical += 1;
                out.push(format!("GET {}: identical", r.path));
            }
            Outcome::Explained { reasons, ignored } => {
                explained += 1;
                out.push(format!(
                    "GET {}: explained ({} ignored){}",
                    r.path,
                    ignored,
                    if reasons.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", reasons.join("; "))
                    }
                ));
            }
            Outcome::Unexplained(diffs) => {
                unexplained += 1;
                out.push(format!("GET {}: {} unexplained difference(s)", r.path, diffs.len()));
                for d in diffs {
                    let what = match d.kind {
                        DiffKind::Changed => format!("changed (v1 {}, v2 {})", d.v1, d.v2),
                        DiffKind::MissingInV2 => format!("missing in v2 (v1 has {})", d.v1),
                        DiffKind::ExtraInV2 => format!("extra in v2 ({})", d.v2),
                    };
                    out.push(format!(
                        "  {}: {what}",
                        if d.path.is_empty() { "(body)" } else { &d.path }
                    ));
                }
            }
            Outcome::Error(error) => {
                errors += 1;
                out.push(format!("GET {}: error: {error}", r.path));
            }
        }
    }
    out.push(format!(
        "{} route(s): {identical} identical, {explained} explained, {unexplained} unexplained, {errors} error(s)",
        results.len()
    ));
    out.join("\n")
}

/// The report as JSON.
pub fn to_json(results: &[RouteResult]) -> Value {
    let rows: Vec<Value> = results
        .iter()
        .map(|r| {
            let (status, detail) = match &r.outcome {
                Outcome::Identical => ("identical", Value::Null),
                Outcome::Explained { reasons, ignored } => {
                    ("explained", serde_json::json!({"reasons": reasons, "ignored": ignored}))
                }
                Outcome::Unexplained(diffs) => (
                    "unexplained",
                    Value::Array(
                        diffs
                            .iter()
                            .map(|d| {
                                serde_json::json!({"path": d.path, "kind": format!("{:?}", d.kind), "v1": d.v1, "v2": d.v2})
                            })
                            .collect(),
                    ),
                ),
                Outcome::Error(e) => ("error", Value::String(e.clone())),
            };
            serde_json::json!({"name": r.name, "path": r.path, "result": status, "detail": detail})
        })
        .collect();
    serde_json::json!({"passed": passes(results), "routes": rows})
}

/// Entry point of `kordlet-testkit diff --v1 <url> --v2 <url> --routes <file>`.
pub fn main(args: Vec<String>) -> ExitCode {
    let env = |key: &str| std::env::var(key).ok();
    let options = match parse_args(&args, &env) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("kordlet-testkit diff: {error}");
            eprintln!(
                "usage: kordlet-testkit diff --v1 <url> --v2 <url> --routes <file> [--v1-token-file P] [--v2-token-file P] [--json]"
            );
            return ExitCode::from(2);
        }
    };
    let prepared = (|| {
        let text = std::fs::read_to_string(Path::new(&options.routes))
            .map_err(|_| format!("cannot read the routes file {}", options.routes))?;
        Ok::<_, String>((
            RoutesFile::parse(&text)?,
            token(&options.v1_token_file)?,
            token(&options.v2_token_file)?,
        ))
    })();
    let (file, t1, t2) = match prepared {
        Ok(p) => p,
        Err(error) => {
            eprintln!("kordlet-testkit diff: {error}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("kordlet-testkit diff: no runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let results = runtime.block_on(run_routes(&file, (&options.v1, t1), (&options.v2, t2)));
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&to_json(&results)).unwrap_or_default()
        );
    } else {
        println!("{}", render(&results));
    }
    if passes(&results) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use serde_json::json;

    use super::*;

    fn route(path: &str) -> RouteSpec {
        RouteSpec {
            path: path.to_string(),
            name: None,
            ignore: Vec::new(),
            sort: Vec::new(),
            explain: Vec::new(),
            expect_status: None,
        }
    }

    #[test]
    fn identical_bodies_have_no_differences_and_numbers_compare_by_value() {
        let body = json!({"runs": [{"id": "a", "cost": 1}, {"id": "b", "cost": 2.5}], "ok": true, "none": null});
        assert!(compare(&body, &body, &[]).is_empty());
        assert!(compare(&json!({"n": 1}), &json!({"n": 1.0}), &[]).is_empty());
        assert_eq!(compare(&json!({"n": 1}), &json!({"n": 2}), &[]).len(), 1);
    }

    #[test]
    fn differences_name_their_path_and_kind() {
        let v1 = json!({"a": {"b": 1, "gone": true}, "list": [1, 2, 3]});
        let v2 = json!({"a": {"b": 2, "new": "x"}, "list": [1, 2]});
        let diffs = compare(&v1, &v2, &[]);
        let described: Vec<(String, DiffKind)> = diffs.iter().map(|d| (d.path.clone(), d.kind)).collect();
        assert_eq!(
            described,
            [
                ("a.b".to_string(), DiffKind::Changed),
                ("a.gone".to_string(), DiffKind::MissingInV2),
                ("a.new".to_string(), DiffKind::ExtraInV2),
                ("list.2".to_string(), DiffKind::MissingInV2),
            ]
        );
        assert_eq!(diffs[0].v1, "1");
        assert_eq!(diffs[0].v2, "2");
        assert_eq!(compare(&json!([1]), &json!({"a": 1}), &[])[0].path, "");
    }

    #[test]
    fn arrays_at_a_sort_path_are_compared_as_sets() {
        let v1 = json!({"runs": [{"id": "a"}, {"id": "b"}]});
        let v2 = json!({"runs": [{"id": "b"}, {"id": "a"}]});
        assert_eq!(compare(&v1, &v2, &[]).len(), 2);
        assert!(compare(&v1, &v2, &["runs".to_string()]).is_empty());
    }

    #[test]
    fn patterns_match_one_segment_per_star() {
        let path = |s: &str| s.split('.').map(str::to_string).collect::<Vec<_>>();
        assert!(path_matches("runs.*.updated_at", &path("runs.3.updated_at")));
        assert!(!path_matches("runs.*.updated_at", &path("runs.3.x.updated_at")));
        assert!(path_matches("a.b", &path("a.b")));
        assert!(!path_matches("a", &path("a.b")));
    }

    #[test]
    fn a_difference_is_ignored_explained_or_unexplained() {
        let diffs = compare(
            &json!({"server_time": 1, "runs": [{"updated_at": "x", "status": "a", "metrics": 1}]}),
            &json!({"server_time": 2, "runs": [{"updated_at": "y", "status": "b", "metrics": 2}]}),
            &[],
        );
        let mut spec = route("/r");
        spec.ignore = vec!["runs.*.updated_at".into()];
        spec.explain = vec![Explain {
            path: "runs.*.metrics".into(),
            reason: "v2 records latency".into(),
        }];
        let Outcome::Unexplained(left) = judge(diffs.clone(), &["server_time".to_string()], &spec) else {
            panic!("the status difference is unexplained")
        };
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].path, "runs.0.status");
        // With the status explained too, only explained and ignored differences remain.
        spec.explain.push(Explain {
            path: "runs.*.status".into(),
            reason: "v2 renames it".into(),
        });
        assert_eq!(
            judge(diffs, &["server_time".to_string()], &spec),
            Outcome::Explained {
                reasons: vec!["v2 records latency".into(), "v2 renames it".into()],
                ignored: 2
            }
        );
        assert_eq!(judge(Vec::new(), &[], &spec), Outcome::Identical);
    }

    #[test]
    fn a_routes_file_is_strict() {
        let file = RoutesFile::parse(
            "ignore = [\"t\"]\n[[route]]\npath = \"/api/v1/board\"\nsort = [\"cards\"]\n[[route]]\npath = \"/api/v1/runs\"\nexplain = [{ path = \"a\", reason = \"why\" }]\n",
        )
        .unwrap();
        assert_eq!(file.routes.len(), 2);
        assert_eq!(file.ignore, ["t"]);
        for (text, needle) in [
            ("", "no [[route]]"),
            ("[[route]]\npath = \"relative\"\n", "absolute"),
            ("[[route]]\npath = \"/a b\"\n", "absolute"),
            ("[[route]]\npath = \"/a\"\nverb = \"POST\"\n", "verb"),
            ("surprise = 1\n[[route]]\npath = \"/a\"\n", "surprise"),
        ] {
            let error = RoutesFile::parse(text).unwrap_err();
            assert!(error.contains(needle), "{text:?}: {error}");
        }
    }

    #[test]
    fn the_command_line_needs_both_controllers_and_the_routes() {
        let none = |_: &str| None::<String>;
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let options = parse_args(
            &args(&["--v1", "http://a", "--v2", "http://b", "--routes", "r.toml", "--json"]),
            &none,
        )
        .unwrap();
        assert_eq!(options.v1, "http://a");
        assert!(options.json);
        for (list, needle) in [
            (vec!["--v1", "x", "--v2", "y"], "--routes"),
            (vec!["--v1", "x"], "--v2"),
            (vec!["--v1"], "needs a value"),
            (vec!["--v1", "x", "--v2", "y", "--routes", "z", "--bogus"], "--bogus"),
        ] {
            let error = parse_args(&args(&list), &none).unwrap_err();
            assert!(error.contains(needle), "{error}");
        }
        let env = |key: &str| (key == "KORDLET_DIFF_V1_TOKEN_FILE").then(|| "/t1".to_string());
        let with_env = parse_args(&args(&["--v1", "a", "--v2", "b", "--routes", "c"]), &env).unwrap();
        assert_eq!(with_env.v1_token_file.as_deref(), Some("/t1"));
    }

    // ---- over HTTP, against two controllers on loopback ---------------------------------------------------------

    async fn serve(router: Router) -> SocketAddr {
        let listener = kordlet_net::listen::tcp("127.0.0.1:0".parse().unwrap(), NetPolicy::new()).unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(listener.serve(router));
        addr
    }

    fn controller(version: &'static str, runs: Value) -> Router {
        let board = json!({"server_time": version, "cards": [{"id": "c1", "lane": "plan"}]});
        Router::new()
            .route(
                "/api/v1/board",
                get(move || {
                    let body = board.clone();
                    async move { axum::Json(body) }
                }),
            )
            .route(
                "/api/v1/runs",
                get(move || {
                    let body = runs.clone();
                    async move { axum::Json(body) }
                }),
            )
            .route(
                "/api/v1/private",
                get(|headers: HeaderMap| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer t0ken") {
                        (StatusCode::OK, axum::Json(json!({"ok": true})))
                    } else {
                        (StatusCode::FORBIDDEN, axum::Json(json!({"error": "no"})))
                    }
                }),
            )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn equal_controllers_pass_and_a_planted_difference_fails_the_run() {
        let runs_v1 = json!({"runs": [{"id": "r1", "status": "blocked", "updated_at": "a"}]});
        let same = json!({"runs": [{"id": "r1", "status": "blocked", "updated_at": "b"}]});
        let planted = json!({"runs": [{"id": "r1", "status": "failed", "updated_at": "b"}]});
        let a = serve(controller("1", runs_v1)).await;
        let b = serve(controller("2", same)).await;
        let c = serve(controller("2", planted)).await;
        let file = RoutesFile::parse(
            "ignore = [\"server_time\"]\n[[route]]\npath = \"/api/v1/board\"\n[[route]]\npath = \"/api/v1/runs\"\nignore = [\"runs.*.updated_at\"]\n",
        )
        .unwrap();
        let (u1, u2, u3) = (format!("http://{a}"), format!("http://{b}"), format!("http://{c}"));
        let results = run_routes(&file, (&u1, None), (&u2, None)).await;
        assert!(passes(&results), "{}", render(&results));
        assert!(matches!(results[0].outcome, Outcome::Explained { .. }));
        let text = render(&results);
        assert!(
            text.contains("2 route(s): 0 identical, 2 explained, 0 unexplained, 0 error(s)"),
            "{text}"
        );

        let results = run_routes(&file, (&u1, None), (&u3, None)).await;
        assert!(!passes(&results));
        let text = render(&results);
        assert!(text.contains("GET /api/v1/runs: 1 unexplained difference(s)"), "{text}");
        assert!(
            text.contains("runs.0.status: changed (v1 \"blocked\", v2 \"failed\")"),
            "{text}"
        );
        assert_eq!(to_json(&results)["passed"], false);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tokens_statuses_and_dead_controllers_are_reported() {
        let a = serve(controller("1", json!({}))).await;
        let (u1, dead) = (format!("http://{a}"), "http://127.0.0.1:1".to_string());
        let file = RoutesFile::parse("[[route]]\npath = \"/api/v1/private\"\n").unwrap();
        // Without the token both answer 403, which is not the expected 200.
        let results = run_routes(&file, (&u1, None), (&u1, None)).await;
        assert!(
            matches!(&results[0].outcome, Outcome::Error(e) if e.contains("403")),
            "{results:?}"
        );
        // With it both answer and agree.
        let with = Some("t0ken".to_string());
        let results = run_routes(&file, (&u1, with.clone()), (&u1, with.clone())).await;
        assert!(passes(&results), "{results:?}");
        // A route may expect another status.
        let expecting = RoutesFile::parse("[[route]]\npath = \"/api/v1/private\"\nexpect_status = 403\n").unwrap();
        assert!(passes(&run_routes(&expecting, (&u1, None), (&u1, None)).await));
        // A controller that is not there is an error, not a pass.
        let results = run_routes(&file, (&u1, with.clone()), (&dead, with)).await;
        assert!(
            matches!(&results[0].outcome, Outcome::Error(e) if e.starts_with("v2:")),
            "{results:?}"
        );
        assert!(!passes(&results));
    }

    #[test]
    fn values_in_a_report_are_clipped_and_redacted() {
        let long = "x".repeat(200);
        let diffs = compare(&json!({"a": long}), &json!({"a": "short"}), &[]);
        assert!(diffs[0].v1.chars().count() <= 82, "{}", diffs[0].v1);
        assert!(diffs[0].v1.ends_with('…'));
    }
}
