//! The probe service: reads the world back for effects whose outcome is unknown (`ARCHITECTURE.md` 4.8). Flag
//! `EffectReconcile`.
//!
//! Every [`SWEEP`] of the controller's clock it looks at the effects in `unknown` or `reconciling`. Each is read back on
//! the schedule `kordlet_domain::effect::SCHEDULE_S` (immediately, 30 s, 2 min, 10 min after it was first seen
//! uncertain), measured on the controller's clock (the one its deciders see, which a test or a conformance run moves),
//! with the
//! probe its expectation calls for (`kordlet_targets::probe`), and the observation is submitted as `effect.observe`,
//! which applies the verdict. Once the schedule is spent an effect that is still not provable stays `unverifiable`:
//! the owner's "check again" restarts it.
//!
//! **Where a health probe runs** ([`probe_target`]) is the environment's `health_from`, never an arbitrary worker's
//! address:
//!
//! - `controller`: here, with the controller's own address;
//! - `node:<id>`: on that node. A Rust worker on link v2 gets a `probe` frame (`{probe_id, effect_id, from, expect,
//!   revision_field}`) and answers with a `probe_result` frame (`{probe_id, effect_id, url, revision_field,
//!   observation}`, or `refused` with why). [`answer`] takes it only from the node it was sent to, only for the probe
//!   id this controller issued (a random nonce, so an answer spooled before a controller restart matches nothing and
//!   is refused), only when it names the address and the revision field that were asked, and once; it then submits
//!   `effect.observe`. A Python worker has no health-only check (its deploy stage always runs the deploy commands,
//!   which would replay the effect), so a v1 node is never sent a job for it;
//! - `worker` (v1's, kept for imported environments): the node of the worker that ran the run's deploy step.
//!
//! A run's deploy step whose claim recorded an effect (its node runs the deploy stage's health-only check, as a Rust
//! worker does) is not probed here: each due read is handed to the domain (`effect::Cmd::CheckHealth`), which queues
//! the deploy step once more as a health-only check on that node. Its answer is the observation and, when healthy, the
//! receipt the deploy finishes with; the deploy commands never run again ([`read_by_check`]).
//!
//! A read the node cannot take (it is not on the link now, a link blip, a restart before its first beat), does not
//! answer within [`ANSWER_WAIT`], or refuses (it enrolls no such address, or has no health probe: its configuration
//! may be fixed before the next read) is skipped, and the schedule goes on; so is a read whose origin cannot be
//! resolved. Only a skipped last read ends the effect `unverifiable`, with a cause that says what to fix
//! ([`primary_action`]): `node_unreachable` (bring the node back onto the link), `probe_refused` (enroll the address on
//! that node) or `origin_unresolved` (name where the environment's health is checked). A 403 or a refused connection
//! that the node reports is read by the domain as `address_not_allowlisted`, never as the old revision serving; its
//! primary action is "check from <the allowlisted origin>".
//!
//! **Residual trust.** The named node is trusted to report what the health address answered: it is the node the owner
//! enrolled for that environment, the only one whose address the environment allows. A node that lied could make an
//! effect of its own environment `confirmed`, or `absent` (which permits a new deploy with a new key); it cannot speak
//! for another environment, another effect or another probe, and it cannot answer a probe it was not sent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kordlet_domain::command::effect::Cmd;
use kordlet_domain::{Actor, Command, Submission, View};
use kordlet_targets::deploy::HealthFrom;
use kordlet_types::events::effect::{Expect, Observation};
use kordlet_types::{Entropy, Flag, IndexArg, TsUs};
use serde_json::{Value, json};

use crate::link_svc::LinkHub;

/// How often the service looks, on the controller's clock.
pub const SWEEP: Duration = Duration::from_secs(10);
/// How often, in real time, the service reads the controller's clock to see whether a [`SWEEP`] has passed on it: a
/// clock that a test moves forward is followed within this, not only after ten seconds of real time.
pub const CLOCK_POLL: Duration = Duration::from_millis(500);
/// How long a node has to answer a probe before the read counts as skipped.
pub const ANSWER_WAIT: Duration = Duration::from_secs(120);

/// Which read of an effect is due: the schedule position and when the effect was first seen uncertain, on the
/// controller's clock.
#[derive(Debug, Default)]
pub struct Due(HashMap<String, (TsUs, usize)>);

/// A read that is due now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub effect_id: String,
    /// The last read of the schedule: one skipped now ends the effect `node_unreachable`.
    pub last: bool,
    /// Its place in the schedule, from 0.
    pub n: usize,
}

impl Due {
    /// The effects whose next read is due now, from the uncertain ones seen this sweep.
    pub fn due(&mut self, uncertain: &[String], now: TsUs) -> Vec<Read> {
        self.0.retain(|id, _| uncertain.contains(id));
        let mut out = Vec::new();
        for id in uncertain {
            let (first, reads) = *self.0.entry(id.clone()).or_insert((now, 0));
            if let Some(at) = kordlet_domain::effect::read_back_at(reads)
                && now.0.saturating_sub(first.0) >= at.saturating_mul(1_000_000)
            {
                self.0.insert(id.clone(), (first, reads + 1));
                out.push(Read {
                    effect_id: id.clone(),
                    last: kordlet_domain::effect::read_back_at(reads + 1).is_none(),
                    n: reads,
                });
            }
        }
        out
    }
}

