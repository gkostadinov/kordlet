//! The admin socket: `kordlet admin pause|resume|status|redact-event` without a second writer.
//!
//! A Unix socket (a named pipe on Windows) in the controller's private run directory, served by the controller
//! process itself through `kordlet_net::ipc` and independent of the HTTP stack. The peer must run as the same user;
//! its credentials are checked before a request is read. Every mutation is submitted to the one writer, so an admin
//! command never opens `journal.db` a second time.
//!
//! The protocol is one JSON request and one JSON response per connection:
//!
//! | Request | Response |
//! |---|---|
//! | `{"op": "status"}` | `{"ok": true, "paused", "last_seq", "read_only", "clock_failed", "degraded": [...]}` |
//! | `{"op": "pause"}`, `{"op": "resume"}` | `{"ok": true, "reply": <v1 body>}` (v1's `POST /api/v1/control`) |
//! | `{"op": "redact-event", "seq", "reason", "by"?}` | `{"ok": true, "seq": <the system.event_redacted seq>}` |
//! | `{"op": "hub-reopen-adoption", "reason"}` | `{"ok": true, "adoption_open": true}` (the owner's rollback to H3) |
//! | `{"op": "publish-release", "channel": "staging", "signed", "artifacts"}` | `{"ok": true, "manifest_sha256"}` |
//! | `{"op": "sign-release", "request"}` | `{"ok": true, "signed"}` (`crate::release::sign_fleet`) |
//! | `{"op": "custody-keys"}` | `{"ok": true, "custody_isolation", "epoch", "controller_epoch", "fleet", "permit"}` (`crate::release::custody_op`) |
//! | `{"op": "custody-key-init", "key": "fleet"\|"permit"}` | `{"ok": true, "key", "public_key", "fingerprint"}` |
//! | `{"op": "compat-close", "reason", "backup"?, "confirm"?}` | a preview `{"ok": true, "preview": true, "ready", "checks", "would"}`, or once confirmed and approved `{"ok": true, "closed": true, "seq", "approval"}` (`crate::retention_svc::compat_close`) |
//!
//! A failure answers `{"ok": false, "error": "<cause>"}`.
//!
//! **The eval channel.** A second endpoint ([`EVAL_ENDPOINT_NAME`]) serves the eval role (`ARCHITECTURE.md` 7.4,
//! 7.8), which writes back only the journaled pointer moves of its loop and the variants they name, and queues and
//! reads its candidate replays. It answers these ops and nothing else:
//!
//! | Request | Response |
//! |---|---|
//! | `{"op": "kit-doc", "scope"}` | `{"ok": true, "doc": <the kit:<scope> document or null>}` |
//! | `{"op": "kit-put", "scope", "variant", "files": {<path>: <text>}}` | `{"ok": true, "variant", "new"}` |
//! | `{"op": "kit-command", "command": <kordlet_domain kit command, wire form>}` | `{"ok": true}` |
//! | `{"op": "queue-replay", "replay": {project, case, oracle, kit_hash, replicates, model, terms, idempotency_key?}}` | `{"ok": true, "run_id", "job_id", "new"}` |
//! | `{"op": "replay-result", "job_id"}` | `{"ok": true, "status", "attempt", "result", "records", "replicates", "settled"}` |
//! | `{"op": "file-source-card", "card": {project, weakness_key, title, body, evidence?}}` | `{"ok": true, "card_id", "filed"}` |
//! | `{"op": "queue-model-call", "call": {mode, prompt, schema?, files?, purpose, timeout_s?, idempotency_key?}}` | `{"ok": true, "run_id", "job_id", "new", "used"}` |
//! | `{"op": "model-call-result", "job_id"}` | `{"ok": true, "status", "finished", "succeeded", "output"?, "usage"?, "failure"?}` |
//!
//! `queue-model-call` queues a model call on an allowlisted worker's harness login as the eval role
//! (`crate::model_calls::queue`, `kordlet_domain::model_call`): the payload is checked against its bounds and kept in
//! the content store, the step names its digest only, and the owner's caps and the usage-limit backoff decide whether
//! it is queued at all. A call queued under the eval role's idempotency key answers that call again. `model-call-result`
//! answers the eval role's own calls only. The admin endpoint answers `{"op": "model-calls"}` with the caps, what was
//! used and the backoff (`kordlet_domain::model_call::status`).
//!
//! `file-source-card` files a backlog card for a weakness no kit can address (`kordlet_eval::mine`), as
//! `system::Cmd::FileSourceCard` by `eval`: autopilot off, no merge or deploy, the body clipped, once per weakness key
//! (filing it again answers the same card with `filed` false). The eval side calls it through
//! `kordlet_eval::mine::file_source_card`.
//!
//! `queue-replay` keeps the replay's hidden material (the case and the oracle, `kordlet_types::link::ReplayOracle`)
//! in the content store apart from the step ([`put_hidden`]), then submits `system::Cmd::QueueReplay` as `eval`,
//! naming only that blob (a `replay` step the controller offers only to an attested worker on isolated custody; the
//! domain refuses the command from any other actor). The worker that holds the attempt's lease gets the case the
//! session needs at claim and each replicate's oracle after its workspace is destroyed, once: the replicates' marks
//! are journaled on the step (`system::Cmd::RecordReplayGate`), so a restart releases no oracle twice
//! (`kordlet_api::v2::link`). `replay-result` answers the step's status and result (the replicates' records the worker
//! reported, with each replicate's cost replaced by what its custody session settled) and, once the step finished and
//! its custody sessions ended, the usage the custody process settled, from the journaled spend record
//! (`crate::fx_sessions`): a replay's cost is that, never what the worker reported, and it survives a restart.
//!
//! On either route a replay names `kit_scope`, the scope its `kit_hash` variant is on (none for the builtin kit), and
//! the controller names the arm's session kit (`replay_session_kit`): the layers a card of the project runs on with the
//! arm in its scope's place. A replay with `route: "codex-login"` (no `terms`) runs on an allowlisted model-call
//! worker's own harness login instead (`kordlet_domain::model_call`): the controller opens no custody session for it
//! (`crate::fx_sessions` passes it over), and `replay-result` answers each record at cost `0` and `settled` as
//! `{cost_usd: 0, cost_basis: "subscription"}`. Its hidden material is kept and given out exactly as a custody
//! replay's.
//!
//! `kit-put` stores a variant's content in the controller's content store: at most
//! `kordlet_kit::store::ADMIT_MAX_FILES` text files and `ADMIT_MAX_BYTES` in all, hashing to `variant`, admitted for
//! the scope's layer by `KitStore::admit` (the kit validator; the frozen bounds clamp; recovery ladders and the
//! routing table only within the builtin's), then journaled as held (`kit_variant:<variant>`, actor `eval`). It is
//! idempotent by hash: `new` is false when the variant was held before. The eval plane's storage is bounded: at most
//! [`EVAL_VARIANTS_PER_SCOPE`] variants per scope and [`EVAL_VARIANT_BYTES`] in all.
//!
//! A command is read strictly (`kit::Cmd::from_json`), must be one the eval plane may issue
//! (`kit::Cmd::eval_may_issue`: a promotion with its canary, a canary phase move, a rollback to no champion or to a
//! kit the scope ran before, a pause that is not in force yet, and the power test's report `RecordPower`), is
//! journaled as the actor `eval` whatever `by` it claims, and is decided by the domain like any other. A promotion
//! names a kit whose content the controller holds. The owner's mode switch (`SetMode`) and the controller's own
//! demotion (`DemoteModes`) are never served here.
//!
//! **Who reaches it.** The peer must run as the controller's own OS user, as for the admin socket, checked before a
//! request is read. The deployment topology (`docs/v2/security.md`, Custody isolation; the flip runbook's custody
//! step) runs the controller, the eval role and the custody process (`fx`) as one dedicated OS user that no agent
//! runs as; workers and their agents run as other users. Under that topology the same-user rule is what authenticates
//! the eval role, and no agent can reach this endpoint. That is the only reason the controller trusts what the
//! channel reports: in particular `RecordPower`, the power test the owner's `auto` is decided on, is taken as the eval
//! role's own measurement because nothing else can send it. The eval role does not rely on the report either: it
//! serves `auto` only while its own stored evidence passes (`kordlet_eval::role::Observer::learning_mode`). On a host
//! where an agent could share the controller's user, custody is `shared_user` and `auto` is refused anyway.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use kordlet_domain::command::operator::Cmd as OperatorCmd;
use kordlet_domain::{Actor, Command, Reply, Submission, View};
use kordlet_net::ipc::{self, Endpoint, IpcError, PeerRule};
use serde_json::{Map, Value, json};

