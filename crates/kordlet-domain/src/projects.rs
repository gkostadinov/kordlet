//! Projects: owner-managed GitHub projects, the imported catalog, history bindings, worker enrollment status and the
//! grants that follow from them (`swarmhub/projects.py`, `swarmhub/project_metadata.py`, and the project part of
//! `swarmhub/config.py`).
//!
//! Everything here is pure. v1 reads GitHub inside `create` and `preview` through the `gh` command and mutates a
//! live `config["projects"]` dict beside the database; here the policies the owner changed live in the settings
//! (`config::effective_projects` overlays them on the file's policies on every read), and the decider that needs the
//! forge reads it through the shell:
//!
//! * [`preview_with`] runs v1's `preview` against a reader the caller supplies (`gh api ...` in the controller's
//!   forge service, a fake in a test) and answers v1's preview document.
//! * `create` and `preview` take that document under the reserved body key [`GITHUB_PREVIEW_KEY`]. The facade
//!   overwrites the key with its own read ([`with_github_preview`]) before it submits, so a client can never supply
//!   metadata; a client body that names the key is stripped first, as v1 would reject it as an unknown field. `create`
//!   does not take the document on trust either: it re-checks it as v1's `preview` does (the repository must be the
//!   one requested, every branch name valid, the default branch listed) and records only what passed.
//!
//! Each decider works on a [`support::Draft`]: v1's in-place mutations of settings, node rows and the policy dict,
//! with every write collected as an event, so a refusal anywhere discards the whole command as v1's rolled-back
//! transaction does.
//!
//! The effective worker allowlist (v1's `config["worker_projects"]` after `projects.initialize`) is derived by
//! [`effective_worker_projects`] from the settings and the node rows. The register decider and the node listing
//! read it there.

use std::collections::{BTreeMap, BTreeSet};

use kordlet_types::{NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::config::{self, Config, MANAGED_PROJECTS, PROJECT_CATALOG, PROJECT_HISTORY_BINDINGS};
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::truthy;
use crate::reply::Reply;
use crate::view::View;

use self::support::{Draft, Init, casefold, identifier, invalid, py_dumps, sha256_str};

/// v1's `projects._SOURCES`: catalog source id to project id.
pub const PROJECT_CATALOG_SOURCES: &str = "project_catalog_sources";
/// v1's `projects._ARCHIVED`: the projects the owner deleted.
pub const ARCHIVED_PROJECTS: &str = "archived_projects";
/// The key under which the shell hands `create` and `preview` the GitHub read (see the module documentation).
pub const GITHUB_PREVIEW_KEY: &str = "github_preview";
/// PUBLISHER-ANY-01: the publication `worker_id` that lets any available machine publish (as do null and absent).
pub const ANY_PUBLISHER: &str = "any";

use crate::sched::fallback::agent_label;
use crate::worker_reg::HARNESSES;
/// The agents a managed project allows when the owner names none: v1's two.
const DEFAULT_ALLOWED: [&str; 2] = ["codex", "claude"];
const LEAD_ERROR: &str = "Choose Codex, Claude, OMP or Paseo as lead";
const CREATE_KEYS: [&str; 10] = [
    "github_repo",
    "name",
    "planner_harness",
    "allowed_harnesses",
    "test_command",
    "worker_ids",
    "idempotency_key",
    "auto_install_dependencies",
    "publication",
    AGENT_KORDLET_ACCESS_KEY,
];
const EDIT_KEYS: [&str; 12] = [
    "name",
    "planner_harness",
    "allowed_harnesses",
    "test_command",
    "worker_ids",
    "idempotency_key",
    "auto_install_dependencies",
    "publication",
    "direct_push",
    "timeout_s",
    "implement_timeout_s",
    AGENT_KORDLET_ACCESS_KEY,
];

/// AGENT-KORDLET-01: the project setting that says what its cards' agent sessions may do with Kordlet's own tools.
pub const AGENT_KORDLET_ACCESS_KEY: &str = "agent_kordlet_access";
/// AGENT-KORDLET-01: the values of [`AGENT_KORDLET_ACCESS_KEY`]: `off` (the default: a session gets no Kordlet tools),
/// `read` (it reads its project's board and machines) and `read_message` (it also messages its project's other cards'
/// agents).
pub const AGENT_KORDLET_ACCESS: [&str; 3] = ["off", "read", "read_message"];

/// AGENT-KORDLET-01: a project definition's agent access, `off` when it names none or one this build does not know.
pub fn agent_kordlet_access(project: &Value) -> &'static str {
    let named = project.get(AGENT_KORDLET_ACCESS_KEY).and_then(Value::as_str);
    AGENT_KORDLET_ACCESS
        .into_iter()
        .find(|a| Some(*a) == named)
        .unwrap_or("off")
}

fn agent_access_choice(value: &Value) -> Result<&'static str, Rejection> {
    AGENT_KORDLET_ACCESS
        .into_iter()
        .find(|a| value.as_str() == Some(*a))
        .ok_or_else(|| invalid("Card agents' Kordlet access must be off, read or read_message"))
}

/// The step time limits an owner may set on a managed project, in seconds: `timeout_s` for plan, test, review and the
/// other stages, `implement_timeout_s` for implementation. A step keeps the limit it was created with, so a new limit
/// reaches the steps created after it (a retry doubles the step's own limit, never the project's).
const STEP_TIMEOUT_RANGE: std::ops::RangeInclusive<i64> = 60..=14_400;

/// The owner's `allowed_harnesses` for a managed project: a non-empty list of distinct known agents.
fn allowed_choice(value: &Value) -> Result<Vec<String>, Rejection> {
    let bad = || invalid("Allow one or more of Codex, Claude, OMP and Paseo");
    let items = value.as_array().filter(|a| !a.is_empty()).ok_or_else(bad)?;
    let mut out: Vec<String> = Vec::new();
    for item in items {
        match item.as_str().filter(|h| HARNESSES.contains(h)) {
            Some(h) if !out.iter().any(|o| o == h) => out.push(h.to_string()),
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

/// The agents a managed project allows with `planner` as its lead. A lead outside a list the owner chose in this
/// request is refused; one outside the list the project already had (or the default) joins it, so choosing omp or
/// Paseo as lead allows it without changing what Codex and Claude projects allow.
fn allowed_with_lead(planner: &str, chosen: Option<Vec<String>>, current: Option<&Value>) -> Result<Value, Rejection> {
    let explicit = chosen.is_some();
    let mut allowed = match chosen {
        Some(list) => list,
        None => current
            .map(support::strings)
            .unwrap_or_else(|| DEFAULT_ALLOWED.iter().map(|h| h.to_string()).collect()),
    };
    if !allowed.iter().any(|h| h == planner) {
        if explicit {
            return Err(invalid("The lead agent must be one of the allowed agents"));
        }
        allowed.push(planner.to_string());
    }
    Ok(json!(allowed))
}

pub mod support {
    //! Helpers the six modules of this package share. Nothing here is part of the decider contract.

    use std::collections::{BTreeMap, BTreeSet};

    use kordlet_types::events::fields::FieldsSet;
    use kordlet_types::hash::sha256_hex;
    use kordlet_types::{EntityKind, Event, NewEvent, TsUs, parse_rfc3339, rfc3339};
    use serde_json::{Map, Number, Value};

    use crate::config::{self, Config};
    use crate::engine::{Ctx, Rejection};
    use crate::entities::node::{self, Node};
    use crate::entities::settings;
    use crate::view::{Overlay, View, fields_set, v1_event};

    /// A 400 with v1's text.
    pub fn invalid(message: impl Into<String>) -> Rejection {
        Rejection::BadRequest(message.into())
    }

    /// `config.identifier`: `[A-Za-z0-9][A-Za-z0-9_.-]{0,95}`.
    pub fn is_identifier(text: &str) -> bool {
        let mut chars = text.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        text.chars().count() <= 96
            && first.is_ascii_alphanumeric()
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    }

    /// `config.identifier(value, name)`: the identifier, or a 400 `Invalid <name>`.
    pub fn identifier(value: Option<&Value>, name: &str) -> Result<String, Rejection> {
        match value.and_then(Value::as_str) {
            Some(text) if is_identifier(text) => Ok(text.to_string()),
            _ => Err(invalid(format!("Invalid {name}"))),
        }
    }

    /// Python's `datetime.now(timezone.utc).isoformat()` for an instant: `+00:00`, microseconds only when not zero.
    pub fn v1_timestamp(ts: TsUs) -> String {
        let text = rfc3339(ts);
        match text.strip_suffix(".000000Z") {
            Some(whole) => format!("{whole}+00:00"),
            None => format!("{}+00:00", text.trim_end_matches('Z')),
        }
    }

    /// `datetime.fromisoformat(text.replace("Z", "+00:00"))` for the timestamps v1's writers produce: RFC 3339 with a
    /// UTC offset. Python rejects text with whitespace around it and a lower-case `z`, as does this; the looser spellings its parser
    /// accepts (a week date, a basic-format date, `24:00`) are not accepted.
    pub fn parse_iso(text: &str) -> Option<TsUs> {
        if text != text.trim() || text.contains('z') {
            return None;
        }
        parse_rfc3339(&text.replace('Z', "+00:00"))
    }

    /// `hashlib.sha256(text.encode()).hexdigest()`.
    pub fn sha256_str(text: &str) -> String {
        sha256_hex(text.as_bytes())
    }

    /// `str.casefold()`: Unicode full case folding. A character folds to its lower case, except the 297 characters
    /// of [`CASEFOLD_EXCEPTIONS`], whose fold is another text (`ß` is `ss`, `ſ` is `s`, `ς` is `σ`, a ligature is its
    /// letters). Folding is character by character, so a capital sigma is `σ` at the end of a word too, where
    /// `str::to_lowercase` would write `ς`.
    pub fn casefold(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match CASEFOLD_EXCEPTIONS.binary_search_by_key(&(c as u32), |(from, _)| *from) {
                Ok(at) => out.push_str(CASEFOLD_EXCEPTIONS[at].1),
                Err(_) => out.extend(c.to_lowercase()),
            }
        }
        out
    }

    /// The characters whose `str.casefold()` differs from their lower case, sorted by code point, as Python 3.15
    /// (Unicode 17) lists them. Generated once from the interpreter; the differential tests compare the fold of
    /// generated text with v1's.
    #[rustfmt::skip]
    pub(super) const CASEFOLD_EXCEPTIONS: [(u32, &str); 297] = [
        (0xb5, "\u{3bc}"), (0xdf, "\u{73}\u{73}"), (0x149, "\u{2bc}\u{6e}"), (0x17f, "\u{73}"),
        (0x1f0, "\u{6a}\u{30c}"), (0x345, "\u{3b9}"), (0x390, "\u{3b9}\u{308}\u{301}"),
        (0x3b0, "\u{3c5}\u{308}\u{301}"), (0x3c2, "\u{3c3}"), (0x3d0, "\u{3b2}"), (0x3d1, "\u{3b8}"),
        (0x3d5, "\u{3c6}"), (0x3d6, "\u{3c0}"), (0x3f0, "\u{3ba}"), (0x3f1, "\u{3c1}"), (0x3f5, "\u{3b5}"),
        (0x587, "\u{565}\u{582}"), (0x13a0, "\u{13a0}"), (0x13a1, "\u{13a1}"), (0x13a2, "\u{13a2}"),
        (0x13a3, "\u{13a3}"), (0x13a4, "\u{13a4}"), (0x13a5, "\u{13a5}"), (0x13a6, "\u{13a6}"),
        (0x13a7, "\u{13a7}"), (0x13a8, "\u{13a8}"), (0x13a9, "\u{13a9}"), (0x13aa, "\u{13aa}"),
        (0x13ab, "\u{13ab}"), (0x13ac, "\u{13ac}"), (0x13ad, "\u{13ad}"), (0x13ae, "\u{13ae}"),
        (0x13af, "\u{13af}"), (0x13b0, "\u{13b0}"), (0x13b1, "\u{13b1}"), (0x13b2, "\u{13b2}"),
        (0x13b3, "\u{13b3}"), (0x13b4, "\u{13b4}"), (0x13b5, "\u{13b5}"), (0x13b6, "\u{13b6}"),
        (0x13b7, "\u{13b7}"), (0x13b8, "\u{13b8}"), (0x13b9, "\u{13b9}"), (0x13ba, "\u{13ba}"),
        (0x13bb, "\u{13bb}"), (0x13bc, "\u{13bc}"), (0x13bd, "\u{13bd}"), (0x13be, "\u{13be}"),
        (0x13bf, "\u{13bf}"), (0x13c0, "\u{13c0}"), (0x13c1, "\u{13c1}"), (0x13c2, "\u{13c2}"),
        (0x13c3, "\u{13c3}"), (0x13c4, "\u{13c4}"), (0x13c5, "\u{13c5}"), (0x13c6, "\u{13c6}"),
        (0x13c7, "\u{13c7}"), (0x13c8, "\u{13c8}"), (0x13c9, "\u{13c9}"), (0x13ca, "\u{13ca}"),
        (0x13cb, "\u{13cb}"), (0x13cc, "\u{13cc}"), (0x13cd, "\u{13cd}"), (0x13ce, "\u{13ce}"),
        (0x13cf, "\u{13cf}"), (0x13d0, "\u{13d0}"), (0x13d1, "\u{13d1}"), (0x13d2, "\u{13d2}"),
        (0x13d3, "\u{13d3}"), (0x13d4, "\u{13d4}"), (0x13d5, "\u{13d5}"), (0x13d6, "\u{13d6}"),
        (0x13d7, "\u{13d7}"), (0x13d8, "\u{13d8}"), (0x13d9, "\u{13d9}"), (0x13da, "\u{13da}"),
        (0x13db, "\u{13db}"), (0x13dc, "\u{13dc}"), (0x13dd, "\u{13dd}"), (0x13de, "\u{13de}"),
        (0x13df, "\u{13df}"), (0x13e0, "\u{13e0}"), (0x13e1, "\u{13e1}"), (0x13e2, "\u{13e2}"),
        (0x13e3, "\u{13e3}"), (0x13e4, "\u{13e4}"), (0x13e5, "\u{13e5}"), (0x13e6, "\u{13e6}"),
        (0x13e7, "\u{13e7}"), (0x13e8, "\u{13e8}"), (0x13e9, "\u{13e9}"), (0x13ea, "\u{13ea}"),
        (0x13eb, "\u{13eb}"), (0x13ec, "\u{13ec}"), (0x13ed, "\u{13ed}"), (0x13ee, "\u{13ee}"),
        (0x13ef, "\u{13ef}"), (0x13f0, "\u{13f0}"), (0x13f1, "\u{13f1}"), (0x13f2, "\u{13f2}"),
        (0x13f3, "\u{13f3}"), (0x13f4, "\u{13f4}"), (0x13f5, "\u{13f5}"), (0x13f8, "\u{13f0}"),
        (0x13f9, "\u{13f1}"), (0x13fa, "\u{13f2}"), (0x13fb, "\u{13f3}"), (0x13fc, "\u{13f4}"),
        (0x13fd, "\u{13f5}"), (0x1c80, "\u{432}"), (0x1c81, "\u{434}"), (0x1c82, "\u{43e}"),
        (0x1c83, "\u{441}"), (0x1c84, "\u{442}"), (0x1c85, "\u{442}"), (0x1c86, "\u{44a}"),
        (0x1c87, "\u{463}"), (0x1c88, "\u{a64b}"), (0x1e96, "\u{68}\u{331}"), (0x1e97, "\u{74}\u{308}"),
        (0x1e98, "\u{77}\u{30a}"), (0x1e99, "\u{79}\u{30a}"), (0x1e9a, "\u{61}\u{2be}"), (0x1e9b, "\u{1e61}"),
        (0x1e9e, "\u{73}\u{73}"), (0x1f50, "\u{3c5}\u{313}"), (0x1f52, "\u{3c5}\u{313}\u{300}"),
        (0x1f54, "\u{3c5}\u{313}\u{301}"), (0x1f56, "\u{3c5}\u{313}\u{342}"), (0x1f80, "\u{1f00}\u{3b9}"),
        (0x1f81, "\u{1f01}\u{3b9}"), (0x1f82, "\u{1f02}\u{3b9}"), (0x1f83, "\u{1f03}\u{3b9}"),
        (0x1f84, "\u{1f04}\u{3b9}"), (0x1f85, "\u{1f05}\u{3b9}"), (0x1f86, "\u{1f06}\u{3b9}"),
        (0x1f87, "\u{1f07}\u{3b9}"), (0x1f88, "\u{1f00}\u{3b9}"), (0x1f89, "\u{1f01}\u{3b9}"),
        (0x1f8a, "\u{1f02}\u{3b9}"), (0x1f8b, "\u{1f03}\u{3b9}"), (0x1f8c, "\u{1f04}\u{3b9}"),
        (0x1f8d, "\u{1f05}\u{3b9}"), (0x1f8e, "\u{1f06}\u{3b9}"), (0x1f8f, "\u{1f07}\u{3b9}"),
        (0x1f90, "\u{1f20}\u{3b9}"), (0x1f91, "\u{1f21}\u{3b9}"), (0x1f92, "\u{1f22}\u{3b9}"),
        (0x1f93, "\u{1f23}\u{3b9}"), (0x1f94, "\u{1f24}\u{3b9}"), (0x1f95, "\u{1f25}\u{3b9}"),
        (0x1f96, "\u{1f26}\u{3b9}"), (0x1f97, "\u{1f27}\u{3b9}"), (0x1f98, "\u{1f20}\u{3b9}"),
        (0x1f99, "\u{1f21}\u{3b9}"), (0x1f9a, "\u{1f22}\u{3b9}"), (0x1f9b, "\u{1f23}\u{3b9}"),
        (0x1f9c, "\u{1f24}\u{3b9}"), (0x1f9d, "\u{1f25}\u{3b9}"), (0x1f9e, "\u{1f26}\u{3b9}"),
        (0x1f9f, "\u{1f27}\u{3b9}"), (0x1fa0, "\u{1f60}\u{3b9}"), (0x1fa1, "\u{1f61}\u{3b9}"),
        (0x1fa2, "\u{1f62}\u{3b9}"), (0x1fa3, "\u{1f63}\u{3b9}"), (0x1fa4, "\u{1f64}\u{3b9}"),
        (0x1fa5, "\u{1f65}\u{3b9}"), (0x1fa6, "\u{1f66}\u{3b9}"), (0x1fa7, "\u{1f67}\u{3b9}"),
        (0x1fa8, "\u{1f60}\u{3b9}"), (0x1fa9, "\u{1f61}\u{3b9}"), (0x1faa, "\u{1f62}\u{3b9}"),
        (0x1fab, "\u{1f63}\u{3b9}"), (0x1fac, "\u{1f64}\u{3b9}"), (0x1fad, "\u{1f65}\u{3b9}"),
        (0x1fae, "\u{1f66}\u{3b9}"), (0x1faf, "\u{1f67}\u{3b9}"), (0x1fb2, "\u{1f70}\u{3b9}"),
        (0x1fb3, "\u{3b1}\u{3b9}"), (0x1fb4, "\u{3ac}\u{3b9}"), (0x1fb6, "\u{3b1}\u{342}"),
        (0x1fb7, "\u{3b1}\u{342}\u{3b9}"), (0x1fbc, "\u{3b1}\u{3b9}"), (0x1fbe, "\u{3b9}"),
        (0x1fc2, "\u{1f74}\u{3b9}"), (0x1fc3, "\u{3b7}\u{3b9}"), (0x1fc4, "\u{3ae}\u{3b9}"),
        (0x1fc6, "\u{3b7}\u{342}"), (0x1fc7, "\u{3b7}\u{342}\u{3b9}"), (0x1fcc, "\u{3b7}\u{3b9}"),
        (0x1fd2, "\u{3b9}\u{308}\u{300}"), (0x1fd3, "\u{3b9}\u{308}\u{301}"), (0x1fd6, "\u{3b9}\u{342}"),
        (0x1fd7, "\u{3b9}\u{308}\u{342}"), (0x1fe2, "\u{3c5}\u{308}\u{300}"),
        (0x1fe3, "\u{3c5}\u{308}\u{301}"), (0x1fe4, "\u{3c1}\u{313}"), (0x1fe6, "\u{3c5}\u{342}"),
        (0x1fe7, "\u{3c5}\u{308}\u{342}"), (0x1ff2, "\u{1f7c}\u{3b9}"), (0x1ff3, "\u{3c9}\u{3b9}"),
        (0x1ff4, "\u{3ce}\u{3b9}"), (0x1ff6, "\u{3c9}\u{342}"), (0x1ff7, "\u{3c9}\u{342}\u{3b9}"),
        (0x1ffc, "\u{3c9}\u{3b9}"), (0xab70, "\u{13a0}"), (0xab71, "\u{13a1}"), (0xab72, "\u{13a2}"),
        (0xab73, "\u{13a3}"), (0xab74, "\u{13a4}"), (0xab75, "\u{13a5}"), (0xab76, "\u{13a6}"),
        (0xab77, "\u{13a7}"), (0xab78, "\u{13a8}"), (0xab79, "\u{13a9}"), (0xab7a, "\u{13aa}"),
        (0xab7b, "\u{13ab}"), (0xab7c, "\u{13ac}"), (0xab7d, "\u{13ad}"), (0xab7e, "\u{13ae}"),
        (0xab7f, "\u{13af}"), (0xab80, "\u{13b0}"), (0xab81, "\u{13b1}"), (0xab82, "\u{13b2}"),
        (0xab83, "\u{13b3}"), (0xab84, "\u{13b4}"), (0xab85, "\u{13b5}"), (0xab86, "\u{13b6}"),
        (0xab87, "\u{13b7}"), (0xab88, "\u{13b8}"), (0xab89, "\u{13b9}"), (0xab8a, "\u{13ba}"),
        (0xab8b, "\u{13bb}"), (0xab8c, "\u{13bc}"), (0xab8d, "\u{13bd}"), (0xab8e, "\u{13be}"),
        (0xab8f, "\u{13bf}"), (0xab90, "\u{13c0}"), (0xab91, "\u{13c1}"), (0xab92, "\u{13c2}"),
        (0xab93, "\u{13c3}"), (0xab94, "\u{13c4}"), (0xab95, "\u{13c5}"), (0xab96, "\u{13c6}"),
        (0xab97, "\u{13c7}"), (0xab98, "\u{13c8}"), (0xab99, "\u{13c9}"), (0xab9a, "\u{13ca}"),
        (0xab9b, "\u{13cb}"), (0xab9c, "\u{13cc}"), (0xab9d, "\u{13cd}"), (0xab9e, "\u{13ce}"),
        (0xab9f, "\u{13cf}"), (0xaba0, "\u{13d0}"), (0xaba1, "\u{13d1}"), (0xaba2, "\u{13d2}"),
        (0xaba3, "\u{13d3}"), (0xaba4, "\u{13d4}"), (0xaba5, "\u{13d5}"), (0xaba6, "\u{13d6}"),
        (0xaba7, "\u{13d7}"), (0xaba8, "\u{13d8}"), (0xaba9, "\u{13d9}"), (0xabaa, "\u{13da}"),
        (0xabab, "\u{13db}"), (0xabac, "\u{13dc}"), (0xabad, "\u{13dd}"), (0xabae, "\u{13de}"),
        (0xabaf, "\u{13df}"), (0xabb0, "\u{13e0}"), (0xabb1, "\u{13e1}"), (0xabb2, "\u{13e2}"),
        (0xabb3, "\u{13e3}"), (0xabb4, "\u{13e4}"), (0xabb5, "\u{13e5}"), (0xabb6, "\u{13e6}"),
        (0xabb7, "\u{13e7}"), (0xabb8, "\u{13e8}"), (0xabb9, "\u{13e9}"), (0xabba, "\u{13ea}"),
        (0xabbb, "\u{13eb}"), (0xabbc, "\u{13ec}"), (0xabbd, "\u{13ed}"), (0xabbe, "\u{13ee}"),
        (0xabbf, "\u{13ef}"), (0xfb00, "\u{66}\u{66}"), (0xfb01, "\u{66}\u{69}"), (0xfb02, "\u{66}\u{6c}"),
        (0xfb03, "\u{66}\u{66}\u{69}"), (0xfb04, "\u{66}\u{66}\u{6c}"), (0xfb05, "\u{73}\u{74}"),
        (0xfb06, "\u{73}\u{74}"), (0xfb13, "\u{574}\u{576}"), (0xfb14, "\u{574}\u{565}"),
        (0xfb15, "\u{574}\u{56b}"), (0xfb16, "\u{57e}\u{576}"), (0xfb17, "\u{574}\u{56d}"),
    ];

    /// Python's `json.dumps(value, sort_keys=True)`: `", "` and `": "` separators, keys sorted, `ensure_ascii`.
    /// v1's request digests hash exactly this text, so receipts written by either side compare equal.
    pub fn py_dumps(value: &Value) -> String {
        let mut out = String::new();
        write_value(value, &mut out);
        out
    }

    fn write_value(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Number(n) => out.push_str(&py_number(n)),
            Value::String(s) => write_string(s, out),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_value(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, key) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_string(key, out);
                    out.push_str(": ");
                    write_value(&map[key], out);
                }
                out.push('}');
            }
        }
    }

    fn write_string(text: &str, out: &mut String) {
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                c if (0x20..0x7f).contains(&(c as u32)) => out.push(c),
                c => {
                    let mut units = [0u16; 2];
                    for unit in c.encode_utf16(&mut units) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
        }
        out.push('"');
    }

    fn py_number(n: &Number) -> String {
        if n.is_i64() || n.is_u64() {
            return n.to_string();
        }
        n.as_f64().map_or_else(|| n.to_string(), py_float_repr)
    }

    /// Python's `repr(float)`: the shortest round-trip digits, positional between 1e-4 and 1e16, exponent otherwise.
    ///
    /// One difference remains: when two shortest spellings are equally close to the double (only possible for a value
    /// between 2^50 and 2^51 with a fraction of .25 or .75), Python writes the one with the even last digit and this
    /// writes the larger. Request digests of a body that carries such a number are the only place it could show.
    pub fn py_float_repr(f: f64) -> String {
        if f == 0.0 {
            return if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_string();
        }
        let sign = if f < 0.0 { "-" } else { "" };
        let scientific = format!("{:e}", f.abs());
        let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
        let exp: i32 = exponent.parse().unwrap_or(0);
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        let body = if !(-4..16).contains(&exp) {
            let (first, rest) = digits.split_at(1);
            let mantissa = if rest.is_empty() {
                first.to_string()
            } else {
                format!("{first}.{rest}")
            };
            format!("{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
        } else if exp >= 0 {
            let whole = exp as usize + 1;
            if digits.len() <= whole {
                format!("{digits}{}.0", "0".repeat(whole - digits.len()))
            } else {
                format!("{}.{}", &digits[..whole], &digits[whole..])
            }
        } else {
            format!("0.{}{digits}", "0".repeat((-exp - 1) as usize))
        };
        format!("{sign}{body}")
    }

    /// Python's `str(value)`: scalars as Python prints them, containers as their `repr`.
    pub fn py_str(value: &Value) -> String {
        match value {
            Value::String(s) => s.clone(),
            other => py_repr(other),
        }
    }

    fn py_repr(value: &Value) -> String {
        match value {
            Value::Null => "None".to_string(),
            Value::Bool(true) => "True".to_string(),
            Value::Bool(false) => "False".to_string(),
            Value::Number(n) => py_number(n),
            Value::String(s) => {
                let quote = if s.contains('\'') && !s.contains('"') {
                    '"'
                } else {
                    '\''
                };
                let mut out = String::new();
                out.push(quote);
                for c in s.chars() {
                    match c {
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        c if c == quote => {
                            out.push('\\');
                            out.push(c);
                        }
                        c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
                        c => out.push(c),
                    }
                }
                out.push(quote);
                out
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

    /// Python's `posixpath.normpath`.
    pub fn posix_normpath(path: &str) -> String {
        if path.is_empty() {
            return ".".to_string();
        }
        let initial = if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            usize::from(path.starts_with('/'))
        };
        let mut parts: Vec<&str> = Vec::new();
        for part in path.split('/') {
            if part.is_empty() || part == "." {
                continue;
            }
            if part != ".." || (initial == 0 && parts.is_empty()) || parts.last() == Some(&"..") {
                parts.push(part);
            } else {
                parts.pop();
            }
        }
        let joined = format!("{}{}", "/".repeat(initial), parts.join("/"));
        if joined.is_empty() { ".".to_string() } else { joined }
    }

    /// `pathlib.PurePosixPath(path)` as text: duplicate separators and `.` parts dropped, two leading slashes kept.
    pub fn posix_pure(path: &str) -> String {
        let initial = if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            usize::from(path.starts_with('/'))
        };
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        let joined = format!("{}{}", "/".repeat(initial), parts.join("/"));
        if joined.is_empty() { ".".to_string() } else { joined }
    }

    /// `pathlib.PureWindowsPath(path)`: drive, root and the parts after them (Python 3.12 `ntpath.splitroot`).
    #[derive(Debug, Clone, PartialEq)]
    pub struct WinPath {
        pub drive: String,
        pub root: String,
        pub parts: Vec<String>,
    }

    impl WinPath {
        /// Parses as pathlib does: `/` is a separator, empty and `.` parts disappear.
        pub fn parse(path: &str) -> WinPath {
            let p = path.replace('/', "\\");
            let chars: Vec<char> = p.chars().collect();
            let at = |i: usize| chars.get(i).copied();
            let (drive, root, rest): (String, String, String) = if at(0) == Some('\\') {
                if at(1) == Some('\\') {
                    let index = chars[2..].iter().position(|c| *c == '\\').map(|i| i + 2);
                    let index2 = index.and_then(|i| chars[i + 1..].iter().position(|c| *c == '\\').map(|j| j + i + 1));
                    match (index, index2) {
                        (Some(_), Some(j)) => (
                            chars[..j].iter().collect(),
                            "\\".to_string(),
                            chars[j + 1..].iter().collect(),
                        ),
                        _ => (p.clone(), String::new(), String::new()),
                    }
                } else {
                    (String::new(), "\\".to_string(), chars[1..].iter().collect())
                }
            } else if at(1) == Some(':') {
                if at(2) == Some('\\') {
                    (
                        chars[..2].iter().collect(),
                        "\\".to_string(),
                        chars[3..].iter().collect(),
                    )
                } else {
                    (chars[..2].iter().collect(), String::new(), chars[2..].iter().collect())
                }
            } else {
                (String::new(), String::new(), p.clone())
            };
            WinPath {
                drive,
                root,
                parts: rest
                    .split('\\')
                    .filter(|part| !part.is_empty() && *part != ".")
                    .map(str::to_string)
                    .collect(),
            }
        }

        /// pathlib's `is_absolute()` on Windows: a drive and a root.
        pub fn is_absolute(&self) -> bool {
            !self.drive.is_empty() && !self.root.is_empty()
        }

        /// `str(path)`: `.` for an empty path.
        pub fn render(&self) -> String {
            let text = format!("{}{}{}", self.drive, self.root, self.parts.join("\\"));
            if text.is_empty() { ".".to_string() } else { text }
        }

        /// `len(path.parts)`.
        pub fn parts_len(&self) -> usize {
            usize::from(!self.drive.is_empty() || !self.root.is_empty()) + self.parts.len()
        }
    }

    /// Which view of the policies and allowlists a draft starts from.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Init {
        /// v1 at start, before `projects.initialize` ran: the file's policies and allowlists only.
        File,
        /// The owner's settings overlaid on the file's policies; the allowlists stay the file's. For deciders that
        /// read policies and never grant.
        Projects,
        /// v1 after `initialize`: the owner's settings overlaid on the file's policies, and the derived allowlists.
        Derived,
    }

    /// A checkpoint of a draft, to undo one step of a command that v1 commits step by step.
    pub struct Mark {
        events: usize,
        projects: BTreeMap<String, Value>,
        allowlists: BTreeMap<String, Vec<String>>,
        history_scopes: Value,
    }

    /// A decision under construction: v1's in-place writes to the database and to the live configuration, collected
    /// as events. Reads see every write made so far.
    pub struct Draft<'a> {
        base: &'a dyn View,
        pub config: &'a Config,
        pub now: TsUs,
        overlay: Overlay<'a>,
        events: Vec<NewEvent>,
        /// v1's `c.config["projects"]`.
        pub projects: BTreeMap<String, Value>,
        /// v1's `c.config["worker_projects"]`.
        pub allowlists: BTreeMap<String, Vec<String>>,
        /// v1's `c.config["history_worker_projects"]`.
        pub history_scopes: Value,
    }

    impl<'a> Draft<'a> {
        /// A draft on `ctx`'s view.
        pub fn new(ctx: &Ctx<'a>, init: Init) -> Draft<'a> {
            Draft::over(ctx.view, ctx.config, ctx.now, init)
        }

        /// A draft on a view.
        pub fn over(view: &'a dyn View, config: &'a Config, now: TsUs, init: Init) -> Draft<'a> {
            let file_scopes = config
                .get("history_worker_projects")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| Value::Object(Map::new()));
            let mut draft = Draft {
                base: view,
                config,
                now,
                overlay: Overlay::new(view),
                events: Vec::new(),
                projects: BTreeMap::new(),
                allowlists: file_allowlists(config),
                history_scopes: file_scopes,
            };
            if init == Init::File {
                draft.projects = config.projects.clone();
            } else {
                draft.projects = config::effective_projects(view, config);
                if let Some(scopes) = view.setting("history_worker_projects").filter(Value::is_object) {
                    draft.history_scopes = scopes;
                }
            }
            if init == Init::Derived {
                draft.allowlists = super::effective_worker_projects_at(view, config, now);
            }
            draft
        }

        /// The view with this draft's writes folded in.
        pub fn view(&self) -> &dyn View {
            &self.overlay
        }

        /// Records events and folds them into the view.
        pub fn emit(&mut self, events: Vec<NewEvent>) {
            self.overlay.apply_events(&events);
            self.events.extend(events);
        }

        /// A setting's current `data`.
        pub fn setting(&self, key: &str) -> Option<Value> {
            self.overlay.setting(key)
        }

        /// `store.setting(key, {})`: a setting that must be an object.
        pub fn setting_map(&self, key: &str) -> Map<String, Value> {
            match self.setting(key) {
                Some(Value::Object(map)) => map,
                _ => Map::new(),
            }
        }

        /// `store.set_setting(key, value)`, skipped when the value is already there.
        pub fn set_setting(&mut self, key: &str, value: Value) {
            if self.setting(key).as_ref() != Some(&value) {
                self.emit(vec![settings::put(key, value)]);
            }
        }

        /// A node row as v1's dict.
        pub fn node_map(&self, id: &str) -> Option<Map<String, Value>> {
            match self.overlay.node(id)?.to_v1() {
                Value::Object(map) => Some(map),
                _ => None,
            }
        }

        /// A worker row as v1's dict.
        pub fn worker_map(&self, id: &str) -> Option<Map<String, Value>> {
            match self.overlay.worker(id)?.to_v1() {
                Value::Object(map) => Some(map),
                _ => None,
            }
        }

        /// `store.put("nodes", node)`: the field changes from the stored row to `node`.
        pub fn put_node(&mut self, node: Map<String, Value>) {
            let Some(id) = node.get("id").and_then(Value::as_str).map(str::to_string) else {
                return;
            };
            let before = self.overlay.node(&id);
            let Ok(after) = Node::from_v1(&Value::Object(node)) else {
                return;
            };
            if let Some(event) = crate::view::put(before.as_ref(), &after) {
                self.emit(vec![event]);
            }
        }

        /// `store.event(kind, data, run_id)`.
        pub fn event(&mut self, kind: &str, data: Map<String, Value>, run_id: Option<&str>) {
            if let Some(event) = v1_event(kind, data, run_id) {
                self.emit(vec![event]);
            }
        }

        /// A document write of any kind (`store.put`, `board._put`).
        pub fn field_change(&mut self, kind: EntityKind, id: &str, set: Map<String, Value>, unset: Vec<String>) {
            self.emit(vec![fields_set(kind, id, set, unset)]);
        }

        /// Whether v1 would call `worker_id` known: a node row, a worker row or a configured token.
        pub fn known(&self, worker_id: &str) -> bool {
            super::is_known_worker(&self.overlay, self.config, worker_id)
        }

        /// A checkpoint.
        pub fn mark(&self) -> Mark {
            Mark {
                events: self.events.len(),
                projects: self.projects.clone(),
                allowlists: self.allowlists.clone(),
                history_scopes: self.history_scopes.clone(),
            }
        }

        /// Undoes everything since `mark`.
        pub fn restore(&mut self, mark: Mark) {
            self.events.truncate(mark.events);
            self.overlay = Overlay::new(self.base);
            let kept = self.events.clone();
            self.overlay.apply_events(&kept);
            self.projects = mark.projects;
            self.allowlists = mark.allowlists;
            self.history_scopes = mark.history_scopes;
        }

        /// The collected events.
        pub fn into_events(self) -> Vec<NewEvent> {
            self.events
        }

        /// The events so far, for tests.
        pub fn events(&self) -> &[NewEvent] {
            &self.events
        }
    }

    /// The file's `worker_projects`: worker id to project ids.
    pub fn file_allowlists(config: &Config) -> BTreeMap<String, Vec<String>> {
        let mut out = BTreeMap::new();
        if let Some(Value::Object(map)) = config.get("worker_projects") {
            for (worker, list) in map {
                out.insert(worker.clone(), strings(list));
            }
        }
        out
    }

    /// The string members of a JSON array, in order; anything else is empty.
    pub fn strings(value: &Value) -> Vec<String> {
        match value {
            Value::Array(items) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        }
    }

    /// A set of the string members of a JSON array.
    pub fn string_set(value: &Value) -> BTreeSet<String> {
        strings(value).into_iter().collect()
    }

    /// A JSON array of strings.
    pub fn string_array<I: IntoIterator<Item = String>>(items: I) -> Value {
        Value::Array(items.into_iter().map(Value::String).collect())
    }

    /// The `FieldsSet` of an event, if it is one (tests).
    pub fn fields_of(event: &NewEvent) -> Option<&FieldsSet> {
        match &event.event {
            Event::Fields(fields) => Some(fields),
            _ => None,
        }
    }

    /// The node entity kind, re-exported for the sibling modules.
    pub const NODE_KIND: EntityKind = node::KIND;
}

