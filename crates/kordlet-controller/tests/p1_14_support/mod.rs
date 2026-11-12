//! Shared helpers of the P1-14 integration tests: a manual clock, seeded entropy, a journal in a temporary
//! directory, and a planted decider.
//!
//! The planted decider stands in for command families that later packages fill. It answers the test commands below
//! and hands every other command to `kordlet_domain::decide`. Test commands travel as `System::PollerSetting` with a
//! key that starts with `test:`, which the real decider refuses, so they can never reach it by accident:
//!
//! | Key | Effect |
//! |---|---|
//! | `test:set:<key>` | writes setting `<key>` = data |
//! | `test:step:<id>` | writes step `<id>` with data's fields (`run_id`, `status`) |
//! | `test:worker:<id>` | registers worker `<id>` |
//! | `test:lease:<step>` | grants a lease on attempt data.attempt (and a worker contact) |
//! | `test:renew:<step>` | renews the lease of attempt data.attempt to data.until |
//! | `test:volatile:<step>` | writes a volatile value |
//! | `test:timer:<id>` | sets a timer of kind data.kind (default `test.ping`), due data.due (microseconds), payload data.payload |
//! | `test:rearm:<id>` | re-arms timer `<id>` as a `test.ping` due data.due and writes setting `rearmed` |
//! | `test:cancel:<id>` | cancels timer `<id>` and writes setting `cancelled` |
//! | `test:outbox:<service>` | emits an outbound item for `<service>` |
//! | `test:random` | answers a random number and writes it as setting `random` |
//! | `test:read` | answers the queued steps and the workers this transaction sees, in order |
//! | `test:panic` | panics inside the decider |
//! | `test:big:<key>` | writes setting `<key>` = 4000 bytes of text (fills a small page budget) |
//!
//! `System::Started` and `System::Tick` decide nothing here (their real deciders are filled by other packages), and
//! `Operator::Control` writes the `paused` setting as v1's `control` does.

#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use kordlet_controller::Config;
use kordlet_controller::startup::{Extensions, Handle, StartOptions, try_start_with};
use kordlet_domain::command::operator::Cmd as OperatorCmd;
use kordlet_domain::command::system::Cmd as SystemCmd;
use kordlet_domain::engine::{Decision, LeaseOp, Outbound, TimerOp, VolatileOp};
use kordlet_domain::entities::{settings, step, worker};
use kordlet_domain::view::fields_set;
use kordlet_domain::{
    Actor, Command, Ctx, IdemKey, PromptKey, PromptVars, Prompts, Rejection, Rendered, Reply, Submission,
};
use kordlet_journal::{Journal, OpenOpts, Timer};
use kordlet_proc::FsKind;
use kordlet_types::{Clock, Entropy, LeaseState, TsUs};
use serde_json::{Map, Value, json};

/// 2026-01-01T00:00:00Z.
pub const T0: i64 = 1_767_225_600_000_000;

/// A clock that moves only when told.
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn at(us: i64) -> Arc<Self> {
        Arc::new(ManualClock(AtomicI64::new(us)))
    }
    pub fn advance(&self, us: i64) {
        self.0.fetch_add(us, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> TsUs {
        TsUs(self.0.load(Ordering::SeqCst))
    }
    fn monotonic_us(&self) -> u64 {
        (self.0.load(Ordering::SeqCst) - T0).max(0) as u64
    }
    fn continuous_us(&self) -> u64 {
        self.monotonic_us()
    }
}

/// Deterministic entropy: a counter.
pub struct Seeded(pub u64);

impl Entropy for Seeded {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *b = (self.0 >> 56) as u8;
        }
    }
}

/// Prompts that are never rendered by the test commands.
pub struct NoKit;

impl Prompts for NoKit {
    fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
        Rendered {
            text: key.name().to_string(),
            kit_hash: "none".into(),
        }
    }
    fn data(&self, _: &str) -> Option<&str> {
        None
    }
    fn data_paths(&self, _: &str) -> Vec<&str> {
        Vec::new()
    }
}

pub fn local(_: &Path) -> std::io::Result<FsKind> {
    Ok(FsKind::Local)
}

/// Journal options for tests: the domain's indexes, a small reserve, a manual clock.
pub fn journal_opts(clock: Arc<ManualClock>) -> OpenOpts {
    let mut o = OpenOpts::new(clock);
    o.indexes = kordlet_domain::indexes();
    o.pragmas.fs_check = local;
    o.reserve_bytes = 4096;
    o.readers = 2;
    o
}

