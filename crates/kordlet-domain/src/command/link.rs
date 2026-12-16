//! Command family `link`: the worker link v2 (`ARCHITECTURE.md` 2.2, 4.9). Flag `LinkV2`.
//!
//! `Beat` arrives every 5 seconds: it renews the leases of the jobs it names with their lease tokens (the proof of
//! possession v1's heartbeat asks for; an orphan attempt a restarted worker no longer runs is never renewed) and
//! records the worker's contact and telemetry.
//! A beat carries the worker's `boot` (a number that grows with every worker start) and a `sequence` that grows with
//! every beat of a boot; a beat that goes back (an older boot, or a sequence not above the last of this boot) is
//! refused, so a replayed or delayed beat never renews a lease. The last beat is kept with the non-journaled worker
//! state, so beats do not grow the journal.
//!
//! `Frame` carries one journaled frame from the worker's spool: a v1 worker request (a completion, an event, a
//! transcript batch) with the spool's boot and sequence and the payload's hash. It is decided exactly as the v1 route
//! would decide the request, so fencing is v1's, unchanged. Frames are idempotent on (worker, boot, sequence): the
//! same frame again answers its acknowledgement and is not applied twice; another payload under the same sequence is
//! refused.
//!
//! Offers and acceptance are the controller's link service (`kordlet_controller::link_svc`): an accepted offer is a
//! v1 claim, decided by `command::worker`.

use kordlet_types::events::node::{NodeEvent, RouteAttested};
use kordlet_types::{EntityKind, Flag, IdemReceipt, IndexSpec, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, IdemRecord, LeaseOp, Rejection, VolatileOp};
use crate::view::View;

/// Where the last beat of a worker is kept (non-journaled).
pub const LINK: EntityKind = EntityKind::new("link");
/// The idempotency scope of journaled frames.
pub const FRAME_SCOPE: &str = "link.frame";

/// A journaled frame: the v1 worker request it carries.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    Complete(Map<String, Value>),
    Event(Map<String, Value>),
    Transcript(Map<String, Value>),
}

impl Frame {
    fn kind_and_body(&self) -> (&'static str, &Map<String, Value>) {
        match self {
            Frame::Complete(b) => ("complete", b),
            Frame::Event(b) => ("event", b),
            Frame::Transcript(b) => ("transcript", b),
        }
    }

    /// The frame's payload hash: SHA-256 of `{"kind": ..., "body": ...}` as compact JSON (keys in order), hex. The
    /// worker's spool computes the same.
    pub fn sha256(&self) -> String {
        let (kind, body) = self.kind_and_body();
        hex::encode(kordlet_types::sha256(
            json!({"kind": kind, "body": body}).to_string().as_bytes(),
        ))
    }

    /// The frame a worker sent as `{"kind": "complete" | "event" | "transcript", "body": {...}}`.
    pub fn parse(value: &Value) -> Option<Frame> {
        let body = value.get("body").and_then(Value::as_object).cloned()?;
        Some(match value.get("kind").and_then(Value::as_str)? {
            "complete" => Frame::Complete(body),
            "event" => Frame::Event(body),
            "transcript" => Frame::Transcript(body),
            _ => return None,
        })
    }
}

/// Commands of the `link` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Beat {
        worker_id: String,
        boot: u64,
        sequence: u64,
        telemetry: Value,
        /// The jobs the worker runs, each with its lease token.
        held: Vec<(String, String)>,
    },
    Frame {
        worker_id: String,
        boot: u64,
        sequence: u64,
        payload_sha256: String,
        frame: Frame,
    },
}

/// Replies of the `link` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// The steps whose leases the beat renewed, and the deadline they were renewed to (wall-clock microseconds), so
    /// the worker moves its own deadline as a v1 heartbeat's `lease_until` does.
    ///
    /// `computer_use_check` is the revision of the owner's pending "Check again" request for this worker, when a fresh
    /// one is above what the worker has handled (COMPUTER-USE-01); the answer carries it so the worker runs the check.
    Beat {
        renewed: Vec<String>,
        lease_until_us: u64,
        computer_use_check: Option<u64>,
    },
    /// The frame's acknowledgement; `duplicate` when it had been applied before. `answer` is the v1 route's answer.
    Frame {
        sequence: u64,
        duplicate: bool,
        answer: Box<crate::Reply>,
    },
}

fn frame_key(worker_id: &str, boot: u64, sequence: u64) -> String {
    format!("{worker_id}:{boot}:{sequence}")
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    if !ctx.flags.on(Flag::LinkV2) {
        return Err(Rejection::BadRequest("not built".to_string()));
    }
    match cmd {
        Cmd::Beat {
            worker_id,
            boot,
            sequence,
            telemetry,
            held,
        } => beat(ctx, &worker_id, boot, sequence, telemetry, &held),
        Cmd::Frame {
            worker_id,
            boot,
            sequence,
            payload_sha256,
            frame,
        } => apply_frame(ctx, &worker_id, boot, sequence, &payload_sha256, frame),
    }
}

/// The longest telemetry a beat keeps, in bytes.
pub const MAX_TELEMETRY: usize = 4096;

/// The volatile key of a worker's last replay attestation (`link`/`<worker id>`).
pub const REPLAY_ATTESTED: &str = "replay_attested";

/// `Slots`: the volatile key of what a worker's last beat said about its machine (`link`/`<worker id>`):
/// `{"classes": {"<slot class>": "<reason>"}, "slots": {"<slot class>": n}, "sleep_watch": bool, "at": us}`, the
/// slot classes its governor has closed with why, its slot counts per class, and whether it measures its sleep. The
/// scheduler reads it (`sched::lanes`); a beat without it clears it.
pub const MACHINE: &str = "machine";
/// `Slots`: the volatile key of the jobs a worker's last beat held, `{"jobs": [ids], "at": us}`. The scheduler reads it
/// to tell whether an expired attempt's worktree is still in use there, and the expiry whether a suspension holds.
pub const HELD: &str = "held";
/// The step field a beat writes when it renews an attempt its worker's sleep had suspended: `{"since_us", "resumed_us",
/// "slept_us"}` of the last suspension (`slept_us` is what the worker measured, or null).
pub const SUSPENDED_FIELD: &str = "suspended";

/// SCREEN-GUARD-01: the volatile key of what a worker's last beat said about its screen (`link`/`<worker id>`):
/// `{"display", "state", "idle_s", "job_id", "run_id", "threshold_s", "lent", "at": us}`, checked and bounded
/// ([`screen_report`]). Every beat refreshes it, whatever the flags, and a beat without it (or with one that does not
/// check) clears it. The Machines view shows it (`crate::command::system::screen_report`), and a report that says
/// `free` gives back the computer-use steps a requeue for the screen holds
/// (`crate::failure_routing::release_screen_holds`).
pub const SCREEN: &str = "screen";
/// The states a screen report may say: `free` (a computer-use session may start now), `in_use` (a session holds the
/// screen), `owner_active` (the owner used it within the threshold and has not lent it), `locked` and `unknown`.
pub const SCREEN_STATES: [&str; 5] = ["free", "in_use", "owner_active", "locked", "unknown"];
/// The longest idle time a screen report keeps, in seconds (a year); a longer one is kept as this.
const MAX_IDLE_S: u64 = 366 * 86_400;

/// Whether `s` is a short safe token of at most `max` characters: letters, digits, `_` and `-`, and also `.` and `:`
/// when `dotted`.
fn safe_token(s: &str, max: usize, dotted: bool) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-') || dotted && matches!(c, '.' | ':'))
}