// ---------------------------------------------------------------------------------------------------------------
// Workers, nodes and freshness, as the project code reads them.
// ---------------------------------------------------------------------------------------------------------------

/// The worker ids v1 configures tokens for (`config["worker_tokens"]`). The translator drops the token paths; the
/// ids stay, as an object's keys or as an array.
pub fn worker_token_ids(config: &Config) -> BTreeSet<String> {
    match config.get("worker_tokens") {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        Some(other) => support::string_set(other),
        None => BTreeSet::new(),
    }
}

/// v1's `known` set of `projects._nodes`: a node row, a worker row or a configured token.
pub fn is_known_worker(view: &dyn View, config: &Config, worker_id: &str) -> bool {
    view.node(worker_id).is_some() || view.worker(worker_id).is_some() || worker_token_ids(config).contains(worker_id)
}

/// Whether the worker's last contact is younger than the freshness window (`time.time() - last_seen < 45`).
pub fn is_fresh(view: &dyn View, config: &Config, now: TsUs, worker_id: &str) -> bool {
    let seen = view.worker_seen(worker_id).or_else(|| {
        let worker = view.worker(worker_id)?;
        let seconds = worker.last_seen.get()?.as_f64()?;
        Some(TsUs((seconds * 1_000_000.0) as i64))
    });
    seen.is_some_and(|at| now.0 - at.0 < config.fresh_seconds * 1_000_000)
}

/// v1's `_node_allows(worker_id, project)`: a revoked or disabled node allows nothing; a node without a project list
/// allows every enrolled project.
pub fn node_allows(view: &dyn View, config: &Config, worker_id: &str, project: Option<&str>) -> bool {
    let node = view.node(worker_id);
    if let Some(node) = &node
        && (node.revoked.get().copied().unwrap_or(false) || node.enabled.get() == Some(&false))
    {
        return false;
    }
    let (Some(project), Some(node)) = (project.filter(|p| !p.is_empty()), node) else {
        return true;
    };
    match node.to_v1().get("projects") {
        Some(list) => support::strings(list).iter().any(|p| p == project),
        None => config::effective_projects(view, config).contains_key(project),
    }
}

/// The projects a worker may advertise, as v1's overlay `config["worker_projects"]` holds them after
/// `projects.initialize`: the file's allowlists, with every owner-managed project granted to its selected workers.
pub fn effective_worker_projects(view: &dyn View, config: &Config, now: TsUs) -> BTreeMap<String, Vec<String>> {
    effective_worker_projects_at(view, config, now)
}

pub(crate) fn effective_worker_projects_at(
    view: &dyn View,
    config: &Config,
    now: TsUs,
) -> BTreeMap<String, Vec<String>> {
    let mut draft = Draft::over(view, config, now, Init::File);
    let archived = archived_projects(draft.view());
    for (project_id, project) in draft.setting_map(MANAGED_PROJECTS) {
        if !archived.contains_key(&project_id) {
            let selected = selected_workers(&project);
            draft.grant(&project_id, &[], &selected);
        }
    }
    draft.allowlists
}

/// `project.get("selected_workers", [])`.
fn selected_workers(project: &Value) -> Vec<String> {
    project
        .get("selected_workers")
        .map(support::strings)
        .unwrap_or_default()
}

/// The projects the owner deleted (`archived_projects`): hidden everywhere, restorable from Trash.
pub fn archived_projects(view: &dyn View) -> Map<String, Value> {
    match view.setting(ARCHIVED_PROJECTS) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

impl Draft<'_> {
    /// v1's `_grant(c, project_id, old, selected)`: the node rows and allowlists of every worker involved list the
    /// project when selected and drop it when not. Workers that are unknown or revoked are left alone.
    pub fn grant(&mut self, project_id: &str, old: &[String], selected: &[String]) {
        let involved: BTreeSet<&String> = old.iter().chain(selected.iter()).collect();
        for worker_id in involved {
            let node = self.node_map(worker_id);
            let revoked = node.as_ref().and_then(|n| n.get("revoked")).is_some_and(truthy);
            if !self.known(worker_id) || revoked {
                continue;
            }
            let mut existing: BTreeSet<String> = match node.as_ref().and_then(|n| n.get("projects")) {
                Some(list) => support::string_set(list),
                None => match self.allowlists.get(worker_id) {
                    Some(list) => list.iter().cloned().collect(),
                    None => self
                        .worker_map(worker_id)
                        .and_then(|w| w.get("projects").map(support::string_set))
                        .unwrap_or_default(),
                },
            };
            let mut configured: BTreeSet<String> = match self.allowlists.get(worker_id) {
                Some(list) => list.iter().cloned().collect(),
                None => existing.clone(),
            };
            if selected.contains(worker_id) {
                existing.insert(project_id.to_string());
                configured.insert(project_id.to_string());
            } else {
                existing.remove(project_id);
                configured.remove(project_id);
            }
            let mut node = node.unwrap_or_default();
            node.insert("id".to_string(), Value::String(worker_id.clone()));
            node.insert("projects".to_string(), support::string_array(existing));
            self.put_node(node);
            self.allowlists
                .insert(worker_id.clone(), configured.into_iter().collect());
        }
    }

    /// v1's `_grant_history(c, project_id)`: which workers may read which projects' private history. Only the
    /// owner's explicit answer workers qualify, and a history grant never widens a node's execution allowlist.
    pub fn grant_history(&mut self, project_id: Option<&str>) -> Result<(), Rejection> {
        let answer_workers = match self.config.get("session_history").and_then(|v| v.get("answer_workers")) {
            None => Vec::new(),
            Some(Value::Array(items)) if items.len() <= 100 => items.clone(),
            Some(_) => return Err(invalid("History answer workers must be a bounded owner configuration")),
        };
        let mut selected = Vec::new();
        for worker in &answer_workers {
            selected.push(identifier(Some(worker), "history answer worker")?);
        }
        let stored = self.setting_map("history_worker_projects");
        let configured = self.history_scopes.as_object().cloned().unwrap_or_default();
        let mut allowed: BTreeSet<String> = BTreeSet::new();
        for worker in selected {
            let revoked = self
                .node_map(&worker)
                .and_then(|n| n.get("revoked").map(truthy))
                .unwrap_or(false);
            if self.known(&worker) && !revoked {
                allowed.insert(worker);
            }
        }
        let mut scopes = Map::new();
        for worker in allowed {
            let mut projects: BTreeSet<String> = BTreeSet::new();
            for source in [&stored, &configured] {
                let entries = source.get(&worker).cloned().unwrap_or_else(|| Value::Array(Vec::new()));
                let Value::Array(entries) = entries else {
                    return Err(invalid("Invalid private history project scopes"));
                };
                if entries.iter().any(|v| !v.is_string()) {
                    return Err(invalid("Invalid private history project scopes"));
                }
                projects.extend(
                    entries
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|p| self.projects.contains_key(*p))
                        .map(str::to_string),
                );
            }
            if let Some(project_id) = project_id {
                projects.insert(project_id.to_string());
            }
            if !projects.is_empty() {
                scopes.insert(worker, support::string_array(projects));
            }
        }
        let scopes = Value::Object(scopes);
        self.set_setting("history_worker_projects", scopes.clone());
        self.history_scopes = scopes;
        Ok(())
    }

    /// v1's `add_history_binding(c, project_id, machine, path)`: an exact private history mapping, persisted with
    /// the project's definition, without granting execution.
    pub fn add_history_binding(&mut self, project_id: &str, machine: &Value, path: &Value) -> Result<Value, Rejection> {
        identifier(Some(&Value::String(project_id.to_string())), "project")?;
        let binding = directory(machine, path)?;
        let Some(project) = self.projects.get(project_id) else {
            return Err(invalid("History project is not enrolled"));
        };
        let mut stored = self.setting_map(PROJECT_HISTORY_BINDINGS);
        let mut bindings: Vec<Value> = match project.get("history_directories") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        let keys: BTreeSet<(String, String)> = bindings.iter().map(binding_key).collect();
        let mut keys = keys;
        if let Some(Value::Array(previous)) = stored.get(project_id) {
            for item in previous {
                if !keys.contains(&binding_key(item)) {
                    keys.insert(binding_key(item));
                    bindings.push(item.clone());
                }
            }
        }
        let key = binding_key(&binding);
        if !keys.contains(&key) {
            if bindings.len() >= 100 {
                return Err(invalid("History directory limit reached for this project"));
            }
            bindings.push(binding.clone());
        }
        stored.insert(project_id.to_string(), Value::Array(bindings.clone()));
        self.set_setting(PROJECT_HISTORY_BINDINGS, Value::Object(stored));
        // The latest definition, so a history import cannot replace a concurrently edited verification policy.
        for setting in [MANAGED_PROJECTS, PROJECT_CATALOG] {
            let mut definitions = self.setting_map(setting);
            if let Some(Value::Object(definition)) = definitions.get_mut(project_id) {
                definition.insert("history_directories".to_string(), Value::Array(bindings.clone()));
                self.set_setting(setting, Value::Object(definitions));
            }
        }
        if let Some(Value::Object(policy)) = self.projects.get_mut(project_id) {
            policy.insert("history_directories".to_string(), Value::Array(bindings));
        }
        self.grant_history(Some(project_id))?;
        Ok(binding)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Validators.
// ---------------------------------------------------------------------------------------------------------------

/// `projects.normalize_repo`: an `owner/repository` from a name, an SSH remote or a credential-free GitHub URL.
pub fn normalize_repo(value: &Value) -> Result<String, Rejection> {
    let shape = || invalid("Use a GitHub owner/repository or HTTPS repository URL");
    let Some(text) = value.as_str() else {
        return Err(shape());
    };
    if text.chars().count() > 240 || text.chars().any(|c| (c as u32) <= 32) {
        return Err(shape());
    }
    let mut text = text.to_string();
    if text.starts_with("github.com/") {
        text = format!("https://{text}");
    }
    if let Some(rest) = text.strip_prefix("git@github.com:") {
        text = rest.to_string();
    }
    if let Some(rest) = text.strip_prefix("https://") {
        let credential_free = || invalid("Use a credential-free github.com repository URL");
        let (before_fragment, fragment) = match rest.split_once('#') {
            Some((a, b)) => (a, b),
            None => (rest, ""),
        };
        let (before_query, query) = match before_fragment.split_once('?') {
            Some((a, b)) => (a, b),
            None => (before_fragment, ""),
        };
        let (netloc, path) = match before_query.find('/') {
            Some(i) => (&before_query[..i], &before_query[i..]),
            None => (before_query, ""),
        };
        let (userinfo, hostport) = match netloc.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, netloc),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !hostport.ends_with(']') => (h, Some(p)),
            _ => (hostport, None),
        };
        if host.to_lowercase() != "github.com"
            || userinfo.is_some()
            || port.is_some_and(|p| !p.is_empty())
            || !query.is_empty()
            || !fragment.is_empty()
        {
            return Err(credential_free());
        }
        let path = path.strip_prefix('/').unwrap_or(path);
        text = path.strip_suffix('/').unwrap_or(path).to_string();
    }
    let text = text.strip_suffix(".git").unwrap_or(&text).to_string();
    let valid_part = |part: &str| {
        let mut chars = part.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && part.chars().count() <= 100
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    match text.split_once('/') {
        Some((owner, repository))
            if valid_part(owner)
                && valid_part(repository)
                && !repository.contains('/')
                && ![owner, repository].iter().any(|p| matches!(*p, "." | "..")) =>
        {
            Ok(text.clone())
        }
        _ => Err(shape()),
    }
}

/// `projects._text`: a bounded one-line text, stripped.
pub fn bounded_text(value: Option<&Value>, name: &str, limit: usize) -> Result<String, Rejection> {
    match value.and_then(Value::as_str) {
        Some(text)
            if !text.trim().is_empty() && text.chars().count() <= limit && !text.chars().any(|c| (c as u32) < 32) =>
        {
            Ok(text.trim().to_string())
        }
        _ => Err(invalid(format!("Invalid {name}"))),
    }
}

/// `github_api.branch_name`: a branch name git would accept as a destination.
pub fn branch_name(value: &Value) -> Result<String, Rejection> {
    let bad = || invalid("Invalid target branch");
    let Some(name) = value.as_str() else {
        return Err(bad());
    };
    let length = name.chars().count();
    if !(1..=240).contains(&length)
        || name.starts_with(['-', '/', '.'])
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
    {
        return Err(bad());
    }
    if name
        .chars()
        .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c))
        || name.contains("..")
        || name.contains("@{")
        || name.contains("//")
        || name == "@"
    {
        return Err(bad());
    }
    if name
        .split('/')
        .any(|part| part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(bad());
    }
    Ok(name.to_string())
}

/// An unclosed quote or a trailing backslash in a command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShlexError;

/// `shlex.split(line)` in POSIX mode: quotes, backslash escapes, whitespace splitting. `Err` for an unclosed quote or a
/// trailing backslash.
pub fn shlex_split(line: &str) -> Result<Vec<String>, ShlexError> {
    #[derive(PartialEq)]
    enum State {
        Between,
        Word,
        Single,
        Double,
        Escape(Box<State>),
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut state = State::Between;
    for c in line.chars() {
        state = match state {
            State::Between => match c {
                ' ' | '\t' | '\r' | '\n' => State::Between,
                '\\' => State::Escape(Box::new(State::Word)),
                '\'' => {
                    quoted = true;
                    State::Single
                }
                '"' => {
                    quoted = true;
                    State::Double
                }
                other => {
                    token.push(other);
                    State::Word
                }
            },
            State::Word => match c {
                ' ' | '\t' | '\r' | '\n' => {
                    tokens.push(std::mem::take(&mut token));
                    quoted = false;
                    State::Between
                }
                '\'' => {
                    quoted = true;
                    State::Single
                }
                '"' => {
                    quoted = true;
                    State::Double
                }
                '\\' => State::Escape(Box::new(State::Word)),
                other => {
                    token.push(other);
                    State::Word
                }
            },
            State::Single => match c {
                '\'' => State::Word,
                other => {
                    token.push(other);
                    State::Single
                }
            },
            State::Double => match c {
                '"' => State::Word,
                '\\' => State::Escape(Box::new(State::Double)),
                other => {
                    token.push(other);
                    State::Double
                }
            },
            State::Escape(back) => {
                if *back == State::Double && c != '"' && c != '\\' {
                    token.push('\\');
                }
                token.push(c);
                *back
            }
        };
    }
    match state {
        State::Between => {}
        State::Word => tokens.push(token),
        State::Single | State::Double | State::Escape(_) => return Err(ShlexError),
    }
    let _ = quoted;
    Ok(tokens)
}

/// `projects._command`: the owner's verification commands, one per line, as canonical text and argv arrays.
pub fn parse_commands(value: Option<&Value>) -> Result<(String, Vec<Vec<String>>), Rejection> {
    let text = match value {
        None | Some(Value::Null) => return Ok((String::new(), Vec::new())),
        Some(Value::String(s)) if s.is_empty() => return Ok((String::new(), Vec::new())),
        Some(Value::String(s)) if s.chars().count() <= 12000 => s.replace("\r\n", "\n"),
        Some(_) => {
            return Err(invalid("Verification commands must contain at most 12000 characters"));
        }
    };
    if text
        .chars()
        .any(|c| ((c as u32) < 32 && c != '\n') || (127..=159).contains(&(c as u32)))
    {
        return Err(invalid("Verification commands cannot contain control characters"));
    }
    let lines: Vec<&str> = text.split('\n').filter(|line| !line.trim().is_empty()).collect();
    if lines.len() > 30 {
        return Err(invalid("Use at most 30 verification commands, one per line"));
    }
    let mut normalized = Vec::new();
    let mut commands = Vec::new();
    for (index, raw) in lines.iter().enumerate() {
        let number = index + 1;
        if raw.chars().count() > 2000 {
            return Err(invalid(format!(
                "Verification command {number} exceeds 2000 characters"
            )));
        }
        let line = raw.trim();
        let Ok(mut argv) = shlex_split(line) else {
            return Err(invalid(format!(
                "Verification command {number} has invalid quoted arguments"
            )));
        };
        if argv.is_empty()
            || argv.len() > 100
            || argv
                .iter()
                .any(|item| matches!(item.as_str(), ";" | "&&" | "||" | "|" | ">" | ">>" | "<" | "&"))
            || argv[0].contains('=')
            || argv[0].starts_with('-')
        {
            return Err(invalid(
                "Use one executable and its arguments per line; shell pipelines are not supported",
            ));
        }
        // Portable interpreter marker resolved by each worker's trusted runtime.
        if argv[0] == "python" || argv[0] == "python3" {
            argv[0] = "@python".to_string();
        }
        normalized.push(line.to_string());
        commands.push(argv);
    }
    Ok((normalized.join("\n"), commands))
}

/// `projects._project_id`.
pub fn project_id_for(repo: &str) -> String {
    let folded = casefold(repo);
    let mut slug = String::new();
    let mut pending_dash = false;
    for c in folded.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending_dash {
                slug.push('-');
                pending_dash = false;
            }
            slug.push(c);
        } else {
            pending_dash = true;
        }
    }
    // `re.sub(r"[^a-z0-9]+", "-", ...)` keeps one leading and one trailing dash; `.strip("-")` removes them.
    let slug: String = slug.chars().take(70).collect();
    let slug = slug.trim_matches('-');
    format!("repo-{slug}-{}", &sha256_str(&folded)[..8])
}

