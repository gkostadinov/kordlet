//! Model calls on a worker's harness login (`kordlet_types::model_call`): the owner's caps, the queue, who may take
//! one, and the backoff after a usage limit.
//!
//! **Configuration.** `[policy.model_calls]` in the controller's configuration ([`Settings`]): the workers a model call
//! may run on (`workers`, an explicit allowlist), the harness (`codex`), optionally the controller's own machine as
//! workers name theirs (`controller_machine`), and the caps that keep the owner's shared subscription usable:
//! `max_per_hour` (20), `max_per_day` (100), `max_concurrent` (1), and the first backoff after a usage limit
//! (`backoff_s`, 1800, doubling per consecutive limit up to `backoff_max_s`, 6 h). Without the section no model call
//! is queued or offered.
//!
//! **Queue.** Only the eval role (`eval`) and the controller's own clients (`model_calls`) queue one
//! (`command::system::Cmd::QueueModelCall`, the actor checked by `crate::engine`, which also refuses the step field
//! [`kordlet_types::model_call::STEP_FIELD`] from every other decision). The payload lives in the controller's content
//! store; the step names its digest only. [`queue`] refuses while a backoff is in force, once [`MAX_QUEUED`] are
//! waiting, and once the hour's or the day's cap is reached (every queued call counts, whatever became of it; an
//! idempotent repeat does not). A call is one run of kind [`RUN_KIND`] with one step, one attempt, no project and no
//! checkout, in the background lane; it is never retried. A call still waiting at its `expires_at` (its session's
//! bound plus `queue_wait_s` after it was queued) is failed by the controller's tick ([`expire`]) and offered to no
//! worker; only unexpired calls count toward [`MAX_QUEUED`].
//!
//! **Who takes it** ([`gate`], [`worker_allows`]): nothing while a backoff is in force or `max_concurrent` calls run;
//! then only an online worker that is in `workers`, names [`kordlet_types::model_call::CAPABILITY`] in its
//! registration (the worker's own opt-in), offers the harness, is enabled, has a free slot, and attests in its link
//! beat (at most a minute old, [`ATTESTED`]) the OS user it runs as and its host's boot identity. Root never takes one,
//! and a worker on the controller's host (the same boot identity as the controller's own record, [`HOST_KIND`], or the
//! machine named `controller_machine`) takes one only as another user than the controller's. Without the controller's
//! record, or the worker's attestation, no worker takes one.
//!
//! **Backoff** ([`after_failure`]): a call that failed with the `quota` category (the harness reported a usage or
//! rate limit) starts or extends the backoff; a success ends the run of limits ([`after_success`]).
//!
//! **Candidate replays on the login.** A replay step with `replay_job.route = "codex-login"`
//! (`crate::command::system::queue_replay`) runs one harness session per replicate on such a worker instead of the
//! API loop on a custody-leased key. It shares the allowlist, the opt-in, the attestation, `max_concurrent` (calls
//! and replays running together) and the backoff (a usage limit a replay hit pauses calls too, and the other way
//! round) with the calls, but has caps of its own counted per replicate session ([`replay_admits`]:
//! `replay_max_per_hour`, 6, and `replay_max_per_day`, 40), so a gate run never starves the improver or the
//! consolidator of their calls. A queued one is failed unrun after `queue_wait_s` ([`expire`]). Such a replay is offered
//! only to a worker [`replay_worker`] admits that also passes every check a replay worker passes
//! (`crate::sched::eligible::replay_allows`).

use kordlet_types::model_call::{CAPABILITY, HARNESSES, Mode, STAGE, STEP_FIELD, login_replay};
use kordlet_types::{EntityKind, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection};
use crate::reply::Reply as AnyReply;
use crate::view::{View, v1_event};

/// The `[policy]` key of the configuration.
pub const CONFIG_KEY: &str = "model_calls";
/// The run kind of a model call; its one step has stage `model_call`.
pub const RUN_KIND: &str = "model_call";
/// The actor of the controller's own model-call clients (the memory consolidator).
pub const CONTROLLER_ACTOR: &str = "model_calls";
/// The actor of the eval role.
pub const EVAL_ACTOR: &str = crate::command::system::EVAL_ACTOR;
/// The setting that holds the caps' ledger and the backoff ([`State`]).
pub const STATE_SETTING: &str = "model_calls:state";
/// The idempotency scope of queued calls: `<requester>:<key>`, answered with the call's `{run_id, job_id}`.
pub const SUBMISSIONS: &str = "model_calls";
/// The most model calls waiting at once.
pub const MAX_QUEUED: usize = 8;
/// The longest idempotency key.
pub const IDEM_KEY_MAX: usize = 128;
/// Where the controller records its own OS user and host for [`worker_allows`]: a volatile value
/// (`model_call_host`/`controller`/`uid`), `{"uid": <n>, "boot": <the host's boot identity>}`.
pub const HOST_KIND: EntityKind = EntityKind::new("model_call_host");
/// See [`HOST_KIND`].
pub const HOST_ID: &str = "controller";
/// See [`HOST_KIND`].
pub const HOST_FACT: &str = "uid";
/// The volatile key (`link`/`<worker id>`) of what a worker's last link beat attests for model calls: `{"uid", "boot",
/// "at"}` (`crate::command::link`).
pub const ATTESTED: &str = "model_calls_attested";
/// How old that attestation may be.
pub const ATTESTATION_MAX_AGE_US: i64 = 60 * 1_000_000;
/// How far apart two boot times may be and still name one host's boot (as the worker's boot identity compares them).
pub const BOOT_SLACK_S: i64 = 120;

const HOUR_US: i64 = 3_600 * 1_000_000;
const DAY_US: i64 = 24 * HOUR_US;

/// The owner's model-call settings (`[policy.model_calls]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub workers: Vec<String>,
    pub harness: String,
    pub controller_machine: Option<String>,
    pub max_per_hour: u32,
    pub max_per_day: u32,
    pub max_concurrent: u32,
    pub backoff_s: u64,
    pub backoff_max_s: u64,
    /// How long a call may wait for a worker before the worker refuses it unrun.
    pub queue_wait_s: u64,
    /// Candidate replay sessions on a worker's login (`replay_job.route` `codex-login`) queued per rolling hour and
    /// day, counted per replicate (each is one harness session). Their own caps, apart from the calls'.
    pub replay_max_per_hour: u32,
    pub replay_max_per_day: u32,
}

