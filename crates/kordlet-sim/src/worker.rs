//! Scripted workers, and the stubbed controller side of the worker protocol they speak.
//!
//! A [`ScriptedWorker`] is the worker loop without a machine: register, claim, run the session its provider plans,
//! report metered usage with each heartbeat under a label it never reuses, push its result to the forge and complete
//! with proof of the head it pushed. It retries what got no answer (a full disk, a lost reply) and gives a step up
//! when the controller says its lease is gone. Crashes and link drops come from [`crate::fault::Fault`].
//!
//! [`StubProtocol`] is a [`Decider`] for the same protocol, used until the domain packages fill the real seams
//! (`claim`, `lease`, `complete`, `expiry`, P1-02 and P1-03): claims grant the oldest queued step, or a running
//! step whose lease row is gone; heartbeats renew and meter usage onto the card, stopping it when a cap is passed;
//! completions are fenced by the lease and accept `done` only with proof of the head the controller observed; ticks
//! expire leases. It is deliberately small and honest, so a bug planted around it (a lens that hides lease rows)
//! shows what the invariants catch. Once P1-12 wires the engine, simulations switch to `Deciders::Engine`.

use kordlet_domain::command::{card as card_cmd, system, worker as worker_cmd};
use kordlet_domain::engine::{Decision, LeaseOp, on_top};
use kordlet_domain::entities::{card, run, step, worker};
use kordlet_domain::view::fields_set;
use kordlet_domain::{Command, Ctx, Rejection, Reply, Submission, View};
use kordlet_types::{LeaseState, NewEvent, TsUs, rfc3339, sha256};
use serde_json::{Map, Value, json};

use crate::invariant::{self, Caps, Metered};
use crate::provider::{ScriptedProvider, SessionEnd, SessionPlan};
use crate::world::{Decider, SubmitError, TARGET_KIND, Usage, World};

// ---- the scripted worker ------------------------------------------------------------------------------------------

/// A usage report waiting for the controller to acknowledge it; it is resent under the same label until then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageReport {
    pub label: String,
    pub spend_micro_usd: u64,
    pub active_us: u64,
}

/// The step a worker believes it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub step: String,
    pub attempt: i64,
    pub token: String,
    pub card: String,
    pub target: String,
    pub plan: Option<SessionPlan>,
    pub worked_us: u64,
    pub unmetered_us: u64,
    pub last_contact: Option<TsUs>,
    pub unacked: Option<UsageReport>,
    pub completion: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    Register,
    Claim,
    Heartbeat,
    Complete,
}

/// One scripted worker.
#[derive(Debug, Clone)]
pub struct ScriptedWorker {
    id: String,
    registered: bool,
    link_down_until: Option<TsUs>,
    held: Option<Held>,
    sent: Option<Sent>,
    reports: u64,
    /// Steps it completed and had acknowledged.
    pub completed: u64,
    /// Steps it gave up because the controller said the lease was gone.
    pub lost_leases: u64,
    /// Times it crashed.
    pub crashes: u64,
}

fn token_hash(token: &str) -> [u8; 32] {
    sha256(token.as_bytes())
}

impl ScriptedWorker {
    /// A fresh worker process.
    pub fn new(id: &str) -> ScriptedWorker {
        ScriptedWorker {
            id: id.to_string(),
            registered: false,
            link_down_until: None,
            held: None,
            sent: None,
            reports: 0,
            completed: 0,
            lost_leases: 0,
            crashes: 0,
        }
    }

    /// The worker's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The step it believes it holds.
    pub fn held(&self) -> Option<&Held> {
        self.held.as_ref()
    }

    /// The process dies: everything in memory is gone and the next contact registers again.
    pub fn crash(&mut self) {
        let id = std::mem::take(&mut self.id);
        let (completed, lost, crashes) = (self.completed, self.lost_leases, self.crashes);
        *self = ScriptedWorker::new(&id);
        self.completed = completed;
        self.lost_leases = lost;
        self.crashes = crashes + 1;
    }

    /// The link to the controller is down until `until`; the session keeps working meanwhile.
    pub fn drop_link(&mut self, until: TsUs) {
        self.link_down_until = Some(until);
    }

    fn submission(&self, command: worker_cmd::Cmd) -> Submission {
        Submission::new(
            Command::Worker(command),
            kordlet_domain::engine::Actor::new(&format!("node:{}", self.id)),
        )
    }

    fn lease_body(held: &Held) -> Map<String, Value> {
        let mut body = Map::new();
        body.insert("job_id".into(), json!(held.step));
        body.insert("lease_token".into(), json!(held.token));
        body.insert("attempt".into(), json!(held.attempt));
        body
    }