/// Kordlet's own job worktrees, managed sources and worker state, which are never owner history folders
/// (`private_history.kordlet_workspace`, without its filesystem root test).
pub fn kordlet_workspace(path: &str) -> bool {
    let text = casefold(&path.replace('\\', "/"));
    [
        "/worker-state/",
        "/kordletworktrees/",
        "/.config/kordlet/",
        "/managed-sources/",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

/// `projects._directory`: an exact absolute history directory on a named machine.
pub fn directory(machine: &Value, path: &Value) -> Result<Value, Rejection> {
    let machine = identifier(Some(machine), "history machine")?;
    let absolute = || invalid("History directory must be an absolute POSIX or Windows path");
    let Some(path) = path.as_str() else {
        return Err(absolute());
    };
    let length = path.chars().count();
    let has_scheme = {
        let mut chars = path.chars();
        let letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
        let rest: String = chars.collect();
        let name_len = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            .count();
        letter && rest.chars().skip(name_len).collect::<String>().starts_with("://")
    };
    if !(1..=4096).contains(&length)
        || path.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
        || has_scheme
        || ["\\\\?\\", "\\\\.\\", "//?/", "//./"]
            .iter()
            .any(|p| path.starts_with(p))
    {
        return Err(absolute());
    }
    let win = support::WinPath::parse(path);
    let windows = win.is_absolute();
    let relative = || invalid("History directory cannot contain relative path components");
    let split_windows = path.split(['\\', '/']);
    if windows {
        if split_windows.clone().any(|part| part == "." || part == "..") {
            return Err(relative());
        }
    } else if path.split('/').any(|part| part == "." || part == "..") {
        return Err(relative());
    }
    let normalized = if windows {
        if win.drive.starts_with("\\\\") && win.drive.chars().any(|c| "<>:\"|?*@".contains(c)) {
            return Err(invalid(
                "History network paths must not contain credentials or device syntax",
            ));
        }
        if win
            .parts
            .iter()
            .any(|part| part.chars().any(|c| "<>:\"|?*".contains(c)))
        {
            return Err(invalid("Invalid Windows history directory"));
        }
        win.render()
    } else if path.starts_with('/') {
        support::posix_pure(path)
    } else {
        return Err(invalid("History directory must be absolute on its source machine"));
    };
    if normalized == "/" || (windows && support::WinPath::parse(&normalized).parts_len() < 2) {
        return Err(invalid("Select a project directory, not a filesystem root"));
    }
    Ok(json!({"machine": machine, "path": normalized, "subtree": false}))
}

/// `projects._binding_key`: the machine and the path, Windows paths compared case-insensitively.
pub fn binding_key(binding: &Value) -> (String, String) {
    let machine = binding
        .get("machine")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let path = binding.get("path").and_then(Value::as_str).unwrap_or_default();
    let win = support::WinPath::parse(path);
    let path = if win.is_absolute() {
        casefold(&win.render())
    } else {
        path.to_string()
    };
    (machine, path)
}

/// `config.commands`: at most 30 non-empty argv arrays of at most 100 non-empty arguments of 8,192 characters.
pub fn validate_commands(value: &Value) -> Result<(), Rejection> {
    let Value::Array(commands) = value else {
        return Err(invalid("Commands must be an array of argument arrays"));
    };
    if commands.len() > 30 {
        return Err(invalid("Commands must be an array of argument arrays"));
    }
    for command in commands {
        let ok = match command {
            Value::Array(args) => {
                !args.is_empty()
                    && args.len() <= 100
                    && args.iter().all(|arg| {
                        arg.as_str()
                            .is_some_and(|a| !a.is_empty() && !a.contains('\0') && a.chars().count() <= 8192)
                    })
            }
            _ => false,
        };
        if !ok {
            return Err(invalid("Each command must be a nonempty argv array"));
        }
    }
    Ok(())
}

/// The project checks `config.load(path, "controller")` makes of each configured policy, without reading secret
/// files: the human-authorized scope, the completion action, the stage workers, the command arrays, the automatic
/// deployment requirements and the harness set. Errors carry v1's texts.
pub fn validate_project_policy(project_id: &str, policy: &Value) -> Result<(), Rejection> {
    identifier(Some(&Value::String(project_id.to_string())), "project")?;
    let Some(map) = policy.as_object() else {
        return Err(invalid("Project requires the human-authorized scope"));
    };
    let authorized = map
        .get("authorization")
        .map_or(Some(""), |v| v.as_str())
        .is_some_and(|a| !a.trim().is_empty());
    if !authorized {
        return Err(invalid("Project requires the human-authorized scope"));
    }
    let action = map.get("completion_action").map_or(Some("merge"), |v| v.as_str());
    if !matches!(action, Some("verify" | "merge" | "deploy")) {
        return Err(invalid("Unknown project completion action"));
    }
    let stages = ["plan", "implement", "test", "review", "merge", "deploy", "answer"];
    let stage_error = || invalid("Invalid stage worker policy");
    match map.get("stage_workers") {
        None => {}
        Some(Value::Object(workers)) => {
            if !workers.keys().all(|k| stages.contains(&k.as_str())) {
                return Err(stage_error());
            }
            for worker in workers.values() {
                identifier(Some(worker), "stage worker")?;
            }
        }
        Some(_) => return Err(stage_error()),
    }
    for key in ["test_commands", "deploy_commands", "merge_commands"] {
        validate_commands(map.get(key).unwrap_or(&Value::Array(Vec::new())))?;
    }
    if map.get("auto_deploy").is_some_and(truthy)
        && (!map.get("test_commands").is_some_and(truthy)
            || !map.get("deploy_commands").is_some_and(truthy)
            || !map.get("health_url").is_some_and(truthy))
    {
        return Err(invalid(
            "Auto deployment requires tests, deploy commands and health_url",
        ));
    }
    let harnesses_ok = match map.get("allowed_harnesses") {
        None => true,
        Some(Value::Array(items)) => items.iter().all(|h| h.as_str().is_some_and(|h| HARNESSES.contains(&h))),
        Some(_) => false,
    };
    if !harnesses_ok {
        return Err(invalid("Unsupported harness"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// The forge read behind `preview` and `create`.
// ---------------------------------------------------------------------------------------------------------------

/// Why a forge read failed, as the text v1 shows the owner (`projects._Unavailable`). Never carries output of the
/// reader: the controller's forge service maps every failure to one of the four constants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

impl Unavailable {
    /// No GitHub command is configured on the controller.
    pub const NO_CLI: &'static str =
        "GitHub CLI is unavailable on the controller; configure its existing repository read login";
    /// The command failed.
    pub const READ_FAILED: &'static str =
        "GitHub repository read failed; check its name and the controller's existing gh login and access";
    /// The answer was over the 2 MiB limit.
    pub const TOO_LARGE: &'static str = "GitHub metadata exceeded the response limit";
    /// The answer could not be run or parsed.
    pub const UNREADABLE: &'static str =
        "GitHub metadata is unavailable; check the controller's existing repository read access";
}

/// A reader of the GitHub REST API: the path after `https://api.github.com/` (`repos/owner/name`) to its JSON.
pub type ForgeRead<'r> = dyn FnMut(&str) -> Result<Value, Unavailable> + 'r;

fn unavailable_preview(repo: &str, reason: &str) -> Value {
    let name = repo.split('/').nth(1).unwrap_or_default();
    json!({"github_repo": repo, "name": name, "default_branch": null, "branches": [], "available": false,
        "reason": reason})
}

/// Percent-encoding of `urllib.parse.quote(text, safe="")`.
fn quote(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `base64.b64decode(text, validate=False)`: characters outside the alphabet are skipped; bad padding is an error.
fn b64decode(text: &str) -> Option<Vec<u8>> {
    let mut sextets = Vec::new();
    let mut padding = 0;
    for c in text.chars() {
        let value = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32 + 26,
            '0'..='9' => c as u32 - '0' as u32 + 52,
            '+' => 62,
            '/' => 63,
            '=' => {
                padding += 1;
                continue;
            }
            _ => continue,
        };
        if padding > 0 {
            return None;
        }
        sextets.push(value);
    }
    if (sextets.len() + padding) % 4 != 0 || padding > 2 || sextets.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::new();
    for chunk in sextets.chunks(4) {
        let mut acc = 0u32;
        for (i, s) in chunk.iter().enumerate() {
            acc |= s << (18 - 6 * i as u32);
        }
        let bytes = acc.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// `projects._suggest`: a verification command from bounded manifest data, never executing repository content.
fn suggest(read: &mut ForgeRead<'_>, repo: &str, default: &str) -> Option<String> {
    let suffix = format!("?ref={}", quote(default));
    let listing = read(&format!("repos/{repo}/contents/{suffix}")).ok()?;
    let Value::Array(items) = listing else {
        return None;
    };
    let names: BTreeMap<&str, &str> = items
        .iter()
        .take(1000)
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?;
            let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
            Some((name, kind))
        })
        .collect();
    if names.get("package.json") == Some(&"file") {
        let item = read(&format!("repos/{repo}/contents/package.json{suffix}")).ok()?;
        if item.get("encoding").and_then(Value::as_str) == Some("base64")
            && let Some(content) = item.get("content").and_then(Value::as_str)
            && content.chars().count() <= 200_000
        {
            let bytes = b64decode(content)?;
            let package: Value = serde_json::from_slice(&bytes).ok()?;
            if let Some(script) = package.get("scripts").and_then(|s| s.get("test")).filter(|s| truthy(s))
                && let Some(script) = script.as_str()
                && !script.to_lowercase().contains("no test specified")
            {
                return Some("npm test".to_string());
            }
        }
    }
    if names.get("Cargo.toml") == Some(&"file") {
        return Some("cargo test".to_string());
    }
    // pytest projects need their declared runner: never assume unittest.
    None
}

/// `projects.preview(c, body)` against a reader: the repository's real name, default branch and branches, and a
/// suggested verification command, or why none can be had. Reads only; never executes repository content.
pub fn preview_with(body: &Map<String, Value>, read: &mut ForgeRead<'_>) -> Result<Value, Rejection> {
    if body.len() != 1 || !body.contains_key("github_repo") {
        return Err(invalid("Preview accepts only github_repo"));
    }
    let repo = normalize_repo(&body["github_repo"])?;
    let mut result = unavailable_preview(&repo, "");
    let fail = |result: &mut Value, reason: &str| {
        if let Value::Object(map) = result {
            map.insert("reason".to_string(), Value::String(reason.to_string()));
        }
    };
    let attempt = (|| -> Result<Value, Result<Unavailable, ()>> {
        let metadata = read(&format!("repos/{repo}")).map_err(Ok)?;
        let identity_changed =
            Unavailable("GitHub repository identity changed; use its current owner/repository".into());
        let Some(full_name) = metadata.get("full_name").filter(|_| metadata.is_object()) else {
            return Err(Ok(identity_changed));
        };
        let Ok(current) = normalize_repo(full_name) else {
            return Err(Err(()));
        };
        if casefold(&current) != casefold(&repo) {
            return Err(Ok(identity_changed));
        }
        let default = branch_name(metadata.get("default_branch").unwrap_or(&Value::Null)).map_err(|_| Err(()))?;
        let mut branches: Vec<Value> = Vec::new();
        let mut truncated = false;
        for page in 1..=5 {
            let rows = read(&format!("repos/{current}/branches?per_page=100&page={page}")).map_err(Ok)?;
            let Value::Array(rows) = rows else {
                return Err(Ok(Unavailable("GitHub returned invalid branch metadata".into())));
            };
            for row in &rows {
                let protected = row.get("protected").filter(|p| p.is_boolean());
                if !row.is_object() || protected.is_none() {
                    return Err(Ok(Unavailable("GitHub returned invalid branch metadata".into())));
                }
                let name = branch_name(row.get("name").unwrap_or(&Value::Null)).map_err(|_| Err(()))?;
                branches.push(json!({"name": name, "protected": protected}));
            }
            if rows.len() < 100 {
                break;
            }
            truncated = page == 5;
        }
        if !branches.iter().any(|b| b["name"] == Value::String(default.clone())) {
            return Err(Ok(Unavailable(
                "Repository default branch is absent or empty; create its first commit before connecting".into(),
            )));
        }
        let fallback = Value::String(current.split('/').nth(1).unwrap_or_default().to_string());
        let name = bounded_text(Some(metadata.get("name").unwrap_or(&fallback)), "repository name", 120)
            .map_err(|_| Err(()))?;
        branches.truncate(500);
        let mut out = json!({"github_repo": current, "name": name, "default_branch": default, "branches": branches,
            "available": true, "source": "github_cli", "truncated": truncated});
        if let Some(suggestion) = suggest(read, &current, &default)
            && let Value::Object(map) = &mut out
        {
            map.insert("suggested_test_command".to_string(), Value::String(suggestion));
        }
        Ok(out)
    })();
    match attempt {
        Ok(value) => return Ok(value),
        Err(Ok(Unavailable(reason))) => fail(&mut result, &reason),
        Err(Err(())) => fail(&mut result, "GitHub returned invalid repository metadata"),
    }
    Ok(result)
}

/// The body for `create` or `preview` with the shell's GitHub read in the reserved slot. Any value a client put
/// there is replaced.
pub fn with_github_preview(mut body: Map<String, Value>, preview: Value) -> Map<String, Value> {
    body.insert(GITHUB_PREVIEW_KEY.to_string(), preview);
    body
}

/// Splits the reserved slot off a body.
fn take_preview(body: &Map<String, Value>) -> (Map<String, Value>, Option<Value>) {
    let mut rest = body.clone();
    let preview = rest.remove(GITHUB_PREVIEW_KEY);
    (rest, preview)
}

/// What the preview of a request says when the shell supplied nothing: v1's answer with no GitHub command.
fn supplied_preview(repo: &str, supplied: Option<Value>) -> Result<Value, Rejection> {
    match supplied {
        None => Ok(unavailable_preview(repo, Unavailable::NO_CLI)),
        Some(value) if value.get("available").is_some_and(Value::is_boolean) => Ok(value),
        Some(_) => Err(invalid("GitHub preview is malformed")),
    }
}

/// The GitHub read `create` records, after the checks v1's `preview` makes on its own read.
struct Checked {
    /// The repository as GitHub names it now.
    repo: String,
    /// The repository's own name, or the fallback of v1's preview when the read carries none.
    name: String,
    default_branch: String,
    /// `{name, protected}` rows only, at most 500, as v1's preview lists them.
    listed: Vec<Value>,
}

/// What v1's `preview` guarantees about the document `create` records, checked again here: v1 computes it inside
/// `create` from the requested repository, while this port is handed it by the shell, so the domain does not rely on
/// the shell having asked for the right repository or having read well. The refusal texts are v1's: the identity
/// refusal of `preview` (a different repository than the one requested), the invalid-metadata texts for a branch name
/// git would not accept or a row without a boolean `protected`, and the absent default branch.
fn checked_preview(requested: &str, metadata: &Value) -> Result<Checked, Rejection> {
    let unreadable = || invalid("GitHub returned invalid repository metadata");
    let branch_rows = || invalid("GitHub returned invalid branch metadata");
    let repo = normalize_repo(metadata.get("github_repo").unwrap_or(&Value::Null)).map_err(|_| unreadable())?;
    if casefold(&repo) != casefold(requested) {
        return Err(invalid(
            "GitHub repository identity changed; use its current owner/repository",
        ));
    }
    let default_branch =
        branch_name(metadata.get("default_branch").unwrap_or(&Value::Null)).map_err(|_| unreadable())?;
    let Some(rows) = metadata.get("branches").and_then(Value::as_array) else {
        return Err(branch_rows());
    };
    let mut listed = Vec::with_capacity(rows.len().min(500));
    for row in rows {
        let protected = row.get("protected").filter(|p| p.is_boolean());
        if !row.is_object() || protected.is_none() {
            return Err(branch_rows());
        }
        let name = branch_name(row.get("name").unwrap_or(&Value::Null)).map_err(|_| unreadable())?;
        listed.push(json!({"name": name, "protected": protected}));
    }
    if !listed
        .iter()
        .any(|b| b["name"] == Value::String(default_branch.clone()))
    {
        return Err(invalid(
            "Repository default branch is absent or empty; create its first commit before connecting",
        ));
    }
    listed.truncate(500);
    let fallback = Value::String(repo.split('/').nth(1).unwrap_or_default().to_string());
    let name = bounded_text(Some(metadata.get("name").unwrap_or(&fallback)), "repository name", 120)
        .map_err(|_| unreadable())?;
    Ok(Checked {
        repo,
        name,
        default_branch,
        listed,
    })
}

// ---------------------------------------------------------------------------------------------------------------
// The public shapes.
// ---------------------------------------------------------------------------------------------------------------

/// `projects._public`: what the owner sees of one project, including readiness from the enrolled workers.
pub fn public(view: &dyn View, config: &Config, now: TsUs, project_id: &str, project: &Value) -> Value {
    let managed = project.get("managed") == Some(&Value::Bool(true));
    let catalog = project.get("catalog") == Some(&Value::Bool(true));
    let selected: Vec<String> = if managed { selected_workers(project) } else { Vec::new() };
    // A worker is ready only with an agent this project allows (v1's two when the owner chose none).
    let allowed: Vec<String> = project
        .get("allowed_harnesses")
        .map(support::strings)
        .unwrap_or_else(|| DEFAULT_ALLOWED.iter().map(|h| h.to_string()).collect());
    let mut details: Vec<Value> = Vec::new();
    for worker_id in &selected {
        let worker = view.worker(worker_id).map(|w| w.to_v1()).unwrap_or(Value::Null);
        let node = view.node(worker_id).map(|n| n.to_v1()).unwrap_or(Value::Null);
        let enabled = node.get("enabled").is_none_or(truthy) && !node.get("revoked").is_some_and(truthy);
        let online = enabled && is_fresh(view, config, now, worker_id);
        let report = view
            .setting(&format!("project_enrollment:{worker_id}"))
            .and_then(|all| all.get(project_id).cloned())
            .unwrap_or_else(|| json!({}));
        let advertised = worker
            .get("projects")
            .is_some_and(|p| support::strings(p).iter().any(|x| x == project_id));
        let has_harness = worker
            .get("harnesses")
            .is_some_and(|h| support::strings(h).iter().any(|x| allowed.contains(x)));
        let ready = online && advertised && has_harness;
        let hub_unavailable = worker
            .get("capabilities")
            .is_some_and(|c| support::strings(c).iter().any(|x| x == "hub-unavailable"));
        let report = if !ready && report.get("status").and_then(Value::as_str) == Some("ready") && hub_unavailable {
            json!({"status": "error", "reason": "hub_unavailable"})
        } else {
            report
        };
        let status = if ready {
            json!("ready")
        } else {
            report.get("status").cloned().unwrap_or_else(|| json!("connecting"))
        };
        // Connected, but none of the agents the project allows runs there: say that rather than "connecting".
        let reason = if online && advertised && !has_harness {
            json!("no_allowed_agent")
        } else {
            report.get("reason").cloned().unwrap_or_else(|| json!(""))
        };
        details.push(
            json!({"id": worker_id, "online": online, "enabled": enabled, "ready": ready, "status": status,
            "reason": reason}),
        );
    }
    let detail_status = |item: &Value| {
        item.get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let any_ready = details.iter().any(|d| d["ready"] == Value::Bool(true));
    let any_enabled = details.iter().any(|d| d["enabled"] == Value::Bool(true));
    let (status, message) = if catalog {
        (
            "needs_source",
            "History ready; connect repository and checks to start new work".to_string(),
        )
    } else if !managed {
        let mut message = "Operator-managed project".to_string();
        if !project.get("github_repo").is_some_and(truthy) {
            message = "Operator-managed fixture/history; connect a GitHub repository with Add project to discover real branches".to_string();
        }
        ("ready", message)
    } else if selected.is_empty() {
        (
            "needs_workers",
            "Select at least one enrolled worker in Edit project".to_string(),
        )
    } else if !project.get("test_commands").is_some_and(truthy) {
        (
            "needs_checks",
            "Add the repository's verification command in Edit project before starting implementation".to_string(),
        )
    } else if any_ready {
        (
            "ready",
            "Repository and verification command are available on an enrolled worker".to_string(),
        )
    } else if !any_enabled {
        (
            "needs_workers",
            "Selected workers are disabled or revoked; select an enabled worker".to_string(),
        )
    } else {
        let mut message =
            "Waiting for a selected worker to connect the repository using its existing GitHub access".to_string();
        if details.iter().any(|d| d["reason"] == "hub_unavailable") {
            message = "Selected workers are waiting for their required Agent Hub connection".to_string();
        } else if details.iter().any(|d| d["reason"] == "no_allowed_agent") {
            let names: Vec<&str> = allowed.iter().map(|h| agent_label(h)).collect();
            message = format!(
                "No selected worker runs an agent this project allows ({}); start one there or allow another agent in Edit project",
                names.join(", ")
            );
        } else if details.iter().any(|d| detail_status(d) == "error") {
            message =
                "A worker could not connect the repository; check its existing GitHub access or select another worker"
                    .to_string();
        }
        ("connecting", message)
    };
    let mode = project
        .get("publication")
        .and_then(|p| p.get("mode"))
        .cloned()
        .unwrap_or_else(|| {
            json!(if project.get("auto_merge").is_some_and(truthy) {
                "auto_merge"
            } else if project.get("merge_enabled").is_some_and(truthy) {
                "manual_merge"
            } else {
                "verify"
            })
        });
    let mut publication = Map::new();
    publication.insert("mode".to_string(), mode.clone());
    publication.insert("status".to_string(), json!("ready"));
    if project.get("direct_push") == Some(&Value::Bool(true)) {
        publication.insert("direct_push".to_string(), json!(true));
    }
    // IDEAS-01: the idea settings with their defaults.
    publication.insert("branch_prefix".to_string(), json!(crate::ideas::prefix(project)));
    publication.insert("pr_auto_merge".to_string(), json!(crate::ideas::pr_auto_merge(project)));
    publication.insert("auto_fix".to_string(), json!(crate::ideas::ci_autofix(project)));
    publication.insert(
        "subagents".to_string(),
        json!(crate::ideas::subagents(project).unwrap_or(true)),
    );
    if matches!(mode.as_str(), Some("manual_merge" | "auto_merge" | "idea_branch")) {
        // PUBLISHER-ANY-01: a project publishes from the one machine the owner named (`merge_worker`), or, when none
        // is named, from any selected machine that can publish it now.
        let pinned = project
            .get("merge_worker")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty());
        // The machine whose private publication scope granted the merge branches, so the owner can tell where the
        // project's default merge branch comes from.
        if let Some(publisher) = pinned {
            publication.insert("worker_id".to_string(), json!(publisher));
        }
        publication.insert(
            "publisher".to_string(),
            json!(if pinned.is_some() { "pinned" } else { "any" }),
        );
        let branches = project.get("merge_branches").map(support::strings).unwrap_or_default();
        let enrolled = project
            .get("source_sync")
            .and_then(|s| s.get("branches"))
            .map(support::strings)
            .unwrap_or_default();
        let candidates: Vec<String> = match pinned {
            Some(publisher) => vec![publisher.to_string()],
            None => selected.clone(),
        };
        let available: Vec<String> = candidates
            .iter()
            .filter(|w| publisher_check(view, config, now, project_id, project, &selected, w, &branches).is_ok())
            .cloned()
            .collect();
        publication.insert("available_workers".to_string(), json!(available));
        let waiting = available.is_empty() || branches.is_empty() || !branches.iter().all(|b| enrolled.contains(b));
        if waiting {
            publication.insert("status".to_string(), json!("needs_worker"));
            let reason = if pinned.is_some() {
                "Waiting for a fresh selected publisher authorized for this repository, destination branches and protection policy".to_string()
            } else {
                any_publisher_reason(view, config, now, project_id, project, &selected, &branches)
            };
            publication.insert("reason".to_string(), json!(reason));
        }
    }
    let kind = if catalog {
        "catalog"
    } else if managed {
        "managed"
    } else if !project.get("github_repo").is_some_and(truthy) {
        "fixture"
    } else {
        "operator"
    };
    let mut out = Map::new();
    let field = |key: &str, default: Value| project.get(key).cloned().unwrap_or(default);
    out.insert("id".to_string(), json!(project_id));
    out.insert("name".to_string(), field("name", json!(project_id)));
    out.insert("managed".to_string(), json!(managed));
    out.insert("catalog".to_string(), json!(catalog));
    out.insert(
        "history_only".to_string(),
        json!(project.get("history_only") == Some(&Value::Bool(true))),
    );
    out.insert("kind".to_string(), json!(kind));
    out.insert("github_repo".to_string(), field("github_repo", Value::Null));
    out.insert("default_branch".to_string(), field("default_branch", Value::Null));
    // Where a card with an empty target branch merges (not v1's): read-only here, it follows the branches the
    // publishing worker was granted (`apply_publication`), which can differ from the repository's default branch.
    out.insert(
        "default_target_branch".to_string(),
        project
            .as_object()
            .and_then(crate::board::card::default_target_branch)
            .unwrap_or(Value::Null),
    );
    out.insert("merge_branches".to_string(), field("merge_branches", json!([])));
    // NEW-TARGET-BRANCH-01: the merge branches the owner named before they existed, and whether each exists yet.
    out.insert(
        NEW_BRANCHES_KEY.to_string(),
        public_new_branches(view, project_id, project),
    );
    out.insert("planner_harness".to_string(), field("planner_harness", json!("codex")));
    out.insert(
        "allowed_harnesses".to_string(),
        field("allowed_harnesses", json!(["codex", "claude"])),
    );
    out.insert(
        "completion_action".to_string(),
        field(
            "completion_action",
            json!(if project.get("auto_deploy").is_some_and(truthy) {
                "deploy"
            } else {
                "merge"
            }),
        ),
    );
    out.insert(
        "auto_deploy".to_string(),
        json!(project.get("auto_deploy").is_some_and(truthy)),
    );
    out.insert(
        "selected_workers".to_string(),
        support::string_array(selected.iter().cloned()),
    );
    out.insert("publication".to_string(), Value::Object(publication));
    out.insert(
        "auto_install_dependencies".to_string(),
        json!(project.get("auto_install_dependencies").map_or(managed, truthy)),
    );
    if managed {
        out.insert(
            "evidence_globs".to_string(),
            field("evidence_globs", json!(["*.png", "*.json"])),
        );
    }
    out.insert("test_command".to_string(), field("test_command", json!("")));
    // The time limits a new step gets, in seconds (`pipeline::step_timeout_s`): `null` where a stored value is not one.
    let limit = |stage: &str| {
        crate::pipeline::step_timeout_s(stage, project.get("timeout_s"), project.get("implement_timeout_s"))
            .map_or(Value::Null, |s| json!(s))
    };
    out.insert(
        "step_limits".to_string(),
        json!({"timeout_s": limit("plan"), "implement_timeout_s": limit("implement")}),
    );
    out.insert(
        AGENT_KORDLET_ACCESS_KEY.to_string(),
        json!(agent_kordlet_access(project)),
    );
    out.insert(
        "readiness".to_string(),
        json!({"status": status, "message": message, "workers": details}),
    );
    Value::Object(out)
}

/// Why a machine cannot publish a project now, the first thing missing in the order an owner can fix it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublisherGap {
    /// The machine is not selected for the project, or is disabled or revoked.
    NotSelected,
    /// The machine has no private publication scope for the repository, merge policy and every merge branch.
    NoScope,
    /// The machine is authorized but offline, or does not serve the project yet.
    Unavailable,
}

/// PUBLISHER-ANY-01: whether `worker_id` can publish `project` now: selected and allowed for it, fresh, advertising
/// it, and privately authorized (its publication scope) for the repository, the merge policy and every branch of
/// `branches`. The same checks the readiness of a pinned publisher made before.
#[allow(clippy::too_many_arguments)]
fn publisher_check(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    project_id: &str,
    project: &Value,
    selected: &[String],
    worker_id: &str,
    branches: &[String],
) -> Result<(), PublisherGap> {
    if !selected.iter().any(|w| w == worker_id) || !node_allows(view, config, worker_id, Some(project_id)) {
        return Err(PublisherGap::NotSelected);
    }
    let worker = view.worker(worker_id).map(|w| w.to_v1()).unwrap_or(Value::Null);
    let worker_map = worker.as_object().cloned().unwrap_or_default();
    let scope = crate::nodes::publication_scope(
        &worker_map,
        project.get("github_repo").and_then(Value::as_str),
        project.get("merge_policy").and_then(Value::as_str),
    );
    let scope_branches = scope
        .as_ref()
        .and_then(|s| s.get("branches"))
        .map(support::strings)
        .unwrap_or_default();
    if scope.is_none() || !branches.iter().all(|b| scope_branches.contains(b)) {
        return Err(PublisherGap::NoScope);
    }
    let advertised = worker
        .get("projects")
        .is_some_and(|p| support::strings(p).iter().any(|x| x == project_id));
    if !is_fresh(view, config, now, worker_id) || !advertised {
        return Err(PublisherGap::Unavailable);
    }
    Ok(())
}

/// What a project that publishes from any available machine waits for when none can publish now.
fn any_publisher_reason(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    project_id: &str,
    project: &Value,
    selected: &[String],
    branches: &[String],
) -> String {
    if branches.is_empty() {
        return "Choose at least one merge branch in the project's publication settings".to_string();
    }
    let gaps: Vec<(String, PublisherGap)> = selected
        .iter()
        .filter_map(|w| {
            publisher_check(view, config, now, project_id, project, selected, w, branches)
                .err()
                .map(|gap| (w.clone(), gap))
        })
        .collect();
    let authorized: Vec<&str> = gaps
        .iter()
        .filter(|(_, gap)| *gap == PublisherGap::Unavailable)
        .map(|(w, _)| w.as_str())
        .collect();
    if !authorized.is_empty() {
        return format!(
            "Waiting for a machine that may publish this project to come online and serve it ({})",
            authorized.join(", ")
        );
    }
    if gaps.iter().all(|(_, gap)| *gap == PublisherGap::NotSelected) {
        return "Waiting for a selected, enabled machine authorized to publish this repository".to_string();
    }
    format!(
        "No selected machine is privately authorized to publish this repository into {} with this protection policy",
        branches.join(", ")
    )
}

/// `projects.list_projects(c, archived)`: every project, or every archived one, as the owner sees it.
pub fn list(view: &dyn View, config: &Config, now: TsUs, archived: bool) -> Value {
    let hidden = archived_projects(view);
    let mut projects = Vec::new();
    // v1 lists the projects of the configuration file first and the ones the owner added after them. Both groups
    // are in id order here, as a JSON object keeps no order of its own.
    let mut ordered: Vec<(String, Value)> = config::effective_projects(view, config).into_iter().collect();
    ordered.sort_by_key(|(id, _)| !config.projects.contains_key(id));
    for (id, project) in ordered {
        if hidden.contains_key(&id) != archived {
            continue;
        }
        let mut shown = public(view, config, now, &id, &project);
        if let (Some(entry), Value::Object(map)) = (hidden.get(&id), &mut shown) {
            map.insert(
                "archived_at".to_string(),
                entry.get("archived_at").cloned().unwrap_or(Value::Null),
            );
        }
        projects.push(shown);
    }
    json!({"projects": projects})
}

/// `projects.manifests(c, worker_id)`: the managed projects a worker is selected for and enrolled in, with the fields
/// a worker may see, and a digest of them. A 403 for a worker that is not enrolled.
pub fn manifests(view: &dyn View, config: &Config, worker_id: &str) -> Result<Value, Rejection> {
    identifier(Some(&Value::String(worker_id.to_string())), "worker id")?;
    let node = view.node(worker_id).map(|n| n.to_v1()).unwrap_or(Value::Null);
    if !is_known_worker(view, config, worker_id) || node.get("revoked").is_some_and(truthy) {
        return Err(Rejection::Forbidden("Worker is not enrolled".to_string()));
    }
    let fields = [
        "name",
        "managed",
        "github_repo",
        "default_branch",
        "authorization",
        "completion_action",
        "merge_policy",
        "merge_enabled",
        "auto_deploy",
        "auto_merge",
        "allowed_harnesses",
        "planner_harness",
        "review_harness",
        "test_commands",
        "github_metadata",
        "source_sync",
        "auto_install_dependencies",
        "evidence_globs",
        "merge_commands",
        "merge_branches",
        "merge_worker",
        "default_target_branch",
        "direct_push",
    ];
    let hidden = archived_projects(view);
    let node_projects = node.get("projects").map(support::strings).unwrap_or_default();
    let mut output = Vec::new();
    if let Some(Value::Object(definitions)) = view.setting(MANAGED_PROJECTS) {
        for (project_id, project) in &definitions {
            if selected_workers(project).iter().any(|w| w == worker_id)
                && node_projects.contains(project_id)
                && !hidden.contains_key(project_id)
            {
                let mut entry = Map::new();
                entry.insert("id".to_string(), json!(project_id));
                if let Value::Object(map) = project {
                    for key in fields {
                        if let Some(value) = map.get(key) {
                            entry.insert(key.to_string(), value.clone());
                        }
                    }
                }
                output.push(Value::Object(entry));
            }
        }
    }
    let version = sha256_str(&py_dumps(&Value::Array(output.clone())));
    Ok(json!({"projects": output, "version": version}))
}

// ---------------------------------------------------------------------------------------------------------------
// The deciders.
// ---------------------------------------------------------------------------------------------------------------

fn finish(draft: Draft<'_>, value: Value) -> Decision {
    Decision {
        events: draft.into_events(),
        reply: Reply::V1(value),
        ..Decision::empty()
    }
}

/// `projects._receipt`: the earlier outcome of an idempotency key, or a 409 when the key was used for other settings.
fn receipt(draft: &Draft<'_>, key: &str, digest: &str) -> Result<Option<Value>, Rejection> {
    match draft.setting(&format!("project_request:{}", sha256_str(key))) {
        Some(saved) if truthy(&saved) => {
            if saved.get("digest").and_then(Value::as_str) == Some(digest) {
                Ok(Some(saved))
            } else {
                Err(Rejection::Conflict(
                    "This idempotency key was already used for different project settings".to_string(),
                ))
            }
        }
        _ => Ok(None),
    }
}

/// `projects._selection`: the workers a project is enrolled on. No selection means every fresh, enabled worker.
fn selection(draft: &Draft<'_>, value: Option<&Value>) -> Result<Vec<String>, Rejection> {
    let view = draft.view();
    let value = value.filter(|v| !v.is_null());
    let Some(value) = value else {
        let mut ids: Vec<String> = view
            .workers()
            .iter()
            .map(|w| w.id().to_string())
            .filter(|id| {
                let node = view.node(id).map(|n| n.to_v1()).unwrap_or(Value::Null);
                !node.get("revoked").is_some_and(truthy)
                    && node.get("enabled").is_none_or(truthy)
                    && is_fresh(view, draft.config, draft.now, id)
            })
            .collect();
        ids.sort();
        return Ok(ids);
    };
    let select = || invalid("Select enrolled worker IDs");
    let Value::Array(items) = value else {
        return Err(select());
    };
    let unique: BTreeSet<&str> = items.iter().filter_map(Value::as_str).collect();
    if items.len() > 64 || items.iter().any(|v| !v.is_string()) || unique.len() != items.len() {
        return Err(select());
    }
    let mut selected = Vec::new();
    for item in items {
        let worker_id = identifier(Some(item), "worker id")?;
        let revoked = view
            .node(&worker_id)
            .is_some_and(|n| n.revoked.get().copied().unwrap_or(false));
        if !draft.known(&worker_id) || revoked {
            return Err(invalid("Worker is unknown or revoked; select an enrolled node"));
        }
        selected.push(worker_id);
    }
    selected.sort();
    Ok(selected)
}

/// IDEAS-01: the idea settings of `publication`, which keep the publish mode as it is when sent without one.
const IDEA_SETTINGS: [&str; 4] = ["branch_prefix", "pr_auto_merge", "auto_fix", "subagents"];

/// Whether a `publication` body changes only idea settings (and so keeps the mode, the branches and the publisher).
fn settings_only(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|p| !p.is_empty() && p.keys().all(|k| IDEA_SETTINGS.contains(&k.as_str())))
}

/// IDEAS-01: the idea settings a `publication` body sets, on top of those the project already has: `branch_prefix`
/// (checked by `ideas::check_prefix`), `pr_auto_merge` and `subagents` stay in `publication`; `auto_fix` is the
/// project's `ci_autofix`. Only what the owner sent is stored; a reader applies the defaults (`crate::ideas`).
fn idea_settings(
    project: &Map<String, Value>,
    policy: &Map<String, Value>,
) -> Result<(Map<String, Value>, Option<bool>), Rejection> {
    let mut kept: Map<String, Value> = project
        .get("publication")
        .and_then(Value::as_object)
        .map(|p| {
            p.iter()
                .filter(|(k, _)| matches!(k.as_str(), "branch_prefix" | "pr_auto_merge" | "subagents"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    if let Some(prefix) = policy.get("branch_prefix") {
        let prefix = prefix
            .as_str()
            .ok_or_else(|| invalid("A branch prefix is 1–32 lowercase letters, digits and ._-/ ending with /"))?;
        kept.insert(
            "branch_prefix".to_string(),
            json!(crate::ideas::check_prefix(prefix).map_err(invalid)?),
        );
    }
    for (key, message) in [
        ("pr_auto_merge", "Pull request auto-merge must be boolean"),
        ("subagents", "Subagents must be boolean"),
    ] {
        match policy.get(key) {
            None => {}
            Some(Value::Bool(flag)) => {
                kept.insert(key.to_string(), json!(flag));
            }
            Some(_) => return Err(invalid(message)),
        }
    }
    let auto_fix = match policy.get("auto_fix") {
        None => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => return Err(invalid("Auto-fix must be boolean")),
    };
    Ok((kept, auto_fix))
}

/// Writes the idea settings into the project: `publication` keeps `kept`, `auto_fix` becomes `ci_autofix`, and an
/// idea-branch project auto-merges a card published on its own exactly when its ideas' pull requests do.
fn put_idea_settings(project: &mut Map<String, Value>, kept: Map<String, Value>, auto_fix: Option<bool>) {
    let mut publication = project
        .get("publication")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mode = crate::ideas::project_mode(&Value::Object(project.clone()));
            let mut fresh = Map::new();
            fresh.insert("mode".to_string(), json!(mode));
            fresh
        });
    publication.extend(kept);
    let idea_mode = publication.get("mode").and_then(Value::as_str) == Some(crate::ideas::IDEA_MODE);
    let auto = publication.get("pr_auto_merge") == Some(&Value::Bool(true));
    project.insert("publication".to_string(), Value::Object(publication));
    if idea_mode {
        project.insert("auto_merge".to_string(), json!(auto));
    }
    if let Some(flag) = auto_fix {
        project.insert("ci_autofix".to_string(), json!(flag));
    }
}

// --- NEW-TARGET-BRANCH-01: merge branches the owner names before they exist ----------------------------------------

/// The project key of the merge branches the owner named before they existed on GitHub:
/// `{name: {"from": <default branch>, "created": null | {"commit", "observed_at"}}}`. A run into one starts from the
/// default branch until the branch exists, and the first merge into it creates it from the default branch's head.
pub const NEW_BRANCHES_KEY: &str = "new_branches";
/// The most new merge branches one change names.
const MAX_NEW_BRANCHES: usize = 20;
/// Set on a new branch in the effective policy only (never stored) while the repository's GitHub branch list shows it.
const OBSERVED_KEY: &str = "observed";
/// The prefixes of the branches runs publish from, never a new merge branch.
const RUN_BRANCH_PREFIXES: [&str; 2] = ["codex/kordlet/", "kordlet/"];

/// Whether a `publication` body only names new merge branches (alone or with idea settings): it adds branches and
/// changes nothing a running step uses.
fn new_branches_only(value: &Value) -> bool {
    value.as_object().is_some_and(|p| {
        p.contains_key(NEW_BRANCHES_KEY)
            && p.keys()
                .all(|k| k == NEW_BRANCHES_KEY || IDEA_SETTINGS.contains(&k.as_str()))
    })
}

/// The repository's default branch of a project policy: `default_branch`, else its source synchronization's.
fn default_branch_of(project: &Map<String, Value>) -> Option<String> {
    project
        .get("default_branch")
        .and_then(Value::as_str)
        .or_else(|| {
            project
                .get("source_sync")
                .and_then(|s| s.get("default_branch"))
                .and_then(Value::as_str)
        })
        .filter(|b| !b.is_empty())
        .map(str::to_string)
}

/// The owner's `publication.new_branches`: one to [`MAX_NEW_BRANCHES`] valid branch names, none the repository's
/// default branch, an idea branch (under the project's idea prefix, or a live idea's) or a branch runs publish from,
/// and none a branch the project already enrolls, unless the owner named it before (naming it again keeps its record).
fn new_branch_names(
    draft: &Draft<'_>,
    project_id: &str,
    project: &Map<String, Value>,
    value: &Value,
) -> Result<Vec<String>, Rejection> {
    let Value::Array(items) = value else {
        return Err(invalid("Name the new merge branches as a list of branch names"));
    };
    if !(1..=MAX_NEW_BRANCHES).contains(&items.len()) {
        return Err(invalid(format!(
            "Name one to {MAX_NEW_BRANCHES} new merge branches at a time"
        )));
    }
    let Some(default) = default_branch_of(project) else {
        return Err(invalid(
            "The repository's default branch is unknown, so no branch can be created from it",
        ));
    };
    let enrolled: Vec<String> = project
        .get("source_sync")
        .and_then(|s| s.get("branches"))
        .map(support::strings)
        .unwrap_or_default();
    let recorded = project.get(NEW_BRANCHES_KEY).and_then(Value::as_object);
    let prefix = crate::ideas::prefix(&Value::Object(project.clone()));
    let ideas = crate::ideas::idea_branch_names(draft.view(), project_id);
    let mut names: Vec<String> = Vec::new();
    for item in items {
        let name = branch_name(item)?;
        if name == default {
            return Err(invalid(format!(
                "{name} is the repository's default branch, which exists already"
            )));
        }
        if name.starts_with(&prefix) || RUN_BRANCH_PREFIXES.iter().any(|p| name.starts_with(p)) || ideas.contains(&name)
        {
            return Err(invalid(format!(
                "{name} is an idea or task branch name; choose another name for a merge branch"
            )));
        }
        if enrolled.contains(&name) && !recorded.is_some_and(|r| r.contains_key(&name)) {
            return Err(invalid(format!(
                "{name} is already an enrolled branch; choose it as a merge branch instead"
            )));
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// Enrolls the named new branches as source branches and records each, from the default branch, not created yet (a
/// branch named before keeps its record).
fn enroll_new_branches(project: &mut Map<String, Value>, named: &[String]) -> Result<(), Rejection> {
    let default = default_branch_of(project)
        .ok_or_else(|| invalid("The repository's default branch is unknown, so no branch can be created from it"))?;
    let Some(Value::Object(sync)) = project.get_mut("source_sync") else {
        return Err(invalid("This project has no enrolled source branches"));
    };
    let mut branches = sync.get("branches").map(support::strings).unwrap_or_default();
    for name in named {
        if !branches.contains(name) {
            branches.push(name.clone());
        }
    }
    if branches.len() > 100 {
        return Err(invalid("A project enrolls at most 100 branches"));
    }
    sync.insert("branches".to_string(), support::string_array(branches));
    let mut entries = project
        .get(NEW_BRANCHES_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for name in named {
        entries
            .entry(name.clone())
            .or_insert_with(|| json!({"from": default, "created": null}));
    }
    project.insert(NEW_BRANCHES_KEY.to_string(), Value::Object(entries));
    Ok(())
}

/// The names of the branches the project's GitHub observation (`github:<project>`, however old) lists, when it is of
/// the project's own repository.
fn github_listed(view: &dyn View, project_id: &str, repo: Option<&Value>) -> BTreeSet<String> {
    let Some(Value::Object(observation)) = view.setting(&format!("github:{project_id}")) else {
        return BTreeSet::new();
    };
    let same = match (
        observation.get("repo").and_then(Value::as_str),
        repo.and_then(Value::as_str),
    ) {
        (Some(seen), Some(repo)) => casefold(seen) == casefold(repo),
        _ => false,
    };
    if !same {
        return BTreeSet::new();
    }
    observation
        .get("branches")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|b| b.get("name").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Marks, in every effective policy, the named new branches the project's GitHub branch list shows: they exist,
/// whoever created them.
pub fn overlay_new_branches(view: &dyn View, projects: &mut BTreeMap<String, Value>) {
    for (id, policy) in projects.iter_mut() {
        let Value::Object(policy) = policy else {
            continue;
        };
        if !policy.get(NEW_BRANCHES_KEY).is_some_and(Value::is_object) {
            continue;
        }
        let listed = github_listed(view, id, policy.get("github_repo"));
        if listed.is_empty() {
            continue;
        }
        if let Some(Value::Object(entries)) = policy.get_mut(NEW_BRANCHES_KEY) {
            for (name, entry) in entries.iter_mut() {
                if let Value::Object(entry) = entry
                    && listed.contains(name)
                {
                    entry.insert(OBSERVED_KEY.to_string(), Value::Bool(true));
                }
            }
        }
    }
}

/// The record of `branch` among the project's owner-named new merge branches.
pub fn new_branch<'p>(project: &'p Map<String, Value>, branch: &str) -> Option<&'p Map<String, Value>> {
    project
        .get(NEW_BRANCHES_KEY)
        .and_then(|entries| entries.get(branch))
        .and_then(Value::as_object)
}

/// Whether a named new branch exists: its creation was recorded, or GitHub's branch list shows it.
fn new_branch_exists(entry: &Map<String, Value>) -> bool {
    entry.get("created").is_some_and(Value::is_object) || entry.get(OBSERVED_KEY) == Some(&Value::Bool(true))
}

/// While `branch` is a merge branch the owner named for the project and it does not exist yet, the branch it is
/// created from, the project's default branch: a run into it starts from there, and its merge step creates it from
/// there. `None` for any other branch, and once the branch exists.
pub fn new_branch_source(project: &Map<String, Value>, branch: &str) -> Option<String> {
    let entry = new_branch(project, branch)?;
    if new_branch_exists(entry) {
        return None;
    }
    let from = entry.get("from").and_then(Value::as_str)?;
    (default_branch_of(project).as_deref() == Some(from) && from != branch).then(|| from.to_string())
}

/// [`new_branch_source`] for a policy and a branch held as JSON values.
pub fn new_branch_source_value(project: &Value, branch: &Value) -> Option<String> {
    match (project.as_object(), branch.as_str()) {
        (Some(project), Some(branch)) => new_branch_source(project, branch),
        _ => None,
    }
}

/// The public view of the project's named new branches: name, the branch each is created from, the recorded
/// creation, and whether it exists (created, or listed by GitHub).
fn public_new_branches(view: &dyn View, project_id: &str, project: &Value) -> Value {
    let Some(entries) = project.get(NEW_BRANCHES_KEY).and_then(Value::as_object) else {
        return json!([]);
    };
    let listed = github_listed(view, project_id, project.get("github_repo"));
    let shown: Vec<Value> = entries
        .iter()
        .map(|(name, entry)| {
            let created = entry
                .get("created")
                .filter(|c| c.is_object())
                .cloned()
                .unwrap_or(Value::Null);
            let exists =
                !created.is_null() || listed.contains(name) || entry.get(OBSERVED_KEY) == Some(&Value::Bool(true));
            json!({"name": name, "from": entry.get("from").cloned().unwrap_or(Value::Null), "created": created,
                "exists": exists})
        })
        .collect();
    Value::Array(shown)
}

/// The clock skew a branch creation receipt may show against the controller, in seconds.
const CREATED_RECEIPT_SKEW_S: f64 = 60.0;
/// How old a branch creation receipt may be when its step's start is unknown, in seconds.
const CREATED_RECEIPT_AGE_S: f64 = 600.0;

/// The receipt of a created target branch in a merge result (`data.branch_created`), when it is exact: only for a
/// merge step that carried `create_target_from`, with exactly the fields `target_branch` (the step's), `from_branch`
/// (the step's `create_target_from`, the project's default branch and the named branch's source), `commit` (40
/// lowercase hexadecimal digits), `observed_at` (seconds since the epoch, read during this attempt: after the step
/// started, as the merge may then wait for checks, else at most ten minutes ago) and `verified_via` (`github_api`).
/// The branch it names, and the creation to record. A receipt that is not exact proves nothing and is dropped: it
/// never fails a merge, which may have published already (a destination another merge moved after this one created
/// it, a worker clock that runs behind).
fn created_receipt(
    job: &Value,
    policy: &Map<String, Value>,
    data: &Map<String, Value>,
    now: TsUs,
) -> Option<(String, Value)> {
    use kordlet_types::link::{BRANCH_CREATED_KEY, CREATE_TARGET_FROM_KEY};
    let target = job.get("target_branch").and_then(Value::as_str)?;
    let from = job.get(CREATE_TARGET_FROM_KEY).and_then(Value::as_str)?;
    let wanted = ["target_branch", "from_branch", "commit", "observed_at", "verified_via"];
    let fields = data
        .get(BRANCH_CREATED_KEY)?
        .as_object()
        .filter(|m| m.len() == wanted.len() && wanted.iter().all(|k| m.contains_key(*k)))?;
    let commit = fields.get("commit").and_then(Value::as_str).filter(|c| is_commit(c))?;
    let text = |key: &str| fields.get(key).and_then(Value::as_str);
    if text("target_branch") != Some(target)
        || text("from_branch") != Some(from)
        || text("verified_via") != Some("github_api")
    {
        return None;
    }
    let observed = fields.get("observed_at").and_then(Value::as_f64)?;
    let seconds = |ts: TsUs| ts.0 as f64 / 1_000_000.0;
    let started = job
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(support::parse_iso)
        .map(seconds);
    let earliest = started.unwrap_or(seconds(now) - CREATED_RECEIPT_AGE_S) - CREATED_RECEIPT_SKEW_S;
    if !(earliest..=seconds(now) + CREATED_RECEIPT_SKEW_S).contains(&observed) {
        return None;
    }
    let entry = new_branch(policy, target)?;
    if entry.get("from").and_then(Value::as_str) != Some(from) || default_branch_of(policy).as_deref() != Some(from) {
        return None;
    }
    let at = support::v1_timestamp(TsUs((observed * 1_000_000.0) as i64));
    Some((target.to_string(), json!({"commit": commit, "observed_at": at})))
}

/// A merge that GitHub confirmed into its target (`data.merge`: merged, the step's target, a merged pull request of
/// the project's repository or an enrolled direct fast-forward, `verified_via` `github_api`, a full merge commit)
/// shows the target exists, whoever created it: a merge whose creation receipt was lost (a creation another attempt
/// made, or one whose answer did not come back) records the branch from it, at its merge commit, read now.
fn merged_into(
    job: &Value,
    policy: &Map<String, Value>,
    result: &Map<String, Value>,
    data: &Map<String, Value>,
    now: TsUs,
) -> Option<(String, Value)> {
    let target = job.get("target_branch").and_then(Value::as_str)?;
    let receipt = data.get("merge")?;
    let commit = receipt
        .get("merge_commit")
        .and_then(Value::as_str)
        .filter(|c| is_commit(c))?;
    let proven = result.get("ok") == Some(&Value::Bool(true))
        && receipt.get("merged") == Some(&Value::Bool(true))
        && receipt.get("target_branch").and_then(Value::as_str) == Some(target)
        && crate::publication::authority::merge_proof_verified(&Value::Object(policy.clone()), receipt);
    (proven && new_branch(policy, target).is_some()).then(|| {
        (
            target.to_string(),
            json!({"commit": commit, "observed_at": support::v1_timestamp(now)}),
        )
    })
}

/// A full commit name: 40 lowercase hexadecimal digits.
fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What a merge result proves about its target, a merge branch the owner named: its exact creation receipt, else a
/// merge GitHub confirmed into it. The project, the branch and the creation to record; `None` for anything else.
fn branch_creation(
    view: &dyn View,
    config: &Config,
    step: &crate::entities::step::Step,
    result: &Map<String, Value>,
    now: TsUs,
) -> Option<(String, String, Value)> {
    let data = result.get("data").and_then(Value::as_object)?;
    let job = crate::entities::run::V1Entity::to_v1(step);
    let project_id = job.get("project").and_then(Value::as_str)?.to_string();
    let policy = config::effective_project(view, config, &project_id)
        .map(|p| crate::entities::run::V1Entity::to_v1(&p))
        .ok()?;
    let policy = policy.as_object()?;
    let (branch, created) =
        created_receipt(&job, policy, data, now).or_else(|| merged_into(&job, policy, result, data, now))?;
    Some((project_id, branch, created))
}

/// Records what a merge result proves about its target ([`branch_creation`]) on the project's named branch
/// (`created`), once, with the event `project.branch_created`: runs into the branch then start from it. Nothing for any
/// other result, a project the owner does not manage here, or a branch whose creation is recorded already.
pub fn record_branch_created(
    ctx: &mut Ctx<'_>,
    step: &crate::entities::step::Step,
    result: &Map<String, Value>,
) -> Vec<NewEvent> {
    let Some((project_id, branch, created)) = branch_creation(ctx.view, ctx.config, step, result, ctx.now) else {
        return Vec::new();
    };
    let mut definitions = match ctx.view.setting(MANAGED_PROJECTS) {
        Some(Value::Object(map)) => map,
        _ => return Vec::new(),
    };
    let Some(entry) = definitions
        .get_mut(&project_id)
        .and_then(|p| p.get_mut(NEW_BRANCHES_KEY))
        .and_then(|entries| entries.get_mut(&branch))
        .and_then(Value::as_object_mut)
    else {
        return Vec::new();
    };
    if entry.get("created").is_some_and(Value::is_object) {
        return Vec::new();
    }
    let commit = created.get("commit").cloned().unwrap_or(Value::Null);
    entry.insert("created".to_string(), created);
    let mut events = vec![crate::entities::settings::put(
        MANAGED_PROJECTS,
        Value::Object(definitions),
    )];
    let mut data = Map::new();
    data.insert("project_id".to_string(), json!(project_id));
    data.insert("branch".to_string(), json!(branch));
    data.insert("commit".to_string(), commit);
    events.extend(crate::view::v1_event(
        "project.branch_created",
        data,
        Some(step.run_id()),
    ));
    events
}

/// `projects._publication`: the owner's publication policy, checked against what the selected workers privately
/// enrolled. Sets the project's merge fields, or refuses.
///
/// IDEAS-01: `idea_branch` publishes like `auto_merge` (the project must be able to merge, with a publisher and
/// enrolled destinations); its cards merge into their idea's branch and each idea opens one pull request. The idea
/// settings ([`IDEA_SETTINGS`]) come with any mode, or alone, when they keep the mode as it is.
///
/// NEW-TARGET-BRANCH-01: `new_branches` names merge branches that do not exist yet ([`new_branch_names`]). Each
/// becomes a source branch and a merge branch, only when the publisher's private scope lists it, as any merge branch;
/// `branches` keeps refusing a branch the project does not enroll. Named without a mode, the project keeps its mode,
/// publisher and protection, and every merge branch and the default target it has: naming branches only adds them.
fn apply_publication(
    draft: &Draft<'_>,
    project_id: &str,
    project: &mut Map<String, Value>,
    value: &Value,
) -> Result<(), Rejection> {
    let Some(policy) = value.as_object().filter(|p| {
        p.keys().all(|k| {
            matches!(
                k.as_str(),
                "mode" | "branches" | "worker_id" | "protection" | NEW_BRANCHES_KEY
            ) || IDEA_SETTINGS.contains(&k.as_str())
        })
    }) else {
        return Err(invalid("Publication accepts a mode, enrolled branches and worker"));
    };
    let (kept, auto_fix) = idea_settings(project, policy)?;
    if settings_only(value) {
        put_idea_settings(project, kept, auto_fix);
        return Ok(());
    }
    // NEW-TARGET-BRANCH-01: the merge branches the owner names before they exist. Named alone, they keep the mode, the
    // publisher and the protection the project has.
    let named = match policy.get(NEW_BRANCHES_KEY) {
        None => Vec::new(),
        Some(names) => new_branch_names(draft, project_id, project, names)?,
    };
    let mut policy = policy.clone();
    if !named.is_empty() && !policy.contains_key("mode") {
        let current = crate::ideas::project_mode(&Value::Object(project.clone()));
        policy.insert("mode".to_string(), json!(current));
        if !policy.contains_key("worker_id") {
            let pinned = project.get("merge_worker").cloned().unwrap_or(Value::Null);
            policy.insert("worker_id".to_string(), pinned);
        }
    }
    let policy = &policy;
    let mode = match policy.get("mode").and_then(Value::as_str) {
        Some(mode @ ("verify" | "manual_merge" | "auto_merge" | "idea_branch")) => mode,
        _ => return Err(invalid("Choose verification or merge into the task branch")),
    };
    if mode == "verify" && !named.is_empty() {
        return Err(invalid(
            "New merge branches need a publication mode that merges; choose one first",
        ));
    }
    if mode == "verify" {
        project.insert("completion_action".to_string(), json!("verify"));
        project.insert("merge_policy".to_string(), json!("never"));
        project.insert("merge_enabled".to_string(), json!(false));
        project.insert("auto_merge".to_string(), json!(false));
        project.insert("merge_commands".to_string(), json!([]));
        project.insert("merge_branches".to_string(), json!([]));
        project.insert("publication".to_string(), json!({"mode": "verify"}));
        project.remove("merge_worker");
        project.remove("default_target_branch");
        put_idea_settings(project, kept, auto_fix);
        return Ok(());
    }
    let view = draft.view();
    let selected: Vec<String> = project
        .get("selected_workers")
        .map(support::strings)
        .unwrap_or_default();
    let enrolled: Vec<String> = project
        .get("source_sync")
        .and_then(|s| s.get("branches"))
        .map(support::strings)
        .unwrap_or_default();
    let destinations = || invalid("Select at least one enrolled destination branch");
    let explicit_branches: Option<Vec<String>> = match policy.get("branches") {
        Some(Value::Array(items)) if (1..=100).contains(&items.len()) => {
            let mut names: Vec<String> = Vec::new();
            for item in items {
                let name = branch_name(item)?;
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            if !names.iter().all(|b| enrolled.contains(b) || named.contains(b)) {
                return Err(invalid("Merge destinations must be enrolled source branches"));
            }
            // NEW-TARGET-BRANCH-01: the named new branches are merge branches too.
            for name in &named {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            Some(names)
        }
        Some(_) => return Err(destinations()),
        None => None,
    };
    // NEW-TARGET-BRANCH-01: a named new branch is a source branch from here on, gated like any other by the
    // publisher's private scope below.
    let enrolled: Vec<String> = enrolled
        .iter()
        .chain(named.iter().filter(|n| !enrolled.contains(n)))
        .cloned()
        .collect();
    let protection = match policy.get("protection") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if p == "strict" || p == "repository" => Some(p.as_str()),
        Some(_) => return Err(invalid("Unknown repository protection policy")),
    };
    let expected_policy = match protection {
        Some("strict") => Some("protected_pr"),
        Some(_) => Some("pull_request"),
        None => project.get("merge_policy").and_then(Value::as_str),
    }
    .filter(|p| matches!(*p, "protected_pr" | "pull_request"));
    // PUBLISHER-ANY-01: a named worker pins the publisher; none (absent, null or "any") lets any selected machine that
    // can publish now take a merge.
    let explicit_worker = match policy.get("worker_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(w)) if w == ANY_PUBLISHER => None,
        Some(Value::String(w)) if selected.contains(w) => Some(w.clone()),
        Some(_) => return Err(invalid("Choose an enrolled publication worker")),
    }
    .filter(|w| !w.is_empty());
    let preferred = explicit_worker
        .clone()
        .or_else(|| project.get("merge_worker").and_then(Value::as_str).map(str::to_string));
    let candidates: Vec<String> = match &explicit_worker {
        Some(worker) => vec![worker.clone()],
        None => {
            let mut list: Vec<String> = Vec::new();
            for worker in preferred.iter().filter(|p| selected.contains(p)).chain(selected.iter()) {
                if !list.contains(worker) {
                    list.push(worker.clone());
                }
            }
            list
        }
    };
    // NEW-TARGET-BRANCH-01: naming new branches alone only adds them: it keeps every merge branch the project has, so
    // a publisher whose scope would drop one is passed over, and none that keeps them all refuses the change.
    let names_only = new_branches_only(value);
    let current: Vec<String> = project
        .get("merge_branches")
        .filter(|v| truthy(v))
        .map(support::strings)
        .unwrap_or_default();
    let mut would_drop = false;
    let mut chosen: Option<(String, String, Vec<String>)> = None;
    for worker_id in candidates {
        let worker = view.worker(&worker_id).map(|w| w.to_v1()).unwrap_or(Value::Null);
        if !node_allows(view, draft.config, &worker_id, None) || !is_fresh(view, draft.config, draft.now, &worker_id) {
            continue;
        }
        let worker_map = worker.as_object().cloned().unwrap_or_default();
        let Some(scope) = crate::nodes::publication_scope(
            &worker_map,
            project.get("github_repo").and_then(Value::as_str),
            expected_policy,
        ) else {
            continue;
        };
        let scope_branches = scope.get("branches").map(support::strings).unwrap_or_default();
        let allowed: Vec<String> = enrolled
            .iter()
            .filter(|b| scope_branches.contains(b))
            .cloned()
            .collect();
        let branches = match &explicit_branches {
            Some(explicit) => {
                if !explicit.iter().all(|b| allowed.contains(b)) {
                    continue;
                }
                explicit.clone()
            }
            None => {
                // NEW-TARGET-BRANCH-01: every named new branch must be one this publisher may publish.
                if !named.iter().all(|b| allowed.contains(b)) {
                    continue;
                }
                if names_only && !current.iter().all(|b| allowed.contains(b)) {
                    would_drop = true;
                    continue;
                }
                let prior: Vec<String> = match project.get("merge_branches").filter(|v| truthy(v)) {
                    Some(list) => support::strings(list),
                    None => allowed.clone(),
                };
                let mut kept: Vec<String> = prior.into_iter().filter(|b| allowed.contains(b)).collect();
                for name in &named {
                    if !kept.contains(name) {
                        kept.push(name.clone());
                    }
                }
                kept
            }
        };
        if !branches.is_empty() {
            let policy_name = scope
                .get("policy")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            chosen = Some((worker_id, policy_name, branches));
            break;
        }
    }
    let Some((worker_id, policy_name, branches)) = chosen else {
        if would_drop {
            return Err(invalid(
                "No fresh publisher's private scope lists the new branches with every current merge branch, so naming them would drop one; choose the publisher and merge branches with them",
            ));
        }
        return Err(invalid(
            "No fresh selected worker is privately authorized to publish this repository, destination and policy",
        ));
    };
    let protection = if policy_name == "protected_pr" {
        "strict"
    } else {
        "repository"
    };
    let default_target = match project.get("default_target_branch").and_then(Value::as_str) {
        Some(b) if branches.iter().any(|x| x == b) => b.to_string(),
        _ => branches[0].clone(),
    };
    if names_only
        && project
            .get("default_target_branch")
            .and_then(Value::as_str)
            .is_some_and(|b| b != default_target)
    {
        return Err(invalid(
            "Naming new branches would change the default target branch; choose the merge branches with them",
        ));
    }
    if !named.is_empty() {
        enroll_new_branches(project, &named)?;
    }
    project.insert("completion_action".to_string(), json!("merge"));
    project.insert("merge_policy".to_string(), json!(policy_name));
    project.insert("merge_enabled".to_string(), json!(true));
    project.insert("auto_merge".to_string(), json!(mode == "auto_merge"));
    // Only a named publisher is stored: without one, the merge step is not pinned and any machine that can publish
    // the card's target takes it (`board::lanes::merge`, `sched::eligible`).
    let pinned = explicit_worker.map(|_| worker_id);
    match &pinned {
        Some(worker_id) => project.insert("merge_worker".to_string(), json!(worker_id)),
        None => project.remove("merge_worker"),
    };
    project.insert("merge_commands".to_string(), json!([["@adapter:github-merge"]]));
    project.insert(
        "merge_branches".to_string(),
        support::string_array(branches.iter().cloned()),
    );
    project.insert("default_target_branch".to_string(), json!(default_target));
    project.insert(
        "publication".to_string(),
        json!({"mode": mode, "worker_id": pinned, "branches": branches, "protection": protection}),
    );
    project.insert(
        "authorization".to_string(),
        json!("Owner authorized implementation, trusted verification and normal GitHub PR merging into the explicitly enrolled destination branches. Never bypass repository rules or deploy without separate enrollment."),
    );
    put_idea_settings(project, kept, auto_fix);
    Ok(())
}

/// PUBLISHER-ANY-01: a merge step is pinned to the project's publisher when it is queued (`board::lanes::merge`).
/// When the owner changes who publishes, the project's queued merge steps (a pending pull request's next poll among
/// them) follow the new choice, so a merge waiting on a machine that went missing is not left behind.
///
/// PUBLISHER-PIN-QUEUED-01: a named publisher takes every queued merge of the project, also those queued while any
/// available machine could publish (they carry no pin): the scheduler then offers them to that machine only, and no
/// other machine claims one the publication authority would refuse. "Any available machine" unpins the steps pinned
/// to the publisher named before.
fn repin_queued_merges(d: &mut Draft<'_>, project_id: &str, before: Option<&Value>, after: Option<&Value>) {
    let old = before.and_then(Value::as_str).filter(|w| !w.is_empty());
    let new = after.and_then(Value::as_str).filter(|w| !w.is_empty());
    if old.is_none() && new.is_none() {
        return;
    }
    let steps: Vec<(String, Map<String, Value>)> = d
        .view()
        .queued_steps()
        .into_iter()
        .filter(|s| s.project.as_deref() == Some(project_id) && s.stage() == "merge")
        .filter_map(|s| {
            let doc = s.to_v1();
            let requirements = doc
                .get("requirements")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let pin = requirements.get("worker_id").and_then(Value::as_str);
            let changes = match new {
                Some(worker) => pin != Some(worker),
                None => pin.is_some() && pin == old,
            };
            changes.then(|| (s.id().to_string(), requirements))
        })
        .collect();
    for (id, mut requirements) in steps {
        match new {
            Some(worker) => requirements.insert("worker_id".to_string(), json!(worker)),
            None => requirements.remove("worker_id"),
        };
        let mut set = Map::new();
        set.insert("requirements".to_string(), Value::Object(requirements));
        d.field_change(crate::entities::step::KIND, &id, set, Vec::new());
    }
}

/// `projects._busy`: whether a job of the project is running.
fn busy(view: &dyn View, project_id: &str) -> bool {
    view.running_steps()
        .iter()
        .any(|s| s.project.as_deref() == Some(project_id))
}

/// `projects.initialize(c)`, called at start: the writes v1 makes when it rehydrates the owner-managed definitions,
/// the catalog and the history bindings. Refuses, as v1 raises, when an owner-managed or catalog project id
/// collides with a configured policy.
pub fn initialize(ctx: &mut Ctx<'_>) -> Result<Vec<NewEvent>, Rejection> {
    let mut d = Draft::new(ctx, Init::File);
    let archived = archived_projects(d.view());
    let mut definitions = d.setting_map(MANAGED_PROJECTS);
    for (project_id, project) in &mut definitions {
        if let Value::Object(map) = project {
            map.entry("auto_install_dependencies").or_insert(Value::Bool(true));
            map.entry("evidence_globs")
                .or_insert_with(|| json!(["*.png", "*.json"]));
        }
        if let Some(current) = d.projects.get(project_id)
            && !current.get("managed").is_some_and(truthy)
        {
            return Err(invalid("Managed project ID conflicts with operator configuration"));
        }
        d.projects.insert(project_id.clone(), project.clone());
        if !archived.contains_key(project_id) {
            let selected = selected_workers(project);
            d.grant(project_id, &[], &selected);
        }
    }
    if !definitions.is_empty() {
        d.set_setting(MANAGED_PROJECTS, Value::Object(definitions));
    }
    for (project_id, project) in d.setting_map(PROJECT_CATALOG) {
        if let Some(current) = d.projects.get(&project_id)
            && !current.get("catalog").is_some_and(truthy)
        {
            return Err(invalid("Catalog project ID conflicts with operator configuration"));
        }
        d.projects.insert(project_id, project);
    }
    let stored = d.setting_map(PROJECT_HISTORY_BINDINGS);
    let mut cleaned = Map::new();
    for (project_id, bindings) in &stored {
        let kept: Vec<Value> = match bindings {
            Value::Array(items) => items
                .iter()
                .filter(|b| !kordlet_workspace(b.get("path").and_then(Value::as_str).unwrap_or_default()))
                .cloned()
                .collect(),
            other => vec![other.clone()],
        };
        cleaned.insert(project_id.clone(), Value::Array(kept));
    }
    if cleaned != stored {
        // Earlier workers recorded Kordlet's own job worktrees as owner history folders.
        d.set_setting(PROJECT_HISTORY_BINDINGS, Value::Object(cleaned.clone()));
    }
    for (project_id, bindings) in &cleaned {
        if let Some(Value::Object(policy)) = d.projects.get_mut(project_id) {
            policy.insert("history_directories".to_string(), bindings.clone());
        }
    }
    d.grant_history(None)?;
    let with_history: Vec<String> = d
        .projects
        .iter()
        .filter(|(_, p)| p.get("managed").is_some_and(truthy) || p.get("history_directories").is_some_and(truthy))
        .map(|(id, _)| id.clone())
        .collect();
    for project_id in with_history {
        d.grant_history(Some(&project_id))?;
    }
    Ok(d.into_events())
}

/// `projects.preview` (`POST /api/v1/projects/preview`): answers without writing. The GitHub read arrives under
/// [`GITHUB_PREVIEW_KEY`]; without one the answer is v1's "no GitHub command" one.
pub fn preview(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let _ = &ctx;
    let (body, supplied) = take_preview(body);
    if body.len() != 1 || !body.contains_key("github_repo") {
        return Err(invalid("Preview accepts only github_repo"));
    }
    let repo = normalize_repo(&body["github_repo"])?;
    Ok(Decision::reply(Reply::V1(supplied_preview(&repo, supplied)?)))
}

/// `projects.create` (`POST /api/v1/projects`): connects a GitHub repository for implementation and verification
/// only. The GitHub read arrives under [`GITHUB_PREVIEW_KEY`] and is re-checked as `preview` checks it; an idempotent
/// replay answers without looking at it.
pub fn create(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let (body, supplied) = take_preview(body);
    if body.keys().any(|k| !CREATE_KEYS.contains(&k.as_str())) || !body.contains_key("github_repo") {
        return Err(invalid(
            "Project accepts only repository, name, lead, verification command and selected workers",
        ));
    }
    let repo = normalize_repo(&body["github_repo"])?;
    let key = bounded_text(body.get("idempotency_key"), "idempotency key", 200)?;
    let mut normalized = body.clone();
    normalized.insert("github_repo".to_string(), json!(casefold(&repo)));
    let digest = sha256_str(&py_dumps(&Value::Object(normalized)));
    let mut d = Draft::new(ctx, Init::Derived);
    if let Some(saved) = receipt(&d, &key, &digest)? {
        let project_id = saved
            .get("project_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let project = d.projects.get(&project_id).cloned().ok_or(Rejection::NotFound)?;
        let shown = public(d.view(), ctx.config, ctx.now, &project_id, &project);
        return Ok(finish(d, json!({"project": shown, "created": false})));
    }
    let metadata = supplied_preview(&repo, supplied)?;
    if metadata.get("available") != Some(&Value::Bool(true)) {
        let reason = metadata
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or(Unavailable::READ_FAILED);
        return Err(invalid(reason));
    }
    let Checked {
        repo,
        name: default_name,
        default_branch,
        listed,
    } = checked_preview(&repo, &metadata)?;
    let default_name = Value::String(default_name);
    let name = bounded_text(Some(body.get("name").unwrap_or(&default_name)), "project name", 120)?;
    let lead = match body.get("planner_harness") {
        None => None,
        Some(Value::String(p)) if HARNESSES.contains(&p.as_str()) => Some(p.clone()),
        Some(_) => return Err(invalid(LEAD_ERROR)),
    };
    let chosen = body.get("allowed_harnesses").map(allowed_choice).transpose()?;
    // Codex leads unless the owner named a lead, or allowed agents without Codex: then the first of them leads.
    let planner = lead.unwrap_or_else(|| match &chosen {
        Some(list) if !list.iter().any(|h| h == "codex") => list.first().cloned().unwrap_or_else(|| "codex".into()),
        _ => "codex".to_string(),
    });
    let allowed = allowed_with_lead(&planner, chosen, None)?;
    let (command, argv) = parse_commands(body.get("test_command"))?;
    let auto_install = match body.get("auto_install_dependencies") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(invalid("Automatic dependency setup must be boolean")),
    };
    let agent_access = body
        .get(AGENT_KORDLET_ACCESS_KEY)
        .map(agent_access_choice)
        .transpose()?;
    let project_id = project_id_for(&repo);
    let definitions = d.setting_map(MANAGED_PROJECTS);
    let taken = d.projects.contains_key(&project_id)
        || definitions
            .values()
            .any(|p| casefold(p.get("github_repo").and_then(Value::as_str).unwrap_or_default()) == casefold(&repo));
    if taken {
        return Err(Rejection::Conflict(
            "This repository already has a project; edit that project instead".to_string(),
        ));
    }
    let selected = selection(&d, body.get("worker_ids"))?;
    let mut branches: Vec<String> = vec![default_branch.clone()];
    branches.extend(
        listed
            .iter()
            .filter_map(|b| b.get("name").and_then(Value::as_str))
            .filter(|n| *n != default_branch)
            .map(str::to_string),
    );
    branches.truncate(100);
    let stamp = support::v1_timestamp(ctx.now);
    let mut project = Map::new();
    for (key, value) in [
        ("name", json!(name)),
        ("managed", json!(true)),
        ("github_repo", json!(repo)),
        ("default_branch", json!(default_branch)),
        ("planner_harness", json!(planner)),
        ("allowed_harnesses", allowed),
        ("review_harness", json!(planner)),
        ("completion_action", json!("verify")),
        ("merge_policy", json!("never")),
        ("merge_enabled", json!(false)),
        ("auto_merge", json!(false)),
        ("auto_deploy", json!(false)),
        (
            "authorization",
            json!(
                "Owner connected this GitHub repository for implementation and verification only; publication is not authorized."
            ),
        ),
        ("test_command", json!(command)),
        ("test_commands", json!(argv)),
        ("selected_workers", json!(selected)),
        ("github_metadata", json!(true)),
        ("auto_install_dependencies", json!(auto_install)),
        ("evidence_globs", json!(["*.png", "*.json"])),
        (
            "source_sync",
            json!({"remote": "origin", "branches": branches, "default_branch": default_branch}),
        ),
        ("created_at", json!(stamp)),
        ("updated_at", json!(stamp)),
    ] {
        project.insert(key.to_string(), value);
    }
    if let Some(access) = agent_access {
        project.insert(AGENT_KORDLET_ACCESS_KEY.to_string(), json!(access));
    }
    if let Some(publication) = body.get("publication") {
        apply_publication(&d, &project_id, &mut project, publication)?;
    }
    let mut definitions = definitions;
    definitions.insert(project_id.clone(), Value::Object(project.clone()));
    d.set_setting(MANAGED_PROJECTS, Value::Object(definitions));
    d.set_setting(
        &format!("project_request:{}", sha256_str(&key)),
        json!({"digest": digest, "project_id": project_id}),
    );
    d.projects.insert(project_id.clone(), Value::Object(project.clone()));
    d.grant(&project_id, &[], &selected);
    d.grant_history(Some(&project_id))?;
    // Real metadata can immediately populate branch pickers without another call.
    d.set_setting(
        &format!("github:{project_id}"),
        json!({"repo": repo, "default_branch": default_branch, "branches": listed, "observed_at": stamp,
            "truncated": metadata.get("truncated").is_some_and(truthy)}),
    );
    let mut data = Map::new();
    data.insert("project_id".to_string(), json!(project_id));
    data.insert("github_repo".to_string(), json!(repo));
    data.insert("selected_workers".to_string(), json!(selected));
    d.event("project.created", data, None);
    let shown = public(d.view(), ctx.config, ctx.now, &project_id, &Value::Object(project));
    Ok(finish(d, json!({"project": shown, "created": true})))
}

/// `projects._catalog_entry`: one reviewed catalog entry, strictly shaped.
fn catalog_entry(value: &Value) -> Result<Map<String, Value>, Rejection> {
    let allowed = ["source_id", "name", "machine", "path", "github_repo"];
    let required = ["source_id", "name", "machine", "path"];
    let Some(map) = value
        .as_object()
        .filter(|m| m.keys().all(|k| allowed.contains(&k.as_str())) && required.iter().all(|k| m.contains_key(*k)))
    else {
        return Err(invalid(
            "Catalog entries accept only source_id, name, machine, path and optional github_repo",
        ));
    };
    let source_id = map["source_id"].as_str().filter(|s| {
        let mut chars = s.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
            && s.chars().count() <= 200
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
    });
    let Some(source_id) = source_id else {
        return Err(invalid("Invalid catalog source ID"));
    };
    let binding = directory(&map["machine"], &map["path"])?;
    let repo = match map.get("github_repo") {
        None | Some(Value::Null) => Value::Null,
        Some(repo) => Value::String(normalize_repo(repo)?),
    };
    let name = bounded_text(map.get("name"), "catalog project name", 120)?;
    let mut entry = Map::new();
    entry.insert("source_id".to_string(), json!(source_id));
    entry.insert("name".to_string(), json!(name));
    entry.insert("machine".to_string(), binding["machine"].clone());
    entry.insert("path".to_string(), binding["path"].clone());
    entry.insert("github_repo".to_string(), repo);
    Ok(entry)
}

/// `projects.import_catalog` (`POST /api/v1/projects/import`): owner-reviewed project metadata for history and
/// context-only questions. Never reads or clones source, never starts a job, never grants execution.
///
/// The shell nudges the history poller after a successful import (v1 sets its `next_poll` to 0).
pub fn import_catalog(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    if body.keys().any(|k| k != "entries" && k != "idempotency_key") {
        return Err(invalid("Catalog import accepts entries and optional idempotency_key"));
    }
    let values = match body.get("entries") {
        Some(Value::Array(items)) if (1..=100).contains(&items.len()) => items,
        _ => return Err(invalid("Catalog import requires 1–100 reviewed project entries")),
    };
    let mut entries = Vec::new();
    for value in values {
        entries.push(catalog_entry(value)?);
    }
    let ids: BTreeSet<&str> = entries.iter().filter_map(|e| e["source_id"].as_str()).collect();
    if ids.len() != entries.len() {
        return Err(invalid("Catalog source IDs must be unique in one import"));
    }
    let key = match body.get("idempotency_key") {
        Some(value) => Some(bounded_text(Some(value), "idempotency key", 200)?),
        None => None,
    };
    let receipt_key = key.as_ref().map(|k| format!("catalog_request:{}", sha256_str(k)));
    let mut sorted = entries.clone();
    sorted.sort_by(|a, b| a["source_id"].as_str().cmp(&b["source_id"].as_str()));
    let digest = sha256_str(&py_dumps(&Value::Array(
        sorted.into_iter().map(Value::Object).collect(),
    )));
    let mut d = Draft::new(ctx, Init::Derived);
    let shown = |d: &Draft<'_>, ids: &[String]| -> Value {
        Value::Array(
            ids.iter()
                .filter_map(|id| d.projects.get(id).map(|p| public(d.view(), ctx.config, ctx.now, id, p)))
                .collect(),
        )
    };
    if let Some(receipt_key) = &receipt_key
        && let Some(prior) = d.setting(receipt_key).filter(truthy)
    {
        if prior.get("digest").and_then(Value::as_str) != Some(digest.as_str()) {
            return Err(Rejection::Conflict(
                "Catalog idempotency key was already used with different entries".to_string(),
            ));
        }
        let mut answer = prior
            .get("counts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let ids = prior.get("project_ids").map(support::strings).unwrap_or_default();
        answer.insert("projects".to_string(), shown(&d, &ids));
        return Ok(finish(d, Value::Object(answer)));
    }
    let stamp = support::v1_timestamp(ctx.now);
    let mut catalog = d.setting_map(PROJECT_CATALOG);
    let mut sources = d.setting_map(PROJECT_CATALOG_SOURCES);
    let (mut imported, mut updated, mut reused) = (0_i64, 0_i64, 0_i64);
    let mut project_ids: Vec<String> = Vec::new();
    for entry in &entries {
        let source_id = entry["source_id"].as_str().unwrap_or_default().to_string();
        if !sources.contains_key(&source_id) && sources.len() >= 1000 {
            return Err(invalid("Catalog source alias limit reached"));
        }
        let binding = json!({"machine": entry["machine"], "path": entry["path"], "subtree": false});
        let mut project_id = sources.get(&source_id).and_then(Value::as_str).map(str::to_string);
        if let Some(id) = &project_id
            && !d.projects.contains_key(id)
        {
            return Err(invalid("Catalog source mapping references a missing project"));
        }
        if project_id.is_none() {
            let entry_name = casefold(entry["name"].as_str().unwrap_or_default());
            let entry_repo = entry["github_repo"].as_str().map(casefold);
            let mut matches: Vec<String> = Vec::new();
            for (candidate_id, candidate) in &d.projects {
                let same_name =
                    casefold(candidate.get("name").and_then(Value::as_str).unwrap_or(candidate_id)) == entry_name;
                let same_repo = entry_repo.as_ref().is_some_and(|repo| {
                    casefold(candidate.get("github_repo").and_then(Value::as_str).unwrap_or_default()) == *repo
                });
                let same_directory = candidate
                    .get("history_directories")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.iter().any(|b| binding_key(b) == binding_key(&binding)));
                if same_name && ((candidate.get("managed") == Some(&Value::Bool(true)) && same_repo) || same_directory)
                {
                    matches.push(candidate_id.clone());
                }
            }
            if matches.len() == 1 {
                project_id = matches.pop();
                reused += 1;
            } else {
                let id = format!("catalog-{}", &sha256_str(&source_id)[..24]);
                if d.projects.contains_key(&id) {
                    return Err(invalid("Catalog project ID conflicts with an existing project"));
                }
                if catalog.len() >= 1000 {
                    return Err(invalid("Catalog project limit reached"));
                }
                let definition = json!({"name": entry["name"], "catalog": true, "managed": false, "history_only": true,
                    "github_repo": entry["github_repo"], "planner_harness": "codex",
                    "allowed_harnesses": ["codex", "claude"], "completion_action": "verify", "merge_policy": "never",
                    "merge_enabled": false, "auto_merge": false, "auto_deploy": false, "test_command": "",
                    "test_commands": [], "merge_commands": [], "deploy_commands": [],
                    "authorization": "Owner imported existing project metadata for history and context-only questions. New implementation, source execution and publication are not authorized.",
                    "history_directories": [], "created_at": stamp, "updated_at": stamp});
                catalog.insert(id.clone(), definition.clone());
                d.projects.insert(id.clone(), definition);
                d.set_setting(PROJECT_CATALOG, Value::Object(catalog.clone()));
                imported += 1;
                project_id = Some(id);
            }
        }
        let project_id = project_id.unwrap_or_default();
        let known_repo = d.projects[&project_id]
            .get("github_repo")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
            .map(str::to_string);
        if let (Some(known), Some(new)) = (&known_repo, entry["github_repo"].as_str())
            && casefold(known) != casefold(new)
        {
            return Err(Rejection::Conflict(
                "Catalog source repository changed; review a separate project mapping".to_string(),
            ));
        }
        let before = d.projects[&project_id].clone();
        let is_catalog = before.get("catalog").is_some_and(truthy);
        if is_catalog && let Some(Value::Object(policy)) = d.projects.get_mut(&project_id) {
            policy.insert("name".to_string(), entry["name"].clone());
            if known_repo.is_none() && !entry["github_repo"].is_null() {
                policy.insert("github_repo".to_string(), entry["github_repo"].clone());
            }
        }
        d.add_history_binding(&project_id, &entry["machine"], &entry["path"])?;
        if is_catalog {
            if d.projects[&project_id] != before {
                updated += i64::from(sources.contains_key(&source_id));
                if let Some(Value::Object(policy)) = d.projects.get_mut(&project_id) {
                    policy.insert("updated_at".to_string(), json!(stamp));
                }
            }
            // `add_history_binding` may have updated other catalog definitions.
            catalog = d.setting_map(PROJECT_CATALOG);
            catalog.insert(project_id.clone(), d.projects[&project_id].clone());
            d.set_setting(PROJECT_CATALOG, Value::Object(catalog.clone()));
        }
        sources.insert(source_id, json!(project_id));
        if !project_ids.contains(&project_id) {
            project_ids.push(project_id);
        }
    }
    d.set_setting(PROJECT_CATALOG_SOURCES, Value::Object(sources));
    let counts = json!({"imported": imported, "updated": updated, "reused": reused});
    let mut event = counts.as_object().cloned().unwrap_or_default();
    event.insert("project_ids".to_string(), json!(project_ids));
    d.event("project.catalog_imported", event, None);
    if let Some(receipt_key) = receipt_key {
        d.set_setting(
            &receipt_key,
            json!({"digest": digest, "counts": counts, "project_ids": project_ids}),
        );
    }
    let mut answer = counts.as_object().cloned().unwrap_or_default();
    answer.insert("projects".to_string(), shown(&d, &project_ids));
    Ok(finish(d, Value::Object(answer)))
}

/// `projects.update` (`POST /api/v1/projects/<id>`): the owner's edit of a managed project. Repository identity and
/// private commands are immutable; setup is gated while the project has running jobs.
pub fn update(ctx: &mut Ctx<'_>, project_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    identifier(Some(&json!(project_id)), "project")?;
    if body.is_empty() || body.keys().any(|k| !EDIT_KEYS.contains(&k.as_str())) {
        return Err(invalid(
            "Edit accepts project settings and enrolled publication policy; repository identity and private commands are immutable",
        ));
    }
    let key = match body.get("idempotency_key") {
        Some(value) => Some(bounded_text(Some(value), "idempotency key", 200)?),
        None => None,
    };
    let mut keyed = body.clone();
    keyed.insert("project_id".to_string(), json!(project_id));
    let digest = sha256_str(&py_dumps(&Value::Object(keyed)));
    let mut d = Draft::new(ctx, Init::Derived);
    let mut definitions = d.setting_map(MANAGED_PROJECTS);
    let Some(current) = definitions.get(project_id).cloned() else {
        return Err(invalid("Only owner-managed GitHub projects can be edited here"));
    };
    if let Some(key) = &key
        && receipt(&d, key, &digest)?.is_some()
    {
        let project = d.projects.get(project_id).cloned().ok_or(Rejection::NotFound)?;
        let shown = public(d.view(), ctx.config, ctx.now, project_id, &project);
        return Ok(finish(d, json!({"project": shown})));
    }
    // How a finished task is published, and how long the next step may run (a step keeps the limit it was created
    // with), change nothing a running step uses.
    // IDEAS-01: nor do the idea settings, which reach the ideas and steps created after them.
    // AGENT-KORDLET-01: nor does the agents' Kordlet access: a running session keeps what it started with, and its
    // tools check the project's current access on every call, so turning it off ends their use at once.
    const WHILE_BUSY: [&str; 5] = [
        "direct_push",
        "idempotency_key",
        "timeout_s",
        "implement_timeout_s",
        AGENT_KORDLET_ACCESS_KEY,
    ];
    // NEW-TARGET-BRANCH-01: naming new merge branches only adds branches, as the idea settings only add settings.
    let settings =
        |k: &str| k == "publication" && body.get(k).is_some_and(|p| settings_only(p) || new_branches_only(p));
    if busy(d.view(), project_id) && body.keys().any(|k| !WHILE_BUSY.contains(&k.as_str()) && !settings(k)) {
        return Err(Rejection::Conflict(
            "Wait for this project's active jobs to finish before editing its setup".to_string(),
        ));
    }
    let mut project = current.as_object().cloned().unwrap_or_default();
    if let Some(name) = body.get("name") {
        project.insert(
            "name".to_string(),
            json!(bounded_text(Some(name), "project name", 120)?),
        );
    }
    if let Some(planner) = body.get("planner_harness") {
        match planner.as_str().filter(|p| HARNESSES.contains(p)) {
            Some(planner) => {
                project.insert("planner_harness".to_string(), json!(planner));
                project.insert("review_harness".to_string(), json!(planner));
            }
            None => return Err(invalid(LEAD_ERROR)),
        }
    }
    let chosen = body.get("allowed_harnesses").map(allowed_choice).transpose()?;
    if chosen.is_some() || body.contains_key("planner_harness") {
        let planner = project
            .get("planner_harness")
            .and_then(Value::as_str)
            .unwrap_or("codex")
            .to_string();
        let current = project.get("allowed_harnesses");
        let lead_allowed = current
            .map(support::strings)
            .unwrap_or_else(|| DEFAULT_ALLOWED.iter().map(|h| h.to_string()).collect())
            .contains(&planner);
        // A lead the project already allows leaves its list as it is.
        if chosen.is_some() || !lead_allowed {
            let allowed = allowed_with_lead(&planner, chosen, current)?;
            project.insert("allowed_harnesses".to_string(), allowed);
        }
    }
    if let Some(command) = body.get("test_command") {
        let (text, argv) = parse_commands(Some(command))?;
        project.insert("test_command".to_string(), json!(text));
        project.insert("test_commands".to_string(), json!(argv));
    }
    if let Some(auto_install) = body.get("auto_install_dependencies") {
        let Value::Bool(flag) = auto_install else {
            return Err(invalid("Automatic dependency setup must be boolean"));
        };
        project.insert("auto_install_dependencies".to_string(), json!(flag));
    }
    let old = project
        .get("selected_workers")
        .map(support::strings)
        .unwrap_or_default();
    if let Some(worker_ids) = body.get("worker_ids") {
        let selected = selection(&d, Some(worker_ids))?;
        project.insert("selected_workers".to_string(), json!(selected));
    }
    if let Some(publication) = body.get("publication") {
        let before = project.get("merge_worker").cloned();
        apply_publication(&d, project_id, &mut project, publication)?;
        let after = project.get("merge_worker").cloned();
        repin_queued_merges(&mut d, project_id, before.as_ref(), after.as_ref());
    }
    for key in ["timeout_s", "implement_timeout_s"] {
        if let Some(value) = body.get(key) {
            // A whole number, also when a client sends it as `3600.0`.
            let whole = value.as_i64().or_else(|| {
                value
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && f.abs() < 1e15)
                    .map(|f| f as i64)
            });
            let seconds = whole
                .filter(|s| STEP_TIMEOUT_RANGE.contains(s))
                .ok_or_else(|| invalid("A step time limit is a whole number of seconds from 60 to 14400"))?;
            project.insert(key.to_string(), json!(seconds));
        }
    }
    if let Some(access) = body.get(AGENT_KORDLET_ACCESS_KEY) {
        project.insert(
            AGENT_KORDLET_ACCESS_KEY.to_string(),
            json!(agent_access_choice(access)?),
        );
    }
    if let Some(direct_push) = body.get("direct_push") {
        // Merge into enrolled non-default branches without a PR; the default branch always uses one.
        let Value::Bool(flag) = direct_push else {
            return Err(invalid("Direct push must be boolean"));
        };
        project.insert("direct_push".to_string(), json!(flag));
    }
    project.insert("updated_at".to_string(), json!(support::v1_timestamp(ctx.now)));
    definitions.insert(project_id.to_string(), Value::Object(project.clone()));
    d.set_setting(MANAGED_PROJECTS, Value::Object(definitions));
    if let Some(key) = &key {
        d.set_setting(
            &format!("project_request:{}", sha256_str(key)),
            json!({"digest": digest, "project_id": project_id}),
        );
    }
    d.projects
        .insert(project_id.to_string(), Value::Object(project.clone()));
    let selected = project
        .get("selected_workers")
        .map(support::strings)
        .unwrap_or_default();
    d.grant(project_id, &old, &selected);
    let mut data = Map::new();
    data.insert("project_id".to_string(), json!(project_id));
    data.insert("selected_workers".to_string(), json!(selected));
    d.event("project.updated", data, None);
    let shown = public(d.view(), ctx.config, ctx.now, project_id, &Value::Object(project));
    Ok(finish(d, json!({"project": shown})))
}

/// `projects.archive` (`POST /api/v1/projects/<id>/delete`): the owner hides a project and withholds it from
/// workers; refused while it has running jobs or unfinished tasks.
pub fn archive(ctx: &mut Ctx<'_>, project_id: &str) -> Result<Decision, Rejection> {
    identifier(Some(&json!(project_id)), "project")?;
    let mut d = Draft::new(ctx, Init::Derived);
    let Some(project) = d.projects.get(project_id).cloned() else {
        return Err(Rejection::NotFound);
    };
    let mut archived = archived_projects(d.view());
    if !archived.contains_key(project_id) {
        if busy(d.view(), project_id) {
            return Err(Rejection::Conflict(
                "Agents are still working on this project; cancel or finish its tasks first".to_string(),
            ));
        }
        let active = d
            .view()
            .nonterminal_runs()
            .iter()
            .filter(|run| {
                run.project() == project_id
                    && !matches!(
                        run.kind.as_deref(),
                        Some("session_history" | "workspace" | "brainstorm")
                    )
            })
            .count();
        if active > 0 {
            let (verb, pronoun, plural) = if active == 1 {
                ("is", "it", "")
            } else {
                ("are", "them", "s")
            };
            return Err(Rejection::Conflict(format!(
                "{active} task{plural} {verb} still in progress in this project; cancel or finish {pronoun} first"
            )));
        }
        let name = project.get("name").cloned().unwrap_or_else(|| json!(project_id));
        archived.insert(
            project_id.to_string(),
            json!({"archived_at": support::v1_timestamp(ctx.now), "name": name}),
        );
        d.set_setting(ARCHIVED_PROJECTS, Value::Object(archived.clone()));
        if let Some(definition) = d.setting_map(MANAGED_PROJECTS).get(project_id) {
            // Workers drop the project from their managed checkouts on the next sync.
            let selected = selected_workers(definition);
            d.grant(project_id, &selected, &[]);
        }
        let mut data = Map::new();
        data.insert("project_id".to_string(), json!(project_id));
        d.event("project.archived", data, None);
    }
    let mut shown = public(d.view(), ctx.config, ctx.now, project_id, &project);
    if let Value::Object(map) = &mut shown {
        map.insert(
            "archived_at".to_string(),
            archived
                .get(project_id)
                .and_then(|a| a.get("archived_at"))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    Ok(finish(d, json!({"project": shown})))
}

/// `projects.restore` (`POST /api/v1/projects/<id>/restore`): brings an archived project back from Trash.
pub fn restore(ctx: &mut Ctx<'_>, project_id: &str) -> Result<Decision, Rejection> {
    identifier(Some(&json!(project_id)), "project")?;
    let mut d = Draft::new(ctx, Init::Derived);
    let mut archived = archived_projects(d.view());
    if archived.remove(project_id).is_some() {
        d.set_setting(ARCHIVED_PROJECTS, Value::Object(archived));
        if let Some(definition) = d.setting_map(MANAGED_PROJECTS).get(project_id) {
            let selected = selected_workers(definition);
            d.grant(project_id, &[], &selected);
        }
        let mut data = Map::new();
        data.insert("project_id".to_string(), json!(project_id));
        d.event("project.restored", data, None);
    }
    let Some(project) = d.projects.get(project_id).cloned() else {
        return Err(Rejection::NotFound);
    };
    let shown = public(d.view(), ctx.config, ctx.now, project_id, &project);
    Ok(finish(d, json!({"project": shown})))
}

/// `POST /api/v1/projects/<id>/directories` (`server.py:352-366`): an exact private history mapping. The cursor of
/// the history poller is reset so the next scan starts over; the shell then wakes the poller.
pub fn add_history_binding(
    ctx: &mut Ctx<'_>,
    project_id: &str,
    body: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    let mut d = Draft::new(ctx, Init::Derived);
    if !d.projects.contains_key(project_id) {
        return Err(invalid("Project is not enrolled"));
    }
    if body.len() != 2 || !body.contains_key("machine") || !body.contains_key("path") {
        return Err(invalid("Directory mapping accepts machine and path only"));
    }
    d.add_history_binding(project_id, &body["machine"], &body["path"])?;
    d.set_setting("session_history:cursor", Value::Null);
    let bindings = d.projects[project_id]
        .get("history_directories")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(finish(d, json!({"bindings": bindings})))
}

/// `projects.record_worker_status` (`swarmhub/projects.py:686-706`): the worker's project enrollment report, on
/// register and heartbeat. Reports about a project the worker is not selected for are ignored, as v1 does, so stale
/// metadata grants no scope. A report that changes nothing but its observation time is not stored again: v1 shows
/// only the status and the reason, and a heartbeat that renews must not grow the journal.
pub fn record_worker_status(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    enrollment: &Value,
) -> Result<Vec<NewEvent>, Rejection> {
    identifier(Some(&json!(worker_id)), "worker id")?;
    let invalid_status = || invalid("Invalid managed project enrollment status");
    let Some(observations) = enrollment.as_object().filter(|o| o.len() <= 100) else {
        return Err(invalid_status());
    };
    let mut d = Draft::new(ctx, Init::File);
    if d.node_map(worker_id)
        .is_some_and(|n| n.get("revoked").is_some_and(truthy))
    {
        return Err(Rejection::Forbidden("Node is revoked".to_string()));
    }
    let definitions = d.setting_map(MANAGED_PROJECTS);
    let stamp = support::v1_timestamp(ctx.now);
    let mut clean = Map::new();
    for (project_id, item) in observations {
        let selected = definitions
            .get(project_id)
            .is_some_and(|p| selected_workers(p).iter().any(|w| w == worker_id));
        if !selected {
            // Enrollment can be removed between a worker poll and heartbeat.
            continue;
        }
        let Some(report) = item
            .as_object()
            .filter(|r| r.keys().all(|k| k == "status" || k == "reason"))
        else {
            return Err(invalid_status());
        };
        let status = match report.get("status").and_then(Value::as_str) {
            Some(s @ ("connecting" | "ready" | "error")) => s,
            _ => return Err(invalid_status()),
        };
        let reason = report.get("reason").cloned().unwrap_or_else(|| json!(""));
        let reason_ok = reason.as_str().is_some_and(|r| {
            r.chars().count() <= 80
                && r.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        });
        if !reason_ok {
            return Err(invalid("Enrollment reason must be a bounded status code"));
        }
        clean.insert(
            project_id.clone(),
            json!({"status": status, "reason": reason, "observed_at": stamp}),
        );
    }
    let key = format!("project_enrollment:{worker_id}");
    let strip = |value: &Value| -> Value {
        let mut value = value.clone();
        if let Value::Object(map) = &mut value {
            for report in map.values_mut() {
                if let Value::Object(r) = report {
                    r.remove("observed_at");
                }
            }
        }
        value
    };
    let fresh = Value::Object(clean);
    if d.setting(&key).as_ref().map(strip) != Some(strip(&fresh)) {
        d.set_setting(&key, fresh);
    }
    Ok(d.into_events())
}

/// A small world for the tests of this package: an in-memory view, a configuration, a fixed clock and counting
/// entropy, with every decision applied back to the view as the writer would.
#[cfg(test)]
pub(crate) mod testing {
    use kordlet_types::{Entropy, Flags, TsUs};
    use serde_json::{Value, json};

    use crate::config::Config;
    use crate::engine::{Actor, Command, Ctx, Decision, Rejection, Submission, decide};
    use crate::entities::node::Node;
    use crate::entities::worker::Worker;
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::reply::Reply;
    use crate::view::{MemView, View};

    pub struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    pub struct Counter(pub u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    /// 2026-11-12T08:30:00Z.
    pub const START: i64 = 1_794_472_200_000_000;

    pub struct World {
        pub view: MemView,
        pub config: Config,
        pub flags: Flags,
        pub entropy: Counter,
        pub now: TsUs,
    }

    impl World {
        pub fn new(config: Value) -> World {
            World {
                view: MemView::new(),
                config: Config::from_v1(&config),
                flags: Flags::none(),
                entropy: Counter(0),
                now: TsUs(START),
            }
        }

        /// A world that also knows the indexes of the session-history entities.
        pub fn with_history_indexes(mut self) -> World {
            for spec in crate::session_history::indexes() {
                self.view.add_index(spec);
            }
            self
        }

        pub fn ctx(&mut self) -> Ctx<'_> {
            Ctx {
                view: &self.view,
                now: self.now,
                config: &self.config,
                flags: &self.flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            }
        }

        pub fn advance(&mut self, seconds: i64) {
            self.now = TsUs(self.now.0 + seconds * 1_000_000);
        }

        /// Decides one command as the owner and folds its events into the view, as the writer does.
        pub fn run(&mut self, command: Command) -> Result<Decision, Rejection> {
            let decision = {
                let mut ctx = self.ctx();
                decide(&mut ctx, Submission::new(command, Actor::new("owner")))?
            };
            self.view.apply_events(&decision.events);
            Ok(decision)
        }

        /// The v1 body a command answers with.
        pub fn answer(&mut self, command: Command) -> Result<Value, Rejection> {
            match self.run(command)?.reply {
                Reply::V1(value) => Ok(value),
                other => panic!("not a v1 reply: {other:?}"),
            }
        }

        /// A registered worker that was last seen now.
        pub fn worker(&mut self, id: &str, projects: &[&str], harnesses: &[&str]) {
            let worker = Worker::from_v1(&json!({"id": id, "machine": "host-a", "projects": projects,
                "harnesses": harnesses, "capacity": 1, "capabilities": []}))
            .expect("a worker");
            self.view.put(&worker);
            self.view.seen.insert(id.to_string(), self.now);
        }

        /// A node row.
        pub fn node(&mut self, doc: Value) {
            self.view.put(&Node::from_v1(&doc).expect("a node"));
        }

        /// The projects a node row lists.
        pub fn node_projects(&self, id: &str) -> Vec<String> {
            self.view
                .node(id)
                .and_then(|n| n.to_v1().get("projects").cloned())
                .map(|p| crate::projects::support::strings(&p))
                .unwrap_or_default()
        }

        pub fn setting(&self, key: &str) -> Option<Value> {
            self.view.setting(key)
        }
    }

    /// Any JSON value of bounded size, with finite numbers.
    pub fn arb_json() -> impl proptest::strategy::Strategy<Value = Value> {
        use proptest::prelude::*;
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(|n| json!(n)),
            (-1.0e12f64..1.0e12).prop_map(|f| json!(f)),
            "(?s).{0,12}".prop_map(Value::String),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map("(?s).{0,6}", inner, 0..4)
                    .prop_map(|m| Value::Object(m.into_iter().collect())),
            ]
        })
    }

    pub fn obj(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().cloned().expect("an object")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::testing::{World, obj};
    use super::*;
    use crate::command::project::Cmd;
    use crate::engine::Command;

    fn meta() -> Value {
        json!({"github_repo": "owner/repo", "name": "repo", "default_branch": "main", "available": true,
            "branches": [{"name": "main", "protected": true}, {"name": "preview", "protected": false}]})
    }

    fn world() -> World {
        let mut world = World::new(json!({"projects": {"fixture": {"authorization": "Fixture"}},
            "worker_tokens": {"one": "p", "two": "p"}, "worker_projects": {"one": ["fixture"], "two": ["fixture"]}}));
        world.worker("one", &["fixture"], &["codex"]);
        world
    }

    fn create_body(fields: Value) -> Map<String, Value> {
        let mut body = obj(json!({"github_repo": "owner/repo", "idempotency_key": "create-1"}));
        body.extend(obj(fields));
        body
    }

    fn create(world: &mut World, fields: Value) -> Result<Value, Rejection> {
        let body = with_github_preview(create_body(fields), meta());
        world.answer(Command::Project(Cmd::Create { body }))
    }

    fn project_id() -> String {
        project_id_for("owner/repo")
    }

    fn bad(text: &str) -> Rejection {
        Rejection::BadRequest(text.to_string())
    }

    #[test]
    fn repo_normalization_rejects_credentials_or_arbitrary_hosts() {
        for value in [
            "https://github.com/owner/repo.git/",
            "git@github.com:owner/repo",
            "github.com/owner/repo",
            "owner/repo.git",
            "https://GitHub.com/owner/repo",
        ] {
            assert_eq!(normalize_repo(&json!(value)), Ok("owner/repo".to_string()), "{value}");
        }
        for value in [
            "git@other.example:owner/repo",
            "https://bad.example/owner/repo",
            "https://user@github.com/owner/repo",
            "https://github.com:443/owner/repo",
            "https://github.com/owner/repo?token=private",
            "https://github.com/owner/repo#frag",
            "owner/..",
            "--owner/repo",
            "owner/repo\n",
            "owner/repo/extra",
            "owner",
        ] {
            assert!(normalize_repo(&json!(value)).is_err(), "{value}");
        }
        assert!(normalize_repo(&json!(7)).is_err());
        assert!(normalize_repo(&json!("a".repeat(241))).is_err());
    }

    #[test]
    fn create_is_verify_only_and_requires_real_checks() {
        let mut world = world();
        let response = create(&mut world, json!({})).expect("created");
        let public = &response["project"];
        assert_eq!(response["created"], json!(true));
        assert_eq!(public["id"], json!(project_id()));
        assert_eq!(public["selected_workers"], json!(["one"]));
        assert_eq!(public["test_command"], json!(""));
        assert_eq!(public["readiness"]["status"], json!("needs_checks"));
        let policy = config::effective_project(&world.view, &world.config, &project_id()).expect("enrolled");
        let policy = policy.to_v1();
        assert_eq!(policy["completion_action"], json!("verify"));
        assert_eq!(policy["merge_policy"], json!("never"));
        assert_eq!(policy["auto_deploy"], json!(false));
        assert_eq!(policy["test_commands"], json!([]));
        assert!(world.node_projects("one").contains(&project_id()));
        assert!(
            world.node_projects("two").is_empty(),
            "an unselected worker gets no grant"
        );
        let allowlists = effective_worker_projects(&world.view, &world.config, world.now);
        assert!(allowlists["one"].contains(&project_id()));
        assert_eq!(allowlists["two"], ["fixture"]);
        assert!(!public.to_string().contains("private"));
        let github = world
            .setting(&format!("github:{}", project_id()))
            .expect("branches kept");
        assert_eq!(github["default_branch"], json!("main"));
    }

    #[test]
    fn create_idempotency_survives_restart_and_a_missing_forge() {
        let mut world = world();
        let first = create(
            &mut world,
            json!({"test_command": "python3 -m unittest discover -s tests -v"}),
        )
        .expect("created");
        // A restart rebuilds everything from the settings; start-up changes nothing.
        let started = world.run(Command::System(crate::command::system::Cmd::Started {
            last_alive: None,
        }));
        assert!(started.is_ok());
        // The replay arrives with no GitHub read at all.
        let body = create_body(json!({"test_command": "python3 -m unittest discover -s tests -v"}));
        let replay = world.answer(Command::Project(Cmd::Create { body })).expect("replayed");
        assert_eq!(first["project"]["id"], replay["project"]["id"]);
        assert_eq!(replay["created"], json!(false));
        let policy = config::effective_project(&world.view, &world.config, &project_id()).expect("enrolled");
        assert_eq!(policy.to_v1()["test_commands"][0][0], json!("@python"));
        let changed = with_github_preview(create_body(json!({"name": "Changed"})), meta());
        assert_eq!(
            world.answer(Command::Project(Cmd::Create { body: changed })),
            Err(Rejection::Conflict(
                "This idempotency key was already used for different project settings".to_string()
            ))
        );
    }

    #[test]
    fn a_client_cannot_enroll_source_paths_credentials_or_publication() {
        let mut world = world();
        for (key, value) in [
            ("root", json!("/private/source")),
            ("github_token_file", json!("/private/key")),
            ("auto_deploy", json!(true)),
            ("merge_enabled", json!(true)),
            ("completion_action", json!("deploy")),
        ] {
            let error = create(&mut world, json!({ key: value })).expect_err(key);
            assert!(matches!(error, Rejection::BadRequest(_)), "{key}");
        }
        assert_eq!(world.setting(MANAGED_PROJECTS), None);
    }

    #[test]
    fn a_client_cannot_supply_the_forge_read_through_the_body() {
        let mut world = world();
        // Sent through the preview command, the reserved key is the shell's: with none, the answer is v1's "no CLI".
        let body =
            obj(json!({"github_repo": "owner/repo", "github_preview": {"available": true, "github_repo": "x/y"}}));
        let answer = world.answer(Command::Project(Cmd::Preview { body })).expect("answered");
        assert_eq!(
            answer["available"],
            json!(true),
            "the facade overwrites the key; a decider trusts it"
        );
        let plain = world
            .answer(Command::Project(Cmd::Preview {
                body: obj(json!({"github_repo": "owner/repo"})),
            }))
            .expect("answered");
        assert_eq!(plain["available"], json!(false));
        assert_eq!(plain["reason"], json!(Unavailable::NO_CLI));
        assert_eq!(plain["branches"], json!([]));
        // The helper replaces whatever a client sent.
        let forged = obj(json!({"github_repo": "owner/repo", "github_preview": {"available": true}}));
        assert_eq!(with_github_preview(forged, meta())["github_preview"], meta());
    }

    #[test]
    fn create_checks_the_github_read_as_preview_does() {
        let identity = "GitHub repository identity changed; use its current owner/repository";
        let repository = "GitHub returned invalid repository metadata";
        let branches = "GitHub returned invalid branch metadata";
        let default = "Repository default branch is absent or empty; create its first commit before connecting";
        let with = |key: &str, value: Value| {
            let mut shown = meta();
            shown[key] = value;
            shown
        };
        for (shown, text) in [
            (with("github_repo", json!("other/thing")), identity),
            (with("github_repo", json!("owner/repo-two")), identity),
            (with("github_repo", json!(7)), repository),
            (with("github_repo", json!("not a repository")), repository),
            (with("default_branch", json!("-main")), repository),
            (with("default_branch", Value::Null), repository),
            (with("default_branch", json!("dev")), default),
            (
                with("branches", json!([{"name": "bad..name", "protected": false}])),
                repository,
            ),
            (with("branches", json!([{"name": "main"}])), branches),
            (
                with("branches", json!([{"name": "main", "protected": "yes"}])),
                branches,
            ),
            (with("branches", json!(["main"])), branches),
            (with("branches", json!("main")), branches),
            (with("branches", json!([])), default),
            (with("name", json!("n".repeat(121))), repository),
            (with("name", json!(7)), repository),
        ] {
            let mut world = world();
            let body = with_github_preview(create_body(json!({})), shown.clone());
            let refused = world.answer(Command::Project(Cmd::Create { body }));
            assert_eq!(refused, Err(bad(text)), "{shown}");
            assert_eq!(world.setting(MANAGED_PROJECTS), None, "{shown}");
        }
    }

    #[test]
    fn create_records_the_checked_read_not_what_the_shell_sent() {
        let mut world = world();
        // GitHub's own casing wins, as in v1; branch rows keep their two fields; the list is bounded.
        let mut rows: Vec<Value> = (0..520)
            .map(|i| json!({"name": format!("branch{i}"), "protected": false, "extra": "ignored"}))
            .collect();
        rows.insert(
            0,
            json!({"name": "main", "protected": true, "commit": {"sha": "ignored"}}),
        );
        let mut shown = meta();
        shown["github_repo"] = json!("Owner/Repo");
        shown["branches"] = Value::Array(rows);
        let body = with_github_preview(create_body(json!({})), shown);
        let response = world.answer(Command::Project(Cmd::Create { body })).expect("created");
        let id = project_id_for("Owner/Repo");
        assert_eq!(response["project"]["id"], json!(id));
        let saved = world.setting(&format!("github:{id}")).expect("saved branch pickers");
        assert_eq!(saved["repo"], json!("Owner/Repo"));
        let listed = saved["branches"].as_array().cloned().unwrap_or_default();
        assert_eq!(listed.len(), 500);
        assert_eq!(listed[0], json!({"name": "main", "protected": true}));
        assert_eq!(listed[1], json!({"name": "branch0", "protected": false}));
        // Without a name of its own in the read, v1's preview falls back to the repository part.
        let mut other = self::world();
        let mut shown = meta();
        if let Some(map) = shown.as_object_mut() {
            map.remove("name");
        }
        let body = with_github_preview(create_body(json!({})), shown);
        let response = other.answer(Command::Project(Cmd::Create { body })).expect("created");
        assert_eq!(response["project"]["name"], json!("repo"));
    }

    #[test]
    fn malformed_worker_or_harness_values_are_validation_errors_and_write_nothing() {
        let mut world = world();
        for fields in [
            json!({"worker_ids": [{}]}),
            json!({"worker_ids": ["unregistered"]}),
            json!({"planner_harness": []}),
            json!({"worker_ids": "one"}),
            json!({"worker_ids": ["one", "one"]}),
            json!({"auto_install_dependencies": "yes"}),
        ] {
            let error = create(&mut world, fields.clone()).expect_err("refused");
            assert!(matches!(error, Rejection::BadRequest(_)), "{fields}");
        }
        assert_eq!(world.setting(MANAGED_PROJECTS), None);
        assert_eq!(
            world.setting(&format!("project_request:{}", sha256_str("create-1"))),
            None
        );
    }

    #[test]
    fn missing_workers_and_a_quoted_command_do_not_fake_readiness() {
        let mut world = world();
        let response = create(
            &mut world,
            json!({"worker_ids": [], "test_command": "npm test -- \"with spaces\""}),
        )
        .expect("created");
        assert_eq!(response["project"]["readiness"]["status"], json!("needs_workers"));
        let policy = config::effective_project(&world.view, &world.config, &project_id()).expect("enrolled");
        assert_eq!(
            policy.to_v1()["test_commands"],
            json!([["npm", "test", "--", "with spaces"]])
        );
    }

    #[test]
    fn the_source_allowlist_is_bounded_with_the_actual_default_first() {
        let mut world = world();
        let mut many: Vec<Value> = (0..150)
            .map(|i| json!({"name": format!("branch{i}"), "protected": false}))
            .collect();
        many.extend(meta()["branches"].as_array().cloned().unwrap_or_default());
        let mut shown = meta();
        shown["branches"] = Value::Array(many);
        let body = with_github_preview(create_body(json!({})), shown);
        world.answer(Command::Project(Cmd::Create { body })).expect("created");
        let policy = config::effective_project(&world.view, &world.config, &project_id()).expect("enrolled");
        let branches = policy.to_v1()["source_sync"]["branches"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(branches[0], json!("main"));
        assert_eq!(branches.len(), 100);
    }

    #[test]
    fn a_selected_workers_manifest_is_bounded_and_a_revoked_worker_gets_none() {
        let mut world = world();
        let public = create(
            &mut world,
            json!({"worker_ids": ["two"], "test_command": "npm test -- \"with space\""}),
        )
        .expect("created");
        let id = public["project"]["id"].as_str().expect("an id").to_string();
        let one = manifests(&world.view, &world.config, "one").expect("manifest");
        assert_eq!(one["projects"], json!([]));
        let two = manifests(&world.view, &world.config, "two").expect("manifest");
        assert_eq!(
            two["projects"][0]["test_commands"],
            json!([["npm", "test", "--", "with space"]])
        );
        assert_eq!(
            two["projects"][0]["source_sync"]["branches"],
            json!(["main", "preview"])
        );
        assert!(!two.to_string().contains("/operator/private"));
        assert_eq!(two["version"].as_str().map(str::len), Some(64));
        assert_eq!(two["projects"][0]["id"], json!(id));
        world.node(json!({"id": "two", "projects": ["fixture", id], "revoked": true, "enabled": false}));
        let started = world.run(Command::System(crate::command::system::Cmd::Started {
            last_alive: None,
        }));
        assert!(started.is_ok());
        assert_eq!(
            world.view.node("two").map(|n| n.to_v1()["revoked"].clone()),
            Some(json!(true))
        );
        assert_eq!(
            manifests(&world.view, &world.config, "two"),
            Err(Rejection::Forbidden("Worker is not enrolled".to_string()))
        );
        let listed = list(&world.view, &world.config, world.now, false);
        assert_eq!(listed["projects"].as_array().map(Vec::len), Some(2));
        let managed = listed["projects"]
            .as_array()
            .and_then(|a| a.iter().find(|p| p["managed"] == json!(true)))
            .cloned()
            .expect("the managed project");
        assert_eq!(managed["readiness"]["status"], json!("needs_workers"));
    }

    #[test]
    fn edit_replaces_only_managed_grants_and_is_gated_during_jobs() {
        let mut world = world();
        let id = create(&mut world, json!({"test_command": "npm test"})).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let edit = json!({"worker_ids": ["two"], "name": "Edited", "idempotency_key": "edit-1"});
        let command = |body: Value| {
            Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: obj(body),
            })
        };
        world.answer(command(edit.clone())).expect("edited");
        assert_eq!(world.node_projects("one"), ["fixture"]);
        let mut two = world.node_projects("two");
        two.sort();
        let mut expected = vec!["fixture".to_string(), id.clone()];
        expected.sort();
        assert_eq!(two, expected);
        let allowlists = effective_worker_projects(&world.view, &world.config, world.now);
        assert_eq!(allowlists["one"], ["fixture"]);
        let replay = world.answer(command(edit)).expect("replayed");
        assert_eq!(replay["project"]["name"], json!("Edited"));
        let running = crate::entities::step::Step::from_v1(
            &json!({"id": "job", "run_id": "run", "project": id, "status": "running"}),
        )
        .expect("a step");
        world.view.put(&running);
        assert_eq!(
            world.answer(command(json!({"test_command": "cargo test"}))),
            Err(Rejection::Conflict(
                "Wait for this project's active jobs to finish before editing its setup".to_string()
            ))
        );
        // Publication policy changes nothing a running step uses.
        assert!(world.answer(command(json!({"direct_push": true}))).is_ok());
        // Nor do step time limits: a step keeps the limit it was created with.
        assert!(world.answer(command(json!({"timeout_s": 3600}))).is_ok());
        assert_eq!(
            world.answer(Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: obj(json!({"github_repo": "another/repo"}))
            })),
            Err(bad(
                "Edit accepts project settings and enrolled publication policy; repository identity and private commands are immutable"
            ))
        );
    }

    // omp and Paseo are selectable: as the lead (which then joins the allowed agents) or in the allowed list. A
    // Codex or Claude lead leaves the default list as it was.
    #[test]
    fn a_managed_project_may_lead_with_or_allow_omp_and_paseo() {
        let mut world = world();
        let created = create(&mut world, json!({"planner_harness": "paseo"})).expect("created");
        assert_eq!(created["project"]["planner_harness"], json!("paseo"));
        assert_eq!(
            created["project"]["allowed_harnesses"],
            json!(["codex", "claude", "paseo"])
        );
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        let update = |world: &mut World, body: Value| {
            world.answer(Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: obj(body),
            }))
        };
        let edited = update(&mut world, json!({"planner_harness": "codex"})).expect("edited");
        assert_eq!(
            edited["project"]["allowed_harnesses"],
            json!(["codex", "claude", "paseo"])
        );
        let edited = update(&mut world, json!({"allowed_harnesses": ["omp", "codex"]})).expect("edited");
        assert_eq!(edited["project"]["allowed_harnesses"], json!(["omp", "codex"]));
        let edited = update(&mut world, json!({"planner_harness": "paseo"})).expect("edited");
        assert_eq!(edited["project"]["allowed_harnesses"], json!(["omp", "codex", "paseo"]));
        let definitions = world.setting(MANAGED_PROJECTS).expect("definitions");
        assert_eq!(definitions[&id]["review_harness"], json!("paseo"));
        for (body, error) in [
            (
                json!({"allowed_harnesses": ["codex"]}),
                "The lead agent must be one of the allowed agents",
            ),
            (
                json!({"allowed_harnesses": []}),
                "Allow one or more of Codex, Claude, OMP and Paseo",
            ),
            (
                json!({"allowed_harnesses": ["gemini"]}),
                "Allow one or more of Codex, Claude, OMP and Paseo",
            ),
            (
                json!({"allowed_harnesses": ["omp", "omp"]}),
                "Allow one or more of Codex, Claude, OMP and Paseo",
            ),
            (json!({"planner_harness": "gemini"}), LEAD_ERROR),
        ] {
            assert_eq!(update(&mut world, body.clone()), Err(bad(error)), "{body}");
        }
        // A Claude lead on a new project keeps v1's list.
        let mut fresh = self::world();
        let created = create(&mut fresh, json!({"planner_harness": "claude"})).expect("created");
        assert_eq!(created["project"]["allowed_harnesses"], json!(["codex", "claude"]));
        assert_eq!(
            create(
                &mut self::world(),
                json!({"planner_harness": "omp", "allowed_harnesses": ["paseo"]})
            ),
            Err(bad("The lead agent must be one of the allowed agents"))
        );
    }

    // Without a lead, Codex leads unless the owner allowed agents without it: then the first of them does.
    #[test]
    fn a_project_without_a_lead_is_led_by_codex_or_its_first_allowed_agent() {
        for (allowed, lead) in [
            (json!(["omp", "paseo"]), "omp"),
            (json!(["paseo"]), "paseo"),
            (json!(["claude", "codex"]), "codex"),
            (json!(["claude"]), "claude"),
        ] {
            let created = create(&mut world(), json!({"allowed_harnesses": allowed.clone()})).expect("created");
            assert_eq!(created["project"]["planner_harness"], json!(lead), "{allowed}");
            assert_eq!(created["project"]["allowed_harnesses"], allowed);
        }
        let created = create(&mut world(), json!({})).expect("created");
        assert_eq!(created["project"]["planner_harness"], json!("codex"));
        assert_eq!(created["project"]["allowed_harnesses"], json!(["codex", "claude"]));
    }

    // A worker is ready for a project only with an agent the project allows: a Paseo-only project is not ready on a
    // Codex machine, and an omp-only machine does not make a Codex and Claude project ready.
    #[test]
    fn readiness_counts_only_the_agents_the_project_allows() {
        let readiness = |world: &World, id: &str| {
            list(&world.view, &world.config, world.now, false)["projects"]
                .as_array()
                .and_then(|a| a.iter().find(|p| p["id"] == json!(id)).cloned())
                .map(|p| p["readiness"].clone())
                .expect("listed")
        };
        let mut world = world();
        let id = create(
            &mut world,
            json!({"test_command": "npm test", "allowed_harnesses": ["paseo"]}),
        )
        .expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        world.worker("one", &["fixture", &id], &["codex"]);
        let shown = readiness(&world, &id);
        assert_eq!(shown["status"], json!("connecting"));
        assert_eq!(
            shown["message"],
            json!(
                "No selected worker runs an agent this project allows (Paseo); start one there or allow another agent in Edit project"
            )
        );
        world.worker("one", &["fixture", &id], &["codex", "paseo"]);
        assert_eq!(readiness(&world, &id)["status"], json!("ready"));
        let mut world = self::world();
        let id = create(&mut world, json!({"test_command": "npm test"})).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        world.worker("one", &["fixture", &id], &["omp"]);
        assert_eq!(readiness(&world, &id)["status"], json!("connecting"));
        world.worker("one", &["fixture", &id], &["omp", "claude"]);
        assert_eq!(readiness(&world, &id)["status"], json!("ready"));
    }

    #[test]
    fn readiness_needs_an_advertised_fresh_worker_and_a_safe_status() {
        let mut world = world();
        let id = create(&mut world, json!({"test_command": "npm test"})).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let status = |world: &mut World| {
            list(&world.view, &world.config, world.now, false)["projects"]
                .as_array()
                .and_then(|a| a.iter().find(|p| p["id"] == json!(id)).cloned())
                .map(|p| p["readiness"]["status"].clone())
        };
        let record = |world: &mut World, worker: &str, report: Value| {
            let mut ctx = world.ctx();
            let events = record_worker_status(&mut ctx, worker, &report)?;
            world.view.apply_events(&events);
            Ok::<_, Rejection>(events)
        };
        record(
            &mut world,
            "one",
            json!({ id.clone(): {"status": "error", "reason": "github_access"} }),
        )
        .expect("recorded");
        assert_eq!(status(&mut world), Some(json!("connecting")));
        // A report from a worker the project is not selected for is ignored: it grants no scope.
        let events = record(&mut world, "two", json!({ id.clone(): {"status": "ready"} })).expect("ignored");
        assert_eq!(world.setting("project_enrollment:two"), Some(json!({})));
        assert_eq!(events.len(), 1);
        for report in [
            json!({ id.clone(): {"status": "error", "reason": "private error token=secret"} }),
            json!({ id.clone(): {"status": "broken"} }),
            json!({ id.clone(): {"status": "ready", "extra": 1} }),
            json!([]),
        ] {
            assert!(record(&mut world, "one", report.clone()).is_err(), "{report}");
        }
        // The worker advertises the project: ready. Stale: connecting again.
        world.worker("one", &["fixture", &id], &["codex"]);
        assert_eq!(status(&mut world), Some(json!("ready")));
        world.advance(60);
        assert_eq!(status(&mut world), Some(json!("connecting")));
        world.node(json!({"id": "one", "projects": ["fixture", id], "revoked": true}));
        assert_eq!(
            record(&mut world, "one", json!({})),
            Err(Rejection::Forbidden("Node is revoked".to_string()))
        );
    }

    #[test]
    fn an_unchanged_enrollment_report_writes_nothing_again() {
        let mut world = world();
        let id = create(&mut world, json!({})).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let record = |world: &mut World| {
            let mut ctx = world.ctx();
            let events =
                record_worker_status(&mut ctx, "one", &json!({ id.clone(): {"status": "ready"} })).expect("ok");
            world.view.apply_events(&events);
            events.len()
        };
        assert_eq!(record(&mut world), 1);
        world.advance(5);
        assert_eq!(record(&mut world), 0, "only the observation time would change");
    }

    #[test]
    fn the_fixture_is_identified_and_not_owner_editable() {
        let mut world = world();
        let listed = list(&world.view, &world.config, world.now, false);
        let fixture = &listed["projects"][0];
        assert_eq!(fixture["managed"], json!(false));
        assert_eq!(fixture["kind"], json!("fixture"));
        assert!(
            fixture["readiness"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Add project")
        );
        let error = world
            .answer(Command::Project(Cmd::Update {
                project_id: "fixture".into(),
                body: obj(json!({"name": "Changed"})),
            }))
            .expect_err("refused");
        assert_eq!(error, bad("Only owner-managed GitHub projects can be edited here"));
    }

    #[test]
    fn a_failed_preview_prevents_a_durable_unverified_project() {
        let mut world = world();
        let body = with_github_preview(
            create_body(json!({})),
            json!({"available": false, "reason": "Existing login unavailable"}),
        );
        assert_eq!(
            world.answer(Command::Project(Cmd::Create { body })),
            Err(bad("Existing login unavailable"))
        );
        assert_eq!(world.setting(MANAGED_PROJECTS), None);
        // With no read at all the answer is v1's "no CLI" one.
        let none = world.answer(Command::Project(Cmd::Create {
            body: create_body(json!({})),
        }));
        assert_eq!(none, Err(bad(Unavailable::NO_CLI)));
    }

    fn reads(values: Vec<Result<Value, Unavailable>>) -> impl FnMut(&str) -> Result<Value, Unavailable> {
        let mut values = values.into_iter();
        move |_path: &str| {
            values
                .next()
                .unwrap_or(Err(Unavailable(Unavailable::UNREADABLE.into())))
        }
    }

    #[test]
    fn preview_reads_real_metadata_and_a_manifest_suggestion_without_executing() {
        let package = "eyJzY3JpcHRzIjogeyJ0ZXN0IjogInZpdGVzdCBydW4ifX0=";
        let mut paths: Vec<String> = Vec::new();
        let mut script = reads(vec![
            Ok(json!({"full_name": "owner/repo", "name": "repo", "default_branch": "preview"})),
            Ok(json!([{"name": "preview", "protected": false}])),
            Ok(json!([{"name": "package.json", "type": "file"}])),
            Ok(json!({"encoding": "base64", "content": package})),
        ]);
        let mut read = |path: &str| {
            paths.push(path.to_string());
            script(path)
        };
        let result =
            preview_with(&obj(json!({"github_repo": "https://github.com/owner/repo"})), &mut read).expect("preview");
        assert_eq!(result["available"], json!(true));
        assert_eq!(result["default_branch"], json!("preview"));
        assert_eq!(result["suggested_test_command"], json!("npm test"));
        assert_eq!(result["branches"], json!([{"name": "preview", "protected": false}]));
        assert_eq!(paths[0], "repos/owner/repo");
        assert_eq!(paths[1], "repos/owner/repo/branches?per_page=100&page=1");
        assert_eq!(paths[2], "repos/owner/repo/contents/?ref=preview");
        assert_eq!(paths[3], "repos/owner/repo/contents/package.json?ref=preview");
    }

    #[test]
    fn a_failed_read_is_actionable_without_private_output_or_a_synthetic_branch() {
        let mut read = reads(vec![Err(Unavailable(Unavailable::READ_FAILED.into()))]);
        let result = preview_with(&obj(json!({"github_repo": "owner/repo"})), &mut read).expect("preview");
        assert_eq!(result["available"], json!(false));
        assert_eq!(result["branches"], json!([]));
        assert!(
            result["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("existing gh login")
        );
        assert_eq!(result["name"], json!("repo"));
        assert!(preview_with(&obj(json!({"github_repo": "owner/repo", "x": 1})), &mut reads(vec![])).is_err());
    }

    #[test]
    fn a_moved_repository_or_invalid_protection_never_becomes_an_enrollment() {
        for script in [
            vec![Ok(json!({"full_name": "other/repo", "default_branch": "main"}))],
            vec![
                Ok(json!({"full_name": "owner/repo", "default_branch": "main"})),
                Ok(json!([{"name": "main", "protected": "false"}])),
            ],
            vec![
                Ok(json!({"full_name": "owner/repo", "default_branch": "main"})),
                Ok(json!([{"name": "other", "protected": false}])),
            ],
            vec![Ok(json!({"full_name": "owner/repo", "default_branch": "../bad"}))],
        ] {
            let result = preview_with(&obj(json!({"github_repo": "owner/repo"})), &mut reads(script)).expect("preview");
            assert_eq!(result["available"], json!(false));
        }
    }

    #[test]
    fn case_folding_is_the_full_unicode_folding_python_does() {
        for (text, folded) in [
            ("Straße", "strasse"),
            ("STRASSE", "strasse"),
            ("ſomething", "something"),
            ("ΑΣ", "ασ"),
            ("ς", "σ"),
            ("ﬁle", "file"),
            ("\u{212a}", "k"),
            ("İ", "i\u{307}"),
            ("ǰ", "j\u{30c}"),
            ("Demo/Repo", "demo/repo"),
        ] {
            assert_eq!(support::casefold(text), folded, "{text}");
        }
        // The binary search needs the table sorted, and a character in it folds to something else than itself only
        // where Python's lower case would not.
        assert!(
            support::CASEFOLD_EXCEPTIONS
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0)
        );
    }

    #[test]
    fn timestamps_are_read_as_v1_reads_them() {
        let at = |text: &str| support::parse_iso(text).map(support::v1_timestamp);
        assert_eq!(at("2026-01-02T03:04:05Z").as_deref(), Some("2026-01-02T03:04:05+00:00"));
        assert_eq!(
            at("2026-01-02T03:04:05.5+05:30").as_deref(),
            Some("2026-01-01T21:34:05.500000+00:00")
        );
        for refused in [
            " 2026-01-02T03:04:05Z",
            "2026-01-02T03:04:05Z ",
            "2026-01-02T03:04:05z",
            "2026-01-02T03:04:05",
            "2026-13-02T03:04:05Z",
            "",
        ] {
            assert_eq!(at(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn base64_and_shlex_follow_python() {
        assert_eq!(b64decode("YWJj"), Some(b"abc".to_vec()));
        assert_eq!(b64decode("YW\nJjZA=="), Some(b"abcd".to_vec()));
        assert_eq!(b64decode("YQ=="), Some(b"a".to_vec()));
        assert_eq!(b64decode("YQ"), None);
        assert_eq!(
            shlex_split("a \"b c\" 'd e' f\\ g"),
            Ok(vec!["a".into(), "b c".into(), "d e".into(), "f g".into()])
        );
        assert_eq!(shlex_split("printf '$HOME'"), Ok(vec!["printf".into(), "$HOME".into()]));
        assert_eq!(
            shlex_split("\"a\\\"b\" \"c\\d\""),
            Ok(vec!["a\"b".into(), "c\\d".into()])
        );
        assert_eq!(shlex_split("''"), Ok(vec![String::new()]));
        assert!(shlex_split("'broken").is_err());
        assert!(shlex_split("trailing\\").is_err());
        assert_eq!(quote("main/feat x"), "main%2Ffeat%20x");
    }
}

#[cfg(test)]
mod catalog_tests {
    use serde_json::json;

    use super::testing::{World, obj};
    use super::*;
    use crate::command::project::Cmd;
    use crate::engine::Command;

    const DIR: &str = "/home/user/research";

    fn world() -> World {
        let mut world = World::new(json!({
            "projects": {"fixture": {"authorization": "Separate fixture"}},
            "worker_tokens": {"answer": "p", "other": "p", "revoked": "p"},
            "worker_projects": {"answer": ["fixture"], "other": ["fixture"], "revoked": ["fixture"]},
            "session_history": {"answer_workers": ["answer", "revoked", "unknown"]}}));
        world.node(json!({"id": "revoked", "projects": ["fixture"], "revoked": true, "enabled": false}));
        world
    }

    fn entry(changes: Value) -> Value {
        let mut value = json!({"source_id": "codex-project-a", "name": "Research", "machine": "host-a", "path": DIR});
        if let (Some(base), Some(extra)) = (value.as_object_mut(), changes.as_object()) {
            base.extend(extra.clone());
        }
        value
    }

    fn import(world: &mut World, entries: Vec<Value>, key: Option<&str>) -> Result<Value, Rejection> {
        let mut body = obj(json!({ "entries": entries }));
        if let Some(key) = key {
            body.insert("idempotency_key".to_string(), json!(key));
        }
        world.answer(Command::Project(Cmd::Import { body }))
    }

    fn policy(world: &World, id: &str) -> Value {
        config::effective_project(&world.view, &world.config, id)
            .expect("enrolled")
            .to_v1()
    }

    #[test]
    fn an_import_is_history_only_without_jobs_or_source_provisioning() {
        let mut world = world();
        let response = import(&mut world, vec![entry(json!({}))], None).expect("imported");
        assert_eq!(response["imported"], json!(1));
        let public = &response["projects"][0];
        assert_eq!(public["catalog"], json!(true));
        assert_eq!(public["history_only"], json!(true));
        assert_eq!(public["managed"], json!(false));
        assert_eq!(public["kind"], json!("catalog"));
        assert_eq!(public["readiness"]["status"], json!("needs_source"));
        assert!(
            public["readiness"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("History ready")
        );
        assert!(!public.to_string().contains("/home/user"));
        let id = public["id"].as_str().expect("an id").to_string();
        assert!(id.starts_with("catalog-"));
        let definition = policy(&world, &id);
        assert_eq!(definition["completion_action"], json!("verify"));
        assert_eq!(definition["merge_policy"], json!("never"));
        for key in ["test_commands", "deploy_commands", "merge_commands"] {
            assert_eq!(definition[key], json!([]), "{key}");
        }
        assert_eq!(definition["auto_deploy"], json!(false));
        assert!(world.view.queued_steps().is_empty() && world.view.nonterminal_runs().is_empty());
        assert_eq!(
            manifests(&world.view, &world.config, "answer").expect("manifest")["projects"],
            json!([])
        );
    }

    #[test]
    fn a_mixed_local_then_repository_batch_handles_nullable_remotes() {
        let mut world = world();
        let batch = || {
            vec![
                entry(json!({})),
                entry(
                    json!({"source_id": "repository", "name": "Repository", "path": "/home/user/repository",
                    "github_repo": "owner/repository"}),
                ),
            ]
        };
        assert_eq!(
            import(&mut world, batch(), None).expect("imported")["imported"],
            json!(2)
        );
        assert_eq!(
            import(&mut world, batch(), None).expect("replayed")["imported"],
            json!(0)
        );
    }

    #[test]
    fn restart_dedup_and_idempotency_preserve_the_exact_directory() {
        let mut world = world();
        let response = import(&mut world, vec![entry(json!({}))], Some("import-a")).expect("imported");
        let id = response["projects"][0]["id"].as_str().expect("an id").to_string();
        assert_eq!(
            policy(&world, &id)["history_directories"],
            json!([{"machine": "host-a", "path": DIR, "subtree": false}])
        );
        let scopes = world.setting("history_worker_projects").expect("scopes");
        assert!(scopes["answer"].as_array().is_some_and(|a| a.contains(&json!(id))));
        let allowlists = effective_worker_projects(&world.view, &world.config, world.now);
        assert!(
            !allowlists["answer"].contains(&id),
            "a history binding grants no execution"
        );
        assert_eq!(
            import(&mut world, vec![entry(json!({}))], Some("import-a")).expect("replayed"),
            response
        );
        let repeated = import(&mut world, vec![entry(json!({}))], None).expect("repeated");
        assert_eq!(repeated["imported"], json!(0));
        assert_eq!(repeated["projects"][0]["id"], json!(id));
        assert_eq!(
            import(&mut world, vec![entry(json!({"name": "Changed"}))], Some("import-a")),
            Err(Rejection::Conflict(
                "Catalog idempotency key was already used with different entries".to_string()
            ))
        );
    }

    #[test]
    fn the_catalog_digest_is_the_one_v1_writes() {
        let mut world = world();
        import(&mut world, vec![entry(json!({}))], Some("k")).expect("imported");
        let saved = world
            .setting(&format!("catalog_request:{}", sha256_str("k")))
            .expect("a receipt");
        assert_eq!(
            saved["digest"],
            json!("b9520cc3ecc06a97b13be987f0e1e91a81bd6750ee02da1ce1067495db25d675")
        );
    }

    #[test]
    fn only_explicit_existing_non_revoked_history_workers_receive_grants() {
        let mut world = world();
        let id = import(&mut world, vec![entry(json!({}))], None).expect("imported")["projects"][0]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let scopes = world.setting("history_worker_projects").expect("scopes");
        assert_eq!(scopes, json!({"answer": [id.clone()]}));
        assert!(
            world.view.node("answer").is_none(),
            "no node row is created for a history grant"
        );
        assert!(world.view.node("unknown").is_none());
        assert_eq!(world.node_projects("revoked"), ["fixture"]);
        let allowlists = effective_worker_projects(&world.view, &world.config, world.now);
        assert!(!allowlists["other"].contains(&id));
    }

    #[test]
    fn a_managed_project_is_reused_by_repository_and_name_while_another_stays_distinct() {
        let mut world = world();
        let preview = json!({"available": true, "github_repo": "owner/gadget", "name": "Gadget", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}]});
        let body = with_github_preview(
            obj(
                json!({"github_repo": "owner/gadget", "name": "Gadget", "test_command": "npm test", "worker_ids": ["other"],
                "idempotency_key": "managed"}),
            ),
            preview,
        );
        let managed = world.answer(Command::Project(Cmd::Create { body })).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let response = import(
            &mut world,
            vec![
                entry(json!({"name": "Gadget", "github_repo": "owner/gadget"})),
                entry(
                    json!({"source_id": "codex-tablet", "name": "Gadget Tablet", "path": "/home/user/gadget-tablet",
                    "github_repo": "owner/gadget"}),
                ),
            ],
            None,
        )
        .expect("imported");
        assert_eq!(response["reused"], json!(1));
        assert_eq!(response["imported"], json!(1));
        assert_eq!(response["projects"][0]["id"], json!(managed));
        assert_ne!(response["projects"][1]["id"], json!(managed));
        assert_eq!(response["projects"][1]["history_only"], json!(true));
        assert_eq!(policy(&world, &managed)["test_commands"], json!([["npm", "test"]]));
        let allowlists = effective_worker_projects(&world.view, &world.config, world.now);
        assert!(
            !allowlists["answer"].contains(&managed),
            "A history binding must not expand code execution workers"
        );
        assert!(
            world.setting("history_worker_projects").expect("scopes")["answer"]
                .as_array()
                .is_some_and(|a| a.contains(&json!(managed)))
        );
        world
            .answer(Command::Project(Cmd::Update {
                project_id: managed.clone(),
                body: obj(json!({"test_command": "cargo test"})),
            }))
            .expect("edited");
        world
            .answer(Command::Project(Cmd::AddHistoryBinding {
                project_id: managed.clone(),
                body: obj(json!({"machine": "ubuntu", "path": "/home/user/gadget"})),
            }))
            .expect("bound");
        let after = policy(&world, &managed);
        assert_eq!(after["test_commands"], json!([["cargo", "test"]]));
        assert_eq!(after["history_directories"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn a_directory_alias_and_source_name_updates_preserve_project_identity() {
        let mut world = world();
        let first = import(&mut world, vec![entry(json!({}))], None).expect("imported")["projects"][0]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let alias = import(
            &mut world,
            vec![entry(json!({"source_id": "alias", "path": format!("{DIR}/")}))],
            None,
        )
        .expect("aliased");
        assert_eq!(alias["projects"][0]["id"], json!(first));
        assert_eq!(alias["reused"], json!(1));
        let changed = import(
            &mut world,
            vec![entry(
                json!({"name": "Renamed", "machine": "ubuntu", "path": "/home/user/Research"}),
            )],
            None,
        )
        .expect("renamed");
        assert_eq!(changed["projects"][0]["id"], json!(first));
        assert_eq!(changed["projects"][0]["name"], json!("Renamed"));
        assert_eq!(changed["updated"], json!(1));
        assert_eq!(
            policy(&world, &first)["history_directories"].as_array().map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn windows_bindings_are_portable_absolute_and_case_insensitive_for_dedup() {
        let mut world = world();
        let response = import(
            &mut world,
            vec![entry(
                json!({"machine": "win-1", "path": "C:\\Users\\user\\Development\\Project"}),
            )],
            None,
        )
        .expect("imported");
        let id = response["projects"][0]["id"].as_str().expect("an id").to_string();
        let bind = |world: &mut World, machine: &str, path: &str| {
            world.answer(Command::Project(Cmd::AddHistoryBinding {
                project_id: id.clone(),
                body: obj(json!({"machine": machine, "path": path})),
            }))
        };
        bind(&mut world, "win-1", "c:/users/user/development/project/").expect("bound");
        assert_eq!(
            policy(&world, &id)["history_directories"].as_array().map(Vec::len),
            Some(1)
        );
        bind(&mut world, "host-a", "/home/user/project").expect("bound");
        assert_eq!(
            policy(&world, &id)["history_directories"].as_array().map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn relative_uri_device_credential_and_traversal_paths_are_rejected() {
        let mut world = world();
        for path in [
            "relative/project",
            "C:relative",
            "/a/../b",
            "/a/./b",
            "C:\\a\\..\\b",
            "/",
            "C:\\",
            "https://user:password@example.invalid/project",
            "file:///private/source",
            "\\\\?\\C:\\source",
            "\\\\user:password@host\\share\\folder",
            "/a\ncommand",
        ] {
            let error = import(&mut world, vec![entry(json!({ "path": path }))], None).expect_err(path);
            assert!(matches!(error, Rejection::BadRequest(_)), "{path}");
        }
        assert_eq!(world.setting(PROJECT_CATALOG), None);
    }

    #[test]
    fn the_strict_schema_rejects_escalation_and_the_catalog_edit_endpoint() {
        let mut world = world();
        for fields in [
            json!({"auto_deploy": true}),
            json!({"root": "/private/source"}),
            json!({"github_token_file": "/private/key"}),
            json!({"test_commands": [["run"]]}),
            json!({"subtree": true}),
        ] {
            let error = import(&mut world, vec![entry(fields.clone())], None).expect_err("refused");
            assert!(matches!(error, Rejection::BadRequest(_)), "{fields}");
        }
        let id = import(&mut world, vec![entry(json!({}))], None).expect("imported")["projects"][0]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let edit = world.answer(Command::Project(Cmd::Update {
            project_id: id,
            body: obj(json!({"test_command": "publish"})),
        }));
        assert!(matches!(edit, Err(Rejection::BadRequest(_))));
        assert!(
            import(
                &mut world,
                vec![entry(json!({"source_id": "https://private.example/key"}))],
                None
            )
            .is_err()
        );
        let many: Vec<Value> = (0..101)
            .map(|i| entry(json!({"source_id": format!("source-{i}")})))
            .collect();
        assert!(import(&mut world, many, None).is_err());
        assert!(
            import(&mut world, vec![entry(json!({})), entry(json!({}))], None).is_err(),
            "duplicate source ids"
        );
    }

    #[test]
    fn a_changed_source_repository_is_a_conflict_and_the_whole_batch_rolls_back() {
        let mut world = world();
        let original =
            import(&mut world, vec![entry(json!({"github_repo": "owner/repo"}))], None).expect("imported")["projects"]
                [0]["id"]
                .as_str()
                .expect("an id")
                .to_string();
        let before = (
            world.setting(PROJECT_CATALOG),
            world.setting("history_worker_projects"),
            world.setting(PROJECT_CATALOG_SOURCES),
        );
        let batch = vec![
            entry(json!({"source_id": "new-source", "name": "New", "path": "/home/user/different"})),
            entry(json!({"github_repo": "different/repo"})),
        ];
        assert_eq!(
            import(&mut world, batch, None),
            Err(Rejection::Conflict(
                "Catalog source repository changed; review a separate project mapping".to_string()
            ))
        );
        let after = (
            world.setting(PROJECT_CATALOG),
            world.setting("history_worker_projects"),
            world.setting(PROJECT_CATALOG_SOURCES),
        );
        assert_eq!(before, after);
        let catalog = world
            .setting(PROJECT_CATALOG)
            .and_then(|c| c.as_object().cloned())
            .unwrap_or_default();
        assert_eq!(catalog.keys().cloned().collect::<Vec<_>>(), [original]);
    }

    #[test]
    fn binding_an_operator_project_changes_no_policy() {
        let mut world = world();
        let before = policy(&world, "fixture");
        world
            .answer(Command::Project(Cmd::AddHistoryBinding {
                project_id: "fixture".to_string(),
                body: obj(json!({"machine": "host-a", "path": "/home/user/fixture"})),
            }))
            .expect("bound");
        let after = policy(&world, "fixture");
        let mut stripped = after.as_object().cloned().unwrap_or_default();
        stripped.remove("history_directories");
        assert_eq!(Value::Object(stripped), before);
        assert_eq!(
            after["history_directories"],
            json!([{"machine": "host-a", "path": "/home/user/fixture", "subtree": false}])
        );
        // The route resets the history poller's cursor.
        assert_eq!(world.setting("session_history:cursor"), Some(Value::Null));
    }

    #[test]
    fn a_history_binding_is_checked_as_the_route_checks_it() {
        let mut world = world();
        let bind = |world: &mut World, id: &str, body: Value| {
            world.answer(Command::Project(Cmd::AddHistoryBinding {
                project_id: id.to_string(),
                body: obj(body),
            }))
        };
        assert_eq!(
            bind(&mut world, "nope", json!({"machine": "m", "path": "/p/q"})),
            Err(Rejection::BadRequest("Project is not enrolled".into()))
        );
        for body in [
            json!({"machine": "m"}),
            json!({"machine": "m", "path": "/p/q", "x": 1}),
            json!({}),
        ] {
            assert_eq!(
                bind(&mut world, "fixture", body),
                Err(Rejection::BadRequest(
                    "Directory mapping accepts machine and path only".into()
                ))
            );
        }
        let shown = bind(&mut world, "fixture", json!({"machine": "m", "path": "/p/q"})).expect("bound");
        assert_eq!(
            shown,
            json!({"bindings": [{"machine": "m", "path": "/p/q", "subtree": false}]})
        );
        for _ in 0..99 {
            // The limit is 100 per project.
            let n = world.now.0;
            world.now.0 = n + 1;
            let path = format!("/p/{n}");
            bind(&mut world, "fixture", json!({"machine": "m", "path": path})).expect("bound");
        }
        assert_eq!(
            bind(&mut world, "fixture", json!({"machine": "m", "path": "/p/one-more"})),
            Err(Rejection::BadRequest(
                "History directory limit reached for this project".into()
            ))
        );
    }

    #[test]
    fn start_up_refuses_an_id_that_collides_with_an_operator_policy() {
        let mut world = World::new(json!({"projects": {"clash": {"authorization": "Operator"}}}));
        world
            .view
            .put_setting(MANAGED_PROJECTS, json!({"clash": {"managed": true}}));
        let mut ctx = world.ctx();
        assert_eq!(
            initialize(&mut ctx),
            Err(Rejection::BadRequest(
                "Managed project ID conflicts with operator configuration".into()
            ))
        );
        let mut world = World::new(json!({"projects": {"clash": {"authorization": "Operator"}}}));
        world
            .view
            .put_setting(PROJECT_CATALOG, json!({"clash": {"catalog": true}}));
        let mut ctx = world.ctx();
        assert_eq!(
            initialize(&mut ctx),
            Err(Rejection::BadRequest(
                "Catalog project ID conflicts with operator configuration".into()
            ))
        );
        // A configured project that is itself marked managed is not a conflict.
        let mut world = World::new(json!({"projects": {"clash": {"authorization": "Operator", "managed": true}}}));
        world
            .view
            .put_setting(MANAGED_PROJECTS, json!({"clash": {"managed": true}}));
        let mut ctx = world.ctx();
        assert!(initialize(&mut ctx).is_ok());
    }

    #[test]
    fn start_up_cleans_kordlets_own_workspaces_from_the_bindings() {
        let mut world = World::new(json!({"projects": {"demo": {"authorization": "Demo"}}}));
        world.view.put_setting(
            PROJECT_HISTORY_BINDINGS,
            json!({"demo": [{"machine": "host-a", "path": "/home/user/demo", "subtree": false},
                {"machine": "host-a", "path": "/home/user/.config/kordlet/worker-state/job-1", "subtree": false}]}),
        );
        let mut ctx = world.ctx();
        let events = initialize(&mut ctx).expect("started");
        world.view.apply_events(&events);
        assert_eq!(
            world.setting(PROJECT_HISTORY_BINDINGS),
            Some(json!({"demo": [{"machine": "host-a", "path": "/home/user/demo", "subtree": false}]}))
        );
    }

    #[test]
    fn a_legacy_managed_definition_gets_its_evidence_default_durably() {
        let mut world = World::new(json!({"projects": {}, "worker_tokens": {"one": "p"}}));
        world.worker("one", &[], &["codex"]);
        let preview = json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}]});
        let body = with_github_preview(
            obj(json!({"github_repo": "owner/repo", "idempotency_key": "k"})),
            preview,
        );
        let id = world.answer(Command::Project(Cmd::Create { body })).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let mut definitions = world
            .setting(MANAGED_PROJECTS)
            .and_then(|d| d.as_object().cloned())
            .expect("definitions");
        if let Some(Value::Object(project)) = definitions.get_mut(&id) {
            project.remove("evidence_globs");
        }
        world.view.put_setting(MANAGED_PROJECTS, Value::Object(definitions));
        let started = world.run(Command::System(crate::command::system::Cmd::Started {
            last_alive: None,
        }));
        assert!(started.is_ok());
        assert_eq!(
            world.setting(MANAGED_PROJECTS).expect("definitions")[&id]["evidence_globs"],
            json!(["*.png", "*.json"])
        );
        assert_eq!(policy(&world, &id)["evidence_globs"], json!(["*.png", "*.json"]));
        let listed = list(&world.view, &world.config, world.now, false);
        assert_eq!(listed["projects"][0]["evidence_globs"], json!(["*.png", "*.json"]));
        let rejected = world.answer(Command::Project(Cmd::Update {
            project_id: id,
            body: obj(json!({"evidence_globs": ["/private/*.json"]})),
        }));
        assert!(matches!(rejected, Err(Rejection::BadRequest(_))));
    }
}

#[cfg(test)]
mod command_tests {
    use serde_json::json;

    use super::testing::{World, obj};
    use super::*;
    use crate::command::project::Cmd;
    use crate::engine::Command;

    const CHECKS: [&str; 3] = [
        "npm run check",
        "npm exec -- vitest run \"tests/with spaces.test.ts\"",
        "npm run test:css-compat",
    ];

    fn argv() -> Value {
        json!([
            ["npm", "run", "check"],
            ["npm", "exec", "--", "vitest", "run", "tests/with spaces.test.ts"],
            ["npm", "run", "test:css-compat"]
        ])
    }

    fn text(value: &str) -> Result<(String, Vec<Vec<String>>), Rejection> {
        parse_commands(Some(&json!(value)))
    }

    #[test]
    fn the_old_single_command_and_the_portable_python_keep_their_contract() {
        assert_eq!(
            text(" npm test -- \"with spaces\" "),
            Ok((
                "npm test -- \"with spaces\"".to_string(),
                vec![vec!["npm".into(), "test".into(), "--".into(), "with spaces".into()]]
            ))
        );
        assert_eq!(
            text("python3 -m pytest"),
            Ok((
                "python3 -m pytest".to_string(),
                vec![vec!["@python".into(), "-m".into(), "pytest".into()]]
            ))
        );
        assert_eq!(text("python x").map(|t| t.1[0][0].clone()), Ok("@python".to_string()));
        for empty in [None, Some(json!(null)), Some(json!("")), Some(json!(" \n\n "))] {
            assert_eq!(parse_commands(empty.as_ref()), Ok((String::new(), Vec::new())));
        }
    }

    #[test]
    fn crlf_and_blank_lines_give_canonical_text_and_independent_arguments() {
        let value = format!(
            " \r\n{}\r\n",
            CHECKS
                .iter()
                .map(|c| format!("  {c}  "))
                .collect::<Vec<_>>()
                .join("\r\n\r\n")
        );
        let (canonical, commands) = text(&value).expect("parsed");
        assert_eq!(canonical, CHECKS.join("\n"));
        assert_eq!(json!(commands), argv());
        let (_, shown) = text("printf '$HOME'\nprintf '*.txt'").expect("parsed");
        assert_eq!(
            shown,
            vec![
                vec!["printf".to_string(), "$HOME".to_string()],
                vec!["printf".to_string(), "*.txt".to_string()]
            ]
        );
    }

    #[test]
    fn the_limits_cover_each_line_and_the_total_input() {
        assert_eq!(text(&["npm test"; 30].join("\n")).map(|t| t.1.len()), Ok(30));
        let line = format!("node {}", "x".repeat(1995));
        assert_eq!(text(&line).map(|t| t.0.len()), Ok(2000));
        let total = format!("{} ", [&line[..line.len() - 1]; 6].join("\n"));
        assert_eq!(total.chars().count(), 12000);
        assert_eq!(text(&total).map(|t| t.1.len()), Ok(6));
        for value in [
            ["npm test"; 31].join("\n"),
            format!("{line}x"),
            format!("{total} "),
            format!("node {}", vec!["x"; 100].join(" ")),
        ] {
            assert!(text(&value).is_err(), "{}", value.len());
        }
        assert!(parse_commands(Some(&json!(3))).is_err());
        assert!(parse_commands(Some(&json!({}))).is_err());
    }

    #[test]
    fn invalid_line_controls_and_shell_operators_are_rejected() {
        let mut invalid: Vec<String> = [
            "npm test\n'broken quote",
            "npm test\rnext",
            "npm\ttest",
            "npm test\u{0}",
            "npm test\u{7f}",
            "npm test\u{85}",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for operator in [";", "&&", "||", "|", ">", ">>", "<", "&"] {
            invalid.push(format!("npm test\nnode test {operator} other"));
        }
        invalid.push("npm test\nENV=value npm test".into());
        invalid.push("npm test\n--invalid argument".into());
        for value in invalid {
            assert!(text(&value).is_err(), "{value:?}");
        }
    }

    fn world() -> World {
        let mut world =
            World::new(json!({"projects": {}, "worker_tokens": {"one": "p"}, "worker_projects": {"one": []}}));
        world.worker("one", &[], &["codex"]);
        world
    }

    fn create(world: &mut World, command: &str) -> Result<Value, Rejection> {
        let preview = json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}]});
        let body = with_github_preview(
            obj(
                json!({"github_repo": "owner/repo", "worker_ids": ["one"], "test_command": command, "idempotency_key": "create-checks"}),
            ),
            preview,
        );
        world
            .answer(Command::Project(Cmd::Create { body }))
            .map(|v| v["project"].clone())
    }

    #[test]
    fn create_start_up_manifest_and_readiness_keep_three_checks() {
        let mut world = world();
        let public = create(&mut world, &CHECKS.join("\r\n")).expect("created");
        let id = public["id"].as_str().expect("an id").to_string();
        assert_eq!(public["test_command"], json!(CHECKS.join("\n")));
        assert_eq!(public["evidence_globs"], json!(["*.png", "*.json"]));
        let policy = config::effective_project(&world.view, &world.config, &id)
            .expect("enrolled")
            .to_v1();
        assert_eq!(policy["test_commands"], argv());
        world.worker("one", &[&id], &["codex"]);
        assert_eq!(
            list(&world.view, &world.config, world.now, false)["projects"][0]["readiness"]["status"],
            json!("ready")
        );
        let started = world.run(Command::System(crate::command::system::Cmd::Started {
            last_alive: None,
        }));
        assert!(started.is_ok());
        let manifest = manifests(&world.view, &world.config, "one").expect("manifest");
        assert_eq!(manifest["projects"][0]["test_commands"], argv());
        assert_eq!(manifest["projects"][0]["evidence_globs"], json!(["*.png", "*.json"]));
        let cleared = world
            .answer(Command::Project(Cmd::Update {
                project_id: id,
                body: obj(json!({"test_command": "\n \n"})),
            }))
            .expect("edited");
        assert_eq!(cleared["project"]["readiness"]["status"], json!("needs_checks"));
    }

    #[test]
    fn an_update_from_one_check_to_three_is_durable_and_replayable() {
        let mut world = world();
        let id = create(&mut world, "npm test").expect("created")["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let body = obj(json!({"test_command": CHECKS.join("\n"), "idempotency_key": "update-checks"}));
        let update = |world: &mut World| {
            world.answer(Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: body.clone(),
            }))
        };
        let updated = update(&mut world).expect("updated");
        assert_eq!(update(&mut world), Ok(updated));
        let policy = config::effective_project(&world.view, &world.config, &id)
            .expect("enrolled")
            .to_v1();
        assert_eq!(policy["test_commands"], argv());
    }

    // An owner can give a project's steps more time (Kordlet's own checks take longer than the 30-minute default): the
    // limits reach the project's policy, which the next step's limits read; a limit outside 60..=14400 seconds, or
    // not a whole number, is refused and changes nothing.
    #[test]
    fn an_owner_sets_a_projects_step_time_limits() {
        let mut world = world();
        let created = create(&mut world, "npm test").expect("created");
        let id = created["id"].as_str().expect("an id").to_string();
        // The listing shows the limits a new step gets: 30 minutes, and an hour for an implementation.
        assert_eq!(
            created["step_limits"],
            json!({"timeout_s": 1800, "implement_timeout_s": 3600})
        );
        let update = |world: &mut World, body: Value| {
            world.answer(Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: obj(body),
            }))
        };
        let updated = update(&mut world, json!({"timeout_s": 3600, "implement_timeout_s": 10800})).expect("updated");
        assert_eq!(
            updated["project"]["step_limits"],
            json!({"timeout_s": 3600, "implement_timeout_s": 10800})
        );
        let policy = |world: &World| {
            config::effective_project(&world.view, &world.config, &id)
                .expect("enrolled")
                .to_v1()
        };
        assert_eq!(policy(&world)["timeout_s"], json!(3600));
        assert_eq!(policy(&world)["implement_timeout_s"], json!(10800));
        update(&mut world, json!({"timeout_s": 5400.0})).expect("a whole number sent as a float");
        assert_eq!(policy(&world)["timeout_s"], json!(5400));
        for bad in [json!(59), json!(14_401), json!(1800.5), json!("3600")] {
            assert!(update(&mut world, json!({"timeout_s": bad})).is_err(), "{bad}");
        }
        assert_eq!(policy(&world)["timeout_s"], json!(5400));
    }

    // AGENT-KORDLET-01: a project's agents get no Kordlet tools until the owner says so; the owner chooses `read` or
    // `read_message` on create or edit (also while the project has work), and any other value is refused and changes
    // nothing. The listing always says which access the project has.
    #[test]
    fn an_owner_sets_a_projects_agent_kordlet_access_and_it_defaults_to_off() {
        let mut world = world();
        let created = create(&mut world, "npm test").expect("created");
        let id = created["id"].as_str().expect("an id").to_string();
        assert_eq!(created[AGENT_KORDLET_ACCESS_KEY], json!("off"));
        let policy = |world: &World| {
            config::effective_project(&world.view, &world.config, &id)
                .expect("enrolled")
                .to_v1()
        };
        assert_eq!(agent_kordlet_access(&policy(&world)), "off");
        let update = |world: &mut World, body: Value| {
            world.answer(Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: obj(body),
            }))
        };
        for access in ["read", "read_message", "off"] {
            let updated = update(&mut world, json!({AGENT_KORDLET_ACCESS_KEY: access})).expect("updated");
            assert_eq!(updated["project"][AGENT_KORDLET_ACCESS_KEY], json!(access));
            assert_eq!(agent_kordlet_access(&policy(&world)), access);
        }
        for bad in [json!("write"), json!(true), json!(null), json!(["read"])] {
            assert!(
                update(&mut world, json!({AGENT_KORDLET_ACCESS_KEY: bad})).is_err(),
                "{bad}"
            );
        }
        assert_eq!(agent_kordlet_access(&policy(&world)), "off");
        // A stored value this build does not know reads as off.
        assert_eq!(
            agent_kordlet_access(&json!({AGENT_KORDLET_ACCESS_KEY: "everything"})),
            "off"
        );
        assert_eq!(agent_kordlet_access(&json!({})), "off");
        // A create may name it too, and refuses a value it does not know.
        let mut other = self::world();
        let body = with_github_preview(
            obj(
                json!({"github_repo": "owner/repo", "worker_ids": ["one"], "test_command": "npm test",
                "idempotency_key": "create-access", AGENT_KORDLET_ACCESS_KEY: "read_message"}),
            ),
            json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
                "branches": [{"name": "main", "protected": true}]}),
        );
        let made = other.answer(Command::Project(Cmd::Create { body })).expect("created");
        assert_eq!(made["project"][AGENT_KORDLET_ACCESS_KEY], json!("read_message"));
        let mut third = self::world();
        let body = with_github_preview(
            obj(
                json!({"github_repo": "owner/repo", "worker_ids": ["one"], "test_command": "npm test",
                "idempotency_key": "create-admin", AGENT_KORDLET_ACCESS_KEY: "admin"}),
            ),
            json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
                "branches": [{"name": "main", "protected": true}]}),
        );
        assert!(third.answer(Command::Project(Cmd::Create { body })).is_err());
        assert_eq!(third.setting(MANAGED_PROJECTS), None);
    }

    #[test]
    fn an_invalid_create_stores_neither_a_partial_project_nor_the_request() {
        let mut world = world();
        let before = world.view.clone();
        assert!(create(&mut world, "npm test\nnode check && node other").is_err());
        assert_eq!(world.setting(MANAGED_PROJECTS), before.setting(MANAGED_PROJECTS));
        assert_eq!(world.setting(MANAGED_PROJECTS), None);
        assert_eq!(
            create(&mut world, &CHECKS.join("\n")).expect("created")["test_command"],
            json!(CHECKS.join("\n"))
        );
    }

    #[test]
    fn an_invalid_update_leaves_every_setting_and_grant_unchanged() {
        let mut world = world();
        let id = create(&mut world, "npm test").expect("created")["id"]
            .as_str()
            .expect("an id")
            .to_string();
        let definitions = world.setting(MANAGED_PROJECTS);
        let nodes = world.node_projects("one");
        let refused = world.answer(Command::Project(Cmd::Update {
            project_id: id.clone(),
            body: obj(
                json!({"name": "Must not persist", "worker_ids": [], "test_command": "npm test\n'broken",
                "idempotency_key": "atomic-update"}),
            ),
        }));
        assert!(refused.is_err());
        assert_eq!(world.setting(MANAGED_PROJECTS), definitions);
        assert_eq!(world.node_projects("one"), nodes);
        assert_eq!(
            world.setting(&format!("project_request:{}", sha256_str("atomic-update"))),
            None
        );
        let updated = world
            .answer(Command::Project(Cmd::Update {
                project_id: id,
                body: obj(json!({"test_command": CHECKS.join("\n"), "idempotency_key": "atomic-update"})),
            }))
            .expect("updated");
        assert_eq!(updated["project"]["test_command"], json!(CHECKS.join("\n")));
    }

    #[test]
    fn the_request_digest_is_the_one_v1_writes() {
        let mut world = world();
        let preview = json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}]});
        let body = with_github_preview(
            obj(json!({"github_repo": "owner/repo", "idempotency_key": "create-1"})),
            preview,
        );
        world.answer(Command::Project(Cmd::Create { body })).expect("created");
        let saved = world
            .setting(&format!("project_request:{}", sha256_str("create-1")))
            .expect("a receipt");
        assert_eq!(
            saved["digest"],
            json!("054e5debedbce42986a0db20b8437171e3ff3009fcdcf4a3ea4a9df5b0d451c6")
        );
        assert_eq!(saved["project_id"], json!("repo-owner-repo-65e817ee"));
        assert_eq!(project_id_for("owner/repo"), "repo-owner-repo-65e817ee");
        assert_eq!(
            project_id_for("Owner/Re.po_x"),
            format!("repo-owner-re-po-x-{}", &sha256_str("owner/re.po_x")[..8])
        );
    }

    #[test]
    fn json_text_follows_python_dumps() {
        let value = json!({"b": 1, "a": [1, 2, {"z": null}], "é": "ü\n\u{2028} 😀"});
        assert_eq!(
            py_dumps(&value),
            "{\"a\": [1, 2, {\"z\": null}], \"b\": 1, \"\\u00e9\": \"\\u00fc\\n\\u2028 \\ud83d\\ude00\"}"
        );
        for (value, text) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (1e16, "1e+16"),
            (1e-5, "1e-05"),
            (123456789.123, "123456789.123"),
            (1.5e300, "1.5e+300"),
            (0.0001, "0.0001"),
            (12345678901234567.0, "1.2345678901234568e+16"),
            (100.0, "100.0"),
            (-2.5e-7, "-2.5e-07"),
            (5e-324, "5e-324"),
        ] {
            assert_eq!(support::py_float_repr(value), text);
        }
    }

    #[test]
    fn paths_follow_pathlib() {
        use support::{WinPath, posix_normpath, posix_pure};
        assert_eq!(posix_normpath("/a//b/./c/.."), "/a/b");
        assert_eq!(posix_normpath("//a/b"), "//a/b");
        assert_eq!(posix_normpath("///a"), "/a");
        assert_eq!(posix_normpath("a/.."), ".");
        assert_eq!(posix_normpath("/.."), "/");
        assert_eq!(posix_normpath("/a/b/../../.."), "/");
        assert_eq!(posix_pure("//a//b/./c/"), "//a/b/c");
        assert_eq!(posix_pure("///a"), "/a");
        let win = WinPath::parse("c:/users/user/development/project/");
        assert!(win.is_absolute());
        assert_eq!(win.render(), "c:\\users\\user\\development\\project");
        assert_eq!(win.parts_len(), 5);
        assert!(WinPath::parse("C:\\").is_absolute() && WinPath::parse("C:\\").parts_len() == 1);
        let unc = WinPath::parse("\\\\host\\share\\x");
        assert!(unc.is_absolute() && unc.drive == "\\\\host\\share" && unc.parts_len() == 2);
        assert!(!WinPath::parse("C:relative").is_absolute());
        assert!(!WinPath::parse("/a/b").is_absolute());
        assert_eq!(WinPath::parse("C:\\a\\.\\b").render(), "C:\\a\\b");
    }

    #[test]
    fn a_project_policy_is_checked_as_the_configuration_loader_checks_it() {
        let ok = json!({"authorization": "Local fixture only", "completion_action": "verify", "test_commands": [["make", "test"]]});
        assert_eq!(validate_project_policy("demo", &ok), Ok(()));
        for (policy, text) in [
            (json!({}), "Project requires the human-authorized scope"),
            (
                json!({"authorization": "  "}),
                "Project requires the human-authorized scope",
            ),
            (
                json!({"authorization": "a", "completion_action": "ship"}),
                "Unknown project completion action",
            ),
            (
                json!({"authorization": "a", "stage_workers": {"nope": "w"}}),
                "Invalid stage worker policy",
            ),
            (
                json!({"authorization": "a", "stage_workers": {"plan": "bad id"}}),
                "Invalid stage worker",
            ),
            (
                json!({"authorization": "a", "test_commands": [[]]}),
                "Each command must be a nonempty argv array",
            ),
            (
                json!({"authorization": "a", "test_commands": "make"}),
                "Commands must be an array of argument arrays",
            ),
            (
                json!({"authorization": "a", "auto_deploy": true, "test_commands": [["t"]]}),
                "Auto deployment requires tests, deploy commands and health_url",
            ),
            (
                json!({"authorization": "a", "allowed_harnesses": ["codex", "other"]}),
                "Unsupported harness",
            ),
        ] {
            assert_eq!(
                validate_project_policy("demo", &policy),
                Err(Rejection::BadRequest(text.to_string())),
                "{policy}"
            );
        }
        assert!(validate_project_policy("bad id", &ok).is_err());
        // v1's limits: 30 commands, 100 arguments, 8,192 characters, no NUL.
        assert!(validate_commands(&json!(vec![json!(["a"]); 30])).is_ok());
        assert!(validate_commands(&json!(vec![json!(["a"]); 31])).is_err());
        assert!(validate_commands(&json!([vec!["a"; 100]])).is_ok());
        assert!(validate_commands(&json!([vec!["a"; 101]])).is_err());
        assert!(validate_commands(&json!([["a".repeat(8193)]])).is_err());
        assert!(validate_commands(&json!([["a\u{0}"]])).is_err());
        assert!(validate_commands(&json!([[""]])).is_err());
    }
}