/// The uncertain effects, each with its document and what it expects.
fn uncertain(view: &dyn View) -> Vec<(String, Value, Expect)> {
    ["unknown", "reconciling"]
        .iter()
        .flat_map(|s| view.query(kordlet_domain::entities::effect::STATE_INDEX, &[IndexArg::from(*s)]))
        .filter_map(|d| {
            let expect: Expect = serde_json::from_value(d.doc.get("expect").cloned().unwrap_or(Value::Null)).ok()?;
            Some((d.id, d.doc, expect))
        })
        .collect()
}

/// Where an effect's read-back runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Here: every ref and PR read, and a health probe whose environment names the controller.
    Controller,
    /// On that node only.
    Node(String),
    /// Nowhere it may run from; why, in plain words.
    Unresolved(String),
}

impl Origin {
    /// The origin in the words of a primary action.
    pub fn label(&self) -> String {
        match self {
            Origin::Controller => "the controller".into(),
            Origin::Node(id) => format!("node:{id}"),
            Origin::Unresolved(_) => "an allowlisted node".into(),
        }
    }
}

/// The enrolled environment of a project whose health address is `url`: the project's own settings or one of its
/// named environments.
fn environment_of<'a>(project: &'a Value, url: &str) -> Option<&'a Value> {
    let own = (project.get("health_url").and_then(Value::as_str) == Some(url)).then_some(project);
    own.or_else(|| {
        project
            .get("environments")
            .and_then(Value::as_object)?
            .values()
            .find(|e| e.get("health_url").and_then(Value::as_str) == Some(url))
    })
}

/// Where an effect's read-back runs ([`Origin`]), and for a health expectation the revision field the environment
/// enrols (`health_commit_field`). Only a health expectation depends on the environment: its `health_from` (`worker`
/// when it names none, as v1's imported environments), found from the effect's run's project (or, without a run, the
/// one enrolled environment with that health address). `worker` is the node that ran the run's deploy step.
pub fn probe_target(
    view: &dyn View,
    config: &kordlet_domain::config::Config,
    doc: &Value,
    expect: &Expect,
) -> (Origin, Option<String>) {
    let Expect::Health { url, .. } = expect else {
        return (Origin::Controller, None);
    };
    let run_id = doc.get("run_id").and_then(Value::as_str);
    let run = run_id.and_then(|id| view.run(id)).map(|r| r.to_v1());
    let projects = kordlet_domain::config::effective_projects(view, config);
    let project = run.as_ref().and_then(|r| r.get("project")).and_then(Value::as_str);
    let found: Vec<&Value> = match project {
        Some(p) => projects
            .get(p)
            .and_then(|p| environment_of(p, url))
            .into_iter()
            .collect(),
        None => projects.values().filter_map(|p| environment_of(p, url)).collect(),
    };
    let [env] = found.as_slice() else {
        return (
            Origin::Unresolved(if found.is_empty() {
                "no enrolled environment has this health address".into()
            } else {
                "more than one enrolled environment has this health address".into()
            }),
            None,
        );
    };
    let field = env
        .get("health_commit_field")
        .and_then(Value::as_str)
        .map(str::to_string);
    let from = env.get("health_from").and_then(Value::as_str).unwrap_or("worker");
    let origin = match from.parse::<HealthFrom>() {
        Ok(HealthFrom::Controller) => Origin::Controller,
        Ok(HealthFrom::Node(id)) => Origin::Node(id),
        Ok(HealthFrom::Worker) => run_id
            .map(|id| view.steps_of_run(id))
            .unwrap_or_default()
            .iter()
            .rev()
            .map(|s| s.to_v1())
            .find(|s| s.get("stage").and_then(Value::as_str) == Some("deploy"))
            .and_then(|s| s.get("worker_id").and_then(Value::as_str).map(str::to_string))
            .filter(|w| !w.is_empty())
            .map_or_else(
                || Origin::Unresolved("the worker that deployed is not known".into()),
                Origin::Node,
            ),
        Err(_) => Origin::Unresolved("the environment names an invalid health probe origin".into()),
    };
    (origin, field)
}

/// Where an effect's read-back runs ([`probe_target`] without the field).
pub fn origin_of(view: &dyn View, config: &kordlet_domain::config::Config, doc: &Value, expect: &Expect) -> Origin {
    probe_target(view, config, doc, expect).0
}

/// The primary action of an effect the read-back could not prove for a reason the owner can act on: a health address
/// that refused the probing address (check from the allowlisted origin), a node that could not be asked (bring it back
/// onto the link), a node that refused to ask (enroll the address there), or no origin at all (name one); each then
/// checks again. `None` for any other effect.
pub fn primary_action(doc: &Value, origin: &Origin) -> Option<Value> {
    if doc.get("state").and_then(Value::as_str) != Some("unverifiable") {
        return None;
    }
    match doc.get("cause").and_then(Value::as_str) {
        Some("address_not_allowlisted") => Some(json!({"id": "check_from_allowlisted",
            "label": format!("Check from {}", origin.label()), "origin": origin.label()})),
        Some("node_unreachable") => Some(json!({"id": "reconnect_node",
            "label": format!("Bring {} back onto the worker link, then check again", origin.label()),
            "origin": origin.label()})),
        Some("probe_refused") => Some(json!({"id": "enroll_on_node",
            "label": format!("Enroll this health address on {}, then check again", origin.label()),
            "origin": origin.label()})),
        Some("origin_unresolved") => Some(json!({"id": "set_health_from",
        "label": "Name where this environment's health is checked (health_from), then check again",
        "why": match origin {
            Origin::Unresolved(why) => why.clone(),
            _ => String::new(),
        }})),
        // A custody effect whose outcome the custody process could not prove: its target is looked at by the owner.
        Some("outcome_unknown" | "postcondition_not_observed" | "permit_still_valid") => Some(json!({
            "id": "inspect_target",
            "label": "Look at the effect's target, then check again; nothing is sent again by a check"})),
        Some("effect_failed") => Some(json!({"id": "inspect_receipt",
            "label": "Read the effect's failed receipt; the run can be retried with a new permit"})),
        _ => None,
    }
}

