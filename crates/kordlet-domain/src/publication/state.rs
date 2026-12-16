//! Publication state: v1's `run.publication_wait`, a merge step's `publication_pending` anchor and its poll counters,
//! the constants of `controller.py:23-25`, the receipt keys, and the collaborators the publication deciders call.
//!
//! The deciders of this module work on v1's documents as JSON, because v1's checks are written against Python dicts
//! (`job.get("cycle", 0) != run.get("cycle", 0)`) and parity needs the same reading of absent keys, `null` and values
//! of an unexpected type. The helpers here reproduce the Python semantics those checks rely on: equality across
//! integers, floats and booleans, `in` on lists, strings and dicts, and `str()` of a scalar.
//!
//! Poll counters are not document fields in v2 (`ARCHITECTURE.md` 3.6): `publication_polling` lives in the
//! non-journaled `volatile` table under the step, and [`polling`] reads it there first and from an imported v1
//! document second.
//!
//! # Integration contract
//!
//! What the callers outside this module (P1-02 claim, complete and expiry; P1-12 wiring; P1-13 import) must meet:
//!
//! - **The volatile key.** v1 keeps `publication_polling` on the job document. Here it is the volatile row
//!   [`POLLING_KEY`] under the merge step. Every reader of the counters, including P1-02's `expiry::recover`
//!   (v1 `controller.py:958-968`, the deadline stop) and claim (v1 736, 817-848), reads them through [`polling`],
//!   never from the step document.
//! - **The artifact rows.** [`verify_bundle_metadata`] reads the source bundle's metadata as an entity of kind
//!   [`ARTIFACT_KIND`] (`"artifact"`), keyed by the artifact id, with exactly v1's `artifacts` fields `id, run_id,
//!   project, job_id, kind, suffix, sha256, size` (`size` required, 1 byte to 20 MiB). P1-02's artifact upload and
//!   P1-13's importer write that kind and shape. The byte re-verification v1 does at use time (the file exists, is
//!   not a symlink, its size and its sha256) is not a domain check: the shell that holds the artifact store does it
//!   at claim time before it hands the bundle out (P1-16), and refuses the claim on a mismatch.
//! - **The collaborators.** [`DomainSeams::verified_source`], [`DomainSeams::merged_publication`] and
//!   [`DomainSeams::create_child`] are v1 `followups.py:27-156, 220-290`, which this package does not own: they call
//!   `board::deps` (P1-06) and `ci_recovery::create_child_from_spec` (P1-08), as P1-12 wired them.

use kordlet_types::{EntityKind, NewEvent, TsUs, rfc3339, sha256};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Rejection};
use crate::entities::run::{BlockCause, Run, RunStatus};
use crate::entities::step::{self, Step};
use crate::entities::worker::Worker;
use crate::sched::workspace::WorkspaceDecision;
use crate::view::View;

/// v1 `PUBLICATION_POLL_SECONDS` (`controller.py:23`): a waiting publication is polled again after 120 s.
pub const POLL_SECONDS: f64 = 120.0;
/// v1 `PUBLICATION_MAX_POLLS` (`controller.py:24`).
pub const MAX_POLLS: i64 = 90;
/// v1 `PUBLICATION_MAX_WAIT` (`controller.py:25`): three hours from the first pending answer.
pub const MAX_WAIT_SECONDS: f64 = 3.0 * 60.0 * 60.0;
/// v1's attempt ceiling of a waiting publication (`controller.py:1221, 1223`).
pub const ATTEMPT_CEILING: i64 = 100;
/// v1's owner verification window (`controller.py:1241`).
pub const VERIFICATION_WINDOW_SECONDS: f64 = 300.0;
/// How old a remote observation may be when the owner reconciliation commits (`publication.py:108`) or a merge
/// follow-up starts (`publication.py:209`).
pub const OBSERVATION_FRESH_SECONDS: f64 = 60.0;
/// v1's limit of a pull request number (`publication.py:39`, `controller.py:1170`).
pub const MAX_PR_NUMBER: i64 = (1 << 31) - 1;

