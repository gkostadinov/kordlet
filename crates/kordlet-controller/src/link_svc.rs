//! The link v2 service: what goes down to each worker (`ARCHITECTURE.md` 2.2, 4.9). Flag `LinkV2`.
//!
//! [`LinkHub`] keeps, per worker, a numbered queue of down frames (`offer`, `steer`, `cancel`, `permit`, `key_lease`,
//! `probe`, `use_v1`) that the link route serves as SSE or as a long poll; a client resumes after the last id it saw
//! (`Last-Event-ID`). The last [`KEEP`] frames are kept for resumption; a client that fell further behind starts from
//! the oldest kept. Nothing here is journaled: an offer lost with a restart is offered again. Ids go on rising across
//! restarts: a hub numbers its frames from the wall-clock microsecond it started ([`LinkHub::new`]), so the last id a
//! worker saw from an earlier controller process is below every id of this one. Numbered from 1 again, a worker that
//! outlived the restart would be ahead of the new process and get no offer, steer or cancel until its count caught
//! up (days, after a long-lived process), while its beats and leases went on.
//!
//! Offers: every [`SWEEP`] the service looks for queued steps and, for every worker that beat recently with a free
//! slot and holds no outstanding offer, sends an offer that lives [`OFFER_TTL`]. Accepting an offer is a v1 claim
//! (`/api/v2/workers/<id>/accept`), decided by the claim decider with its routing and fencing; an offer not accepted
//! in time is withdrawn and the accept is refused.
//!
//! Steers: the same sweep sends each pending steer of a running step down to the worker that holds it, once
//! ([`LinkHub::push_steers`]). The answers to the worker's transcript posts carry pending steers too, but a session
//! inside one long tool call (a test run) posts nothing, so without this an interrupting steer waited for the call to
//! end. The worker keeps each steer id once, so one that also came in an answer is applied once.
//!
//! Restarts (RESTART-STEP-01): the same sweep sends a `cancel` frame with `restart: true`, once per attempt, for each
//! running step the owner restarted, to the worker holding it ([`LinkHub::push_restarts`]); the worker stops the
//! session and keeps its work. Its heartbeat and transcript answers carry the same request.
//!
//! Kits: a worker whose leased attempt runs on a card's kit reads that kit's layers with [`worker_kit`] (the route
//! `GET /api/v2/workers/<id>/kits/<hash>`), to install its skills, subagents and hooks for the session
//! (`kordlet_worker::kit_surface`). Only a kit recorded on a running attempt this worker holds a live lease for is
//! served, and at most [`MAX_KIT_BYTES`].
//!
//! Handed back: a controller started on a journal whose latest authority epoch was released (`kordlet admin
//! handback`, `ARCHITECTURE.md` 11.5) holds no authority, so it serves no link v2. Its hub says `use_v1`
//! ([`LinkHub::use_v1`]) and makes no offers: the link route answers a `use_v1` frame and every other link route
//! refuses with 404, so a Rust worker pointed at it goes back to the v1 protocol with capacity 1 instead of taking
//! offers or renewing leases on a journal v1 now owns. A journal that never took authority (a sidecar) is not
//! handed back.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kordlet_domain::View;
use kordlet_types::Flag;
use serde_json::{Value, json};
use tokio::sync::Notify;

/// How long an offer stands.
pub const OFFER_TTL: Duration = Duration::from_secs(1);
/// How often the service looks for work to offer.
pub const SWEEP: Duration = Duration::from_millis(500);
/// Down frames kept per worker for resumption.
pub const KEEP: usize = 256;
/// The longest a long poll waits.
pub const LONG_POLL: Duration = Duration::from_secs(20);
/// A worker that has not beaten for this long gets no offers.
pub const BEAT_FRESH: Duration = Duration::from_secs(15);

/// One frame down to a worker, with its id.
#[derive(Debug, Clone, PartialEq)]
pub struct Down {
    pub id: u64,
    pub kind: String,
    pub data: Value,
}