/// What a beat's `telemetry.screen` says about the machine's screen, checked and bounded: a known state, a display
/// name of at most 32 letters, digits, `_` and `-` (else null), a job and run id of at most 64 such characters, `.`
/// and `:` included (else null), the idle time and threshold in whole seconds (capped), and whether the screen is
/// lent. `None` without a report or with a state that is not one of [`SCREEN_STATES`].
pub fn screen_report(telemetry: &Value, now: TsUs) -> Option<Value> {
    let s = telemetry.get("screen")?.as_object()?;
    let state = s
        .get("state")
        .and_then(Value::as_str)
        .filter(|st| SCREEN_STATES.contains(st))?;
    let token = |key: &str, max: usize, dotted: bool| {
        s.get(key)
            .and_then(Value::as_str)
            .filter(|v| safe_token(v, max, dotted))
            .map_or(Value::Null, |v| json!(v))
    };
    Some(json!({
        "display": token("display", 32, false),
        "state": state,
        "idle_s": s.get("idle_s").and_then(Value::as_u64).map(|i| i.min(MAX_IDLE_S)),
        "job_id": token("job_id", 64, true),
        "run_id": token("run_id", 64, true),
        "threshold_s": s.get("threshold_s").and_then(Value::as_u64).map(|t| t.min(MAX_IDLE_S)),
        "lent": s.get("lent").and_then(Value::as_bool).unwrap_or(false),
        "at": now.0,
    }))
}

/// The slot classes a machine report may name.
const SLOT_CLASSES: [&str; 5] = ["interactive", "agent", "command", "heavy", "landing"];

/// What a beat's `telemetry.governor` says about the machine, checked and bounded: closed classes with a short reason
/// each, slot counts of at most 64 per class, and whether the worker measures its sleep. `None` without one.
fn machine_report(telemetry: &Value, now: TsUs) -> Option<Value> {
    let g = telemetry.get("governor")?.as_object()?;
    let short = |s: &str| {
        !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_'))
    };
    let mut classes = Map::new();
    let mut slots = Map::new();
    for class in SLOT_CLASSES {
        if let Some(reason) = g
            .get("classes")
            .and_then(|c| c.get(class))
            .and_then(Value::as_str)
            .filter(|r| short(r))
        {
            classes.insert(class.into(), json!(reason));
        }
        if let Some(n) = g.get("slots").and_then(|s| s.get(class)).and_then(Value::as_u64) {
            slots.insert(class.into(), json!(n.min(64)));
        }
    }
    Some(json!({"classes": classes, "slots": slots,
        "sleep_watch": g.get("sleep_watch").and_then(Value::as_bool).unwrap_or(false), "at": now.0}))
}

/// The sleep a beat's `telemetry.slept.slept_us` reports, in microseconds, when it is a sane number.
fn slept_report(telemetry: &Value) -> Option<u64> {
    telemetry
        .get("slept")
        .and_then(|s| s.get("slept_us"))
        .and_then(Value::as_u64)
        .filter(|s| *s > 0 && *s < 30 * 86_400 * 1_000_000)
}

/// What a beat's telemetry attests for candidate replays, `{"replay": {"os", "egress_enforced", "canary_at_us",
/// "dedicated_user", "uid"}}`, as kept with the time of the beat; `None` when the beat attests nothing well-formed.
fn replay_attestation(telemetry: &Value, now: TsUs) -> Option<Value> {
    let r = telemetry.get("replay")?;
    let os = r.get("os").and_then(Value::as_str).filter(|s| s.len() <= 16)?;
    let egress = r.get("egress_enforced").and_then(Value::as_bool)?;
    let canary = r.get("canary_at_us").and_then(Value::as_i64);
    let dedicated = r.get("dedicated_user").and_then(Value::as_bool).unwrap_or(false);
    let uid = r.get("uid").and_then(Value::as_u64);
    Some(
        json!({"os": os, "egress_enforced": egress, "canary_at_us": canary, "dedicated_user": dedicated,
        "uid": uid, "at": now.0}),
    )
}

/// What a beat's telemetry attests for model calls, `{"model_calls": {"uid", "boot"}}`, as kept with the time of the
/// beat; `None` when the beat attests nothing well-formed.
fn model_call_attestation(telemetry: &Value, now: TsUs) -> Option<Value> {
    let m = telemetry.get("model_calls")?;
    let uid = m.get("uid").and_then(Value::as_u64)?;
    let boot = m
        .get("boot")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty() && b.len() <= 64 && !b.chars().any(char::is_control))?;
    Some(json!({"uid": uid, "boot": boot, "at": now.0}))
}

/// The most routes one beat may attest, and the most reasons kept per route.
pub const MAX_ROUTES: usize = 16;
/// See [`MAX_ROUTES`].
pub const MAX_REASONS: usize = 8;
/// The most projects a route's attestation may name as lacking tools (`project_missing_tools`,
/// `kordlet_exec::attest::MAX_PROJECTS_MISSING`), and the most tools kept per project. An attestation that names more
/// projects is refused for every project.
pub const MAX_PROJECTS_MISSING: usize = 8;
/// See [`MAX_PROJECTS_MISSING`].
pub const MAX_TOOLS_MISSING: usize = 16;
/// The most characters of a route's `net_isolation` kept (`kordlet_exec::attest::RouteAttestation::net_isolation`).
pub const MAX_NET_ISOLATION: usize = 300;
/// How long a route's attestation holds before it is journaled again (`kordlet_exec::attest::IDLE_REATTEST_S`, the
/// same six hours: the worker attests again then), in seconds.
pub const ATTESTATION_FRESH_S: i64 = 6 * 3600;
/// The volatile key of a node that attests its routes now (`link`/`<worker id>`): `{"at"}` of its last beat that
/// carried `routes`, cleared by a beat without them.
pub const ROUTES_ATTESTING: &str = "routes_attesting";
/// How long after its last such beat a node still counts as attesting, in seconds: beats come every five seconds, so
/// a node that stopped beating over link v2 (fell back to v1, or went away) is soon treated as never attested.
pub const ATTESTING_FRESH_S: i64 = 120;
/// The sandbox layers a route can run under (`kordlet_exec::attest::SandboxLayer`).
const LAYERS: [&str; 3] = ["provider_tool", "kordlet_os", "none"];

fn bounded(v: Option<&Value>, max: usize) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= max && !s.contains('|') && !s.chars().any(char::is_control))
        .map(str::to_string)
}

/// One attestation of a beat's `telemetry.routes` (`kordlet_exec::attest::RouteAttestation`), checked and bounded:
/// its route names this worker's node, its strings are short and plain, and `at` is the controller's time of the
/// beat. `None` when it is malformed.
fn route_attestation(worker_id: &str, item: &Value, now: TsUs) -> Option<(String, bool, Value)> {
    let route = item.get("route")?;
    if route.get("node").and_then(Value::as_str) != Some(worker_id) {
        return None;
    }
    let [account, provider, model, effort] =
        ["account", "provider", "model", "effort"].map(|k| bounded(route.get(k), 120));
    let (account, provider, model, effort) = (account?, provider?, model?, effort?);
    let eligible = item.get("eligible")?.as_bool()?;
    let reasons: Vec<String> = item
        .get("reasons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(MAX_REASONS)
        .map(|r| r.chars().take(300).collect())
        .collect();
    let layer = item
        .get("layer")
        .and_then(Value::as_str)
        .filter(|l| LAYERS.contains(l))?;
    let tools: Map<String, Value> = item
        .get("tools")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(k, v)| k.chars().count() <= 64 && v.is_boolean())
        .take(32)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // The projects whose profile needs a tool the node lacks: the route is refused for those alone
    // (`sched::quota::route_refusal`). A malformed entry is dropped with nothing let through: more projects than the
    // cap, or a project whose name cannot be kept, refuse the whole route instead.
    let mut reasons = reasons;
    let mut project_missing = Map::new();
    if let Some(listed) = item.get("project_missing_tools").and_then(Value::as_object) {
        let kept = listed.iter().filter_map(|(project, tools)| {
            let project = bounded(Some(&Value::String(project.clone())), 120)?;
            let tools: Vec<Value> = tools
                .as_array()?
                .iter()
                .filter_map(|t| bounded(Some(t), 64))
                .take(MAX_TOOLS_MISSING)
                .map(Value::String)
                .collect();
            Some((project, Value::Array(tools)))
        });
        project_missing = kept.take(MAX_PROJECTS_MISSING + 1).collect();
        if project_missing.len() > MAX_PROJECTS_MISSING || project_missing.len() < listed.len() {
            project_missing.clear();
            reasons.truncate(MAX_REASONS - 1);
            reasons.push("the projects that lack tools on this node could not all be read".into());
        }
    }
    let key = format!("{account}|{provider}|{model}|{effort}");
    // The worker's time of the attestation, which the freshness window counts from, kept within the controller's
    // clock: never in the future, never older than an attestation lasts.
    let now_s = now.0.div_euclid(TsUs::SECOND);
    let at = item
        .get("at")
        .and_then(Value::as_i64)
        .unwrap_or(now_s)
        .clamp(now_s - ATTESTATION_FRESH_S, now_s);
    let mut record = json!({
        "route": {"node": worker_id, "account": account, "provider": provider, "model": model, "effort": effort},
        "eligible": eligible && reasons.is_empty(),
        "reasons": reasons,
        "layer": layer,
        "egress_enforced": item.get("egress_enforced").and_then(Value::as_bool).unwrap_or(false),
        "tools": tools,
        "cli_version": bounded(item.get("cli_version"), 64),
        "at": at,
    });
    // Kept only when some project lacks a tool, so a record without it reads as it always did.
    if !project_missing.is_empty() {
        record["project_missing_tools"] = Value::Object(project_missing);
    }
    // How the node keeps a confined session to its egress proxy (`namespace`, or `port_only: <why>` on a Linux node that
    // cannot give a session a network namespace of its own): shown, never a refusal. Kept only when said, plain and
    // short.
    if let Some(isolation) = item
        .get("net_isolation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let kept: String = isolation
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NET_ISOLATION)
            .collect();
        record["net_isolation"] = Value::String(kept);
    }
    // RUN-MODE-01: the node runs in bypass mode, its sessions under no layer. Kept only when said, so a record of a
    // node in system mode reads as it always did.
    if item.get("bypass") == Some(&Value::Bool(true)) {
        record["bypass"] = Value::Bool(true);
    }
    let eligible = record["eligible"].as_bool().unwrap_or(false);
    Some((key, eligible, record))
}