use crate::startup::{Handle, ServiceDeps, ServiceHandle};

/// The service name, for `Handle::service_state`.
pub const SERVICE: &str = "admin_sock";
/// The endpoint's name inside the run directory.
pub const ENDPOINT_NAME: &str = "admin";
/// How long an admin command waits for the writer.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a release or custody-key command waits: it asks the custody process and the writer in turn.
pub const RELEASE_TIMEOUT: Duration = Duration::from_secs(150);

/// The eval channel's name inside the run directory.
pub const EVAL_ENDPOINT_NAME: &str = "eval";
/// The actor every command of the eval channel is journaled under.
pub const EVAL_ACTOR: &str = "eval";

/// The endpoint of the admin socket in a run directory.
pub fn endpoint(dir: &Path) -> Endpoint {
    Endpoint::in_dir(dir, ENDPOINT_NAME)
}

/// The endpoint of the eval channel in a run directory.
pub fn eval_endpoint(dir: &Path) -> Endpoint {
    Endpoint::in_dir(dir, EVAL_ENDPOINT_NAME)
}

/// What the eval plane may do given the scope as journaled: a rollback goes back to no champion or to a kit that
/// was the scope's champion before (the rollout's baseline, the audit's best ancestor), never to a kit the scope never
/// ran; a pause does not overwrite a pause already in force (its needs-you text is the owner's to read).
fn eval_fits_scope(cmd: &kordlet_domain::command::kit::Cmd, doc: Option<&Value>) -> Result<(), &'static str> {
    use kordlet_domain::command::kit::Cmd;
    match cmd {
        Cmd::SetChampion {
            variant: Some(target), ..
        } => {
            let was_champion = doc
                .and_then(|d| d.get("history"))
                .and_then(Value::as_array)
                .is_some_and(|h| {
                    h.iter().any(|e| {
                        e.get("variant").and_then(Value::as_str) == Some(target.as_str())
                            || e.get("previous").and_then(Value::as_str) == Some(target.as_str())
                    })
                });
            if was_champion {
                Ok(())
            } else {
                Err("a rollback goes back to a kit the scope ran before")
            }
        }
        Cmd::SetPromotions { paused: true, .. }
            if doc
                .and_then(|d| d.get("promotions"))
                .and_then(|p| p.get("paused"))
                .and_then(Value::as_bool)
                == Some(true) =>
        {
            Err("promotions are paused already")
        }
        _ => Ok(()),
    }
}

