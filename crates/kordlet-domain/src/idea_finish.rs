//! IDEAS-01: publishing an idea (`docs/v2/ideas.md`). The cards of an idea land in its branch without a pull request,
//! the finish card tests and reviews the whole branch and opens one pull request into the idea's target, and the
//! controller follows that pull request until it is merged or closed.
//!
//! The idea is the `idea` object of its brainstorm draft. This module reads it through its own accessors and writes
//! only `head`, `status`, `finish_card_id`, `pr` and `updated_at`; every write is a journaled change of the draft.

use kordlet_types::link::{IDEA_MERGE_METHOD, idea_branch_ok};
use kordlet_types::{IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::board::card::{Doc, Work, clip, doc_of, now_text, text, truthy_at};
use crate::board::completion::{self, Live, Seams};
use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::brainstorm::KIND as DRAFT;
use crate::entities::run::{BlockCause, Run, RunStatus};
use crate::view::{View, fields_set};

/// The draft field that holds the idea.
pub const IDEA_KEY: &str = "idea";
/// The card field that names the idea (the draft id) a card belongs to.
pub const IDEA_ID_KEY: &str = "idea_id";
/// `origin.source` of an idea's finish card.
pub const FINISH_SOURCE: &str = "idea_finish";
/// The card and run field naming the branch a run starts from when it is not its target.
pub const SOURCE_BRANCH_KEY: &str = "source_branch";
/// The merge step field with the pull request's `{title, body}`.
pub const PULL_REQUEST_KEY: &str = "pull_request";
/// The merge step field that asks for GitHub's auto-merge.
pub const AUTO_MERGE_KEY: &str = "pr_auto_merge";
/// The merge step field with the idea branch head the finish run's push may replace.
pub const LEASE_KEY: &str = "idea_lease";
/// The review step field that asks the reviewer for the pull request's title and description.
pub const REVIEW_OUTPUT_KEY: &str = "review_output";
/// Its value.
pub const REVIEW_OUTPUT_PULL_REQUEST: &str = "pull_request";
/// The `PollerSetting` key prefix of the controller's reading of an idea's pull request (`idea_pr:<draft id>`).
pub const OBSERVATION_PREFIX: &str = "idea_pr:";
/// How often the controller reads an open idea pull request, in seconds.
pub const WATCH_SECONDS: u64 = 120;
/// The longest pull request title.
pub const PR_TITLE_MAX: usize = 200;
/// The longest pull request description.
pub const PR_BODY_MAX: usize = 16_000;
/// What the finish review returns besides its verdict, used when the kit has no `[idea_finish]` fragment.
pub const REVIEW_FRAGMENT: &str = "This review finishes an idea: the whole branch {{branch}} goes into {{target}} as one pull request. Review the whole change from {{target}} to the tested head against the plan, the contracts and every card below. Besides approved and summary, return pr_title (one line, at most 200 characters) and pr_body (Markdown: what the idea does, a section per card, the test result, and what you could not confirm; when the repository squash-merges, follow its commit-message rules). Return ONLY JSON {\"approved\":boolean,\"summary\":string,\"pr_title\":string,\"pr_body\":string}.\n\nPlan:\n{{plan}}\n\nContracts:\n{{contracts}}\n\nCards:\n{{cards}}";

/// One idea: its draft, its project and the `idea` object.
#[derive(Debug, Clone, PartialEq)]
pub struct Idea {
    pub draft_id: String,
    pub project: String,
    pub doc: Doc,
}

impl Idea {
    fn s(&self, key: &str) -> &str {
        text(&self.doc, key).unwrap_or_default()
    }
    pub fn branch(&self) -> &str {
        self.s("branch")
    }
    pub fn target(&self) -> &str {
        self.s("target_branch")
    }
    pub fn status(&self) -> &str {
        self.s("status")
    }
    /// Not `closed` or `merged`: its branch is still a publication destination.
    pub fn live(&self) -> bool {
        !matches!(self.status(), "closed" | "merged")
    }
    pub fn auto_merge(&self) -> bool {
        self.doc.get("pr_auto_merge") == Some(&Value::Bool(true))
    }
    pub fn ci_autofix(&self) -> bool {
        self.doc.get("ci_autofix") != Some(&Value::Bool(false))
    }
    pub fn head(&self) -> Option<&str> {
        text(&self.doc, "head").filter(|h| is_sha(h))
    }
    fn ids(&self, key: &str) -> Vec<String> {
        self.doc
            .get(key)
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    }
    /// The cards of the idea that are not dropped.
    pub fn cards(&self) -> Vec<String> {
        let dropped = self.ids("dropped_card_ids");
        self.ids("card_ids")
            .into_iter()
            .filter(|id| !dropped.contains(id))
            .collect()
    }
    pub fn finish_card_id(&self) -> Option<&str> {
        text(&self.doc, "finish_card_id").filter(|id| !id.is_empty())
    }
    pub fn pr_number(&self) -> Option<u64> {
        self.doc
            .get("pr")
            .and_then(|p| p.get("number"))
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
    }
}

fn is_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha_at(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| is_sha(v))
        .map(str::to_string)
}

/// The idea of a draft, when its branch and target are well formed.
pub fn idea(view: &dyn View, draft_id: &str) -> Option<Idea> {
    let draft = view.entity(DRAFT, draft_id)?;
    let doc = draft.get(IDEA_KEY)?.as_object()?.clone();
    let project = draft.get("project")?.as_str()?.to_string();
    let idea = Idea {
        draft_id: draft_id.to_string(),
        project,
        doc,
    };
    let target_ok = crate::publication::authority::branch_name(&json!(idea.target())).is_ok();
    (idea_branch_ok(idea.branch()) && target_ok && idea.branch() != idea.target()).then_some(idea)
}

