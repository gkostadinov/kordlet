//! Owner reconciliation of a publication: v1 `publication.reconcile` (`swarmhub/publication.py:30-118`).
//!
//! The owner names one known PR of a failed or blocked merge step. v1 checks the step under its lock, reads the PR
//! (and, for an open PR, the destination branch) from GitHub with no lock held, then checks again and queues the
//! same step for one verification poll. It is a read-first recovery of one known PR, never a general replay.
//!
//! The domain does no I/O, so the one command is decided twice:
//!
//! 1. The owner's body (exactly `job_id`, `pr_number`, `idempotency_key`) is checked. A stored receipt for the key
//!    answers at once (a lost response is answered again without a read). Otherwise the reply is
//!    `Reply::V1({"publication_reconcile_read": <request>})`: the facade (P1-17) must not pass this to the client;
//!    it takes the time, performs the reads the request names with no writer transaction held, and submits the
//!    command again with the owner's unchanged body and, in a separate trusted slot, the [`Observation`]
//!    ([`reconcile_observed`]).
//! 2. With the observation, the PR and branch rows are checked against the state of step 1, the state is read
//!    again and must be unchanged, the observation must be at most 60 s old, and the step is queued through
//!    `pending::wait` with `operator = true`. The receipt and `publication.reconciled` are written with it.
//!
//! The body is held to exactly the three keys on both submissions, as v1 holds it (`publication.py:34`), so a client
//! can never supply the observation: a body that carries an `observation` key is refused. The trusted observation
//! travels only in its own parameter: `Cmd::ReconcilePublication { run_id, body, observation }` carries it and routes
//! to [`reconcile_observed`]; only the facade, after its own trusted GitHub read, sets `observation`.

use serde_json::{Map, Value, json};

use crate::config::effective_project;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::settings;
use crate::publication::pending::{WaitOutcome, wait_with};
use crate::publication::state::{
    DomainSeams, MAX_PR_NUMBER, OBSERVATION_FRESH_SECONDS, SOURCE_BRANCH_PREFIX, Seams, bad, casefold, conflict, get,
    get_or_empty, identifier, is_sha40, py_eq, py_eq_opt, py_int, py_str, reconcile_receipt, seconds, sha40_text, text,
};
use crate::reply::Reply;
use crate::sched::workspace::WorkspaceDecision;
use crate::view::{View, v1_event};

/// The key of the read request in the first reply.
pub const READ_REPLY_KEY: &str = "publication_reconcile_read";
/// The three keys of the owner's body.
pub const BODY_KEYS: [&str; 3] = ["job_id", "pr_number", "idempotency_key"];

/// What the facade passes beside the body on the second submission: `{"observed_at": <epoch seconds taken before the first read>,
/// "expected": <the request's "expected", unchanged>, "pull": <GET /pulls/N>, "branch": <GET /branches/<target>,
/// only when the pull's "merged" is not true, else absent or null>}`.
pub type Observation = Map<String, Value>;

/// v1 `publication.reconcile(c, run_id, body)` without an observation: the first submission (see the module
/// documentation).
pub fn reconcile(ctx: &mut Ctx<'_>, run_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    reconcile_with(&DomainSeams, ctx, run_id, body, None)
}

/// v1 `publication.reconcile(c, run_id, body)` with the controller's own GitHub read, when there is one: the
/// second submission. `observation` comes from the facade's trusted read, never from the client's body.
pub fn reconcile_observed(
    ctx: &mut Ctx<'_>,
    run_id: &str,
    body: &Map<String, Value>,
    observation: Option<&Observation>,
) -> Result<Decision, Rejection> {
    reconcile_with(&DomainSeams, ctx, run_id, body, observation)
}

enum Checkpoint {
    Answered(Value),
    State(Value),
}