#[derive(Debug, Default)]
struct WorkerLink {
    next: u64,
    frames: VecDeque<Down>,
    /// Outstanding offers and when they lapse.
    offers: BTreeMap<String, Instant>,
    free_slots: u32,
    last_beat: Option<Instant>,
}

/// Why an accept was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferError {
    Unknown,
    Expired,
}

/// The down queues of every worker.
#[derive(Debug, Default)]
pub struct LinkHub {
    workers: Mutex<BTreeMap<String, WorkerLink>>,
    notify: Notify,
    offers_made: std::sync::atomic::AtomicU64,
    /// Why this controller serves no link v2 (it was handed back): every worker is told to use v1.
    use_v1: Option<String>,
    /// The id before each worker's first frame from this hub.
    base: u64,
    /// The pending steers already sent down.
    steers_sent: Mutex<BTreeSet<String>>,
    /// RESTART-STEP-01: the restarted attempts (`<step>:<attempt>`) whose `cancel` frame already went down.
    restarts_sent: Mutex<BTreeSet<String>>,
}

/// Why a handed-back controller tells workers to use the v1 protocol.
pub const HANDED_BACK: &str = "authority was handed back to the v1 controller";

impl LinkHub {
    /// A hub whose frame ids start above every id an earlier controller process gave out: at the wall-clock
    /// microsecond now. An earlier process gave out fewer ids per worker than microseconds passed since it started.
    pub fn new() -> Arc<LinkHub> {
        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX >> 1));
        Arc::new(LinkHub::numbered_after(now_us))
    }

    /// A hub whose first frame to each worker has id `base + 1`.
    pub fn numbered_after(base: u64) -> LinkHub {
        LinkHub {
            base,
            ..LinkHub::default()
        }
    }

    /// A hub that serves no link v2: every worker is told to use the v1 protocol, for `reason`.
    pub fn handed_back(reason: &str) -> Arc<LinkHub> {
        Arc::new(LinkHub {
            use_v1: Some(reason.to_string()),
            ..LinkHub::default()
        })
    }

    /// Why every worker must use the v1 protocol, when this hub serves no link v2.
    pub fn use_v1(&self) -> Option<&str> {
        self.use_v1.as_deref()
    }

    fn with<R>(&self, worker: &str, f: impl FnOnce(&mut WorkerLink) -> R) -> R {
        let mut all = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        f(all.entry(worker.to_string()).or_insert_with(|| WorkerLink {
            next: self.base,
            ..WorkerLink::default()
        }))
    }

    /// Queues a frame for a worker; answers its id.
    pub fn send(&self, worker: &str, kind: &str, data: Value) -> u64 {
        let id = self.with(worker, |w| {
            w.next += 1;
            let id = w.next;
            w.frames.push_back(Down {
                id,
                kind: kind.to_string(),
                data,
            });
            while w.frames.len() > KEEP {
                w.frames.pop_front();
            }
            id
        });
        self.notify.notify_waiters();
        id
    }

    /// The frames after `after`.
    pub fn after(&self, worker: &str, after: u64) -> Vec<Down> {
        self.with(worker, |w| w.frames.iter().filter(|d| d.id > after).cloned().collect())
    }

    /// The frames after `after`, waiting up to `wait` for the first one.
    pub async fn wait_after(&self, worker: &str, after: u64, wait: Duration) -> Vec<Down> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let notified = self.notify.notified();
            let frames = self.after(worker, after);
            if !frames.is_empty() {
                return frames;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Vec::new();
            }
        }
    }

    /// Records a beat: the worker's free slots and that it is alive.
    pub fn beat(&self, worker: &str, free_slots: u32, at: Instant) {
        self.with(worker, |w| {
            w.free_slots = free_slots;
            w.last_beat = Some(at);
        });
    }

    /// Whether a worker is on the link now: it beat within [`BEAT_FRESH`]. A worker that never beat (a v1 worker)
    /// is not.
    pub fn linked(&self, worker: &str, at: Instant) -> bool {
        let all = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        all.get(worker)
            .and_then(|w| w.last_beat)
            .is_some_and(|b| at.saturating_duration_since(b) <= BEAT_FRESH)
    }

    /// Offers work to a worker; answers the offer's id.
    pub fn offer(&self, worker: &str, at: Instant) -> String {
        let n = self.offers_made.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let offer_id = format!("offer-{n}");
        self.with(worker, |w| {
            w.offers.insert(offer_id.clone(), at + OFFER_TTL);
        });
        self.send(
            worker,
            "offer",
            json!({"offer_id": offer_id, "ttl_ms": OFFER_TTL.as_millis() as u64}),
        );
        offer_id
    }

    /// Takes an offer for acceptance: it must be the worker's and still standing.
    pub fn take_offer(&self, worker: &str, offer_id: &str, at: Instant) -> Result<(), OfferError> {
        self.with(worker, |w| match w.offers.remove(offer_id) {
            None => Err(OfferError::Unknown),
            Some(lapse) if at > lapse => Err(OfferError::Expired),
            Some(_) => Ok(()),
        })
    }

    /// Sends down, once, each pending steer of a running step (`running`: the steps' v1 documents) to the worker
    /// holding it, while that worker is on the link; a worker off it (v1, or silent) gets its steers in its heartbeat
    /// and transcript answers. Answers how many frames it sent.
    pub fn push_steers(&self, running: &[Value], at: Instant) -> usize {
        let mut pending = BTreeSet::new();
        let mut due = Vec::new();
        {
            let sent = self.steers_sent.lock().unwrap_or_else(|p| p.into_inner());
            for doc in running {
                let Some(step) = doc.as_object() else {
                    continue;
                };
                let text = |k: &str| step.get(k).and_then(Value::as_str).unwrap_or("");
                let (job, worker) = (text("id"), text("worker_id"));
                let Value::Array(steers) = kordlet_domain::lease::pending_steer(step) else {
                    continue;
                };
                let id = |s: &Value| s.get("id").and_then(Value::as_str).map(str::to_string);
                pending.extend(steers.iter().filter_map(id));
                let new: Vec<Value> = steers
                    .into_iter()
                    .filter(|s| id(s).is_some_and(|i| !sent.contains(&i)))
                    .collect();
                if !job.is_empty() && !worker.is_empty() && !new.is_empty() {
                    due.push((worker.to_string(), job.to_string(), new));
                }
            }
        }
        let mut sent_now = Vec::new();
        for (worker, job, steers) in due {
            if !self.linked(&worker, at) {
                continue;
            }
            sent_now.extend(
                steers
                    .iter()
                    .filter_map(|s| s.get("id").and_then(Value::as_str))
                    .map(str::to_string),
            );
            self.send(&worker, "steer", json!({"job_id": job, "steer": steers}));
        }
        let n = sent_now.len();
        let mut sent = self.steers_sent.lock().unwrap_or_else(|p| p.into_inner());
        sent.retain(|i| pending.contains(i));
        sent.extend(sent_now);
        n
    }

    /// RESTART-STEP-01: sends down, once per attempt, a `cancel` frame with `restart: true` for each running step the
    /// owner restarted (`running`: the steps' v1 documents) to the worker holding it, while that worker is on the link:
    /// the worker stops the session, keeps its work and answers so the step goes back to the queue. A worker off the
    /// link (v1, or silent) learns it from its heartbeat and transcript answers. Answers how many frames it sent.
    pub fn push_restarts(&self, running: &[Value], at: Instant) -> usize {
        let mut pending = BTreeSet::new();
        let mut due = Vec::new();
        {
            let sent = self.restarts_sent.lock().unwrap_or_else(|p| p.into_inner());
            for doc in running {
                if !kordlet_domain::failure_routing::restart_pending(doc) {
                    continue;
                }
                let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("");
                let (job, worker) = (text("id"), text("worker_id"));
                let attempt = doc.get("attempt").and_then(Value::as_i64).unwrap_or(0);
                if job.is_empty() || worker.is_empty() {
                    continue;
                }
                let key = format!("{job}:{attempt}");
                pending.insert(key.clone());
                if !sent.contains(&key) {
                    due.push((worker.to_string(), job.to_string(), attempt, key));
                }
            }
        }
        let mut sent_now = Vec::new();
        for (worker, job, attempt, key) in due {
            if !self.linked(&worker, at) {
                continue;
            }
            self.send(
                &worker,
                "cancel",
                json!({"job_id": job, "attempt": attempt, "reason": kordlet_types::link::RESTART_ERROR,
                       kordlet_types::link::RESTART_KEY: true}),
            );
            sent_now.push(key);
        }
        let n = sent_now.len();
        let mut sent = self.restarts_sent.lock().unwrap_or_else(|p| p.into_inner());
        sent.retain(|k| pending.contains(k));
        sent.extend(sent_now);
        n
    }

    /// Withdraws the offers that lapsed; answers how many.
    pub fn withdraw_lapsed(&self, at: Instant) -> usize {
        let mut all = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        let mut n = 0;
        for w in all.values_mut() {
            let before = w.offers.len();
            w.offers.retain(|_, lapse| *lapse >= at);
            n += before - w.offers.len();
        }
        n
    }

    /// The workers that may get an offer now: they beat recently, have a free slot and hold no standing offer.
    pub fn idle(&self, at: Instant) -> Vec<String> {
        let all = self.workers.lock().unwrap_or_else(|p| p.into_inner());
        all.iter()
            .filter(|(_, w)| {
                w.free_slots > 0
                    && w.offers.is_empty()
                    && w.last_beat
                        .is_some_and(|b| at.saturating_duration_since(b) <= BEAT_FRESH)
            })
            .map(|(id, _)| id.clone())
            .collect()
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

/// Whether the journal was handed back: it took authority and its latest epoch is released. A journal that never
/// took authority (epoch 0, a sidecar) was not; one that cannot be read is taken as not, as before.
pub fn handed_back(journal: &kordlet_journal::Journal) -> bool {
    let readers = journal.readers();
    readers.epoch().unwrap_or(0) > 0
        && readers
            .with(|c| Ok(kordlet_journal::retention::authority_held(c)?))
            .is_ok_and(|held| !held)
}

/// Registration point: starts the offer loop when `LinkV2` is on. Its state is the [`LinkHub`] the link routes use
/// (`service_state("link")`). On a journal that was handed back the hub tells every worker to use v1 and nothing
/// is offered.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::LinkV2) {
        return None;
    }
    if handed_back(deps.handle.journal()) {
        tracing::info!(target: "kordlet::link", "authority was handed back: link v2 tells every worker to use v1");
        return Some(crate::ServiceHandle {
            name: "link",
            state: Some(LinkHub::handed_back(HANDED_BACK)),
            task: tokio::spawn(std::future::pending::<()>()),
        });
    }
    let hub = LinkHub::new();
    let handle = deps.handle.clone();
    let state = hub.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWEEP).await;
            let now = Instant::now();
            hub.withdraw_lapsed(now);
            let live = handle.live();
            let running: Vec<Value> = live.running_steps().iter().map(|s| s.to_v1()).collect();
            hub.push_steers(&running, now);
            hub.push_restarts(&running, now);
            if live.queued_steps().is_empty() {
                continue;
            }
            for worker in hub.idle(now) {
                hub.offer(&worker, now);
            }
        }
    });
    Some(crate::ServiceHandle {
        name: "link",
        state: Some(state),
        task,
    })
}

