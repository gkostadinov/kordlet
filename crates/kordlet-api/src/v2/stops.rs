//! `GET /api/v2/stops`: one typed cause for every blocked run (`ARCHITECTURE.md` 4.10, 11.2).
//!
//! In v1 a run stops as `blocked` at thirteen different places and the owner reads a free-text summary to learn why.
//! Here each blocked run is classified: the step that stopped it is found, its result is read through the v1
//! classifier the binary passes in (`AppState::v1_classify`, because this crate cannot depend on the compatibility
//! crate), and the answer carries the failure code (class, code, parameters, phase, fingerprint) beside v1's plain
//! words for it (`attention::cause`). A run whose result says nothing is `internal.unclassified`, counted rather than
//! hidden, so the share of unclassified stops stays a number the owner can watch.
//!
//! The route answers 503 when no classifier was passed in.
//!
//! `owner_stops` also carries the learning loop's one needs-you item: a kit scope whose promotions the monthly
//! sealed audit paused (`eval.audit_failed`, journaled as `kit.promotions_set`), with the audit's own plain words and
//! one action, `resume_promotions`, answered at `POST /api/v2/stops/audit:<scope>/act`; the item clears once the
//! owner resumed.
//!
//! `GET /api/v2/stops/digest` is the daily digest the phone's inbox opens on (`waits_stops`): the owner stops past
//! their pushed reminders, the last digest sent and when the next may go ([`digest_answer`]).

use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use http::StatusCode;
use kordlet_domain::{View, attention};
use kordlet_types::{FailureCode, GateResult, IndexArg, TsUs, rfc3339};
use serde_json::{Map, Value, json};

use super::ask::{card_of, headline, require_owner, text, when};
use crate::auth::identity::Identity;
use crate::errors::{ApiError, json_reply};
use crate::state::{AppState, V1Classify};

/// The statuses of a step that stopped a run, most telling first.
const STOPPED: [&str; 3] = ["blocked", "failed", "lost"];

/// The step that stopped a run: the last step, in table order, that is blocked, failed or lost and belongs to the
/// run's current cycle when any does; else the last step that neither succeeded nor was cancelled.
fn blocking_step(steps: &[Value], run: &Value) -> Option<Value> {
    let cycle = run.get("cycle").and_then(Value::as_i64);
    let live: Vec<&Value> = steps.iter().filter(|s| text(s, "stage") != "answer").collect();
    let stopped = |s: &&Value| STOPPED.contains(&text(s, "status"));
    let same_cycle = |s: &&Value| s.get("cycle").and_then(Value::as_i64) == cycle;
    live.iter()
        .rev()
        .find(|s| stopped(s) && same_cycle(s))
        .or_else(|| live.iter().rev().find(|s| stopped(s)))
        .or_else(|| {
            live.iter()
                .rev()
                .find(|s| !matches!(text(s, "status"), "succeeded" | "cancelled"))
        })
        .map(|s| (*s).clone())
}

/// What the classifier said about one run.
struct Cause {
    failure: Option<FailureCode>,
    gate: Option<GateResult>,
    classified: bool,
}

fn classify_run(classify: V1Classify, run: &Value, step: Option<&Value>) -> Cause {
    let stage = step.map_or("", |s| text(s, "stage"));
    let result = step
        .and_then(|s| s.get("result"))
        .filter(|r| r.as_object().is_some_and(|m| !m.is_empty()))
        .cloned()
        .unwrap_or_else(|| json!({"ok": false, "summary": text(run, "summary")}));
    let (failure, gate) = classify(&result, stage);
    match (failure, gate) {
        (Some(failure), gate) => {
            let classified =
                !(failure.class == kordlet_types::FailureClass::Internal && failure.code == "unclassified");
            Cause {
                failure: Some(failure),
                gate,
                classified,
            }
        }
        (None, Some(gate)) => Cause {
            failure: None,
            gate: Some(gate),
            classified: true,
        },
        (None, None) => Cause {
            failure: Some(FailureCode::unclassified()),
            gate: None,
            classified: false,
        },
    }
}