/// The `node.route_attested` events of a beat (P5-01): one per attested route of this worker's enrolled node whose
/// eligibility, reasons, sandbox layer or CLI version changed since its last record, or whose record is older than
/// [`ATTESTATION_FRESH_S`]. A worker without an enrolled node, or a beat without `routes`, attests nothing.
pub fn route_attestations(view: &dyn View, worker_id: &str, telemetry: &Value, now: TsUs) -> Vec<NewEvent> {
    let Some(list) = telemetry.get("routes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(node) = view.node(worker_id).map(|n| crate::entities::run::V1Entity::to_v1(&n)) else {
        return Vec::new();
    };
    let now_s = now.0.div_euclid(TsUs::SECOND);
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in list.iter().take(MAX_ROUTES) {
        let Some((key, eligible, record)) = route_attestation(worker_id, item, now) else {
            continue;
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key.clone());
        let prev = node.get("routes").and_then(|r| r.get(&key));
        let same = prev.is_some_and(|p| {
            [
                "eligible",
                "reasons",
                "layer",
                "cli_version",
                "egress_enforced",
                "project_missing_tools",
                "net_isolation",
                "bypass",
            ]
            .iter()
            .all(|k| p.get(*k) == record.get(*k))
                && p.get("at")
                    .and_then(Value::as_i64)
                    .is_some_and(|at| now_s - at < ATTESTATION_FRESH_S)
        });
        if same {
            continue;
        }
        out.push(NewEvent {
            stream: format!("{}:{worker_id}", crate::entities::node::KIND.as_str()),
            event: kordlet_types::Event::Node(NodeEvent::RouteAttested(Box::new(RouteAttested {
                node: worker_id.to_string(),
                route_key: key,
                eligible,
                attestation: record,
            }))),
            actor: String::new(),
            cause: None,
            corr: None,
        });
    }
    out
}

/// COMPUTER-USE-01: absorbs a beat's `computer_use` report (cleaned against the worker's own harnesses) and
/// `computer_use_check` (the revision of the owner's request the worker last handled) into the worker's document:
/// the field change to journal, which is empty when neither differs from what the document holds, and the revision
/// the worker has now handled. A beat without either key (an older worker) changes nothing.
pub(crate) fn computer_use_absorb(ctx: &Ctx<'_>, worker_id: &str, telemetry: &Value) -> (Vec<NewEvent>, u64) {
    use kordlet_types::link::{COMPUTER_USE_CHECK_KEY, COMPUTER_USE_KEY};
    let doc = ctx
        .view
        .worker(worker_id)
        .map(|w| crate::entities::run::V1Entity::to_v1(&w))
        .unwrap_or(Value::Null);
    let stored_handled = doc
        .get(crate::command::system::COMPUTER_USE_HANDLED)
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut set = Map::new();
    let mut handled = stored_handled;
    let requested = crate::command::system::computer_use_request(ctx.view, worker_id).map_or(0, |(rev, _)| rev);
    if let Some(reported) = telemetry.get(COMPUTER_USE_CHECK_KEY).and_then(Value::as_u64)
        && reported > stored_handled
        && reported <= requested
    {
        handled = reported;
        set.insert(
            crate::command::system::COMPUTER_USE_HANDLED.into(),
            Value::from(reported),
        );
    }
    if let Some(report) = telemetry.get(COMPUTER_USE_KEY) {
        let harnesses: Vec<&str> = doc
            .get("harnesses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let cleaned = Value::Object(crate::worker_reg::clean_computer_use(
            Some(report),
            &harnesses,
            ctx.now.0 / 1_000_000,
        ));
        if doc.get(COMPUTER_USE_KEY) != Some(&cleaned) {
            set.insert(COMPUTER_USE_KEY.into(), cleaned);
        }
    }
    // COMPUTER-USE-REQUEST-01: how the worker settles computer-use requests per harness, cleaned the same way as at
    // registration; a beat without the key changes nothing.
    if let Some(report) = telemetry.get(kordlet_types::link::COMPUTER_USE_SETTLE_KEY) {
        let harnesses: Vec<&str> = doc
            .get("harnesses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let cleaned = Value::Object(crate::worker_reg::clean_computer_use_settle(Some(report), &harnesses));
        if doc.get(kordlet_types::link::COMPUTER_USE_SETTLE_KEY) != Some(&cleaned) {
            set.insert(kordlet_types::link::COMPUTER_USE_SETTLE_KEY.into(), cleaned);
        }
    }
    if set.is_empty() {
        return (Vec::new(), handled);
    }
    let event = crate::view::fields_set(crate::entities::worker::KIND, worker_id, set, Vec::new());
    (vec![event], handled)
}

