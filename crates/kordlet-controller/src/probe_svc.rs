//! The probe service: reads the world back for effects whose outcome is unknown (`ARCHITECTURE.md` 4.8). Flag
//! `EffectReconcile`.
//!
//! Every [`SWEEP`] it looks at the effects in `unknown` or `reconciling`. Each is read back on the schedule
//! `kordlet_domain::effect::SCHEDULE_S` (immediately, 30 s, 2 min, 10 min after it was first seen uncertain) with the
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
use kordlet_types::{Entropy, Flag, IndexArg};
use serde_json::{Value, json};

use crate::link_svc::LinkHub;

/// How often the service looks.
pub const SWEEP: Duration = Duration::from_secs(10);
/// How long a node has to answer a probe before the read counts as skipped.
pub const ANSWER_WAIT: Duration = Duration::from_secs(120);

/// Which read of an effect is due: the schedule position and when the effect was first seen uncertain.
#[derive(Debug, Default)]
pub struct Due(HashMap<String, (Instant, usize)>);

/// A read that is due now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub effect_id: String,
    /// The last read of the schedule: one skipped now ends the effect `node_unreachable`.
    pub last: bool,
}

impl Due {
    /// The effects whose next read is due now, from the uncertain ones seen this sweep.
    pub fn due(&mut self, uncertain: &[String], now: Instant) -> Vec<Read> {
        self.0.retain(|id, _| uncertain.contains(id));
        let mut out = Vec::new();
        for id in uncertain {
            let (first, reads) = *self.0.entry(id.clone()).or_insert((now, 0));
            if let Some(at) = kordlet_domain::effect::read_back_at(reads)
                && now.duration_since(first) >= Duration::from_secs(at as u64)
            {
                self.0.insert(id.clone(), (first, reads + 1));
                out.push(Read {
                    effect_id: id.clone(),
                    last: kordlet_domain::effect::read_back_at(reads + 1).is_none(),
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
pub async fn sweep(
    handle: &crate::Handle,
    grant: &kordlet_net::LiveGrant,
    due: &mut Due,
    probes: &Probes,
    hub: Option<&LinkHub>,
    now: Instant,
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
    for read in due.due(&ids, now) {
        let id = read.effect_id;
        let Some((_, doc, expect)) = found.iter().find(|(e, _, _)| *e == id) else {
            continue;
        };
        let (origin, field) = {
            let live = handle.live();
            probe_target(&*live, &config.domain, doc, expect)
        };
        let observation = match origin {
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
        let _ = observe(handle, id, observation, "system").await;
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
        loop {
            tokio::time::sleep(SWEEP).await;
            let hub = handle.service_state("link").and_then(|s| s.downcast::<LinkHub>().ok());
            sweep(&handle, &grant, &mut due, &probes, hub.as_deref(), Instant::now()).await;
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
        let t0 = Instant::now();
        let ids = vec!["effect-1".to_string()];
        let read = |last| {
            vec![Read {
                effect_id: "effect-1".into(),
                last,
            }]
        };
        assert_eq!(due.due(&ids, t0), read(false), "the first read is immediate");
        assert!(due.due(&ids, t0 + Duration::from_secs(10)).is_empty());
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(30)), read(false));
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(120)), read(false));
        assert_eq!(
            due.due(&ids, t0 + Duration::from_secs(600)),
            read(true),
            "the last read"
        );
        assert!(
            due.due(&ids, t0 + Duration::from_secs(6000)).is_empty(),
            "the schedule is spent"
        );
        // An effect no longer uncertain is forgotten; seen again later, it starts afresh.
        assert!(due.due(&[], t0 + Duration::from_secs(7000)).is_empty());
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(7001)), read(false));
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
}
