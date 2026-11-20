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

/// What a link v2 worker's governor reads and holds on its machine (P4-10, flag `Slots`).
///
/// The controller says in every beat answer whether `Slots` is on (`"slots": true`); until it does, and whenever it
/// stops saying so, nothing here acts and the worker is v1's. While it is on:
///
/// * every beat reads the gauges ([`Machine::sample`]); when the governor closes batch work (the agent class, the
///   strictest, since an offer names no stage before its claim) the worker accepts no offer and beats with no free
///   slot, so the controller offers the work elsewhere or keeps it queued. It never stops a running job. The reason
///   ([`Machine::closed`]) goes in the beat's telemetry as `{"governor": {"closed": <reason or null>}}`.
/// * the machine is kept from idle sleep while the worker holds a job ([`Machine::keep_awake`]), so a laptop does not
///   doze off in the middle of a session.
pub struct Machine {
    governor: Governor,
    on: std::sync::atomic::AtomicBool,
    gauges: Box<dyn Fn() -> Gauges + Send + Sync>,
    hold_awake: Box<dyn Fn() -> Option<Box<dyn Send>> + Send + Sync>,
    /// The assertion held, and whether it was asked for since the worker last held no job: a host that refuses it
    /// is asked again only when the next job is held, not on every pass.
    awake: Mutex<(Option<Box<dyn Send>>, bool)>,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("on", &self.on())
            .field("closed", &self.closed())
            .finish_non_exhaustive()
    }
}

/// The memory gauge of a pressure level: `Warn` sits between the reopening and the closing point, so it keeps the
/// governor as it is (hysteresis), `Critical` closes and `Normal` reopens. An unknown level never closes.
pub fn memory_pct(level: kordlet_proc::sysfacts::MemoryPressure) -> f64 {
    use kordlet_proc::sysfacts::MemoryPressure;
    match level {
        MemoryPressure::Normal => 30.0,
        MemoryPressure::Warn => 80.0,
        MemoryPressure::Critical => 95.0,
        MemoryPressure::Unknown => 0.0,
    }
}

impl Machine {
    /// A machine read through `gauges`, kept awake by what `hold_awake` returns (dropped to let it sleep again).
    pub fn new(
        gauges: Box<dyn Fn() -> Gauges + Send + Sync>,
        hold_awake: Box<dyn Fn() -> Option<Box<dyn Send>> + Send + Sync>,
    ) -> Machine {
        Machine {
            governor: Governor::new(Thresholds::default()),
            on: std::sync::atomic::AtomicBool::new(false),
            gauges,
            hold_awake,
            awake: Mutex::new((None, false)),
        }
    }

    /// This machine: the OS memory-pressure level, the one-minute load per core, and the free space of `disk`
    /// (the worker's state directory); kept awake by an OS power assertion. A gauge the OS does not give reads as
    /// calm, so it never closes admission.
    pub fn live(disk: std::path::PathBuf) -> Machine {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
        Machine::new(
            Box::new(move || {
                let calm = Gauges::calm();
                Gauges {
                    memory_pressure_pct: memory_pct(kordlet_proc::sysfacts::memory_pressure()),
                    load_per_core: kordlet_proc::sysfacts::load_average().map_or(calm.load_per_core, |l| l[0] / cores),
                    free_disk_mib: kordlet_proc::sysfacts::free_disk(&disk).map_or(calm.free_disk_mib, |b| b >> 20),
                }
            }),
            Box::new(
                || match kordlet_proc::power::PowerAssertion::hold("Kordlet worker is running a job") {
                    Ok(a) => Some(Box::new(a) as Box<dyn Send>),
                    Err(e) => {
                        tracing::warn!(error = %e, "could not keep the machine awake while a job runs");
                        None
                    }
                },
            ),
        )
    }

    /// Whether the controller has `Slots` on, as its last beat answer said.
    pub fn on(&self) -> bool {
        self.on.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Takes the controller's word from a beat answer. Turning off reopens admission and lets the machine sleep.
    pub fn set_on(&self, on: bool) {
        let was = self.on.swap(on, std::sync::atomic::Ordering::SeqCst);
        if was && !on {
            self.governor.observe(&Gauges::calm());
            self.keep_awake(false);
        }
        if was != on {
            tracing::info!(on, "the machine governor follows the controller's slots flag");
        }
    }

    /// Reads the gauges into the governor, while on.
    pub fn sample(&self) {
        if !self.on() {
            return;
        }
        let before = self.closed();
        self.governor.observe(&(self.gauges)());
        let after = self.closed();
        if before != after {
            match after {
                Some(reason) => tracing::warn!(reason, "the governor closed new batch work on this machine"),
                None => tracing::info!("the governor opened batch work on this machine again"),
            }
        }
    }

    /// Why new batch work may not start here now; `None` while it may, or while `Slots` is off.
    pub fn closed(&self) -> Option<&'static str> {
        if !self.on() {
            return None;
        }
        self.governor.reason(SlotClass::Agent)
    }