/// The setting prefix of an owner reconciliation receipt (`publication.py:43`).
pub const RECONCILE_RECEIPT_PREFIX: &str = "publication-reconcile:";
/// The setting prefix of a completion receipt (`controller.py:1318-1321`).
pub const COMPLETION_RECEIPT_PREFIX: &str = "publication-completion:";
/// The volatile key of a merge step's poll counters.
pub const POLLING_KEY: &str = "publication_polling";
/// The capability a publication worker advertises (`management.py:44`).
pub const MERGE_CAPABILITY: &str = "github-pr-merge-v1";
/// PR-OPEN-CAPABILITY-01: the capability of a publication worker that can open a pull request and merge nothing
/// (`crate::sched::eligible::PR_OPEN_CAPABILITY`).
pub const PR_OPEN_CAPABILITY: &str = crate::sched::eligible::PR_OPEN_CAPABILITY;
/// The source branch of a run's pull request (`publication.py:82`).
pub const SOURCE_BRANCH_PREFIX: &str = "codex/kordlet/";
/// PR-BRANCH-NAME-01: the prefix of the readable publication branch a run stores (`publication_branch`,
/// `kordlet/<words of the card title>`), which its pull request comes from in place of `codex/kordlet/<run id>`.
pub const PUBLICATION_BRANCH_PREFIX: &str = "kordlet/";
/// The run and merge-step field that holds the readable publication branch.
pub const PUBLICATION_BRANCH_KEY: &str = "publication_branch";
/// EMPTY-TARGET-PR-01: the run and merge-step field that says how the merge step publishes.
pub const PUBLISH_MODE_KEY: &str = "publish_mode";
/// EMPTY-TARGET-PR-01: the publish mode of a card without a target branch: its verified work goes to its own branch
/// and a pull request into the branch the task started from, and nothing is merged.
pub const PULL_REQUEST_ONLY: &str = "pull_request_only";