impl Settings {
    /// The settings of a `model_calls` section: `None` without one; an error names the key that is wrong.
    pub fn from_section(section: Option<&Value>) -> Result<Option<Settings>, String> {
        let Some(section) = section.filter(|s| !s.is_null()) else {
            return Ok(None);
        };
        let obj = section.as_object().ok_or("model_calls must be a table")?;
        const KEYS: [&str; 11] = [
            "workers",
            "harness",
            "controller_machine",
            "max_per_hour",
            "max_per_day",
            "max_concurrent",
            "backoff_s",
            "backoff_max_s",
            "queue_wait_s",
            "replay_max_per_hour",
            "replay_max_per_day",
        ];
        if let Some(k) = obj.keys().find(|k| !KEYS.contains(&k.as_str())) {
            return Err(format!("model_calls.{k} is not a setting"));
        }
        let workers: Vec<String> = obj
            .get("workers")
            .and_then(Value::as_array)
            .and_then(|w| {
                w.iter()
                    .map(|x| {
                        x.as_str()
                            .filter(|s| crate::sched::eligible::is_identifier(s))
                            .map(str::to_string)
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .filter(|w| !w.is_empty() && w.len() <= 32)
            .ok_or("model_calls.workers must list the worker ids a model call may run on")?;
        let harness = match obj.get("harness") {
            None => "codex".to_string(),
            Some(Value::String(h)) if HARNESSES.contains(&h.as_str()) => h.clone(),
            Some(_) => return Err("model_calls.harness must be \"codex\"".into()),
        };
        let controller_machine = match obj.get("controller_machine") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .filter(|m| crate::sched::eligible::is_identifier(m))
                    .ok_or(
                        "model_calls.controller_machine must name the controller's host as workers name their machine",
                    )?
                    .to_string(),
            ),
        };
        let number = |key: &str, default: u64, range: std::ops::RangeInclusive<u64>| -> Result<u64, String> {
            match obj.get(key) {
                None => Ok(default),
                Some(v) => v
                    .as_u64()
                    .filter(|n| range.contains(n))
                    .ok_or_else(|| format!("model_calls.{key} must be from {} to {}", range.start(), range.end())),
            }
        };
        let max_per_hour = number("max_per_hour", 20, 1..=1_000)?;
        let max_per_day = number("max_per_day", 100, 1..=10_000)?;
        let max_concurrent = number("max_concurrent", 1, 1..=8)?;
        let backoff_s = number("backoff_s", 1_800, 60..=86_400)?;
        let backoff_max_s = number("backoff_max_s", 6 * 3_600, 60..=7 * 86_400)?;
        if backoff_max_s < backoff_s {
            return Err("model_calls.backoff_max_s must not be below backoff_s".into());
        }
        let queue_wait_s = number("queue_wait_s", 1_800, 60..=86_400)?;
        let replay_max_per_hour = number("replay_max_per_hour", 6, 1..=200)?;
        let replay_max_per_day = number("replay_max_per_day", 40, 1..=2_000)?;
        Ok(Some(Settings {
            workers,
            harness,
            controller_machine,
            max_per_hour: max_per_hour as u32,
            max_per_day: max_per_day as u32,
            max_concurrent: max_concurrent as u32,
            backoff_s,
            backoff_max_s,
            queue_wait_s,
            replay_max_per_hour: replay_max_per_hour as u32,
            replay_max_per_day: replay_max_per_day as u32,
        }))
    }

    /// The settings the deciders read; a section that does not parse counts as none (the configuration loader
    /// refuses it at start).
    pub fn of(config: &Config) -> Option<Settings> {
        Settings::from_section(config.get(CONFIG_KEY)).ok().flatten()
    }
}

/// The caps' ledger and the backoff ([`STATE_SETTING`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct State {
    /// When each call of the last day was queued, oldest first.
    pub recent: Vec<i64>,
    pub backoff_until_us: Option<i64>,
    pub backoff_reason: Option<String>,
    /// Usage-limit failures in a row.
    pub limits_in_a_row: u32,
    /// When each replay session on a worker's login of the last day was queued (one entry per replicate), oldest
    /// first.
    pub replays: Vec<i64>,
    /// When a session on the login last ended (a call or a replay on the login finished): a waiting call or replay
    /// is given its whole wait again from then ([`expired`]), so time spent behind a busy slot never expires it.
    pub slot_freed_us: Option<i64>,
}

impl State {
    pub fn of(view: &dyn View) -> State {
        let Some(v) = view.setting(STATE_SETTING) else {
            return State::default();
        };
        State {
            recent: v
                .get("recent")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default(),
            backoff_until_us: v.get("backoff_until_us").and_then(Value::as_i64),
            backoff_reason: v.get("backoff_reason").and_then(Value::as_str).map(str::to_string),
            limits_in_a_row: v
                .get("limits_in_a_row")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0),
            replays: v
                .get("replays")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default(),
            slot_freed_us: v.get("slot_freed_us").and_then(Value::as_i64),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"recent": self.recent, "backoff_until_us": self.backoff_until_us,
            "backoff_reason": self.backoff_reason, "limits_in_a_row": self.limits_in_a_row,
            "replays": self.replays, "slot_freed_us": self.slot_freed_us})
    }

    /// Replay sessions on a worker's login queued in the hour and the day before `now`.
    pub fn replays_used(&self, now: TsUs) -> (usize, usize) {
        let hour = self.replays.iter().filter(|t| now.0 - **t < HOUR_US).count();
        let day = self.replays.iter().filter(|t| now.0 - **t < DAY_US).count();
        (hour, day)
    }

    /// Calls queued in the hour and the day before `now`.
    pub fn used(&self, now: TsUs) -> (usize, usize) {
        let hour = self.recent.iter().filter(|t| now.0 - **t < HOUR_US).count();
        let day = self.recent.iter().filter(|t| now.0 - **t < DAY_US).count();
        (hour, day)
    }

    /// The backoff in force at `now`, if any.
    pub fn backing_off(&self, now: TsUs) -> Option<i64> {
        self.backoff_until_us.filter(|u| *u > now.0)
    }
}

/// What the owner can read about model calls: the caps, what was used, the backoff.
pub fn status(view: &dyn View, config: &Config, now: TsUs) -> Value {
    let Some(settings) = Settings::of(config) else {
        return json!({"configured": false});
    };
    let state = State::of(view);
    let (hour, day) = state.used(now);
    let running = view.running_steps().iter().filter(|s| s.stage() == STAGE).count();
    let queued = view.queued_steps().iter().filter(|s| s.stage() == STAGE).count();
    let login = |steps: Vec<crate::entities::step::Step>| {
        steps
            .iter()
            .filter(|s| s.stage() == crate::entities::step::REPLAY_STAGE && login_replay(&s.to_v1()))
            .count()
    };
    let (replay_hour, replay_day) = state.replays_used(now);
    json!({"configured": true, "workers": settings.workers, "harness": settings.harness,
        "cost_basis": "subscription",
        "caps": {"max_per_hour": settings.max_per_hour, "max_per_day": settings.max_per_day,
            "max_concurrent": settings.max_concurrent},
        "replays": {"caps": {"max_per_hour": settings.replay_max_per_hour,
                "max_per_day": settings.replay_max_per_day},
            "used": {"hour": replay_hour, "day": replay_day},
            "running": login(view.running_steps()), "queued": login(view.queued_steps())},
        "used": {"hour": hour, "day": day}, "running": running, "queued": queued,
        "backoff_until_us": state.backing_off(now), "backoff_reason": state.backoff_reason,
        "limits_in_a_row": state.limits_in_a_row})
}

fn bad(text: &str) -> Rejection {
    Rejection::BadRequest(text.to_string())
}

/// A call's idempotency key: 1 to [`IDEM_KEY_MAX`] ASCII letters, digits, `:`, `_`, `.` or `-`.
pub fn idem_key(key: &Value) -> Result<String, Rejection> {
    key.as_str()
        .filter(|k| {
            (1..=IDEM_KEY_MAX).contains(&k.len())
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b":_.-".contains(&b))
        })
        .map(str::to_string)
        .ok_or_else(|| bad("A model call's idempotency_key is 1 to 128 letters, digits, ':', '_', '.' or '-'"))
}

/// The answer to a call `requester` queued under `key` before (`{"ok": true, "run_id", "job_id", "new": false}`).
pub fn queued_call(view: &dyn View, requester: &str, key: &str) -> Option<Value> {
    let receipt = view.idem(SUBMISSIONS, &format!("{requester}:{key}"))?;
    let ids: Value = serde_json::from_str(&receipt.response).ok()?;
    Some(json!({"ok": true, "run_id": ids.get("run_id")?, "job_id": ids.get("job_id")?, "new": false}))
}

/// Whether a new call may be queued now: configured, no backoff, room in the queue and in both caps.
pub fn admits(view: &dyn View, config: &Config, now: TsUs) -> Result<Settings, Rejection> {
    let settings = Settings::of(config).ok_or_else(|| Rejection::Forbidden("Model calls are not configured".into()))?;
    let state = State::of(view);
    if let Some(until) = state.backing_off(now) {
        return Err(Rejection::Conflict(format!(
            "Model calls back off until {} after a usage limit: {}",
            kordlet_types::rfc3339(TsUs(until)),
            state
                .backoff_reason
                .as_deref()
                .unwrap_or("the harness reported a limit")
        )));
    }
    let queued = view
        .queued_steps()
        .iter()
        .filter(|s| s.stage() == STAGE && !expired(view, config, &s.to_v1(), now))
        .count();
    if queued >= MAX_QUEUED {
        return Err(Rejection::Conflict(
            "As many model calls are waiting as may be; wait for some to finish".into(),
        ));
    }
    let (hour, day) = state.used(now);
    if hour >= settings.max_per_hour as usize {
        return Err(Rejection::Conflict(format!(
            "The hour's model-call cap ({}) is reached",
            settings.max_per_hour
        )));
    }
    if day >= settings.max_per_day as usize {
        return Err(Rejection::Conflict(format!(
            "The day's model-call cap ({}) is reached",
            settings.max_per_day
        )));
    }
    Ok(settings)
}

/// Whether a candidate replay of `replicates` sessions may be queued on a worker's login now
/// (`crate::command::system::queue_replay` with route `codex-login`): model calls are configured, no backoff
/// is in force (a usage limit any call or replay hit pauses them all: they share one subscription), and the
/// replays' own caps ([`Settings::replay_max_per_hour`], [`Settings::replay_max_per_day`], counted per replicate)
/// leave room for all of them.
pub fn replay_admits(view: &dyn View, config: &Config, now: TsUs, replicates: u32) -> Result<Settings, Rejection> {
    let settings = Settings::of(config).ok_or_else(|| {
        Rejection::Forbidden("Replays on a worker's login need model calls configured ([policy.model_calls])".into())
    })?;
    let state = State::of(view);
    if let Some(until) = state.backing_off(now) {
        return Err(Rejection::Conflict(format!(
            "Model calls and replays on a worker's login back off until {} after a usage limit",
            kordlet_types::rfc3339(TsUs(until))
        )));
    }
    let (hour, day) = state.replays_used(now);
    let n = replicates as usize;
    if hour + n > settings.replay_max_per_hour as usize {
        return Err(Rejection::Conflict(format!(
            "The hour's cap of replay sessions on a worker's login ({}) is reached",
            settings.replay_max_per_hour
        )));
    }
    if day + n > settings.replay_max_per_day as usize {
        return Err(Rejection::Conflict(format!(
            "The day's cap of replay sessions on a worker's login ({}) is reached",
            settings.replay_max_per_day
        )));
    }
    Ok(settings)
}