/// The live idea a card belongs to (`idea_id`), of the card's own project, whose branch is the card's target.
pub fn of_card(view: &dyn View, card: &Value) -> Option<Idea> {
    let idea = idea(view, card.get(IDEA_ID_KEY)?.as_str()?)?;
    let same = card.get("project").and_then(Value::as_str) == Some(idea.project.as_str())
        && card.get("target_branch").and_then(Value::as_str) == Some(idea.branch());
    (same && idea.live()).then_some(idea)
}

/// The live idea whose finish card this is.
pub fn finish_of_card(view: &dyn View, card: &Value) -> Option<Idea> {
    let origin = card.get("origin")?;
    if origin.get("source").and_then(Value::as_str) != Some(FINISH_SOURCE) {
        return None;
    }
    let idea = idea(view, origin.get("draft_id")?.as_str()?)?;
    let own = card
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| idea.finish_card_id() == Some(id));
    let same = card.get("project").and_then(Value::as_str) == Some(idea.project.as_str());
    (own && same && idea.live()).then_some(idea)
}

fn card_of(view: &dyn View, run: &Value) -> Option<Value> {
    view.card(run.get("card_id")?.as_str()?).map(|c| c.to_v1())
}

/// The live idea a run of one of its cards publishes into.
pub fn of_run(view: &dyn View, run: &Value) -> Option<Idea> {
    of_card(view, &card_of(view, run)?)
}

/// The live idea a finish run (or a CI repair of one) belongs to.
pub fn finish_of_run(view: &dyn View, run: &Value) -> Option<Idea> {
    let root = run
        .get("ci_recovery_root_run_id")
        .and_then(Value::as_str)
        .and_then(|id| view.run(id))
        .map(|r| r.to_v1());
    [Some(run.clone()), root]
        .into_iter()
        .flatten()
        .find_map(|r| finish_of_card(view, &card_of(view, &r)?))
}

/// A finish run brings the idea branch up to date and may change nothing.
pub fn is_finish_run(view: &dyn View, run: &Value) -> bool {
    finish_of_run(view, run).is_some()
}

/// GitHub confirmed a card's tested head in the idea branch: pushed as is (`direct_push`, also creating the branch)
/// or merged onto the moved branch (`idea_merge`, with the merge commit and both parents).
pub fn idea_branch_proof_ok(idea: &Idea, proof: &Value, head: &str) -> bool {
    let at = |key: &str| proof.get(key).and_then(Value::as_str);
    let basics = proof.get("verified_via").and_then(Value::as_str) == Some("github_api")
        && proof.get("merged") == Some(&Value::Bool(true))
        && at("target_branch") == Some(idea.branch())
        && at("head") == Some(head)
        && is_sha(head)
        && proof.get("pr_number").is_none_or(Value::is_null)
        && idea.live();
    match at("method") {
        Some("direct_push") => basics && at("merge_commit") == Some(head),
        Some(IDEA_MERGE_METHOD) => {
            let merge = sha_at(proof, "merge_commit");
            basics
                && merge.as_deref().is_some_and(|m| m != head)
                && sha_at(proof, "base_head").is_some_and(|b| b != head)
                && sha_at(proof, "tree").is_some()
                && sha_at(proof, "merged_tree").is_some()
        }
        _ => false,
    }
}

/// GitHub confirmed the finish run's open, unmerged pull request from the idea branch at the tested head into the
/// idea's target.
pub fn idea_pull_request_proof_ok(project: &Value, idea: &Value, proof: &Value, target: &str, head: &str) -> bool {
    let at = |key: &str| proof.get(key).and_then(Value::as_str);
    let number = proof.get("pr_number").and_then(Value::as_u64).filter(|n| *n > 0);
    let repo = project.get("github_repo").and_then(Value::as_str).unwrap_or_default();
    let url_ok = number.is_some_and(|n| at("pr_url") == Some(format!("https://github.com/{repo}/pull/{n}").as_str()));
    let branch = idea.get("branch").and_then(Value::as_str);
    at("verified_via") == Some("github_api")
        && at("method") == Some(crate::publication::state::IDEA_PULL_REQUEST)
        && proof.get("pull_request_opened") == Some(&Value::Bool(true))
        && proof.get("merged") == Some(&Value::Bool(false))
        && proof.get("auto_merge").is_some_and(Value::is_boolean)
        && matches!(at("checks"), Some("passed" | "pending"))
        && at("target_branch") == Some(target)
        && at("head") == Some(head)
        && is_sha(head)
        && branch.is_some()
        && at("source_branch") == branch
        && url_ok
}

/// The pull request's title and description from the finish review's verdict, else plain ones from the card.
pub fn pull_request_text(verdict: &Map<String, Value>, card: &Doc, idea: &Idea) -> Value {
    let given = |key: &str| {
        verdict
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
    };
    let title = given("pr_title")
        .and_then(|t| t.lines().next())
        .map(|t| clip(t, PR_TITLE_MAX))
        .unwrap_or_else(|| clip(text(card, "title").unwrap_or("Finish the idea"), PR_TITLE_MAX));
    let body = given("pr_body").map(|b| clip(b, PR_BODY_MAX)).unwrap_or_else(|| {
        format!(
            "The cards of this idea were tested and reviewed one by one, merged into {}, and the whole branch was tested and reviewed again before this pull request.",
            idea.branch()
        )
    });
    json!({"title": title, "body": body})
}

fn fill(template: &str, vars: &[(&str, &str)]) -> String {
    vars.iter().fold(template.to_string(), |out, (name, value)| {
        out.replace(&format!("{{{{{name}}}}}"), value)
    })
}

