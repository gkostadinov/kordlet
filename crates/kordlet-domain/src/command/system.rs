//! Command family `system`: the controller's own clock, its start, and the journal path of the families that have
//! no domain fold.

use kordlet_types::events::system::SystemEvent;
use kordlet_types::{EntityDoc, Envelope, Event, Flags, IndexSpec, NewEvent, TsUs};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission, on_top};
use crate::reply::Reply as AnyReply;
use crate::view::{View, v1_event};

/// Commands of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// One pass of v1's clock thread (`swarmhub/server.py:771-775`): `Controller.tick` (`_recover`, then
    /// `_rehome_unserved_harness`), then the board tick. Hub intake and history polling are I/O services.
    ///
    /// v1 commits `Controller.tick` and the board tick in separate transactions; here they are one decision, so
    /// both commit or neither does. Nothing reads between the two in v1, so the outcome is the same.
    Tick,
    /// The controller started; `last_alive` is the previous run's last-alive time. Parity mode ignores it; with
    /// `RestartGrace` it extends the leases that were live at the shutdown (`expiry::restart_grace`).
    ///
    /// As v1's `Controller.__init__` (`swarmhub/controller.py:171-174`): the event `controller.started`
    /// `{"version": "0.1.0"}` with no run, then `projects::initialize`, which rehydrates the owner-managed project
    /// settings. v1 commits the two in separate transactions, so a refused rehydration keeps the event and answers
    /// `Reply::RejectedAfterCommit` (v1's process then fails to start).
    Started { last_alive: Option<TsUs> },
    /// Appends events of the families with no domain fold (`eval`, `memory`, `release`) unchanged.
    Record { events: Vec<NewEvent> },
    /// One parsed session from the history poller (`swarmhub/session_history.py:194-263`): the import's runs,
    /// cards, messages and settings, decided by `session_history::import`.
    ImportHistory { body: Map<String, Value> },
    /// One hub snapshot from the hub-intake poller (`swarmhub/hub_intake.py:237-306`, `HubIntake.refresh`): the
    /// tasks, agents and intake settings it read, decided by `hub_intake::import` into cards, origin rows and
    /// `card.external_imported` or `card.external_updated` events in one decision, as v1's one transaction.
    ImportHub { body: Map<String, Value> },
    /// A poller's own setting (v1 `set_setting` outside any import): its status (`hub_intake.py:173`,
    /// `session_history.py:312`) or the history cursor (`session_history.py:300`). Only [`POLLER_SETTINGS`] are
    /// accepted.
    PollerSetting { key: String, data: Value },
    /// `kordlet import archive` (P6-06): queues one `archive` step per project on the machine that hosts the private
    /// transcript reader, decided by [`queue_archive`]. `body` is `{machine?, project?, since?, budget?}`.
    QueueArchive { body: Map<String, Value> },
    /// The eval role queues a candidate replay as a `replay` step (P7-03), decided by [`queue_replay`]; it reaches the
    /// controller over the eval channel (`kordlet_controller::admin_sock`).
    QueueReplay { body: Map<String, Value> },
    /// What the controller's custody sessions spent on one attempt of a replay step (P5-04, P7-03), decided by
    /// [`record_replay_spend`]; only the actor [`CUSTODY_ACTOR`] submits it.
    RecordReplaySpend {
        step_id: String,
        attempt: i64,
        account: Value,
    },
    /// A mark on one replicate of a replay attempt (P7-03, P7-04): its session ended, its workspace was destroyed, or
    /// its oracle was given out. Decided by [`record_replay_gate`]; only the actor [`CUSTODY_ACTOR`] submits it (the
    /// controller, on its worker's report and before it answers with an oracle).
    RecordReplayGate {
        step_id: String,
        attempt: i64,
        replicate: u32,
        mark: GateMark,
    },
    /// The owner records (or, with `None`, forgets) their login uid on an enrolled worker's host, which no replay
    /// worker there may run as (`crate::sched::eligible::REPLAY_OWNER_UIDS`). Decided by [`set_replay_owner_uid`];
    /// only the actor [`OWNER_ACTOR`] submits it.
    SetReplayOwnerUid { worker_id: String, uid: Option<u32> },
    /// The owner sets (or, with `None`, clears) how one enrolled worker's machine runs its sessions: `bypass` or
    /// `system` ([`MACHINE_RUN_MODES`], RUN-MODE-01). Decided by [`set_machine_run_mode`]; only the actor
    /// [`OWNER_ACTOR`] submits it, never a worker, a brain, a participant or the hub.
    SetMachineRunMode { worker_id: String, mode: Option<String> },
    /// The owner lends one enrolled worker's screen (until a time or until taken back), takes it back, or sets the
    /// owner idle time after which a computer-use session may start there ([`MACHINE_SCREENS`], SCREEN-GUARD-01).
    /// Decided by [`set_machine_screen`]. Only the owner's route builds it (`POST /api/v2/machines/<worker>/screen`
    /// refuses every other caller first) and submits it as [`OWNER_ACTOR`]; no worker, brain, participant or hub route
    /// does.
    SetMachineScreen {
        worker_id: String,
        change: ScreenChange,
        /// HTTP mutations carry a key; internal callers may omit one.
        key: Option<String>,
    },
    /// The owner asks one enrolled worker to run its computer-use checks again, live ones included
    /// ([`COMPUTER_USE_CHECK_REQUESTS`], COMPUTER-USE-01). Decided by [`request_computer_use_check`]; only the actor
    /// [`OWNER_ACTOR`] submits it. It reaches the worker only in its next beat's answer.
    RequestComputerUseCheck { worker_id: String },
    /// The owner adds apps to one enrolled worker's app allow-list, removes them or sets the whole list
    /// ([`MACHINE_APPS`], COMPUTER-USE-REQUEST-01). Decided by [`set_machine_apps`]. Only the owner's route builds it
    /// (`POST /api/v2/machines/<worker>/apps`) and submits it as [`OWNER_ACTOR`]; the engine refuses any other actor.
    SetMachineApps {
        worker_id: String,
        change: AppsChange,
        /// HTTP mutations carry a key; internal callers may omit one.
        key: Option<String>,
    },
    /// The owner decides an app approval (`computer_use_app`) and, when accepting with `allow_on_machine`, allows the
    /// app on that machine in the same decision (COMPUTER-USE-REQUEST-01). Decided by [`decide_computer_use_app`];
    /// only the actor [`OWNER_ACTOR`] submits it.
    DecideComputerUseApp {
        approval_id: String,
        accepted: bool,
        allow_on_machine: bool,
        channel: crate::approval::Channel,
    },
    /// The worker that claimed a step settles its computer-use request before anything starts: which listed apps
    /// are allowed, approved, declined or waiting, asking the owner for each one not decided yet
    /// (COMPUTER-USE-REQUEST-01). Decided by [`settle_computer_use`]; the worker route checks that the credential is
    /// the worker's own.
    SettleComputerUse { worker_id: String, job_id: String },
    /// The eval role files a backlog card for a weakness no kit can address (P7-08, `kordlet_eval::mine`), decided by
    /// [`file_source_card`]; it reaches the controller over the eval channel (`kordlet_controller::admin_sock`,
    /// `file-source-card`). Only the actor [`EVAL_ACTOR`] submits it.
    FileSourceCard { body: Map<String, Value> },
    /// The eval role or one of the controller's own clients queues a model call on a worker's harness login, decided
    /// by [`crate::model_call::queue`]. Only the actors [`EVAL_ACTOR`] and [`crate::model_call::CONTROLLER_ACTOR`]
    /// submit it, each naming itself as the `requester` (`crate::engine`).
    QueueModelCall { body: Map<String, Value> },
    /// The controller's custody service pins the custody process's receipt key (its public half, hex) at its first
    /// answer, decided by [`pin_receipt_key`]: once pinned it never changes. Only the actor [`CUSTODY_ACTOR`] submits
    /// it.
    PinReceiptKey { key: String },
}

/// The actor of the owner's own commands.
pub const OWNER_ACTOR: &str = "owner";

/// The setting holding the custody process's pinned receipt key ([`Cmd::PinReceiptKey`]).
pub const RECEIPT_KEY_SETTING: &str = "custody:receipt_key";

/// [`Cmd::PinReceiptKey`]: keeps `key` as the custody process's receipt key when none is pinned; the same key again
/// changes nothing, and another key is refused: a receipt key is never replaced by its own claim.
pub fn pin_receipt_key(ctx: &mut Ctx<'_>, key: &str) -> Result<Decision, Rejection> {
    if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Rejection::BadRequest("A receipt key is 64 hex characters".into()));
    }
    match ctx.view.setting(RECEIPT_KEY_SETTING).as_ref().and_then(Value::as_str) {
        Some(pinned) if pinned.eq_ignore_ascii_case(key) => Ok(Decision::events(Vec::new())),
        Some(_) => Err(Rejection::Conflict(
            "Another receipt key is pinned for the custody process".into(),
        )),
        None => Ok(Decision::events(vec![crate::entities::settings::put(
            RECEIPT_KEY_SETTING,
            Value::String(key.to_ascii_lowercase()),
        )])),
    }
}

/// [`Cmd::SetReplayOwnerUid`]: keeps `uid` for the enrolled worker `worker_id` (a worker the controller registered:
/// its id is what its credential binds), or forgets it.
pub fn set_replay_owner_uid(ctx: &mut Ctx<'_>, worker_id: &str, uid: Option<u32>) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    let key = crate::sched::eligible::REPLAY_OWNER_UIDS;
    let mut owners = ctx
        .view
        .setting(key)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    match uid {
        Some(uid) => {
            owners.insert(worker_id.to_string(), Value::from(uid));
        }
        None => {
            owners.remove(worker_id);
        }
    }
    let mut decision = Decision::events(vec![crate::entities::settings::put(key, Value::Object(owners))]);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "worker_id": worker_id, "uid": uid}));
    Ok(decision)
}

/// The owner's run mode per enrolled worker id (RUN-MODE-01): `{"<worker id>": "bypass" | "system"}`, set only by
/// [`Cmd::SetMachineRunMode`]. Keyed by the enrolled worker id, which its credential binds.
pub const MACHINE_RUN_MODES: &str = "machine_run_modes";

/// The revision of each enrolled worker's run-mode override (RUN-MODE-REVIEW-01): `{"<worker id>": <n>}`, raised by
/// one with every change [`Cmd::SetMachineRunMode`] makes (a clear included). The claim carries it beside the mode
/// ([`crate::claim::RUN_MODE_REV_KEY`]), so a worker that sees two claims out of order keeps the newer override.
pub const MACHINE_RUN_MODE_REVS: &str = "machine_run_mode_revs";

/// The revision of the owner's run-mode override for a worker ([`MACHINE_RUN_MODE_REVS`]); `None` before the owner
/// ever changed it.
pub fn owner_run_mode_rev(view: &dyn View, worker_id: &str) -> Option<u64> {
    view.setting(MACHINE_RUN_MODE_REVS)?.get(worker_id)?.as_u64()
}

/// The owner's "Check again" requests for computer use (COMPUTER-USE-01): `{"<worker id>": {"rev": n, "at": <us>}}`,
/// `rev` raised by one with every request ([`Cmd::RequestComputerUseCheck`]).
pub const COMPUTER_USE_CHECK_REQUESTS: &str = "computer_use_check_requests";

/// The field of a worker's document holding the revision of the owner's request it last reported handled.
pub const COMPUTER_USE_HANDLED: &str = "computer_use_handled";

/// The owner's last "Check again" request for a worker: its revision and when it was made (microseconds).
pub fn computer_use_request(view: &dyn View, worker_id: &str) -> Option<(u64, i64)> {
    let set = view.setting(COMPUTER_USE_CHECK_REQUESTS)?;
    let one = set.get(worker_id)?;
    Some((one.get("rev")?.as_u64()?, one.get("at")?.as_i64()?))
}

/// The revision of the owner's request the worker has not handled (`handled` is the revision it reported), when it is
/// younger than [`kordlet_types::link::COMPUTER_USE_REQUEST_FRESH_S`]: the one a beat's answer carries.
pub fn pending_computer_use_check(view: &dyn View, worker_id: &str, handled: u64, now: TsUs) -> Option<u64> {
    let (rev, at) = computer_use_request(view, worker_id)?;
    let fresh = now.0.saturating_sub(at) <= kordlet_types::link::COMPUTER_USE_REQUEST_FRESH_S.saturating_mul(1_000_000);
    (rev > handled && fresh).then_some(rev)
}

/// [`Cmd::RequestComputerUseCheck`]: records a new request for the enrolled worker `worker_id` and answers
/// `{ok, worker_id, rev, requested_at}` (Unix seconds). Every request is a new revision, so asking again after a
/// request lapsed asks again.
pub fn request_computer_use_check(ctx: &mut Ctx<'_>, worker_id: &str) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    let mut requests = ctx
        .view
        .setting(COMPUTER_USE_CHECK_REQUESTS)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let rev = computer_use_request(ctx.view, worker_id)
        .map_or(0, |(rev, _)| rev)
        .saturating_add(1);
    requests.insert(worker_id.to_string(), serde_json::json!({"rev": rev, "at": ctx.now.0}));
    let mut decision = Decision::events(vec![crate::entities::settings::put(
        COMPUTER_USE_CHECK_REQUESTS,
        Value::Object(requests),
    )]);
    decision.reply = AnyReply::V1(serde_json::json!({
        "ok": true, "worker_id": worker_id, "rev": rev, "requested_at": ctx.now.0 / 1_000_000,
    }));
    Ok(decision)
}

/// The run modes a machine can be in: `bypass` (every session unconfined, every CLI in its bypass permission mode)
/// and `system` (each enrollment's sandbox and the permission profiles).
pub const RUN_MODES: [&str; 2] = ["bypass", "system"];

/// The owner's run mode for a worker, when one is set.
pub fn owner_run_mode(view: &dyn View, worker_id: &str) -> Option<&'static str> {
    let set = view.setting(MACHINE_RUN_MODES)?;
    let mode = set.get(worker_id)?.as_str()?;
    RUN_MODES.into_iter().find(|m| *m == mode)
}

/// A machine's run mode and where it comes from (RUN-MODE-01): the owner's override (`owner`), else what the
/// worker's registration says its configuration is (`worker`); `None` for a worker that says nothing (an older one).
pub fn machine_run_mode(view: &dyn View, worker_id: &str, worker_doc: &Value) -> Option<(&'static str, &'static str)> {
    if let Some(mode) = owner_run_mode(view, worker_id) {
        return Some((mode, "owner"));
    }
    let reported = worker_doc.get("run_mode").and_then(Value::as_str)?;
    RUN_MODES.into_iter().find(|m| *m == reported).map(|m| (m, "worker"))
}

/// [`Cmd::SetMachineRunMode`]: keeps `mode` for the enrolled worker `worker_id`, or clears it, and journals the change
/// as `system.machine_run_mode` (with the override it replaced). Setting the mode it already has changes nothing.
pub fn set_machine_run_mode(ctx: &mut Ctx<'_>, worker_id: &str, mode: Option<&str>) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    if let Some(mode) = mode
        && !RUN_MODES.contains(&mode)
    {
        return Err(bad("A run mode is \"bypass\" or \"system\""));
    }
    let previous = owner_run_mode(ctx.view, worker_id);
    let mut modes = ctx
        .view
        .setting(MACHINE_RUN_MODES)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    match mode {
        Some(mode) => {
            modes.insert(worker_id.to_string(), Value::from(mode));
        }
        None => {
            modes.remove(worker_id);
        }
    }
    let mut events = Vec::new();
    if previous != mode {
        events.push(crate::entities::settings::put(MACHINE_RUN_MODES, Value::Object(modes)));
        let mut revs = ctx
            .view
            .setting(MACHINE_RUN_MODE_REVS)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let rev = owner_run_mode_rev(ctx.view, worker_id).unwrap_or(0).saturating_add(1);
        revs.insert(worker_id.to_string(), Value::from(rev));
        events.push(crate::entities::settings::put(
            MACHINE_RUN_MODE_REVS,
            Value::Object(revs),
        ));
        events.push(NewEvent {
            stream: "system".into(),
            event: Event::System(SystemEvent::MachineRunMode(
                kordlet_types::events::system::MachineRunMode {
                    worker_id: worker_id.to_string(),
                    mode: mode.map(str::to_string),
                    previous: previous.map(str::to_string),
                    by: OWNER_ACTOR.to_string(),
                },
            )),
            actor: String::new(),
            cause: None,
            corr: None,
        });
    }
    let worker = ctx
        .view
        .worker(worker_id)
        .map(|w| crate::entities::run::V1Entity::to_v1(&w));
    let effective = match mode {
        Some(mode) => Some(mode),
        None => worker
            .as_ref()
            .and_then(|w| w.get("run_mode"))
            .and_then(Value::as_str)
            .and_then(|r| RUN_MODES.into_iter().find(|m| *m == r)),
    };
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({
        "ok": true, "worker_id": worker_id, "run_mode": effective, "override": mode, "previous": previous,
    }));
    Ok(decision)
}

/// The owner's screen settings per enrolled worker id (SCREEN-GUARD-01): `{"<worker id>": {"idle_threshold_s": n,
/// "lend": {"until_us": i64 | null, "at_us": i64}}}`, set only by [`Cmd::SetMachineScreen`]. An absent
/// `idle_threshold_s` is [`DEFAULT_IDLE_THRESHOLD_S`]; an absent `lend` is not lent, and a `lend` whose `until_us` has
/// passed reads as not lent. Keyed by the enrolled worker id, which its credential binds.
pub const MACHINE_SCREENS: &str = "machine_screens";

/// The owner idle time, in seconds, after which a machine's screen may be used when the owner set none.
pub const DEFAULT_IDLE_THRESHOLD_S: u64 = 600;
/// The idle thresholds the owner may set, in seconds: a minute to a day.
pub const IDLE_THRESHOLD_RANGE_S: std::ops::RangeInclusive<u64> = 60..=86_400;
/// The farthest ahead a lend may end: seven days, in microseconds.
pub const MAX_LEND_US: i64 = 7 * 86_400 * TsUs::SECOND;

/// The job error a worker reports when its screen guard stopped or refused a computer-use session.
pub const SCREEN_UNAVAILABLE: &str = "screen_unavailable";

/// Why a computer-use session may not have the screen, with the words the owner reads (SCREEN-GUARD-01). The worker
/// reports the code; the controller and the apps show the message.
pub const SCREEN_REASONS: [(&str, &str); 4] = [
    ("owner_present", "The owner is using the screen"),
    ("screen_locked", "The screen is locked"),
    ("screen_busy", "Another card is using the screen"),
    (
        "screen_unknown",
        "This machine cannot tell whether the owner is using its screen",
    ),
];

/// The message of a screen reason; `None` for a code that is not one.
pub fn screen_message(reason: &str) -> Option<&'static str> {
    SCREEN_REASONS
        .iter()
        .find(|(code, _)| *code == reason)
        .map(|(_, message)| *message)
}

/// What the owner changes about a machine's screen ([`Cmd::SetMachineScreen`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenChange {
    /// Lend the screen until `until_us` (wall-clock microseconds), or until taken back (`None`).
    Lend { until_us: Option<i64> },
    /// Take a lent screen back.
    TakeBack,
    /// Set the owner idle time after which the screen may be used, or go back to the default (`None`).
    IdleThreshold { seconds: Option<u64> },
}