#[cfg(test)]
mod publication_tests {
    use serde_json::json;

    use super::testing::{World, obj};
    use super::*;
    use crate::command::project::Cmd;
    use crate::engine::Command;

    fn world() -> World {
        let mut world = World::new(json!({"projects": {}, "worker_tokens": {"one": "p", "two": "p"}}));
        world.worker("one", &[], &["codex"]);
        world
    }

    fn capable(world: &mut World, id: &str, scopes: Value) {
        let worker = crate::entities::worker::Worker::from_v1(&json!({"id": id, "machine": "host-a", "projects": [],
            "harnesses": ["codex"], "capabilities": ["github-pr-merge-v1"], "publication_scopes": scopes}))
        .expect("a worker");
        world.view.put(&worker);
        world.view.seen.insert(id.to_string(), world.now);
    }

    fn create(world: &mut World, publication: Value) -> Result<Value, Rejection> {
        let preview = json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}, {"name": "preview", "protected": false}]});
        let body = with_github_preview(
            obj(json!({"github_repo": "owner/repo", "idempotency_key": "k", "publication": publication})),
            preview,
        );
        world.answer(Command::Project(Cmd::Create { body }))
    }

    #[test]
    fn a_merge_policy_needs_a_privately_authorized_fresh_worker() {
        let mut world = world();
        assert_eq!(
            create(&mut world, json!({"mode": "manual_merge"})),
            Err(Rejection::BadRequest(
                "No fresh selected worker is privately authorized to publish this repository, destination and policy"
                    .into()
            ))
        );
        capable(
            &mut world,
            "one",
            json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]),
        );
        let created = create(&mut world, json!({"mode": "auto_merge", "branches": ["preview"]})).expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        let policy = config::effective_project(&world.view, &world.config, &id)
            .expect("enrolled")
            .to_v1();
        assert_eq!(policy["completion_action"], json!("merge"));
        assert_eq!(policy["merge_policy"], json!("pull_request"));
        assert_eq!(policy["merge_enabled"], json!(true));
        assert_eq!(policy["auto_merge"], json!(true));
        // PUBLISHER-ANY-01: no worker named, so none is pinned: any machine that can publish takes the merge.
        assert!(policy.get("merge_worker").is_none());
        assert_eq!(policy["publication"]["worker_id"], Value::Null);
        assert_eq!(policy["merge_branches"], json!(["preview"]));
        assert_eq!(policy["default_target_branch"], json!("preview"));
        assert_eq!(policy["merge_commands"], json!([["@adapter:github-merge"]]));
        assert_eq!(policy["publication"]["protection"], json!("repository"));
        // The publisher does not advertise the project yet.
        assert_eq!(created["project"]["publication"]["status"], json!("needs_worker"));
        assert_eq!(created["project"]["publication"]["publisher"], json!("any"));
        assert_eq!(created["project"]["publication"]["available_workers"], json!([]));
        let advertised = crate::entities::worker::Worker::from_v1(&json!({"id": "one", "machine": "host-a",
            "projects": [id], "harnesses": ["codex"], "capabilities": ["github-pr-merge-v1"],
            "publication_scopes": [{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]}))
        .expect("a worker");
        world.view.put(&advertised);
        let listed = list(&world.view, &world.config, world.now, false);
        assert_eq!(listed["projects"][0]["publication"]["status"], json!("ready"));
        assert_eq!(listed["projects"][0]["publication"]["mode"], json!("auto_merge"));
        assert_eq!(
            listed["projects"][0]["publication"]["available_workers"],
            json!(["one"])
        );
    }

    /// IDEAS-01: `idea_branch` publishes as `auto_merge` does, with the idea settings beside it; the settings alone keep
    /// the mode, a bad prefix is refused, and a project created without a mode keeps verification.
    #[test]
    fn the_idea_branch_mode_and_its_settings() {
        let mut world = world();
        capable(
            &mut world,
            "one",
            json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]),
        );
        assert_eq!(
            create(
                &mut world,
                json!({"mode": "idea_branch", "branches": ["main"], "branch_prefix": "Ideas/"})
            ),
            Err(Rejection::BadRequest(
                "A branch prefix is 1–32 lowercase letters, digits and ._-/ ending with /".into()
            ))
        );
        let created = create(
            &mut world,
            json!({"mode": "idea_branch", "branches": ["main"], "branch_prefix": "team/ideas/", "auto_fix": false}),
        )
        .expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        let policy = policy_of(&world, &id);
        assert_eq!(policy["completion_action"], json!("merge"));
        assert_eq!(policy["merge_enabled"], json!(true));
        assert_eq!(
            policy["auto_merge"],
            json!(false),
            "the pull request waits for the owner by default"
        );
        assert_eq!(policy["ci_autofix"], json!(false));
        assert_eq!(policy["publication"]["mode"], json!("idea_branch"));
        assert_eq!(policy["publication"]["branch_prefix"], json!("team/ideas/"));
        let shown = &created["project"]["publication"];
        assert_eq!(shown["mode"], json!("idea_branch"));
        assert_eq!(shown["branch_prefix"], json!("team/ideas/"));
        assert_eq!(shown["pr_auto_merge"], json!(false));
        assert_eq!(shown["auto_fix"], json!(false));
        assert_eq!(shown["subagents"], json!(true));
        assert_eq!(crate::ideas::project_mode(&policy), "idea_branch");
        assert_eq!(crate::ideas::default_publish_mode(&policy), "idea_branch");
        // The settings alone change nothing else, even while the project has work.
        update_publication(
            &mut world,
            &id,
            json!({"pr_auto_merge": true, "subagents": false, "auto_fix": true}),
        )
        .expect("settings");
        let policy = policy_of(&world, &id);
        assert_eq!(policy["publication"]["mode"], json!("idea_branch"));
        assert_eq!(policy["merge_branches"], json!(["main"]));
        assert_eq!(policy["auto_merge"], json!(true));
        assert_eq!(policy["ci_autofix"], json!(true));
        assert_eq!(policy["publication"]["subagents"], json!(false));
        assert_eq!(crate::ideas::subagents(&policy), Some(false));
        assert!(update_publication(&mut world, &id, json!({"pr_auto_merge": "yes"})).is_err());
        // Back to verification: the idea settings stay, and nothing merges.
        update_publication(&mut world, &id, json!({"mode": "verify"})).expect("verify");
        let policy = policy_of(&world, &id);
        assert_eq!(crate::ideas::project_mode(&policy), "verify");
        assert_eq!(crate::ideas::default_publish_mode(&policy), "verify");
        assert_eq!(policy["publication"]["branch_prefix"], json!("team/ideas/"));
        assert!(!crate::ideas::can_merge(&policy));
        // A project that never chose a mode reads as its merge fields say.
        let unset = json!({"completion_action": "verify", "merge_enabled": false});
        assert_eq!(crate::ideas::project_mode(&unset), "verify");
        let merging = json!({"completion_action": "merge", "merge_enabled": true, "auto_merge": true});
        assert_eq!(crate::ideas::default_publish_mode(&merging), "per_card");
    }

    fn advertise(world: &mut World, id: &str, project: &str) {
        let worker = crate::entities::worker::Worker::from_v1(&json!({"id": id, "machine": "host-a",
            "projects": [project], "harnesses": ["codex"], "capabilities": ["github-pr-merge-v1"],
            "publication_scopes": [{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]}))
        .expect("a worker");
        world.view.put(&worker);
        world.view.seen.insert(id.to_string(), world.now);
    }

    fn policy_of(world: &World, id: &str) -> Value {
        config::effective_project(&world.view, &world.config, id)
            .expect("enrolled")
            .to_v1()
    }

    fn update_publication(world: &mut World, id: &str, publication: Value) -> Result<Value, Rejection> {
        world.answer(Command::Project(Cmd::Update {
            project_id: id.to_string(),
            body: obj(json!({"publication": publication})),
        }))
    }

    // PUBLISHER-ANY-01: the owner names one publishing machine, or lets any available machine publish ("any", null or
    // no worker at all); a named machine must be selected and able to publish, and a refused change changes nothing.
    #[test]
    fn the_owner_pins_a_publisher_or_lets_any_available_machine_publish() {
        let mut world = world();
        world.worker("two", &[], &["codex"]);
        let scope = json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]);
        capable(&mut world, "one", scope.clone());
        capable(&mut world, "two", scope);
        let created = create(
            &mut world,
            json!({"mode": "auto_merge", "branches": ["main"], "worker_id": "two"}),
        )
        .expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        assert_eq!(policy_of(&world, &id)["merge_worker"], json!("two"));
        assert_eq!(policy_of(&world, &id)["publication"]["worker_id"], json!("two"));
        assert_eq!(created["project"]["publication"]["publisher"], json!("pinned"));
        assert_eq!(created["project"]["publication"]["worker_id"], json!("two"));
        let shown =
            update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "any"})).expect("any");
        assert!(policy_of(&world, &id).get("merge_worker").is_none());
        assert_eq!(policy_of(&world, &id)["publication"]["worker_id"], Value::Null);
        assert_eq!(shown["project"]["publication"]["publisher"], json!("any"));
        assert!(shown["project"]["publication"].get("worker_id").is_none());
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "one"})).expect("pinned");
        assert_eq!(policy_of(&world, &id)["merge_worker"], json!("one"));
        // A pin stays until the publication is applied again without a worker.
        world
            .answer(Command::Project(Cmd::Update {
                project_id: id.clone(),
                body: obj(json!({"test_command": "make test"})),
            }))
            .expect("edited");
        assert_eq!(policy_of(&world, &id)["merge_worker"], json!("one"));
        update_publication(&mut world, &id, json!({"mode": "manual_merge"})).expect("no worker");
        assert!(policy_of(&world, &id).get("merge_worker").is_none());
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "one"})).expect("pinned");
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": null})).expect("null");
        assert!(policy_of(&world, &id).get("merge_worker").is_none());
        // A machine the project does not select, or one that cannot publish, is refused.
        assert_eq!(
            update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "three"})),
            Err(Rejection::BadRequest("Choose an enrolled publication worker".into()))
        );
        capable(
            &mut world,
            "two",
            json!([{"repo": "owner/other", "branches": ["main"], "policy": "pull_request"}]),
        );
        assert!(update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "two"})).is_err());
        assert!(policy_of(&world, &id).get("merge_worker").is_none());
        // "any" still needs one machine that can publish now.
        capable(
            &mut world,
            "one",
            json!([{"repo": "owner/other", "branches": ["main"], "policy": "pull_request"}]),
        );
        assert!(update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "any"})).is_err());
    }

    /// NEW-TARGET-BRANCH-01: a merging project whose publisher may publish `main`, `preview` and two release
    /// branches GitHub does not have yet.
    fn releasing(world: &mut World) -> String {
        capable(
            world,
            "one",
            json!([{"repo": "owner/repo", "branches": ["main", "preview", "releases/v1.8.0", "releases/v1.9.0"],
                    "policy": "pull_request"}]),
        );
        let created = create(world, json!({"mode": "auto_merge", "branches": ["main"]})).expect("created");
        created["project"]["id"].as_str().expect("an id").to_string()
    }

    // NEW-TARGET-BRANCH-01: the owner names a merge branch that does not exist yet: it becomes a source and a merge
    // branch, recorded as made from the default branch and not created; the project keeps its mode and publisher, and
    // runs into it start from the default branch until it exists. Naming it again keeps its record, and naming one is
    // allowed while the project has work.
    #[test]
    fn naming_a_new_merge_branch_enrolls_it_until_it_exists() {
        let mut world = world();
        let id = releasing(&mut world);
        let shown = update_publication(&mut world, &id, json!({"new_branches": ["releases/v1.8.0"]})).expect("named");
        let policy = policy_of(&world, &id);
        assert_eq!(
            policy["source_sync"]["branches"],
            json!(["main", "preview", "releases/v1.8.0"])
        );
        assert_eq!(policy["merge_branches"], json!(["main", "releases/v1.8.0"]));
        assert_eq!(
            policy["new_branches"],
            json!({"releases/v1.8.0": {"from": "main", "created": null}})
        );
        assert_eq!(policy["publication"]["mode"], json!("auto_merge"));
        assert_eq!(policy["auto_merge"], json!(true));
        assert_eq!(policy["default_target_branch"], json!("main"));
        assert_eq!(
            shown["project"]["new_branches"],
            json!([{"name": "releases/v1.8.0", "from": "main", "created": null, "exists": false}])
        );
        let map = policy.as_object().expect("a policy");
        assert_eq!(new_branch_source(map, "releases/v1.8.0").as_deref(), Some("main"));
        assert_eq!(
            new_branch_source(map, "main"),
            None,
            "an existing branch starts from itself"
        );
        update_publication(&mut world, &id, json!({"new_branches": ["releases/v1.8.0"]})).expect("named again");
        assert_eq!(policy_of(&world, &id)["new_branches"], policy["new_branches"]);
        // Named while a step runs: it only adds a branch.
        let running = crate::entities::step::Step::from_v1(
            &json!({"id": "job", "run_id": "run", "project": id, "status": "running"}),
        )
        .expect("a step");
        world.view.put(&running);
        update_publication(&mut world, &id, json!({"new_branches": ["releases/v1.9.0"]})).expect("while busy");
        assert_eq!(
            policy_of(&world, &id)["merge_branches"],
            json!(["main", "releases/v1.8.0", "releases/v1.9.0"])
        );
        assert!(
            update_publication(
                &mut world,
                &id,
                json!({"mode": "auto_merge", "new_branches": ["releases/v1.9.0"]})
            )
            .is_err(),
            "a mode change still waits"
        );
        // Once GitHub lists it, it exists, whoever created it.
        world.view.put_setting(
            &format!("github:{id}"),
            json!({"repo": "owner/repo", "default_branch": "main", "observed_at": "2023-11-14T22:00:00+00:00",
                   "branches": [{"name": "main"}, {"name": "releases/v1.8.0"}]}),
        );
        let policy = policy_of(&world, &id);
        let map = policy.as_object().expect("a policy");
        assert_eq!(new_branch_source(map, "releases/v1.8.0"), None);
        assert_eq!(new_branch_source(map, "releases/v1.9.0").as_deref(), Some("main"));
        let listed = list(&world.view, &world.config, world.now, false);
        assert_eq!(listed["projects"][0]["new_branches"][0]["exists"], json!(true));
        assert_eq!(listed["projects"][0]["new_branches"][1]["exists"], json!(false));
    }

    // NEW-TARGET-BRANCH-01: every place that chooses a run's source starts a run into a named branch that does not
    // exist yet from the default branch, and from the branch itself once it exists; a record whose source is no longer
    // the default branch redirects nothing.
    #[test]
    fn every_source_selection_starts_a_missing_new_branch_from_the_default_branch() {
        let policy = json!({"github_repo": "owner/repo", "default_branch": "main",
            "source_sync": {"remote": "origin", "branches": ["main", "releases/v1.8.0"], "default_branch": "main"},
            "new_branches": {"releases/v1.8.0": {"from": "main", "created": null}}});
        let run = json!({"target_branch": "releases/v1.8.0"});
        let sources = |policy: &Value| {
            let run_map = run.as_object().expect("a run");
            let policy_map = policy.as_object().expect("a policy");
            [
                crate::sched::workspace::select_source(policy, &run).expect("sched"),
                crate::pipeline::select_source(policy, run_map)
                    .expect("pipeline")
                    .expect("a source"),
                Value::Object(
                    crate::board::deps::select_source(policy_map, run_map)
                        .expect("board")
                        .expect("a source"),
                ),
            ]
            .map(|source| source["branch"].as_str().unwrap_or_default().to_string())
        };
        assert_eq!(sources(&policy), ["main", "main", "main"]);
        let mut created = policy.clone();
        created["new_branches"]["releases/v1.8.0"]["created"] =
            json!({"commit": "c".repeat(40), "observed_at": "2023-11-14T22:00:00+00:00"});
        let named = "releases/v1.8.0";
        assert_eq!(sources(&created), [named, named, named]);
        let mut observed = policy.clone();
        observed["new_branches"]["releases/v1.8.0"][OBSERVED_KEY] = json!(true);
        assert_eq!(sources(&observed), [named, named, named]);
        let mut other_default = policy.clone();
        other_default["new_branches"]["releases/v1.8.0"]["from"] = json!("trunk");
        assert_eq!(sources(&other_default), [named, named, named]);
    }

    // NEW-TARGET-BRANCH-01: a new merge branch has a valid name that is not the default branch, an idea or task branch
    // or an enrolled branch, and the publisher's private scope must list it; `branches` still refuses a branch the
    // project does not enroll, and a project that only verifies names none.
    #[test]
    fn a_new_merge_branch_is_refused_unless_it_is_a_new_publishable_name() {
        let mut world = world();
        let id = releasing(&mut world);
        let refused = |world: &mut World, publication: Value| {
            let before = policy_of(world, &id);
            let refusal = update_publication(world, &id, publication).expect_err("refused");
            assert_eq!(policy_of(world, &id), before, "a refused change changes nothing");
            match refusal {
                Rejection::BadRequest(text) => text,
                other => panic!("unexpected {other:?}"),
            }
        };
        assert!(refused(&mut world, json!({"new_branches": ["main"]})).contains("default branch"));
        assert!(refused(&mut world, json!({"new_branches": ["kordlet/ideas/csv"]})).contains("idea or task branch"));
        assert!(refused(&mut world, json!({"new_branches": ["codex/kordlet/run-1"]})).contains("idea or task branch"));
        assert!(refused(&mut world, json!({"new_branches": ["preview"]})).contains("already an enrolled branch"));
        for bad in [
            json!(["releases/../v1"]),
            json!(["-releases"]),
            json!([""]),
            json!([]),
            json!("releases/v1.8.0"),
        ] {
            refused(&mut world, json!({"new_branches": bad}));
        }
        assert_eq!(
            refused(&mut world, json!({"new_branches": ["releases/v2.0.0"]})),
            "No fresh selected worker is privately authorized to publish this repository, destination and policy"
        );
        assert_eq!(
            refused(
                &mut world,
                json!({"mode": "auto_merge", "branches": ["releases/v1.8.0"]})
            ),
            "Merge destinations must be enrolled source branches"
        );
        // Named with the branches it publishes into, it may be among them.
        update_publication(
            &mut world,
            &id,
            json!({"mode": "auto_merge", "branches": ["releases/v1.8.0"], "new_branches": ["releases/v1.8.0"]}),
        )
        .expect("named and chosen");
        assert_eq!(policy_of(&world, &id)["merge_branches"], json!(["releases/v1.8.0"]));
        update_publication(&mut world, &id, json!({"mode": "verify"})).expect("verify");
        assert_eq!(
            refused(&mut world, json!({"new_branches": ["releases/v1.9.0"]})),
            "New merge branches need a publication mode that merges; choose one first"
        );
    }

    // NEW-TARGET-BRANCH-01: naming new branches alone only adds them. On a project with no pinned publisher whose
    // machines enroll different branches, the first machine that lists the new branch but not every current merge
    // branch is passed over for one that lists them all; when no fresh machine does, the change is refused and the
    // project keeps its merge branches and default target.
    #[test]
    fn naming_new_branches_never_drops_a_merge_branch() {
        let mut world = world();
        world.worker("two", &[], &["codex"]);
        capable(
            &mut world,
            "one",
            json!([{"repo": "owner/repo", "branches": ["main", "releases/v1.8.0"], "policy": "pull_request"}]),
        );
        capable(
            &mut world,
            "two",
            json!([{"repo": "owner/repo", "branches": ["main", "preview", "releases/v1.8.0"], "policy": "pull_request"}]),
        );
        let created = create(
            &mut world,
            json!({"mode": "auto_merge", "branches": ["preview", "main"]}),
        )
        .expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        assert_eq!(policy_of(&world, &id)["merge_branches"], json!(["preview", "main"]));
        assert_eq!(policy_of(&world, &id)["default_target_branch"], json!("preview"));
        // Machine "one" alone would drop `preview` (and with it the default target).
        world.view.seen.remove("two");
        let before = policy_of(&world, &id);
        let refused = update_publication(&mut world, &id, json!({"new_branches": ["releases/v1.8.0"]}));
        assert_eq!(
            refused,
            Err(Rejection::BadRequest(
                "No fresh publisher's private scope lists the new branches with every current merge branch, so naming them would drop one; choose the publisher and merge branches with them".into()
            ))
        );
        assert_eq!(policy_of(&world, &id), before, "a refused change changes nothing");
        // With machine "two" online, it publishes them all.
        world.view.seen.insert("two".to_string(), world.now);
        update_publication(&mut world, &id, json!({"new_branches": ["releases/v1.8.0"]})).expect("named");
        let policy = policy_of(&world, &id);
        assert_eq!(policy["merge_branches"], json!(["preview", "main", "releases/v1.8.0"]));
        assert_eq!(policy["default_target_branch"], json!("preview"));
        assert!(policy.get("merge_worker").is_none(), "still no pinned publisher");
    }

    // PUBLISHER-ANY-01: a project without a pinned publisher is ready when one selected machine that may publish its
    // repository, branches and policy is online and serves it, and otherwise says what it waits for; a pinned one waits
    // for its own machine even when another could publish.
    #[test]
    fn readiness_names_the_machines_that_can_publish_now() {
        let mut world = world();
        world.worker("two", &[], &["codex"]);
        let scope = json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]);
        capable(&mut world, "one", scope.clone());
        capable(&mut world, "two", scope);
        let created = create(&mut world, json!({"mode": "auto_merge", "branches": ["main"]})).expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        let publication =
            |world: &World| list(&world.view, &world.config, world.now, false)["projects"][0]["publication"].clone();
        let waiting = publication(&world);
        assert_eq!(waiting["status"], json!("needs_worker"));
        assert_eq!(
            waiting["reason"],
            json!("Waiting for a machine that may publish this project to come online and serve it (one, two)")
        );
        advertise(&mut world, "two", &id);
        let ready = publication(&world);
        assert_eq!(ready["status"], json!("ready"));
        assert_eq!(ready["publisher"], json!("any"));
        assert_eq!(ready["available_workers"], json!(["two"]));
        advertise(&mut world, "one", &id);
        assert_eq!(publication(&world)["available_workers"], json!(["one", "two"]));
        // A stale machine is not available.
        world.advance(3600);
        world.view.seen.insert("two".to_string(), world.now);
        assert_eq!(publication(&world)["available_workers"], json!(["two"]));
        // Pinned to the stale machine, the project waits although another could publish.
        world.view.seen.insert("one".to_string(), world.now);
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "one"})).expect("pinned");
        world.advance(3600);
        world.view.seen.insert("two".to_string(), world.now);
        let pinned = publication(&world);
        assert_eq!(pinned["status"], json!("needs_worker"));
        assert_eq!(pinned["publisher"], json!("pinned"));
        assert_eq!(pinned["available_workers"], json!([]));
    }

    // PUBLISHER-ANY-01: a merge step queued for the old publisher follows a change of publisher (a project's merges
    // waited on a machine that could no longer publish), and "any" unpins it again. (A project's setup cannot change
    // while one of its steps runs.)
    #[test]
    fn queued_merges_follow_a_change_of_publisher() {
        let mut world = world();
        world.worker("two", &[], &["codex"]);
        let scope = json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]);
        capable(&mut world, "one", scope.clone());
        capable(&mut world, "two", scope);
        let created = create(
            &mut world,
            json!({"mode": "auto_merge", "branches": ["main"], "worker_id": "one"}),
        )
        .expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        let step = |step_id: &str, status: &str, pin: &str| {
            crate::entities::step::Step::from_v1(&json!({"id": step_id, "run_id": "run-1", "project": id,
                "stage": "merge", "status": status, "requirements": {"worker_id": pin, "harness": "codex"}}))
            .expect("a step")
        };
        world.view.put(&step("merge-queued", "queued", "one"));
        world.view.put(&step("merge-other", "queued", "two"));
        let requirements =
            |world: &World, step_id: &str| world.view.step(step_id).expect("a step").to_v1()["requirements"].clone();
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "two"})).expect("repinned");
        assert_eq!(
            requirements(&world, "merge-queued"),
            json!({"worker_id": "two", "harness": "codex"})
        );
        assert_eq!(
            requirements(&world, "merge-other"),
            json!({"worker_id": "two", "harness": "codex"})
        );
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "any"})).expect("any");
        assert_eq!(requirements(&world, "merge-queued"), json!({"harness": "codex"}));
        assert_eq!(requirements(&world, "merge-other"), json!({"harness": "codex"}));
    }

    // PUBLISHER-PIN-QUEUED-01: naming a publisher for a project that let any available machine publish pins its queued
    // merges, including those that carry no pin at all, so no other machine is offered one; a step of another
    // project, a running one and a non-merge step are left alone.
    #[test]
    fn naming_a_publisher_pins_the_merges_queued_while_any_machine_could_publish() {
        let mut world = world();
        world.worker("two", &[], &["codex"]);
        let scope = json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]);
        capable(&mut world, "one", scope.clone());
        capable(&mut world, "two", scope);
        let created = create(&mut world, json!({"mode": "auto_merge", "branches": ["main"]})).expect("created");
        let id = created["project"]["id"].as_str().expect("an id").to_string();
        assert_eq!(created["project"]["publication"]["publisher"], json!("any"));
        let put = |world: &mut World, step: Value| {
            world
                .view
                .put(&crate::entities::step::Step::from_v1(&step).expect("a step"));
        };
        put(
            &mut world,
            json!({"id": "merge-bare", "run_id": "run-1", "project": id, "stage": "merge", "status": "queued"}),
        );
        put(
            &mut world,
            json!({"id": "merge-harness", "run_id": "run-2", "project": id, "stage": "merge", "status": "queued",
                "requirements": {"harness": "codex"}}),
        );
        put(
            &mut world,
            json!({"id": "test-step", "run_id": "run-3", "project": id, "stage": "test", "status": "queued"}),
        );
        put(
            &mut world,
            json!({"id": "merge-elsewhere", "run_id": "run-4", "project": "other", "stage": "merge",
                "status": "queued"}),
        );
        let requirements =
            |world: &World, step_id: &str| world.view.step(step_id).expect("a step").to_v1()["requirements"].clone();
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": "two"})).expect("pinned");
        assert_eq!(requirements(&world, "merge-bare"), json!({"worker_id": "two"}));
        assert_eq!(
            requirements(&world, "merge-harness"),
            json!({"worker_id": "two", "harness": "codex"})
        );
        assert!(requirements(&world, "test-step").get("worker_id").is_none());
        assert!(requirements(&world, "merge-elsewhere").get("worker_id").is_none());
        // Back to any available machine: the pins of the publisher named before go.
        update_publication(&mut world, &id, json!({"mode": "auto_merge", "worker_id": null})).expect("any");
        assert_eq!(requirements(&world, "merge-bare"), json!({}));
        assert_eq!(requirements(&world, "merge-harness"), json!({"harness": "codex"}));
    }

    // BRANCH-HONESTY-01: the owner sees where a card with an empty target merges, the merge branches the publishing
    // worker was granted, and which worker granted them, next to the repository's own default branch.
    #[test]
    fn the_public_project_shows_its_default_merge_branch_and_who_granted_its_merge_branches() {
        let mut merging = world();
        capable(
            &mut merging,
            "one",
            json!([{"repo": "owner/repo", "branches": ["main", "preview"], "policy": "pull_request"}]),
        );
        let created = create(
            &mut merging,
            json!({"mode": "auto_merge", "branches": ["preview", "main"], "worker_id": "one"}),
        )
        .expect("created");
        let shown = &created["project"];
        assert_eq!(shown["default_branch"], json!("main"));
        assert_eq!(shown["default_target_branch"], json!("preview"));
        assert_eq!(shown["merge_branches"], json!(["preview", "main"]));
        assert_eq!(shown["publication"]["worker_id"], json!("one"));
        assert_eq!(shown["publication"]["publisher"], json!("pinned"));
        // A verify-only project merges nowhere and names no publisher.
        let mut verifying = world();
        let created = create(&mut verifying, json!({"mode": "verify"})).expect("created");
        let shown = &created["project"];
        assert_eq!(shown["default_target_branch"], Value::Null);
        assert_eq!(shown["merge_branches"], json!([]));
        assert!(shown["publication"].get("worker_id").is_none());
    }

    #[test]
    fn a_publication_request_is_checked_strictly() {
        let mut world = world();
        capable(
            &mut world,
            "one",
            json!([{"repo": "owner/repo", "branches": ["main"], "policy": "pull_request"}]),
        );
        for (publication, text) in [
            (
                json!({"mode": "manual_merge", "extra": 1}),
                "Publication accepts a mode, enrolled branches and worker",
            ),
            (
                json!("manual_merge"),
                "Publication accepts a mode, enrolled branches and worker",
            ),
            (
                json!({"mode": "yolo"}),
                "Choose verification or merge into the task branch",
            ),
            (
                json!({"mode": "manual_merge", "branches": []}),
                "Select at least one enrolled destination branch",
            ),
            (
                json!({"mode": "manual_merge", "branches": null}),
                "Select at least one enrolled destination branch",
            ),
            (
                json!({"mode": "manual_merge", "branches": ["other"]}),
                "Merge destinations must be enrolled source branches",
            ),
            (
                json!({"mode": "manual_merge", "branches": ["-bad"]}),
                "Invalid target branch",
            ),
            (
                json!({"mode": "manual_merge", "protection": "loose"}),
                "Unknown repository protection policy",
            ),
            (
                json!({"mode": "manual_merge", "worker_id": "two"}),
                "Choose an enrolled publication worker",
            ),
            (
                json!({"mode": "manual_merge", "protection": "strict"}),
                "No fresh selected worker is privately authorized to publish this repository, destination and policy",
            ),
            // The branch is enrolled, but no worker is privately authorized to publish to it.
            (
                json!({"mode": "manual_merge", "branches": ["preview"]}),
                "No fresh selected worker is privately authorized to publish this repository, destination and policy",
            ),
        ] {
            assert_eq!(
                create(&mut world, publication.clone()),
                Err(Rejection::BadRequest(text.to_string())),
                "{publication}"
            );
        }
        let verified = create(&mut world, json!({"mode": "verify"})).expect("created");
        assert_eq!(verified["project"]["publication"]["mode"], json!("verify"));
    }

    #[test]
    fn publication_scopes_are_normalised_and_bounded() {
        let scopes = json!([{"repo": "owner/repo", "branches": ["main", "main", "dev"], "policy": "protected_pr"}]);
        assert_eq!(
            crate::nodes::publication_scopes(&scopes),
            Ok(vec![
                json!({"repo": "owner/repo", "branches": ["main", "dev"], "policy": "protected_pr"})
            ])
        );
        for bad in [
            json!("x"),
            json!(vec![
                json!({"repo": "owner/repo", "branches": ["a"], "policy": "pull_request"});
                33
            ]),
            json!([{"repo": "owner/repo", "branches": ["a"]}]),
            json!([{"repo": "Owner/Repo", "branches": ["a"], "policy": "pull_request"}, {"repo": "owner/repo", "branches": ["a"], "policy": "pull_request"}]),
            json!([{"repo": "owner/repo", "branches": [], "policy": "pull_request"}]),
            json!([{"repo": "owner/repo", "branches": ["a"], "policy": "never"}]),
            json!([{"repo": "https://github.com/owner/repo", "branches": ["a"], "policy": "pull_request"}]),
        ] {
            assert!(crate::nodes::publication_scopes(&bad).is_err(), "{bad}");
        }
        let worker = obj(json!({"capabilities": ["github-pr-merge-v1"], "publication_scopes": scopes}));
        assert!(crate::nodes::publication_scope(&worker, Some("OWNER/repo"), None).is_some());
        assert!(crate::nodes::publication_scope(&worker, Some("owner/repo"), Some("pull_request")).is_none());
        assert!(
            crate::nodes::publication_scope(&obj(json!({"publication_scopes": scopes})), Some("owner/repo"), None)
                .is_none()
        );
    }
}