/// Whether `name` is a readable publication branch a run may store: `kordlet/` and lowercase ASCII words joined by
/// `-`, at most 64 characters, optionally ending in `-<number>`.
pub fn publication_branch_ok(name: &str) -> bool {
    let Some(slug) = name.strip_prefix(PUBLICATION_BRANCH_PREFIX) else {
        return false;
    };
    name.len() <= 64
        && !slug.is_empty()
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && !slug.contains("--")
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// PR-BRANCH-NAME-01: the source branch of a run's pull request: the readable name the run stores
/// ([`PUBLICATION_BRANCH_KEY`]), else `codex/kordlet/<run id>`, which every run that published before it had a stored
/// name used, so a publication in flight still finds its pull request.
///
/// IDEAS-01: the finish run of an idea ([`IDEA_PULL_REQUEST`]) publishes from its idea branch, whatever its prefix.
pub fn source_branch(run: &Value) -> String {
    match get(run, PUBLICATION_BRANCH_KEY).and_then(Value::as_str) {
        Some(name) if publication_branch_ok(name) => name.to_string(),
        Some(name) if idea_pull_request(run) && kordlet_types::link::idea_branch_ok(name) => name.to_string(),
        _ => format!(
            "{SOURCE_BRANCH_PREFIX}{}",
            py_str(get(run, "id").unwrap_or(&Value::Null))
        ),
    }
}

/// EMPTY-TARGET-PR-01: whether a run or merge step publishes in [`PULL_REQUEST_ONLY`] mode.
pub fn pull_request_only(doc: &Value) -> bool {
    get(doc, PUBLISH_MODE_KEY).and_then(Value::as_str) == Some(PULL_REQUEST_ONLY)
}

/// IDEAS-01: the publish mode of a card of an idea: its tested work goes straight into the idea branch.
pub const IDEA_BRANCH: &str = kordlet_types::link::PUBLISH_IDEA_BRANCH;
/// IDEAS-01: the publish mode of an idea's finish card: the idea branch and one pull request into the idea's target.
pub const IDEA_PULL_REQUEST: &str = kordlet_types::link::PUBLISH_IDEA_PULL_REQUEST;

/// IDEAS-01: whether a run or merge step publishes into an idea branch ([`IDEA_BRANCH`]).
pub fn idea_branch(doc: &Value) -> bool {
    get(doc, PUBLISH_MODE_KEY).and_then(Value::as_str) == Some(IDEA_BRANCH)
}

/// IDEAS-01: whether a run or merge step opens an idea's pull request ([`IDEA_PULL_REQUEST`]).
pub fn idea_pull_request(doc: &Value) -> bool {
    get(doc, PUBLISH_MODE_KEY).and_then(Value::as_str) == Some(IDEA_PULL_REQUEST)
}

/// IDEAS-01: whether an idea's merge step needs its publisher's scope to list the destination branch. A landing in an
/// idea branch, and an idea pull request GitHub does not auto-merge, merge nothing into an enrolled branch: the
/// repository's scope is enough and the publication authority checks the destination.
pub fn scope_names_destination(job: &Value) -> bool {
    let auto_merge = get(job, "pr_auto_merge") == Some(&Value::Bool(true));
    !(idea_branch(job) || (idea_pull_request(job) && !auto_merge))
}

/// IDEAS-01: whether a merge step opens a pull request without merging it itself, so its publisher must implement
/// that ([`PR_OPEN_CAPABILITY`]).
pub fn opens_pull_request(job: &Value, run: &Value) -> bool {
    pull_request_only(job) || pull_request_only(run) || idea_pull_request(job) || idea_pull_request(run)
}

/// The poll counters of a step: the volatile row, else the imported v1 document's `publication_polling`, else
/// `None` (v1's `{}`).
pub fn polling(view: &dyn View, step: &Step) -> Option<Value> {
    view.volatile(step::KIND, step.id(), POLLING_KEY)
        .filter(|v| !v.is_null())
        .or_else(|| step.publication_polling.get().cloned())
}

// ---------------------------------------------------------------------------------------------------------------
// Time.

/// v1's `time.time()` at `now`: epoch seconds as a float.
pub fn seconds(now: TsUs) -> f64 {
    now.0 as f64 / 1_000_000.0
}

/// v1's `store.now()` at `now`: `datetime.now(timezone.utc).isoformat()`, which shows microseconds only when they
/// are not zero and writes the offset as `+00:00`.
pub fn v1_now(now: TsUs) -> String {
    let text = rfc3339(now);
    let text = text.strip_suffix('Z').unwrap_or(&text);
    let text = text.strip_suffix(".000000").unwrap_or(text);
    format!("{text}+00:00")
}

/// A float JSON number, as Python writes `time.time()` values.
pub fn float(value: f64) -> Value {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------------------------------------------
// Receipt keys.

/// The text of a JSON string exactly as Python's `json.dumps` writes it (ASCII only, `\uXXXX` escapes).
pub fn py_json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn hex_sha256(bytes: &[u8]) -> String {
    hex::encode(sha256(bytes))
}

/// The completion receipt key of `controller.py:1318-1321`: `publication-completion:` and the SHA-256 of
/// `json.dumps([job_id, worker_id, sha256(lease_token), result_hash])`. v2 holds only the token's hash, which is
/// exactly what the key is made of.
pub fn completion_receipt_key(job_id: &str, worker_id: &str, lease_token_sha256: &str, result_hash: &str) -> String {
    let list = format!(
        "[{}, {}, {}, {}]",
        py_json_string(job_id),
        py_json_string(worker_id),
        py_json_string(lease_token_sha256),
        py_json_string(result_hash)
    );
    format!("{COMPLETION_RECEIPT_PREFIX}{}", hex_sha256(list.as_bytes()))
}

/// The owner reconciliation receipt key and digest of `publication.py:43-44`.
pub fn reconcile_receipt(run_id: &str, job_id: &str, pr_number: i64, idempotency_key: &str) -> (String, String) {
    let key = format!("{RECONCILE_RECEIPT_PREFIX}{}", hex_sha256(idempotency_key.as_bytes()));
    let list = format!("[{}, {}, {pr_number}]", py_json_string(run_id), py_json_string(job_id));
    (key, hex_sha256(list.as_bytes()))
}

// ---------------------------------------------------------------------------------------------------------------
// Python semantics.

/// The exception class a Python expression would raise; what the differential tests compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PyError {
    /// `AttributeError`: `.get` on something that is not a dict.
    Attribute,
    /// `TypeError`: `in` on something that is not a container, `+` of a string and something else.
    Type,
}

impl PyError {
    /// The class name.
    pub fn class(self) -> &'static str {
        match self {
            PyError::Attribute => "AttributeError",
            PyError::Type => "TypeError",
        }
    }
}

/// `value.get(key)` of a dict; `None` for a missing key or a value that is not a dict.
pub fn get<'v>(value: &'v Value, key: &str) -> Option<&'v Value> {
    value.as_object().and_then(|m| m.get(key))
}

/// `value.get(key, {})`: a missing key (or a value that is not a dict) reads as `{}`; any other value is returned as
/// is, so a following `.get` sees what Python would.
pub fn get_or_empty<'v>(value: &'v Value, key: &str) -> &'v Value {
    static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    get(value, key).unwrap_or_else(|| EMPTY.get_or_init(|| Value::Object(Map::new())))
}

/// A string value.
pub fn text<'v>(value: &'v Value, key: &str) -> Option<&'v str> {
    get(value, key).and_then(Value::as_str)
}