    /// The next request this worker makes at `now`, or `None` when it cannot reach the controller. Work done since
    /// the last contact is metered with the provider and recorded in the world's usage ledger under a new label.
    pub fn next_request(
        &mut self,
        now: TsUs,
        provider: &mut ScriptedProvider,
        world: &mut World,
    ) -> Option<Submission> {
        if self.link_down_until.is_some_and(|until| now < until) {
            self.progress(now, provider, world);
            return None;
        }
        if !self.registered {
            self.sent = Some(Sent::Register);
            return Some(self.submission(worker_cmd::Cmd::Register {
                worker_id: self.id.clone(),
                body: Map::new(),
            }));
        }
        if self.held.is_none() {
            self.sent = Some(Sent::Claim);
            return Some(self.submission(worker_cmd::Cmd::Claim {
                worker_id: self.id.clone(),
                interactive: false,
                ticket: None,
            }));
        }
        self.progress(now, provider, world);
        let held = self.held.as_ref()?;
        if held.unacked.is_none()
            && held.unmetered_us == 0
            && let Some(body) = &held.completion
        {
            self.sent = Some(Sent::Complete);
            return Some(self.submission(worker_cmd::Cmd::Complete {
                worker_id: self.id.clone(),
                body: body.clone(),
            }));
        }
        let mut body = Self::lease_body(held);
        if let Some(report) = &held.unacked {
            body.insert(
                "usage".into(),
                json!({"label": report.label, "spend_micro_usd": report.spend_micro_usd, "active_us": report.active_us}),
            );
        }
        self.sent = Some(Sent::Heartbeat);
        Some(self.submission(worker_cmd::Cmd::Heartbeat {
            worker_id: self.id.clone(),
            body,
        }))
    }

    /// Advances the session to `now`: work, usage reports, and the completion once the plan is done.
    fn progress(&mut self, now: TsUs, provider: &mut ScriptedProvider, world: &mut World) {
        let Some(held) = self.held.as_mut() else {
            return;
        };
        if held.completion.is_some() {
            return;
        }
        let plan = held.plan.get_or_insert_with(|| provider.start_session(now)).clone();
        let last = *held.last_contact.get_or_insert(now);
        let elapsed = u64::try_from(now.since(last)).unwrap_or(0);
        held.last_contact = Some(now);
        let quota_now = !provider.available(now);
        let add = elapsed.min(plan.work_us.saturating_sub(held.worked_us));
        held.worked_us += add;
        held.unmetered_us += add;
        if held.unacked.is_none() && held.unmetered_us > 0 {
            self.reports += 1;
            let label = format!("{}:{}:{}:{}", held.step, held.attempt, self.id, self.reports);
            let active_us = std::mem::take(&mut held.unmetered_us);
            let spend_micro_usd = provider.cost(active_us);
            let usage = Usage {
                card: held.card.clone(),
                spend_micro_usd,
                active_us,
            };
            // Labels carry the worker's own counter, so a label is never produced twice.
            let _ = world.record_usage(&label, usage);
            held.unacked = Some(UsageReport {
                label,
                spend_micro_usd,
                active_us,
            });
        }
        let end = if quota_now { SessionEnd::Quota } else { plan.end.clone() };
        if held.worked_us < plan.work_us && end != SessionEnd::Quota {
            return;
        }
        let mut body = Self::lease_body(held);
        match end {
            SessionEnd::Success => {
                let head = hex::encode(&sha256(format!("{}:{}:{}", held.step, held.attempt, self.id).as_bytes())[..20]);
                // The push lands on the forge even when the controller cannot record the observation.
                let _ = world.set_forge_head(&held.target, &head);
                body.insert("status".into(), json!("done"));
                body.insert("result".into(), json!({"proof": {"target": held.target, "head": head}}));
            }
            SessionEnd::Failure { code } => {
                body.insert("status".into(), json!("failed"));
                body.insert("failure".into(), json!({"code": code}));
            }
            SessionEnd::Quota => {
                body.insert("status".into(), json!("failed"));
                body.insert("failure".into(), json!({"code": QUOTA_CODE}));
            }
        }
        held.completion = Some(body);
    }

    /// The controller answered the last request.
    pub fn on_reply(&mut self, result: Result<Reply, SubmitError>) {
        let sent = self.sent.take();
        match (sent, result) {
            (_, Err(SubmitError::Unavailable(_))) => {}
            (Some(Sent::Register), Ok(_)) => self.registered = true,
            (Some(Sent::Claim), Ok(Reply::Claim { job: Some(job) })) => self.held = Held::from_job(&job),
            (Some(Sent::Claim), Err(SubmitError::Rejected(Rejection::Forbidden(_)))) => self.registered = false,
            (Some(Sent::Heartbeat), Ok(reply)) => {
                let cancelled = matches!(&reply, Reply::V1(v) if v.get("cancel") == Some(&json!(true)));
                if cancelled {
                    self.held = None;
                } else if let Some(held) = self.held.as_mut() {
                    held.unacked = None;
                }
            }
            (Some(Sent::Complete), Ok(_)) => {
                self.held = None;
                self.completed += 1;
            }
            (Some(Sent::Heartbeat | Sent::Complete), Err(SubmitError::Rejected(_))) => {
                self.held = None;
                self.lost_leases += 1;
            }
            _ => {}
        }
    }

    /// The controller may have committed the last request, but its answer never arrived: the worker retries it as
    /// it stands, under the same usage label and with the same completion.
    pub fn on_lost(&mut self) {
        self.sent = None;
    }
}

impl Held {
    fn from_job(job: &Value) -> Option<Held> {
        let field = |key: &str| job.get(key).and_then(Value::as_str).map(str::to_string);
        Some(Held {
            step: field("id")?,
            attempt: job.get("attempt").and_then(Value::as_i64)?,
            token: field("lease_token")?,
            card: field("card_id").unwrap_or_default(),
            target: field("target").unwrap_or_default(),
            plan: None,
            worked_us: 0,
            unmetered_us: 0,
            last_contact: None,
            unacked: None,
            completion: None,
        })
    }
}

/// The failure code a session reports when its provider's quota ran out.
pub const QUOTA_CODE: &str = "quota_exhausted";

// ---- the stubbed protocol -----------------------------------------------------------------------------------------