    /// Holds the machine awake while `busy` (the worker holds a job) and `Slots` is on; lets it sleep otherwise.
    pub fn keep_awake(&self, busy: bool) {
        let want = busy && self.on();
        let mut awake = self.awake.lock().unwrap_or_else(|p| p.into_inner());
        if want && !awake.1 {
            awake.0 = (self.hold_awake)();
            awake.1 = true;
        } else if !want {
            *awake = (None, false);
        }
    }

    /// Whether the machine is held awake now.
    pub fn held_awake(&self) -> bool {
        self.awake.lock().unwrap_or_else(|p| p.into_inner()).0.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fake(gauges: Arc<Mutex<Gauges>>, holds: Arc<AtomicUsize>, live: Arc<AtomicUsize>) -> Machine {
        struct Held(Arc<AtomicUsize>);
        impl Drop for Held {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        Machine::new(
            Box::new(move || *gauges.lock().unwrap()),
            Box::new(move || {
                holds.fetch_add(1, Ordering::SeqCst);
                live.fetch_add(1, Ordering::SeqCst);
                Some(Box::new(Held(live.clone())) as Box<dyn Send>)
            }),
        )
    }

    #[test]
    fn the_machine_acts_only_while_the_controller_has_slots_on() {
        let gauges = Arc::new(Mutex::new(Gauges {
            memory_pressure_pct: 95.0,
            ..Gauges::calm()
        }));
        let (holds, live) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let m = fake(gauges.clone(), holds.clone(), live.clone());
        m.sample();
        m.keep_awake(true);
        assert_eq!(m.closed(), None, "off: no gauge closes anything");
        assert_eq!(holds.load(Ordering::SeqCst), 0, "off: the machine may sleep");
        m.set_on(true);
        m.sample();
        assert_eq!(m.closed(), Some("capacity.memory_pressure"));
        m.keep_awake(true);
        m.keep_awake(true);
        assert_eq!(
            holds.load(Ordering::SeqCst),
            1,
            "one assertion for as long as jobs are held"
        );
        assert!(m.held_awake());
        m.keep_awake(false);
        assert_eq!(live.load(Ordering::SeqCst), 0, "released once no job is held");
        m.keep_awake(true);
        m.set_on(false);
        assert_eq!(live.load(Ordering::SeqCst), 0, "turning the flag off releases it");
        assert_eq!(m.closed(), None, "and reopens admission");
        m.set_on(true);
        *gauges.lock().unwrap() = Gauges::calm();
        m.sample();
        assert_eq!(m.closed(), None);
    }

    // A host that refuses the assertion is asked once while jobs are held, and again only when the next job is held.
    #[test]
    fn a_refused_assertion_is_asked_again_only_for_the_next_job() {
        let asked = Arc::new(AtomicUsize::new(0));
        let m = {
            let asked = asked.clone();
            Machine::new(
                Box::new(Gauges::calm),
                Box::new(move || {
                    asked.fetch_add(1, Ordering::SeqCst);
                    None
                }),
            )
        };
        m.set_on(true);
        for _ in 0..5 {
            m.keep_awake(true);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1, "not on every pass");
        assert!(!m.held_awake());
        m.keep_awake(false);
        m.keep_awake(true);
        assert_eq!(asked.load(Ordering::SeqCst), 2, "again for the next job");
    }

    #[test]
    fn a_memory_warning_keeps_the_governor_as_it_is_and_an_unknown_level_never_closes() {
        use kordlet_proc::sysfacts::MemoryPressure;
        let g = Governor::new(Thresholds::default());
        let at = |level| Gauges {
            memory_pressure_pct: memory_pct(level),
            ..Gauges::calm()
        };
        g.observe(&at(MemoryPressure::Warn));
        assert!(g.admits(SlotClass::Agent), "a warning does not close an open governor");
        g.observe(&at(MemoryPressure::Critical));
        g.observe(&at(MemoryPressure::Warn));
        assert!(!g.admits(SlotClass::Agent), "nor reopen a closed one");
        g.observe(&at(MemoryPressure::Normal));
        assert!(g.admits(SlotClass::Agent));
        g.observe(&at(MemoryPressure::Unknown));
        assert!(g.admits(SlotClass::Agent));
    }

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
