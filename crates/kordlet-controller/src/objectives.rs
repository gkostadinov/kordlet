//! Objectives: the weekly report of the time ledger's measures, and a card on the Kordlet project for every
//! objective a week broke (`ARCHITECTURE.md` 4.13). Flag `TimeLedger`.
//!
//! The measures come from the cards' span documents (`kordlet_domain::ledger::metrics`), which keep weekly buckets,
//! so the report needs no journal scan. Once an hour the service looks whether last week's report is done; if not it
//! makes it and files one card per breach on the project `controller.json` names as `self_project`. Filing is
//! idempotent by title: a breach whose card already exists on that project is not filed again, so a restart in the
//! middle of a report files nothing twice. With no `self_project` the report is still served
//! (`GET /api/v2/time/objectives`) and nothing is filed.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kordlet_domain::command::card::Cmd as CardCmd;
use kordlet_domain::ledger::{self, Metrics, SpanKind};
use kordlet_domain::{Actor, Command, Submission};
use kordlet_types::api::time::{BreachAnswer, MetricsAnswer, ObjectivesReport};
use kordlet_types::{Flag, TsUs, rfc3339};
use serde_json::{Map, Value, json};

/// How often the service looks whether last week's report is due.
pub const CHECK: Duration = Duration::from_secs(3600);

const DAY_US: i64 = 86_400 * TsUs::SECOND;
const WEEK_US: i64 = 7 * DAY_US;

fn seconds(us: i64) -> f64 {
    us as f64 / TsUs::SECOND as f64
}

fn seconds_by(map: BTreeMap<String, i64>) -> BTreeMap<String, f64> {
    map.into_iter().map(|(k, us)| (k, seconds(us))).collect()
}

/// The measures as the API answers them.
pub fn answer(m: &Metrics) -> MetricsAnswer {
    MetricsAnswer {
        cards: m.cards,
        wall_clock_s: seconds(m.wall_us),
        totals: m
            .totals
            .iter()
            .map(|(k, us)| (k.as_str().to_string(), seconds(*us)))
            .collect(),
        flow_efficiency: m.flow_efficiency(),
        queue_wait_s: seconds_by(m.causes(SpanKind::Queued)),
        owner_wait_s: seconds_by(m.causes(SpanKind::WaitingOwner)),
        recovering_s: seconds_by(m.causes(SpanKind::Recovering)),
        landing_iterations: m.landing_iterations(),
        repair_rounds: m.repair_rounds(),
        owner_waits: m.owner_waits(),
        unattributed_s: seconds(m.unattributed_us()),
    }
}

/// Year, month and day of a day number since 1970-01-01 (proleptic Gregorian).
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// The ISO week a Monday starts, as `2026-W46`: the week belongs to the year of its Thursday.
pub fn iso_week(monday: TsUs) -> String {
    let thursday = monday.0.div_euclid(DAY_US) + 3;
    let (year, _, _) = civil(thursday);
    let jan1 = (0..400)
        .map(|back| thursday - back)
        .find(|d| civil(*d).1 == 1 && civil(*d).2 == 1)
        .unwrap_or(thursday);
    format!("{year}-W{:02}", (thursday - jan1) / 7 + 1)
}

/// The report of the week that starts at `week` over every card's span document, with open spans counted to `now`.
pub fn report(span_docs: &[Value], week: TsUs, now: TsUs) -> ObjectivesReport {
    let monday = ledger::week_of(week);
    let m = ledger::metrics(span_docs, monday, now);
    ObjectivesReport {
        week: iso_week(monday),
        start: rfc3339(monday),
        end: rfc3339(TsUs(monday.0 + WEEK_US)),
        metrics: answer(&m),
        breaches: ledger::breaches(&m)
            .into_iter()
            .map(|b| BreachAnswer {
                objective: b.objective.to_string(),
                value: b.value,
                limit: b.limit,
                at_most: b.at_most,
                card_id: None,
            })
            .collect(),
        queue_basis: "ready_at".into(),
    }
}

/// The title of a breach's card; the filing is idempotent on it.
pub fn breach_title(breach: &BreachAnswer, week: &str) -> String {
    format!("Objective breach: {} in {week}", breach.objective)
}

fn card_body(breach: &BreachAnswer, report: &ObjectivesReport, project: &str) -> Map<String, Value> {
    let bound = if breach.at_most { "at most" } else { "at least" };
    let description = format!(
        "The weekly objectives report for {week} found {objective} at {value:.3}; the objective is {bound} {limit}.\n\n\
         Cards with time that week: {cards}. Flow efficiency: {flow}. Unattributed time: {unattributed} s.\n\n\
         Find what made the week miss the objective and propose a change to the policy, the kit or the code.",
        week = report.week,
        objective = breach.objective,
        value = breach.value,
        limit = breach.limit,
        cards = report.metrics.cards,
        flow = report
            .metrics
            .flow_efficiency
            .map_or_else(|| "none".to_string(), |f| format!("{f:.3}")),
        unattributed = report.metrics.unattributed_s,
    );
    let body = json!({"project": project, "title": breach_title(breach, &report.week), "description": description,
        "lane": "backlog"});
    body.as_object().cloned().unwrap_or_default()
}

/// The card bodies to file on `project` for the report's breaches, leaving out those already filed (a card with the
/// same title on that project, in any lane, deleted or not).
pub fn to_file(report: &ObjectivesReport, cards: &[Value], project: &str) -> Vec<Map<String, Value>> {
    let filed: BTreeSet<&str> = cards
        .iter()
        .filter(|c| c.get("project").and_then(Value::as_str) == Some(project))
        .filter_map(|c| c.get("title").and_then(Value::as_str))
        .collect();
    report
        .breaches
        .iter()
        .filter(|b| !filed.contains(breach_title(b, &report.week).as_str()))
        .map(|b| card_body(b, report, project))
        .collect()
}

