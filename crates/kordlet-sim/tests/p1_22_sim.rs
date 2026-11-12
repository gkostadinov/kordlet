//! The simulator end to end: a scripted trivial flow on the stubbed deciders, 10,000 random schedules against the
//! built-in invariants, reproducibility per seed, and planted bugs that each invariant must catch.

use std::thread;

use kordlet_domain::engine::Decision;
use kordlet_domain::{Ctx, Rejection, Reply, Submission};
use kordlet_sim::fault::Fault;
use kordlet_sim::invariant::BUDGET_STOP;
use kordlet_sim::provider::ProviderProfile;
use kordlet_sim::worker::StubProtocol;
use kordlet_sim::world::{Action, Decider, Flow, Outcome, Script, Sim, SimConfig};
use kordlet_types::Event;
use serde_json::{Value, json};

fn reliable() -> SimConfig {
    SimConfig {
        provider: ProviderProfile {
            fail_per_mille: 0,
            ..ProviderProfile::default()
        },
        fault_per_mille: 0,
        ..SimConfig::default()
    }
}

#[test]
fn a_scripted_trivial_flow_completes_on_the_stubbed_deciders() {
    let flow = Flow::default();
    let mut actions = vec![Action::Poll(0), Action::Poll(1)];
    for _ in 0..12 {
        actions.extend([
            Action::Poll(0),
            Action::Poll(1),
            Action::Advance(10_000_000),
            Action::Tick,
        ]);
    }
    let script = Script::new("trivial")
        .then(flow.setup())
        .then(actions)
        .then([Action::Check]);
    let mut sim = Sim::new(7, reliable());
    let outcome = sim.run(&script);
    assert_eq!(outcome.violation, None);
    assert_eq!(outcome.done_steps, 2);
    assert_eq!(outcome.completed_runs, 1);
    assert_eq!(sim.workers().iter().map(|w| w.completed).sum::<u64>(), 2);
    assert!(sim.world().leases.is_empty(), "every lease ended with its step");
}

fn schedules(seeds: std::ops::Range<u64>) -> Vec<Outcome> {
    let flow = Flow {
        cards: 2,
        steps_per_card: 2,
        // Tight caps, so budget stops happen in the schedules too.
        spend_cap_micro_usd: 150_000,
        ..Flow::default()
    };
    let script = Script::random("random", &flow, 60);
    seeds
        .map(|seed| Sim::new(seed, SimConfig::default()).run(&script))
        .collect()
}

#[test]
fn ten_thousand_random_schedules_keep_every_builtin_invariant() {
    const SCHEDULES: u64 = 10_000;
    const THREADS: u64 = 8;
    let per = SCHEDULES / THREADS;
    let handles: Vec<_> = (0..THREADS)
        .map(|t| thread::spawn(move || schedules(t * per..(t + 1) * per)))
        .collect();
    let outcomes: Vec<Outcome> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("a schedule thread"))
        .collect();
    assert_eq!(outcomes.len() as u64, SCHEDULES);
    let failed: Vec<String> = outcomes
        .iter()
        .filter_map(|o| o.violation.as_ref().map(|v| format!("seed {}: {v}", o.seed)))
        .take(5)
        .collect();
    assert!(failed.is_empty(), "{failed:#?}");
    // The schedules exercise what they claim to.
    let faults: usize = outcomes.iter().map(|o| o.faults.len()).sum();
    let done: usize = outcomes.iter().map(|o| o.done_steps).sum();
    let completed: usize = outcomes.iter().map(|o| o.completed_runs).sum();
    assert!(faults > 10_000, "faults: {faults}");
    assert!(done > 5_000, "done steps: {done}");
    assert!(completed > 500, "completed runs: {completed}");
    for kind in [
        "drop_link",
        "crash_worker",
        "restart_controller",
        "sleep",
        "quota_exhausted",
        "move_destination",
        "lose_effect_answer",
        "fill_disk",
    ] {
        assert!(
            outcomes.iter().any(|o| o.faults.iter().any(|f| f.name() == kind)),
            "{kind}"
        );
    }
}

#[test]
fn one_seed_makes_one_run_and_another_seed_another() {
    let flow = Flow::default();
    let script = Script::random("repeat", &flow, 80);
    let a = Sim::new(42, SimConfig::default()).run(&script);
    let b = Sim::new(42, SimConfig::default()).run(&script);
    assert_eq!(a, b);
    let c = Sim::new(43, SimConfig::default()).run(&script);
    assert_ne!(a.digest, c.digest);
}

