//! The board tick: autopilot (`swarmhub/board.py:779-806`).
//!
//! Every pass looks at each card on autopilot and moves it one lane on, when the next lane is ready and, for a card
//! about to be planned, a worker that can take it is online. A card is looked at once in 30 s: the stamp v1 keeps in
//! memory is a volatile value here.

use kordlet_types::TsUs;
use serde_json::{Value, json};

use crate::board::card::{
    AUTO_CHECKED, Doc, Work, autopilot_cards, doc_of, plain_status, public_pure_on, text, truthy_at,
};
use crate::board::completion::{Live, Seams};
use crate::board::{card as board_card, lanes};
use crate::config::{Config, effective_projects};
use crate::engine::{Ctx, Decision, Rejection, VolatileOp};
use crate::entities::card as card_entity;
use crate::view::View;

/// v1's per-card throttle: 30 s.
pub const THROTTLE_US: i64 = 30 * TsUs::SECOND;

/// The lane a card in a given status moves to next (`board.py:785`).
fn next_lane(status: &str) -> Option<&'static str> {
    match status {
        "queued" => Some("plan"),
        "planned" => Some("implement"),
        "implemented" => Some("test"),
        "tested" => Some("review"),
        "verified" => Some("done"),
        _ => None,
    }
}

/// Whether some worker can take the card's planning step now (`board.py:789-793`): online, enabled, with spare
/// capacity, for this project and agent, and the pinned machine if the card is pinned to one.
fn a_worker_can_plan(view: &dyn View, config: &Config, now: TsUs, card: &Doc) -> bool {
    let project = text(card, "project").unwrap_or_default();
    let harness = card
        .get("assignee")
        .and_then(|a| a.get("harness"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let pinned = card
        .get("assignee")
        .and_then(|a| a.get("worker_id"))
        .filter(|v| crate::entities::run::truthy(v))
        .and_then(Value::as_str);
    let running = view.running_steps();
    view.workers().into_iter().any(|worker| {
        let worker = doc_of(worker.to_v1());
        let id = text(&worker, "id").unwrap_or_default();
        let node = view.node(id).map(|n| doc_of(n.to_v1())).unwrap_or_default();
        let enabled = node.get("enabled").is_none_or(crate::entities::run::truthy) && !truthy_at(&node, "revoked");
        let online = view
            .worker_seen(id)
            .is_some_and(|seen| now.since(seen) < config.fresh_seconds * TsUs::SECOND);
        let active = running
            .iter()
            .filter(|s| s.worker_id.get().map(String::as_str) == Some(id))
            .count() as i64;
        let registered = worker.get("capacity").and_then(Value::as_i64).unwrap_or(1);
        let capacity = crate::nodes::machine_limit(view, id).map_or(registered, |limit| registered.min(limit));
        let lists = |key: &str, wanted: &str| {
            worker
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(wanted)))
        };
        online
            && enabled
            && active < capacity
            && lists("projects", project)
            && lists("harnesses", harness)
            && pinned.is_none_or(|p| p == id)
    })
}

/// v1 `BoardManager.tick` (`board.py:779-806`). Polling this hook is safe: every transition is decided again by
/// `move_card`, and an unconfigured merge stays verified rather than becoming a fake Done. A refusal of one card
/// (v1's `ValueError` or `KeyError`) leaves that card alone for this pass and touches no other.
///
/// DEVIATION from v1, intended and recorded for the orchestrator (a `Flag` of `kordlet-types`, off by default, would
/// make it a flagged difference): v1 lists the board before it looks at any card, and `_public` raises "Project is
/// not enrolled" for a card whose project left the configuration, so one such card stops autopilot for every
/// project in that pass. Here a card whose project is not enrolled is not a candidate, and the others go on. The
/// visiting order is v1's: newest first by `external_reported_at` or `created_at`, and cards that share a time keep
/// the order of the listing, newest inserted first (v1's `ORDER BY rowid DESC` and a stable sort).
pub fn tick(ctx: &mut Ctx<'_>) -> Decision {
    tick_with(&Live, ctx)
}