/// The stubbed controller side of the worker protocol (see the module documentation).
#[derive(Debug, Clone, Copy, Default)]
pub struct StubProtocol;

impl Decider for StubProtocol {
    fn decide(&mut self, ctx: &mut Ctx<'_>, sub: Submission) -> Result<Decision, Rejection> {
        match sub.command {
            Command::Worker(worker_cmd::Cmd::Register { worker_id, .. }) => Ok(register(ctx, &worker_id)),
            Command::Worker(worker_cmd::Cmd::Claim { worker_id, .. }) => claim(ctx, &worker_id),
            Command::Worker(worker_cmd::Cmd::Heartbeat { worker_id, body }) => heartbeat(ctx, &worker_id, &body),
            Command::Worker(worker_cmd::Cmd::Complete { worker_id, body }) => complete(ctx, &worker_id, &body),
            Command::System(system::Cmd::Tick) => Ok(tick(ctx)),
            Command::System(system::Cmd::Started { .. }) => Ok(Decision::empty()),
            Command::Card(card_cmd::Cmd::Update { card_id, body }) => update_budget(ctx, &card_id, &body),
            _ => Err(Rejection::BadRequest("not simulated by the stub protocol".into())),
        }
    }
}

fn obj(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn text<'v>(doc: &'v Value, key: &str) -> Option<&'v str> {
    doc.get(key).and_then(Value::as_str)
}

fn now_us(now: TsUs) -> u64 {
    u64::try_from(now.0).unwrap_or(0)
}

fn lease_until(ctx: &Ctx<'_>) -> u64 {
    let lease_us = u64::try_from(ctx.config.lease_seconds)
        .unwrap_or(0)
        .saturating_mul(1_000_000);
    now_us(ctx.now).saturating_add(lease_us)
}

fn seen(ctx: &Ctx<'_>, worker_id: &str) -> LeaseOp {
    LeaseOp::Seen {
        worker: worker_id.to_string(),
        at: ctx.now,
        telemetry: "{}".into(),
    }
}

fn step_set(id: &str, value: Value) -> NewEvent {
    fields_set(step::KIND, id, obj(value), Vec::new())
}

fn card_stopped(view: &dyn View, card_id: &str) -> bool {
    view.entity(card::KIND, card_id)
        .and_then(|c| c.get(invariant::BUDGET_STOP).cloned())
        .is_some_and(|v| !v.is_null())
}

fn register(ctx: &Ctx<'_>, worker_id: &str) -> Decision {
    let mut decision = Decision::events(vec![fields_set(
        worker::KIND,
        worker_id,
        obj(json!({"id": worker_id, "status": "online", "last_seen": rfc3339(ctx.now)})),
        Vec::new(),
    )]);
    decision.leases.push(seen(ctx, worker_id));
    decision.reply = Reply::V1(json!({"ok": true}));
    decision
}

fn claimable(view: &dyn View, doc: &Value) -> bool {
    let card_ok = text(doc, "card_id").is_none_or(|c| !card_stopped(view, c));
    let run_ok = text(doc, "run_id")
        .and_then(|r| view.run(r))
        .is_none_or(|r| !r.is_terminal());
    card_ok && run_ok
}

fn claim(ctx: &mut Ctx<'_>, worker_id: &str) -> Result<Decision, Rejection> {
    if ctx.view.worker(worker_id).is_none() {
        return Err(Rejection::Forbidden("unknown worker".into()));
    }
    let queued = ctx.view.queued_steps();
    let running = ctx.view.running_steps();
    let ids = queued
        .iter()
        .chain(running.iter())
        .filter_map(|s| s.to_v1().get("id").and_then(Value::as_str).map(str::to_string));
    let mut chosen = None;
    for id in ids {
        let Some(doc) = ctx.view.entity(step::KIND, &id) else {
            continue;
        };
        // A running step whose lease row is gone is reclaimed: the stub's recovery path.
        let open = match text(&doc, "status") {
            Some("queued") => true,
            Some("running") => ctx.view.lease(&id).is_none(),
            _ => false,
        };
        if open && claimable(ctx.view, &doc) {
            chosen = Some((id, doc));
            break;
        }
    }
    let Some((id, doc)) = chosen else {
        let mut decision = Decision::reply(Reply::Claim { job: None });
        decision.leases.push(seen(ctx, worker_id));
        return Ok(decision);
    };
    let attempt = doc.get("attempt").and_then(Value::as_i64).unwrap_or(0) + 1;
    let mut raw = [0u8; 16];
    ctx.entropy.fill(&mut raw);
    let token = hex::encode(raw);
    let hash = token_hash(&token);
    let until = lease_until(ctx);
    let mut decision = Decision::events(vec![step_set(
        &id,
        json!({"status": "running", "worker_id": worker_id, "attempt": attempt,
            "lease_token_sha256": hex::encode(hash),
            "lease_until": rfc3339(TsUs(i64::try_from(until).unwrap_or(i64::MAX)))}),
    )]);
    decision.leases.push(LeaseOp::Put(LeaseState {
        step: id.clone(),
        attempt,
        token_hash: hash.to_vec(),
        lease_until_us: until,
        last_beat_us: now_us(ctx.now),
    }));
    decision.leases.push(seen(ctx, worker_id));
    decision.reply = Reply::Claim {
        job: Some(
            json!({"id": id, "run_id": doc.get("run_id"), "attempt": attempt, "lease_token": token,
            "card_id": doc.get("card_id"), "target": doc.get("target")}),
        ),
    };
    Ok(decision)
}

