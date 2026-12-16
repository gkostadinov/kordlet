//! The dispatch workspace of a step: v1 `_workspace` (`controller.py:591-683`) and the enrolled source selection it
//! checks (`swarmhub/source_sync.py:12-75`).
//!
//! The workspace is what a worker checks out before it runs a step: the run's base commit, the git bundles of the
//! earlier steps to apply, the head the result must reach, the enrolled source branch, and for a carried-forward
//! change the integration to perform. v1 raises `ValueError` or `ConfigError` when the step may not be dispatched;
//! the claim blocks the step with that text (`controller.py:740-744`). That is [`WorkspaceDecision::Refused`].
//!
//! Two inputs belong to other owners and arrive through [`WorkspaceDeps`]: the delegated CI source of an answer
//! (`ci_recovery.resolve_delegate`) and the integrity check of a source checkpoint bundle
//! (`_recovery_verify_bundle`).

use serde_json::{Map, Value, json};

use crate::config::{Config, effective_projects};
use crate::entities::run::{Run, V1Entity, truthy};
use crate::entities::step::Step;
use crate::sched::eligible::branch_name;
use crate::sched::eligible::py::{equal, field, map_of};
use crate::view::View;

/// What `_workspace` decides for a step.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkspaceDecision {
    /// The workspace dict v1 hands to the worker (base, expected head, bundles, source).
    Ready(Value),
    /// v1 raised `ValueError` or `ConfigError`: the step cannot be dispatched, with v1's text.
    Refused(String),
}

/// The parts of `_workspace` other packages own.
pub trait WorkspaceDeps {
    /// v1 `ci_recovery.resolve_delegate(c, run)` (`swarmhub/ci_recovery.py:523-538`): the CI-repair or
    /// destination-update run that completed this run, `Ok(None)` when it has none, or v1's error text.
    fn resolve_delegate(&self, view: &dyn View, run: &Run) -> Result<Option<Run>, String>;
    /// v1 `_recovery_verify_bundle(run, owner, bundle)` (`controller.py:1598-1609`): the bundle is the artifact
    /// `owner` uploaded for `run`, with the recorded hash; or v1's error text.
    fn verify_bundle(&self, view: &dyn View, run: &Run, owner: &Step, bundle: &Value) -> Result<(), String>;
}

/// [`WorkspaceDeps`] for callers that have no delegated CI source to offer: every delegated source is refused with
/// v1's text, and every source bundle with v1's integrity text.
#[derive(Debug, Clone, Copy, Default)]
pub struct WithoutDelegation;

impl WorkspaceDeps for WithoutDelegation {
    fn resolve_delegate(&self, _: &dyn View, _: &Run) -> Result<Option<Run>, String> {
        Ok(None)
    }
    fn verify_bundle(&self, _: &dyn View, _: &Run, _: &Step, _: &Value) -> Result<(), String> {
        Err("Source checkpoint integrity differs".to_string())
    }
}

/// v1 `_workspace(job, run)` (`controller.py:591-683`).
pub fn workspace(
    view: &dyn View,
    config: &Config,
    step: &Step,
    run: &Run,
    deps: &dyn WorkspaceDeps,
) -> WorkspaceDecision {
    match build(view, config, step, run, deps) {
        Ok(ws) => WorkspaceDecision::Ready(ws),
        Err(text) => WorkspaceDecision::Refused(text),
    }
}

/// The delegated CI source and the source bundle as the controller has them on record: CI recovery's
/// `resolve_delegate` and the recorded metadata of the bundle (`publication::state::verify_bundle_metadata`). The
/// bytes of a bundle are checked at claim time by the shell.
struct Recorded<'a> {
    config: &'a Config,
}

fn refusal_text(rejection: crate::engine::Rejection) -> String {
    match rejection {
        crate::engine::Rejection::BadRequest(text)
        | crate::engine::Rejection::Forbidden(text)
        | crate::engine::Rejection::Conflict(text) => text,
        _ => "Delegated CI source authority is not available".to_string(),
    }
}

impl WorkspaceDeps for Recorded<'_> {
    fn resolve_delegate(&self, view: &dyn View, run: &Run) -> Result<Option<Run>, String> {
        match crate::ci_recovery::resolve_delegate(view, self.config, &run.to_v1()).map_err(refusal_text)? {
            Some(delegate) => Run::from_v1(&delegate)
                .map(Some)
                .map_err(|_| "Delegated CI source authority is not available".to_string()),
            None => Ok(None),
        }
    }

    fn verify_bundle(&self, view: &dyn View, run: &Run, owner: &Step, bundle: &Value) -> Result<(), String> {
        crate::publication::state::verify_bundle_metadata(view, run, owner, Some(bundle)).map_err(refusal_text)
    }
}