/// [`reconcile`] with explicit collaborators.
pub fn reconcile_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    run_id: &str,
    body: &Map<String, Value>,
    observation: Option<&Observation>,
) -> Result<Decision, Rejection> {
    let run_id_value = Value::String(run_id.to_string());
    identifier(Some(&run_id_value), "run id")?;
    let client = body;
    if client.len() != BODY_KEYS.len() || !BODY_KEYS.iter().all(|k| client.contains_key(*k)) {
        return Err(bad(
            "Publication reconciliation requires job_id, pr_number and idempotency_key",
        ));
    }
    let job_id = identifier(client.get("job_id"), "job id")?.to_string();
    let number = py_int(client.get("pr_number"))
        .filter(|n| (1..=MAX_PR_NUMBER).contains(n))
        .ok_or_else(|| bad("A valid pull request number is required"))?;
    let key = match client.get("idempotency_key") {
        Some(Value::String(k))
            if (1..=160).contains(&k.trim().chars().count()) && !k.chars().any(|c| (c as u32) < 32) =>
        {
            k.clone()
        }
        _ => return Err(bad("A bounded idempotency_key is required")),
    };
    let (receipt_key, digest) = reconcile_receipt(run_id, &job_id, number, &key);

    let first = checkpoint(seams, ctx.view, ctx.config, run_id, &job_id, &receipt_key, &digest)?;
    let observation = match (first, observation) {
        (Checkpoint::Answered(response), _) => return Ok(Decision::reply(Reply::V1(response))),
        (Checkpoint::State(state), None) => {
            let target = text(&state, "target").unwrap_or_default();
            let request = json!({
                "run_id": run_id, "job_id": job_id, "pr_number": number,
                "repo": get(&state, "repo").cloned().unwrap_or(Value::Null),
                "pull_path": format!("/pulls/{number}"),
                "branch_path": format!("/branches/{}", quote(target)),
                "branch_when": "pull_not_merged",
                "expected": state,
            });
            return Ok(Decision::reply(Reply::V1(json!({READ_REPLY_KEY: request}))));
        }
        (Checkpoint::State(_), Some(observation)) => observation,
    };
    let expected = observation.get("expected").cloned().unwrap_or(Value::Null);
    if !expected.is_object() {
        return Err(bad("Invalid publication observation"));
    }
    let observed_at = observation
        .get("observed_at")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_f64)
        .ok_or_else(|| bad("Invalid publication observation"))?;
    let repo = py_str(get(&expected, "repo").unwrap_or(&Value::Null));
    let canonical = format!("https://github.com/{repo}/pull/{number}");
    // PR-BRANCH-NAME-01: the branch the run's pull request came from (its stored name, else the run id's).
    let source = ctx
        .view
        .run(run_id)
        .map(|run| crate::publication::state::source_branch(&run.to_v1()))
        .unwrap_or_else(|| format!("{SOURCE_BRANCH_PREFIX}{run_id}"));
    let row = observation.get("pull").cloned().unwrap_or(Value::Null);
    if !pull_matches(&row, number, &canonical, &source, &expected, &repo) {
        return Err(conflict("The known PR does not match this exact publication"));
    }
    let merged = get(&row, "merged") == Some(&Value::Bool(true));
    if merged {
        let sha = get(&row, "merge_commit_sha")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        if !sha40_text(&py_str(&sha)) {
            return Err(conflict("Merged publication identity is unavailable"));
        }
    } else if get(&row, "merged") != Some(&Value::Bool(false))
        || text(&row, "state") != Some("open")
        || get(&row, "draft") == Some(&Value::Bool(true))
    {
        return Err(conflict("Publication is not a known open or merged PR"));
    } else {
        let branch = observation.get("branch").cloned().unwrap_or(Value::Null);
        let commit = get_or_empty(&branch, "commit");
        if !branch.is_object()
            || !commit.is_object()
            || !py_eq_opt(get(&branch, "name"), get(&expected, "target"))
            || !py_eq_opt(get(commit, "sha"), get(&expected, "base"))
        {
            return Err(conflict("Destination changed; integrate and retest before publication"));
        }
    }
    let head = get(&expected, "head").cloned().unwrap_or(Value::Null);
    let base = get(&expected, "base").cloned().unwrap_or(Value::Null);
    let target = get(&expected, "target").cloned().unwrap_or(Value::Null);
    let result = json!({
        "ok": false, "error": "publication_pending",
        "summary": "Owner reconciled the known PR; verifying its publication outcome",
        "data": {"git": {"base_commit": base, "head": head},
                 "publication_pending": {"pending": true, "pr_number": number, "pr_url": canonical, "head": head,
                     "target_branch": target, "phase": "reconciling", "reconciled_via": "github_api",
                     "confirmed_merged": merged}},
    });

    let current = match checkpoint(seams, ctx.view, ctx.config, run_id, &job_id, &receipt_key, &digest)? {
        Checkpoint::Answered(response) => return Ok(Decision::reply(Reply::V1(response))),
        Checkpoint::State(state) => state,
    };
    let age = seconds(ctx.now) - observed_at;
    if !py_eq(&current, &expected) || !(0.0..=OBSERVATION_FRESH_SECONDS).contains(&age) {
        return Err(conflict("Publication changed during reconciliation; inspect it again"));
    }
    let run = ctx.view.run(run_id).ok_or(Rejection::NotFound)?;
    let step = ctx.view.step(&job_id).ok_or(Rejection::NotFound)?;
    let result = result.as_object().cloned().unwrap_or_default();
    let mut decision = match wait_with(seams, ctx, &run, &step, Some(&result), true)? {
        WaitOutcome::Waiting(decision) | WaitOutcome::Stopped(decision) => decision,
        WaitOutcome::NotResumed => {
            return Err(conflict(
                "Publication cannot safely resume under current enrollment and checks",
            ));
        }
    };
    let response = json!({"ok": true, "run_id": run_id, "job_id": job_id, "pr_number": number,
        "status": "merging", "next_attempt": step.attempt() + 1});
    let receipt = settings::put(&receipt_key, json!({"digest": digest, "response": response}));
    let mut data = Map::new();
    data.insert("job_id".into(), json!(job_id));
    data.insert("pr_number".into(), json!(number));
    data.insert("actor".into(), json!("operator"));
    let reconciled = v1_event("publication.reconciled", data, Some(run_id));
    decision.events.push(receipt);
    decision.events.extend(reconciled);
    decision.reply = Reply::V1(response);
    Ok(decision)
}