fn lease_lost() -> Rejection {
    Rejection::Conflict("lease is not live".into())
}

/// The fence: the step `worker_id` holds with this body's token and attempt on a live lease row.
fn check(
    view: &dyn View,
    worker_id: &str,
    body: &Map<String, Value>,
    now: TsUs,
) -> Result<(String, Value, LeaseState), Rejection> {
    let job_id = body
        .get("job_id")
        .and_then(Value::as_str)
        .ok_or_else(|| Rejection::BadRequest("job_id is required".into()))?;
    let token = body
        .get("lease_token")
        .and_then(Value::as_str)
        .ok_or_else(|| Rejection::BadRequest("lease_token is required".into()))?;
    let doc = view.entity(step::KIND, job_id).ok_or(Rejection::NotFound)?;
    let lease = view.lease(job_id).ok_or_else(lease_lost)?;
    let attempt = body.get("attempt").and_then(Value::as_i64);
    if lease.token_hash != token_hash(token)
        || attempt != Some(lease.attempt)
        || text(&doc, "worker_id") != Some(worker_id)
        || lease.lease_until_us <= now_us(now)
    {
        return Err(lease_lost());
    }
    Ok((job_id.to_string(), doc, lease))
}

fn stop_step(decision: &mut Decision, job_id: &str, attempt: i64, status: &str, extra: Value) {
    let mut set = obj(json!({"status": status, "lease_until": null}));
    set.extend(obj(extra));
    decision.events.push(fields_set(step::KIND, job_id, set, Vec::new()));
    decision.leases.push(LeaseOp::Drop {
        step: job_id.to_string(),
        attempt,
    });
}

fn heartbeat(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let (job_id, doc, lease) = check(ctx.view, worker_id, body, ctx.now)?;
    let card_id = text(&doc, "card_id").unwrap_or_default().to_string();
    let mut decision = Decision::empty();
    decision.leases.push(seen(ctx, worker_id));
    let card_doc = ctx.view.entity(card::KIND, &card_id);
    let mut stopped = card_stopped(ctx.view, &card_id);
    if let (Some(usage), Some(card_doc)) = (body.get("usage"), card_doc)
        && !stopped
    {
        let label = text(usage, "label").unwrap_or_default().to_string();
        let mut metered = Metered::of(&card_doc);
        // A report is counted once, however often it is resent.
        if !label.is_empty() && !metered.labels.contains(&label) {
            metered.spend_micro_usd += usage.get("spend_micro_usd").and_then(Value::as_u64).unwrap_or(0);
            metered.active_us += usage.get("active_us").and_then(Value::as_u64).unwrap_or(0);
            metered.labels.push(label);
            let mut set = Map::new();
            set.insert(
                invariant::METERED.into(),
                json!({invariant::SPEND: metered.spend_micro_usd, invariant::ACTIVE: metered.active_us,
                    invariant::LABELS: metered.labels}),
            );
            let caps = Caps::of(&card_doc);
            let over = |cap: Option<u64>, used: u64| cap.is_some_and(|c| used > c);
            if over(caps.spend_micro_usd, metered.spend_micro_usd) || over(caps.active_us, metered.active_us) {
                set.insert(
                    invariant::BUDGET_STOP.into(),
                    json!({"at": rfc3339(ctx.now), "step": job_id, "reason": "a cap was passed"}),
                );
                stopped = true;
            }
            decision.events.push(fields_set(card::KIND, &card_id, set, Vec::new()));
        }
    }
    if stopped {
        stop_step(
            &mut decision,
            &job_id,
            lease.attempt,
            "blocked",
            json!({"blocked_by": "budget"}),
        );
        decision.reply = Reply::V1(json!({"ok": true, "cancel": true}));
        return Ok(decision);
    }
    decision.leases.push(LeaseOp::Renew {
        step: job_id,
        attempt: lease.attempt,
        lease_until_us: lease_until(ctx),
        last_beat_us: now_us(ctx.now),
    });
    decision.reply = Reply::V1(json!({"ok": true}));
    Ok(decision)
}

fn requeue(decision: &mut Decision, job_id: &str, attempt: i64, why: Value) {
    stop_step(
        decision,
        job_id,
        attempt,
        "queued",
        json!({"worker_id": null, "result": why}),
    );
}

