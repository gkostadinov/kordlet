//! Merge readiness and merge or task follow-ups of a verified run: `swarmhub/publication.py:121-249`.
//!
//! A follow-up integrates a run's exact verified change into the current destination as a new child run; the
//! original completion stays immutable. v1's `prepare_merge_followup` reads the destination branch (and a compare)
//! from GitHub outside any transaction; here that is split in two pure halves around the shell's reads:
//! [`prepare_merge_followup`] answers either the finished preparation or a [`PrepareRead`], and
//! [`finish_merge_followup`] turns the rows the shell read into v1's preparation dict, which the start then checks
//! for freshness exactly as v1 does.

use kordlet_types::TsUs;
use serde_json::{Map, Value, json};

use crate::config::{Config, effective_project};
use crate::engine::{Ctx, Decision, Rejection, on_top};
use crate::entities::run::{self, Run, truthy};
use crate::publication::authority::{PR_POLICIES, branch_name, last_seen_seconds, node_allows, publication_scope};
use crate::publication::reconcile::quote;
use crate::publication::state::{
    ChildSpec, DomainSeams, MERGE_CAPABILITY, OBSERVATION_FRESH_SECONDS, Seams, bad, float, get, get_or_empty,
    is_sha40, py_eq_opt, py_in, py_in_key, seconds, text,
};
use crate::reply::Reply;
use crate::view::{View, put};

/// The only merge command a follow-up publication accepts (`publication.py:148`).
pub const ADAPTER_MERGE: &str = "@adapter:github-merge";

/// The statuses of a child run that no longer counts as the existing follow-up (`publication.py:131`).
const ENDED: [&str; 3] = ["failed", "blocked", "cancelled"];

fn kind_of(request: Option<&Value>) -> Value {
    request
        .and_then(|r| get(r, "kind"))
        .cloned()
        .unwrap_or_else(|| json!("merge"))
}

fn sha256_hex(text: &str) -> String {
    hex::encode(kordlet_types::sha256(text.as_bytes()))
}

/// Every run v1's `store.all("runs")` would list that `_existing` can match (any status but the three ended ones
/// matches, so ended runs are not needed), newest first.
fn runs_newest_first(view: &dyn View) -> Vec<Value> {
    let mut docs: Vec<(Option<u64>, usize, Value)> = view
        .nonterminal_runs()
        .into_iter()
        .map(|r| r.to_v1())
        .chain(
            view.query("run_status", &[kordlet_types::IndexArg::from("completed")])
                .into_iter()
                .map(|d| d.doc),
        )
        .enumerate()
        .map(|(i, doc)| {
            let ordinal = text(&doc, "id").and_then(|id| view.ordinal(&run::KIND, id));
            (ordinal, i, doc)
        })
        .collect();
    docs.sort_by(|a, b| match (a.0, b.0) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.1.cmp(&b.1),
    });
    docs.into_iter().rev().map(|(_, _, doc)| doc).collect()
}

/// v1 `_existing(c, parent, target, head, request)` (`publication.py:121-131`): the newest child run that already
/// integrates this exact source into this target for the same kind of request (and, for a task, the same text).
pub fn existing(view: &dyn View, parent: &Run, target: &Value, head: &Value, request: Option<&Value>) -> Option<Value> {
    let kind = kind_of(request);
    let task_digest = match (request, kind.as_str()) {
        (Some(r), Some("task")) => Some(text(r, "text").map(sha256_hex).unwrap_or_default()),
        _ => None,
    };
    runs_newest_first(view).into_iter().find(|candidate| {
        let continuation = get_or_empty(candidate, "continuation");
        if !continuation.is_object() {
            return false;
        }
        let action_kind = get(continuation, "action_kind")
            .cloned()
            .unwrap_or_else(|| json!("merge"));
        text(continuation, "source_run_id") == Some(parent.id())
            && py_eq_opt(get(continuation, "source_head"), Some(head))
            && text(continuation, "seed_mode") == Some("integration")
            && py_eq_opt(get(candidate, "target_branch"), Some(target))
            && py_eq_opt(Some(&action_kind), Some(&kind))
            && (kind.as_str() != Some("task")
                || py_eq_opt(
                    get(continuation, "task_digest"),
                    task_digest.clone().map(Value::String).as_ref(),
                ))
            && !text(candidate, "status").is_some_and(|s| ENDED.contains(&s))
    })
}

