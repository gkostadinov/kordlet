//! `kordlet sentinel`: the watcher that notices a silent controller (`ARCHITECTURE.md` 9.3).
//!
//! It listens for the controller's signed heartbeats (`kordlet_controller::sentinel_proto`, every 15 s), keeps the push
//! subscriptions they carry, and checks every [`TICK`]. After [`SILENCE`] without a valid heartbeat it pages the owner,
//! "controller not responding since <time>", once per outage, through Web Push with its own copy of the VAPID key, and
//! records the gap in `<data dir>/sentinel/gaps.log`. Before it pages it checks that it did not just wake from sleep
//! (its continuous clock moved more than its awake clock), that the wall clock did not jump, and that a second target
//! answers (its own network is up); if one check fails it waits one more tick instead. A controller that still beats
//! but reports a degraded mode (`disk_full`: it serves reads only) pages too, "controller degraded: <mode>", once each
//! time it enters a mode, and the gap log records it. Run it on an always-on machine.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use clap::{Arg, ArgMatches, Command};
use kordlet_controller::push::{PushBody, Sender, Subscription};
use kordlet_controller::sentinel_proto::{self, SignedHeartbeat};
use kordlet_net::{LiveGrant, NetPolicy};
use kordlet_secrets::sign::PublicKey;

/// How often the sentinel looks.
pub const TICK: Duration = Duration::from_secs(15);
/// The silence after which it pages.
pub const SILENCE: Duration = Duration::from_secs(60);
/// How far a heartbeat's stamp may be from the sentinel's clock.
pub const FRESH_MS: u64 = 120_000;
/// A difference between clocks over this counts as a sleep or a jump.
const SKEW_MS: u64 = 5_000;

/// The three clocks at one moment, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clocks {
    pub wall_ms: u64,
    /// Stops while the machine sleeps.
    pub awake_ms: u64,
    /// Keeps counting while it sleeps.
    pub continuous_ms: u64,
}

impl Clocks {
    pub fn now() -> Clocks {
        Clocks {
            wall_ms: (kordlet_proc::clock::wall_us().0 / 1000).max(0) as u64,
            awake_ms: kordlet_proc::awake_us() / 1000,
            continuous_ms: kordlet_proc::continuous_us() / 1000,
        }
    }
}

/// What a tick decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    /// Silent long enough, but a check failed: look again next tick.
    Waiting(&'static str),
    /// Page: silent since this wall time.
    Page {
        since_wall_ms: u64,
    },
    /// Page: the controller beats but entered these degraded modes.
    Degraded {
        modes: Vec<String>,
    },
}

/// The sentinel's memory.
#[derive(Debug, Default)]
pub struct Watch {
    last_beat: Option<(u64, u64)>,
    started_awake_ms: Option<u64>,
    last_tick: Option<Clocks>,
    paged: bool,
    last_seq: u64,
    last_ts_ms: u64,
    pub subscriptions: Vec<Subscription>,
    /// The degraded modes of the last heartbeat.
    degraded: Vec<String>,
    /// The degraded modes already paged; a mode that ends leaves it, so entering it again pages again.
    paged_degraded: Vec<String>,
}

impl Watch {
    /// Records a verified heartbeat. One stamped more than [`FRESH_MS`] away from this clock is refused, so a captured
    /// heartbeat replayed later keeps nobody quiet; within that window a repeat (neither a higher sequence nor a later
    /// stamp) is refused too. A later stamp counts even with a lower sequence: a controller restarted after its clock
    /// stepped back still beats. `degraded` is the modes the heartbeat reports.
    pub fn beat(
        &mut self,
        now: Clocks,
        seq: u64,
        ts_ms: u64,
        subscriptions: Vec<Subscription>,
        degraded: Vec<String>,
    ) -> bool {
        if now.wall_ms.abs_diff(ts_ms) > FRESH_MS || (seq <= self.last_seq && ts_ms <= self.last_ts_ms) {
            return false;
        }
        self.last_seq = seq;
        self.last_ts_ms = ts_ms;
        self.last_beat = Some((now.wall_ms, now.awake_ms));
        self.subscriptions = subscriptions;
        self.paged = false;
        self.paged_degraded.retain(|m| degraded.contains(m));
        self.degraded = degraded;
        true
    }