/// Answers one request of the eval channel: `kit-doc` and `kit-command` only. Blocking, like [`handle_request`].
pub fn handle_eval_request(handle: &Handle, rt: &tokio::runtime::Handle, req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or_default();
    match op {
        "kit-doc" => {
            let Some(scope) = req.get("scope").and_then(Value::as_str) else {
                return error("kit-doc needs a scope");
            };
            let kind = kordlet_types::EntityKind::new(kordlet_domain::command::kit::KIND);
            let doc = handle.live().doc(&kind, scope).map(|d| d.doc);
            json!({"ok": true, "doc": doc.unwrap_or(Value::Null)})
        }
        "kit-command" => {
            let Some(wire) = req.get("command") else {
                return error("kit-command needs a command");
            };
            if wire.to_string().len() > kordlet_domain::command::kit::WIRE_MAX {
                return error("the kit command is too large");
            }
            let mut cmd = match kordlet_domain::command::kit::Cmd::from_json(wire) {
                Ok(c) => c,
                Err(e) => return error(e),
            };
            if let Err(why) = cmd.eval_may_issue() {
                return error(why);
            }
            let kind = kordlet_types::EntityKind::new(kordlet_domain::command::kit::KIND);
            let doc = handle.live().doc(&kind, cmd.scope()).map(|d| d.doc);
            if let Err(why) = eval_fits_scope(&cmd, doc.as_ref()) {
                return error(why);
            }
            // A promotion names a kit whose content the controller holds (`kit-put`), so the cards it serves render.
            if let kordlet_domain::command::kit::Cmd::StartCanary { candidate, .. } = &cmd {
                let store = kordlet_kit::store::KitStore::new(handle.journal().cas());
                if !matches!(store.get(candidate), Ok(Some(_))) {
                    return error("the controller does not hold that kit's content; put it with kit-put first");
                }
            }
            cmd.set_by(EVAL_ACTOR);
            let sub = Submission::new(Command::Kit(cmd), Actor::new(EVAL_ACTOR));
            let submitted =
                rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
            match submitted {
                Ok(Ok(Reply::RejectedAfterCommit(r))) => error(format!("rejected: {}", r.status())),
                Ok(Ok(_)) => json!({"ok": true}),
                Ok(Err(e)) => error(e),
                Err(_) => error("the writer did not answer in time"),
            }
        }
        "kit-put" => kit_put(handle, rt, req),
        "queue-replay" => queue_replay(handle, rt, req),
        "replay-result" => replay_result(handle, req),
        "file-source-card" => file_source_card(handle, rt, req),
        "queue-model-call" => {
            if req
                .as_object()
                .is_some_and(|o| o.keys().any(|k| k != "op" && k != "call"))
            {
                return error("queue-model-call takes a call only");
            }
            match req.get("call") {
                Some(call) => crate::model_calls::queue(handle, rt, EVAL_ACTOR, call),
                None => error("queue-model-call needs a call"),
            }
        }
        "model-call-result" => match req.get("job_id").and_then(Value::as_str) {
            Some(job) => crate::model_calls::result(handle, EVAL_ACTOR, job),
            None => error("model-call-result needs a job_id"),
        },
        "" => error("the request has no op"),
        other => error(format!("the eval channel does not serve {other:?}")),
    }
}