/// [`workspace`] for a caller that holds only the step: the run is read from the view, and a delegated CI source and
/// a source bundle are checked against what the controller recorded ([`Recorded`]). A step whose run is missing is
/// refused with v1's text.
pub fn workspace_of(view: &dyn View, config: &Config, step: &Step) -> WorkspaceDecision {
    match view.run(step.run_id()) {
        Some(run) => workspace(view, config, step, &run, &Recorded { config }),
        None => WorkspaceDecision::Refused("Run not found".to_string()),
    }
}

/// `result.get("data", {}).get("git", {}).get(key)`.
fn git_of<'a>(job: &'a Value, key: &str) -> &'a Value {
    let result = map_of(field(job, "result"));
    field(map_of(field(map_of(field(result, "data")), "git")), key)
}

fn contains_value(list: &[Value], item: &Value) -> bool {
    list.iter().any(|b| equal(b, item))
}

fn build(view: &dyn View, config: &Config, step: &Step, run: &Run, deps: &dyn WorkspaceDeps) -> Result<Value, String> {
    let job = step.to_v1();
    let run_doc = run.to_v1();
    let all_jobs: Vec<Value> = view.steps_of_run(run.id()).iter().map(V1Entity::to_v1).collect();
    let stage = field(&job, "stage").as_str().unwrap_or_default();
    let mut bundles: Vec<Value> = Vec::new();
    let mut expected = Value::Null;
    let gate = job.as_object().and_then(crate::workflow::lead::parallel_gate);
    // `WorkflowTemplates`: a template run's review checks out the source of the phase it depends on.
    let reviewed = job
        .as_object()
        .and_then(|j| crate::workflow::engine::review_source(j, &all_jobs));
    match (stage, gate) {
        // `ParallelGates`: a review started beside its test checks out the implementation it was started on.
        ("review", Some(gate)) => {
            expected = gate.get("head").cloned().unwrap_or(Value::Null);
            if let Some(bundle) = gate.get("bundle").filter(|b| truthy(b)) {
                bundles = vec![bundle.clone()];
            }
        }
        // `WorkflowTemplates`: likewise a template run's capture, agent turn or observation.
        ("review" | "capture" | "answer" | "observe", None) if reviewed.is_some() => {
            let source = reviewed.unwrap_or(&Value::Null);
            expected = git_of(source, "head").clone();
            let bundle = git_of(source, "bundle");
            if truthy(bundle) {
                bundles = vec![bundle.clone()];
            }
        }
        ("review" | "deploy" | "answer" | "merge" | "capture", _) => {
            let last = all_jobs.iter().rev().find(|j| {
                field(j, "stage").as_str() == Some("test") && field(j, "status").as_str() == Some("succeeded")
            });
            if let Some(test) = last {
                expected = git_of(test, "head").clone();
                let bundle = git_of(test, "bundle");
                if truthy(bundle) {
                    bundles = vec![bundle.clone()];
                }
            }
        }
        ("test", _) => {
            let implementations: Vec<&Value> = all_jobs
                .iter()
                .filter(|j| {
                    field(j, "stage").as_str() == Some("implement")
                        && equal(field(j, "cycle"), field(&job, "cycle"))
                        && field(j, "status").as_str() == Some("succeeded")
                })
                .collect();
            let depended: Vec<&Value> = implementations
                .iter()
                .flat_map(|j| field(j, "depends_on").as_array().into_iter().flatten())
                .collect();
            bundles = implementations
                .iter()
                .filter(|j| !depended.iter().any(|d| equal(d, field(j, "id"))))
                .map(|j| git_of(j, "bundle").clone())
                .collect();
        }
        ("implement", _) => {
            let mut seen: Vec<String> = Vec::new();
            for dep in field(&job, "depends_on").as_array().into_iter().flatten() {
                visit(&all_jobs, dep, &mut seen, &mut bundles)?;
            }
            let repair = field(&job, "repair_bundle");
            if truthy(repair) {
                bundles.push(repair.clone());
            }
            for bundle in field(&job, "merge_bundles").as_array().into_iter().flatten() {
                if !contains_value(&bundles, bundle) {
                    bundles.push(bundle.clone());
                }
            }
            let failed = field(map_of(field(&job, "result")), "ok") == &Value::Bool(false);
            if truthy(field(&job, "attempt")) && failed {
                let checkpoint = git_of(&job, "bundle");
                if truthy(checkpoint) {
                    bundles.push(checkpoint.clone());
                }
            }
        }
        _ => {}
    }
    let mut ws = Map::new();
    ws.insert("base_commit".to_string(), field(&run_doc, "base_commit").clone());
    ws.insert(
        "bundles".to_string(),
        Value::Array(bundles.into_iter().filter(truthy).collect()),
    );
    ws.insert("expected_commit".to_string(), expected);
    let mut source_run = run_doc.clone();
    if stage == "answer" && truthy(field(&job, "delegated_source")) {
        let delegated = deps.resolve_delegate(view, run)?.map(|r| r.to_v1());
        let seed = field(&job, "delegated_source");
        let matches = delegated.as_ref().is_some_and(|d| {
            field(seed, "source_run_id") == field(d, "id")
                && field(seed, "head") == field(d, "verified_commit")
                && field(seed, "base_commit") == field(d, "base_commit")
                && field(seed, "source_context") == field(d, "source_context")
        });
        if !matches {
            return Err("Answer source differs from the validated CI completion".to_string());
        }
        let bundle = field(seed, "bundle");
        if truthy(bundle) {
            deps.verify_bundle(view, run, step, bundle)?;
        }
        ws.insert("base_commit".to_string(), field(seed, "base_commit").clone());
        ws.insert("expected_commit".to_string(), field(seed, "head").clone());
        let seeded = if truthy(bundle) {
            vec![bundle.clone()]
        } else {
            Vec::new()
        };
        ws.insert("bundles".to_string(), Value::Array(seeded));
        if let Value::Object(map) = &mut source_run {
            map.insert("base_commit".to_string(), field(seed, "base_commit").clone());
            map.insert("source_context".to_string(), field(seed, "source_context").clone());
        }
    }
    let prerequisite = map_of(field(&run_doc, "prerequisite_seed"));
    if matches!(stage, "plan" | "implement") && truthy(prerequisite) {
        let list = ws_bundles(&mut ws);
        for bundle in field(prerequisite, "bundles").as_array().into_iter().flatten().rev() {
            if !contains_value(list, bundle) {
                list.insert(0, bundle.clone());
            }
        }
        let heads = field(prerequisite, "heads").as_array();
        if stage == "plan"
            && let Some([head]) = heads.map(Vec::as_slice)
        {
            ws.insert("expected_commit".to_string(), head.clone());
        }
    }
    let ancestors = field(&run_doc, "required_ancestor_commits");
    if truthy(ancestors) {
        ws.insert("required_ancestor_commits".to_string(), ancestors.clone());
    }
    let continuation = map_of(field(&run_doc, "continuation"));
    let seed_mode = field(continuation, "seed_mode").as_str();
    if seed_mode == Some("snapshot") && matches!(stage, "plan" | "implement") {
        let bundle = field(continuation, "bundle");
        let list = ws_bundles(&mut ws);
        if truthy(bundle) && !contains_value(list, bundle) {
            list.insert(0, bundle.clone());
        }
        if stage == "plan" {
            ws.insert(
                "expected_commit".to_string(),
                field(continuation, "source_head").clone(),
            );
        }
    } else if seed_mode == Some("integration")
        && !truthy(field(continuation, "already_integrated"))
        && stage == "implement"
        && !truthy(field(&job, "depends_on"))
        && equal(job.get("cycle").unwrap_or(&json!(0)), &json!(0))
        && !truthy(field(&job, "repair_bundle"))
        && !truthy(git_of(&job, "bundle"))
    {
        let mut integration = Map::new();
        integration.insert(
            "base_commit".to_string(),
            field(continuation, "source_base_commit").clone(),
        );
        integration.insert("head".to_string(), field(continuation, "source_head").clone());
        integration.insert("bundle".to_string(), field(continuation, "bundle").clone());
        if field(&run_doc, "recovery_kind").as_str() == Some("destination_update") {
            // A change that still applies cleanly goes straight to tests; an agent only resolves conflicts.
            integration.insert("mechanical".to_string(), Value::Bool(true));
        }
        ws.insert("integration".to_string(), Value::Object(integration));
    }
    let context = field(&job, "source_context");
    if !context.is_null() {
        let project_id = field(&run_doc, "project").as_str().unwrap_or_default();
        let mut project = effective_projects(view, config)
            .remove(project_id)
            .ok_or_else(|| "Project is not enrolled".to_string())?;
        // IDEAS-01: the follow-up that only turns GitHub's auto-merge off still checks out its idea's branch after
        // the idea closed or merged.
        if let Some(policy) = project.as_object_mut() {
            crate::idea_finish::with_followup_branch(view, policy, &run_doc, &job);
        }
        validate_context(&project, context)?;
        if &select_source(&project, &source_run)? != context {
            return Err("Job source context does not match its frozen run source".to_string());
        }
        ws.insert("source_context".to_string(), context.clone());
    }
    let frozen = field(&job, "dispatch_workspace");
    if truthy(field(&job, "recovery_failure_id")) && truthy(frozen) {
        let mut frozen = frozen.clone();
        if field(&frozen, "base_commit") != field_of(&ws, "base_commit")
            || field(&frozen, "source_context") != field_of(&ws, "source_context")
        {
            return Err("Recovery source differs from its original dispatch".to_string());
        }
        if stage == "implement" {
            let partial = git_of(&job, "bundle").clone();
            if let Value::Object(map) = &mut frozen
                && truthy(&partial)
            {
                let listed = map.get("bundles").and_then(Value::as_array);
                if !listed.is_some_and(|l| contains_value(l, &partial)) {
                    let entry = map.entry("bundles").or_insert_with(|| json!([]));
                    if let Value::Array(list) = entry {
                        list.push(partial.clone());
                    }
                }
                map.remove("integration");
            }
        }
        return Ok(frozen);
    }
    Ok(Value::Object(ws))
}

