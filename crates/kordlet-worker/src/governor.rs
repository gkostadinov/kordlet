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

// ------------------------------------------------------------------------------------------------ screen guard

/// The idle time after which the screen may be used, unless the owner sets another for the machine.
pub const DEFAULT_IDLE_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(600);
/// The display a machine's sessions use; one lease per display.
pub const MAIN_DISPLAY: &str = "main";
/// How often a held screen's presence is read.
pub const SCREEN_POLL: std::time::Duration = std::time::Duration::from_secs(1);
/// How much less idle time than the time since the grant still counts as no input: the readings' own jitter.
pub const INPUT_SLACK: std::time::Duration = std::time::Duration::from_millis(1);
/// The directory below the worker's state that holds the display leases.
pub const SCREEN_DIR: &str = "screen";

/// Why a session may not use the screen, or was stopped while it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenReason {
    /// The owner is at the machine: idle below the threshold and not lent, or real input during the session.
    OwnerPresent,
    /// The console session is locked (or not on the console).
    ScreenLocked,
    /// Another session holds the display's lease.
    ScreenBusy,
    /// The owner's presence cannot be read here.
    ScreenUnknown,
}

impl ScreenReason {
    /// The reason's code, as the job's failure and the controller name it.
    pub fn code(self) -> &'static str {
        match self {
            ScreenReason::OwnerPresent => "owner_present",
            ScreenReason::ScreenLocked => "screen_locked",
            ScreenReason::ScreenBusy => "screen_busy",
            ScreenReason::ScreenUnknown => "screen_unknown",
        }
    }

    /// What the card says while it waits.
    pub fn message(self) -> &'static str {
        match self {
            ScreenReason::OwnerPresent => "The owner is using the screen",
            ScreenReason::ScreenLocked => "The screen is locked",
            ScreenReason::ScreenBusy => "Another card is using the screen",
            ScreenReason::ScreenUnknown => "This machine cannot tell whether the owner is using its screen",
        }
    }
}

/// How long the owner lent the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lend {
    /// Until this wall-clock time.
    Until(kordlet_types::TsUs),
    /// Until the owner takes it back.
    UntilTakenBack,
}

/// The owner's settings for this machine's screen, as the controller last answered them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenPolicy {
    pub idle_threshold: std::time::Duration,
    pub lend: Option<Lend>,
}

impl Default for ScreenPolicy {
    fn default() -> ScreenPolicy {
        ScreenPolicy {
            idle_threshold: DEFAULT_IDLE_THRESHOLD,
            lend: None,
        }
    }
}

impl ScreenPolicy {
    /// The policy of the controller's answer (`GET /api/v2/workers/<id>/screen`) `{"idle_threshold_s": n, "lent": bool, "lent_until": <wall seconds> | null}`; a
    /// missing or unusable threshold keeps the default, and anything but `lent: true` is no lend.
    pub fn from_answer(screen: &serde_json::Value) -> ScreenPolicy {
        let idle_threshold = screen
            .get("idle_threshold_s")
            .and_then(serde_json::Value::as_u64)
            .filter(|s| (1..=86_400).contains(s))
            .map_or(DEFAULT_IDLE_THRESHOLD, std::time::Duration::from_secs);
        let lend = match (screen.get("lent"), screen.get("lent_until")) {
            (Some(serde_json::Value::Bool(true)), None | Some(serde_json::Value::Null)) => Some(Lend::UntilTakenBack),
            (Some(serde_json::Value::Bool(true)), Some(until)) => until
                .as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(|s| Lend::Until(kordlet_types::TsUs((s * 1_000_000.0) as i64))),
            _ => None,
        };
        ScreenPolicy { idle_threshold, lend }
    }

    /// Whether the screen is lent at wall time `now`.
    pub fn lent(&self, now: kordlet_types::TsUs) -> bool {
        match self.lend {
            Some(Lend::UntilTakenBack) => true,
            Some(Lend::Until(until)) => now < until,
            None => false,
        }
    }
}

/// Whether a session may use the screen now (pure): the console is unlocked, its idle time can be read, and the owner
/// has been idle for at least the threshold or lent the screen. A locked screen is refused even when lent; a presence
/// that cannot be read is refused, since the owner's input could not then stop the session.
pub fn grant(
    presence: &kordlet_proc::sysfacts::Presence,
    policy: &ScreenPolicy,
    now: kordlet_types::TsUs,
) -> Result<(), ScreenReason> {
    use kordlet_proc::sysfacts::ConsoleState;
    match presence.console {
        ConsoleState::Locked => return Err(ScreenReason::ScreenLocked),
        ConsoleState::Unknown => return Err(ScreenReason::ScreenUnknown),
        ConsoleState::Unlocked => {}
    }
    let Some(idle) = presence.idle else {
        return Err(ScreenReason::ScreenUnknown);
    };
    if policy.lent(now) || idle >= policy.idle_threshold {
        Ok(())
    } else {
        Err(ScreenReason::OwnerPresent)
    }
}

/// Whether the owner gave real input since the grant (pure): the idle time now is less than the idle time at the grant
/// plus the time since, by more than [`INPUT_SLACK`].
pub fn input_since(
    idle_at_grant: std::time::Duration,
    since_grant: std::time::Duration,
    idle_now: std::time::Duration,
) -> bool {
    idle_now + INPUT_SLACK < idle_at_grant + since_grant
}

