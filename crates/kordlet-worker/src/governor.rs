//! The governor of one machine (`ARCHITECTURE.md` 4.4, P4-10). Flag `Slots`.
//!
//! It closes admission for slot classes when memory pressure, load or free disk cross their thresholds, and reopens
//! them with hysteresis, so a machine near a threshold does not flap. It never kills running work. The interactive
//! class is never closed (the owner's question is small); the landing class closes only on low disk; the others close
//! on any pressure. The reason it gives (`capacity.memory_pressure`, `capacity.disk_low`) is what a queued step shows.

use std::sync::Mutex;

use crate::slots::SlotClass;

/// A machine's gauges, every 5 s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gauges {
    pub memory_pressure_pct: f64,
    /// One-minute load per core.
    pub load_per_core: f64,
    pub free_disk_mib: u64,
}

impl Gauges {
    /// A machine at rest.
    pub fn calm() -> Gauges {
        Gauges {
            memory_pressure_pct: 30.0,
            load_per_core: 0.2,
            free_disk_mib: 100_000,
        }
    }
}

/// Close and reopen points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub memory_close_pct: f64,
    pub memory_open_pct: f64,
    pub load_close: f64,
    pub load_open: f64,
    pub disk_close_mib: u64,
    pub disk_open_mib: u64,
}

impl Default for Thresholds {
    fn default() -> Thresholds {
        Thresholds {
            memory_close_pct: 85.0,
            memory_open_pct: 75.0,
            load_close: 2.0,
            load_open: 1.5,
            disk_close_mib: 2_048,
            disk_open_mib: 4_096,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct State {
    memory: bool,
    load: bool,
    disk: bool,
}

/// The governor.
#[derive(Debug)]
pub struct Governor {
    thresholds: Thresholds,
    state: Mutex<State>,
}

impl Governor {
    pub fn new(thresholds: Thresholds) -> Governor {
        Governor {
            thresholds,
            state: Mutex::new(State::default()),
        }
    }

    /// Reads new gauges; each pressure closes past its close point and reopens only below its open point.
    pub fn observe(&self, g: &Gauges) {
        let t = self.thresholds;
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.memory = if s.memory {
            g.memory_pressure_pct >= t.memory_open_pct
        } else {
            g.memory_pressure_pct >= t.memory_close_pct
        };
        s.load = if s.load {
            g.load_per_core >= t.load_open
        } else {
            g.load_per_core >= t.load_close
        };
        s.disk = if s.disk {
            g.free_disk_mib <= t.disk_open_mib
        } else {
            g.free_disk_mib <= t.disk_close_mib
        };
    }

    /// Whether a class may start new work now.
    pub fn admits(&self, class: SlotClass) -> bool {
        self.reason(class).is_none()
    }

    /// Why a class is closed, as a queued step shows it.
    pub fn reason(&self, class: SlotClass) -> Option<&'static str> {
        let s = *self.state.lock().unwrap_or_else(|p| p.into_inner());
        match class {
            SlotClass::Interactive => None,
            _ if s.disk => Some("capacity.disk_low"),
            SlotClass::Landing => None,
            _ if s.memory => Some("capacity.memory_pressure"),
            _ if s.load => Some("capacity.load_high"),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_pressure_closes_its_classes_and_reopens_with_hysteresis() {
        let g = Governor::new(Thresholds::default());
        g.observe(&Gauges {
            free_disk_mib: 1_000,
            ..Gauges::calm()
        });
        assert_eq!(g.reason(SlotClass::Landing), Some("capacity.disk_low"));
        assert_eq!(g.reason(SlotClass::Interactive), None);
        g.observe(&Gauges {
            free_disk_mib: 3_000,
            ..Gauges::calm()
        });
        assert_eq!(
            g.reason(SlotClass::Agent),
            Some("capacity.disk_low"),
            "not yet above the reopening point"
        );
        g.observe(&Gauges::calm());
        g.observe(&Gauges {
            load_per_core: 2.5,
            ..Gauges::calm()
        });
        assert_eq!(g.reason(SlotClass::Command), Some("capacity.load_high"));
        assert!(g.admits(SlotClass::Landing), "load does not close landing");
        g.observe(&Gauges::calm());
        assert!(SlotClass::ALL.iter().all(|c| g.admits(*c)));
    }
}