fn field_of<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&crate::sched::eligible::py::NULL)
}

fn ws_bundles(ws: &mut Map<String, Value>) -> &mut Vec<Value> {
    let entry = ws.entry("bundles").or_insert_with(|| json!([]));
    if !entry.is_array() {
        *entry = json!([]);
    }
    match entry {
        Value::Array(list) => list,
        _ => unreachable!("set to an array above"),
    }
}

/// The post-order walk of `_workspace`'s `visit` (`controller.py:612-622`): every dependency's own dependencies
/// first, then its bundle. An id that is not a step of the run refuses the step: v1 raises `KeyError` and the claim
/// fails, so the step is never checked out on a base that lacks that dependency's bundle.
fn visit(all: &[Value], id: &Value, seen: &mut Vec<String>, bundles: &mut Vec<Value>) -> Result<(), String> {
    let key = id.to_string();
    if seen.contains(&key) {
        return Ok(());
    }
    seen.push(key);
    let Some(prior) = all.iter().find(|j| field(j, "id") == id) else {
        return Err(format!("Step dependency {} is not a step of this run", bounded_id(id)));
    };
    for dep in field(prior, "depends_on").as_array().into_iter().flatten() {
        visit(all, dep, seen, bundles)?;
    }
    let bundle = git_of(prior, "bundle");
    if truthy(bundle) {
        bundles.push(bundle.clone());
    }
    Ok(())
}