/// What a held screen's watch decides at one reading (pure): the reason to stop, or `None` to go on.
pub fn watch_step(
    presence: &kordlet_proc::sysfacts::Presence,
    policy: &ScreenPolicy,
    now: kordlet_types::TsUs,
    idle_at_grant: std::time::Duration,
    since_grant: std::time::Duration,
) -> Option<ScreenReason> {
    if let Err(reason) = grant(presence, policy, now) {
        return Some(reason);
    }
    let idle = presence.idle?;
    input_since(idle_at_grant, since_grant, idle).then_some(ScreenReason::OwnerPresent)
}

/// The job a held screen serves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScreenUser {
    job_id: String,
    run_id: String,
}

/// The screen guard of one machine display (SCREEN-GUARD-01): no card session takes over a screen the owner is using,
/// and one session at a time uses it.
///
/// Every session starts with screen control off through its CLI's per-session flags
/// (`kordlet_exec::contract::SessionSpec::computer_use` false). Only a step the owner granted computer use
/// (`computer_use: true`) asks for the screen, and its session starts with screen control on only once it holds the
/// display's lease ([`ScreenGuard::acquire`]):
///
/// - the lease is an exclusive OS file lock on `<state>/screen/screen-<display>.lock`
///   ([`kordlet_proc::lock::DisplayLease`]), so at most one session of any worker of this user holds a display; it is
///   given back when the session ends, is cancelled or crashes (the [`ScreenHold`] is dropped), and the OS gives it
///   back when the worker's process ends however it ends;
/// - the lease records the leader of each process tree the session starts, so a tree that outlived a crashed worker is
///   still the holder: no other session takes the display while it lives, and the worker stops it when it starts
///   again ([`ScreenGuard::recover`]);
/// - it is granted only on an unlocked console session when the owner has been idle for at least the machine's
///   threshold (default [`DEFAULT_IDLE_THRESHOLD`], set by the owner per machine) or has lent the screen (until a
///   time, or until taken back), [`grant`]. A locked screen is never used, lent or not. Idle time is the OS's count of
///   hardware input only (`kordlet_proc::sysfacts::SystemPresence`), so the agent's own events do not reset it;
/// - while it is held, the presence is read every [`SCREEN_POLL`]; real keyboard or mouse input since the grant (also
///   while lent), a locked screen, or a grant that no longer holds (a lend taken back or ended while the owner was
///   recently active) stops the session's computer use at once ([`ScreenHold::interrupted`]): the session is
///   cancelled, the lease given back, and the card waits with the reason ([`ScreenReason`]), which the controller
///   requeues without spending an attempt.
///
/// The owner's lend and threshold are read after each beat ([`ScreenGuard::set_policy`]), and every beat says
/// what the guard sees ([`ScreenGuard::report`]) for the board and the held steps. A machine whose presence cannot be
/// read (another OS, a worker outside the console user's session) reports `unknown` and never grants.
pub struct ScreenGuard {
    /// Where the display leases live; `None` for a guard that never grants ([`ScreenGuard::unavailable`]).
    dir: Option<std::path::PathBuf>,
    display: String,
    presence: std::sync::Arc<dyn kordlet_proc::sysfacts::PresenceSource>,
    clock: std::sync::Arc<dyn kordlet_types::Clock>,
    policy: std::sync::Arc<Mutex<ScreenPolicy>>,
    user: std::sync::Arc<Mutex<Option<ScreenUser>>>,
    poll: std::time::Duration,
}

impl std::fmt::Debug for ScreenGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenGuard")
            .field("dir", &self.dir)
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

impl ScreenGuard {
    /// The live main display, shared by every worker even if they have different state roots.
    /// An OS without a hardware presence source never grants a screen.
    pub fn live() -> ScreenGuard {
        match kordlet_proc::lock::machine_display_state() {
            Some(scope) => {
                let mut guard = ScreenGuard::new(
                    &scope,
                    MAIN_DISPLAY,
                    std::sync::Arc::new(kordlet_proc::sysfacts::SystemPresence),
                    std::sync::Arc::new(kordlet_proc::clock::SystemClock),
                );
                // Use the fixed root itself, whose privacy/ownership DisplayLease validates; an unvalidated
                // configurable parent must not be able to replace a leased child directory.
                guard.dir = Some(scope);
                guard
            }
            None => ScreenGuard::unavailable(),
        }
    }

    /// The guard of `display`, its leases below `state/`[`SCREEN_DIR`], reading the owner's presence from `presence`.
    pub fn new(
        state: &std::path::Path,
        display: &str,
        presence: std::sync::Arc<dyn kordlet_proc::sysfacts::PresenceSource>,
        clock: std::sync::Arc<dyn kordlet_types::Clock>,
    ) -> ScreenGuard {
        ScreenGuard {
            dir: Some(state.join(SCREEN_DIR)),
            display: display.to_string(),
            presence,
            clock,
            policy: std::sync::Arc::new(Mutex::new(ScreenPolicy::default())),
            user: std::sync::Arc::new(Mutex::new(None)),
            poll: SCREEN_POLL,
        }
    }

    /// A guard that never grants the screen and reports it `unknown`: the default of a host that was given none.
    pub fn unavailable() -> ScreenGuard {
        struct Unknown;
        impl kordlet_proc::sysfacts::PresenceSource for Unknown {
            fn read(&self) -> kordlet_proc::sysfacts::Presence {
                kordlet_proc::sysfacts::Presence {
                    console: kordlet_proc::sysfacts::ConsoleState::Unknown,
                    idle: None,
                }
            }
        }
        ScreenGuard {
            dir: None,
            display: MAIN_DISPLAY.to_string(),
            presence: std::sync::Arc::new(Unknown),
            clock: std::sync::Arc::new(kordlet_proc::clock::SystemClock),
            policy: std::sync::Arc::new(Mutex::new(ScreenPolicy::default())),
            user: std::sync::Arc::new(Mutex::new(None)),
            poll: SCREEN_POLL,
        }
    }