fn gate_name(gate: GateResult) -> &'static str {
    match gate {
        GateResult::Pass => "pass",
        GateResult::Findings => "findings",
        GateResult::Error => "error",
    }
}

/// Every blocked run with its typed cause, newest first. Pure: the same documents give the same answer.
pub fn build(view: &dyn View, classify: V1Classify, now: TsUs) -> Value {
    let mut stops: Vec<(Option<TsUs>, Value)> = Vec::new();
    for doc in view.query("run_status", &[IndexArg::from("blocked")]) {
        let run = doc.doc;
        let steps: Vec<Value> = view.steps_of_run(text(&run, "id")).iter().map(|s| s.to_v1()).collect();
        let step = blocking_step(&steps, &run);
        let cause = classify_run(classify, &run, step.as_ref());
        let typed_step = step.as_ref().and_then(|s| view.step(text(s, "id")));
        let words = attention::cause(typed_step.as_ref());
        let card = card_of(view, &run);
        let since = when(&run, "updated_at");
        let summary: String = text(&run, "summary").chars().take(400).collect();
        let failure = cause
            .failure
            .as_ref()
            .and_then(|f| serde_json::to_value(f).ok())
            .unwrap_or(Value::Null);
        stops.push((
            since,
            json!({
                "run_id": text(&run, "id"), "card_id": text(&run, "card_id"), "project": text(&run, "project"),
                "task": headline(&run, card.as_ref(), 120), "status": "blocked",
                "since": since.map(rfc3339), "blocked_for_s": since.map(|t| (now.since(t) / TsUs::SECOND).max(0)),
                "stage": step.as_ref().map_or("", |s| text(s, "stage")),
                "job_id": step.as_ref().map_or("", |s| text(s, "id")),
                "attempt": step.as_ref().and_then(|s| s.get("attempt").cloned()).unwrap_or(Value::Null),
                "cause": failure, "gate": cause.gate.map(gate_name), "classified": cause.classified,
                "kind": words.kind, "headline": words.title, "because": words.text, "summary": summary,
            }),
        ));
    }
    stops.sort_by_key(|(since, _)| std::cmp::Reverse(*since));
    let stops: Vec<Value> = stops.into_iter().map(|(_, v)| v).collect();
    let unclassified = stops.iter().filter(|s| s["classified"] == Value::Bool(false)).count();
    let mut by_class: Map<String, Value> = Map::new();
    for stop in &stops {
        let class = stop["cause"]["class"].as_str().unwrap_or("gate").to_string();
        let n = by_class.get(&class).and_then(Value::as_i64).unwrap_or(0);
        by_class.insert(class, json!(n + 1));
    }
    json!({"generated_at": rfc3339(now), "count": stops.len(), "classified": stops.len() - unclassified,
        "unclassified": unclassified, "by_class": Value::Object(by_class), "stops": stops, "source": "v1_state",
        "owner_stops": owner_stops(view)})
}

/// The open owner stops of parked runs (flag `WaitsStops`), then the learning loop's paused scopes
/// ([`audit_stops`]): each with its one primary action, answered at `POST /api/v2/stops/<id>/act`, in the shape of
/// `kordlet_types::api::stops::OwnerStop`. A stop that names a default (`recovery_ladders`) carries it: what Kordlet
/// does by itself, and when, if nobody answers.
pub fn owner_stops(view: &dyn View) -> Vec<Value> {
    let mut out: Vec<Value> = view
        .query(kordlet_domain::entities::wait::OPEN_INDEX, &[IndexArg::from("open")])
        .into_iter()
        .filter(|w| w.doc.get("stop").is_some_and(|s| !s.is_null()))
        .map(|w| {
            let stop = w.doc.get("stop").cloned().unwrap_or(Value::Null);
            let mut item = json!({"id": w.id, "run_id": w.doc.get("run_id"), "class": stop.get("class"),
                "code": stop.get("code"), "headline": stop.get("headline"), "because": stop.get("because"),
                "kept": stop.get("kept"), "primary": stop.get("primary"), "secondary": stop.get("secondary"),
                "blocks": stop.get("blocks"), "escalations": w.doc.get("escalations")});
            if let (Some(default), Some(map)) = (stop.get("default").filter(|d| !d.is_null()), item.as_object_mut()) {
                map.insert("default".into(), default.clone());
            }
            item
        })
        .collect();
    out.extend(audit_stops(view));
    out
}