    /// One look. `network_ok` is whether the second target answered.
    pub fn tick(&mut self, now: Clocks, network_ok: bool) -> Verdict {
        let started = *self.started_awake_ms.get_or_insert(now.awake_ms);
        let previous = self.last_tick.replace(now);
        let slept = previous.is_some_and(|p| {
            let cont = now.continuous_ms.saturating_sub(p.continuous_ms);
            let awake = now.awake_ms.saturating_sub(p.awake_ms);
            cont.saturating_sub(awake) > SKEW_MS
        });
        let jumped = previous.is_some_and(|p| {
            let wall = now.wall_ms as i128 - p.wall_ms as i128;
            let cont = now.continuous_ms as i128 - p.continuous_ms as i128;
            (wall - cont).unsigned_abs() > SKEW_MS as u128
        });
        let (since_wall, since_awake) = self.last_beat.unwrap_or((now.wall_ms, started));
        if now.awake_ms.saturating_sub(since_awake) < SILENCE.as_millis() as u64 || self.paged {
            // A controller that beats needs no sleep, clock or network check to be believed about its own state.
            let fresh: Vec<String> = self
                .degraded
                .iter()
                .filter(|m| !self.paged_degraded.contains(m))
                .cloned()
                .collect();
            if fresh.is_empty() || self.paged {
                return Verdict::Fine;
            }
            self.paged_degraded.extend(fresh.iter().cloned());
            return Verdict::Degraded { modes: fresh };
        }
        if slept {
            return Verdict::Waiting("the sentinel just woke from sleep");
        }
        if jumped {
            return Verdict::Waiting("the wall clock jumped");
        }
        if !network_ok {
            return Verdict::Waiting("the sentinel's own network is down");
        }
        self.paged = true;
        Verdict::Page {
            since_wall_ms: since_wall,
        }
    }
}

/// The page for a controller that entered degraded modes: the mode names and what they mean for the owner, no detail.
pub fn degraded_title(modes: &[String]) -> String {
    let reads_only = modes.iter().any(|m| m == "disk_full");
    format!(
        "Controller degraded: {}{}",
        modes.join(", "),
        if reads_only { " (serving reads only)" } else { "" }
    )
}

/// The `sentinel` command.
pub fn command() -> Command {
    Command::new("sentinel")
        .about("Run the sentinel: page the owner when the controller goes silent")
        .arg(
            Arg::new("listen")
                .long("listen")
                .value_name("ADDR")
                .help("Where heartbeats arrive (host:port)")
                .required(true),
        )
        .arg(
            Arg::new("controller-key")
                .long("controller-key")
                .value_name("HEX")
                .help("The controller's heartbeat public key")
                .required(true),
        )
        .arg(
            Arg::new("data-dir")
                .long("data-dir")
                .value_name("DIR")
                .help("The sentinel's directory: push/vapid.key (copied from the controller) and the gap log")
                .required(true),
        )
        .arg(
            Arg::new("second-target")
                .long("second-target")
                .value_name("URL")
                .help("A URL that answers when the sentinel's own network is up")
                .required(true),
        )
}

