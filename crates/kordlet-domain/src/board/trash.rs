//! Trash: task deletion and restoration (`swarmhub/task_management.py`).
//!
//! Owner-only, reversible card visibility and execution fences; source is never deleted. A card's Trash state is
//! the setting `task_lifecycle:<card id>`, applied on every read of the card ([`apply_lifecycle`]); a deleted card's
//! runs are cancelled and marked, and so are the runs of every card that depends on it.

use std::collections::BTreeSet;

use kordlet_types::sha256;
use serde_json::{Map, Value, json};

use crate::board::card::{
    Doc, PublicInputs, Work, all_cards, doc_of, event, identifier, project_policy, public, public_pure_on, raw_in,
    text, truthy_at,
};
use crate::board::completion::{Live, Seams};
use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection};
use crate::entities::run::{Run, truthy};
use crate::reply::Reply;
use crate::view::View;
use kordlet_types::TsUs;

fn bad<T>(message: &str) -> Result<T, Rejection> {
    Err(Rejection::BadRequest(message.to_string()))
}

/// The setting that holds a card's Trash state.
pub fn lifecycle_key(card_id: &str) -> String {
    format!("task_lifecycle:{card_id}")
}

/// v1 `task_management.lifecycle` (`:18-19`): `{deleted_at, restored_at, restore_paused, active_job_ids,
/// cancellation_done}`, or empty.
pub fn lifecycle(view: &dyn View, card_id: &str) -> Doc {
    match view.setting(&lifecycle_key(card_id)) {
        Some(Value::Object(state)) => state,
        _ => Map::new(),
    }
}

/// v1 `task_management.apply_lifecycle` (`:22-35`): the card with its Trash state. `acked` holds the job ids of
/// the `job.cancel_acknowledged` events, which the caller reads from the journal; with none, every cancellation
/// still counts as requested.
pub fn apply_lifecycle(view: &dyn View, card: &mut Doc, acked: &BTreeSet<String>) {
    let Some(id) = text(card, "id").map(str::to_string) else {
        return;
    };
    let state = lifecycle(view, &id);
    if state.is_empty() {
        return;
    }
    let get = |key: &str| state.get(key).cloned().unwrap_or(Value::Null);
    card.insert("deleted_at".to_string(), get("deleted_at"));
    card.insert("restored_at".to_string(), get("restored_at"));
    card.insert(
        "restore_paused".to_string(),
        state.get("restore_paused").cloned().unwrap_or(json!(false)),
    );
    let active: BTreeSet<String> = state
        .get("active_job_ids")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let pending: BTreeSet<String> = active.difference(acked).cloned().collect();
    let status = if !pending.is_empty() {
        "cancellation_requested"
    } else if truthy_at(&state, "deleted_at") {
        "hidden"
    } else {
        "restored"
    };
    card.insert(
        "deletion".to_string(),
        json!({"status": status, "active_job_ids": pending.into_iter().collect::<Vec<_>>()}),
    );
    if truthy_at(&state, "deleted_at") || truthy_at(&state, "restore_paused") {
        card.insert("autopilot".to_string(), json!(false));
    }
}

/// v1 `task_management.run_block_reason` (`:38-69`): the shared controller gate. Historical deleted runs never
/// become runnable again.
pub fn run_block_reason(view: &dyn View, run: &Doc) -> Option<String> {
    if truthy_at(run, "task_deleted") {
        return Some("This task was deleted. Restore its card and explicitly restart to create new work.".to_string());
    }
    if truthy_at(run, "task_dependency_blocked") {
        return Some(
            "A prerequisite was deleted during this run. Explicitly restart its card after the prerequisite is restored and complete."
                .to_string(),
        );
    }
    let root_id = run.get("ci_recovery_root_run_id").filter(|v| truthy(v));
    let root_card = run.get("ci_recovery_root_card_id").filter(|v| truthy(v));
    if root_id.is_some() || root_card.is_some() {
        let root = root_id
            .and_then(Value::as_str)
            .and_then(|id| view.run(id))
            .map(|r| doc_of(r.to_v1()));
        let lineage_ok = root.as_ref().is_some_and(|root| {
            root.get("id") != run.get("id")
                && root.get("project") == run.get("project")
                && root.get("card_id").filter(|v| !v.is_null()) == root_card.or(None)
        });
        let Some(root) = root.filter(|_| lineage_ok) else {
            return Some("CI recovery task lineage requires owner reconciliation.".to_string());
        };
        let state = root_card
            .and_then(Value::as_str)
            .map(|id| lifecycle(view, id))
            .unwrap_or_default();
        if truthy_at(&root, "task_deleted") || truthy_at(&state, "deleted_at") || truthy_at(&state, "restore_paused") {
            return Some(
                "The original CI task was deleted or restored paused. Explicitly restart its card before further work."
                    .to_string(),
            );
        }
    }
    let card_id = [run.get("card_id"), run.get("source_card_id")]
        .into_iter()
        .flatten()
        .find(|v| truthy(v))
        .and_then(Value::as_str)?;
    let state = lifecycle(view, card_id);
    if truthy_at(&state, "deleted_at") {
        return Some("This task is in Trash. Restore it before requesting further work.".to_string());
    }
    if truthy_at(&state, "restore_paused") {
        return Some("This task was restored paused. Explicitly restart its card before requesting work.".to_string());
    }
    let card = raw_in(view, card_id).ok()?;
    let blocked = card
        .get("depends_on_cards")
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .any(|p| truthy_at(&lifecycle(view, p), "deleted_at"))
        });
    blocked.then(|| "A prerequisite task is in Trash. Restore and complete it before continuing.".to_string())
}

