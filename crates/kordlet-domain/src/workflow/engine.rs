//! The workflow engine (`ARCHITECTURE.md` 8.4, P8-04). Flag `WorkflowTemplates`.
//!
//! [`advance`] is a pure function of a template, the receipts a run holds and the phases already done: it answers
//! the phases that may start now (every receipt they require is held, they are not done), whether the run is done
//! (every receipt `done_requires` names is held), or that it is stuck (nothing can start and it is not done). A
//! phase's receipts are what it produced, never a statement. The `code-change` template's runs keep going through
//! the parity pipeline, which this template describes; other templates are advanced here.

use std::collections::BTreeSet;

use super::template::{PhaseSpec, Template};

/// What a run does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Advance {
    /// These phases may start now, in template order.
    Start(Vec<String>),
    /// Every receipt done requires is held.
    Done,
    /// Nothing can start and the run is not done: these receipts are missing.
    Stuck(Vec<String>),
}

/// The next step of a run of `template` holding `receipts`, with `done` phases finished and `running` phases under
/// way (never started twice).
pub fn advance(
    template: &Template,
    receipts: &BTreeSet<String>,
    done: &BTreeSet<String>,
    running: &BTreeSet<String>,
) -> Advance {
    // An empty requirement proves nothing: such a template is never done.
    if !template.done_requires.is_empty() && template.done_requires.iter().all(|r| receipts.contains(r)) {
        return Advance::Done;
    }
    let ready: Vec<String> = template
        .phases
        .iter()
        .filter(|p| !done.contains(&p.id) && !running.contains(&p.id))
        .filter(|p| p.requires.iter().all(|r| receipts.contains(r)))
        .map(|p: &PhaseSpec| p.id.clone())
        .collect();
    if ready.is_empty() && running.is_empty() {
        let missing = template
            .done_requires
            .iter()
            .filter(|r| !receipts.contains(*r))
            .cloned()
            .collect();
        return Advance::Stuck(missing);
    }
    Advance::Start(ready)
}

/// The lane a run is in, from its receipts: the last lane once done; otherwise the lane of its first phase not yet
/// done, or the last phase's lane when every phase ran and a receipt is still missing.
pub fn lane_of(template: &Template, receipts: &BTreeSet<String>, done: &BTreeSet<String>) -> String {
    if advance(template, receipts, done, &BTreeSet::new()) == Advance::Done {
        return template.lanes.last().cloned().unwrap_or_default();
    }
    template
        .phases
        .iter()
        .find(|p| !done.contains(&p.id))
        .or(template.phases.last())
        .map(|p| p.lane.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::template::{BUILTIN, builtin, parse};

    /// Runs a template to the end in the simulator: each started phase produces its receipts.
    fn simulate(t: &Template) -> (Advance, usize) {
        let mut receipts = BTreeSet::new();
        let mut done = BTreeSet::new();
        for step in 0..100 {
            match advance(t, &receipts, &done, &BTreeSet::new()) {
                Advance::Start(phases) => {
                    for id in phases {
                        let p = t.phases.iter().find(|p| p.id == id).unwrap();
                        receipts.extend(p.produces.iter().cloned());
                        done.insert(id);
                    }
                }
                other => return (other, step),
            }
        }
        (Advance::Stuck(vec!["loop".into()]), 100)
    }

    #[test]
    fn each_template_completes_with_its_required_receipts() {
        for (id, text) in BUILTIN {
            let t = parse(text).unwrap();
            let (end, steps) = simulate(&t);
            assert_eq!(end, Advance::Done, "{id}");
            assert!(steps >= 1);
        }
    }

    #[test]
    fn a_missing_receipt_leaves_the_run_stuck_never_done() {
        let t = builtin("ops-change").unwrap();
        // Every phase ran, but the read-back produced no postcondition.
        let receipts: BTreeSet<String> = ["facts", "effect_plan", "rollback_point", "permit", "effect_receipt"]
            .into_iter()
            .map(String::from)
            .collect();
        let done: BTreeSet<String> = t.phases.iter().map(|p| p.id.clone()).collect();
        assert_eq!(
            advance(&t, &receipts, &done, &BTreeSet::new()),
            Advance::Stuck(vec!["postcondition".into(), "preservation".into()])
        );
        assert_eq!(
            lane_of(&t, &receipts, &done),
            "verify",
            "a stuck run is never drawn in done"
        );
        assert_eq!(lane_of(&t, &BTreeSet::new(), &BTreeSet::new()), "observe");
        // A running phase is never started twice.
        let running: BTreeSet<String> = ["observe".to_string()].into();
        assert_eq!(
            advance(&t, &BTreeSet::new(), &BTreeSet::new(), &running),
            Advance::Start(vec![])
        );
    }
}