fn record_gap(dir: &Path, line: &str) {
    use std::io::Write as _;
    let path = dir.join("sentinel").join("gaps.log");
    if let Some(parent) = path.parent() {
        let _ = kordlet_proc::private_dir(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

struct Shared {
    watch: Mutex<Watch>,
    key: PublicKey,
}

async fn heartbeat(State(shared): State<Arc<Shared>>, body: axum::body::Bytes) -> StatusCode {
    let Ok(signed) = serde_json::from_slice::<SignedHeartbeat>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if !sentinel_proto::verify(&shared.key, &signed) {
        return StatusCode::FORBIDDEN;
    }
    let mut watch = shared.watch.lock().unwrap_or_else(|p| p.into_inner());
    if watch.beat(
        Clocks::now(),
        signed.heartbeat.seq,
        signed.heartbeat.ts_ms,
        signed.heartbeat.subscriptions,
        signed.heartbeat.degraded,
    ) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CONFLICT
    }
}

fn serve(matches: &ArgMatches) -> Result<(), String> {
    let listen: std::net::SocketAddr = matches
        .get_one::<String>("listen")
        .and_then(|a| a.parse().ok())
        .ok_or("--listen needs host:port")?;
    let key = matches
        .get_one::<String>("controller-key")
        .and_then(|k| PublicKey::from_hex(k))
        .ok_or("--controller-key must be the controller's 64-hex heartbeat key")?;
    let dir = PathBuf::from(matches.get_one::<String>("data-dir").cloned().unwrap_or_default());
    if !dir.join(kordlet_api::v2::push::KEY_FILE).is_file() {
        return Err(format!(
            "copy the controller's {} into {} first",
            kordlet_api::v2::push::KEY_FILE,
            dir.display()
        ));
    }
    let second = matches.get_one::<String>("second-target").cloned().unwrap_or_default();
    let grant = LiveGrant::issue("sentinel");
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let shared = Arc::new(Shared {
        watch: Mutex::new(Watch::default()),
        key,
    });
    let sender =
        kordlet_api::v2::push::WebPush::new(grant.clone(), &dir, "mailto:owner@localhost", runtime.handle().clone())?;
    let mut policy = NetPolicy::new().allow_listen_beyond_loopback();
    if listen.ip().is_loopback() {
        policy = NetPolicy::new();
    }
    let _guard = runtime.enter();
    let listener = kordlet_net::listen::tcp(listen, policy).map_err(|e| e.to_string())?;
    let app = Router::new()
        .route(sentinel_proto::PATH, post(heartbeat))
        .with_state(shared.clone());
    runtime.spawn(listener.serve_with_shutdown(app, std::future::pending::<()>()));
    let probe = kordlet_net::Client::try_new(NetPolicy::new().with_timeout(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    eprintln!("kordlet sentinel: listening on {listen}");
    loop {
        std::thread::sleep(TICK);
        let network_ok = kordlet_net::Request::get(&second)
            .map(|r| runtime.block_on(probe.send(&grant, r)).is_ok())
            .unwrap_or(false);
        let (verdict, subscriptions) = {
            let mut watch = shared.watch.lock().unwrap_or_else(|p| p.into_inner());
            let v = watch.tick(Clocks::now(), network_ok);
            (v, watch.subscriptions.clone())
        };
        let page = |title: String| {
            let body = PushBody {
                id: "controller".into(),
                title,
            };
            subscriptions
                .iter()
                .filter(|s| sender.send(s, &body) == kordlet_controller::push::Outcome::Delivered)
                .count()
        };
        match verdict {
            Verdict::Page { since_wall_ms } => {
                let since = kordlet_types::rfc3339(kordlet_types::TsUs(since_wall_ms as i64 * 1000));
                let delivered = page(format!("Controller not responding since {since}"));
                record_gap(&dir, &format!("silent since {since}; paged {delivered} devices"));
            }
            Verdict::Degraded { modes } => {
                let at = kordlet_types::rfc3339(kordlet_proc::clock::wall_us());
                let delivered = page(degraded_title(&modes));
                record_gap(
                    &dir,
                    &format!("degraded ({}) at {at}; paged {delivered} devices", modes.join(", ")),
                );
            }
            Verdict::Waiting(why) => eprintln!("kordlet sentinel: silent, not paging yet: {why}"),
            Verdict::Fine => {}
        }
    }
}

/// Runs the `sentinel` command.
pub fn run(matches: &ArgMatches) -> ExitCode {
    match serve(matches) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kordlet sentinel: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A simulated sentinel: ticks every 15 s, heartbeats every 15 s while the controller is up.
    struct Sim {
        watch: Watch,
        clocks: Clocks,
        seq: u64,
    }

    impl Sim {
        fn new() -> Sim {
            Sim {
                watch: Watch::default(),
                clocks: Clocks {
                    wall_ms: 1_767_225_600_000,
                    awake_ms: 1_000_000,
                    continuous_ms: 1_000_000,
                },
                seq: 0,
            }
        }

        fn advance(&mut self, ms: u64) {
            self.clocks.wall_ms += ms;
            self.clocks.awake_ms += ms;
            self.clocks.continuous_ms += ms;
        }

        /// Runs `seconds` in 15 s steps; `up(t)` says whether the controller sends at second `t`.
        fn run(&mut self, seconds: u64, up: impl Fn(u64) -> bool, network: bool) -> Option<u64> {
            let mut t = 0;
            while t < seconds {
                self.advance(15_000);
                t += 15;
                if up(t) {
                    self.seq += 1;
                    self.watch
                        .beat(self.clocks, self.seq, self.clocks.wall_ms, Vec::new(), Vec::new());
                }
                if let Verdict::Page { .. } = self.watch.tick(self.clocks, network) {
                    return Some(t);
                }
            }
            None
        }
    }

    #[test]
    fn a_killed_controller_pages_within_75_seconds_once() {
        let mut sim = Sim::new();
        let paged_at = sim.run(600, |t| t <= 150, true).expect("paged");
        assert!(paged_at > 150 && paged_at <= 150 + 75, "paged at {paged_at}");
        // Once per outage.
        assert_eq!(sim.run(300, |_| false, true), None);
    }

    #[test]
    fn a_20_second_restart_does_not_page() {
        let mut sim = Sim::new();
        assert_eq!(sim.run(600, |t| !(150..=170).contains(&t), true), None);
    }

    #[test]
    fn its_own_sleep_does_not_page() {
        let mut sim = Sim::new();
        sim.run(60, |_| true, true);
        // Ten minutes of sleep: the continuous and wall clocks move, the awake clock does not.
        sim.clocks.wall_ms += 600_000;
        sim.clocks.continuous_ms += 600_000;
        assert_eq!(sim.watch.tick(sim.clocks, true), Verdict::Fine);
        // Awake again, the controller is silent for a while; the first look after waking never pages.
        sim.advance(70_000);
        sim.clocks.continuous_ms += 10_000;
        assert_eq!(
            sim.watch.tick(sim.clocks, true),
            Verdict::Waiting("the sentinel just woke from sleep")
        );
    }

    #[test]
    fn its_own_network_being_down_does_not_page() {
        let mut sim = Sim::new();
        assert_eq!(sim.run(600, |t| t <= 60, false), None);
        // Once the network is back and the controller still silent, it pages.
        assert!(sim.run(30, |_| false, true).is_some());
    }

    #[test]
    fn a_wall_clock_jump_waits_one_tick() {
        let mut sim = Sim::new();
        sim.run(30, |_| true, true);
        sim.advance(90_000);
        sim.clocks.wall_ms += 3_600_000;
        assert_eq!(
            sim.watch.tick(sim.clocks, true),
            Verdict::Waiting("the wall clock jumped")
        );
        sim.advance(15_000);
        assert!(matches!(sim.watch.tick(sim.clocks, true), Verdict::Page { .. }));
    }

    // A controller that beats but entered a degraded mode pages once per mode it enters, at once, and again when it
    // enters the mode again after leaving it; a silent controller's page is unchanged.
    #[test]
    fn a_degraded_controller_pages_once_per_mode_it_enters() {
        let mut sim = Sim::new();
        assert_eq!(sim.run(60, |_| true, true), None);
        let full = vec!["disk_full".to_string()];
        let beat = |sim: &mut Sim, modes: &[String]| {
            sim.advance(15_000);
            sim.seq += 1;
            assert!(
                sim.watch
                    .beat(sim.clocks, sim.seq, sim.clocks.wall_ms, Vec::new(), modes.to_vec())
            );
            sim.watch.tick(sim.clocks, true)
        };
        assert_eq!(beat(&mut sim, &full), Verdict::Degraded { modes: full.clone() });
        assert_eq!(
            degraded_title(&full),
            "Controller degraded: disk_full (serving reads only)"
        );
        for _ in 0..10 {
            assert_eq!(beat(&mut sim, &full), Verdict::Fine, "once per mode");
        }
        let both = vec!["chain".to_string(), "disk_full".to_string()];
        assert_eq!(
            beat(&mut sim, &both),
            Verdict::Degraded {
                modes: vec!["chain".into()]
            },
            "only the new mode"
        );
        assert_eq!(beat(&mut sim, &[]), Verdict::Fine, "space returned");
        assert_eq!(
            beat(&mut sim, &full),
            Verdict::Degraded { modes: full.clone() },
            "entered again"
        );
        // Its own network down does not hide a mode a heartbeat reported.
        sim.advance(15_000);
        sim.seq += 1;
        sim.watch.beat(
            sim.clocks,
            sim.seq,
            sim.clocks.wall_ms,
            Vec::new(),
            vec!["clock_failed".into()],
        );
        assert_eq!(
            sim.watch.tick(sim.clocks, false),
            Verdict::Degraded {
                modes: vec!["clock_failed".into()]
            }
        );
        // Then silence: the not-responding page as before.
        assert!(sim.run(120, |_| false, true).is_some());
    }

    #[test]
    fn a_replayed_heartbeat_is_ignored() {
        let mut w = Watch::default();
        let c = Clocks {
            wall_ms: 1,
            awake_ms: 1,
            continuous_ms: 1,
        };
        assert!(w.beat(c, 5, 1, Vec::new(), Vec::new()));
        assert!(!w.beat(c, 5, 1, Vec::new(), Vec::new()));
        assert!(!w.beat(c, 4, 1, Vec::new(), Vec::new()));
        // A restarted controller whose clock stepped back beats with a lower sequence but a later stamp.
        let later = Clocks { wall_ms: 60_000, ..c };
        assert!(w.beat(later, 2, 59_000, Vec::new(), Vec::new()));
        // A stamp far from this clock is a replay.
        assert!(!w.beat(later, 99, 59_000 + 3_600_000, Vec::new(), Vec::new()));
    }
}