/// The caps' ledger with `replicates` replay sessions queued at `now` ([`replay_admits`] passed): the event that
/// records them.
pub fn count_replay(view: &dyn View, now: TsUs, replicates: u32) -> NewEvent {
    let mut state = State::of(view);
    state.replays.retain(|t| now.0 - *t < DAY_US);
    state.replays.extend(std::iter::repeat_n(now.0, replicates as usize));
    crate::entities::settings::put(STATE_SETTING, state.to_json())
}

/// When a queued replay on a worker's login stops waiting for a worker (`replay_job.expires_at`, v1 seconds): it is
/// queued for at most `queue_wait_s`.
pub fn replay_expires_at(settings: &Settings, now: TsUs) -> f64 {
    crate::lease::v1_time(now) + settings.queue_wait_s as f64
}

/// Whether the replay on a worker's login `job` (its step document) waited past its deadline: its
/// `replay_job.expires_at`, or `queue_wait_s` after the login's slot last freed when that is later ([`deadline`]).
pub fn replay_expired(view: &dyn View, config: &Config, job: &Value, now: TsUs) -> bool {
    let own = job.pointer("/replay_job/expires_at").and_then(Value::as_f64);
    deadline(view, config, own, 0).is_none_or(|t| t <= crate::lease::v1_time(now))
}

/// A waiting call's or login replay's deadline (v1 seconds): its own `expires_at`, or, when later, its wait
/// (`queue_wait_s` and `extra_s`, a call's session bound) counted again from when the login's slot last freed
/// ([`State::slot_freed_us`]). A wait behind a session that held the slot therefore never expires it; only a wait
/// while the slot was free does. `None` when it names no deadline.
fn deadline(view: &dyn View, config: &Config, own: Option<f64>, extra_s: u64) -> Option<f64> {
    let own = own?;
    let freed = State::of(view).slot_freed_us;
    Some(match (freed, Settings::of(config)) {
        (Some(f), Some(s)) => own.max(crate::lease::v1_time(TsUs(f)) + (s.queue_wait_s + extra_s) as f64),
        _ => own,
    })
}

/// The running sessions on a worker's login among `running` (the running steps' documents): model calls and replays
/// on the login, which share `max_concurrent`.
fn login_busy(running: &[Value]) -> usize {
    running
        .iter()
        .filter(|j| {
            let stage = j.get("stage").and_then(Value::as_str);
            stage == Some(STAGE) || (stage == Some(crate::entities::step::REPLAY_STAGE) && login_replay(j))
        })
        .count()
}

/// Why no worker may take the replay on a worker's login `job` now, if none may: not configured, past its
/// `expires_at`, a backoff in force, or `max_concurrent` sessions on the login (calls and replays together) running.
pub fn replay_gate(view: &dyn View, config: &Config, job: &Value, running: &[Value], now: TsUs) -> Option<String> {
    let Some(settings) = Settings::of(config) else {
        return Some("model calls are not configured".into());
    };
    if replay_expired(view, config, job, now) {
        return Some("the replay waited past its deadline".into());
    }
    if let Some(until) = State::of(view).backing_off(now) {
        return Some(format!(
            "model calls back off until {}",
            kordlet_types::rfc3339(TsUs(until))
        ));
    }
    let busy = login_busy(running);
    if busy >= settings.max_concurrent as usize {
        return Some(format!(
            "{busy} of {} sessions on a worker's login are running",
            settings.max_concurrent
        ));
    }
    // Model calls go first: a replay holds the login far longer than a call, so a call waiting for the slot takes it
    // before any replay does (calls are capped per hour, so replays are not starved in turn).
    if view
        .queued_steps()
        .iter()
        .any(|s| s.stage() == STAGE && !expired(view, config, &s.to_v1(), now))
    {
        return Some("a model call waits for the login first".into());
    }
    None
}

/// [`command::system::Cmd::QueueModelCall`](crate::command::system::Cmd::QueueModelCall): one model call as a run
/// of kind [`RUN_KIND`] with one queued step of stage `model_call`. `body` is:
///
/// - `requester`: `eval` or `model_calls`, the submitting actor (`crate::engine` checks they are the same);
/// - `mode`: `answer` or `workspace`;
/// - `payload_sha256`, `payload_bytes`: the content-store blob of the payload and its size; the step names only that;
/// - `purpose`: what the call is for (`consolidate`, `improve`, ...), a short code-like word;
/// - `timeout_s`: optional, the session's bound ([`Mode::timeout_s`]);
/// - `idempotency_key`: optional; a call queued under the requester's key answers that call again (`new` false)
///   before anything else is checked, and is not counted again.
///
/// Answers `{"ok": true, "run_id", "job_id", "new": true, "used": {hour, day}}`.
pub fn queue(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    const KEYS: [&str; 7] = [
        "requester",
        "mode",
        "payload_sha256",
        "payload_bytes",
        "purpose",
        "timeout_s",
        "idempotency_key",
    ];
    if body.keys().any(|k| !KEYS.contains(&k.as_str())) {
        return Err(bad(
            "A model call takes requester, mode, payload_sha256, payload_bytes, purpose, timeout_s and idempotency_key only",
        ));
    }
    let requester = body
        .get("requester")
        .and_then(Value::as_str)
        .filter(|r| [EVAL_ACTOR, CONTROLLER_ACTOR].contains(r))
        .ok_or_else(|| bad("A model call names its requester"))?
        .to_string();
    let idem = match body.get("idempotency_key") {
        None | Some(Value::Null) => None,
        Some(key) => Some(idem_key(key)?),
    };
    if let Some(prior) = idem.as_deref().and_then(|k| queued_call(ctx.view, &requester, k)) {
        return Ok(Decision::reply(AnyReply::V1(prior)));
    }
    let settings = admits(ctx.view, ctx.config, ctx.now)?;
    let mode = body
        .get("mode")
        .and_then(Value::as_str)
        .and_then(Mode::parse)
        .ok_or_else(|| bad("A model call's mode is answer or workspace"))?;
    let digest = body
        .get("payload_sha256")
        .and_then(Value::as_str)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .ok_or_else(|| bad("A model call names its payload's blob"))?
        .to_string();
    let bytes = body
        .get("payload_bytes")
        .and_then(Value::as_u64)
        .filter(|b| (1..=16 * 1024 * 1024).contains(b))
        .ok_or_else(|| bad("A model call states its payload's size"))?;
    let purpose = body
        .get("purpose")
        .and_then(Value::as_str)
        .filter(|p| (1..=64).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
        .ok_or_else(|| bad("A model call's purpose is a short word"))?
        .to_string();
    let requested = match body.get("timeout_s") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| bad("timeout_s is a number of seconds"))?),
    };
    let timeout_s = mode.timeout_s(requested);
    let now = crate::lease::v1_now(ctx.now);
    let now_s = crate::lease::v1_time(ctx.now);
    let expires_at = now_s + (timeout_s + settings.queue_wait_s) as f64;
    let run_id = crate::pipeline::uid(ctx, "run");
    let job_id = crate::pipeline::uid(ctx, "job");
    // The title names the call, never what it asks: the payload stays in the content store.
    let title = format!("Model call {job_id}");
    let run = json!({"id": run_id, "project": "", "kind": RUN_KIND, "execution_mode": RUN_KIND,
        "status": "running", "idea": title, "cycle": 0, "base_commit": null,
        "terminal_permissions": {"merge": false, "deploy": false}, "completion_action": "verify",
        "summary": "Model call queued", "created_at": now, "updated_at": now});
    let step = json!({"id": job_id, "run_id": run_id, "project": "", "stage": STAGE, "title": title,
        "prompt": title, "harness": null, "requested_harness": null, "status": "queued", "depends_on": [],
        "result": {}, "attempt": 0, "max_attempts": 1, "worker_id": null, "lease_token": null, "lease_until": null,
        "created_at": now, "cycle": 0, "limits": {"timeout_s": timeout_s},
        "requirements": {"lane": "background"},
        STEP_FIELD: {"mode": mode.as_str(), "harness": settings.harness, "requester": requester,
            "purpose": purpose, "payload_sha256": digest, "payload_bytes": bytes, "timeout_s": timeout_s,
            "expires_at": expires_at}});
    let mut state = State::of(ctx.view);
    state.recent.retain(|t| ctx.now.0 - *t < DAY_US);
    state.recent.push(ctx.now.0);
    let (hour, day) = state.used(ctx.now);
    let mut events = vec![
        crate::view::fields_set(
            crate::entities::run::KIND,
            &run_id,
            run.as_object().cloned().unwrap_or_default(),
            vec![],
        ),
        crate::view::fields_set(
            crate::entities::step::KIND,
            &job_id,
            step.as_object().cloned().unwrap_or_default(),
            vec![],
        ),
        crate::entities::settings::put(STATE_SETTING, state.to_json()),
    ];
    let mut data = Map::new();
    data.insert("job_id".into(), Value::String(job_id.clone()));
    data.insert("stage".into(), Value::from(STAGE));
    data.insert("title".into(), Value::from(title));
    events.extend(v1_event("job.queued", data, Some(&run_id)));
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(json!({"ok": true, "run_id": run_id, "job_id": job_id, "new": true,
        "used": {"hour": hour, "day": day}}));
    if let Some(key) = idem {
        let canonical = Value::Object(body.clone()).to_string();
        decision.idem = Some(crate::engine::IdemRecord {
            scope: SUBMISSIONS.to_string(),
            key: format!("{requester}:{key}"),
            receipt: kordlet_types::IdemReceipt {
                digest: kordlet_types::hash::sha256_hex(canonical.as_bytes()).into_bytes(),
                response: json!({"run_id": run_id, "job_id": job_id}).to_string(),
                expires: None,
            },
        });
    }
    Ok(decision)
}

