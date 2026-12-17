//! Ideas: one branch and one pull request per brainstorm plan (`docs/v2/ideas.md`).
//!
//! An idea is the `idea` object of the brainstorm draft whose plan the owner added to To do in the `idea_branch`
//! publish mode. Every card of the plan carries `idea_id` (the draft id), targets the idea branch and merges into it.
//! This module holds what the rest of the domain reads about ideas:
//!
//! - the project and draft settings (`publication.mode`, `branch_prefix`, `pr_auto_merge`, `auto_fix`, `subagents`)
//!   and their defaults;
//! - the branch name of a new idea;
//! - which branches are live idea branches of a project. [`overlay`] adds them to every effective project policy
//!   ([`crate::config::effective_projects`]) under [`PROJECT_IDEAS_KEY`], so the pure checks that take a project
//!   (source selection, merge destinations, direct pushes) accept an idea branch exactly while its idea is live;
//! - when a card of an idea stopped for good ([`stopped`]), which the board tick turns into `needs_owner` ([`watch`]);
//! - the short summary a card shows of its idea ([`card_summary`]).

use std::collections::{BTreeMap, BTreeSet};

use kordlet_types::{IndexArg, TsUs};
use serde_json::{Map, Value, json};

use crate::board::card::{Doc, Work, doc_of, now_text, raw_in, text, truthy_at};
use crate::entities::run::truthy;
use crate::view::View;

/// The draft key that holds the idea.
pub const IDEA_KEY: &str = "idea";
/// The card key naming the draft whose idea the card belongs to.
pub const IDEA_ID_KEY: &str = "idea_id";
/// The derived key of an effective project policy: its live idea branches, `{branch: {draft_id, target_branch, head,
/// status}}`. Present only when the project has a live idea; never stored.
pub const PROJECT_IDEAS_KEY: &str = "idea_branches";
/// The brainstorm index of drafts whose idea is live.
pub const LIVE_INDEX: &str = "brainstorm_live_idea";
/// The prefix of an idea branch when the project names none.
pub const DEFAULT_PREFIX: &str = "kordlet/";
/// The publish mode of ideas, for a project (`publication.mode`) and a draft (`publish_mode`).
pub const IDEA_MODE: &str = "idea_branch";
/// A draft's publish mode that follows the project's own per-card publication.
pub const PER_CARD: &str = "per_card";
/// A draft's publish mode that publishes nothing.
pub const VERIFY: &str = "verify";
/// A draft's publish modes.
pub const PUBLISH_MODES: [&str; 3] = [IDEA_MODE, PER_CARD, VERIFY];
/// The longest slug of an idea branch.
pub const SLUG_LIMIT: usize = 48;
/// The longest contracts text of a plan.
pub const CONTRACTS_LIMIT: usize = 8000;
/// The approval kind of `pr_auto_merge` asked for by anyone but the owner.
pub const PR_AUTO_MERGE_APPROVAL: &str = "idea_pr_auto_merge";
/// How long such an approval stays pending.
pub const PR_AUTO_MERGE_TTL_S: i64 = 7 * 86_400;
/// The draft key of a `pr_auto_merge` request that waits for the owner: `{approval_id, requested_by, requested_at}`.
pub const PENDING_KEY: &str = "pr_auto_merge_pending";
/// The idea key naming the card that stopped while the idea needs the owner: `{card_id, title, because, at}`.
pub const STOPPED_KEY: &str = "stopped";
/// The `because` of a card in Trash, a cancelled card and one that stopped with no automatic recovery left.
pub const STOPPED_REASONS: [&str; 3] = ["trash", "cancelled", "failed"];

/// Whether an idea of this status is live: its branch is accepted as a source and a merge destination.
pub fn live_status(status: &str) -> bool {
    !matches!(status, "closed" | "merged")
}

/// The idea of a draft.
pub fn idea_of(draft: &Doc) -> Option<&Doc> {
    draft.get(IDEA_KEY).and_then(Value::as_object)
}

/// Whether an idea names a branch and is live.
pub fn is_live(idea: &Doc) -> bool {
    text(idea, "branch").is_some_and(|b| !b.is_empty()) && live_status(text(idea, "status").unwrap_or_default())
}

/// The index key of a stored draft: `["live"]` while its idea is live.
pub fn live_key(doc: &Value) -> Vec<IndexArg> {
    let live = doc.get(IDEA_KEY).and_then(Value::as_object).is_some_and(is_live);
    if live { vec![IndexArg::from("live")] } else { Vec::new() }
}

/// The drafts whose idea is live.
pub fn live_drafts(view: &dyn View) -> Vec<Doc> {
    view.query(LIVE_INDEX, &[IndexArg::from("live")])
        .into_iter()
        .map(|d| doc_of(d.doc))
        .filter(|d| idea_of(d).is_some_and(is_live))
        .collect()
}

/// The live idea branches of every project: `project -> {branch: {draft_id, target_branch, head, status}}`.
pub fn project_ideas(view: &dyn View) -> BTreeMap<String, Map<String, Value>> {
    let mut out: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for draft in live_drafts(view) {
        let Some(idea) = idea_of(&draft) else { continue };
        let (Some(project), Some(branch)) = (text(&draft, "project"), text(idea, "branch")) else {
            continue;
        };
        out.entry(project.to_string()).or_default().insert(
            branch.to_string(),
            json!({"draft_id": draft.get("id").cloned().unwrap_or(Value::Null),
                "target_branch": idea.get("target_branch").cloned().unwrap_or(Value::Null),
                "head": idea.get("head").cloned().unwrap_or(Value::Null),
                "status": idea.get("status").cloned().unwrap_or(Value::Null)}),
        );
    }
    out
}

/// Adds [`PROJECT_IDEAS_KEY`] to every project policy that has a live idea.
pub fn overlay(view: &dyn View, projects: &mut BTreeMap<String, Value>) {
    for (project, branches) in project_ideas(view) {
        if let Some(Value::Object(policy)) = projects.get_mut(&project) {
            policy.insert(PROJECT_IDEAS_KEY.to_string(), Value::Object(branches));
        }
    }
}

/// The live idea of `branch` in an effective project policy, `{draft_id, target_branch, head, status}`.
pub fn idea_branch<'p>(project: &'p Doc, branch: &str) -> Option<&'p Doc> {
    project
        .get(PROJECT_IDEAS_KEY)
        .and_then(|ideas| ideas.get(branch))
        .and_then(Value::as_object)
}