/// Python's `==` on JSON values: integers, floats and booleans compare by value (`True == 1`, `0 == 0.0`), lists
/// and dicts element by element.
pub fn py_eq(a: &Value, b: &Value) -> bool {
    fn numeric(v: &Value) -> Option<f64> {
        match v {
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Value::Number(n) => n.as_f64(),
            _ => None,
        }
    }
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| py_eq(p, q)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w)))
        }
        (Value::Number(x), Value::Number(y)) => match (x.as_i64(), y.as_i64(), x.as_u64(), y.as_u64()) {
            (Some(p), Some(q), _, _) => p == q,
            (_, _, Some(p), Some(q)) => p == q,
            _ => numeric(a) == numeric(b),
        },
        _ => match (numeric(a), numeric(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        },
    }
}

/// `py_eq` of an optional value, where a missing value is `None` (JSON `null`).
pub fn py_eq_opt(a: Option<&Value>, b: Option<&Value>) -> bool {
    py_eq(a.unwrap_or(&Value::Null), b.unwrap_or(&Value::Null))
}

/// Python's `needle in haystack` for JSON: list membership by `==`, substring of a string (only for a string
/// needle), key of a dict (only for a string needle). Anything else is a `TypeError`.
pub fn py_in(needle: &Value, haystack: &Value) -> Result<bool, PyError> {
    match haystack {
        Value::Array(items) => Ok(items.iter().any(|item| py_eq(item, needle))),
        Value::String(s) => match needle {
            Value::String(n) => Ok(s.contains(n.as_str())),
            _ => Err(PyError::Type),
        },
        Value::Object(map) => match needle {
            Value::String(n) => Ok(map.contains_key(n)),
            // Unhashable needles raise; hashable non-string ones are never a JSON key.
            Value::Array(_) | Value::Object(_) => Err(PyError::Type),
            _ => Ok(false),
        },
        _ => Err(PyError::Type),
    }
}

/// `needle in container.get(key, [])`: a missing key is the empty list.
pub fn py_in_key(needle: &Value, container: &Value, key: &str) -> Result<bool, PyError> {
    match get(container, key) {
        None => Ok(false),
        Some(haystack) => py_in(needle, haystack),
    }
}

/// Python's `str()` of a JSON scalar (and a best-effort `repr` of a container).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                n.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            }
        }
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => {
            if s.contains('\'') && !s.contains('"') {
                format!("\"{s}\"")
            } else {
                format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        }
        other => py_str(other),
    }
}

/// Python's `str.casefold` for the repository names v1 compares: lower case, and `ß` as `ss`.
pub fn casefold(text: &str) -> String {
    text.to_lowercase().replace('ß', "ss")
}

/// A Python integer that is not a boolean (`not isinstance(x, bool) and isinstance(x, int)`).
pub fn py_int(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) if n.is_i64() => n.as_i64(),
        _ => None,
    }
}

/// Whether a value is a JSON integer, of any size (`isinstance(x, int)` without booleans).
pub fn is_py_int(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Number(n)) if n.is_i64() || n.is_u64())
}

/// `isinstance(v, str) and re.fullmatch(r"[a-f0-9]{40}", v)`.
pub fn is_sha40(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(sha40_text)
}