fn complete(ctx: &mut Ctx<'_>, worker_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let job_id = body
        .get("job_id")
        .and_then(Value::as_str)
        .ok_or_else(|| Rejection::BadRequest("job_id is required".into()))?;
    let doc = ctx.view.entity(step::KIND, job_id).ok_or(Rejection::NotFound)?;
    if text(&doc, "status") != Some("running") {
        // The idempotent replay of a completion whose answer was lost: same token, same attempt, same worker.
        let token = body.get("lease_token").and_then(Value::as_str).unwrap_or_default();
        let same = text(&doc, "lease_token_sha256") == Some(hex::encode(token_hash(token)).as_str())
            && doc.get("attempt") == body.get("attempt")
            && text(&doc, "worker_id") == Some(worker_id);
        return if same {
            Ok(Decision::reply(Reply::V1(json!({"ok": true, "replay": true}))))
        } else {
            Err(lease_lost())
        };
    }
    let (job_id, doc, lease) = check(ctx.view, worker_id, body, ctx.now)?;
    let mut decision = Decision::empty();
    decision.leases.push(seen(ctx, worker_id));
    decision.reply = Reply::V1(json!({"ok": true}));
    match body.get("status").and_then(Value::as_str) {
        Some("done") => {
            let result = body.get("result").cloned().unwrap_or(Value::Null);
            let proof = result.get("proof");
            let target = proof.and_then(|p| text(p, "target")).unwrap_or_default();
            let head = proof.and_then(|p| text(p, "head"));
            let observed = ctx
                .view
                .entity(TARGET_KIND, target)
                .and_then(|t| t.get("head").cloned());
            if head.is_none() || observed.as_ref().and_then(Value::as_str) != head {
                requeue(&mut decision, &job_id, lease.attempt, json!({"stale_proof": head}));
                decision.reply = Reply::V1(json!({"ok": true, "requeued": true}));
                return Ok(decision);
            }
            stop_step(&mut decision, &job_id, lease.attempt, "done", json!({"result": result}));
            if let Some(run_id) = text(&doc, "run_id") {
                let all_done = on_top(ctx, &decision.events, |ctx| {
                    ctx.view
                        .steps_of_run(run_id)
                        .iter()
                        .all(|s| s.to_v1().get("status") == Some(&json!("done")))
                });
                if all_done {
                    decision.events.push(fields_set(
                        run::KIND,
                        run_id,
                        obj(json!({"status": "completed", "updated_at": rfc3339(ctx.now)})),
                        Vec::new(),
                    ));
                }
            }
        }
        Some("failed") => {
            let code = body
                .get("failure")
                .and_then(|f| text(f, "code"))
                .unwrap_or("unknown")
                .to_string();
            let max = doc.get("max_attempts").and_then(Value::as_i64).unwrap_or(2);
            if code != QUOTA_CODE && lease.attempt >= max {
                stop_step(
                    &mut decision,
                    &job_id,
                    lease.attempt,
                    "failed",
                    json!({"result": {"failure": code}}),
                );
                if let Some(run_id) = text(&doc, "run_id") {
                    decision.events.push(fields_set(
                        run::KIND,
                        run_id,
                        obj(json!({"status": "failed", "updated_at": rfc3339(ctx.now)})),
                        Vec::new(),
                    ));
                }
            } else {
                requeue(&mut decision, &job_id, lease.attempt, json!({"failure": code}));
            }
        }
        _ => return Err(Rejection::BadRequest("status must be done or failed".into())),
    }
    Ok(decision)
}

fn tick(ctx: &mut Ctx<'_>) -> Decision {
    let mut decision = Decision::empty();
    for s in ctx.view.running_steps() {
        let Some(id) = s.to_v1().get("id").and_then(Value::as_str).map(str::to_string) else {
            continue;
        };
        if let Some(lease) = ctx.view.lease(&id)
            && lease.lease_until_us <= now_us(ctx.now)
        {
            requeue(&mut decision, &id, lease.attempt, json!({"expired": true}));
        }
    }
    decision
}

fn update_budget(ctx: &mut Ctx<'_>, card_id: &str, body: &Map<String, Value>) -> Result<Decision, Rejection> {
    let card_doc = ctx.view.entity(card::KIND, card_id).ok_or(Rejection::NotFound)?;
    let Some(budget) = body.get(invariant::BUDGET) else {
        return Err(Rejection::BadRequest("only budget updates are simulated".into()));
    };
    let old = Caps::of(&card_doc);
    let new = Caps::of(&json!({invariant::BUDGET: budget}));
    let lowered = |o: Option<u64>, n: Option<u64>| matches!((o, n), (Some(o), Some(n)) if n < o);
    if lowered(old.spend_micro_usd, new.spend_micro_usd) || lowered(old.active_us, new.active_us) {
        return Err(Rejection::Conflict("a budget only rises".into()));
    }
    let mut set = Map::new();
    set.insert(invariant::BUDGET.into(), budget.clone());
    Ok(Decision::events(vec![fields_set(card::KIND, card_id, set, Vec::new())]))
}

#[cfg(test)]
mod tests {
    use kordlet_domain::Command;
    use kordlet_domain::engine::Actor;

    use kordlet_domain::config::Config;

    use super::*;
    use crate::clock::SimRng;
    use crate::provider::ProviderProfile;
    use crate::world::{Action, Flow, Script, Sim, SimConfig};

    fn sim() -> Sim {
        let mut sim = Sim::new(11, SimConfig::default());
        let outcome = sim.run(&Script::new("setup").then(Flow::default().setup()));
        assert_eq!(outcome.violation, None);
        sim
    }

    fn worker_sub(command: worker_cmd::Cmd) -> Submission {
        Submission::new(Command::Worker(command), Actor::new("node:worker-1"))
    }

    fn register(sim: &mut Sim, id: &str) {
        let reply = sim.submit(worker_sub(worker_cmd::Cmd::Register {
            worker_id: id.into(),
            body: Map::new(),
        }));
        assert!(reply.is_ok());
    }

