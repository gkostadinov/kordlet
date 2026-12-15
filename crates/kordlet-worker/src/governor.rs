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
/// * every beat reads the gauges ([`Machine::sample`]) and reports per class what the governor closed and why, with
///   the machine's slot counts per class ([`Machine::report`]: `{"governor": {"closed": <the agent class's reason or
///   null>, "classes": {...}, "slots": {...}, "sleep_watch": true}}`); the controller's scheduler then gives this
///   worker only steps of the classes still open. While every batch class is closed (low disk) the worker accepts no
///   offer and beats with no free slot, so the controller offers the work elsewhere or keeps it queued. It never stops
///   a running job.
/// * every beat measures the machine's sleep ([`Machine::observe_sleep`]) and reports what it slept, or how far the
///   wall clock jumped, since the last beat that got through (`{"slept": {"slept_us", "wall_jump_us"}}`), so the
///   controller records the attempts it held suspended meanwhile.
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
    /// The machine's cores, for its default slot counts.
    cores: u32,
    /// The sleep watch and what it measured since the last beat that got through.
    sleep: Mutex<SleepState>,
    /// What the last checkout retention pass left the owner to know ([`Machine::note_worktrees`]).
    worktrees: Mutex<Option<serde_json::Value>>,
}

/// The most bytes of the beat's `worktrees` telemetry ([`Machine::note_worktrees`]), so the beat stays within the
/// controller's cap beside the routes.
pub const WORKTREES_BUDGET: usize = 512;

/// What [`Machine::observe_sleep`] keeps between beats.
#[derive(Debug, Default)]
struct SleepState {
    watch: Option<kordlet_proc::sleep::SleepWatch>,
    slept_us: u64,
    wall_jump_us: i64,
}