/// The project breach cards are filed on: `self_project` in `controller.json`.
pub fn self_project(config: &kordlet_domain::config::Config) -> Option<String> {
    config
        .v1
        .get("self_project")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts the weekly report when `TimeLedger` is on.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::TimeLedger) {
        return None;
    }
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    let project = self_project(&deps.config.domain);
    let task = tokio::spawn(async move {
        let mut done: BTreeSet<i64> = BTreeSet::new();
        loop {
            tokio::time::sleep(CHECK).await;
            let now = clock.now();
            let last = TsUs(ledger::week_of(now).0 - WEEK_US);
            if done.contains(&last.0) {
                continue;
            }
            let live = handle.live();
            let docs: Vec<Value> = live.docs_of(&ledger::KIND).into_iter().map(|d| d.doc).collect();
            let report = report(&docs, last, now);
            let mut filed_all = true;
            if let Some(project) = &project {
                let cards: Vec<Value> = live
                    .docs_of(&kordlet_domain::entities::card::KIND)
                    .into_iter()
                    .map(|d| d.doc)
                    .collect();
                for body in to_file(&report, &cards, project) {
                    let filed = handle
                        .submit(Submission::new(
                            Command::Card(CardCmd::Create {
                                body,
                                actor: "system".into(),
                                terminal_permissions: Map::new(),
                            }),
                            Actor::new("system"),
                        ))
                        .await;
                    filed_all &= filed.is_ok();
                }
            }
            // A card that could not be filed is tried again at the next look.
            if filed_all {
                done.insert(last.0);
            }
        }
    });
    Some(crate::ServiceHandle {
        name: "objectives",
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use kordlet_types::events::span::{SpanClosed, SpanEvent};
    use kordlet_types::{EntityDoc, parse_rfc3339};

    use super::*;

    fn monday() -> TsUs {
        parse_rfc3339("2026-11-09T00:00:00Z").expect("a date")
    }

    fn doc(spans: &[(&str, &str, i64, i64)]) -> Value {
        let mut doc = EntityDoc {
            kind: ledger::KIND,
            id: "card-1".into(),
            rev: 0,
            status: None,
            doc: json!({}),
        };
        for (kind, cause, from, to) in spans {
            let event = SpanEvent::Closed(SpanClosed {
                card_id: "card-1".into(),
                step_id: None,
                kind: (*kind).into(),
                cause: (*cause).into(),
                start: TsUs(monday().0 + from * TsUs::SECOND),
                end: TsUs(monday().0 + to * TsUs::SECOND),
            });
            kordlet_domain::ledger::fold_span(&mut doc, &event);
        }
        doc.doc
    }

    #[test]
    fn iso_weeks_belong_to_the_year_of_their_thursday() {
        assert_eq!(iso_week(monday()), "2026-W46");
        assert_eq!(iso_week(parse_rfc3339("2025-12-29T00:00:00Z").unwrap()), "2026-W01");
        assert_eq!(iso_week(parse_rfc3339("2020-12-28T00:00:00Z").unwrap()), "2020-W53");
        assert_eq!(iso_week(parse_rfc3339("2027-01-04T00:00:00Z").unwrap()), "2027-W01");
    }

    #[test]
    fn a_week_that_waited_on_the_owner_files_one_card_per_breach_once() {
        let docs = [doc(&[
            ("queued", "no_slot", 0, 100),
            ("executing.agent", "implement@m", 100, 200),
            ("waiting.owner", "decide", 200, 1000),
        ])];
        let report = report(&docs, monday(), TsUs(monday().0 + WEEK_US));
        assert_eq!(report.week, "2026-W46");
        assert_eq!(report.metrics.cards, 1);
        assert_eq!(report.metrics.wall_clock_s, 1000.0);
        assert_eq!(report.metrics.queue_wait_s.get("no_slot"), Some(&100.0));
        assert_eq!(report.metrics.flow_efficiency, Some(0.1));
        let names: Vec<&str> = report.breaches.iter().map(|b| b.objective.as_str()).collect();
        assert_eq!(names, ["flow_efficiency", "owner_wait_share"]);
        let bodies = to_file(&report, &[], "kordlet");
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["project"], "kordlet");
        assert_eq!(bodies[0]["title"], "Objective breach: flow_efficiency in 2026-W46");
        // Filed once: the same title on the project is not filed again; on another project it does not count.
        let filed = [
            json!({"project": "kordlet", "title": "Objective breach: flow_efficiency in 2026-W46"}),
            json!({"project": "other", "title": "Objective breach: owner_wait_share in 2026-W46"}),
        ];
        let again = to_file(&report, &filed, "kordlet");
        assert_eq!(again.len(), 1);
        assert_eq!(again[0]["title"], "Objective breach: owner_wait_share in 2026-W46");
    }

    #[test]
    fn a_quiet_week_breaks_nothing() {
        let report = report(&[doc(&[])], monday(), TsUs(monday().0 + WEEK_US));
        assert_eq!(report.metrics.cards, 0);
        assert!(report.breaches.is_empty());
        assert!(report.metrics.flow_efficiency.is_none());
    }

    #[test]
    fn the_breach_project_is_self_project() {
        let mut config = kordlet_domain::config::Config::default();
        assert_eq!(self_project(&config), None);
        config.v1.insert("self_project".into(), json!("kordlet"));
        assert_eq!(self_project(&config).as_deref(), Some("kordlet"));
    }
}