fn checkpoint(
    seams: &dyn Seams,
    view: &dyn View,
    config: &crate::config::Config,
    run_id: &str,
    job_id: &str,
    receipt_key: &str,
    digest: &str,
) -> Result<Checkpoint, Rejection> {
    if let Some(prior) = view.setting(receipt_key).filter(crate::entities::run::truthy) {
        if text(&prior, "digest") != Some(digest) {
            return Err(conflict("Reconciliation key was already used for another publication"));
        }
        return Ok(Checkpoint::Answered(
            get(&prior, "response").cloned().unwrap_or(Value::Null),
        ));
    }
    let (Some(run), Some(step)) = (view.run(run_id), view.step(job_id)) else {
        return Err(Rejection::NotFound);
    };
    if step.run_id() != run_id {
        return Err(Rejection::NotFound);
    }
    let r = run.to_v1();
    let job = step.to_v1();
    let zero = json!(0);
    let active = view
        .steps_of_run(run_id)
        .iter()
        .any(|s| matches!(text(&s.to_v1(), "status"), Some("running") | Some("queued")));
    if text(&job, "stage") != Some("merge")
        || !matches!(text(&job, "status"), Some("failed") | Some("lost") | Some("blocked"))
        // A parked run (automatic recovery stopped, v2's `WaitsStops`) is the one that asks for this reconciliation, and
        // is reconciled like a blocked one, as `operator::retry` retries it; resuming the wait moves it to merging.
        || !matches!(text(&r, "status"), Some("failed") | Some("blocked") | Some("parked"))
        || !py_eq(get(&job, "cycle").unwrap_or(&zero), get(&r, "cycle").unwrap_or(&zero))
        || active
    {
        return Err(conflict("Only an inactive failed publication can be reconciled"));
    }
    let workspace = match seams.workspace(view, config, &step) {
        WorkspaceDecision::Ready(w) => w,
        WorkspaceDecision::Refused(reason) => return Err(Rejection::BadRequest(reason)),
    };
    let project = effective_project(view, config, run.project())?.to_v1();
    let field = |v: Option<&Value>| v.cloned().unwrap_or(Value::Null);
    let state = json!({
        "run_id": run_id, "job_id": job_id, "attempt": field(get(&job, "attempt")),
        "cycle": get(&r, "cycle").cloned().unwrap_or(json!(0)), "result_hash": field(get(&job, "result_hash")),
        "head": field(get(&workspace, "expected_commit")), "base": field(get(&r, "base_commit")),
        "target": field(get(&job, "target_branch")), "repo": field(get(&project, "github_repo")),
        "project": field(get(&r, "project")),
    });
    if !is_sha40(get(&state, "head")) || !is_sha40(get(&state, "base")) {
        return Err(conflict("Exact verified publication source is unavailable"));
    }
    Ok(Checkpoint::State(state))
}

/// The PR row names exactly this publication (`publication.py:83-87`): its number and canonical URL, the run's
/// source branch at the verified head in the project's repository, and the enrolled destination.
fn pull_matches(row: &Value, number: i64, canonical: &str, source: &str, expected: &Value, repo: &str) -> bool {
    let head = get_or_empty(row, "head");
    let base = get_or_empty(row, "base");
    let full_name = |side: &Value| -> Option<String> {
        let repo = get_or_empty(side, "repo");
        if !repo.is_object() {
            return None;
        }
        match get(repo, "full_name") {
            None => Some(String::new()),
            Some(Value::String(s)) => Some(casefold(s)),
            Some(_) => None,
        }
    };
    let wanted = casefold(repo);
    row.is_object()
        && head.is_object()
        && base.is_object()
        && py_eq_opt(get(row, "number"), Some(&json!(number)))
        && text(row, "html_url") == Some(canonical)
        && py_eq_opt(get(head, "sha"), get(expected, "head"))
        && text(head, "ref") == Some(source)
        && full_name(head).as_deref() == Some(wanted.as_str())
        && py_eq_opt(get(base, "ref"), get(expected, "target"))
        && full_name(base).as_deref() == Some(wanted.as_str())
}

/// Python's `urllib.parse.quote(text, safe="")`: every byte but `A-Z a-z 0-9 _ . - ~` percent-encoded.
pub fn quote(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