/// A probe sent to a node and not answered yet.
#[derive(Debug, Clone)]
struct Pending {
    effect_id: String,
    node: String,
    url: String,
    revision_field: Option<String>,
    sent: Instant,
    /// Sent for the last read of the schedule.
    last: bool,
}

/// The probes sent to nodes, by probe id. Shared with the link route, which hands each `probe_result` to [`answer`].
#[derive(Debug, Default)]
pub struct Probes {
    pending: Mutex<HashMap<String, Pending>>,
}

/// A probe's id: a random nonce, so no id issued before a controller restart is ever issued again.
fn nonce() -> String {
    let mut bytes = [0u8; 16];
    kordlet_secrets::sign::OsEntropy.fill(&mut bytes);
    format!("probe-{}", hex::encode(bytes))
}

impl Probes {
    pub fn new() -> Arc<Probes> {
        Arc::new(Probes::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Sends a probe of `expect` to `node`; answers its id. While a probe of the same effect waits for its answer on
    /// the same node, no second one is sent (the first is answered, or it lapses); one waiting on another node (the
    /// environment's origin changed) is dropped and the probe goes to the new node.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &self,
        hub: &LinkHub,
        node: &str,
        effect_id: &str,
        expect: &Expect,
        revision_field: Option<&str>,
        last: bool,
        now: Instant,
    ) -> String {
        let Expect::Health { url, .. } = expect else {
            return String::new();
        };
        let mut pending = self.lock();
        if let Some((id, p)) = pending.iter_mut().find(|(_, p)| p.effect_id == effect_id)
            && p.node == node
        {
            p.last |= last;
            return id.clone();
        }
        pending.retain(|_, p| p.effect_id != effect_id);
        let probe_id = nonce();
        pending.insert(
            probe_id.clone(),
            Pending {
                effect_id: effect_id.to_string(),
                node: node.to_string(),
                url: url.clone(),
                revision_field: revision_field.map(str::to_string),
                sent: now,
                last,
            },
        );
        drop(pending);
        hub.send(
            node,
            "probe",
            json!({"probe_id": probe_id, "effect_id": effect_id, "from": format!("node:{node}"),
                "expect": expect, "revision_field": revision_field}),
        );
        probe_id
    }

    /// Takes the pending probe of an answer from `worker`: the answer must carry a probe id this controller issued
    /// and still waits on, for that effect, sent to that worker, naming the address and the revision field that were
    /// asked. Refused otherwise; an answered probe is gone. Answers whether it was sent for the last read.
    pub fn take(&self, worker: &str, answer: &Value) -> Result<bool, &'static str> {
        let text = |k: &str| answer.get(k).and_then(Value::as_str);
        let mut pending = self.lock();
        let probe_id = text("probe_id").unwrap_or_default();
        let p = pending.get(probe_id).ok_or("No such probe is waiting for an answer")?;
        if p.node != worker {
            return Err("This probe was not sent to this worker");
        }
        if text("effect_id") != Some(p.effect_id.as_str()) {
            return Err("The answer names another effect");
        }
        if answer.get("refused").is_none()
            && (text("url") != Some(p.url.as_str()) || text("revision_field") != p.revision_field.as_deref())
        {
            return Err("The answer is not of the address and revision field that were asked");
        }
        Ok(pending.remove(probe_id).is_some_and(|p| p.last))
    }

    /// The probes not answered within [`ANSWER_WAIT`], removed: `(effect_id, node, last)`.
    fn lapsed(&self, now: Instant) -> Vec<(String, String, bool)> {
        let mut pending = self.lock();
        let gone: Vec<String> = pending
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.sent) >= ANSWER_WAIT)
            .map(|(id, _)| id.clone())
            .collect();
        gone.into_iter()
            .filter_map(|id| pending.remove(&id))
            .map(|p| (p.effect_id, p.node, p.last))
            .collect()
    }

    /// How many probes wait for an answer.
    pub fn waiting(&self) -> usize {
        self.lock().len()
    }
}

fn node_unreachable(node: &str, detail: String) -> Observation {
    Observation::NodeUnreachable {
        node: node.to_string(),
        detail,
    }
}

async fn observe(
    handle: &crate::Handle,
    effect_id: String,
    observation: Observation,
    actor: &str,
) -> Result<(), String> {
    handle
        .submit(Submission::new(
            Command::Effect(Cmd::Observe { effect_id, observation }),
            Actor::new(actor),
        ))
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
}