/// `queue-replay`: the eval role's candidate replay, queued as `system::Cmd::QueueReplay` by the actor `eval`. The
/// replay's hidden material (its `case` and `oracle`) is checked, kept in the content store ([`put_hidden`]) and taken
/// out of the body: the step names only its blob.
fn queue_replay(handle: &Handle, rt: &tokio::runtime::Handle, req: &Value) -> Value {
    let Some(mut body) = req.get("replay").and_then(Value::as_object).cloned() else {
        return error("queue-replay needs a replay");
    };
    if req
        .as_object()
        .is_some_and(|o| o.keys().any(|k| k != "op" && k != "replay"))
    {
        return error("queue-replay takes a replay only");
    }
    // A replay queued under its key before answers that replay, before anything is checked or stored: the eval role
    // asks again when an earlier answer did not reach it. The domain answers it again in the writer too.
    if let Some(key) = body.get("idempotency_key").filter(|k| !k.is_null()) {
        let key = match kordlet_domain::command::system::replay_idem_key(key) {
            Ok(key) => key,
            Err(e) => return error(format!("rejected: {e:?}")),
        };
        if let Some(prior) = kordlet_domain::command::system::queued_replay(&*handle.live(), &key) {
            return prior;
        }
    }
    let case = match kordlet_domain::command::system::replay_case(body.get("case").unwrap_or(&Value::Null)) {
        Ok(case) => case,
        Err(e) => return error(format!("rejected: {e:?}")),
    };
    let oracle = match kordlet_types::link::ReplayOracle::from_json(body.get("oracle").unwrap_or(&Value::Null)) {
        Ok(oracle) => oracle,
        Err(e) => return error(e),
    };
    // Checked before anything is stored (custody, the project, the caps), and again by the domain in the writer.
    let project = body.get("project").and_then(Value::as_str).unwrap_or_default();
    if let Err(e) = kordlet_domain::command::system::replay_admits(&*handle.live(), &handle.config().domain, project) {
        return error(format!("rejected: {e:?}"));
    }
    // The arm's session runs on the kit a card of the project would run on with the arm in its scope's place, named
    // by its merged hash, which the worker fetches for its lease (`crate::link_svc::worker_kit`).
    match replay_session_kit(handle, &mut body) {
        Ok(()) => {}
        Err(e) => return error(e),
    }
    let hidden = match put_hidden(&handle.journal().cas(), &Hidden { case, oracle }) {
        Ok(digest) => digest,
        Err(e) => return error(e),
    };
    body.remove("case");
    body.remove("oracle");
    body.insert(HIDDEN_FIELD.into(), Value::String(hidden));
    let cmd = kordlet_domain::command::system::Cmd::QueueReplay { body };
    let sub = Submission::new(Command::System(cmd), Actor::new(EVAL_ACTOR));
    let submitted = rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
    match submitted {
        Ok(Ok(Reply::V1(reply))) => reply,
        Ok(Ok(other)) => error(format!("unexpected reply: {other:?}")),
        Ok(Err(e)) => error(e),
        Err(_) => error("the writer did not answer in time"),
    }
}

