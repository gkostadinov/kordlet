//! Card dependencies and the verified source a dependent card builds on (`swarmhub/board.py:56-176` and
//! `swarmhub/followups.py:17-158`).
//!
//! A card that `depends_on_cards` waits until every prerequisite is Done with exact evidence, and then starts from
//! the prerequisites' verified source: their bundles are copied to its run, or, when it publishes, their merge
//! commits become required ancestors.
//!
//! A prerequisite that will not finish as it stands ([`stuck`]: in Trash, restored paused, or cancelled) would hold
//! its dependents for ever. Not v1: a dependent of a cancelled one says so, and the owner can start it without
//! waiting ([`start_without_waiting`]), which drops that prerequisite and builds on the target branch as it is.
//!
//! The artifact store is I/O. A source bundle is described by an artifact document (`ARTIFACT_KIND`, the metadata
//! v1 keeps in `<id>.json`); that document exists only after the bytes were stored and their hash checked, and the
//! content store re-verifies the hash when the bytes are read (`ARCHITECTURE.md` 3.6), so the file checks of v1's
//! `verified_source` (a regular file of 1 byte to 20 MiB) become checks of the document's `size`.

use kordlet_types::{EntityKind, NewEvent, new_id};
use serde_json::{Map, Value, json};

use crate::board::card::{
    Doc, EXTERNAL_REASON, Work, branch_value, clip, doc_of, identifier, inner, is_commit, is_true, map_at, now_text,
    path, project_policy, public_pure_on, py_dumps, raw_in, text, truthy_at,
};
use crate::board::completion::{Live, Seams};
use crate::board::trash;
use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::card::Card;
use crate::entities::run::{BlockCause, Run, RunStatus, truthy};
use crate::entities::step::Step;
use crate::reply::Reply;
use crate::view::{View, fields_set};

/// The kind of the artifact metadata documents (`UploadArtifactMeta`'s rows).
pub const ARTIFACT_KIND: EntityKind = EntityKind::new("artifact");

/// v1 `followups.MAX_BUNDLE`: a source bundle is at most 20 MiB.
pub const MAX_BUNDLE: i64 = 20 * 1024 * 1024;

fn reject<T>(message: &str) -> Result<T, Rejection> {
    Err(Rejection::BadRequest(message.to_string()))
}

fn is_hex(value: Option<&Value>, len: usize) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|s| s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn one_of(value: Option<&Value>, names: [&str; 2]) -> bool {
    value.and_then(Value::as_str).is_some_and(|v| names.contains(&v))
}

fn publishes(card: &Doc) -> bool {
    one_of(card.get("completion_action"), ["merge", "deploy"])
}

// --- source sync (the controller's side of `swarmhub/source_sync.py`) --------------------------------------------

fn repo_of(value: Option<&Value>) -> Result<String, Rejection> {
    let ok = value.and_then(Value::as_str).filter(|s| {
        s.chars().count() <= 200
            && s.split('/').count() == 2
            && s.split('/').all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            })
    });
    match ok {
        Some(repo) => Ok(repo.to_string()),
        None => reject("Source synchronization requires a trusted github_repo"),
    }
}

/// An enrolled source sync policy: the repository, the branch allowlist and the default branch.
type SyncPolicy = (String, Vec<String>, Option<String>);

/// `source_sync.policy`: the enrolled branch allowlist of a project, or `None` without source sync.
fn sync_policy(project: &Doc) -> Result<Option<SyncPolicy>, Rejection> {
    let invalid = || reject::<Option<SyncPolicy>>("Invalid enrolled source sync policy");
    let Some(value) = project.get("source_sync").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(map) = value.as_object() else {
        return invalid();
    };
    if map
        .keys()
        .any(|k| !matches!(k.as_str(), "remote" | "branches" | "default_branch"))
    {
        return invalid();
    }
    let repo = repo_of(project.get("github_repo"))?;
    let Some(rows) = map
        .get("branches")
        .and_then(Value::as_array)
        .filter(|r| (1..=100).contains(&r.len()))
    else {
        return reject("Source sync requires an explicit branch allowlist");
    };
    let mut branches: Vec<String> = Vec::new();
    for row in rows {
        let name = branch_value(row)?;
        if !branches.contains(&name) {
            branches.push(name);
        }
    }
    let default = map
        .get("default_branch")
        .or_else(|| project.get("default_branch"))
        .filter(|v| !v.is_null());
    let default = match default {
        Some(value) => Some(branch_value(value)?),
        None if branches.len() == 1 => branches.first().cloned(),
        None => None,
    };
    if default.as_ref().is_some_and(|d| !branches.contains(d)) {
        return reject("Source sync default branch is not enrolled");
    }
    Ok(Some((repo, branches, default)))
}

/// `source_sync.validate_context`.
fn validate_context(project: &Doc, context: &Value) -> Result<(), Rejection> {
    let Some((repo, branches, _)) = sync_policy(project)? else {
        return reject("This worker has no enrolled source sync policy");
    };
    let outside = || reject("Requested source is outside this worker's enrollment");
    let Some(map) = context.as_object().filter(|m| m.len() == 2) else {
        return outside();
    };
    let same_repo = repo_of(map.get("github_repo")).is_ok_and(|r| r.to_lowercase() == repo.to_lowercase());
    // IDEAS-01: the branch of a live idea of the project is a source too.
    let allowed = map.get("branch").is_some_and(|b| {
        branch_value(b).is_ok_and(|b| branches.contains(&b) || crate::ideas::is_idea_branch(project, &b))
    });
    if same_repo && allowed { Ok(()) } else { outside() }
}

/// `source_sync.select_source`: freezes the user-selected allowed branch; later stages keep it.
pub(crate) fn select_source(project: &Doc, run: &Doc) -> Result<Option<Doc>, Rejection> {
    let previous = run.get("source_context").filter(|v| !v.is_null());
    let Some((repo, branches, default)) = sync_policy(project)? else {
        if previous.is_some() {
            return reject("Source sync enrollment was removed from an active run");
        }
        return Ok(None);
    };
    if let Some(previous) = previous {
        validate_context(project, previous)?;
        return Ok(Some(doc_of(previous.clone())));
    }
    // IDEAS-01: a run that starts from another branch than its target (an idea's finish card) names it.
    let named = run.get(crate::idea_finish::SOURCE_BRANCH_KEY).filter(|v| truthy(v));
    let chosen = match named.or_else(|| run.get("target_branch").filter(|v| truthy(v))) {
        Some(value) => Some(branch_value(value)?),
        None => default,
    };
    // IDEAS-01: a run into a live idea branch starts from it, or from the idea's target before it has a head.
    let chosen = chosen.map(|b| crate::ideas::source_branch(project, &b).unwrap_or(b));
    // NEW-TARGET-BRANCH-01: a run into a merge branch the owner named, before it exists, starts from the branch it
    // will be created from.
    let chosen = chosen.map(|b| crate::projects::new_branch_source(project, &b).unwrap_or(b));
    let Some(branch) = chosen else {
        return reject("Select an enrolled source branch or configure its trusted default");
    };
    if !branches.contains(&branch) && !crate::ideas::is_idea_branch(project, &branch) {
        return reject("Selected source branch is outside the enrolled branch allowlist");
    }
    Ok(Some(doc_of(json!({"github_repo": repo, "branch": branch}))))
}

// --- merge proofs (`swarmhub/publication.py:11-27`) ---------------------------------------------------------------

/// `publication.direct_push_allowed`: only an enrolled non-default branch takes the verified head directly.
/// IDEAS-01: so does a live idea branch of the project, whatever `direct_push` says.
fn direct_push_allowed(project: &Doc, target: Option<&Value>) -> bool {
    let default = text(project, "default_branch").filter(|d| !d.is_empty());
    let target = target.and_then(Value::as_str);
    if target.is_some_and(|t| crate::ideas::is_idea_branch(project, t)) {
        return true;
    }
    is_true(project.get("direct_push"))
        && matches!((default, target), (Some(d), Some(t)) if t != d)
        && project
            .get("merge_branches")
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|b| b.as_str() == target))
}

/// `publication.merge_proof_verified`: GitHub confirmed this merge, a merged PR or an enrolled direct fast-forward.
pub(crate) fn merge_proof_verified(project: &Doc, proof: &Value) -> bool {
    let Some(proof) = proof.as_object() else {
        return false;
    };
    if proof.get("verified_via").and_then(Value::as_str) != Some("github_api") {
        return false;
    }
    if proof.get("method").and_then(Value::as_str) == Some("direct_push") {
        return direct_push_allowed(project, proof.get("target_branch"))
            && !proof.contains_key("pr_number")
            && proof.get("head").is_some_and(Value::is_string)
            && proof.get("merge_commit") == proof.get("head");
    }
    let number = proof.get("pr_number").and_then(Value::as_i64).filter(|n| *n > 0);
    let repo = project.get("github_repo").and_then(Value::as_str).unwrap_or_default();
    number.is_some_and(|n| {
        proof.get("pr_url").and_then(Value::as_str) == Some(&format!("https://github.com/{repo}/pull/{n}"))
    })
}

/// The merge receipt a prerequisite's merge step recorded, when it proves this exact source on this branch
/// (`board.py:84-90`).
fn merge_receipt_ok(view: &dyn View, run: &Doc, source: &VerifiedSource, target: Option<&Value>) -> Option<String> {
    let job_id = text(run, "merge_job_id")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            inner(run, "completion", "merge_job_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    let job = view.step(job_id).map(|s| doc_of(s.to_v1()))?;
    let receipt = job
        .get("result")
        .and_then(|r| path(r, &["data", "merge"]))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let source_run = source.source_run_id.as_deref().or_else(|| text(run, "id"));
    let commit = receipt.get("merge_commit").and_then(Value::as_str);
    // IDEAS-01: a card of an idea lands by a direct push (one that may create the idea branch) or by a merge commit
    // onto the idea branch's head (`idea_merge`), which names that head; either way the dependent starts at its commit.
    let method_ok = match receipt.get("method").and_then(Value::as_str) {
        Some("idea_merge") => is_commit(receipt.get("base_head")) && receipt.get("base_head") != receipt.get("head"),
        _ => true,
    };
    let exact = method_ok
        && text(&job, "run_id") == source_run
        && text(&job, "status") == Some("succeeded")
        && receipt.get("merged") == Some(&json!(true))
        && receipt.get("head").and_then(Value::as_str) == Some(source.head.as_str())
        && receipt.get("target_branch") == target
        && receipt.get("verified_via").and_then(Value::as_str) == Some("github_api")
        && is_commit(receipt.get("merge_commit"));
    if exact { commit.map(str::to_string) } else { None }
}

// --- verified source ----------------------------------------------------------------------------------------------

/// What `followups.verified_source` returns: the exact tested and reviewed source of a run.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedSource {
    pub base_commit: String,
    pub head: String,
    /// The bundle's identity (`{id, base_commit, head, sha256}`) or `null` when the change is empty.
    pub bundle: Value,
    /// The frozen `{github_repo, branch}` or `null`.
    pub source_context: Value,
    pub test_job_id: String,
    pub review_job_id: String,
    /// Set when the source is that of the run a completed CI task delegated to.
    pub source_run_id: Option<String>,
}

/// v1 `followups.verified_source(c, parent)`: this run's own current Test-then-Review proof, never unrelated
/// history. `Rejection::BadRequest` is v1's `ValueError`; `Rejection::NotFound` its `KeyError`.
pub fn verified_source(view: &dyn View, config: &Config, parent: &Doc) -> Result<VerifiedSource, Rejection> {
    verified_source_with(&Live, view, config, parent)
}