/// A `probe_result` frame from `worker`: the observation (or the node's refusal, with why) of a probe this service
/// sent to it ([`Probes::take`]), submitted as `effect.observe`. A node's refusal teaches nothing about the address:
/// it is a skipped read, and on the schedule's last read the effect is `probe_refused`.
pub async fn answer(handle: &crate::Handle, probes: &Probes, worker: &str, body: &Value) -> Result<(), String> {
    let last = probes.take(worker, body).map_err(str::to_string)?;
    let effect_id = body.get("effect_id").and_then(Value::as_str).unwrap_or_default();
    let observation = match (body.get("observation"), body.get("refused").and_then(Value::as_str)) {
        (_, Some(_)) if !last => return Ok(()),
        (_, Some(why)) => Observation::NodeRefused {
            node: worker.to_string(),
            detail: format!("node:{worker} refused the probe on the last read: {why}"),
        },
        (Some(o), None) => match serde_json::from_value::<Observation>(o.clone()) {
            // A node reports what the address answered; it does not speak for itself as unreachable or refusing, nor
            // for where the probe should run.
            Ok(Observation::NodeUnreachable { .. } | Observation::NodeRefused { .. })
            | Ok(Observation::OriginUnresolved { .. })
            | Err(_) => return Err("The observation is not readable".into()),
            Ok(o) => o,
        },
        (None, None) => return Err("A probe result carries an observation or a refusal".into()),
    };
    observe(handle, effect_id.to_string(), observation, &format!("node:{worker}")).await
}

/// One sweep. A probe a node did not answer in time is a skipped read (or, on the last read, `node_unreachable`);
/// then every due read runs where its origin says. A read a node cannot take now, or whose origin cannot be resolved,
/// is skipped the same way (on the last read, `node_unreachable` or `origin_unresolved`).
///
/// `now` is real time, which the worker link's beats and a probe's answer wait are kept in; `at` is the controller's
/// clock, which the schedule is kept in.
pub async fn sweep(
    handle: &crate::Handle,
    grant: &kordlet_net::LiveGrant,
    due: &mut Due,
    probes: &Probes,
    hub: Option<&LinkHub>,
    now: Instant,
    at: TsUs,
) {
    for (effect_id, node, last) in probes.lapsed(now) {
        if last {
            let detail =
                format!("node:{node} did not answer the probe on the last read: check again once it is on the link");
            let _ = observe(handle, effect_id, node_unreachable(&node, detail), "system").await;
        }
    }
    let found = {
        let live = handle.live();
        uncertain(&*live)
    };
    let ids: Vec<String> = found.iter().map(|(id, _, _)| id.clone()).collect();
    let config = handle.config();
    for read in due.due(&ids, at) {
        let id = read.effect_id.clone();
        let Some((_, doc, expect)) = found.iter().find(|(e, _, _)| *e == id) else {
            continue;
        };
        // A deploy step's effect is read back by the domain with a health-only check on its node ([`read_by_check`]).
        if read_by_check(doc) {
            let check = Cmd::CheckHealth {
                effect_id: id,
                read: read.n,
                last: read.last,
            };
            let _ = handle
                .submit(Submission::new(Command::Effect(check), Actor::new("system")))
                .await;
            continue;
        }
        // A custody effect is read back by the custody process, which alone reaches its target
        // (`crate::approvals_svc::custody_read_back`).
        if let Expect::Custody { .. } = expect {
            let service = handle
                .service_state(crate::approvals_svc::SERVICE)
                .and_then(|s| s.downcast::<crate::approvals_svc::ApprovalsService>().ok());
            let observation = match (service, config.fx_socket.clone()) {
                (Some(service), Some(socket)) => {
                    let expect = expect.clone();
                    tokio::task::spawn_blocking(move || {
                        let fx = crate::approvals_svc::FxEffects {
                            endpoint: kordlet_net::ipc::Endpoint::Unix(socket),
                        };
                        crate::approvals_svc::custody_read_back(&service, &fx, &expect)
                    })
                    .await
                    .unwrap_or_else(|_| Observation::Unreachable {
                        detail: "the custody read-back stopped".into(),
                    })
                }
                _ => Observation::Unreachable {
                    detail: "this controller runs no custody process to read the effect back".into(),
                },
            };
            if taken(expect, &observation, &read, true) {
                let _ = observe(handle, id, observation, "system").await;
            }
            continue;
        }
        let (origin, field) = {
            let live = handle.live();
            probe_target(&*live, &config.domain, doc, expect)
        };
        let forge = through_forge(expect);
        let observation = match origin {
            Origin::Controller if forge => {
                let github = handle
                    .service_state(crate::github::SERVICE)
                    .and_then(|s| s.downcast::<crate::github::GitHubService>().ok());
                let api = github.and_then(|service| {
                    let live = handle.live();
                    let project = doc
                        .get("run_id")
                        .and_then(Value::as_str)
                        .and_then(|r| live.run(r))
                        .map(|r| r.project().to_string())?;
                    service.project_api(&*live, &project).ok()
                });
                match api {
                    Some(api) => observe_through(&api, expect).await,
                    None => Observation::Unreachable {
                        detail: "the effect's project has no forge access here".into(),
                    },
                }
            }
            Origin::Controller => match kordlet_targets::probe::observe(grant, expect).await {
                Ok(o) => o,
                Err(_) => Observation::Unreachable {
                    detail: "no probe for this expectation".into(),
                },
            },
            Origin::Node(node) => match hub.filter(|h| h.linked(&node, now)) {
                Some(hub) => {
                    probes.send(hub, &node, &id, expect, field.as_deref(), read.last, now);
                    continue;
                }
                None if read.last => node_unreachable(
                    &node,
                    format!("node:{node} was not on the worker link for any read; only it may check this address"),
                ),
                None => continue,
            },
            Origin::Unresolved(why) if read.last => Observation::OriginUnresolved { detail: why },
            Origin::Unresolved(_) => continue,
        };
        if !taken(expect, &observation, &read, forge) {
            continue;
        }
        let _ = observe(handle, id, observation, "system").await;
    }
}

