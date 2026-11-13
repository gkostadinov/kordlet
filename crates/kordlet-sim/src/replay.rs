//! Counterfactual journal replay: evaluates a decision policy on recorded history for free (`ARCHITECTURE.md` 4.14,
//! 7.9). The first learning deliverable.
//!
//! External facts are taken from the journal: which steps failed, with what category, when, and what the next
//! attempt of the same step kind did after each recovery action. Decisions are recomputed with the candidate
//! [`Policy`]. A failure lineage is a chain of recovery decisions linked by the retried job (`job_id` ->
//! `next_job_id`). Where the candidate picks the recorded action the history holds. Where it diverges, the scripted
//! world continues from the recorded outcomes of matching step kinds: the chance that an action resolves a failure of
//! that category is what the journal shows for it elsewhere, and a lineage the candidate stops early ends in an owner
//! action. The first divergence is reported.
//!
//! The report compares owner actions, budget use (applied remedies) and flow efficiency (executing time over run
//! time, from the time ledger's fold of the same events) between history and the candidate. A policy whose budgets
//! pass a frozen ceiling is rejected before anything is replayed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use kordlet_domain::ledger::{CardFacts, LedgerIndex, SpanKind};
use kordlet_domain::recovery::decide::RecoveryAction;
use kordlet_domain::recovery::ladders::{self, CEILINGS, Table};
use kordlet_types::{Envelope, TsUs};
use serde::Serialize;
use serde_json::Value;

/// A decision policy to replay.
#[derive(Debug, Clone)]
pub enum Policy {
    /// What happened: replays history exactly.
    Recorded,
    /// Recovery ladders as data.
    Ladders(Box<Table>),
}

/// Why a policy was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("the policy does not parse: {0}")]
    Parse(String),
    #[error("budget {budget} is {limit}, above its frozen ceiling {ceiling}")]
    AboveCeiling { budget: String, limit: i64, ceiling: i64 },
}

impl Policy {
    /// The builtin ladders.
    pub fn builtin() -> Policy {
        Policy::Ladders(Box::new(ladders::builtin().clone()))
    }

    /// A ladder table in the format of `kits/builtin/recovery.toml`. Budgets above a frozen ceiling are refused
    /// here, before replay; the controller would clamp them silently, so a replay would not show what the file says.
    pub fn parse(text: &str) -> Result<Policy, PolicyError> {
        for (budget, limit) in budgets_of(text)? {
            let ceiling = CEILINGS
                .iter()
                .find(|(name, _)| *name == budget)
                .map(|(_, c)| *c)
                .ok_or_else(|| PolicyError::Parse(format!("unknown budget class {budget:?}")))?;
            if limit > ceiling {
                return Err(PolicyError::AboveCeiling { budget, limit, ceiling });
            }
        }
        Ok(Policy::Ladders(Box::new(
            ladders::parse(text).map_err(PolicyError::Parse)?,
        )))
    }
}

/// The `name = integer` lines of the table's `[budgets]` section, as written (before any clamping).
fn budgets_of(text: &str) -> Result<Vec<(String, i64)>, PolicyError> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in text.lines().map(|l| l.split('#').next().unwrap_or("").trim()) {
        if line.starts_with('[') {
            inside = line == "[budgets]";
            continue;
        }
        if !inside || line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once('=')
            .ok_or_else(|| PolicyError::Parse(format!("a budget line without a value: {line}")))?;
        let value: i64 = value
            .trim()
            .parse()
            .map_err(|_| PolicyError::Parse(format!("budget {} is not an integer", name.trim())))?;
        out.push((name.trim().trim_matches('"').to_string(), value));
    }
    Ok(out)
}

/// The journal sequences to replay, inclusive; `None` is open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Range {
    pub from: Option<i64>,
    pub to: Option<i64>,
}

impl Range {
    fn holds(&self, seq: i64) -> bool {
        self.from.is_none_or(|f| seq >= f) && self.to.is_none_or(|t| seq <= t)
    }
}

/// History against the candidate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Compared<T> {
    pub recorded: T,
    pub replayed: T,
}