/// Whether `branch` is a live idea branch of the project: it has the idea branch shape
/// ([`kordlet_types::link::idea_branch_ok`]) and is never the project's default branch.
pub fn is_idea_branch(project: &Doc, branch: &str) -> bool {
    kordlet_types::link::idea_branch_ok(branch)
        && text(project, "default_branch") != Some(branch)
        && idea_branch(project, branch).is_some()
}

/// [`is_idea_branch`] for a project and a branch held as JSON values.
pub fn is_idea_branch_value(project: &Value, branch: &Value) -> bool {
    match (project.as_object(), branch.as_str()) {
        (Some(project), Some(branch)) => is_idea_branch(project, branch),
        _ => false,
    }
}

/// The branch a run that targets the live idea branch `branch` starts from: the idea branch once it has a head,
/// before that the idea's target branch. `None` when `branch` is no live idea branch of the project.
pub fn source_branch(project: &Doc, branch: &str) -> Option<String> {
    if !is_idea_branch(project, branch) {
        return None;
    }
    let idea = idea_branch(project, branch)?;
    if text(idea, "head").is_some_and(|h| !h.is_empty()) {
        return Some(branch.to_string());
    }
    text(idea, "target_branch")
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Whether `branch` is the branch of a live idea of `project` (helpers that hold a view rather than a policy).
pub fn live_idea_branch(view: &dyn View, project: &str, branch: &str) -> bool {
    project_ideas(view)
        .get(project)
        .is_some_and(|branches| branches.contains_key(branch))
}

/// The stored draft of a card's idea.
pub fn draft_of_card(view: &dyn View, card: &Doc) -> Option<Doc> {
    let id = text(card, IDEA_ID_KEY).filter(|id| !id.is_empty())?;
    view.entity(crate::entities::brainstorm::KIND, id).map(doc_of)
}

/// A card's idea with its draft id.
pub fn idea_of_card(view: &dyn View, card: &Doc) -> Option<(String, Doc)> {
    let draft = draft_of_card(view, card)?;
    let idea = idea_of(&draft)?.clone();
    Some((text(&draft, "id").unwrap_or_default().to_string(), idea))
}

// --- settings -----------------------------------------------------------------------------------------------------

fn publication(project: &Value) -> Option<&Map<String, Value>> {
    project.get("publication").and_then(Value::as_object)
}

fn flag(project: &Value, key: &str) -> Option<bool> {
    publication(project).and_then(|p| p.get(key)).and_then(Value::as_bool)
}

/// A project's publish mode: `idea_branch`, `auto_merge`, `manual_merge` or `verify`. A project that never chose one
/// reads as its merge fields say.
pub fn project_mode(project: &Value) -> &'static str {
    match publication(project).and_then(|p| p.get("mode")).and_then(Value::as_str) {
        Some("idea_branch") => IDEA_MODE,
        Some("auto_merge") => "auto_merge",
        Some("manual_merge") => "manual_merge",
        Some("verify") => VERIFY,
        _ if project.get("completion_action").and_then(Value::as_str) == Some("verify")
            || !project.get("merge_enabled").is_some_and(truthy) =>
        {
            VERIFY
        }
        _ if project.get("auto_merge").is_some_and(truthy) => "auto_merge",
        _ => "manual_merge",
    }
}

/// The publish mode a new draft of the project starts with.
pub fn default_publish_mode(project: &Value) -> &'static str {
    match project_mode(project) {
        IDEA_MODE => IDEA_MODE,
        VERIFY => VERIFY,
        _ => PER_CARD,
    }
}

/// Whether the project can merge: merging is enrolled with commands and a policy that allows it, and finished work
/// merges (or deploys).
pub fn can_merge(project: &Value) -> bool {
    project.get("merge_enabled").is_some_and(truthy)
        && project.get("merge_commands").is_some_and(truthy)
        && project.get("merge_policy").and_then(Value::as_str) != Some("never")
        && matches!(
            project.get("completion_action").and_then(Value::as_str),
            None | Some("merge" | "deploy")
        )
}

/// The prefix of the project's idea branches.
pub fn prefix(project: &Value) -> String {
    publication(project)
        .and_then(|p| p.get("branch_prefix"))
        .and_then(Value::as_str)
        .filter(|p| check_prefix(p).is_ok())
        .unwrap_or(DEFAULT_PREFIX)
        .to_string()
}

/// Whether the project merges an idea's pull request once its checks pass (default off).
pub fn pr_auto_merge(project: &Value) -> bool {
    flag(project, "pr_auto_merge").unwrap_or(false)
}