/// Whether an effect is read back by the domain's health-only check (`effect::Cmd::CheckHealth`) instead of a probe
/// here: a deploy step's effect, which the claim records only when its node runs health-only checks.
pub fn read_by_check(doc: &Value) -> bool {
    doc.get("kind").and_then(Value::as_str) == Some("deploy") && doc.get("step_id").is_some_and(Value::is_string)
}

/// Whether a read is submitted now or skipped for a later one of the schedule: an `absent` before
/// [`kordlet_domain::effect::ABSENT_FROM_READ`] is not yet proof, a forge (or the custody process) that could not be
/// read now may answer at the next read, and a custody permit that is still valid with no intent made may yet be
/// acted on. The last read is always taken.
pub fn taken(expect: &Expect, observation: &Observation, read: &Read, forge: bool) -> bool {
    if read.last {
        return true;
    }
    if forge && matches!(observation, Observation::Unreachable { .. }) {
        return false;
    }
    if matches!(
        observation,
        Observation::Custody {
            intent: false,
            permit_expired: false,
            ..
        }
    ) {
        return false;
    }
    !(kordlet_domain::effect::reconcile(expect, observation) == kordlet_domain::effect::Verdict::Absent
        && read.n < kordlet_domain::effect::ABSENT_FROM_READ)
}

/// The forge read an expectation needs, if it is read through the project's forge access: a pull request, or a
/// branch on a `github:` remote.
pub fn through_forge(expect: &Expect) -> bool {
    match expect {
        Expect::Pr { .. } => true,
        Expect::Ref { .. } => kordlet_targets::probe::branch_read(expect).is_some(),
        Expect::Health { .. } | Expect::Custody { .. } => false,
    }
}

