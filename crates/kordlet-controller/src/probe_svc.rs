//! The probe service: reads the world back for effects whose outcome is unknown (`ARCHITECTURE.md` 4.8). Flag
//! `EffectReconcile`.
//!
//! Every [`SWEEP`] it looks at the effects in `unknown` or `reconciling`. Each is read back on the schedule
//! `kordlet_domain::effect::SCHEDULE_S` (immediately, 30 s, 2 min, 10 min after it was first seen uncertain) with the
//! probe its expectation calls for (`kordlet_targets::probe`), and the observation is submitted as `effect.observe`,
//! which applies the verdict. Once the schedule is spent an effect that is still not provable stays `unverifiable`:
//! the owner's "check again" restarts it.
//!
//! **Where a health probe runs** ([`origin_of`]) is the environment's `health_from`, never an arbitrary worker's
//! address:
//!
//! - `controller`: here, with the controller's own address;
//! - `node:<id>`: on that node. A Rust worker on link v2 gets a `probe` frame (`{probe_id, effect_id, from, expect}`)
//!   and answers with a `probe_result` frame (`{probe_id, effect_id, observation}`, or `refused` with why), which
//!   [`answer`] takes only from the node it was sent to and submits as `effect.observe`. A node that is not on the
//!   link now cannot be asked: the read is an unreachable observation that names the node to check from. A Python
//!   worker has no health-only check (its deploy stage always runs the deploy commands, which would replay the
//!   effect), so a v1 node is never sent a job for it;
//! - `worker` (v1's, kept for imported environments): the node of the worker that ran the run's deploy step.
//!
//! A probe sent and not answered within [`ANSWER_WAIT`] is an unreachable observation naming the node. A 403 or a
//! refused connection is read by the domain as `address_not_allowlisted`, never as the old revision serving; the
//! primary action of such an effect is "check from <the allowlisted origin>" ([`primary_action`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kordlet_domain::command::effect::Cmd;
use kordlet_domain::{Actor, Command, Submission, View};
use kordlet_targets::deploy::HealthFrom;
use kordlet_types::events::effect::{Expect, Observation};
use kordlet_types::{Flag, IndexArg};
use serde_json::{Value, json};

use crate::link_svc::LinkHub;

/// How often the service looks.
pub const SWEEP: Duration = Duration::from_secs(10);
/// How long a node has to answer a probe before the read counts as unreachable.
pub const ANSWER_WAIT: Duration = Duration::from_secs(120);

/// Which read of an effect is due: the schedule position and when the effect was first seen uncertain.
#[derive(Debug, Default)]
pub struct Due(HashMap<String, (Instant, usize)>);