/// What the finish review is told besides the lane review: the plan, the contracts and every card of the idea.
pub fn review_context(view: &dyn View, idea: &Idea, fragment: Option<&str>) -> String {
    let draft = view.entity(DRAFT, &idea.draft_id).unwrap_or(Value::Null);
    let plan = draft.get("plan").cloned().unwrap_or(Value::Null);
    let summary = plan.get("summary").and_then(Value::as_str).unwrap_or_default();
    let contracts = match plan.get("contracts") {
        Some(Value::String(t)) => t.clone(),
        Some(v) if !v.is_null() => v.to_string(),
        _ => "None.".to_string(),
    };
    let mut cards = String::new();
    for id in idea.cards() {
        let Some(card) = view.card(&id).map(|c| c.to_v1()) else {
            continue;
        };
        let run = card
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|r| view.run(r))
            .map(|r| r.to_v1());
        let said = run
            .as_ref()
            .and_then(|r| r.get("summary"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        cards.push_str(&format!(
            "- {}\n  Summary: {}\n  {}\n",
            card.get("title").and_then(Value::as_str).unwrap_or_default(),
            clip(said, 1200),
            clip(
                card.get("description").and_then(Value::as_str).unwrap_or_default(),
                3000
            )
            .replace('\n', "\n  ")
        ));
    }
    let template = fragment.filter(|f| !f.trim().is_empty()).unwrap_or(REVIEW_FRAGMENT);
    fill(
        template,
        &[
            ("branch", idea.branch()),
            ("target", idea.target()),
            ("plan", &clip(summary, 4000)),
            ("contracts", &clip(&contracts, 8000)),
            ("cards", &clip(&cards, 24_000)),
        ],
    )
}

/// The kit's `[idea_finish] review` fragment, when it has one.
pub fn kit_fragment(ctx: &Ctx<'_>) -> Option<String> {
    let fragments = ctx.prompts.data("prompts/code-change/fragments.toml")?;
    let table: toml::Table = toml::from_str(fragments).ok()?;
    table.get("idea_finish")?.get("review")?.as_str().map(str::to_string)
}

// --- writes ---------------------------------------------------------------------------------------------------------

/// Writes the idea's changes (and `updated_at`) as one journaled change of its draft.
pub(crate) fn put(idea: &Idea, changes: Doc, now: TsUs) -> NewEvent {
    let mut doc = idea.doc.clone();
    doc.extend(changes);
    let stamp = now_text(now);
    doc.insert("updated_at".to_string(), json!(stamp));
    let mut set = Map::new();
    set.insert(IDEA_KEY.to_string(), Value::Object(doc));
    set.insert("updated_at".to_string(), json!(stamp));
    fields_set(DRAFT, &idea.draft_id, set, Vec::new())
}

/// A card's tested head landed in the idea branch: the idea's head moves to it (the merge commit of an `idea_merge`),
/// and when every card of the idea that is not dropped is done, the finish card is made.
pub(crate) fn landed(seams: &dyn Seams, work: &mut Work<'_, '_>, idea: &Idea, proof: &Value) -> Result<(), Rejection> {
    let head = match proof.get("method").and_then(Value::as_str) {
        Some(IDEA_MERGE_METHOD) => sha_at(proof, "merge_commit"),
        _ => sha_at(proof, "head"),
    };
    let mut changes = Map::new();
    changes.insert("head".to_string(), json!(head));
    let event = put(idea, changes, work.now());
    work.push(Some(event));
    maybe_finish(seams, work, &idea.draft_id)
}

/// Makes the idea's finish card once, when every card of the idea that is not dropped is done (lane Done after a
/// merge) and the branch has a head. Callable after any change that may complete an idea (a dropped card).
pub(crate) fn maybe_finish(seams: &dyn Seams, work: &mut Work<'_, '_>, draft_id: &str) -> Result<(), Rejection> {
    let view = work.view();
    let Some(idea) = idea(&view, draft_id) else {
        return Ok(());
    };
    if idea.status() != "active" || idea.finish_card_id().is_some() {
        return Ok(());
    }
    let Some(head) = idea.head().map(str::to_string) else {
        return Ok(());
    };
    let cards = idea.cards();
    let done = |id: &String| {
        view.card(id).map(|c| c.to_v1()).is_some_and(|c| {
            c.get("lane").and_then(Value::as_str) == Some("done")
                && c.get("completion")
                    .and_then(|x| x.get("action"))
                    .and_then(Value::as_str)
                    == Some("merge")
        })
    };
    if cards.is_empty() || !cards.iter().all(done) {
        return Ok(());
    }
    let first = cards
        .first()
        .and_then(|id| view.card(id))
        .map(|c| c.to_v1())
        .unwrap_or(Value::Null);
    drop(view);
    let card_id = new_id("card", work.ctx.now, work.ctx.entropy);
    let now = now_text(work.now());
    let draft = work.view().entity(DRAFT, draft_id).unwrap_or(Value::Null);
    let name = draft
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(idea.branch());
    let title = clip(&format!("Finish: {name}"), 120);
    let (branch, target) = (idea.branch().to_string(), idea.target().to_string());
    let task = format!(
        "Bring the idea branch {branch} up to date with {target} and change nothing else. When {target} has commits the branch lacks, merge {target} into it and resolve every conflict, keeping the intent of both sides. When the branch already contains {target}, change nothing. Do not add features, refactor, or edit tests beyond what a conflict needs."
    );
    let description = format!(
        "Finish the idea on {branch}: bring it up to date with {target}, test the whole branch, review it and open one pull request into {target}."
    );
    let assignee = crate::board::card::assignee(&work.view(), work.ctx.config, &idea.project, first.get("assignee"))
        .or_else(|_| crate::board::card::assignee(&work.view(), work.ctx.config, &idea.project, None))?;
    let harness = assignee.get("harness").cloned().unwrap_or(json!("codex"));
    // The owner's commit of the plan authorizes the idea's one pull request; whether it merges into the target is
    // the idea's `pr_auto_merge`, which only the owner turns on.
    let permissions = json!({"merge": true, "deploy": false});
    let card = json!({"id": card_id, "project": idea.project, "title": title, "description": description,
        "lane": "backlog", "assignee": assignee, "assignment_explicit": false, "target_branch": target,
        "completion_action": "merge", "autopilot": true, "ci_autofix": idea.ci_autofix(), "run_id": null,
        "revision": 0, "created_at": now, "updated_at": now, "created_by": "kordlet", "terminal_permissions": permissions,
        "origin": {"source": FINISH_SOURCE, "draft_id": draft_id}, "base_commit": head,
        "external_plan": {"summary": format!("Bring {branch} up to date with {target}"),
            "tasks": [{"id": "update", "title": format!("Bring {branch} up to date with {target}"), "prompt": task,
                "harness": harness, "depends_on": []}]}});
    let mut card = doc_of(card);
    card.insert(SOURCE_BRANCH_KEY.to_string(), json!(branch));
    card.insert(
        crate::publication::state::PUBLICATION_BRANCH_KEY.to_string(),
        json!(branch),
    );
    card.insert(
        crate::publication::state::PUBLISH_MODE_KEY.to_string(),
        json!(crate::publication::state::IDEA_PULL_REQUEST),
    );
    card.insert(AUTO_MERGE_KEY.to_string(), json!(idea.auto_merge()));
    card.insert(IDEA_ID_KEY.to_string(), json!(draft_id));
    work.put_card(card);
    work.push(Some(crate::board::card::event(
        "card.created",
        json!({"card_id": card_id, "project": idea.project}),
        None,
    )));
    let mut changes = Map::new();
    changes.insert("status".to_string(), json!("finishing"));
    changes.insert("finish_card_id".to_string(), json!(card_id));
    let event = put(&idea, changes, work.now());
    work.push(Some(event));
    let moved =
        work.seam(|c| crate::board::lanes::move_card_with(seams, c, &card_id, &doc_of(json!({"lane": "plan"}))));
    if let Ok(decision) = moved {
        work.absorb(decision);
    }
    Ok(())
}

/// The board tick's pass: every active idea of an enrolled project whose cards are all done gets its finish card,
/// also when the last of them was dropped rather than landed.
pub(crate) fn finish_ready(seams: &dyn Seams, work: &mut Work<'_, '_>) {
    let view = work.view();
    let mut ready = Vec::new();
    for project in crate::config::effective_projects(&view, work.ctx.config).keys() {
        for doc in view.query("brainstorm_project", &[IndexArg::from(project.as_str())]) {
            let waiting = doc.doc.get(IDEA_KEY).is_some_and(|i| {
                i.get("status").and_then(Value::as_str) == Some("active")
                    && i.get("finish_card_id").is_none_or(Value::is_null)
                    && i.get("head").and_then(Value::as_str).is_some()
            });
            if let (true, Some(id)) = (waiting, doc.doc.get("id").and_then(Value::as_str)) {
                ready.push(id.to_string());
            }
        }
    }
    drop(view);
    for draft_id in ready {
        let _ = maybe_finish(seams, work, &draft_id);
    }
}

fn pr_record(proof: &Value, state: &str, checks: &str) -> Value {
    json!({"number": proof.get("pr_number"), "url": proof.get("pr_url"), "state": state, "checks": checks})
}

/// The finish run's merge step ended with a receipt: merged (the idea is merged and the card done), or an open pull
/// request (the idea's pull request is recorded; with auto-merge off and its checks passed the card is done,
/// otherwise the controller's reading of the pull request finishes it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn pull_request_result(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    idea: &Idea,
    run_id: &str,
    card_id: &str,
    job: &Doc,
    project: &Doc,
    proof: Value,
) -> Result<(), Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let head = text(&run, "verified_commit").unwrap_or_default().to_string();
    let target = idea.target().to_string();
    let merged = proof.get("merged") == Some(&Value::Bool(true))
        && proof.get("target_branch").and_then(Value::as_str) == Some(target.as_str())
        && proof.get("head").and_then(Value::as_str) == Some(head.as_str())
        && crate::publication::authority::merge_proof_verified(&Value::Object(project.clone()), &proof);
    let opened = !merged
        && idea_pull_request_proof_ok(
            &Value::Object(project.clone()),
            &Value::Object(idea.doc.clone()),
            &proof,
            &target,
            &head,
        );
    if !merged && !opened {
        let typed = Run::from_v1(&Value::Object(run)).map_err(|_| Rejection::NotFound)?;
        let events = work.seam(|c| {
            seams.finish_run(
                c,
                &typed,
                RunStatus::Blocked,
                "The idea's pull request lacks exact branch, head and pull request evidence; inspect before retrying",
                Some(BlockCause::MergeProofMissing),
            )
        });
        work.extend(events);
        return Ok(());
    }
    let mut stored = work.raw(card_id)?;
    stored.insert(if merged { "merge" } else { "pull_request" }.to_string(), proof.clone());
    work.put_card(stored);
    let mut fresh = work.run(run_id).ok_or(Rejection::NotFound)?;
    let job_id = text(job, "id").unwrap_or_default().to_string();
    fresh.insert("merge_job_id".to_string(), json!(job_id));
    work.put_run(&fresh);
    let checks = if merged {
        "passed"
    } else {
        proof.get("checks").and_then(Value::as_str).unwrap_or("pending")
    };
    let state = if merged { "merged" } else { "open" };
    let mut changes = Map::new();
    changes.insert("pr".to_string(), pr_record(&proof, state, checks));
    changes.insert("status".to_string(), json!(if merged { "merged" } else { "pr_open" }));
    changes.insert("head".to_string(), json!(head));
    work.push(Some(put(idea, changes, work.now())));
    let done = merged || (!idea.auto_merge() && checks == "passed");
    if done {
        return finish_card_done(seams, work, run_id, &proof, merged);
    }
    let number = proof.get("pr_number").cloned().unwrap_or(Value::Null);
    let summary = format!(
        "Pull request #{} is open from {} into {target}; waiting for its checks{}",
        crate::publication::state::py_str(&number),
        idea.branch(),
        if idea.auto_merge() {
            " and GitHub's auto-merge"
        } else {
            ""
        }
    );
    crate::board::lanes::state(work, run_id, Map::new(), "merging", &summary, Some("review"))
}

