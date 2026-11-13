//! The probe service: reads the world back for effects whose outcome is unknown (`ARCHITECTURE.md` 4.8). Flag
//! `EffectReconcile`.
//!
//! Every [`SWEEP`] it looks at the effects in `unknown` or `reconciling`. Each is read back on the schedule
//! `kordlet_domain::effect::SCHEDULE_S` (immediately, 30 s, 2 min, 10 min after it was first seen uncertain) with the
//! probe its expectation calls for (`kordlet_targets::probe`), and the observation is submitted as `effect.observe`,
//! which applies the verdict. A health probe runs here, on the controller, only where the environment's
//! `health_from` names the controller; a node-side probe is the worker's (not built yet). Once the schedule is spent
//! an effect that is still not provable stays `unverifiable`: the owner's "check again" restarts it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use kordlet_domain::command::effect::Cmd;
use kordlet_domain::{Actor, Command, Submission, View};
use kordlet_types::events::effect::Expect;
use kordlet_types::{Flag, IndexArg};
use serde_json::Value;

/// How often the service looks.
pub const SWEEP: Duration = Duration::from_secs(10);

/// Which read of an effect is due: the schedule position and when the effect was first seen uncertain.
#[derive(Debug, Default)]
pub struct Due(HashMap<String, (Instant, usize)>);

impl Due {
    /// The effects whose next read is due now, from the uncertain ones seen this sweep.
    pub fn due(&mut self, uncertain: &[String], now: Instant) -> Vec<String> {
        self.0.retain(|id, _| uncertain.contains(id));
        let mut out = Vec::new();
        for id in uncertain {
            let (first, reads) = *self.0.entry(id.clone()).or_insert((now, 0));
            if let Some(at) = kordlet_domain::effect::read_back_at(reads)
                && now.duration_since(first) >= Duration::from_secs(at as u64)
            {
                self.0.insert(id.clone(), (first, reads + 1));
                out.push(id.clone());
            }
        }
        out
    }
}

/// The uncertain effects and what each expects.
fn uncertain(view: &dyn View) -> Vec<(String, Expect)> {
    ["unknown", "reconciling"]
        .iter()
        .flat_map(|s| view.query(kordlet_domain::entities::effect::STATE_INDEX, &[IndexArg::from(*s)]))
        .filter_map(|d| {
            let expect: Expect = serde_json::from_value(d.doc.get("expect").cloned().unwrap_or(Value::Null)).ok()?;
            Some((d.id, expect))
        })
        .collect()
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts the read-back loop when `EffectReconcile` is on.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::EffectReconcile) {
        return None;
    }
    let handle = deps.handle.clone();
    let grant = deps.grant.clone();
    let task = tokio::spawn(async move {
        let mut due = Due::default();
        loop {
            tokio::time::sleep(SWEEP).await;
            let live = handle.live();
            let found = uncertain(&*live);
            let ids: Vec<String> = found.iter().map(|(id, _)| id.clone()).collect();
            for id in due.due(&ids, Instant::now()) {
                let Some((_, expect)) = found.iter().find(|(e, _)| *e == id) else {
                    continue;
                };
                let observation = match kordlet_targets::probe::observe(&grant, expect).await {
                    Ok(o) => o,
                    Err(_) => kordlet_types::events::effect::Observation::Unreachable {
                        detail: "no probe for this expectation".into(),
                    },
                };
                let _ = handle
                    .submit(Submission::new(
                        Command::Effect(Cmd::Observe {
                            effect_id: id,
                            observation,
                        }),
                        Actor::new("system"),
                    ))
                    .await;
            }
        }
    });
    Some(crate::ServiceHandle {
        name: "probe",
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_follow_the_schedule_and_stop_when_it_is_spent() {
        let mut due = Due::default();
        let t0 = Instant::now();
        let ids = vec!["effect-1".to_string()];
        assert_eq!(due.due(&ids, t0), ids, "the first read is immediate");
        assert!(due.due(&ids, t0 + Duration::from_secs(10)).is_empty());
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(30)), ids);
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(120)), ids);
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(600)), ids);
        assert!(
            due.due(&ids, t0 + Duration::from_secs(6000)).is_empty(),
            "the schedule is spent"
        );
        // An effect no longer uncertain is forgotten; seen again later, it starts afresh.
        assert!(due.due(&[], t0 + Duration::from_secs(7000)).is_empty());
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(7001)), ids);
    }
}