/// The id prefix of a learning stop: `audit:<kit scope>`.
pub const AUDIT_STOP: &str = "audit:";
/// The one action of a learning stop.
pub const RESUME_PROMOTIONS: &str = "resume_promotions";

/// The learning loop's one needs-you item (`eval.audit_failed`): every kit scope whose promotions the sealed audit
/// paused, with the audit's plain-words text, until the owner resumes promotions (`resume_promotions`).
pub fn audit_stops(view: &dyn View) -> Vec<Value> {
    use kordlet_domain::command::kit::{PAUSED_INDEX, promotions_paused};
    view.query(PAUSED_INDEX, &[IndexArg::from("paused")])
        .into_iter()
        .filter_map(|d| {
            let because = promotions_paused(view, &d.id)?;
            Some(
                json!({"id": format!("{AUDIT_STOP}{}", d.id), "run_id": Value::Null, "scope": d.id,
                "class": "learning", "code": "eval.audit_failed",
                "headline": format!("Learning paused promotions in {}", d.id), "because": because,
                "kept": "The kit the audit reverted to keeps serving every card.",
                "primary": {"id": RESUME_PROMOTIONS, "label": "Resume promotions", "tier": 0},
                "secondary": [], "blocks": "New kit promotions in this scope", "escalations": 0}),
            )
        })
        .collect()
}

use kordlet_types::api::stops::ActBody;

/// `POST /api/v2/stops/<id>/act` with `{"action": "<id>"}`: one of the stop's buttons.
async fn post_act(
    State(state): State<AppState>,
    caller: Identity,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::Json(body): axum::Json<ActBody>,
) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    if let Some(scope) = id.strip_prefix(AUDIT_STOP) {
        return resume_promotions(&state, scope, &body.action).await;
    }
    let cmd = kordlet_domain::wait::Cmd::Act {
        wait_id: id,
        action: body.action,
        by: "owner".into(),
    };
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::Wait(cmd),
            kordlet_domain::Actor::new("owner"),
        ))
        .await?;
    match reply {
        kordlet_domain::Reply::Wait(kordlet_domain::wait::Reply::Acted { run_id, action }) => Ok(json_reply(
            StatusCode::OK,
            &json!({"ok": true, "run_id": run_id, "action": action}),
        )),
        _ => Err(ApiError::Internal),
    }
}

/// The command that resumes a scope's paused promotions, which clears its learning stop.
pub fn resume_command(scope: &str, action: &str) -> Result<kordlet_domain::command::kit::Cmd, ApiError> {
    if action != RESUME_PROMOTIONS {
        return Err(ApiError::Conflict(format!(
            "A learning stop's action is {RESUME_PROMOTIONS}"
        )));
    }
    Ok(kordlet_domain::command::kit::Cmd::SetPromotions {
        scope: scope.to_string(),
        paused: false,
        needs_you: None,
        audit: None,
        by: "owner".into(),
    })
}