#[cfg(test)]
mod archive_tests {
    use serde_json::json;

    use super::testing::{World, obj};
    use super::*;
    use crate::command::project::Cmd;
    use crate::engine::Command;

    fn world() -> (World, String) {
        let mut world = World::new(json!({"projects": {"fixture": {"authorization": "Fixture"}},
            "worker_tokens": {"one": "p"}, "worker_projects": {"one": ["fixture"]}}));
        world.worker("one", &["fixture"], &["codex"]);
        let preview = json!({"available": true, "github_repo": "owner/repo", "name": "repo", "default_branch": "main",
            "branches": [{"name": "main", "protected": true}]});
        let body = with_github_preview(
            obj(json!({"github_repo": "owner/repo", "idempotency_key": "k"})),
            preview,
        );
        let id = world.answer(Command::Project(Cmd::Create { body })).expect("created")["project"]["id"]
            .as_str()
            .expect("an id")
            .to_string();
        (world, id)
    }

    fn archive(world: &mut World, id: &str) -> Result<Value, Rejection> {
        world.answer(Command::Project(Cmd::Archive {
            project_id: id.to_string(),
        }))
    }

    #[test]
    fn archiving_hides_a_project_withholds_it_from_workers_and_restore_brings_it_back() {
        let (mut world, id) = world();
        assert!(world.node_projects("one").contains(&id));
        let archived = archive(&mut world, &id).expect("archived");
        assert!(archived["project"]["archived_at"].is_string());
        assert!(!world.node_projects("one").contains(&id));
        assert_eq!(
            list(&world.view, &world.config, world.now, false)["projects"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        let hidden = list(&world.view, &world.config, world.now, true);
        assert_eq!(hidden["projects"][0]["id"], json!(id));
        assert!(hidden["projects"][0]["archived_at"].is_string());
        assert_eq!(
            manifests(&world.view, &world.config, "one").expect("manifest")["projects"],
            json!([])
        );
        // Archiving twice records nothing more.
        let again = world
            .run(Command::Project(Cmd::Archive { project_id: id.clone() }))
            .expect("again");
        assert!(again.events.is_empty());
        let restored = world
            .answer(Command::Project(Cmd::Restore { project_id: id.clone() }))
            .expect("restored");
        assert!(restored["project"].get("archived_at").is_none());
        assert!(world.node_projects("one").contains(&id));
        assert_eq!(world.setting(ARCHIVED_PROJECTS), Some(json!({})));
        assert_eq!(archive(&mut world, "nope"), Err(Rejection::NotFound));
        assert_eq!(
            world.answer(Command::Project(Cmd::Restore {
                project_id: "nope".into()
            })),
            Err(Rejection::NotFound)
        );
        assert!(archive(&mut world, "bad id").is_err());
    }

    #[test]
    fn a_project_with_running_jobs_or_unfinished_tasks_cannot_be_archived() {
        let (mut world, id) = world();
        let step = crate::entities::step::Step::from_v1(
            &json!({"id": "job", "run_id": "run", "project": id, "status": "running"}),
        )
        .expect("a step");
        world.view.put(&step);
        assert_eq!(
            archive(&mut world, &id),
            Err(Rejection::Conflict(
                "Agents are still working on this project; cancel or finish its tasks first".into()
            ))
        );
        world.view.put(
            &crate::entities::step::Step::from_v1(
                &json!({"id": "job", "run_id": "run", "project": id, "status": "succeeded"}),
            )
            .expect("a step"),
        );
        for (n, status, kind) in [
            (1, "running", "task"),
            (2, "planning", "task"),
            (3, "running", "session_history"),
            (4, "failed", "task"),
        ] {
            world.view.put(
                &crate::entities::run::Run::from_v1(
                    &json!({"id": format!("run-{n}"), "project": id, "status": status, "kind": kind}),
                )
                .expect("a run"),
            );
        }
        assert_eq!(
            archive(&mut world, &id),
            Err(Rejection::Conflict(
                "2 tasks are still in progress in this project; cancel or finish them first".into()
            ))
        );
        world.view.put(
            &crate::entities::run::Run::from_v1(&json!({"id": "run-2", "project": id, "status": "completed"}))
                .expect("a run"),
        );
        assert_eq!(
            archive(&mut world, &id),
            Err(Rejection::Conflict(
                "1 task is still in progress in this project; cancel or finish it first".into()
            ))
        );
        world.view.put(
            &crate::entities::run::Run::from_v1(&json!({"id": "run-1", "project": id, "status": "cancelled"}))
                .expect("a run"),
        );
        assert!(archive(&mut world, &id).is_ok());
    }
}

#[cfg(test)]
mod property_tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::testing::arb_json;
    use super::*;

    proptest! {
        #[test]
        fn a_command_text_is_either_refused_or_clean(text in "(?s).{0,400}") {
            if let Ok((canonical, argv)) = parse_commands(Some(&json!(text))) {
                prop_assert_eq!(argv.len(), canonical.split('\n').filter(|l| !canonical.is_empty() && !l.is_empty()).count());
                prop_assert!(!canonical.contains('\r'));
                prop_assert!(argv.len() <= 30);
                for command in &argv {
                    prop_assert!(!command.is_empty() && command.len() <= 100);
                    prop_assert!(!command[0].starts_with('-') && !command[0].contains('='));
                    prop_assert!(!command.iter().any(|a| matches!(a.as_str(), ";" | "&&" | "||" | "|" | ">" | ">>" | "<" | "&")));
                }
            }
        }

        #[test]
        fn quoting_never_panics_and_plain_words_split_on_whitespace(text in "(?s).{0,200}") {
            let _ = shlex_split(&text);
            let plain: String = text.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect();
            let expected: Vec<String> = plain.split([' ', '\t', '\r', '\n']).filter(|w| !w.is_empty()).map(str::to_string).collect();
            prop_assert_eq!(shlex_split(&plain), Ok(expected));
        }

        #[test]
        fn a_repository_name_is_either_refused_or_canonical_and_stable(text in "(?s).{0,120}") {
            if let Ok(repo) = normalize_repo(&json!(text)) {
                prop_assert_eq!(repo.matches('/').count(), 1);
                prop_assert_eq!(normalize_repo(&json!(repo.clone())), Ok(repo));
            }
        }

        #[test]
        fn a_history_directory_is_either_refused_or_absolute_and_normalised_once(path in "(?s)[a-zA-Z:/\\\\._ -]{0,60}") {
            if let Ok(binding) = directory(&json!("host-a"), &json!(path)) {
                let normalized = binding["path"].as_str().unwrap_or_default().to_string();
                prop_assert!(normalized.starts_with('/') || support::WinPath::parse(&normalized).is_absolute());
                let windows = support::WinPath::parse(&normalized).is_absolute();
                let parts: Vec<&str> = if windows { normalized.split(['/', '\\']).collect() } else { normalized.split('/').collect() };
                prop_assert!(!parts.iter().any(|part| *part == "." || *part == ".."));
                prop_assert_eq!(directory(&json!("host-a"), &json!(normalized.clone())), Ok(binding));
            }
        }

        #[test]
        fn python_json_text_parses_back_to_the_same_value(value in arb_json()) {
            let text = py_dumps(&value);
            let back: Value = serde_json::from_str(&text).expect("valid JSON");
            prop_assert_eq!(back, value);
            prop_assert!(text.is_ascii());
        }

        #[test]
        fn a_branch_name_that_is_accepted_has_no_git_forbidden_shape(name in "(?s).{0,40}") {
            if branch_name(&json!(name)).is_ok() {
                let no_double = !name.contains("..") && !name.contains("//") && !name.contains("@{");
                let no_edge = !name.starts_with(['-', '/', '.']) && !name.ends_with(['/', '.']);
                let no_special = !name.chars().any(|c| (c as u32) <= 32 || "~^:?*[\\".contains(c));
                prop_assert!(no_double);
                prop_assert!(no_edge);
                prop_assert!(no_special);
            }
        }

        #[test]
        fn publication_scopes_never_panic_and_accepted_ones_are_normalised(value in arb_json()) {
            if let Ok(scopes) = crate::nodes::publication_scopes(&value) {
                for scope in scopes {
                    let repo = scope["repo"].as_str().unwrap_or_default();
                    prop_assert_eq!(repo.to_lowercase(), repo);
                    prop_assert!(!scope["branches"].as_array().is_none_or(Vec::is_empty));
                }
            }
        }
    }
}
