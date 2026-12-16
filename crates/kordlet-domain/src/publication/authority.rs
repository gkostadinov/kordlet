//! Publication authority: who may publish what, from local receipts and enrollment only, never a network request.
//!
//! - [`direct_push_allowed`] and [`merge_proof_verified`] are `swarmhub/publication.py:11-27`.
//! - [`publication_scopes`] and [`publication_scope`] are `swarmhub/management.py:18-51`: a worker's private
//!   publication enrollment for one exact repository.
//! - [`authority`] is `_publication_authority` (`controller.py:1109-1160`): the exact Test and Review receipts of the
//!   run's current cycle, the enrolled destination, the verified snapshot and a healthy enrolled publisher.

use kordlet_types::{IndexArg, TsUs};
use serde_json::{Value, json};

use crate::config::{Config, effective_project, effective_projects};
use crate::engine::Rejection;
use crate::entities::run::{Run, truthy};
use crate::entities::step::{self, Step};
use crate::entities::worker::Worker;
use crate::publication::state::{
    DomainSeams, MERGE_CAPABILITY, PR_OPEN_CAPABILITY, PULL_REQUEST_ONLY, PyError, Seams, bad, casefold, get,
    get_or_empty, idea_branch, idea_pull_request, is_sha40, opens_pull_request, pull_request_only, py_eq, py_eq_opt,
    py_in, py_in_key, py_str, scope_names_destination, seconds, source_branch, text, truthy_opt,
};
use crate::sched::workspace::WorkspaceDecision;
use crate::view::View;

/// v1 `board.COMPLETION_ACTIONS` (`swarmhub/board.py:14`).
pub const COMPLETION_ACTIONS: [&str; 3] = ["verify", "merge", "deploy"];
/// The merge policies that publish through a pull request.
pub const PR_POLICIES: [&str; 2] = ["pull_request", "protected_pr"];

/// v1 `direct_push_allowed(project, target)` on JSON, with Python's exceptions: the owner rule of 2026-10-29, only
/// the default branch merges through a PR and other enrolled branches take the verified head directly.
/// IDEAS-01: a live idea branch of the project (never its default branch) takes it directly too, whatever
/// `direct_push` says; the idea's own pull request is what reaches the target.
pub fn direct_push_allowed_json(project: &Value, target: &Value) -> Result<bool, PyError> {
    if !project.is_object() {
        return Err(PyError::Attribute);
    }
    if crate::ideas::is_idea_branch_value(project, target) {
        return Ok(true);
    }
    if get(project, "direct_push") != Some(&Value::Bool(true)) {
        return Ok(false);
    }
    let Some(default) = text(project, "default_branch").filter(|d| !d.is_empty()) else {
        return Ok(false);
    };
    let Some(target_text) = target.as_str() else {
        return Ok(false);
    };
    if target_text == default {
        return Ok(false);
    }
    py_in_key(target, project, "merge_branches")
}

/// [`direct_push_allowed_json`] for the domain, where the project is always a document; an error is `false`.
pub fn direct_push_allowed(project: &Value, target: &str) -> bool {
    direct_push_allowed_json(project, &Value::String(target.to_string())).unwrap_or(false)
}

/// v1 `merge_proof_verified(project, proof)` on JSON, with Python's exceptions: GitHub confirmed this merge, as a
/// merged PR of the project's repository or an enrolled direct fast-forward of a non-default branch.
pub fn merge_proof_verified_json(project: &Value, proof: &Value) -> Result<bool, PyError> {
    if !proof.is_object() || text(proof, "verified_via") != Some("github_api") {
        return Ok(false);
    }
    if text(proof, "method") == Some("direct_push") {
        let target = get(proof, "target_branch").cloned().unwrap_or(Value::Null);
        if !direct_push_allowed_json(project, &target)? {
            return Ok(false);
        }
        let Some(head) = get(proof, "head").filter(|h| h.is_string()) else {
            return Ok(false);
        };
        return Ok(get(proof, "pr_number").is_none() && py_eq_opt(get(proof, "merge_commit"), Some(head)));
    }
    let number = get(proof, "pr_number");
    let positive = match number {
        Some(Value::Number(n)) if n.is_u64() => n.as_u64().is_some_and(|v| v > 0),
        Some(Value::Number(n)) if n.is_i64() => n.as_i64().is_some_and(|v| v > 0),
        _ => false,
    };
    if !positive {
        return Ok(false);
    }
    if !project.is_object() {
        return Err(PyError::Attribute);
    }
    let repo = get(project, "github_repo")
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let canonical = format!(
        "https://github.com/{}/pull/{}",
        py_str(&repo),
        py_str(number.unwrap_or(&Value::Null))
    );
    Ok(text(proof, "pr_url") == Some(canonical.as_str()))
}

