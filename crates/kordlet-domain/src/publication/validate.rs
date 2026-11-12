//! Publication result validation: v1 `_publication_validate` (`controller.py:1162-1195`).
//!
//! A merge step that answers `publication_pending` must name exactly the authorized PR of the exact verified source;
//! the anchor it yields is immutable once recorded. A worker's answer must carry the enrolled commands' successful
//! evidence and may never assert owner reconciliation; the owner's answer must carry the controller's own GitHub
//! read (`reconciled_via: github_api`).

use kordlet_types::TsUs;
use serde_json::{Map, Value, json};

use crate::config::{Config, effective_project};
use crate::engine::Rejection;
use crate::entities::run::Run;
use crate::entities::step::Step;
use crate::publication::authority::authority_with;
use crate::publication::state::{DomainSeams, MAX_PR_NUMBER, Seams, bad, get, get_or_empty, py_eq_opt, py_int, text};
use crate::view::View;

/// The keys of an anchor (`controller.py:1177`).
pub const ANCHOR_KEYS: [&str; 6] = ["pending", "pr_number", "pr_url", "head", "target_branch", "phase"];
/// The keys that fix a publication's identity (`controller.py:1179`).
pub const IDENTITY_KEYS: [&str; 4] = ["pr_number", "pr_url", "head", "target_branch"];

/// The refusal of the clockless [`validate`] shim, which names the function to call instead.
pub const UNCLOCKED_VALIDATE: &str =
    "Publication validation needs the controller clock: call publication::validate::validate_at with ctx.now";

/// v1 `_publication_validate(run, job, result, operator=...)`: P1-01's seam signature, kept so the callers that
/// compile against it (P1-02 complete, P1-08 CI recovery) keep compiling.
///
/// The authority check inside reads v1's `time.time()`, and this signature has no clock, so it cannot answer.
/// Callers pass `ctx.now` to [`validate_at`]; P1-12 replaces the remaining calls and deletes this shim. Until
/// then it fails closed: a caller that still reaches it is refused, never answered without a clock and never
/// panicked on the writer thread.
pub fn validate(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    result: &Map<String, Value>,
    operator: bool,
) -> Result<Value, Rejection> {
    let _ = (view, config, run, step, result, operator);
    Err(Rejection::Forbidden(UNCLOCKED_VALIDATE.to_string()))
}

/// v1 `_publication_validate(run, job, result, operator=...)` at `now`: the anchor
/// `{pending, pr_number, pr_url, head, target_branch, phase}`, or v1's `ValueError` text as a 400. `now` is v1's
/// `time.time()`, which the authority check reads.
pub fn validate_at(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    result: &Map<String, Value>,
    operator: bool,
    now: TsUs,
) -> Result<Value, Rejection> {
    validate_with(&DomainSeams, view, config, run, step, result, operator, now)
}

/// [`validate_at`] with explicit collaborators.
#[allow(clippy::too_many_arguments)]
pub fn validate_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    result: &Map<String, Value>,
    operator: bool,
    now: TsUs,
) -> Result<Value, Rejection> {
    let expected = authority_with(seams, view, config, run, step, true, false, now)?;
    let result = Value::Object(result.clone());
    let mismatch = || bad("Pending publication does not match the exact authorized PR and source");
    let data = get_or_empty(&result, "data");
    if !data.is_object() {
        return Err(mismatch());
    }
    let pending = get_or_empty(data, "publication_pending");
    let number = if pending.is_object() {
        py_int(get(pending, "pr_number"))
    } else {
        None
    };
    let phase = if operator { "reconciling" } else { "waiting_checks" };
    let repo = text(&expected, "repo").ok_or_else(mismatch)?;
    let git = get_or_empty(data, "git");
    if !git.is_object() {
        return Err(mismatch());
    }
    let valid = get(&result, "ok") == Some(&Value::Bool(false))
        && text(&result, "error") == Some("publication_pending")
        && pending.is_object()
        && get(pending, "pending") == Some(&Value::Bool(true))
        && number.is_some_and(|n| (1..=MAX_PR_NUMBER).contains(&n))
        && text(pending, "phase") == Some(phase)
        && py_eq_opt(get(pending, "head"), get(&expected, "head"))
        && py_eq_opt(get(pending, "target_branch"), get(&expected, "target_branch"))
        && text(pending, "pr_url")
            == Some(format!("https://github.com/{repo}/pull/{}", number.unwrap_or_default()).as_str())
        && py_eq_opt(get(git, "head"), get(&expected, "head"))
        && py_eq_opt(get(git, "base_commit"), get(&expected, "base_commit"));
    if !valid {
        return Err(mismatch());
    }
    let mut anchor = Map::new();
    for key in ANCHOR_KEYS {
        anchor.insert(key.to_string(), get(pending, key).cloned().ok_or_else(|| bad(key))?);
    }
    let anchor = Value::Object(anchor);
    if let Some(previous) = step
        .publication_pending
        .get()
        .filter(|p| crate::entities::run::truthy(p))
    {
        let previous = if previous.is_object() { previous } else { &json!({}) };
        if IDENTITY_KEYS
            .iter()
            .any(|k| !py_eq_opt(get(previous, k), get(&anchor, k)))
        {
            return Err(bad("The original publication identity cannot be replaced"));
        }
    }
    if operator {
        if text(pending, "reconciled_via") != Some("github_api") {
            return Err(bad(
                "Operator publication recovery requires the independent GitHub preflight",
            ));
        }
        if get(pending, "confirmed_merged").is_some_and(|v| !v.is_boolean()) {
            return Err(bad("Invalid independent merged-state observation"));
        }
    } else {
        if get(pending, "reconciled_via").is_some() || get(pending, "confirmed_merged").is_some() {
            return Err(bad("Workers cannot assert owner reconciliation"));
        }
        let project = effective_project(view, config, run.project())?.to_v1();
        let enrolled = get(&project, "merge_commands").ok_or_else(|| bad("merge_commands"))?;
        let evidence = || bad("Pending publication requires successful enrolled command evidence");
        let commands = get(data, "commands");
        let ok = match (commands, enrolled) {
            (Some(Value::Array(items)), Value::Array(argvs)) => {
                items.len() == argvs.len()
                    && items.iter().zip(argvs).all(|(item, argv)| {
                        item.is_object()
                            && py_eq_opt(get(item, "argv"), Some(argv))
                            && py_eq_opt(get(item, "returncode"), Some(&json!(0)))
                            && error_is_none_or_empty(get(item, "error"))
                    })
            }
            _ => false,
        };
        if !ok {
            return Err(evidence());
        }
    }
    Ok(anchor)
}

/// `item.get("error") in (None, "")`.
fn error_is_none_or_empty(error: Option<&Value>) -> bool {
    matches!(error, None | Some(Value::Null)) || error == Some(&Value::String(String::new()))
}