/// What a replay found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReplayReport {
    /// Recovery decisions read.
    pub decisions: usize,
    /// Failure lineages (chains of decisions on one retried step).
    pub lineages: usize,
    pub owner_actions: Compared<usize>,
    /// Applied remedies (retries, failovers, repairs, replans).
    pub budget_use: Compared<usize>,
    pub flow_efficiency: Compared<Option<f64>>,
    /// Breaches found while replaying: a lineage that applied more remedies than its ladder allows.
    pub invariant_violations: Vec<String>,
    /// The sequence of the first decision the candidate made differently.
    pub diverged_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct Decision {
    seq: i64,
    job: String,
    next_job: Option<String>,
    category: String,
    action: RecoveryAction,
}

fn text<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn decisions(events: &[Envelope], range: Range) -> Vec<Decision> {
    events
        .iter()
        .filter(|e| range.holds(e.seq))
        .filter_map(|e| {
            let action = RecoveryAction::parse(e.kind.strip_prefix("recovery.")?)?;
            let data = e.payload.get("data").unwrap_or(&Value::Null);
            Some(Decision {
                seq: e.seq,
                job: text(data, "job_id")?.to_string(),
                next_job: text(data, "next_job_id").map(str::to_string),
                category: text(data, "category").unwrap_or("").to_string(),
                action,
            })
        })
        .collect()
}

/// Chains of decisions linked by the retried job, in time order.
fn lineages(all: &[Decision]) -> Vec<Vec<&Decision>> {
    let by_job: HashMap<&str, &Decision> = all.iter().map(|d| (d.job.as_str(), d)).collect();
    let continued: BTreeSet<&str> = all.iter().filter_map(|d| d.next_job.as_deref()).collect();
    let mut out = Vec::new();
    for start in all.iter().filter(|d| !continued.contains(d.job.as_str())) {
        let mut chain = vec![start];
        let mut seen = BTreeSet::from([start.job.as_str()]);
        while let Some(next) = chain
            .last()
            .and_then(|d| d.next_job.as_deref())
            .and_then(|j| by_job.get(j))
        {
            if !seen.insert(next.job.as_str()) {
                break;
            }
            chain.push(next);
        }
        out.push(chain);
    }
    out.sort_by_key(|c| c[0].seq);
    out
}

fn is_applied(a: RecoveryAction) -> bool {
    a.is_applied()
}

/// How often an action resolved a failure of a category in the recorded history: the job it queued succeeded.
fn outcomes(all: &[Decision], succeeded: &BTreeSet<String>) -> BTreeMap<(String, String), (usize, usize)> {
    let mut out: BTreeMap<(String, String), (usize, usize)> = BTreeMap::new();
    for d in all.iter().filter(|d| is_applied(d.action)) {
        let entry = out
            .entry((d.category.clone(), d.action.as_str().to_string()))
            .or_default();
        entry.1 += 1;
        if d.next_job.as_ref().is_some_and(|j| succeeded.contains(j)) {
            entry.0 += 1;
        }
    }
    out
}

/// The replayed course of one lineage: applied remedies, whether it ended in an owner action, and the first
/// divergence.
struct Course {
    applied: usize,
    owner: bool,
    diverged: Option<i64>,
    violation: Option<String>,
}