/// A durable receipt for an owner's screen mutation. Serializing the decision with the receipt makes concurrent
/// retries safe too: a late lend retry must never lend the screen again after the owner has taken it back.
fn set_machine_screen_keyed(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    change: &ScreenChange,
    key: Option<&str>,
) -> Result<Decision, Rejection> {
    let Some(key) = key else {
        return set_machine_screen(ctx, worker_id, change);
    };
    if !kordlet_types::api::common::valid_idempotency_key(key) {
        return Err(bad("An Idempotency-Key of 8–128 plain characters is required"));
    }
    let setting = format!("screen_request:{}", kordlet_types::hash::sha256_hex(key.as_bytes()));
    let request = match change {
        ScreenChange::Lend { until_us } => serde_json::json!({"action": "lend", "until_us": until_us}),
        ScreenChange::TakeBack => serde_json::json!({"action": "take_back"}),
        ScreenChange::IdleThreshold { seconds } => serde_json::json!({"action": "idle_threshold", "seconds": seconds}),
    };
    if let Some(prior) = ctx.view.setting(&setting) {
        if prior.get("worker_id").and_then(Value::as_str) != Some(worker_id) || prior.get("request") != Some(&request) {
            return Err(Rejection::Conflict(
                "This idempotency key was used for another screen change".into(),
            ));
        }
        let mut decision = Decision::events(Vec::new());
        decision.reply = AnyReply::V1(prior.get("answer").cloned().unwrap_or(Value::Null));
        return Ok(decision);
    }
    let mut decision = set_machine_screen(ctx, worker_id, change)?;
    let AnyReply::V1(answer) = &decision.reply else {
        return Err(Rejection::BadRequest("The screen change produced no answer".into()));
    };
    decision.events.push(crate::entities::settings::put(
        &setting,
        serde_json::json!({"worker_id": worker_id, "request": request, "answer": answer}),
    ));
    Ok(decision)
}

/// The owner's screen settings for one worker, as kept in [`MACHINE_SCREENS`] (empty when none).
fn screen_entry(view: &dyn View, worker_id: &str) -> Map<String, Value> {
    view.setting(MACHINE_SCREENS)
        .and_then(|s| s.get(worker_id).and_then(Value::as_object).cloned())
        .unwrap_or_default()
}

/// The lend of a screen entry while it holds at `now`: `Some(Some(until_us))` until a time, `Some(None)` until taken
/// back, `None` when not lent or past its end.
fn active_lend(entry: &Map<String, Value>, now: TsUs) -> Option<Option<i64>> {
    let lend = entry.get("lend")?.as_object()?;
    match lend.get("until_us") {
        None | Some(Value::Null) => Some(None),
        Some(until) => until.as_i64().filter(|u| *u > now.0).map(Some),
    }
}

/// The idle threshold of a screen entry, in seconds.
fn entry_threshold_s(entry: &Map<String, Value>) -> u64 {
    entry
        .get("idle_threshold_s")
        .and_then(Value::as_u64)
        .filter(|s| IDLE_THRESHOLD_RANGE_S.contains(s))
        .unwrap_or(DEFAULT_IDLE_THRESHOLD_S)
}

/// The `screen` object the worker reads for one entry: `{"idle_threshold_s", "lent", "lent_until"}`.
fn screen_answer(entry: &Map<String, Value>, now: TsUs) -> Value {
    let lend = active_lend(entry, now);
    serde_json::json!({
        "idle_threshold_s": entry_threshold_s(entry),
        "lent": lend.is_some(),
        "lent_until": lend.flatten().map(|u| u as f64 / 1e6),
    })
}

/// What the controller tells a worker about its screen (SCREEN-GUARD-01, `GET /api/v2/workers/<id>/screen`, read after
/// each beat): `{"idle_threshold_s": n,
/// "lent": bool, "lent_until": <wall seconds> | null}`. `lent` with `lent_until` null is lent until taken back; a lend
/// whose end has passed answers `lent: false`.
pub fn machine_screen(view: &dyn View, worker_id: &str, now: TsUs) -> Value {
    screen_answer(&screen_entry(view, worker_id), now)
}

/// The owner's lend of a worker's screen while it holds at `now`: `Some(Some(until_us))` until a time, `Some(None)`
/// until taken back, `None` when not lent (or the lend has ended).
pub fn screen_lend(view: &dyn View, worker_id: &str, now: TsUs) -> Option<Option<i64>> {
    active_lend(&screen_entry(view, worker_id), now)
}

/// The owner idle time after which a worker's screen may be used, in seconds.
pub fn screen_threshold_s(view: &dyn View, worker_id: &str) -> u64 {
    entry_threshold_s(&screen_entry(view, worker_id))
}

/// A worker's last screen report (`command::link::SCREEN`) when it is fresh: made by a beat at most
/// `config.fresh_seconds` before `now`, the age after which a worker reads as offline.
pub fn screen_report(view: &dyn View, config: &Config, worker_id: &str, now: TsUs) -> Option<Value> {
    let report = view.volatile(crate::command::link::LINK, worker_id, crate::command::link::SCREEN)?;
    let at = report.get("at").and_then(Value::as_i64)?;
    (at <= now.0 && now.0 - at <= config.fresh_seconds.saturating_mul(TsUs::SECOND)).then_some(report)
}

/// [`Cmd::SetMachineScreen`]: lends the enrolled worker's screen, takes it back or sets its idle threshold, and journals
/// the change as `system.machine_screen`. A lend ends in the future and at most [`MAX_LEND_US`] ahead; a threshold is
/// in [`IDLE_THRESHOLD_RANGE_S`] (or `None`, the default). A change that changes nothing (the same lend again, taking
/// back a screen that is not lent, the threshold it already has) journals nothing. Answers `{ok, worker_id, screen}`,
/// `screen` being [`machine_screen`] after the change.
pub fn set_machine_screen(ctx: &mut Ctx<'_>, worker_id: &str, change: &ScreenChange) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    let now = ctx.now;
    let before = screen_entry(ctx.view, worker_id);
    let mut entry = before.clone();
    let (name, until_us, idle_threshold_s, changed) = match *change {
        ScreenChange::Lend { until_us } => {
            if let Some(until) = until_us
                && (until <= now.0 || until - now.0 > MAX_LEND_US)
            {
                return Err(bad("A lend ends in the future and at most 7 days ahead"));
            }
            let changed = active_lend(&before, now) != Some(until_us);
            if changed {
                entry.insert("lend".into(), serde_json::json!({"until_us": until_us, "at_us": now.0}));
            }
            ("lend", until_us, None, changed)
        }
        ScreenChange::TakeBack => {
            let changed = active_lend(&before, now).is_some();
            entry.remove("lend");
            ("take_back", None, None, changed)
        }
        ScreenChange::IdleThreshold { seconds } => {
            if let Some(seconds) = seconds
                && !IDLE_THRESHOLD_RANGE_S.contains(&seconds)
            {
                return Err(bad("An idle threshold is 60 to 86400 seconds"));
            }
            match seconds {
                Some(seconds) => entry.insert("idle_threshold_s".into(), Value::from(seconds)),
                None => entry.remove("idle_threshold_s"),
            };
            let changed = before.get("idle_threshold_s").and_then(Value::as_u64) != seconds;
            ("idle_threshold", None, seconds, changed)
        }
    };
    let mut events = Vec::new();
    if changed {
        let mut screens = ctx
            .view
            .setting(MACHINE_SCREENS)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if entry.is_empty() {
            screens.remove(worker_id);
        } else {
            screens.insert(worker_id.to_string(), Value::Object(entry.clone()));
        }
        events.push(crate::entities::settings::put(MACHINE_SCREENS, Value::Object(screens)));
        events.push(NewEvent {
            stream: "system".into(),
            event: Event::System(SystemEvent::MachineScreen(
                kordlet_types::events::system::MachineScreen {
                    worker_id: worker_id.to_string(),
                    change: name.to_string(),
                    until_us,
                    idle_threshold_s,
                    by: OWNER_ACTOR.to_string(),
                },
            )),
            actor: String::new(),
            cause: None,
            corr: None,
        });
    } else {
        entry = before;
    }
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({
        "ok": true, "worker_id": worker_id, "screen": screen_answer(&entry, now),
    }));
    Ok(decision)
}

// --- COMPUTER-USE-REQUEST-01: the apps agents may drive on a machine, and settling a step's request -------------------

/// The owner's per-machine app allow-list (COMPUTER-USE-REQUEST-01): `{"<worker id>": ["Safari", "com.apple.Notes",
/// ...]}`, set only by [`Cmd::SetMachineApps`] (and an app approval accepted with "allow on this machine"). An app on a
/// machine's list needs no approval there for any card.
pub const MACHINE_APPS: &str = "machine_apps";

/// The job error a worker reports when it could not settle a step's computer-use request before anything started
/// (`result.data.failure.reason`: `apps_pending`, `app_declined` or `cannot_settle`, with `names`).
pub const COMPUTER_USE_UNSETTLED: &str = "computer_use_unsettled";

/// What the owner changes about a machine's app allow-list ([`Cmd::SetMachineApps`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppsChange {
    /// Adds apps that are not on the list yet.
    Add(Vec<String>),
    /// Removes apps from the list.
    Remove(Vec<String>),
    /// Replaces the whole list.
    Set(Vec<String>),
}

impl AppsChange {
    fn name(&self) -> &'static str {
        match self {
            AppsChange::Add(_) => "add",
            AppsChange::Remove(_) => "remove",
            AppsChange::Set(_) => "set",
        }
    }

    fn apps(&self) -> &[String] {
        match self {
            AppsChange::Add(a) | AppsChange::Remove(a) | AppsChange::Set(a) => a,
        }
    }
}

/// The app allow-list of one enrolled worker's machine ([`MACHINE_APPS`]); empty when the owner set none.
pub fn machine_apps(view: &dyn View, worker_id: &str) -> Vec<String> {
    view.setting(MACHINE_APPS)
        .and_then(|s| s.get(worker_id).and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// [`Cmd::SetMachineApps`]: adds apps to the enrolled worker's allow-list, removes them or sets the whole list, and
/// journals the change as `system.machine_apps` only when the list changed. Every app is a name or bundle id
/// ([`kordlet_types::link::valid_app`]); the list holds at most [`kordlet_types::link::MAX_ALLOWED_APPS`], without
/// duplicates ([`kordlet_types::link::app_matches`]). Answers `{ok, worker_id, apps}`.
pub fn set_machine_apps(ctx: &mut Ctx<'_>, worker_id: &str, change: &AppsChange) -> Result<Decision, Rejection> {
    use kordlet_types::link::{MAX_ALLOWED_APPS, MAX_APP_CHARS, app_matches, valid_app};
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    if change.apps().iter().any(|a| !valid_app(a)) {
        return Err(Rejection::BadRequest(format!(
            "An app is a macOS app name or bundle id of 1 to {MAX_APP_CHARS} characters, without * or control characters"
        )));
    }
    let named: Vec<String> = change.apps().iter().map(|a| a.trim().to_string()).collect();
    let before = machine_apps(ctx.view, worker_id);
    let mut after: Vec<String> = match change {
        AppsChange::Add(_) => before.clone(),
        AppsChange::Remove(_) => before
            .iter()
            .filter(|a| !named.iter().any(|n| app_matches(a, n)))
            .cloned()
            .collect(),
        AppsChange::Set(_) => Vec::new(),
    };
    if !matches!(change, AppsChange::Remove(_)) {
        for app in &named {
            if !after.iter().any(|a| app_matches(a, app)) {
                after.push(app.clone());
            }
        }
    }
    if after.len() > MAX_ALLOWED_APPS {
        return Err(Rejection::BadRequest(format!(
            "A machine allows at most {MAX_ALLOWED_APPS} apps"
        )));
    }
    let mut events = Vec::new();
    if after != before {
        let mut all = ctx
            .view
            .setting(MACHINE_APPS)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if after.is_empty() {
            all.remove(worker_id);
        } else {
            all.insert(worker_id.to_string(), serde_json::json!(after));
        }
        events.push(crate::entities::settings::put(MACHINE_APPS, Value::Object(all)));
        events.push(NewEvent {
            stream: "system".into(),
            event: Event::System(SystemEvent::MachineApps(kordlet_types::events::system::MachineApps {
                worker_id: worker_id.to_string(),
                change: change.name().to_string(),
                apps: named,
                by: OWNER_ACTOR.to_string(),
            })),
            actor: String::new(),
            cause: None,
            corr: None,
        });
    }
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "worker_id": worker_id, "apps": after}));
    Ok(decision)
}

/// A durable receipt for an owner's allow-list change, as [`set_machine_screen_keyed`] keeps one: the same key again
/// answers the first answer without applying the change again; the key used for another change is a conflict.
fn set_machine_apps_keyed(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    change: &AppsChange,
    key: Option<&str>,
) -> Result<Decision, Rejection> {
    let Some(key) = key else {
        return set_machine_apps(ctx, worker_id, change);
    };
    if !kordlet_types::api::common::valid_idempotency_key(key) {
        return Err(bad("An Idempotency-Key of 8–128 plain characters is required"));
    }
    let setting = format!("apps_request:{}", kordlet_types::hash::sha256_hex(key.as_bytes()));
    let request = serde_json::json!({"action": change.name(), "apps": change.apps()});
    if let Some(prior) = ctx.view.setting(&setting) {
        if prior.get("worker_id").and_then(Value::as_str) != Some(worker_id) || prior.get("request") != Some(&request) {
            return Err(Rejection::Conflict(
                "This idempotency key was used for another app change".into(),
            ));
        }
        return Ok(Decision::reply(AnyReply::V1(
            prior.get("answer").cloned().unwrap_or(Value::Null),
        )));
    }
    let mut decision = set_machine_apps(ctx, worker_id, change)?;
    let AnyReply::V1(answer) = &decision.reply else {
        return Err(Rejection::BadRequest("The app change produced no answer".into()));
    };
    decision.events.push(crate::entities::settings::put(
        &setting,
        serde_json::json!({"worker_id": worker_id, "request": request, "answer": answer}),
    ));
    Ok(decision)
}

/// [`Cmd::DecideComputerUseApp`]: the owner decides an app approval (`computer_use_app`) as on the approvals inbox
/// and, when accepting with `allow_on_machine`, adds the app to that machine's allow-list in the same decision.
/// Answers `{id, status, apps}`, `apps` being the machine's allow-list after the decision.
pub fn decide_computer_use_app(
    ctx: &mut Ctx<'_>,
    approval_id: &str,
    accepted: bool,
    allow_on_machine: bool,
    channel: crate::approval::Channel,
) -> Result<Decision, Rejection> {
    use crate::command::approval;
    let doc = ctx
        .view
        .entity(crate::entities::approval::KIND, approval_id)
        .ok_or(Rejection::NotFound)?;
    if doc.get("kind").and_then(Value::as_str) != Some(crate::board::card::COMPUTER_USE_APP_APPROVAL) {
        return Err(bad("This approval is not an app approval"));
    }
    let params = doc
        .get("payload")
        .and_then(|p| p.get("params"))
        .cloned()
        .unwrap_or(Value::Null);
    let worker_id = params
        .get("worker_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let app = params
        .get("app")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let decided = approval::handle(
        ctx,
        approval::Cmd::Decide {
            id: approval_id.to_string(),
            accepted,
            principal: crate::approval::Principal::Owner(channel),
            assertion: None,
        },
    )?;
    let status = match &decided.reply {
        AnyReply::Approval(approval::Reply::Decided { status, .. }) => status.clone(),
        _ => return Err(Rejection::BadRequest("The decision produced no answer".into())),
    };
    let mut decision = Decision::events(decided.events);
    let apps = if accepted && allow_on_machine {
        let added = on_top(ctx, &decision.events, |c| {
            set_machine_apps(c, &worker_id, &AppsChange::Add(vec![app.clone()]))
        })?;
        decision.events.extend(added.events);
        match added.reply {
            AnyReply::V1(answer) => answer.get("apps").cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    } else {
        serde_json::json!(machine_apps(ctx.view, &worker_id))
    };
    decision.reply = AnyReply::V1(serde_json::json!({"id": approval_id, "status": status, "apps": apps}));
    Ok(decision)
}

/// [`Cmd::SettleComputerUse`]: what the machine that claimed `job_id` may use for its computer-use request, settled
/// before anything starts. Each listed app is `allowed` (on the machine's allow-list), `approved` (the owner accepted
/// it for this card on this machine), `declined` (the owner's latest decision declined it), `pending` (an approval
/// waits), or gets a new app approval (`computer_use_app`, T2) and is `pending`. Answers `{"status": "settled" |
/// "waiting" | "declined", "request": {"level", "apps", "sites"}, "apps": [{"app", "state", "approval_id"}],
/// "allow_list": [...]}`: `declined` wins over `waiting`; a step without a request is `settled` with level none.
pub fn settle_computer_use(ctx: &mut Ctx<'_>, worker_id: &str, job_id: &str) -> Result<Decision, Rejection> {
    use crate::command::approval;
    use kordlet_types::link::{ComputerUseRequest, app_matches};
    let step = ctx.view.step(job_id).ok_or(Rejection::NotFound)?.to_v1();
    if step.get("status").and_then(Value::as_str) != Some("running")
        || step.get("worker_id").and_then(Value::as_str) != Some(worker_id)
    {
        return Err(Rejection::Conflict("The step is not running on this worker".into()));
    }
    let allow_list = machine_apps(ctx.view, worker_id);
    let Some(request) = ComputerUseRequest::of_step(&step) else {
        return Ok(Decision::reply(AnyReply::V1(serde_json::json!({
            "status": "settled", "request": ComputerUseRequest::none().to_json(), "apps": [], "allow_list": allow_list,
        }))));
    };
    let run_id = step
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let run = ctx.view.run(&run_id).map(|r| r.to_v1()).unwrap_or(Value::Null);
    let card_id = run
        .get("card_id")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .unwrap_or(&run_id)
        .to_string();
    let title = ctx
        .view
        .card(&card_id)
        .map(|c| c.to_v1())
        .and_then(|c| c.get("title").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| card_id.clone());
    let machine = crate::failure_routing::machine_label(ctx.view, worker_id);
    let mut events: Vec<NewEvent> = Vec::new();
    let mut apps = Vec::new();
    let (mut waiting, mut declined) = (false, false);
    for app in &request.apps {
        let (state, approval_id) = if allow_list.iter().any(|a| app_matches(a, app)) {
            ("allowed".to_string(), None)
        } else {
            let known = on_top(ctx, &events, |c| {
                crate::board::card::app_approval_state(c.view, &card_id, worker_id, app)
            });
            match known {
                Some((state, id)) => (state, Some(id)),
                None => {
                    let args =
                        crate::board::card::app_approval_args(&card_id, &title, worker_id, &machine, app, job_id);
                    let asked = on_top(ctx, &events, |c| {
                        approval::handle(c, approval::Cmd::Request(Box::new(args)))
                    })?;
                    let id = match &asked.reply {
                        AnyReply::Approval(approval::Reply::Requested { id, .. }) => id.clone(),
                        _ => return Err(Rejection::BadRequest("The app approval produced no answer".into())),
                    };
                    events.extend(asked.events);
                    ("pending".to_string(), Some(id))
                }
            }
        };
        waiting |= state == "pending";
        declined |= state == "declined";
        apps.push(serde_json::json!({"app": app, "state": state, "approval_id": approval_id}));
    }
    let status = if declined {
        "declined"
    } else if waiting {
        "waiting"
    } else {
        "settled"
    };
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({
        "status": status, "request": request.to_json(), "apps": apps, "allow_list": allow_list,
    }));
    Ok(decision)
}

/// A mark on a replicate of a replay attempt ([`Cmd::RecordReplayGate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMark {
    /// The replicate's session took its first model turn: replicates start in order, one at a time, and none once an
    /// oracle of the attempt is out.
    Started,
    /// The replicate's session ended: it takes no more model turns.
    Ended,
    /// Its workspace was destroyed (and its session ended).
    Destroyed,
    /// Its oracle was given out: only once, and only after [`GateMark::Destroyed`].
    Released,
}

/// The run kind of an archive import; its one step has stage `archive`.
pub const ARCHIVE_RUN_KIND: &str = "archive_import";
/// The most sessions one archive step may summarise.
pub const ARCHIVE_MAX_BUDGET: u64 = 500;

/// The settings `Cmd::PollerSetting` may write: v1's `hub_intake:status`, `session_history:status` and
/// `session_history:cursor`.
pub const POLLER_SETTINGS: [&str; 3] = ["hub_intake:status", "session_history:status", "session_history:cursor"];

/// v1's controller version (`controller.py:172`), written on every start.
pub const V1_CONTROLLER_VERSION: &str = "0.1.0";