/// The session kit of a replay (`session_kit`, `kordlet_domain::command::system::session_kit`): the kit a card's
/// implementation step of the replay's project runs on (`kordlet_domain::command::kit::layer_keys`: global, the
/// executor's, the project's, the project's on the executor, each scope's champion as the controller's pointers hold
/// it), with the replay's arm in its scope's place: its `kit_hash` variant on the layer its `kit_scope` (taken out of
/// the body) names, or no variant there for the builtin kit's own hash. The executor is the login route's harness; a
/// custody replay runs on no executor, so only the global and project scopes apply to it. Every variant must be one the
/// controller holds; the layers are merged over the builtin as a card's are (`kordlet_kit::layers::resolve_variants`)
/// and named with the hash they merge to, which the worker checks the kit it fetches against
/// (`crate::link_svc::worker_kit`). No layer at all is the builtin kit alone (`null`).
fn replay_session_kit(handle: &Handle, body: &mut Map<String, Value>) -> Result<(), String> {
    use kordlet_domain::command::kit::{champion, layer_keys, scope_layer};
    let scope = body.remove("kit_scope");
    if body.contains_key("session_kit") {
        return Err("rejected: the controller names a replay's session kit itself".into());
    }
    let kit = body
        .get("kit_hash")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let builtin = kit == kordlet_kit::Kit::load_embedded().hash();
    let scope = match scope.as_ref().and_then(Value::as_str) {
        Some(s) => s.to_string(),
        None if builtin => String::new(),
        None => return Err("rejected: a replay of a variant names its kit's scope".into()),
    };
    let login = body.get("route").and_then(Value::as_str) == Some(kordlet_types::model_call::LOGIN_REPLAY_ROUTE);
    let executor = if login {
        body.get("model")
            .and_then(|m| m.get("harness"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    } else {
        String::new()
    };
    let project = body
        .get("project")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let keys = layer_keys(&executor, &project);
    if !scope.is_empty() && (scope_layer(&scope).is_none() || !keys.iter().any(|(_, k)| *k == scope)) {
        return Err("rejected: the kit's scope is not one a card of this replay's project runs on".into());
    }
    let live = handle.live();
    let layers: Vec<(u8, String)> = keys
        .iter()
        .filter_map(|(n, key)| {
            if *key == scope {
                (!builtin).then(|| (*n, kit.clone()))
            } else if key.ends_with(':') {
                None
            } else {
                champion(&*live, key).map(|v| (*n, v))
            }
        })
        .collect();
    drop(live);
    if layers.is_empty() {
        body.insert("session_kit".into(), Value::Null);
        return Ok(());
    }
    let variants: Vec<(kordlet_kit::format::Layer, String)> = layers
        .iter()
        .map(|(n, v)| {
            kordlet_kit::format::Layer::ALL
                .get(usize::from(*n))
                .copied()
                .map(|l| (l, v.clone()))
                .ok_or("rejected: unknown kit layer")
        })
        .collect::<Result<_, _>>()?;
    let store = kordlet_kit::store::KitStore::new(handle.journal().cas());
    let resolved = kordlet_kit::layers::resolve_variants(&variants, &store)
        .map_err(|_| "the controller does not hold the replay's kit".to_string())?;
    let layers: Vec<Value> = layers.into_iter().map(|(n, v)| json!([n, v])).collect();
    body.insert("session_kit".into(), json!({"hash": resolved.hash, "layers": layers}));
    Ok(())
}

/// `file-source-card`: the eval role files a backlog card for a weakness no kit can address, as
/// `system::Cmd::FileSourceCard` by the actor `eval` (the domain refuses it from any other actor, and checks, clips
/// and files it once per weakness). A request larger than `system::SOURCE_CARD_WIRE_MAX` is refused here, before it
/// reaches the writer.
fn file_source_card(handle: &Handle, rt: &tokio::runtime::Handle, req: &Value) -> Value {
    use kordlet_domain::command::system;
    let Some(card) = req.get("card").and_then(Value::as_object).cloned() else {
        return error("file-source-card needs a card");
    };
    if req
        .as_object()
        .is_some_and(|o| o.keys().any(|k| k != "op" && k != "card"))
    {
        return error("file-source-card takes a card only");
    }
    if req.to_string().len() > system::SOURCE_CARD_WIRE_MAX {
        return error("the source card is too large");
    }
    let sub = Submission::new(
        Command::System(system::Cmd::FileSourceCard { body: card }),
        Actor::new(EVAL_ACTOR),
    );
    let submitted = rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
    match submitted {
        Ok(Ok(Reply::V1(reply))) => reply,
        Ok(Ok(other)) => error(format!("unexpected reply: {other:?}")),
        Ok(Err(e)) => error(e),
        Err(_) => error("the writer did not answer in time"),
    }
}

/// `replay-result`: a replay step's status, attempt and result, and the usage its custody sessions settled at, from
/// the journaled spend record (`crate::fx_sessions`), so it survives a controller restart. `settled` is answered once
/// the step is no longer queued or running and no session of the attempt is open; `replicates` is each replicate's
/// settled usage as its session was ended at the worker's report; `records` are the worker's records with each
/// replicate's `cost_usd` replaced by what the custody process settled (`null` where that is not known): a replay's
/// cost is never what the worker reported.
fn replay_result(handle: &Handle, req: &Value) -> Value {
    let Some(job_id) = req.get("job_id").and_then(Value::as_str) else {
        return error("replay-result needs a job_id");
    };
    let live = handle.live();
    let Some(step) = live
        .step(job_id)
        .filter(|s| s.stage() == kordlet_domain::entities::step::REPLAY_STAGE)
    else {
        return error("no replay step has that id");
    };
    let doc = step.to_v1();
    let status = doc.get("status").cloned().unwrap_or(Value::Null);
    let finished = !matches!(status.as_str(), Some("queued" | "running"));
    if kordlet_types::model_call::login_replay(&doc) {
        return login_replay_result(&doc, step.attempt(), status, finished);
    }
    let account = crate::fx_sessions::AttemptAccount::journaled(&doc, step.attempt());
    let settled = account
        .as_ref()
        .filter(|a| finished && a.open_cap_usd.is_none() && a.sessions > 0)
        .map(crate::fx_sessions::AttemptAccount::usage);
    let replicates: BTreeMap<u32, Value> = account.map(|a| a.replicates).unwrap_or_default();
    // Each record's cost is the one its own replicate (the record's `replicate`) settled at; a record without one, or
    // two records of one replicate, make the result unreadable rather than costed by position.
    let mut records: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for r in doc
        .pointer("/result/data/records")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(replicate) = r
            .get("replicate")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        else {
            return error("a replay record names no replicate");
        };
        if !seen.insert(replicate) {
            return error("two replay records name one replicate");
        }
        let mut r = r.clone();
        let cost = replicates
            .get(&replicate)
            .and_then(|u| u.get("cost_usd"))
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(o) = r.as_object_mut() {
            o.insert("cost_usd".into(), cost);
        }
        records.push(r);
    }
    let replicates: Map<String, Value> = replicates.into_iter().map(|(r, u)| (r.to_string(), u)).collect();
    json!({"ok": true, "status": status, "attempt": step.attempt(),
        "result": doc.get("result").cloned().unwrap_or(Value::Null), "records": records,
        "replicates": replicates, "settled": settled.unwrap_or(Value::Null)})
}

/// `replay-result` of a replay on a worker's login: no custody session ran and no dollar was spent (the owner's
/// subscription paid, bounded by the caps for model calls), so each record costs `0` and, once the step finished,
/// `settled` is `{cost_usd: 0, cost_basis: "subscription", sessions}`. Records are read as for the custody route: each
/// names its replicate once.
fn login_replay_result(doc: &Value, attempt: i64, status: Value, finished: bool) -> Value {
    let mut records: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for r in doc
        .pointer("/result/data/records")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(replicate) = r.get("replicate").and_then(Value::as_u64) else {
            return error("a replay record names no replicate");
        };
        if !seen.insert(replicate) {
            return error("two replay records name one replicate");
        }
        let mut r = r.clone();
        if let Some(o) = r.as_object_mut() {
            o.insert("cost_usd".into(), json!(0.0));
        }
        records.push(r);
    }
    let settled = finished
        .then(|| json!({"cost_usd": 0.0, "cost_basis": "subscription", "sessions": records.len(), "capped": false}));
    json!({"ok": true, "status": status, "attempt": attempt,
        "result": doc.get("result").cloned().unwrap_or(Value::Null), "records": records,
        "replicates": {}, "settled": settled.unwrap_or(Value::Null)})
}

/// The most distinct variants the eval plane may put for one scope ([`kit_put`]).
pub const EVAL_VARIANTS_PER_SCOPE: usize = 50;
/// The most bytes of variant content the eval plane may put, all scopes together.
pub const EVAL_VARIANT_BYTES: u64 = 64 * 1024 * 1024;