pub(crate) fn verified_source_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    parent: &Doc,
) -> Result<VerifiedSource, Rejection> {
    let project = project_policy(view, config, text(parent, "project").unwrap_or_default())?;
    if let Some(blocked) = trash::run_block_reason(view, parent) {
        return Err(Rejection::BadRequest(blocked));
    }
    if text(parent, "kind") == Some("session_history")
        || truthy_at(parent, "history_only")
        || truthy_at(&project, "history_only")
    {
        return reject("Imported history supports questions; connect executable source before starting a task");
    }
    if !matches!(text(parent, "status"), Some("verified" | "completed")) {
        return reject("The parent task must finish trusted tests and independent review first");
    }
    if inner(parent, "completion", "via_run_id").is_some_and(truthy) {
        let typed = Run::from_v1(&Value::Object(parent.clone())).map_err(|_| Rejection::NotFound)?;
        let child = seams.resolve_delegate(view, config, &typed)?;
        let child =
            child.ok_or_else(|| Rejection::BadRequest("Delegated CI source is missing or recursive".to_string()))?;
        let child = doc_of(child.to_v1());
        let mut source = verified_source_with(seams, view, config, &child)?;
        source.source_run_id = text(&child, "id").map(str::to_string);
        return Ok(source);
    }
    let parent_id = text(parent, "id").unwrap_or_default();
    let jobs: Vec<Doc> = view
        .steps_of_run(parent_id)
        .into_iter()
        .map(|s| doc_of(s.to_v1()))
        .collect();
    let by_id = |id: &str| jobs.iter().find(|j| text(j, "id") == Some(id));
    let cycle = |doc: &Doc| doc.get("cycle").and_then(Value::as_i64).unwrap_or(0);
    let mut reviews: Vec<&Doc> = jobs
        .iter()
        .filter(|j| {
            text(j, "stage") == Some("review") && text(j, "status") == Some("succeeded") && cycle(j) == cycle(parent)
        })
        .collect();
    if let Some(review_id) = parent.get("review_job_id").filter(|v| truthy(v)) {
        reviews.retain(|j| j.get("id") == Some(review_id));
    }
    let [review] = reviews.as_slice() else {
        return reject("One exact successful independent review is required");
    };
    let tests: Vec<&Doc> = review
        .get("depends_on")
        .and_then(Value::as_array)
        .map(|deps| {
            deps.iter()
                .filter_map(|d| d.as_str().and_then(by_id))
                .filter(|j| {
                    text(j, "stage") == Some("test")
                        && text(j, "status") == Some("succeeded")
                        && cycle(j) == cycle(parent)
                })
                .collect()
        })
        .unwrap_or_default();
    let [test] = tests.as_slice() else {
        return reject("The independent review must reference its exact successful test");
    };
    let git_of = |job: &Doc| {
        job.get("result")
            .and_then(|r| path(r, &["data", "git"]))
            .cloned()
            .unwrap_or_else(|| json!({}))
    };
    let (git, review_git) = (git_of(test), git_of(review));
    let (base, head) = (git.get("base_commit"), git.get("head"));
    let head_value = head.cloned().unwrap_or(Value::Null);
    if !is_hex(base, 40)
        || base != parent.get("base_commit")
        || !is_hex(head, 40)
        || review_git.get("base_commit") != base
        || review_git.get("head") != head
        || parent.get("verified_commit").unwrap_or(&head_value) != &head_value
        || parent.get("tested_commit").unwrap_or(&head_value) != &head_value
    {
        return reject("Parent test and review source revisions differ");
    }
    let implementations_ok = test
        .get("depends_on")
        .and_then(Value::as_array)
        .filter(|deps| !deps.is_empty())
        .is_some_and(|deps| {
            deps.iter().all(|d| {
                d.as_str().and_then(by_id).is_some_and(|j| {
                    text(j, "stage") == Some("implement")
                        && text(j, "status") == Some("succeeded")
                        && cycle(j) == cycle(parent)
                })
            })
        });
    if !implementations_ok {
        return reject("The verified test lacks its successful implementation prerequisites");
    }
    let context = parent.get("source_context").filter(|v| !v.is_null()).cloned();
    if let Some(context) = &context {
        validate_context(&project, context)?;
    }
    let bundle = git.get("bundle").cloned();
    if base != head && !bundle.as_ref().is_some_and(Value::is_object) {
        return reject("The exact verified source bundle is unavailable");
    }
    if let Some(bundle) = bundle.as_ref().filter(|b| !b.is_null()) {
        let identity_ok = bundle.is_object()
            && bundle.get("base_commit") == base
            && bundle.get("head") == head
            && is_hex(bundle.get("sha256"), 64);
        if !identity_ok {
            return reject("The verified source bundle has an invalid identity");
        }
        let id = bundle.get("id").and_then(Value::as_str).unwrap_or_default();
        let metadata = view.entity(ARTIFACT_KIND, id).map(doc_of).ok_or(Rejection::NotFound)?;
        let size = metadata.get("size").and_then(Value::as_i64).unwrap_or(0);
        let belongs = text(&metadata, "run_id") == Some(parent_id)
            && metadata.get("project") == parent.get("project")
            && text(&metadata, "job_id") == text(test, "id")
            && text(&metadata, "kind") == Some("git_bundle")
            && text(&metadata, "suffix") == Some(".bundle")
            && metadata.get("sha256") == bundle.get("sha256")
            && (1..=MAX_BUNDLE).contains(&size);
        if !belongs {
            return reject("The verified source artifact does not belong to this test");
        }
    }
    Ok(VerifiedSource {
        base_commit: base.and_then(Value::as_str).unwrap_or_default().to_string(),
        head: head.and_then(Value::as_str).unwrap_or_default().to_string(),
        bundle: bundle.unwrap_or(Value::Null),
        source_context: context.unwrap_or(Value::Null),
        test_job_id: text(test, "id").unwrap_or_default().to_string(),
        review_job_id: text(review, "id").unwrap_or_default().to_string(),
        source_run_id: None,
    })
}

/// v1 `followups.request_kind` (`followups.py:17-24`).
pub fn request_kind(body: &Doc) -> Result<&'static str, Rejection> {
    match body.get("kind") {
        None => Ok(auto_kind(body)),
        Some(Value::String(kind)) => match kind.as_str() {
            "auto" => Ok(auto_kind(body)),
            "question" => Ok("question"),
            "task" => Ok("task"),
            "merge" => Ok("merge"),
            _ => reject("Follow-up kind must be auto, question, task or merge"),
        },
        Some(_) => reject("Follow-up kind must be auto, question, task or merge"),
    }
}

fn auto_kind(body: &Doc) -> &'static str {
    let merge = text(body, "text")
        .map(|t| crate::board::card::py_strip(t).to_lowercase())
        .is_some_and(|t| matches!(t.as_str(), "merge" | "merge results" | "merge this"));
    if merge { "merge" } else { "question" }
}

/// v1 `followups.merged_publication(c, parent, source, target)` (`followups.py:92-156`): only a stored successful
/// publication of this exact source and target. A public overlay, a model summary or an arbitrary delegated run id
/// is not a publication receipt; same-target conflicting claims need reconciliation.
pub fn merged_publication(
    view: &dyn View,
    config: &Config,
    parent: &Doc,
    source: &VerifiedSource,
    target: &str,
) -> Result<Option<Value>, Rejection> {
    merged_publication_with(&Live, view, config, parent, source, target)
}

