//! The worker side of link v2 (`ARCHITECTURE.md` 2.2, 4.9, P4-09). Flag `LinkV2`.
//!
//! [`LinkClient`] beats every 5 seconds (`boot` and a growing `sequence`, the free slots and telemetry), long-polls
//! the down link for frames (an `offer` to accept, `steer`, `cancel`, `probe`, ...), accepts offers, and sends the
//! journaled frames of its [`Spool`] until each is acknowledged. A controller that answers 404 on a link route, or
//! sends `use_v1`, has no link v2: the client says [`LinkError::UseV1`] and the worker keeps the v1 protocol with
//! capacity 1. Every deadline here is the caller's, measured on `Clock::continuous_us`.
//!
//! The down link is read as a long poll, which passes any reverse proxy; the controller serves the same frames as
//! SSE for clients that keep a stream open.

use std::sync::Arc;
use std::time::Duration;

use kordlet_net::client::Request;
use kordlet_net::{Client, LiveGrant, NetError, NetPolicy};
use serde_json::{Value, json};

use crate::spool::{Spool, SpoolFrame};
use crate::v1_client::ControllerError;

/// How often a worker beats.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);

/// Why a link request did not do its work.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    /// The controller has no link v2: keep the v1 protocol.
    #[error("the controller has no link v2")]
    UseV1,
    /// A transport failure or a 5xx: try again later.
    #[error("the link is unavailable: {0}")]
    Transient(String),
    /// The controller refused the request.
    #[error("the controller refused: {0}")]
    Refused(String),
    #[error("the spool: {0}")]
    Spool(String),
}

impl From<ControllerError> for LinkError {
    fn from(e: ControllerError) -> Self {
        match e.status {
            Some(404) => LinkError::UseV1,
            _ if e.transient => LinkError::Transient(e.message),
            _ => LinkError::Refused(e.message),
        }
    }
}

/// Sends link requests: GETs with a query, and POSTs of JSON.
pub trait LinkTransport: Send + Sync {
    fn get(&self, path_and_query: &str, timeout: Duration) -> Result<Value, ControllerError>;
    fn post(&self, path: &str, body: &Value) -> Result<Value, ControllerError>;
}

/// The link over HTTP through `kordlet-net`. Blocks on the runtime handle, so it is called from plain threads.
pub struct HttpLink {
    grant: LiveGrant,
    client: Client,
    base: String,
    token: String,
    runtime: tokio::runtime::Handle,
}

impl HttpLink {
    /// A link to `base` with the worker token; `allow_http` names a plain-HTTP host (loopback or configured).
    pub fn new(
        grant: LiveGrant,
        base: &str,
        token: String,
        allow_http: Option<(String, Option<u16>)>,
        runtime: tokio::runtime::Handle,
    ) -> Result<HttpLink, NetError> {
        let mut policy = NetPolicy::new();
        if let Some((host, port)) = allow_http {
            policy = policy.allow_http(&host, port);
        }
        Ok(HttpLink {
            grant,
            client: Client::try_new(policy)?,
            base: base.trim_end_matches('/').to_string(),
            token,
            runtime,
        })
    }

    fn send(&self, req: Result<Request, NetError>, timeout: Duration) -> Result<Value, ControllerError> {
        let req = req
            .and_then(|r| r.bearer(&self.token))
            .map_err(|_| ControllerError::invalid())?
            .timeout(timeout)
            .max_body(crate::v1_client::MAX_RESPONSE);
        let resp = self
            .runtime
            .block_on(self.client.send(&self.grant, req))
            .map_err(|e| match e {
                NetError::Timeout | NetError::Connect | NetError::Transport => ControllerError::transport(),
                NetError::Redirect { status } => ControllerError::rejected(status, ""),
                _ => ControllerError::invalid(),
            })?;
        if !resp.is_success() {
            return Err(ControllerError::rejected(resp.status.as_u16(), ""));
        }
        match serde_json::from_slice::<Value>(&resp.body) {
            Ok(v) if v.is_object() => Ok(v),
            _ => Err(ControllerError::invalid()),
        }
    }
}

impl LinkTransport for HttpLink {
    fn get(&self, path_and_query: &str, timeout: Duration) -> Result<Value, ControllerError> {
        self.send(Request::get(&format!("{}{path_and_query}", self.base)), timeout)
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, ControllerError> {
        self.send(
            Request::post(&format!("{}{path}", self.base)).map(|r| r.json(body)),
            Duration::from_secs(30),
        )
    }
}

/// How long the coalescer collects deltas before it sends them.
pub const COALESCE: Duration = Duration::from_millis(40);

/// Coalesces a session's token deltas per item for [`COALESCE`] (30 to 50 ms), so the worker posts a few dozen
/// small requests a second at most, never one per token.
#[derive(Debug, Default)]
pub struct DeltaCoalescer {
    pending: Vec<(String, String, String)>,
    since_us: Option<u64>,
}

impl DeltaCoalescer {
    /// Adds a delta of `item_id` in `step_id` at `now_us` (a monotonic clock).
    pub fn push(&mut self, step_id: &str, item_id: &str, text: &str, now_us: u64) {
        self.since_us.get_or_insert(now_us);
        match self.pending.iter_mut().find(|(s, i, _)| s == step_id && i == item_id) {
            Some((_, _, t)) => t.push_str(text),
            None => self.pending.push((step_id.into(), item_id.into(), text.into())),
        }
    }