fn replay_lineage(
    chain: &[&Decision],
    table: &Table,
    stats: &BTreeMap<(String, String), (usize, usize)>,
    resolved: bool,
) -> Course {
    let mut applied = 0usize;
    for (i, d) in chain.iter().enumerate() {
        let (class, code) = ladders::code_of(None, &d.category);
        let Some(ladder) = table.ladder_for(class, &code) else {
            // No ladder for it: the candidate does what history did.
            applied += usize::from(is_applied(d.action));
            continue;
        };
        let candidate = if applied as i64 >= ladder.limit && ladder.limit > 0 {
            RecoveryAction::Stop
        } else {
            ladders::step(ladder, applied).action
        };
        if candidate == d.action {
            applied += usize::from(is_applied(candidate));
            continue;
        }
        // Diverged. Stopping where history went on ends the lineage with the owner.
        if candidate == RecoveryAction::Stop {
            return Course {
                applied,
                owner: true,
                diverged: Some(d.seq),
                violation: None,
            };
        }
        // Going on where history did something else: the scripted world answers from recorded outcomes of the
        // same category and action, rung by rung, until the failure is resolved or the ladder stops.
        let mut used = applied;
        let mut rungs = 0;
        loop {
            let step = if used as i64 >= ladder.limit && ladder.limit > 0 {
                RecoveryAction::Stop
            } else {
                ladders::step(ladder, used).action
            };
            if step == RecoveryAction::Stop {
                return Course {
                    applied: used,
                    owner: true,
                    diverged: Some(d.seq),
                    violation: None,
                };
            }
            if !is_applied(step) {
                // A wait: history's later decisions, if any, say what happened after it.
                return Course {
                    applied: used,
                    owner: chain[i..].last().is_some_and(|l| l.action == RecoveryAction::Stop) && !resolved,
                    diverged: Some(d.seq),
                    violation: None,
                };
            }
            used += 1;
            rungs += 1;
            let (won, tried) = stats
                .get(&(d.category.clone(), step.as_str().to_string()))
                .copied()
                .unwrap_or((0, 0));
            if tried > 0 && won * 2 >= tried {
                let violation = (ladder.limit > 0 && used as i64 > ladder.limit).then(|| {
                    format!(
                        "lineage at seq {} applied {used} remedies, ladder allows {}",
                        d.seq, ladder.limit
                    )
                });
                return Course {
                    applied: used,
                    owner: false,
                    diverged: Some(d.seq),
                    violation,
                };
            }
            if rungs > ladder.remedies.len() + ladder.limit.max(0) as usize {
                return Course {
                    applied: used,
                    owner: true,
                    diverged: Some(d.seq),
                    violation: None,
                };
            }
        }
    }
    Course {
        applied,
        owner: chain.last().is_some_and(|d| d.action == RecoveryAction::Stop),
        diverged: None,
        violation: None,
    }
}

/// Flow efficiency of the runs the events tell of: executing time over run time, and the owner waits after each
/// recorded stop (from the stop to the run's next event), by the stop's sequence.
fn flow(events: &[Envelope], range: Range) -> (i64, i64, BTreeMap<i64, i64>) {
    let mut index = LedgerIndex::new();
    let mut runs: BTreeMap<String, (TsUs, TsUs)> = BTreeMap::new();
    let mut next_after_stop: BTreeMap<i64, i64> = BTreeMap::new();
    let mut open_stops: HashMap<String, (i64, TsUs)> = HashMap::new();
    for e in events.iter().filter(|e| range.holds(e.seq)) {
        index.ingest_envelope(e);
        let Some(run) = text(&e.payload, "run_id") else {
            continue;
        };
        let span = runs.entry(run.to_string()).or_insert((e.ts, e.ts));
        span.1 = span.1.max(e.ts);
        if let Some((seq, at)) = open_stops.remove(run) {
            next_after_stop.insert(seq, e.ts.since(at));
        }
        if e.kind == "recovery.stop" {
            open_stops.insert(run.to_string(), (e.seq, e.ts));
        }
    }
    let (mut exec, mut wall) = (0, 0);
    for (run, (start, end)) in &runs {
        let ledger = index.card(
            &CardFacts {
                card_id: run.clone(),
                run_ids: vec![run.clone()],
                created: *start,
                ended: Some(*end),
            },
            *end,
        );
        let totals = ledger.totals();
        exec += totals.get(&SpanKind::ExecutingAgent).copied().unwrap_or(0)
            + totals.get(&SpanKind::ExecutingCommand).copied().unwrap_or(0);
        wall += ledger.wall_us();
    }
    (exec, wall, next_after_stop)
}