pub(crate) fn merged_publication_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    parent: &Doc,
    source: &VerifiedSource,
    target: &str,
) -> Result<Option<Value>, Rejection> {
    let delegate = |run: &Doc| -> Result<Doc, Rejection> {
        let typed = Run::from_v1(&Value::Object(run.clone())).map_err(|_| Rejection::NotFound)?;
        let found = seams
            .resolve_delegate(view, config, &typed)?
            .ok_or_else(|| Rejection::BadRequest("Delegated CI source is missing or recursive".to_string()))?;
        Ok(doc_of(found.to_v1()))
    };
    let parent_id = text(parent, "id").unwrap_or_default().to_string();
    let project_id = text(parent, "project").unwrap_or_default().to_string();
    let completion = map_at(parent, "completion").cloned().unwrap_or_default();
    let target_value = json!(target);
    let owner: Option<Doc>;
    if one_of(completion.get("action"), ["merge", "deploy"]) && completion.get("target_branch") == Some(&target_value) {
        if completion.get("head").and_then(Value::as_str) != Some(source.head.as_str()) {
            return reject("Recorded completion differs from the verified source; reconcile publication");
        }
        owner = Some(if completion.get("via_run_id").is_some_and(truthy) {
            delegate(parent)?
        } else {
            parent.clone()
        });
    } else {
        let publication = map_at(parent, "publication").cloned().unwrap_or_default();
        if text(&publication, "status") == Some("merged") && publication.get("target_branch") == Some(&target_value) {
            if publication.get("source_head").and_then(Value::as_str) != Some(source.head.as_str()) {
                return reject("Recorded publication differs from the verified source; reconcile publication");
            }
            owner = text(&publication, "run_id")
                .filter(|id| !id.is_empty())
                .and_then(|id| view.run(id))
                .map(|r| doc_of(r.to_v1()));
        } else {
            // A linked CI repair may finish the publication before a parent overlay has been refreshed.
            let linked: Vec<Doc> = view
                .query("run_project", &[kordlet_types::IndexArg::from(project_id.as_str())])
                .into_iter()
                .map(|d| doc_of(d.doc))
                .filter(|run| {
                    text(run, "status") == Some("completed")
                        && run.get("target_branch") == Some(&target_value)
                        && inner(run, "continuation", "source_run_id").and_then(Value::as_str)
                            == Some(parent_id.as_str())
                        && inner(run, "continuation", "source_head").and_then(Value::as_str)
                            == Some(source.head.as_str())
                        && one_of(inner(run, "completion", "action"), ["merge", "deploy"])
                })
                .collect();
            let Some(last) = linked.last() else {
                return Ok(None);
            };
            owner = Some(last.clone());
        }
        let linked_ok = owner.as_ref().is_some_and(|o| {
            text(o, "project") == Some(project_id.as_str())
                && inner(o, "continuation", "source_run_id").and_then(Value::as_str) == Some(parent_id.as_str())
                && inner(o, "continuation", "source_head").and_then(Value::as_str) == Some(source.head.as_str())
                && inner(o, "continuation", "source_base_commit").and_then(Value::as_str)
                    == Some(source.base_commit.as_str())
        });
        if !linked_ok {
            return reject("Recorded publication lacks its exact linked source proof");
        }
    }
    let Some(mut owner) =
        owner.filter(|o| text(o, "project") == Some(project_id.as_str()) && text(o, "status") == Some("completed"))
    else {
        return reject("Recorded publication has no completed verified source owner");
    };
    if inner(&owner, "completion", "via_run_id").is_some_and(truthy) {
        owner = delegate(&owner)?;
    }
    let owner_completion = map_at(&owner, "completion").cloned().unwrap_or_default();
    if !one_of(owner_completion.get("action"), ["merge", "deploy"])
        || owner_completion.get("target_branch") != Some(&target_value)
        || owner.get("target_branch") != Some(&target_value)
    {
        return reject("Recorded publication destination changed");
    }
    let owner_source = verified_source_with(seams, view, config, &owner)?;
    let job_id = owner_completion
        .get("merge_job_id")
        .filter(|v| truthy(v))
        .or_else(|| owner.get("merge_job_id").filter(|v| truthy(v)))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let job = view.step(job_id).map(|s| doc_of(s.to_v1()));
    let result = job
        .as_ref()
        .and_then(|j| j.get("result"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let proof = path(&result, &["data", "merge"]).cloned().unwrap_or_else(|| json!({}));
    let git = path(&result, &["data", "git"]).cloned().unwrap_or_else(|| json!({}));
    let project = project_policy(view, config, &project_id)?;
    let head = Some(json!(owner_source.head.clone()));
    let receipt_ok = job.as_ref().is_some_and(|job| {
        text(job, "run_id") == text(&owner, "id")
            && text(job, "project") == Some(project_id.as_str())
            && text(job, "stage") == Some("merge")
            && text(job, "status") == Some("succeeded")
            && result.get("ok") == Some(&json!(true))
            && proof.get("merged") == Some(&json!(true))
            && proof.get("head") == head.as_ref()
            && owner_completion.get("head") == head.as_ref()
            && git.get("head") == head.as_ref()
            && git.get("base_commit").and_then(Value::as_str) == Some(owner_source.base_commit.as_str())
            && proof.get("target_branch") == Some(&target_value)
            && merge_proof_verified(&project, &proof)
    });
    if !receipt_ok {
        return reject("Recorded publication receipt could not be verified; inspect it before merging again");
    }
    let commands = path(&result, &["data", "commands"]).and_then(Value::as_array);
    let commands_ok = commands.is_some_and(|list| {
        !list.is_empty()
            && list.iter().all(|c| {
                c.is_object()
                    && c.get("returncode") == Some(&json!(0))
                    && matches!(c.get("error"), None | Some(Value::Null)) | (c.get("error") == Some(&json!("")))
            })
    });
    if !commands_ok {
        return reject("Recorded publication lacks successful trusted command evidence");
    }
    Ok(Some(json!({
        "run_id": owner.get("id").cloned().unwrap_or(Value::Null),
        "head": owner_source.head,
        "target_branch": target,
        "pr_number": proof.get("pr_number").cloned().unwrap_or(Value::Null),
        "pr_url": proof.get("pr_url").cloned().unwrap_or(Value::Null),
        "method": proof.get("method").cloned().unwrap_or_else(|| json!("pull_request")),
    })))
}

// --- dependencies of a card ---------------------------------------------------------------------------------------

/// v1 `BoardManager._dependency_reason` (`board.py:56-96`): why a card with prerequisites cannot start, or `None`.
/// Every failure to read a prerequisite is a reason; none of them is an error.
pub fn dependency_reason(view: &dyn View, config: &Config, card: &Doc) -> Option<String> {
    dependency_reason_with(&Live, view, config, card)
}

pub(crate) fn dependency_reason_with(
    seams: &dyn Seams,
    view: &dyn View,
    config: &Config,
    card: &Doc,
) -> Option<String> {
    let dependencies = card.get("depends_on_cards").filter(|v| truthy(v))?;
    let reconcile = || Some("Card dependencies require source reconciliation".to_string());
    let Some(list) = dependencies.as_array().filter(|l| l.len() <= 12) else {
        return reconcile();
    };
    let ids: Option<Vec<&str>> = list.iter().map(Value::as_str).collect();
    let Some(ids) = ids else {
        return reconcile();
    };
    let mut unique = ids.clone();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() != ids.len() {
        return reconcile();
    }
    let mut proofs: Vec<VerifiedSource> = Vec::new();
    let publishing = publishes(card);
    for id in ids {
        let Ok(prior) = raw_in(view, id) else {
            return Some("A prerequisite card is unavailable".to_string());
        };
        let title = clip(text(&prior, "title").unwrap_or_default(), 180);
        if truthy_at(&prior, "deleted_at") {
            return Some(format!("Prerequisite card is in Trash: {title}"));
        }
        if truthy_at(&prior, "restore_paused") {
            return Some(format!(
                "Prerequisite card was restored paused; explicitly restart it first: {title}"
            ));
        }
        let draft = |doc: &Doc| inner(doc, "origin", "draft_id").cloned();
        if prior.get("project") != card.get("project")
            || draft(&prior) != draft(card)
            || truthy_at(&prior, "managed_externally")
            || prior.get("id") == card.get("id")
        {
            return Some("Prerequisite scope requires owner reconciliation".to_string());
        }
        let run = text(&prior, "run_id")
            .filter(|r| !r.is_empty())
            .and_then(|r| view.run(r))
            .map(|r| doc_of(r.to_v1()));
        let done = text(&prior, "lane") == Some("done")
            && truthy_at(&prior, "completion")
            && run.as_ref().is_some_and(|r| text(r, "status") == Some("completed"));
        if !done && cancelled(&prior, run.as_ref()) {
            // Not v1, which says it waits for the card to finish: a cancelled run never finishes.
            return Some(format!("The task this waits for was cancelled: {title}"));
        }
        let Some(run) = run.filter(|_| done) else {
            return Some(format!("Waiting for prerequisite card to finish: {title}"));
        };
        if publishing
            && (!one_of(inner(&prior, "completion", "action"), ["merge", "deploy"])
                || prior.get("target_branch") != card.get("target_branch"))
        {
            return Some(
                "Publishing dependent work requires every prerequisite to be merged into the same target branch"
                    .to_string(),
            );
        }
        let Ok(source) = verified_source_with(seams, view, config, &run) else {
            return Some(
                "Prerequisite source proof is missing; reconcile its exact test and review checkpoint".to_string(),
            );
        };
        if publishing && merge_receipt_ok(view, &run, &source, card.get("target_branch")).is_none() {
            return Some("Prerequisite merge lacks exact GitHub commit proof; reconcile source first".to_string());
        }
        proofs.push(source);
    }
    let same = |key: fn(&VerifiedSource) -> String| {
        proofs.iter().map(key).collect::<std::collections::BTreeSet<_>>().len() == 1
    };
    if text(card, "completion_action") == Some("verify")
        && (!same(|p| p.base_commit.clone()) || !same(|p| py_dumps(&p.source_context)))
    {
        return Some(
            "Verified prerequisites have different bases or branches; integrate their sources before continuing"
                .to_string(),
        );
    }
    None
}

// --- a prerequisite that will not finish --------------------------------------------------------------------------

/// Why a prerequisite will not finish as it stands, so every card that waits on it waits for ever unless the owner
/// acts. Not v1: v1 tells only Trash and a paused restore apart, and a card that waits on a cancelled one says it
/// waits for it to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stuck {
    /// The prerequisite is in Trash.
    Trash,
    /// It came back from Trash paused: it runs again only when the owner restarts it.
    Paused,
    /// Its run was cancelled and it is not Done.
    Cancelled,
}

/// Whether `prior`'s run (`run`, the run it links) was cancelled and the card is not Done.
fn cancelled(prior: &Doc, run: Option<&Doc>) -> bool {
    text(prior, "lane") != Some("done") && run.is_some_and(|r| text(r, "status") == Some("cancelled"))
}

/// Whether `prior`, a card with its Trash state applied (as [`raw_in`] gives it), will not finish as it stands.
pub fn stuck(view: &dyn View, prior: &Doc) -> Option<Stuck> {
    if truthy_at(prior, "deleted_at") {
        return Some(Stuck::Trash);
    }
    if truthy_at(prior, "restore_paused") {
        return Some(Stuck::Paused);
    }
    let run = text(prior, "run_id")
        .filter(|r| !r.is_empty())
        .and_then(|r| view.run(r))
        .map(|r| doc_of(r.to_v1()));
    cancelled(prior, run.as_ref()).then_some(Stuck::Cancelled)
}

/// The record of a prerequisite the owner stopped waiting for: `dropped_prerequisites` on the card that waited.
pub const DROPPED: &str = "dropped_prerequisites";

/// `POST /api/v1/cards/<id>/start-without-waiting` (owner only, not v1): the card stops waiting for a prerequisite
/// that will not finish as it stands, one in Trash or one whose run was cancelled, and starts from its target branch
/// as that is now. Whatever the prerequisite did and did not merge stays out of it.
///
/// The body names the prerequisite (`{"prerequisite": <card id>}`, with the optional `idempotency_key` a client sends
/// with every owner action). It leaves `depends_on_cards` and is recorded, with why, in [`DROPPED`]; a card that
/// still waits on other prerequisites goes on waiting for them. When nothing holds the card any more, a card that never
/// started is left to the board tick when it is on autopilot, which plans it as soon as a worker can take it, and
/// moves to Plan now when its autopilot is off (deleting a prerequisite turns it off on every dependent), since the
/// owner asked to start it; so does a card whose own run was cancelled. A refused move keeps the drop and answers the
/// refusal after its commit. The same request again after the drop changes nothing and answers the card.
pub fn start_without_waiting(
    ctx: &mut Ctx<'_>,
    card_id: &str,
    body: &Map<String, Value>,
) -> Result<Decision, Rejection> {
    start_without_waiting_with(&Live, ctx, card_id, body)
}

pub(crate) fn start_without_waiting_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    card_id: &str,
    body: &Doc,
) -> Result<Decision, Rejection> {
    if body
        .keys()
        .any(|key| !matches!(key.as_str(), "prerequisite" | "idempotency_key"))
    {
        return reject("Starting without waiting takes only the prerequisite and an idempotency_key");
    }
    let Some(prerequisite) = body.get("prerequisite").and_then(Value::as_str) else {
        return reject("Name the prerequisite card to stop waiting for");
    };
    identifier(prerequisite, "card id")?;
    let card = raw_in(ctx.view, card_id)?;
    if truthy_at(&card, "deleted_at") || truthy_at(&card, "restore_paused") {
        return reject("Restore and explicitly restart the task before editing it");
    }
    if truthy_at(&card, "managed_externally") {
        return reject(EXTERNAL_REASON);
    }
    project_policy(ctx.view, ctx.config, text(&card, "project").unwrap_or_default())?;
    let waits_on: Vec<String> = card
        .get("depends_on_cards")
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if !waits_on.iter().any(|id| id == prerequisite) {
        let dropped = card.get(DROPPED).and_then(Value::as_array).is_some_and(|l| {
            l.iter()
                .any(|d| d.get("card_id").and_then(Value::as_str) == Some(prerequisite))
        });
        if dropped {
            return answer_now(Work::new(ctx), card_id);
        }
        return reject("That card is not a prerequisite of this task");
    }
    if text(&card, "lane") == Some("done") {
        return reject("Completed cards are immutable; create a follow-up card");
    }
    let active = text(&card, "run_id").filter(|id| !id.is_empty()).is_some_and(|id| {
        ctx.view
            .steps_of_run(id)
            .iter()
            .any(|s| matches!(text(&doc_of(s.to_v1()), "status"), Some("running" | "queued")))
    });
    if active {
        return reject("Wait for active card work before changing what it waits for");
    }
    let prior = raw_in(ctx.view, prerequisite)?;
    let title = clip(text(&prior, "title").unwrap_or_default(), 180);
    let because = match stuck(ctx.view, &prior) {
        Some(Stuck::Trash) => "trash",
        Some(Stuck::Cancelled) => "cancelled",
        Some(Stuck::Paused) | None => {
            return Err(Rejection::Conflict(format!(
                "The earlier task can still finish, so this task keeps waiting for it: {title}"
            )));
        }
    };
    let mut after = card.clone();
    let remaining: Vec<&String> = waits_on.iter().filter(|id| *id != prerequisite).collect();
    after.insert("depends_on_cards".to_string(), json!(remaining));
    let mut dropped = after
        .get(DROPPED)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    dropped.push(json!({"card_id": prerequisite, "title": title, "because": because, "at": now_text(ctx.now)}));
    after.insert(DROPPED.to_string(), Value::Array(dropped));
    after.remove("dependency_preflight_error");
    let mut work = Work::new(ctx);
    work.clear_auto_checked(card_id);
    work.put_card(after);
    let now = work.raw(card_id)?;
    let free = dependency_reason_with(seams, &work.view(), work.ctx.config, &now).is_none();
    // A card that never started is planned by the tick when it is on autopilot, and now when it is not. One whose own
    // run was cancelled (deleting a prerequisite cancels its dependents' runs) only starts again from Plan, which keeps
    // nothing of a cancelled run either way. One whose run failed or is blocked keeps its finished steps for a retry.
    let own_run = text(&now, "run_id")
        .filter(|id| !id.is_empty())
        .map(|id| work.run(id).and_then(|r| text(&r, "status").map(str::to_string)));
    let start_now = match own_run {
        None => !truthy_at(&now, "autopilot"),
        Some(status) => status.as_deref() == Some("cancelled"),
    };
    if free && start_now {
        let moved =
            work.seam(|c| crate::board::lanes::move_card_with(seams, c, card_id, &doc_of(json!({"lane": "plan"}))));
        match moved {
            Ok(decision) => {
                let reply = decision.reply.clone();
                work.absorb(decision);
                work.d.reply = reply;
                return Ok(work.finish());
            }
            Err(rejection) => {
                work.d.reply = Reply::RejectedAfterCommit(rejection);
                return Ok(work.finish());
            }
        }
    }
    answer_now(work, card_id)
}

/// IDEAS-01: every card of `cards` that waits on `prerequisite` stops waiting for it, as [`start_without_waiting`]
/// records it (in [`DROPPED`], with `because`), when the owner finishes an idea without that card. A card done or in
/// Trash is left as it is. Nothing is started here: a dependent on autopilot is planned by the board tick once nothing
/// else holds it, and any other waits for the owner to start it.
pub(crate) fn drop_prerequisite(work: &mut Work<'_, '_>, cards: &[String], prerequisite: &str, because: &str) {
    let title = work
        .raw(prerequisite)
        .ok()
        .map(|prior| clip(text(&prior, "title").unwrap_or_default(), 180))
        .unwrap_or_default();
    for id in cards {
        let Ok(card) = work.raw(id) else { continue };
        if truthy_at(&card, "deleted_at") || text(&card, "lane") == Some("done") {
            continue;
        }
        let waits_on: Vec<String> = card
            .get("depends_on_cards")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if !waits_on.iter().any(|w| w == prerequisite) {
            continue;
        }
        let mut after = card.clone();
        let remaining: Vec<&String> = waits_on.iter().filter(|w| *w != prerequisite).collect();
        after.insert("depends_on_cards".to_string(), json!(remaining));
        let mut dropped = after
            .get(DROPPED)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        dropped.push(json!({"card_id": prerequisite, "title": title, "because": because, "at": now_text(work.now())}));
        after.insert(DROPPED.to_string(), Value::Array(dropped));
        after.remove("dependency_preflight_error");
        work.clear_auto_checked(id);
        work.put_card(after);
    }
}

/// The card as the API shows it after `work`, as the reply.
fn answer_now(mut work: Work<'_, '_>, card_id: &str) -> Result<Decision, Rejection> {
    let shown = public_pure_on(&work.view(), work.ctx.config, work.ctx.now, work.raw(card_id)?)?;
    work.d.reply = Reply::V1(Value::Object(shown));
    Ok(work.finish())
}

/// The text of a refusal, as v1's `ValueError` message.
fn message_of(rejection: Rejection) -> String {
    match rejection {
        Rejection::BadRequest(m) | Rejection::Conflict(m) | Rejection::Forbidden(m) => m,
        Rejection::NotFound => "Unknown card".to_string(),
        Rejection::RateLimited => "Too many requests".to_string(),
    }
}