fn finish_card_done(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    run_id: &str,
    proof: &Value,
    merged: bool,
) -> Result<(), Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let target = run.get("target_branch").cloned().unwrap_or(Value::Null);
    let mut evidence = Map::new();
    evidence.insert("action".to_string(), json!("merge"));
    evidence.insert(
        "head".to_string(),
        run.get("verified_commit").cloned().unwrap_or(Value::Null),
    );
    evidence.insert("target_branch".to_string(), target.clone());
    evidence.insert(
        "source_branch".to_string(),
        run.get(crate::publication::state::PUBLICATION_BRANCH_KEY)
            .cloned()
            .unwrap_or(Value::Null),
    );
    evidence.insert(
        "pr_number".to_string(),
        proof.get("pr_number").cloned().unwrap_or(Value::Null),
    );
    evidence.insert(
        "pr_url".to_string(),
        proof.get("pr_url").cloned().unwrap_or(Value::Null),
    );
    evidence.insert("merged".to_string(), json!(merged));
    evidence.insert(
        "merge_job_id".to_string(),
        run.get("merge_job_id").cloned().unwrap_or(Value::Null),
    );
    evidence.insert("completed_at".to_string(), json!(now_text(work.now())));
    let summary = if merged {
        format!(
            "The idea's pull request merged into {}",
            target.as_str().unwrap_or_default()
        )
    } else {
        format!(
            "The idea's pull request into {} is open and its checks passed; it waits for the owner",
            target.as_str().unwrap_or_default()
        )
    };
    let saved = work.d.clone();
    let result = completion::complete(seams, work, run_id, &summary, evidence);
    if result.is_err() {
        work.d = saved;
    }
    result
}