/// Whether a card published on its own (not into an idea branch) merges into its target without the owner. In an
/// `idea_branch` project that is the card's effective `pr_auto_merge`: its draft's when the draft set one (only the
/// owner can), else the project's; otherwise the card waits for the owner's merge as in `manual_merge`. Any other
/// project merges on its own exactly when its `auto_merge` is on.
pub fn per_card_auto_merge(project: &Value, draft: Option<&Value>) -> bool {
    if project_mode(project) != IDEA_MODE {
        return project.get("auto_merge").is_some_and(truthy);
    }
    draft
        .and_then(|d| d.get("pr_auto_merge"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| pr_auto_merge(project))
}

/// [`per_card_auto_merge`] for a card: its own `pr_auto_merge` when it carries one, else that of the brainstorm draft
/// it came from (`origin.draft_id`).
pub fn card_auto_merge(view: &dyn View, project: &Value, card: &Doc) -> bool {
    if project_mode(project) == IDEA_MODE
        && let Some(own) = card.get("pr_auto_merge").and_then(Value::as_bool)
    {
        return own;
    }
    let draft = card
        .get("origin")
        .and_then(|o| o.get("draft_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .and_then(|id| view.entity(crate::entities::brainstorm::KIND, id));
    per_card_auto_merge(project, draft.as_ref())
}

/// Whether the project repairs the failing checks of a pull request (`ci_autofix`, default on).
pub fn ci_autofix(project: &Value) -> bool {
    project.get("ci_autofix").and_then(Value::as_bool).unwrap_or(true)
}

/// Whether the project lets every step use its harness's subagents, when it says (`publication.subagents`, else a
/// top-level `subagents`). `None` means the default, on.
pub fn subagents(project: &Value) -> Option<bool> {
    flag(project, "subagents").or_else(|| project.get("subagents").and_then(Value::as_bool))
}

/// A branch prefix, by the one rule the controller and the worker share ([`kordlet_types::link::idea_prefix_ok`]):
/// lowercase letters, digits and `._-/`, 1–32 characters, ending with `/`, without an empty segment, `..`, a segment
/// that starts with `.` or `-` or ends with `.lock`, and never `refs/` or the runs' own `codex/kordlet/`.
pub fn check_prefix(prefix: &str) -> Result<String, String> {
    if kordlet_types::link::idea_prefix_ok(prefix) {
        return Ok(prefix.to_string());
    }
    if prefix.starts_with("codex/kordlet/") {
        return Err("A branch prefix may not be codex/kordlet/: those are the runs' own branches".to_string());
    }
    Err("A branch prefix is 1–32 lowercase letters, digits and ._-/ ending with /".to_string())
}

/// The slug of a plan title: its lowercase ASCII words joined by `-`, at most [`SLUG_LIMIT`] characters; `idea` when
/// the title has no ASCII word.
pub fn slug(title: &str) -> String {
    let lower = title.to_ascii_lowercase();
    let words = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty());
    let mut out = String::new();
    for word in words {
        let extra = if out.is_empty() { word.len() } else { word.len() + 1 };
        if out.len() + extra > SLUG_LIMIT {
            if out.is_empty() {
                out.push_str(&word[..SLUG_LIMIT]);
            }
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(word);
    }
    if out.is_empty() { "idea".to_string() } else { out }
}

/// The branch of a new idea: `<prefix><slug>`, with `-2`, `-3`, … when `taken` already has it.
pub fn branch_for(prefix: &str, title: &str, taken: &BTreeSet<String>) -> String {
    let base = format!("{prefix}{}", slug(title));
    if !taken.contains(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken.contains(name))
        .unwrap_or(base)
}

/// The branches the live ideas of `project` hold, pushed or not.
pub fn idea_branch_names(view: &dyn View, project: &str) -> BTreeSet<String> {
    project_ideas(view)
        .remove(project)
        .map(|b| b.keys().cloned().collect())
        .unwrap_or_default()
}

/// The branch names a new idea of `project` must not take: those of its live ideas, those its runs publish from
/// (`publication_branch`, and the names GitHub showed to hold other work), which share the `kordlet/` names, and
/// those of its reported GitHub branch list (`github:<project>`, however old).
pub fn taken_branches(view: &dyn View, project: &str) -> BTreeSet<String> {
    let mut taken = idea_branch_names(view, project);
    for run in view.query("run_project", &[IndexArg::from(project)]) {
        if let Some(name) = run
            .doc
            .get(crate::publication::state::PUBLICATION_BRANCH_KEY)
            .and_then(Value::as_str)
        {
            taken.insert(name.to_string());
        }
        let occupied = run
            .doc
            .get(crate::board::lanes::OCCUPIED_BRANCHES_KEY)
            .and_then(Value::as_array);
        taken.extend(
            occupied
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string),
        );
    }
    if let Some(Value::Object(report)) = view.setting(&format!("github:{project}")) {
        for row in report.get("branches").and_then(Value::as_array).into_iter().flatten() {
            if let Some(name) = row.get("name").and_then(Value::as_str) {
                taken.insert(name.to_string());
            }
        }
    }
    taken
}

/// Whether a step of `run` may use its harness's subagents, when the idea of the run's card, the brainstorm that made
/// the card (`origin.draft_id`, idea or not) or the run's own brainstorm, or the project says: the idea's
/// `subagents`, else the draft's, else the project's. `None` means the default, on.
pub fn step_subagents(view: &dyn View, project: &Value, run: &Map<String, Value>) -> Option<bool> {
    let card = run
        .get("card_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .and_then(|id| view.card(id))
        .map(|c| doc_of(c.to_v1()));
    if let Some((_, idea)) = card.as_ref().and_then(|c| idea_of_card(view, c))
        && let Some(flag) = idea.get("subagents").and_then(Value::as_bool)
    {
        return Some(flag);
    }
    // The brainstorm a card came from: every card a plan made carries it in `origin.draft_id`; a brainstorm's own
    // run names it in `brainstorm_id`.
    let made_by = card
        .as_ref()
        .and_then(|c| c.get("origin"))
        .and_then(|o| o.get("draft_id"))
        .and_then(Value::as_str);
    let draft = made_by
        .or_else(|| run.get("brainstorm_id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .and_then(|id| view.entity(crate::entities::brainstorm::KIND, id));
    if let Some(flag) = draft.as_ref().and_then(|d| d.get("subagents")).and_then(Value::as_bool) {
        return Some(flag);
    }
    subagents(project)
}

// --- progress -----------------------------------------------------------------------------------------------------

/// The ids in one of the idea's lists (`card_ids`, `dropped_card_ids`).
pub fn list(idea: &Doc, key: &str) -> Vec<String> {
    idea.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// The cards of an idea that count: every card but the dropped ones.
pub fn counted_cards(idea: &Doc) -> Vec<String> {
    let dropped: BTreeSet<&str> = idea
        .get("dropped_card_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    idea.get("card_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| !dropped.contains(id))
        .map(str::to_string)
        .collect()
}

/// How many of an idea's counted cards are done, and how many there are.
pub fn progress(view: &dyn View, idea: &Doc) -> (usize, usize) {
    let cards = counted_cards(idea);
    let landed = cards
        .iter()
        .filter(|id| {
            view.card(id)
                .is_some_and(|c| c.lane.get().map(String::as_str) == Some("done"))
        })
        .count();
    (landed, cards.len())
}

/// The short summary of a card's idea: `{draft_id, branch, target_branch, status, landed, total, pr}`.
pub fn card_summary(view: &dyn View, card: &Doc) -> Option<Value> {
    let (draft_id, idea) = idea_of_card(view, card)?;
    let (landed, total) = progress(view, &idea);
    Some(
        json!({"draft_id": draft_id, "branch": idea.get("branch").cloned().unwrap_or(Value::Null),
        "target_branch": idea.get("target_branch").cloned().unwrap_or(Value::Null),
        "status": idea.get("status").cloned().unwrap_or(Value::Null), "landed": landed, "total": total,
        "pr": idea.get("pr").cloned().unwrap_or(Value::Null)}),
    )
}

// --- a card that stopped --------------------------------------------------------------------------------------------

/// Why a card of an idea will not go on without the owner: `trash` (in Trash), `cancelled` (its run was cancelled and
/// it is not done) or `failed` (its run failed, is blocked or parked for the owner, with no step queued or running and
/// no linked recovery run going). `None` while it is running, waiting (a parked run whose wait clears without the
/// owner), done or not started.
pub fn stopped(view: &dyn View, card: &Doc) -> Option<&'static str> {
    if truthy_at(card, "deleted_at") {
        return Some("trash");
    }
    if text(card, "lane") == Some("done") {
        return None;
    }
    let run_id = text(card, "run_id").filter(|id| !id.is_empty())?;
    let run = view.run(run_id)?;
    let status = run.status().map(|s| s.as_str()).unwrap_or_default();
    match status {
        "cancelled" => Some("cancelled"),
        "failed" | "blocked" | "parked" => {
            let active = |status: Option<&str>| matches!(status, Some("queued" | "running"));
            if view
                .steps_of_run(run_id)
                .iter()
                .any(|s| active(s.to_v1().get("status").and_then(Value::as_str)))
            {
                return None;
            }
            // IDEAS-FIX-05: a parked run (`WaitsStops`) whose wait clears without the owner (a timer, a poll, a
            // capacity change) goes on by itself.
            if status == "parked" && !waits_on_owner(view, run_id) {
                return None;
            }
            let card_id = text(card, "id").unwrap_or_default();
            // A linked run that is parked for the owner with nothing queued or running holds nothing up either.
            let going = |other: &crate::entities::run::Run| {
                other.status().map(|s| s.as_str()) != Some("parked")
                    || view
                        .steps_of_run(other.id())
                        .iter()
                        .any(|s| active(s.to_v1().get("status").and_then(Value::as_str)))
                    || !waits_on_owner(view, other.id())
            };
            let linked = view.nonterminal_runs().iter().any(|other| {
                let doc = other.to_v1();
                other.id() != run_id
                    && (doc.get("ci_recovery_root_run_id").and_then(Value::as_str) == Some(run_id)
                        || doc.get("card_id").and_then(Value::as_str) == Some(card_id))
                    && going(other)
            });
            (!linked).then_some("failed")
        }
        _ => None,
    }
}

/// IDEAS-FIX-05: whether a parked run waits for the owner: an open wait of it carries an owner stop or clears only by
/// the owner (an approval), or none is open, so nothing reopens it. A wait that clears without the owner (a timer, a
/// poll, a capacity change) does not.
pub(crate) fn waits_on_owner(view: &dyn View, run_id: &str) -> bool {
    let open: Vec<Value> = view
        .query(crate::entities::wait::RUN_INDEX, &[IndexArg::from(run_id)])
        .into_iter()
        .map(|d| d.doc)
        .filter(|w| w.get("status").and_then(Value::as_str) == Some("open"))
        .collect();
    open.is_empty()
        || open.iter().any(|w| {
            w.get("stop").is_some_and(|s| !s.is_null()) || w.get("clears_by").and_then(Value::as_str) == Some("owner")
        })
}

/// An idea's write: the draft with the idea replaced and `updated_at` now on both.
pub fn put_idea(events: &mut Vec<kordlet_types::NewEvent>, draft: &Doc, idea: Doc, now: TsUs) {
    let mut after = draft.clone();
    let mut idea = idea;
    idea.insert("updated_at".into(), json!(now_text(now)));
    after.insert(IDEA_KEY.into(), Value::Object(idea));
    crate::brainstorm::put_draft(events, Some(draft), &mut after, now);
}

/// `brainstorm.idea_changed` on the draft's run stream: `{draft_id, action, status, ...}`.
pub fn changed_event(draft: &Doc, action: &str, status: &str, more: Value) -> kordlet_types::NewEvent {
    let mut data = doc_of(
        json!({"draft_id": draft.get("id").cloned().unwrap_or(Value::Null), "action": action,
        "status": status}),
    );
    data.extend(doc_of(more));
    crate::board::card::event(
        "brainstorm.idea_changed",
        Value::Object(data),
        text(draft, "brain_run_id").filter(|r| !r.is_empty()),
    )
}

/// The board tick's pass over the active ideas: the first counted card of an idea that [`stopped`] moves the idea to
/// `needs_owner` with that card in [`STOPPED_KEY`], so the draft shows one attention item.
pub(crate) fn watch(work: &mut Work<'_, '_>) {
    let now = work.now();
    for draft in live_drafts(work.ctx.view) {
        let Some(idea) = idea_of(&draft) else { continue };
        let view = work.view();
        // A stopped card of an active idea, or the stopped finish card of one that is finishing or has its pull
        // request open.
        let found = match text(idea, "status") {
            Some("active") => counted_cards(idea).into_iter().find_map(|id| {
                let card = raw_in(&view, &id).ok()?;
                let title = card.get("title").cloned().unwrap_or(Value::Null);
                stopped(&view, &card).map(|because| (id, title, because, false))
            }),
            Some("finishing" | "pr_open") => {
                crate::idea_finish::finish_stopped(&view, idea).map(|(id, title, because)| (id, title, because, true))
            }
            _ => None,
        };
        drop(view);
        let Some((card_id, title, because, finish)) = found else {
            continue;
        };
        let mut after = idea.clone();
        after.insert("status".into(), json!("needs_owner"));
        let mut record = json!({"card_id": card_id, "title": title, "because": because, "at": now_text(now)});
        if finish {
            record["finish"] = json!(true);
        }
        after.insert(STOPPED_KEY.into(), record);
        let mut events = Vec::new();
        put_idea(&mut events, &draft, after, now);
        events.push(changed_event(
            &draft,
            "needs_owner",
            "needs_owner",
            json!({"card_id": card_id, "because": because}),
        ));
        work.extend(events);
    }
}

#[cfg(test)]
mod tests {
    use kordlet_types::Flags;
    use serde_json::json;

    use super::*;
    use crate::board::completion::fixtures::{Counter, NoKit, T0};
    use crate::command::run::ActionContext;
    use crate::config::Config;
    use crate::engine::{Ctx, Decision, Rejection};
    use crate::view::{MemView, fields_set};

    const DRAFT: &str = "brainstorm-1";

    struct World {
        view: MemView,
        config: Config,
        flags: Flags,
        entropy: Counter,
    }

    impl World {
        fn new() -> World {
            let config = json!({"projects": {"demo": {"github_repo": "owner/repo", "default_branch": "main",
                "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex", "completion_action": "merge",
                "merge_enabled": true, "merge_policy": "pull_request", "merge_commands": [["@adapter:github-merge"]],
                "merge_branches": ["main"], "source_sync": {"branches": ["main"], "default_branch": "main"},
                "publication": {"mode": "idea_branch"}, "authorization": "Isolated idea fixture"}}});
            let mut world = World {
                view: MemView::new(),
                config: Config::from_v1(&config),
                flags: Flags::none(),
                entropy: Counter(0),
            };
            world.put(
                crate::entities::run::KIND,
                "run-brain",
                json!({"id": "run-brain", "project": "demo", "kind": "brainstorm", "execution_mode": "brainstorm",
                    "brainstorm_id": DRAFT, "status": "brainstorm_ready", "brain_harness": "codex", "cycle": 0,
                    "completion_action": "verify", "terminal_permissions": {"merge": false, "deploy": false}}),
            );
            world.put(
                crate::entities::brainstorm::KIND,
                DRAFT,
                json!({"id": DRAFT, "project": "demo", "title": "Add CSV export", "brain_harness": "codex",
                    "autopilot": false, "ci_autofix": true, "target_branch": null, "revision": 1, "status": "ready",
                    "plan": {"summary": "Export and import", "contracts": "Rows are UTF-8 CSV with a header line.",
                        "tasks": [{"id": "export", "title": "Export", "prompt": "Write the export", "depends_on": [],
                            "acceptance_criteria": ["A file downloads"]},
                        {"id": "import", "title": "Import", "prompt": "Read the export back", "depends_on": ["export"],
                            "acceptance_criteria": []}]},
                    "brain_run_id": "run-brain", "active_job_id": null, "created_cards": [], "questions": [],
                    "answers": {}, "messages": [{"id": "m1", "role": "user", "text": "Add CSV export", "created_at": "t"}],
                    "created_at": "2026-01-01T00:00:00Z"}),
            );
            world
        }

        fn put(&mut self, kind: kordlet_types::EntityKind, id: &str, doc: Value) {
            self.view.apply_events(&[fields_set(kind, id, doc_of(doc), Vec::new())]);
        }

        fn decide(
            &mut self,
            f: impl FnOnce(&mut Ctx<'_>) -> Result<Decision, Rejection>,
        ) -> Result<Decision, Rejection> {
            let mut ctx = Ctx {
                view: &self.view,
                now: T0,
                config: &self.config,
                flags: &self.flags,
                prompts: &NoKit,
                entropy: &mut self.entropy,
            };
            let decision = f(&mut ctx)?;
            self.view.apply_events(&decision.events);
            Ok(decision)
        }

        fn draft(&self) -> Doc {
            doc_of(
                self.view
                    .entity(crate::entities::brainstorm::KIND, DRAFT)
                    .expect("the draft"),
            )
        }

        fn idea(&self) -> Doc {
            idea_of(&self.draft()).cloned().expect("an idea")
        }

        fn card(&self, id: &str) -> Doc {
            doc_of(self.view.card(id).expect("a card").to_v1())
        }

        fn project(&self) -> Doc {
            crate::board::card::project_policy(&self.view, &self.config, "demo").expect("enrolled")
        }

        fn commit(&mut self) -> Vec<String> {
            let body = doc_of(json!({"revision": 1, "idempotency_key": "commit"}));
            self.decide(|ctx| crate::brainstorm::commit(ctx, DRAFT, &body, &ActionContext::owner()))
                .expect("committed");
            counted_cards(&self.idea())
        }

        fn act(&mut self, body: Value, context: &ActionContext) -> Result<Decision, Rejection> {
            let body = doc_of(body);
            self.decide(|ctx| crate::brainstorm::idea(ctx, DRAFT, &body, context))
        }
    }

    fn brain() -> ActionContext {
        ActionContext {
            task: true,
            merge: false,
            deploy: false,
            owner: false,
            actor: "brain:planner".into(),
        }
    }

    // IDEAS-FIX-01 (9): the project setting, the controller and the worker share one rule for prefixes and branch
    // names: a prefix the worker would refuse is refused when set, and a branch of another shape is no idea branch.
    #[test]
    fn prefixes_and_idea_branches_follow_the_one_shape_rule() {
        let refused = check_prefix("codex/kordlet/").unwrap_err();
        assert!(refused.contains("codex/kordlet/"), "{refused}");
        for bad in ["-a/", "a/-b/", "a/.b/"] {
            assert!(check_prefix(bad).is_err(), "{bad}");
            assert!(!kordlet_types::link::idea_prefix_ok(bad), "{bad}");
        }
        let mut world = World::new();
        world.commit();
        let mut idea = world.idea();
        idea.insert("branch".into(), json!("codex/kordlet/add-csv-export"));
        let mut events = Vec::new();
        put_idea(&mut events, &world.draft(), idea, T0);
        world.view.apply_events(&events);
        assert!(!is_idea_branch(&world.project(), "codex/kordlet/add-csv-export"));
    }

    // IDEAS-FIX-01 (10): the subagents switch of a brainstorm holds for its cards in any publish mode, not only for
    // the cards of an idea.
    #[test]
    fn a_drafts_subagents_switch_holds_for_its_per_card_cards() {
        let mut world = World::new();
        world.put(
            crate::entities::brainstorm::KIND,
            DRAFT,
            json!({"subagents": false, "publish_mode": "per_card"}),
        );
        world.put(
            crate::entities::card::KIND,
            "card-p",
            json!({"id": "card-p", "project": "demo", "title": "Per card", "lane": "plan",
                "origin": {"source": "brainstorm", "draft_id": DRAFT}}),
        );
        let run = doc_of(json!({"id": "run-p", "card_id": "card-p", "project": "demo"}));
        let project = Value::Object(world.project());
        assert_eq!(step_subagents(&world.view, &project, &run), Some(false));
    }

    // IDEAS-FIX-01 (1): a new idea never takes a branch name a run of its project publishes from, pushed or not.
    #[test]
    fn an_idea_never_takes_a_runs_publication_branch() {
        let mut world = World::new();
        world.put(
            crate::entities::run::KIND,
            "run-pr",
            json!({"id": "run-pr", "project": "demo", "status": "verified",
                "publication_branch": "kordlet/add-csv-export"}),
        );
        assert!(taken_branches(&world.view, "demo").contains("kordlet/add-csv-export"));
        world.commit();
        assert_eq!(world.idea()["branch"], json!("kordlet/add-csv-export-2"));
    }

    #[test]
    fn branch_names_follow_the_title_and_never_repeat() {
        assert_eq!(slug("Add CSV export: v2!"), "add-csv-export-v2");
        assert_eq!(slug("Ünïcode only — ✓"), "n-code-only");
        assert_eq!(slug("!!!"), "idea");
        let long = slug(&"word ".repeat(30));
        assert!(long.len() <= SLUG_LIMIT && !long.ends_with('-'), "{long}");
        let mut taken = BTreeSet::new();
        assert_eq!(branch_for("kordlet/", "Add export", &taken), "kordlet/add-export");
        taken.insert("kordlet/add-export".to_string());
        taken.insert("kordlet/add-export-2".to_string());
        assert_eq!(branch_for("kordlet/", "Add export", &taken), "kordlet/add-export-3");
        for good in ["kordlet/", "team.a/ideas/", "x/", "a-b_c/"] {
            assert!(check_prefix(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "kordlet",
            "Kordlet/",
            "refs/heads/",
            "a//",
            "../",
            "a/../",
            ".x/",
            "-x/",
            "x.lock/",
            "a b/",
            &format!("{}/", "a".repeat(32)),
        ] {
            assert!(check_prefix(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_plan_in_idea_mode_becomes_one_idea_with_its_own_branch() {
        let mut world = World::new();
        let cards = world.commit();
        let idea = world.idea();
        assert_eq!(idea["branch"], json!("kordlet/add-csv-export"));
        assert_eq!(idea["target_branch"], json!("main"));
        assert_eq!(idea["prefix"], json!("kordlet/"));
        assert_eq!(idea["status"], json!("active"));
        assert_eq!(idea["head"], Value::Null);
        assert_eq!(idea["pr_auto_merge"], json!(false));
        assert_eq!(idea["ci_autofix"], json!(true));
        assert_eq!(idea["subagents"], json!(true));
        assert_eq!(cards.len(), 2);
        for id in &cards {
            let card = world.card(id);
            assert_eq!(card["target_branch"], json!("kordlet/add-csv-export"));
            assert_eq!(card["completion_action"], json!("merge"));
            assert_eq!(card[IDEA_ID_KEY], json!(DRAFT));
            assert_eq!(card["terminal_permissions"], json!({"merge": true, "deploy": true}));
            assert_eq!(
                card["approved_plan_task"]["contracts"],
                json!("Rows are UTF-8 CSV with a header line.")
            );
            assert!(
                text(&card, "description")
                    .unwrap_or_default()
                    .ends_with("\n\nContracts:\nRows are UTF-8 CSV with a header line.")
            );
            let shown = card_summary(&world.view, &card).expect("a summary");
            assert_eq!(shown["landed"], json!(0));
            assert_eq!(shown["total"], json!(2));
            assert_eq!(shown["branch"], json!("kordlet/add-csv-export"));
        }
        let public =
            crate::board::card::public_pure_on(&world.view, &world.config, T0, world.card(&cards[0])).expect("public");
        assert_eq!(public["idea"]["draft_id"], json!(DRAFT));
        // The draft shows its idea and the settings in force.
        let shown = crate::brainstorm::public(&crate::evidence_q::Live, &world.view, &world.config, T0, &world.draft())
            .expect("public draft");
        assert_eq!(shown["publish_mode"], json!("idea_branch"));
        assert_eq!(shown["idea"]["total"], json!(2));
        assert_eq!(shown["attention"], Value::Null);
        // A second idea of the same title, and a branch GitHub already has, take the next free names.
        let mut taken = taken_branches(&world.view, "demo");
        assert!(taken.contains("kordlet/add-csv-export"));
        world.view.apply_events(&[crate::entities::settings::put(
            "github:demo",
            json!({"repo": "owner/repo", "branches": [{"name": "kordlet/add-csv-export-2", "protected": false}]}),
        )]);
        taken = taken_branches(&world.view, "demo");
        assert_eq!(
            branch_for("kordlet/", "Add CSV export", &taken),
            "kordlet/add-csv-export-3"
        );
    }

    #[test]
    fn a_live_idea_branch_is_a_source_and_a_destination_only_of_its_project() {
        let mut world = World::new();
        world.commit();
        let branch = "kordlet/add-csv-export";
        let project = world.project();
        let policy = Value::Object(project.clone());
        assert!(is_idea_branch(&project, branch));
        assert!(!is_idea_branch(&project, "main"));
        // Before the branch has a head a run starts from the idea's target branch, then from the idea branch.
        let run = doc_of(json!({"target_branch": branch}));
        let source = crate::pipeline::select_source(&policy, &run).expect("a source");
        assert_eq!(source, Some(json!({"github_repo": "owner/repo", "branch": "main"})));
        let mut idea = world.idea();
        idea.insert("head".into(), json!("b".repeat(40)));
        let mut events = Vec::new();
        put_idea(&mut events, &world.draft(), idea, T0);
        world.view.apply_events(&events);
        let policy = Value::Object(world.project());
        let source = crate::pipeline::select_source(&policy, &run).expect("a source");
        assert_eq!(source, Some(json!({"github_repo": "owner/repo", "branch": branch})));
        let context = json!({"github_repo": "owner/repo", "branch": branch});
        assert!(crate::pipeline::validate_source_context(&policy, &context).is_ok());
        assert!(crate::sched::workspace::validate_context(&policy, &context).is_ok());
        assert_eq!(
            crate::sched::workspace::select_source(&policy, &json!({"target_branch": branch})),
            Ok(context.clone())
        );
        // Direct pushes go into the idea branch whatever `direct_push` says, never into the default branch.
        assert!(crate::publication::authority::direct_push_allowed(&policy, branch));
        assert!(!crate::publication::authority::direct_push_allowed(&policy, "main"));
        assert!(crate::pipeline::direct_push_allowed(&policy, &json!(branch)));
        assert!(crate::ci_recovery::direct_push_allowed(&policy, &json!(branch)));
        // Another project never sees it, and once the idea is abandoned neither does this one.
        assert!(!live_idea_branch(&world.view, "other", branch));
        world
            .act(json!({"action": "abandon"}), &ActionContext::owner())
            .expect("abandoned");
        assert_eq!(world.idea()["status"], json!("closed"));
        let policy = Value::Object(world.project());
        assert!(policy.get(PROJECT_IDEAS_KEY).is_none());
        assert!(crate::pipeline::validate_source_context(&policy, &context).is_err());
        assert!(!crate::publication::authority::direct_push_allowed(&policy, branch));
        assert_eq!(
            world.act(json!({"action": "abandon"}), &ActionContext::owner()).err(),
            Some(Rejection::Conflict("This idea is already closed".into()))
        );
    }

    // IDEAS-FIX-04 (2): a card whose run stopped waits for the owner also while a linked task of it (bringing it up
    // to date) is parked with nothing queued or running; one that is still going holds the card up.
    #[test]
    fn a_parked_linked_task_does_not_hide_a_stopped_card() {
        let mut world = World::new();
        let first = world.commit()[0].clone();
        world.put(
            crate::entities::run::KIND,
            "run-1",
            json!({"id": "run-1", "project": "demo", "status": "blocked", "card_id": first, "cycle": 0}),
        );
        world.put(
            crate::entities::run::KIND,
            "run-2",
            json!({"id": "run-2", "project": "demo", "status": "parked", "card_id": "card-update", "cycle": 0,
                "ci_recovery_root_run_id": "run-1"}),
        );
        let mut card = world.card(&first);
        card.insert("run_id".into(), json!("run-1"));
        card.insert("lane".into(), json!("review"));
        world.put(crate::entities::card::KIND, &first, Value::Object(card));
        assert_eq!(stopped(&world.view, &world.card(&first)), Some("failed"));
        world.put(
            crate::entities::step::KIND,
            "job-2",
            json!({"id": "job-2", "run_id": "run-2", "project": "demo", "stage": "implement", "status": "queued"}),
        );
        assert_eq!(stopped(&world.view, &world.card(&first)), None);
    }

    // IDEAS-FIX-05 (2a): a parked run, the card's own or a linked task's, stops its card only while it waits for the
    // owner (an owner stop, an approval, or no open wait at all); one whose wait clears by a timer goes on by itself.
    #[test]
    fn a_run_parked_on_a_timer_does_not_stop_its_card() {
        let mut world = World::new();
        let first = world.commit()[0].clone();
        let wait = |world: &mut World, id: &str, run: &str, extra: Value| {
            let mut doc = json!({"id": id, "run_id": run, "status": "open", "kind": "timer", "clears_by": "timer",
                "stop": null});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                doc[k] = v;
            }
            world.put(crate::entities::wait::KIND, id, doc);
        };
        world.put(
            crate::entities::run::KIND,
            "run-1",
            json!({"id": "run-1", "project": "demo", "status": "parked", "card_id": first, "cycle": 0}),
        );
        let mut card = world.card(&first);
        card.insert("run_id".into(), json!("run-1"));
        card.insert("lane".into(), json!("review"));
        world.put(crate::entities::card::KIND, &first, Value::Object(card));
        // No open wait: nothing reopens it.
        assert_eq!(stopped(&world.view, &world.card(&first)), Some("failed"));
        wait(&mut world, "wait-1", "run-1", json!({}));
        assert_eq!(stopped(&world.view, &world.card(&first)), None);
        wait(
            &mut world,
            "wait-1",
            "run-1",
            json!({"clears_by": "owner", "kind": "approval"}),
        );
        assert_eq!(stopped(&world.view, &world.card(&first)), Some("failed"));
        wait(
            &mut world,
            "wait-1",
            "run-1",
            json!({"clears_by": "timer", "stop": {"class": "work_blocked"}}),
        );
        assert_eq!(stopped(&world.view, &world.card(&first)), Some("failed"));
        // The card's run blocked; a linked task parked on a timer is going.
        world.put(
            crate::entities::run::KIND,
            "run-1",
            json!({"id": "run-1", "project": "demo", "status": "blocked", "card_id": first, "cycle": 0}),
        );
        world.put(
            crate::entities::run::KIND,
            "run-2",
            json!({"id": "run-2", "project": "demo", "status": "parked", "card_id": "card-update", "cycle": 0,
                "ci_recovery_root_run_id": "run-1"}),
        );
        wait(&mut world, "wait-2", "run-2", json!({}));
        assert_eq!(stopped(&world.view, &world.card(&first)), None);
        wait(&mut world, "wait-2", "run-2", json!({"status": "cleared"}));
        assert_eq!(stopped(&world.view, &world.card(&first)), Some("failed"));
    }

    #[test]
    fn a_stopped_card_waits_for_the_owner_who_can_finish_without_it() {
        let mut world = World::new();
        let cards = world.commit();
        let (first, second) = (cards[0].clone(), cards[1].clone());
        assert_eq!(world.card(&second)["depends_on_cards"], json!([first]));
        world.put(
            crate::entities::run::KIND,
            "run-1",
            json!({"id": "run-1", "project": "demo", "status": "failed", "card_id": first, "cycle": 0}),
        );
        let mut card = world.card(&first);
        card.insert("run_id".into(), json!("run-1"));
        card.insert("lane".into(), json!("implement"));
        world.put(crate::entities::card::KIND, &first, Value::Object(card));
        assert_eq!(stopped(&world.view, &world.card(&first)), Some("failed"));
        world.decide(|ctx| Ok(crate::board::tick::tick(ctx))).expect("ticked");
        let idea = world.idea();
        assert_eq!(idea["status"], json!("needs_owner"));
        assert_eq!(idea[STOPPED_KEY]["card_id"], json!(first));
        assert_eq!(idea[STOPPED_KEY]["because"], json!("failed"));
        let shown = crate::brainstorm::public(&crate::evidence_q::Live, &world.view, &world.config, T0, &world.draft())
            .expect("public draft");
        let actions: Vec<&str> = shown["attention"]["actions"]
            .as_array()
            .expect("actions")
            .iter()
            .filter_map(|a| a["id"].as_str())
            .collect();
        assert_eq!(actions, ["retry", "finish_without", "replan"]);
        assert_eq!(
            shown["attention"]["actions"][1]["path"],
            json!(format!("/api/v1/brainstorms/{DRAFT}/idea"))
        );
        // Only the owner acts on it.
        assert!(matches!(
            world.act(json!({"action": "finish_without"}), &brain()),
            Err(Rejection::Forbidden(_))
        ));
        // An action that names another card than the one that stopped is refused.
        assert_eq!(
            world
                .act(
                    json!({"action": "finish_without", "card_id": second}),
                    &ActionContext::owner()
                )
                .err(),
            Some(Rejection::Conflict(
                "That card is not the one this idea is waiting on".into()
            ))
        );
        world
            .act(
                json!({"action": "finish_without", "card_id": first, "idempotency_key": "drop"}),
                &ActionContext::owner(),
            )
            .expect("finished without it");
        let idea = world.idea();
        assert_eq!(idea["status"], json!("active"));
        assert_eq!(idea["dropped_card_ids"], json!([first]));
        assert!(idea.get(STOPPED_KEY).is_none());
        assert_eq!(counted_cards(&idea), vec![second.clone()]);
        let dependent = world.card(&second);
        assert_eq!(dependent["depends_on_cards"], json!([]));
        assert_eq!(
            dependent[crate::board::deps::DROPPED][0]["because"],
            json!("dropped_from_idea")
        );
        // Nothing waits any more, so another tick leaves the idea active, and the settings stay editable.
        world.decide(|ctx| Ok(crate::board::tick::tick(ctx))).expect("ticked");
        assert_eq!(world.idea()["status"], json!("active"));
        world
            .act(json!({"ci_autofix": false}), &ActionContext::owner())
            .expect("settings");
        assert_eq!(world.idea()["ci_autofix"], json!(false));
        assert_eq!(
            world.act(json!({"action": "retry"}), &ActionContext::owner()).err(),
            Some(Rejection::Conflict("This idea is not waiting for you".into()))
        );
    }

    #[test]
    fn only_the_owner_turns_on_the_pull_request_auto_merge() {
        use crate::command::approval::{Cmd, handle};
        let mut world = World::new();
        let body = doc_of(json!({"pr_auto_merge": true, "subagents": false, "revision": 1, "idempotency_key": "ask"}));
        world
            .decide(|ctx| crate::brainstorm::update_as(&crate::evidence_q::Live, ctx, DRAFT, &body, &brain()))
            .expect("asked");
        let draft = world.draft();
        assert!(draft.get("pr_auto_merge").is_none(), "nothing is granted yet");
        assert_eq!(draft["subagents"], json!(false));
        let approval_id = draft[PENDING_KEY]["approval_id"]
            .as_str()
            .expect("an approval")
            .to_string();
        let approval = world
            .view
            .entity(crate::entities::approval::KIND, &approval_id)
            .expect("the approval");
        assert_eq!(approval["kind"], json!(PR_AUTO_MERGE_APPROVAL));
        assert_eq!(approval["status"], json!("pending"));
        // The owner approves: the decided approval is routed back to the draft.
        world
            .decide(|ctx| {
                handle(
                    ctx,
                    Cmd::Decide {
                        id: approval_id.clone(),
                        accepted: true,
                        principal: crate::approval::Principal::Owner(crate::approval::Channel::Web),
                        assertion: None,
                    },
                )
            })
            .expect("decided");
        let decided = world
            .decide(|ctx| crate::brainstorm::pr_auto_merge_decided(ctx, &approval_id))
            .expect("applied");
        assert!(!decided.events.is_empty());
        let draft = world.draft();
        assert_eq!(draft["pr_auto_merge"], json!(true));
        assert!(draft.get(PENDING_KEY).is_none());
        // The idea made from it keeps the draft's settings.
        let body = doc_of(json!({"revision": 2, "idempotency_key": "commit"}));
        world
            .decide(|ctx| crate::brainstorm::commit(ctx, DRAFT, &body, &ActionContext::owner()))
            .expect("committed");
        assert_eq!(world.idea()["pr_auto_merge"], json!(true));
        assert_eq!(world.idea()["subagents"], json!(false));
        // A step of the idea's cards is told not to use subagents.
        let card = world.card(&counted_cards(&world.idea())[0]);
        let run = doc_of(json!({"id": "run-1", "project": "demo", "card_id": card["id"]}));
        assert_eq!(
            step_subagents(&world.view, &Value::Object(world.project()), &run),
            Some(false)
        );
        assert_eq!(step_subagents(&world.view, &json!({}), &doc_of(json!({}))), None);
    }

    #[test]
    fn a_replanned_idea_keeps_its_branch_and_adds_the_new_cards() {
        let mut world = World::new();
        let cards = world.commit();
        let mut first = world.card(&cards[0]);
        first.insert("deleted_at".into(), json!("2026-01-02T00:00:00Z"));
        world.put(crate::entities::card::KIND, &cards[0], Value::Object(first));
        world.decide(|ctx| Ok(crate::board::tick::tick(ctx))).expect("ticked");
        assert_eq!(world.idea()[STOPPED_KEY]["because"], json!("trash"));
        world
            .act(json!({"action": "replan"}), &ActionContext::owner())
            .expect("reopened");
        let draft = world.draft();
        assert_eq!(draft["status"], json!("thinking"), "a new round plans the rest");
        let asked = draft["messages"].as_array().and_then(|m| m.last()).expect("a message");
        assert!(
            asked["text"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Re-plan the rest of this idea.")
        );
        let idea = world.idea();
        assert_eq!(idea["status"], json!("needs_owner"));
        assert_eq!(idea["replanning"], json!(true));
        assert_eq!(idea["dropped_card_ids"], json!([cards[0]]));
        let shown = crate::brainstorm::public(&crate::evidence_q::Live, &world.view, &world.config, T0, &world.draft())
            .expect("public draft");
        assert_ne!(shown["attention"]["title"], json!("A card of this idea needs you"));
        // The brain's new plan is added to the same idea.
        let mut ready = world.draft();
        ready.insert("status".into(), json!("ready"));
        ready.insert("active_job_id".into(), Value::Null);
        ready.insert(
            "plan".into(),
            json!({"summary": "The rest", "tasks": [{"id": "export2", "title": "Export again", "prompt": "Redo the export",
                "depends_on": [], "acceptance_criteria": []}]}),
        );
        let revision = ready["revision"].clone();
        world.put(crate::entities::brainstorm::KIND, DRAFT, Value::Object(ready));
        let body = doc_of(json!({"revision": revision, "idempotency_key": "again"}));
        world
            .decide(|ctx| crate::brainstorm::commit(ctx, DRAFT, &body, &ActionContext::owner()))
            .expect("committed again");
        let idea = world.idea();
        assert_eq!(idea["branch"], json!("kordlet/add-csv-export"));
        assert_eq!(idea["status"], json!("active"));
        assert!(idea.get("replanning").is_none());
        let counted = counted_cards(&idea);
        assert_eq!(counted.len(), 2);
        assert_eq!(counted[0], cards[1]);
        assert_eq!(
            world.card(&counted[1])["target_branch"],
            json!("kordlet/add-csv-export")
        );
        assert_eq!(world.draft()["created_cards"].as_array().map(Vec::len), Some(3));
    }

    #[test]
    fn contracts_are_bounded_and_kept_only_when_written() {
        let plan = |contracts: Value| {
            json!({"summary": "s", "contracts": contracts, "tasks": [{"id": "a", "title": "A", "prompt": "Do A",
                "depends_on": [], "acceptance_criteria": []}]})
        };
        let kept =
            crate::brainstorm::validate_plan(&plan(json!("Shared types live in types.rs")), "codex").expect("valid");
        assert_eq!(kept["contracts"], json!("Shared types live in types.rs"));
        let empty = crate::brainstorm::validate_plan(&plan(json!("  ")), "codex").expect("valid");
        assert!(empty.get("contracts").is_none());
        assert_eq!(
            crate::brainstorm::validate_plan(&plan(json!("x".repeat(CONTRACTS_LIMIT + 1))), "codex"),
            Err("Invalid plan contracts".into())
        );
        let schema = crate::brainstorm::response_schema();
        let plan_schema = &schema["properties"]["plan"]["anyOf"][0];
        assert_eq!(plan_schema["required"], json!(["summary", "contracts", "tasks"]));
        assert_eq!(
            plan_schema["properties"]["contracts"]["maxLength"],
            json!(CONTRACTS_LIMIT)
        );
        // Each publish mode tells the brain how its tasks ship.
        assert!(crate::brainstorm::task_shape(IDEA_MODE).contains("idea's shared branch"));
        assert!(crate::brainstorm::task_shape(PER_CARD).contains("merged on its own"));
        assert!(crate::brainstorm::task_shape(VERIFY).contains("nothing is published"));
    }
}