    /// The same guard, reading the presence of a held screen every `poll` (tests use a short one).
    pub fn with_poll(mut self, poll: std::time::Duration) -> ScreenGuard {
        self.poll = poll;
        self
    }

    /// The owner's settings as the controller answers them (`GET /api/v2/workers/<id>/screen`); no answer changes
    /// nothing.
    pub fn set_policy(&self, screen: Option<&serde_json::Value>) {
        if let Some(screen) = screen.filter(|s| s.is_object()) {
            *self.policy.lock().unwrap_or_else(|p| p.into_inner()) = ScreenPolicy::from_answer(screen);
        }
    }

    /// The owner's settings could not be read: any lend ends here (the owner may have taken it back), and the idle
    /// threshold stays as last read. A screen is never kept lent on a stale answer.
    pub fn drop_lend(&self) {
        self.policy.lock().unwrap_or_else(|p| p.into_inner()).lend = None;
    }

    /// The owner's settings the guard applies now.
    pub fn policy(&self) -> ScreenPolicy {
        *self.policy.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What the beat says about the screen: `{"display", "state": "free" | "in_use" | "owner_active" | "locked" |
    /// "unknown", "idle_s", "job_id", "run_id", "threshold_s", "lent"}`. `free` means a session would be granted it
    /// now.
    pub fn report(&self) -> serde_json::Value {
        let policy = self.policy();
        let now = self.clock.now();
        let presence = self.presence.read();
        let user = self.user.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let state = match (&user, self.dir.is_some()) {
            (Some(_), _) => "in_use",
            (None, false) => "unknown",
            (None, true) => match grant(&presence, &policy, now) {
                Ok(()) => "free",
                Err(ScreenReason::OwnerPresent) => "owner_active",
                Err(ScreenReason::ScreenLocked) => "locked",
                Err(ScreenReason::ScreenBusy | ScreenReason::ScreenUnknown) => "unknown",
            },
        };
        serde_json::json!({
            "display": self.display,
            "state": state,
            "idle_s": presence.idle.map(|d| d.as_secs()),
            "job_id": user.as_ref().map(|u| u.job_id.clone()),
            "run_id": user.as_ref().map(|u| u.run_id.clone()),
            "threshold_s": policy.idle_threshold.as_secs(),
            "lent": policy.lent(now),
        })
    }

    /// Takes the display's lease for the session of `job_id` (of run `run_id`), when the rules allow it now; the
    /// [`ScreenHold`] gives it back when dropped and watches the owner's presence meanwhile.
    pub fn acquire(&self, job_id: &str, run_id: &str) -> Result<ScreenHold, ScreenReason> {
        let Some(dir) = &self.dir else {
            return Err(ScreenReason::ScreenUnknown);
        };
        if self.user.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return Err(ScreenReason::ScreenBusy);
        }
        let presence = self.presence.read();
        grant(&presence, &self.policy(), self.clock.now())?;
        // A leftover record whose tree is still alive (a session that outlived its worker) still holds the display.
        if leftover_alive(dir, &self.display) {
            return Err(ScreenReason::ScreenBusy);
        }
        let lease = match kordlet_proc::lock::DisplayLease::try_acquire(dir, &self.display) {
            Ok(Some(lease)) => lease,
            Ok(None) => return Err(ScreenReason::ScreenBusy),
            Err(e) => {
                tracing::warn!(error = %e, "the screen lease could not be taken");
                return Err(ScreenReason::ScreenUnknown);
            }
        };
        // Taking a contended flock can settle for a moment. Presence must still allow the grant once the lease is
        // ours, so input or a lock during that window cannot start a session from an earlier reading.
        let presence = self.presence.read();
        let sampled = std::time::Instant::now();
        grant(&presence, &self.policy(), self.clock.now())?;
        let idle_at_grant = presence.idle.ok_or(ScreenReason::ScreenUnknown)?;
        let user = ScreenUser {
            job_id: job_id.to_string(),
            run_id: run_id.to_string(),
        };
        let record = ScreenRecord::new(&user);
        if let Err(e) = lease.write_record(&record.to_json()) {
            tracing::warn!(error = %e, "the screen lease's holder could not be recorded");
            return Err(ScreenReason::ScreenUnknown);
        }
        *self.user.lock().unwrap_or_else(|p| p.into_inner()) = Some(user);
        let shared = std::sync::Arc::new(Watch::default());
        let lease = std::sync::Arc::new(Mutex::new(Some((lease, record))));
        let thread = {
            let shared = shared.clone();
            let presence = self.presence.clone();
            let policy = self.policy.clone();
            let clock = self.clock.clone();
            let poll = self.poll;
            let held_lease = lease.clone();
            std::thread::Builder::new()
                .name("kordlet-screen-watch".into())
                .spawn(move || {
                    watch(
                        &shared,
                        &*presence,
                        &policy,
                        &*clock,
                        poll,
                        (idle_at_grant, sampled),
                        &held_lease,
                    )
                })
                .map_err(|_| ScreenReason::ScreenUnknown)
        };
        let thread = match thread {
            Ok(t) => t,
            Err(reason) => {
                *self.user.lock().unwrap_or_else(|p| p.into_inner()) = None;
                return Err(reason);
            }
        };
        Ok(ScreenHold {
            shared,
            thread: Some(thread),
            lease,
            user: self.user.clone(),
        })
    }

