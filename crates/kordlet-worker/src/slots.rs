//! Slots: several sessions on one machine without starving it (`ARCHITECTURE.md` 4.3, 4.4, P4-10). Flag `Slots`.
//!
//! Each class has a count: `interactive 1` (reserved, never used by batch work), `agent clamp(cores / 2, 2, 6)`,
//! `command max(1, cores / 4)`, `heavy 1`, `landing 1`, overridable per node. A job takes a slot of its class for as
//! long as it runs ([`SlotGuard`] gives it back on drop) and only while the [`crate::governor::Governor`] admits the
//! class. Without the flag the worker keeps v1's capacity 1.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::governor::Governor;

/// A slot class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotClass {
    Interactive,
    Agent,
    Command,
    Heavy,
    Landing,
}

impl SlotClass {
    pub const ALL: [SlotClass; 5] = [
        SlotClass::Interactive,
        SlotClass::Agent,
        SlotClass::Command,
        SlotClass::Heavy,
        SlotClass::Landing,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SlotClass::Interactive => "interactive",
            SlotClass::Agent => "agent",
            SlotClass::Command => "command",
            SlotClass::Heavy => "heavy",
            SlotClass::Landing => "landing",
        }
    }

    /// The class of a job's stage, as the controller's scheduler sees it.
    pub fn of_stage(stage: &str, heavy: bool) -> SlotClass {
        match stage {
            "answer" => SlotClass::Interactive,
            "merge" | "land" | "landing" => SlotClass::Landing,
            _ if heavy => SlotClass::Heavy,
            "test" | "deploy" => SlotClass::Command,
            _ => SlotClass::Agent,
        }
    }
}

/// The default counts for a machine with `cores` cores.
pub fn default_counts(cores: u32) -> BTreeMap<SlotClass, u32> {
    BTreeMap::from([
        (SlotClass::Interactive, 1),
        (SlotClass::Agent, (cores / 2).clamp(2, 6)),
        (SlotClass::Command, (cores / 4).max(1)),
        (SlotClass::Heavy, 1),
        (SlotClass::Landing, 1),
    ])
}

#[derive(Debug)]
struct Inner {
    counts: BTreeMap<SlotClass, u32>,
    busy: BTreeMap<SlotClass, u32>,
}

/// The slots of one worker.
#[derive(Debug, Clone)]
pub struct Slots {
    inner: Arc<Mutex<Inner>>,
}

/// A held slot; dropping it gives the slot back.
#[derive(Debug)]
pub struct SlotGuard {
    slots: Slots,
    class: SlotClass,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut inner = self.slots.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = inner.busy.get_mut(&self.class) {
            *b = b.saturating_sub(1);
        }
    }
}

impl SlotGuard {
    pub fn class(&self) -> SlotClass {
        self.class
    }
}

impl Slots {
    pub fn new(counts: BTreeMap<SlotClass, u32>) -> Slots {
        Slots {
            inner: Arc::new(Mutex::new(Inner {
                counts,
                busy: BTreeMap::new(),
            })),
        }
    }

    /// Takes a slot of `class` when one is free and the governor admits the class. Running work is never touched.
    pub fn try_acquire(&self, class: SlotClass, governor: &Governor) -> Option<SlotGuard> {
        if !governor.admits(class) {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let count = inner.counts.get(&class).copied().unwrap_or(0);
        let busy = inner.busy.entry(class).or_insert(0);
        if *busy >= count {
            return None;
        }
        *busy += 1;
        drop(inner);
        Some(SlotGuard {
            slots: self.clone(),
            class,
        })
    }

    /// Free slots of a class.
    pub fn free(&self, class: SlotClass) -> u32 {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .counts
            .get(&class)
            .copied()
            .unwrap_or(0)
            .saturating_sub(inner.busy.get(&class).copied().unwrap_or(0))
    }

    /// Free slots of every class but interactive, as a beat reports them.
    pub fn free_batch(&self, governor: &Governor) -> u32 {
        SlotClass::ALL
            .into_iter()
            .filter(|c| *c != SlotClass::Interactive && governor.admits(*c))
            .map(|c| self.free(c))
            .sum()
    }

    /// Slots busy now, of every class.
    pub fn busy(&self) -> u32 {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.busy.values().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governor::{Gauges, Thresholds};

    #[test]
    fn four_sessions_share_a_machine_and_the_governor_closes_admission_without_killing_work() {
        let governor = Governor::new(Thresholds::default());
        let slots = Slots::new(BTreeMap::from([(SlotClass::Agent, 4), (SlotClass::Interactive, 1)]));
        let held: Vec<SlotGuard> = (0..4)
            .map(|_| {
                slots
                    .try_acquire(SlotClass::Agent, &governor)
                    .expect("a free agent slot")
            })
            .collect();
        assert!(
            slots.try_acquire(SlotClass::Agent, &governor).is_none(),
            "four of four busy"
        );
        drop(held);
        let mut held: Vec<SlotGuard> = (0..2)
            .map(|_| slots.try_acquire(SlotClass::Agent, &governor).unwrap())
            .collect();
        // Induced memory pressure closes admission for agents; the two running sessions keep their slots.
        governor.observe(&Gauges {
            memory_pressure_pct: 92.0,
            ..Gauges::calm()
        });
        assert!(slots.try_acquire(SlotClass::Agent, &governor).is_none());
        assert_eq!(slots.busy(), 2, "running work is never touched");
        assert!(
            slots.try_acquire(SlotClass::Interactive, &governor).is_some(),
            "the reserved interactive slot stays open"
        );
        // Hysteresis: still closed just under the closing threshold, open again below the reopening one.
        governor.observe(&Gauges {
            memory_pressure_pct: 80.0,
            ..Gauges::calm()
        });
        assert!(!governor.admits(SlotClass::Agent));
        governor.observe(&Gauges {
            memory_pressure_pct: 70.0,
            ..Gauges::calm()
        });
        held.push(slots.try_acquire(SlotClass::Agent, &governor).expect("reopened"));
        assert_eq!(slots.free_batch(&governor), 1);
    }

    #[test]
    fn default_counts_follow_the_cores_and_stages_map_to_classes() {
        assert_eq!(default_counts(12)[&SlotClass::Agent], 6);
        assert_eq!(default_counts(4)[&SlotClass::Command], 1);
        assert_eq!(SlotClass::of_stage("test", false), SlotClass::Command);
        assert_eq!(SlotClass::of_stage("implement", true), SlotClass::Heavy);
        assert_eq!(SlotClass::of_stage("answer", false), SlotClass::Interactive);
    }
}