/// `re.fullmatch(r"[a-f0-9]{40}", text)`.
pub fn sha40_text(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Python's truthiness of an optional value (a missing value is falsy).
pub fn truthy_opt(value: Option<&Value>) -> bool {
    value.is_some_and(crate::entities::run::truthy)
}

/// A refusal with v1's `ValueError` text (400).
///
/// It is also used, with the bare key name, where v1 would raise `KeyError` on a missing field (`github_repo`,
/// `merge_commands`, `attempt`, `card_id`, `base_commit`, `idea`, `run_id`). v1 answers an uncaught `KeyError` with
/// 404 "Not found" (`server.py:738`); here it is a 400. Those fields are always present on validated data, so the
/// path is unreachable in practice, and refusing is what matters; P1-12 may switch them to `Rejection::NotFound`.
pub fn bad(message: &str) -> Rejection {
    Rejection::BadRequest(message.to_string())
}

/// A refusal with v1's `Conflict` text (409).
pub fn conflict(message: &str) -> Rejection {
    Rejection::Conflict(message.to_string())
}

/// v1 `config.identifier` (`swarmhub/config.py:27-30`): `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`, else `Invalid <name>`.
pub fn identifier<'v>(value: Option<&'v Value>, name: &str) -> Result<&'v str, Rejection> {
    let ok = |s: &str| {
        let bytes = s.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 96
            && bytes[0].is_ascii_alphanumeric()
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    match value.and_then(Value::as_str) {
        Some(s) if ok(s) => Ok(s),
        _ => Err(Rejection::BadRequest(format!("Invalid {name}"))),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Collaborators.

/// What the publication deciders call that other packages own, so each decider can be tested on its own and the
/// integration (P1-12) can check the composition. [`DomainSeams`] is the production implementation.
pub trait Seams {
    /// v1 `_eligible(job, run, [worker], [])` (`controller.py:483-549`): whether this one worker may take the step,
    /// on a view whose run, worker liveness and running steps the caller has already arranged.
    fn eligible(&self, view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> bool;
    /// v1 `_workspace(job, run)` (`controller.py:591-683`).
    fn workspace(&self, view: &dyn View, config: &Config, step: &Step) -> WorkspaceDecision;
    /// v1 `structured(result)` (`controller.py:50-66`).
    fn structured(&self, result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection>;
    /// v1 `_check_evidence(job, result)` (`controller.py:1061-1107`).
    fn check_evidence(&self, view: &dyn View, config: &Config, step: &Step, result: &Value) -> Result<(), Rejection>;
    /// v1 `_recovery_verify_bundle(run, owner, bundle)` (`controller.py:1598-1609`).
    fn verify_bundle(&self, view: &dyn View, run: &Run, owner: &Step, bundle: Option<&Value>) -> Result<(), Rejection>;
    /// v1 `_finish_run(run, status, summary)` (`controller.py:888-893`).
    fn finish_run(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        status: RunStatus,
        summary: &str,
        cause: Option<BlockCause>,
    ) -> Vec<NewEvent>;
    /// v1 `followups.verified_source(c, parent, verify_bytes=...)` (`swarmhub/followups.py:27-89`).
    fn verified_source(
        &self,
        view: &dyn View,
        config: &Config,
        parent: &Run,
        verify_bytes: bool,
    ) -> Result<Value, Rejection>;
    /// v1 `followups.merged_publication(c, parent, source, target)` (`swarmhub/followups.py:92-156`); an error is
    /// any of v1's `ValueError, TypeError, KeyError, OSError`.
    fn merged_publication(
        &self,
        view: &dyn View,
        config: &Config,
        parent: &Run,
        source: &Value,
        target: &str,
    ) -> Result<Option<Value>, Rejection>;
    /// v1 `followups.create_child(...)` (`swarmhub/followups.py:220-290`): the new child run and its events.
    fn create_child(&self, ctx: &mut Ctx<'_>, spec: &ChildSpec) -> Result<(Value, Vec<NewEvent>), Rejection>;
}

/// The keyword arguments of v1's `create_child` as `start_merge_followup` passes them (`publication.py:231-234`).
#[derive(Debug, Clone, PartialEq)]
pub struct ChildSpec {
    pub parent_id: String,
    pub request: Value,
    pub context: Value,
    pub base_commit: Value,
    pub source_context: Value,
    pub source_head: String,
    pub source_bundle: Value,
    pub seed_mode: String,
    pub external_plan: Value,
    pub completion_action: String,
    pub target_branch: String,
    pub source_base_commit: Value,
}

/// The collaborators as the domain wires them: the scheduler (P1-05), plan extraction, evidence and finishing (P1-03),
/// the verified source and merged publication of P1-06, and the linked child of P1-08 (wired by P1-12).
pub struct DomainSeams;

/// The entity kind v2 keeps artifact metadata under (P1-02's `upload_artifact`, P1-13's importer), as v1's
/// `artifacts` rows: `id, run_id, project, job_id, kind, suffix, sha256, size`.
pub const ARTIFACT_KIND: EntityKind = EntityKind::new("artifact");

/// v1's dict of `followups.verified_source`: `{base_commit, head, bundle, source_context, test_job_id,
/// review_job_id}` and, for a delegated source, `source_run_id`.
pub fn source_value(source: &crate::board::deps::VerifiedSource) -> Value {
    let mut out = json!({
        "base_commit": source.base_commit, "head": source.head, "bundle": source.bundle,
        "source_context": source.source_context, "test_job_id": source.test_job_id,
        "review_job_id": source.review_job_id,
    });
    if let (Some(id), Value::Object(map)) = (&source.source_run_id, &mut out) {
        map.insert("source_run_id".into(), json!(id));
    }
    out
}

/// The typed source of a dict that [`source_value`] wrote (`None` for anything else).
pub fn source_of(value: &Value) -> Option<crate::board::deps::VerifiedSource> {
    let s = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    Some(crate::board::deps::VerifiedSource {
        base_commit: s("base_commit")?,
        head: s("head")?,
        bundle: value.get("bundle").cloned().unwrap_or(Value::Null),
        source_context: value.get("source_context").cloned().unwrap_or(Value::Null),
        test_job_id: s("test_job_id")?,
        review_job_id: s("review_job_id")?,
        source_run_id: s("source_run_id"),
    })
}

impl Seams for DomainSeams {
    fn eligible(&self, view: &dyn View, step: &Step, worker: &Worker, config: &Config, now: TsUs) -> bool {
        matches!(
            crate::sched::eligible::eligible(view, step, worker, config, now),
            crate::sched::eligible::Eligibility::Eligible { .. }
        )
    }

    fn workspace(&self, view: &dyn View, config: &Config, step: &Step) -> WorkspaceDecision {
        crate::sched::workspace::workspace_of(view, config, step)
    }

    fn structured(&self, result: &Map<String, Value>) -> Result<Map<String, Value>, Rejection> {
        crate::plan::structured(result)
    }

    fn check_evidence(&self, view: &dyn View, config: &Config, step: &Step, result: &Value) -> Result<(), Rejection> {
        // P1-03's full `_check_evidence`. Publication asks only about the test step, whose branch never reads the
        // clock (the publisher-freshness check is the merge branch's), so no time is passed in.
        let result = match result {
            Value::Object(map) => map.clone(),
            _ => Map::new(),
        };
        crate::pipeline::check_evidence(view, config, step, &result, TsUs(0)).map_err(Rejection::BadRequest)
    }

    fn verify_bundle(&self, view: &dyn View, run: &Run, owner: &Step, bundle: Option<&Value>) -> Result<(), Rejection> {
        verify_bundle_metadata(view, run, owner, bundle)
    }

    fn finish_run(
        &self,
        ctx: &mut Ctx<'_>,
        run: &Run,
        status: RunStatus,
        summary: &str,
        cause: Option<BlockCause>,
    ) -> Vec<NewEvent> {
        crate::pipeline::finish_run(ctx, run, status, summary, cause)
    }

    fn verified_source(&self, view: &dyn View, config: &Config, parent: &Run, _: bool) -> Result<Value, Rejection> {
        // `verify_bytes` is the shell's: the artifact store re-hashes the bundle before it hands it out (module
        // documentation), so the domain checks the identity and the metadata only.
        let doc = match parent.to_v1() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        crate::board::deps::verified_source(view, config, &doc).map(|source| source_value(&source))
    }

    fn merged_publication(
        &self,
        view: &dyn View,
        config: &Config,
        parent: &Run,
        source: &Value,
        target: &str,
    ) -> Result<Option<Value>, Rejection> {
        let doc = match parent.to_v1() {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let source = source_of(source).ok_or_else(|| bad("Invalid verified source"))?;
        crate::board::deps::merged_publication(view, config, &doc, &source, target)
    }

    fn create_child(&self, ctx: &mut Ctx<'_>, spec: &ChildSpec) -> Result<(Value, Vec<NewEvent>), Rejection> {
        crate::ci_recovery::create_child_from_spec(ctx, spec)
    }
}

/// The `test` branch of v1 `_check_evidence` (`controller.py:1061-1079`), the only stage publication authority
/// checks. P1-03 owns the full port (1061-1107); P1-12 routes [`DomainSeams::check_evidence`] to it and deletes this
/// copy. Until then: the step's project test commands must be configured and the evidence must match them, one successful
/// command per configured argv, in order.
pub fn check_test_evidence(view: &dyn View, config: &Config, step: &Step, result: &Value) -> Result<(), Rejection> {
    let job = step.to_v1();
    let stage = text(&job, "stage").unwrap_or_default();
    if !matches!(stage, "test" | "deploy" | "merge") || get(result, "ok") != Some(&Value::Bool(true)) {
        return Ok(());
    }
    if stage != "test" || truthy_opt(get(&job, "environment")) {
        // Deploy and merge evidence and environment settings are P1-03's; publication only asks about tests.
        return Err(bad("Successful commands require matching exit-code evidence"));
    }
    let project_id = text(&job, "project").unwrap_or_default();
    let project = crate::config::effective_project(view, config, project_id)?.to_v1();
    let expected = get(&project, "test_commands")
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    if !crate::entities::run::truthy(&expected) {
        return Err(bad("Trusted project commands are not configured"));
    }
    let evidence = get(get_or_empty(result, "data"), "commands")
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    let matches = match (&evidence, &expected) {
        (Value::Array(items), Value::Array(argvs)) => {
            items.len() == argvs.len()
                && items.iter().zip(argvs).all(|(item, argv)| {
                    item.is_object()
                        && py_eq_opt(get(item, "argv"), Some(argv))
                        && py_eq_opt(get(item, "returncode"), Some(&json!(0)))
                })
        }
        _ => false,
    };
    if !matches {
        return Err(bad("Successful commands require matching exit-code evidence"));
    }
    Ok(())
}

/// The metadata part of v1 `_recovery_verify_bundle` (`controller.py:1598-1609`): the row must exist with every
/// field equal, and `size` present and within 1 byte to 20 MiB. Missing metadata refuses. v1's use-time byte checks
/// (the file exists, is not a symlink, its size, its hash) need the artifact store and are the shell's at claim time
/// (see the module's integration contract).
pub fn verify_bundle_metadata(
    view: &dyn View,
    run: &Run,
    owner: &Step,
    bundle: Option<&Value>,
) -> Result<(), Rejection> {
    let Some(bundle) = bundle.filter(|b| b.is_object()) else {
        return Err(bad("Source checkpoint is missing"));
    };
    let differs = || bad("Source checkpoint integrity differs");
    let id = text(bundle, "id").unwrap_or_default();
    let metadata = view.entity(ARTIFACT_KIND, id).ok_or_else(differs)?;
    let ok = text(&metadata, "id") == Some(id)
        && text(&metadata, "run_id") == Some(run.id())
        && text(&metadata, "project") == Some(run.project())
        && text(&metadata, "job_id") == Some(owner.id())
        && text(&metadata, "kind") == Some("git_bundle")
        && text(&metadata, "suffix") == Some(".bundle")
        && py_eq_opt(get(&metadata, "sha256"), get(bundle, "sha256"))
        && get(&metadata, "size")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_f64)
            .is_some_and(|size| (1.0..=20.0 * 1024.0 * 1024.0).contains(&size));
    if !ok {
        return Err(differs());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // IDEAS-01: an idea's merge steps publish from the idea branch and need only the repository's scope unless GitHub
    // merges on its own; an idea pull request needs a worker that opens pull requests.
    #[test]
    fn idea_modes_name_their_source_scope_and_capability() {
        let finish = json!({"id": "run-1", "publish_mode": "idea_pull_request", "publication_branch": "ideas/x/add-a"});
        assert_eq!(source_branch(&finish), "ideas/x/add-a");
        let plain = json!({"id": "run-1", "publication_branch": "ideas/x/add-a"});
        assert_eq!(source_branch(&plain), "codex/kordlet/run-1");
        let landing = json!({"publish_mode": "idea_branch"});
        assert!(idea_branch(&landing) && !scope_names_destination(&landing));
        assert!(!opens_pull_request(&landing, &landing));
        let opened = json!({"publish_mode": "idea_pull_request", "pr_auto_merge": false});
        assert!(!scope_names_destination(&opened) && opens_pull_request(&opened, &json!({})));
        let merging = json!({"publish_mode": "idea_pull_request", "pr_auto_merge": true});
        assert!(scope_names_destination(&merging));
        assert!(scope_names_destination(&json!({})) && !opens_pull_request(&json!({}), &json!({})));
    }

    // PR-BRANCH-NAME-01: a run's stored readable branch is its pull request's source; without one, or with one that is
    // not a readable `kordlet/` name, the source is `codex/kordlet/<run id>` as before.
    #[test]
    fn the_source_branch_is_the_runs_stored_name_or_its_run_id_branch() {
        assert_eq!(
            source_branch(&json!({"id": "run-1", "publication_branch": "kordlet/fix-the-parser-2"})),
            "kordlet/fix-the-parser-2"
        );
        assert_eq!(source_branch(&json!({"id": "run-1"})), "codex/kordlet/run-1");
        for bad in [
            json!(null),
            json!(""),
            json!("kordlet/"),
            json!("kordlet/Fix"),
            json!("kordlet/-fix"),
            json!("kordlet/fix-"),
            json!("kordlet/fix--it"),
            json!("kordlet/fix/it"),
            json!("codex/kordlet/run-1"),
            json!("main"),
            json!(format!("kordlet/{}", "a".repeat(57))),
            json!(7),
        ] {
            assert_eq!(
                source_branch(&json!({"id": "run-1", "publication_branch": bad})),
                "codex/kordlet/run-1",
                "{bad}"
            );
        }
        assert!(publication_branch_ok(&format!("kordlet/{}", "a".repeat(56))));
        assert!(pull_request_only(&json!({"publish_mode": "pull_request_only"})));
        assert!(!pull_request_only(&json!({"publish_mode": "merge"})));
        assert!(!pull_request_only(&json!({})));
    }

    #[test]
    fn python_equality_crosses_numbers_and_booleans() {
        assert!(py_eq(&json!(1), &json!(true)));
        assert!(py_eq(&json!(0), &json!(0.0)));
        assert!(!py_eq(&json!("1"), &json!(1)));
        assert!(py_eq(&json!([1, {"a": 2.0}]), &json!([true, {"a": 2}])));
        assert!(!py_eq(&json!({"a": 1}), &json!({"a": 1, "b": 2})));
        assert!(py_eq(&json!(u64::MAX), &json!(u64::MAX)));
        assert!(py_eq_opt(None, Some(&Value::Null)));
    }

    #[test]
    fn python_membership_follows_the_container_type() {
        assert_eq!(py_in(&json!("main"), &json!(["main", 1])), Ok(true));
        assert_eq!(py_in(&json!("ai"), &json!("main")), Ok(true));
        assert_eq!(py_in(&json!("main"), &json!({"main": 1})), Ok(true));
        assert_eq!(py_in(&json!(1), &json!({"1": 1})), Ok(false));
        assert_eq!(py_in(&json!("main"), &json!(null)), Err(PyError::Type));
        assert_eq!(py_in(&json!("main"), &json!(3)), Err(PyError::Type));
        assert_eq!(py_in(&json!(1), &json!("1")), Err(PyError::Type));
        assert_eq!(py_in(&json!([1]), &json!({})), Err(PyError::Type));
        assert_eq!(py_in_key(&json!("x"), &json!({}), "merge_branches"), Ok(false));
    }

    #[test]
    fn python_str_of_scalars() {
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(7)), "7");
        assert_eq!(py_str(&json!(2.0)), "2.0");
        assert_eq!(py_str(&json!(2.5)), "2.5");
        assert_eq!(py_str(&json!("a/b")), "a/b");
        assert_eq!(py_str(&json!(["a", 1])), "['a', 1]");
        assert_eq!(casefold("Acme/Straße"), "acme/strasse");
    }

    #[test]
    fn v1_time_text_matches_isoformat() {
        assert_eq!(v1_now(TsUs(1_700_000_000_000_000)), "2023-11-14T22:13:20+00:00");
        assert_eq!(v1_now(TsUs(1_700_000_000_000_001)), "2023-11-14T22:13:20.000001+00:00");
        assert_eq!(seconds(TsUs(1_500_000)), 1.5);
        assert_eq!(float(1.5), json!(1.5));
    }

    #[test]
    fn receipt_keys_match_python_json_dumps() {
        // json.dumps(["run-1", "job-1", 7]) == '["run-1", "job-1", 7]'
        let (key, digest) = reconcile_receipt("run-1", "job-1", 7, "k");
        assert_eq!(key, format!("{RECONCILE_RECEIPT_PREFIX}{}", hex_sha256(b"k")));
        assert_eq!(digest, hex_sha256(br#"["run-1", "job-1", 7]"#));
        let key = completion_receipt_key("job-1", "worker-1", "ab", "cd");
        assert_eq!(
            key,
            format!(
                "{COMPLETION_RECEIPT_PREFIX}{}",
                hex_sha256(br#"["job-1", "worker-1", "ab", "cd"]"#)
            )
        );
        assert_eq!(
            py_json_string("a\"b\\\n\u{1}é😀"),
            "\"a\\\"b\\\\\\n\\u0001\\u00e9\\ud83d\\ude00\""
        );
    }

    #[test]
    fn identifiers_follow_v1() {
        assert_eq!(identifier(Some(&json!("run-1")), "run id"), Ok("run-1"));
        for bad_id in [json!(""), json!("-x"), json!("a b"), json!(1), json!("a".repeat(97))] {
            assert_eq!(
                identifier(Some(&bad_id), "run id"),
                Err(Rejection::BadRequest("Invalid run id".into()))
            );
        }
        assert!(identifier(None, "job id").is_err());
        assert!(sha40_text(&"a".repeat(40)) && !sha40_text(&"A".repeat(40)) && !sha40_text("abc"));
        assert_eq!(py_int(Some(&json!(true))), None);
        assert!(!is_py_int(Some(&json!(1.0))));
    }
}