/// Replays the recovery decisions of `events` (a journal's envelopes in sequence order) in `range` with `policy`.
pub fn replay(events: &[Envelope], range: Range, policy: &Policy) -> ReplayReport {
    let all = decisions(events, range);
    let chains = lineages(&all);
    let succeeded: BTreeSet<String> = events
        .iter()
        .filter(|e| e.kind == "job.succeeded")
        .filter_map(|e| {
            e.payload
                .get("data")
                .and_then(|d| text(d, "job_id"))
                .map(str::to_string)
        })
        .collect();
    let stats = outcomes(&all, &succeeded);
    let recorded_owner = chains
        .iter()
        .filter(|c| c.last().is_some_and(|d| d.action == RecoveryAction::Stop))
        .count();
    let recorded_budget = all.iter().filter(|d| is_applied(d.action)).count();
    let (exec, wall, owner_waits) = flow(events, range);
    let recorded_flow = (wall > 0).then(|| exec as f64 / wall as f64);
    let mut report = ReplayReport {
        decisions: all.len(),
        lineages: chains.len(),
        owner_actions: Compared {
            recorded: recorded_owner,
            replayed: recorded_owner,
        },
        budget_use: Compared {
            recorded: recorded_budget,
            replayed: recorded_budget,
        },
        flow_efficiency: Compared {
            recorded: recorded_flow,
            replayed: recorded_flow,
        },
        invariant_violations: Vec::new(),
        diverged_at: None,
    };
    let Policy::Ladders(table) = policy else {
        return report;
    };
    let median_wait = {
        let mut waits: Vec<i64> = owner_waits.values().copied().collect();
        waits.sort_unstable();
        waits.get(waits.len() / 2).copied().unwrap_or(0)
    };
    let (mut owner, mut budget, mut saved_wait) = (0usize, 0usize, 0i64);
    for chain in &chains {
        let resolved = chain
            .last()
            .and_then(|d| d.next_job.as_ref())
            .is_some_and(|j| succeeded.contains(j));
        let course = replay_lineage(chain, table, &stats, resolved);
        let recorded_stop = chain.last().filter(|d| d.action == RecoveryAction::Stop);
        match (recorded_stop, course.owner) {
            (Some(stop), false) => saved_wait += owner_waits.get(&stop.seq).copied().unwrap_or(median_wait),
            (None, true) => saved_wait -= median_wait,
            _ => {}
        }
        owner += usize::from(course.owner);
        budget += course.applied;
        if let Some(v) = course.violation {
            report.invariant_violations.push(v);
        }
        if let Some(at) = course.diverged {
            report.diverged_at = Some(report.diverged_at.map_or(at, |d: i64| d.min(at)));
        }
    }
    report.owner_actions.replayed = owner;
    report.budget_use.replayed = budget;
    let replayed_wall = wall - saved_wait;
    report.flow_efficiency.replayed = (replayed_wall > 0).then(|| exec as f64 / replayed_wall as f64);
    report
}

#[cfg(test)]
mod tests {
    use kordlet_domain::recovery::ladders::step;
    use kordlet_types::FailureClass;
    use serde_json::json;

    use super::*;

    const T0: i64 = 1_800_000_000 * TsUs::SECOND;

    struct Journal {
        events: Vec<Envelope>,
    }

    impl Journal {
        fn new() -> Journal {
            Journal { events: Vec::new() }
        }

        fn push(&mut self, seconds: i64, kind: &str, run: &str, data: Value) {
            let seq = self.events.len() as i64 + 1;
            self.events.push(Envelope {
                seq,
                v1_cursor: Some(seq),
                id: format!("e{seq}"),
                ts: TsUs(T0 + seconds * TsUs::SECOND),
                stream: format!("run:{run}"),
                stream_rev: seq,
                kind: kind.into(),
                ver: 1,
                actor: "system".into(),
                cause: None,
                corr: None,
                epoch: 1,
                payload: json!({"run_id": run, "data": data}),
                payload_sha256: [0; 32],
                prev_hash: [0; 32],
                hash: [0; 32],
            });
        }

        /// A run whose step fails `fails` times with `category`, each failure decided by `decide(used)`, then (when
        /// it did not stop) succeeds.
        fn lineage(&mut self, run: &str, category: &str, fails: usize, decide: &dyn Fn(usize) -> RecoveryAction) {
            let mut t = self.events.len() as i64 * 100;
            self.push(t, "run.created", run, json!({}));
            let mut job = format!("{run}-job-0");
            self.push(t, "job.queued", run, json!({"job_id": job, "stage": "implement"}));
            let mut used = 0;
            for n in 0..fails {
                t += 10;
                self.push(
                    t,
                    "job.started",
                    run,
                    json!({"job_id": job, "stage": "implement", "machine": "m"}),
                );
                t += 50;
                self.push(t, "job.failed", run, json!({"job_id": job, "stage": "implement"}));
                let action = decide(used);
                let next = format!("{run}-job-{}", n + 1);
                let next_field = if action.is_applied() { json!(next) } else { Value::Null };
                self.push(
                    t,
                    &format!("recovery.{}", action.as_str()),
                    run,
                    json!({"job_id": job, "next_job_id": next_field, "category": category}),
                );
                if action == RecoveryAction::Stop {
                    t += 600;
                    self.push(t, "run.blocked", run, json!({}));
                    return;
                }
                used += usize::from(action.is_applied());
                job = next;
                self.push(t, "job.queued", run, json!({"job_id": job, "stage": "implement"}));
            }
            t += 10;
            self.push(
                t,
                "job.started",
                run,
                json!({"job_id": job, "stage": "implement", "machine": "m"}),
            );
            t += 40;
            self.push(t, "job.succeeded", run, json!({"job_id": job, "stage": "implement"}));
            self.push(t, "run.completed", run, json!({}));
        }
    }