pub fn open_journal(dir: &Path, clock: Arc<ManualClock>) -> Journal {
    Journal::open(dir, journal_opts(clock)).expect("the journal opens")
}

fn plenty(_: &Path) -> std::io::Result<u64> {
    Ok(u64::MAX / 2)
}

/// A configuration for tests: no clock driver, no periodic disk check, a disk with plenty of space.
pub fn config() -> Config {
    let mut c = Config::default();
    c.limits.clock_driver = false;
    c.limits.disk_check_interval = std::time::Duration::ZERO;
    c.limits.free_bytes = plenty;
    c
}

/// The route of the test timers: `test.ping` writes the setting `pinged`; `test.rearm` re-arms itself at
/// payload.next; `test.cancel` cancels itself; `test.reject` is refused; `test.panic` panics; any other kind is
/// unknown.
pub fn test_route(timer: &Timer) -> Option<Submission> {
    let id = &timer.id;
    match timer.kind.as_str() {
        "test.ping" => Some(cmd("test:set:pinged", json!({"id": id}))),
        "test.rearm" => Some(cmd(
            &format!("test:rearm:{id}"),
            json!({"due": timer.payload.get("next").cloned().unwrap_or(Value::Null)}),
        )),
        "test.cancel" => Some(cmd(&format!("test:cancel:{id}"), json!(null))),
        "test.reject" => Some(cmd("test:nothing", json!(null))),
        "test.panic" => Some(cmd("test:panic", json!(null))),
        _ => None,
    }
}

/// The kit value the controller is started with. The test commands never render a prompt.
// P1-11 fills `Kit`; when it has fields, this becomes `Kit::load_embedded()`.
#[allow(clippy::default_constructed_unit_structs)]
pub fn kit() -> kordlet_kit::Kit {
    kordlet_kit::Kit
}

/// Starts a controller with the planted decider.
pub fn start(journal: Journal, clock: Arc<ManualClock>, cfg: Config, ext: Extensions) -> Handle {
    start_with_decider(journal, clock, cfg, ext, planted)
}

pub fn start_with_decider(
    journal: Journal,
    clock: Arc<ManualClock>,
    cfg: Config,
    ext: Extensions,
    decider: kordlet_controller::writer_loop::Decider,
) -> Handle {
    let opts = StartOptions {
        decider,
        ..test_options()
    };
    start_with_options(journal, clock, cfg, ext, opts)
}

/// The planted parts of the tests: the planted decider, the test timer route, seeded entropy, no kit.
pub fn test_options() -> StartOptions {
    StartOptions {
        decider: planted,
        timer_route: test_route,
        entropy: Box::new(Seeded(7)),
        prompts: Some(Arc::new(NoKit)),
        reactor: kordlet_domain::react,
    }
}

pub fn start_with_options(
    journal: Journal,
    clock: Arc<ManualClock>,
    cfg: Config,
    ext: Extensions,
    opts: StartOptions,
) -> Handle {
    try_start_with(
        cfg,
        journal,
        kit(),
        clock,
        kordlet_testkit::sut::test_grant(),
        ext,
        opts,
    )
    .expect("the controller starts")
}

/// A test command.
pub fn cmd(key: &str, data: Value) -> Submission {
    Submission::new(
        Command::System(SystemCmd::PollerSetting {
            key: key.to_string(),
            data,
        }),
        Actor::new("owner"),
    )
}