// --- the controller's reading of an idea's pull request ------------------------------------------------------------

/// An open idea pull request the controller reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub draft_id: String,
    pub project: String,
    pub number: u64,
}

/// The ideas whose pull request is open, in every enrolled project.
pub fn watched(view: &dyn View, config: &Config) -> Vec<Watch> {
    let mut out = Vec::new();
    for project in crate::config::effective_projects(view, config).keys() {
        for doc in view.query("brainstorm_project", &[IndexArg::from(project.as_str())]) {
            let Some(id) = doc.doc.get("id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(found) = idea(view, id).filter(|i| i.status() == "pr_open")
                && let Some(number) = found.pr_number()
            {
                out.push(Watch {
                    draft_id: found.draft_id,
                    project: found.project,
                    number,
                });
            }
        }
    }
    out
}

/// The overall state of a pull request's checks from its check runs and combined status: `failed`, `pending` or
/// `passed`.
pub fn checks_state(check_runs: &Value, status: &Value) -> &'static str {
    let runs = check_runs
        .get("check_runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let failed = runs.iter().any(|r| {
        r.get("status").and_then(Value::as_str) == Some("completed")
            && matches!(
                r.get("conclusion").and_then(Value::as_str),
                Some("failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure" | "stale")
            )
    }) || matches!(status.get("state").and_then(Value::as_str), Some("failure" | "error"));
    let pending = runs
        .iter()
        .any(|r| r.get("status").and_then(Value::as_str) != Some("completed"))
        || (status.get("state").and_then(Value::as_str) == Some("pending")
            && status.get("total_count").and_then(Value::as_u64).unwrap_or(0) > 0);
    if failed {
        "failed"
    } else if pending {
        "pending"
    } else {
        "passed"
    }
}

/// The controller read an idea's pull request (`{"number", "state", "merged", "checks", "head"}`): a merge finishes
/// the idea (and its finish card, when its run still waits); a pull request closed without merging closes the idea;
/// an open one records its checks, and with auto-merge off and its checks passed the finish card is done.
pub fn observe(ctx: &mut Ctx<'_>, draft_id: &str, data: &Value) -> Result<Decision, Rejection> {
    observe_with(&Live, ctx, draft_id, data)
}

pub(crate) fn observe_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    draft_id: &str,
    data: &Value,
) -> Result<Decision, Rejection> {
    let found = idea(ctx.view, draft_id).ok_or(Rejection::NotFound)?;
    if !matches!(found.status(), "pr_open" | "finishing")
        || data.get("number").and_then(Value::as_u64) != found.pr_number()
    {
        return Ok(Decision::empty());
    }
    let merged = data.get("merged") == Some(&Value::Bool(true));
    let state = if merged {
        "merged"
    } else {
        match data.get("state").and_then(Value::as_str) {
            Some("closed") => "closed",
            _ => "open",
        }
    };
    let checks = data
        .get("checks")
        .and_then(Value::as_str)
        .filter(|c| matches!(*c, "passed" | "pending" | "failed"))
        .unwrap_or("pending");
    let mut pr = found.doc.get("pr").cloned().unwrap_or_else(|| json!({}));
    let before = pr.clone();
    pr["state"] = json!(state);
    pr["checks"] = json!(checks);
    let status = match state {
        "merged" => "merged",
        "closed" => "closed",
        _ => found.status(),
    };
    if pr == before && status == found.status() {
        return Ok(Decision::empty());
    }
    let mut work = Work::new(ctx);
    let mut changes = Map::new();
    changes.insert("pr".to_string(), pr.clone());
    changes.insert("status".to_string(), json!(status));
    work.push(Some(put(&found, changes, work.now())));
    let finish = found
        .finish_card_id()
        .and_then(|id| work.view().card(id))
        .map(|c| c.to_v1());
    let run = finish
        .as_ref()
        .and_then(|c| c.get("run_id"))
        .and_then(Value::as_str)
        .and_then(|id| work.run(id))
        .filter(|r| text(r, "status") == Some("merging") && truthy_at(r, "merge_job_id"));
    if let Some(run) = run {
        let run_id = text(&run, "id").unwrap_or_default().to_string();
        let ready = state == "merged" || (state == "open" && checks == "passed" && !found.auto_merge());
        if ready {
            finish_card_done(seams, &mut work, &run_id, &pr_proof(&pr), state == "merged")?;
        } else if state == "closed" {
            let typed = Run::from_v1(&Value::Object(run)).map_err(|_| Rejection::NotFound)?;
            let events = work.seam(|c| {
                seams.finish_run(
                    c,
                    &typed,
                    RunStatus::Blocked,
                    "The idea's pull request was closed without merging",
                    None,
                )
            });
            work.extend(events);
        }
    }
    Ok(work.finish())
}