/// Whether the model call `job` (its step document) waited past its deadline: its `expires_at`, or its session's
/// bound and `queue_wait_s` after the login's slot last freed when that is later ([`deadline`]).
pub fn expired(view: &dyn View, config: &Config, job: &Value, now: TsUs) -> bool {
    let call = job.get(STEP_FIELD);
    let own = call.and_then(|c| c.get("expires_at")).and_then(Value::as_f64);
    let bound = call
        .and_then(|c| c.get("timeout_s"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    deadline(view, config, own, bound).is_none_or(|t| t <= crate::lease::v1_time(now))
}

/// Fails every queued model call that waited past its `expires_at`, and finishes its run: the controller's tick
/// (`command::system::Cmd::Tick`), so a call whose worker went away never fills the queue or runs late.
pub fn expire(ctx: &mut Ctx<'_>) -> Vec<NewEvent> {
    let mut out = Vec::new();
    // Nothing waiting for the login expires while its sessions are all busy: the wait counts only once the slot frees
    // ([`expired`]).
    if let Some(settings) = Settings::of(ctx.config) {
        let running: Vec<Value> = ctx.view.running_steps().iter().map(|s| s.to_v1()).collect();
        if login_busy(&running) >= settings.max_concurrent as usize {
            return out;
        }
    }
    let due: Vec<_> = ctx
        .view
        .queued_steps()
        .into_iter()
        .filter(|s| {
            let doc = s.to_v1();
            (s.stage() == STAGE && expired(ctx.view, ctx.config, &doc, ctx.now))
                || (s.stage() == crate::entities::step::REPLAY_STAGE
                    && login_replay(&doc)
                    && replay_expired(ctx.view, ctx.config, &doc, ctx.now))
        })
        .collect();
    for step in due {
        let Some(run) = ctx.view.run(step.run_id()) else {
            continue;
        };
        let stage = step.stage().to_string();
        let summary = if stage == STAGE {
            "The model call waited past its deadline for a worker; it was not run."
        } else {
            "The replay waited past its deadline for a worker on its login; it was not run."
        };
        let mut set = Map::new();
        set.insert("status".into(), Value::from("failed"));
        set.insert(
            "result".into(),
            json!({"ok": false, "summary": summary, "error": if stage == STAGE { "model_call_expired" } else { "replay_expired" },
                "data": {"failure": {"category": "runtime", "message": summary}}}),
        );
        set.insert("finished_at".into(), Value::from(crate::lease::v1_now(ctx.now)));
        let mut events = vec![crate::view::fields_set(
            crate::entities::step::KIND,
            step.id(),
            set,
            vec![],
        )];
        let mut data = Map::new();
        data.insert("job_id".into(), Value::from(step.id()));
        data.insert("stage".into(), Value::from(stage.as_str()));
        data.insert("summary".into(), Value::from(summary));
        events.extend(v1_event("job.failed", data, Some(run.id())));
        let all: Vec<NewEvent> = out.iter().chain(events.iter()).cloned().collect();
        let finished = crate::engine::on_top(ctx, &all, |c| {
            crate::pipeline::finish_run(c, &run, crate::entities::run::RunStatus::Failed, summary, None)
        });
        out.extend(events);
        out.extend(finished);
    }
    out
}

/// Why no worker may take the model call `job` now, if none may: not configured, past its `expires_at`, a backoff
/// in force, or `max_concurrent` calls running (`running` holds the running steps' documents).
pub fn gate(view: &dyn View, config: &Config, job: &Value, running: &[Value], now: TsUs) -> Option<String> {
    let Some(settings) = Settings::of(config) else {
        return Some("model calls are not configured".into());
    };
    if expired(view, config, job, now) {
        return Some("the model call waited past its deadline".into());
    }
    if let Some(until) = State::of(view).backing_off(now) {
        return Some(format!(
            "model calls back off until {}",
            kordlet_types::rfc3339(TsUs(until))
        ));
    }
    // Calls and replays on the login share it: both count toward `max_concurrent`.
    let busy = login_busy(running);
    if busy >= settings.max_concurrent as usize {
        return Some(format!("{busy} of {} model calls are running", settings.max_concurrent));
    }
    None
}

fn strings(v: Option<&Value>) -> Vec<&str> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Whether the worker `w` (its registration document) may take the model call `job`: allowlisted, opted in locally,
/// offering the call's harness, enabled, online, with a free slot, and not the controller's own OS user on the
/// controller's host. `running` holds the running steps' documents.
pub fn worker_allows(
    view: &dyn View,
    config: &Config,
    job: &Value,
    w: &Value,
    running: &[Value],
    now: TsUs,
) -> Result<(), String> {
    let harness = job
        .get(STEP_FIELD)
        .and_then(|m| m.get("harness"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    login_worker(view, config, harness, w, now)?;
    let id = w.get("id").and_then(Value::as_str).unwrap_or_default();
    match crate::sched::eligible::last_seen(view, w) {
        Some(seen) if now.0 as f64 / 1e6 - seen <= config.fresh_seconds as f64 => {}
        _ => return Err("the worker is offline".into()),
    }
    let capacity = w.get("capacity").and_then(Value::as_f64).unwrap_or(0.0);
    let interactive_lane = w.get("interactive_lane").is_some_and(crate::entities::run::truthy);
    let busy = running
        .iter()
        .filter(|j| j.get("worker_id").and_then(Value::as_str) == Some(id))
        .filter(|j| !interactive_lane || !crate::sched::eligible::interactive_job(j))
        .count() as f64;
    if busy >= capacity {
        return Err("the worker is at capacity".into());
    }
    Ok(())
}

/// Whether the worker `w` (its registration document) may run sessions on its `harness` login for Kordlet:
/// allowlisted, opted in locally, offering `harness` (the configured one), its node enabled, and not root or the
/// controller's own OS user on the controller's host, as its fresh link beat attests. Neither whether it is online nor
/// its capacity: [`worker_allows`] and the scheduler check those.
pub fn login_worker(view: &dyn View, config: &Config, harness: &str, w: &Value, now: TsUs) -> Result<(), String> {
    let settings = Settings::of(config).ok_or("model calls are not configured")?;
    let id = w.get("id").and_then(Value::as_str).unwrap_or_default();
    if !settings.workers.iter().any(|x| x == id) {
        return Err("the worker is not one model calls may run on".into());
    }
    if !strings(w.get("capabilities")).contains(&CAPABILITY) {
        return Err("the worker has not opted in to model calls".into());
    }
    if harness != settings.harness || !strings(w.get("harnesses")).contains(&harness) {
        return Err(format!("the worker does not offer {harness}"));
    }
    if let Some(node) = view.node(id).map(|n| n.to_v1())
        && (node.get("revoked").is_some_and(crate::entities::run::truthy)
            || node.get("enabled") == Some(&Value::Bool(false)))
    {
        return Err("the worker's node is disabled".into());
    }
    let machine = w.get("machine").and_then(Value::as_str).unwrap_or_default();
    let named = machine.is_empty()
        || settings
            .controller_machine
            .as_deref()
            .is_some_and(|m| machine.eq_ignore_ascii_case(m));
    not_the_controllers_user(view, id, named, now)
}

/// Whether the worker `worker_id` may run the replay on its login `job` (its step document): [`login_worker`] for the
/// replay's harness. The scheduler asks it besides `crate::sched::eligible::replay_allows` (a replay worker's own
/// attestation: dedicated user, egress, canary), and every attempt route asks it again.
pub fn replay_worker(view: &dyn View, config: &Config, job: &Value, worker_id: &str, now: TsUs) -> Result<(), String> {
    let harness = job
        .pointer("/replay_job/model/harness")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let w = view
        .worker(worker_id)
        .map(|w| w.to_v1())
        .ok_or("the worker is not registered")?;
    login_worker(view, config, harness, &w, now)
}

/// Whether two boot identities name one host's boot: the same kernel boot id, or two boot times (`up:<secs>`) within
/// [`BOOT_SLACK_S`]. An empty or unreadable one matches anything (fails closed: treated as the controller's host).
pub fn same_boot(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    match (a.strip_prefix("up:"), b.strip_prefix("up:")) {
        (Some(x), Some(y)) => match (x.parse::<i64>(), y.parse::<i64>()) {
            (Ok(x), Ok(y)) => x.abs_diff(y) <= BOOT_SLACK_S as u64,
            _ => true,
        },
        _ => a == b,
    }
}

/// Every model-call worker attests, in a link beat at most [`ATTESTATION_MAX_AGE_US`] old, the uid it runs as and its
/// host's boot identity. Root never takes a call; a worker on the controller's host (the same boot identity as the
/// controller's own record, or `named` so) takes one only as another user than the controller's. Without the
/// controller's record or the worker's attestation, it takes none.
fn not_the_controllers_user(view: &dyn View, worker_id: &str, named: bool, now: TsUs) -> Result<(), String> {
    let host = view
        .volatile(HOST_KIND, HOST_ID, HOST_FACT)
        .ok_or("the controller has not recorded its own user and host")?;
    let controller_uid = host
        .get("uid")
        .and_then(Value::as_u64)
        .ok_or("the controller has not recorded its own user")?;
    let controller_boot = host.get("boot").and_then(Value::as_str).unwrap_or_default();
    let attested = view
        .volatile(crate::command::link::LINK, worker_id, ATTESTED)
        .filter(|a| {
            a.get("at")
                .and_then(Value::as_i64)
                .is_some_and(|at| now.0.saturating_sub(at) <= ATTESTATION_MAX_AGE_US)
        })
        .ok_or("the worker attests no OS user and host of its own (it needs link v2)")?;
    let uid = attested
        .get("uid")
        .and_then(Value::as_u64)
        .ok_or("the worker attests no OS user")?;
    if uid == 0 {
        return Err("the worker runs as root".into());
    }
    let boot = attested.get("boot").and_then(Value::as_str).unwrap_or_default();
    if (named || same_boot(controller_boot, boot)) && uid == controller_uid {
        return Err("the worker runs as the controller's own user on the controller's host".into());
    }
    Ok(())
}

/// The failure category of a finished step's result.
fn category(step: &Value) -> &str {
    step.pointer("/result/data/failure/category")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// What a failed model call changes besides its run: a usage-limit failure (category `quota`) starts the backoff,
/// `backoff_s` doubled for each limit in a row before it, at most `backoff_max_s`.
pub fn after_failure(ctx: &Ctx<'_>, step: &Value) -> Vec<NewEvent> {
    let mut state = State::of(ctx.view);
    // The login's slot is free again: whatever waits for it gets its whole wait from now.
    state.slot_freed_us = Some(ctx.now.0);
    let Some(settings) = Settings::of(ctx.config).filter(|_| category(step) == "quota") else {
        return vec![crate::entities::settings::put(STATE_SETTING, state.to_json())];
    };
    let doubling = state.limits_in_a_row.min(16);
    let delay_s = settings
        .backoff_s
        .saturating_mul(1u64 << doubling)
        .min(settings.backoff_max_s);
    state.limits_in_a_row = state.limits_in_a_row.saturating_add(1);
    let until = ctx.now.0.saturating_add((delay_s as i64).saturating_mul(1_000_000));
    state.backoff_until_us = Some(state.backoff_until_us.unwrap_or(0).max(until));
    let message: String = step
        .pointer("/result/data/failure/message")
        .and_then(Value::as_str)
        .unwrap_or("the harness reported a usage or rate limit")
        .chars()
        .take(200)
        .collect();
    state.backoff_reason = Some(message);
    vec![crate::entities::settings::put(STATE_SETTING, state.to_json())]
}

/// What a successful model call changes besides its run: the run of usage limits is over.
pub fn after_success(ctx: &Ctx<'_>) -> Vec<NewEvent> {
    let mut state = State::of(ctx.view);
    state.limits_in_a_row = 0;
    // The login's slot is free again: whatever waits for it gets its whole wait from now.
    state.slot_freed_us = Some(ctx.now.0);
    vec![crate::entities::settings::put(STATE_SETTING, state.to_json())]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::system::Cmd;
    use crate::engine::{Actor, Command, Submission, decide};
    use crate::entities::worker::Worker;
    use crate::lease::testing::{World, body};

    const DIGEST: &str = "ab";

    /// The controller's own record: uid 990 on the host booted as `boot-ctl`.
    fn configured(w: &mut World, extra: Value) {
        let mut section = json!({"workers": ["worker-1"], "controller_machine": "ctl-host"});
        for (k, v) in extra.as_object().cloned().unwrap_or_default() {
            section[k] = v;
        }
        w.config.v1.insert(CONFIG_KEY.into(), section);
        w.view.volatile.insert(
            (HOST_KIND.as_str().into(), HOST_ID.into(), HOST_FACT.into()),
            json!({"uid": 990, "boot": "boot-ctl"}),
        );
    }

    /// What `worker`'s link beat attests now: its uid and its host's boot.
    fn attest(w: &mut World, worker: &str, uid: u64, boot: &str) {
        w.view.volatile.insert(
            ("link".into(), worker.into(), ATTESTED.into()),
            json!({"uid": uid, "boot": boot, "at": w.now.0}),
        );
    }

    /// worker-1 is online and attests afresh, as uid 1001 on another host.
    fn fresh(w: &mut World) {
        w.view.seen.insert("worker-1".into(), w.now);
        attest(w, "worker-1", 1001, "boot-b");
    }

    fn call(requester: &str) -> Value {
        json!({"requester": requester, "mode": "answer", "payload_sha256": DIGEST.repeat(32),
            "payload_bytes": 100, "purpose": "consolidate"})
    }

    fn submit(w: &mut World, actor: &str, b: Value) -> Result<Decision, Rejection> {
        decide(
            &mut w.ctx(),
            Submission::new(
                Command::System(Cmd::QueueModelCall { body: body(b) }),
                Actor::new(actor),
            ),
        )
    }

    fn queued(w: &mut World, actor: &str, b: Value) -> (String, String) {
        let d = submit(w, actor, b).unwrap();
        w.commit(&d);
        // The writer keeps the receipt with the decision.
        if let Some(idem) = &d.idem {
            w.view
                .idem
                .insert((idem.scope.clone(), idem.key.clone()), idem.receipt.clone());
        }
        let AnyReply::V1(reply) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        (
            reply["job_id"].as_str().unwrap().to_string(),
            reply["run_id"].as_str().unwrap().to_string(),
        )
    }

    /// A worker that opted in and offers codex, online, attesting uid 1001 on a host of its own.
    fn opted_in(w: &mut World, id: &str, machine: &str) {
        let doc = json!({"id": id, "machine": machine, "harnesses": ["codex"], "projects": [], "capacity": 1,
            "capabilities": [CAPABILITY], "registered_at": "2023-11-14T22:00:00+00:00"});
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.view.seen.insert(id.to_string(), w.now);
        attest(w, id, 1001, &format!("boot-{id}"));
    }

    fn claim(w: &mut World, worker: &str) -> Option<Value> {
        let d = crate::claim::claim(&mut w.ctx(), worker, false, None).unwrap();
        w.commit(&d);
        match d.reply {
            AnyReply::Claim { job } => job,
            other => panic!("{other:?}"),
        }
    }

    fn finish(w: &mut World, worker: &str, job: &Value, result: Value) {
        let d = crate::complete::complete(
            &mut w.ctx(),
            worker,
            &body(json!({"job_id": job["id"], "lease_token": job["lease_token"], "result": result})),
        )
        .unwrap();
        w.commit(&d);
    }

    // The settings are read strictly: an allowlist is required, the controller's machine is optional, the caps
    // default to 20 an hour, 100 a day and 1 at a time.
    #[test]
    fn the_settings_need_an_allowlist_and_default_conservatively() {
        assert_eq!(Settings::from_section(None), Ok(None));
        let s = Settings::from_section(Some(&json!({"workers": ["w1"]})))
            .unwrap()
            .unwrap();
        assert_eq!(
            (s.max_per_hour, s.max_per_day, s.max_concurrent, s.harness.as_str()),
            (20, 100, 1, "codex")
        );
        assert_eq!(s.controller_machine, None);
        for bad in [
            json!({"controller_machine": "ctl"}),
            json!({"workers": [], "controller_machine": "ctl"}),
            json!({"workers": ["w1"], "controller_machine": "not a name"}),
            json!({"workers": ["w1"], "controller_machine": "ctl", "harness": "omp"}),
            json!({"workers": ["w1"], "controller_machine": "ctl", "max_concurrent": 0}),
            json!({"workers": ["w1"], "controller_machine": "ctl", "backoff_s": 600, "backoff_max_s": 60}),
            json!({"workers": ["w1"], "controller_machine": "ctl", "typo": 1}),
        ] {
            assert!(Settings::from_section(Some(&bad)).is_err(), "{bad}");
        }
    }

    // Only the eval role and the controller's own clients queue a call, each under its own name; nothing is queued
    // without the section; the step names the payload's digest only; a repeat under the same key answers the same
    // call and is not counted again.
    #[test]
    fn only_eval_and_the_controller_queue_a_call_once_per_key_and_the_step_names_only_the_digest() {
        let mut w = World::new();
        assert!(matches!(
            submit(&mut w, EVAL_ACTOR, call(EVAL_ACTOR)),
            Err(Rejection::Forbidden(_))
        ));
        configured(&mut w, json!({}));
        for actor in ["owner", "system", "node:worker-1", "custody", "brain:a"] {
            assert!(
                matches!(submit(&mut w, actor, call(actor)), Err(Rejection::Forbidden(_))),
                "{actor}"
            );
        }
        // The requester must be the submitter.
        assert!(matches!(
            submit(&mut w, EVAL_ACTOR, call(CONTROLLER_ACTOR)),
            Err(Rejection::Forbidden(_))
        ));
        let mut keyed = call(EVAL_ACTOR);
        keyed["idempotency_key"] = json!("improve:demo:1");
        let (job, run) = queued(&mut w, EVAL_ACTOR, keyed.clone());
        let again = submit(&mut w, EVAL_ACTOR, keyed.clone()).unwrap();
        let AnyReply::V1(reply) = &again.reply else { panic!() };
        assert_eq!(
            (reply["job_id"].as_str(), reply["new"].as_bool()),
            (Some(job.as_str()), Some(false))
        );
        assert!(again.events.is_empty());
        // The controller's key space is its own.
        let mut theirs = call(CONTROLLER_ACTOR);
        theirs["idempotency_key"] = json!("improve:demo:1");
        let (other, _) = queued(&mut w, CONTROLLER_ACTOR, theirs);
        assert_ne!(other, job);
        let step = w.view.step(&job).unwrap().to_v1();
        assert_eq!(step["stage"], STAGE);
        assert_eq!(step["max_attempts"], 1);
        assert_eq!(step["harness"], Value::Null);
        assert_eq!(step[STEP_FIELD]["payload_sha256"], DIGEST.repeat(32));
        assert_eq!(step[STEP_FIELD]["requester"], EVAL_ACTOR);
        assert_eq!(w.view.run(&run).unwrap().to_v1()["kind"], RUN_KIND);
        assert_eq!(State::of(&w.view).used(w.now), (2, 2));
        for bad in [
            json!({"requester": "eval", "mode": "shell", "payload_sha256": "ab".repeat(32), "payload_bytes": 1,
                "purpose": "x"}),
            json!({"requester": "eval", "mode": "answer", "payload_sha256": "nope", "payload_bytes": 1,
                "purpose": "x"}),
            json!({"requester": "eval", "mode": "answer", "payload_sha256": "ab".repeat(32), "payload_bytes": 1,
                "purpose": "x", "prompt": "inline"}),
        ] {
            assert!(submit(&mut w, EVAL_ACTOR, bad.clone()).is_err(), "{bad}");
        }
        // No other decision may write the model-call field on a step.
        let forged = crate::view::fields_set(
            crate::entities::step::KIND,
            "job-x",
            json!({STEP_FIELD: {"mode": "answer"}}).as_object().cloned().unwrap(),
            vec![],
        );
        assert!(crate::engine::refuse_model_call_fields(false, std::slice::from_ref(&forged)).is_err());
        assert!(crate::engine::refuse_model_call_fields(true, &[forged]).is_ok());
    }

    // The hour's and the day's caps, and the queue's length, stop new calls; an hour later the hour's cap has room
    // again, the day's still counts them.
    #[test]
    fn the_hour_and_day_caps_and_the_queue_length_refuse_new_calls() {
        let mut w = World::new();
        configured(&mut w, json!({"max_per_hour": 2, "max_per_day": 3}));
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let refused = submit(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        assert!(
            matches!(&refused, Err(Rejection::Conflict(t)) if t.contains("hour")),
            "{refused:?}"
        );
        w.advance(3_601.0);
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let refused = submit(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        assert!(
            matches!(&refused, Err(Rejection::Conflict(t)) if t.contains("day")),
            "{refused:?}"
        );
        let mut w = World::new();
        configured(&mut w, json!({"max_per_hour": 100, "max_per_day": 100}));
        for _ in 0..MAX_QUEUED {
            queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        }
        assert!(matches!(
            submit(&mut w, EVAL_ACTOR, call(EVAL_ACTOR)),
            Err(Rejection::Conflict(_))
        ));
    }

    // A call goes only to an allowlisted, opted-in, online worker offering codex; never to one outside the list, one
    // that did not opt in, or one on the controller's host as the controller's own user; and no more run at once than
    // `max_concurrent`.
    #[test]
    fn a_call_goes_only_to_an_allowlisted_opted_in_worker_off_the_controllers_user() {
        let mut w = World::new();
        configured(
            &mut w,
            json!({"workers": ["worker-1", "worker-2", "worker-3"], "max_per_hour": 10}),
        );
        // worker-0: not allowlisted. worker-2: did not opt in. worker-3: the controller's host.
        opted_in(&mut w, "worker-0", "host-a");
        let doc = json!({"id": "worker-2", "machine": "host-b", "harnesses": ["codex"], "projects": [],
            "capacity": 1, "capabilities": [], "registered_at": "2023-11-14T22:00:00+00:00"});
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.view.seen.insert("worker-2".into(), w.now);
        // worker-3, named the controller's machine, runs as the controller's own user: refused. Another user is
        // taken, below, once worker-1 is busy and gone.
        opted_in(&mut w, "worker-3", "CTL-host");
        attest(&mut w, "worker-3", 990, "boot-w3");
        let (job, run) = queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        for worker in ["worker-0", "worker-2", "worker-3"] {
            assert!(claim(&mut w, worker).is_none(), "{worker}");
        }
        opted_in(&mut w, "worker-1", "host-b");
        let job1 = claim(&mut w, "worker-1").expect("the allowlisted worker takes it");
        assert_eq!(job1["id"], job.as_str());
        assert_eq!(job1["workspace"], json!({}));
        assert_eq!(job1["project_config"], json!({}));
        assert!(job1.get("dispatch_workspace").is_none());
        // One at a time: a second call waits while the first runs, even for another eligible worker.
        attest(&mut w, "worker-3", 991, "boot-w3");
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        assert!(claim(&mut w, "worker-3").is_none(), "max_concurrent is 1");
        finish(
            &mut w,
            "worker-1",
            &job1,
            json!({"ok": true, "summary": "answered", "usage": {"input_tokens": 5},
                "data": {"model_call": {"mode": "answer", "output": {"a": 1}}}}),
        );
        assert_eq!(w.view.run(&run).unwrap().to_v1()["status"], "completed");
        // worker-1 goes offline, so the next call's route names worker-3.
        w.view.seen.insert("worker-1".into(), TsUs(0));
        w.view.seen.insert("worker-3".into(), w.now);
        assert!(
            claim(&mut w, "worker-3").is_some(),
            "another user on the controller's host"
        );
    }

    // Every model-call worker attests its uid and host in a fresh link beat; the host is compared by boot identity, not
    // by name: a worker on the controller's host under another machine name, as the controller's own user, is refused,
    // and so is root anywhere, a stale or missing attestation, and every worker before the controller recorded its own.
    #[test]
    fn the_controllers_host_is_known_by_its_boot_and_every_worker_attests_its_user() {
        let mut w = World::new();
        configured(&mut w, json!({"workers": ["worker-1"], "max_per_hour": 50}));
        opted_in(&mut w, "worker-1", "another-name");
        let (job, _) = queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let doc = w.view.step(&job).unwrap().to_v1();
        let allows = |w: &World| {
            let me = w.view.worker("worker-1").unwrap().to_v1();
            worker_allows(&w.view, &w.config, &doc, &me, &[], w.now)
        };
        assert!(allows(&w).is_ok());
        for (uid, boot, why) in [(990, "boot-ctl", "the controller's own user"), (0, "boot-b", "root")] {
            attest(&mut w, "worker-1", uid, boot);
            assert!(allows(&w).unwrap_err().contains(why), "{uid} {boot}");
        }
        // A boot time within the slack is the same host; one far apart is another.
        w.view.volatile.insert(
            (HOST_KIND.as_str().into(), HOST_ID.into(), HOST_FACT.into()),
            json!({"uid": 990, "boot": "up:1000"}),
        );
        attest(&mut w, "worker-1", 990, "up:1100");
        assert!(allows(&w).is_err());
        attest(&mut w, "worker-1", 990, "up:9000");
        assert!(allows(&w).is_ok(), "the same uid on another host");
        assert!(same_boot("", "x") && same_boot("up:1", "up:100") && !same_boot("a", "b"));
        // Stale, missing, or no controller record: none.
        attest(&mut w, "worker-1", 1001, "boot-b");
        w.advance(61.0);
        w.view.seen.insert("worker-1".into(), w.now);
        assert!(allows(&w).unwrap_err().contains("attests no"));
        w.view
            .volatile
            .remove(&("link".into(), "worker-1".into(), ATTESTED.into()));
        assert!(allows(&w).is_err());
        attest(&mut w, "worker-1", 1001, "boot-b");
        w.view
            .volatile
            .remove(&(HOST_KIND.as_str().into(), HOST_ID.into(), HOST_FACT.into()));
        assert!(allows(&w).unwrap_err().contains("not recorded"));
    }

    // A call still waiting at its deadline is failed by the tick and its run finished; it is offered to no worker, and
    // it no longer holds a place in the queue.
    #[test]
    fn the_tick_expires_a_call_that_waited_past_its_deadline_and_frees_the_queue() {
        let mut w = World::new();
        configured(
            &mut w,
            json!({"max_per_hour": 100, "max_per_day": 100, "queue_wait_s": 60}),
        );
        let mut jobs = Vec::new();
        for _ in 0..MAX_QUEUED {
            jobs.push(queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR)));
        }
        assert!(
            submit(&mut w, EVAL_ACTOR, call(EVAL_ACTOR)).is_err(),
            "the queue is full"
        );
        // Past the session's bound and the queue wait: refused to every worker, and no place in the queue.
        w.advance((Mode::Answer.timeout_s(None) + 61) as f64);
        opted_in(&mut w, "worker-1", "host-b");
        assert!(
            claim(&mut w, "worker-1").is_none(),
            "an expired call is offered to no worker"
        );
        assert!(admits(&w.view, &w.config, w.now).is_ok(), "expired calls hold no place");
        let tick = decide(
            &mut w.ctx(),
            Submission::new(Command::System(Cmd::Tick), Actor::new("system")),
        )
        .unwrap();
        w.commit(&tick);
        for (job, run) in &jobs {
            let step = w.view.step(job).unwrap().to_v1();
            assert_eq!(
                (step["status"].as_str(), step["result"]["error"].as_str()),
                (Some("failed"), Some("model_call_expired"))
            );
            assert_eq!(w.view.run(run).unwrap().to_v1()["status"], "failed");
        }
        assert_eq!(status(&w.view, &w.config, w.now)["queued"], 0);
    }

    // A usage-limit failure backs off: nothing is queued or offered until it ends, consecutive limits double it up to
    // its ceiling, a success resets the count; a failed call is never retried.
    #[test]
    fn a_usage_limit_backs_off_queue_and_dispatch_and_doubles_until_a_success() {
        let mut w = World::new();
        configured(
            &mut w,
            json!({"backoff_s": 600, "backoff_max_s": 1000, "max_per_hour": 50}),
        );
        opted_in(&mut w, "worker-1", "host-b");
        let limit = json!({"ok": false, "summary": "usage limit", "error": "quota",
            "data": {"failure": {"category": "quota", "message": "You've hit your usage limit"}}});
        let (job, run) = queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        // A second call queued before the limit waits through the backoff.
        let (waiting, _) = queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let held = claim(&mut w, "worker-1").unwrap();
        assert_eq!(held["id"], job.as_str());
        finish(&mut w, "worker-1", &held, limit.clone());
        assert_eq!(w.view.run(&run).unwrap().to_v1()["status"], "failed");
        assert_eq!(w.view.step(&job).unwrap().to_v1()["attempt"], 1, "never retried");
        let state = State::of(&w.view);
        assert_eq!(state.backoff_until_us, Some(w.now.0 + 600_000_000));
        assert!(matches!(
            submit(&mut w, EVAL_ACTOR, call(EVAL_ACTOR)),
            Err(Rejection::Conflict(t)) if t.contains("back off")
        ));
        assert!(claim(&mut w, "worker-1").is_none(), "held during the backoff");
        w.advance(601.0);
        fresh(&mut w);
        let next = claim(&mut w, "worker-1").unwrap();
        assert_eq!(next["id"], waiting.as_str());
        finish(&mut w, "worker-1", &next, limit.clone());
        // The second limit in a row doubles to 1200 s, held at the 1000 s ceiling.
        assert_eq!(State::of(&w.view).backoff_until_us, Some(w.now.0 + 1_000_000_000));
        w.advance(1_001.0);
        fresh(&mut w);
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let ok = claim(&mut w, "worker-1").unwrap();
        finish(
            &mut w,
            "worker-1",
            &ok,
            json!({"ok": true, "summary": "ok", "data": {"model_call": {"output": "x"}}}),
        );
        assert_eq!(State::of(&w.view).limits_in_a_row, 0);
        // Any other failure does not back off.
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let other = claim(&mut w, "worker-1").unwrap();
        finish(
            &mut w,
            "worker-1",
            &other,
            json!({"ok": false, "summary": "no", "data": {"failure": {"category": "runtime"}}}),
        );
        assert_eq!(State::of(&w.view).backing_off(w.now), None);
        assert_eq!(status(&w.view, &w.config, w.now)["used"]["hour"], 4);
    }

    // ---- MC-02: candidate replays on a worker's login. ----

    /// Isolated custody, and the controller's record of the owner's login uid (501) on worker-1's and worker-2's hosts.
    fn replay_world(extra: Value) -> World {
        let mut w = World::new();
        configured(&mut w, extra);
        use crate::sched::eligible::{CUSTODY_FACT, CUSTODY_ID, CUSTODY_KIND, REPLAY_OWNER_UIDS};
        w.view.volatile.insert(
            (CUSTODY_KIND.as_str().into(), CUSTODY_ID.into(), CUSTODY_FACT.into()),
            json!({"isolation": "isolated", "reason": null}),
        );
        w.commit(&Decision::events(vec![crate::entities::settings::put(
            REPLAY_OWNER_UIDS,
            json!({"worker-1": 501, "worker-2": 501}),
        )]));
        w
    }

    /// `id` is an attested replay worker on macOS enrolled for `demo` (dedicated user 1001, egress, a fresh canary),
    /// and, with `login`, opted in to model calls and attesting its user and host for them.
    fn replay_worker(w: &mut World, id: &str, login: bool) {
        let mut capabilities = vec![json!("os:macos")];
        if login {
            capabilities.push(json!(CAPABILITY));
        }
        let doc = json!({"id": id, "machine": format!("host-{id}"), "harnesses": ["codex"], "projects": ["demo"],
            "capacity": 1, "capabilities": capabilities, "registered_at": "2023-11-14T22:00:00+00:00"});
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.view.seen.insert(id.to_string(), w.now);
        w.view.volatile.insert(
            ("link".into(), id.into(), crate::command::link::REPLAY_ATTESTED.into()),
            json!({"os": "macos", "egress_enforced": true, "canary_at_us": w.now.0 - 3_600_000_000,
                "dedicated_user": true, "uid": 1001, "at": w.now.0}),
        );
        if login {
            attest(w, id, 1001, &format!("boot-{id}"));
        }
    }

    fn login_replay(key: &str) -> Value {
        json!({"project": "demo", "hidden_sha256": "c".repeat(64), "kit_hash": "kit-1", "replicates": 2,
            "model": {"harness": "codex", "model": "gpt-codex", "effort": "medium"}, "route": "codex-login", "idempotency_key": key})
    }

    fn queue_replay(w: &mut World, b: Value) -> Result<Decision, Rejection> {
        decide(
            &mut w.ctx(),
            Submission::new(
                Command::System(Cmd::QueueReplay { body: body(b) }),
                Actor::new(EVAL_ACTOR),
            ),
        )
    }

    fn replay_queued(w: &mut World, b: Value) -> String {
        let d = queue_replay(w, b).unwrap();
        w.commit(&d);
        if let Some(idem) = &d.idem {
            w.view
                .idem
                .insert((idem.scope.clone(), idem.key.clone()), idem.receipt.clone());
        }
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        reply["job_id"].as_str().unwrap().to_string()
    }

    // The route is chosen by the request: a replay on a worker's login carries no lease terms, names its harness,
    // pinned model and effort only, waits at most `queue_wait_s`, and counts its replicates against the replays' own
    // caps (never the calls'); nothing is queued without model calls configured; its session kit is checked; a
    // replay that could never fit the caps is malformed.
    #[test]
    fn a_replay_on_a_workers_login_is_queued_without_terms_within_its_own_caps() {
        let mut w = replay_world(json!({}));
        w.config.v1.remove(CONFIG_KEY);
        assert!(matches!(
            queue_replay(&mut w, login_replay("r:0")),
            Err(Rejection::Forbidden(_))
        ));
        let mut w = replay_world(json!({"replay_max_per_hour": 3, "queue_wait_s": 600}));
        let mut with_terms = login_replay("r:1");
        with_terms["terms"] = json!({"provider": "p", "models": ["m"], "spend_cap_usd": 1.0});
        let mut wired = login_replay("r:1");
        wired["model"]["wire"] = json!("openai");
        let mut one_layer = login_replay("r:1");
        one_layer["session_kit"] = json!({"hash": "a".repeat(64), "layer": 3});
        let mut out_of_order = login_replay("r:1");
        out_of_order["session_kit"] =
            json!({"hash": "a".repeat(64), "layers": [[3, "b".repeat(64)], [1, "c".repeat(64)]]});
        let mut other_route = login_replay("r:1");
        other_route["route"] = json!("api-key");
        let mut no_effort = login_replay("r:1");
        no_effort["model"].as_object_mut().unwrap().remove("effort");
        let mut too_many = login_replay("r:1");
        too_many["replicates"] = json!(4);
        for bad in [with_terms, wired, one_layer, out_of_order, other_route, no_effort] {
            assert!(queue_replay(&mut w, bad.clone()).is_err(), "{bad}");
        }
        assert!(
            matches!(queue_replay(&mut w, too_many), Err(Rejection::BadRequest(t)) if t.contains("never")),
            "more replicates than the hour's cap can never be queued"
        );
        let mut kitted = login_replay("r:kit");
        kitted["session_kit"] = json!({"hash": "a".repeat(64), "layers": [[1, "b".repeat(64)], [3, "c".repeat(64)]]});
        let kitted = replay_queued(&mut w, kitted);
        assert_eq!(
            w.view.step(&kitted).unwrap().to_v1()["replay_job"]["session_kit"]["layers"][1],
            json!([3, "c".repeat(64)])
        );
        w.advance(3_601.0);
        let job = replay_queued(&mut w, login_replay("r:1"));
        let step = w.view.step(&job).unwrap().to_v1();
        assert_eq!(
            step["replay_job"]["route"],
            kordlet_types::model_call::LOGIN_REPLAY_ROUTE
        );
        assert_eq!(
            step["replay_job"]["model"],
            json!({"harness": "codex", "model": "gpt-codex", "effort": "medium"})
        );
        assert!(step.get("replay_terms").is_none(), "{step}");
        assert_eq!(
            step["replay_job"]["expires_at"].as_f64(),
            Some(crate::lease::v1_time(w.now) + 600.0)
        );
        let state = State::of(&w.view);
        assert_eq!((state.replays_used(w.now), state.used(w.now)), ((2, 4), (0, 0)));
        // A repeat under its key is the same replay, counted once; two more sessions would pass the hour's cap of 3.
        assert_eq!(replay_queued(&mut w, login_replay("r:1")), job);
        assert!(matches!(
            queue_replay(&mut w, login_replay("r:2")),
            Err(Rejection::Conflict(t)) if t.contains("hour")
        ));
        w.advance(3_601.0);
        replay_queued(&mut w, login_replay("r:2"));
        assert_eq!(status(&w.view, &w.config, w.now)["replays"]["used"]["day"], 6);
    }

    // A replay on a worker's login goes only to a worker that passes every replay check and is also allowlisted,
    // opted in and attested as a model-call worker; it shares `max_concurrent` with the model calls; it relays no turn
    // to custody, so it opens no custody session; a usage limit it reports backs every call and replay off; one that
    // waits past its deadline is failed unrun by the tick.
    #[test]
    fn a_replay_on_a_workers_login_goes_to_an_allowlisted_attested_worker_and_shares_the_backoff() {
        let mut w = replay_world(json!({"workers": ["worker-1"], "backoff_s": 600, "max_per_hour": 50}));
        replay_worker(&mut w, "worker-2", true);
        replay_worker(&mut w, "worker-1", false);
        let job = replay_queued(&mut w, login_replay("r:1"));
        assert!(claim(&mut w, "worker-2").is_none(), "not allowlisted");
        assert!(claim(&mut w, "worker-1").is_none(), "not opted in to model calls");
        replay_worker(&mut w, "worker-1", true);
        let held = claim(&mut w, "worker-1").expect("an allowlisted, attested replay worker takes it");
        assert_eq!(held["id"], job.as_str());
        assert!(crate::sched::eligible::replay_allows(&w.view, "worker-1", w.now).is_ok());
        // While it runs on the login, no model call starts (max_concurrent 1).
        queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        opted_in(&mut w, "worker-3", "host-c");
        w.config.v1.insert(
            CONFIG_KEY.into(),
            json!({"workers": ["worker-1", "worker-3"], "controller_machine": "ctl-host", "backoff_s": 600,
                "max_per_hour": 50}),
        );
        assert!(
            claim(&mut w, "worker-3").is_none(),
            "the login's one session is the replay"
        );
        // The worker reports the replay with a usage limit: every call and replay backs off.
        finish(
            &mut w,
            "worker-1",
            &held,
            json!({"ok": true, "summary": "Replayed 0 of 2 replicates.",
                "data": {"records": [], "cost_basis": "subscription",
                    "failure": {"category": "quota", "message": "a session hit a usage limit"}}}),
        );
        assert_eq!(w.view.step(&job).unwrap().to_v1()["status"], "succeeded");
        assert!(State::of(&w.view).backing_off(w.now).is_some());
        assert!(matches!(
            queue_replay(&mut w, login_replay("r:2")),
            Err(Rejection::Conflict(t)) if t.contains("back off")
        ));
        assert!(
            claim(&mut w, "worker-3").is_none(),
            "the call waits through the backoff"
        );
        // After the backoff, a replay that then waits past its deadline is failed unrun.
        w.advance(601.0);
        let late = replay_queued(&mut w, login_replay("r:3"));
        w.advance(1_801.0);
        let tick = decide(
            &mut w.ctx(),
            Submission::new(Command::System(Cmd::Tick), Actor::new("system")),
        )
        .unwrap();
        w.commit(&tick);
        let step = w.view.step(&late).unwrap().to_v1();
        assert_eq!(
            (step["status"].as_str(), step["result"]["error"].as_str()),
            (Some("failed"), Some("replay_expired"))
        );
    }

    fn tick(w: &mut World) {
        let d = decide(
            &mut w.ctx(),
            Submission::new(Command::System(Cmd::Tick), Actor::new("system")),
        )
        .unwrap();
        w.commit(&d);
    }

    // A call or replay waiting while a replay holds the login's one slot never expires for that wait: nothing
    // expires while the slot is busy, and the whole wait counts again from when it frees. Then the waiting model call
    // takes the slot before the waiting replay does.
    #[test]
    fn a_wait_behind_the_logins_busy_slot_never_expires_it_and_calls_go_first() {
        let mut w = replay_world(json!({"workers": ["worker-1"], "queue_wait_s": 60, "max_per_hour": 50}));
        // The replay's lease holds through the hour (its worker beats).
        w.config.lease_seconds = 100_000;
        replay_worker(&mut w, "worker-1", true);
        let first = replay_queued(&mut w, login_replay("r:1"));
        let held = claim(&mut w, "worker-1").unwrap();
        assert_eq!(held["id"], first.as_str());
        let (call_job, _) = queued(&mut w, EVAL_ACTOR, call(EVAL_ACTOR));
        let second = replay_queued(&mut w, login_replay("r:2"));
        // Far past both waits, but the slot was busy all along: nothing expires.
        w.advance(3_600.0);
        tick(&mut w);
        for job in [&call_job, &second] {
            assert_eq!(w.view.step(job).unwrap().to_v1()["status"], "queued", "{job}");
        }
        replay_worker(&mut w, "worker-1", true);
        finish(
            &mut w,
            "worker-1",
            &held,
            json!({"ok": true, "summary": "Replayed 2 of 2 replicates.", "data": {"records": []}}),
        );
        assert_eq!(State::of(&w.view).slot_freed_us, Some(w.now.0));
        // Within the wait counted from the freed slot, both still wait; the call goes first.
        w.advance(30.0);
        tick(&mut w);
        replay_worker(&mut w, "worker-1", true);
        let next = claim(&mut w, "worker-1").expect("the call takes the freed slot");
        assert_eq!(next["id"], call_job.as_str(), "model calls go first");
        finish(
            &mut w,
            "worker-1",
            &next,
            json!({"ok": true, "summary": "ok", "data": {"model_call": {"output": "x"}}}),
        );
        replay_worker(&mut w, "worker-1", true);
        let then = claim(&mut w, "worker-1").expect("then the replay");
        assert_eq!(then["id"], second.as_str());
    }
}