/// The most bytes of kit files one [`worker_kit`] answer carries.
pub const MAX_KIT_BYTES: usize = 4 * 1024 * 1024;

/// Why a kit is not served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KitRefusal {
    /// No running attempt this worker holds a live lease for records that kit.
    #[error("no attempt this worker holds records that kit")]
    NotLeased,
    /// The kit's layers are no longer what the attempt recorded, or cannot be read.
    #[error("{0}")]
    Unavailable(String),
    /// Larger than [`MAX_KIT_BYTES`].
    #[error("the kit is larger than a worker may be sent")]
    TooLarge,
}

/// The kit `hash` for `worker`: the layers above the builtin kit (which the worker has built in) of a kit recorded on
/// a running attempt the worker holds a live lease for, as `{hash, variants: [{layer, variant, files: {path: {text |
/// hex, executable}}}]}`. The layers are resolved again and must still merge to `hash`.
pub fn worker_kit(
    handle: &crate::Handle,
    worker: &str,
    hash: &str,
    now: kordlet_types::TsUs,
) -> Result<Value, KitRefusal> {
    use kordlet_kit::format::Layer;
    let live = handle.live();
    // A candidate replay names its session's kit in its job (`session_kit`: the layers a card of its project would run
    // on with the replay's arm in its scope's place), not as a card's attempt does.
    let session_kit = |s: &Value| {
        (s.get("stage").and_then(Value::as_str) == Some(kordlet_domain::entities::step::REPLAY_STAGE))
            .then(|| s.pointer("/replay_job/session_kit/hash").and_then(Value::as_str))
            .flatten()
            .map(str::to_string)
    };
    let step = live
        .running_steps()
        .into_iter()
        .map(|s| s.to_v1())
        .find(|s| {
            let text = |k: &str| s.get(k).and_then(Value::as_str);
            text("worker_id") == Some(worker)
                && (text("kit_hash") == Some(hash) || session_kit(s).as_deref() == Some(hash))
                && text("id")
                    .and_then(|id| live.lease(id))
                    .is_some_and(|l| l.lease_until_us as i64 > now.0)
        })
        .ok_or(KitRefusal::NotLeased)?;
    let replay = session_kit(&step).is_some_and(|h| h == hash);
    let step = step.as_object().cloned().unwrap_or_default();
    let unavailable = |why: &str| KitRefusal::Unavailable(why.to_string());
    let layers = if replay {
        let doc = Value::Object(step.clone());
        doc.pointer("/replay_job/session_kit/layers")
            .and_then(Value::as_array)
            .ok_or_else(|| unavailable("the replay's kit names no layers"))?
            .iter()
            .map(|l| {
                let n = l.get(0).and_then(Value::as_u64).and_then(|n| u8::try_from(n).ok());
                let v = l.get(1).and_then(Value::as_str);
                n.zip(v)
                    .map(|(n, v)| (n, v.to_string()))
                    .ok_or_else(|| unavailable("the replay's kit names a malformed layer"))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let run = step
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|id| live.run(id))
            .and_then(|r| r.to_v1().as_object().cloned())
            .ok_or_else(|| unavailable("the attempt's run is gone"))?;
        let executor = kordlet_domain::prompts::marker(&step).ok_or_else(|| unavailable("the attempt names no kit"))?;
        let at = step
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|t| kordlet_types::parse_rfc3339(&t.replace('Z', "+00:00")))
            .unwrap_or(kordlet_types::TsUs(0));
        kordlet_domain::command::kit::step_layers(&*live, &run, executor, at)
    };
    let variants: Vec<(Layer, String)> = layers
        .iter()
        .map(|(n, v)| Layer::ALL.get(usize::from(*n)).copied().map(|l| (l, v.clone())))
        .collect::<Option<_>>()
        .ok_or_else(|| unavailable("the attempt's kit names an unknown layer"))?;
    let store = kordlet_kit::store::KitStore::new(handle.journal().cas());
    let resolved =
        kordlet_kit::layers::resolve_variants(&variants, &store).map_err(|e| KitRefusal::Unavailable(e.to_string()))?;
    if resolved.hash != hash {
        return Err(unavailable("the card's kit changed since the attempt was claimed"));
    }
    // P7-01: a kit that widens the frozen policy is never handed to a session (the worker checks again before it
    // installs one).
    if let Err(w) = kordlet_kit::policy_check::is_narrowing(&kordlet_kit::policy_check::Policy::frozen(), &resolved) {
        return Err(KitRefusal::Unavailable(format!(
            "the kit widens the frozen policy: {w}"
        )));
    }
    let mut size = 0usize;
    let mut out = Vec::new();
    for (layer, variant) in &variants {
        let tree = store
            .get(variant)
            .map_err(|e| KitRefusal::Unavailable(e.to_string()))?
            .ok_or_else(|| unavailable("a layer of the kit is missing"))?;
        let mut files = serde_json::Map::new();
        for (path, file) in tree.iter() {
            size += file.bytes().len();
            if size > MAX_KIT_BYTES {
                return Err(KitRefusal::TooLarge);
            }
            let mut entry = serde_json::Map::new();
            match file.as_str() {
                Some(text) => entry.insert("text".into(), json!(text)),
                None => entry.insert("hex".into(), json!(hex::encode(file.bytes()))),
            };
            entry.insert("executable".into(), json!(file.executable()));
            files.insert(path.to_string(), Value::Object(entry));
        }
        out.push(json!({"layer": layer.as_str(), "variant": variant, "files": files}));
    }
    Ok(json!({"hash": hash, "variants": out}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_resume_after_the_last_id_and_old_ones_fall_off() {
        let hub = LinkHub::numbered_after(0);
        for n in 0..(KEEP as u64 + 10) {
            hub.send("w1", "probe", json!({"n": n}));
        }
        let all = hub.after("w1", 0);
        assert_eq!(all.len(), KEEP);
        assert_eq!(all[0].id, 11, "the oldest kept");
        let rest = hub.after("w1", KEEP as u64 + 5);
        assert_eq!(
            rest.iter().map(|d| d.id).collect::<Vec<_>>(),
            (KEEP as u64 + 6..=KEEP as u64 + 10).collect::<Vec<_>>()
        );
        assert!(hub.after("w2", 0).is_empty(), "queues are per worker");
    }

    #[test]
    fn an_offer_not_accepted_within_a_second_is_withdrawn() {
        let hub = LinkHub::new();
        let t0 = Instant::now();
        hub.beat("w1", 1, t0);
        assert_eq!(hub.idle(t0), ["w1"]);
        let offer = hub.offer("w1", t0);
        assert!(hub.idle(t0).is_empty(), "one standing offer at a time");
        assert_eq!(hub.after("w1", 0)[0].kind, "offer");
        // Accepted in time.
        assert_eq!(hub.take_offer("w1", &offer, t0 + Duration::from_millis(900)), Ok(()));
        assert_eq!(
            hub.take_offer("w1", &offer, t0),
            Err(OfferError::Unknown),
            "an offer is taken once"
        );
        // Too late.
        let late = hub.offer("w1", t0);
        assert_eq!(
            hub.take_offer("w1", &late, t0 + Duration::from_millis(1100)),
            Err(OfferError::Expired)
        );
        // Lapsed offers are withdrawn by the sweep, and the worker is idle again.
        let lapsed = hub.offer("w1", t0);
        assert_eq!(hub.withdraw_lapsed(t0 + Duration::from_secs(2)), 1);
        assert_eq!(hub.take_offer("w1", &lapsed, t0), Err(OfferError::Unknown));
        assert_eq!(hub.idle(t0 + Duration::from_secs(2)), ["w1"]);
        assert!(
            hub.idle(t0 + BEAT_FRESH + Duration::from_secs(1)).is_empty(),
            "a silent worker gets no offers"
        );
        hub.beat("w2", 0, t0);
        assert!(!hub.idle(t0).contains(&"w2".to_string()), "no free slot, no offer");
    }

    #[tokio::test]
    async fn a_long_poll_answers_as_soon_as_a_frame_arrives_and_otherwise_at_its_deadline() {
        let hub = LinkHub::new();
        let waiter = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.wait_after("w1", 0, Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        hub.send("w1", "cancel", json!({"step_id": "s1"}));
        let got = waiter.await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, "cancel");
        let empty = hub.wait_after("w1", got[0].id, Duration::from_millis(50)).await;
        assert!(empty.is_empty());
    }

    // An owner's steer reaches the worker holding the step at once, down the link, even while its session sits in one
    // long tool call and posts no transcript; each steer goes down once, and a worker off the link gets none this way.
    #[test]
    fn a_pending_steer_goes_down_to_the_worker_holding_the_step_once() {
        let hub = LinkHub::numbered_after(0);
        let t0 = Instant::now();
        hub.beat("w1", 0, t0);
        let steer = |id: &str, status: &str| json!({"id": id, "text": "go", "mode": "interrupt", "created_at": "t", "status": status, "key": "k"});
        let step = |worker: &str, steering: Value| json!({"id": "job-1", "status": "running", "worker_id": worker, "steering": steering});
        let running = [step("w1", json!([steer("s0", "applied"), steer("s1", "pending")]))];
        assert_eq!(hub.push_steers(&running, t0), 1);
        let frames = hub.after("w1", 0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind, "steer");
        assert_eq!(
            frames[0].data,
            json!({"job_id": "job-1", "steer": [{"id": "s1", "text": "go", "mode": "interrupt", "created_at": "t"}]})
        );
        assert_eq!(hub.push_steers(&running, t0), 0, "a steer goes down once");
        let running = [step("w1", json!([steer("s1", "pending"), steer("s2", "pending")]))];
        assert_eq!(hub.push_steers(&running, t0), 1);
        assert_eq!(
            hub.after("w1", frames[0].id)[0].data["steer"][0]["id"],
            "s2",
            "only the new one"
        );
        let elsewhere = [json!({"id": "job-2", "status": "running", "worker_id": "w2",
            "steering": [steer("s3", "pending")]})];
        assert_eq!(
            hub.push_steers(&elsewhere, t0),
            0,
            "w2 never beat: it is not on the link"
        );
        hub.beat("w2", 0, t0);
        assert_eq!(hub.push_steers(&elsewhere, t0), 1, "and gets it once it is");
    }

    // RESTART-STEP-01: the owner's restart of a running step goes down to the worker holding it as a `cancel` frame
    // that says `restart`, once per attempt; a step without a request for its current attempt, or held by a worker off
    // the link, gets none.
    #[test]
    fn a_restarted_step_gets_one_restart_cancel_frame_per_attempt() {
        let hub = LinkHub::numbered_after(0);
        let t0 = Instant::now();
        hub.beat("w1", 0, t0);
        let step = |attempt: i64, requested: i64, worker: &str| {
            json!({"id": "job-1", "status": "running", "worker_id": worker, "attempt": attempt,
                   "restart_requested": {"attempt": requested}})
        };
        assert_eq!(
            hub.push_restarts(&[step(2, 1, "w1")], t0),
            0,
            "a request for an earlier attempt"
        );
        assert_eq!(hub.push_restarts(&[step(2, 2, "w2")], t0), 0, "w2 is not on the link");
        assert_eq!(hub.push_restarts(&[step(2, 2, "w1")], t0), 1);
        let frames = hub.after("w1", 0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind, "cancel");
        assert_eq!(
            frames[0].data,
            json!({"job_id": "job-1", "attempt": 2, "reason": "restart_requested", "restart": true})
        );
        assert_eq!(hub.push_restarts(&[step(2, 2, "w1")], t0), 0, "once per attempt");
        assert_eq!(
            hub.push_restarts(&[step(3, 3, "w1")], t0),
            1,
            "a later attempt's own restart"
        );
    }

    // A worker outlives a controller restart and resumes after the last id the earlier process gave it: the new
    // process's frames are all above it, so its next offer, steer and cancel reach it at once.
    #[test]
    fn a_worker_resuming_after_a_controller_restart_gets_the_new_processs_frames() {
        let earlier = LinkHub::new();
        for _ in 0..1000 {
            earlier.send("w1", "offer", json!({}));
        }
        let seen = earlier.after("w1", 0).last().map(|d| d.id).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let restarted = LinkHub::new();
        restarted.send("w1", "steer", json!({"step_id": "s1"}));
        restarted.send("w1", "offer", json!({"offer_id": "offer-1"}));
        let kinds: Vec<String> = restarted.after("w1", seen).into_iter().map(|d| d.kind).collect();
        assert_eq!(kinds, ["steer", "offer"]);
        let ids: Vec<u64> = restarted.after("w1", 0).iter().map(|d| d.id).collect();
        assert!(ids[0] > seen && ids[1] == ids[0] + 1, "{ids:?} after {seen}");
    }
}
