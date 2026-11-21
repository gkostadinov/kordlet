//! The watchdog: a 10-second sweep that keeps the liveness invariant (`ARCHITECTURE.md` 4.9). Flag `WaitsStops`.
//!
//! Each sweep, on the live state:
//!
//! - with `recovery_ladders` on, a stop that names a default (a recovery ladder that ends in an owner decision) and
//!   went unanswered until the default's time takes it (`wait::Cmd::TakeDefault`): the stopped failure is recovered
//!   with the default, once, and the run's conversation says so;
//! - a wait whose look-again time came is cleared by its timer (the run is reopened and its blocking step retried), and
//!   an owner stop that went unanswered is escalated (the next reminder: 15 minutes, 2 hours, then daily);
//! - a non-terminal run that holds none of L1 to L4 (`kordlet_domain::liveness`), once per run per hour, is repaired
//!   (evaluated again from its latest completed step, `run::Cmd::Reevaluate`), recorded as
//!   `system.invariant_violation` with the run as its subject, and filed as a defect card on the project
//!   `controller.json` names as `self_project`, with the run's last journal events attached ([`defect_body`]).
//!
//! Defect cards are bounded: one per run (a card with the same title on that project, in any lane, is never filed
//! again, so a run that stalls every hour files once), and at most [`DEFECT_CARDS_PER_DAY`] a day in all, so a
//! violation that recurs across many runs cannot flood the board. Without `self_project` nothing is filed.
//!
//! The sweep runs only with the flag on: in parity mode v1's `blocked` is terminal and its owner-waiting statuses
//! are not stalls, and a sidecar never writes.

use std::collections::HashMap;
use std::time::Duration;

use kordlet_domain::liveness;
use kordlet_domain::{Actor, Command, Submission};
use kordlet_types::events::system::{InvariantViolation, SystemEvent};
use kordlet_types::{Event, Flag, NewEvent, TsUs};
use serde_json::{Map, Value};

/// How often the sweep runs.
pub const SWEEP: Duration = Duration::from_secs(10);
/// A violation on the same run is recorded again after this long.
pub const REPEAT_US: i64 = 3600 * TsUs::SECOND;
/// The service's name.
pub const SERVICE: &str = "watchdog";
/// The most defect cards the watchdog files in a day.
pub const DEFECT_CARDS_PER_DAY: usize = 5;
/// The most journal events of a run a defect card carries.
pub const SLICE_EVENTS: usize = 20;
/// How far back the journal is read for a run's events.
const SLICE_SCAN: i64 = 2000;
const DAY_US: i64 = 86_400 * TsUs::SECOND;

/// The prefix of every defect card's title ([`defect_title`]).
pub const DEFECT_PREFIX: &str = "Liveness: run ";

/// How many defect cards the board holds on `project` that were created on `now`'s (UTC) day: the daily bound is
/// read from the cards themselves, so a restart does not reset it.
pub fn defects_filed_today(cards: &[Value], project: &str, now: TsUs) -> usize {
    let day = now.0.div_euclid(DAY_US);
    cards
        .iter()
        .filter(|c| c.get("project").and_then(Value::as_str) == Some(project))
        .filter(|c| {
            c.get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with(DEFECT_PREFIX))
        })
        .filter(|c| {
            c.get("created_at")
                .and_then(Value::as_str)
                .and_then(kordlet_types::parse_rfc3339)
                .is_some_and(|t| t.0.div_euclid(DAY_US) == day)
        })
        .count()
}

/// The title of a stalled run's defect card: one per run.
pub fn defect_title(run_id: &str) -> String {
    format!("{DEFECT_PREFIX}{run_id} held none of L1-L4")
}

/// The body of a stalled run's defect card on `project`: what was found, whether the repair moved the run, and the
/// run's last journal events (`seq kind`), no payloads.
pub fn defect_body(
    project: &str,
    v: &liveness::Violation,
    repaired: bool,
    slice: &[(i64, String)],
    now: TsUs,
) -> Map<String, Value> {
    let events: String = slice.iter().map(|(seq, kind)| format!("- {seq} {kind}\n")).collect();
    let description = format!(
        "The watchdog found run {run} in status `{status}` at {at} holding none of the liveness conditions L1 to L4 \
         (no live attempt, nothing scheduled, no open wait, no queued step). It evaluated the run again from its \
         latest completed step: {outcome}.\n\nThe run's last journal events:\n{events}\nFind why the run stalled \
         and propose a fix to the code or the policy.",
        run = v.run_id,
        status = v.status,
        at = kordlet_types::rfc3339(now),
        outcome = if repaired {
            "the run moved on"
        } else {
            "the run is still stalled"
        },
        events = if events.is_empty() {
            "- none found\n".to_string()
        } else {
            events
        },
    );
    let body = serde_json::json!({"project": project, "title": defect_title(&v.run_id),
        "description": description, "lane": "backlog"});
    body.as_object().cloned().unwrap_or_default()
}