/// [`merge_proof_verified_json`] for the domain; an error is `false`.
pub fn merge_proof_verified(project: &Value, proof: &Value) -> bool {
    merge_proof_verified_json(project, proof).unwrap_or(false)
}

/// EMPTY-TARGET-PR-01: the branch a [`PULL_REQUEST_ONLY`] publication opens its pull request into: the branch the
/// run's source was taken from (for a card that never had a target, the project's default branch, see
/// `pipeline::select_source`), else the enrolled source default, else the repository's default branch.
pub fn pull_request_base(project: &Value, run: &Value) -> Option<String> {
    let source = get(get_or_empty(run, "source_context"), "branch");
    let synced = get(get_or_empty(project, "source_sync"), "default_branch");
    [source, synced, get(project, "default_branch")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .and_then(Value::as_str)
        .filter(|b| branch_name(&json!(b)).is_ok())
        .map(str::to_string)
}

/// EMPTY-TARGET-PR-01: GitHub confirmed the pull request of a [`PULL_REQUEST_ONLY`] publication: an open, unmerged
/// pull request of the project's repository from exactly `source` at the tested `head` into `target`, re-read by the
/// worker with its own credential. Never a merge proof: a run that merges needs [`merge_proof_verified`].
pub fn pull_request_proof_verified(project: &Value, proof: &Value, target: &str, head: &str, source: &str) -> bool {
    if !proof.is_object()
        || text(proof, "verified_via") != Some("github_api")
        || text(proof, "method") != Some(PULL_REQUEST_ONLY)
        || get(proof, "pull_request_opened") != Some(&Value::Bool(true))
        || get(proof, "merged") != Some(&Value::Bool(false))
        || text(proof, "target_branch") != Some(target)
        || text(proof, "head") != Some(head)
        || text(proof, "source_branch") != Some(source)
        || target.is_empty()
        || !is_sha40(Some(&json!(head)))
    {
        return false;
    }
    let number = match get(proof, "pr_number") {
        Some(Value::Number(n)) => n.as_u64().filter(|v| *v > 0),
        _ => None,
    };
    let Some(number) = number else {
        return false;
    };
    let repo = text(project, "github_repo").unwrap_or_default();
    !repo.is_empty() && text(proof, "pr_url") == Some(format!("https://github.com/{repo}/pull/{number}").as_str())
}

/// v1 `github_api.branch_name` (`swarmhub/github_api.py:21-28`): a branch name GitHub and git both accept.
pub fn branch_name(value: &Value) -> Result<&str, Rejection> {
    let invalid = || bad("Invalid target branch");
    let name = value.as_str().ok_or_else(invalid)?;
    let chars = name.chars().count();
    if !(1..=240).contains(&chars)
        || name.starts_with(['-', '/', '.'])
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
    {
        return Err(invalid());
    }
    if name
        .chars()
        .any(|c| (c as u32) <= 32 || c as u32 == 127 || "~^:?*[\\".contains(c))
        || name.contains("..")
        || name.contains("@{")
        || name.contains("//")
        || name == "@"
    {
        return Err(invalid());
    }
    if name
        .split('/')
        .any(|part| part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(invalid());
    }
    Ok(name)
}

/// Whether `projects.normalize_repo(repo) == repo` (`swarmhub/projects.py:133-151`): the text is already a plain
/// `owner/name` that normalisation leaves unchanged.
pub fn is_normal_repo(repo: &str) -> bool {
    if repo.chars().count() > 240 || repo.chars().any(|c| (c as u32) <= 32) {
        return false;
    }
    // Every prefix normalisation rewrites changes the text, and a `.git` suffix is removed.
    if repo.starts_with("github.com/") || repo.starts_with("git@github.com:") || repo.starts_with("https://") {
        return false;
    }
    if repo.ends_with(".git") {
        return false;
    }
    let part_ok = |part: &str| {
        let bytes = part.as_bytes();
        (1..=100).contains(&bytes.len())
            && bytes[0].is_ascii_alphanumeric()
            && bytes[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    match repo.split_once('/') {
        Some((owner, name)) => part_ok(owner) && part_ok(name),
        None => false,
    }
}

/// v1 `management.publication_scopes(value)` (`swarmhub/management.py:18-39`): the validated, normalised scopes
/// (repository case-folded, branches de-duplicated in order), or `None` where v1 raises.
pub fn publication_scopes(value: &Value) -> Option<Vec<Value>> {
    let items = value.as_array().filter(|items| items.len() <= 32)?;
    let mut clean = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in items {
        let map = item.as_object()?;
        if map.len() != 3 || !["repo", "branches", "policy"].iter().all(|k| map.contains_key(*k)) {
            return None;
        }
        let repo = map["repo"].as_str()?;
        if !is_normal_repo(repo) || repo.chars().count() > 201 {
            return None;
        }
        let repo = casefold(repo);
        let policy = map["policy"].as_str().filter(|p| PR_POLICIES.contains(p))?;
        let branches = map["branches"].as_array().filter(|b| (1..=100).contains(&b.len()))?;
        if seen.contains(&repo) {
            return None;
        }
        let mut names: Vec<String> = Vec::new();
        for branch in branches {
            let name = branch_name(branch).ok()?.to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        clean.push(json!({"repo": repo, "branches": names, "policy": policy}));
        seen.push(repo);
    }
    Some(clean)
}

/// v1 `management.publication_scope(worker, repo, policy)` (`swarmhub/management.py:42-51`): the worker's private
/// enrollment for exactly this repository (and policy, when one is given), never a global capability.
pub fn publication_scope(worker: &Value, repo: &Value, policy: Option<&Value>) -> Option<Value> {
    if !py_in_key(&json!(MERGE_CAPABILITY), worker, "capabilities").unwrap_or(false) {
        return None;
    }
    let scopes = publication_scopes(get(worker, "publication_scopes").unwrap_or(&Value::Array(Vec::new())))?;
    let wanted = casefold(&py_str(repo));
    scopes.into_iter().find(|item| {
        text(item, "repo") == Some(wanted.as_str())
            && match policy {
                None | Some(Value::Null) => true,
                Some(p) => py_eq_opt(get(item, "policy"), Some(p)),
            }
    })
}

/// v1 `board.completion_action(project)` (`swarmhub/board.py:17-22`): the project's trusted completion action.
pub fn completion_action(project: &Value) -> Result<String, Rejection> {
    let fallback = if truthy_opt(get(project, "auto_deploy")) {
        "deploy"
    } else {
        "merge"
    };
    let action = get(project, "completion_action").cloned().unwrap_or(json!(fallback));
    match action.as_str() {
        Some(a) if COMPLETION_ACTIONS.contains(&a) => Ok(a.to_string()),
        _ => Err(bad("completion_action must be verify, merge or deploy")),
    }
}

/// v1 `Management._node_allows(worker_id, project)` (`swarmhub/management.py:146-150`): an enrolled node that is
/// revoked or disabled allows nothing; one that names its projects allows only those.
pub fn node_allows(view: &dyn View, config: &Config, worker_id: &str, project: Option<&str>) -> bool {
    let node = view.node(worker_id).map(|n| n.to_v1());
    if let Some(node) = &node
        && (truthy_opt(get(node, "revoked")) || get(node, "enabled") == Some(&Value::Bool(false)))
    {
        return false;
    }
    let (Some(project), Some(node)) = (project.filter(|p| !p.is_empty()), node) else {
        return true;
    };
    let needle = Value::String(project.to_string());
    match get(&node, "projects") {
        Some(projects) => py_in(&needle, projects).unwrap_or(false),
        None => effective_projects(view, config).contains_key(project),
    }
}

/// Epoch seconds of a worker's last contact: the liveness row, else the document's `last_seen`, else 0.
pub fn last_seen_seconds(view: &dyn View, worker: &Worker) -> f64 {
    view.worker_seen(worker.id())
        .map(seconds)
        .or_else(|| worker.last_seen.get().and_then(serde_json::Number::as_f64))
        .unwrap_or(0.0)
}

/// The refusal of the clockless [`authority`] shim, which names the function to call instead.
pub const UNCLOCKED_AUTHORITY: &str =
    "Publication authority needs the controller clock: call publication::authority::authority_at with ctx.now";

/// v1 `_publication_authority(run, job, require_available=..., completed_receipt=...)`: P1-01's seam signature,
/// kept so the callers that compile against it (P1-02 claim and complete, P1-08 CI recovery) keep compiling.
///
/// v1 reads `time.time()` for the publisher's freshness, and this signature has no clock, so it cannot answer.
/// Callers pass `ctx.now` to [`authority_at`]; P1-12 replaces the remaining calls and deletes this shim. Until
/// then it fails closed: a caller that still reaches it is refused, never answered without a clock and never
/// panicked on the writer thread.
pub fn authority(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    require_available: bool,
    completed_receipt: bool,
) -> Result<Value, Rejection> {
    let _ = (view, config, run, step, require_available, completed_receipt);
    Err(Rejection::Forbidden(UNCLOCKED_AUTHORITY.to_string()))
}

/// v1 `_publication_authority(run, job, require_available=..., completed_receipt=...)` at `now`: v1's `expected`,
/// `{"head", "base_commit", "target_branch", "repo"}`, or v1's `ValueError` text as a 400.
///
/// `now` is v1's `time.time()`: a publisher must be fresh at `now` when `require_available`, and with
/// `require_available` false its last contact is taken as `now`.
pub fn authority_at(
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    require_available: bool,
    completed_receipt: bool,
    now: TsUs,
) -> Result<Value, Rejection> {
    authority_with(
        &DomainSeams,
        view,
        config,
        run,
        step,
        require_available,
        completed_receipt,
        now,
    )
}

/// [`authority_at`] with explicit collaborators.
#[allow(clippy::too_many_arguments)]
pub fn authority_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    run: &Run,
    step: &Step,
    require_available: bool,
    completed_receipt: bool,
    now: TsUs,
) -> Result<Value, Rejection> {
    let r = run.to_v1();
    let job = step.to_v1();
    let p = effective_project(view, config, run.project())?.to_v1();
    let target = get(&job, "target_branch").cloned().unwrap_or(Value::Null);
    let zero = json!(0);
    let outside = || bad("Publication is outside current owner authorization");
    let action_ok = |a: Option<&str>| matches!(a, Some("merge") | Some("deploy"));
    let terminal_merge = match get(&r, "terminal_permissions") {
        None => Value::Bool(true),
        Some(Value::Object(map)) => map.get("merge").cloned().unwrap_or(Value::Bool(true)),
        Some(_) => return Err(outside()),
    };
    if text(&job, "stage") != Some("merge")
        || !py_eq_opt(get(&job, "run_id"), get(&r, "id"))
        || !py_eq(get(&job, "cycle").unwrap_or(&zero), get(&r, "cycle").unwrap_or(&zero))
        || text(&r, "status") == Some("cancelled")
        || !action_ok(text(&r, "completion_action"))
    {
        return Err(outside());
    }
    if !action_ok(Some(completion_action(&p)?.as_str())) {
        return Err(outside());
    }
    // EMPTY-TARGET-PR-01: a card without a target branch opens a pull request into the branch its source came from
    // and merges nothing. The run and its merge step must agree on that mode, and its destination is exactly that
    // branch, which need not be a merge branch: nothing is merged into it.
    let pr_only = pull_request_only(&r);
    if pr_only != pull_request_only(&job) || idea_branch(&r) != idea_branch(&job) {
        return Err(outside());
    }
    if idea_pull_request(&r) != idea_pull_request(&job) {
        return Err(outside());
    }
    let merges = text(&r, "completion_action") == Some("merge");
    // IDEAS-01: a card of an idea publishes into its live idea branch by the owner's commit of the plan; that branch
    // is no merge branch and the card's own merge permission does not gate it.
    let idea = !pr_only && idea_branch(&r) && crate::ideas::is_idea_branch_value(&p, &target);
    let destination_ok = if pr_only {
        merges && pull_request_base(&p, &r).is_some_and(|base| target.as_str() == Some(base.as_str()))
    } else if idea_branch(&r) {
        // IDEAS-01: a card of an idea lands only in the branch of its own live idea.
        merges && crate::idea_finish::of_run(view, &r).is_some_and(|i| target.as_str() == Some(i.branch()))
    } else if idea_pull_request(&r) {
        // IDEAS-01: the finish run opens its pull request from its idea branch into the idea's target; one GitHub
        // merges on its own must go into an enrolled merge branch.
        let auto_merge = get(&job, "pr_auto_merge") == Some(&Value::Bool(true));
        // Only the turning off of GitHub's auto-merge reaches the pull request of an idea that is no longer live.
        let disable_only = text(&job, crate::idea_finish::FOLLOWUP_KEY) == Some(crate::idea_finish::FOLLOWUP_DISABLE);
        let found = if disable_only {
            crate::idea_finish::finish_lineage(view, &r).filter(|_| !auto_merge)
        } else {
            crate::idea_finish::finish_of_run(view, &r)
        };
        merges
            && found.is_some_and(|i| target.as_str() == Some(i.target()) && source_branch(&r) == i.branch())
            && (!auto_merge || py_in_key(&target, &p, "merge_branches").map_err(|_| outside())?)
    } else {
        py_in_key(&target, &p, "merge_branches").map_err(|_| outside())?
    };
    if (terminal_merge != Value::Bool(true) && !idea)
        || get(&p, "merge_enabled") != Some(&Value::Bool(true))
        || !text(&p, "merge_policy").is_some_and(|m| PR_POLICIES.contains(&m))
        || !truthy_opt(get(&p, "merge_commands"))
        || !truthy(&target)
        || !py_eq_opt(Some(&target), get(&r, "target_branch"))
        || !destination_ok
    {
        return Err(outside());
    }
    let lookup = |key: &str| text(&r, key).and_then(|id| view.step(id)).map(|s| s.to_v1());
    let test = lookup("tested_job_id");
    let review = lookup("review_job_id");
    let head = get(&r, "verified_commit").cloned().unwrap_or(Value::Null);
    let base = get(&r, "base_commit").cloned().unwrap_or(Value::Null);
    if !is_sha40(Some(&head)) || !is_sha40(Some(&base)) {
        return Err(bad("Exact publication revisions are unavailable"));
    }
    let receipts = || bad("Exact successful Test and Review receipts are required");
    for (item, stage) in [(&test, "test"), (&review, "review")] {
        let Some(item) = item else {
            return Err(receipts());
        };
        let result = get_or_empty(item, "result");
        if !result.is_object() {
            return Err(receipts());
        }
        let data = get_or_empty(result, "data");
        let git = if data.is_object() {
            get_or_empty(data, "git")
        } else {
            return Err(receipts());
        };
        if !git.is_object() {
            return Err(receipts());
        }
        if !py_eq_opt(get(item, "run_id"), get(&r, "id"))
            || !py_eq_opt(get(item, "project"), get(&r, "project"))
            || text(item, "stage") != Some(stage)
            || !py_eq(get(item, "cycle").unwrap_or(&zero), get(&r, "cycle").unwrap_or(&zero))
            || text(item, "status") != Some("succeeded")
            || get(result, "ok") != Some(&Value::Bool(true))
            || !py_eq_opt(get(git, "head"), Some(&head))
            || !py_eq_opt(get(git, "base_commit"), Some(&base))
        {
            return Err(receipts());
        }
    }
    let (Some(test), Some(review)) = (test, review) else {
        return Err(receipts());
    };
    let chain = || bad("Publication prerequisite chain is not approved");
    let test_id = get(&test, "id").cloned().unwrap_or(Value::Null);
    let review_id = get(&review, "id").cloned().unwrap_or(Value::Null);
    if !py_in_key(&test_id, &review, "depends_on").map_err(|_| chain())?
        || !py_in_key(&review_id, &job, "depends_on").map_err(|_| chain())?
    {
        return Err(chain());
    }
    let review_result = get_or_empty(&review, "result").as_object().cloned().unwrap_or_default();
    if seams.structured(&review_result)?.get("approved") != Some(&Value::Bool(true)) {
        return Err(chain());
    }
    let test_step = Step::from_v1(&test).map_err(|_| receipts())?;
    let test_result = get_or_empty(&test, "result").clone();
    seams.check_evidence(view, config, &test_step, &test_result)?;
    let bundle = get(get_or_empty(get_or_empty(&test_result, "data"), "git"), "bundle");
    if !py_eq(&head, &base) {
        seams.verify_bundle(view, run, &test_step, bundle)?;
    }
    // The publisher: the project's named publisher, the worker the step is pinned to, or the worker that holds or
    // ran it. PUBLISHER-ANY-01: a project without a named publisher pins nothing, so before a worker holds the step
    // any worker that passes every check below may publish it.
    let publisher = [
        get(&p, "merge_worker"),
        get(get_or_empty(&job, "requirements"), "worker_id"),
        get(&job, "worker_id"),
    ]
    .into_iter()
    .flatten()
    .find(|v| truthy(v))
    .cloned()
    .unwrap_or(Value::Null);
    let candidates: Vec<Worker> = if truthy(&publisher) {
        publisher.as_str().and_then(|id| view.worker(id)).into_iter().collect()
    } else {
        let mut all = view.workers();
        all.sort_by(|a, b| a.id().cmp(b.id()));
        all
    };
    match seams.workspace(view, config, step) {
        WorkspaceDecision::Ready(workspace) => {
            if !py_eq_opt(get(&workspace, "expected_commit"), Some(&head)) {
                return Err(bad("Publication source no longer matches the verified snapshot"));
            }
        }
        WorkspaceDecision::Refused(reason) => return Err(Rejection::BadRequest(reason)),
    }
    let unhealthy = || bad("The exact publication worker is not currently authorized and healthy");
    if candidates.is_empty() {
        return Err(unhealthy());
    }
    let mut admission_run = run.clone();
    if completed_receipt && truthy_opt(get(&r, "ci_recovery_root_run_id")) {
        admission_run.unset("ci_recovery_root_run_id");
        admission_run.unset("ci_recovery_root_card_id");
    }
    let fresh_at = if require_available { None } else { Some(now) };
    let assigned = get(&job, "worker_id").unwrap_or(&Value::Null);
    let admits = |worker: &Worker| {
        let worker_doc = worker.to_v1();
        let scope = publication_scope(
            &worker_doc,
            get(&p, "github_repo").unwrap_or(&Value::Null),
            get(&p, "merge_policy"),
        );
        let mut admission_worker = worker.clone();
        if let Some(at) = fresh_at {
            match serde_json::Number::from_f64(seconds(at)) {
                Some(n) => admission_worker.last_seen.set(n),
                None => admission_worker.last_seen.remove(),
            }
        }
        // A pull request that merges nothing needs the worker's publication scope for the repository and policy; a
        // merge needs it for the destination branch too.
        // IDEAS-01: so does a landing in an idea branch, and an idea pull request GitHub does not merge on its own.
        let in_scope = scope.as_ref().is_some_and(|s| {
            pr_only || !scope_names_destination(&job) || py_in_key(&target, s, "branches").unwrap_or(false)
        });
        // PR-OPEN-CAPABILITY-01: a pull request that merges nothing needs a worker that implements that mode.
        let opens = opens_pull_request(&job, &r);
        let capable = py_in_key(&json!(MERGE_CAPABILITY), &worker_doc, "capabilities").unwrap_or(false)
            && (!opens || py_in_key(&json!(PR_OPEN_CAPABILITY), &worker_doc, "capabilities").unwrap_or(false));
        if !in_scope || !capable {
            return false;
        }
        let admission = AdmissionView {
            base: view,
            run: &admission_run,
            worker: &admission_worker,
            seen: fresh_at,
        };
        let eligible = seams.eligible(&admission, step, &admission_worker, config, now);
        eligible && (assigned.is_null() || py_eq(assigned, &json!(worker.id())))
    };
    if !candidates.iter().any(admits) {
        return Err(unhealthy());
    }
    let repo = get(&p, "github_repo").cloned().ok_or_else(|| bad("github_repo"))?;
    Ok(json!({"head": head, "base_commit": base, "target_branch": target, "repo": repo}))
}

/// The view v1's `_eligible(job, admission_run, [admission_worker], [])` sees: the admission run in place of the
/// stored one, the admission worker (fresh at `now` when availability is not required), and no running jobs, since
/// v1 passes an empty job list and so counts no capacity or parallelism against the publisher.
struct AdmissionView<'a> {
    base: &'a dyn View,
    run: &'a Run,
    worker: &'a Worker,
    seen: Option<TsUs>,
}

impl View for AdmissionView<'_> {
    fn run(&self, id: &str) -> Option<Run> {
        if id == self.run.id() {
            Some(self.run.clone())
        } else {
            self.base.run(id)
        }
    }
    fn step(&self, id: &str) -> Option<Step> {
        self.base.step(id)
    }
    fn steps_of_run(&self, run_id: &str) -> Vec<Step> {
        // v1's empty job list: no running step counts against the per-run parallel cap either.
        self.base
            .steps_of_run(run_id)
            .into_iter()
            .filter(|s| s.status() != Some(step::StepStatus::Running))
            .collect()
    }
    fn card(&self, id: &str) -> Option<crate::entities::card::Card> {
        self.base.card(id)
    }
    fn worker(&self, id: &str) -> Option<Worker> {
        if id == self.worker.id() {
            Some(self.worker.clone())
        } else {
            self.base.worker(id)
        }
    }
    fn workers(&self) -> Vec<Worker> {
        vec![self.worker.clone()]
    }
    fn node(&self, id: &str) -> Option<crate::entities::node::Node> {
        self.base.node(id)
    }
    fn project(&self, id: &str) -> Option<crate::entities::project::Project> {
        self.base.project(id)
    }
    fn setting(&self, key: &str) -> Option<Value> {
        self.base.setting(key)
    }
    fn queued_steps(&self) -> Vec<Step> {
        self.base.queued_steps()
    }
    fn running_steps(&self) -> Vec<Step> {
        Vec::new()
    }
    fn nonterminal_runs(&self) -> Vec<Run> {
        self.base.nonterminal_runs()
    }
    fn messages_of_run(&self, run_id: &str) -> Vec<crate::entities::message::Message> {
        self.base.messages_of_run(run_id)
    }
    fn idem(&self, scope: &str, key: &str) -> Option<kordlet_types::IdemReceipt> {
        self.base.idem(scope, key)
    }
    fn entity(&self, kind: kordlet_types::EntityKind, id: &str) -> Option<Value> {
        self.base.entity(kind, id)
    }
    fn query(&self, index: &str, args: &[IndexArg]) -> Vec<kordlet_types::EntityDoc> {
        let docs = self.base.query(index, args);
        match self.base.index_spec(index) {
            Some(spec) if spec.kind == step::KIND => docs
                .into_iter()
                .filter(|d| text(&d.doc, "status") != Some("running"))
                .collect(),
            _ => docs,
        }
    }
    fn lease(&self, step_id: &str) -> Option<kordlet_types::LeaseState> {
        self.base.lease(step_id)
    }
    fn worker_seen(&self, worker_id: &str) -> Option<TsUs> {
        match self.seen {
            Some(at) if worker_id == self.worker.id() => Some(at),
            _ => self.base.worker_seen(worker_id),
        }
    }
    fn volatile(&self, kind: kordlet_types::EntityKind, id: &str, key: &str) -> Option<Value> {
        self.base.volatile(kind, id, key)
    }
    fn ordinal(&self, kind: &kordlet_types::EntityKind, id: &str) -> Option<u64> {
        self.base.ordinal(kind, id)
    }
    fn index_spec(&self, name: &str) -> Option<kordlet_types::IndexSpec> {
        self.base.index_spec(name)
    }
}