/// The least measured sleep a beat reports: shorter gaps are a busy scheduler, not a sleeping machine.
pub const SLEEP_REPORT_MIN_US: u64 = 1_000_000;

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
            cores: std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1)),
            sleep: Mutex::new(SleepState::default()),
            worktrees: Mutex::new(None),
        }
    }

    /// Keeps what the worker's last checkout retention pass left the owner to know (attempt branches not yet in the
    /// enrolled repository, branches held only in a bundle in the worker's state, the warm trees still short of
    /// room), for every beat's `worktrees` telemetry whatever `Slots` says; `None` when there is nothing to say. A
    /// value over [`WORKTREES_BUDGET`] bytes keeps only its counts.
    pub fn note_worktrees(&self, report: Option<serde_json::Value>) {
        let kept = report.map(|mut v| {
            if v.to_string().len() > WORKTREES_BUDGET
                && let Some(map) = v.as_object_mut()
            {
                map.retain(|_, field| field.is_number() || field.is_boolean());
            }
            v
        });
        *self.worktrees.lock().unwrap_or_else(|p| p.into_inner()) = kept;
    }

    /// The beat's `worktrees` telemetry ([`Machine::note_worktrees`]).
    pub fn worktrees_report(&self) -> Option<serde_json::Value> {
        self.worktrees.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The same machine closing and reopening at `thresholds` (the worker's `[governor]` table).
    pub fn with_thresholds(mut self, thresholds: Thresholds) -> Machine {
        self.governor = Governor::new(thresholds);
        self
    }

    /// The thresholds this machine's governor closes and reopens at.
    pub fn thresholds(&self) -> Thresholds {
        self.governor.thresholds
    }

    /// The same machine with `cores` cores (for its default slot counts).
    pub fn with_cores(mut self, cores: u32) -> Machine {
        self.cores = cores.max(1);
        self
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
            *self.sleep.lock().unwrap_or_else(|p| p.into_inner()) = SleepState::default();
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

    /// The slot classes the governor has closed, each with why; none while `Slots` is off.
    pub fn closed_classes(&self) -> std::collections::BTreeMap<SlotClass, &'static str> {
        if !self.on() {
            return std::collections::BTreeMap::new();
        }
        SlotClass::ALL
            .into_iter()
            .filter_map(|c| self.governor.reason(c).map(|r| (c, r)))
            .collect()
    }

    /// Whether some batch class (any but interactive) may start new work: while one is open the worker takes offers,
    /// and the controller's scheduler gives it only steps of the open classes. Always while `Slots` is off.
    pub fn admits_batch(&self) -> bool {
        !self.on()
            || SlotClass::ALL
                .into_iter()
                .any(|c| c != SlotClass::Interactive && self.governor.admits(c))
    }

    /// The machine's slot counts per class: the defaults for its cores, each class but interactive capped by the
    /// worker's `capacity` (its link slots), so the classes never promise more than the worker runs.
    pub fn slot_counts(&self, capacity: usize) -> std::collections::BTreeMap<SlotClass, u32> {
        let cap = u32::try_from(capacity.max(1)).unwrap_or(u32::MAX);
        let mut counts = crate::slots::default_counts(self.cores);
        for (class, n) in counts.iter_mut() {
            if *class != SlotClass::Interactive {
                *n = (*n).min(cap);
            }
        }
        counts
    }

    /// The beat's `governor` telemetry while `Slots` is on: the agent class's reason as before (`closed`), every closed
    /// class with its reason, the slot counts per class, and that this worker measures its sleep.
    pub fn report(&self, capacity: usize) -> serde_json::Value {
        let classes: serde_json::Map<String, serde_json::Value> = self
            .closed_classes()
            .into_iter()
            .map(|(c, r)| (c.as_str().to_string(), serde_json::json!(r)))
            .collect();
        let slots: serde_json::Map<String, serde_json::Value> = self
            .slot_counts(capacity)
            .into_iter()
            .map(|(c, n)| (c.as_str().to_string(), serde_json::json!(n)))
            .collect();
        serde_json::json!({"closed": self.closed(), "classes": classes, "slots": slots, "sleep_watch": true})
    }

    /// Reads the clock that counts time asleep, the one that does not, and the wall clock, while `Slots` is on, and
    /// adds what the machine slept (the growth of the gap between the first two, on every OS) and any wall-clock jump
    /// since the last reading to what the next beat reports ([`Machine::slept_report`]).
    pub fn observe_sleep(&self, clock: &dyn kordlet_types::Clock) {
        if !self.on() {
            return;
        }
        let now = kordlet_proc::sleep::Readings {
            continuous_us: clock.continuous_us(),
            awake_us: clock.monotonic_us(),
            wall: clock.now(),
        };
        let mut s = self.sleep.lock().unwrap_or_else(|p| p.into_inner());
        let Some(watch) = s.watch.as_mut() else {
            s.watch = Some(kordlet_proc::sleep::SleepWatch::new(now));
            return;
        };
        let interval = watch.observe(now);
        if interval.slept() || interval.wall_jump_us != 0 {
            tracing::info!(
                slept_us = interval.slept_us,
                wall_jump_us = interval.wall_jump_us,
                "the machine slept or its clock jumped"
            );
        }
        s.slept_us = s.slept_us.saturating_add(interval.slept_us);
        s.wall_jump_us = s.wall_jump_us.saturating_add(interval.wall_jump_us);
    }

    /// What the machine slept since the last beat that got through, for that beat's `slept` telemetry:
    /// `{"slept_us", "wall_jump_us"}`, or `None` when it slept under [`SLEEP_REPORT_MIN_US`] and the wall clock did
    /// not jump.
    pub fn slept_report(&self) -> Option<serde_json::Value> {
        let s = self.sleep.lock().unwrap_or_else(|p| p.into_inner());
        (s.slept_us >= SLEEP_REPORT_MIN_US || s.wall_jump_us != 0)
            .then(|| serde_json::json!({"slept_us": s.slept_us, "wall_jump_us": s.wall_jump_us}))
    }

    /// A beat got through: what it reported is said.
    pub fn beat_answered(&self) {
        let mut s = self.sleep.lock().unwrap_or_else(|p| p.into_inner());
        s.slept_us = 0;
        s.wall_jump_us = 0;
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

    // The beat's report names every class the governor closed with why, and the machine's slot counts per class (the
    // defaults for its cores, capped by the worker's slots, interactive always 1). Memory pressure leaves the landing
    // class open, so the worker still takes offers; low disk closes every batch class.
    #[test]
    fn the_report_names_each_closed_class_and_the_slot_counts() {
        let gauges = Arc::new(Mutex::new(Gauges {
            memory_pressure_pct: 95.0,
            ..Gauges::calm()
        }));
        let m = {
            let gauges = gauges.clone();
            Machine::new(Box::new(move || *gauges.lock().unwrap()), Box::new(|| None)).with_cores(8)
        };
        m.sample();
        assert!(m.closed_classes().is_empty() && m.admits_batch(), "off: nothing closes");
        m.set_on(true);
        m.sample();
        let closed: Vec<(&str, &str)> = m.closed_classes().into_iter().map(|(c, r)| (c.as_str(), r)).collect();
        assert_eq!(
            closed,
            [
                ("agent", "capacity.memory_pressure"),
                ("command", "capacity.memory_pressure"),
                ("heavy", "capacity.memory_pressure")
            ]
        );
        assert!(m.admits_batch(), "landing stays open under memory pressure");
        let report = m.report(3);
        assert_eq!(report["closed"], "capacity.memory_pressure");
        assert_eq!(
            report["slots"],
            serde_json::json!({"interactive": 1, "agent": 3, "command": 2, "heavy": 1, "landing": 1})
        );
        assert_eq!(report["classes"]["heavy"], "capacity.memory_pressure");
        assert_eq!(report["sleep_watch"], true);
        *gauges.lock().unwrap() = Gauges {
            free_disk_mib: 1_000,
            ..Gauges::calm()
        };
        m.sample();
        assert!(!m.admits_batch(), "low disk closes every batch class");
    }

    // A machine given its own points (the worker's `[governor]` table) closes and reopens at them: a load of 3 per
    // core closes the default governor but not one that closes at 4, which then reopens only below 3.
    #[test]
    fn a_machine_closes_and_reopens_at_its_own_load_points() {
        let gauges = Arc::new(Mutex::new(Gauges {
            load_per_core: 3.0,
            ..Gauges::calm()
        }));
        let reading = gauges.clone();
        let default = Machine::new(Box::new(move || *reading.lock().unwrap()), Box::new(|| None));
        let reading = gauges.clone();
        let raised =
            Machine::new(Box::new(move || *reading.lock().unwrap()), Box::new(|| None)).with_thresholds(Thresholds {
                load_close: 4.0,
                load_open: 3.0,
                ..Thresholds::default()
            });
        assert_eq!(raised.thresholds().load_close, 4.0);
        assert_eq!(raised.thresholds().disk_close_mib, Thresholds::default().disk_close_mib);
        for m in [&default, &raised] {
            m.set_on(true);
            m.sample();
        }
        assert_eq!(
            default.closed_classes().into_iter().next().map(|(_, r)| r),
            Some("capacity.load_high")
        );
        assert!(
            raised.closed_classes().is_empty(),
            "the raised machine stays open at 3 per core"
        );
        gauges.lock().unwrap().load_per_core = 4.5;
        raised.sample();
        assert_eq!(
            raised.closed_classes().into_iter().next().map(|(_, r)| r),
            Some("capacity.load_high")
        );
        gauges.lock().unwrap().load_per_core = 3.2;
        raised.sample();
        assert!(
            !raised.closed_classes().is_empty(),
            "it stays closed until the load falls below 3"
        );
        gauges.lock().unwrap().load_per_core = 2.9;
        raised.sample();
        assert!(raised.closed_classes().is_empty());
    }

    /// A clock whose awake-only reading stops while the machine sleeps.
    #[derive(Default)]
    struct Sleepy {
        wall: std::sync::atomic::AtomicI64,
        awake: std::sync::atomic::AtomicU64,
    }

    impl kordlet_types::Clock for Sleepy {
        fn now(&self) -> kordlet_types::TsUs {
            kordlet_types::TsUs(self.wall.load(Ordering::SeqCst))
        }
        fn monotonic_us(&self) -> u64 {
            self.awake.load(Ordering::SeqCst)
        }
        fn continuous_us(&self) -> u64 {
            self.wall.load(Ordering::SeqCst) as u64
        }
    }

    // The machine's sleep is the growth of the gap between the clock that counts it and the one that does not; what it
    // slept is reported with every beat until one gets through. Off, nothing is measured.
    #[test]
    fn a_measured_sleep_is_reported_until_a_beat_gets_through() {
        let clock = Sleepy::default();
        clock.wall.store(1_800_000_000_000_000, Ordering::SeqCst);
        let m = Machine::new(Box::new(Gauges::calm), Box::new(|| None));
        m.observe_sleep(&clock);
        clock.wall.fetch_add(600_000_000, Ordering::SeqCst);
        m.observe_sleep(&clock);
        assert_eq!(m.slept_report(), None, "off: not measured");
        m.set_on(true);
        m.observe_sleep(&clock);
        // Ten minutes asleep, then five seconds awake.
        clock.wall.fetch_add(600_000_000, Ordering::SeqCst);
        clock.wall.fetch_add(5_000_000, Ordering::SeqCst);
        clock.awake.fetch_add(5_000_000, Ordering::SeqCst);
        m.observe_sleep(&clock);
        assert_eq!(
            m.slept_report(),
            Some(serde_json::json!({"slept_us": 600_000_000, "wall_jump_us": 0}))
        );
        // The beat did not get through: the next one says it again.
        clock.wall.fetch_add(5_000_000, Ordering::SeqCst);
        clock.awake.fetch_add(5_000_000, Ordering::SeqCst);
        m.observe_sleep(&clock);
        assert_eq!(m.slept_report().unwrap()["slept_us"], 600_000_000);
        m.beat_answered();
        assert_eq!(m.slept_report(), None);
        m.observe_sleep(&clock);
    }
}