/// v1 `TaskManager._request` (`:76-83`): the receipt key of a lifecycle action and what the receipt records.
fn request(action: &str, card_id: &str, body: &Doc) -> Result<(String, Value), Rejection> {
    let invalid = || bad::<(String, Value)>("Task lifecycle actions require only an idempotency_key");
    if body.len() != 1 || !body.contains_key("idempotency_key") {
        return invalid();
    }
    let key = match body.get("idempotency_key") {
        Some(Value::String(k)) if (1..=160).contains(&k.chars().count()) && !k.chars().any(|c| (c as u32) < 32) => k,
        _ => return bad("Invalid task lifecycle idempotency key"),
    };
    identifier(card_id, "card id")?;
    let digest = sha256(key.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok((
        format!("task_request:{hex}"),
        json!({"action": action, "card_id": card_id}),
    ))
}

/// v1 `TaskManager._runs` (`:85-92`): the runs that belong to a card, its history discussion and CI recovery
/// lineage included.
fn runs_of(view: &dyn View, card: &Doc) -> Vec<Doc> {
    let card_id = text(card, "id").unwrap_or_default();
    let project = text(card, "project").unwrap_or_default();
    let followup = match view.setting(&format!("history_followup:{card_id}")) {
        Some(Value::Object(f)) => f.get("run_id").and_then(Value::as_str).map(str::to_string),
        _ => None,
    };
    let own = text(card, "run_id").map(str::to_string);
    let runs: Vec<Doc> = view
        .query("run_project", &[kordlet_types::IndexArg::from(project)])
        .into_iter()
        .map(|d| doc_of(d.doc))
        .collect();
    let roots: BTreeSet<&str> = runs
        .iter()
        .filter(|r| text(r, "card_id") == Some(card_id))
        .filter_map(|r| text(r, "id"))
        .collect();
    runs.iter()
        .filter(|run| {
            let id = text(run, "id").unwrap_or_default();
            text(run, "project") == Some(project)
                && (own.as_deref() == Some(id)
                    || followup.as_deref() == Some(id)
                    || text(run, "card_id") == Some(card_id)
                    || text(run, "source_card_id") == Some(card_id)
                    || (text(run, "ci_recovery_root_card_id") == Some(card_id)
                        && text(run, "ci_recovery_root_run_id").is_some_and(|r| roots.contains(r))))
        })
        .cloned()
        .collect()
}

fn run_id_of(card: &Doc) -> Option<&str> {
    text(card, "run_id").filter(|id| !id.is_empty())
}

fn shown(work: &Work<'_, '_>, card_id: &str) -> Result<Value, Rejection> {
    Ok(Value::Object(public_pure_on(
        &work.view(),
        work.ctx.config,
        work.ctx.now,
        work.raw(card_id)?,
    )?))
}

/// v1 `TaskManager.delete` (`:94-152`). The card and every card that depends on it stop: their runs are cancelled
/// and marked, and nothing is removed. A key used again with the same action replays; used for another action or
/// card it conflicts.
pub fn delete(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    delete_with(&Live, ctx, card_id, body)
}

pub(crate) fn delete_with(
    seams: &dyn Seams,
    ctx: &mut Ctx<'_>,
    card_id: &str,
    body: &Doc,
) -> Result<Decision, Rejection> {
    let (key, request) = request("delete", card_id, body)?;
    let mut work = Work::new(ctx);
    if let Some(previous) = work.view().setting(&key).filter(truthy) {
        if previous != request {
            return Err(Rejection::Conflict(
                "Lifecycle key was used for another action".to_string(),
            ));
        }
        work.d.reply = Reply::V1(shown(&work, card_id)?);
        return Ok(work.finish());
    }
    let card = work.raw(card_id)?;
    let project = text(&card, "project").unwrap_or_default().to_string();
    project_policy(&work.view(), work.ctx.config, &project)?;
    let state = lifecycle(&work.view(), card_id);
    if truthy_at(&state, "deleted_at") && truthy_at(&state, "cancellation_done") {
        work.set_setting(&key, request);
        work.d.reply = Reply::V1(shown(&work, card_id)?);
        return Ok(work.finish());
    }
    // Cancel transitive dependent work too, while retaining every card.
    let rows: Vec<Doc> = work
        .view()
        .query("card_project", &[kordlet_types::IndexArg::from(project.as_str())])
        .into_iter()
        .map(|d| doc_of(d.doc))
        .collect();
    let depends = |row: &Doc| -> Vec<String> {
        row.get("depends_on_cards")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    let mut affected: BTreeSet<String> = BTreeSet::from([card_id.to_string()]);
    loop {
        let found: BTreeSet<String> = rows
            .iter()
            .filter(|row| depends(row).iter().any(|d| affected.contains(d)))
            .filter_map(|row| text(row, "id").map(str::to_string))
            .collect();
        if found.is_subset(&affected) {
            break;
        }
        affected.extend(found);
    }
    let mut running: BTreeSet<String> = state
        .get("active_job_ids")
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let running_of = |work: &Work<'_, '_>, run: &Doc| -> Vec<String> {
        work.steps_of_run(text(run, "id").unwrap_or_default())
            .iter()
            .filter(|job| text(job, "status") == Some("running"))
            .filter_map(|job| text(job, "id").map(str::to_string))
            .collect()
    };
    for run in runs_of(&work.view(), &card) {
        running.extend(running_of(&work, &run));
    }
    // v1 persists the original active identities before cancelling, so a stop in between can replay.
    let mut started = state.clone();
    let deleted_at = state
        .get("deleted_at")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!(crate::board::card::now_text(work.now())));
    started.insert("deleted_at".to_string(), deleted_at);
    started.insert("restore_paused".to_string(), json!(false));
    started.insert("active_job_ids".to_string(), json!(running.iter().collect::<Vec<_>>()));
    started.insert("cancellation_done".to_string(), json!(false));
    work.set_setting(&lifecycle_key(card_id), Value::Object(started));
    let mut order: Vec<Doc> = vec![card.clone()];
    order.extend(
        rows.iter()
            .filter(|row| text(row, "id").is_some_and(|id| id != card_id && affected.contains(id)))
            .cloned(),
    );
    for current in order {
        let current_id = text(&current, "id").unwrap_or_default().to_string();
        let own = current_id == card_id;
        for run in runs_of(&work.view(), &current) {
            let run_id = text(&run, "id").unwrap_or_default().to_string();
            let jobs = work.steps_of_run(&run_id);
            if own {
                running.extend(
                    jobs.iter()
                        .filter(|j| text(j, "status") == Some("running"))
                        .filter_map(|j| text(j, "id").map(str::to_string)),
                );
            }
            let typed = Run::from_v1(&Value::Object(run.clone())).map_err(|_| Rejection::NotFound)?;
            let cancelled = work.seam(|c| seams.cancel(c, &typed))?;
            work.absorb(cancelled);
            let mut marked = work.run(&run_id).ok_or(Rejection::NotFound)?;
            marked.insert(
                if own { "task_deleted" } else { "task_dependency_blocked" }.to_string(),
                json!(true),
            );
            marked.insert("autopilot".to_string(), json!(false));
            work.put_run(&marked);
            // Cancel leaves completed runs intact; their queued and running answer jobs still need fencing.
            for job in jobs
                .iter()
                .filter(|j| matches!(text(j, "status"), Some("queued" | "running")))
            {
                if let Some(id) = text(job, "id")
                    && let Some(mut now_doc) = work.view().step(id).map(|s| doc_of(s.to_v1()))
                {
                    now_doc.insert("status".to_string(), json!("cancelled"));
                    work.put_step(&now_doc);
                }
            }
        }
        if !own {
            let mut raw = work.raw(&current_id)?;
            raw.insert("autopilot".to_string(), json!(false));
            work.put_card(raw);
        }
    }
    let mut done = lifecycle(&work.view(), card_id);
    done.insert("cancellation_done".to_string(), json!(true));
    work.set_setting(&lifecycle_key(card_id), Value::Object(done));
    let mut raw = work.raw(card_id)?;
    raw.insert("autopilot".to_string(), json!(false));
    work.put_card(raw);
    work.set_setting(&key, request);
    let kind = if truthy_at(&card, "managed_externally") {
        "card.hidden"
    } else {
        "card.deleted"
    };
    work.d.events.push(event(
        kind,
        json!({"card_id": card_id, "cancellation_requested": !running.is_empty()}),
        run_id_of(&card),
    ));
    work.d.reply = Reply::V1(shown(&work, card_id)?);
    Ok(work.finish())
}

/// v1 `TaskManager.restore` (`:154-176`): the card is visible again and paused; work resumes only when the owner
/// restarts it. A card an agent hub session manages comes back as it was.
pub fn restore(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let (key, request) = request("restore", card_id, body)?;
    let mut work = Work::new(ctx);
    let previous = work.view().setting(&key).filter(truthy);
    if previous.as_ref().is_some_and(|p| *p != request) {
        return Err(Rejection::Conflict(
            "Lifecycle key was used for another action".to_string(),
        ));
    }
    let card = work.raw(card_id)?;
    let project = text(&card, "project").unwrap_or_default().to_string();
    project_policy(&work.view(), work.ctx.config, &project)?;
    let mut state = lifecycle(&work.view(), card_id);
    if previous.is_none() && truthy_at(&state, "deleted_at") {
        let managed = truthy_at(&card, "managed_externally");
        state.insert("deleted_at".to_string(), Value::Null);
        state.insert(
            "restored_at".to_string(),
            json!(crate::board::card::now_text(work.now())),
        );
        state.insert("restore_paused".to_string(), json!(!managed));
        let paused = !managed;
        work.set_setting(&lifecycle_key(card_id), Value::Object(state));
        if managed {
            for mut run in runs_of(&work.view(), &card) {
                if text(&run, "kind") == Some("session_history") && text(&run, "source_card_id") == Some(card_id) {
                    // Owner Restore permits a new explicit context-only question; cancelled jobs are never resurrected.
                    run.remove("task_deleted");
                    work.put_run(&run);
                }
            }
        }
        let mut after = card.clone();
        after.insert("autopilot".to_string(), json!(false));
        work.put_card(after);
        work.d.events.push(event(
            "card.restored",
            json!({"card_id": card_id, "paused": paused}),
            run_id_of(&card),
        ));
    }
    work.set_setting(&key, request);
    work.d.reply = Reply::V1(shown(&work, card_id)?);
    Ok(work.finish())
}

/// v1 `TaskManager.trash` (`:178-191`): the deleted cards, newest first. `inputs` supplies each card's
/// [`PublicInputs`] (the journal reads of the public shape).
pub fn trash_listing(
    view: &dyn View,
    config: &Config,
    now: TsUs,
    project: Option<&str>,
    allowed_projects: Option<&[String]>,
    inputs: &dyn Fn(&Doc) -> PublicInputs,
) -> Result<Value, Rejection> {
    if let Some(project) = project {
        project_policy(view, config, project)?;
    }
    let mut cards: Vec<Value> = Vec::new();
    for card in all_cards(view, config) {
        let owner = text(&card, "project").unwrap_or_default();
        if project.is_some_and(|p| p != owner) || allowed_projects.is_some_and(|a| !a.iter().any(|p| p == owner)) {
            continue;
        }
        if truthy_at(&card, "deleted_at") {
            let extra = inputs(&card);
            cards.push(Value::Object(public(view, config, now, card, &extra)?));
        }
    }
    let total = cards.len();
    Ok(json!({"cards": cards, "total": total}))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::board::card::{card_put, doc_of};
    use crate::board::completion::fixtures::{World, obj};
    use crate::entities::card as card_entity;

    fn id_of(card: &Doc) -> String {
        text(card, "id").unwrap_or_default().to_string()
    }

    fn delete(w: &mut World, id: &str, key: &str) -> Result<Doc, Rejection> {
        let d = w.run(|fake, ctx| delete_with(fake, ctx, id, &obj(json!({"idempotency_key": key}))))?;
        crate::board::completion::fixtures::reply_card(&d)
    }

    fn restore_card(w: &mut World, id: &str, key: &str) -> Result<Doc, Rejection> {
        let d = w.run(|_, ctx| restore(ctx, id, &obj(json!({"idempotency_key": key}))))?;
        crate::board::completion::fixtures::reply_card(&d)
    }

    fn manual(w: &mut World, lane: &str) -> Doc {
        w.create(json!({"description": "Retain evidence and source", "autopilot": false, "lane": lane}))
            .unwrap()
    }

    fn trash(w: &World, project: Option<&str>, allowed: Option<&[String]>) -> Value {
        trash_listing(&w.view, &w.config, w.now, project, allowed, &|_| {
            PublicInputs::default()
        })
        .unwrap()
    }

    #[test]
    fn deleting_an_active_card_requests_cancellation_without_claiming_the_process_stopped() {
        let mut w = World::new();
        let card = manual(&mut w, "plan");
        let id = id_of(&card);
        let run = text(&card, "run_id").unwrap().to_string();
        let job = w.claim().unwrap();
        let job_id = text(&job, "id").unwrap().to_string();
        let deleted = delete(&mut w, &id, "delete-one").unwrap();
        assert_eq!(
            deleted["deletion"],
            json!({"status": "cancellation_requested", "active_job_ids": [job_id]})
        );
        assert_eq!(deleted["available_transitions"], json!([]));
        assert_eq!(deleted["autopilot"], false);
        assert_eq!(w.run_doc(&run)["task_deleted"], true);
        assert_eq!(w.run_doc(&run)["autopilot"], false);
        assert_eq!(w.steps(&run)[0]["status"], "cancelled");
        assert_eq!(w.fake.called("cancel"), 1);
        // The request is a receipt: the same key replays and changes nothing.
        let replay = delete(&mut w, &id, "delete-one").unwrap();
        assert_eq!(replay["deleted_at"], deleted["deleted_at"]);
        assert_eq!(w.fake.called("cancel"), 1);
        // The card is in the Trash of its project only.
        assert_eq!(trash(&w, Some("demo"), None)["cards"][0]["id"], id.as_str());
        let board = board_listing_ids(&w);
        assert!(board.is_empty());
        // Once the worker acknowledges the cancellation the card is hidden, not pending.
        let acked: BTreeSet<String> = BTreeSet::from([job_id.clone()]);
        let raw = raw_in(&w.view, &id).unwrap();
        let shown = public(
            &w.view,
            &w.config,
            w.now,
            raw,
            &PublicInputs {
                acked,
                ..PublicInputs::default()
            },
        )
        .unwrap();
        assert_eq!(shown["deletion"], json!({"status": "hidden", "active_job_ids": []}));
    }

    #[test]
    fn a_deciders_deletion_counts_every_cancellation_as_requested_and_a_read_with_acknowledgements_does_not() {
        // The journal's `job.cancel_acknowledged` events are not in a `View`: the reply of a decider and the card
        // it stores are derived with none, and a read that is given the acknowledged ids (the card API) derives
        // the key again.
        let mut w = World::new();
        let card = manual(&mut w, "plan");
        let id = id_of(&card);
        let job_id = text(&w.claim().unwrap(), "id").unwrap().to_string();
        let reply = delete(&mut w, &id, "delete-one").unwrap();
        let requested = json!({"status": "cancellation_requested", "active_job_ids": [job_id]});
        assert_eq!(reply["deletion"], requested);
        let stored = doc_of(w.view.card(&id).unwrap().to_v1());
        assert_eq!(
            stored["deletion"], requested,
            "the stored card keeps the write-time derivation"
        );
        assert!(stored["deleted_at"].is_string(), "the other derived keys are exact");
        assert_eq!(stored["autopilot"], false);
        assert_eq!(raw_in(&w.view, &id).unwrap()["deletion"], requested);
        let acknowledged = PublicInputs {
            acked: BTreeSet::from([job_id]),
            ..PublicInputs::default()
        };
        for card in [stored, raw_in(&w.view, &id).unwrap()] {
            let shown = public(&w.view, &w.config, w.now, card, &acknowledged).unwrap();
            assert_eq!(shown["deletion"], json!({"status": "hidden", "active_job_ids": []}));
        }
        // The same holds after a restore: the reply still counts the cancellation as requested, a read given the
        // acknowledgement says restored.
        let restored = restore_card(&mut w, &id, "restore-one").unwrap();
        assert_eq!(restored["deletion"]["status"], "cancellation_requested");
        let shown = public(&w.view, &w.config, w.now, raw_in(&w.view, &id).unwrap(), &acknowledged).unwrap();
        assert_eq!(shown["deletion"], json!({"status": "restored", "active_job_ids": []}));
    }

    fn board_listing_ids(w: &World) -> Vec<String> {
        crate::board::card::board_listing(
            &w.view,
            &w.config,
            w.now,
            &crate::board::card::BoardQuery::default(),
            &[],
            &|_| PublicInputs::default(),
        )
        .unwrap()["cards"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| id_of(&doc_of(c.clone())))
            .collect()
    }

    #[test]
    fn delete_writes_the_events_v1_writes() {
        let mut w = World::new();
        let card = manual(&mut w, "plan");
        let id = id_of(&card);
        let d = w
            .run(|fake, ctx| delete_with(fake, ctx, &id, &obj(json!({"idempotency_key": "k1"}))))
            .unwrap();
        let kinds: Vec<String> = d.events.iter().map(|e| e.event.kind_name().to_string()).collect();
        assert_eq!(kinds.last().map(String::as_str), Some("card.deleted"));
        let last = d.events.last().unwrap();
        assert_eq!(last.stream, format!("run:{}", text(&card, "run_id").unwrap()));
        assert_eq!(last.event.payload()["data"]["cancellation_requested"], false);
        let state = lifecycle(&w.view, &id);
        assert_eq!(state["cancellation_done"], true);
        assert_eq!(state["restore_paused"], false);
        assert!(state["deleted_at"].is_string());
        // An externally managed card is hidden, not deleted.
        let mut w = World::new();
        let id = id_of(
            &w.create(json!({"description": "x", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        w.patch(card_entity::KIND, &id, json!({"managed_externally": true}));
        let d = w
            .run(|fake, ctx| delete_with(fake, ctx, &id, &obj(json!({"idempotency_key": "k2"}))))
            .unwrap();
        assert_eq!(d.events.last().unwrap().event.kind_name(), "card.hidden");
        assert_eq!(d.events.last().unwrap().stream, "system");
    }

    #[test]
    fn restoring_keeps_history_and_waits_for_an_explicit_restart() {
        let mut w = World::new();
        let card = manual(&mut w, "plan");
        let id = id_of(&card);
        let original = text(&card, "run_id").unwrap().to_string();
        delete(&mut w, &id, "delete").unwrap();
        let restored = restore_card(&mut w, &id, "restore").unwrap();
        assert!(restored["deleted_at"].is_null());
        assert_eq!(restored["autopilot"], false);
        assert_eq!(restored["status"], "restored_paused");
        assert_eq!(restored["run_id"], json!(original));
        assert_eq!(restored["available_transitions"], json!(["plan"]));
        let old = w.run_doc(&original);
        assert!(run_block_reason(&w.view, &old).unwrap().contains("deleted"));
        assert_eq!(
            w.update(&id, json!({"autopilot": true})),
            Err(Rejection::BadRequest(
                "Restore and explicitly restart the task before editing it".into()
            ))
        );
        // Nothing starts on its own.
        w.tick();
        assert!(w.claim().is_none());
        let restarted = w.mv(&id, "plan").unwrap();
        assert_ne!(restarted["run_id"], json!(original));
        assert_eq!(restarted["autopilot"], false);
        assert_eq!(restarted["restore_paused"], false);
        assert!(
            raw_in(&w.view, &id).unwrap()["run_history"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| *v == json!(original))
        );
        let fresh = w.run_doc(text(&restarted, "run_id").unwrap());
        assert_eq!(run_block_reason(&w.view, &fresh), None);
        // Replaying the earlier delete is a receipt replay, never a new cycle.
        assert!(delete(&mut w, &id, "delete").unwrap()["deleted_at"].is_null());
    }

    #[test]
    fn a_lifecycle_key_is_bound_to_one_action_and_one_card_and_the_body_is_strict() {
        let mut w = World::new();
        let card = manual(&mut w, "backlog");
        let other = manual(&mut w, "backlog");
        let (id, other_id) = (id_of(&card), id_of(&other));
        delete(&mut w, &id, "same").unwrap();
        assert_eq!(
            restore_card(&mut w, &id, "same"),
            Err(Rejection::Conflict("Lifecycle key was used for another action".into()))
        );
        assert_eq!(
            delete(&mut w, &other_id, "same"),
            Err(Rejection::Conflict("Lifecycle key was used for another action".into()))
        );
        let strict =
            |w: &mut World, body: Value| w.run(|fake, ctx| delete_with(fake, ctx, &id, &obj(body))).map(|_| ());
        let empty = Rejection::BadRequest("Task lifecycle actions require only an idempotency_key".into());
        assert_eq!(strict(&mut w, json!({})), Err(empty.clone()));
        assert_eq!(
            strict(&mut w, json!({"idempotency_key": "x", "purge": true})),
            Err(empty)
        );
        let invalid = Rejection::BadRequest("Invalid task lifecycle idempotency key".into());
        assert_eq!(strict(&mut w, json!({"idempotency_key": []})), Err(invalid.clone()));
        assert_eq!(strict(&mut w, json!({"idempotency_key": ""})), Err(invalid.clone()));
        assert_eq!(strict(&mut w, json!({"idempotency_key": "a\nb"})), Err(invalid));
        assert_eq!(delete(&mut w, "missing", "k"), Err(Rejection::NotFound));
        // The other card is untouched and the first is in the Trash after a restart of the controller's view.
        assert_eq!(board_listing_ids(&w), [other_id]);
        assert_eq!(trash(&w, Some("demo"), None)["cards"][0]["id"], id.as_str());
    }

    fn depend(w: &mut World, card: &str, on: &[&str]) {
        w.patch(
            card_entity::KIND,
            card,
            json!({"depends_on_cards": on, "origin": {"draft_id": "draft-one"}}),
        );
    }

    #[test]
    fn a_deleted_prerequisite_cancels_and_blocks_dependent_work() {
        let mut w = World::new();
        let prior = id_of(&manual(&mut w, "backlog"));
        let dependent = manual(&mut w, "plan");
        let dep_id = id_of(&dependent);
        let dep_run = text(&dependent, "run_id").unwrap().to_string();
        depend(&mut w, &dep_id, &[&prior]);
        w.patch(card_entity::KIND, &prior, json!({"origin": {"draft_id": "draft-one"}}));
        delete(&mut w, &prior, "delete-prereq").unwrap();
        let blocked = w.card(&dep_id);
        assert_eq!(blocked["status"], "waiting_dependencies");
        assert!(blocked["dependency_blocked_reason"].as_str().unwrap().contains("Trash"));
        assert_eq!(blocked["available_transitions"], json!([]));
        assert_eq!(blocked["autopilot"], false);
        assert!(w.steps(&dep_run).iter().all(|s| s["status"] == "cancelled"));
        assert_eq!(w.run_doc(&dep_run)["task_dependency_blocked"], true);
        assert!(w.run_doc(&dep_run).get("task_deleted").is_none());
        restore_card(&mut w, &prior, "restore-prereq").unwrap();
        assert!(
            w.card(&dep_id)["dependency_blocked_reason"]
                .as_str()
                .unwrap()
                .contains("restored paused")
        );
    }

    #[test]
    fn deleting_a_card_deletes_its_ci_recovery_lineage_in_the_same_project_only() {
        let mut w = World::new();
        let parent = manual(&mut w, "plan");
        let child = manual(&mut w, "plan");
        let (parent_id, parent_run) = (id_of(&parent), text(&parent, "run_id").unwrap().to_string());
        let child_run = text(&child, "run_id").unwrap().to_string();
        w.patch(
            crate::entities::run::KIND,
            &child_run,
            json!({"ci_recovery_root_run_id": parent_run, "ci_recovery_root_card_id": parent_id}),
        );
        delete(&mut w, &parent_id, "delete-ci-root").unwrap();
        let child_doc = w.run_doc(&child_run);
        assert_eq!(child_doc["status"], "cancelled");
        assert!(run_block_reason(&w.view, &child_doc).is_some());
        // A forged child of another project does not pass for a lineage.
        let forged = obj(
            json!({"id": "untrusted-child", "project": "other", "ci_recovery_root_run_id": parent_run,
            "ci_recovery_root_card_id": parent_id}),
        );
        assert!(run_block_reason(&w.view, &forged).unwrap().contains("lineage"));
    }

    #[test]
    fn run_block_reason_follows_v1s_order() {
        let mut w = World::new();
        let card = manual(&mut w, "plan");
        let id = id_of(&card);
        let run = w.run_doc(text(&card, "run_id").unwrap());
        assert_eq!(run_block_reason(&w.view, &run), None);
        let mut deleted_run = run.clone();
        deleted_run.insert("task_deleted".into(), json!(true));
        assert!(
            run_block_reason(&w.view, &deleted_run)
                .unwrap()
                .starts_with("This task was deleted.")
        );
        let mut blocked_run = run.clone();
        blocked_run.insert("task_dependency_blocked".into(), json!({"card": "x"}));
        assert!(
            run_block_reason(&w.view, &blocked_run)
                .unwrap()
                .starts_with("A prerequisite was deleted")
        );
        w.view.put_setting(&lifecycle_key(&id), json!({"restore_paused": true}));
        assert!(run_block_reason(&w.view, &run).unwrap().contains("restored paused"));
        w.view
            .put_setting(&lifecycle_key(&id), json!({"deleted_at": "2026-01-01T00:00:00Z"}));
        assert!(
            run_block_reason(&w.view, &run)
                .unwrap()
                .starts_with("This task is in Trash.")
        );
        w.view.put_setting(&lifecycle_key(&id), json!({}));
        // A trashed prerequisite blocks the dependent card's runs.
        let prior = id_of(&manual(&mut w, "backlog"));
        depend(&mut w, &id, &[&prior]);
        w.view
            .put_setting(&lifecycle_key(&prior), json!({"deleted_at": "2026-01-01T00:00:00Z"}));
        assert!(
            run_block_reason(&w.view, &run)
                .unwrap()
                .contains("A prerequisite task is in Trash")
        );
        // A run of an unknown card is not blocked by it.
        let loose = obj(json!({"id": "run-z", "card_id": "ghost"}));
        assert_eq!(run_block_reason(&w.view, &loose), None);
    }

    #[test]
    fn trash_is_scoped_to_the_callers_projects() {
        let mut w = World::new();
        w.config
            .projects
            .insert("other".to_string(), json!({"authorization": "x"}));
        let a = w
            .create(json!({"project": "demo", "description": "a", "autopilot": false, "start_immediately": false}))
            .unwrap();
        let b = w
            .create(json!({"project": "other", "description": "b", "autopilot": false, "start_immediately": false}))
            .unwrap();
        delete(&mut w, &id_of(&a), "da").unwrap();
        delete(&mut w, &id_of(&b), "db").unwrap();
        let scoped = trash(&w, None, Some(&["demo".to_string()]));
        assert_eq!(scoped["total"], 1);
        assert_eq!(scoped["cards"][0]["id"], id_of(&a).as_str());
        assert_eq!(trash(&w, None, Some(&[])), json!({"cards": [], "total": 0}));
        assert_eq!(trash(&w, None, None)["total"], 2);
        assert_eq!(trash(&w, Some("other"), None)["cards"][0]["id"], id_of(&b).as_str());
        assert!(
            trash_listing(&w.view, &w.config, w.now, Some("nope"), None, &|_| {
                PublicInputs::default()
            })
            .is_err()
        );
    }

    #[test]
    fn a_hidden_import_comes_back_visible_and_unpaused_with_its_history_run() {
        let mut w = World::new();
        let id = id_of(
            &w.create(json!({"description": "Imported note", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        w.patch(card_entity::KIND, &id, json!({"managed_externally": true, "lane": "done", "origin": {"source": "agent_hub", "task_id": "task-fixture"}}));
        w.view.put(
            &crate::entities::run::Run::from_v1(
                &json!({"id": "run-history", "project": "demo", "status": "completed", "kind": "session_history",
            "history_only": true, "source_card_id": id, "created_at": "2026-10-24T00:00:00Z"}),
            )
            .unwrap(),
        );
        delete(&mut w, &id, "hide").unwrap();
        let history = w.run_doc("run-history");
        assert_eq!(history["task_deleted"], true);
        assert!(run_block_reason(&w.view, &history).is_some());
        // The intake replaces the card without the Trash fields; the Trash state still hides it.
        let mut replacement = raw_in(&w.view, &id).unwrap();
        replacement.remove("deleted_at");
        replacement.remove("deletion");
        replacement.insert("title".into(), json!("New upstream note"));
        w.view
            .apply_events(&card_put(&w.view, w.now, replacement).into_iter().collect::<Vec<_>>());
        assert!(board_listing_ids(&w).is_empty());
        assert_eq!(trash(&w, Some("demo"), None)["cards"][0]["title"], "New upstream note");
        let restored = restore_card(&mut w, &id, "unhide").unwrap();
        assert_eq!(restored["managed_externally"], true);
        assert_eq!(restored["restore_paused"], false);
        assert_eq!(restored["available_transitions"], json!([]));
        assert_eq!(board_listing_ids(&w).len(), 1);
        assert_eq!(run_block_reason(&w.view, &w.run_doc("run-history")), None);
    }

    #[test]
    fn a_legacy_card_without_a_completion_action_can_be_restored_and_restarted() {
        let mut w = World::new();
        let id = id_of(
            &w.create(json!({"description": "x", "autopilot": false, "start_immediately": false}))
                .unwrap(),
        );
        let mut raw = raw_in(&w.view, &id).unwrap();
        raw.remove("completion_action");
        w.view.apply_events(&[crate::board::card::json_put(
            card_entity::KIND,
            &id,
            raw_in(&w.view, &id).as_ref().ok(),
            &raw,
        )
        .unwrap()]);
        delete(&mut w, &id, "legacy-delete").unwrap();
        let restored = restore_card(&mut w, &id, "legacy-restore").unwrap();
        assert_eq!(restored["completion_action"], "merge");
        let restarted = w.mv(&id, "plan").unwrap();
        assert_eq!(restarted["status"], "planning");
        assert_eq!(restarted["autopilot"], false);
    }

    #[test]
    fn an_interrupted_delete_resumes_with_its_original_running_identities() {
        // v1 persists the active job ids before it cancels. A controller that stopped in between leaves
        // `cancellation_done: false`; the same request replayed finishes the cancellation without taking the
        // already cancelled jobs for acknowledged exits, and keeps the first deletion time.
        let mut w = World::new();
        let card = manual(&mut w, "plan");
        let id = id_of(&card);
        let run = text(&card, "run_id").unwrap().to_string();
        let job = w.claim().unwrap();
        let job_id = text(&job, "id").unwrap().to_string();
        w.view.put_setting(
            &lifecycle_key(&id),
            json!({"deleted_at": "2026-01-01T00:00:00Z", "restore_paused": false,
                "active_job_ids": [job_id], "cancellation_done": false}),
        );
        w.patch(crate::entities::step::KIND, &job_id, json!({"status": "cancelled"}));
        w.patch(crate::entities::run::KIND, &run, json!({"status": "cancelled"}));
        let deleted = delete(&mut w, &id, "crash").unwrap();
        assert_eq!(
            deleted["deletion"],
            json!({"status": "cancellation_requested", "active_job_ids": [job_id]})
        );
        assert_eq!(deleted["deleted_at"], "2026-01-01T00:00:00Z");
        assert_eq!(lifecycle(&w.view, &id)["cancellation_done"], true);
        assert_eq!(w.run_doc(&run)["task_deleted"], true);
    }

    #[test]
    fn deleting_twice_after_the_cancellation_finished_only_records_the_new_key() {
        let mut w = World::new();
        let id = id_of(&manual(&mut w, "plan"));
        delete(&mut w, &id, "first").unwrap();
        let before = lifecycle(&w.view, &id);
        let d = w
            .run(|fake, ctx| delete_with(fake, ctx, &id, &obj(json!({"idempotency_key": "second"}))))
            .unwrap();
        assert_eq!(lifecycle(&w.view, &id), before);
        assert_eq!(w.fake.called("cancel"), 1);
        assert_eq!(d.events.len(), 1, "only the receipt");
    }
}