    fn claim(sim: &mut Sim, id: &str) -> Option<Value> {
        match sim.submit(worker_sub(worker_cmd::Cmd::Claim {
            worker_id: id.into(),
            interactive: false,
            ticket: None,
        })) {
            Ok(Reply::Claim { job }) => job,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn body(job: &Value, extra: Value) -> Map<String, Value> {
        let mut body = obj(json!({"job_id": job["id"], "lease_token": job["lease_token"], "attempt": job["attempt"]}));
        body.extend(obj(extra));
        body
    }

    fn heartbeat(sim: &mut Sim, id: &str, body: Map<String, Value>) -> Result<Reply, SubmitError> {
        sim.submit(worker_sub(worker_cmd::Cmd::Heartbeat {
            worker_id: id.into(),
            body,
        }))
    }

    fn complete(sim: &mut Sim, id: &str, body: Map<String, Value>) -> Result<Reply, SubmitError> {
        sim.submit(worker_sub(worker_cmd::Cmd::Complete {
            worker_id: id.into(),
            body,
        }))
    }

    #[test]
    fn claims_need_registration_and_grant_in_table_order() {
        let mut sim = sim();
        let refused = sim.submit(worker_sub(worker_cmd::Cmd::Claim {
            worker_id: "worker-1".into(),
            interactive: false,
            ticket: None,
        }));
        assert!(matches!(refused, Err(SubmitError::Rejected(Rejection::Forbidden(_)))));
        register(&mut sim, "worker-1");
        let first = claim(&mut sim, "worker-1").unwrap();
        assert_eq!(first["id"], json!("job-1-1"));
        assert_eq!(first["attempt"], json!(1));
        let second = claim(&mut sim, "worker-1").unwrap();
        assert_eq!(second["id"], json!("job-1-2"));
        assert_eq!(claim(&mut sim, "worker-1"), None);
        let w = sim.world();
        assert_eq!(w.leases.len(), 2);
        let doc = w.entity(step::KIND, "job-1-1").unwrap();
        let token = first["lease_token"].as_str().unwrap();
        assert_eq!(doc["lease_token_sha256"], json!(hex::encode(token_hash(token))));
        assert!(
            doc.get("lease_token").is_none_or(Value::is_null),
            "no plaintext token in the journal"
        );
        assert!(!w.log().iter().any(|e| e.payload.to_string().contains(token)));
    }

    #[test]
    fn heartbeats_are_fenced_and_renew() {
        let mut sim = sim();
        register(&mut sim, "worker-1");
        register(&mut sim, "worker-2");
        let job = claim(&mut sim, "worker-1").unwrap();
        let before = sim.world().leases["job-1-1"].lease_until_us;
        sim.world().clock().advance(1_000_000);
        assert!(heartbeat(&mut sim, "worker-1", body(&job, json!({}))).is_ok());
        assert_eq!(sim.world().leases["job-1-1"].lease_until_us, before + 1_000_000);
        let wrong_token = body(&job, json!({"lease_token": "nope"}));
        assert!(matches!(
            heartbeat(&mut sim, "worker-1", wrong_token),
            Err(SubmitError::Rejected(Rejection::Conflict(_)))
        ));
        let wrong_worker = body(&job, json!({}));
        assert!(heartbeat(&mut sim, "worker-2", wrong_worker).is_err());
        let wrong_attempt = body(&job, json!({"attempt": 2}));
        assert!(heartbeat(&mut sim, "worker-1", wrong_attempt).is_err());
        let missing = obj(json!({"lease_token": "x"}));
        assert!(matches!(
            heartbeat(&mut sim, "worker-1", missing),
            Err(SubmitError::Rejected(Rejection::BadRequest(_)))
        ));
        let unknown = obj(json!({"job_id": "job-9", "lease_token": "x"}));
        assert!(matches!(
            heartbeat(&mut sim, "worker-1", unknown),
            Err(SubmitError::Rejected(Rejection::NotFound))
        ));
    }

    #[test]
    fn ticks_expire_leases_and_requeue() {
        let mut sim = sim();
        register(&mut sim, "worker-1");
        let job = claim(&mut sim, "worker-1").unwrap();
        sim.step(Action::Tick).unwrap();
        assert_eq!(sim.world().leases.len(), 1, "a live lease survives a tick");
        let lease_us = u64::try_from(sim.world().config.lease_seconds).unwrap() * 1_000_000;
        sim.world().clock().advance(lease_us);
        sim.step(Action::Tick).unwrap();
        assert!(sim.world().leases.is_empty());
        assert_eq!(
            sim.world().entity(step::KIND, "job-1-1").unwrap()["status"],
            json!("queued")
        );
        assert!(
            heartbeat(&mut sim, "worker-1", body(&job, json!({}))).is_err(),
            "the old token is fenced off"
        );
        let again = claim(&mut sim, "worker-1").unwrap();
        assert_eq!(
            (again["id"].clone(), again["attempt"].clone()),
            (json!("job-1-1"), json!(2))
        );
        assert_eq!(sim.check(true), Ok(()));
    }

    #[test]
    fn done_needs_the_observed_head_and_completes_the_run() {
        let mut sim = sim();
        register(&mut sim, "worker-1");
        let a = claim(&mut sim, "worker-1").unwrap();
        let b = claim(&mut sim, "worker-1").unwrap();
        sim.world_mut().set_forge_head(crate::world::FLOW_TARGET, "h1").unwrap();
        let stale = body(
            &a,
            json!({"status": "done", "result": {"proof": {"target": crate::world::FLOW_TARGET, "head": "h0"}}}),
        );
        let reply = complete(&mut sim, "worker-1", stale).unwrap();
        assert_eq!(reply, Reply::V1(json!({"ok": true, "requeued": true})));
        let a = claim(&mut sim, "worker-1").unwrap();
        let proof = |job: &Value| {
            body(
                job,
                json!({"status": "done", "result": {"proof": {"target": crate::world::FLOW_TARGET, "head": "h1"}}}),
            )
        };
        assert!(complete(&mut sim, "worker-1", proof(&a)).is_ok());
        assert_eq!(
            sim.world().entity(run::KIND, "run-1").unwrap()["status"],
            json!("running")
        );
        assert!(complete(&mut sim, "worker-1", proof(&b)).is_ok());
        assert_eq!(
            sim.world().entity(run::KIND, "run-1").unwrap()["status"],
            json!("completed")
        );
        // A lost answer is replayed: same token and attempt are acknowledged, anything else is fenced.
        assert_eq!(
            complete(&mut sim, "worker-1", proof(&b)).unwrap(),
            Reply::V1(json!({"ok": true, "replay": true}))
        );
        assert!(
            complete(
                &mut sim,
                "worker-1",
                body(&b, json!({"lease_token": "other", "status": "done"}))
            )
            .is_err()
        );
        assert!(sim.world().leases.is_empty());
        assert_eq!(sim.check(true), Ok(()));
    }

    #[test]
    fn failures_retry_until_max_attempts_and_quota_never_spends_one() {
        let mut sim = sim();
        register(&mut sim, "worker-1");
        let failed = |job: &Value, code: &str| body(job, json!({"status": "failed", "failure": {"code": code}}));
        for attempt in 1..=2 {
            let job = claim(&mut sim, "worker-1").unwrap();
            assert_eq!(job["attempt"], json!(attempt));
            complete(&mut sim, "worker-1", failed(&job, "command_failed")).unwrap();
            assert_eq!(
                sim.world().entity(step::KIND, "job-1-1").unwrap()["status"],
                json!("queued")
            );
        }
        let job = claim(&mut sim, "worker-1").unwrap();
        complete(&mut sim, "worker-1", failed(&job, QUOTA_CODE)).unwrap();
        assert_eq!(
            sim.world().entity(step::KIND, "job-1-1").unwrap()["status"],
            json!("queued"),
            "quota requeues"
        );
        let job = claim(&mut sim, "worker-1").unwrap();
        complete(&mut sim, "worker-1", failed(&job, "model_error")).unwrap();
        assert_eq!(
            sim.world().entity(step::KIND, "job-1-1").unwrap()["status"],
            json!("failed")
        );
        assert_eq!(
            sim.world().entity(run::KIND, "run-1").unwrap()["status"],
            json!("failed")
        );
        let bad = body(
            &claim(&mut sim, "worker-1").unwrap_or(json!({"id": "job-1-2"})),
            json!({"status": "maybe"}),
        );
        assert!(complete(&mut sim, "worker-1", bad).is_err());
    }

    #[test]
    fn usage_is_counted_once_and_a_passed_cap_stops_the_card() {
        let mut sim = Sim::new(1, SimConfig::default());
        let flow = Flow {
            spend_cap_micro_usd: 100,
            ..Flow::default()
        };
        sim.run(&Script::new("setup").then(flow.setup()));
        register(&mut sim, "worker-1");
        let job = claim(&mut sim, "worker-1").unwrap();
        for (label, spend) in [("l1", 60u64), ("l2", 30)] {
            let usage = Usage {
                card: "card-1".into(),
                spend_micro_usd: spend,
                active_us: 1,
            };
            sim.world_mut().record_usage(label, usage).unwrap();
        }
        let report = |label: &str, spend: u64| {
            body(
                &job,
                json!({"usage": {"label": label, "spend_micro_usd": spend, "active_us": 1}}),
            )
        };
        assert_eq!(
            heartbeat(&mut sim, "worker-1", report("l1", 60)).unwrap(),
            Reply::V1(json!({"ok": true}))
        );
        heartbeat(&mut sim, "worker-1", report("l1", 60)).unwrap();
        let card_doc = sim.world().entity(card::KIND, "card-1").unwrap();
        assert_eq!(
            Metered::of(&card_doc).spend_micro_usd,
            60,
            "a resent report is counted once"
        );
        heartbeat(&mut sim, "worker-1", report("l2", 30)).unwrap();
        assert_eq!(sim.check(true), Ok(()));
        sim.world_mut()
            .record_usage(
                "l3",
                Usage {
                    card: "card-1".into(),
                    spend_micro_usd: 20,
                    active_us: 1,
                },
            )
            .unwrap();
        let reply = heartbeat(&mut sim, "worker-1", report("l3", 20)).unwrap();
        assert_eq!(reply, Reply::V1(json!({"ok": true, "cancel": true})));
        let card_doc = sim.world().entity(card::KIND, "card-1").unwrap();
        assert!(card_doc[invariant::BUDGET_STOP].is_object());
        assert_eq!(
            sim.world().entity(step::KIND, "job-1-1").unwrap()["status"],
            json!("blocked")
        );
        assert_eq!(
            claim(&mut sim, "worker-1"),
            None,
            "a stopped card's steps are not claimed"
        );
        assert_eq!(sim.check(true), Ok(()));
    }

    #[test]
    fn budgets_rise_through_the_stub_and_never_fall() {
        let mut sim = sim();
        let update = |spend: u64| {
            Submission::new(
                Command::Card(card_cmd::Cmd::Update {
                    card_id: "card-1".into(),
                    body: obj(json!({invariant::BUDGET: {invariant::SPEND_CAP: spend}})),
                }),
                Actor::new("owner"),
            )
        };
        assert!(sim.submit(update(90_000_000)).is_ok());
        assert!(matches!(
            sim.submit(update(1)),
            Err(SubmitError::Rejected(Rejection::Conflict(_)))
        ));
        let other = Submission::new(
            Command::Card(card_cmd::Cmd::Update {
                card_id: "card-1".into(),
                body: Map::new(),
            }),
            Actor::new("owner"),
        );
        assert!(sim.submit(other).is_err());
        assert_eq!(sim.check(true), Ok(()));
    }

    #[test]
    fn unsimulated_commands_are_refused() {
        let mut sim = sim();
        let sub = Submission::new(
            Command::Operator(kordlet_domain::command::operator::Cmd::Cancel { run_id: "run-1".into() }),
            Actor::new("owner"),
        );
        assert!(matches!(
            sim.submit(sub),
            Err(SubmitError::Rejected(Rejection::BadRequest(_)))
        ));
    }

    #[test]
    fn a_scripted_worker_runs_a_step_from_claim_to_done() {
        let mut world = World::new(
            crate::clock::SimClock::new(crate::clock::DEFAULT_START),
            Config::default(),
            kordlet_types::Flags::none(),
        );
        world.set_forge_head("t", "h0").unwrap();
        let never_fails = ProviderProfile {
            fail_per_mille: 0,
            min_work_us: 10,
            max_work_us: 10,
            ..ProviderProfile::default()
        };
        let mut provider = ScriptedProvider::new("p", never_fails, SimRng::new(1));
        let mut w = ScriptedWorker::new("worker-1");
        assert!(matches!(
            w.next_request(world.now(), &mut provider, &mut world)
                .map(|s| s.command),
            Some(Command::Worker(worker_cmd::Cmd::Register { .. }))
        ));
        w.on_reply(Ok(Reply::V1(json!({"ok": true}))));
        assert!(matches!(
            w.next_request(world.now(), &mut provider, &mut world)
                .map(|s| s.command),
            Some(Command::Worker(worker_cmd::Cmd::Claim { .. }))
        ));
        let job = json!({"id": "job-1", "attempt": 1, "lease_token": "tok", "card_id": "card-1", "target": "t"});
        w.on_reply(Ok(Reply::Claim { job: Some(job) }));
        assert_eq!(w.held().unwrap().step, "job-1");
        // First contact starts the session; ten microseconds later the work is done and metered.
        let first = w.next_request(world.now(), &mut provider, &mut world).unwrap();
        assert!(matches!(
            first.command,
            Command::Worker(worker_cmd::Cmd::Heartbeat { .. })
        ));
        w.on_reply(Ok(Reply::V1(json!({"ok": true}))));
        world.clock().advance(10);
        let report = w.next_request(world.now(), &mut provider, &mut world).unwrap();
        let Command::Worker(worker_cmd::Cmd::Heartbeat { body, .. }) = report.command else {
            panic!("a heartbeat with usage");
        };
        assert_eq!(body["usage"]["active_us"], json!(10));
        // The answer is lost: the same label goes again.
        w.on_lost();
        let again = w.next_request(world.now(), &mut provider, &mut world).unwrap();
        let Command::Worker(worker_cmd::Cmd::Heartbeat { body: resent, .. }) = again.command else {
            panic!("the heartbeat again");
        };
        assert_eq!(resent["usage"], body["usage"]);
        w.on_reply(Ok(Reply::V1(json!({"ok": true}))));
        let done = w.next_request(world.now(), &mut provider, &mut world).unwrap();
        let Command::Worker(worker_cmd::Cmd::Complete { body, .. }) = done.command else {
            panic!("a completion");
        };
        assert_eq!(body["status"], json!("done"));
        assert_eq!(body["result"]["proof"]["head"].as_str(), world.forge_head("t"));
        w.on_reply(Ok(Reply::V1(json!({"ok": true}))));
        assert_eq!((w.completed, w.held().is_none()), (1, true));
        assert_eq!(world.usage().len(), 1);
    }

    #[test]
    fn crashes_and_link_drops_reset_or_silence_a_worker() {
        let mut world = World::new(
            crate::clock::SimClock::new(crate::clock::DEFAULT_START),
            Config::default(),
            kordlet_types::Flags::none(),
        );
        let mut provider = ScriptedProvider::new("p", ProviderProfile::default(), SimRng::new(2));
        let mut w = ScriptedWorker::new("worker-1");
        w.next_request(world.now(), &mut provider, &mut world);
        w.on_reply(Ok(Reply::V1(json!({"ok": true}))));
        w.drop_link(world.now().add_us(5));
        assert!(w.next_request(world.now(), &mut provider, &mut world).is_none());
        world.clock().advance(5);
        assert!(w.next_request(world.now(), &mut provider, &mut world).is_some());
        w.on_reply(Ok(Reply::Claim {
            job: Some(json!({"id": "job-1", "attempt": 1, "lease_token": "t"})),
        }));
        w.crash();
        assert_eq!((w.crashes, w.held().is_none(), w.id()), (1, true, "worker-1"));
        assert!(matches!(
            w.next_request(world.now(), &mut provider, &mut world)
                .map(|s| s.command),
            Some(Command::Worker(worker_cmd::Cmd::Register { .. }))
        ));
        // A rejected heartbeat means the lease is gone.
        w.on_reply(Ok(Reply::V1(json!({"ok": true}))));
        w.next_request(world.now(), &mut provider, &mut world);
        w.on_reply(Ok(Reply::Claim {
            job: Some(json!({"id": "job-1", "attempt": 2, "lease_token": "t"})),
        }));
        w.next_request(world.now(), &mut provider, &mut world);
        w.on_reply(Err(SubmitError::Rejected(Rejection::Conflict("gone".into()))));
        assert_eq!((w.lost_leases, w.held().is_none()), (1, true));
    }
}