/// `kit-put`: stores a variant's files in the controller's content store, admitted as `KitStore::admit` admits them
/// for the scope's layer, and journals that the controller holds it (`kit::Cmd::RecordVariant`) as `eval`. The
/// files must hash to the `variant` named. Putting a variant again stores and journals nothing new. A new variant is
/// refused once its scope holds [`EVAL_VARIANTS_PER_SCOPE`] recorded variants or the recorded variants hold
/// [`EVAL_VARIANT_BYTES`] in all.
///
/// The blobs are written before the journal records the variant (the record must never claim content the store
/// does not hold), so a writer that times out after the blobs leaves unrecorded blobs behind; putting the same
/// variant again records them. Collecting unrecorded blobs is a pass over the content store that is not built yet.
/// A put reserves its place before it writes ([`reserve`]), so the caps hold under concurrent connections without a
/// lock held across the write.
fn kit_put(handle: &Handle, rt: &tokio::runtime::Handle, req: &Value) -> Value {
    use kordlet_domain::command::kit::{Cmd, Reply as KitReply, scope_layer};
    use kordlet_kit::format::{KitFile, KitTree, Layer};
    use kordlet_kit::store::{ADMIT_MAX_BYTES, ADMIT_MAX_FILES, KitStore};
    let allowed = ["op", "scope", "variant", "files"];
    if let Some(k) = req
        .as_object()
        .and_then(|o| o.keys().find(|k| !allowed.contains(&k.as_str())))
    {
        return error(format!("kit-put does not take {k:?}"));
    }
    let (Some(scope), Some(variant), Some(files)) = (
        req.get("scope").and_then(Value::as_str),
        req.get("variant").and_then(Value::as_str),
        req.get("files").and_then(Value::as_object),
    ) else {
        return error("kit-put needs a scope, a variant and its files");
    };
    let Some(layer) = scope_layer(scope).and_then(|n| Layer::ALL.get(usize::from(n)).copied()) else {
        return error("unknown kit scope");
    };
    if files.len() > ADMIT_MAX_FILES {
        return error(format!("the variant has more than {ADMIT_MAX_FILES} files"));
    }
    let mut tree = KitTree::new();
    let mut bytes = 0usize;
    for (path, text) in files {
        let Some(text) = text.as_str() else {
            return error("each file of kit-put is text");
        };
        bytes += text.len();
        if bytes > ADMIT_MAX_BYTES {
            return error(format!("the variant is larger than {ADMIT_MAX_BYTES} bytes"));
        }
        tree.insert(path.clone(), KitFile::text(text));
    }
    if kordlet_kit::hash::tree_hash(&tree) != variant {
        return error("the files do not hash to the variant named");
    }
    // The eval endpoint serves connections concurrently. A put reserves its place under a short lock: the caps
    // count the recorded variants and the puts still in flight, so two puts cannot both pass a cap only one of them
    // fits, and no lock is held across the store write or the writer's answer. The reservation is released when
    // this put ends, however it ends.
    let _reserved = match reserve(handle, scope, variant, bytes as u64) {
        Ok(r) => r,
        Err(why) => return error(why),
    };
    let policy = match kordlet_kit::validate::Policy::from_env() {
        Ok(p) => p,
        Err(e) => return error(e),
    };
    if let Err(e) = KitStore::new(handle.journal().cas()).admit(&tree, layer, &policy) {
        return error(e);
    }
    let cmd = Cmd::RecordVariant {
        scope: scope.to_string(),
        variant: variant.to_string(),
        files: tree.len() as u64,
        bytes: bytes as u64,
        by: EVAL_ACTOR.into(),
    };
    let sub = Submission::new(Command::Kit(cmd), Actor::new(EVAL_ACTOR));
    match rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await }) {
        Ok(Ok(Reply::Kit(KitReply::VariantRecorded { variant, new }))) => {
            json!({"ok": true, "variant": variant, "new": new})
        }
        Ok(Ok(Reply::RejectedAfterCommit(r))) => error(format!("rejected: {}", r.status())),
        Ok(Ok(_)) => error("the writer answered kit-put with something else"),
        Ok(Err(e)) => error(e),
        Err(_) => error("the writer did not answer in time"),
    }
}

/// The variants being put right now, by variant: their scope and size.
static IN_FLIGHT: std::sync::Mutex<std::collections::BTreeMap<String, (String, u64)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// A place among the puts in flight, released when dropped.
struct Reservation(Option<String>);

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(variant) = self.0.take() {
            IN_FLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&variant);
        }
    }
}