/// v1 `merge_readiness(c, parent, allow_existing=...)` (`publication.py:134-164`): whether this verified run can be
/// published now, as v1's dict (`available`, `source_head`, `target_branch`, and `reason` or `existing_run_id`).
pub fn merge_readiness(
    view: &dyn View,
    config: &Config,
    parent: &Run,
    now: TsUs,
    allow_existing: bool,
) -> Result<Value, Rejection> {
    merge_readiness_with(&DomainSeams, view, config, parent, now, allow_existing)
}

/// [`merge_readiness`] with explicit collaborators.
pub fn merge_readiness_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    parent: &Run,
    now: TsUs,
    allow_existing: bool,
) -> Result<Value, Rejection> {
    let source = seams.verified_source(view, config, parent, false)?;
    let project = effective_project(view, config, parent.project())?.to_v1();
    let p = parent.to_v1();
    let target = [get(&p, "target_branch"), get(&project, "default_target_branch")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| get(&project, "default_target_branch").cloned().unwrap_or(Value::Null));
    let source_head = get(&source, "head").cloned().unwrap_or(Value::Null);
    let base = json!({"available": false, "source_head": source_head, "target_branch": target});
    let with = |extra: Value| -> Value {
        let mut out = base.as_object().cloned().unwrap_or_default();
        if let Value::Object(extra) = extra {
            out.extend(extra);
        }
        Value::Object(out)
    };
    let target_text = target.as_str().unwrap_or_default().to_string();
    let published = match seams.merged_publication(view, config, parent, &source, &target_text) {
        Ok(p) => p,
        Err(_) => {
            return Ok(with(json!({
                "reason": "Recorded publication could not be verified; reconcile it before another merge"
            })));
        }
    };
    if let Some(publication) = published.filter(truthy)
        && !allow_existing
    {
        let target_text = target.as_str().ok_or_else(|| bad("Invalid target branch"))?;
        return Ok(with(json!({
            "reason": format!("This exact verified result is already merged into {target_text}"),
            "already_merged": true, "publication": publication,
        })));
    }
    if get(&project, "merge_enabled") != Some(&Value::Bool(true))
        || !text(&project, "merge_policy").is_some_and(|m| PR_POLICIES.contains(&m))
        || !py_eq_opt(get(&project, "merge_commands"), Some(&json!([[ADAPTER_MERGE]])))
    {
        return Ok(with(json!({
            "reason": "Verified only; enable Merge into task branch in project settings to publish results"
        })));
    }
    let enrolled = || with(json!({"reason": "Choose an enrolled destination branch before merging"}));
    if !truthy(&target) {
        return Ok(enrolled());
    }
    let name = Value::String(branch_name(&target)?.to_string());
    if !py_in_key(&name, &project, "merge_branches").map_err(|_| bad("Invalid merge branches"))? {
        return Ok(enrolled());
    }
    let sync = get_or_empty(&project, "source_sync");
    let synced = if sync.is_object() {
        py_in_key(&target, sync, "branches").map_err(|_| bad("Invalid source synchronization"))?
    } else {
        return Err(bad("Invalid source synchronization"));
    };
    if !synced {
        return Ok(with(
            json!({"reason": "The destination branch is outside enrolled source synchronization"}),
        ));
    }
    // The project's named publisher, or (PUBLISHER-ANY-01) any worker that can publish the target now.
    let publisher = get(&project, "merge_worker").cloned().unwrap_or(Value::Null);
    let publisher_id = publisher.as_str().filter(|_| truthy(&publisher)).unwrap_or_default();
    let candidates: Vec<crate::entities::worker::Worker> = if publisher_id.is_empty() {
        let mut all = view.workers();
        all.sort_by(|a, b| a.id().cmp(b.id()));
        all
    } else {
        view.worker(publisher_id).into_iter().collect()
    };
    let waiting = || with(json!({"reason": "Waiting for the enrolled GitHub publication worker"}));
    let qualifies = |worker: &crate::entities::worker::Worker| {
        let doc = worker.to_v1();
        let scope = publication_scope(
            &doc,
            get(&project, "github_repo").unwrap_or(&Value::Null),
            get(&project, "merge_policy"),
        );
        let stale = seconds(now) - last_seen_seconds(view, worker) > config.fresh_seconds as f64;
        let capable = py_in_key(&json!(MERGE_CAPABILITY), &doc, "capabilities").unwrap_or(false);
        let in_scope = scope
            .as_ref()
            .is_some_and(|s| py_in_key(&target, s, "branches").unwrap_or(false));
        let serves = py_in(&json!(parent.project()), get(&doc, "projects").unwrap_or(&json!([]))).unwrap_or(false);
        !stale && capable && in_scope && serves && node_allows(view, config, worker.id(), Some(parent.project()))
    };
    if !candidates.iter().any(qualifies) {
        return Ok(waiting());
    }
    let mut ready = with(json!({"available": true}));
    if let Some(found) = existing(view, parent, &target, &source_head, None)
        && let Value::Object(map) = &mut ready
    {
        map.insert(
            "existing_run_id".into(),
            get(&found, "id").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(ready)
}

/// What the shell must read from GitHub to finish a merge preparation.
#[derive(Debug, Clone, PartialEq)]
pub struct PrepareRead {
    pub parent_id: String,
    pub source_head: Value,
    pub target_branch: String,
    /// The head of the stored publication of this source, when there is one: the compare base.
    pub integrated: Option<String>,
}

impl PrepareRead {
    /// `GET` path of the destination branch.
    pub fn branch_path(&self) -> String {
        format!("/branches/{}", quote(&self.target_branch))
    }

    /// `GET` path of the compare to read after the branch, when a publication is stored and the branch row names a
    /// head that is a full 40-character lowercase commit id. v1 checks the head before it reads the compare
    /// (`publication.py:187-188`), so a malformed or hostile `sha` never becomes part of a request path.
    pub fn compare_path(&self, branch: &Value) -> Option<String> {
        let sha = get(get_or_empty(branch, "commit"), "sha")?;
        if !is_sha40(Some(sha)) {
            return None;
        }
        let head = sha.as_str()?;
        let integrated = self.integrated.as_deref()?;
        Some(format!("/compare/{integrated}...{head}"))
    }
}

/// The first half of v1 `prepare_merge_followup(c, parent, request, context)` (`publication.py:167-194`).
#[derive(Debug, Clone, PartialEq)]
pub enum Prepare {
    /// An existing follow-up already covers it: v1's preparation dict, complete.
    Ready(Value),
    /// The destination must be read first.
    Read(PrepareRead),
}

/// The first half of v1 `prepare_merge_followup`: merge authority, readiness, the exact source with its bytes, and
/// either the existing follow-up or what to read.
///
/// One ordering differs from v1, because the domain does no I/O: v1 reads the destination branch before it looks
/// up the stored publication, so a destination it cannot verify is reported first. Here the stored publication is
/// looked up first (it decides whether the shell must also read a compare row), so its error, when there is one,
/// is reported before [`finish_merge_followup`] checks the branch. Both refuse; only the text of the refusal can
/// differ.
pub fn prepare_merge_followup(
    view: &dyn View,
    config: &Config,
    parent: &Run,
    request: &Value,
    context: &Value,
    now: TsUs,
) -> Result<Prepare, Rejection> {
    prepare_merge_followup_with(&DomainSeams, view, config, parent, request, context, now)
}

/// [`prepare_merge_followup`] with explicit collaborators.
pub fn prepare_merge_followup_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    parent: &Run,
    request: &Value,
    context: &Value,
    now: TsUs,
) -> Result<Prepare, Rejection> {
    if get(context, "merge") != Some(&Value::Bool(true)) {
        return Err(Rejection::Forbidden("Merge authority is required".to_string()));
    }
    let task = text(request, "kind") == Some("task");
    let readiness = merge_readiness_with(seams, view, config, parent, now, task)?;
    if get(&readiness, "available") != Some(&Value::Bool(true)) {
        return Err(bad(text(&readiness, "reason").unwrap_or_default()));
    }
    let source = seams.verified_source(view, config, parent, true)?;
    let target = get(&readiness, "target_branch").cloned().unwrap_or(Value::Null);
    let head = get(&source, "head").cloned().unwrap_or(Value::Null);
    if let Some(found) = existing(view, parent, &target, &head, Some(request)) {
        return Ok(Prepare::Ready(json!({
            "parent_id": parent.id(), "source_head": head, "target_branch": target,
            "existing_run_id": get(&found, "id").cloned().unwrap_or(Value::Null),
            "observed_at": float(seconds(now)),
        })));
    }
    let target_text = target.as_str().ok_or_else(|| bad("Invalid target branch"))?.to_string();
    let published = seams.merged_publication(view, config, parent, &source, &target_text)?;
    let integrated = published
        .as_ref()
        .and_then(|p| get(p, "head"))
        .filter(|h| is_sha40(Some(h)))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(Prepare::Read(PrepareRead {
        parent_id: parent.id().to_string(),
        source_head: head,
        target_branch: target_text,
        integrated,
    }))
}

/// The second half of v1 `prepare_merge_followup`: the preparation dict from the branch row and, when a publication
/// is stored, the compare row. `observed_at` is the shell's clock after the reads, in epoch seconds.
pub fn finish_merge_followup(
    read: &PrepareRead,
    branch: &Value,
    compare: Option<&Value>,
    observed_at: f64,
) -> Result<Value, Rejection> {
    let head = get(get_or_empty(branch, "commit"), "sha").cloned();
    if !branch.is_object() || !is_sha40(head.as_ref()) || text(branch, "name") != Some(read.target_branch.as_str()) {
        return Err(bad("The current destination revision could not be verified"));
    }
    let already_present = match (&read.integrated, compare) {
        (Some(integrated), Some(compare)) => {
            matches!(text(compare, "status"), Some("ahead") | Some("identical"))
                && text(get_or_empty(compare, "merge_base_commit"), "sha") == Some(integrated.as_str())
        }
        _ => false,
    };
    Ok(json!({
        "parent_id": read.parent_id, "source_head": read.source_head, "target_branch": read.target_branch,
        "base_commit": head, "already_integrated": already_present, "observed_at": float(observed_at),
    }))
}

/// Python's `text.splitlines()[0]`; `None` for text with no line (v1's `IndexError`).
fn first_line(text: &str) -> Option<&str> {
    if text.is_empty() {
        return None;
    }
    let breaks = [
        '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    Some(text.split(|c| breaks.contains(&c)).next().unwrap_or_default())
}

fn clip(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// The prompt of the integration step (`publication.py:218-225`).
pub fn integration_prompt(idea: &str, request: &Value) -> String {
    let mut prompt = format!(
        "Integrate only the previously verified task's change into the current destination branch. \
The worker applies the exact prior base-to-verified-head delta onto the current target base before you start. \
Read repository instructions; resolve integration conflicts while preserving newer destination work. \
Do not merge old branch history, weaken tests, push, merge a PR or deploy. Trusted tests, independent review \
and the enrolled publisher follow automatically. Keep the scope to the original request.\nOriginal request:\n{}",
        clip(idea, 9000)
    );
    if text(request, "kind") == Some("task") {
        prompt.push_str(
            "\n\nAfter preserving the prior verified result, implement this NEW human follow-up within its project scope:\n",
        );
        prompt.push_str(&clip(text(request, "text").unwrap_or_default(), 12000));
    }
    prompt
}

/// v1 `start_merge_followup(c, parent, request, context)` (`publication.py:197-243`): a new integration child of a
/// verified run, or the existing one. The reply is v1's response.
pub fn start_merge_followup(
    ctx: &mut Ctx<'_>,
    parent: &Run,
    request: &Value,
    context: &Value,
) -> Result<Decision, Rejection> {
    start_merge_followup_with(&DomainSeams, ctx, parent, request, context)
}

/// [`start_merge_followup`] with explicit collaborators.
pub fn start_merge_followup_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    parent: &Run,
    request: &Value,
    context: &Value,
) -> Result<Decision, Rejection> {
    if get(context, "merge") != Some(&Value::Bool(true)) {
        return Err(Rejection::Forbidden("Merge authority is required".to_string()));
    }
    let task = text(request, "kind") == Some("task");
    let ready = merge_readiness_with(seams, ctx.view, ctx.config, parent, ctx.now, task)?;
    if get(&ready, "available") != Some(&Value::Bool(true)) {
        return Err(bad(text(&ready, "reason").unwrap_or_default()));
    }
    let source = seams.verified_source(ctx.view, ctx.config, parent, true)?;
    let target = get(&ready, "target_branch").cloned().unwrap_or(Value::Null);
    let head = get(&source, "head").cloned().unwrap_or(Value::Null);
    let prepared = get_or_empty(context, "_publication_preflight");
    let changed = || bad("Merge preparation changed; prepare the exact source and destination again");
    let observed = get(prepared, "observed_at").cloned().unwrap_or(json!(0));
    let age = observed
        .as_f64()
        .filter(|_| !observed.is_boolean())
        .map(|at| seconds(ctx.now) - at)
        .ok_or_else(changed)?;
    if text(prepared, "parent_id") != Some(parent.id())
        || !py_eq_opt(get(prepared, "source_head"), Some(&head))
        || !py_eq_opt(get(prepared, "target_branch"), Some(&target))
        || !(0.0..=OBSERVATION_FRESH_SECONDS).contains(&age)
    {
        return Err(changed());
    }
    if let Some(found) = existing(ctx.view, parent, &target, &head, Some(request)) {
        let card_id = get(&found, "card_id").cloned().ok_or_else(|| bad("card_id"))?;
        let status = if text(&found, "status") == Some("completed") {
            "completed"
        } else {
            "running"
        };
        return Ok(Decision::reply(Reply::V1(json!({
            "run_id": get(&found, "id").cloned().unwrap_or(Value::Null), "card_id": card_id,
            "source_run_id": parent.id(), "source_head": head, "target_branch": target, "status": status,
        }))));
    }
    let project = effective_project(ctx.view, ctx.config, parent.project())?.to_v1();
    let p = parent.to_v1();
    let harness = get(&p, "brain_harness")
        .cloned()
        .unwrap_or_else(|| get(&project, "planner_harness").cloned().unwrap_or(json!("codex")));
    let idea = text(&p, "idea").ok_or_else(|| bad("idea"))?;
    let target_text = target.as_str().ok_or_else(|| bad("Invalid target branch"))?.to_string();
    let plan = json!({"summary": format!("Integrate verified results into {target_text}"), "tasks": [
        {"id": "integrate-results", "title": "Integrate the verified change into the task branch",
         "prompt": integration_prompt(idea, request), "harness": harness, "depends_on": []}]});
    let child_request = if text(request, "kind") == Some("merge") {
        let mut r = request.as_object().cloned().unwrap_or_default();
        r.insert(
            "text".into(),
            json!(format!(
                "Merge verified results into {target_text}.\n\n{}",
                clip(idea, 9000)
            )),
        );
        Value::Object(r)
    } else {
        request.clone()
    };
    let spec = ChildSpec {
        parent_id: parent.id().to_string(),
        request: child_request,
        context: context.clone(),
        base_commit: get(prepared, "base_commit")
            .cloned()
            .ok_or_else(|| bad("base_commit"))?,
        source_context: json!({
            "github_repo": get(&project, "github_repo").cloned().ok_or_else(|| bad("github_repo"))?,
            "branch": target_text,
        }),
        source_head: head.as_str().unwrap_or_default().to_string(),
        source_bundle: get(&source, "bundle").cloned().unwrap_or(Value::Null),
        seed_mode: "integration".to_string(),
        external_plan: plan,
        completion_action: "merge".to_string(),
        target_branch: target_text,
        source_base_commit: get(&source, "base_commit").cloned().unwrap_or(Value::Null),
    };
    let (result, mut events) = seams.create_child(ctx, &spec)?;
    let child_id = text(&result, "run_id").ok_or_else(|| bad("run_id"))?.to_string();
    let child = on_top(ctx, &events, |c| c.view.run(&child_id)).ok_or(Rejection::NotFound)?;
    let title_source = if task { text(request, "text") } else { Some(idea) };
    let title = title_source
        .and_then(first_line)
        .ok_or_else(|| bad("Empty follow-up text"))?;
    let mut doc = child.to_v1();
    if let Value::Object(map) = &mut doc {
        map.insert("publication_requested".into(), Value::Bool(true));
        map.insert("publication_title".into(), json!(clip(title, 180)));
        let continuation = map.entry("continuation").or_insert_with(|| json!({}));
        let Value::Object(cont) = continuation else {
            return Err(bad("continuation"));
        };
        cont.insert("action_kind".into(), kind_of(Some(request)));
        cont.insert(
            "already_integrated".into(),
            json!(get(prepared, "already_integrated") == Some(&Value::Bool(true))),
        );
        if task {
            cont.insert(
                "task_digest".into(),
                json!(sha256_hex(text(request, "text").unwrap_or_default())),
            );
        }
    }
    let updated = Run::from_v1(&doc).map_err(|_| bad("child run"))?;
    events.extend(put(Some(&child), &updated));
    let mut response: Map<String, Value> = result.as_object().cloned().unwrap_or_default();
    response.insert("status".into(), json!("queued"));
    Ok(Decision {
        events,
        reply: Reply::V1(Value::Object(response)),
        ..Decision::empty()
    })
}

/// v1 `start_task_followup(c, parent, request, context)` (`publication.py:246-249`).
pub fn start_task_followup(
    ctx: &mut Ctx<'_>,
    parent: &Run,
    request: &Value,
    context: &Value,
) -> Result<Decision, Rejection> {
    start_task_followup_with(&DomainSeams, ctx, parent, request, context)
}

/// [`start_task_followup`] with explicit collaborators.
pub fn start_task_followup_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    parent: &Run,
    request: &Value,
    context: &Value,
) -> Result<Decision, Rejection> {
    if text(request, "kind") != Some("task") {
        return Err(bad("A new task is required"));
    }
    start_merge_followup_with(seams, ctx, parent, request, context)
}