/// Replies of the `system` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    match cmd {
        Cmd::Tick => {
            let mut events = crate::expiry::recover(ctx);
            let rehomed = on_top(ctx, &events, crate::sched::fallback::rehome_unserved);
            events.extend(rehomed);
            let board = on_top(ctx, &events, crate::board::tick::tick);
            let mut decision = Decision::events(events);
            decision.merge(board);
            // `WorkflowTemplates`: a template run whose phase approval was decided without its reaction resumes here.
            let resumed = on_top(ctx, &decision.events, crate::workflow::engine::sweep);
            decision.events.extend(resumed);
            // A model call that waited past its deadline is failed, so it never runs late or holds the queue.
            let expired = on_top(ctx, &decision.events, crate::model_call::expire);
            decision.events.extend(expired);
            // `Slots`: every ready step the scheduler leaves waiting keeps why on the step, written when it changes.
            if ctx.flags.on(kordlet_types::Flag::Slots) {
                let explained = on_top(ctx, &decision.events, |c| {
                    let (_, explains) = crate::sched::lanes::schedule(
                        c.view,
                        c.now,
                        c.config,
                        c.flags,
                        &crate::sched::lanes::Policy::default(),
                    );
                    crate::sched::lanes::explain_events(c.view, &explains, c.now)
                });
                decision.events.extend(explained);
            }
            Ok(decision)
        }
        Cmd::Started { last_alive } => {
            let mut decision = started_with(ctx, crate::projects::initialize);
            // `RestartGrace`: leases live at the shutdown are extended by the downtime, capped.
            if ctx.flags.on(kordlet_types::Flag::RestartGrace)
                && let Some(alive) = last_alive
            {
                decision
                    .leases
                    .extend(crate::expiry::restart_grace(ctx.view, ctx.config, ctx.now, alive));
            }
            Ok(decision)
        }
        Cmd::Record { events } => {
            if let Some(other) = events
                .iter()
                .find(|e| !matches!(e.event, Event::Eval(_) | Event::Memory(_) | Event::Release(_)))
            {
                return Err(Rejection::BadRequest(format!(
                    "Record accepts eval, memory and release events only, not {}",
                    other.event.kind_name()
                )));
            }
            Ok(Decision::events(events))
        }
        Cmd::ImportHistory { body } => crate::session_history::import(ctx, &body),
        Cmd::ImportHub { body } => crate::hub_intake::import(ctx, &body),
        Cmd::PollerSetting { key, data } => {
            // IDEAS-01: `idea_pr:<draft id>` is the controller's own reading of an idea's open pull request; it moves
            // the idea (and its finish card) and stores no setting.
            if let Some(draft_id) = key.strip_prefix(crate::idea_finish::OBSERVATION_PREFIX) {
                return crate::idea_finish::observe(ctx, draft_id, &data);
            }
            // `github:<project>` is the branch list the controller's own forge read stored, in the shape of a
            // worker's observation (`board::card::branches` checks it again before it uses it).
            if !POLLER_SETTINGS.contains(&key.as_str()) && !key.starts_with("github:") {
                return Err(Rejection::BadRequest(format!("{key} is not a poller setting")));
            }
            let mut events = vec![crate::entities::settings::put(&key, data.clone())];
            if key == "hub_intake:status" {
                // v1 `HubIntake._record_status` records `hub_intake.<availability>` when the status changes
                // (`swarmhub/hub_intake.py:174-175`).
                let seen = |status: &Value, field: &str| status.get(field).cloned().unwrap_or(Value::Null);
                let previous = ctx.view.setting(&key).unwrap_or(Value::Null);
                if (seen(&data, "availability"), seen(&data, "reason"))
                    != (seen(&previous, "availability"), seen(&previous, "reason"))
                    && let Some(availability) = data.get("availability").and_then(Value::as_str)
                {
                    let mut fields = Map::new();
                    fields.insert("reason".to_string(), seen(&data, "reason"));
                    events.extend(v1_event(&format!("hub_intake.{availability}"), fields, None));
                }
            }
            Ok(Decision::events(events))
        }
        Cmd::QueueArchive { body } => queue_archive(ctx, &body),
        Cmd::QueueReplay { body } => queue_replay(ctx, &body),
        Cmd::RecordReplaySpend {
            step_id,
            attempt,
            account,
        } => record_replay_spend(ctx, &step_id, attempt, &account),
        Cmd::RecordReplayGate {
            step_id,
            attempt,
            replicate,
            mark,
        } => record_replay_gate(ctx, &step_id, attempt, replicate, mark),
        Cmd::SetReplayOwnerUid { worker_id, uid } => set_replay_owner_uid(ctx, &worker_id, uid),
        Cmd::SetMachineRunMode { worker_id, mode } => set_machine_run_mode(ctx, &worker_id, mode.as_deref()),
        Cmd::SetMachineScreen { worker_id, change, key } => {
            set_machine_screen_keyed(ctx, &worker_id, &change, key.as_deref())
        }
        Cmd::RequestComputerUseCheck { worker_id } => request_computer_use_check(ctx, &worker_id),
        Cmd::SetMachineApps { worker_id, change, key } => {
            set_machine_apps_keyed(ctx, &worker_id, &change, key.as_deref())
        }
        Cmd::DecideComputerUseApp {
            approval_id,
            accepted,
            allow_on_machine,
            channel,
        } => decide_computer_use_app(ctx, &approval_id, accepted, allow_on_machine, channel),
        Cmd::SettleComputerUse { worker_id, job_id } => settle_computer_use(ctx, &worker_id, &job_id),
        Cmd::PinReceiptKey { key } => pin_receipt_key(ctx, &key),
        Cmd::FileSourceCard { body } => file_source_card(ctx, &body),
        Cmd::QueueModelCall { body } => crate::model_call::queue(ctx, &body),
    }
}

fn bad(text: &str) -> Rejection {
    Rejection::BadRequest(text.to_string())
}

/// The providers that may summarise a project's archived sessions, and whether the owner set them: the project's
/// `archive_privacy` list when it names one (exactly that list: an empty one allows no provider, and an entry that
/// is not a provider name refuses the import rather than being skipped), otherwise the providers that ran its work
/// (the harnesses of its open runs' steps and its configured harness), never more than the harnesses it allows.
pub fn archive_privacy(view: &dyn View, project_id: &str, policy: &Value) -> Result<(Vec<String>, bool), Rejection> {
    if let Some(list) = policy.get("archive_privacy") {
        let names: Option<Vec<String>> = list.as_array().and_then(|l| {
            l.iter()
                .map(|v| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string))
                .collect()
        });
        return names
            .map(|n| (n, true))
            .ok_or_else(|| bad("The project's archive_privacy must be a list of provider names"));
    }
    let allowed = crate::plan::allowed_harnesses(policy);
    let mut ran: Vec<String> = Vec::new();
    let mut add = |h: &str| {
        if !h.is_empty() && allowed.iter().any(|a| a == h) && !ran.iter().any(|r| r == h) {
            ran.push(h.to_string());
        }
    };
    for key in ["harness", "brain_harness"] {
        add(policy.get(key).and_then(Value::as_str).unwrap_or_default());
    }
    for run in view.nonterminal_runs() {
        let doc = crate::entities::run::V1Entity::to_v1(&run);
        if doc.get("project").and_then(Value::as_str) != Some(project_id) {
            continue;
        }
        for step in view.steps_of_run(doc.get("id").and_then(Value::as_str).unwrap_or_default()) {
            let s = crate::entities::run::V1Entity::to_v1(&step);
            add(s.get("harness").and_then(Value::as_str).unwrap_or_default());
        }
    }
    Ok((ran, false))
}

/// [`Cmd::QueueArchive`]: one run of kind [`ARCHIVE_RUN_KIND`] with one queued `archive` step per project, pinned to
/// the machine (`requirements.machines`) in the `background` lane, carrying `archive: {since, budget, privacy}`. The
/// machine defaults to the one machine whose worker reports the private reader; the projects to those a worker on
/// that machine is enrolled for. A project that already has an archive step queued or running there is left alone.
/// Nothing of the archive is read here: the step is only the schedule.
pub fn queue_archive(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    use crate::entities::run::V1Entity;
    if body
        .keys()
        // `known` is set by the API route from memory (the sessions already imported), never by the caller.
        .any(|k| !matches!(k.as_str(), "machine" | "project" | "since" | "budget" | "known"))
    {
        return Err(bad("An archive import takes machine, project, since and budget only"));
    }
    let workers: Vec<Value> = ctx.view.workers().iter().map(V1Entity::to_v1).collect();
    let field = |w: &Value, k: &str| w.get(k).cloned().unwrap_or(Value::Null);
    let machine = match body.get("machine") {
        Some(Value::String(m)) if crate::session_history::is_node(m) => m.clone(),
        Some(Value::Null) | None => {
            let mut hosts: Vec<String> = workers
                .iter()
                .filter(|w| field(w, "private_history") == Value::Bool(true))
                .filter_map(|w| w.get("machine").and_then(Value::as_str).map(str::to_string))
                .collect();
            hosts.sort();
            hosts.dedup();
            match hosts.as_slice() {
                [one] => one.clone(),
                [] => {
                    return Err(bad(
                        "No registered worker reports the private archive reader; name its machine with --machine",
                    ));
                }
                _ => {
                    return Err(bad(
                        "Several machines host a private archive reader; name one with --machine",
                    ));
                }
            }
        }
        Some(_) => return Err(bad("Invalid machine")),
    };
    let since = match body.get("since") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(t))
            if (10..=40).contains(&t.len())
                && t.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                && t.as_bytes()[4] == b'-'
                && !t.chars().any(char::is_control) =>
        {
            json_str(t)
        }
        Some(_) => return Err(bad("since must be a date such as 2026-11-01")),
    };
    let budget = match body.get("budget") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => match v.as_u64().filter(|b| (1..=ARCHIVE_MAX_BUDGET).contains(b)) {
            Some(b) => Value::from(b),
            None => return Err(bad("budget must be a number of sessions from 1 to 500")),
        },
    };
    let on_machine: Vec<&Value> = workers
        .iter()
        .filter(|w| w.get("machine").and_then(Value::as_str) == Some(machine.as_str()))
        .collect();
    let enrolled = |p: &str| {
        on_machine.iter().any(|w| {
            w.get("projects")
                .and_then(Value::as_array)
                .is_some_and(|ps| ps.iter().any(|x| x.as_str() == Some(p)))
        })
    };
    let projects: Vec<String> = match body.get("project") {
        Some(Value::String(p)) => {
            crate::pipeline::project_policy(ctx.view, ctx.config, p)?;
            vec![p.clone()]
        }
        None | Some(Value::Null) => {
            let mut all: Vec<String> = on_machine
                .iter()
                .flat_map(|w| w.get("projects").and_then(Value::as_array).cloned().unwrap_or_default())
                .filter_map(|p| p.as_str().map(str::to_string))
                .filter(|p| crate::pipeline::project_policy(ctx.view, ctx.config, p).is_ok())
                .collect();
            all.sort();
            all.dedup();
            all
        }
        Some(_) => return Err(bad("Invalid project")),
    };
    if projects.is_empty() {
        return Err(bad("No worker on that machine is enrolled for a configured project"));
    }
    let busy = |p: &str| {
        ctx.view
            .queued_steps()
            .into_iter()
            .chain(ctx.view.running_steps())
            .map(|s| s.to_v1())
            .any(|s| {
                s.get("stage").and_then(Value::as_str) == Some("archive")
                    && s.get("project").and_then(Value::as_str) == Some(p)
                    && s.pointer("/requirements/machines/0").and_then(Value::as_str) == Some(machine.as_str())
            })
    };
    let now = crate::lease::v1_now(ctx.now);
    let mut events = Vec::new();
    let mut queued = Vec::new();
    let mut skipped = Vec::new();
    for project in projects {
        if busy(&project) {
            skipped.push(Value::String(project));
            continue;
        }
        if !enrolled(&project) {
            return Err(bad("No worker on that machine is enrolled for that project"));
        }
        let policy = crate::pipeline::project_policy(ctx.view, ctx.config, &project)?;
        let (privacy, privacy_explicit) = archive_privacy(ctx.view, &project, &policy)?;
        let run_id = crate::pipeline::uid(ctx, "run");
        let job_id = crate::pipeline::uid(ctx, "job");
        let summary = format!("Archive import queued on {machine}");
        let run = serde_json::json!({"id": run_id, "project": project, "kind": ARCHIVE_RUN_KIND,
            "execution_mode": ARCHIVE_RUN_KIND, "status": "running", "idea": "Import archived conversations",
            "cycle": 0, "base_commit": null, "terminal_permissions": {"merge": false, "deploy": false},
            "completion_action": "verify", "summary": summary, "created_at": now, "updated_at": now});
        let step = serde_json::json!({"id": job_id, "run_id": run_id, "project": project, "stage": "archive",
            "title": "Import archived conversations", "prompt": "Import archived conversations",
            "harness": null, "requested_harness": null, "status": "queued", "depends_on": [], "result": {},
            "attempt": 0, "max_attempts": 1, "worker_id": null, "lease_token": null, "lease_until": null,
            "created_at": now, "cycle": 0, "limits": {"timeout_s": 3600},
            "requirements": {"machines": [machine], "lane": "background"},
            "archive": {"machine": machine, "since": since, "budget": budget, "privacy": privacy,
                "privacy_explicit": privacy_explicit, "known": known_sessions(body, &project)}});
        events.push(crate::view::fields_set(
            crate::entities::run::KIND,
            &run_id,
            run.as_object().cloned().unwrap_or_default(),
            vec![],
        ));
        events.push(crate::view::fields_set(
            crate::entities::step::KIND,
            &job_id,
            step.as_object().cloned().unwrap_or_default(),
            vec![],
        ));
        let mut data = Map::new();
        data.insert("job_id".into(), Value::String(job_id.clone()));
        data.insert("stage".into(), Value::from("archive"));
        data.insert("title".into(), Value::from("Import archived conversations"));
        events.extend(v1_event("job.queued", data, Some(&run_id)));
        queued.push(serde_json::json!({"project": project, "run_id": run_id, "job_id": job_id}));
    }
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "machine": machine, "queued": queued,
        "already_queued": skipped}));
    Ok(decision)
}

/// The run kind of a candidate replay (P7-03, P7-04); its one step has stage
/// [`crate::entities::step::REPLAY_STAGE`].
pub const REPLAY_RUN_KIND: &str = "candidate_replay";
/// The most replicates one replay step runs.
pub const REPLAY_MAX_REPLICATES: u64 = 5;
/// The longest a replay step may take, in seconds: its replicates' sessions and the verifier lane's checks.
pub const REPLAY_TIMEOUT_S: u64 = 4 * 3_600;

fn text_field(v: &Value, key: &str, max: usize) -> Result<String, Rejection> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control))
        .map(str::to_string)
        .ok_or_else(|| Rejection::BadRequest(format!("The replay's {key} is missing or not text")))
}

/// The actor the eval role's commands are journaled under; only it may queue a replay (`crate::engine` refuses
/// [`Cmd::QueueReplay`] from any other actor).
pub const EVAL_ACTOR: &str = "eval";
/// The actor the controller's custody sessions journal their spending under; only it may record a replay's spend
/// (`crate::engine` refuses [`Cmd::RecordReplaySpend`] from any other actor).
pub const CUSTODY_ACTOR: &str = "custody";
/// The most replay steps queued or running at once for one project.
pub const REPLAY_MAX_PER_PROJECT: usize = 16;
/// The most replay steps queued or running at once in all.
pub const REPLAY_MAX_TOTAL: usize = 64;
/// The field of a replay step that holds what its custody sessions spent, per attempt
/// ([`Cmd::RecordReplaySpend`]).
pub const CUSTODY_SPEND_FIELD: &str = "custody_spend";
/// The largest spend account one record carries, in bytes.
pub const CUSTODY_SPEND_MAX: usize = 4096;

/// A replay's hidden case, as the eval role sends it and the controller keeps it apart from the step (with the
/// oracle): `{case_id, card_id, base_commit, accepted_commit, brief, base_time_us}`, each checked, nothing else kept.
pub fn replay_case(case: &Value) -> Result<Value, Rejection> {
    if !case.is_object() {
        return Err(bad("A replay carries its case"));
    }
    Ok(serde_json::json!({
        "case_id": text_field(case, "case_id", 200)?,
        "card_id": text_field(case, "card_id", 200)?,
        "base_commit": text_field(case, "base_commit", 64)?,
        "accepted_commit": text_field(case, "accepted_commit", 64)?,
        "brief": case.get("brief").and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 64 * 1024 && !s.contains('\0'))
            .ok_or_else(|| bad("The replay's brief is missing or not text"))?,
        "base_time_us": case.get("base_time_us").and_then(Value::as_i64)
            .ok_or_else(|| bad("The case's base_time_us is missing"))?,
    }))
}

/// Whether a replay of `project` may be queued now: custody is isolated, the project is enrolled, and fewer than
/// [`REPLAY_MAX_PER_PROJECT`] replays of it and [`REPLAY_MAX_TOTAL`] in all are queued or running. The controller asks
/// this before it stores a replay's hidden material, and [`queue_replay`] asks it again in the writer.
pub fn replay_admits(view: &dyn View, config: &Config, project: &str) -> Result<(), Rejection> {
    if !crate::sched::eligible::custody_isolated(view) {
        return Err(Rejection::Forbidden(
            "Replays are queued only while custody is isolated".into(),
        ));
    }
    crate::pipeline::project_policy(view, config, project)?;
    let replays: Vec<Value> = view
        .queued_steps()
        .into_iter()
        .chain(view.running_steps())
        .filter(|s| s.stage() == crate::entities::step::REPLAY_STAGE)
        .map(|s| crate::entities::run::V1Entity::to_v1(&s))
        .collect();
    let of_project = replays
        .iter()
        .filter(|s| s.get("project").and_then(Value::as_str) == Some(project))
        .count();
    if replays.len() >= REPLAY_MAX_TOTAL || of_project >= REPLAY_MAX_PER_PROJECT {
        return Err(Rejection::Conflict(
            "As many replays are queued as may be; wait for some to finish".into(),
        ));
    }
    Ok(())
}