/// Checks the eval plane's caps for a new `variant` of `scope` and `bytes`, counting the variants the journal
/// records and the puts in flight, and reserves its place; a variant recorded or in flight already needs none.
fn reserve(handle: &Handle, scope: &str, variant: &str, bytes: u64) -> Result<Reservation, String> {
    let mut flight = IN_FLIGHT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let held = handle.live().docs_of(&kordlet_types::EntityKind::new(
        kordlet_domain::command::kit::VARIANT_KIND,
    ));
    if held.iter().any(|d| d.id == variant) || flight.contains_key(variant) {
        return Ok(Reservation(None));
    }
    let in_scope = held
        .iter()
        .filter(|d| d.doc.get("scope").and_then(Value::as_str) == Some(scope))
        .count()
        + flight.values().filter(|(s, _)| s == scope).count();
    if in_scope >= EVAL_VARIANTS_PER_SCOPE {
        return Err(format!(
            "the scope holds {EVAL_VARIANTS_PER_SCOPE} variants already, the most the eval plane may put"
        ));
    }
    let total: u64 = held
        .iter()
        .filter_map(|d| d.doc.get("bytes").and_then(Value::as_u64))
        .sum::<u64>()
        + flight.values().map(|(_, b)| b).sum::<u64>();
    if total + bytes > EVAL_VARIANT_BYTES {
        return Err(format!(
            "the variants hold {total} bytes; this one would pass the eval plane's {EVAL_VARIANT_BYTES}"
        ));
    }
    flight.insert(variant.to_string(), (scope.to_string(), bytes));
    Ok(Reservation(Some(variant.to_string())))
}

// ---- The hidden material of queued replays, and when a worker gets it. ----

/// The field of a replay step's `replay_job` that names its hidden material's blob.
pub const HIDDEN_FIELD: &str = "hidden_sha256";

/// A replay's hidden material: the case (`kordlet_domain::command::system::replay_case`: its id, card, base and
/// accepted commits, brief and base time) and the oracle.
#[derive(Debug, Clone, PartialEq)]
pub struct Hidden {
    pub case: Value,
    pub oracle: kordlet_types::link::ReplayOracle,
}

/// Keeps `hidden` in the controller's content store, beside its journal on the controller's private storage: never in
/// a journaled event, the step, the board, the timeline or the v1 mirror (which links only named artifacts). Answers
/// the blob's digest, which the step names.
pub fn put_hidden(cas: &kordlet_journal::cas::Cas, hidden: &Hidden) -> Result<String, String> {
    // A random salt, so the digest the step names links no two replays of one case and confirms no guess of it.
    let mut salt = [0u8; 16];
    kordlet_types::Entropy::fill(&mut kordlet_secrets::sign::OsEntropy, &mut salt);
    cas.put(&hidden_bytes(hidden, &salt))
        .map(|d| d.hex())
        .map_err(|_| "the replay's hidden material could not be stored".to_string())
}

/// The bytes [`put_hidden`] stores for `hidden` with `salt`.
pub fn hidden_bytes(hidden: &Hidden, salt: &[u8]) -> Vec<u8> {
    json!({"salt": hex::encode(salt), "case": hidden.case, "oracle": hidden.oracle.to_json()})
        .to_string()
        .into_bytes()
}

/// The hidden material of the replay step `step` (its document), read back from the content store.
pub fn hidden_of(cas: &kordlet_journal::cas::Cas, step: &Value) -> Result<Hidden, String> {
    let digest = step
        .get("replay_job")
        .and_then(|j| j.get(HIDDEN_FIELD))
        .and_then(Value::as_str)
        .and_then(kordlet_journal::cas::Sha256::from_hex)
        .ok_or("the replay names no hidden material")?;
    let bytes = cas
        .get(&digest)
        .ok()
        .flatten()
        .ok_or("the controller does not hold the replay's hidden material")?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| "the replay's hidden material is not readable")?;
    let oracle = kordlet_types::link::ReplayOracle::from_json(v.get("oracle").unwrap_or(&Value::Null))?;
    Ok(Hidden {
        case: v.get("case").cloned().unwrap_or(Value::Null),
        oracle,
    })
}

/// Sends one admin request to a running controller (the client side of `kordlet admin`).
pub fn call(dir: &Path, request: &Value) -> Result<Value, IpcError> {
    ipc::call(&endpoint(dir), request)
}

fn error(message: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": message.to_string()})
}

fn reply_body(reply: Reply) -> Value {
    match reply {
        Reply::V1(body) => body,
        Reply::Empty => Value::Null,
        Reply::RejectedAfterCommit(r) => json!({"rejected_after_commit": r.status()}),
        _ => Value::Null,
    }
}