    /// At the worker's start: a session tree recorded on the display's lease that outlived the worker that held it
    /// (its worker crashed or was restarted) is stopped and its record removed, so the lease is free again. A lease
    /// another live worker holds is left alone.
    pub fn recover(&self) {
        let Some(dir) = &self.dir else { return };
        // Held: a live worker's session holds the display, and its record is its own.
        let Ok(Some(mut lease)) = kordlet_proc::lock::DisplayLease::try_acquire(dir, &self.display) else {
            return;
        };
        let Some(record) = kordlet_proc::lock::DisplayLease::read_record(dir, &self.display) else {
            return;
        };
        for holder in ScreenRecord::from_json(&record).trees() {
            if holder.holder_alive() && !holder.kill_holder_tree(std::time::Duration::from_secs(3)) {
                lease.preserve_record_on_drop();
                tracing::warn!(
                    pid = holder.pid,
                    "a session left on the screen by an earlier worker could not be stopped"
                );
            }
        }
        drop(lease);
    }
}

/// Whether the display's record names a session tree that is still alive.
fn leftover_alive(dir: &std::path::Path, display: &str) -> bool {
    kordlet_proc::lock::DisplayLease::read_record(dir, display)
        .is_some_and(|r| ScreenRecord::from_json(&r).trees().iter().any(|h| h.holder_alive()))
}

/// What the display's lease records about its holder: the job, the worker's process and each process tree leader the
/// session started.
#[derive(Debug, Clone)]
struct ScreenRecord {
    job_id: String,
    run_id: String,
    worker_pid: u32,
    leaders: Vec<kordlet_proc::tree::ProcIdentity>,
    members: Vec<kordlet_proc::tree::ProcIdentity>,
    boot: String,
}