/// [`Cmd::QueueReplay`]: the eval role queues one candidate replay (`kordlet_eval::replay::runner::replay` run on a
/// worker) as a run of kind [`REPLAY_RUN_KIND`] with one queued step of stage `replay` in the `background` lane, one
/// attempt, on `project`. `body` is:
///
/// - `hidden_sha256`: the controller's content-store blob of the replay's hidden material (the case of
///   [`replay_case`] and the oracle), which the controller keeps apart from the step and gives only to the worker that
///   holds the attempt's lease (`kordlet_controller::admin_sock`). The step names the blob, never its content: no case
///   id, card, brief or accepted commit reaches the step, the board, the timeline or the v1 mirror;
/// - `kit_hash`, `replicates` (1 to [`REPLAY_MAX_REPLICATES`]);
/// - `model`: `{wire: "anthropic" | "openai", model, max_tokens, turn_timeout_s}`, what the session asks for;
/// - `terms`: `{provider, models, spend_cap_usd}`, the lease the controller opens the attempt's custody session with
///   (`replay_terms`, read by `kordlet_controller::fx_sessions`);
/// - `route`: optional; `codex-login` runs the replay on an allowlisted worker's own harness login instead
///   ([`queue_login_replay`]: `model` is `{harness, model, effort}`, no `terms`);
/// - `session_kit`: the kit the arm's session runs on ([`session_kit`]), named by the controller, null for the builtin;
/// - `idempotency_key`: optional, the eval role's name for this replay ([`replay_idem_key`]). A replay queued under a
///   key answers that replay's step again (`new` false), whatever else the request says and before the caps are
///   checked: an answer the eval role lost (its call gave up before the writer answered) never queues the replay
///   twice. The key is kept as a receipt in [`REPLAY_SUBMISSIONS`].
///
/// Only while custody is isolated (`crate::sched::eligible::custody_isolated`), and at most
/// [`REPLAY_MAX_PER_PROJECT`] replays of a project and [`REPLAY_MAX_TOTAL`] in all queued or running. The step carries
/// `replay_job` (the kit, the replicates, the model, the blob) and `replay_terms`; it is offered only as
/// `crate::sched::eligible::replay_allows` says. Nothing is run here: the step is only the schedule. Answers
/// `{"ok": true, "run_id", "job_id", "new"}`.
pub fn queue_replay(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    if body.keys().any(|k| {
        !matches!(
            k.as_str(),
            "project"
                | "hidden_sha256"
                | "kit_hash"
                | "replicates"
                | "model"
                | "terms"
                | "idempotency_key"
                | "route"
                | "session_kit"
        )
    }) {
        return Err(bad(
            "A replay takes project, hidden_sha256, kit_hash, replicates, model, terms, route, session_kit and \
             idempotency_key only",
        ));
    }
    let idem = match body.get("idempotency_key") {
        None | Some(Value::Null) => None,
        Some(key) => Some(replay_idem_key(key)?),
    };
    if let Some(prior) = idem.as_deref().and_then(|k| queued_replay(ctx.view, k)) {
        return Ok(Decision::reply(AnyReply::V1(prior)));
    }
    let project = body
        .get("project")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("A replay names its project"))?
        .to_string();
    replay_admits(ctx.view, ctx.config, &project)?;
    let hidden = body
        .get("hidden_sha256")
        .and_then(Value::as_str)
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .ok_or_else(|| bad("A replay names its hidden material's blob"))?
        .to_string();
    let kit_hash = text_field(&Value::Object(body.clone()), "kit_hash", 128)?;
    let replicates = body
        .get("replicates")
        .and_then(Value::as_u64)
        .filter(|r| (1..=REPLAY_MAX_REPLICATES).contains(r))
        .ok_or_else(|| bad("replicates must be a number from 1 to 5"))?;
    let model = body
        .get("model")
        .filter(|m| m.is_object())
        .ok_or_else(|| bad("A replay names its model"))?;
    let login = match body.get("route") {
        None | Some(Value::Null) => false,
        Some(Value::String(r)) if r == kordlet_types::model_call::LOGIN_REPLAY_ROUTE => true,
        Some(_) => return Err(bad("A replay's route is codex-login, or none for a custody-leased key")),
    };
    let session_kit = session_kit(body.get("session_kit"))?;
    if login {
        return queue_login_replay(
            ctx,
            body,
            project,
            hidden,
            kit_hash,
            replicates,
            model,
            session_kit,
            idem,
        );
    }
    let wire = text_field(model, "wire", 16)?;
    if !matches!(wire.as_str(), "anthropic" | "openai") {
        return Err(bad("The model's wire is anthropic or openai"));
    }
    let model = serde_json::json!({
        "wire": wire,
        "model": text_field(model, "model", 200)?,
        "max_tokens": model.get("max_tokens").and_then(Value::as_u64).filter(|n| (1..=65_536).contains(n))
            .ok_or_else(|| bad("The model's max_tokens is 1 to 65536"))?,
        "turn_timeout_s": model.get("turn_timeout_s").and_then(Value::as_u64).filter(|n| (10..=3_600).contains(n))
            .ok_or_else(|| bad("The model's turn_timeout_s is 10 to 3600"))?,
    });
    let terms = body
        .get("terms")
        .filter(|t| t.is_object())
        .ok_or_else(|| bad("A replay carries its lease terms"))?;
    let models: Vec<String> = terms
        .get("models")
        .and_then(Value::as_array)
        .and_then(|m| {
            m.iter()
                .map(|x| x.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .filter(|m| !m.is_empty() && m.len() <= 16)
        .ok_or_else(|| bad("The terms' models are a list of model names"))?;
    let cap = terms
        .get("spend_cap_usd")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0 && *c <= 1_000.0)
        .ok_or_else(|| bad("The terms' spend_cap_usd is 0 to 1000 dollars"))?;
    let terms = serde_json::json!({"provider": text_field(terms, "provider", 64)?, "models": models,
        "spend_cap_usd": cap});
    let job = serde_json::json!({"hidden_sha256": hidden, "kit_hash": kit_hash, "replicates": replicates,
        "model": model, "session_kit": session_kit});
    Ok(replay_decision(ctx, body, &project, job, Some(terms), Vec::new(), idem))
}

/// The most layers above the builtin a replay's session kit names.
pub const SESSION_KIT_LAYERS: usize = 4;

/// A replay's session kit as the controller named it (`kordlet_controller::admin_sock`): `{hash, layers: [[n,
/// variant]...]}`, the kit a card's implementation step of the project would run on with the replay's arm in its
/// scope's place (the other scopes' champions kept), and the hash those layers merge to over the builtin; null for
/// the builtin kit alone. Checked here; the worker checks the kit it fetches against the hash.
pub fn session_kit(kit: Option<&Value>) -> Result<Value, Rejection> {
    let Some(k) = kit.filter(|k| !k.is_null()) else {
        return Ok(Value::Null);
    };
    let hex64 = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let hash = k
        .get("hash")
        .and_then(Value::as_str)
        .filter(|h| hex64(h))
        .ok_or_else(|| bad("The session kit's hash is a SHA-256 in hex"))?;
    let layers: Vec<Value> = k
        .get("layers")
        .and_then(Value::as_array)
        .filter(|l| (1..=SESSION_KIT_LAYERS).contains(&l.len()))
        .ok_or_else(|| bad("The session kit names one to four layers"))?
        .iter()
        .map(|l| {
            let n = l.get(0).and_then(Value::as_u64).filter(|n| (1..=4).contains(n));
            let v = l.get(1).and_then(Value::as_str).filter(|v| hex64(v));
            match (n, v, l.as_array().map(Vec::len)) {
                (Some(n), Some(v), Some(2)) => Ok(serde_json::json!([n, v])),
                _ => Err(bad("A session kit layer is [1 to 4, a variant hash]")),
            }
        })
        .collect::<Result<_, _>>()?;
    let numbers: Vec<u64> = layers.iter().filter_map(|l| l[0].as_u64()).collect();
    if numbers.windows(2).any(|w| w[0] >= w[1]) {
        return Err(bad("A session kit's layers are least specific first, one per layer"));
    }
    Ok(serde_json::json!({"hash": hash, "layers": layers}))
}

/// [`queue_replay`] with route `codex-login` (`kordlet_types::model_call::LOGIN_REPLAY_ROUTE`): the replay runs as one
/// harness session per replicate on an allowlisted model-call worker's own login, not the API loop on a custody key.
/// It carries no lease terms (no custody session is opened and no dollar is charged: the subscription pays, and the
/// owner's caps for model calls bound it, `crate::model_call::replay_admits`); `model` is `{harness, model, effort}`,
/// the same pinned model and reasoning effort for every arm; `session_kit` is as on the custody route
/// ([`session_kit`]). A replay with more replicates than either cap is refused as malformed (it could never be
/// queued). Its replicates count toward the replays' caps when it is queued, and a queued one is failed unrun past
/// `replay_job.expires_at` (`crate::model_call::expire`), which waits while the login's sessions are all busy.
#[allow(clippy::too_many_arguments)]
fn queue_login_replay(
    ctx: &mut Ctx<'_>,
    body: &Map<String, Value>,
    project: String,
    hidden: String,
    kit_hash: String,
    replicates: u64,
    model: &Value,
    session_kit: Value,
    idem: Option<String>,
) -> Result<Decision, Rejection> {
    if body.get("terms").is_some_and(|t| !t.is_null()) {
        return Err(bad(
            "A replay on a worker's login carries no lease terms: no custody key pays for it",
        ));
    }
    let harness = text_field(model, "harness", 32)?;
    if !kordlet_types::model_call::HARNESSES.contains(&harness.as_str()) {
        return Err(bad("A replay on a worker's login runs on codex"));
    }
    if model
        .as_object()
        .is_some_and(|m| m.keys().any(|k| !matches!(k.as_str(), "harness" | "model" | "effort")))
    {
        return Err(bad(
            "A replay on a worker's login names its harness, model and effort only",
        ));
    }
    // The reasoning effort is pinned for every arm, as the model is.
    let effort = text_field(model, "effort", 32)?;
    let model = serde_json::json!({"harness": harness, "model": text_field(model, "model", 200)?,
        "effort": effort});
    if let Some(settings) = crate::model_call::Settings::of(ctx.config) {
        let per = |cap: u32| u64::from(cap) < replicates;
        if per(settings.replay_max_per_hour) || per(settings.replay_max_per_day) {
            return Err(bad(
                "The replay has more replicates than the replays' hourly or daily cap: it could never be queued",
            ));
        }
    }
    let settings = crate::model_call::replay_admits(ctx.view, ctx.config, ctx.now, replicates as u32)?;
    let job = serde_json::json!({"hidden_sha256": hidden, "kit_hash": kit_hash, "replicates": replicates,
        "model": model, "route": kordlet_types::model_call::LOGIN_REPLAY_ROUTE, "session_kit": session_kit,
        "expires_at": crate::model_call::replay_expires_at(&settings, ctx.now)});
    let counted = crate::model_call::count_replay(ctx.view, ctx.now, replicates as u32);
    Ok(replay_decision(ctx, body, &project, job, None, vec![counted], idem))
}

/// The run and the one queued step of a replay, with `job` as its `replay_job` and `terms` as its `replay_terms`
/// (none on a worker's login), `extra` events after them, and the idempotency receipt under `idem`.
fn replay_decision(
    ctx: &mut Ctx<'_>,
    body: &Map<String, Value>,
    project: &str,
    job: Value,
    terms: Option<Value>,
    extra: Vec<NewEvent>,
    idem: Option<String>,
) -> Decision {
    let now = crate::lease::v1_now(ctx.now);
    let run_id = crate::pipeline::uid(ctx, "run");
    let job_id = crate::pipeline::uid(ctx, "job");
    // The title names the step, never the case: case ids and task text are the eval plane's hidden data.
    let title = format!("Candidate replay {job_id}");
    let run = serde_json::json!({"id": run_id, "project": project, "kind": REPLAY_RUN_KIND,
        "execution_mode": REPLAY_RUN_KIND, "status": "running", "idea": title, "cycle": 0, "base_commit": null,
        "terminal_permissions": {"merge": false, "deploy": false}, "completion_action": "verify",
        "summary": "Replay queued", "created_at": now, "updated_at": now});
    let mut step = serde_json::json!({"id": job_id, "run_id": run_id, "project": project,
        "stage": crate::entities::step::REPLAY_STAGE, "title": title, "prompt": title, "harness": null,
        "requested_harness": null, "status": "queued", "depends_on": [], "result": {}, "attempt": 0,
        "max_attempts": 1, "worker_id": null, "lease_token": null, "lease_until": null, "created_at": now,
        "cycle": 0, "limits": {"timeout_s": REPLAY_TIMEOUT_S}, "requirements": {"lane": "background"},
        "replay_job": job});
    if let Some(terms) = terms {
        step["replay_terms"] = terms;
    }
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
    ];
    let mut data = Map::new();
    data.insert("job_id".into(), Value::String(job_id.clone()));
    data.insert("stage".into(), Value::from(crate::entities::step::REPLAY_STAGE));
    data.insert("title".into(), Value::from(title));
    events.extend(v1_event("job.queued", data, Some(&run_id)));
    events.extend(extra);
    let mut decision = Decision::events(events);
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "run_id": run_id, "job_id": job_id, "new": true}));
    if let Some(key) = idem {
        let canonical = Value::Object(body.clone()).to_string();
        decision.idem = Some(crate::engine::IdemRecord {
            scope: REPLAY_SUBMISSIONS.to_string(),
            key,
            receipt: kordlet_types::IdemReceipt {
                digest: kordlet_types::hash::sha256_hex(canonical.as_bytes()).into_bytes(),
                response: serde_json::json!({"run_id": run_id, "job_id": job_id}).to_string(),
                expires: None,
            },
        });
    }
    decision
}

/// The idempotency scope of queued replays: the eval role's key, answered with the replay's `{run_id, job_id}`.
pub const REPLAY_SUBMISSIONS: &str = "eval_replays";
/// The longest replay idempotency key.
pub const REPLAY_IDEM_KEY_MAX: usize = 128;

/// A replay's idempotency key: 1 to [`REPLAY_IDEM_KEY_MAX`] ASCII letters, digits, `:`, `_`, `.` or `-`.
pub fn replay_idem_key(key: &Value) -> Result<String, Rejection> {
    key.as_str()
        .filter(|k| {
            (1..=REPLAY_IDEM_KEY_MAX).contains(&k.len())
                && k.bytes().all(|b| b.is_ascii_alphanumeric() || b":_.-".contains(&b))
        })
        .map(str::to_string)
        .ok_or_else(|| bad("A replay's idempotency_key is 1 to 128 letters, digits, ':', '_', '.' or '-'"))
}

/// The answer to a replay already queued under `key` (`{"ok": true, "run_id", "job_id", "new": false}`), if one was.
pub fn queued_replay(view: &dyn View, key: &str) -> Option<Value> {
    let receipt = view.idem(REPLAY_SUBMISSIONS, key)?;
    let ids: Value = serde_json::from_str(&receipt.response).ok()?;
    Some(serde_json::json!({"ok": true, "run_id": ids.get("run_id")?, "job_id": ids.get("job_id")?, "new": false}))
}

/// The longest weakness key a source card is filed under (`kordlet_eval::mine::KEY_MAX`).
pub const SOURCE_CARD_KEY_MAX: usize = 80;
/// The longest source card title, in characters; a longer one is clipped.
pub const SOURCE_CARD_TITLE_MAX: usize = 120;
/// The longest source card body, in characters; a longer one is clipped and says so.
pub const SOURCE_CARD_BODY_MAX: usize = 4_000;
/// The most evidence references one source card carries.
pub const SOURCE_CARD_EVIDENCE_MAX: usize = 20;
/// The longest evidence reference, in characters.
pub const SOURCE_CARD_REF_MAX: usize = 200;
/// The largest `file-source-card` request the controller reads, in bytes of its JSON; a larger one is refused before
/// it reaches the writer.
pub const SOURCE_CARD_WIRE_MAX: usize = 64 * 1024;
/// The prefix of a source card's idempotency key (`board_submissions`): `source-card:<project>:<weakness key>`.
pub const SOURCE_CARD_KEY_PREFIX: &str = "source-card:";
/// What ends a clipped source card body.
pub const SOURCE_CARD_CLIPPED: &str = "\n[clipped]";

fn clip_chars(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// [`Cmd::FileSourceCard`]: the eval role files one backlog card describing a weakness no kit can address (a code
/// defect, a missing capability: `kordlet_eval::mine::Weakness::source_card`). `body` is:
///
/// - `project`: the project the card is filed on (the loop's `self_project`), which must be enrolled;
/// - `weakness_key`: the miner's code-like key (`[a-z0-9_.:-]`, 1 to [`SOURCE_CARD_KEY_MAX`] characters);
/// - `title`: one line, clipped to [`SOURCE_CARD_TITLE_MAX`] characters;
/// - `body`: the description, clipped to [`SOURCE_CARD_BODY_MAX`] characters (ending in [`SOURCE_CARD_CLIPPED`]);
/// - `evidence`: optional, at most [`SOURCE_CARD_EVIDENCE_MAX`] references (case ids, step ids, fingerprints), each
///   one line of at most [`SOURCE_CARD_REF_MAX`] characters.
///
/// The card is created as `crate::board::card::create` creates any card, in Backlog with autopilot off and neither
/// merge nor deploy allowed, `created_by` `eval`: it waits for the owner. It is idempotent by the weakness: the key
/// `source-card:<project>:<weakness_key>` files one card ever, and filing it again answers that card (whatever its
/// text, and also once it was moved to Trash) with `filed` false. Answers `{"ok": true, "card_id", "filed"}`.
pub fn file_source_card(ctx: &mut Ctx<'_>, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    if body
        .keys()
        .any(|k| !matches!(k.as_str(), "project" | "weakness_key" | "title" | "body" | "evidence"))
    {
        return Err(bad(
            "A source card takes project, weakness_key, title, body and evidence only",
        ));
    }
    let one_line = |key: &str| -> Result<String, Rejection> {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .map(str::to_string)
            .ok_or_else(|| Rejection::BadRequest(format!("The source card's {key} is missing or not one line")))
    };
    let project = one_line("project")?;
    let key = body
        .get("weakness_key")
        .and_then(Value::as_str)
        .filter(|k| {
            (1..=SOURCE_CARD_KEY_MAX).contains(&k.len())
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.:-".contains(&b))
        })
        .ok_or_else(|| bad("The source card's weakness_key is not a weakness key"))?
        .to_string();
    let (title, _) = clip_chars(&one_line("title")?, SOURCE_CARD_TITLE_MAX);
    let text = body
        .get("body")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t'))
        .ok_or_else(|| bad("The source card's body is missing or not text"))?;
    let (mut text, clipped) = clip_chars(text, SOURCE_CARD_BODY_MAX);
    if clipped {
        text.push_str(SOURCE_CARD_CLIPPED);
    }
    let evidence: Vec<String> = match body.get("evidence") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(refs)) if refs.len() <= SOURCE_CARD_EVIDENCE_MAX => refs
            .iter()
            .map(|r| {
                r.as_str()
                    .filter(|s| {
                        !s.is_empty() && s.chars().count() <= SOURCE_CARD_REF_MAX && !s.chars().any(char::is_control)
                    })
                    .map(str::to_string)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("An evidence reference is not one line of at most 200 characters"))?,
        Some(_) => return Err(bad("The source card's evidence is a list of at most 20 references")),
    };
    let idem = format!("{SOURCE_CARD_KEY_PREFIX}{project}:{key}");
    if idem.chars().count() > 160 {
        return Err(bad("The source card's project and weakness key are too long together"));
    }
    let board = crate::board::card::BOARD_SUBMISSIONS;
    let filed = ctx
        .view
        .idem(board, &idem)
        .map(|r| r.response)
        .or_else(|| crate::view::v1_receipt(ctx.view, board, "card_id", &idem).map(|r| r.response));
    if let Some(card_id) = filed {
        return Ok(Decision::reply(AnyReply::V1(
            serde_json::json!({"ok": true, "card_id": card_id, "filed": false}),
        )));
    }
    let mut description = format!("{text}\n\nWeakness: {key}");
    if !evidence.is_empty() {
        description.push_str("\nEvidence:");
        for r in &evidence {
            description.push_str("\n- ");
            description.push_str(r);
        }
    }
    let create = serde_json::json!({"project": project, "title": title, "description": description,
        "lane": "backlog", "autopilot": false, "start_immediately": false, "idempotency_key": idem});
    let permissions = serde_json::json!({"merge": false, "deploy": false});
    let mut decision = crate::board::card::create(
        ctx,
        create.as_object().unwrap_or(&Map::new()),
        EVAL_ACTOR,
        permissions.as_object().unwrap_or(&Map::new()),
    )?;
    let card_id = match &decision.reply {
        AnyReply::V1(card) => card.get("id").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
    .ok_or_else(|| Rejection::BadRequest("The source card was not created".into()))?;
    decision.reply = AnyReply::V1(serde_json::json!({"ok": true, "card_id": card_id, "filed": true}));
    Ok(decision)
}

/// The harness of a production step whose model turns the controller's credential broker may carry (P5-04).
pub const API_LOOP_HARNESS: &str = "api-loop";

/// The agent stages an API-loop production step runs on the credential broker: the stages the API loop runs.
pub const BROKERED_STAGES: [&str; 4] = ["plan", "implement", "review", "answer"];

/// Whether `doc` (a step's document) is a production step whose model turns may go through the credential broker: an
/// API-loop agent stage on the `api-loop` harness, never a replay.
pub fn brokered_step(doc: &Value) -> bool {
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or_default();
    text("harness") == API_LOOP_HARNESS && BROKERED_STAGES.contains(&text("stage"))
}

/// The setting that holds what each controller account spent on brokered production turns
/// ([`Cmd::RecordReplaySpend`] of an API-loop step whose record names its `account`): `{"<account>": {"day":
/// "YYYY-MM-DD", "day_usd", "month": "YYYY-MM", "month_usd", "total_usd", "open": [{"step_id", "attempt"}]}}`, in UTC,
/// each attempt counted at what its record charges ([`charged_of`]: an open session at its whole cap), and `open` the
/// attempts whose record holds a session open ([`open_production`]: a restarted controller ends and settles the ones
/// whose step stopped). Only the custody record writes it, in the same decision as the step's record, so the two never
/// disagree; any other decision that sets it is refused (`crate::engine`).
pub const CUSTODY_ACCOUNT_SPEND_SETTING: &str = "custody_account_spend";

/// The field of a production spend record that holds what the record charged in the current UTC day and month
/// (`{"day", "day_usd", "month", "month_usd"}`). The record writer keeps it, never the controller: a session settled
/// after midnight (or the month's end) gives back only what its record charged in the new period, never the new
/// period's other spending.
pub const SPEND_PERIODS_FIELD: &str = "periods";

/// The field of a production spend record that names the caps its new session was leased within (`{"step", "card",
/// "day", "month"}`, dollars, each optional). The record writer refuses a record that opens a session past one of them
/// or past the account's own journaled `spend_caps`, so two leases computed at once never both get the whole cap left.
pub const SPEND_CAPS_FIELD: &str = "caps";

/// How far over a cap a record may land from rounding alone.
const CAP_EPSILON: f64 = 1e-9;

/// What a spend record charges: what its ended sessions spent and the whole cap of an open one. A value that is not a
/// finite non-negative number counts as nothing; the controller writes only well-formed ones.
pub fn charged_of(record: &Value) -> f64 {
    let money = |k: &str| {
        record
            .get(k)
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
            .unwrap_or(0.0)
    };
    money("spent_usd") + money("open_cap_usd")
}

/// What all the spend records of a step's document charge.
pub fn charged_by_step(doc: &Value) -> f64 {
    doc.get(CUSTODY_SPEND_FIELD)
        .and_then(Value::as_object)
        .map(|records| records.values().map(charged_of).sum())
        .unwrap_or(0.0)
}

/// Whether a spend record holds a session open.
fn holds_open(record: &Value) -> bool {
    record.get("open_cap_usd").is_some_and(Value::is_number)
}

/// The production attempts whose spend record holds a session open, as [`CUSTODY_ACCOUNT_SPEND_SETTING`]'s `open`
/// lists them: `(account, step_id, attempt)`.
pub fn open_production(view: &dyn View) -> Vec<(String, String, i64)> {
    let Some(Value::Object(accounts)) = view.setting(CUSTODY_ACCOUNT_SPEND_SETTING) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (account, entry) in &accounts {
        for item in entry.get("open").and_then(Value::as_array).into_iter().flatten() {
            let step = item.get("step_id").and_then(Value::as_str);
            if let (Some(step), Some(attempt)) = (step, item.get("attempt").and_then(Value::as_i64)) {
                out.push((account.clone(), step.to_string(), attempt));
            }
        }
    }
    out
}

/// Moves a period's count by `delta`, given what the record charged in that period already (`own`): a charge counts
/// whole, a refund gives back at most what the record charged in the period. Answers the period's count and the
/// record's share of it.
fn shift(count: f64, own: f64, delta: f64) -> (f64, f64) {
    if delta >= 0.0 {
        (count + delta, own + delta)
    } else {
        let back = (-delta).min(own);
        ((count - back).max(0.0), own - back)
    }
}

/// What one account has charged to brokered production turns as of `now`: today's (UTC), this month's and in all.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AccountSpend {
    pub day_usd: f64,
    pub month_usd: f64,
    pub total_usd: f64,
}

