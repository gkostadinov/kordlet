//! IDEAS-01: publishing an idea (`docs/v2/ideas.md`). The cards of an idea land in its branch without a pull request,
//! the finish card tests and reviews the whole branch and opens one pull request into the idea's target, and the
//! controller follows that pull request until it is merged or closed. With the idea's auto-merge on, the finish card's
//! merge step merges the pull request itself once its checks passed (queued again by the controller's reading of the
//! pull request); GitHub's own auto-merge is never used.
//!
//! The idea is the `idea` object of its brainstorm draft. This module reads it through its own accessors and writes
//! only `head`, `status`, `finish_card_id`, `pr` and `updated_at`; every write is a journaled change of the draft.

use kordlet_types::link::{IDEA_MERGE_METHOD, idea_branch_ok};
use kordlet_types::{IndexArg, NewEvent, TsUs, new_id};
use serde_json::{Map, Value, json};

use crate::board::card::{Doc, Work, clip, doc_of, now_text, text};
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
/// The merge step field that lets the finish publication merge the pull request once its checks passed (the idea's
/// `pr_auto_merge` when the step was queued).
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
/// The landing step field with the idea branch head the controller recorded (`null` before the first card lands).
pub const IDEA_HEAD_KEY: &str = "idea_head";
/// How many times an idea's merge step is queued again for its pull request before the owner is asked.
pub const FOLLOWUP_LIMIT: u64 = 8;
/// How many times an idea's finish card starts again on its own (the target moved, auto-merge turned on later).
pub const RESTART_LIMIT: u64 = 4;
/// The `because` of an idea whose pull request needs the owner: failing checks Kordlet does not repair, or checks
/// that passed with auto-merge on while nothing could merge it within the limits.
pub const BECAUSE_CHECKS_FAILED: &str = "checks_failed";
pub const BECAUSE_NOT_MERGED: &str = "not_merged";
/// The failure data field in which a worker reports the idea branch's open pull request after a finish publication
/// stopped: `{pr_number, pr_url, state, source_branch, target_branch, verified_via}`.
pub const PULL_REQUEST_DATA_KEY: &str = "idea_pull_request";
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
    /// The idea's pull request record, `{}` when it has none.
    pub fn pr(&self) -> Value {
        self.doc
            .get("pr")
            .filter(|p| p.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}))
    }
    /// Whether the card was dropped from the idea.
    pub fn dropped(&self, card_id: &str) -> bool {
        self.ids("dropped_card_ids").iter().any(|id| id == card_id)
    }
    fn count(&self, key: &str) -> u64 {
        self.doc.get(key).and_then(Value::as_u64).unwrap_or(0)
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

/// Why a card of an idea may not land in its idea branch now: it was dropped from the idea (the owner's Retry on
/// the idea brings it back), or the idea is finishing, merged or closed. `None` when it may, and for a card of no
/// idea or one that does not target its idea's branch.
pub fn landing_refusal(view: &dyn View, card: &Value) -> Option<String> {
    let found = idea(view, card.get(IDEA_ID_KEY)?.as_str()?)?;
    if card.get("target_branch").and_then(Value::as_str) != Some(found.branch()) {
        return None;
    }
    if card
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| found.dropped(id))
    {
        return Some(
            "This card was dropped from its idea, so it no longer lands in the idea branch; Retry it on the idea to bring it back"
                .to_string(),
        );
    }
    match found.status() {
        "active" | "needs_owner" => None,
        "finishing" | "pr_open" => Some(format!(
            "The idea is finishing, so no more cards land in {}",
            found.branch()
        )),
        status => Some(format!(
            "The idea is {status}, so nothing more lands in {}",
            found.branch()
        )),
    }
}

/// The live idea a card belongs to (`idea_id`), of the card's own project, whose branch is the card's target, while
/// the idea takes the card ([`landing_refusal`]).
pub fn of_card(view: &dyn View, card: &Value) -> Option<Idea> {
    let idea = idea(view, card.get(IDEA_ID_KEY)?.as_str()?)?;
    let same = card.get("project").and_then(Value::as_str) == Some(idea.project.as_str())
        && card.get("target_branch").and_then(Value::as_str) == Some(idea.branch());
    (same && idea.live() && landing_refusal(view, card).is_none()).then_some(idea)
}

/// Whether a card's landing in its idea branch waits: while another landing of the same idea is with a worker (each
/// landing names the idea head it descends from, [`claim_head`]).
pub fn landing_held(view: &dyn View, step: &crate::entities::step::Step) -> bool {
    landing_hold(view, step).is_some()
}

/// Why [`landing_held`] holds a landing, naming the idea branch; `None` when it does not.
pub fn landing_hold(view: &dyn View, step: &crate::entities::step::Step) -> Option<String> {
    let job = step.to_v1();
    if step.stage() != "merge" || !crate::publication::state::idea_branch(&job) {
        return None;
    }
    let run = view.run(step.run_id()).map(|r| r.to_v1())?;
    let found = of_run(view, &run)?;
    let other = found
        .cards()
        .iter()
        .filter_map(|id| view.card(id).map(|c| c.to_v1()))
        .filter_map(|card| card.get("run_id").and_then(Value::as_str).map(str::to_string))
        .flat_map(|run_id| view.steps_of_run(&run_id))
        .any(|other| {
            let doc = other.to_v1();
            other.id() != step.id()
                && other.stage() == "merge"
                && doc.get("status").and_then(Value::as_str) == Some("running")
                && crate::publication::state::idea_branch(&doc)
        });
    other.then(|| {
        format!(
            "waits to land in {}: another card's landing in the idea branch is with a worker",
            found.branch()
        )
    })
}

/// The idea branch head a landing claimed now names ([`IDEA_HEAD_KEY`]): the head the controller recorded for the
/// run's live idea at the claim, not when the step was queued, so a card queued before another one landed names the
/// head that landing left. `None` for a step that is no landing.
pub fn claim_head(view: &dyn View, run: &Value, job: &Value) -> Option<Value> {
    if job.get("stage").and_then(Value::as_str) != Some("merge") || !crate::publication::state::idea_branch(job) {
        return None;
    }
    let found = of_run(view, run)?;
    Some(found.head().map_or(Value::Null, |h| json!(h)))
}

/// Whether a card is an idea's finish card by its origin (`origin.source` = [`FINISH_SOURCE`]).
pub fn is_finish_card(card: &Value) -> bool {
    card.get("origin").and_then(|o| o.get("source")).and_then(Value::as_str) == Some(FINISH_SOURCE)
}

/// The idea whose finish card this is, live or not.
fn finish_of_card_any(view: &dyn View, card: &Value) -> Option<Idea> {
    if !is_finish_card(card) {
        return None;
    }
    let idea = idea(view, card.get("origin")?.get("draft_id")?.as_str()?)?;
    let own = card
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| idea.finish_card_id() == Some(id));
    let same = card.get("project").and_then(Value::as_str) == Some(idea.project.as_str());
    (own && same).then_some(idea)
}

/// The live idea whose finish card this is.
pub fn finish_of_card(view: &dyn View, card: &Value) -> Option<Idea> {
    finish_of_card_any(view, card).filter(Idea::live)
}

fn card_of(view: &dyn View, run: &Value) -> Option<Value> {
    view.card(run.get("card_id")?.as_str()?).map(|c| c.to_v1())
}

/// The live idea a run of one of its cards publishes into.
pub fn of_run(view: &dyn View, run: &Value) -> Option<Idea> {
    of_card(view, &card_of(view, run)?)
}

/// The runs of a finish lineage: the run, and for a CI repair or update of it, its root.
fn lineage(view: &dyn View, run: &Value) -> [Option<Value>; 2] {
    let root = run
        .get("ci_recovery_root_run_id")
        .and_then(Value::as_str)
        .and_then(|id| view.run(id))
        .map(|r| r.to_v1());
    [Some(run.clone()), root]
}

/// The idea a finish run (or a CI repair of one) belongs to, live or not.
pub fn finish_lineage(view: &dyn View, run: &Value) -> Option<Idea> {
    lineage(view, run)
        .into_iter()
        .flatten()
        .find_map(|r| finish_of_card_any(view, &card_of(view, &r)?))
}

/// The live idea a finish run (or a CI repair of one) belongs to.
pub fn finish_of_run(view: &dyn View, run: &Value) -> Option<Idea> {
    finish_lineage(view, run).filter(Idea::live)
}