    /// The deltas body to post when the window passed, emptying the coalescer.
    pub fn take_due(&mut self, now_us: u64) -> Option<Value> {
        let since = self.since_us?;
        if now_us.saturating_sub(since) < COALESCE.as_micros() as u64 {
            return None;
        }
        self.since_us = None;
        let deltas: Vec<Value> = self
            .pending
            .drain(..)
            .map(|(s, i, t)| json!({"step_id": s, "item_id": i, "text": t}))
            .collect();
        Some(json!({"deltas": deltas}))
    }
}

/// A frame down from the controller.
#[derive(Debug, Clone, PartialEq)]
pub struct DownFrame {
    pub id: u64,
    pub kind: String,
    pub data: Value,
}

/// One worker's link.
pub struct LinkClient {
    worker_id: String,
    transport: Arc<dyn LinkTransport>,
    spool: Spool,
    sequence: u64,
    after: u64,
}

impl LinkClient {
    pub fn new(worker_id: &str, transport: Arc<dyn LinkTransport>, spool: Spool) -> LinkClient {
        LinkClient {
            worker_id: worker_id.to_string(),
            transport,
            spool,
            sequence: 0,
            after: 0,
        }
    }

    fn path(&self, action: &str) -> String {
        format!("/api/v2/workers/{}/{action}", self.worker_id)
    }

    /// Beats, naming the jobs it runs with their lease tokens; answers the steps whose leases it renewed.
    pub fn beat(
        &mut self,
        free_slots: u32,
        telemetry: Value,
        held: &[(String, String)],
    ) -> Result<Vec<String>, LinkError> {
        self.sequence += 1;
        let held: Vec<Value> = held
            .iter()
            .map(|(job, token)| json!({"job_id": job, "lease_token": token}))
            .collect();
        let body = json!({"boot": self.spool.boot(), "sequence": self.sequence, "free_slots": free_slots,
            "telemetry": telemetry, "held": held});
        let reply = self.transport.post(&self.path("beat"), &body)?;
        Ok(reply
            .get("renewed")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default())
    }