    fn incumbent(category: &str) -> impl Fn(usize) -> RecoveryAction {
        let (class, code) = ladders::code_of(None, category);
        let ladder = ladders::builtin().ladder_for(class, &code).cloned().expect("a ladder");
        move |used| {
            if used as i64 >= ladder.limit && ladder.limit > 0 {
                RecoveryAction::Stop
            } else {
                step(&ladder, used).action
            }
        }
    }

    #[test]
    fn the_incumbent_reproduces_history_exactly() {
        let mut j = Journal::new();
        j.lineage("run-1", "network", 2, &incumbent("network"));
        j.lineage("run-2", "code", 3, &incumbent("code"));
        j.lineage("run-3", "authentication", 4, &incumbent("authentication"));
        for policy in [Policy::builtin(), Policy::Recorded] {
            let report = replay(&j.events, Range::default(), &policy);
            assert_eq!(report.lineages, 3);
            assert_eq!(report.diverged_at, None, "{report:?}");
            assert_eq!(report.owner_actions.recorded, report.owner_actions.replayed);
            assert_eq!(report.budget_use.recorded, report.budget_use.replayed);
            assert_eq!(report.flow_efficiency.recorded, report.flow_efficiency.replayed);
            assert!(report.invariant_violations.is_empty());
        }
    }

    #[test]
    fn a_planted_better_ladder_saves_an_owner_action() {
        let mut j = Journal::new();
        // History: network failures are stopped at once (an owner action each time)...
        j.lineage("run-1", "network", 1, &|_| RecoveryAction::Stop);
        // ...and elsewhere a retry of the same category resolved them.
        j.lineage("run-2", "network", 1, &|_| RecoveryAction::Retry);
        j.lineage("run-3", "network", 1, &|_| RecoveryAction::Retry);
        let candidate = Policy::parse(
            r#"
            [budgets]
            infrastructure = 3
            [[class]]
            class = "transient"
            remedies = ["nudge_session", "owner_item:owner.decision"]
            budget = "infrastructure"
            default = "park_until"
            default_after_s = 600
            "#,
        )
        .expect("the candidate parses");
        let report = replay(&j.events, Range::default(), &candidate);
        assert_eq!(report.owner_actions.recorded, 1);
        assert_eq!(report.owner_actions.replayed, 0, "{report:?}");
        assert!(report.diverged_at.is_some());
        let (Some(before), Some(after)) = (report.flow_efficiency.recorded, report.flow_efficiency.replayed) else {
            panic!("flow efficiency: {report:?}");
        };
        assert!(after > before, "saving the owner wait raises flow efficiency");
        assert_eq!(ladders::code_of(None, "network").0, FailureClass::Transient);
    }

    #[test]
    fn a_policy_above_a_frozen_ceiling_is_rejected_before_replay() {
        let err = Policy::parse("[budgets]\ncode = 11\n").unwrap_err();
        assert_eq!(
            err,
            PolicyError::AboveCeiling {
                budget: "code".into(),
                limit: 11,
                ceiling: 10
            }
        );
        assert!(matches!(Policy::parse("not toml ["), Err(PolicyError::Parse(_))));
    }

    #[test]
    fn a_range_limits_the_decisions_read() {
        let mut j = Journal::new();
        j.lineage("run-1", "network", 2, &incumbent("network"));
        let first = j.events.len() as i64;
        j.lineage("run-2", "code", 2, &incumbent("code"));
        let report = replay(
            &j.events,
            Range {
                from: Some(first + 1),
                to: None,
            },
            &Policy::Recorded,
        );
        assert_eq!(report.lineages, 1);
        assert_eq!(report.decisions, 2);
    }
}