/// The run a dependent card's planner leaves behind, before that run exists (v1 `controller._job`,
/// `controller.py:186-190`).
///
/// `_job` freezes the run's source with `select_source` and stores it as `run["source_context"]` before
/// `_prepare_dependencies` looks at the run (`controller.py:293-294`). In a project with source synchronization the
/// run therefore already holds its `source_context` when [`plan_with`] compares it with the prerequisites' sources,
/// so a check made before the run exists must start from the same run, or it refuses every dependent card that
/// only verifies. The refusal is what `_job` raises: the first thing wrong with the enrollment.
pub(crate) fn planner_run(
    view: &dyn View,
    config: &Config,
    project: &str,
    target_branch: Value,
) -> Result<Doc, String> {
    let mut run = doc_of(json!({"project": project, "target_branch": target_branch}));
    let policy = project_policy(view, config, project).map_err(message_of)?;
    if let Some(source) = select_source(&policy, &run).map_err(message_of)? {
        run.insert("source_context".to_string(), Value::Object(source));
    }
    Ok(run)
}

/// What starting a dependent card changes: the run's fields, the copied bundles' artifact documents, and whether
/// the card's stale preflight note goes away.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct DepPlan {
    pub run_set: Doc,
    pub artifacts: Vec<(String, Doc)>,
    pub clear_error: bool,
}

/// v1 `BoardManager._prepare_dependencies` (`board.py:130-176`) as a plan, or the `ValueError` message. `run` is
/// the dependent card's new run and `planner` the id of its plan step.
pub(crate) fn plan_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    card: &Doc,
    run: &Doc,
    planner: &str,
) -> Result<DepPlan, String> {
    if !truthy_at(card, "depends_on_cards") {
        return Ok(DepPlan::default());
    }
    if let Some(reason) = dependency_reason_with(seams, ctx.view, ctx.config, card) {
        return Err(reason);
    }
    let ids: Vec<String> = card
        .get("depends_on_cards")
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut sources: Vec<(Doc, VerifiedSource)> = Vec::new();
    for id in &ids {
        let prior_card = raw_in(ctx.view, id).map_err(message_of)?;
        let prior = text(&prior_card, "run_id")
            .and_then(|r| ctx.view.run(r))
            .map(|r| doc_of(r.to_v1()))
            .ok_or_else(|| "A prerequisite card is unavailable".to_string())?;
        let source = verified_source_with(seams, ctx.view, ctx.config, &prior).map_err(message_of)?;
        sources.push((prior, source));
    }
    let project = project_policy(ctx.view, ctx.config, text(run, "project").unwrap_or_default()).map_err(message_of)?;
    let mut plan = DepPlan::default();
    if publishing_card(card) {
        let context = select_source(&project, run).map_err(message_of)?;
        let branch_ok = context
            .as_ref()
            .is_some_and(|c| c.get("branch") == card.get("target_branch"));
        if !branch_ok {
            return Err("Publishing dependent work requires enrolled target-branch synchronization".to_string());
        }
        let mut ancestors: Vec<String> = Vec::new();
        for (prior, source) in &sources {
            let commit = merge_receipt_ok(ctx.view, prior, source, card.get("target_branch")).ok_or_else(|| {
                "Prerequisite merge lacks its exact GitHub commit proof; reconcile source first".to_string()
            })?;
            if !ancestors.contains(&commit) {
                ancestors.push(commit);
            }
        }
        plan.run_set
            .insert("required_ancestor_commits".to_string(), json!(ancestors));
    } else {
        let mut bases: Vec<&str> = sources.iter().map(|(_, s)| s.base_commit.as_str()).collect();
        bases.sort_unstable();
        bases.dedup();
        let mut contexts: Vec<String> = sources.iter().map(|(_, s)| py_dumps(&s.source_context)).collect();
        contexts.sort();
        contexts.dedup();
        if bases.len() != 1 || contexts.len() != 1 {
            return Err(
                "Verified prerequisites have different bases or branches; integrate their sources before continuing"
                    .to_string(),
            );
        }
        let context = &sources[0].1.source_context;
        let current = run.get("source_context").filter(|v| !v.is_null());
        if !context.is_null() {
            if current != Some(context) {
                return Err("Verified prerequisite branch differs from the dependent card source".to_string());
            }
            plan.run_set.insert("source_context".to_string(), context.clone());
        } else if current.is_some() {
            return Err("Verified prerequisite source enrollment differs".to_string());
        }
        plan.run_set.insert("base_commit".to_string(), json!(bases[0]));
        let mut bundles: Vec<Value> = Vec::new();
        for (prior, source) in &sources {
            if source.bundle.is_null() {
                continue;
            }
            let (bundle, id, metadata) =
                copy_bundle(seams, ctx, prior, run, planner, &source.bundle).map_err(message_of)?;
            plan.artifacts.push((id, metadata));
            bundles.push(bundle);
        }
        let mut heads: Vec<&str> = Vec::new();
        for (_, source) in &sources {
            if !heads.contains(&source.head.as_str()) {
                heads.push(source.head.as_str());
            }
        }
        plan.run_set.insert(
            "prerequisite_seed".to_string(),
            json!({"bundles": bundles, "heads": heads, "card_ids": ids}),
        );
    }
    plan.clear_error = truthy_at(card, "dependency_preflight_error");
    Ok(plan)
}

fn publishing_card(card: &Doc) -> bool {
    publishes(card)
}

/// v1 `followups._copy_bundle` (`followups.py:191-217`): the dependent run gets its own artifact for the
/// prerequisite's bundle. The bytes stay where they are in the content store; the new artifact document names the
/// same hash, the new run and the planner, and records where it came from.
fn copy_bundle(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    parent: &Doc,
    child: &Doc,
    owner: &str,
    bundle: &Value,
) -> Result<(Value, String, Doc), Rejection> {
    let source_id = bundle.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let metadata = ctx
        .view
        .entity(ARTIFACT_KIND, &source_id)
        .map(doc_of)
        .ok_or(Rejection::NotFound)?;
    let source_run = text(&metadata, "run_id").unwrap_or_default().to_string();
    let parent_id = text(parent, "id").unwrap_or_default();
    if source_run != parent_id {
        let typed = Run::from_v1(&Value::Object(parent.clone())).map_err(|_| Rejection::NotFound)?;
        let delegated = seams.resolve_delegate(ctx.view, ctx.config, &typed)?;
        if delegated.is_none_or(|d| d.id() != source_run) {
            return reject("Continuation source is outside the verified delegated lineage");
        }
    }
    let size = metadata.get("size").and_then(Value::as_i64).unwrap_or(0);
    if !(1..=MAX_BUNDLE).contains(&size) || metadata.get("sha256") != bundle.get("sha256") {
        return reject("Source bundle is unavailable");
    }
    let id = new_id("artifact", ctx.now, ctx.entropy);
    let document = doc_of(json!({
        "id": id, "name": "continuation.bundle", "sha256": bundle.get("sha256").cloned().unwrap_or(Value::Null),
        "size": size, "run_id": child.get("id").cloned().unwrap_or(Value::Null),
        "project": child.get("project").cloned().unwrap_or(Value::Null), "job_id": owner,
        "kind": "git_bundle", "suffix": ".bundle", "mime": "application/octet-stream",
        "created_at": now_text(ctx.now),
        "provenance": {"source_run_id": source_run, "source_conversation_run_id": parent_id,
            "source_artifact_id": source_id},
    }));
    let mut shown = doc_of(bundle.clone());
    shown.insert("id".to_string(), json!(id));
    Ok((Value::Object(shown), id, document))
}

/// v1 `BoardManager._prepare_dependencies` for `pipeline::submit` (`controller.py:293-294`): the events that make
/// a dependent card's new run start from its prerequisites' verified source.
///
/// v1 raises `ValueError` from here and the whole submit rolls back, so no run exists. This seam returns events
/// and cannot refuse, so [`crate::board::lanes::move_card`] runs the same checks before it submits and refuses
/// first; they cannot fail again on the same view. Should they ever, the new run must not go on from an unrelated
/// base, so it fails closed: the run is blocked with the reason, its planner is blocked so that no worker claims
/// it, and the card shows the reason as `dependency_preflight_error`. v1 defines no `BlockCause` for this site;
/// `WorkspacePolicy`, the cause of a step the project's source policy refuses to dispatch, is the nearest.
///
/// [`try_prepare`] is the form that refuses, as v1 does; `submit` can roll back and so should call it (P1-12).
pub fn prepare(ctx: &mut Ctx<'_>, card: &Card, run: &Run, planner: &Step) -> Vec<NewEvent> {
    prepare_with(&Live, ctx, card, run, planner)
}

/// [`prepare`], with the refusal v1 raises: `BadRequest` with the message of the first thing wrong, and no events.
pub fn try_prepare(ctx: &mut Ctx<'_>, card: &Card, run: &Run, planner: &Step) -> Result<Vec<NewEvent>, Rejection> {
    try_prepare_with(&Live, ctx, card, run, planner)
}

pub(crate) fn prepare_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    card: &Card,
    run: &Run,
    planner: &Step,
) -> Vec<NewEvent> {
    match try_prepare_with(seams, ctx, card, run, planner) {
        Ok(events) => events,
        Err(refusal) => refuse(seams, ctx, card, run, planner, &message_of(refusal)),
    }
}

pub(crate) fn try_prepare_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    card: &Card,
    run: &Run,
    planner: &Step,
) -> Result<Vec<NewEvent>, Rejection> {
    // The card as the view holds it now. A caller may hold the copy from before the run was linked to it, and
    // writing that copy back would unlink the run.
    let card_doc = raw_in(ctx.view, card.id())?;
    let run_doc = doc_of(run.to_v1());
    let plan = plan_with(seams, ctx, &card_doc, &run_doc, planner.id()).map_err(Rejection::BadRequest)?;
    let mut work = Work::new(ctx);
    if !plan.run_set.is_empty() {
        work.d.events.push(fields_set(
            crate::entities::run::KIND,
            run.id(),
            plan.run_set,
            Vec::new(),
        ));
    }
    for (id, document) in plan.artifacts {
        work.d.events.push(fields_set(ARTIFACT_KIND, &id, document, Vec::new()));
    }
    if plan.clear_error {
        let mut after = card_doc;
        after.remove("dependency_preflight_error");
        work.put_card(after);
    }
    Ok(work.finish().events)
}