/// The projects whose branch list the next tick needs: those with an autopilot card that is verified, whose
/// completion merges, in a project that auto-merges (`board.py:795-802`). The shell reads them from the forge and
/// stores them before it ticks, because the tick itself does no I/O.
pub fn branches_wanted(view: &dyn View, config: &Config, now: TsUs) -> Vec<String> {
    let archived = match view.setting(board_card::ARCHIVED_PROJECTS) {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let enrolled = effective_projects(view, config);
    let mut projects: Vec<String> = Vec::new();
    // Only a card on autopilot can count, so only those are read (in `all_cards`' order).
    for card in autopilot_cards(view, config) {
        let project = text(&card, "project").unwrap_or_default().to_string();
        if truthy_at(&card, "deleted_at")
            || archived.contains_key(&project)
            || !enrolled.contains_key(&project)
            || truthy_at(&card, "managed_externally")
            || !truthy_at(&card, "autopilot")
            || projects.contains(&project)
        {
            continue;
        }
        // A card whose status is its run's, and not verified, does not count: no need to build it.
        if plain_status(view, &card).is_some_and(|status| next_lane(&status) != Some("done")) {
            continue;
        }
        let Ok(public) = public_pure_on(view, config, now, card.clone()) else {
            continue;
        };
        if next_lane(text(&public, "status").unwrap_or_default()) != Some("done") {
            continue;
        }
        let action = public
            .get("completion_action")
            .and_then(Value::as_str)
            .unwrap_or("merge");
        // IDEAS-01: in an idea_branch project a card merges on its own by its effective `pr_auto_merge`.
        let auto_merge = enrolled
            .get(&project)
            .is_some_and(|p| crate::ideas::card_auto_merge(view, p, &card))
            || crate::idea_finish::finish_of_card(view, &Value::Object(card.clone())).is_some();
        if action != "verify" && auto_merge {
            projects.push(project);
        }
    }
    projects
}

pub(crate) fn tick_with(seams: &dyn Seams, ctx: &mut Ctx<'_>) -> Decision {
    let now = ctx.now;
    let archived = match ctx.view.setting(board_card::ARCHIVED_PROJECTS) {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let enrolled = effective_projects(ctx.view, ctx.config);
    // Newest first, as v1's board lists them. `all_cards` already puts the newest inserted first (v1's
    // `ORDER BY rowid DESC`) and the sort below is stable, so cards with one time keep that order, as v1's
    // `sort(reverse=True)` does.
    // Every card that is not on autopilot is passed over below, so only the cards on autopilot are read.
    let mut candidates: Vec<Doc> = autopilot_cards(ctx.view, ctx.config)
        .into_iter()
        .filter(|card| {
            let project = text(card, "project").unwrap_or_default();
            !truthy_at(card, "deleted_at") && !archived.contains_key(project) && enrolled.contains_key(project)
        })
        .collect();
    let sort_key = |card: &Doc| {
        ["external_reported_at", "created_at"]
            .iter()
            .filter_map(|key| {
                card.get(*key)
                    .filter(|v| crate::entities::run::truthy(v))
                    .and_then(Value::as_str)
            })
            .next()
            .unwrap_or_default()
            .to_string()
    };
    candidates.sort_by_key(|card| std::cmp::Reverse(sort_key(card)));
    let mut work = Work::new(ctx);
    for card in candidates {
        let id = text(&card, "id").unwrap_or_default().to_string();
        let throttled = work
            .ctx
            .view
            .volatile(card_entity::KIND, &id, AUTO_CHECKED)
            .and_then(|v| v.as_i64())
            .is_some_and(|stamp| now.0 - stamp < THROTTLE_US);
        // A card held as a likely duplicate (`PlanDedupe`) waits for the owner whatever its autopilot says.
        if truthy_at(&card, "managed_externally")
            || !truthy_at(&card, "autopilot")
            || throttled
            || text(&card, "lane") == Some(crate::dedupe::HELD_LANE)
        {
            continue;
        }
        // A card whose status is its run's and has no next lane is passed over without building it.
        if plain_status(work.ctx.view, &card).is_some_and(|status| next_lane(&status).is_none()) {
            continue;
        }
        let Ok(public) = public_pure_on(work.ctx.view, work.ctx.config, now, card.clone()) else {
            continue;
        };
        let Some(lane) = next_lane(text(&public, "status").unwrap_or_default()) else {
            continue;
        };
        if lane == "plan" && !a_worker_can_plan(work.ctx.view, work.ctx.config, now, &public) {
            continue;
        }
        work.d.volatile.push(VolatileOp {
            kind: card_entity::KIND,
            id: id.clone(),
            key: AUTO_CHECKED.to_string(),
            value: Some(json!(now.0)),
        });
        // v1 takes each step in its own transaction and stops at the first refusal, keeping what the steps before
        // it did.
        let _ = pass(seams, &mut work, &public, lane);
    }
    // IDEAS-01: an idea whose card stopped for good waits for the owner.
    crate::ideas::watch(&mut work);
    // IDEAS-01: an idea whose cards are all done gets its finish card.
    crate::idea_finish::finish_ready(seams, &mut work);
    work.finish()
}

/// One card's attempt: the card moves to its next lane. Done waits for the project's auto-merge, and a card without a
/// target branch keeps none (EMPTY-TARGET-PR-01: v1 filled in the repository's default branch here and merged into it;
/// now such a card gets its own branch and a pull request, see `lanes::merge`).
fn pass(seams: &dyn Seams, work: &mut Work<'_, '_>, card: &Doc, lane: &str) -> Result<(), Rejection> {
    let id = text(card, "id").unwrap_or_default().to_string();
    if lane == "done" {
        let project =
            board_card::project_policy(&work.view(), work.ctx.config, text(card, "project").unwrap_or_default())?;
        let action = card.get("completion_action").and_then(Value::as_str).unwrap_or("merge");
        // IDEAS-01: a card of an idea always merges into its idea's branch; the idea's pull request is what waits.
        // So does the finish card of a live idea: the owner's commit of the plan authorizes its one pull request.
        // Only a card of that idea (IDEAS-FIX-04): another card that names the idea branch waits for its own merge.
        let card_value = Value::Object(card.clone());
        let idea = crate::idea_finish::belongs_to_idea(&work.view(), &card_value)
            || crate::idea_finish::finish_of_card(&work.view(), &card_value).is_some();
        // A card published on its own merges without the owner only by its effective auto-merge (in an idea_branch
        // project the draft's `pr_auto_merge`, else the project's); otherwise the owner moves it to Done.
        let raw = board_card::raw_in(&work.view(), &id)?;
        let auto = crate::ideas::card_auto_merge(&work.view(), &Value::Object(project.clone()), &raw);
        if action != "verify" && !auto && !idea {
            return Ok(());
        }
    }
    let body = json!({"lane": lane}).as_object().cloned().unwrap_or_default();
    let moved = work.seam(|c| lanes::move_card_with(seams, c, &id, &body))?;
    work.absorb(moved);
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::board::card::now_text;
    use crate::board::completion::fixtures::{World, obj};
    use crate::entities::{card as card_entity, node};

    fn id_of(card: &Doc) -> String {
        text(card, "id").unwrap_or_default().to_string()
    }

    fn todo(w: &mut World, body: serde_json::Value) -> String {
        let mut body = obj(body);
        body.insert("start_immediately".into(), json!(false));
        id_of(&w.create(serde_json::Value::Object(body)).unwrap())
    }

    fn run_of(w: &World, card: &str) -> Option<String> {
        w.card(card)["run_id"].as_str().map(str::to_string)
    }

    #[test]
    fn an_automatic_todo_is_picked_up_and_a_manual_one_waits() {
        let mut w = World::new();
        let automatic = todo(&mut w, json!({"description": "Queued automatic task"}));
        let manual = todo(&mut w, json!({"description": "Manual task", "autopilot": false}));
        let card = w.card(&automatic);
        assert_eq!(
            (card["lane"].clone(), card["queued_for_auto"].clone()),
            (json!("backlog"), json!(true))
        );
        assert!(w.card(&manual)["run_id"].is_null());
        w.tick();
        assert!(run_of(&w, &automatic).is_some());
        assert!(run_of(&w, &manual).is_none());
        assert_eq!(w.card(&automatic)["status"], "planning");
    }

    #[test]
    fn each_card_is_looked_at_once_in_thirty_seconds() {
        let mut w = World::new();
        let id = todo(&mut w, json!({"description": "Throttled"}));
        w.view
            .volatile
            .insert(("card".into(), id.clone(), AUTO_CHECKED.into()), json!(w.now.0));
        assert!(w.tick().events.is_empty(), "a card checked just now is skipped");
        w.advance(29);
        assert!(w.tick().events.is_empty());
        w.advance(2);
        assert!(!w.tick().events.is_empty());
        assert!(run_of(&w, &id).is_some());
        // The pass leaves its stamp (v1's `_auto_checked`).
        let stamp = w
            .view
            .volatile
            .get(&("card".to_string(), id.clone(), AUTO_CHECKED.to_string()))
            .cloned();
        assert_eq!(stamp, Some(json!(w.now.0)));
        // A card edit clears the stamp, as v1's update does.
        w.update(&id, json!({"autopilot": true})).unwrap();
        assert!(
            !w.view
                .volatile
                .contains_key(&("card".to_string(), id, AUTO_CHECKED.to_string()))
        );
    }

    #[test]
    fn the_owners_machine_limit_counts_as_the_machines_capacity() {
        let mut w = World::new();
        let doubled = json!({"id": "worker", "machine": "local", "harnesses": ["codex", "claude"],
            "projects": ["demo"], "capacity": 2});
        w.view.put(&crate::entities::worker::Worker::from_v1(&doubled).unwrap());
        w.view.put(
            &crate::entities::node::Node::from_v1(&json!({"id": "worker", "enabled": true, "max_jobs": 1})).unwrap(),
        );
        let busy = todo(
            &mut w,
            json!({"description": "Occupies the machine", "autopilot": false}),
        );
        w.mv(&busy, "plan").unwrap();
        w.claim().unwrap();
        let id = todo(&mut w, json!({"description": "Waits for the limit"}));
        w.tick();
        assert!(run_of(&w, &id).is_none(), "one job is the machine's limit");
        w.view.put(
            &crate::entities::node::Node::from_v1(&json!({"id": "worker", "enabled": true, "max_jobs": 2})).unwrap(),
        );
        w.tick();
        assert!(run_of(&w, &id).is_some(), "a second slot is free under the limit");
    }

    #[test]
    fn planning_waits_for_a_worker_that_can_take_it() {
        let mut w = World::new();
        let id = todo(&mut w, json!({"description": "Needs a machine"}));
        // The worker has not been heard from for a minute.
        w.view.seen.insert("worker".into(), w.now.add_us(-60 * TsUs::SECOND));
        w.tick();
        assert!(run_of(&w, &id).is_none(), "offline");
        w.view.seen.insert("worker".into(), w.now);
        // Disabled and revoked machines do not count.
        w.view
            .put(&crate::entities::node::Node::from_v1(&json!({"id": "worker", "enabled": false})).unwrap());
        w.tick();
        assert!(run_of(&w, &id).is_none(), "disabled");
        w.view
            .put(&crate::entities::node::Node::from_v1(&json!({"id": "worker", "revoked": true})).unwrap());
        w.tick();
        assert!(run_of(&w, &id).is_none(), "revoked");
        let _ = node::KIND;
        w.view
            .put(&crate::entities::node::Node::from_v1(&json!({"id": "worker", "enabled": true})).unwrap());
        // A machine at capacity does not count.
        let busy = todo(
            &mut w,
            json!({"description": "Occupies the machine", "autopilot": false}),
        );
        w.mv(&busy, "plan").unwrap();
        w.claim().unwrap();
        w.tick();
        assert!(run_of(&w, &id).is_none(), "at capacity");
        // Neither does a machine without the project or the agent, or another machine than the pinned one.
        let mut free = World::new();
        let pinned = todo(
            &mut free,
            json!({"description": "Pinned elsewhere", "assignee": {"harness": "codex", "worker_id": "elsewhere"}}),
        );
        free.tick();
        assert!(run_of(&free, &pinned).is_none(), "pinned to another machine");
        free.patch(
            card_entity::KIND,
            &pinned,
            json!({"assignee": {"harness": "codex", "worker_id": "worker"}}),
        );
        free.advance(31);
        free.view.seen.insert("worker".into(), free.now);
        free.tick();
        assert!(run_of(&free, &pinned).is_some());
        let mut limited = World::new();
        limited.patch(
            crate::entities::worker::KIND,
            "worker",
            json!({"harnesses": ["claude"]}),
        );
        let codex = todo(
            &mut limited,
            json!({"description": "Codex card", "assignee": {"harness": "codex"}}),
        );
        limited.tick();
        assert!(run_of(&limited, &codex).is_none(), "no machine runs this agent");
    }

    #[test]
    fn autopilot_ignores_trash_archived_projects_and_cards_managed_elsewhere() {
        let mut w = World::new();
        let trashed = todo(&mut w, json!({"description": "Trashed"}));
        let external = todo(&mut w, json!({"description": "External"}));
        w.view.put_setting(
            &crate::board::trash::lifecycle_key(&trashed),
            json!({"deleted_at": "2026-01-01T00:00:00Z"}),
        );
        w.patch(card_entity::KIND, &external, json!({"managed_externally": true}));
        w.tick();
        assert!(run_of(&w, &trashed).is_none() && run_of(&w, &external).is_none());
        let mut w = World::new();
        let id = todo(&mut w, json!({"description": "Archived"}));
        w.view
            .put_setting(crate::board::card::ARCHIVED_PROJECTS, json!({"demo": {}}));
        w.tick();
        assert!(run_of(&w, &id).is_none());
    }

    #[test]
    fn a_card_waiting_for_its_prerequisite_is_not_planned() {
        let mut w = World::new();
        let prior = todo(&mut w, json!({"description": "Prerequisite", "autopilot": false}));
        let dependent = todo(&mut w, json!({"description": "Dependent"}));
        w.patch(
            card_entity::KIND,
            &dependent,
            json!({"depends_on_cards": [prior], "origin": {"draft_id": "d"}}),
        );
        w.patch(card_entity::KIND, &prior, json!({"origin": {"draft_id": "d"}}));
        assert_eq!(w.card(&dependent)["status"], "waiting_dependencies");
        w.tick();
        assert!(run_of(&w, &dependent).is_none());
    }

    #[test]
    fn a_card_that_only_verifies_is_moved_on_each_step_and_finishes_without_publication_rights() {
        let mut w = World::with_policy(json!({"authorization": "x", "allowed_harnesses": ["codex", "claude"],
            "test_commands": [["t"]], "completion_action": "verify"}));
        let id = todo(
            &mut w,
            json!({"description": "Verify through the tick", "autopilot": false}),
        );
        w.mv(&id, "plan").unwrap();
        w.plan("claude");
        w.update(&id, json!({"autopilot": true})).unwrap();
        // planned -> implement -> test -> review, one lane per pass.
        for stage in ["implement", "test", "review"] {
            w.advance(31);
            w.view.seen.insert("worker".into(), w.now);
            w.tick();
            let job = w.claim().unwrap_or_else(|| panic!("a {stage} step"));
            assert_eq!(text(&job, "stage"), Some(stage));
            let summary = if stage == "review" {
                "{\"approved\":true,\"summary\":\"ok\"}"
            } else {
                "Finished"
            };
            w.finish(&job, true, summary, json!({}));
        }
        // The review step finished a verify-only card that autopilot completes at once.
        assert_eq!(w.card(&id)["lane"], "done");
    }

    #[test]
    fn done_by_autopilot_needs_the_projects_auto_merge_and_a_target() {
        let mut w = World::new();
        let id = id_of(&w.verified());
        w.update(&id, json!({"autopilot": true})).unwrap();
        w.observe_branches(&["main"]);
        // Without auto_merge a verified card stays verified.
        w.tick();
        assert_eq!(w.card(&id)["status"], "verified");
        w.advance(31);
        w.observe_branches(&["main"]);
        w.set_policy("auto_merge", json!(true));
        w.tick();
        let merging = w.card(&id);
        assert_eq!(merging["status"], "merging");
        assert_eq!(merging["target_branch"], "main");
    }

    // EMPTY-TARGET-PR-01: the tick no longer fills in the repository's default branch for a card without a target:
    // the card keeps none, and its Done opens a pull request from its own branch into the default branch.
    #[test]
    fn done_by_autopilot_opens_a_pull_request_for_a_card_without_a_target() {
        let mut w = World::new();
        w.set_policy("auto_merge", json!(true));
        let card = w
            .create(json!({"description": "No target", "autopilot": false, "lane": "plan"}))
            .unwrap();
        let id = id_of(&card);
        assert!(card["target_branch"].is_null());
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
        w.update(&id, json!({"autopilot": true})).unwrap();
        // Unknown default branch: no pull request can be opened, the card stays verified.
        w.observe_branches(&["main"]);
        w.tick();
        assert_eq!(w.card(&id)["status"], "verified");
        w.advance(31);
        w.set_policy("default_branch", json!("main"));
        w.tick();
        let after = w.card(&id);
        assert_eq!(after["status"], "merging");
        assert!(after["target_branch"].is_null(), "the tick fills in no target");
        let run = w.run_doc(text(&after, "run_id").unwrap());
        assert_eq!(run["target_branch"], "main");
        assert_eq!(run["publish_mode"], "pull_request_only");
        assert_eq!(run["publication_branch"], "kordlet/no-target");
        let merge = w.claim().expect("the merge step");
        assert_eq!(
            (
                merge["stage"].clone(),
                merge["target_branch"].clone(),
                merge["publish_mode"].clone()
            ),
            (json!("merge"), json!("main"), json!("pull_request_only"))
        );
        assert_eq!(merge["publication_branch"], "kordlet/no-target");
    }

    #[test]
    fn cards_that_share_a_creation_time_are_visited_newest_inserted_first() {
        let mut w = World::new();
        let older = todo(&mut w, json!({"description": "Inserted first"}));
        let newer = todo(&mut w, json!({"description": "Inserted second"}));
        assert_eq!(
            w.card(&older)["created_at"],
            w.card(&newer)["created_at"],
            "the cards were made in one instant"
        );
        w.tick();
        let planners: Vec<Option<String>> = w
            .view
            .queued_steps()
            .into_iter()
            .map(|step| step.to_v1()["run_id"].as_str().map(str::to_string))
            .collect();
        assert_eq!(
            planners,
            [run_of(&w, &newer), run_of(&w, &older)],
            "the newest inserted card is planned first"
        );
        // A later creation time still comes before an earlier one, whatever the insertion order.
        let mut w = World::new();
        let early = todo(&mut w, json!({"description": "Early"}));
        w.advance(5);
        let late = todo(&mut w, json!({"description": "Late"}));
        w.patch(
            card_entity::KIND,
            &early,
            json!({"created_at": now_text(w.now.add_us(10 * TsUs::SECOND))}),
        );
        w.tick();
        let first = w.view.queued_steps().into_iter().next().unwrap().to_v1()["run_id"]
            .as_str()
            .map(str::to_string);
        assert_eq!(first, run_of(&w, &early), "the time decides before the insertion order");
        assert_ne!(first, run_of(&w, &late));
    }

    #[test]
    fn the_tick_reads_the_cards_on_autopilot_and_decides_as_over_the_whole_board() {
        use crate::board::card::all_cards;
        use crate::board::completion::fixtures::{Counter, Fake, NoKit};
        use crate::view::unnarrowed::Unnarrowed;

        let mut w = World::new();
        w.set_policy("auto_merge", json!(true));
        let verified = id_of(&w.verified());
        w.update(&verified, json!({"autopilot": true})).unwrap();
        w.observe_branches(&["main"]);
        let automatic = todo(&mut w, json!({"description": "Queued automatic task"}));
        let manual = todo(&mut w, json!({"description": "Manual task", "autopilot": false}));
        let prior = todo(&mut w, json!({"description": "Prerequisite", "autopilot": false}));
        let dependent = todo(&mut w, json!({"description": "Dependent"}));
        w.patch(
            card_entity::KIND,
            &dependent,
            json!({"depends_on_cards": [prior], "origin": {"draft_id": "d"}}),
        );
        w.patch(card_entity::KIND, &prior, json!({"origin": {"draft_id": "d"}}));
        // Wherever `plain_status` answers, it answers the built card's status.
        let mut answered = 0;
        for card in all_cards(&w.view, &w.config) {
            if let Some(status) = plain_status(&w.view, &card) {
                let public = public_pure_on(&w.view, &w.config, w.now, card).unwrap();
                assert_eq!(status, text(&public, "status").unwrap_or_default());
                answered += 1;
            }
        }
        assert!(answered >= 1);
        let ids: Vec<String> = autopilot_cards(&w.view, &w.config).iter().map(id_of).collect();
        assert!(ids.contains(&verified) && ids.contains(&automatic) && !ids.contains(&manual));
        assert_eq!(
            branches_wanted(&w.view, &w.config, w.now),
            branches_wanted(&Unnarrowed(&w.view), &w.config, w.now)
        );
        let decide = |view: &dyn View, w: &World| {
            let mut entropy = Counter(w.entropy.0);
            let mut ctx = Ctx {
                view,
                now: w.now,
                config: &w.config,
                flags: &w.flags,
                prompts: &NoKit,
                entropy: &mut entropy,
            };
            tick_with(&Fake::default(), &mut ctx)
        };
        let plain = decide(&w.view, &w);
        assert!(!plain.events.is_empty());
        assert!(plain == decide(&Unnarrowed(&w.view), &w));
    }

    #[test]
    fn a_refusal_for_one_card_leaves_the_others_moving() {
        let mut w = World::new();
        let broken = todo(&mut w, json!({"description": "Broken card"}));
        let fine = todo(&mut w, json!({"description": "Fine card"}));
        // The first card's project vanished from the configuration; v1's board would fail as a whole, here the
        // card alone is skipped.
        w.patch(card_entity::KIND, &broken, json!({"project": "gone"}));
        w.tick();
        assert!(run_of(&w, &fine).is_some());
        assert_eq!(w.view.card(&broken).unwrap().to_v1()["run_id"], serde_json::Value::Null);
        let _ = now_text(w.now);
    }

    #[test]
    fn a_held_card_is_never_started_by_the_tick_and_autopilot_cannot_be_switched_on_until_the_owner_starts_it() {
        let mut w = World::new();
        let id = todo(&mut w, json!({"description": "Add CSV export"}));
        // Held as a likely duplicate (`PlanDedupe`), here even with autopilot left on: defence in depth.
        w.patch(
            card_entity::KIND,
            &id,
            json!({"lane": crate::dedupe::HELD_LANE, "autopilot": true,
                "dedupe": {"kind": "plan.dedupe", "verdict": "hold", "autopilot_requested": true}}),
        );
        w.tick();
        assert!(run_of(&w, &id).is_none(), "the tick skips the held lane");
        w.patch(card_entity::KIND, &id, json!({"autopilot": false}));
        let refused = w.update(&id, json!({"autopilot": true}));
        assert!(
            matches!(&refused, Err(Rejection::BadRequest(t)) if t == crate::dedupe::HELD_AUTOPILOT),
            "{refused:?}"
        );
        assert!(
            w.update(&id, json!({"autopilot": false})).is_ok(),
            "switching it off is fine"
        );
        w.advance(31);
        w.tick();
        assert!(run_of(&w, &id).is_none());
        // The owner starts it anyway: it leaves the hold with its autopilot back, and runs.
        w.mv(&id, "plan").unwrap();
        let card = w.card(&id);
        assert_eq!(
            (card["lane"].clone(), card["autopilot"].clone()),
            (json!("plan"), json!(true))
        );
        assert!(run_of(&w, &id).is_some());
    }
}