impl Due {
    /// The effects whose next read is due now, from the uncertain ones seen this sweep.
    pub fn due(&mut self, uncertain: &[String], now: Instant) -> Vec<String> {
        self.0.retain(|id, _| uncertain.contains(id));
        let mut out = Vec::new();
        for id in uncertain {
            let (first, reads) = *self.0.entry(id.clone()).or_insert((now, 0));
            if let Some(at) = kordlet_domain::effect::read_back_at(reads)
                && now.duration_since(first) >= Duration::from_secs(at as u64)
            {
                self.0.insert(id.clone(), (first, reads + 1));
                out.push(id.clone());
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

/// Where an effect's read-back runs ([`Origin`]). Only a health expectation depends on the environment: its
/// `health_from` (`worker` when it names none, as v1's imported environments), found from the effect's run's project
/// (or, without a run, the one enrolled environment with that health address). `worker` is the node that ran the run's
/// deploy step.
pub fn origin_of(view: &dyn View, config: &kordlet_domain::config::Config, doc: &Value, expect: &Expect) -> Origin {
    let Expect::Health { url, .. } = expect else {
        return Origin::Controller;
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
        return Origin::Unresolved(if found.is_empty() {
            "no enrolled environment has this health address".into()
        } else {
            "more than one enrolled environment has this health address".into()
        });
    };
    let from = env.get("health_from").and_then(Value::as_str).unwrap_or("worker");
    match from.parse::<HealthFrom>() {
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
    }
}

/// The primary action of an effect the read-back could not prove because its health address refused the probing
/// address: check from the allowlisted origin. `None` for any other effect.
pub fn primary_action(doc: &Value, origin: &Origin) -> Option<Value> {
    let unverifiable = doc.get("state").and_then(Value::as_str) == Some("unverifiable");
    let refused = doc.get("cause").and_then(Value::as_str) == Some("address_not_allowlisted");
    (unverifiable && refused).then(|| {
        json!({"id": "check_from_allowlisted", "label": format!("Check from {}", origin.label()),
            "origin": origin.label()})
    })
}

/// A probe sent to a node and not answered yet.
#[derive(Debug, Clone)]
struct Pending {
    effect_id: String,
    node: String,
    sent: Instant,
}

/// The probes sent to nodes, by probe id. Shared with the link route, which hands each `probe_result` to [`answer`].
#[derive(Debug, Default)]
pub struct Probes {
    pending: Mutex<HashMap<String, Pending>>,
    next: std::sync::atomic::AtomicU64,
}

impl Probes {
    pub fn new() -> Arc<Probes> {
        Arc::new(Probes::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Sends a probe of `expect` to `node`; answers its id. While a probe of the same effect waits for its answer, no
    /// second one is sent: the first is answered, or it lapses ([`ANSWER_WAIT`]).
    pub fn send(&self, hub: &LinkHub, node: &str, effect_id: &str, expect: &Expect, now: Instant) -> String {
        let mut pending = self.lock();
        if let Some((id, _)) = pending.iter().find(|(_, p)| p.effect_id == effect_id) {
            return id.clone();
        }
        let n = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let probe_id = format!("probe-{n}");
        pending.insert(
            probe_id.clone(),
            Pending {
                effect_id: effect_id.to_string(),
                node: node.to_string(),
                sent: now,
            },
        );
        drop(pending);
        hub.send(
            node,
            "probe",
            json!({"probe_id": probe_id, "effect_id": effect_id, "from": format!("node:{node}"),
                "expect": expect}),
        );
        probe_id
    }

    /// Takes the pending probe `probe_id` of `effect_id` for its answer from `worker`; refused when no such probe
    /// was sent to that worker.
    pub fn take(&self, worker: &str, probe_id: &str, effect_id: &str) -> Result<(), &'static str> {
        let mut pending = self.lock();
        match pending.get(probe_id) {
            Some(p) if p.node == worker && p.effect_id == effect_id => {
                pending.remove(probe_id);
                Ok(())
            }
            Some(_) => Err("This probe was not sent to this worker"),
            None => Err("No such probe is waiting for an answer"),
        }
    }

    /// The probes not answered within [`ANSWER_WAIT`], removed: `(effect_id, node)`.
    fn lapsed(&self, now: Instant) -> Vec<(String, String)> {
        let mut pending = self.lock();
        let gone: Vec<String> = pending
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.sent) >= ANSWER_WAIT)
            .map(|(id, _)| id.clone())
            .collect();
        gone.into_iter()
            .filter_map(|id| pending.remove(&id))
            .map(|p| (p.effect_id, p.node))
            .collect()
    }

    /// How many probes wait for an answer.
    pub fn waiting(&self) -> usize {
        self.lock().len()
    }
}

/// An unreachable observation that names where to check from.
fn unreachable(detail: String) -> Observation {
    Observation::Unreachable { detail }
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
/// sent to it, submitted as `effect.observe`. Refused for a probe not sent to that worker, or one already answered.
pub async fn answer(handle: &crate::Handle, probes: &Probes, worker: &str, body: &Value) -> Result<(), String> {
    let text = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default();
    let (probe_id, effect_id) = (text("probe_id"), text("effect_id"));
    probes.take(worker, probe_id, effect_id).map_err(str::to_string)?;
    let observation = match (body.get("observation"), body.get("refused").and_then(Value::as_str)) {
        (_, Some(why)) => unreachable(format!("node:{worker} refused the probe: {why}")),
        (Some(o), None) => {
            serde_json::from_value(o.clone()).map_err(|_| "The observation is not readable".to_string())?
        }
        (None, None) => return Err("A probe result carries an observation or a refusal".into()),
    };
    observe(handle, effect_id.to_string(), observation, &format!("node:{worker}")).await
}

/// One sweep: every due read of an uncertain effect runs where its origin says, and every probe a node did not
/// answer in time counts as unreachable.
pub async fn sweep(
    handle: &crate::Handle,
    grant: &kordlet_net::LiveGrant,
    due: &mut Due,
    probes: &Probes,
    hub: Option<&LinkHub>,
    now: Instant,
) {
    // A probe a node did not answer in time is a read that found nothing to prove, first: the effect is then no
    // longer uncertain, and no other read of it is sent.
    for (effect_id, node) in probes.lapsed(now) {
        let detail = format!("node:{node} did not answer the probe: check from node:{node}");
        let _ = observe(handle, effect_id, unreachable(detail), "system").await;
    }
    let found = {
        let live = handle.live();
        uncertain(&*live)
    };
    let ids: Vec<String> = found.iter().map(|(id, _, _)| id.clone()).collect();
    let config = handle.config();
    for id in due.due(&ids, now) {
        let Some((_, doc, expect)) = found.iter().find(|(e, _, _)| *e == id) else {
            continue;
        };
        let origin = {
            let live = handle.live();
            origin_of(&*live, &config.domain, doc, expect)
        };
        let observation = match origin {
            Origin::Controller => match kordlet_targets::probe::observe(grant, expect).await {
                Ok(o) => o,
                Err(_) => unreachable("no probe for this expectation".into()),
            },
            Origin::Node(node) => match hub.filter(|h| h.linked(&node, now)) {
                Some(hub) => {
                    probes.send(hub, &node, &id, expect, now);
                    continue;
                }
                None => unreachable(format!(
                    "node:{node} is not on the worker link now, and only it may check this address: check from \
                     node:{node}"
                )),
            },
            Origin::Unresolved(why) => unreachable(format!("{why}: check from an allowlisted node")),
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
        assert_eq!(due.due(&ids, t0), ids, "the first read is immediate");
        assert!(due.due(&ids, t0 + Duration::from_secs(10)).is_empty());
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(30)), ids);
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(120)), ids);
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(600)), ids);
        assert!(
            due.due(&ids, t0 + Duration::from_secs(6000)).is_empty(),
            "the schedule is spent"
        );
        // An effect no longer uncertain is forgotten; seen again later, it starts afresh.
        assert!(due.due(&[], t0 + Duration::from_secs(7000)).is_empty());
        assert_eq!(due.due(&ids, t0 + Duration::from_secs(7001)), ids);
    }

    fn health() -> Expect {
        Expect::Health {
            url: "https://staging.example.com/health".into(),
            revision: "b".repeat(40),
            previous: Some("a".repeat(40)),
        }
    }

    // A probe is answered only by the node it was sent to, once; another probe of the same effect replaces it; one
    // not answered in time lapses.
    #[test]
    fn a_probe_is_answered_once_and_only_by_its_node() {
        let hub = LinkHub::new();
        let probes = Probes::new();
        let t0 = Instant::now();
        let first = probes.send(&hub, "node-a", "effect-1", &health(), t0);
        let frames = hub.after("node-a", 0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind, "probe");
        assert_eq!(frames[0].data["from"], "node:node-a");
        assert_eq!(frames[0].data["expect"]["url"], "https://staging.example.com/health");
        assert!(hub.after("node-b", 0).is_empty(), "never another node");
        let second = probes.send(&hub, "node-a", "effect-1", &health(), t0);
        assert_eq!(second, first, "no second probe while one waits");
        assert_eq!(hub.after("node-a", 0).len(), 1);
        assert!(probes.take("node-b", &second, "effect-1").is_err(), "another worker");
        assert!(probes.take("node-a", &second, "effect-2").is_err(), "another effect");
        assert!(probes.take("node-a", &second, "effect-1").is_ok());
        assert!(probes.take("node-a", &second, "effect-1").is_err(), "answered once");
        probes.send(&hub, "node-a", "effect-3", &health(), t0);
        assert!(probes.lapsed(t0 + Duration::from_secs(60)).is_empty());
        assert_eq!(
            probes.lapsed(t0 + ANSWER_WAIT),
            [("effect-3".to_string(), "node-a".to_string())]
        );
        assert_eq!(probes.waiting(), 0);
    }

    // An effect refused for the probing address offers "check from <origin>"; any other effect offers nothing here.
    #[test]
    fn a_refused_health_read_offers_to_check_from_the_allowlisted_origin() {
        let doc = json!({"state": "unverifiable", "cause": "address_not_allowlisted"});
        let action = primary_action(&doc, &Origin::Node("edge-1".into())).unwrap();
        assert_eq!(action["label"], "Check from node:edge-1");
        assert_eq!(
            primary_action(&doc, &Origin::Controller).unwrap()["label"],
            "Check from the controller"
        );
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