impl ScreenRecord {
    fn new(user: &ScreenUser) -> ScreenRecord {
        ScreenRecord {
            job_id: user.job_id.clone(),
            run_id: user.run_id.clone(),
            worker_pid: std::process::id(),
            leaders: Vec::new(),
            members: Vec::new(),
            boot: kordlet_targets::worktree::wtlock::boot_id(),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        let leaders: Vec<[u64; 2]> = self.leaders.iter().map(|l| [u64::from(l.pid), l.start]).collect();
        let members: Vec<[u64; 2]> = self.members.iter().map(|l| [u64::from(l.pid), l.start]).collect();
        serde_json::json!({"job_id": self.job_id, "run_id": self.run_id, "worker_pid": self.worker_pid,
            "leaders": leaders, "members": members, "boot": self.boot})
    }

    fn from_json(v: &serde_json::Value) -> ScreenRecord {
        let text = |k: &str| {
            v.get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let identities = |key| {
            v.get(key)
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    a.iter()
                        .take(1024)
                        .filter_map(|l| {
                            Some(kordlet_proc::tree::ProcIdentity {
                                pid: u32::try_from(l.get(0)?.as_u64()?).ok()?,
                                start: l.get(1)?.as_u64()?,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        ScreenRecord {
            job_id: text("job_id"),
            run_id: text("run_id"),
            worker_pid: v
                .get("worker_pid")
                .and_then(serde_json::Value::as_u64)
                .and_then(|p| u32::try_from(p).ok())
                .unwrap_or(0),
            leaders: identities("leaders"),
            members: identities("members"),
            boot: text("boot"),
        }
    }

    /// Each recorded tree, as the worktree lock names a session's tree (pid and birth time, its group and what it
    /// started), so a tree left behind is recognised and stopped the same way.
    fn trees(&self) -> Vec<kordlet_targets::worktree::wtlock::Holder> {
        self.leaders
            .iter()
            .filter(|l| l.pid > 1 && l.pid != std::process::id())
            .map(|l| kordlet_targets::worktree::wtlock::Holder {
                step: self.job_id.clone(),
                attempt: 0,
                fence: 0,
                pid: l.pid,
                birth_time: l.start,
                tree: true,
                boot: self.boot.clone(),
                members: self.members.iter().map(|m| (m.pid, m.start)).collect(),
            })
            .collect()
    }
}

/// What the watch of a held screen shares with its hold.
#[derive(Default)]
struct Watch {
    stop: std::sync::atomic::AtomicBool,
    reason: Mutex<Option<ScreenReason>>,
    wake: std::sync::Condvar,
}

/// Reads the presence every `poll` until the hold is dropped or a reading stops the session ([`watch_step`]).
fn watch(
    shared: &Watch,
    presence: &dyn kordlet_proc::sysfacts::PresenceSource,
    policy: &Mutex<ScreenPolicy>,
    clock: &dyn kordlet_types::Clock,
    poll: std::time::Duration,
    initial: (std::time::Duration, std::time::Instant),
    lease: &Mutex<Option<(kordlet_proc::lock::DisplayLease, ScreenRecord)>>,
) {
    use std::sync::atomic::Ordering;
    let (idle_at_grant, granted) = initial;
    loop {
        {
            let reason = shared.reason.lock().unwrap_or_else(|p| p.into_inner());
            let (reason, _) = shared
                .wake
                .wait_timeout_while(reason, poll, |_| !shared.stop.load(Ordering::SeqCst))
                .unwrap_or_else(|p| p.into_inner());
            drop(reason);
        }
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        remember_tree_members(lease);
        let policy = *policy.lock().unwrap_or_else(|p| p.into_inner());
        let reading = presence.read();
        if let Some(reason) = watch_step(&reading, &policy, clock.now(), idle_at_grant, granted.elapsed()) {
            *shared.reason.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
            tracing::info!(reason = reason.code(), "the screen's session is stopped");
            // A provider close may wait for its own grace period. Hardware input must stop screen-driving
            // processes immediately, independently of that protocol's progress.
            stop_recorded_trees(lease, std::time::Duration::from_millis(500));
            return;
        }
    }
}

/// A held screen: the display's lease, the record of its holder and the watch of the owner's presence. Dropping it
/// stops the watch, removes the record and gives the lease back.
pub struct ScreenHold {
    shared: std::sync::Arc<Watch>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Taken (and so released) when the hold is dropped; a spawn observer that outlives the hold finds it empty.
    lease: std::sync::Arc<Mutex<Option<(kordlet_proc::lock::DisplayLease, ScreenRecord)>>>,
    user: std::sync::Arc<Mutex<Option<ScreenUser>>>,
}

impl std::fmt::Debug for ScreenHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenHold")
            .field("interrupted", &self.interrupted())
            .finish_non_exhaustive()
    }
}

impl ScreenHold {
    /// Why the session must stop using the screen, once the watch decided it.
    pub fn interrupted(&self) -> Option<ScreenReason> {
        *self.shared.reason.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Records `leader` (a process tree the session started) on the lease, so a tree that outlives the worker still
    /// holds the display and is stopped when the worker starts again.
    pub fn record_tree(&self, leader: kordlet_proc::tree::ProcIdentity) {
        record_leader(&self.lease, leader);
    }

    /// An observer for the session's spawns that records each leader ([`ScreenHold::record_tree`]); it records nothing
    /// once the hold is gone.
    pub fn recorder(&self) -> impl Fn(kordlet_proc::tree::ProcIdentity) + Send + Sync + 'static {
        let lease = std::sync::Arc::downgrade(&self.lease);
        move |leader| {
            if let Some(lease) = lease.upgrade() {
                record_leader(&lease, leader);
            }
        }
    }
}

fn record_leader(
    lease: &Mutex<Option<(kordlet_proc::lock::DisplayLease, ScreenRecord)>>,
    leader: kordlet_proc::tree::ProcIdentity,
) {
    let mut slot = lease.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((lease, record)) = slot.as_mut() {
        if !record.leaders.contains(&leader) && record.leaders.len() < 64 {
            record.leaders.push(leader);
        }
        if let Err(e) = lease.write_record(&record.to_json()) {
            tracing::warn!(error = %e, "the screen session's process tree could not be recorded");
        }
    }
}

/// Keep identities of descendants while their parent is alive. If a parent then exits (including one whose child
/// detached from its process group), recovery still recognises those children by pid and birth time.
fn remember_tree_members(lease: &Mutex<Option<(kordlet_proc::lock::DisplayLease, ScreenRecord)>>) {
    let mut slot = lease.lock().unwrap_or_else(|p| p.into_inner());
    let Some((lease, record)) = slot.as_mut() else { return };
    let Some(rows) = kordlet_proc::tree::processes() else {
        return;
    };
    let mut changed = false;
    for holder in record.trees() {
        for id in holder.tree_processes(&rows, false) {
            if !record.leaders.contains(&id) && !record.members.contains(&id) && record.members.len() < 1024 {
                record.members.push(id);
                changed = true;
            }
        }
    }
    if changed && let Err(e) = lease.write_record(&record.to_json()) {
        tracing::warn!(error = %e, "the screen session's descendants could not be recorded");
    }
}

fn stop_recorded_trees(
    lease: &Mutex<Option<(kordlet_proc::lock::DisplayLease, ScreenRecord)>>,
    budget: std::time::Duration,
) {
    let slot = lease.lock().unwrap_or_else(|p| p.into_inner());
    let Some((_, record)) = slot.as_ref() else { return };
    let until = std::time::Instant::now() + budget;
    for holder in record.trees() {
        // kill_holder_tree uses its grace twice (TERM then KILL); even after the total grace is spent every
        // identity still gets both signals, with no extra wait.
        let grace = until.saturating_duration_since(std::time::Instant::now()) / 2;
        let _ = holder.kill_holder_tree(grace.min(std::time::Duration::from_millis(100)));
    }
}

impl Drop for ScreenHold {
    fn drop(&mut self) {
        self.shared.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        remember_tree_members(&self.lease);
        if let Some((mut lease, record)) = self.lease.lock().unwrap_or_else(|p| p.into_inner()).take() {
            // A driver whose close did not confirm the end must not free a display still driven by its process
            // tree. Stop the recorded trees ourselves; retain the record if their end cannot be confirmed, so a
            // subsequent acquisition is refused and recovery can try again.
            for holder in record.trees() {
                if holder.holder_alive() && !holder.kill_holder_tree(std::time::Duration::from_secs(3)) {
                    lease.preserve_record_on_drop();
                }
            }
            drop(lease);
        }
        *self.user.lock().unwrap_or_else(|p| p.into_inner()) = None;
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

/// A presence the tests set by hand: the console's state and the owner's last hardware input (SCREEN-GUARD-01).
#[cfg(test)]
pub mod screen_testing {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use kordlet_proc::sysfacts::{ConsoleState, Presence, PresenceSource};

    /// The owner's hardware input as a test sets it: idle time grows from `idle` at `since`, as the OS's count does.
    pub struct FakePresence {
        state: Mutex<(ConsoleState, Option<(Duration, Instant)>)>,
    }

    impl FakePresence {
        /// An unlocked console whose owner has been idle for `idle`.
        pub fn idle(idle: Duration) -> FakePresence {
            FakePresence {
                state: Mutex::new((ConsoleState::Unlocked, Some((idle, Instant::now())))),
            }
        }

        /// The owner pressed a key or moved the mouse now: hardware input.
        pub fn input(&self) {
            self.state.lock().unwrap().1 = Some((Duration::ZERO, Instant::now()));
        }

        pub fn set_console(&self, console: ConsoleState) {
            self.state.lock().unwrap().0 = console;
        }

        /// The idle time cannot be read.
        pub fn unknown_idle(&self) {
            self.state.lock().unwrap().1 = None;
        }
    }

    impl PresenceSource for FakePresence {
        fn read(&self) -> Presence {
            let (console, idle) = *self.state.lock().unwrap();
            Presence {
                console,
                idle: idle.map(|(base, since)| base + since.elapsed()),
            }
        }
    }
}

#[cfg(test)]
mod screen_tests {
    use super::screen_testing::FakePresence;
    use super::*;
    use kordlet_proc::sysfacts::{ConsoleState, Presence};
    use kordlet_types::TsUs;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const NOW: TsUs = TsUs(1_000_000_000_000);

    fn presence(console: ConsoleState, idle_s: Option<u64>) -> Presence {
        Presence {
            console,
            idle: idle_s.map(Duration::from_secs),
        }
    }

    fn lent(lend: Option<Lend>) -> ScreenPolicy {
        ScreenPolicy {
            lend,
            ..ScreenPolicy::default()
        }
    }

    fn guard(dir: &std::path::Path, owner: &Arc<FakePresence>) -> ScreenGuard {
        ScreenGuard::new(
            dir,
            MAIN_DISPLAY,
            owner.clone(),
            Arc::new(kordlet_proc::clock::SystemClock),
        )
        .with_poll(Duration::from_millis(20))
    }

    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // The idle rule: an unlocked console whose owner has been idle for less than the machine's threshold (default 10
    // minutes) is the owner's; at the threshold and beyond it may be used. A machine's own threshold replaces the
    // default.
    #[test]
    fn the_screen_is_granted_only_at_or_past_the_idle_threshold() {
        let policy = ScreenPolicy::default();
        assert_eq!(policy.idle_threshold, Duration::from_secs(600));
        let unlocked = |s| presence(ConsoleState::Unlocked, Some(s));
        assert_eq!(grant(&unlocked(0), &policy, NOW), Err(ScreenReason::OwnerPresent));
        assert_eq!(grant(&unlocked(599), &policy, NOW), Err(ScreenReason::OwnerPresent));
        assert_eq!(grant(&unlocked(600), &policy, NOW), Ok(()));
        assert_eq!(grant(&unlocked(3600), &policy, NOW), Ok(()));
        let short = ScreenPolicy::from_answer(&json!({"idle_threshold_s": 120, "lent": false, "lent_until": null}));
        assert_eq!(short.idle_threshold, Duration::from_secs(120));
        assert_eq!(grant(&unlocked(119), &short, NOW), Err(ScreenReason::OwnerPresent));
        assert_eq!(grant(&unlocked(120), &short, NOW), Ok(()));
        // An unusable threshold keeps the default.
        for bad in [
            json!({"idle_threshold_s": 0}),
            json!({"idle_threshold_s": "x"}),
            json!({}),
        ] {
            assert_eq!(
                ScreenPolicy::from_answer(&bad).idle_threshold,
                DEFAULT_IDLE_THRESHOLD,
                "{bad}"
            );
        }
    }

    // A locked screen is never used, lent or not, however long the owner has been away; a presence that cannot be read
    // never grants, since the owner's input could not then stop the session.
    #[test]
    fn a_locked_or_unreadable_screen_is_refused_even_when_lent() {
        for policy in [
            lent(None),
            lent(Some(Lend::UntilTakenBack)),
            lent(Some(Lend::Until(TsUs(NOW.0 + 60_000_000)))),
        ] {
            assert_eq!(
                grant(&presence(ConsoleState::Locked, Some(86_400)), &policy, NOW),
                Err(ScreenReason::ScreenLocked)
            );
            assert_eq!(
                grant(&presence(ConsoleState::Unknown, Some(86_400)), &policy, NOW),
                Err(ScreenReason::ScreenUnknown)
            );
            assert_eq!(
                grant(&presence(ConsoleState::Unlocked, None), &policy, NOW),
                Err(ScreenReason::ScreenUnknown)
            );
        }
        assert_eq!(ScreenReason::OwnerPresent.message(), "The owner is using the screen");
        assert_eq!(ScreenReason::ScreenLocked.code(), "screen_locked");
    }

    // The owner's lend: until a time (granted before it, not at or after it) or until taken back; a beat that no
    // longer says lent is the take-back. The idle rule holds again once the lend is over.
    #[test]
    fn a_lend_grants_until_its_end_or_until_it_is_taken_back() {
        let active = presence(ConsoleState::Unlocked, Some(5));
        let until = ScreenPolicy::from_answer(&json!({"lent": true, "lent_until": (NOW.0 / 1_000_000 + 3600) as f64}));
        assert_eq!(until.lend, Some(Lend::Until(TsUs(NOW.0 + 3_600_000_000))));
        assert_eq!(grant(&active, &until, NOW), Ok(()));
        assert_eq!(grant(&active, &until, TsUs(NOW.0 + 3_599_000_000)), Ok(()));
        assert_eq!(
            grant(&active, &until, TsUs(NOW.0 + 3_600_000_000)),
            Err(ScreenReason::OwnerPresent),
            "the lend has ended"
        );
        let open = ScreenPolicy::from_answer(&json!({"lent": true, "lent_until": null}));
        assert_eq!(open.lend, Some(Lend::UntilTakenBack));
        assert_eq!(grant(&active, &open, TsUs(NOW.0 + 86_400_000_000)), Ok(()));
        let taken_back = ScreenPolicy::from_answer(&json!({"lent": false, "lent_until": null}));
        assert_eq!(taken_back.lend, None);
        assert_eq!(grant(&active, &taken_back, NOW), Err(ScreenReason::OwnerPresent));
    }

    // Only the OS's count of hardware input decides: idle time that keeps growing while the session works (its own
    // events never reset it) is no input; idle time that fell back is the owner at the keyboard or mouse, lent or not.
    // A screen locked meanwhile, or a lend taken back while the owner was recently active, also stops the session.
    #[test]
    fn only_hardware_input_since_the_grant_stops_a_session() {
        let granted = Duration::from_secs(700);
        let policy = ScreenPolicy::default();
        let at = |idle_s: u64| presence(ConsoleState::Unlocked, Some(idle_s));
        assert_eq!(
            watch_step(&at(730), &policy, NOW, granted, Duration::from_secs(30)),
            None
        );
        assert_eq!(
            watch_step(&at(730), &policy, NOW, granted, Duration::from_micros(30_000_500)),
            None,
            "within the slack"
        );
        assert_eq!(
            watch_step(&at(600), &policy, NOW, granted, Duration::from_secs(1)),
            Some(ScreenReason::OwnerPresent),
            "input put the idle time back below the threshold"
        );
        let open = lent(Some(Lend::UntilTakenBack));
        let fresh = Duration::from_secs(2);
        assert_eq!(watch_step(&at(32), &open, NOW, fresh, Duration::from_secs(30)), None);
        assert!(
            input_since(
                Duration::from_millis(5),
                Duration::from_secs(1),
                Duration::from_millis(900)
            ),
            "input immediately after a freshly lent grant must not disappear inside a large jitter allowance"
        );
        assert_eq!(
            watch_step(&at(1), &open, NOW, fresh, Duration::from_secs(30)),
            Some(ScreenReason::OwnerPresent),
            "a lent screen is still the owner's when they touch it"
        );
        assert_eq!(
            watch_step(&at(32), &ScreenPolicy::default(), NOW, fresh, Duration::from_secs(30)),
            Some(ScreenReason::OwnerPresent),
            "the lend was taken back while the owner had been idle for less than the threshold"
        );
        assert_eq!(
            watch_step(
                &presence(ConsoleState::Locked, Some(731)),
                &policy,
                NOW,
                granted,
                Duration::from_secs(31)
            ),
            Some(ScreenReason::ScreenLocked)
        );
    }

    // One session per display: the guard's own holder and another guard on the same leases (another worker of this
    // user) are refused while the lease is held; dropping the hold (the session ended) frees it at once.
    #[test]
    fn one_session_holds_a_display_and_its_end_gives_the_lease_back() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Arc::new(FakePresence::idle(Duration::from_secs(900)));
        let a = guard(dir.path(), &owner);
        let b = guard(dir.path(), &owner);
        assert_eq!(a.report()["state"], "free");
        let hold = a.acquire("job-1", "run-1").unwrap();
        assert_eq!(a.acquire("job-2", "run-2").unwrap_err(), ScreenReason::ScreenBusy);
        assert_eq!(b.acquire("job-2", "run-2").unwrap_err(), ScreenReason::ScreenBusy);
        let report = a.report();
        assert_eq!(
            (
                &report["state"],
                &report["job_id"],
                &report["run_id"],
                &report["display"]
            ),
            (&json!("in_use"), &json!("job-1"), &json!("run-1"), &json!("main"))
        );
        let record = kordlet_proc::lock::DisplayLease::read_record(&dir.path().join(SCREEN_DIR), MAIN_DISPLAY).unwrap();
        assert_eq!(record["job_id"], "job-1");
        drop(hold);
        assert_eq!(a.report()["state"], "free");
        assert!(kordlet_proc::lock::DisplayLease::read_record(&dir.path().join(SCREEN_DIR), MAIN_DISPLAY).is_none());
        let again = b.acquire("job-2", "run-2").unwrap();
        assert_eq!(a.acquire("job-3", "run-3").unwrap_err(), ScreenReason::ScreenBusy);
        drop(again);
        // Another display is another lease.
        let other = ScreenGuard::new(
            dir.path(),
            "second",
            owner.clone(),
            Arc::new(kordlet_proc::clock::SystemClock),
        );
        let _main = a.acquire("job-4", "run-4").unwrap();
        assert!(other.acquire("job-5", "run-5").is_ok());
    }

    // The board's states: free, owner active, locked, unknown (no presence), in use; a guard without a presence source
    // never grants. Settings the worker cannot read end a lend.
    #[test]
    fn the_report_says_what_the_guard_sees() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Arc::new(FakePresence::idle(Duration::from_secs(30)));
        let g = guard(dir.path(), &owner);
        let report = g.report();
        assert_eq!(
            (&report["state"], &report["threshold_s"], &report["lent"]),
            (&json!("owner_active"), &json!(600), &json!(false))
        );
        assert_eq!(g.acquire("job-1", "run-1").unwrap_err(), ScreenReason::OwnerPresent);
        g.set_policy(Some(
            &json!({"idle_threshold_s": 600, "lent": true, "lent_until": null}),
        ));
        assert_eq!(
            (&g.report()["state"], &g.report()["lent"]),
            (&json!("free"), &json!(true))
        );
        owner.set_console(ConsoleState::Locked);
        assert_eq!(g.report()["state"], "locked");
        assert_eq!(g.acquire("job-1", "run-1").unwrap_err(), ScreenReason::ScreenLocked);
        owner.set_console(ConsoleState::Unlocked);
        owner.unknown_idle();
        assert_eq!(g.report()["state"], "unknown");
        g.set_policy(None);
        assert!(g.policy().lend.is_some(), "no answer changes nothing");
        g.set_policy(Some(
            &json!({"idle_threshold_s": 900, "lent": true, "lent_until": null}),
        ));
        g.drop_lend();
        assert_eq!(
            g.policy(),
            ScreenPolicy {
                idle_threshold: Duration::from_secs(900),
                lend: None
            },
            "settings that cannot be read end the lend and keep the threshold"
        );
        let none = ScreenGuard::unavailable();
        assert_eq!(none.report()["state"], "unknown");
        assert_eq!(none.acquire("job-1", "run-1").unwrap_err(), ScreenReason::ScreenUnknown);
    }

    // Real input while a session holds the screen: the watch decides at its next reading that the owner is using it;
    // dropping the hold then frees the lease. A session whose owner stays away is never stopped.
    #[test]
    fn the_watch_sees_the_owners_input_within_a_poll() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Arc::new(FakePresence::idle(Duration::from_secs(900)));
        let g = guard(dir.path(), &owner);
        let hold = g.acquire("job-1", "run-1").unwrap();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(hold.interrupted(), None, "the owner stayed away");
        owner.input();
        wait_for("the watch to see the input", || hold.interrupted().is_some());
        assert_eq!(hold.interrupted(), Some(ScreenReason::OwnerPresent));
        drop(hold);
        owner.set_console(ConsoleState::Unlocked);
        assert_eq!(
            g.report()["state"],
            "owner_active",
            "the lease is back and the owner is at the machine"
        );
        // A lend taken back while the owner was active stops the session too.
        g.set_policy(Some(&json!({"lent": true, "lent_until": null})));
        let lent_hold = g.acquire("job-2", "run-2").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(lent_hold.interrupted(), None);
        g.set_policy(Some(&json!({"lent": false, "lent_until": null})));
        wait_for("the take-back", || lent_hold.interrupted().is_some());
        assert_eq!(lent_hold.interrupted(), Some(ScreenReason::OwnerPresent));
    }

    #[test]
    fn presence_is_checked_again_after_taking_the_lease() {
        struct Locking(std::sync::atomic::AtomicUsize);
        impl kordlet_proc::sysfacts::PresenceSource for Locking {
            fn read(&self) -> Presence {
                let first = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                presence(
                    if first {
                        ConsoleState::Unlocked
                    } else {
                        ConsoleState::Locked
                    },
                    Some(900),
                )
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let g = ScreenGuard::new(
            dir.path(),
            MAIN_DISPLAY,
            Arc::new(Locking(std::sync::atomic::AtomicUsize::new(0))),
            Arc::new(kordlet_proc::clock::SystemClock),
        );
        assert_eq!(g.acquire("job-1", "run-1").unwrap_err(), ScreenReason::ScreenLocked);
        assert!(
            kordlet_proc::lock::DisplayLease::try_acquire(&dir.path().join(SCREEN_DIR), MAIN_DISPLAY)
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn ending_a_hold_stops_a_tree_the_driver_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Arc::new(FakePresence::idle(Duration::from_secs(900)));
        let g = guard(dir.path(), &owner);
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let hold = g.acquire("job-1", "run-1").unwrap();
        hold.record_tree(kordlet_proc::tree::identity(child.id()).unwrap());
        drop(hold);
        assert!(
            !child.wait().unwrap().success(),
            "the screen session's left tree was stopped"
        );
        assert!(g.acquire("job-2", "run-2").is_ok());
    }

    // Release on crash and on restart: a session tree recorded on the lease that outlived its worker (the worker's
    // lock went with its process, the record stayed) still holds the display; the worker that starts next stops that
    // tree and the lease is free again.
    #[cfg(unix)]
    #[test]
    fn a_tree_left_on_the_screen_by_a_crashed_worker_is_stopped_at_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let owner = Arc::new(FakePresence::idle(Duration::from_secs(900)));
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let leader = kordlet_proc::tree::identity(child.id()).unwrap();
        let leases = dir.path().join(SCREEN_DIR);
        // A crash leaves the recorded tree alive and drops only the OS lock; normal ScreenHold::drop instead
        // stops anything the driver did not confirm ending.
        let mut lease = kordlet_proc::lock::DisplayLease::try_acquire(&leases, MAIN_DISPLAY)
            .unwrap()
            .unwrap();
        let mut holder = ScreenRecord::new(&ScreenUser {
            job_id: "job-1".into(),
            run_id: "run-1".into(),
        });
        holder.leaders.push(leader);
        lease.write_record(&holder.to_json()).unwrap();
        let record = kordlet_proc::lock::DisplayLease::read_record(&leases, MAIN_DISPLAY).unwrap();
        assert_eq!(record["leaders"][0][0], json!(child.id()));
        // The worker dies: its lock goes with its process, its record stays behind.
        lease.preserve_record_on_drop();
        drop(lease);
        let restarted = guard(dir.path(), &owner);
        assert_eq!(
            restarted.acquire("job-2", "run-2").unwrap_err(),
            ScreenReason::ScreenBusy,
            "the left tree still holds the display"
        );
        restarted.recover();
        let status = child.wait().unwrap();
        assert!(!status.success(), "the left tree was stopped: {status:?}");
        assert!(restarted.acquire("job-2", "run-2").is_ok());
    }
}