async fn resume_promotions(state: &AppState, scope: &str, action: &str) -> Result<Response, ApiError> {
    let cmd = resume_command(scope, action)?;
    let reply = state
        .controller
        .submit(kordlet_domain::Submission::new(
            kordlet_domain::Command::Kit(cmd),
            kordlet_domain::Actor::new("owner"),
        ))
        .await?;
    match reply {
        kordlet_domain::Reply::Kit(kordlet_domain::command::kit::Reply::PromotionsSet { scope, .. }) => Ok(json_reply(
            StatusCode::OK,
            &json!({"ok": true, "scope": scope, "action": RESUME_PROMOTIONS}),
        )),
        _ => Err(ApiError::Internal),
    }
}

async fn get_stops(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let Some(classify) = state.v1_classify else {
        return Ok(json_reply(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error": "No v1 result classifier is attached to this controller"}),
        ));
    };
    let now = state.auth.now();
    let live = state.controller.live();
    let body = tokio::task::spawn_blocking(move || build(&*live, classify, now))
        .await
        .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &body))
}

/// The daily digest as the owner's inbox reads it (`GET /api/v2/stops/digest`): the stops that belong in it now, each
/// with its headline, what it blocks, its button and how long it has been open (`kordlet_controller::push::
/// digest_stops`); the last digest sent (`last`, its id, day, time and the stops it listed); and when the next one may
/// go. Pure: the same documents give the same answer.
pub fn digest_answer(
    view: &dyn View,
    last: Option<Value>,
    schedule: &kordlet_controller::push::DigestSchedule,
    now: TsUs,
) -> Value {
    let waits = view.query(kordlet_domain::entities::wait::OPEN_INDEX, &[IndexArg::from("open")]);
    let stops = kordlet_controller::push::digest_stops(&waits, now);
    let last_day = last.as_ref().and_then(|l| l.get("day")).and_then(Value::as_i64);
    json!({"generated_at": rfc3339(now), "count": stops.len(), "stops": stops, "last": last,
        "schedule": {"hour": schedule.hour, "utc_offset_minutes": schedule.utc_offset_minutes},
        "next_at": rfc3339(schedule.next_at(now, last_day))})
}

async fn get_digest(State(state): State<AppState>, caller: Identity) -> Result<Response, ApiError> {
    require_owner(&caller)?;
    let now = state.auth.now();
    let live = state.controller.live();
    let schedule = kordlet_controller::push::DigestSchedule::from_config(&state.controller.config().domain);
    let journal = state.journal.clone();
    let body = tokio::task::spawn_blocking(move || {
        digest_answer(&*live, kordlet_controller::push::last_digest(&journal), &schedule, now)
    })
    .await
    .map_err(|_| ApiError::Internal)?;
    Ok(json_reply(StatusCode::OK, &body))
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: the routes this module serves.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/v2/stops", get(get_stops))
        .route("/api/v2/stops/digest", get(get_digest))
        .route("/api/v2/stops/{id}/act", axum::routing::post(post_act))
}

#[cfg(test)]
mod tests {
    use kordlet_domain::entities::run::Run;
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::view::MemView;
    use kordlet_types::FailureClass;

    use super::*;