fn beat(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    boot: u64,
    sequence: u64,
    telemetry: Value,
    held: &[(String, String)],
) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::NotFound);
    }
    if let Some(last) = ctx.view.volatile(LINK, worker_id, "beat") {
        let last_boot = last.get("boot").and_then(Value::as_u64).unwrap_or(0);
        let last_seq = last.get("sequence").and_then(Value::as_u64).unwrap_or(0);
        if boot < last_boot || (boot == last_boot && sequence <= last_seq) {
            return Err(Rejection::Conflict("A beat that goes back is refused".into()));
        }
    }
    let now_us = u64::try_from(ctx.now.0).unwrap_or(0);
    let until = now_us.saturating_add(u64::try_from(ctx.config.lease_seconds.max(1)).unwrap_or(90) * 1_000_000);
    let mut d = Decision::empty();
    let mut renewed = Vec::new();
    for (job_id, token) in held.iter().take(64) {
        let Some(step) = ctx.view.step(job_id) else { continue };
        if step.worker_id.as_deref() != Some(worker_id)
            || step.status() != Some(crate::entities::step::StepStatus::Running)
            || !crate::lease::token_matches(ctx.view, &step, token)
        {
            continue;
        }
        // Only a live lease is renewed, or a disconnected one within its partition grace (the same attempt
        // reconnecting), or a suspended one within its suspension (`Slots`: the worker woke and still holds it); an
        // expired one is the expiry decider's, and a beat never revives it.
        let grace = u64::try_from(crate::lease::grace_us(&step).max(crate::lease::suspend_us(&step))).unwrap_or(0);
        let Some(lease) = ctx
            .view
            .lease(job_id)
            .filter(|l| l.lease_until_us.saturating_add(grace) > now_us && l.attempt == step.attempt())
        else {
            continue;
        };
        // A measured sleep moved the attempt to `suspended` past its deadline: the renewal resumes it, and the step
        // keeps the record of the suspension.
        if ctx.flags.on(Flag::Slots)
            && lease.lease_until_us <= now_us
            && crate::lease::suspend_us(&step) > 0
            && let Some(slept) = slept_report(&telemetry)
        {
            let mut set = Map::new();
            set.insert(
                SUSPENDED_FIELD.into(),
                json!({"since_us": lease.lease_until_us, "resumed_us": now_us, "slept_us": slept}),
            );
            d.events.push(crate::view::fields_set(
                crate::entities::step::KIND,
                job_id,
                set,
                Vec::new(),
            ));
        }
        d.leases.push(LeaseOp::Renew {
            step: job_id.clone(),
            attempt: lease.attempt,
            lease_until_us: until,
            last_beat_us: now_us,
        });
        renewed.push(job_id.clone());
    }
    // What the worker attests for candidate replays (`crate::sched::eligible::replay_allows`), refreshed by every beat
    // and cleared by a beat without it.
    d.volatile.push(VolatileOp {
        kind: LINK,
        id: worker_id.to_string(),
        key: REPLAY_ATTESTED.into(),
        value: replay_attestation(&telemetry, ctx.now),
    });
    // What the worker attests for model calls (`crate::model_call::worker_allows`): the uid it runs as and its host's
    // boot identity, refreshed by every beat and cleared by a beat without it.
    d.volatile.push(VolatileOp {
        kind: LINK,
        id: worker_id.to_string(),
        key: crate::model_call::ATTESTED.into(),
        value: model_call_attestation(&telemetry, ctx.now),
    });
    // SCREEN-GUARD-01: the machine's screen as the worker's guard reads it, for the Machines view; refreshed by every
    // beat and cleared by a beat without it. A free screen gives back the computer-use steps held for the screen.
    let screen = screen_report(&telemetry, ctx.now);
    if screen.as_ref().and_then(|s| s.get("state")).and_then(Value::as_str) == Some("free") {
        d.events
            .extend(crate::failure_routing::release_screen_holds(ctx.view, worker_id));
    }
    d.volatile.push(VolatileOp {
        kind: LINK,
        id: worker_id.to_string(),
        key: SCREEN.into(),
        value: screen,
    });
    // P5-01, behind `QuotaDispatch` (route eligibility belongs with account-aware dispatch): the routes the worker
    // attested, journaled as `node.route_attested` when one changed or its record is older than an attestation lasts.
    if ctx.flags.on(Flag::QuotaDispatch) {
        d.events
            .extend(route_attestations(ctx.view, worker_id, &telemetry, ctx.now));
        // Whether the node attests now: only such a node is held to its routes (`sched::quota::route_refusal`).
        let attesting = telemetry
            .get("routes")
            .and_then(Value::as_array)
            .is_some_and(|r| !r.is_empty());
        d.volatile.push(VolatileOp {
            kind: LINK,
            id: worker_id.to_string(),
            key: ROUTES_ATTESTING.into(),
            value: attesting.then(|| json!({"at": ctx.now.0})),
        });
    }
    // `Slots`: the machine's closed classes, slot counts and sleep measurement, and the jobs it holds, for the
    // scheduler and the expiry.
    if ctx.flags.on(Flag::Slots) {
        d.volatile.push(VolatileOp {
            kind: LINK,
            id: worker_id.to_string(),
            key: MACHINE.into(),
            value: machine_report(&telemetry, ctx.now),
        });
        let jobs: Vec<&str> = held.iter().take(64).map(|(j, _)| j.as_str()).collect();
        d.volatile.push(VolatileOp {
            kind: LINK,
            id: worker_id.to_string(),
            key: HELD.into(),
            value: Some(json!({"jobs": jobs, "at": ctx.now.0})),
        });
    }
    // COMPUTER-USE-01: what the worker reports for computer use and the owner's request it last handled, journaled
    // on the worker only when either changed; and the owner's pending request, if any, for the answer.
    let (computer_use_events, handled) = computer_use_absorb(ctx, worker_id, &telemetry);
    d.events.extend(computer_use_events);
    let computer_use_check = crate::command::system::pending_computer_use_check(ctx.view, worker_id, handled, ctx.now);
    let mut telemetry = telemetry.to_string();
    if telemetry.len() > MAX_TELEMETRY {
        telemetry = "null".into();
    }
    d.leases.push(LeaseOp::Seen {
        worker: worker_id.to_string(),
        at: ctx.now,
        telemetry,
    });
    d.volatile.push(VolatileOp {
        kind: LINK,
        id: worker_id.to_string(),
        key: "beat".into(),
        value: Some(json!({"boot": boot, "sequence": sequence, "at": ctx.now.0})),
    });
    d.reply = crate::Reply::Link(Reply::Beat {
        renewed,
        lease_until_us: until,
        computer_use_check,
    });
    Ok(d)
}