fn pr_proof(pr: &Value) -> Value {
    json!({"pr_number": pr.get("number"), "pr_url": pr.get("url")})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::completion::fixtures::{BASE as TESTED, World};
    use crate::entities::card::KIND as CARD;

    const BRANCH: &str = "kordlet/add-login";

    fn idea_world() -> World {
        let mut w = World::new();
        w.set_policy("merge_branches", json!(["main", BRANCH]));
        w.set_policy("auto_merge", json!(true));
        w.patch(
            DRAFT,
            "draft-1",
            json!({"id": "draft-1", "project": "demo", "title": "Add login", "status": "committed",
            "plan": {"summary": "Login in two parts", "contracts": "POST /login takes {user, password}"},
            "idea": {"branch": BRANCH, "target_branch": "main", "prefix": "kordlet/", "pr_auto_merge": false,
                "ci_autofix": true, "status": "active", "head": null, "card_ids": [], "dropped_card_ids": [],
                "finish_card_id": null, "pr": null}}),
        );
        w.observe_branches(&["main", BRANCH]);
        w
    }

    /// A card of the idea, tested and reviewed, its merge step claimed.
    fn reviewed_card(w: &mut World, title: &str) -> (String, Doc) {
        let card = w
            .create(
                json!({"title": title, "description": title, "autopilot": false, "lane": "plan",
                "target_branch": BRANCH}),
            )
            .expect("card");
        let id = text(&card, "id").unwrap().to_string();
        w.patch(CARD, &id, json!({"idea_id": "draft-1"}));
        let mut ids = w.doc(&DRAFT, "draft-1")["idea"]["card_ids"]
            .as_array()
            .cloned()
            .unwrap();
        ids.push(json!(id));
        let mut idea = w.doc(&DRAFT, "draft-1")["idea"].clone();
        idea["card_ids"] = json!(ids);
        w.patch(DRAFT, "draft-1", json!({"idea": idea}));
        w.plan("claude");
        w.mv(&id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(&id, "test").unwrap();
        let job = w.claim().unwrap();
        w.finish(
            &job,
            true,
            "Finished",
            json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
        );
        w.mv(&id, "review").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "{\"approved\":true,\"summary\":\"Reviewed\"}", json!({}));
        w.mv(&id, "done").unwrap();
        let merge = w.claim().expect("merge step");
        (id, merge)
    }

    fn idea_doc(w: &World) -> Value {
        w.doc(&DRAFT, "draft-1")["idea"].clone()
    }

    #[test]
    fn cards_land_in_the_idea_branch_and_the_last_one_makes_the_finish_card_once() {
        let mut w = idea_world();
        let (first, merge) = reviewed_card(&mut w, "Login form");
        assert_eq!(merge["stage"], "merge");
        assert_eq!(merge["publish_mode"], "idea_branch");
        assert_eq!(merge["target_branch"], BRANCH);
        assert!(merge.get("publication_branch").is_none());
        let run = w.run_doc(text(&w.card(&first), "run_id").unwrap());
        assert_eq!(run["publish_mode"], "idea_branch");
        let (second, merge_b) = reviewed_card(&mut w, "Login API");
        w.finish(
            &merge,
            true,
            "Finished",
            json!({"merge": {"merged": true, "method": "direct_push", "created": true,
            "target_branch": BRANCH, "head": TESTED, "merge_commit": TESTED, "verified_via": "github_api"}}),
        );
        assert_eq!(w.card(&first)["lane"], "done");
        let idea = idea_doc(&w);
        assert_eq!(
            (idea["head"].as_str(), idea["finish_card_id"].is_null()),
            (Some(TESTED), true)
        );
        let merged = "c".repeat(40);
        w.finish(
            &merge_b,
            true,
            "Finished",
            json!({"merge": {"merged": true, "method": "idea_merge",
            "target_branch": BRANCH, "head": TESTED, "base_head": "d".repeat(40), "merge_commit": merged,
            "tree": "e".repeat(40), "merged_tree": "f".repeat(40), "verified_via": "github_api"}}),
        );
        assert_eq!(w.card(&second)["lane"], "done");
        let idea = idea_doc(&w);
        assert_eq!(idea["head"], json!(merged));
        assert_eq!(idea["status"], "finishing");
        let finish_id = idea["finish_card_id"].as_str().expect("finish card").to_string();
        let finish = w.card(&finish_id);
        assert_eq!(
            finish["origin"],
            json!({"source": "idea_finish", "draft_id": "draft-1"})
        );
        assert_eq!(
            (
                &finish["target_branch"],
                &finish["source_branch"],
                &finish["publication_branch"]
            ),
            (&json!("main"), &json!(BRANCH), &json!(BRANCH))
        );
        assert_eq!(
            (&finish["publish_mode"], &finish["base_commit"]),
            (&json!("idea_pull_request"), &json!(merged))
        );
        assert_eq!(finish["external_plan"]["tasks"].as_array().map(Vec::len), Some(1));
        let run = w.run_doc(text(&finish, "run_id").expect("the finish card started"));
        assert_eq!(run["source_branch"], BRANCH);
        // Another landing makes no second finish card.
        let decision = w.run(|fake, ctx| {
            let mut work = Work::new(ctx);
            maybe_finish(fake, &mut work, "draft-1")?;
            Ok(work.finish())
        });
        assert!(decision.unwrap().events.is_empty());
    }

    // An idea whose last card was dropped rather than landed gets its finish card from the board tick.
    #[test]
    fn the_board_tick_finishes_an_idea_whose_last_card_was_dropped() {
        let mut w = idea_world();
        let (_, merge) = reviewed_card(&mut w, "Login form");
        let (second, _) = reviewed_card(&mut w, "Login API");
        w.finish(
            &merge,
            true,
            "Finished",
            json!({"merge": {"merged": true, "method": "direct_push", "created": true,
            "target_branch": BRANCH, "head": TESTED, "merge_commit": TESTED, "verified_via": "github_api"}}),
        );
        assert!(idea_doc(&w)["finish_card_id"].is_null());
        let mut idea = idea_doc(&w);
        idea["dropped_card_ids"] = json!([second]);
        w.patch(DRAFT, "draft-1", json!({"idea": idea}));
        w.tick();
        let idea = idea_doc(&w);
        assert_eq!(idea["status"], "finishing");
        let finish = w.card(idea["finish_card_id"].as_str().expect("a finish card"));
        assert_eq!(
            (&finish["idea_id"], &finish["terminal_permissions"]),
            (&json!("draft-1"), &json!({"merge": true, "deploy": false}))
        );
    }

    #[test]
    fn the_finish_review_writes_the_pull_request_and_the_controller_follows_it_to_the_merge() {
        let mut w = idea_world();
        let (_, merge) = reviewed_card(&mut w, "Login form");
        w.finish(
            &merge,
            true,
            "Finished",
            json!({"merge": {"merged": true, "method": "direct_push", "created": true,
            "target_branch": BRANCH, "head": TESTED, "merge_commit": TESTED, "verified_via": "github_api"}}),
        );
        let finish_id = idea_doc(&w)["finish_card_id"].as_str().unwrap().to_string();
        let run_id = text(&w.card(&finish_id), "run_id").unwrap().to_string();
        // The planner was the external plan; implement, test and review run on autopilot.
        let job = w.claim().unwrap();
        assert_eq!(job["stage"], "implement");
        w.finish(&job, true, "Nothing to update", json!({}));
        let job = w.claim().unwrap();
        w.finish(
            &job,
            true,
            "Finished",
            json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
        );
        let review = w.claim().unwrap();
        assert_eq!(review["review_output"], "pull_request");
        let prompt = review["prompt"].as_str().unwrap();
        assert!(prompt.contains("POST /login takes") && prompt.contains("Login form") && prompt.contains("pr_body"));
        w.finish(
            &review,
            true,
            &json!({"approved": true, "summary": "Good", "pr_title": "Add login",
            "pr_body": "## Login form\nDone."})
            .to_string(),
            json!({}),
        );
        // Autopilot moves the verified card to Done on the board's next look.
        w.advance(60);
        w.tick();
        let merge = w.claim().expect("the finish merge step");
        assert_eq!(
            (&merge["publish_mode"], &merge["target_branch"]),
            (&json!("idea_pull_request"), &json!("main"))
        );
        assert_eq!(merge["publication_branch"], BRANCH);
        assert_eq!(
            merge["pull_request"],
            json!({"title": "Add login", "body": "## Login form\nDone."})
        );
        assert_eq!(
            (&merge["pr_auto_merge"], &merge["ci_autofix"]),
            (&json!(false), &json!(true))
        );
        assert_eq!(merge["idea_lease"], json!(TESTED));
        let receipt = json!({"method": "idea_pull_request", "pull_request_opened": true, "merged": false,
            "auto_merge": false, "checks": "pending", "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7",
            "head": TESTED, "target_branch": "main", "source_branch": BRANCH, "verified_via": "github_api"});
        w.finish(&merge, true, "Finished", json!({"merge": receipt}));
        let idea = idea_doc(&w);
        assert_eq!(idea["status"], "pr_open");
        assert_eq!(
            idea["pr"],
            json!({"number": 7, "url": "https://github.com/owner/repo/pull/7", "state": "open",
            "checks": "pending"})
        );
        assert_eq!(w.run_doc(&run_id)["status"], "merging");
        assert_eq!(
            watched(&w.view, &w.config),
            [Watch {
                draft_id: "draft-1".into(),
                project: "demo".into(),
                number: 7
            }]
        );
        // Another pull request number is not this idea's.
        let other = w
            .run(|_, ctx| observe(ctx, "draft-1", &json!({"number": 8, "state": "closed"})))
            .unwrap();
        assert!(other.events.is_empty());
        // With auto-merge off, passed checks finish the card; the merge then finishes the idea.
        w.run(|fake, ctx| {
            observe_with(
                fake,
                ctx,
                "draft-1",
                &json!({"number": 7, "state": "open", "checks": "passed"}),
            )
        })
        .unwrap();
        assert_eq!(w.card(&finish_id)["lane"], "done");
        assert_eq!(w.run_doc(&run_id)["completion"]["merged"], false);
        assert_eq!(idea_doc(&w)["status"], "pr_open");
        w.run(|fake, ctx| {
            observe_with(
                fake,
                ctx,
                "draft-1",
                &json!({"number": 7, "merged": true, "state": "closed",
            "checks": "passed"}),
            )
        })
        .unwrap();
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["pr"]["state"]),
            (&json!("merged"), &json!("merged"))
        );
        assert!(watched(&w.view, &w.config).is_empty());
    }

    #[test]
    fn a_closed_idea_pull_request_closes_the_idea_and_stops_its_waiting_run() {
        let mut w = idea_world();
        w.set_policy("github_repo", json!("owner/repo"));
        let mut idea = idea_doc(&w);
        idea["status"] = json!("pr_open");
        idea["pr"] =
            json!({"number": 3, "url": "https://github.com/owner/repo/pull/3", "state": "open", "checks": "pending"});
        w.patch(DRAFT, "draft-1", json!({"idea": idea}));
        w.run(|fake, ctx| {
            observe_with(
                fake,
                ctx,
                "draft-1",
                &json!({"number": 3, "state": "closed", "checks": "failed"}),
            )
        })
        .unwrap();
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["pr"]["checks"]),
            (&json!("closed"), &json!("failed"))
        );
        // A closed idea's branch is no longer a destination.
        assert!(super::idea(&w.view, "draft-1").is_some_and(|i| !i.live()));
    }

    fn the_idea(status: &str) -> Idea {
        Idea {
            draft_id: "draft-1".into(),
            project: "demo".into(),
            doc: doc_of(
                json!({"branch": "kordlet/add-login", "target_branch": "main", "status": status,
                "card_ids": ["a", "b", "c"], "dropped_card_ids": ["b"]}),
            ),
        }
    }

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const MERGE: &str = "3333333333333333333333333333333333333333";

    #[test]
    fn only_a_github_verified_landing_in_the_live_idea_branch_is_accepted() {
        let idea = the_idea("active");
        assert_eq!(idea.cards(), ["a", "c"]);
        let direct = json!({"merged": true, "method": "direct_push", "target_branch": "kordlet/add-login",
            "head": HEAD, "merge_commit": HEAD, "verified_via": "github_api", "created": true});
        assert!(idea_branch_proof_ok(&idea, &direct, HEAD));
        let merge = json!({"merged": true, "method": "idea_merge", "target_branch": "kordlet/add-login", "head": HEAD,
            "base_head": BASE, "merge_commit": MERGE, "tree": BASE, "merged_tree": MERGE, "verified_via": "github_api"});
        assert!(idea_branch_proof_ok(&idea, &merge, HEAD));
        let mut other = merge.clone();
        other["target_branch"] = json!("main");
        assert!(!idea_branch_proof_ok(&idea, &other, HEAD));
        let mut unverified = direct.clone();
        unverified.as_object_mut().unwrap().remove("verified_via");
        assert!(!idea_branch_proof_ok(&idea, &unverified, HEAD));
        assert!(!idea_branch_proof_ok(&idea, &direct, BASE));
        assert!(!idea_branch_proof_ok(&the_idea("merged"), &direct, HEAD));
        let mut pr = direct.clone();
        pr["pr_number"] = json!(4);
        assert!(!idea_branch_proof_ok(&idea, &pr, HEAD));
    }

    #[test]
    fn an_open_idea_pull_request_proof_names_the_idea_branch_and_a_canonical_address() {
        let project = json!({"github_repo": "acme/demo"});
        let idea = json!({"branch": "kordlet/add-login"});
        let proof = json!({"method": "idea_pull_request", "pull_request_opened": true, "merged": false,
            "auto_merge": false, "checks": "passed", "pr_number": 7, "pr_url": "https://github.com/acme/demo/pull/7",
            "head": HEAD, "target_branch": "main", "source_branch": "kordlet/add-login", "verified_via": "github_api"});
        assert!(idea_pull_request_proof_ok(&project, &idea, &proof, "main", HEAD));
        for (key, value) in [
            ("checks", json!("failed")),
            ("source_branch", json!("kordlet/other")),
            ("pr_url", json!("https://github.com/acme/other/pull/7")),
            ("merged", json!(true)),
        ] {
            let mut bad = proof.clone();
            bad[key] = value;
            assert!(
                !idea_pull_request_proof_ok(&project, &idea, &bad, "main", HEAD),
                "{key}"
            );
        }
        assert!(!idea_pull_request_proof_ok(&project, &idea, &proof, "release", HEAD));
    }

    #[test]
    fn checks_are_failed_pending_or_passed() {
        let run =
            |status: &str, conclusion: Value| json!({"check_runs": [{"status": status, "conclusion": conclusion}]});
        let none = json!({"state": "pending", "total_count": 0});
        assert_eq!(checks_state(&run("completed", json!("success")), &none), "passed");
        assert_eq!(checks_state(&run("in_progress", Value::Null), &none), "pending");
        assert_eq!(checks_state(&run("completed", json!("failure")), &none), "failed");
        assert_eq!(
            checks_state(&json!({"check_runs": []}), &json!({"state": "error", "total_count": 1})),
            "failed"
        );
        assert_eq!(
            checks_state(
                &json!({"check_runs": []}),
                &json!({"state": "pending", "total_count": 2})
            ),
            "pending"
        );
    }

    #[test]
    fn the_pull_request_text_comes_from_the_review_or_the_card() {
        let idea = the_idea("finishing");
        let card = doc_of(json!({"title": "Finish: login"}));
        let verdict = doc_of(
            json!({"approved": true, "summary": "ok", "pr_title": " Add login\nmore ",
            "pr_body": "## Login\nDone."}),
        );
        assert_eq!(
            pull_request_text(&verdict, &card, &idea),
            json!({"title": "Add login", "body": "## Login\nDone."})
        );
        let plain = pull_request_text(&Map::new(), &card, &idea);
        assert_eq!(plain["title"], "Finish: login");
        assert!(plain["body"].as_str().unwrap().contains("kordlet/add-login"));
        let vars = fill("{{a}}-{{b}}", &[("a", "1"), ("b", "2")]);
        assert_eq!(vars, "1-2");
    }
}