/// A dependency id for an error text: the id itself when it is an identifier, otherwise a fixed placeholder.
fn bounded_id(id: &Value) -> String {
    match id.as_str() {
        Some(text) if crate::sched::eligible::is_identifier(text) => text.to_string(),
        _ => "(invalid id)".to_string(),
    }
}

// ----------------------------------------------------------------------------------------------- source sync

const INVALID_POLICY: &str = "Invalid enrolled source sync policy";

/// v1 `source_sync._repo` (`swarmhub/source_sync.py:12-17`): `owner/name` of `[A-Za-z0-9_.-]+`, at most 200
/// characters, no `.` or `..` part.
fn trusted_repo(value: &Value) -> Result<String, String> {
    let fail = || "Source synchronization requires a trusted github_repo".to_string();
    let text = value.as_str().ok_or_else(fail)?;
    let part_ok = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    };
    let parts: Vec<&str> = text.split('/').collect();
    if text.chars().count() > 200
        || parts.len() != 2
        || !parts.iter().all(|p| part_ok(p))
        || parts.iter().any(|p| matches!(*p, "." | ".."))
    {
        return Err(fail());
    }
    Ok(text.to_string())
}

fn remote_ok(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
        && value.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && !matches!(value, "." | "..")
}

/// v1 `source_sync.policy(project)` (`swarmhub/source_sync.py:20-40`): the enrolled source-sync policy, `None`
/// when the project has none, or v1's error text.
pub fn source_policy(project: &Value) -> Result<Option<Value>, String> {
    let value = field(project, "source_sync");
    if value.is_null() {
        return Ok(None);
    }
    let Some(map) = value.as_object() else {
        return Err(INVALID_POLICY.to_string());
    };
    if map
        .keys()
        .any(|k| !matches!(k.as_str(), "remote" | "branches" | "default_branch"))
    {
        return Err(INVALID_POLICY.to_string());
    }
    let repo = trusted_repo(field(project, "github_repo"))?;
    let remote = map.get("remote").cloned().unwrap_or_else(|| json!("origin"));
    if !remote.as_str().is_some_and(remote_ok) {
        return Err("Source sync remote must be an enrolled remote name".to_string());
    }
    let Some(listed) = map
        .get("branches")
        .and_then(Value::as_array)
        .filter(|b| (1..=100).contains(&b.len()))
    else {
        return Err("Source sync requires an explicit branch allowlist".to_string());
    };
    let mut branches: Vec<String> = Vec::new();
    for branch in listed {
        let name = branch_name(branch)?;
        if !branches.contains(&name) {
            branches.push(name);
        }
    }
    let mut default = match map.get("default_branch") {
        Some(v) => v.clone(),
        None => field(project, "default_branch").clone(),
    };
    if default.is_null() && branches.len() == 1 {
        default = json!(branches[0]);
    }
    if !default.is_null() && !branches.contains(&branch_name(&default)?) {
        return Err("Source sync default branch is not enrolled".to_string());
    }
    Ok(Some(
        json!({"github_repo": repo, "remote": remote, "branches": branches, "default_branch": default}),
    ))
}