/// The fail-closed answer of [`prepare`].
fn refuse(seams: &dyn Seams, ctx: &mut Ctx<'_>, card: &Card, run: &Run, planner: &Step, reason: &str) -> Vec<NewEvent> {
    let mut work = Work::new(ctx);
    if let Ok(mut raw) = raw_in(work.ctx.view, card.id()) {
        raw.insert("dependency_preflight_error".to_string(), json!(clip(reason, 400)));
        work.put_card(raw);
    }
    let summary = format!("Blocked before planning: {reason}");
    let blocked =
        work.seam(|c| seams.finish_run(c, run, RunStatus::Blocked, &summary, Some(BlockCause::WorkspacePolicy)));
    work.extend(blocked);
    work.d.events.push(fields_set(
        crate::entities::step::KIND,
        planner.id(),
        doc_of(json!({"status": "blocked"})),
        Vec::new(),
    ));
    work.finish().events
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::board::card::doc_of;
    use crate::board::completion::fixtures::{BASE, World, obj};
    use crate::entities::{card as card_entity, run as run_entity, step as step_entity};

    const MERGED: &str = "cccccccccccccccccccccccccccccccccccccccc";

    fn id_of(card: &Doc) -> String {
        text(card, "id").unwrap_or_default().to_string()
    }

    /// IDEAS-01: a prerequisite of an idea lands by a direct push, which may create the idea branch, or by a merge
    /// commit onto the idea branch's head; the dependent starts at the commit the receipt names.
    #[test]
    fn an_idea_prerequisite_lands_by_direct_push_or_idea_merge() {
        let mut view = crate::view::MemView::new();
        let head = "d".repeat(40);
        let source = VerifiedSource {
            base_commit: BASE.to_string(),
            head: head.clone(),
            bundle: Value::Null,
            source_context: Value::Null,
            test_job_id: "job-test".into(),
            review_job_id: "job-review".into(),
            source_run_id: None,
        };
        let run = obj(json!({"id": "run-1", "merge_job_id": "job-merge"}));
        let target = json!("kordlet/add-export");
        let mut receipt = |merge: Value| {
            view.apply_events(&[crate::view::fields_set(
                step_entity::KIND,
                "job-merge",
                obj(json!({"id": "job-merge", "run_id": "run-1", "status": "succeeded",
                    "result": {"data": {"merge": merge}}})),
                Vec::new(),
            )]);
            merge_receipt_ok(&view, &run, &source, Some(&target))
        };
        let pushed = json!({"merged": true, "method": "direct_push", "created": true, "target_branch": target,
            "head": head, "merge_commit": head, "verified_via": "github_api"});
        assert_eq!(receipt(pushed), Some(head.clone()));
        let merged = json!({"merged": true, "method": "idea_merge", "target_branch": target, "head": head,
            "base_head": MERGED, "merge_commit": "e".repeat(40), "verified_via": "github_api"});
        assert_eq!(receipt(merged), Some("e".repeat(40)));
        let no_base = json!({"merged": true, "method": "idea_merge", "target_branch": target, "head": head,
            "base_head": head, "merge_commit": "e".repeat(40), "verified_via": "github_api"});
        assert_eq!(receipt(no_base), None);
        let elsewhere = json!({"merged": true, "method": "idea_merge", "target_branch": "main", "head": head,
            "base_head": MERGED, "merge_commit": "e".repeat(40), "verified_via": "github_api"});
        assert_eq!(receipt(elsewhere), None);
    }

    fn verify_policy() -> Value {
        json!({"authorization": "x", "allowed_harnesses": ["codex", "claude"], "test_commands": [["t"]],
            "completion_action": "verify", "max_attempts": 1})
    }

    fn publish_policy() -> Value {
        let mut policy = crate::board::completion::fixtures::demo_policy();
        policy["source_sync"] = json!({"branches": ["main"]});
        policy
    }

    /// A card that finished by verification; its run holds the exact test and review proof.
    fn verified_done(w: &mut World, title: &str) -> String {
        let card = w
            .create(json!({"description": title, "autopilot": false, "lane": "plan", "target_branch": "main"}))
            .unwrap();
        let id = id_of(&card);
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "review").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "{\"approved\":true,\"summary\":\"ok\"}", json!({}));
        w.mv(&id, "done").unwrap();
        id
    }

    /// A card that finished by a proven merge.
    fn merged_done(w: &mut World) -> String {
        let card = w.verified();
        let id = id_of(&card);
        w.observe_branches(&["main"]);
        w.mv(&id, "done").unwrap();
        let job = w.claim().unwrap();
        let proof = json!({"merged": true, "target_branch": "main", "head": BASE, "verified_via": "github_api",
            "merge_commit": MERGED, "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7"});
        w.finish(
            &job,
            true,
            "Finished",
            json!({"merge": proof, "commands": [{"argv": ["/trusted/merge-helper"], "returncode": 0}]}),
        );
        assert_eq!(w.card(&id)["lane"], "done");
        id
    }

    fn run_doc_of(w: &World, card: &str) -> Doc {
        w.run_doc(text(&w.card(card), "run_id").unwrap())
    }

    fn dependent(w: &mut World, on: &str, extra: Value) -> String {
        let mut body = obj(
            json!({"description": "Dependent task", "autopilot": false, "start_immediately": false,
            "target_branch": "main"}),
        );
        body.extend(obj(extra));
        let id = id_of(&w.create(Value::Object(body)).unwrap());
        w.patch(card_entity::KIND, &id, json!({"depends_on_cards": [on]}));
        id
    }

    fn step_id(w: &World, run: &str, stage: &str) -> String {
        let step = w.steps(run).into_iter().find(|s| s["stage"] == stage).unwrap();
        text(&step, "id").unwrap().to_string()
    }

    #[test]
    fn a_dependent_card_waits_and_then_starts_from_its_prerequisites_verified_source() {
        let mut w = World::with_policy(verify_policy());
        let prior = id_of(
            &w.create(json!({"description": "Prerequisite", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let dep = dependent(&mut w, &prior, json!({}));
        let waiting = w.card(&dep);
        assert_eq!(waiting["status"], "waiting_dependencies");
        assert!(
            waiting["dependency_blocked_reason"]
                .as_str()
                .unwrap()
                .starts_with("Waiting for prerequisite card to finish: Prerequisite")
        );
        assert_eq!(waiting["available_transitions"], json!([]));
        assert_eq!(
            w.mv(&dep, "plan"),
            Err(Rejection::Conflict(
                waiting["dependency_blocked_reason"].as_str().unwrap().to_string()
            ))
        );
        // The prerequisite finishes.
        let done = verified_done(&mut World::with_policy(verify_policy()), "unused");
        let _ = done;
        let mut w = World::with_policy(verify_policy());
        let prior = verified_done(&mut w, "Prerequisite");
        let dep = dependent(&mut w, &prior, json!({}));
        assert_eq!(w.card(&dep)["status"], "idle");
        let started = w.mv(&dep, "plan").unwrap();
        assert_eq!(started["status"], "planning");
        let run = w.run_doc(text(&started, "run_id").unwrap());
        assert_eq!(run["base_commit"], BASE);
        assert_eq!(
            run["prerequisite_seed"],
            json!({"bundles": [], "heads": [BASE], "card_ids": [prior]})
        );
        assert!(
            raw_in(&w.view, &dep)
                .unwrap()
                .get("dependency_preflight_error")
                .is_none()
        );
    }

    #[test]
    fn a_dependent_card_that_publishes_requires_the_prerequisites_merge_commits_as_ancestors() {
        let mut w = World::with_policy(publish_policy());
        let prior = merged_done(&mut w);
        let dep = dependent(&mut w, &prior, json!({}));
        assert_eq!(
            w.card(&dep)["status"],
            "idle",
            "{:?}",
            w.card(&dep)["dependency_blocked_reason"]
        );
        let started = w.mv(&dep, "plan").unwrap();
        let run = w.run_doc(text(&started, "run_id").unwrap());
        assert_eq!(run["required_ancestor_commits"], json!([MERGED]));
        assert!(run.get("prerequisite_seed").is_none());
    }

    #[test]
    fn publishing_without_target_branch_synchronization_is_refused_before_a_run_exists() {
        let mut w = World::with_policy(publish_policy());
        let prior = merged_done(&mut w);
        let dep = dependent(&mut w, &prior, json!({}));
        // The prerequisite ran before the project enrolled source synchronization: its run froze no source.
        let prior_run = text(&run_doc_of(&w, &prior), "id").unwrap().to_string();
        w.patch(run_entity::KIND, &prior_run, json!({"source_context": null}));
        w.unset_policy("source_sync");
        let submitted = w.fake.called("submit");
        let refused = w.mv(&dep, "plan");
        let message = "Publishing dependent work requires enrolled target-branch synchronization";
        assert_eq!(refused, Err(Rejection::BadRequest(message.to_string())));
        assert_eq!(w.fake.called("submit"), submitted, "no run was made");
        let card = w.card(&dep);
        assert!(card["run_id"].is_null());
        assert_eq!(card["status"], "blocked");
        assert_eq!(card["dependency_blocked_reason"], message);
        assert_eq!(card["available_transitions"], json!(["plan"]));
        // Fixing the enrolment clears the note when the card starts.
        w.set_policy("source_sync", json!({"branches": ["main"]}));
        w.mv(&dep, "plan").unwrap();
        assert!(
            raw_in(&w.view, &dep)
                .unwrap()
                .get("dependency_preflight_error")
                .is_none()
        );
    }

    #[test]
    fn dependency_reasons_name_what_is_wrong() {
        let mut w = World::with_policy(verify_policy());
        let prior = verified_done(&mut w, "Prerequisite");
        let dep = dependent(&mut w, &prior, json!({}));
        let reason = |w: &World, card: &str| {
            let raw = raw_in(&w.view, card).unwrap();
            dependency_reason_with(&w.fake, &w.view, &w.config, &raw)
        };
        assert_eq!(reason(&w, &dep), None);
        // No dependencies at all.
        let plain = id_of(
            &w.create(json!({"description": "Plain", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        assert_eq!(reason(&w, &plain), None);
        let set = |w: &mut World, value: Value| w.patch(card_entity::KIND, &dep, json!({"depends_on_cards": value}));
        let reconcile = Some("Card dependencies require source reconciliation".to_string());
        set(&mut w, json!(["a", "a"]));
        assert_eq!(reason(&w, &dep), reconcile);
        set(&mut w, json!((0..13).map(|n| format!("c{n}")).collect::<Vec<_>>()));
        assert_eq!(reason(&w, &dep), reconcile);
        set(&mut w, json!("not-a-list"));
        assert_eq!(reason(&w, &dep), reconcile);
        set(&mut w, json!([5]));
        assert_eq!(reason(&w, &dep), reconcile);
        set(&mut w, json!(["ghost"]));
        assert_eq!(reason(&w, &dep), Some("A prerequisite card is unavailable".to_string()));
        set(&mut w, json!(["bad id"]));
        assert_eq!(reason(&w, &dep), Some("A prerequisite card is unavailable".to_string()));
        set(&mut w, json!([dep.clone()]));
        assert_eq!(
            reason(&w, &dep),
            Some("Prerequisite scope requires owner reconciliation".to_string()),
            "a card cannot depend on itself"
        );
        set(&mut w, json!([prior.clone()]));
        // Another draft is another scope.
        w.patch(card_entity::KIND, &dep, json!({"origin": {"draft_id": "other"}}));
        assert_eq!(
            reason(&w, &dep),
            Some("Prerequisite scope requires owner reconciliation".to_string())
        );
        w.patch(card_entity::KIND, &dep, json!({"origin": {}}));
        w.patch(card_entity::KIND, &prior, json!({"managed_externally": true}));
        assert_eq!(
            reason(&w, &dep),
            Some("Prerequisite scope requires owner reconciliation".to_string())
        );
        w.patch(card_entity::KIND, &prior, json!({"managed_externally": false}));
        assert_eq!(reason(&w, &dep), None);
        // The prerequisite's source proof must hold.
        let run = run_doc_of(&w, &prior);
        let run_id = text(&run, "id").unwrap().to_string();
        w.patch(
            step_entity::KIND,
            &step_id(&w, &run_id, "implement"),
            json!({"status": "failed"}),
        );
        assert_eq!(
            reason(&w, &dep),
            Some("Prerequisite source proof is missing; reconcile its exact test and review checkpoint".to_string())
        );
    }

    #[test]
    fn publishing_dependents_need_merged_prerequisites_with_exact_proof() {
        let mut w = World::with_policy(publish_policy());
        let prior = merged_done(&mut w);
        let dep = dependent(&mut w, &prior, json!({}));
        let reason = |w: &World| {
            let raw = raw_in(&w.view, &dep).unwrap();
            dependency_reason_with(&w.fake, &w.view, &w.config, &raw)
        };
        assert_eq!(reason(&w), None);
        w.patch(card_entity::KIND, &dep, json!({"target_branch": "dev"}));
        assert!(
            reason(&w)
                .unwrap()
                .starts_with("Publishing dependent work requires every prerequisite")
        );
        w.patch(card_entity::KIND, &dep, json!({"target_branch": "main"}));
        let run = run_doc_of(&w, &prior);
        let merge_step = step_id(&w, text(&run, "id").unwrap(), "merge");
        let expect = Some("Prerequisite merge lacks exact GitHub commit proof; reconcile source first".to_string());
        let mut result = obj(w.view.step(&merge_step).unwrap().to_v1())["result"].clone();
        result["data"]["merge"]["verified_via"] = json!("local");
        w.patch(step_entity::KIND, &merge_step, json!({"result": result.clone()}));
        assert_eq!(reason(&w), expect);
        result["data"]["merge"]["verified_via"] = json!("github_api");
        result["data"]["merge"]["merge_commit"] = json!("short");
        w.patch(step_entity::KIND, &merge_step, json!({"result": result}));
        assert_eq!(reason(&w), expect);
    }

    #[test]
    fn verified_source_names_the_first_thing_that_is_wrong() {
        let mut w = World::with_policy(verify_policy());
        let prior = verified_done(&mut w, "Prerequisite");
        let run = run_doc_of(&w, &prior);
        let run_id = text(&run, "id").unwrap().to_string();
        let ok = verified_source_with(&w.fake, &w.view, &w.config, &run).unwrap();
        assert_eq!((ok.base_commit.as_str(), ok.head.as_str()), (BASE, BASE));
        assert!(ok.bundle.is_null() && ok.source_context.is_null() && ok.source_run_id.is_none());
        assert_eq!(ok.review_job_id, step_id(&w, &run_id, "review"));
        let check = |w: &World| {
            let run = w.run_doc(&run_id);
            verified_source_with(&w.fake, &w.view, &w.config, &run)
        };
        let bad = |m: &str| Err::<VerifiedSource, _>(Rejection::BadRequest(m.to_string()));
        let revert = |w: &mut World, kind: &EntityKind, id: &str, key: &str, value: Value| {
            w.patch(kind.clone(), id, json!({key: value}))
        };
        let (review, test, implement) = (
            step_id(&w, &run_id, "review"),
            step_id(&w, &run_id, "test"),
            step_id(&w, &run_id, "implement"),
        );
        // Each case breaks one thing and puts it back.
        revert(&mut w, &run_entity::KIND, &run_id, "status", json!("running"));
        assert_eq!(
            check(&w),
            bad("The parent task must finish trusted tests and independent review first")
        );
        revert(&mut w, &run_entity::KIND, &run_id, "status", json!("completed"));
        revert(&mut w, &run_entity::KIND, &run_id, "kind", json!("session_history"));
        assert_eq!(
            check(&w),
            bad("Imported history supports questions; connect executable source before starting a task")
        );
        w.patch(run_entity::KIND, &run_id, json!({"kind": null}));
        revert(&mut w, &step_entity::KIND, &review, "status", json!("failed"));
        assert_eq!(check(&w), bad("One exact successful independent review is required"));
        revert(&mut w, &step_entity::KIND, &review, "status", json!("succeeded"));
        revert(&mut w, &step_entity::KIND, &test, "status", json!("failed"));
        assert_eq!(
            check(&w),
            bad("The independent review must reference its exact successful test")
        );
        revert(&mut w, &step_entity::KIND, &test, "status", json!("succeeded"));
        revert(&mut w, &run_entity::KIND, &run_id, "base_commit", json!("b".repeat(40)));
        assert_eq!(check(&w), bad("Parent test and review source revisions differ"));
        revert(&mut w, &run_entity::KIND, &run_id, "base_commit", json!(BASE));
        revert(
            &mut w,
            &run_entity::KIND,
            &run_id,
            "verified_commit",
            json!("b".repeat(40)),
        );
        assert_eq!(check(&w), bad("Parent test and review source revisions differ"));
        revert(&mut w, &run_entity::KIND, &run_id, "verified_commit", json!(BASE));
        revert(&mut w, &step_entity::KIND, &implement, "status", json!("failed"));
        assert_eq!(
            check(&w),
            bad("The verified test lacks its successful implementation prerequisites")
        );
        revert(&mut w, &step_entity::KIND, &implement, "status", json!("succeeded"));
        revert(&mut w, &run_entity::KIND, &run_id, "task_deleted", json!(true));
        assert!(matches!(check(&w), Err(Rejection::BadRequest(m)) if m.starts_with("This task was deleted.")));
        w.patch(run_entity::KIND, &run_id, json!({"task_deleted": null}));
        assert!(check(&w).is_ok());
        // An unknown project is refused first.
        revert(&mut w, &run_entity::KIND, &run_id, "project", json!("ghost"));
        assert_eq!(check(&w), bad("Project is not enrolled"));
    }

    #[test]
    fn a_source_with_changes_needs_a_bundle_that_belongs_to_the_test() {
        let mut w = World::with_policy(verify_policy());
        let prior = verified_done(&mut w, "With changes");
        let run = run_doc_of(&w, &prior);
        let run_id = text(&run, "id").unwrap().to_string();
        let (review, test) = (step_id(&w, &run_id, "review"), step_id(&w, &run_id, "test"));
        let head = "d".repeat(40);
        let sha = "e".repeat(64);
        let bundle = json!({"id": "artifact-1", "base_commit": BASE, "head": head, "sha256": sha});
        let git_of = |bundle: Option<&Value>| {
            let mut git = json!({"base_commit": BASE, "head": head});
            if let Some(b) = bundle {
                git["bundle"] = b.clone();
            }
            git
        };
        let set_git = |w: &mut World, bundle: Option<&Value>| {
            for step in [&test, &review] {
                let mut result = obj(w.view.step(step).unwrap().to_v1())["result"].clone();
                result["data"]["git"] = git_of(bundle);
                w.patch(step_entity::KIND, step, json!({"result": result}));
            }
        };
        w.patch(
            run_entity::KIND,
            &run_id,
            json!({"tested_commit": head, "verified_commit": head}),
        );
        set_git(&mut w, None);
        let check = |w: &World| verified_source_with(&w.fake, &w.view, &w.config, &w.run_doc(&run_id));
        let bad = |m: &str| Err::<VerifiedSource, _>(Rejection::BadRequest(m.to_string()));
        assert_eq!(check(&w), bad("The exact verified source bundle is unavailable"));
        set_git(&mut w, Some(&bundle));
        assert_eq!(check(&w), Err(Rejection::NotFound), "the artifact document is unknown");
        let metadata = |job: &str, size: i64, sha: &str| {
            json!({"id": "artifact-1", "run_id": run_id, "project": "demo", "job_id": job, "kind": "git_bundle",
                "suffix": ".bundle", "sha256": sha, "size": size})
        };
        w.view.apply_events(&[crate::board::completion::fixtures::patch(
            ARTIFACT_KIND,
            "artifact-1",
            metadata("job-other", 10, &sha),
        )]);
        assert_eq!(
            check(&w),
            bad("The verified source artifact does not belong to this test")
        );
        w.view.apply_events(&[crate::board::completion::fixtures::patch(
            ARTIFACT_KIND,
            "artifact-1",
            metadata(&test, 0, &sha),
        )]);
        assert_eq!(
            check(&w),
            bad("The verified source artifact does not belong to this test"),
            "an empty file"
        );
        w.view.apply_events(&[crate::board::completion::fixtures::patch(
            ARTIFACT_KIND,
            "artifact-1",
            metadata(&test, MAX_BUNDLE + 1, &sha),
        )]);
        assert!(check(&w).is_err(), "a file over 20 MiB");
        w.view.apply_events(&[crate::board::completion::fixtures::patch(
            ARTIFACT_KIND,
            "artifact-1",
            metadata(&test, 4096, &sha),
        )]);
        let found = check(&w).unwrap();
        assert_eq!(
            (found.head.as_str(), found.bundle["id"].clone()),
            (head.as_str(), json!("artifact-1"))
        );
        let mut wrong = bundle.clone();
        wrong["sha256"] = json!("xyz");
        set_git(&mut w, Some(&wrong));
        assert_eq!(check(&w), bad("The verified source bundle has an invalid identity"));
    }

    #[test]
    fn a_run_whose_completion_was_delegated_takes_the_delegates_source() {
        let mut w = World::with_policy(verify_policy());
        let prior = verified_done(&mut w, "Delegating");
        let run_id = text(&run_doc_of(&w, &prior), "id").unwrap().to_string();
        let child = crate::entities::run::Run::from_v1(&Value::Object(run_doc_of(&w, &prior))).unwrap();
        w.patch(
            run_entity::KIND,
            &run_id,
            json!({"completion": {"via_run_id": "run-child", "reason": "ci_repair"}}),
        );
        *w.fake.delegate.borrow_mut() = None;
        let run = w.run_doc(&run_id);
        assert_eq!(
            verified_source_with(&w.fake, &w.view, &w.config, &run),
            Err(Rejection::BadRequest(
                "Delegated CI source is missing or recursive".to_string()
            ))
        );
        // The delegate is a verified run itself; its source is the delegator's source.
        let mut delegate = obj(child.to_v1());
        delegate.remove("completion");
        let delegate_run = crate::entities::run::Run::from_v1(&Value::Object(delegate)).unwrap();
        *w.fake.delegate.borrow_mut() = Some(delegate_run);
        let source = verified_source_with(&w.fake, &w.view, &w.config, &run).unwrap();
        assert_eq!(source.source_run_id.as_deref(), Some(run_id.as_str()));
        // The live seam asks CI recovery's own records, which here have no completion receipt: it fails closed.
        let live = verified_source(&w.view, &w.config, &run);
        assert!(matches!(live, Err(Rejection::BadRequest(m)) if m.contains("receipt")));
    }

    #[test]
    fn a_recorded_publication_is_found_only_with_its_exact_receipt() {
        let mut w = World::with_policy(publish_policy());
        let prior = merged_done(&mut w);
        let parent = run_doc_of(&w, &prior);
        let source = verified_source_with(&w.fake, &w.view, &w.config, &parent).unwrap();
        let find = |w: &World, parent: &Doc, target: &str| {
            merged_publication_with(&w.fake, &w.view, &w.config, parent, &source, target)
        };
        let found = find(&w, &parent, "main").unwrap().unwrap();
        assert_eq!(found["run_id"], parent["id"]);
        assert_eq!(
            (
                found["head"].clone(),
                found["pr_number"].clone(),
                found["method"].clone()
            ),
            (json!(BASE), json!(7), json!("pull_request"))
        );
        assert_eq!(found["pr_url"], "https://github.com/owner/repo/pull/7");
        // Another target is not this publication.
        assert_eq!(find(&w, &parent, "dev"), Ok(None));
        let run_id = text(&parent, "id").unwrap().to_string();
        let merge = step_id(&w, &run_id, "merge");
        let original = obj(w.view.step(&merge).unwrap().to_v1())["result"].clone();
        let unverified = Rejection::BadRequest(
            "Recorded publication receipt could not be verified; inspect it before merging again".into(),
        );
        let mut result = original.clone();
        result["data"]["merge"]["pr_number"] = json!(8);
        w.patch(step_entity::KIND, &merge, json!({"result": result}));
        assert_eq!(find(&w, &parent, "main"), Err(unverified.clone()));
        let mut result = original.clone();
        result["data"]["commands"] = json!([{"argv": ["x"], "returncode": 1}]);
        w.patch(step_entity::KIND, &merge, json!({"result": result}));
        assert_eq!(
            find(&w, &parent, "main"),
            Err(Rejection::BadRequest(
                "Recorded publication lacks successful trusted command evidence".into()
            ))
        );
        let mut result = original.clone();
        result["data"]["commands"] = json!([{"argv": ["x"], "returncode": 0, "error": ""}]);
        w.patch(step_entity::KIND, &merge, json!({"result": result}));
        assert!(
            find(&w, &parent, "main").unwrap().is_some(),
            "an empty error string is no error"
        );
        w.patch(step_entity::KIND, &merge, json!({"result": original}));
        // A recorded completion for another head needs reconciliation.
        let mut other = parent.clone();
        other["completion"]["head"] = json!("b".repeat(40));
        assert_eq!(
            find(&w, &other, "main"),
            Err(Rejection::BadRequest(
                "Recorded completion differs from the verified source; reconcile publication".into()
            ))
        );
        // A parent without any completion has nothing recorded.
        let mut loose = parent.clone();
        loose.remove("completion");
        assert_eq!(find(&w, &loose, "main"), Ok(None));
    }

    #[test]
    fn follow_up_kinds_are_explicit_or_recognised() {
        let kind = |v: Value| request_kind(&obj(v));
        assert_eq!(kind(json!({})), Ok("question"));
        assert_eq!(kind(json!({"text": "  Merge Results "})), Ok("merge"));
        assert_eq!(kind(json!({"kind": "auto", "text": "merge this"})), Ok("merge"));
        assert_eq!(
            kind(json!({"kind": "auto", "text": "please merge this"})),
            Ok("question")
        );
        assert_eq!(kind(json!({"kind": "task"})), Ok("task"));
        assert_eq!(kind(json!({"kind": "merge"})), Ok("merge"));
        let bad = Err(Rejection::BadRequest(
            "Follow-up kind must be auto, question, task or merge".to_string(),
        ));
        assert_eq!(kind(json!({"kind": "deploy"})), bad);
        assert_eq!(kind(json!({"kind": 3})), bad);
    }

    #[test]
    fn source_selection_freezes_an_enrolled_branch() {
        let project = obj(
            json!({"github_repo": "owner/repo", "source_sync": {"branches": ["main", "dev"], "default_branch": "main"}}),
        );
        let run = |v: Value| obj(v);
        assert_eq!(
            select_source(&project, &run(json!({}))),
            Ok(Some(obj(json!({"github_repo": "owner/repo", "branch": "main"}))))
        );
        assert_eq!(
            select_source(&project, &run(json!({"target_branch": "dev"}))),
            Ok(Some(obj(json!({"github_repo": "owner/repo", "branch": "dev"}))))
        );
        assert_eq!(
            select_source(&project, &run(json!({"target_branch": "x"}))),
            Err(Rejection::BadRequest(
                "Selected source branch is outside the enrolled branch allowlist".into()
            ))
        );
        // A frozen context is kept whatever the target says.
        let frozen = json!({"github_repo": "owner/repo", "branch": "dev"});
        assert_eq!(
            select_source(
                &project,
                &run(json!({"target_branch": "main", "source_context": frozen}))
            ),
            Ok(Some(obj(frozen.clone())))
        );
        assert!(
            select_source(
                &project,
                &run(json!({"source_context": {"github_repo": "owner/repo", "branch": "gone"}}))
            )
            .is_err()
        );
        assert_eq!(select_source(&obj(json!({})), &run(json!({}))), Ok(None));
        assert_eq!(
            select_source(&obj(json!({})), &run(json!({"source_context": frozen}))),
            Err(Rejection::BadRequest(
                "Source sync enrollment was removed from an active run".into()
            ))
        );
        let one = obj(json!({"github_repo": "owner/repo", "source_sync": {"branches": ["main"]}}));
        assert_eq!(select_source(&one, &run(json!({}))).unwrap().unwrap()["branch"], "main");
        for broken in [
            json!({"source_sync": {"branches": ["main"]}}),
            json!({"github_repo": "owner/repo", "source_sync": {"branches": []}}),
            json!({"github_repo": "owner/repo", "source_sync": {"branches": ["main"], "other": 1}}),
            json!({"github_repo": "owner/repo", "source_sync": {"branches": ["main"], "default_branch": "zzz"}}),
            json!({"github_repo": "../repo", "source_sync": {"branches": ["main"]}}),
            json!({"github_repo": "owner/repo", "source_sync": 5}),
        ] {
            assert!(
                select_source(&obj(broken.clone()), &run(json!({}))).is_err(),
                "{broken}"
            );
        }
        let _ = doc_of(json!({}));
    }

    #[test]
    fn a_merge_proof_is_a_merged_pull_request_or_an_enrolled_direct_fast_forward() {
        let project = obj(
            json!({"github_repo": "owner/repo", "default_branch": "main", "direct_push": true, "merge_branches": ["main", "dev"]}),
        );
        let pr =
            json!({"verified_via": "github_api", "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7"});
        assert!(merge_proof_verified(&project, &pr));
        let mut other_repo = pr.clone();
        other_repo["pr_url"] = json!("https://github.com/other/repo/pull/7");
        assert!(!merge_proof_verified(&project, &other_repo));
        assert!(!merge_proof_verified(
            &project,
            &json!({"pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7"})
        ));
        assert!(!merge_proof_verified(
            &project,
            &json!({"verified_via": "github_api", "pr_number": true})
        ));
        assert!(!merge_proof_verified(
            &project,
            &json!({"verified_via": "github_api", "pr_number": 0})
        ));
        assert!(!merge_proof_verified(&project, &json!("proof")));
        let head = "a".repeat(40);
        let direct = |target: &str| {
            json!({"verified_via": "github_api", "method": "direct_push", "target_branch": target,
            "head": head, "merge_commit": head})
        };
        assert!(merge_proof_verified(&project, &direct("dev")));
        assert!(
            !merge_proof_verified(&project, &direct("main")),
            "the default branch always goes through a pull request"
        );
        assert!(!merge_proof_verified(&project, &direct("other")));
        let mut with_pr = direct("dev");
        with_pr["pr_number"] = json!(3);
        assert!(!merge_proof_verified(&project, &with_pr));
        let mut other_commit = direct("dev");
        other_commit["merge_commit"] = json!("b".repeat(40));
        assert!(!merge_proof_verified(&project, &other_commit));
        let mut no_flag = project.clone();
        no_flag.remove("direct_push");
        assert!(!merge_proof_verified(&no_flag, &direct("dev")));
    }

    fn synced_verify_policy() -> Value {
        let mut policy = verify_policy();
        policy["github_repo"] = json!("owner/repo");
        policy["source_sync"] = json!({"branches": ["main", "dev"], "default_branch": "main"});
        policy
    }

    const MAIN: &str = "main";

    fn context_of(branch: &str) -> Value {
        json!({"github_repo": "owner/repo", "branch": branch})
    }

    #[test]
    fn a_verify_only_dependent_card_in_a_source_synced_project_starts_from_its_prerequisites_source() {
        // v1's planner `_job` freezes the run's source before `_prepare_dependencies` compares it with the
        // prerequisites', so the check made before the run exists must see the same run.
        let mut w = World::with_policy(synced_verify_policy());
        let prior = verified_done(&mut w, "Prerequisite");
        assert_eq!(
            run_doc_of(&w, &prior)["source_context"],
            context_of(MAIN),
            "a run of a source-synced project freezes its source"
        );
        let dep = dependent(&mut w, &prior, json!({}));
        assert_eq!(w.card(&dep)["status"], "idle");
        let submitted = w.fake.called("submit");
        let started = w.mv(&dep, "plan").expect("v1 starts this card");
        assert_eq!(w.fake.called("submit"), submitted + 1);
        assert_eq!(started["status"], "planning");
        let run = w.run_doc(text(&started, "run_id").unwrap());
        assert_eq!(
            run["source_context"],
            context_of(MAIN),
            "it keeps the prerequisite's source"
        );
        assert_eq!(run["base_commit"], BASE, "and its base");
        assert_eq!(
            run["prerequisite_seed"],
            json!({"bundles": [], "heads": [BASE], "card_ids": [prior]})
        );
        let card = raw_in(&w.view, &dep).unwrap();
        assert!(card.get("dependency_preflight_error").is_none());
        assert_eq!(text(&card, "run_id"), text(&run, "id"));
    }

    #[test]
    fn a_dependent_card_on_another_enrolled_branch_than_its_prerequisite_is_still_refused() {
        let mut w = World::with_policy(synced_verify_policy());
        let prior = verified_done(&mut w, "Prerequisite");
        // The prerequisite was verified on `dev`; the dependent card builds on `main`.
        let prior_run = text(&run_doc_of(&w, &prior), "id").unwrap().to_string();
        w.patch(
            run_entity::KIND,
            &prior_run,
            json!({"source_context": context_of("dev")}),
        );
        let dep = dependent(&mut w, &prior, json!({}));
        let submitted = w.fake.called("submit");
        let message = "Verified prerequisite branch differs from the dependent card source";
        assert_eq!(w.mv(&dep, "plan"), Err(Rejection::BadRequest(message.to_string())));
        assert_eq!(w.fake.called("submit"), submitted, "no run was made");
        let card = raw_in(&w.view, &dep).unwrap();
        assert_eq!(card["dependency_preflight_error"], message);
        assert!(card["run_id"].is_null());
    }

    #[test]
    fn the_planner_run_is_refused_for_what_the_planner_job_refuses() {
        let mut w = World::with_policy(synced_verify_policy());
        let run = |w: &World, project: &str, target: Value| planner_run(&w.view, &w.config, project, target);
        // An enrolled branch is frozen on the run, the default one when the card names none.
        assert_eq!(
            run(&w, "demo", json!("dev")).unwrap()["source_context"],
            context_of("dev")
        );
        assert_eq!(
            run(&w, "demo", Value::Null).unwrap()["source_context"],
            context_of(MAIN)
        );
        assert_eq!(
            run(&w, "demo", json!("x")),
            Err("Selected source branch is outside the enrolled branch allowlist".to_string())
        );
        assert_eq!(
            run(&w, "ghost", json!("main")),
            Err("Project is not enrolled".to_string())
        );
        // Without source synchronization the run keeps no source, and the target branch is only recorded.
        w.unset_policy("source_sync");
        let plain = run(&w, "demo", json!("main")).unwrap();
        assert!(plain.get("source_context").is_none());
        assert_eq!(plain["target_branch"], "main");
        // A broken enrollment is the planner job's refusal, ahead of any dependency check.
        w.set_policy("source_sync", json!({"branches": []}));
        assert_eq!(
            run(&w, "demo", json!("main")),
            Err("Source sync requires an explicit branch allowlist".to_string())
        );
    }

    #[test]
    fn a_dependent_card_whose_branch_the_project_does_not_enrol_is_refused_with_that_reason() {
        let mut w = World::with_policy(synced_verify_policy());
        let prior = verified_done(&mut w, "Prerequisite");
        let dep = dependent(&mut w, &prior, json!({}));
        w.patch(card_entity::KIND, &dep, json!({"target_branch": "elsewhere"}));
        assert_eq!(w.card(&dep)["status"], "idle");
        let message = "Selected source branch is outside the enrolled branch allowlist";
        assert_eq!(w.mv(&dep, "plan"), Err(Rejection::BadRequest(message.to_string())));
        assert_eq!(raw_in(&w.view, &dep).unwrap()["dependency_preflight_error"], message);
    }

    /// A dependent card whose preparation fails, the run made for it, and the planner that would be claimed.
    fn run_that_cannot_be_prepared(w: &mut World) -> (String, String, String) {
        let prior = id_of(
            &w.create(json!({"description": "Unfinished", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let dep = dependent(w, &prior, json!({}));
        w.view.apply_events(&[
            crate::board::completion::fixtures::patch(
                run_entity::KIND,
                "run-n",
                json!({"id": "run-n", "project": "demo", "status": "planning", "execution_mode": "lane",
                    "card_id": dep, "idea": "x", "cycle": 0}),
            ),
            crate::board::completion::fixtures::patch(
                step_entity::KIND,
                "job-n",
                json!({"id": "job-n", "run_id": "run-n", "project": "demo", "stage": "plan", "status": "queued"}),
            ),
        ]);
        (prior, dep, "run-n".to_string())
    }

    #[test]
    fn prepare_cannot_refuse_so_it_blocks_the_run_and_leaves_a_note_on_the_card() {
        let mut w = World::with_policy(verify_policy());
        let (_, dep, run_id) = run_that_cannot_be_prepared(&mut w);
        // The caller holds the card from before the run was linked to it.
        let unlinked = card_entity::Card::from_v1(&Value::Object(raw_in(&w.view, &dep).unwrap())).unwrap();
        w.patch(card_entity::KIND, &dep, json!({"run_id": run_id, "lane": "plan"}));
        let run = run_entity::Run::from_v1(&json!({"id": run_id, "project": "demo"})).unwrap();
        let step = step_entity::Step::from_v1(&json!({"id": "job-n", "stage": "plan"})).unwrap();
        let decision = w
            .run(|fake, ctx| {
                Ok(crate::engine::Decision::events(super::prepare_with(
                    fake, ctx, &unlinked, &run, &step,
                )))
            })
            .unwrap();
        assert!(!decision.events.is_empty());
        let reason = "Waiting for prerequisite card to finish";
        // The run is blocked, with the reason and a cause, and nothing claims its planner.
        assert_eq!(w.fake.called("finish:blocked:Some(WorkspacePolicy)"), 1);
        let run = w.run_doc(&run_id);
        assert_eq!(run["status"], "blocked");
        assert!(
            run["summary"]
                .as_str()
                .unwrap()
                .starts_with("Blocked before planning: Waiting for prerequisite")
        );
        assert_eq!(w.steps(&run_id)[0]["status"], "blocked");
        assert!(w.claim().is_none());
        // The card names the cause, and its link to the run is the one the view holds, not the stale copy's.
        let card = raw_in(&w.view, &dep).unwrap();
        assert!(card["dependency_preflight_error"].as_str().unwrap().starts_with(reason));
        assert_eq!(card["run_id"], run_id);
        assert_eq!(card["lane"], "plan");
    }

    #[test]
    fn try_prepare_refuses_as_v1_does_and_decides_nothing() {
        let mut w = World::with_policy(verify_policy());
        let (_, dep, run_id) = run_that_cannot_be_prepared(&mut w);
        let card = card_entity::Card::from_v1(&Value::Object(raw_in(&w.view, &dep).unwrap())).unwrap();
        let run = run_entity::Run::from_v1(&json!({"id": run_id, "project": "demo"})).unwrap();
        let step = step_entity::Step::from_v1(&json!({"id": "job-n", "stage": "plan"})).unwrap();
        let events = w.run(|fake, ctx| {
            let refused = super::try_prepare_with(fake, ctx, &card, &run, &step);
            assert!(
                matches!(&refused, Err(Rejection::BadRequest(m)) if m.starts_with("Waiting for prerequisite card to finish")),
                "{refused:?}"
            );
            Ok(crate::engine::Decision::events(Vec::new()))
        });
        assert!(events.is_ok());
        assert_eq!(w.fake.called("finish"), 0, "refusing does not block the run");
        assert_eq!(w.run_doc(&run_id)["status"], "planning");
        // A card that is gone cannot be prepared either (v1's `KeyError`).
        let gone = card_entity::Card::from_v1(&json!({"id": "card-gone", "project": "demo"})).unwrap();
        let result = w.run(|fake, ctx| {
            assert_eq!(
                super::try_prepare_with(fake, ctx, &gone, &run, &step),
                Err(Rejection::NotFound)
            );
            Ok(crate::engine::Decision::events(Vec::new()))
        });
        assert!(result.is_ok());
    }

    /// A card that was started and then cancelled: its run is cancelled and it never reaches Done.
    fn cancelled_prerequisite(w: &mut World, title: &str) -> String {
        let id = id_of(
            &w.create(json!({"description": title, "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let started = w.mv(&id, "plan").unwrap();
        let run = w.view.run(text(&started, "run_id").unwrap()).unwrap();
        w.run(|fake, ctx| fake.cancel(ctx, &run)).unwrap();
        assert_eq!(w.card(&id)["status"], "cancelled");
        id
    }

    fn go_on_without(w: &mut World, card: &str, body: Value) -> Result<Doc, Rejection> {
        let body = obj(body);
        let decision = w.run(|fake, ctx| start_without_waiting_with(fake, ctx, card, &body))?;
        crate::board::completion::fixtures::reply_card(&decision)
    }

    #[test]
    fn a_dependent_of_a_cancelled_prerequisite_says_so_and_starts_without_waiting() {
        let mut w = World::with_policy(verify_policy());
        let prior = cancelled_prerequisite(&mut w, "Prerequisite");
        let dep = dependent(&mut w, &prior, json!({}));
        let waiting = w.card(&dep);
        assert_eq!(waiting["status"], "waiting_dependencies");
        assert_eq!(
            waiting["dependency_blocked_reason"],
            "The task this waits for was cancelled: Prerequisite"
        );
        assert_eq!(waiting["available_transitions"], json!([]));
        // What the request may say.
        let bad = |m: &str| Err::<Doc, _>(Rejection::BadRequest(m.to_string()));
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": prior, "lane": "plan"})),
            bad("Starting without waiting takes only the prerequisite and an idempotency_key")
        );
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"idempotency_key": "k"})),
            bad("Name the prerequisite card to stop waiting for")
        );
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": "bad id"})),
            bad("Invalid card id")
        );
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": dep})),
            bad("That card is not a prerequisite of this task")
        );
        assert_eq!(
            go_on_without(&mut w, "card-ghost", json!({"prerequisite": prior})),
            Err(Rejection::NotFound)
        );
        // The owner starts it: its autopilot is off, so it moves to Plan now, from the target branch alone.
        let submitted = w.fake.called("submit");
        let started = go_on_without(
            &mut w,
            &dep,
            json!({"prerequisite": prior, "idempotency_key": "skip-1"}),
        )
        .unwrap();
        assert_eq!(w.fake.called("submit"), submitted + 1);
        assert_eq!(started["status"], "planning");
        let raw = raw_in(&w.view, &dep).unwrap();
        assert_eq!(raw["depends_on_cards"], json!([]));
        assert_eq!(raw[DROPPED][0]["card_id"], json!(prior));
        assert_eq!(
            (raw[DROPPED][0]["title"].clone(), raw[DROPPED][0]["because"].clone()),
            (json!("Prerequisite"), json!("cancelled"))
        );
        let run = w.run_doc(text(&started, "run_id").unwrap());
        assert!(
            run.get("prerequisite_seed").is_none(),
            "nothing is copied from the cancelled task"
        );
        assert_eq!(run["target_branch"], "main");
        // The same request again changes nothing.
        let again = go_on_without(
            &mut w,
            &dep,
            json!({"prerequisite": prior, "idempotency_key": "skip-1"}),
        );
        assert_eq!(again.unwrap()["run_id"], started["run_id"]);
        assert_eq!(w.fake.called("submit"), submitted + 1);
        assert_eq!(
            raw_in(&w.view, &dep).unwrap()[DROPPED].as_array().map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn a_dependent_of_a_trashed_prerequisite_starts_without_waiting() {
        let mut w = World::with_policy(verify_policy());
        let prior = id_of(
            &w.create(json!({"description": "In Trash", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let dep = dependent(&mut w, &prior, json!({"autopilot": true}));
        let key = obj(json!({"idempotency_key": "del-1"}));
        w.run(|fake, ctx| trash::delete_with(fake, ctx, &prior, &key)).unwrap();
        let waiting = w.card(&dep);
        assert_eq!(
            waiting["dependency_blocked_reason"],
            "Prerequisite card is in Trash: In Trash"
        );
        assert_eq!(
            raw_in(&w.view, &dep).unwrap()["autopilot"],
            false,
            "deleting the prerequisite stopped its dependents"
        );
        let started = go_on_without(&mut w, &dep, json!({"prerequisite": prior})).unwrap();
        assert_eq!(started["status"], "planning");
        let raw = raw_in(&w.view, &dep).unwrap();
        assert_eq!(raw["depends_on_cards"], json!([]));
        assert_eq!(raw[DROPPED][0]["because"], "trash");
    }

    #[test]
    fn a_dependent_whose_own_run_was_cancelled_starts_again_and_a_failed_one_keeps_its_run() {
        let mut w = World::with_policy(verify_policy());
        let prior = id_of(
            &w.create(json!({"description": "In Trash", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        // A dependent already under way: deleting its prerequisite cancels its run.
        let dep = dependent(&mut w, &prior, json!({}));
        w.patch(card_entity::KIND, &dep, json!({"depends_on_cards": []}));
        let old_run = text(&w.mv(&dep, "plan").unwrap(), "run_id").unwrap().to_string();
        w.patch(card_entity::KIND, &dep, json!({"depends_on_cards": [prior]}));
        let key = obj(json!({"idempotency_key": "del-2"}));
        w.run(|fake, ctx| trash::delete_with(fake, ctx, &prior, &key)).unwrap();
        assert_eq!(w.run_doc(&old_run)["status"], "cancelled");
        assert_eq!(w.run_doc(&old_run)["task_dependency_blocked"], true);
        let started = go_on_without(&mut w, &dep, json!({"prerequisite": prior})).unwrap();
        assert_eq!(started["status"], "planning");
        assert_ne!(
            started["run_id"],
            json!(old_run),
            "a cancelled run starts again from Plan"
        );
        assert_eq!(raw_in(&w.view, &dep).unwrap()["depends_on_cards"], json!([]));
        // A dependent whose own run failed keeps it, with its finished steps, for a retry.
        let gone = cancelled_prerequisite(&mut w, "Gone");
        let kept = dependent(&mut w, &gone, json!({}));
        w.patch(card_entity::KIND, &kept, json!({"depends_on_cards": []}));
        let failed = text(&w.mv(&kept, "plan").unwrap(), "run_id").unwrap().to_string();
        w.patch(card_entity::KIND, &kept, json!({"depends_on_cards": [gone]}));
        w.patch(run_entity::KIND, &failed, json!({"status": "failed"}));
        for step in w.steps(&failed) {
            w.patch(
                step_entity::KIND,
                text(&step, "id").unwrap(),
                json!({"status": "failed"}),
            );
        }
        let answered = go_on_without(&mut w, &kept, json!({"prerequisite": gone})).unwrap();
        assert_eq!(answered["run_id"], json!(failed));
        assert_eq!(w.run_doc(&failed)["status"], "failed");
        assert_eq!(raw_in(&w.view, &kept).unwrap()["depends_on_cards"], json!([]));
    }

    #[test]
    fn a_dependent_on_autopilot_is_left_to_the_board_tick() {
        let mut w = World::with_policy(verify_policy());
        let prior = cancelled_prerequisite(&mut w, "Prerequisite");
        let dep = dependent(&mut w, &prior, json!({"autopilot": true}));
        assert_eq!(w.card(&dep)["status"], "waiting_dependencies");
        w.tick();
        assert!(
            w.card(&dep)["run_id"].is_null(),
            "the tick does not start a waiting card"
        );
        let submitted = w.fake.called("submit");
        let shown = go_on_without(&mut w, &dep, json!({"prerequisite": prior})).unwrap();
        assert_eq!(w.fake.called("submit"), submitted, "nothing starts it but the tick");
        assert_eq!(
            (shown["status"].clone(), shown["queued_for_auto"].clone()),
            (json!("queued"), json!(true))
        );
        w.tick();
        let card = w.card(&dep);
        assert_eq!(card["status"], "planning");
        assert!(
            w.run_doc(text(&card, "run_id").unwrap())
                .get("prerequisite_seed")
                .is_none()
        );
    }

    #[test]
    fn a_dependent_that_waits_on_another_prerequisite_keeps_waiting_for_it() {
        let mut w = World::with_policy(verify_policy());
        let prior = cancelled_prerequisite(&mut w, "Cancelled");
        let other = id_of(
            &w.create(json!({"description": "Unfinished", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let dep = dependent(&mut w, &prior, json!({}));
        w.patch(card_entity::KIND, &dep, json!({"depends_on_cards": [prior, other]}));
        let submitted = w.fake.called("submit");
        let shown = go_on_without(&mut w, &dep, json!({"prerequisite": prior})).unwrap();
        assert_eq!(w.fake.called("submit"), submitted);
        assert_eq!(shown["status"], "waiting_dependencies");
        assert_eq!(
            shown["dependency_blocked_reason"],
            "Waiting for prerequisite card to finish: Unfinished"
        );
        assert_eq!(raw_in(&w.view, &dep).unwrap()["depends_on_cards"], json!([other]));
        // A prerequisite that can still finish stays.
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": other})),
            Err(Rejection::Conflict(
                "The earlier task can still finish, so this task keeps waiting for it: Unfinished".into()
            ))
        );
    }

    #[test]
    fn only_a_prerequisite_that_cannot_finish_is_dropped_and_never_under_running_work() {
        let mut w = World::with_policy(verify_policy());
        let prior = id_of(
            &w.create(json!({"description": "Planning", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        w.mv(&prior, "plan").unwrap();
        let dep = dependent(&mut w, &prior, json!({}));
        let still = Rejection::Conflict(
            "The earlier task can still finish, so this task keeps waiting for it: Planning".into(),
        );
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": prior})),
            Err(still.clone())
        );
        // Restored paused, it finishes once the owner restarts it.
        let lifecycle = trash::lifecycle_key(&prior);
        w.view.put_setting(&lifecycle, json!({"restore_paused": true}));
        assert_eq!(
            w.card(&dep)["dependency_blocked_reason"],
            "Prerequisite card was restored paused; explicitly restart it first: Planning"
        );
        assert_eq!(go_on_without(&mut w, &dep, json!({"prerequisite": prior})), Err(still));
        w.view.put_setting(&lifecycle, json!({}));
        // Cancelled, but the waiting card has work in flight: that finishes first.
        let run_id = text(&run_doc_of(&w, &prior), "id").unwrap().to_string();
        w.patch(run_entity::KIND, &run_id, json!({"status": "cancelled"}));
        w.view.apply_events(&[
            crate::board::completion::fixtures::patch(
                run_entity::KIND,
                "run-d",
                json!({"id": "run-d", "project": "demo", "status": "implementing", "card_id": dep, "cycle": 0}),
            ),
            crate::board::completion::fixtures::patch(
                step_entity::KIND,
                "job-d",
                json!({"id": "job-d", "run_id": "run-d", "project": "demo", "stage": "implement", "status": "running"}),
            ),
        ]);
        w.patch(card_entity::KIND, &dep, json!({"run_id": "run-d", "lane": "implement"}));
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": prior})),
            Err(Rejection::BadRequest(
                "Wait for active card work before changing what it waits for".into()
            ))
        );
        // A card in Trash, or one Done, is not changed here.
        w.patch(step_entity::KIND, "job-d", json!({"status": "succeeded"}));
        w.patch(card_entity::KIND, &dep, json!({"lane": "done"}));
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": prior})),
            Err(Rejection::BadRequest(
                "Completed cards are immutable; create a follow-up card".into()
            ))
        );
        w.view.put_setting(
            &trash::lifecycle_key(&dep),
            json!({"deleted_at": "2026-12-15T00:00:00Z"}),
        );
        assert_eq!(
            go_on_without(&mut w, &dep, json!({"prerequisite": prior})),
            Err(Rejection::BadRequest(
                "Restore and explicitly restart the task before editing it".into()
            ))
        );
    }

    #[test]
    fn a_cancelled_prerequisite_in_another_scope_still_needs_reconciliation() {
        let mut w = World::with_policy(verify_policy());
        let prior = cancelled_prerequisite(&mut w, "Elsewhere");
        let dep = dependent(&mut w, &prior, json!({}));
        w.patch(card_entity::KIND, &dep, json!({"origin": {"draft_id": "other"}}));
        assert_eq!(
            w.card(&dep)["dependency_blocked_reason"],
            "Prerequisite scope requires owner reconciliation"
        );
    }

    #[test]
    fn a_card_without_dependencies_needs_nothing_prepared() {
        let mut w = World::with_policy(verify_policy());
        let plain = id_of(
            &w.create(json!({"description": "Plain", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let plain = card_entity::Card::from_v1(&Value::Object(raw_in(&w.view, &plain).unwrap())).unwrap();
        let run = run_entity::Run::from_v1(&json!({"id": "run-n", "project": "demo"})).unwrap();
        let step = step_entity::Step::from_v1(&json!({"id": "job-n", "stage": "plan"})).unwrap();
        let none = w
            .run(|fake, ctx| {
                Ok(crate::engine::Decision::events(super::prepare_with(
                    fake, ctx, &plain, &run, &step,
                )))
            })
            .unwrap();
        assert!(none.events.is_empty());
    }
}