    // DIGEST-DEPLOY-01: the digest the inbox reads lists an open stop past its pushed reminders, with its headline and
    // button, beside the last digest sent and when the next may go; a stop still in its pushed reminders is not in it.
    #[test]
    fn the_digest_lists_the_stops_past_their_reminders_with_the_last_one_sent() {
        let now = TsUs(1_767_225_600 * TsUs::SECOND + 9 * 3600 * TsUs::SECOND);
        let mut view = MemView::new();
        let wait = |id: &str, escalations: u64| kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::wait::KIND,
            id: id.into(),
            rev: 1,
            status: Some("open".into()),
            doc: json!({"id": id, "run_id": "run-1", "status": "open", "kind": "owner", "clears_by": "owner",
                "stop": {"class": "owner.decision", "code": "recovery_stopped", "headline": "Recovery stopped",
                    "because": "x", "kept": "y", "primary": {"id": "retry", "label": "Retry the step", "tier": 0},
                    "secondary": [], "blocks": "This card"},
                "escalations": escalations, "deadline_us": now.0 + 3600 * TsUs::SECOND,
                "opened_us": now.0 - 3 * 86_400 * TsUs::SECOND}),
        };
        view.put_doc(wait("wait-old", 4));
        view.put_doc(wait("wait-new", 1));
        let schedule = kordlet_controller::push::DigestSchedule::default();
        let last = json!({"id": "digest-2025-12-31", "day": 20_453, "stops": ["wait-old"]});
        let answer = digest_answer(&view, Some(last.clone()), &schedule, now);
        assert_eq!(answer["count"], 1);
        assert_eq!(answer["stops"][0]["wait_id"], "wait-old");
        assert_eq!(answer["stops"][0]["headline"], "Recovery stopped");
        assert_eq!(answer["stops"][0]["primary"]["id"], "retry");
        assert_eq!(answer["stops"][0]["open_for_s"], 3 * 86_400);
        assert_eq!(answer["last"], last);
        assert_eq!(
            answer["next_at"],
            json!(rfc3339(now)),
            "today's has not gone yet: due now"
        );
    }

    #[test]
    fn an_open_owner_stop_is_listed_with_its_primary_action_and_a_timer_wait_is_not() {
        let mut view = MemView::new();
        let opened = |id: &str, stop: Value| kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::wait::KIND,
            id: id.into(),
            rev: 1,
            status: Some("open".into()),
            doc: json!({"id": id, "run_id": "run-1", "status": "open", "kind": "owner", "clears_by": "owner",
                "stop": stop, "escalations": 0}),
        };
        view.put_doc(opened(
            "wait-1",
            json!({"class": "owner.unverifiable", "code": "outcome_unconfirmed", "headline": "The merge did not confirm",
                "because": "x", "kept": "y", "primary": {"id": "check_again", "label": "Check again", "tier": 0},
                "secondary": [], "blocks": "This card's publication"}),
        ));
        view.put_doc(opened("wait-2", Value::Null));
        let listed = owner_stops(&view);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], "wait-1");
        assert_eq!(listed[0]["primary"]["id"], "check_again");
        assert!(listed[0].get("default").is_none());
        let typed: kordlet_types::api::stops::OwnerStop = serde_json::from_value(listed[0].clone()).unwrap();
        assert_eq!(typed.run_id.as_deref(), Some("run-1"));
    }

    // A recovery stop that names a default (`recovery_ladders`) lists it, so the owner sees what Kordlet does by itself
    // and when; the default is the stop's primary action.
    #[test]
    fn a_stop_with_a_default_lists_what_happens_if_nobody_answers() {
        let mut view = MemView::new();
        view.put_doc(kordlet_types::EntityDoc {
            kind: kordlet_domain::entities::wait::KIND,
            id: "wait-1".into(),
            rev: 1,
            status: Some("open".into()),
            doc: json!({"id": "wait-1", "run_id": "run-1", "status": "open", "kind": "owner", "clears_by": "owner",
                "escalations": 1, "stop": {"class": "owner.decision", "code": "recovery_stopped",
                "headline": "Automatic recovery stopped", "because": "x", "kept": "y",
                "primary": {"id": "default", "label": "Try another provider now", "tier": 0},
                "secondary": [{"id": "retry", "label": "Retry the step", "tier": 0}], "blocks": "This card",
                "default": {"remedy": "other_provider", "label": "Try another provider", "at_us": 5}}}),
        });
        let listed = owner_stops(&view);
        let typed: kordlet_types::api::stops::OwnerStop = serde_json::from_value(listed[0].clone()).unwrap();
        let default = typed.default.expect("listed");
        assert_eq!((default.remedy.as_str(), default.at_us), ("other_provider", 5));
        assert_eq!(typed.primary.id, "default");
    }

    #[test]
    fn a_failed_sealed_audit_is_a_needs_you_item_until_the_owner_resumes_promotions() {
        use kordlet_types::events::kit::{KitEvent, PromotionsSet};
        let text = "The monthly sealed audit found kit 444444444444 in project:demo doing worse on cases it never saw \
                    than kit 333333333333, which was in force 30 days ago. Kordlet reverted project:demo to kit \
                    222222222222 and paused its promotions until you look.";
        let set = |paused: bool, needs_you: Option<&str>, at_us| kordlet_types::NewEvent {
            stream: "kit:project:demo".into(),
            event: kordlet_types::Event::Kit(KitEvent::PromotionsSet(PromotionsSet {
                scope: "project:demo".into(),
                paused,
                needs_you: needs_you.map(str::to_string),
                by: "eval".into(),
                at_us,
            })),
            actor: "eval".into(),
            cause: None,
            corr: None,
        };
        let mut view = MemView::new();
        assert!(owner_stops(&view).is_empty());
        view.apply_events(&[set(true, Some(text), 1)]);
        let listed = owner_stops(&view);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["id"], "audit:project:demo");
        assert_eq!(listed[0]["code"], "eval.audit_failed");
        assert_eq!(listed[0]["because"], text, "the audit's own plain words");
        assert_eq!(listed[0]["primary"]["id"], RESUME_PROMOTIONS);
        let scope = listed[0]["id"].as_str().unwrap().strip_prefix(AUDIT_STOP).unwrap();
        assert_eq!(
            resume_command(scope, RESUME_PROMOTIONS).unwrap(),
            kordlet_domain::command::kit::Cmd::SetPromotions {
                scope: "project:demo".into(),
                paused: false,
                needs_you: None,
                audit: None,
                by: "owner".into(),
            }
        );
        assert!(resume_command(scope, "check_again").is_err());
        view.apply_events(&[set(false, None, 2)]);
        assert!(owner_stops(&view).is_empty(), "resumed: the item clears");
    }

    /// A stand-in for the v1 classifier: the result's `error` names the code.
    fn classify(result: &Value, stage: &str) -> (Option<FailureCode>, Option<GateResult>) {
        let error = result.get("error").and_then(Value::as_str).unwrap_or_default();
        match error {
            "" if result.get("approved") == Some(&Value::Bool(false)) => (None, Some(GateResult::Findings)),
            "" => (None, None),
            "window_exhausted" => (
                FailureCode::new(FailureClass::Quota, "window_exhausted")
                    .ok()
                    .map(|f| f.with_phase(stage)),
                None,
            ),
            _ => (Some(FailureCode::unclassified()), None),
        }
    }

    fn history() -> MemView {
        let mut v = MemView::new();
        let now = TsUs(1_800_000_000 * TsUs::SECOND);
        let ago = |s: i64| rfc3339(TsUs(now.0 - s * TsUs::SECOND));
        for (id, status, updated) in [
            ("run-1", "blocked", 600),
            ("run-2", "blocked", 60),
            ("run-3", "blocked", 7200),
            ("run-4", "implementing", 5),
        ] {
            v.put(
                &Run::from_v1(
                    &json!({"id": id, "project": "demo", "idea": format!("Task {id}"), "status": status,
                "summary": "Stopped", "cycle": 0, "updated_at": ago(updated)}),
                )
                .unwrap(),
            );
        }
        let step = |value: Value| Step::from_v1(&value).unwrap();
        v.put(&step(
            json!({"id": "a1", "run_id": "run-1", "stage": "plan", "status": "succeeded", "cycle": 0,
            "result": {"ok": true}}),
        ));
        v.put(&step(
            json!({"id": "a2", "run_id": "run-1", "stage": "implement", "status": "blocked", "cycle": 0,
            "attempt": 2, "result": {"ok": false, "error": "window_exhausted", "summary": "You hit your limit"}}),
        ));
        v.put(&step(
            json!({"id": "b1", "run_id": "run-2", "stage": "review", "status": "failed", "cycle": 0,
            "result": {"ok": false, "approved": false, "summary": "Handle the empty list"}}),
        ));
        // run-3 has no step at all; run-4 is not blocked.
        v.put(&step(
            json!({"id": "d1", "run_id": "run-4", "stage": "implement", "status": "running", "cycle": 0}),
        ));
        v
    }

    #[test]
    fn every_blocked_run_gets_a_typed_cause() {
        let now = TsUs(1_800_000_000 * TsUs::SECOND);
        let answer = build(&history(), classify, now);
        assert_eq!(answer["count"], 3);
        let stops = answer["stops"].as_array().unwrap();
        // Newest first.
        let ids: Vec<&str> = stops.iter().map(|s| text(s, "run_id")).collect();
        assert_eq!(ids, ["run-2", "run-1", "run-3"]);
        for stop in stops {
            assert!(
                stop["cause"].is_object() || stop["gate"].is_string(),
                "run {} has no typed cause",
                stop["run_id"]
            );
        }
        let run1 = &stops[1];
        assert_eq!(run1["cause"]["class"], "quota");
        assert_eq!(run1["cause"]["code"], "window_exhausted");
        assert_eq!(run1["job_id"], "a2");
        assert_eq!(run1["stage"], "implement");
        assert_eq!(run1["classified"], true);
        assert_eq!(run1["blocked_for_s"], 600);
        assert!(!text(run1, "because").is_empty());
    }

    #[test]
    fn a_rejected_review_is_a_gate_not_a_failure() {
        let now = TsUs(1_800_000_000 * TsUs::SECOND);
        let answer = build(&history(), classify, now);
        let run2 = &answer["stops"][0];
        assert_eq!(run2["gate"], "findings");
        assert!(run2["cause"].is_null());
        assert_eq!(run2["classified"], true);
    }

    #[test]
    fn a_run_with_nothing_to_read_is_counted_as_unclassified() {
        let now = TsUs(1_800_000_000 * TsUs::SECOND);
        let answer = build(&history(), classify, now);
        let run3 = &answer["stops"][2];
        assert_eq!(run3["cause"]["class"], "internal");
        assert_eq!(run3["cause"]["code"], "unclassified");
        assert_eq!(run3["classified"], false);
        assert_eq!(run3["stage"], "");
        assert_eq!(answer["unclassified"], 1);
        assert_eq!(answer["classified"], 2);
        assert_eq!(answer["by_class"]["quota"], 1);
        assert_eq!(answer["by_class"]["internal"], 1);
        assert_eq!(answer["by_class"]["gate"], 1);
    }

    #[test]
    fn no_blocked_runs_is_an_empty_list() {
        let answer = build(&MemView::new(), classify, TsUs(0));
        assert_eq!(answer["count"], 0);
        assert_eq!(answer["stops"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn the_blocking_step_is_the_last_stopped_one_of_the_current_cycle() {
        let steps = vec![
            json!({"id": "a", "stage": "implement", "status": "failed", "cycle": 0}),
            json!({"id": "b", "stage": "implement", "status": "failed", "cycle": 1}),
            json!({"id": "c", "stage": "test", "status": "succeeded", "cycle": 1}),
            json!({"id": "d", "stage": "answer", "status": "blocked", "cycle": 1}),
        ];
        let run = json!({"cycle": 1});
        assert_eq!(blocking_step(&steps, &run).unwrap()["id"], "b");
        // With no step of the cycle, an older stopped step still explains the run.
        assert_eq!(blocking_step(&steps, &json!({"cycle": 5})).unwrap()["id"], "b");
        assert!(blocking_step(&[], &run).is_none());
        let only_ok = vec![json!({"id": "x", "stage": "plan", "status": "succeeded"})];
        assert!(blocking_step(&only_ok, &run).is_none());
    }
}