/// Whether a run publishes for an idea's finish: its card, or its root's, is a finish card by origin, whether its
/// idea is live, closed or names another finish card. Such a run never publishes on its own.
pub fn belongs_to_finish(view: &dyn View, run: &Value, card: &Value) -> bool {
    is_finish_card(card)
        || lineage(view, run)
            .into_iter()
            .flatten()
            .any(|r| card_of(view, &r).is_some_and(|c| is_finish_card(&c)))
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

/// The idea as it stands after the events decided so far.
fn fresh(work: &Work<'_, '_>, draft_id: &str) -> Option<Idea> {
    idea(&work.view(), draft_id)
}

/// Writes changes to the idea as it stands after the events decided so far.
fn update(work: &mut Work<'_, '_>, draft_id: &str, changes: Doc) {
    if let Some(found) = fresh(work, draft_id) {
        let event = put(&found, changes, work.now());
        work.push(Some(event));
    }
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

/// Whether every card of the idea that is not dropped is done (lane Done after a merge).
fn cards_done(view: &dyn View, idea: &Idea) -> bool {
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
    !cards.is_empty() && cards.iter().all(done)
}

/// Makes the idea's finish card once, when every card of the idea that is not dropped is done (lane Done after a
/// merge) and the branch has a head. Callable after any change that may complete an idea (a dropped card). An idea
/// that is active again with a finish card (a dropped card brought back) starts that card again instead.
pub(crate) fn maybe_finish(seams: &dyn Seams, work: &mut Work<'_, '_>, draft_id: &str) -> Result<(), Rejection> {
    let view = work.view();
    let Some(idea) = idea(&view, draft_id) else {
        return Ok(());
    };
    if idea.status() != "active" {
        return Ok(());
    }
    let Some(head) = idea.head().map(str::to_string) else {
        return Ok(());
    };
    if !cards_done(&view, &idea) {
        return Ok(());
    }
    if let Some(existing) = idea.finish_card_id().map(str::to_string) {
        drop(view);
        let mut changes = Map::new();
        changes.insert("status".to_string(), json!("finishing"));
        changes.insert("followups".to_string(), json!(0));
        let event = put(&idea, changes, work.now());
        work.push(Some(event));
        return restart_finish(seams, work, &existing, &head);
    }
    let cards = idea.cards();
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

/// Starts the idea's finish card again from Plan at `base` (the idea branch head it starts from): its run, finished
/// or not, is cancelled and a new run brings the branch up to date, tests, reviews and publishes again.
pub(crate) fn restart_finish(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    card_id: &str,
    base: &str,
) -> Result<(), Rejection> {
    let mut card = work.raw(card_id)?;
    card.insert("base_commit".to_string(), json!(base));
    card.remove("completion");
    card.remove("merge");
    card.remove("pull_request");
    work.put_card(card);
    let saved = work.d.clone();
    let result = crate::board::lanes::restart_from_plan(seams, work, card_id);
    if result.is_err() {
        work.d = saved;
    }
    result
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

/// The idea's pull request record after a receipt: number, url, state and checks.
fn pr_record(idea: &Idea, proof: &Value, state: &str, checks: &str) -> Value {
    let mut pr = idea.pr();
    pr["number"] = proof.get("pr_number").cloned().unwrap_or(Value::Null);
    pr["url"] = proof.get("pr_url").cloned().unwrap_or(Value::Null);
    pr["state"] = json!(state);
    pr["checks"] = json!(checks);
    pr
}

/// The finish card's current run and the merge step that published (or last tried to publish) its pull request.
pub(crate) fn finish_merge(view: &dyn View, idea: &Idea) -> Option<(Doc, Doc)> {
    let card = view.card(idea.finish_card_id()?)?.to_v1();
    let run = doc_of(view.run(card.get("run_id")?.as_str()?)?.to_v1());
    let step_id = text(&run, "merge_job_id")?.to_string();
    let step = view.steps_of_run(text(&run, "id")?).into_iter().find_map(|s| {
        let doc = doc_of(s.to_v1());
        (text(&doc, "id") == Some(step_id.as_str())).then_some(doc)
    })?;
    Some((run, step))
}

/// Whether a step is waiting for or held by a worker.
fn step_active(step: &Doc) -> bool {
    matches!(text(step, "status"), Some("queued" | "running"))
}

/// Queues the finish run's merge step again for its open pull request, as a pending publication does: the same
/// step, a new attempt, with the idea's auto-merge now (with it on, the worker merges the pull request once its checks
/// passed and every merge check holds).
pub(crate) fn requeue(work: &mut Work<'_, '_>, step: &Doc, auto_merge: bool, reason: &str) {
    let mut job = step.clone();
    let summary = job
        .get("result")
        .and_then(|r| r.get("summary"))
        .cloned()
        .unwrap_or(Value::Null);
    let previous = json!({"worker_id": job.get("worker_id"), "machine": job.get("machine"),
        "harness": job.get("harness"), "attempt": job.get("attempt"), "reason": reason, "summary": summary,
        "result": job.get("result").cloned().unwrap_or_else(|| json!({}))});
    match job.get_mut("attempt_history") {
        Some(Value::Array(history)) => history.push(previous),
        _ => {
            job.insert("attempt_history".to_string(), json!([previous]));
        }
    }
    job.insert("status".to_string(), json!("queued"));
    for key in ["worker_id", "lease_token", "lease_until"] {
        job.insert(key.to_string(), Value::Null);
    }
    job.insert("routing".to_string(), json!({}));
    for key in [
        "routing_pending",
        "started_at",
        "completed_at",
        "result_hash",
        "lease_token_sha256",
    ] {
        job.remove(key);
    }
    job.insert(AUTO_MERGE_KEY.to_string(), json!(auto_merge));
    work.put_step(&job);
}

/// Sets a queued (not yet claimed) finish merge step's auto-merge to the idea's: the owner changed it before a
/// worker took the step.
pub(crate) fn retune(work: &mut Work<'_, '_>, step: &Doc, auto_merge: bool) {
    if text(step, "status") == Some("queued") && step.get(AUTO_MERGE_KEY) != Some(&json!(auto_merge)) {
        let mut job = step.clone();
        job.insert(AUTO_MERGE_KEY.to_string(), json!(auto_merge));
        work.put_step(&job);
    }
}

fn block(seams: &dyn Seams, work: &mut Work<'_, '_>, run_id: &str, summary: &str, cause: Option<BlockCause>) {
    let Some(run) = work.run(run_id) else { return };
    if Run::from_v1(&Value::Object(run.clone())).is_ok_and(|r| r.is_terminal()) {
        return;
    }
    let Ok(typed) = Run::from_v1(&Value::Object(run)) else {
        return;
    };
    let events = work.seam(|c| seams.finish_run(c, &typed, RunStatus::Blocked, summary, cause));
    work.extend(events);
}

/// The finish lineage's merge step ended with a receipt. Its idea decides: a live idea records the pull request
/// ([`pull_request_result`]); a merged idea completes the card; a closed (abandoned) one records what the receipt shows
/// of its own pull request (a publication a worker held when the owner abandoned the idea) and stops the run, so a
/// finish card never publishes outside its idea.
pub(crate) fn finish_result(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    run_id: &str,
    card_id: &str,
    job: &Doc,
    project: &Doc,
    proof: Value,
) -> Result<(), Rejection> {
    let run = work.run(run_id).ok_or(Rejection::NotFound)?;
    let Some(found) = finish_lineage(&work.view(), &Value::Object(run.clone())) else {
        block(
            seams,
            work,
            run_id,
            "The idea of this finish card no longer exists, so nothing more is published",
            None,
        );
        return Ok(());
    };
    if found.live() {
        return pull_request_result(seams, work, &found, run_id, card_id, job, project, proof);
    }
    let head = text(&run, "verified_commit").unwrap_or_default().to_string();
    let terminal = Run::from_v1(&Value::Object(run)).is_ok_and(|r| r.is_terminal());
    if found.status() == "merged" {
        if terminal {
            return Ok(());
        }
        let pr = found.pr();
        return finish_card_done(seams, work, run_id, &pr_proof(&pr), true);
    }
    let project_value = Value::Object(project.clone());
    let number = proof.get("pr_number").and_then(Value::as_u64).filter(|n| *n > 0);
    let merged = proof.get("merged") == Some(&Value::Bool(true))
        && proof.get("target_branch").and_then(Value::as_str) == Some(found.target())
        && proof.get("head").and_then(Value::as_str) == Some(head.as_str())
        && proof.get("source_branch").and_then(Value::as_str) == Some(found.branch())
        && number.is_some()
        && crate::publication::authority::merge_proof_verified(&project_value, &proof);
    let opened = !merged
        && idea_pull_request_proof_ok(
            &project_value,
            &Value::Object(found.doc.clone()),
            &proof,
            found.target(),
            &head,
        );
    // The idea's own pull request: the one it recorded, or the first one of a publication that was running when the
    // idea closed.
    let own = found.pr_number().is_none_or(|known| number == Some(known));
    let mut summary = "The idea was abandoned, so its finish card publishes nothing more".to_string();
    if (merged || opened) && own {
        let checks = if merged {
            "passed"
        } else {
            proof.get("checks").and_then(Value::as_str).unwrap_or("pending")
        };
        let mut changes = Map::new();
        changes.insert(
            "pr".to_string(),
            pr_record(&found, &proof, if merged { "merged" } else { "open" }, checks),
        );
        work.push(Some(put(&found, changes, work.now())));
        if merged {
            summary = format!(
                "The idea was abandoned while its finish card was publishing, and its pull request #{} merged into {}",
                number.unwrap_or_default(),
                found.target()
            );
        }
    }
    block(seams, work, run_id, &summary, None);
    Ok(())
}

/// The finish run's merge step ended with a receipt for a live idea: merged (the idea is merged and the card done),
/// or an open pull request (the idea's pull request is recorded; with auto-merge off and its checks passed the card
/// is done, otherwise the controller's reading of the pull request follows it up and, with auto-merge on, queues the
/// step again to merge it once its checks passed).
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
    changes.insert("pr".to_string(), pr_record(idea, &proof, state, checks));
    changes.insert("status".to_string(), json!(if merged { "merged" } else { "pr_open" }));
    changes.insert("head".to_string(), json!(head));
    changes.insert(crate::ideas::STOPPED_KEY.to_string(), Value::Null);
    work.push(Some(put(idea, changes, work.now())));
    if merged || (!idea.auto_merge() && checks == "passed") {
        return finish_card_done(seams, work, run_id, &proof, merged);
    }
    let number = proof.get("pr_number").cloned().unwrap_or(Value::Null);
    let summary = format!(
        "Pull request #{} is open from {} into {target}; {}",
        crate::publication::state::py_str(&number),
        idea.branch(),
        if idea.auto_merge() {
            "Kordlet merges it once its required checks pass"
        } else {
            "waiting for its checks"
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

// --- the owner's changes, and the idea's finish stopping -----------------------------------------------------------

/// The owner changed the idea's auto-merge (`pr_auto_merge`) to `on`, after the change was written: a merge step no
/// worker took yet takes the new setting, and one that ended while its run waits on the pull request is queued again
/// with it (turned on, its worker merges the pull request once its checks passed). Turned on, a finish card that
/// finished with its pull request open starts again (its run tests, reviews and publishes with auto-merge). Turned
/// off, Kordlet only stops queuing merges: the controller's reading of the pull request completes a run whose checks
/// passed.
pub(crate) fn auto_merge_changed(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    draft_id: &str,
    on: bool,
) -> Result<(), Rejection> {
    let Some(found) = fresh(work, draft_id) else {
        return Ok(());
    };
    if !found.live() {
        return Ok(());
    }
    let Some((run, step)) = finish_merge(&work.view(), &found) else {
        if let Some(step) = finish_queued(work, &found) {
            retune(work, &step, on);
        }
        return Ok(());
    };
    let status = text(&run, "status").unwrap_or_default().to_string();
    if text(&step, "status") == Some("queued") {
        retune(work, &step, on);
    } else if status == "merging" && on && !step_active(&step) {
        requeue(work, &step, on, "The owner turned the idea's auto-merge on");
    } else if status == "completed"
        && on
        && found.status() == "pr_open"
        && found.pr().get("state").and_then(Value::as_str) == Some("open")
    {
        let head = found.head().unwrap_or_default().to_string();
        let mut changes = Map::new();
        changes.insert("status".to_string(), json!("finishing"));
        changes.insert("followups".to_string(), json!(0));
        update(work, draft_id, changes);
        let card_id = found.finish_card_id().unwrap_or_default().to_string();
        return restart_finish(seams, work, &card_id, &head);
    }
    Ok(())
}

/// The finish card's queued merge step that no worker took yet (its run has no pull request yet).
fn finish_queued(work: &Work<'_, '_>, idea: &Idea) -> Option<Doc> {
    finish_queued_in(&work.view(), idea)
}

fn finish_queued_in(view: &dyn View, idea: &Idea) -> Option<Doc> {
    let card = view.card(idea.finish_card_id()?)?.to_v1();
    let run_id = card.get("run_id")?.as_str()?.to_string();
    view.steps_of_run(&run_id).into_iter().find_map(|s| {
        let doc = doc_of(s.to_v1());
        (text(&doc, "stage") == Some("merge") && text(&doc, "status") == Some("queued")).then_some(doc)
    })
}

/// The owner abandoned the idea (after the change was written). Every card of the idea whose merge into the idea
/// branch no worker took yet stops, and so does the finish run unless a worker holds its merge step: that one ends as
/// it began, and its receipt is recorded for the closed idea ([`finish_result`]). Nothing on GitHub needs undoing:
/// Kordlet only stops queuing merges of the idea's pull request.
pub(crate) fn abandoned(seams: &dyn Seams, work: &mut Work<'_, '_>, draft_id: &str) -> Result<(), Rejection> {
    let Some(found) = fresh(work, draft_id) else {
        return Ok(());
    };
    let reason = "The idea was abandoned, so this card no longer lands in the idea branch";
    for card_id in found.ids("card_ids") {
        let Some(card) = work.view().card(&card_id).map(|c| c.to_v1()) else {
            continue;
        };
        let Some(run_id) = card.get("run_id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        let waiting = work
            .steps_of_run(&run_id)
            .iter()
            .any(|s| text(s, "stage") == Some("merge") && text(s, "status") == Some("queued"));
        if waiting {
            block(seams, work, &run_id, reason, None);
        }
    }
    let run_id = found
        .finish_card_id()
        .and_then(|id| work.view().card(id))
        .and_then(|c| c.to_v1().get("run_id").and_then(Value::as_str).map(str::to_string));
    if let Some(run_id) = run_id
        && !finish_publishing(&work.view(), draft_id)
    {
        block(
            seams,
            work,
            &run_id,
            "The idea was abandoned, so its finish card publishes nothing more",
            None,
        );
    }
    Ok(())
}

/// Whether a worker holds the idea's finish merge step now.
pub fn finish_publishing(view: &dyn View, draft_id: &str) -> bool {
    let Some(found) = idea(view, draft_id) else {
        return false;
    };
    let Some(run_id) = found
        .finish_card_id()
        .and_then(|id| view.card(id))
        .and_then(|c| c.to_v1().get("run_id").and_then(Value::as_str).map(str::to_string))
    else {
        return false;
    };
    view.steps_of_run(&run_id).iter().any(|s| {
        let doc = s.to_v1();
        doc.get("stage").and_then(Value::as_str) == Some("merge")
            && doc.get("status").and_then(Value::as_str) == Some("running")
    })
}

/// More cards are about to land in the idea (a dropped card brought back, a stopped card retried, a re-plan), after
/// the owner's change was written: the finish run, when there is one, stops with `why`, and the finish card starts
/// again once the cards have landed ([`maybe_finish`]), so its run tests and reviews the branch they changed before
/// anything merges.
pub(crate) fn reopened(seams: &dyn Seams, work: &mut Work<'_, '_>, draft_id: &str, why: &str) {
    let Some(found) = fresh(work, draft_id) else {
        return;
    };
    let run_id = found
        .finish_card_id()
        .and_then(|id| work.view().card(id))
        .and_then(|c| c.to_v1().get("run_id").and_then(Value::as_str).map(str::to_string));
    if let Some(run_id) = run_id {
        block(seams, work, &run_id, why, None);
    }
}

/// The owner's Retry on an idea stopped at its finish card: a run that waits on its open pull request is queued
/// again (its follow-ups counted from zero); otherwise the finish card starts again from the idea's head.
pub(crate) fn retry_finish(seams: &dyn Seams, work: &mut Work<'_, '_>, draft_id: &str) -> Result<(), Rejection> {
    let Some(found) = fresh(work, draft_id) else {
        return Ok(());
    };
    let Some(card_id) = found.finish_card_id().map(str::to_string) else {
        return Ok(());
    };
    let mut changes = Map::new();
    changes.insert("followups".to_string(), json!(0));
    changes.insert("restarts".to_string(), json!(0));
    changes.insert(crate::ideas::STOPPED_KEY.to_string(), Value::Null);
    if let Some((run, step)) = finish_merge(&work.view(), &found)
        && text(&run, "status") == Some("merging")
    {
        changes.insert("status".to_string(), json!("pr_open"));
        update(work, draft_id, changes);
        if !step_active(&step) {
            requeue(
                work,
                &step,
                found.auto_merge(),
                "The owner retried the idea's pull request",
            );
        }
        return Ok(());
    }
    changes.insert("status".to_string(), json!("finishing"));
    update(work, draft_id, changes);
    let head = found.head().unwrap_or_default().to_string();
    restart_finish(seams, work, &card_id, &head)
}

/// The idea moves to `needs_owner` with its finish card as the stopped card, once.
fn needs_owner(work: &mut Work<'_, '_>, idea: &Idea, because: &str) {
    if idea.status() == "needs_owner" {
        return;
    }
    let card_id = idea.finish_card_id().unwrap_or_default().to_string();
    let title = work
        .view()
        .card(&card_id)
        .and_then(|c| c.to_v1().get("title").cloned())
        .unwrap_or(Value::Null);
    let mut changes = Map::new();
    changes.insert("status".to_string(), json!("needs_owner"));
    changes.insert(
        crate::ideas::STOPPED_KEY.to_string(),
        json!({"card_id": card_id, "title": title, "because": because, "finish": true,
            "at": now_text(work.now())}),
    );
    update(work, &idea.draft_id, changes);
}

/// The destination of a finish run moved before its pull request merged: the finish card starts again from the
/// tested head (which the run pushed to the idea branch, or which descends from the branch head), so the next run
/// merges the newer target in, tests and reviews it before it publishes. A finish run is never updated by applying
/// its change onto the new target, as an ordinary card's is: its change is the target merged into the idea branch.
/// After [`RESTART_LIMIT`] restarts the run stops and the idea needs the owner. What the worker showed of the idea's
/// pull request is recorded first ([`noted_pull_request`]). A finish run of an idea that is no longer live publishes
/// nothing more: it stops.
pub(crate) fn destination_moved(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    run_id: &str,
    step_id: &str,
) -> Result<bool, Rejection> {
    let Some(run) = work.run(run_id) else {
        return Ok(false);
    };
    let Some(found) = finish_lineage(&work.view(), &Value::Object(run.clone())) else {
        return Ok(false);
    };
    if !found.live() {
        let summary = "The idea is no longer open, so its finish card publishes nothing more";
        block(seams, work, run_id, summary, None);
        return Ok(true);
    }
    let noted = work.seam(|c| {
        let step = c.view.step(step_id);
        step.map(|s| noted_pull_request(c, &found.draft_id, &s))
            .unwrap_or_default()
    });
    work.extend(noted);
    let Some(found) = fresh(work, &found.draft_id) else {
        return Ok(false);
    };
    let restarts = found.count("restarts");
    if restarts >= RESTART_LIMIT {
        block(
            seams,
            work,
            run_id,
            &format!(
                "{} kept moving while the idea finished; inspect before retrying",
                found.target()
            ),
            None,
        );
        needs_owner(work, &found, "failed");
        return Ok(true);
    }
    let base = text(&run, "verified_commit")
        .or_else(|| text(&run, "base_commit"))
        .unwrap_or_default()
        .to_string();
    let mut changes = Map::new();
    changes.insert("restarts".to_string(), json!(restarts + 1));
    changes.insert("followups".to_string(), json!(0));
    changes.insert("status".to_string(), json!("finishing"));
    update(work, &found.draft_id, changes);
    let card_id = found.finish_card_id().unwrap_or_default().to_string();
    restart_finish(seams, work, &card_id, &base)?;
    Ok(true)
}

/// The idea's pull request as a worker reported it after a finish publication stopped ([`PULL_REQUEST_DATA_KEY`] of
/// its failure data: the idea branch's open pull request into the target, read by the worker from GitHub), when it is
/// the idea's own (the one it recorded, or the first) and differs from the record: a publication that opened it and
/// then stopped (its target moved, say) leaves it recorded, so the idea shows it and the controller follows it.
fn reported_pr(project: &Value, idea: &Idea, data: &Value) -> Option<Value> {
    let shown = data.get(PULL_REQUEST_DATA_KEY)?;
    let at = |key: &str| shown.get(key).and_then(Value::as_str);
    let number = shown.get("pr_number").and_then(Value::as_u64).filter(|n| *n > 0)?;
    let repo = project.get("github_repo").and_then(Value::as_str).unwrap_or_default();
    let ok = at("verified_via") == Some("github_api")
        && at("state") == Some("open")
        && at("pr_url") == Some(format!("https://github.com/{repo}/pull/{number}").as_str())
        && at("source_branch") == Some(idea.branch())
        && at("target_branch") == Some(idea.target())
        && idea.pr_number().is_none_or(|known| known == number);
    if !ok {
        return None;
    }
    let mut pr = idea.pr();
    pr["number"] = json!(number);
    pr["url"] = json!(at("pr_url"));
    pr["state"] = json!("open");
    if pr.get("checks").and_then(Value::as_str).is_none() {
        pr["checks"] = json!("pending");
    }
    (pr != idea.pr()).then_some(pr)
}

/// The events that record [`reported_pr`] for a failed merge step of a finish lineage; none when there is nothing new.
pub fn noted_pull_request(ctx: &Ctx<'_>, draft_id: &str, step: &crate::entities::step::Step) -> Vec<NewEvent> {
    let Some(found) = idea(ctx.view, draft_id) else {
        return Vec::new();
    };
    let job = step.to_v1();
    let data = job
        .get("result")
        .and_then(|r| r.get("data"))
        .cloned()
        .unwrap_or(Value::Null);
    let project = crate::pipeline::project_or_empty(ctx.view, ctx.config, &found.project);
    let Some(pr) = reported_pr(&project, &found, &data) else {
        return Vec::new();
    };
    let mut changes = Map::new();
    changes.insert("pr".to_string(), pr);
    vec![put(&found, changes, ctx.now)]
}

/// A failed merge step of a finish lineage (`failure_routing`, before any other routing of a merge) whose idea is no
/// longer live (a publication a worker held when the owner abandoned the idea): the run stops and publishes nothing
/// more. `None` for any other step; a live idea's failure is routed as any merge failure, after what the worker showed
/// of its pull request is recorded ([`noted_pull_request`]).
pub fn publication_failed(ctx: &mut Ctx<'_>, run: &Run, step: &crate::entities::step::Step) -> Option<Vec<NewEvent>> {
    let job = step.to_v1();
    if step.stage() != "merge" || !crate::publication::state::idea_pull_request(&job) {
        return None;
    }
    let found = finish_lineage(ctx.view, &run.to_v1())?;
    if found.live() {
        return None;
    }
    let mut work = Work::new(ctx);
    let summary = "The idea is no longer open, so its finish card publishes nothing more";
    block(&Live, &mut work, run.id(), summary, None);
    Some(work.finish().events)
}

// --- the controller's reading of an idea's pull request ------------------------------------------------------------

/// An open idea pull request the controller reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    pub draft_id: String,
    pub project: String,
    pub number: u64,
}

/// The live ideas with an open pull request, in every enrolled project: finishing again, waiting on the pull
/// request, or stopped for the owner.
pub fn watched(view: &dyn View, config: &Config) -> Vec<Watch> {
    let mut out = Vec::new();
    for project in crate::config::effective_projects(view, config).keys() {
        for doc in view.query("brainstorm_project", &[IndexArg::from(project.as_str())]) {
            let Some(id) = doc.doc.get("id").and_then(Value::as_str) else {
                continue;
            };
            let followed = |i: &Idea| {
                i.status() == "pr_open"
                    || (matches!(i.status(), "active" | "finishing" | "needs_owner")
                        && i.pr().get("state").and_then(Value::as_str) == Some("open"))
            };
            if let Some(found) = idea(view, id).filter(followed)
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

/// The controller read an idea's pull request (`{"number", "state", "merged", "checks", "head"}`): a merge finishes the
/// idea (and its finish card, when its run still waits); a pull request closed without merging closes the idea; an
/// open one records its checks and follows the pull request up.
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
    if !matches!(found.status(), "active" | "pr_open" | "finishing" | "needs_owner")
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
    let mut pr = found.pr();
    pr["state"] = json!(state);
    pr["checks"] = json!(checks);
    let status = match state {
        "merged" => "merged",
        "closed" => "closed",
        _ => found.status(),
    };
    let mut work = Work::new(ctx);
    if pr != found.pr() || status != found.status() {
        let mut changes = Map::new();
        changes.insert("pr".to_string(), pr.clone());
        changes.insert("status".to_string(), json!(status));
        work.push(Some(put(&found, changes, work.now())));
    }
    let Some(found) = fresh(&work, draft_id) else {
        return Ok(work.finish());
    };
    let Some((run, step)) = finish_merge(&work.view(), &found) else {
        return Ok(work.finish());
    };
    let run_id = text(&run, "id").unwrap_or_default().to_string();
    match (state, text(&run, "status").unwrap_or_default()) {
        ("merged", "merging") => finish_card_done(seams, &mut work, &run_id, &pr_proof(&pr), true)?,
        ("closed", "merging") => block(
            seams,
            &mut work,
            &run_id,
            "The idea's pull request was closed without merging",
            None,
        ),
        ("open", "merging") => follow_up(seams, &mut work, &found, &run_id, &step, checks)?,
        ("open", "completed") if found.status() == "pr_open" && found.auto_merge() && checks != "failed" => {
            // The finish card finished with the pull request open (auto-merge was off); the owner turned it on. Not
            // while more cards land (the idea is active again): the finish card starts again after them.
            let restarts = found.count("restarts");
            if restarts < RESTART_LIMIT {
                let mut changes = Map::new();
                changes.insert("status".to_string(), json!("finishing"));
                changes.insert("restarts".to_string(), json!(restarts + 1));
                changes.insert("followups".to_string(), json!(0));
                update(&mut work, draft_id, changes);
                let card_id = found.finish_card_id().unwrap_or_default().to_string();
                let head = found.head().unwrap_or_default().to_string();
                restart_finish(seams, &mut work, &card_id, &head)?;
            } else {
                needs_owner(&mut work, &found, BECAUSE_NOT_MERGED);
            }
        }
        ("open", "completed") if found.status() == "pr_open" && checks == "failed" => {
            needs_owner(&mut work, &found, BECAUSE_CHECKS_FAILED)
        }
        _ => {}
    }
    Ok(work.finish())
}

/// An open pull request whose finish run waits on it: with auto-merge off and its checks passed the card is done;
/// otherwise, while no worker holds the merge step, failing checks are handed to the CI repair (the step is queued
/// again and its worker reports them, when the idea's `ci_autofix` is on) or to the owner, and passed checks with
/// auto-merge on (not merged yet) queue the step again, so its worker merges the pull request. At most
/// [`FOLLOWUP_LIMIT`] times; then the idea needs the owner.
fn follow_up(
    seams: &dyn Seams,
    work: &mut Work<'_, '_>,
    found: &Idea,
    run_id: &str,
    step: &Doc,
    checks: &str,
) -> Result<(), Rejection> {
    let auto = found.auto_merge();
    if checks == "passed" && !auto {
        return finish_card_done(seams, work, run_id, &pr_proof(&found.pr()), false);
    }
    if step_active(step) {
        return Ok(());
    }
    let reason = match checks {
        "failed" if !found.ci_autofix() => {
            needs_owner(work, found, BECAUSE_CHECKS_FAILED);
            return Ok(());
        }
        "failed" => "The idea's pull request checks failed; the CI repair takes them",
        "passed" => "The idea's pull request checks passed; Kordlet merges it",
        _ => return Ok(()),
    };
    let tries = found.count("followups");
    if tries >= FOLLOWUP_LIMIT {
        let because = if checks == "failed" {
            BECAUSE_CHECKS_FAILED
        } else {
            BECAUSE_NOT_MERGED
        };
        needs_owner(work, found, because);
        return Ok(());
    }
    let mut changes = Map::new();
    changes.insert("followups".to_string(), json!(tries + 1));
    update(work, &found.draft_id, changes);
    requeue(work, step, auto, reason);
    Ok(())
}

fn pr_proof(pr: &Value) -> Value {
    json!({"pr_number": pr.get("number"), "pr_url": pr.get("url")})
}

/// `ideas::watch` for an idea that is finishing or has its pull request open: a finish card that stopped for good
/// (failed, blocked, cancelled or in Trash, with nothing of it still running) moves the idea to `needs_owner`.
pub(crate) fn finish_stopped(view: &dyn View, idea_doc: &Doc) -> Option<(String, Value, &'static str)> {
    let card_id = idea_doc.get("finish_card_id").and_then(Value::as_str)?;
    let card = crate::board::card::raw_in(view, card_id).ok()?;
    let because = crate::ideas::stopped(view, &card)?;
    Some((
        card_id.to_string(),
        card.get("title").cloned().unwrap_or(Value::Null),
        because,
    ))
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
        let id = reviewed_only(w, title);
        w.mv(&id, "done").unwrap();
        let merge = w.claim().expect("merge step");
        (id, merge)
    }

    /// A card of the idea, tested and reviewed, not yet moved to Done.
    fn reviewed_only(w: &mut World, title: &str) -> String {
        let card = w
            .create(
                json!({"title": title, "description": title, "autopilot": false, "lane": "plan",
                "target_branch": BRANCH, "publish_mode": "per_card"}),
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
        id
    }

    fn idea_doc(w: &World) -> Value {
        w.doc(&DRAFT, "draft-1")["idea"].clone()
    }

    fn landed_receipt() -> Value {
        json!({"merge": {"merged": true, "method": "direct_push", "created": true,
            "target_branch": BRANCH, "head": TESTED, "merge_commit": TESTED, "verified_via": "github_api"}})
    }

    fn set_idea(w: &mut World, changes: Value) {
        let mut idea = idea_doc(w);
        for (k, v) in changes.as_object().unwrap() {
            idea[k] = v.clone();
        }
        w.patch(DRAFT, "draft-1", json!({"idea": idea}));
    }

    fn step_doc(w: &World, id: &str) -> Value {
        doc_of(w.view.step(id).expect("step").to_v1()).into()
    }

    fn owner(w: &mut World, body: Value) -> Result<Decision, Rejection> {
        let body = doc_of(body);
        w.run(|_, ctx| crate::brainstorm::idea(ctx, "draft-1", &body, &crate::command::run::ActionContext::owner()))
    }

    /// One card landed, its idea's finish card tested and reviewed, and the finish merge step claimed; with
    /// `auto_merge` the step merges the idea's pull request once its checks passed.
    fn finish_merge_step(w: &mut World, auto_merge: bool) -> (String, String, Doc) {
        let (finish_id, run_id) = finish_merge_queued(w, auto_merge);
        let merge = w.claim().expect("the finish merge step");
        assert_eq!(merge["pr_auto_merge"], json!(auto_merge));
        (finish_id, run_id, merge)
    }

    /// [`finish_merge_step`] before a worker claims the merge step.
    fn finish_merge_queued(w: &mut World, auto_merge: bool) -> (String, String) {
        w.set_policy("github_repo", json!("owner/repo"));
        set_idea(w, json!({"pr_auto_merge": auto_merge}));
        let (_, merge) = reviewed_card(w, "Login form");
        w.finish(&merge, true, "Finished", landed_receipt());
        let finish_id = idea_doc(w)["finish_card_id"].as_str().unwrap().to_string();
        let run_id = text(&w.card(&finish_id), "run_id").unwrap().to_string();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Nothing to update", json!({}));
        let job = w.claim().unwrap();
        w.finish(
            &job,
            true,
            "Finished",
            json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
        );
        let review = w.claim().unwrap();
        w.finish(
            &review,
            true,
            &json!({"approved": true, "summary": "Good", "pr_title": "Add login", "pr_body": "Done."}).to_string(),
            json!({}),
        );
        w.advance(60);
        w.tick();
        (finish_id, run_id)
    }

    fn pr_receipt(checks: &str) -> Value {
        json!({"merge": {"method": "idea_pull_request", "pull_request_opened": true, "merged": false,
            "checks": checks, "pr_number": 7,
            "pr_url": "https://github.com/owner/repo/pull/7", "head": TESTED, "target_branch": "main",
            "source_branch": BRANCH, "verified_via": "github_api"}})
    }

    /// The finish run waits on its open pull request (checks pending).
    fn pending_finish(w: &mut World, auto_merge: bool) -> (String, String, String) {
        let (finish_id, run_id, merge) = finish_merge_step(w, auto_merge);
        w.finish(&merge, true, "Finished", pr_receipt("pending"));
        assert_eq!(w.run_doc(&run_id)["status"], "merging");
        let step_id = text(&merge, "id").unwrap().to_string();
        (finish_id, run_id, step_id)
    }

    fn observe_pr(w: &mut World, data: Value) {
        w.run(|fake, ctx| observe_with(fake, ctx, "draft-1", &data)).unwrap();
    }

    // IDEAS-FIX-01 (1): a landing names the idea branch head the controller recorded (`null` before the first card
    // lands), which the worker requires the branch to be absent for, or to descend from.
    #[test]
    fn a_landing_names_the_idea_head_its_branch_must_descend_from() {
        let mut w = idea_world();
        let (_, first) = reviewed_card(&mut w, "Login form");
        assert_eq!(first[IDEA_HEAD_KEY], Value::Null);
        let second = reviewed_only(&mut w, "Login API");
        w.finish(&first, true, "Finished", landed_receipt());
        w.mv(&second, "done").unwrap();
        let merge = w.claim().expect("merge step");
        assert_eq!(merge[IDEA_HEAD_KEY], json!(TESTED));
    }

    // IDEAS-FIX-01 (7): a dropped card, and any card once its idea is finishing, never lands in the idea branch.
    #[test]
    fn a_dropped_card_or_one_of_a_finishing_idea_never_lands() {
        for (dropped, status, says) in [(true, "active", "dropped"), (false, "finishing", "finishing")] {
            let mut w = idea_world();
            let id = reviewed_only(&mut w, "Login form");
            if dropped {
                set_idea(&mut w, json!({"dropped_card_ids": [id]}));
            }
            set_idea(&mut w, json!({"status": status}));
            assert!(of_card(&w.view, &Value::Object(w.card(&id))).is_none());
            w.mv(&id, "done").unwrap();
            let run = w.run_doc(text(&w.card(&id), "run_id").unwrap());
            assert_eq!(run["status"], "blocked", "{status}");
            assert!(run["summary"].as_str().unwrap().contains(says), "{}", run["summary"]);
            assert!(w.claim().is_none(), "no merge step is queued");
        }
    }

    // IDEAS-FIX-01 (5): the finish card of an idea that is no longer live never publishes on its own.
    #[test]
    fn a_finish_card_of_a_closed_idea_publishes_nothing() {
        let mut w = idea_world();
        let (_, merge) = reviewed_card(&mut w, "Login form");
        w.finish(&merge, true, "Finished", landed_receipt());
        let finish_id = idea_doc(&w)["finish_card_id"].as_str().unwrap().to_string();
        let run_id = text(&w.card(&finish_id), "run_id").unwrap().to_string();
        for _ in 0..2 {
            let job = w.claim().unwrap();
            w.finish(
                &job,
                true,
                "Finished",
                json!({"commands": [{"argv": ["true"], "returncode": 0}]}),
            );
        }
        let review = w.claim().unwrap();
        w.finish(
            &review,
            true,
            &json!({"approved": true, "summary": "Good", "pr_title": "Add login", "pr_body": "Done."}).to_string(),
            json!({}),
        );
        set_idea(&mut w, json!({"status": "closed"}));
        w.advance(60);
        w.tick();
        let _ = w.mv(&finish_id, "done");
        let run = w.run_doc(&run_id);
        assert_eq!(run["status"], "blocked");
        assert!(run["summary"].as_str().unwrap().contains("closed or merged"));
        assert!(w.claim().is_none(), "nothing is published");
    }

    // IDEAS-FIX-01 (6a): failing checks of the idea's pull request go to the CI repair when ci_autofix is on (the
    // merge step is queued again; its worker reports them), else to the owner once.
    #[test]
    fn failing_checks_go_to_the_ci_repair_or_to_the_owner() {
        for autofix in [true, false] {
            let mut w = idea_world();
            set_idea(&mut w, json!({"ci_autofix": autofix}));
            let (finish_id, _, step_id) = pending_finish(&mut w, false);
            observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "failed"}));
            let step = step_doc(&w, &step_id);
            let idea = idea_doc(&w);
            if autofix {
                assert_eq!(step["status"], "queued");
                assert_eq!(step["attempt_history"].as_array().unwrap().len(), 1);
                assert_eq!(idea["followups"], 1);
            } else {
                assert_eq!(step["status"], "succeeded");
                assert_eq!(idea["status"], "needs_owner");
                assert_eq!(
                    (
                        &idea["stopped"]["card_id"],
                        &idea["stopped"]["because"],
                        &idea["stopped"]["finish"]
                    ),
                    (&json!(finish_id), &json!(BECAUSE_CHECKS_FAILED), &json!(true))
                );
            }
        }
    }

    // IDEAS-FIX-01 (6b): passed checks with auto-merge on and nothing merged queue the merge step again, at most
    // FOLLOWUP_LIMIT times; then the idea needs the owner.
    #[test]
    fn passed_checks_with_auto_merge_on_queue_the_merge_until_the_limit() {
        let mut w = idea_world();
        let (_, _, step_id) = pending_finish(&mut w, true);
        for round in 1..=FOLLOWUP_LIMIT {
            observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
            assert_eq!(step_doc(&w, &step_id)["status"], "queued", "round {round}");
            let job = w.claim().expect("queued again");
            assert_eq!(job["pr_auto_merge"], true);
            w.finish(&job, true, "Finished", pr_receipt("passed"));
        }
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["stopped"]["because"]),
            (&json!("needs_owner"), &json!(BECAUSE_NOT_MERGED))
        );
        assert!(w.claim().is_none());
    }

    // IDEAS-FIX-01 (6c): a finish card that stops for good moves its idea to needs_owner; the owner's Retry starts it
    // again.
    #[test]
    fn a_stopped_finish_card_waits_for_the_owner_and_retry_starts_it_again() {
        let mut w = idea_world();
        let (finish_id, run_id, _) = pending_finish(&mut w, false);
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "blocked"}));
        w.tick();
        let idea = idea_doc(&w);
        assert_eq!(idea["status"], "needs_owner");
        assert_eq!(
            (&idea["stopped"]["card_id"], &idea["stopped"]["finish"]),
            (&json!(finish_id), &json!(true))
        );
        assert!(matches!(
            owner(&mut w, json!({"action": "finish_without"})),
            Err(Rejection::Conflict(_))
        ));
        owner(&mut w, json!({"action": "retry", "card_id": finish_id})).unwrap();
        let idea = idea_doc(&w);
        assert_eq!(idea["status"], "finishing");
        assert!(idea.get("stopped").is_none_or(Value::is_null));
        let again = text(&w.card(&finish_id), "run_id").unwrap().to_string();
        assert_ne!(again, run_id, "the finish card runs again");
        assert_eq!(w.card(&finish_id)["base_commit"], json!(TESTED));
    }

    // IDEAS-FIX-01 (2): the controller's reading of the pull request queues the finish merge step again to merge it only
    // with the idea's auto-merge on; turned off, nothing more is queued, and passed checks finish the card with the
    // pull request open for the owner to merge.
    #[test]
    fn turning_auto_merge_off_stops_queuing_merges() {
        let mut w = idea_world();
        let (finish_id, run_id, step_id) = pending_finish(&mut w, true);
        owner(&mut w, json!({"pr_auto_merge": false})).unwrap();
        assert_eq!(step_doc(&w, &step_id)["status"], "succeeded");
        assert!(w.claim().is_none(), "nothing is queued to merge");
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(step_doc(&w, &step_id)["status"], "succeeded");
        assert!(w.claim().is_none());
        assert_eq!(w.card(&finish_id)["lane"], "done");
        assert_eq!(w.run_doc(&run_id)["completion"]["merged"], false);
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["pr"]["state"]),
            (&json!("pr_open"), &json!("open"))
        );
        assert!(idea["followups"].as_u64().unwrap_or_default() == 0);
    }

    // IDEAS-MERGE-01: turning the idea's auto-merge on after its pull request opened: a run that waits on the pull
    // request has its merge step queued again with auto-merge (the worker merges once the checks passed, and the
    // controller's reading queues it again while they have not), and a finish card that finished with its pull request
    // open starts again.
    #[test]
    fn turning_auto_merge_on_after_the_pull_request_opened_merges_it() {
        let mut w = idea_world();
        let (_, run_id, step_id) = pending_finish(&mut w, false);
        owner(&mut w, json!({"pr_auto_merge": true})).unwrap();
        let job = w.claim().expect("queued again with auto-merge");
        assert_eq!((&job["id"], &job["pr_auto_merge"]), (&json!(step_id), &json!(true)));
        w.finish(&job, true, "Finished", pr_receipt("pending"));
        assert_eq!(w.run_doc(&run_id)["status"], "merging");
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        let job = w.claim().expect("queued to merge");
        assert_eq!(job["pr_auto_merge"], true);
        assert_eq!(idea_doc(&w)["followups"], 1);

        let mut w = idea_world();
        let (finish_id, run_id, _) = pending_finish(&mut w, false);
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(w.run_doc(&run_id)["status"], "completed");
        owner(&mut w, json!({"pr_auto_merge": true})).unwrap();
        assert_eq!(idea_doc(&w)["status"], "finishing");
        assert_ne!(
            text(&w.card(&finish_id), "run_id"),
            Some(run_id.as_str()),
            "the finish card runs again"
        );
    }

    // IDEAS-FIX-01 (5): abandoning an idea stops its finish run whether or not its auto-merge is on; nothing is queued
    // to merge its pull request, and the controller no longer reads it.
    #[test]
    fn abandoning_stops_the_finish_run_and_queues_no_merge() {
        for auto_merge in [true, false] {
            let mut w = idea_world();
            let (_, run_id, step_id) = pending_finish(&mut w, auto_merge);
            owner(&mut w, json!({"action": "abandon"})).unwrap();
            assert_eq!(idea_doc(&w)["status"], "closed");
            let run = w.run_doc(&run_id);
            assert_eq!(run["status"], "blocked", "{auto_merge}");
            assert!(run["summary"].as_str().unwrap().contains("abandoned"));
            assert!(watched(&w.view, &w.config).is_empty());
            observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
            assert_eq!(step_doc(&w, &step_id)["status"], "succeeded");
            assert!(w.claim().is_none(), "{auto_merge}");
        }
    }

    // IDEAS-FIX-01 (3): a target that moved before the idea's pull request merged starts the finish card again from
    // its tested head; it is never updated by applying its change onto the new target.
    #[test]
    fn a_moved_target_starts_the_finish_card_again_from_its_tested_head() {
        let mut w = idea_world();
        let (finish_id, run_id, step_id) = pending_finish(&mut w, false);
        w.run(|fake, ctx| {
            let mut work = Work::new(ctx);
            assert!(destination_moved(fake, &mut work, &run_id, &step_id)?);
            Ok(work.finish())
        })
        .unwrap();
        let idea = idea_doc(&w);
        assert_eq!((&idea["status"], &idea["restarts"]), (&json!("finishing"), &json!(1)));
        let card = w.card(&finish_id);
        assert_ne!(text(&card, "run_id"), Some(run_id.as_str()));
        assert_eq!(card["base_commit"], json!(TESTED));
        assert_eq!(w.run_doc(&run_id)["status"], "cancelled");
    }

    // IDEAS-FIX-01 (12): an idea that is merged or closed keeps its settings.
    #[test]
    fn the_settings_of_a_closed_or_merged_idea_no_longer_change() {
        let mut w = idea_world();
        for status in ["closed", "merged"] {
            set_idea(&mut w, json!({"status": status}));
            let refused = owner(&mut w, json!({"pr_auto_merge": true}));
            assert!(
                matches!(&refused, Err(Rejection::Conflict(m)) if m.contains(status)),
                "{refused:?}"
            );
            assert_eq!(idea_doc(&w)["pr_auto_merge"], false);
        }
    }

    // IDEAS-FIX-01 (7): the owner's Retry brings a dropped card back; a finish run that already started stops, and the
    // idea is active until the card lands.
    #[test]
    fn retrying_a_dropped_card_brings_it_back_and_stops_the_finish_run() {
        let mut w = idea_world();
        let first = reviewed_only(&mut w, "Login API");
        set_idea(&mut w, json!({"dropped_card_ids": [first]}));
        let (_, run_id, _) = pending_finish(&mut w, false);
        owner(&mut w, json!({"action": "retry", "card_id": first})).unwrap();
        let idea = idea_doc(&w);
        assert_eq!(idea["status"], "active");
        assert_eq!(idea["dropped_card_ids"], json!([]));
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
    }

    // IDEAS-FIX-01: in an idea_branch project whose pull requests do not auto-merge (so neither does the project),
    // autopilot still takes the finish card to its merge step, which opens the idea's pull request.
    #[test]
    fn a_finish_card_reaches_its_pull_request_in_an_idea_project_without_auto_merge() {
        let mut w = idea_world();
        w.set_policy("publication", json!({"mode": "idea_branch", "pr_auto_merge": false}));
        w.set_policy("auto_merge", json!(false));
        let (_, _, merge) = finish_merge_step(&mut w, false);
        assert_eq!(merge["publish_mode"], "idea_pull_request");
    }

    // IDEAS-FIX-01 (13): in an idea_branch project a card published on its own merges without the owner only by its
    // effective pr_auto_merge: its draft's, else the project's.
    #[test]
    fn a_per_card_card_of_an_idea_project_merges_by_its_drafts_auto_merge() {
        for (draft_flag, project_flag, merges) in [
            (Some(false), true, false),
            (Some(true), false, true),
            (None, true, true),
            (None, false, false),
        ] {
            let mut w = World::new();
            w.set_policy(
                "publication",
                json!({"mode": "idea_branch", "pr_auto_merge": project_flag}),
            );
            w.set_policy("auto_merge", json!(project_flag));
            let mut draft = json!({"id": "draft-2", "project": "demo", "title": "Per card", "status": "committed",
                "publish_mode": "per_card"});
            if let Some(flag) = draft_flag {
                draft["pr_auto_merge"] = json!(flag);
            }
            w.patch(DRAFT, "draft-2", draft);
            let id = text(&w.verified(), "id").unwrap().to_string();
            w.patch(
                CARD,
                &id,
                json!({"origin": {"source": "brainstorm", "draft_id": "draft-2"}}),
            );
            w.update(&id, json!({"autopilot": true})).unwrap();
            w.observe_branches(&["main"]);
            w.tick();
            let status = w.card(&id)["status"].clone();
            assert_eq!(
                status == json!("merging"),
                merges,
                "draft {draft_flag:?}, project {project_flag}: {status}"
            );
        }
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
            "checks": "pending", "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7", "head": TESTED,
            "target_branch": "main", "source_branch": BRANCH, "verified_via": "github_api"});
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
            "checks": "passed", "pr_number": 7, "pr_url": "https://github.com/acme/demo/pull/7",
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

    // --- IDEAS-FIX-02: the real claim and completion ------------------------------------------------------------

    /// A claim through the real claim (`crate::claim::claim`) by `worker`, seen now: the job it is handed.
    fn real_claim_by(w: &mut World, worker: &str) -> Option<Value> {
        w.view.seen.insert(worker.to_string(), w.now);
        let d = w
            .run(|_, ctx| crate::claim::claim(ctx, worker, false, None))
            .expect("claim");
        match d.reply {
            crate::reply::Reply::Claim { job } => job,
            other => panic!("{other:?}"),
        }
    }

    fn real_claim(w: &mut World) -> Option<Value> {
        real_claim_by(w, "worker")
    }

    /// The worker's answer through the real completion (`crate::complete::complete`): the enrolled merge command and
    /// the tested source as its evidence, and `merge` as its receipt.
    fn real_complete(w: &mut World, job: &Value, merge: Value) -> Result<Decision, Rejection> {
        let body = json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": true,
            "summary": "Published", "data": {"commands": [{"argv": ["/trusted/merge-helper"], "returncode": 0}],
            "git": {"base_commit": TESTED, "head": TESTED}, "merge": merge}}});
        let body = body.as_object().cloned().expect("body");
        let worker = job["worker_id"].as_str().unwrap_or("worker").to_string();
        w.run(|_, ctx| crate::complete::complete(ctx, &worker, &body))
    }

    fn pr_merge() -> Value {
        pr_receipt("pending")["merge"].clone()
    }

    // IDEAS-FIX-02 (1): a finish publication a worker holds when the owner abandons the idea ends with a receipt the
    // real completion takes for the closed idea: the idea records its pull request, the run stops, and nothing more
    // is queued.
    #[test]
    fn a_finish_publication_running_at_abandon_records_its_pull_request_and_stops() {
        let mut w = idea_world();
        let (_, run_id) = finish_merge_queued(&mut w, true);
        let job = real_claim(&mut w).expect("the finish merge step");
        let step_id = job["id"].as_str().unwrap().to_string();
        owner(&mut w, json!({"action": "abandon"})).unwrap();
        assert_eq!(step_doc(&w, &step_id)["status"], "running");
        real_complete(&mut w, &job, pr_merge()).expect("the receipt is taken");
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["pr"]["number"], &idea["pr"]["state"]),
            (&json!("closed"), &json!(7), &json!("open"))
        );
        assert_eq!(step_doc(&w, &step_id)["status"], "succeeded");
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
        assert!(real_claim(&mut w).is_none());
    }

    // IDEAS-FIX-02 (1): a merge step the controller queued again to merge the idea's pull request (its checks passed)
    // is never handed out once the owner abandons the idea.
    #[test]
    fn a_queued_merge_step_of_an_abandoned_idea_is_never_claimed() {
        let mut w = idea_world();
        let (_, run_id, step_id) = pending_finish(&mut w, true);
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(step_doc(&w, &step_id)["status"], "queued");
        owner(&mut w, json!({"action": "abandon"})).unwrap();
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
        assert!(
            real_claim(&mut w).is_none(),
            "a stopped run's merge step is never claimed"
        );
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(idea_doc(&w)["followups"], 1, "nothing more is counted or queued");
    }

    // IDEAS-FIX-02 (2): two cards queued to land before either landed: each landing names the idea head recorded when
    // a worker claims it, so the second names the head the first left; while one landing is with a worker, the other
    // waits.
    #[test]
    fn a_landing_claimed_after_another_landed_names_the_head_it_left() {
        let mut w = idea_world();
        let first = reviewed_only(&mut w, "Login form");
        let second = reviewed_only(&mut w, "Login API");
        w.mv(&first, "done").unwrap();
        w.mv(&second, "done").unwrap();
        let queued: Vec<Value> = w.view.queued_steps().iter().map(|s| s.to_v1()).collect();
        assert_eq!(queued.len(), 2);
        assert!(queued.iter().all(|s| s[IDEA_HEAD_KEY].is_null()));
        let worker = json!({"id": "worker-2", "machine": "other", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1});
        w.view
            .put(&crate::entities::worker::Worker::from_v1(&worker).expect("worker"));
        let one = real_claim(&mut w).expect("the first landing");
        assert_eq!(one[IDEA_HEAD_KEY], Value::Null);
        assert!(real_claim_by(&mut w, "worker-2").is_none(), "one landing at a time");
        real_complete(&mut w, &one, landed_receipt()["merge"].clone()).expect("landed");
        assert_eq!(idea_doc(&w)["head"], json!(TESTED));
        let two = real_claim(&mut w).expect("the second landing");
        assert_ne!(two["id"], one["id"]);
        assert_eq!(two[IDEA_HEAD_KEY], json!(TESTED));
    }

    // IDEAS-FIX-02 (3): a dropped card brought back while the idea's pull request is open: the finish run stops (so
    // nothing merges the pull request before the card's change is tested and reviewed with the rest), the card lands
    // naming the idea head, and the finish card runs again.
    #[test]
    fn a_card_brought_back_stops_the_finish_run_lands_and_the_finish_card_runs_again() {
        let mut w = idea_world();
        let dropped = reviewed_only(&mut w, "Login API");
        set_idea(&mut w, json!({"dropped_card_ids": [dropped]}));
        let (finish_id, run_id, step_id) = pending_finish(&mut w, true);
        owner(&mut w, json!({"action": "retry", "card_id": dropped})).unwrap();
        assert_eq!(idea_doc(&w)["status"], "active");
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(step_doc(&w, &step_id)["status"], "succeeded", "no merge is queued");
        run_to_landing(&mut w, &dropped);
        let landing = w.view.queued_steps().into_iter().next().expect("the landing");
        assert!(!landing_held(&w.view, &landing));
        let job = real_claim(&mut w).expect("the landing");
        assert_eq!(
            (&job["id"], &job[IDEA_HEAD_KEY]),
            (&json!(landing.id()), &json!(TESTED))
        );
        w.finish(&doc_of(job), true, "Finished", landed_receipt());
        assert_eq!(idea_doc(&w)["status"], "finishing");
        assert_ne!(
            text(&w.card(&finish_id), "run_id"),
            Some(run_id.as_str()),
            "the finish card runs again"
        );
    }

    // IDEAS-FIX-02 (3): a re-plan of a stopped finish card stops its run, so nothing merges the pull request while the
    // rest is planned; while a worker holds the finish merge step the re-plan is refused until that ends.
    #[test]
    fn a_replan_waits_for_the_publication_and_stops_the_finish_run() {
        let mut w = idea_world();
        let (finish_id, run_id, step_id) = pending_finish(&mut w, true);
        set_idea(
            &mut w,
            json!({"status": "needs_owner", "stopped": {"card_id": finish_id, "title": "Finish", "finish": true,
                "because": BECAUSE_NOT_MERGED}}),
        );
        w.patch(crate::entities::step::KIND, &step_id, json!({"status": "running"}));
        let refused = owner(&mut w, json!({"action": "replan"}));
        assert!(
            matches!(&refused, Err(Rejection::Conflict(m)) if m.contains("being published")),
            "{refused:?}"
        );
        w.patch(crate::entities::step::KIND, &step_id, json!({"status": "succeeded"}));
        // The brainstorm's own run, which the re-plan asks again.
        w.patch(
            crate::entities::run::KIND,
            "run-brain",
            json!({"id": "run-brain", "project": "demo", "kind": "brainstorm", "execution_mode": "brainstorm",
                "brainstorm_id": "draft-1", "status": "brainstorm_ready", "brain_harness": "codex", "cycle": 0,
                "completion_action": "verify", "terminal_permissions": {"merge": false, "deploy": false}}),
        );
        w.patch(
            DRAFT,
            "draft-1",
            json!({"brain_run_id": "run-brain", "brain_harness": "codex",
                "messages": [{"id": "m1", "role": "user", "text": "Add login", "created_at": "t"}]}),
        );
        owner(&mut w, json!({"action": "replan"})).unwrap();
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
        assert_eq!(idea_doc(&w)["replanning"], json!(true));
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(
            step_doc(&w, &step_id)["status"],
            "succeeded",
            "nothing merges while the idea is re-planned"
        );
    }

    // IDEAS-FIX-02 (6): a stopped finish card is retried, re-planned or the idea abandoned, never finished without:
    // the attention item offers exactly that (no re-plan for the idea of one card made on its own), and the
    // controller's refusals name only what is possible.
    #[test]
    fn a_stopped_finish_card_offers_retry_replan_and_abandon() {
        let mut w = idea_world();
        let (finish_id, run_id, _) = pending_finish(&mut w, false);
        w.patch(crate::entities::run::KIND, &run_id, json!({"status": "blocked"}));
        w.tick();
        let actions = |w: &World| -> Vec<String> {
            let draft = w.doc(&DRAFT, "draft-1");
            let shown = crate::brainstorm::public(&crate::evidence_q::Live, &w.view, &w.config, w.now, &draft)
                .expect("public draft");
            assert_eq!(shown["attention"]["card_id"], json!(finish_id));
            shown["attention"]["actions"]
                .as_array()
                .expect("actions")
                .iter()
                .filter_map(|a| a["id"].as_str().map(str::to_string))
                .collect()
        };
        assert_eq!(actions(&w), ["retry", "replan", "abandon"]);
        let refused = owner(&mut w, json!({"action": "finish_without"}));
        assert_eq!(
            refused.err(),
            Some(Rejection::Conflict(crate::brainstorm::FINISH_STOPPED.into()))
        );
        w.patch(
            DRAFT,
            "draft-1",
            json!({"origin": {"source": "card", "card_id": "card-x"}}),
        );
        assert_eq!(actions(&w), ["retry", "abandon"]);
        for action in ["finish_without", "replan"] {
            let refused = owner(&mut w, json!({"action": action}));
            assert_eq!(
                refused.err(),
                Some(Rejection::Conflict(crate::brainstorm::FINISH_STOPPED_ONE_CARD.into())),
                "{action}"
            );
        }
    }

    // IDEAS-FIX-02 (nits): every restart of the finish card counts its follow-ups from zero, and a finish card whose
    // pull request waits for auto-merge but keeps finishing without merging asks the owner after its last restart.
    #[test]
    fn restarts_count_follow_ups_again_and_the_last_one_asks_the_owner() {
        let mut w = idea_world();
        let (_, run_id, step_id) = pending_finish(&mut w, false);
        set_idea(&mut w, json!({"followups": 3}));
        w.run(|fake, ctx| {
            let mut work = Work::new(ctx);
            destination_moved(fake, &mut work, &run_id, &step_id)?;
            Ok(work.finish())
        })
        .unwrap();
        assert_eq!(idea_doc(&w)["followups"], json!(0));

        let mut w = idea_world();
        let (_, run_id, _) = pending_finish(&mut w, false);
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        assert_eq!(w.run_doc(&run_id)["status"], "completed");
        set_idea(&mut w, json!({"pr_auto_merge": true, "restarts": RESTART_LIMIT}));
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "passed"}));
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["stopped"]["because"]),
            (&json!("needs_owner"), &json!(BECAUSE_NOT_MERGED))
        );
        // While more cards land, a completed finish card is not started again.
        set_idea(&mut w, json!({"status": "active", "restarts": 0, "stopped": null}));
        observe_pr(&mut w, json!({"number": 7, "state": "open", "checks": "failed"}));
        assert_eq!(idea_doc(&w)["status"], "active");
    }

    // --- IDEAS-FIX-03 --------------------------------------------------------------------------------------------

    /// The worker's failed merge through the real completion: the enrolled merge command failed with `summary`, and
    /// `data` (beside the command and the tested source) is what it reported.
    fn real_fail(w: &mut World, job: &Value, error: &str, summary: &str, data: Value) -> Result<Decision, Rejection> {
        let mut reported = json!({"commands": [{"argv": ["/trusted/merge-helper"], "returncode": 1, "error": error}],
            "git": {"base_commit": TESTED, "head": TESTED}});
        for (k, v) in data.as_object().cloned().unwrap_or_default() {
            reported[k] = v;
        }
        let body = json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": false,
            "summary": format!("Merge command 1 failed.\n{summary}"), "error": error, "data": reported}});
        let body = body.as_object().cloned().expect("body");
        let worker = job["worker_id"].as_str().unwrap_or("worker").to_string();
        w.run(|_, ctx| crate::complete::complete(ctx, &worker, &body))
    }

    /// A card brought back into the idea runs again up to its landing, which is queued.
    fn run_to_landing(w: &mut World, id: &str) {
        w.plan("claude");
        w.mv(id, "implement").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "Finished", json!({}));
        w.mv(id, "test").unwrap();
        let job = w.claim().unwrap();
        w.finish(
            &job,
            true,
            "Finished",
            json!({"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}),
        );
        w.mv(id, "review").unwrap();
        let job = w.claim().unwrap();
        w.finish(&job, true, "{\"approved\":true,\"summary\":\"Reviewed\"}", json!({}));
        w.mv(id, "done").unwrap();
    }

    // IDEAS-FIX-03 (1): under the slot scheduler a landing the idea holds back (another landing of the idea is with a
    // worker) takes no landing slot and says why.
    #[test]
    fn a_held_landing_takes_no_slot_and_says_why() {
        let mut w = idea_world();
        let first = reviewed_only(&mut w, "Login form");
        let second = reviewed_only(&mut w, "Login API");
        w.mv(&first, "done").unwrap();
        w.mv(&second, "done").unwrap();
        let one = real_claim(&mut w).expect("the first landing");
        let landing = w.view.queued_steps().into_iter().next().expect("the held landing");
        assert_ne!(json!(landing.id()), one["id"]);
        let worker = json!({"id": "worker-2", "machine": "other", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 1});
        w.view
            .put(&crate::entities::worker::Worker::from_v1(&worker).expect("worker"));
        w.advance(1);
        w.view.seen.insert("worker".to_string(), w.now);
        w.view.seen.insert("worker-2".to_string(), w.now);
        w.flags.set(kordlet_types::Flag::Slots, true);
        let (assigned, explained) = crate::sched::lanes::schedule(
            &w.view,
            w.now,
            &w.config,
            &w.flags,
            &crate::sched::lanes::Policy::default(),
        );
        assert!(!assigned.iter().any(|a| a.step_id == landing.id()), "{assigned:?}");
        let held = explained
            .iter()
            .find(|e| e.step_id == landing.id())
            .expect("the held landing says why");
        assert_eq!(held.code, "queued.idea_landing");
        assert!(
            held.detail.contains(BRANCH) && held.detail.contains("another card's landing"),
            "{}",
            held.detail
        );
    }

    // IDEAS-FIX-03 (2): a finish publication that stopped after it opened the idea's pull request records it from what
    // the worker showed, through the real completion and failure routing, so the controller follows it; a moved
    // target restarts the finish card with the pull request known. A publication running when the owner abandoned
    // the idea that then fails stops its run and queues nothing.
    #[test]
    fn a_stopped_finish_publication_records_its_pull_request() {
        let shown = json!({"pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7", "state": "open",
            "source_branch": BRANCH, "target_branch": "main", "verified_via": "github_api"});
        let mut w = idea_world();
        let (_, run_id) = finish_merge_queued(&mut w, true);
        let job = real_claim(&mut w).expect("the finish merge step");
        real_fail(
            &mut w,
            &job,
            "command_failed",
            "Pull request source or destination changed",
            json!({PULL_REQUEST_DATA_KEY: shown}),
        )
        .expect("the failure is taken");
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["pr"]["number"], &idea["pr"]["state"]),
            (&json!(7), &json!("open"))
        );
        assert!(idea["pr"].get("auto_merge").is_none());
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
        assert!(watched(&w.view, &w.config).iter().any(|watch| watch.number == 7));

        // The destination moved: the finish card starts again, the pull request recorded.
        let mut w = idea_world();
        let (finish_id, run_id) = finish_merge_queued(&mut w, true);
        let job = real_claim(&mut w).expect("the finish merge step");
        let step_id = job["id"].as_str().unwrap().to_string();
        let moved = json!({"ok": false, "summary": "main moved on", "error": "destination_changed",
            "data": {"destination": {"target_branch": "main", "target_head": "d".repeat(40),
                "observed_at": crate::lease::v1_time(w.now), "verified_via": "github_api"},
                PULL_REQUEST_DATA_KEY: shown}});
        w.patch(
            crate::entities::step::KIND,
            &step_id,
            json!({"status": "failed", "result": moved}),
        );
        w.run(|_, ctx| {
            let run = ctx.view.run(&run_id).expect("run");
            let step = ctx.view.step(&step_id).expect("step");
            let events = crate::destination::handle_moved(ctx, &run, &step, None, false)?;
            Ok(Decision::events(events))
        })
        .unwrap();
        let idea = idea_doc(&w);
        assert_eq!(
            (&idea["status"], &idea["pr"]["number"]),
            (&json!("finishing"), &json!(7))
        );
        assert_ne!(text(&w.card(&finish_id), "run_id"), Some(run_id.as_str()));

        // A publication a worker holds when the owner abandons the idea fails: the run stops, nothing is queued.
        let mut w = idea_world();
        let (_, run_id) = finish_merge_queued(&mut w, true);
        let job = real_claim(&mut w).expect("the finish merge step");
        let step_id = job["id"].as_str().unwrap().to_string();
        owner(&mut w, json!({"action": "abandon"})).unwrap();
        real_fail(
            &mut w,
            &job,
            "command_failed",
            "Pull request source or destination changed",
            json!({}),
        )
        .expect("the failure is taken");
        assert_ne!(step_doc(&w, &step_id)["status"], "queued");
        assert_eq!(w.run_doc(&run_id)["status"], "blocked");
        assert!(real_claim(&mut w).is_none());
    }
}