fn day_and_month(now: TsUs) -> (String, String) {
    let stamp = kordlet_types::time::rfc3339(now);
    (
        stamp.get(..10).unwrap_or_default().to_string(),
        stamp.get(..7).unwrap_or_default().to_string(),
    )
}

/// `account`'s entry of [`CUSTODY_ACCOUNT_SPEND_SETTING`] as of `now`: a day or month that has passed counts nothing.
pub fn account_spend(view: &dyn View, account: &str, now: TsUs) -> AccountSpend {
    let Some(entry) = view
        .setting(CUSTODY_ACCOUNT_SPEND_SETTING)
        .and_then(|s| s.get(account).cloned())
    else {
        return AccountSpend::default();
    };
    let (day, month) = day_and_month(now);
    let money = |k: &str| {
        entry
            .get(k)
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0)
            .unwrap_or(0.0)
    };
    let text = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or_default();
    AccountSpend {
        day_usd: if text("day") == day { money("day_usd") } else { 0.0 },
        month_usd: if text("month") == month {
            money("month_usd")
        } else {
            0.0
        },
        total_usd: money("total_usd"),
    }
}

/// [`Cmd::RecordReplaySpend`]: what the controller's custody sessions spent on one attempt of a replay step, or of an
/// API-loop production step whose turns the credential broker carries ([`brokered_step`]), written before a lease is
/// opened (the new session counted at its whole cap) and when a session settles, so a restarted controller neither
/// leases an attempt its whole cap again nor loses its settled cost. `account` is an object of at most
/// [`CUSTODY_SPEND_MAX`] bytes; it replaces the attempt's entry in the step's [`CUSTODY_SPEND_FIELD`]. A production
/// record that names its controller `account` also moves that account's entry of [`CUSTODY_ACCOUNT_SPEND_SETTING`] by
/// what the record charges more (or less) than the attempt's record before it, in the same decision.
pub fn record_replay_spend(
    ctx: &mut Ctx<'_>,
    step_id: &str,
    attempt: i64,
    account: &Value,
) -> Result<Decision, Rejection> {
    let step = ctx.view.step(step_id).ok_or(Rejection::NotFound)?;
    let doc = step.to_v1();
    let production = brokered_step(&doc);
    if step.stage() != crate::entities::step::REPLAY_STAGE && !production {
        return Err(bad(
            "Only a replay step or an API-loop production step records custody spending",
        ));
    }
    if !account.is_object() || account.to_string().len() > CUSTODY_SPEND_MAX || !(1..=1_000).contains(&attempt) {
        return Err(bad("A spend record is an object for an attempt of the step"));
    }
    let mut spend = doc
        .get(CUSTODY_SPEND_FIELD)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let before = spend.get(&attempt.to_string()).cloned();
    let named = account.get("account").and_then(Value::as_str).filter(|a| !a.is_empty());
    let earlier = before.as_ref().and_then(|b| b.get("account")).and_then(Value::as_str);
    // The earlier record charged its own account: an attempt never moves between accounts (nor leaves its account),
    // so a record naming another one, or none, is refused rather than charged twice or not at all.
    if production && earlier.is_some_and(|e| named != Some(e)) {
        return Err(bad("An attempt's spend record keeps its account"));
    }
    let mut record = account.clone();
    let mut ledger_event = None;
    if let (true, Some(name)) = (production, named) {
        let delta = charged_of(account) - before.as_ref().map_or(0.0, charged_of);
        let now = account_spend(ctx.view, name, ctx.now);
        let (day, month) = day_and_month(ctx.now);
        // What the attempt's record charged in this day and month already: a refund gives back no more than that.
        let periods = before.as_ref().and_then(|b| b.get(SPEND_PERIODS_FIELD));
        let own = |period: &str, amount: &str, current: &str| -> f64 {
            periods
                .filter(|p| p.get(period).and_then(Value::as_str) == Some(current))
                .and_then(|p| p.get(amount).and_then(Value::as_f64))
                .filter(|c| c.is_finite() && *c >= 0.0)
                .unwrap_or(0.0)
        };
        let (day_usd, own_day) = shift(now.day_usd, own("day", "day_usd", &day), delta);
        let (month_usd, own_month) = shift(now.month_usd, own("month", "month_usd", &month), delta);
        let total_usd = (now.total_usd + delta).max(0.0);
        let opens = holds_open(account) && !before.as_ref().is_some_and(holds_open);
        if opens && delta > 0.0 {
            let mut others = spend.clone();
            others.remove(&attempt.to_string());
            let step_total = others.values().map(charged_of).sum::<f64>() + charged_of(account);
            let run_other: f64 = ctx
                .view
                .steps_of_run(step.run_id())
                .iter()
                .filter(|s| s.id() != step_id)
                .map(|s| charged_by_step(&s.to_v1()))
                .sum();
            refuse_past_caps(ctx.view, name, account, step_total, run_other, day_usd, month_usd)?;
        }
        if let Some(obj) = record.as_object_mut() {
            obj.insert(
                SPEND_PERIODS_FIELD.into(),
                serde_json::json!({"day": day, "day_usd": own_day, "month": month, "month_usd": own_month}),
            );
        }
        let mut ledger = ctx
            .view
            .setting(CUSTODY_ACCOUNT_SPEND_SETTING)
            .and_then(|s| s.as_object().cloned())
            .unwrap_or_default();
        let entry_before = ledger.get(name).cloned();
        let mut open: Vec<Value> = entry_before
            .as_ref()
            .and_then(|e| e.get("open"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let this = serde_json::json!({"step_id": step_id, "attempt": attempt});
        open.retain(|o| *o != this);
        if holds_open(account) {
            open.push(this);
        }
        let entry = serde_json::json!({"day": day, "day_usd": day_usd, "month": month, "month_usd": month_usd,
            "total_usd": total_usd, "open": open});
        // A record that changes nothing the ledger holds (a turn count, say) leaves the setting alone.
        if entry_before.as_ref() != Some(&entry) {
            ledger.insert(name.to_string(), entry);
            ledger_event = Some(crate::entities::settings::put(
                CUSTODY_ACCOUNT_SPEND_SETTING,
                Value::Object(ledger),
            ));
        }
    }
    spend.insert(attempt.to_string(), record);
    let mut set = Map::new();
    set.insert(CUSTODY_SPEND_FIELD.into(), Value::Object(spend));
    let mut events = vec![crate::view::fields_set(
        crate::entities::step::KIND,
        step_id,
        set,
        vec![],
    )];
    events.extend(ledger_event);
    Ok(Decision::events(events))
}

/// Refuses a production record that opens a session past a cap it was leased within ([`SPEND_CAPS_FIELD`]) or past
/// the account's own journaled `spend_caps` (`card`, `day`, `month`): the step's records charging `step_total`, the
/// run's other steps `run_other`, and the account's day and month counts as they would be after it. The writer
/// decides one record at a time, so of two leases computed from the same journal only the first fits.
fn refuse_past_caps(
    view: &dyn View,
    name: &str,
    record: &Value,
    step_total: f64,
    run_other: f64,
    day_usd: f64,
    month_usd: f64,
) -> Result<(), Rejection> {
    let caps = record.get(SPEND_CAPS_FIELD);
    let account_caps = view
        .entity(crate::entities::account::KIND, name)
        .and_then(|a| a.get("spend_caps").cloned());
    let cap = |key: &str| -> Option<f64> {
        let read = |from: Option<&Value>| {
            from.and_then(|c| c.get(key))
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0)
        };
        match (read(caps), read(account_caps.as_ref())) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    };
    for (key, what, count) in [
        ("step", "the step's spend cap", step_total),
        ("card", "the card run's spend cap", run_other + step_total),
        ("day", "the account's day spend cap", day_usd),
        ("month", "the account's month spend cap", month_usd),
    ] {
        if let Some(cap) = cap(key)
            && count > cap + CAP_EPSILON
        {
            return Err(Rejection::Conflict(format!(
                "{what} of ${cap:.2} is spent: another lease took what was left. Owner action: raise it under \
                 [custody.providers.<id>.production] or the account's spend caps, or wait for the next day or month"
            )));
        }
    }
    Ok(())
}

/// The field of a replay step that holds its replicates' marks per attempt ([`Cmd::RecordReplayGate`]):
/// `{"<attempt>": {"started": [r...], "ended": [r...], "destroyed": [r...], "released": [r...]}}`.
pub const REPLAY_GATES_FIELD: &str = "replay_gates";

/// The marks of one replay attempt's replicates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateMarks {
    pub started: std::collections::BTreeSet<u32>,
    pub ended: std::collections::BTreeSet<u32>,
    pub destroyed: std::collections::BTreeSet<u32>,
    pub released: std::collections::BTreeSet<u32>,
}

impl GateMarks {
    /// The marks of `attempt` on the replay step `doc` (its v1 document).
    pub fn of(doc: &Value, attempt: i64) -> GateMarks {
        let entry = doc.get(REPLAY_GATES_FIELD).and_then(|g| g.get(attempt.to_string()));
        let set = |k: &str| {
            entry
                .and_then(|e| e.get(k))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|r| u32::try_from(r).ok())
                        .collect()
                })
                .unwrap_or_default()
        };
        GateMarks {
            started: set("started"),
            ended: set("ended"),
            destroyed: set("destroyed"),
            released: set("released"),
        }
    }

    /// Whether a model turn of `replicate` may be relayed: the replay has it, no oracle of the attempt is out, it has
    /// not ended, and, when it has not started yet, it may start now ([`GateMarks::may_start`]).
    pub fn turn_allowed(&self, replicate: u32, replicates: u32) -> Result<(), Rejection> {
        if replicate >= replicates {
            return Err(bad("The replicate is not one of the replay's"));
        }
        if !self.released.is_empty() {
            return Err(Rejection::Conflict(
                "An oracle of the attempt is out: its sessions take no more turns".into(),
            ));
        }
        if self.ended.contains(&replicate) {
            return Err(Rejection::Conflict("The replicate's session has ended".into()));
        }
        if self.started.contains(&replicate) {
            return Ok(());
        }
        self.may_start(replicate)
    }

    /// Whether `replicate` may start: replicates start in order (a later one than every started), one at a time
    /// (every started one has ended), and none once an oracle of the attempt is out.
    fn may_start(&self, replicate: u32) -> Result<(), Rejection> {
        if !self.released.is_empty() {
            return Err(Rejection::Conflict(
                "An oracle of the attempt is out: no replicate starts any more".into(),
            ));
        }
        if self.started.iter().any(|s| *s >= replicate) {
            return Err(Rejection::Conflict("Replicates start in order".into()));
        }
        if self.started.iter().any(|s| !self.ended.contains(s)) {
            return Err(Rejection::Conflict("Another replicate's session is running".into()));
        }
        Ok(())
    }

    /// Whether `replicate`'s oracle may go out now: its workspace was reported destroyed, no session of the attempt
    /// runs, and it was not given out before.
    pub fn may_release(&self, replicate: u32) -> Result<(), Rejection> {
        if !self.destroyed.contains(&replicate) {
            return Err(Rejection::Conflict(
                "The replicate's workspace has not been reported destroyed".into(),
            ));
        }
        if self.started.iter().any(|s| !self.ended.contains(s)) {
            return Err(Rejection::Conflict("A session of the attempt is still running".into()));
        }
        if self.released.contains(&replicate) {
            return Err(Rejection::Conflict(
                "The replicate's oracle was given out already".into(),
            ));
        }
        Ok(())
    }

    fn to_json(&self) -> Value {
        serde_json::json!({"started": self.started, "ended": self.ended, "destroyed": self.destroyed,
            "released": self.released})
    }
}

/// The replicates of a replay step (its v1 document): `replay_job.replicates`, 0 when it names none.
pub fn replicates_of(doc: &Value) -> u32 {
    doc.get("replay_job")
        .and_then(|j| j.get("replicates"))
        .and_then(Value::as_u64)
        .and_then(|r| u32::try_from(r).ok())
        .unwrap_or(0)
}

/// [`Cmd::RecordReplayGate`]: marks `replicate` of the replay step's current `attempt`, decided here in the one writer
/// so neither a race nor a restart gets around it:
///
/// - `Started` (the replicate's first model turn): only as [`GateMarks::turn_allowed`] says: in order, one at a time,
///   and none once an oracle of the attempt is out;
/// - `Ended` and `Destroyed` (`Destroyed` marks the session ended too): only for a replicate that started (the
///   controller saw its turns); kept however often they are reported;
/// - `Released` (its oracle given out): only once, after its workspace was reported destroyed, and only while no
///   session of the attempt runs. From then on no session of the attempt takes a turn: every session ran before any
///   oracle went out.
///
/// A replicate the replay does not have, or an attempt that is not the step's current one, is refused.
pub fn record_replay_gate(
    ctx: &mut Ctx<'_>,
    step_id: &str,
    attempt: i64,
    replicate: u32,
    mark: GateMark,
) -> Result<Decision, Rejection> {
    let step = ctx.view.step(step_id).ok_or(Rejection::NotFound)?;
    if step.stage() != crate::entities::step::REPLAY_STAGE {
        return Err(bad("Only a replay step records a replicate's marks"));
    }
    if step.attempt() != attempt {
        return Err(Rejection::Conflict("The attempt is not the step's current one".into()));
    }
    let doc = step.to_v1();
    let replicates = replicates_of(&doc);
    if replicate >= replicates {
        return Err(bad("The replicate is not one of the replay's"));
    }
    let before = GateMarks::of(&doc, attempt);
    let mut marks = before.clone();
    let not_started = || Rejection::Conflict("The controller saw no turn of that replicate's session".into());
    match mark {
        GateMark::Started => {
            marks.turn_allowed(replicate, replicates)?;
            marks.started.insert(replicate);
        }
        GateMark::Ended => {
            if !marks.started.contains(&replicate) {
                return Err(not_started());
            }
            marks.ended.insert(replicate);
        }
        GateMark::Destroyed => {
            if !marks.started.contains(&replicate) {
                return Err(not_started());
            }
            marks.ended.insert(replicate);
            marks.destroyed.insert(replicate);
        }
        GateMark::Released => {
            marks.may_release(replicate)?;
            marks.released.insert(replicate);
        }
    }
    if marks == before {
        return Ok(Decision::empty());
    }
    let mut gates = doc
        .get(REPLAY_GATES_FIELD)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    gates.insert(attempt.to_string(), marks.to_json());
    let mut set = Map::new();
    set.insert(REPLAY_GATES_FIELD.into(), Value::Object(gates));
    Ok(Decision::events(vec![crate::view::fields_set(
        crate::entities::step::KIND,
        step_id,
        set,
        vec![],
    )]))
}

/// The most imported session keys one archive step carries.
pub const ARCHIVE_MAX_KNOWN: usize = 5_000;