/// The last [`SLICE_EVENTS`] events of a run's stream among the journal's most recent ones.
fn run_slice(journal: &kordlet_journal::Journal, run_id: &str) -> Vec<(i64, String)> {
    let read = journal.readers();
    let head = read.head().ok().flatten().map_or(0, |c| c.seq);
    let stream = format!("run:{run_id}");
    let mut found: Vec<(i64, String)> = read
        .events_after((head - SLICE_SCAN).max(0), SLICE_SCAN as usize)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.stream == stream)
        .map(|e| (e.seq, e.kind.clone()))
        .collect();
    let keep = found.len().saturating_sub(SLICE_EVENTS);
    found.drain(..keep);
    found
}

/// What one sweep keeps between sweeps.
#[derive(Debug, Default)]
pub struct Sweep {
    pub recorded: Recorded,
}

/// One sweep: due waits cleared or escalated, then each fresh liveness violation repaired, recorded and filed as a
/// defect card on `project` (bounded, [`defects_filed_today`]).
pub async fn sweep_once(handle: &crate::Handle, state: &mut Sweep, project: Option<&str>, now: TsUs) {
    // `RecoveryLadders`: a stop that names a default nobody answered by its time takes it (and says so). With the flag
    // off a stop waits for the owner, as v1's blocked run does.
    if handle.config().flags.on(Flag::RecoveryLadders) {
        let live = handle.live();
        for wait_id in kordlet_domain::wait::defaults_due(&*live, now) {
            let _ = handle
                .submit(Submission::new(
                    Command::Wait(kordlet_domain::wait::Cmd::TakeDefault { wait_id }),
                    Actor::new("system"),
                ))
                .await;
        }
    }
    let live = handle.live();
    for (wait_id, owner) in kordlet_domain::wait::due(&*live, now) {
        let cmd = if owner {
            kordlet_domain::wait::Cmd::Escalate { wait_id }
        } else {
            kordlet_domain::wait::Cmd::Clear {
                wait_id,
                by: "timer".into(),
            }
        };
        let _ = handle
            .submit(Submission::new(Command::Wait(cmd), Actor::new("system")))
            .await;
    }
    let found = state.recorded.fresh(liveness::check_liveness(&*live, now), now);
    if found.is_empty() {
        return;
    }
    for v in &found {
        let _ = handle
            .submit(Submission::new(
                Command::Run(kordlet_domain::command::run::Cmd::Reevaluate {
                    run_id: v.run_id.clone(),
                }),
                Actor::new("system"),
            ))
            .await;
    }
    let events: Vec<NewEvent> = found.iter().map(violation_event).collect();
    let journal = handle.journal().clone();
    let _ = tokio::task::spawn_blocking(move || {
        journal
            .writer()
            .submit(move |tx| tx.append(events, now).map(|_| ()))
            .wait()
    })
    .await;
    let Some(project) = project else {
        return;
    };
    let live = handle.live();
    let still: Vec<String> = liveness::check_liveness(&*live, now)
        .into_iter()
        .map(|v| v.run_id)
        .collect();
    let cards: Vec<Value> = live
        .docs_of(&kordlet_domain::entities::card::KIND)
        .into_iter()
        .map(|c| c.doc)
        .collect();
    let filed: std::collections::BTreeSet<String> = cards
        .iter()
        .filter(|c| c.get("project").and_then(Value::as_str) == Some(project))
        .filter_map(|c| c.get("title").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut today = defects_filed_today(&cards, project, now);
    for v in &found {
        if filed.contains(&defect_title(&v.run_id)) || today >= DEFECT_CARDS_PER_DAY {
            continue;
        }
        today += 1;
        let journal = handle.journal().clone();
        let run_id = v.run_id.clone();
        let slice = tokio::task::spawn_blocking(move || run_slice(&journal, &run_id))
            .await
            .unwrap_or_default();
        let body = defect_body(project, v, !still.contains(&v.run_id), &slice, now);
        let _ = handle
            .submit(Submission::new(
                Command::Card(kordlet_domain::command::card::Cmd::Create {
                    body,
                    actor: "system".into(),
                    terminal_permissions: Map::new(),
                }),
                Actor::new("system"),
            ))
            .await;
    }
}

/// Which runs were recorded when, so a stalled run is not recorded every ten seconds.
#[derive(Debug, Default)]
pub struct Recorded(HashMap<String, i64>);

impl Recorded {
    /// The violations to record now.
    pub fn fresh(&mut self, found: Vec<liveness::Violation>, now: TsUs) -> Vec<liveness::Violation> {
        self.0.retain(|run, _| found.iter().any(|v| &v.run_id == run));
        found
            .into_iter()
            .filter(|v| match self.0.get(&v.run_id) {
                Some(at) if now.0 - at < REPEAT_US => false,
                _ => {
                    self.0.insert(v.run_id.clone(), now.0);
                    true
                }
            })
            .collect()
    }
}

/// The `system.invariant_violation` event of a stalled run.
pub fn violation_event(v: &liveness::Violation) -> NewEvent {
    let mut detail = Map::new();
    detail.insert("status".into(), Value::String(v.status.clone()));
    detail.insert("holds".into(), Value::String("none of L1-L4".into()));
    NewEvent {
        stream: "system".to_string(),
        event: Event::System(SystemEvent::InvariantViolation(InvariantViolation {
            invariant: "liveness".into(),
            subject: Some(format!("run:{}", v.run_id)),
            detail,
        })),
        actor: "controller".into(),
        cause: None,
        corr: None,
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts the sweep when `WaitsStops` is on.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::WaitsStops) {
        return None;
    }
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    let project = crate::objectives::self_project(&deps.config.domain);
    let task = tokio::spawn(async move {
        let mut state = Sweep::default();
        loop {
            tokio::time::sleep(SWEEP).await;
            sweep_once(&handle, &mut state, project.as_deref(), clock.now()).await;
        }
    });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(run: &str) -> liveness::Violation {
        liveness::Violation {
            run_id: run.into(),
            status: "implementing".into(),
        }
    }

    #[test]
    fn a_stalled_run_is_recorded_once_an_hour_and_again_after_it_recovered_and_stalled() {
        let mut r = Recorded::default();
        let t = TsUs(1_000 * TsUs::SECOND);
        assert_eq!(r.fresh(vec![v("run-1")], t).len(), 1);
        assert!(r.fresh(vec![v("run-1")], TsUs(t.0 + 10 * TsUs::SECOND)).is_empty());
        assert_eq!(r.fresh(vec![v("run-1")], TsUs(t.0 + REPEAT_US)).len(), 1);
        // It recovered (not found), then stalled again: recorded at once.
        assert!(r.fresh(vec![], TsUs(t.0 + REPEAT_US + 1)).is_empty());
        assert_eq!(r.fresh(vec![v("run-1")], TsUs(t.0 + REPEAT_US + 2)).len(), 1);
        let e = violation_event(&v("run-9"));
        assert_eq!(e.event.kind(), "system.invariant_violation");
    }

    // At most DEFECT_CARDS_PER_DAY cards a day, counted again the next day; one title per run.
    #[test]
    fn defect_cards_are_bounded_per_day_and_named_per_run() {
        let t = kordlet_types::parse_rfc3339("2026-03-04T12:00:00Z").unwrap();
        let card =
            |title: String, at: &str| serde_json::json!({"project": "kordlet", "title": title, "created_at": at});
        let cards = vec![
            card(defect_title("run-1"), "2026-03-04T01:00:00+00:00"),
            card(defect_title("run-2"), "2026-03-04T23:00:00Z"),
            card(defect_title("run-3"), "2026-03-03T23:59:00Z"),
            card("Another card".into(), "2026-03-04T02:00:00Z"),
            serde_json::json!({"project": "demo", "title": defect_title("run-4"), "created_at": "2026-03-04T02:00:00Z"}),
        ];
        assert_eq!(
            defects_filed_today(&cards, "kordlet", t),
            2,
            "today's, on the project, by title"
        );
        assert_eq!(defect_title("run-1"), defect_title("run-1"));
        assert_ne!(defect_title("run-1"), defect_title("run-2"));
        let body = defect_body("kordlet", &v("run-1"), false, &[(7, "job.completed".into())], t);
        assert_eq!(body["project"], "kordlet");
        let text = body["description"].as_str().unwrap();
        assert!(
            text.contains("- 7 job.completed") && text.contains("still stalled"),
            "{text}"
        );
    }
}