/// v1 `source_sync.select_source(project, run)` (`swarmhub/source_sync.py:43-63`): the frozen source of a run, the
/// branch it selects when nothing is frozen yet, `null` without a policy, or v1's error text.
pub fn select_source(project: &Value, run: &Value) -> Result<Value, String> {
    let settings = source_policy(project)?;
    let previous = field(run, "source_context");
    let Some(settings) = settings else {
        if !previous.is_null() {
            return Err("Source sync enrollment was removed from an active run".to_string());
        }
        return Ok(Value::Null);
    };
    if !previous.is_null() {
        validate_context(project, previous)?;
        return Ok(previous.clone());
    }
    let target = field(run, "target_branch");
    let branch = if truthy(target) {
        target
    } else {
        field(&settings, "default_branch")
    };
    if branch.is_null() {
        return Err("Select an enrolled source branch or configure its trusted default".to_string());
    }
    let mut branch = branch_name(branch)?;
    // IDEAS-01: a run into a live idea branch starts from it, or from the idea's target before it has a head.
    if let Some(source) = project
        .as_object()
        .and_then(|p| crate::ideas::source_branch(p, &branch))
    {
        branch = source;
    }
    if !field(&settings, "branches")
        .as_array()
        .is_some_and(|b| b.iter().any(|x| x.as_str() == Some(&branch)))
        && !crate::ideas::is_idea_branch_value(project, &json!(branch))
    {
        return Err("Selected source branch is outside the enrolled branch allowlist".to_string());
    }
    Ok(json!({"github_repo": field(&settings, "github_repo"), "branch": branch}))
}