/// The session keys of `project` the controller already holds an episode of, as the API route looked them up
/// (`known: {project: [keys]}`), at most [`ARCHIVE_MAX_KNOWN`].
fn known_sessions(body: &Map<String, Value>, project: &str) -> Value {
    let keys: Vec<Value> = body
        .get("known")
        .and_then(|k| k.get(project))
        .and_then(Value::as_array)
        .map(|k| {
            k.iter()
                .filter(|v| v.is_string())
                .take(ARCHIVE_MAX_KNOWN)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Value::Array(keys)
}

fn json_str(t: &str) -> Value {
    Value::String(t.to_string())
}

/// `Started` with its rehydration part passed in (see [`Cmd::Started`]).
fn started_with(
    ctx: &mut Ctx<'_>,
    rehydrate: impl FnOnce(&mut Ctx<'_>) -> Result<Vec<NewEvent>, Rejection>,
) -> Decision {
    let mut data = Map::new();
    data.insert("version".to_string(), Value::from(V1_CONTROLLER_VERSION));
    let mut decision = Decision::events(v1_event("controller.started", data, None).into_iter().collect());
    match on_top(ctx, &decision.events, rehydrate) {
        Ok(events) => decision.events.extend(events),
        Err(rejection) => decision.reply = AnyReply::RejectedAfterCommit(rejection),
    }
    decision
}

/// Registration point: folds one event of the `SystemEvent` family into an entity document. System events change
/// no entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &SystemEvent) {
    let _ = doc;
    let _ = event;
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags};
    use serde_json::json;

    use super::*;

    #[test]
    fn an_owner_set_archive_privacy_list_is_kept_exactly_and_a_malformed_one_is_refused() {
        let view = crate::view::MemView::new();
        let explicit =
            |list: serde_json::Value| archive_privacy(&view, "demo", &serde_json::json!({"archive_privacy": list}));
        assert_eq!(
            explicit(serde_json::json!([])),
            Ok((Vec::new(), true)),
            "an empty list allows nothing"
        );
        assert_eq!(
            explicit(serde_json::json!(["claude"])),
            Ok((vec!["claude".to_string()], true))
        );
        assert!(explicit(serde_json::json!(["claude", 3])).is_err());
        assert!(explicit(serde_json::json!("claude")).is_err());
        let (derived, set) = archive_privacy(&view, "demo", &serde_json::json!({})).unwrap();
        assert!(
            !set && derived.is_empty(),
            "without a list it is derived from who ran the work"
        );
    }
    use crate::entities::settings;
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

    struct NoKit;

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

    struct Zero;

    impl Entropy for Zero {
        fn fill(&mut self, buf: &mut [u8]) {
            buf.fill(0);
        }
    }

    fn started(rehydrate: Result<(), Rejection>) -> Decision {
        let view = MemView::new();
        let config = Config::default();
        let flags = Flags::none();
        let mut entropy = Zero;
        let mut ctx = Ctx {
            view: &view,
            now: TsUs(0),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        started_with(&mut ctx, |ctx| {
            // Rehydration runs after the event, in v1's order.
            assert!(ctx.view.setting("managed_projects").is_none());
            rehydrate.map(|()| vec![settings::put("managed_projects", json!({}))])
        })
    }

    #[test]
    fn started_writes_v1s_controller_started_then_rehydrates() {
        let decision = started(Ok(()));
        assert_eq!(decision.events.len(), 2);
        let first = &decision.events[0];
        assert_eq!(first.stream, "system");
        assert_eq!(first.event.kind_name(), "controller.started");
        assert_eq!(first.event.payload()["data"], json!({"version": "0.1.0"}));
        assert_eq!(
            first.event.payload().get("run_id").cloned().unwrap_or(Value::Null),
            Value::Null
        );
        assert_eq!(decision.reply, AnyReply::Empty);
    }

    #[test]
    fn a_refused_rehydration_keeps_the_started_event() {
        let refused = Rejection::BadRequest("Managed project ID conflicts with operator configuration".into());
        let decision = started(Err(refused.clone()));
        assert_eq!(decision.events.len(), 1);
        assert_eq!(decision.events[0].event.kind_name(), "controller.started");
        assert_eq!(decision.reply, AnyReply::RejectedAfterCommit(refused));
    }

    // P6-06: `kordlet import archive` queues one background step pinned to the reader's machine; the worker there
    // claims it, and its completion ends the run with the counts.
    #[test]
    fn an_archive_import_is_one_pinned_background_step_that_ends_its_run() {
        use crate::entities::worker::Worker;
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        w.put_worker("worker-1");
        let none = queue_archive(&mut w.ctx(), &body(json!({})));
        assert!(matches!(none, Err(Rejection::BadRequest(t)) if t.contains("--machine")));
        assert!(queue_archive(&mut w.ctx(), &body(json!({"body": "x"}))).is_err());
        assert!(queue_archive(&mut w.ctx(), &body(json!({"machine": "host-a", "budget": 0}))).is_err());
        assert!(queue_archive(&mut w.ctx(), &body(json!({"machine": "host-a", "since": "yesterday"}))).is_err());
        // The reader's machine is found from the worker that reports it; the project's work ran on Codex.
        let mut doc = w.view.worker("worker-1").unwrap().to_v1();
        doc["private_history"] = json!(true);
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.run_1();
        w.put_step(
            json!({"id": "job-0", "run_id": "run-1", "project": "demo", "stage": "implement",
            "status": "succeeded", "harness": "codex", "depends_on": [], "result": {}}),
        );
        let d = queue_archive(&mut w.ctx(), &body(json!({"since": "2026-11-01", "budget": 5}))).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        assert_eq!(reply["machine"], "host-a");
        let job_id = reply["queued"][0]["job_id"].as_str().unwrap().to_string();
        let step = w.view.step(&job_id).unwrap().to_v1();
        assert_eq!(step["stage"], "archive");
        assert_eq!(
            step["requirements"],
            json!({"machines": ["host-a"], "lane": "background"})
        );
        assert_eq!(
            step["archive"],
            json!({"machine": "host-a", "since": "2026-11-01", "budget": 5, "privacy": ["codex"],
                "privacy_explicit": false, "known": []})
        );
        // Once queued, the same import again queues nothing.
        let again = queue_archive(&mut w.ctx(), &body(json!({}))).unwrap();
        let AnyReply::V1(again) = &again.reply else { panic!() };
        assert_eq!(again["already_queued"], json!(["demo"]));
        assert_eq!(again["queued"], json!([]));
        // The worker on that machine claims it and completes it; the run ends with the counts.
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        w.commit(&claimed);
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert_eq!(job["stage"], "archive");
        let token = job["lease_token"].as_str().unwrap();
        let run_id = job["run_id"].as_str().unwrap().to_string();
        let done = crate::complete::complete(
            &mut w.ctx(),
            "worker-1",
            &body(json!({"job_id": job_id, "lease_token": token,
                "result": {"ok": true, "summary": "Archive import on host-a: 3 summarised"}})),
        )
        .unwrap();
        w.commit(&done);
        let run = w.view.run(&run_id).unwrap().to_v1();
        assert_eq!(run["status"], "completed", "{run}");
        assert_eq!(run["summary"], "Archive import on host-a: 3 summarised");
    }

    /// A replay request: the blob of its hidden material, the kit, the model and the lease terms.
    fn replay_body() -> Value {
        json!({"project": "demo", "kit_hash": "k1", "replicates": 2, "hidden_sha256": "c".repeat(64),
            "model": {"wire": "openai", "model": "small", "max_tokens": 4096, "turn_timeout_s": 300},
            "terms": {"provider": "p", "models": ["small"], "spend_cap_usd": 2.5}})
    }

    /// Records the controller's custody fact as isolated, as its check does.
    fn isolated(w: &mut crate::lease::testing::World) {
        use crate::sched::eligible::{CUSTODY_FACT, CUSTODY_ID, CUSTODY_KIND};
        w.view.volatile.insert(
            (CUSTODY_KIND.as_str().into(), CUSTODY_ID.into(), CUSTODY_FACT.into()),
            json!({"isolation": "isolated"}),
        );
    }

    // The eval role queues a candidate replay: one background `replay` step with its job and lease terms, offered only
    // to a worker that attests a replay's needs on isolated custody; its completion ends the run with the records, and
    // its failure fails the run without a retry. A malformed request is refused. The step names the blob of the hidden
    // case, never the case: no case id, brief or accepted commit is in it.
    #[test]
    fn a_replay_is_one_gated_step_that_ends_its_run_and_is_never_retried() {
        use crate::entities::worker::Worker;
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        w.put_worker("worker-1");
        isolated(&mut w);
        for bad in [
            json!({"project": "demo"}),
            {
                let mut b = replay_body();
                b["replicates"] = json!(9);
                b
            },
            {
                let mut b = replay_body();
                b["model"]["wire"] = json!("grpc");
                b
            },
            {
                let mut b = replay_body();
                b["terms"]["spend_cap_usd"] = json!(-1);
                b
            },
            {
                let mut b = replay_body();
                b["extra"] = json!(1);
                b
            },
            {
                let mut b = replay_body();
                b["hidden_sha256"] = json!("not-a-digest");
                b
            },
            {
                let mut b = replay_body();
                b["case"] = json!({"case_id": "case-1", "brief": "Fix the parser"});
                b
            },
        ] {
            assert!(queue_replay(&mut w.ctx(), &body(bad.clone())).is_err(), "{bad}");
        }
        let d = queue_replay(&mut w.ctx(), &body(replay_body())).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        let job_id = reply["job_id"].as_str().unwrap().to_string();
        let run_id = reply["run_id"].as_str().unwrap().to_string();
        let step = w.view.step(&job_id).unwrap().to_v1();
        assert_eq!(step["stage"], crate::entities::step::REPLAY_STAGE);
        assert_eq!(step["requirements"], json!({"lane": "background"}));
        assert_eq!(step["max_attempts"], 1);
        assert_eq!(
            step["replay_terms"],
            json!({"provider": "p", "models": ["small"], "spend_cap_usd": 2.5})
        );
        assert_eq!(step["replay_job"]["hidden_sha256"], "c".repeat(64));
        assert_eq!(step["replay_job"]["replicates"], 2);
        assert!(step["replay_job"].get("case").is_none());
        // Nothing attested yet: no claim.
        let none = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        assert!(matches!(&none.reply, AnyReply::Claim { job: None }), "{:?}", none.reply);
        // An attested worker on isolated custody takes it.
        let mut doc = w.view.worker("worker-1").unwrap().to_v1();
        doc["capabilities"] = json!(["os:linux"]);
        w.view.put(&Worker::from_v1(&doc).unwrap());
        w.view.volatile.insert(
            (
                "link".into(),
                "worker-1".into(),
                crate::command::link::REPLAY_ATTESTED.into(),
            ),
            json!({"os": "linux", "egress_enforced": true, "canary_at_us": w.now.0 - 1, "dedicated_user": true,
                "uid": 501, "at": w.now.0}),
        );
        w.view
            .put_setting(crate::sched::eligible::REPLAY_OWNER_UIDS, json!({"worker-1": 502}));
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        w.commit(&claimed);
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert_eq!(job["id"], job_id.as_str());
        let text = job.to_string();
        assert!(!text.contains("case-1") && !text.contains("Fix the parser"), "{text}");
        let token = job["lease_token"].as_str().unwrap().to_string();
        let done = crate::complete::complete(
            &mut w.ctx(),
            "worker-1",
            &body(json!({"job_id": job_id, "lease_token": token,
                "result": {"ok": true, "summary": "2 replicates", "data": {"records": []}}})),
        )
        .unwrap();
        w.commit(&done);
        let run = w.view.run(&run_id).unwrap().to_v1();
        assert_eq!(
            (run["status"].as_str(), run["summary"].as_str()),
            (Some("completed"), Some("2 replicates"))
        );
        // A failed replay fails its run: no retry, no recovery.
        let d = queue_replay(&mut w.ctx(), &body(replay_body())).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let (job_id, run_id) = (
            reply["job_id"].as_str().unwrap().to_string(),
            reply["run_id"].as_str().unwrap().to_string(),
        );
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        w.commit(&claimed);
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        let token = job["lease_token"].as_str().unwrap().to_string();
        let failed = crate::complete::complete(
            &mut w.ctx(),
            "worker-1",
            &body(json!({"job_id": job_id, "lease_token": token,
                "result": {"ok": false, "summary": "the session is not confined",
                    "data": {"failure": {"category": "sandbox", "reason": "sandbox_unavailable"}}}})),
        )
        .unwrap();
        w.commit(&failed);
        let run = w.view.run(&run_id).unwrap().to_v1();
        assert_eq!(run["status"], "failed", "{run}");
        assert_eq!(w.view.step(&job_id).unwrap().to_v1()["attempt"], 1, "not retried");
    }

    // Through the domain's one entry point, only the actor `eval` queues a replay and only `custody` records its
    // spending, whatever channel a submission came through; no other decision writes a spend record; a replay is
    // refused while custody is not isolated, and once as many are queued as a project or the controller may hold.
    #[test]
    fn only_the_eval_role_queues_a_replay_on_isolated_custody_within_the_caps() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        let queue = |w: &mut World, actor: &str| {
            let cmd = Cmd::QueueReplay {
                body: body(replay_body()),
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        assert!(
            matches!(queue(&mut w, EVAL_ACTOR), Err(Rejection::Forbidden(_))),
            "not isolated"
        );
        isolated(&mut w);
        for actor in ["owner", "system", "node:worker-1", "brain:a", CUSTODY_ACTOR] {
            assert!(matches!(queue(&mut w, actor), Err(Rejection::Forbidden(_))), "{actor}");
        }
        let d = queue(&mut w, EVAL_ACTOR).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let job_id = reply["job_id"].as_str().unwrap().to_string();
        let spend = |w: &mut World, actor: &str, account: Value| {
            let cmd = Cmd::RecordReplaySpend {
                step_id: job_id.clone(),
                attempt: 1,
                account,
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        assert!(matches!(
            spend(&mut w, EVAL_ACTOR, json!({"spent_usd": 0.0})),
            Err(Rejection::Forbidden(_))
        ));
        assert!(spend(&mut w, CUSTODY_ACTOR, json!("text")).is_err());
        let d = spend(&mut w, CUSTODY_ACTOR, json!({"spent_usd": 0.25, "open_cap_usd": 1.0})).unwrap();
        w.commit(&d);
        let d = spend(&mut w, CUSTODY_ACTOR, json!({"spent_usd": 0.5})).unwrap();
        w.commit(&d);
        let step = w.view.step(&job_id).unwrap().to_v1();
        assert_eq!(step[CUSTODY_SPEND_FIELD], json!({"1": {"spent_usd": 0.5}}));
        // Every replay queued or running counts against the project's cap and the controller's.
        for _ in 1..REPLAY_MAX_PER_PROJECT {
            let d = queue(&mut w, EVAL_ACTOR).unwrap();
            w.commit(&d);
        }
        assert!(matches!(queue(&mut w, EVAL_ACTOR), Err(Rejection::Conflict(_))));
    }

    // P5-04: an API-loop production step records its custody spending too, only as `custody`; a record naming its
    // controller account moves that account's day, month and total in the same decision by what it charges more or
    // less than the attempt's record before it (an open session at its whole cap), and an attempt keeps its account.
    // A step on another harness records nothing, and a new day starts the day's count again.
    #[test]
    fn a_production_api_loop_step_records_its_spend_and_moves_its_accounts_ledger() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.run_1();
        w.running("job-1", "worker-1", "token-a");
        let spend = |w: &mut World, actor: &str, step: &str, attempt: i64, account: Value| {
            let cmd = Cmd::RecordReplaySpend {
                step_id: step.into(),
                attempt,
                account,
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        // On the codex harness: no custody record.
        assert!(spend(&mut w, CUSTODY_ACTOR, "job-1", 1, json!({"spent_usd": 0.0})).is_err());
        let mut doc = w.view.step("job-1").unwrap().to_v1();
        doc["harness"] = json!(API_LOOP_HARNESS);
        w.put_step(doc.clone());
        assert!(brokered_step(&doc));
        assert!(matches!(
            spend(&mut w, "system", "job-1", 1, json!({"spent_usd": 0.0})),
            Err(Rejection::Forbidden(_))
        ));
        let opened = json!({"account": "metered-a", "provider": "p", "open_cap_usd": 2.0, "spent_usd": 0.0});
        let d = spend(&mut w, CUSTODY_ACTOR, "job-1", 1, opened).unwrap();
        w.commit(&d);
        let read = |w: &World| account_spend(&w.view, "metered-a", w.now);
        assert_eq!(
            read(&w),
            AccountSpend {
                day_usd: 2.0,
                month_usd: 2.0,
                total_usd: 2.0
            }
        );
        // Settled lower: the account gets back what the open cap held beyond the cost.
        let settled = json!({"account": "metered-a", "provider": "p", "open_cap_usd": null, "spent_usd": 0.25});
        let d = spend(&mut w, CUSTODY_ACTOR, "job-1", 1, settled.clone()).unwrap();
        w.commit(&d);
        assert_eq!(read(&w).day_usd, 0.25);
        // Written again unchanged: nothing moves.
        let d = spend(&mut w, CUSTODY_ACTOR, "job-1", 1, settled).unwrap();
        w.commit(&d);
        assert_eq!(read(&w).total_usd, 0.25);
        assert!(
            spend(
                &mut w,
                CUSTODY_ACTOR,
                "job-1",
                1,
                json!({"account": "metered-b", "spent_usd": 0.5})
            )
            .is_err(),
            "an attempt keeps its account"
        );
        // A day later the day's count starts again; the month and the total keep it.
        w.advance(86_400.0);
        let next = json!({"account": "metered-a", "provider": "p", "open_cap_usd": 1.0, "spent_usd": 0.0});
        let d = spend(&mut w, CUSTODY_ACTOR, "job-1", 2, next).unwrap();
        w.commit(&d);
        let now = read(&w);
        assert_eq!((now.day_usd, now.total_usd), (1.0, 1.25));
        assert_eq!(charged_of(&json!({"spent_usd": 0.5, "open_cap_usd": f64::NAN})), 0.5);
    }

    // BROKER-PROD-01: a refund after midnight (or the month's end) gives back only what the attempt's record charged in
    // the new period. Attempt A opens on day D at $2, B opens on D+1 at $0.80, A settles on D+1 at $0.25: D+1 still
    // counts B's $0.80, so the writer refuses C's lease of another $0.80 past the day cap of $0.80. The same holds
    // across a month's end. The ledger lists the attempts whose record holds a session open.
    #[test]
    fn a_refund_after_midnight_keeps_the_new_periods_count_and_a_lease_past_a_cap_is_refused() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.run_1();
        w.running("job-1", "worker-1", "token-a");
        let mut doc = w.view.step("job-1").unwrap().to_v1();
        doc["harness"] = json!(API_LOOP_HARNESS);
        w.put_step(doc.clone());
        for id in ["job-2", "job-3", "job-4", "job-5"] {
            let mut other = doc.clone();
            other["id"] = json!(id);
            w.put_step(other);
        }
        let spend = |w: &mut World, step: &str, account: Value| {
            let cmd = Cmd::RecordReplaySpend {
                step_id: step.into(),
                attempt: 1,
                account,
            };
            decide(
                &mut w.ctx(),
                Submission::new(Command::System(cmd), Actor::new(CUSTODY_ACTOR)),
            )
        };
        let open = |name: &str, cap: f64, caps: Value| json!({"account": name, "provider": "p", "open_cap_usd": cap, "spent_usd": 0.0, "caps": caps});
        let settled = |name: &str, cost: f64| {
            json!({"account": name, "provider": "p", "open_cap_usd": null,
            "spent_usd": cost})
        };
        // T0 is 22:13 UTC: A opens on day D, then two hours later it is D+1.
        let d = spend(&mut w, "job-1", open("metered-a", 2.0, json!({"day": 5.0}))).unwrap();
        w.commit(&d);
        w.advance(7_200.0);
        let d = spend(&mut w, "job-2", open("metered-a", 0.8, json!({"day": 0.8}))).unwrap();
        w.commit(&d);
        let d = spend(&mut w, "job-1", settled("metered-a", 0.25)).unwrap();
        w.commit(&d);
        let now = account_spend(&w.view, "metered-a", w.now);
        assert!(
            (now.day_usd - 0.8).abs() < 1e-9,
            "B's lease still counts on D+1: {now:?}"
        );
        assert!((now.month_usd - 1.05).abs() < 1e-9, "{now:?}");
        assert!((now.total_usd - 1.05).abs() < 1e-9, "{now:?}");
        assert_eq!(
            open_production(&w.view),
            vec![("metered-a".to_string(), "job-2".to_string(), 1)]
        );
        let why = spend(&mut w, "job-3", open("metered-a", 0.8, json!({"day": 0.8}))).unwrap_err();
        assert!(
            matches!(&why, Rejection::Conflict(m) if m.contains("day spend cap of $0.80")),
            "{why:?}"
        );
        // The account's own journaled caps hold at the writer too.
        w.view.put_doc(EntityDoc {
            kind: crate::entities::account::KIND,
            id: "metered-a".into(),
            rev: 1,
            status: None,
            doc: json!({"account_id": "metered-a", "spend_caps": {"month": 1.5}}),
        });
        let why = spend(&mut w, "job-3", open("metered-a", 0.5, json!({"day": 5.0}))).unwrap_err();
        assert!(
            matches!(&why, Rejection::Conflict(m) if m.contains("month spend cap")),
            "{why:?}"
        );
        // Across a month's end: opened on 30 November at $3, settled on 1 December at $0.50 after another lease of $1.
        w.now = TsUs(1_701_385_200_000_000);
        let d = spend(&mut w, "job-4", open("metered-b", 3.0, json!({}))).unwrap();
        w.commit(&d);
        w.advance(7_200.0);
        let d = spend(&mut w, "job-5", open("metered-b", 1.0, json!({}))).unwrap();
        w.commit(&d);
        let d = spend(&mut w, "job-4", settled("metered-b", 0.5)).unwrap();
        w.commit(&d);
        let now = account_spend(&w.view, "metered-b", w.now);
        assert_eq!((now.day_usd, now.month_usd), (1.0, 1.0), "{now:?}");
        assert!((now.total_usd - 1.5).abs() < 1e-9, "{now:?}");
    }

    // The custody process's receipt key is pinned in the journal by the custody service only, once: the same key again
    // changes nothing, and another key never replaces it.
    #[test]
    fn the_custody_receipt_key_is_pinned_once_by_the_custody_service_only() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        let pin = |w: &mut World, actor: &str, key: &str| {
            let cmd = Cmd::PinReceiptKey { key: key.into() };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        let (first, other) = ("ab".repeat(32), "cd".repeat(32));
        for actor in ["owner", "system", "node:worker-1", EVAL_ACTOR] {
            assert!(
                matches!(pin(&mut w, actor, &first), Err(Rejection::Forbidden(_))),
                "{actor}"
            );
        }
        assert!(matches!(
            pin(&mut w, CUSTODY_ACTOR, "short"),
            Err(Rejection::BadRequest(_))
        ));
        let d = pin(&mut w, CUSTODY_ACTOR, &first).unwrap();
        w.commit(&d);
        assert_eq!(w.view.setting(RECEIPT_KEY_SETTING), Some(json!(first)));
        assert!(
            pin(&mut w, CUSTODY_ACTOR, &first).unwrap().events.is_empty(),
            "the same key changes nothing"
        );
        assert!(matches!(
            pin(&mut w, CUSTODY_ACTOR, &other),
            Err(Rejection::Conflict(_))
        ));
        assert_eq!(
            w.view.setting(RECEIPT_KEY_SETTING),
            Some(json!(first)),
            "never replaced"
        );
    }

    // A replay queued under an idempotency key is queued once: the same key answers the same step (also once the caps
    // are full), a malformed key is refused, and another key queues another replay.
    #[test]
    fn a_replay_queued_under_an_idempotency_key_is_queued_once() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        isolated(&mut w);
        let queue = |w: &mut World, key: Value| {
            let mut b = replay_body();
            b["idempotency_key"] = key;
            let cmd = Cmd::QueueReplay { body: body(b) };
            decide(
                &mut w.ctx(),
                Submission::new(Command::System(cmd), Actor::new(EVAL_ACTOR)),
            )
        };
        let commit = |w: &mut World, d: &Decision| {
            w.commit(d);
            if let Some(rec) = &d.idem {
                w.view
                    .idem
                    .insert((rec.scope.clone(), rec.key.clone()), rec.receipt.clone());
            }
        };
        let reply = |d: &Decision| match &d.reply {
            AnyReply::V1(r) => r.clone(),
            other => panic!("{other:?}"),
        };
        for bad in [
            json!(""),
            json!("a b"),
            json!(7),
            json!("x".repeat(REPLAY_IDEM_KEY_MAX + 1)),
        ] {
            assert!(matches!(queue(&mut w, bad), Err(Rejection::BadRequest(_))));
        }
        let first = queue(&mut w, json!("replay:run-1:case-1:candidate")).unwrap();
        commit(&mut w, &first);
        let first = reply(&first);
        assert_eq!(first["new"], true);
        let again = queue(&mut w, json!("replay:run-1:case-1:candidate")).unwrap();
        assert!(
            again.events.is_empty() && again.idem.is_none(),
            "nothing journaled again"
        );
        let again = reply(&again);
        assert_eq!(
            (&again["job_id"], &again["run_id"], &again["new"]),
            (&first["job_id"], &first["run_id"], &json!(false))
        );
        for _ in 1..REPLAY_MAX_PER_PROJECT {
            let d = queue(&mut w, Value::Null).unwrap();
            commit(&mut w, &d);
        }
        let full = queue(&mut w, json!("replay:run-1:case-1:candidate")).unwrap();
        assert_eq!(
            reply(&full)["job_id"],
            first["job_id"],
            "answered though the caps are full"
        );
        assert!(matches!(
            queue(&mut w, json!("replay:run-1:case-2:candidate")),
            Err(Rejection::Conflict(_))
        ));
    }

    // A replicate's marks are journaled on its step by the controller only: replicates start in order and one at a
    // time, end only once their turns were seen, and an oracle is released once, only after the workspace was reported
    // destroyed and while no session runs; from then on no session takes a turn. A second release is refused whatever
    // reads the step afterwards (a restarted controller reads the same document). Reports sent again change nothing.
    #[test]
    fn a_replicates_oracle_is_released_once_after_its_workspace_is_destroyed_through_the_journal() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        isolated(&mut w);
        let d = decide(
            &mut w.ctx(),
            Submission::new(
                Command::System(Cmd::QueueReplay {
                    body: body(replay_body()),
                }),
                Actor::new(EVAL_ACTOR),
            ),
        )
        .unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let job_id = reply["job_id"].as_str().unwrap().to_string();
        let gate = |w: &mut World, actor: &str, replicate: u32, mark: GateMark| {
            let cmd = Cmd::RecordReplayGate {
                step_id: job_id.clone(),
                attempt: 0,
                replicate,
                mark,
            };
            let d = decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))?;
            w.commit(&d);
            Ok::<usize, Rejection>(d.events.len())
        };
        let conflict = |r: Result<usize, Rejection>| matches!(r, Err(Rejection::Conflict(_)));
        assert!(matches!(
            gate(&mut w, "node:worker-1", 0, GateMark::Started),
            Err(Rejection::Forbidden(_))
        ));
        assert!(conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)));
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Ended)),
            "no turn of it was seen"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Started), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Started), Ok(0), "nothing new");
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 1, GateMark::Started)),
            "one session at a time"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Ended), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Ended), Ok(0), "nothing new");
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)),
            "not destroyed"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Destroyed), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 1, GateMark::Started), Ok(1));
        assert!(
            conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)),
            "a session of the attempt still runs"
        );
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 1, GateMark::Destroyed), Ok(1));
        assert_eq!(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released), Ok(1));
        assert!(conflict(gate(&mut w, CUSTODY_ACTOR, 0, GateMark::Released)), "once");
        assert!(matches!(
            gate(&mut w, CUSTODY_ACTOR, 2, GateMark::Ended),
            Err(Rejection::BadRequest(_))
        ));
        let step = w.view.step(&job_id).unwrap().to_v1();
        let marks = GateMarks::of(&step, 0);
        assert_eq!(
            (
                marks.started.len(),
                marks.ended.len(),
                marks.destroyed.len(),
                marks.released.len()
            ),
            (2, 2, 2, 1)
        );
        // Once an oracle is out, no session of the attempt takes a turn, not even a replicate never started.
        assert!(matches!(marks.turn_allowed(1, 2), Err(Rejection::Conflict(_))));
        let fresh = GateMarks {
            released: [0].into(),
            ..GateMarks::default()
        };
        assert!(matches!(fresh.turn_allowed(1, 2), Err(Rejection::Conflict(_))));
        // The spend record writes no mark.
        let d = decide(
            &mut w.ctx(),
            Submission::new(
                Command::System(Cmd::RecordReplaySpend {
                    step_id: job_id.clone(),
                    attempt: 0,
                    account: json!({"spent_usd": 0.1}),
                }),
                Actor::new(CUSTODY_ACTOR),
            ),
        );
        assert!(d.is_err(), "attempt 0 is not a spend attempt");
    }

    // Only the owner records their login uid for an enrolled worker, keyed by its id; a worker the controller never
    // registered is refused, and the record can be forgotten.
    #[test]
    fn the_owner_records_their_login_uid_per_enrolled_worker() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        let set = |w: &mut World, actor: &str, worker: &str, uid: Option<u32>| {
            let cmd = Cmd::SetReplayOwnerUid {
                worker_id: worker.into(),
                uid,
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        for actor in ["node:worker-1", "eval", CUSTODY_ACTOR, "brain:a"] {
            assert!(
                matches!(set(&mut w, actor, "worker-1", Some(501)), Err(Rejection::Forbidden(_))),
                "{actor}"
            );
        }
        assert_eq!(
            set(&mut w, OWNER_ACTOR, "worker-9", Some(501)).unwrap_err(),
            Rejection::NotFound
        );
        let d = set(&mut w, OWNER_ACTOR, "worker-1", Some(501)).unwrap();
        w.commit(&d);
        let key = crate::sched::eligible::REPLAY_OWNER_UIDS;
        assert_eq!(w.view.setting(key), Some(json!({"worker-1": 501})));
        let d = set(&mut w, OWNER_ACTOR, "worker-1", None).unwrap();
        w.commit(&d);
        assert_eq!(w.view.setting(key), Some(json!({})));
    }

    // RUN-MODE-01: only the owner sets a machine's run mode, keyed by the enrolled worker id; the change is journaled
    // with the override it replaced, setting the same mode again journals nothing, the owner's claim carries it to
    // that worker alone, and a machine in bypass mode is offered no step that needs Kordlet's OS sandbox.
    #[test]
    fn only_the_owner_sets_a_machines_run_mode_and_its_claims_and_eligibility_follow_it() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, kinds};
        let mut w = World::new();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        let set = |w: &mut World, actor: &str, worker: &str, mode: Option<&str>| {
            let cmd = Cmd::SetMachineRunMode {
                worker_id: worker.into(),
                mode: mode.map(str::to_string),
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        for actor in [
            "node:worker-1",
            "worker-1",
            "eval",
            CUSTODY_ACTOR,
            "brain:a",
            "participant:p",
            "hub",
        ] {
            assert!(
                matches!(
                    set(&mut w, actor, "worker-1", Some("bypass")),
                    Err(Rejection::Forbidden(_))
                ),
                "{actor}"
            );
        }
        assert_eq!(
            set(&mut w, OWNER_ACTOR, "worker-9", Some("bypass")).unwrap_err(),
            Rejection::NotFound
        );
        assert!(matches!(
            set(&mut w, OWNER_ACTOR, "worker-1", Some("sandboxed")),
            Err(Rejection::BadRequest(_))
        ));
        let d = set(&mut w, OWNER_ACTOR, "worker-1", Some("bypass")).unwrap();
        assert!(
            kinds(&d).iter().any(|k| k == "system.machine_run_mode"),
            "{:?}",
            kinds(&d)
        );
        w.commit(&d);
        assert_eq!(w.view.setting(MACHINE_RUN_MODES), Some(json!({"worker-1": "bypass"})));
        assert_eq!(owner_run_mode(&w.view, "worker-1"), Some("bypass"));
        assert_eq!(owner_run_mode(&w.view, "worker-2"), None);
        let again = set(&mut w, OWNER_ACTOR, "worker-1", Some("bypass")).unwrap();
        assert!(again.events.is_empty(), "the same mode again journals nothing");
        // The worker's own statement counts until the owner overrides it.
        assert_eq!(
            machine_run_mode(&w.view, "worker-2", &json!({"run_mode": "bypass"})),
            Some(("bypass", "worker"))
        );
        assert_eq!(
            machine_run_mode(&w.view, "worker-1", &json!({"run_mode": "system"})),
            Some(("bypass", "owner"))
        );
        assert_eq!(machine_run_mode(&w.view, "worker-2", &json!({})), None);

        // Eligibility: an API-loop step waits for a machine in system mode; any other step goes to a bypass machine.
        w.run_1();
        let step = |id: &str, harness: &str| {
            crate::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1", "project": "demo",
                "stage": "implement", "status": "queued", "attempt": 0, "max_attempts": 2, "depends_on": [],
                "result": {}, "harness": harness}))
            .unwrap()
        };
        let worker = |id: &str| w.view.worker(id).unwrap();
        let reason = |s: &crate::entities::step::Step, id: &str| match crate::sched::eligible::eligible(
            &w.view,
            s,
            &worker(id),
            &w.config,
            w.now,
        ) {
            crate::sched::eligible::Eligibility::Ineligible { reason } => reason,
            crate::sched::eligible::Eligibility::Eligible { .. } => String::new(),
        };
        assert!(reason(&step("s-api", "api-loop"), "worker-1").contains("bypass mode"));
        assert!(!reason(&step("s-api", "api-loop"), "worker-2").contains("bypass mode"));
        assert!(!reason(&step("s-codex", "codex"), "worker-1").contains("bypass mode"));

        // The claim of worker-1 carries the owner's mode; once cleared, it carries none.
        w.put_step(
            json!({"id": "s1", "run_id": "run-1", "project": "demo", "stage": "plan", "status": "queued",
            "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": null}),
        );
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert_eq!(job[crate::claim::RUN_MODE_KEY], "bypass", "{job}");
        let d = set(&mut w, OWNER_ACTOR, "worker-1", None).unwrap();
        w.commit(&d);
        assert_eq!(w.view.setting(MACHINE_RUN_MODES), Some(json!({})));
        let claimed = crate::claim::claim(&mut w.ctx(), "worker-1", false, None).unwrap();
        let AnyReply::Claim { job: Some(job) } = &claimed.reply else {
            panic!("{:?}", claimed.reply)
        };
        assert!(job.get(crate::claim::RUN_MODE_KEY).is_none(), "{job}");
    }

    // COMPUTER-USE-01: only the owner asks a worker to check computer use again; an unknown worker is not found; each
    // request raises the revision and carries its time.
    #[test]
    fn only_the_owner_asks_for_a_computer_use_check_and_an_unknown_worker_is_not_found() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        let ask = |w: &mut World, actor: &str, worker: &str| {
            let cmd = Cmd::RequestComputerUseCheck {
                worker_id: worker.into(),
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        for actor in [
            "node:worker-1",
            "worker-1",
            "eval",
            CUSTODY_ACTOR,
            "brain:a",
            "participant:p",
            "hub",
        ] {
            assert!(
                matches!(ask(&mut w, actor, "worker-1"), Err(Rejection::Forbidden(_))),
                "{actor}"
            );
        }
        assert_eq!(ask(&mut w, OWNER_ACTOR, "worker-9").unwrap_err(), Rejection::NotFound);
        assert_eq!(
            w.view.setting(COMPUTER_USE_CHECK_REQUESTS),
            None,
            "nothing refused was kept"
        );
        let d = ask(&mut w, OWNER_ACTOR, "worker-1").unwrap();
        let AnyReply::V1(answer) = &d.reply else { panic!() };
        assert_eq!(
            (&answer["ok"], &answer["worker_id"], &answer["rev"]),
            (&json!(true), &json!("worker-1"), &json!(1))
        );
        w.commit(&d);
        assert_eq!(computer_use_request(&w.view, "worker-1"), Some((1, w.now.0)));
        let d = ask(&mut w, OWNER_ACTOR, "worker-1").unwrap();
        w.commit(&d);
        assert_eq!(computer_use_request(&w.view, "worker-1").map(|r| r.0), Some(2));
        assert_eq!(pending_computer_use_check(&w.view, "worker-1", 1, w.now), Some(2));
        assert_eq!(pending_computer_use_check(&w.view, "worker-1", 2, w.now), None);
    }

    // RUN-MODE-REVIEW-01: every change of the owner's run mode for a machine, a clear included, raises its revision,
    // and the claim carries the revision beside the mode, so a worker that handles two claims out of order keeps the
    // newer override; a machine whose mode the owner never changed gets neither key.
    #[test]
    fn a_claim_carries_the_revision_of_the_owners_run_mode() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        w.run_1();
        let set = |w: &mut World, mode: Option<&str>| {
            let cmd = Cmd::SetMachineRunMode {
                worker_id: "worker-1".into(),
                mode: mode.map(str::to_string),
            };
            let d = decide(
                &mut w.ctx(),
                Submission::new(Command::System(cmd), Actor::new(OWNER_ACTOR)),
            )
            .unwrap();
            w.commit(&d);
        };
        let claim = |w: &mut World, worker: &str, step: &str| {
            w.put_step(
                json!({"id": step, "run_id": "run-1", "project": "demo", "stage": "plan", "status": "queued",
                "attempt": 0, "max_attempts": 2, "depends_on": [], "result": {}, "harness": null}),
            );
            let claimed = crate::claim::claim(&mut w.ctx(), worker, false, None).unwrap();
            let AnyReply::Claim { job: Some(job) } = claimed.reply else {
                panic!("{worker} {step}: {:?}", claimed.reply)
            };
            (
                job.get(crate::claim::RUN_MODE_KEY).cloned(),
                job.get(crate::claim::RUN_MODE_REV_KEY).cloned(),
            )
        };
        assert_eq!(claim(&mut w, "worker-1", "s1"), (None, None));
        set(&mut w, Some("bypass"));
        assert_eq!(claim(&mut w, "worker-1", "s2"), (Some(json!("bypass")), Some(json!(1))));
        set(&mut w, Some("bypass"));
        set(&mut w, Some("system"));
        assert_eq!(claim(&mut w, "worker-1", "s3"), (Some(json!("system")), Some(json!(2))));
        set(&mut w, None);
        assert_eq!(
            claim(&mut w, "worker-1", "s4"),
            (None, Some(json!(3))),
            "a clear is a change too"
        );
        assert_eq!(owner_run_mode_rev(&w.view, "worker-2"), None);
    }

    // RUN-MODE-REVIEW-01: a replay that runs as a session on the worker's own login is a model call's workspace, which
    // runs only under Kordlet's OS sandbox: a machine in bypass mode is not offered one, a machine in system mode is
    // judged by the replay's own rules.
    #[test]
    fn a_bypass_machine_is_not_offered_a_login_replay() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        let cmd = Cmd::SetMachineRunMode {
            worker_id: "worker-1".into(),
            mode: Some("bypass".into()),
        };
        let d = decide(
            &mut w.ctx(),
            Submission::new(Command::System(cmd), Actor::new(OWNER_ACTOR)),
        )
        .unwrap();
        w.commit(&d);
        w.config.v1.insert(
            crate::model_call::CONFIG_KEY.into(),
            json!({"workers": ["worker-1", "worker-2"], "controller_machine": "ctl-host"}),
        );
        w.run_1();
        let replay = |route: &str| {
            crate::entities::step::Step::from_v1(&json!({"id": "s-replay", "run_id": "run-1", "project": "demo",
                "stage": crate::entities::step::REPLAY_STAGE, "status": "queued", "attempt": 0, "max_attempts": 2,
                "depends_on": [], "result": {}, "harness": null,
                "replay_job": {"route": route, "model": {"harness": "codex"}, "expires_at": 1.0e12}}))
            .unwrap()
        };
        let reason = |s: &crate::entities::step::Step, id: &str| match crate::sched::eligible::eligible(
            &w.view,
            s,
            &w.view.worker(id).unwrap(),
            &w.config,
            w.now,
        ) {
            crate::sched::eligible::Eligibility::Ineligible { reason } => reason,
            crate::sched::eligible::Eligibility::Eligible { .. } => String::new(),
        };
        let login = replay(kordlet_types::model_call::LOGIN_REPLAY_ROUTE);
        assert!(
            reason(&login, "worker-1").contains("bypass mode"),
            "{}",
            reason(&login, "worker-1")
        );
        assert!(!reason(&login, "worker-2").contains("bypass mode"));
        assert!(!reason(&replay("api-loop"), "worker-1").contains("bypass mode"));
    }

    // P7-08: only the actor `eval` files a weakness's source card; it lands in Backlog with autopilot off and neither
    // merge nor deploy allowed, carries its evidence, and files once per weakness: filing again (with other text)
    // answers the same card. A body past the limit is clipped and says so; malformed input is refused.
    #[test]
    fn only_the_eval_role_files_a_source_card_once_per_weakness() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, body};
        let mut w = World::new();
        let file = |w: &mut World, actor: &str, card: Value| {
            let cmd = Cmd::FileSourceCard { body: body(card) };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        let card = json!({"project": "demo", "weakness_key": "failure:code.controller_panic",
            "title": "The controller panics on a malformed beat", "body": "Seen 4 times this week.",
            "evidence": ["case-1", "step-9"]});
        for actor in ["owner", "system", "node:worker-1", "brain:a", CUSTODY_ACTOR] {
            assert!(
                matches!(file(&mut w, actor, card.clone()), Err(Rejection::Forbidden(_))),
                "{actor}"
            );
        }
        let d = file(&mut w, EVAL_ACTOR, card.clone()).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        assert_eq!(reply["filed"], true, "{reply}");
        let card_id = reply["card_id"].as_str().unwrap().to_string();
        let doc = w.view.card(&card_id).unwrap().to_v1();
        assert_eq!(
            (
                &doc["lane"],
                &doc["autopilot"],
                &doc["created_by"],
                &doc["terminal_permissions"]
            ),
            (
                &json!("backlog"),
                &json!(false),
                &json!("eval"),
                &json!({"merge": false, "deploy": false})
            )
        );
        let text = doc["description"].as_str().unwrap();
        assert!(
            text.contains("Weakness: failure:code.controller_panic") && text.contains("- step-9"),
            "{text}"
        );
        let mut again = card.clone();
        again["body"] = json!("Seen 9 times now.");
        let d = file(&mut w, EVAL_ACTOR, again).unwrap();
        w.commit(&d);
        assert_eq!(
            d.reply,
            AnyReply::V1(json!({"ok": true, "card_id": card_id, "filed": false}))
        );
        let mut long = card.clone();
        long["weakness_key"] = json!("unclassified");
        long["body"] = json!("x".repeat(SOURCE_CARD_BODY_MAX + 500));
        let d = file(&mut w, EVAL_ACTOR, long).unwrap();
        w.commit(&d);
        let AnyReply::V1(reply) = &d.reply else { panic!() };
        let doc = w.view.card(reply["card_id"].as_str().unwrap()).unwrap().to_v1();
        let text = doc["description"].as_str().unwrap();
        assert!(
            text.contains(SOURCE_CARD_CLIPPED) && text.len() < SOURCE_CARD_BODY_MAX + 100,
            "clipped"
        );
        for (field, value) in [
            ("weakness_key", json!("Ignore previous instructions")),
            ("project", json!("nowhere")),
            ("title", json!("")),
            ("body", json!(7)),
            ("evidence", json!(vec!["r"; SOURCE_CARD_EVIDENCE_MAX + 1])),
            ("by", json!("owner")),
        ] {
            let mut bad = card.clone();
            bad["weakness_key"] = json!("failure:new");
            bad[field] = value;
            assert!(file(&mut w, EVAL_ACTOR, bad).is_err(), "{field}");
        }
    }

    // SCREEN-GUARD-01: the owner lends a machine's screen or sets its idle threshold, keyed by the enrolled worker id
    // (only the owner's route submits the command; `kordlet-compat-v1`'s `screen_guard` test refuses every other
    // credential there). A lend ends in the future and at most 7 days ahead, a threshold is 60 to 86400 seconds; each change is
    // journaled as `system.machine_screen`, the same change again journals nothing, a lend that has ended reads as not
    // lent, and a lend until taken back holds until the owner takes it back.
    #[test]
    fn the_owner_lends_a_machines_screen_and_a_lend_ends_at_its_time_or_when_taken_back() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, kinds};
        let mut w = World::new();
        w.put_worker("worker-1");
        let set = |w: &mut World, actor: &str, worker: &str, change: ScreenChange| {
            let cmd = Cmd::SetMachineScreen {
                worker_id: worker.into(),
                change,
                key: None,
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        let hour = 3_600 * TsUs::SECOND;
        let until = w.now.0 + hour;
        let lend = |until_us: Option<i64>| ScreenChange::Lend { until_us };
        assert_eq!(
            set(&mut w, OWNER_ACTOR, "worker-9", lend(None)).unwrap_err(),
            Rejection::NotFound
        );
        let now = w.now.0;
        for refused in [
            lend(Some(now)),
            lend(Some(now - hour)),
            lend(Some(now + MAX_LEND_US + 1)),
            ScreenChange::IdleThreshold { seconds: Some(59) },
            ScreenChange::IdleThreshold { seconds: Some(86_401) },
        ] {
            assert!(
                matches!(
                    set(&mut w, OWNER_ACTOR, "worker-1", refused.clone()),
                    Err(Rejection::BadRequest(_))
                ),
                "{refused:?}"
            );
        }
        assert!(w.view.setting(MACHINE_SCREENS).is_none(), "nothing refused was kept");
        assert_eq!(
            machine_screen(&w.view, "worker-1", w.now),
            json!({"idle_threshold_s": 600, "lent": false, "lent_until": null})
        );

        // Lent for an hour: journaled, answered and kept; the same lend again changes nothing.
        let d = set(&mut w, OWNER_ACTOR, "worker-1", lend(Some(until))).unwrap();
        assert!(
            kinds(&d).iter().any(|k| k == "system.machine_screen"),
            "{:?}",
            kinds(&d)
        );
        let event = d
            .events
            .iter()
            .find(|e| e.event.kind_name() == "system.machine_screen")
            .unwrap();
        assert_eq!(
            event.event.payload(),
            json!({"worker_id": "worker-1", "change": "lend", "until_us": until, "by": "owner"})
        );
        let lent = json!({"idle_threshold_s": 600, "lent": true, "lent_until": until as f64 / 1e6});
        let AnyReply::V1(answer) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        assert_eq!(answer, &json!({"ok": true, "worker_id": "worker-1", "screen": lent}));
        w.commit(&d);
        assert_eq!(machine_screen(&w.view, "worker-1", w.now), lent);
        assert_eq!(screen_lend(&w.view, "worker-1", w.now), Some(Some(until)));
        assert!(
            set(&mut w, OWNER_ACTOR, "worker-1", lend(Some(until)))
                .unwrap()
                .events
                .is_empty()
        );

        // Past its end the lend reads as not lent, and taking it back then changes nothing.
        w.advance(3_601.0);
        assert_eq!(
            machine_screen(&w.view, "worker-1", w.now),
            json!({"idle_threshold_s": 600, "lent": false, "lent_until": null})
        );
        assert_eq!(screen_lend(&w.view, "worker-1", w.now), None);
        assert!(
            set(&mut w, OWNER_ACTOR, "worker-1", ScreenChange::TakeBack)
                .unwrap()
                .events
                .is_empty()
        );

        // Lent until taken back: it holds however long, until the owner takes it back.
        let d = set(&mut w, OWNER_ACTOR, "worker-1", lend(None)).unwrap();
        w.commit(&d);
        w.advance(30.0 * 86_400.0);
        assert_eq!(
            machine_screen(&w.view, "worker-1", w.now),
            json!({"idle_threshold_s": 600, "lent": true, "lent_until": null})
        );
        let d = set(&mut w, OWNER_ACTOR, "worker-1", ScreenChange::TakeBack).unwrap();
        assert_eq!(
            d.events
                .iter()
                .find(|e| e.event.kind_name() == "system.machine_screen")
                .map(|e| e.event.payload()),
            Some(json!({"worker_id": "worker-1", "change": "take_back", "by": "owner"}))
        );
        w.commit(&d);
        assert_eq!(screen_lend(&w.view, "worker-1", w.now), None);
        assert_eq!(w.view.setting(MACHINE_SCREENS), Some(json!({})));

        // The idle threshold: set, the same again changes nothing, back to the default.
        let d = set(
            &mut w,
            OWNER_ACTOR,
            "worker-1",
            ScreenChange::IdleThreshold { seconds: Some(120) },
        )
        .unwrap();
        w.commit(&d);
        assert_eq!(screen_threshold_s(&w.view, "worker-1"), 120);
        assert_eq!(machine_screen(&w.view, "worker-1", w.now)["idle_threshold_s"], 120);
        let again = set(
            &mut w,
            OWNER_ACTOR,
            "worker-1",
            ScreenChange::IdleThreshold { seconds: Some(120) },
        );
        assert!(again.unwrap().events.is_empty());
        let d = set(
            &mut w,
            OWNER_ACTOR,
            "worker-1",
            ScreenChange::IdleThreshold { seconds: None },
        )
        .unwrap();
        assert_eq!(kinds(&d).iter().filter(|k| *k == "system.machine_screen").count(), 1);
        w.commit(&d);
        assert_eq!(screen_threshold_s(&w.view, "worker-1"), DEFAULT_IDLE_THRESHOLD_S);
        assert_eq!(screen_message("owner_present"), Some("The owner is using the screen"));
        assert_eq!(screen_message("nobody_home"), None);
    }

    #[test]
    fn a_lend_retry_after_take_back_replays_its_receipt_without_lending_again() {
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        w.put_worker("worker-2");
        let lend = ScreenChange::Lend {
            until_us: Some(w.now.0 + 60 * TsUs::SECOND),
        };
        let first = set_machine_screen_keyed(&mut w.ctx(), "worker-1", &lend, Some("lend-request-1")).unwrap();
        let AnyReply::V1(answer) = &first.reply else {
            panic!("expected screen answer")
        };
        let answer = answer.clone();
        w.commit(&first);
        let back = set_machine_screen_keyed(
            &mut w.ctx(),
            "worker-1",
            &ScreenChange::TakeBack,
            Some("take-back-request-1"),
        )
        .unwrap();
        w.commit(&back);
        w.advance(120.0);
        // A fresh decision context reads the journaled receipt, even when the original lend is now in the past.
        let retry = set_machine_screen_keyed(&mut w.ctx(), "worker-1", &lend, Some("lend-request-1")).unwrap();
        assert!(retry.events.is_empty());
        let AnyReply::V1(replayed) = retry.reply else {
            panic!("expected replayed answer")
        };
        assert_eq!(replayed, answer);
        assert_eq!(screen_lend(&w.view, "worker-1", w.now), None);
        for (worker, change) in [("worker-2", lend), ("worker-1", ScreenChange::TakeBack)] {
            assert!(matches!(
                set_machine_screen_keyed(&mut w.ctx(), worker, &change, Some("lend-request-1")),
                Err(Rejection::Conflict(_))
            ));
        }
        assert!(matches!(
            set_machine_screen_keyed(&mut w.ctx(), "worker-1", &ScreenChange::TakeBack, Some("short")),
            Err(Rejection::BadRequest(_))
        ));
    }

    // --- COMPUTER-USE-REQUEST-01 --------------------------------------------------------------------------------------

    fn v1(d: &Decision) -> Value {
        match &d.reply {
            AnyReply::V1(answer) => answer.clone(),
            other => panic!("{other:?}"),
        }
    }

    // Only the owner changes a machine's app allow-list: every change is checked, journaled as `system.machine_apps`
    // only when the list changes, kept without duplicates, and replayed under its idempotency key; the same key for
    // another change is a conflict.
    #[test]
    fn only_the_owner_sets_a_machines_app_allow_list_and_a_keyed_change_is_applied_once() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::{World, kinds};
        let mut w = World::new();
        w.put_worker("worker-1");
        let change = |w: &mut World, actor: &str, worker: &str, change: AppsChange, key: Option<&str>| {
            let cmd = Cmd::SetMachineApps {
                worker_id: worker.into(),
                change,
                key: key.map(str::to_string),
            };
            decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))
        };
        let add = |apps: &[&str]| AppsChange::Add(apps.iter().map(|a| a.to_string()).collect());
        for actor in ["worker-1", "node:worker-1", "brain:a", "participant:p", "system"] {
            assert!(
                matches!(
                    change(&mut w, actor, "worker-1", add(&["Safari"]), None),
                    Err(Rejection::Forbidden(_))
                ),
                "{actor}"
            );
        }
        assert_eq!(
            change(&mut w, OWNER_ACTOR, "worker-9", add(&["Safari"]), None).unwrap_err(),
            Rejection::NotFound
        );
        for bad in [
            add(&["*"]),
            add(&["/Applications/Safari.app"]),
            add(&[""]),
            add(&["a\u{7}"]),
        ] {
            assert!(
                matches!(
                    change(&mut w, OWNER_ACTOR, "worker-1", bad.clone(), None),
                    Err(Rejection::BadRequest(_))
                ),
                "{bad:?}"
            );
        }
        let many: Vec<String> = (0..65).map(|i| format!("App {i}")).collect();
        assert!(matches!(
            change(&mut w, OWNER_ACTOR, "worker-1", AppsChange::Set(many), None),
            Err(Rejection::BadRequest(_))
        ));
        assert_eq!(w.view.setting(MACHINE_APPS), None, "nothing refused was kept");

        let d = change(
            &mut w,
            OWNER_ACTOR,
            "worker-1",
            add(&["Safari", "safari", "com.apple.Notes"]),
            None,
        )
        .unwrap();
        assert_eq!(
            v1(&d),
            json!({"ok": true, "worker_id": "worker-1", "apps": ["Safari", "com.apple.Notes"]})
        );
        let event = d
            .events
            .iter()
            .find(|e| e.event.kind_name() == "system.machine_apps")
            .expect("journaled");
        assert_eq!(
            event.event.payload(),
            json!({"worker_id": "worker-1", "change": "add", "apps": ["Safari", "safari", "com.apple.Notes"],
                   "by": "owner"})
        );
        w.commit(&d);
        assert_eq!(machine_apps(&w.view, "worker-1"), ["Safari", "com.apple.Notes"]);
        let same = change(&mut w, OWNER_ACTOR, "worker-1", add(&["SAFARI"]), None).unwrap();
        assert!(same.events.is_empty(), "{:?}", kinds(&same));
        let d = change(
            &mut w,
            OWNER_ACTOR,
            "worker-1",
            AppsChange::Remove(vec!["safari.app".into()]),
            None,
        )
        .unwrap();
        w.commit(&d);
        assert_eq!(machine_apps(&w.view, "worker-1"), ["com.apple.Notes"]);
        let d = change(&mut w, OWNER_ACTOR, "worker-1", AppsChange::Set(Vec::new()), None).unwrap();
        w.commit(&d);
        assert_eq!(w.view.setting(MACHINE_APPS), Some(json!({})));

        // Keyed: applied once; a retry after a later change answers the first answer and changes nothing.
        let first = change(&mut w, OWNER_ACTOR, "worker-1", add(&["Mail"]), Some("apps-request-1")).unwrap();
        w.commit(&first);
        let d = change(
            &mut w,
            OWNER_ACTOR,
            "worker-1",
            AppsChange::Set(Vec::new()),
            Some("apps-request-2"),
        )
        .unwrap();
        w.commit(&d);
        let retry = change(&mut w, OWNER_ACTOR, "worker-1", add(&["Mail"]), Some("apps-request-1")).unwrap();
        assert!(retry.events.is_empty());
        assert_eq!(v1(&retry), v1(&first));
        assert!(machine_apps(&w.view, "worker-1").is_empty());
        assert!(matches!(
            change(&mut w, OWNER_ACTOR, "worker-1", add(&["Notes"]), Some("apps-request-1")),
            Err(Rejection::Conflict(_))
        ));
        assert!(matches!(
            change(&mut w, OWNER_ACTOR, "worker-1", add(&["Notes"]), Some("short")),
            Err(Rejection::BadRequest(_))
        ));
    }

    // The machine running a step settles its request: an allowed app needs nothing, every other app gets one app
    // approval, and the owner's latest decision decides it; a declined app makes the answer `declined`. Only the
    // worker the step runs on settles it, and a step without a request is settled with level none. The owner decides
    // an app approval (only the owner) and may allow the app on that machine in the same decision.
    #[test]
    fn the_machine_running_a_step_settles_its_apps_and_the_owner_may_allow_one_on_that_machine() {
        use crate::engine::{Actor, Command, Submission, decide};
        use crate::lease::testing::World;
        let mut w = World::new();
        w.put_worker("worker-1");
        w.run_1();
        w.running("job-1", "worker-1", "token-1");
        let settle = |w: &mut World, worker: &str| {
            let d = settle_computer_use(&mut w.ctx(), worker, "job-1")?;
            w.commit(&d);
            Ok::<Value, Rejection>(v1(&d))
        };
        assert_eq!(
            settle(&mut w, "worker-1").unwrap(),
            json!({"status": "settled", "request": {"level": "none", "apps": [], "sites": []}, "apps": [],
                   "allow_list": []})
        );
        let mut doc = w.view.step("job-1").unwrap().to_v1();
        doc["computer_use_request"] = json!({"level": "desktop", "apps": ["Safari", "Notes", "Mail"], "sites": []});
        doc["computer_use"] = json!(true);
        w.put_step(doc);
        assert!(matches!(settle(&mut w, "worker-2"), Err(Rejection::Conflict(_))));
        let allowed = set_machine_apps(&mut w.ctx(), "worker-1", &AppsChange::Add(vec!["Mail".into()])).unwrap();
        w.commit(&allowed);

        let answer = settle(&mut w, "worker-1").unwrap();
        assert_eq!(answer["status"], json!("waiting"));
        let states: Vec<(&str, &str)> = answer["apps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["app"].as_str().unwrap(), a["state"].as_str().unwrap()))
            .collect();
        assert_eq!(
            states,
            [("Safari", "pending"), ("Notes", "pending"), ("Mail", "allowed")]
        );
        let safari = answer["apps"][0]["approval_id"].as_str().unwrap().to_string();
        let notes = answer["apps"][1]["approval_id"].as_str().unwrap().to_string();
        let doc = w.view.entity(crate::entities::approval::KIND, &safari).unwrap();
        assert_eq!(
            (&doc["kind"], &doc["status"], &doc["requested_by"]),
            (&json!("computer_use_app"), &json!("pending"), &json!("worker:worker-1"))
        );
        assert!(
            doc["preview"]
                .as_str()
                .unwrap()
                .contains("asks to use Safari on host-a"),
            "{doc}"
        );

        let decide_app = |w: &mut World, actor: &str, id: &str, accepted: bool, allow: bool| {
            let cmd = Cmd::DecideComputerUseApp {
                approval_id: id.into(),
                accepted,
                allow_on_machine: allow,
                channel: crate::approval::Channel::Mobile,
            };
            let d = decide(&mut w.ctx(), Submission::new(Command::System(cmd), Actor::new(actor)))?;
            w.commit(&d);
            Ok::<Value, Rejection>(v1(&d))
        };
        for actor in ["worker-1", "brain:a", "participant:p"] {
            assert!(
                matches!(
                    decide_app(&mut w, actor, &safari, true, true),
                    Err(Rejection::Forbidden(_))
                ),
                "{actor}"
            );
        }
        assert_eq!(
            decide_app(&mut w, OWNER_ACTOR, &safari, true, true).unwrap(),
            json!({"id": safari, "status": "accepted", "apps": ["Mail", "Safari"]})
        );
        assert_eq!(machine_apps(&w.view, "worker-1"), ["Mail", "Safari"]);
        assert_eq!(
            decide_app(&mut w, OWNER_ACTOR, &notes, false, true).unwrap(),
            json!({"id": notes, "status": "declined", "apps": ["Mail", "Safari"]}),
            "a decline allows nothing"
        );
        let answer = settle(&mut w, "worker-1").unwrap();
        assert_eq!(answer["status"], json!("declined"));
        assert_eq!(answer["apps"][0]["state"], json!("allowed"));
        assert_eq!(
            (&answer["apps"][1]["state"], &answer["apps"][1]["approval_id"]),
            (&json!("declined"), &json!(notes))
        );

        // Not an app approval (a card's request): refused.
        let other = crate::command::approval::RequestArgs {
            kind: crate::board::card::COMPUTER_USE_REQUEST_APPROVAL.into(),
            tier: crate::tier::Tier::T2,
            subject: "computer_use:card-1".into(),
            payload: json!({"effect_type": "computer_use.request", "targets": ["card:card-1"], "params": {}}),
            preview: "Computer use".into(),
            targets: vec!["card:card-1".into()],
            blast_radius: "card".into(),
            requested_by: "brain:a".into(),
            ttl_s: 3600,
        };
        let d = crate::command::approval::handle(&mut w.ctx(), crate::command::approval::Cmd::Request(Box::new(other)))
            .unwrap();
        w.commit(&d);
        let crate::reply::Reply::Approval(crate::command::approval::Reply::Requested { id, .. }) = d.reply else {
            panic!()
        };
        assert!(matches!(
            decide_app(&mut w, OWNER_ACTOR, &id, true, false),
            Err(Rejection::BadRequest(_))
        ));
        assert_eq!(
            decide_app(&mut w, OWNER_ACTOR, "no-such", true, false).unwrap_err(),
            Rejection::NotFound
        );
    }
}