/// A test command with an idempotency key.
pub fn cmd_idem(key: &str, data: Value, idem: &str) -> Submission {
    let mut s = cmd(key, data);
    s.idem = Some(IdemKey {
        scope: "test".into(),
        key: idem.into(),
    });
    s
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

/// The planted decider (see the module documentation).
pub fn planted(ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
    match &sub.command {
        Command::System(SystemCmd::Started { .. }) | Command::System(SystemCmd::Tick) => Ok(Decision::empty()),
        Command::Operator(OperatorCmd::Control { body }) => {
            let Some(paused) = body.get("paused").and_then(Value::as_bool) else {
                return Err(Rejection::BadRequest("paused must be boolean".into()));
            };
            let mut d = Decision::events(vec![settings::put("paused", Value::Bool(paused))]);
            d.reply = Reply::V1(json!({"ok": true, "paused": paused}));
            Ok(d)
        }
        Command::System(SystemCmd::PollerSetting { key, data }) if key.starts_with("test:") => {
            test_command(ctx, key, data)
        }
        _ => kordlet_domain::decide(ctx, sub),
    }
}

fn test_command(ctx: &mut Ctx<'_>, key: &str, data: &Value) -> Result<Decision, Rejection> {
    let (op, arg) = key["test:".len()..]
        .split_once(':')
        .unwrap_or((&key["test:".len()..], ""));
    match op {
        "set" => Ok(Decision::events(vec![settings::put(arg, data.clone())])),
        "big" => Ok(Decision::events(vec![settings::put(
            arg,
            Value::String("x".repeat(4000)),
        )])),
        "step" => {
            let mut fields = obj(data.clone());
            fields.insert("id".into(), Value::String(arg.to_string()));
            Ok(Decision::events(vec![fields_set(step::KIND, arg, fields, vec![])]))
        }
        "worker" => Ok(Decision::events(vec![fields_set(
            worker::KIND,
            arg,
            obj(json!({"id": arg, "machine": "host-a"})),
            vec![],
        )])),
        "lease" => {
            let attempt = data.get("attempt").and_then(Value::as_i64).unwrap_or(1);
            let mut d = Decision::empty();
            d.leases.push(LeaseOp::Put(LeaseState {
                step: arg.to_string(),
                attempt,
                token_hash: vec![attempt as u8; 4],
                lease_until_us: (ctx.now.0 + 90_000_000) as u64,
                last_beat_us: ctx.now.0 as u64,
            }));
            d.leases.push(LeaseOp::Seen {
                worker: "worker-1".into(),
                at: ctx.now,
                telemetry: "{}".into(),
            });
            Ok(d)
        }
        "renew" => {
            let mut d = Decision::empty();
            d.leases.push(LeaseOp::Renew {
                step: arg.to_string(),
                attempt: data.get("attempt").and_then(Value::as_i64).unwrap_or(1),
                lease_until_us: data.get("until").and_then(Value::as_u64).unwrap_or(0),
                last_beat_us: ctx.now.0 as u64,
            });
            Ok(d)
        }
        "volatile" => {
            let mut d = Decision::empty();
            d.volatile.push(VolatileOp {
                kind: step::KIND,
                id: arg.to_string(),
                key: "polls".into(),
                value: Some(data.clone()),
            });
            Ok(d)
        }
        "timer" => {
            let mut d = Decision::empty();
            d.timers.push(TimerOp::Set {
                id: arg.to_string(),
                due: TsUs(data.get("due").and_then(Value::as_i64).unwrap_or(0)),
                stream: "system".into(),
                kind: data.get("kind").and_then(Value::as_str).unwrap_or("test.ping").into(),
                payload: data.get("payload").cloned().unwrap_or_else(|| json!({})),
            });
            Ok(d)
        }
        "rearm" => {
            let mut d = Decision::events(vec![settings::put("rearmed", json!(arg))]);
            d.timers.push(TimerOp::Set {
                id: arg.to_string(),
                due: TsUs(data.get("due").and_then(Value::as_i64).unwrap_or(0)),
                stream: "system".into(),
                kind: "test.ping".into(),
                payload: json!({}),
            });
            Ok(d)
        }
        "cancel" => {
            let mut d = Decision::events(vec![settings::put("cancelled", json!(arg))]);
            d.timers.push(TimerOp::Cancel { id: arg.to_string() });
            Ok(d)
        }
        "outbox" => {
            let mut d = Decision::empty();
            d.outbox.push(Outbound::Service {
                service: arg.to_string(),
                payload: data.clone(),
            });
            Ok(d)
        }
        "random" => {
            let mut buf = [0u8; 8];
            ctx.entropy.fill(&mut buf);
            let n = u64::from_le_bytes(buf) >> 12;
            let mut d = Decision::events(vec![settings::put("random", json!(n))]);
            d.reply = Reply::V1(json!({"n": n}));
            Ok(d)
        }
        "read" => {
            let queued: Vec<String> = ctx.view.queued_steps().iter().map(|s| s.id().to_string()).collect();
            let workers: Vec<String> = ctx.view.workers().iter().map(|w| w.id().to_string()).collect();
            Ok(Decision::reply(Reply::V1(
                json!({"queued": queued, "workers": workers}),
            )))
        }
        "panic" => panic!("a planted decider bug"),
        other => Err(Rejection::BadRequest(format!("unknown test command {other}"))),
    }
}

/// Submits and expects a reply.
pub async fn ok(h: &Handle, sub: Submission) -> Reply {
    match h.submit_detailed(sub).await {
        Ok(r) => r,
        Err(e) => panic!("the command failed: {e}"),
    }
}