/// v1 `source_sync.validate_context(project, context)` (`swarmhub/source_sync.py:66-75`): the policy when
/// `context` is an enrolled `{github_repo, branch}`, or v1's error text.
pub fn validate_context(project: &Value, context: &Value) -> Result<Value, String> {
    let settings =
        source_policy(project)?.ok_or_else(|| "This worker has no enrolled source sync policy".to_string())?;
    let outside = || "Requested source is outside this worker's enrollment".to_string();
    let Some(map) = context.as_object() else {
        return Err(outside());
    };
    if map.len() != 2 || !map.contains_key("github_repo") || !map.contains_key("branch") {
        return Err(outside());
    }
    let repo = trusted_repo(&map["github_repo"])?;
    let enrolled = field(&settings, "github_repo").as_str().unwrap_or_default();
    if crate::sched::eligible::py::casefold(&repo) != crate::sched::eligible::py::casefold(enrolled) {
        return Err(outside());
    }
    let branch = branch_name(&map["branch"])?;
    // IDEAS-01: the branch of a live idea of the project is a source too.
    if !field(&settings, "branches")
        .as_array()
        .is_some_and(|b| b.iter().any(|x| x.as_str() == Some(&branch)))
        && !crate::ideas::is_idea_branch_value(project, &json!(branch))
    {
        return Err(outside());
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::sched::eligible::fixture::{self, job, run};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn policy(branches: &[&str]) -> Value {
        json!({"demo": {"github_repo": "owner/repo", "allowed_harnesses": ["codex"],
            "source_sync": {"remote": "origin", "branches": branches, "default_branch": branches[0]}}})
    }

    fn bundle(id: &str) -> Value {
        json!({"id": id, "sha256": "00"})
    }

    fn decide(state: &Value, config: &Config, job_id: &str, deps: &dyn WorkspaceDeps) -> WorkspaceDecision {
        let view = fixture::view(state);
        let step = view.step(job_id).unwrap();
        let run = view.run(step.run_id()).unwrap();
        workspace(&view, config, &step, &run, deps)
    }

    fn ready(decision: WorkspaceDecision) -> Value {
        match decision {
            WorkspaceDecision::Ready(ws) => ws,
            WorkspaceDecision::Refused(text) => panic!("refused: {text}"),
        }
    }

    fn done(id: &str, stage: &str, depends_on: &[&str], bundle_id: Option<&str>) -> Value {
        let mut j = job(id, stage, Some("codex"));
        j["status"] = json!("succeeded");
        j["depends_on"] = json!(depends_on);
        if let Some(b) = bundle_id {
            j["result"] = json!({"ok": true, "data": {"git": {"bundle": bundle(b), "head": format!("head-{id}")}}});
        }
        j
    }

    #[test]
    fn an_enrolled_source_is_frozen_into_the_workspace_and_a_removed_one_refuses() {
        let mut r = run();
        r["base_commit"] = json!(A);
        r["source_context"] = json!({"github_repo": "owner/repo", "branch": "main"});
        let mut j = job("job-1", "implement", Some("codex"));
        j["source_context"] = json!({"github_repo": "owner/repo", "branch": "main"});
        let s = json!({"runs": [r], "jobs": [j]});
        let ws = ready(decide(
            &s,
            &fixture::config(policy(&["main", "preview"])),
            "job-1",
            &WithoutDelegation,
        ));
        assert_eq!(ws["base_commit"], json!(A));
        assert_eq!(ws["source_context"]["branch"], json!("main"));
        assert_eq!(ws["bundles"], json!([]));
        assert_eq!(ws["expected_commit"], Value::Null);
        assert_eq!(
            decide(&s, &fixture::config(policy(&["preview"])), "job-1", &WithoutDelegation),
            WorkspaceDecision::Refused("Requested source is outside this worker's enrollment".into())
        );
        assert_eq!(
            decide(&s, &fixture::config(json!({"demo": {}})), "job-1", &WithoutDelegation),
            WorkspaceDecision::Refused("This worker has no enrolled source sync policy".into())
        );
        assert_eq!(
            decide(&s, &fixture::config(json!({})), "job-1", &WithoutDelegation),
            WorkspaceDecision::Refused("Project is not enrolled".into())
        );
    }

    #[test]
    fn later_stages_check_out_the_last_tested_head() {
        let mut test = done("job-t", "test", &[], Some("b-test"));
        test["result"]["data"]["git"]["head"] = json!("tested-head");
        let s = json!({"runs": [run()], "jobs": [done("job-t0", "test", &[], Some("b-old")), test, job("job-r", "review", Some("codex"))]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-r",
            &WithoutDelegation,
        ));
        assert_eq!(ws["expected_commit"], json!("tested-head"));
        assert_eq!(ws["bundles"], json!([bundle("b-test")]));
    }

    #[test]
    fn tests_combine_the_tips_of_the_implementation_graph() {
        let s = json!({"runs": [run()], "jobs": [
            done("job-1", "implement", &[], Some("b1")),
            done("job-2", "implement", &["job-1"], Some("b2")),
            done("job-3", "implement", &[], Some("b3")),
            job("job-t", "test", None),
        ]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-t",
            &WithoutDelegation,
        ));
        assert_eq!(ws["bundles"], json!([bundle("b2"), bundle("b3")]));
    }

    #[test]
    fn an_implementation_applies_its_dependencies_repairs_merges_and_checkpoint_in_order() {
        let mut j = job("job-4", "implement", Some("codex"));
        j["depends_on"] = json!(["job-3", "job-2"]);
        j["repair_bundle"] = bundle("repair");
        j["merge_bundles"] = json!([bundle("b1"), bundle("merge")]);
        j["attempt"] = json!(1);
        j["result"] = json!({"ok": false, "data": {"git": {"bundle": bundle("checkpoint")}}});
        let s = json!({"runs": [run()], "jobs": [
            done("job-1", "implement", &[], Some("b1")),
            done("job-2", "implement", &["job-1"], Some("b2")),
            done("job-3", "implement", &["job-1"], Some("b3")),
            j,
        ]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-4",
            &WithoutDelegation,
        ));
        assert_eq!(
            ws["bundles"],
            json!([
                bundle("b1"),
                bundle("b3"),
                bundle("b2"),
                bundle("repair"),
                bundle("merge"),
                bundle("checkpoint")
            ])
        );
    }

    #[test]
    fn a_dangling_transitive_dependency_refuses_the_step() {
        let mut j = job("job-3", "implement", Some("codex"));
        j["depends_on"] = json!(["job-2"]);
        let s = json!({"runs": [run()], "jobs": [done("job-2", "implement", &["job-gone"], Some("b2")), j]});
        assert_eq!(
            decide(&s, &fixture::config(json!({"demo": {}})), "job-3", &WithoutDelegation),
            WorkspaceDecision::Refused("Step dependency job-gone is not a step of this run".into())
        );
    }

    #[test]
    fn prerequisites_and_continuations_seed_the_first_steps() {
        let mut r = run();
        r["prerequisite_seed"] = json!({"bundles": [bundle("p1"), bundle("p2")], "heads": ["prereq-head"]});
        r["required_ancestor_commits"] = json!(["c1"]);
        let s = json!({"runs": [r.clone()], "jobs": [job("job-p", "plan", Some("codex"))]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-p",
            &WithoutDelegation,
        ));
        assert_eq!(ws["bundles"], json!([bundle("p1"), bundle("p2")]));
        assert_eq!(ws["expected_commit"], json!("prereq-head"));
        assert_eq!(ws["required_ancestor_commits"], json!(["c1"]));
        let mut snapshot = run();
        snapshot["continuation"] =
            json!({"seed_mode": "snapshot", "bundle": bundle("snap"), "source_head": "snap-head"});
        let s = json!({"runs": [snapshot], "jobs": [job("job-p", "plan", Some("codex"))]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-p",
            &WithoutDelegation,
        ));
        assert_eq!(ws["bundles"], json!([bundle("snap")]));
        assert_eq!(ws["expected_commit"], json!("snap-head"));
        let mut integration = run();
        integration["continuation"] = json!({"seed_mode": "integration", "source_base_commit": "base", "source_head": "head",
            "bundle": bundle("carried")});
        integration["recovery_kind"] = json!("destination_update");
        let s = json!({"runs": [integration], "jobs": [job("job-i", "implement", Some("codex"))]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-i",
            &WithoutDelegation,
        ));
        assert_eq!(
            ws["integration"],
            json!({"base_commit": "base", "head": "head", "bundle": bundle("carried"), "mechanical": true})
        );
    }

    #[test]
    fn a_recovery_attempt_reuses_its_frozen_dispatch_workspace() {
        let mut r = run();
        r["base_commit"] = json!(A);
        let mut j = job("job-1", "implement", Some("codex"));
        j["recovery_failure_id"] = json!("failure-1");
        j["dispatch_workspace"] = json!({"base_commit": A, "bundles": [bundle("b0")], "expected_commit": null,
            "integration": {"head": "h"}});
        j["result"] = json!({"ok": false, "data": {"git": {"bundle": bundle("partial")}}});
        let s = json!({"runs": [r.clone()], "jobs": [j.clone()]});
        let ws = ready(decide(
            &s,
            &fixture::config(json!({"demo": {}})),
            "job-1",
            &WithoutDelegation,
        ));
        assert_eq!(ws["bundles"], json!([bundle("b0"), bundle("partial")]));
        assert!(ws.get("integration").is_none());
        r["base_commit"] = json!("b".repeat(40));
        let s = json!({"runs": [r], "jobs": [j]});
        assert_eq!(
            decide(&s, &fixture::config(json!({"demo": {}})), "job-1", &WithoutDelegation),
            WorkspaceDecision::Refused("Recovery source differs from its original dispatch".into())
        );
    }

    struct Delegate(Value);

    impl WorkspaceDeps for Delegate {
        fn resolve_delegate(&self, _: &dyn View, _: &Run) -> Result<Option<Run>, String> {
            Ok(Some(Run::from_v1(&self.0).unwrap()))
        }
        fn verify_bundle(&self, _: &dyn View, _: &Run, owner: &Step, bundle: &Value) -> Result<(), String> {
            assert_eq!(owner.id(), "job-a");
            assert_eq!(bundle["id"], json!("seed"));
            Ok(())
        }
    }

    #[test]
    fn an_answer_reads_its_validated_delegated_source() {
        let mut answer = job("job-a", "answer", Some("codex"));
        answer["delegated_source"] =
            json!({"source_run_id": "run-9", "head": "h9", "base_commit": "b9", "bundle": bundle("seed")});
        let s = json!({"runs": [run()], "jobs": [answer]});
        let config = fixture::config(json!({"demo": {}}));
        assert_eq!(
            decide(&s, &config, "job-a", &WithoutDelegation),
            WorkspaceDecision::Refused("Answer source differs from the validated CI completion".into())
        );
        let delegated = json!({"id": "run-9", "verified_commit": "h9", "base_commit": "b9"});
        let ws = ready(decide(&s, &config, "job-a", &Delegate(delegated.clone())));
        assert_eq!(
            ws,
            json!({"base_commit": "b9", "expected_commit": "h9", "bundles": [bundle("seed")]})
        );
        let mut moved = delegated;
        moved["verified_commit"] = json!("other");
        assert!(matches!(
            decide(&s, &config, "job-a", &Delegate(moved)),
            WorkspaceDecision::Refused(_)
        ));
    }

    #[test]
    fn source_sync_policies_validate_as_v1() {
        let project = |sync: Value| json!({"github_repo": "owner/repo", "source_sync": sync});
        assert_eq!(source_policy(&json!({})), Ok(None));
        assert_eq!(
            source_policy(&project(json!({"branches": ["main"]}))).unwrap().unwrap(),
            json!({"github_repo": "owner/repo", "remote": "origin", "branches": ["main"], "default_branch": "main"})
        );
        for (sync, text) in [
            (
                json!({"branches": ["main"], "extra": 1}),
                "Invalid enrolled source sync policy",
            ),
            (
                json!({"branches": []}),
                "Source sync requires an explicit branch allowlist",
            ),
            (
                json!({"branches": ["main"], "remote": "-x"}),
                "Source sync remote must be an enrolled remote name",
            ),
            (
                json!({"branches": ["main", "dev"], "default_branch": "prod"}),
                "Source sync default branch is not enrolled",
            ),
            (json!({"branches": ["a..b"]}), "Invalid target branch"),
        ] {
            assert_eq!(source_policy(&project(sync)).unwrap_err(), text);
        }
        assert_eq!(
            source_policy(&json!({"github_repo": "a/b/c", "source_sync": {"branches": ["main"]}})).unwrap_err(),
            "Source synchronization requires a trusted github_repo"
        );
        let p = project(json!({"branches": ["main", "dev"]}));
        assert_eq!(
            select_source(&p, &json!({})).unwrap_err(),
            "Select an enrolled source branch or configure its trusted default"
        );
        assert_eq!(
            select_source(&p, &json!({"target_branch": "dev"})),
            Ok(json!({"github_repo": "owner/repo", "branch": "dev"}))
        );
        assert_eq!(
            select_source(&p, &json!({"target_branch": "prod"})).unwrap_err(),
            "Selected source branch is outside the enrolled branch allowlist"
        );
        let frozen = json!({"github_repo": "Owner/Repo", "branch": "main"});
        assert_eq!(
            select_source(&p, &json!({"source_context": frozen})),
            Ok(frozen.clone())
        );
        assert_eq!(
            select_source(&json!({}), &json!({"source_context": frozen})).unwrap_err(),
            "Source sync enrollment was removed from an active run"
        );
        assert!(validate_context(&p, &json!({"github_repo": "owner/repo", "branch": "main", "x": 1})).is_err());
        assert!(validate_context(&p, &json!({"github_repo": "other/repo", "branch": "main"})).is_err());
    }
}