/// Answers one admin request. Blocking: it runs on the IPC server's connection thread.
pub fn handle_request(handle: &Handle, rt: &tokio::runtime::Handle, req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or_default();
    match op {
        "status" => status(handle),
        "model-calls" => json!({"ok": true, "model_calls": kordlet_domain::model_call::status(
            &*handle.live(), &handle.config().domain, handle.now())}),
        "pause" | "resume" => {
            let mut body = Map::new();
            body.insert("paused".into(), Value::Bool(op == "pause"));
            let sub = Submission::new(Command::Operator(OperatorCmd::Control { body }), Actor::new("owner"));
            let submitted =
                rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
            match submitted {
                Ok(Ok(reply)) => json!({"ok": true, "reply": reply_body(reply)}),
                Ok(Err(e)) => error(e),
                Err(_) => error("the writer did not answer in time"),
            }
        }
        "hub-reopen-adoption" => {
            let reason = req
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if reason.is_empty() {
                return error("hub-reopen-adoption needs a reason");
            }
            let cmd = kordlet_domain::command::hub::Cmd::ReopenAdoption { reason };
            let sub = Submission::new(Command::Hub(cmd), Actor::new("owner"));
            let submitted =
                rt.block_on(async { tokio::time::timeout(COMMAND_TIMEOUT, handle.submit_detailed(sub)).await });
            match submitted {
                Ok(Ok(_)) => json!({"ok": true, "adoption_open": true}),
                Ok(Err(e)) => error(e),
                Err(_) => error("the writer did not answer in time"),
            }
        }
        "redact-event" => {
            let Some(seq) = req.get("seq").and_then(Value::as_i64) else {
                return error("redact-event needs an integer seq");
            };
            let reason = req
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if reason.is_empty() {
                return error("redact-event needs a reason");
            }
            let by = req.get("by").and_then(Value::as_str).unwrap_or("admin").to_string();
            let redacted = rt.block_on(async {
                tokio::time::timeout(COMMAND_TIMEOUT, handle.redact_event(seq, &reason, &by)).await
            });
            match redacted {
                Ok(Ok(seq)) => json!({"ok": true, "seq": seq}),
                Ok(Err(e)) => error(e),
                Err(_) => error("the writer did not answer in time"),
            }
        }
        "publish-release" | "sign-release" | "custody-keys" | "custody-key-init" => {
            let journal = handle.journal().clone();
            let now = journal.clock().now();
            let req = req.clone();
            let fx_socket = handle.config().fx_socket.clone();
            let approvals = handle
                .service_state(crate::approvals_svc::SERVICE)
                .and_then(|s| s.downcast::<crate::approvals_svc::ApprovalsService>().ok());
            let custody_op = op.starts_with("custody-");
            // The timer and the blocking task are made inside the runtime: this connection thread is not one of its
            // threads, and making either outside it panics and drops the connection unanswered.
            match rt.block_on(async move {
                tokio::time::timeout(
                    RELEASE_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        if custody_op {
                            return crate::release::custody_op(&journal, fx_socket.as_deref(), &req);
                        }
                        let ports = crate::release::FleetPorts::of(&journal, fx_socket.as_deref(), approvals);
                        crate::release::admin_op(&journal, &req, now, &ports)
                    }),
                )
                .await
            }) {
                Ok(Ok(reply)) => reply,
                Ok(Err(e)) => error(e),
                Err(_) => error("the release service did not answer in time"),
            }
        }
        "compat-close" => match crate::retention_svc::CloseRequest::from_json(req) {
            Ok(close) => crate::retention_svc::compat_close(
                handle.journal(),
                &close,
                handle.now(),
                &crate::retention_svc::HandleApprovals { handle, rt },
            ),
            Err(e) => error(e),
        },
        "" => error("the request has no op"),
        other => error(format!("unknown admin op {other:?}")),
    }
}

fn status(handle: &Handle) -> Value {
    let live = handle.live();
    let degraded: Vec<Value> = live
        .degraded()
        .into_iter()
        .map(|d| json!({"mode": d.mode, "detail": d.detail}))
        .collect();
    json!({
        "ok": true,
        "paused": live.setting("paused").unwrap_or(Value::Bool(false)),
        "last_seq": live.last_seq(),
        "read_only": handle.read_only(),
        "clock_failed": handle.clock_failed(),
        "degraded": degraded,
    })
}

/// Registration point: starts this module's service, or returns `None` when it has nothing to run.
///
/// It runs when the configuration names a run directory (`Config::run_dir`).
pub fn service(deps: &ServiceDeps) -> Option<ServiceHandle> {
    let dir = deps.config.run_dir.clone()?;
    let admin = serve_endpoint(deps, endpoint(&dir), "kordlet-admin-sock", handle_request)?;
    // The eval channel is optional: without it the admin socket still serves.
    let eval = serve_endpoint(deps, eval_endpoint(&dir), "kordlet-eval-sock", handle_eval_request);
    let task = tokio::spawn(async move {
        let _ = admin.await;
        if let Some(e) = eval {
            let _ = e.await;
        }
    });
    Some(ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

type Answer = fn(&Handle, &tokio::runtime::Handle, &Value) -> Value;

/// Binds `ep` and serves it on its own thread until shutdown; the receiver resolves when the thread ends.
fn serve_endpoint(
    deps: &ServiceDeps,
    ep: Endpoint,
    thread_name: &str,
    answer: Answer,
) -> Option<tokio::sync::oneshot::Receiver<()>> {
    let listener = match ipc::bind(&ep) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, endpoint = thread_name, "could not bind a controller socket; it is unavailable");
            return None;
        }
    };
    let stopper = listener.stopper();
    let handle = deps.handle.clone();
    let rt = tokio::runtime::Handle::current();
    // Its own thread, not `spawn_blocking`: a runtime that is dropped without a shutdown never waits for it.
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let spawned = std::thread::Builder::new().name(thread_name.into()).spawn(move || {
        let served = handle.clone();
        ipc::serve(
            listener,
            PeerRule::same_user(),
            move |_peer: &kordlet_proc::PeerCred, req: Value| answer(&served, &rt, &req),
        );
        let _ = done_tx.send(());
    });
    let thread = match spawned {
        Ok(t) => std::sync::Mutex::new(Some(t)),
        Err(e) => {
            tracing::error!(error = %e, endpoint = thread_name, "could not start a controller socket thread");
            return None;
        }
    };
    deps.handle.on_shutdown(Box::new(move || {
        stopper.stop();
        let t = thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(t) = t {
            let _ = t.join();
        }
    }));
    Some(done_rx)
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}