/// Reads a pull request or forge-branch expectation back through the project's own forge access (the read
/// `crate::github` performs for every controller read of the forge, with the project's token, CLI or none).
pub async fn observe_through(api: &crate::github::GitHubApi, expect: &Expect) -> Observation {
    use kordlet_targets::probe::{absence, branch_answer, branch_read, pull_answer, pull_read};
    let unreachable = |detail: &str| Observation::Unreachable {
        detail: detail.to_string(),
    };
    let not_found = |e: &crate::github::ForgeError| e.kind == crate::github::ForgeErrorKind::NotFound;
    match expect {
        Expect::Pr { repo, .. } => {
            if !api.repo().is_some_and(|r| r.eq_ignore_ascii_case(repo)) {
                return unreachable("the effect's repository is not the project's");
            }
            let path = match pull_read(expect) {
                Ok(path) => path,
                Err(why) => return Observation::Unreachable { detail: why },
            };
            let found = match api.read(&path).await {
                Ok(answer) => pull_answer(expect, &answer),
                Err(e) if not_found(&e) => Ok(None),
                Err(e) => return unreachable(e.message),
            };
            match found {
                Ok(Some(seen)) => seen,
                Ok(None) => absence(api.read("").await.ok().as_ref()),
                Err(why) => Observation::Unreachable { detail: why },
            }
        }
        Expect::Ref { .. } => {
            let Some((repo, path)) = branch_read(expect) else {
                return unreachable("the effect names no forge branch");
            };
            if !api.repo().is_some_and(|r| r.eq_ignore_ascii_case(&repo)) {
                return unreachable("the effect's repository is not the project's");
            }
            match api.read(&path).await {
                Ok(answer) => branch_answer(&answer),
                Err(e) => unreachable(e.message),
            }
        }
        Expect::Health { .. } | Expect::Custody { .. } => {
            unreachable("only a forge expectation is read through the forge")
        }
    }
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Whether a sweep is due at `at` on the controller's clock after the last one at `last`: once a [`SWEEP`] has passed
/// on it, or at once when it went back (a corrected wall clock), so the schedule never stalls.
pub fn sweep_due(last: TsUs, at: TsUs) -> bool {
    let elapsed = at.0.saturating_sub(last.0);
    elapsed < 0 || elapsed >= i64::try_from(SWEEP.as_micros()).unwrap_or(i64::MAX)
}

/// Registration point: starts the read-back loop when `EffectReconcile` is on. Its state is the [`Probes`] the link
/// route answers into.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::EffectReconcile) {
        return None;
    }
    let handle = deps.handle.clone();
    let grant = deps.grant.clone();
    let probes = Probes::new();
    let state = probes.clone();
    let task = tokio::spawn(async move {
        let mut due = Due::default();
        let mut last = handle.now();
        loop {
            tokio::time::sleep(CLOCK_POLL).await;
            let at = handle.now();
            if !sweep_due(last, at) {
                continue;
            }
            last = at;
            let hub = handle.service_state("link").and_then(|s| s.downcast::<LinkHub>().ok());
            sweep(&handle, &grant, &mut due, &probes, hub.as_deref(), Instant::now(), at).await;
        }
    });
    Some(crate::ServiceHandle {
        name: "probe",
        state: Some(state),
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_follow_the_schedule_and_stop_when_it_is_spent() {
        let mut due = Due::default();
        let t0 = TsUs(1_700_000_000_000_000);
        let ids = vec!["effect-1".to_string()];
        let read = |n, last| {
            vec![Read {
                effect_id: "effect-1".into(),
                last,
                n,
            }]
        };
        assert_eq!(due.due(&ids, t0), read(0, false), "the first read is immediate");
        assert!(due.due(&ids, TsUs(t0.0 + 10_000_000)).is_empty());
        assert_eq!(due.due(&ids, TsUs(t0.0 + 30_000_000)), read(1, false));
        assert_eq!(due.due(&ids, TsUs(t0.0 + 120_000_000)), read(2, false));
        assert_eq!(due.due(&ids, TsUs(t0.0 + 600_000_000)), read(3, true), "the last read");
        assert!(
            due.due(&ids, TsUs(t0.0 + 6_000_000_000)).is_empty(),
            "the schedule is spent"
        );
        // An effect no longer uncertain is forgotten; seen again later, it starts afresh.
        assert!(due.due(&[], TsUs(t0.0 + 7_000_000_000)).is_empty());
        assert_eq!(due.due(&ids, TsUs(t0.0 + 7_001_000_000)), read(0, false));
    }

    // The service sweeps once a sweep interval has passed on the controller's clock, so a clock moved forward (a test,
    // a conformance run) is followed within a poll instead of after ten seconds of real time.
    #[test]
    fn a_sweep_follows_the_controllers_clock() {
        let t0 = TsUs(1_700_000_000_000_000);
        assert!(!sweep_due(t0, t0));
        assert!(!sweep_due(t0, TsUs(t0.0 + 9_999_999)));
        assert!(sweep_due(t0, TsUs(t0.0 + 10_000_000)));
        assert!(sweep_due(t0, TsUs(t0.0 + 600_000_000)), "a clock moved forward");
        assert!(
            sweep_due(t0, TsUs(t0.0 - 1)),
            "a clock that went back never stalls the sweeps"
        );
    }

    fn pr_expect() -> Expect {
        Expect::Pr {
            repo: "acme/demo".into(),
            number: 0,
            merge_commit: String::new(),
            head: Some("b".repeat(40)),
            source_branch: Some("codex/kordlet/run-1".into()),
            target_branch: Some("main".into()),
        }
    }

    // An absence is not proof before the two-minute read (an answer lost on its way may still land), a forge that
    // could not be read is asked again at the next read, a confirmation is taken at once, and the last read is always
    // taken.
    #[test]
    fn an_early_absence_and_an_unreadable_forge_wait_for_a_later_read() {
        let at = |n: usize| Read {
            effect_id: "effect-1".into(),
            last: n == 3,
            n,
        };
        let absent = Observation::Pr {
            found: false,
            merged: false,
            merge_commit: None,
            number: None,
            head: None,
        };
        let merged = Observation::Pr {
            found: true,
            merged: true,
            merge_commit: Some("c".repeat(40)),
            number: Some(5),
            head: Some("b".repeat(40)),
        };
        let down = Observation::Unreachable { detail: "down".into() };
        let expect = pr_expect();
        assert!(!taken(&expect, &absent, &at(0), true));
        assert!(!taken(&expect, &absent, &at(1), true));
        assert!(taken(&expect, &absent, &at(2), true));
        assert!(taken(&expect, &merged, &at(0), true));
        assert!(!taken(&expect, &down, &at(2), true));
        assert!(taken(&expect, &down, &at(3), true), "the last read is taken");
        // A health address that refused the connection is an answer, not a skipped read.
        let health = Expect::Health {
            url: URL.into(),
            revision: "b".repeat(40),
            previous: None,
        };
        assert!(taken(&health, &down, &at(0), false));
        assert!(through_forge(&expect));
        assert!(!through_forge(&health));
    }

    // A custody effect's permit that is still valid with no intent made may yet be acted on: that read waits, as one
    // the custody process could not answer does; once the permit expired with no intent, the absence is taken from the
    // two-minute read on, and a passed receipt at once.
    #[test]
    fn a_custody_permit_still_in_its_window_waits_for_a_later_read() {
        let at = |n: usize| Read {
            effect_id: "effect-1".into(),
            last: n == 3,
            n,
        };
        let expect = Expect::Custody {
            nonce: "n1".into(),
            effect_type: "vm.start".into(),
            target: "hv:lab:node:n1".into(),
            rules: vec![],
            expires_at_us: 10,
        };
        let seen = |intent: bool, expired: bool, status: Option<&str>| Observation::Custody {
            intent,
            permit_expired: expired,
            receipt_status: status.map(str::to_string),
            rules_hold: None,
            receipt: None,
        };
        assert!(!taken(&expect, &seen(false, false, None), &at(1), true));
        assert!(
            taken(&expect, &seen(false, false, None), &at(3), true),
            "the last read is taken"
        );
        assert!(!taken(&expect, &seen(false, true, None), &at(1), true));
        assert!(taken(&expect, &seen(false, true, None), &at(2), true));
        assert!(taken(&expect, &seen(true, false, Some("passed")), &at(0), true));
        let down = Observation::Unreachable { detail: "down".into() };
        assert!(!taken(&expect, &down, &at(0), true));
        assert!(!through_forge(&expect));
    }

    /// A scripted `gh`: answers by the read path.
    struct Forge(Vec<(String, i32, String)>);

    impl kordlet_proc::run::Runner for Forge {
        fn run(
            &self,
            cmd: &kordlet_proc::BoundedCommand,
            sink: &mut dyn kordlet_proc::run::OutputSink,
            _c: &kordlet_proc::CancelToken,
        ) -> Result<kordlet_proc::run::RunResult, kordlet_proc::run::RunError> {
            let argv: Vec<String> = cmd.argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(!argv.iter().any(|a| a == "--method" || a == "--input"), "reads only");
            let path = argv.last().cloned().unwrap_or_default();
            let (code, body) = self
                .0
                .iter()
                .find(|(p, _, _)| *p == path)
                .map(|(_, c, b)| (*c, b.clone()))
                .unwrap_or((1, r#"{"message": "Server Error", "status": "500"}"#.into()));
            sink.stdout(body.as_bytes());
            Ok(kordlet_proc::run::RunResult {
                exit_code: Some(code),
                signal: None,
                timed_out: false,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    fn api(answers: Vec<(&str, i32, String)>) -> crate::github::GitHubApi {
        let runner: std::sync::Arc<dyn kordlet_proc::run::Runner> = std::sync::Arc::new(Forge(
            answers.into_iter().map(|(p, c, b)| (p.to_string(), c, b)).collect(),
        ));
        let io = std::sync::Arc::new(crate::github::ForgeIo::with(
            std::sync::Arc::new(crate::github::NetHttp::new(kordlet_net::NetPolicy::new())),
            runner,
            std::env::temp_dir(),
            "https://forge.example.com",
        ));
        crate::github::GitHubApi::new(
            &json!({"github_repo": "acme/demo", "github_cli": "gh"}),
            io,
            kordlet_testkit::sut::test_grant(),
        )
    }

    // The controller reads a pull request expectation back through the project's own forge access: found by its
    // source branch, absent only with a readable repository that is no fork, and a forge branch by its head.
    #[tokio::test]
    async fn a_merge_is_read_back_through_the_projects_forge_access() {
        let list = "repos/acme/demo/pulls?state=all&head=acme%3Acodex%2Fkordlet%2Frun-1&base=main&per_page=100";
        let row = json!([{"number": 5, "merged_at": "2026-01-01T00:00:00Z", "merge_commit_sha": "c".repeat(40),
            "head": {"ref": "codex/kordlet/run-1", "sha": "b".repeat(40), "repo": {"full_name": "acme/demo"}},
            "base": {"ref": "main", "repo": {"full_name": "acme/demo"}}}]);
        let seen = observe_through(&api(vec![(list, 0, row.to_string())]), &pr_expect()).await;
        assert_eq!(
            kordlet_domain::effect::reconcile(&pr_expect(), &seen),
            kordlet_domain::effect::Verdict::Confirmed
        );
        let none = observe_through(
            &api(vec![
                (list, 0, "[]".into()),
                ("repos/acme/demo", 0, r#"{"fork": false}"#.into()),
            ]),
            &pr_expect(),
        )
        .await;
        assert!(matches!(none, Observation::Pr { found: false, .. }));
        let hidden = observe_through(&api(vec![(list, 0, "[]".into())]), &pr_expect()).await;
        assert!(
            matches!(hidden, Observation::Unreachable { .. }),
            "the repository did not read"
        );
        let mut elsewhere = pr_expect();
        if let Expect::Pr { repo, .. } = &mut elsewhere {
            *repo = "other/demo".into();
        }
        assert!(matches!(
            observe_through(&api(vec![]), &elsewhere).await,
            Observation::Unreachable { .. }
        ));
        let branch = Expect::Ref {
            remote: "github:acme/demo".into(),
            name: "refs/heads/release".into(),
            head: "b".repeat(40),
            tree: String::new(),
            before: Some("a".repeat(40)),
        };
        let at_base = observe_through(
            &api(vec![(
                "repos/acme/demo/branches/release",
                0,
                json!({"commit": {"sha": "a".repeat(40)}}).to_string(),
            )]),
            &branch,
        )
        .await;
        assert_eq!(
            kordlet_domain::effect::reconcile(&branch, &at_base),
            kordlet_domain::effect::Verdict::Absent
        );
    }

    const URL: &str = "https://staging.example.com/health";

    fn health() -> Expect {
        Expect::Health {
            url: URL.into(),
            revision: "b".repeat(40),
            previous: Some("a".repeat(40)),
        }
    }

    fn reply(probe_id: &str, effect_id: &str) -> Value {
        json!({"probe_id": probe_id, "effect_id": effect_id, "url": URL, "revision_field": "revision",
            "observation": {"kind": "health", "status": 200, "revision": "x"}})
    }

    // A probe is answered only by the node it was sent to, once, for the address and field it asked; another probe
    // of the same effect waits for it, unless the origin moved; one not answered in time lapses.
    #[test]
    fn a_probe_is_answered_once_and_only_by_its_node_for_what_it_asked() {
        let hub = LinkHub::new();
        let probes = Probes::new();
        let t0 = Instant::now();
        let first = probes.send(&hub, "node-a", "effect-1", &health(), Some("revision"), false, t0);
        assert!(
            first.starts_with("probe-") && first.len() == "probe-".len() + 32,
            "a random nonce"
        );
        let frames = hub.after("node-a", 0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind, "probe");
        assert_eq!(frames[0].data["from"], "node:node-a");
        assert_eq!(frames[0].data["expect"]["url"], URL);
        assert_eq!(frames[0].data["revision_field"], "revision");
        assert!(hub.after("node-b", 0).is_empty(), "never another node");
        let again = probes.send(&hub, "node-a", "effect-1", &health(), Some("revision"), false, t0);
        assert_eq!(again, first, "no second probe while one waits");
        assert!(
            probes.take("node-b", &reply(&first, "effect-1")).is_err(),
            "another worker"
        );
        assert!(
            probes.take("node-a", &reply(&first, "effect-2")).is_err(),
            "another effect"
        );
        let mut other_url = reply(&first, "effect-1");
        other_url["url"] = json!("https://elsewhere.example.com/health");
        assert!(probes.take("node-a", &other_url).is_err(), "another address");
        let mut other_field = reply(&first, "effect-1");
        other_field["revision_field"] = json!("version");
        assert!(probes.take("node-a", &other_field).is_err(), "another revision field");
        assert_eq!(
            probes.take("node-a", &reply(&first, "effect-1")),
            Ok(false),
            "not the last read"
        );
        assert!(
            probes.take("node-a", &reply(&first, "effect-1")).is_err(),
            "answered once"
        );
        // The origin moved: the waiting probe is dropped and the new node is asked.
        let a = probes.send(&hub, "node-a", "effect-3", &health(), Some("revision"), false, t0);
        let b = probes.send(&hub, "node-b", "effect-3", &health(), Some("revision"), false, t0);
        assert_ne!(a, b);
        assert!(
            probes.take("node-a", &reply(&a, "effect-3")).is_err(),
            "the old node's probe is gone"
        );
        assert_eq!(hub.after("node-b", 0).len(), 1);
        // A probe id issued by another controller (before a restart) matches nothing here.
        let restarted = Probes::new();
        assert!(restarted.take("node-b", &reply(&b, "effect-3")).is_err());
        assert!(probes.lapsed(t0 + Duration::from_secs(60)).is_empty());
        assert_eq!(
            probes.lapsed(t0 + ANSWER_WAIT),
            [("effect-3".to_string(), "node-b".to_string(), false)]
        );
        assert!(
            probes.take("node-b", &reply(&b, "effect-3")).is_err(),
            "an answer after the probe lapsed"
        );
        assert_eq!(probes.waiting(), 0);
    }

    // An effect refused for the probing address offers "check from <origin>"; a node that could not be asked offers
    // to bring it back; a node that refused, to enroll the address there; no origin, to name one; any other effect
    // offers nothing here.
    #[test]
    fn the_primary_action_follows_the_cause() {
        let refused = json!({"state": "unverifiable", "cause": "address_not_allowlisted"});
        assert_eq!(
            primary_action(&refused, &Origin::Node("edge-1".into())).unwrap()["label"],
            "Check from node:edge-1"
        );
        assert_eq!(
            primary_action(&refused, &Origin::Controller).unwrap()["label"],
            "Check from the controller"
        );
        let offline = json!({"state": "unverifiable", "cause": "node_unreachable"});
        let action = primary_action(&offline, &Origin::Node("edge-1".into())).unwrap();
        assert_eq!(action["id"], "reconnect_node");
        assert!(
            action["label"]
                .as_str()
                .unwrap()
                .starts_with("Bring node:edge-1 back onto the worker link")
        );
        let declined = json!({"state": "unverifiable", "cause": "probe_refused"});
        let action = primary_action(&declined, &Origin::Node("edge-1".into())).unwrap();
        assert_eq!(action["id"], "enroll_on_node");
        assert!(action["label"].as_str().unwrap().contains("on node:edge-1"));
        let nowhere = json!({"state": "unverifiable", "cause": "origin_unresolved"});
        let action = primary_action(&nowhere, &Origin::Unresolved("no enrolled environment".into())).unwrap();
        assert_eq!(action["id"], "set_health_from");
        assert_eq!(action["why"], "no enrolled environment");
        assert!(!action["label"].as_str().unwrap().contains("  "), "no empty node name");
        assert!(
            primary_action(
                &json!({"state": "unverifiable", "cause": "unexpected_revision"}),
                &Origin::Controller
            )
            .is_none()
        );
        assert!(primary_action(&json!({"state": "reconciling"}), &Origin::Controller).is_none());
    }

    // DIGEST-DEPLOY-01: a deploy step's effect is read back by the domain's health-only check, never probed here; a
    // health effect without a step (an owner's, a test's) and every merge are probed as before.
    #[test]
    fn a_deploy_steps_effect_is_read_by_its_health_only_check() {
        assert!(read_by_check(&json!({"kind": "deploy", "step_id": "job-d"})));
        assert!(!read_by_check(&json!({"kind": "deploy", "run_id": "run-1"})));
        assert!(!read_by_check(&json!({"kind": "merge", "step_id": "job-m"})));
    }
}