fn apply_frame(
    ctx: &mut Ctx<'_>,
    worker_id: &str,
    boot: u64,
    sequence: u64,
    payload_sha256: &str,
    frame: Frame,
) -> Result<Decision, Rejection> {
    let key = frame_key(worker_id, boot, sequence);
    // The receipt is keyed on the hash of what arrived, never on what the worker says it sent.
    let computed = frame.sha256();
    if !payload_sha256.is_empty() && payload_sha256 != computed {
        return Err(Rejection::BadRequest(
            "The frame does not match its payload hash".into(),
        ));
    }
    let digest = computed.into_bytes();
    if let Some(receipt) = ctx.view.idem(FRAME_SCOPE, &key) {
        if receipt.digest != digest {
            return Err(Rejection::Conflict(
                "Another frame was already applied under this sequence".into(),
            ));
        }
        let mut d = Decision::empty();
        d.reply = crate::Reply::Link(Reply::Frame {
            sequence,
            duplicate: true,
            answer: Box::new(crate::Reply::Empty),
        });
        return Ok(d);
    }
    use crate::command::worker::Cmd as W;
    let worker_id = worker_id.to_string();
    let inner = match frame {
        Frame::Complete(body) => W::Complete { worker_id, body },
        Frame::Event(body) => W::Event { worker_id, body },
        Frame::Transcript(body) => W::Transcript { worker_id, body },
    };
    let mut d = crate::command::worker::handle(ctx, inner)?;
    let answer = std::mem::replace(&mut d.reply, crate::Reply::Empty);
    if d.idem.is_none() {
        d.idem = Some(IdemRecord {
            scope: FRAME_SCOPE.into(),
            key,
            receipt: IdemReceipt {
                digest,
                response: String::new(),
                expires: Some(TsUs(ctx.now.0.saturating_add(7 * 86_400 * TsUs::SECOND))),
            },
        });
    }
    d.reply = crate::Reply::Link(Reply::Frame {
        sequence,
        duplicate: false,
        answer: Box::new(answer),
    });
    Ok(d)
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags, LeaseState};

    use super::*;
    use crate::config::Config;
    use crate::engine::{Actor, Command, Submission};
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

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    const NOW: i64 = 1_800_000_000_000_000;

    fn world() -> MemView {
        let mut view = MemView::new();
        let worker = crate::entities::worker::Worker::from_v1(&json!({"id": "w1", "machine": "m1",
            "harnesses": ["codex"], "projects": ["demo"], "capacity": 2}))
        .expect("a worker");
        view.put(&worker);
        for (id, worker_id, until) in [
            ("s1", "w1", NOW + 30_000_000),
            ("s2", "w1", NOW - 1),
            ("s3", "w2", NOW + 30_000_000),
        ] {
            let step = crate::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1", "project": "demo",
                "stage": "implement", "status": "running", "worker_id": worker_id, "attempt": 1}))
            .expect("a step");
            view.put(&step);
            view.leases.insert(
                id.to_string(),
                LeaseState {
                    step: id.into(),
                    attempt: 1,
                    token_hash: crate::lease::token_sha256(&format!("tok-{id}")).to_vec(),
                    lease_until_us: u64::try_from(until).unwrap(),
                    last_beat_us: 0,
                },
            );
        }
        view
    }

    fn decide(view: &MemView, flags: &Flags, cmd: Cmd) -> Result<Decision, Rejection> {
        let config = Config::default();
        let mut entropy = Counter(0);
        let mut ctx = Ctx {
            view,
            now: TsUs(NOW),
            config: &config,
            flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        crate::engine::decide(&mut ctx, Submission::new(Command::Link(cmd), Actor::new("node:w1")))
    }

    fn beat(boot: u64, sequence: u64) -> Cmd {
        Cmd::Beat {
            worker_id: "w1".into(),
            boot,
            sequence,
            telemetry: json!({"free_slots": 1}),
            // s2's lease is dead, s3 is another worker's, and an orphan the worker does not name is not renewed.
            held: vec![
                ("s1".into(), "tok-s1".into()),
                ("s2".into(), "tok-s2".into()),
                ("s3".into(), "tok-s3".into()),
                ("s1-forged".into(), "tok-s1".into()),
            ],
        }
    }

    fn keep_beat(view: &mut MemView, d: &Decision) {
        for v in &d.volatile {
            if let Some(value) = &v.value {
                view.volatile.insert(
                    (v.kind.as_str().to_string(), v.id.clone(), v.key.clone()),
                    value.clone(),
                );
            }
        }
    }

    #[test]
    fn a_beat_renews_the_workers_live_leases_and_a_replayed_beat_is_refused() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let d = decide(&view, &flags, beat(7, 1)).expect("a beat");
        assert_eq!(
            d.reply,
            crate::Reply::Link(Reply::Beat {
                renewed: vec!["s1".into()],
                lease_until_us: u64::try_from(NOW).unwrap() + 90_000_000,
                computer_use_check: None,
            })
        );
        let renew = d.leases.iter().find_map(|l| match l {
            LeaseOp::Renew {
                step, lease_until_us, ..
            } => Some((step.clone(), *lease_until_us)),
            _ => None,
        });
        assert_eq!(renew, Some(("s1".into(), u64::try_from(NOW).unwrap() + 90_000_000)));
        keep_beat(&mut view, &d);
        for (boot, seq) in [(7, 1), (7, 0), (6, 9)] {
            assert_eq!(
                decide(&view, &flags, beat(boot, seq)).unwrap_err(),
                Rejection::Conflict("A beat that goes back is refused".into()),
                "boot {boot} sequence {seq}"
            );
        }
        // A beat that names s1 with the wrong token renews nothing.
        let wrong = Cmd::Beat {
            worker_id: "w1".into(),
            boot: 7,
            sequence: 2,
            telemetry: Value::Null,
            held: vec![("s1".into(), "stolen".into())],
        };
        assert_eq!(
            decide(&view, &flags, wrong).unwrap().reply,
            crate::Reply::Link(Reply::Beat {
                renewed: vec![],
                lease_until_us: u64::try_from(NOW).unwrap() + 90_000_000,
                computer_use_check: None,
            })
        );
        assert!(decide(&view, &flags, beat(7, 2)).is_ok());
        assert!(
            decide(&view, &flags, beat(8, 1)).is_ok(),
            "a new boot starts its own sequence"
        );
        assert_eq!(
            decide(&view, &Flags::none(), beat(9, 1)).unwrap_err(),
            Rejection::BadRequest("not built".into())
        );
    }

    // A beat keeps what the worker attests for replays (its system, egress enforcement and last canary pass) with the
    // beat's time; a beat that attests nothing, or nothing well-formed, clears it.
    #[test]
    fn a_beat_keeps_the_workers_replay_attestation() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let view = world();
        let attested = |telemetry: Value| {
            let cmd = Cmd::Beat {
                worker_id: "w1".into(),
                boot: 1,
                sequence: 1,
                telemetry,
                held: Vec::new(),
            };
            let d = decide(&view, &flags, cmd).expect("a beat");
            d.volatile
                .into_iter()
                .find(|v| v.key == REPLAY_ATTESTED)
                .expect("the attestation is always written")
                .value
        };
        let r = json!({"replay": {"os": "linux", "egress_enforced": true, "canary_at_us": NOW - 5,
            "dedicated_user": true, "uid": 501}});
        assert_eq!(
            attested(r),
            Some(
                json!({"os": "linux", "egress_enforced": true, "canary_at_us": NOW - 5, "dedicated_user": true,
                "uid": 501, "at": NOW})
            )
        );
        let unsaid = json!({"replay": {"os": "linux", "egress_enforced": true}});
        assert_eq!(
            attested(unsaid).unwrap()["dedicated_user"],
            false,
            "not said is not dedicated"
        );
        for bad in [
            json!({"free_slots": 1}),
            json!({"replay": {"os": "linux"}}),
            json!({"replay": {"os": "linux", "egress_enforced": "yes"}}),
            json!({"replay": {"os": "x".repeat(40), "egress_enforced": true}}),
        ] {
            assert_eq!(attested(bad.clone()), None, "{bad}");
        }
    }

    // A beat keeps what the worker attests for model calls (its uid and host boot), with the beat's time; a beat
    // without it, or with a malformed one, clears it.
    #[test]
    fn a_beat_keeps_the_workers_model_call_attestation() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let view = world();
        let attested = |telemetry: Value| {
            let cmd = Cmd::Beat {
                worker_id: "w1".into(),
                boot: 1,
                sequence: 1,
                telemetry,
                held: Vec::new(),
            };
            let d = decide(&view, &flags, cmd).expect("a beat");
            d.volatile
                .into_iter()
                .find(|v| v.key == crate::model_call::ATTESTED)
                .expect("the attestation is always written")
                .value
        };
        assert_eq!(
            attested(json!({"model_calls": {"uid": 1001, "boot": "b-1"}})),
            Some(json!({"uid": 1001, "boot": "b-1", "at": NOW}))
        );
        for bad in [
            json!({}),
            json!({"model_calls": {"uid": "x", "boot": "b"}}),
            json!({"model_calls": {"uid": 1, "boot": ""}}),
            json!({"model_calls": {"uid": 1, "boot": "b".repeat(80)}}),
        ] {
            assert_eq!(attested(bad.clone()), None, "{bad}");
        }
    }

    #[test]
    fn a_frame_is_applied_once_and_another_payload_under_its_sequence_is_refused() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let body = Frame::parse(&json!({"kind": "event", "body": {"job_id": "s1", "lease_token": "t",
            "kind": "progress", "data": {}}}))
        .unwrap();
        let good = body.sha256();
        let frame = |hash: &str| Cmd::Frame {
            worker_id: "w1".into(),
            boot: 7,
            sequence: 3,
            payload_sha256: hash.into(),
            frame: Frame::parse(&json!({"kind": "event", "body": {"job_id": "s1", "lease_token": "t",
                "kind": "progress", "data": {}}}))
            .expect("a frame"),
        };
        // Whatever the v1 route answers (here it refuses the unknown token), a receipt is only kept for an applied
        // frame; a decided frame keeps one.
        assert_eq!(
            decide(&view, &flags, frame("forged")).unwrap_err(),
            Rejection::BadRequest("The frame does not match its payload hash".into())
        );
        match decide(&view, &flags, frame(&good)) {
            Ok(d) => {
                let receipt = d.idem.clone().expect("a receipt");
                assert_eq!(receipt.scope, FRAME_SCOPE);
                view.idem.insert((receipt.scope, receipt.key), receipt.receipt);
                let again = decide(&view, &flags, frame("")).expect("a duplicate");
                assert!(matches!(
                    again.reply,
                    crate::Reply::Link(Reply::Frame {
                        duplicate: true,
                        sequence: 3,
                        ..
                    })
                ));
                assert!(again.events.is_empty());
            }
            Err(e) => assert!(
                matches!(
                    e,
                    Rejection::Forbidden(_) | Rejection::Conflict(_) | Rejection::BadRequest(_)
                ),
                "{e:?}"
            ),
        }
        view.idem.insert(
            (FRAME_SCOPE.into(), frame_key("w1", 7, 3)),
            IdemReceipt {
                digest: b"another payload".to_vec(),
                response: String::new(),
                expires: None,
            },
        );
        assert_eq!(
            decide(&view, &flags, frame(&good)).unwrap_err(),
            Rejection::Conflict("Another frame was already applied under this sequence".into())
        );
        assert!(Frame::parse(&json!({"kind": "steer", "body": {}})).is_none());
    }

    fn attestation(node: &str, provider: &str, eligible: bool, reasons: &[&str]) -> Value {
        json!({"route": {"node": node, "account": "default", "provider": provider, "model": "default",
            "effort": "default"}, "eligible": eligible, "reasons": reasons, "layer": "kordlet_os",
            "egress_enforced": false, "tools": {}, "cli_version": null, "at": NOW / 1_000_000})
    }

    /// Decides a beat of `w1` with `telemetry` and folds it into the view, events and volatile state; answers its
    /// events.
    fn beat_into(view: &mut MemView, flags: &Flags, sequence: u64, telemetry: Value) -> Vec<NewEvent> {
        let cmd = Cmd::Beat {
            worker_id: "w1".into(),
            boot: 1,
            sequence,
            telemetry,
            held: Vec::new(),
        };
        let d = decide(view, flags, cmd).expect("a beat");
        view.apply_events(&d.events);
        for op in &d.volatile {
            let key = (op.kind.as_str().to_string(), op.id.clone(), op.key.clone());
            match &op.value {
                Some(v) => {
                    view.volatile.insert(key, v.clone());
                }
                None => {
                    view.volatile.remove(&key);
                }
            }
        }
        d.events
    }

    // COMPUTER-USE-01: a beat's computer-use report is cleaned against the worker's harnesses and journaled on the
    // worker only when it differs from what the worker holds; a beat of an older worker that reports nothing
    // journals nothing.
    #[test]
    fn a_beat_absorbs_the_computer_use_report_and_journals_only_a_change() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let secs = NOW / 1_000_000;
        let report = json!({"computer_use": {"codex": {"level": "desktop", "verified_at": secs - 10,
            "checked_at": secs - 10, "reason": null}, "gemini": {"level": "desktop", "verified_at": secs}}});
        assert!(beat_into(&mut view, &flags, 1, json!({"free_slots": 1})).is_empty());
        let events = beat_into(&mut view, &flags, 2, report.clone());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].stream, "worker:w1");
        let stored = crate::entities::run::V1Entity::to_v1(&view.worker("w1").unwrap());
        assert_eq!(
            stored["computer_use"],
            json!({"codex": {"level": "desktop", "verified_at": secs - 10, "checked_at": secs - 10, "reason": null}}),
            "the harness the worker does not offer is dropped"
        );
        assert!(
            beat_into(&mut view, &flags, 3, report).is_empty(),
            "the same report is not journaled again"
        );
        assert!(beat_into(&mut view, &flags, 4, json!({"free_slots": 1})).is_empty());
        let malformed = beat_into(
            &mut view,
            &flags,
            5,
            json!({"computer_use": {"codex": {"level": "desktop"}}}),
        );
        assert_eq!(malformed.len(), 1);
        let stored = crate::entities::run::V1Entity::to_v1(&view.worker("w1").unwrap());
        assert_eq!(stored["computer_use"]["codex"]["level"], "none");
    }

    // COMPUTER-USE-REQUEST-01: a beat's report of how the worker settles computer-use requests is cleaned as at
    // registration and journaled only when it changes; a beat without it changes nothing.
    #[test]
    fn a_beat_absorbs_the_computer_use_settle_report_and_journals_only_a_change() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let report = json!({"computer_use_settle": {"codex": {"apps": true, "sites": true},
            "paseo": {"apps": true}, "claude": {"apps": true}}});
        let events = beat_into(&mut view, &flags, 1, report.clone());
        assert_eq!(events.len(), 1);
        let stored = crate::entities::run::V1Entity::to_v1(&view.worker("w1").unwrap());
        assert_eq!(
            stored["computer_use_settle"],
            json!({"codex": {"apps": true, "sites": true}})
        );
        assert!(beat_into(&mut view, &flags, 2, report).is_empty());
        assert!(beat_into(&mut view, &flags, 3, json!({"free_slots": 1})).is_empty());
        let events = beat_into(
            &mut view,
            &flags,
            4,
            json!({"computer_use_settle": {"codex": {"apps": 1}}}),
        );
        assert_eq!(events.len(), 1);
        let stored = crate::entities::run::V1Entity::to_v1(&view.worker("w1").unwrap());
        assert_eq!(
            stored["computer_use_settle"],
            json!({}),
            "a malformed entry settles nothing"
        );
    }

    // COMPUTER-USE-01: the beat answer carries the owner's pending "Check again" revision to the worker named, until
    // the worker reports it handled or the request is older than it stays fresh.
    #[test]
    fn the_beat_answer_carries_a_pending_check_until_it_is_handled_or_lapses() {
        let flags = Flags::from_iter([Flag::LinkV2]);
        let mut view = world();
        let asked = |view: &MemView, telemetry: Value, sequence: u64| {
            let cmd = Cmd::Beat {
                worker_id: "w1".into(),
                boot: 1,
                sequence,
                telemetry,
                held: Vec::new(),
            };
            let d = decide(view, &flags, cmd).expect("a beat");
            let crate::Reply::Link(Reply::Beat { computer_use_check, .. }) = d.reply else {
                panic!("not a beat answer")
            };
            computer_use_check
        };
        assert_eq!(asked(&view, Value::Null, 1), None, "no request, nothing carried");
        view.put_setting(
            crate::command::system::COMPUTER_USE_CHECK_REQUESTS,
            json!({"w1": {"rev": 2, "at": NOW - 60_000_000}, "w2": {"rev": 9, "at": NOW}}),
        );
        assert_eq!(asked(&view, json!({"free_slots": 1}), 2), Some(2));
        assert_eq!(
            asked(&view, json!({"computer_use_check": u64::MAX}), 2),
            Some(2),
            "a worker cannot acknowledge an owner request that does not exist"
        );
        assert_eq!(asked(&view, json!({"computer_use_check": 1}), 3), Some(2));
        assert_eq!(
            asked(&view, json!({"computer_use_check": 2}), 4),
            None,
            "handled: not carried again"
        );
        // The worker's report of what it handled is kept on its document, once.
        let events = beat_into(&mut view, &flags, 5, json!({"computer_use_check": 2}));
        assert_eq!(events.len(), 1);
        assert!(beat_into(&mut view, &flags, 6, json!({"computer_use_check": 2})).is_empty());
        assert!(
            beat_into(&mut view, &flags, 7, json!({"computer_use_check": 1})).is_empty(),
            "an older report cannot regress the handled revision"
        );
        assert_eq!(
            asked(&view, json!({"free_slots": 1}), 8),
            None,
            "its stored count holds"
        );
        // A request older than it stays fresh is not carried.
        view.put_setting(
            crate::command::system::COMPUTER_USE_CHECK_REQUESTS,
            json!({"w1": {"rev": 3, "at": NOW - 16 * 60 * 1_000_000}}),
        );
        assert_eq!(asked(&view, json!({"free_slots": 1}), 9), None, "lapsed");
    }

    // P5-01: with `QuotaDispatch` a beat's route attestations are journaled on the enrolled node when they change (or
    // grow old), and dispatch refuses a harness whose route failed while the node attests; with the flag off nothing
    // is journaled, and a node that stops attesting is never shut out by its old record.
    #[test]
    fn a_beats_route_attestations_are_journaled_when_they_change_and_dispatch_follows_them() {
        let mut view = world();
        view.put(&crate::entities::node::Node::from_v1(&json!({"id": "w1", "machine": "m1"})).unwrap());
        let routes = |list: Vec<Value>| json!({"routes": list});
        let on = Flags::from_iter([Flag::LinkV2, Flag::QuotaDispatch]);
        let off = Flags::from_iter([Flag::LinkV2]);
        let failing = routes(vec![
            attestation("w1", "codex", false, &["the micro-request failed: env.tool_missing"]),
            attestation("w2", "codex", true, &[]),
            json!({"route": {"node": "w1"}, "eligible": true}),
        ]);
        let mut fresh = world();
        fresh.put(&crate::entities::node::Node::from_v1(&json!({"id": "w1", "machine": "m1"})).unwrap());
        assert!(
            beat_into(&mut fresh, &off, 1, failing.clone()).is_empty(),
            "flag off: v1's beat"
        );
        let events = beat_into(&mut view, &on, 1, failing.clone());
        assert_eq!(events.len(), 1, "another node's and a malformed one are ignored");
        assert_eq!(events[0].stream, "node:w1");
        assert!(
            beat_into(&mut view, &on, 2, failing.clone()).is_empty(),
            "unchanged, not journaled again"
        );
        let now = TsUs(NOW);
        let why = crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now).expect("refused");
        assert!(why.contains("env.tool_missing"), "{why}");
        // The dispatch admission defers an agent step on that route, and a command stage needs no route.
        let config = Config::default();
        let worker = view.worker("w1").unwrap();
        let step = |stage: &str| {
            crate::entities::step::Step::from_v1(&json!({"id": "q1", "run_id": "run-1", "project": "demo",
                "stage": stage, "status": "queued", "harness": "codex", "attempt": 0}))
            .unwrap()
        };
        let admit = |view: &MemView, flags: &Flags, stage: &str| {
            crate::sched::quota::Ledger::new(view, &config, flags).admit(&step(stage), &worker, now)
        };
        assert!(matches!(
            admit(&view, &on, "implement"),
            crate::sched::quota::Admission::Defer { until: None, .. }
        ));
        assert_eq!(admit(&view, &on, "test"), crate::sched::quota::Admission::Admit);
        assert_eq!(
            admit(&view, &off, "implement"),
            crate::sched::quota::Admission::Admit,
            "flag off: v1's dispatch"
        );
        assert!(
            crate::sched::quota::route_refusal(&view, "w1", "claude", "demo", now).is_some(),
            "not attested"
        );
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w9", "codex", "demo", now),
            None,
            "a node that never attests"
        );
        // A beat without routes: the node no longer attests and is not held to its old record.
        beat_into(&mut view, &on, 3, json!({"free_slots": 1}));
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now),
            None
        );
        beat_into(&mut view, &on, 4, failing);
        assert!(crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now).is_some());
        let gone = TsUs(NOW + (ATTESTING_FRESH_S + 1) * TsUs::SECOND);
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", gone),
            None,
            "a node that stopped beating over link v2"
        );
        let passing = routes(vec![attestation("w1", "codex", true, &[])]);
        let events = beat_into(&mut view, &on, 5, passing);
        assert_eq!(events.len(), 1, "the eligibility changed");
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now),
            None
        );
        let at = view.node("w1").unwrap().to_v1()["routes"]["default|codex|default|default"]["at"].clone();
        assert_eq!(at, json!(NOW / 1_000_000), "the worker's time of the attestation");
        assert!(
            view.node("w1").unwrap().to_v1()["routes"]["default|codex|default|default"]
                .get("bypass")
                .is_none()
        );
        // RUN-MODE-01: a node switched to bypass mode attests its route on no layer and says so; the change is
        // journaled and the route still dispatches.
        let mut bypass = attestation("w1", "codex", true, &[]);
        bypass["layer"] = json!("none");
        bypass["bypass"] = json!(true);
        assert_eq!(beat_into(&mut view, &on, 6, routes(vec![bypass])).len(), 1);
        let record = view.node("w1").unwrap().to_v1()["routes"]["default|codex|default|default"].clone();
        assert_eq!((&record["layer"], &record["bypass"]), (&json!("none"), &json!(true)));
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now),
            None
        );
    }

    // P5-01: a tool one project's profile needs and the node lacks refuses the route for that project alone; the
    // node's other projects keep dispatching on it. A list the controller cannot read whole refuses every project.
    #[test]
    fn a_missing_tool_holds_back_only_the_steps_of_the_projects_that_need_it() {
        let mut view = world();
        view.put(&crate::entities::node::Node::from_v1(&json!({"id": "w1", "machine": "m1"})).unwrap());
        let on = Flags::from_iter([Flag::LinkV2, Flag::QuotaDispatch]);
        let mut a = attestation("w1", "codex", true, &[]);
        a["tools"] = json!({"cargo": true, "make": false});
        a["project_missing_tools"] = json!({"demo": ["make"]});
        assert_eq!(beat_into(&mut view, &on, 1, json!({"routes": [a.clone()]})).len(), 1);
        let now = TsUs(NOW);
        let why = crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now).expect("refused for demo");
        assert!(why.contains("`make`"), "{why}");
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w1", "codex", "other", now),
            None,
            "a project that needs no missing tool keeps the route"
        );
        let config = Config::default();
        let worker = view.worker("w1").unwrap();
        let admit = |project: &str| {
            let step = crate::entities::step::Step::from_v1(&json!({"id": "q1", "run_id": "run-1",
                "project": project, "stage": "implement", "status": "queued", "harness": "codex", "attempt": 0}))
            .unwrap();
            crate::sched::quota::Ledger::new(&view, &config, &on).admit(&step, &worker, now)
        };
        assert!(matches!(
            admit("demo"),
            crate::sched::quota::Admission::Defer { until: None, .. }
        ));
        assert_eq!(admit("other"), crate::sched::quota::Admission::Admit);

        // The tool arrives: the record changes and the project is admitted again.
        let mut fixed = a.clone();
        fixed.as_object_mut().unwrap().remove("project_missing_tools");
        assert_eq!(beat_into(&mut view, &on, 2, json!({"routes": [fixed]})).len(), 1);
        assert_eq!(
            crate::sched::quota::route_refusal(&view, "w1", "codex", "demo", now),
            None
        );

        // More projects than the cap, or one that cannot be read, refuse the route for every project.
        let mut many = a.clone();
        many["project_missing_tools"] = Value::Object(
            (0..=MAX_PROJECTS_MISSING)
                .map(|i| (format!("p{i}"), json!(["make"])))
                .collect(),
        );
        let (_, eligible, record) = route_attestation("w1", &many, now).unwrap();
        assert!(!eligible && record.get("project_missing_tools").is_none());
        let mut odd = a;
        odd["project_missing_tools"] = json!({"demo": ["make"], "x|y": ["make"]});
        assert!(!route_attestation("w1", &odd, now).unwrap().1);
    }

    // SANDBOX-NETNS-01: a Linux node that cannot give a session a network namespace of its own says so in its route
    // attestation; the record keeps it (plain, bounded), journals it again when it changes, and the route stays
    // eligible. An attestation without it reads as it always did.
    #[test]
    fn the_network_isolation_of_a_route_is_kept_and_refuses_nothing() {
        let mut view = world();
        view.put(&crate::entities::node::Node::from_v1(&json!({"id": "w1", "machine": "m1"})).unwrap());
        let on = Flags::from_iter([Flag::LinkV2, Flag::QuotaDispatch]);
        let now = TsUs(NOW);
        let plain = attestation("w1", "codex", true, &[]);
        let (_, eligible, record) = route_attestation("w1", &plain, now).unwrap();
        assert!(eligible && record.get("net_isolation").is_none());
        let mut gap = plain.clone();
        gap["net_isolation"] = json!(format!(
            "port_only: creating a user and network namespace failed: AppArmor\n{}",
            "x".repeat(400)
        ));
        let (_, eligible, record) = route_attestation("w1", &gap, now).unwrap();
        assert!(eligible, "never a refusal");
        let kept = record["net_isolation"].as_str().unwrap();
        assert!(kept.starts_with("port_only: ") && !kept.contains('\n'));
        assert_eq!(kept.chars().count(), MAX_NET_ISOLATION);
        assert_eq!(beat_into(&mut view, &on, 1, json!({"routes": [gap.clone()]})).len(), 1);
        assert!(
            beat_into(&mut view, &on, 2, json!({"routes": [gap]})).is_empty(),
            "unchanged"
        );
        let mut closed = plain;
        closed["net_isolation"] = json!("namespace");
        assert_eq!(
            beat_into(&mut view, &on, 3, json!({"routes": [closed]})).len(),
            1,
            "a change is journaled"
        );
        let routes = view.node("w1").unwrap().to_v1()["routes"].clone();
        assert_eq!(routes["default|codex|default|default"]["net_isolation"], "namespace");
    }

    #[test]
    fn a_workers_attestation_time_is_kept_within_the_controllers_clock() {
        let now = TsUs(NOW);
        let mut a = attestation("w1", "codex", true, &[]);
        a["at"] = json!(NOW / 1_000_000 + 9_999);
        let (_, _, record) = route_attestation("w1", &a, now).unwrap();
        assert_eq!(record["at"], json!(NOW / 1_000_000), "never in the future");
        a["at"] = json!(1);
        let (_, _, record) = route_attestation("w1", &a, now).unwrap();
        assert_eq!(
            record["at"],
            json!(NOW / 1_000_000 - ATTESTATION_FRESH_S),
            "never older than it lasts"
        );
    }

    // SCREEN-GUARD-01: every beat keeps what the worker's screen guard says, checked and bounded (a known state, short
    // safe ids, capped numbers), with no flag but the link's own; a report that does not check is not kept, and a beat
    // without one clears it.
    #[test]
    fn a_beat_keeps_the_checked_screen_report_and_a_beat_without_one_clears_it() {
        let view = world();
        let on = Flags::from_iter([Flag::LinkV2]);
        let with = |telemetry: Value| Cmd::Beat {
            worker_id: "w1".into(),
            boot: 1,
            sequence: 1,
            telemetry,
            held: Vec::new(),
        };
        let kept = |telemetry: Value| {
            let d = decide(&view, &on, with(telemetry)).expect("a beat");
            let ops: Vec<_> = d.volatile.iter().filter(|v| v.key == SCREEN).collect();
            assert_eq!(ops.len(), 1, "every beat writes the screen key once");
            ops[0].value.clone()
        };
        let report = json!({"screen": {"display": "main", "state": "in_use", "idle_s": 1_000_000_000_u64,
            "job_id": "job-1", "run_id": "run-1", "threshold_s": 600, "lent": true}});
        assert_eq!(
            kept(report),
            Some(
                json!({"display": "main", "state": "in_use", "idle_s": 366 * 86_400, "job_id": "job-1",
                        "run_id": "run-1", "threshold_s": 600, "lent": true, "at": NOW})
            )
        );
        let odd = json!({"screen": {"display": "main display", "state": "free", "idle_s": -3,
            "job_id": "x".repeat(65), "run_id": "run/../1", "lent": "yes"}});
        assert_eq!(
            kept(odd),
            Some(
                json!({"display": null, "state": "free", "idle_s": null, "job_id": null, "run_id": null,
                        "threshold_s": null, "lent": false, "at": NOW})
            )
        );
        for refused in [
            json!({"screen": {"state": "borrowed"}}),
            json!({"screen": {"display": "main"}}),
            json!({"screen": "free"}),
            json!({"free_slots": 1}),
        ] {
            assert_eq!(kept(refused.clone()), None, "{refused}");
        }
    }

    // SCREEN-GUARD-01: a beat whose screen report says `free` gives back the queued computer-use steps of the worker's
    // projects that a requeue for the screen holds; any other report, a step whose wait is not the screen's and
    // another project's step keep waiting.
    #[test]
    fn a_free_screen_report_gives_back_the_steps_held_for_the_screen() {
        let mut view = world();
        let until = (NOW / TsUs::SECOND + crate::failure_routing::SCREEN_HOLD_S) as f64;
        let wait = json!({"reason": "owner_present", "message": "The owner is using the screen", "until": until,
            "prior_not_before": null});
        for (id, project, not_before, computer_use) in [
            ("held", "demo", until, true),
            ("later", "demo", until + 60.0, true),
            ("elsewhere", "other", until, true),
            ("plain", "demo", until, false),
        ] {
            let step = crate::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1",
                "project": project, "stage": "implement", "status": "queued", "attempt": 1,
                "computer_use": computer_use, "recovery_not_before": not_before,
                crate::failure_routing::SCREEN_WAIT: wait}))
            .expect("a step");
            view.put(&step);
        }
        let on = Flags::from_iter([Flag::LinkV2]);
        let with = |state: &str, sequence: u64| Cmd::Beat {
            worker_id: "w1".into(),
            boot: 1,
            sequence,
            telemetry: json!({"screen": {"display": "main", "state": state, "threshold_s": 600}}),
            held: Vec::new(),
        };
        let released = |d: &Decision| -> Vec<String> {
            d.events
                .iter()
                .filter_map(|e| match &e.event {
                    kordlet_types::Event::Fields(f) if f.unset.contains(&"recovery_not_before".to_string()) => {
                        Some(f.id.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        for state in ["owner_active", "locked", "in_use", "unknown"] {
            let d = decide(&view, &on, with(state, 1)).expect("a beat");
            assert!(released(&d).is_empty(), "{state}");
        }
        let d = decide(&view, &on, with("free", 1)).expect("a beat");
        assert_eq!(released(&d), ["held"]);
    }

    // P4-10 `Slots`: a beat keeps what the worker says about its machine (the classes its governor closed, checked
    // and bounded; its slot counts; whether it measures its sleep) and the jobs it holds. A lease that lapsed while the
    // machine slept is renewed within the attempt's suspension, and the step keeps the record of the suspension. Off,
    // nothing is kept.
    #[test]
    fn a_slots_beat_keeps_the_machine_and_resumes_an_attempt_its_sleep_suspended() {
        let mut view = world();
        let mut s2 = view.step("s2").unwrap();
        s2.ext.insert(crate::lease::SUSPEND_LIMIT_FIELD.into(), json!(1800));
        view.put(&s2);
        let telemetry = json!({"governor": {"closed": "capacity.memory_pressure",
            "classes": {"agent": "capacity.memory_pressure", "command": "not a reason!", "bogus": "x"},
            "slots": {"agent": 99, "command": 2}, "sleep_watch": true}, "slept": {"slept_us": 600_000_000}});
        let cmd = |telemetry: Value| Cmd::Beat {
            worker_id: "w1".into(),
            boot: 1,
            sequence: 1,
            telemetry,
            held: vec![("s1".into(), "tok-s1".into()), ("s2".into(), "tok-s2".into())],
        };
        let on = Flags::from_iter([Flag::LinkV2, Flag::Slots]);
        let d = decide(&view, &on, cmd(telemetry.clone())).expect("a beat");
        let crate::Reply::Link(Reply::Beat { renewed, .. }) = &d.reply else {
            panic!("{:?}", d.reply)
        };
        assert_eq!(
            renewed,
            &["s1".to_string(), "s2".to_string()],
            "the suspended s2 resumes"
        );
        let volatile = |key: &str| d.volatile.iter().find(|v| v.key == key).and_then(|v| v.value.clone());
        assert_eq!(
            volatile(MACHINE).unwrap(),
            json!({"classes": {"agent": "capacity.memory_pressure"}, "slots": {"agent": 64, "command": 2},
                "sleep_watch": true, "at": NOW})
        );
        assert_eq!(volatile(HELD).unwrap(), json!({"jobs": ["s1", "s2"], "at": NOW}));
        let mut folded = view.clone();
        folded.apply_events(&d.events);
        let record = folded.step("s2").unwrap().ext.get(SUSPENDED_FIELD).cloned();
        assert_eq!(
            record,
            Some(json!({"since_us": NOW - 1, "resumed_us": NOW, "slept_us": 600_000_000}))
        );
        // Off: the lease still resumes (the grant's limit is the attempt's), but nothing about the machine is kept
        // and no suspension is recorded.
        let off = Flags::from_iter([Flag::LinkV2]);
        let d = decide(&view, &off, cmd(telemetry)).expect("a beat");
        assert!(d.volatile.iter().all(|v| v.key != MACHINE && v.key != HELD));
        assert!(
            d.events
                .iter()
                .all(|e| !e.event.payload().to_string().contains(SUSPENDED_FIELD))
        );
    }
}