    /// The frames down after the last one seen, waiting up to `wait` for the first. A `use_v1` frame ends link v2.
    pub fn poll(&mut self, wait: Duration) -> Result<Vec<DownFrame>, LinkError> {
        let path = format!("{}?after={}&wait={}", self.path("link"), self.after, wait.as_secs());
        let reply = self.transport.get(&path, wait + Duration::from_secs(10))?;
        let frames: Vec<DownFrame> = reply
            .get("frames")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|f| {
                        Some(DownFrame {
                            id: f.get("id")?.as_u64()?,
                            kind: f.get("kind")?.as_str()?.to_string(),
                            data: f.get("data").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(last) = frames.iter().map(|f| f.id).max() {
            self.after = self.after.max(last);
        }
        if frames.iter().any(|f| f.kind == "use_v1") {
            return Err(LinkError::UseV1);
        }
        Ok(frames)
    }

    /// Accepts an offer; `true` when it was still standing (the worker then claims through the v1 claim route).
    pub fn accept(&self, offer_id: &str) -> Result<bool, LinkError> {
        match self
            .transport
            .post(&self.path("accept"), &json!({"offer_id": offer_id}))
        {
            Ok(reply) => Ok(reply.get("ok").and_then(Value::as_bool).unwrap_or(false)),
            Err(e) if e.status == Some(410) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Spools a journaled frame; it is sent by [`LinkClient::flush`].
    pub fn send(&mut self, kind: &str, body: Value) -> Result<SpoolFrame, LinkError> {
        self.spool
            .append(kind, body)
            .map_err(|e| LinkError::Spool(e.to_string()))
    }

    /// Sends every pending frame, in order, and drops the acknowledged ones; answers how many were acknowledged.
    /// A transport failure leaves the rest pending for the next flush.
    pub fn flush(&mut self) -> Result<usize, LinkError> {
        let pending = self.spool.pending().map_err(|e| LinkError::Spool(e.to_string()))?;
        if pending.is_empty() {
            return Ok(0);
        }
        let body = json!({"frames": pending.iter().map(SpoolFrame::to_json).collect::<Vec<_>>()});
        let reply = self.transport.post(&self.path("frames"), &body)?;
        let mut acked = 0;
        for ack in reply.get("acks").and_then(Value::as_array).into_iter().flatten() {
            let Some(sequence) = ack.get("sequence").and_then(Value::as_u64) else {
                continue;
            };
            // Acknowledgements are answered in the order sent; match them to the frames by position and sequence.
            if let Some(f) = pending.get(acked).filter(|f| f.sequence == sequence) {
                self.spool
                    .ack(f.boot, f.sequence)
                    .map_err(|e| LinkError::Spool(e.to_string()))?;
                acked += 1;
            }
        }
        Ok(acked)
    }

    /// Frames still waiting for an acknowledgement.
    pub fn pending(&self) -> usize {
        self.spool.pending().map(|p| p.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    /// A controller that applies frames idempotently on (boot, sequence), as the `link.frame` receipts do, behind a
    /// network that loses requests and answers on a schedule.
    #[derive(Default)]
    struct Flaky {
        applied: Mutex<BTreeMap<(u64, u64), (String, u32)>>,
        calls: Mutex<u64>,
        /// Lose the request on every n-th call, the answer on every m-th.
        lose_request: u64,
        lose_answer: u64,
        has_link: bool,
    }

    impl LinkTransport for Flaky {
        fn get(&self, _: &str, _: Duration) -> Result<Value, ControllerError> {
            if !self.has_link {
                return Err(ControllerError::rejected(404, ""));
            }
            Ok(json!({"frames": [{"id": 4, "kind": "offer", "data": {"offer_id": "offer-1"}}]}))
        }

        fn post(&self, path: &str, body: &Value) -> Result<Value, ControllerError> {
            if !self.has_link {
                return Err(ControllerError::rejected(404, ""));
            }
            let n = {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                *c
            };
            if self.lose_request > 0 && n % self.lose_request == 0 {
                return Err(ControllerError::transport());
            }
            let reply = if path.ends_with("/frames") {
                let mut applied = self.applied.lock().unwrap();
                let mut acks = Vec::new();
                for f in body["frames"].as_array().unwrap() {
                    let key = (f["boot"].as_u64().unwrap(), f["sequence"].as_u64().unwrap());
                    let hash = f["payload_sha256"].as_str().unwrap().to_string();
                    let entry = applied.entry(key).or_insert((hash.clone(), 0));
                    assert_eq!(entry.0, hash, "a sequence never carries another payload");
                    entry.1 += 1;
                    acks.push(json!({"sequence": key.1, "ok": true, "duplicate": entry.1 > 1}));
                }
                json!({"acks": acks})
            } else {
                json!({"ok": true, "renewed": ["s1"]})
            };
            if self.lose_answer > 0 && n % self.lose_answer == 0 {
                return Err(ControllerError::transport());
            }
            Ok(reply)
        }
    }

    #[test]
    fn no_journaled_frame_is_lost_or_applied_twice_across_drops_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(Flaky {
            lose_request: 3,
            lose_answer: 4,
            has_link: true,
            ..Flaky::default()
        });
        let mut sent = 0;
        for boot in 1..=3u64 {
            // Each boot is a worker restart on the same spool.
            let mut link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), boot).unwrap());
            for n in 0..10 {
                link.send("event", json!({"boot": boot, "n": n})).unwrap();
                sent += 1;
                let _ = link.flush();
            }
        }
        let mut link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), 4).unwrap());
        for _ in 0..20 {
            if link.pending() == 0 {
                break;
            }
            let _ = link.flush();
        }
        assert_eq!(link.pending(), 0, "every frame was acknowledged");
        let applied = net.applied.lock().unwrap();
        assert_eq!(applied.len(), sent, "every frame reached the controller");
        // Delivered more than once (a lost answer) is fine; the controller applies a sequence once by its receipt.
        assert!(
            applied.values().any(|(_, times)| *times > 1),
            "the schedule lost some answers"
        );
    }

    #[test]
    fn beats_number_themselves_and_offers_are_read_and_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(Flaky {
            has_link: true,
            ..Flaky::default()
        });
        let mut link = LinkClient::new("w1", net, Spool::open(dir.path(), 9).unwrap());
        assert_eq!(link.beat(1, json!({}), &[("s1".into(), "tok".into())]).unwrap(), ["s1"]);
        let frames = link.poll(Duration::from_secs(1)).unwrap();
        assert_eq!(frames[0].kind, "offer");
        assert_eq!(link.after, 4, "the next poll resumes after the last frame");
        assert!(link.accept("offer-1").unwrap());
    }

    #[test]
    fn deltas_are_coalesced_per_item_for_forty_milliseconds() {
        let mut c = DeltaCoalescer::default();
        c.push("s1", "i1", "Hel", 0);
        c.push("s1", "i1", "lo", 10_000);
        c.push("s1", "i2", "x", 20_000);
        assert!(c.take_due(30_000).is_none(), "inside the window");
        let body = c.take_due(40_000).expect("due");
        assert_eq!(body["deltas"][0]["text"], "Hello");
        assert_eq!(body["deltas"].as_array().map(Vec::len), Some(2));
        assert!(c.take_due(100_000).is_none(), "nothing pending");
    }

    #[test]
    fn a_controller_without_link_v2_sends_the_worker_back_to_v1() {
        let dir = tempfile::tempdir().unwrap();
        let mut link = LinkClient::new("w1", Arc::new(Flaky::default()), Spool::open(dir.path(), 1).unwrap());
        assert_eq!(link.beat(1, json!({}), &[]), Err(LinkError::UseV1));
        assert_eq!(link.poll(Duration::from_secs(1)), Err(LinkError::UseV1));
    }
}