#[test]
fn time_travel_is_cheap() {
    // Three days of ticks and polls in one run: virtual time, no sleeping.
    let mut actions = Vec::new();
    for _ in 0..2_000 {
        actions.extend([Action::Advance(130_000_000), Action::Poll(0), Action::Tick]);
    }
    let script = Script::new("three days").then(Flow::default().setup()).then(actions);
    let mut sim = Sim::new(1, reliable());
    let outcome = sim.run(&script);
    assert_eq!(outcome.violation, None);
    let elapsed = sim.world().now().since(kordlet_sim::clock::DEFAULT_START);
    assert!(elapsed >= 72 * 3_600 * 1_000_000, "{elapsed}");
}

/// A planted bug: completions with a stale proof are accepted as done instead of requeued.
struct AcceptsStaleProof;

impl Decider for AcceptsStaleProof {
    fn decide(&mut self, ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
        let mut decision = StubProtocol.decide(ctx, sub)?;
        if decision.reply == Reply::V1(json!({"ok": true, "requeued": true})) {
            for event in &mut decision.events {
                if let Event::Fields(fields) = &mut event.event
                    && fields.set.get("status") == Some(&json!("queued"))
                {
                    fields.set.insert("status".into(), json!("done"));
                    fields.set.insert(
                        "result".into(),
                        json!({"proof": {"target": "acme/demo:main", "head": "stale"}}),
                    );
                }
            }
        }
        Ok(decision)
    }
}

#[test]
fn a_planted_stale_proof_bug_is_found() {
    let flow = Flow {
        steps_per_card: 1,
        ..Flow::default()
    };
    let script = Script::new("stale proof").then(flow.setup()).then([
        Action::Poll(0),
        Action::Poll(0),
        Action::Poll(0),
        Action::Advance(61_000_000),
        // Final usage goes with this heartbeat; the result is already pushed.
        Action::Poll(0),
        Action::Fault(Fault::MoveDestination {
            target: "acme/demo:main".into(),
        }),
        Action::Poll(0),
    ]);
    let honest = Sim::new(1, reliable()).run(&script);
    assert_eq!(honest.violation, None);
    assert_eq!(honest.done_steps, 0, "the honest decider requeues a stale proof");
    let outcome = Sim::new(1, reliable())
        .with_decider(Box::new(AcceptsStaleProof))
        .run(&script);
    assert_eq!(outcome.violation.map(|v| v.invariant), Some("done_with_proof"));
}

/// A planted bug: a passed cap is metered but the budget stop is never written.
struct NeverStops;

impl Decider for NeverStops {
    fn decide(&mut self, ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
        let mut decision = StubProtocol.decide(ctx, sub)?;
        for event in &mut decision.events {
            if let Event::Fields(fields) = &mut event.event {
                fields.set.remove(BUDGET_STOP);
            }
        }
        Ok(decision)
    }
}

/// A planted bug: a resent usage report is counted again.
struct CountsResends;

impl Decider for CountsResends {
    fn decide(&mut self, ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
        let mut decision = StubProtocol.decide(ctx, sub)?;
        for event in &mut decision.events {
            if let Event::Fields(fields) = &mut event.event
                && let Some(Value::Object(metered)) = fields.set.get_mut("metered")
                && let Some(Value::Array(labels)) = metered.get_mut("labels")
                && let Some(last) = labels.last().cloned()
            {
                labels.push(last);
            }
        }
        Ok(decision)
    }
}

#[test]
fn planted_budget_bugs_are_found() {
    let flow = Flow {
        spend_cap_micro_usd: 10_000,
        ..Flow::default()
    };
    let script = Script::random("budget", &flow, 60);
    let config = || SimConfig {
        fault_per_mille: 0,
        ..reliable()
    };
    let stops = Sim::new(3, config()).run(&script);
    assert_eq!(stops.violation, None);
    let never = Sim::new(3, config()).with_decider(Box::new(NeverStops)).run(&script);
    assert_eq!(never.violation.map(|v| v.invariant), Some("caps_need_budget_stop"));
    let twice = Sim::new(3, config()).with_decider(Box::new(CountsResends)).run(&script);
    assert_eq!(twice.violation.map(|v| v.invariant), Some("budget_identity"));
}

#[test]
fn a_planted_budget_cut_is_found() {
    let flow = Flow::default();
    let cut = kordlet_domain::view::fields_set(
        kordlet_domain::entities::card::KIND,
        "card-1",
        json!({"budget": {"spend_cap_micro_usd": 1, "active_cap_us": 1}})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        Vec::new(),
    );
    let script = Script::new("cut").then(flow.setup()).then([Action::Seed(vec![cut])]);
    let outcome = Sim::new(1, reliable()).run(&script);
    assert_eq!(outcome.violation.map(|v| v.invariant), Some("budgets_only_increase"));
}
