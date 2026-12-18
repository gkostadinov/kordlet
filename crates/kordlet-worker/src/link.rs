//! The worker side of link v2 (`ARCHITECTURE.md` 2.2, 4.9, P4-09). Flag `LinkV2`.
//!
//! [`LinkClient`] beats every 5 seconds (`boot` and a growing `sequence`, the free slots, telemetry and the leases it
//! holds), reads the down link for frames (an `offer` to accept, `steer`, `cancel`, `probe`, ...), accepts offers,
//! and sends the journaled frames of its [`Spool`] until each is acknowledged. The down link is read as an event
//! stream (SSE, resumed with `Last-Event-ID`); where the controller or a proxy does not serve one, as a long poll,
//! which passes any reverse proxy and delivers the same frames.
//!
//! A controller that answers 404 on a link route, or sends `use_v1`, has no link v2: the client says
//! [`LinkError::UseV1`] and the worker goes back to the v1 protocol with capacity 1. Spooled frames then leave over the
//! v1 routes ([`LinkClient::flush_v1`]), so a handback loses none of them. Every deadline here is the caller's,
//! measured on `Clock::continuous_us`.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_net::client::Request;
use kordlet_net::{Client, LiveGrant, NetError, NetPolicy};
use serde_json::{Value, json};

use crate::spool::{Spool, SpoolFrame};
use crate::v1_client::{ControllerError, V1Client, url_host_port};

/// How often a worker beats.
pub const BEAT_EVERY: Duration = Duration::from_secs(5);
/// How long an offer stands at the controller (`link_svc::OFFER_TTL`), when the offer does not say.
pub const OFFER_TTL: Duration = Duration::from_secs(1);
/// The longest a long poll waits at the controller (`link_svc::LONG_POLL`).
pub const LONG_POLL: Duration = Duration::from_secs(20);
/// The most frames one frames request carries (`v2::link::MAX_FRAMES`).
pub const MAX_FRAMES: usize = 256;
/// How long a deltas post may take: a slower one is given up, and the deltas after it are coalesced meanwhile.
pub const DELTAS_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the worker waits for the owner's screen settings (SCREEN-GUARD-01), read after each beat.
pub const SCREEN_SETTINGS_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the worker waits for the controller to settle a step's computer-use request, or to take its notes
/// (COMPUTER-USE-REQUEST-01). A settle that does not answer in time is no answer: a request with apps waits.
pub const COMPUTER_USE_TIMEOUT: Duration = Duration::from_secs(20);
/// The most apps of a machine's allow-list the worker reads.
pub const MAX_ALLOWED_APPS_READ: usize = kordlet_types::link::MAX_ALLOWED_APPS;

/// COMPUTER-USE-REQUEST-01: the worker's computer-use routes over link v2, with the worker's own credential. The job
/// host's seam ([`crate::execute::agent::ComputerUseSettle`]) in a worker that speaks link v2.
#[derive(Clone)]
pub struct ComputerUseLink {
    pub transport: Arc<dyn LinkTransport>,
    pub worker_id: String,
}

impl ComputerUseLink {
    fn path(&self, action: &str) -> String {
        format!("/api/v2/workers/{}/{action}", self.worker_id)
    }

    /// `POST /api/v2/workers/<id>/computer-use/settle {"job_id"}`: the controller's settle answer
    /// (`{"status", "request", "apps", "allow_list"}`) for the step `job_id` this worker runs.
    pub fn settle(&self, job_id: &str) -> Result<Value, LinkError> {
        let reply = self.transport.post_within(
            &self.path("computer-use/settle"),
            &json!({"job_id": job_id}),
            COMPUTER_USE_TIMEOUT,
        )?;
        if reply.is_object() {
            Ok(reply)
        } else {
            Err(LinkError::Refused("the settle answer is not an object".into()))
        }
    }

    /// `POST /api/v2/workers/<id>/computer-use/notes {"job_id", "notes": [{"kind", "name"}]}`: the apps and sites a
    /// session of the step declined.
    pub fn notes(&self, job_id: &str, notes: &[(String, String)]) -> Result<(), LinkError> {
        let notes: Vec<Value> = notes
            .iter()
            .map(|(kind, name)| json!({"kind": kind, "name": name}))
            .collect();
        self.transport
            .post_within(
                &self.path("computer-use/notes"),
                &json!({"job_id": job_id, "notes": notes}),
                COMPUTER_USE_TIMEOUT,
            )
            .map(|_| ())
            .map_err(LinkError::from)
    }

    /// `GET /api/v2/workers/<id>/apps`: the owner's allow-list of apps for this machine (`{"apps": [...]}`), at most
    /// [`MAX_ALLOWED_APPS_READ`] names; anything that is not a name is left out.
    pub fn allowed_apps(&self) -> Result<Vec<String>, LinkError> {
        let reply = self.transport.get(&self.path("apps"), COMPUTER_USE_TIMEOUT)?;
        Ok(reply
            .get("apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|a| kordlet_types::link::valid_app(a))
            .take(MAX_ALLOWED_APPS_READ)
            .map(str::to_string)
            .collect())
    }
}

impl crate::execute::agent::ComputerUseSettle for ComputerUseLink {
    fn settle(&self, job_id: &str) -> Result<Value, String> {
        ComputerUseLink::settle(self, job_id).map_err(|e| e.to_string())
    }
    fn note(&self, job_id: &str, notes: &[(String, String)]) -> Result<(), String> {
        self.notes(job_id, notes).map_err(|e| e.to_string())
    }
}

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

/// Sends link requests: GETs with a query, POSTs of JSON, and the down link as an event stream.
pub trait LinkTransport: Send + Sync {
    fn get(&self, path_and_query: &str, timeout: Duration) -> Result<Value, ControllerError>;
    fn post(&self, path: &str, body: &Value) -> Result<Value, ControllerError>;

    /// [`LinkTransport::post`] waiting at most `timeout` for the answer: a relayed model turn takes as long as the
    /// provider does.
    fn post_within(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value, ControllerError> {
        let _ = timeout;
        self.post(path, body)
    }

    /// Reads `path` as an event stream resuming after frame `last_id`, for at most `budget`, handing every frame to
    /// `on`, which answers whether to keep reading. `Ok` when the budget ran out, `on` stopped or the server closed
    /// the stream. A transport without event streams answers 406, and the client long-polls.
    fn stream(
        &self,
        path: &str,
        last_id: u64,
        budget: Duration,
        on: &mut dyn FnMut(DownFrame) -> bool,
    ) -> Result<(), ControllerError> {
        let _ = (path, last_id, budget, on);
        Err(ControllerError::rejected(406, ""))
    }
}

/// The link over HTTP through `kordlet-net`. Blocks on the runtime handle, so it is called from plain threads.
pub struct HttpLink {
    grant: LiveGrant,
    client: Client,
    base: String,
    token: String,
    runtime: tokio::runtime::Handle,
}

fn net_error(e: NetError) -> ControllerError {
    match e {
        NetError::Timeout | NetError::Connect | NetError::Transport => ControllerError::transport(),
        NetError::Redirect { status } | NetError::Status { status } => ControllerError::rejected(status, ""),
        NetError::ContentType { .. } => ControllerError::rejected(415, ""),
        _ => ControllerError::invalid(),
    }
}

impl HttpLink {
    /// A link to `base` (already validated by the configuration) with the worker token, under the same rules as the
    /// v1 transport: `allow_insecure_http` lets plain HTTP reach a host that is not loopback; `ca_pem` replaces the
    /// bundled roots.
    pub fn new(
        grant: LiveGrant,
        base: &str,
        token: String,
        allow_insecure_http: bool,
        ca_pem: Option<Vec<u8>>,
        runtime: tokio::runtime::Handle,
    ) -> Result<HttpLink, NetError> {
        let mut policy = NetPolicy::new()
            .with_max_body(crate::v1_client::MAX_RESPONSE)
            .with_user_agent("kordlet-worker");
        if allow_insecure_http {
            let url = url_host_port(base).ok_or(NetError::InvalidUrl)?;
            policy = policy.allow_http(&url.0, url.1);
        }
        if let Some(pem) = ca_pem {
            policy = policy.with_ca_pem(pem);
        }
        Ok(HttpLink {
            grant,
            client: Client::try_new(policy)?,
            base: base.trim_end_matches('/').to_string(),
            token,
            runtime,
        })
    }

    /// An authenticated GET of a controller path answering its body, at most `max` bytes before anything parses it;
    /// `None` for a 404. A session's kit is fetched this way (`crate::kit_surface::for_job`).
    pub fn get_bytes(&self, path: &str, max: usize, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let req = Request::get(&format!("{}{path}", self.base))
            .and_then(|r| r.bearer(&self.token))
            .map_err(|e| e.to_string())?
            .timeout(timeout)
            .max_body(max);
        let resp = self
            .runtime
            .block_on(self.client.send(&self.grant, req))
            .map_err(|e| e.to_string())?;
        match resp.status.as_u16() {
            200 => Ok(Some(resp.body.to_vec())),
            404 => Ok(None),
            status => Err(format!("the controller answered {status}")),
        }
    }

    /// AGENT-KORDLET-01: what a card agent session's loopback relay forwards to: the controller's MCP endpoint, reached
    /// with this link's client and grant, with the participant's `token` (never the worker's) as its bearer.
    pub fn mcp_upstream(&self, token: &str) -> kordlet_net::mcp_relay::Upstream {
        kordlet_net::mcp_relay::Upstream {
            client: self.client.clone(),
            grant: self.grant.clone(),
            url: format!("{}/api/v2/mcp", self.base),
            token: token.to_string(),
        }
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
            .map_err(net_error)?;
        if !resp.is_success() {
            return Err(ControllerError::rejected(resp.status.as_u16(), ""));
        }
        match serde_json::from_slice::<Value>(&resp.body) {
            Ok(v) if v.is_object() => Ok(v),
            _ => Err(ControllerError::invalid()),
        }
    }
}

/// A link event (`id: <n>`, `event: <kind>`, `data: {"kind": ..., "data": ...}`) as a frame.
fn sse_frame(event: &kordlet_net::sse::SseEvent) -> Option<DownFrame> {
    let data: Value = serde_json::from_str(&event.data).ok()?;
    Some(DownFrame {
        id: event.id.parse().ok()?,
        kind: data
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or(&event.event)
            .to_string(),
        data: data.get("data").cloned().unwrap_or(Value::Null),
    })
}

impl LinkTransport for HttpLink {
    fn get(&self, path_and_query: &str, timeout: Duration) -> Result<Value, ControllerError> {
        self.send(Request::get(&format!("{}{path_and_query}", self.base)), timeout)
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, ControllerError> {
        self.post_within(path, body, Duration::from_secs(30))
    }

    fn post_within(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value, ControllerError> {
        self.send(
            Request::post(&format!("{}{path}", self.base)).map(|r| r.json(body)),
            timeout,
        )
    }

    fn stream(
        &self,
        path: &str,
        last_id: u64,
        budget: Duration,
        on: &mut dyn FnMut(DownFrame) -> bool,
    ) -> Result<(), ControllerError> {
        let mut req = Request::get(&format!("{}{path}", self.base))
            .and_then(|r| r.bearer(&self.token))
            .map_err(|_| ControllerError::invalid())?
            .timeout(Duration::from_secs(30));
        if last_id > 0 {
            req = req.last_event_id(&last_id.to_string());
        }
        self.runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + budget;
            let mut events = tokio::time::timeout_at(deadline, self.client.sse(&self.grant, req))
                .await
                .map_err(|_| ControllerError::transport())?
                .map_err(net_error)?;
            loop {
                let Ok(next) = tokio::time::timeout_at(deadline, events.next()).await else {
                    return Ok(());
                };
                match next {
                    None => return Ok(()),
                    Some(Err(e)) => return Err(net_error(e)),
                    Some(Ok(event)) => {
                        if let Some(frame) = sse_frame(&event)
                            && !on(frame)
                        {
                            return Ok(());
                        }
                    }
                }
            }
        })
    }
}

/// How long the coalescer collects deltas before it sends them.
pub const COALESCE: Duration = Duration::from_millis(40);
/// The most deltas one body carries (the controller reads at most 512).
pub const MAX_PENDING_DELTAS: usize = 256;
/// The most bytes of one delta's text (the controller drops one over 64 KiB): a longer run of an item's text is
/// sent as several deltas of it, in order.
pub const MAX_DELTA_TEXT: usize = 32 * 1024;
/// The most bytes of text waiting to be sent. What comes beyond it is dropped: deltas are ephemeral, and the entry
/// the item becomes carries its whole text.
pub const MAX_PENDING_BYTES: usize = 1024 * 1024;

/// Coalesces a session's token deltas per item for [`COALESCE`] (30 to 50 ms), so the worker posts a few dozen
/// small requests a second at most, never one per token. Bounded: [`MAX_PENDING_DELTAS`], [`MAX_DELTA_TEXT`] and
/// [`MAX_PENDING_BYTES`]; what does not fit is dropped and counted.
#[derive(Debug, Default)]
pub struct DeltaCoalescer {
    pending: Vec<(String, String, String)>,
    since_us: Option<u64>,
    bytes: usize,
    /// Deltas dropped because the bounds were reached.
    pub dropped: u64,
}

impl DeltaCoalescer {
    /// Adds a delta of `item_id` in `step_id` at `now_us` (a monotonic clock).
    pub fn push(&mut self, step_id: &str, item_id: &str, text: &str, now_us: u64) {
        if text.is_empty() {
            return;
        }
        if self.bytes + text.len() > MAX_PENDING_BYTES || text.len() > MAX_DELTA_TEXT {
            self.dropped += 1;
            return;
        }
        let last = self.pending.iter().rposition(|(s, i, _)| s == step_id && i == item_id);
        match last {
            Some(at) if self.pending[at].2.len() + text.len() <= MAX_DELTA_TEXT => self.pending[at].2.push_str(text),
            _ if self.pending.len() >= MAX_PENDING_DELTAS => {
                self.dropped += 1;
                return;
            }
            _ => self.pending.push((step_id.into(), item_id.into(), text.into())),
        }
        self.bytes += text.len();
        self.since_us.get_or_insert(now_us);
    }

    /// Whether nothing waits to be sent.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// The deltas body to post when the window passed, emptying the coalescer.
    pub fn take_due(&mut self, now_us: u64) -> Option<Value> {
        let since = self.since_us?;
        if now_us.saturating_sub(since) < COALESCE.as_micros() as u64 {
            return None;
        }
        self.since_us = None;
        self.bytes = 0;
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

impl DownFrame {
    fn from_json(f: &Value) -> Option<DownFrame> {
        Some(DownFrame {
            id: f.get("id")?.as_u64()?,
            kind: f.get("kind")?.as_str()?.to_string(),
            data: f.get("data").cloned().unwrap_or(Value::Null),
        })
    }
}

/// What a beat answered.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BeatReply {
    /// The jobs whose leases the beat renewed.
    pub renewed: Vec<String>,
    /// The deadline they were renewed to, in wall-clock seconds (v1's `lease_until`).
    pub lease_until: Option<f64>,
    /// The controller has `Slots` on (`"slots": true`): the worker's machine governor and power assertion act.
    pub slots: bool,
    /// COMPUTER-USE-01: the revision of the owner's pending "Check again" request for computer use
    /// (`"computer_use_check"`); the worker runs the full check, live part included, once for each revision it has not
    /// handled.
    pub computer_use_check: Option<u64>,
}

/// A journaled frame that left the spool, with what the controller answered for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Acked {
    pub kind: String,
    pub body: Value,
    /// The v1 route's answer (a transcript batch's `cancelled` and `steer`).
    pub answer: Option<Value>,
    /// The controller refused the frame as the v1 route would have (its status); it is not sent again.
    pub refused: Option<u16>,
}

/// Failed event streams in a row after which the client long-polls for good: a proxy that refuses or buffers SSE
/// gets the long poll, which passes any proxy.
pub const SSE_TRIES: u32 = 3;

/// One worker's link. Shared by the threads of the run loop: the down link, the lease keeper and the jobs.
pub struct LinkClient {
    worker_id: String,
    transport: Arc<dyn LinkTransport>,
    boot: u64,
    spool: Mutex<Spool>,
    /// Held while frames are sent, so they leave in order and one flush at a time.
    flushing: Mutex<()>,
    /// The last beat's sequence; held while a beat is sent, so beats reach the controller in order.
    sequence: Mutex<u64>,
    after: AtomicU64,
    sse_failures: AtomicU32,
}

impl LinkClient {
    pub fn new(worker_id: &str, transport: Arc<dyn LinkTransport>, spool: Spool) -> LinkClient {
        LinkClient {
            worker_id: worker_id.to_string(),
            transport,
            boot: spool.boot(),
            spool: Mutex::new(spool),
            flushing: Mutex::new(()),
            sequence: Mutex::new(0),
            after: AtomicU64::new(0),
            sse_failures: AtomicU32::new(0),
        }
    }

    /// The same link, reading the down link by long poll only.
    pub fn long_poll_only(self) -> LinkClient {
        self.sse_failures.store(SSE_TRIES, Ordering::SeqCst);
        self
    }

    fn path(&self, action: &str) -> String {
        format!("/api/v2/workers/{}/{action}", self.worker_id)
    }

    /// The boot this worker start beats and spools with.
    pub fn boot(&self) -> u64 {
        self.boot
    }

    /// Whether the down link is still read as an event stream.
    pub fn streaming(&self) -> bool {
        self.sse_failures.load(Ordering::SeqCst) < SSE_TRIES
    }

    /// Beats, naming the jobs it runs with their lease tokens; answers the jobs whose leases it renewed and until
    /// when. Every beat of a boot carries a larger sequence than the one before, also after a lost one.
    pub fn beat(&self, free_slots: u32, telemetry: Value, held: &[(String, String)]) -> Result<BeatReply, LinkError> {
        let mut sequence = self.sequence.lock().unwrap_or_else(|p| p.into_inner());
        *sequence += 1;
        let held: Vec<Value> = held
            .iter()
            .map(|(job, token)| json!({"job_id": job, "lease_token": token}))
            .collect();
        let body = json!({"boot": self.boot, "sequence": *sequence, "free_slots": free_slots,
            "telemetry": telemetry, "held": held});
        let reply = self.transport.post(&self.path("beat"), &body)?;
        Ok(BeatReply {
            renewed: reply
                .get("renewed")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
            lease_until: reply.get("lease_until").and_then(Value::as_f64),
            slots: reply.get("slots").and_then(Value::as_bool) == Some(true),
            computer_use_check: reply
                .get(kordlet_types::link::COMPUTER_USE_CHECK_KEY)
                .and_then(Value::as_u64),
        })
    }

    /// SCREEN-GUARD-01: the owner's settings for this machine's screen, `{"idle_threshold_s", "lent", "lent_until"}`
    /// (`GET /api/v2/workers/<id>/screen`, for [`crate::governor::ScreenGuard::set_policy`]). `None` when the answer is
    /// not an object.
    pub fn screen_settings(&self) -> Result<Option<Value>, LinkError> {
        let reply = self.transport.get(&self.path("screen"), SCREEN_SETTINGS_TIMEOUT)?;
        Ok(Some(reply).filter(Value::is_object))
    }

    /// COMPUTER-USE-REQUEST-01: the computer-use routes of this worker's link ([`ComputerUseLink`]).
    pub fn computer_use(&self) -> ComputerUseLink {
        ComputerUseLink {
            transport: self.transport.clone(),
            worker_id: self.worker_id.clone(),
        }
    }

    /// COMPUTER-USE-REQUEST-01: settles the step `job_id`'s computer-use request ([`ComputerUseLink::settle`]).
    pub fn settle(&self, job_id: &str) -> Result<Value, LinkError> {
        self.computer_use().settle(job_id)
    }

    /// COMPUTER-USE-REQUEST-01: the apps and sites a session of the step declined ([`ComputerUseLink::notes`]).
    pub fn notes(&self, job_id: &str, notes: &[(String, String)]) -> Result<(), LinkError> {
        self.computer_use().notes(job_id, notes)
    }

    /// COMPUTER-USE-REQUEST-01: the owner's allow-list of apps for this machine ([`ComputerUseLink::allowed_apps`]).
    pub fn allowed_apps(&self) -> Result<Vec<String>, LinkError> {
        self.computer_use().allowed_apps()
    }

    /// The frames down after the last one seen, by long poll, waiting up to `wait` for the first. A `use_v1` frame
    /// ends link v2.
    pub fn poll(&self, wait: Duration) -> Result<Vec<DownFrame>, LinkError> {
        let path = format!(
            "{}?after={}&wait={}",
            self.path("link"),
            self.after.load(Ordering::SeqCst),
            wait.as_secs()
        );
        let reply = self.transport.get(&path, wait + Duration::from_secs(10))?;
        let frames: Vec<DownFrame> = reply
            .get("frames")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(DownFrame::from_json).collect())
            .unwrap_or_default();
        if let Some(last) = frames.iter().map(|f| f.id).max() {
            self.after.fetch_max(last, Ordering::SeqCst);
        }
        if frames.iter().any(|f| f.kind == "use_v1") {
            return Err(LinkError::UseV1);
        }
        Ok(frames)
    }

    /// Reads the down link for up to `wait` and hands every frame to `on` as it arrives (`on` answers whether to
    /// keep reading). The link is read as an event stream that resumes after the last frame seen; where no stream is
    /// served it is long-polled, which delivers the same frames in the same order.
    pub fn down(&self, wait: Duration, on: &mut dyn FnMut(DownFrame) -> bool) -> Result<(), LinkError> {
        if self.streaming() {
            let mut use_v1 = false;
            let mut got = false;
            let result = {
                let mut deliver = |frame: DownFrame| -> bool {
                    got = true;
                    self.after.fetch_max(frame.id, Ordering::SeqCst);
                    if frame.kind == "use_v1" {
                        use_v1 = true;
                        return false;
                    }
                    on(frame)
                };
                self.transport.stream(
                    &self.path("link"),
                    self.after.load(Ordering::SeqCst),
                    wait,
                    &mut deliver,
                )
            };
            if use_v1 {
                return Err(LinkError::UseV1);
            }
            match result {
                Ok(()) => {
                    self.sse_failures.store(0, Ordering::SeqCst);
                    return Ok(());
                }
                Err(e) if e.status == Some(404) => return Err(LinkError::UseV1),
                Err(e) if e.transient => {
                    if got {
                        self.sse_failures.store(0, Ordering::SeqCst);
                    } else {
                        self.sse_failures.fetch_add(1, Ordering::SeqCst);
                    }
                    return Err(LinkError::Transient(e.message));
                }
                // No event stream here (refused, another content type): long poll from now on.
                Err(_) => self.sse_failures.store(SSE_TRIES, Ordering::SeqCst),
            }
        }
        for frame in self.poll(wait.min(LONG_POLL))? {
            if !on(frame) {
                break;
            }
        }
        Ok(())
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

    /// Posts coalesced token deltas (`{"deltas": [...]}`, [`DeltaCoalescer`]): ephemeral, never spooled. The controller
    /// fans them out to the live view and writes nothing of them; a lost post is not sent again.
    pub fn post_deltas(&self, body: &Value) -> Result<(), LinkError> {
        self.transport
            .post_within(&self.path("deltas"), body, DELTAS_TIMEOUT)
            .map(|_| ())
            .map_err(LinkError::from)
    }

    /// Spools a journaled frame durably; it is sent by [`LinkClient::flush`] (or [`LinkClient::flush_v1`]).
    pub fn send(&self, kind: &str, body: Value) -> Result<SpoolFrame, LinkError> {
        self.spool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .append(kind, body)
            .map_err(|e| LinkError::Spool(e.to_string()))
    }

    fn pending_frames(&self) -> Result<Vec<SpoolFrame>, LinkError> {
        self.spool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending()
            .map_err(|e| LinkError::Spool(e.to_string()))
    }

    fn ack(&self, f: &SpoolFrame) -> Result<(), LinkError> {
        self.spool
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .ack(f.boot, f.sequence)
            .map_err(|e| LinkError::Spool(e.to_string()))
    }

    /// Sends the pending frames, in order, over the frames route and drops the acknowledged ones; answers them with
    /// the controller's answers. A transport failure leaves the rest pending for the next flush; the controller
    /// applies each (worker, boot, sequence) once, so a frame sent again is acknowledged and not applied twice.
    pub fn flush(&self) -> Result<Vec<Acked>, LinkError> {
        let _flushing = self.flushing.lock().unwrap_or_else(|p| p.into_inner());
        let pending = self.pending_frames()?;
        let batch = &pending[..pending.len().min(MAX_FRAMES)];
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let body = json!({"frames": batch.iter().map(SpoolFrame::to_json).collect::<Vec<_>>()});
        let reply = self.transport.post(&self.path("frames"), &body)?;
        let mut acked = Vec::new();
        for ack in reply.get("acks").and_then(Value::as_array).into_iter().flatten() {
            let Some(sequence) = ack.get("sequence").and_then(Value::as_u64) else {
                continue;
            };
            // Acknowledgements are answered in the order sent; match them to the frames by position and sequence.
            let Some(f) = batch.get(acked.len()).filter(|f| f.sequence == sequence) else {
                break;
            };
            self.ack(f)?;
            let ok = ack.get("ok").and_then(Value::as_bool).unwrap_or(true);
            acked.push(Acked {
                kind: f.kind.clone(),
                body: f.body.clone(),
                answer: ack.get("answer").cloned(),
                refused: (!ok).then_some(409),
            });
        }
        Ok(acked)
    }

    /// Sends the pending frames over the v1 routes, for a worker whose controller has no link v2 (or no longer has
    /// it, after a handback): each frame is the v1 request it carries, in spool order. A refusal (a 4xx) is v1's
    /// answer and drops the frame, as the v1 route would have; a transport failure or a 5xx stops the flush with the
    /// frame still pending, and is answered beside what was sent.
    pub fn flush_v1(&self, client: &V1Client) -> (Vec<Acked>, Option<ControllerError>) {
        let _flushing = self.flushing.lock().unwrap_or_else(|p| p.into_inner());
        let pending = match self.pending_frames() {
            Ok(p) => p,
            Err(_) => return (Vec::new(), Some(ControllerError::invalid())),
        };
        let mut acked = Vec::new();
        for f in pending {
            let result = match f.kind.as_str() {
                "complete" => client.complete(&f.body),
                "event" => client.event(&f.body),
                "transcript" => client.transcript(&f.body),
                _ => Err(ControllerError::rejected(400, "")),
            };
            let (answer, refused) = match result {
                Ok(answer) => (Some(answer), None),
                Err(e) if e.transient || e.status.is_none() => return (acked, Some(e)),
                Err(e) => {
                    tracing::warn!(status = e.status, kind = %f.kind, "the controller refused a spooled frame");
                    (None, e.status)
                }
            };
            if self.ack(&f).is_err() {
                return (acked, Some(ControllerError::invalid()));
            }
            acked.push(Acked {
                kind: f.kind,
                body: f.body,
                answer,
                refused,
            });
        }
        (acked, None)
    }

    /// Frames still waiting for an acknowledgement.
    pub fn pending(&self) -> usize {
        self.pending_frames().map(|p| p.len()).unwrap_or(0)
    }
}

/// Whether an offer received at `received_us` (on `Clock::continuous_us`) still stands at `now_us`: the controller
/// withdraws an offer not accepted within its `ttl_ms` (one second), so a later accept would only be refused.
pub fn offer_standing(received_us: u64, now_us: u64, data: &Value) -> bool {
    let ttl_ms = data
        .get("ttl_ms")
        .and_then(Value::as_u64)
        .unwrap_or(OFFER_TTL.as_millis() as u64);
    now_us.saturating_sub(received_us) < ttl_ms.saturating_mul(1000)
}

/// A link v2 controller for the tests of this crate: beats, offers, frames and the down link, behind a network that
/// loses requests and answers on a schedule.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicU64};

    use super::*;

    #[derive(Default)]
    pub struct FakeLink {
        /// Every request: path and body.
        pub log: Mutex<Vec<(String, Value)>>,
        /// The down frames, served after the id a client asks from.
        pub down: Mutex<Vec<DownFrame>>,
        /// Standing offers.
        pub offers: Mutex<Vec<String>>,
        /// Frames applied, by (boot, sequence): payload hash and how often they arrived.
        pub applied: Mutex<BTreeMap<(u64, u64), (String, u32)>>,
        /// The last beat taken.
        pub last_beat: Mutex<Option<(u64, u64)>>,
        /// Off: every route answers 404, as a controller without link v2.
        pub gone: AtomicBool,
        /// Serve the down link as an event stream, dropping it after this many frames.
        pub stream_drops_after: Option<usize>,
        /// Lose the request on every n-th post, the answer on every m-th.
        pub lose_request: u64,
        pub lose_answer: u64,
        pub posts: Mutex<u64>,
        /// Beat answers say the controller has `Slots` on.
        pub slots: AtomicBool,
        /// What `GET .../screen` answers of the owner's screen settings (SCREEN-GUARD-01); 404 when `None`.
        pub screen: Mutex<Option<Value>>,
        /// Beat answers carry the owner's pending computer-use "Check again" revision, when not 0.
        pub computer_use_check: AtomicU64,
        /// What `POST .../computer-use/settle` answers (COMPUTER-USE-REQUEST-01); 404 when `None`.
        pub settle: Mutex<Option<Value>>,
        /// What `GET .../apps` answers; 404 when `None`.
        pub apps: Mutex<Option<Value>>,
    }

    impl FakeLink {
        pub fn new() -> FakeLink {
            FakeLink::default()
        }

        pub fn queue(&self, kind: &str, data: Value) {
            let mut down = self.down.lock().unwrap();
            let id = down.len() as u64 + 1;
            if kind == "offer"
                && let Some(offer) = data.get("offer_id").and_then(Value::as_str)
            {
                self.offers.lock().unwrap().push(offer.to_string());
            }
            down.push(DownFrame {
                id,
                kind: kind.into(),
                data,
            });
        }

        pub fn bodies(&self, suffix: &str) -> Vec<Value> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter(|(p, _)| p.ends_with(suffix))
                .map(|(_, b)| b.clone())
                .collect()
        }

        fn after(&self, after: u64) -> Vec<DownFrame> {
            self.down
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f.id > after)
                .cloned()
                .collect()
        }

        fn frames(&self, body: &Value) -> Value {
            let mut applied = self.applied.lock().unwrap();
            let mut acks = Vec::new();
            for f in body["frames"].as_array().unwrap() {
                let key = (f["boot"].as_u64().unwrap(), f["sequence"].as_u64().unwrap());
                let hash = f["payload_sha256"].as_str().unwrap().to_string();
                assert_eq!(
                    hash,
                    crate::spool::payload_sha256(f["kind"].as_str().unwrap(), &f["body"]),
                    "the hash names the payload"
                );
                let entry = applied.entry(key).or_insert((hash.clone(), 0));
                assert_eq!(entry.0, hash, "a sequence never carries another payload");
                entry.1 += 1;
                let mut ack = json!({"sequence": key.1, "ok": true, "duplicate": entry.1 > 1});
                if f["kind"] == "transcript" {
                    ack["answer"] = json!({"ok": true});
                }
                acks.push(ack);
            }
            json!({"acks": acks})
        }

        /// Frames applied (each once, however often it arrived).
        pub fn applied_kinds(&self) -> usize {
            self.applied.lock().unwrap().len()
        }
    }

    impl LinkTransport for FakeLink {
        fn get(&self, path: &str, _: Duration) -> Result<Value, ControllerError> {
            self.log.lock().unwrap().push((path.to_string(), Value::Null));
            if self.gone.load(Ordering::SeqCst) {
                return Err(ControllerError::rejected(404, ""));
            }
            if path.ends_with("/apps") {
                return self
                    .apps
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| ControllerError::rejected(404, ""));
            }
            if path.ends_with("/screen") {
                return self
                    .screen
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| ControllerError::rejected(404, ""));
            }
            let after = path
                .split("after=")
                .nth(1)
                .and_then(|r| r.split('&').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let frames: Vec<Value> = self
                .after(after)
                .iter()
                .map(|f| json!({"id": f.id, "kind": f.kind, "data": f.data}))
                .collect();
            Ok(json!({ "frames": frames }))
        }

        fn post(&self, path: &str, body: &Value) -> Result<Value, ControllerError> {
            self.log.lock().unwrap().push((path.to_string(), body.clone()));
            if self.gone.load(Ordering::SeqCst) {
                return Err(ControllerError::rejected(404, ""));
            }
            let n = {
                let mut c = self.posts.lock().unwrap();
                *c += 1;
                *c
            };
            if self.lose_request > 0 && n % self.lose_request == 0 {
                return Err(ControllerError::transport());
            }
            let reply = if path.ends_with("/frames") {
                self.frames(body)
            } else if path.ends_with("/beat") {
                // A beat that goes back is refused, as `command::link` refuses it.
                let at = (body["boot"].as_u64().unwrap(), body["sequence"].as_u64().unwrap());
                let mut last = self.last_beat.lock().unwrap();
                if last.is_some_and(|l| at <= l) {
                    return Err(ControllerError::rejected(409, ""));
                }
                *last = Some(at);
                let renewed: Vec<Value> = body["held"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|h| h["job_id"].clone())
                    .collect();
                let mut answer = json!({"ok": true, "renewed": renewed, "lease_until": 2_000_000.0});
                if self.slots.load(Ordering::SeqCst) {
                    answer["slots"] = json!(true);
                }
                let asked = self.computer_use_check.load(Ordering::SeqCst);
                if asked != 0 {
                    answer[kordlet_types::link::COMPUTER_USE_CHECK_KEY] = json!(asked);
                }
                answer
            } else if path.ends_with("/computer-use/settle") {
                match self.settle.lock().unwrap().clone() {
                    Some(answer) => answer,
                    None => return Err(ControllerError::rejected(404, "")),
                }
            } else if path.ends_with("/accept") {
                let mut offers = self.offers.lock().unwrap();
                let offer = body["offer_id"].as_str().unwrap_or_default();
                match offers.iter().position(|o| o == offer) {
                    Some(i) => {
                        offers.remove(i);
                        json!({"ok": true})
                    }
                    None => return Err(ControllerError::rejected(410, "")),
                }
            } else {
                json!({"ok": true})
            };
            if self.lose_answer > 0 && n % self.lose_answer == 0 {
                return Err(ControllerError::transport());
            }
            Ok(reply)
        }

        fn stream(
            &self,
            path: &str,
            last_id: u64,
            _: Duration,
            on: &mut dyn FnMut(DownFrame) -> bool,
        ) -> Result<(), ControllerError> {
            self.log.lock().unwrap().push((format!("{path}#sse"), json!(last_id)));
            if self.gone.load(Ordering::SeqCst) {
                return Err(ControllerError::rejected(404, ""));
            }
            let Some(drop_after) = self.stream_drops_after else {
                return Err(ControllerError::rejected(406, ""));
            };
            for (n, frame) in self.after(last_id).into_iter().enumerate() {
                if n == drop_after {
                    return Err(ControllerError::transport());
                }
                if !on(frame) {
                    return Ok(());
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeLink;
    use super::*;

    #[test]
    fn no_journaled_frame_is_lost_or_applied_twice_across_drops_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink {
            lose_request: 3,
            lose_answer: 4,
            ..FakeLink::new()
        });
        let mut sent = 0;
        for boot in 1..=3u64 {
            // Each boot is a worker restart on the same spool.
            let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), boot).unwrap());
            for n in 0..10 {
                link.send("event", json!({"boot": boot, "n": n})).unwrap();
                sent += 1;
                let _ = link.flush();
            }
        }
        let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), 4).unwrap());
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
    fn frames_spooled_before_a_fallback_leave_over_the_v1_routes_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink::new());
        let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), 1).unwrap());
        link.send("event", json!({"job_id": "j1", "n": 1})).unwrap();
        assert_eq!(link.flush().unwrap().len(), 1);
        link.send("event", json!({"job_id": "j1", "n": 2})).unwrap();
        link.send("transcript", json!({"job_id": "j1", "entries": []})).unwrap();
        link.send("complete", json!({"job_id": "j1", "result": {"ok": true}}))
            .unwrap();
        // The controller handed back: link v2 is gone.
        net.gone.store(true, Ordering::SeqCst);
        assert_eq!(link.flush(), Err(LinkError::UseV1));
        let v1 = crate::v1_client::fake::FakeController::new();
        v1.answer("/transcript", Err(ControllerError::transport()));
        let client = V1Client::new(v1.clone(), "w1");
        let (acked, error) = link.flush_v1(&client);
        assert_eq!(acked.len(), 1, "the event went; the lost transcript stops the flush");
        assert!(error.is_some_and(|e| e.transient));
        v1.answer("/transcript", Ok(json!({"cancelled": true})));
        let (acked, error) = link.flush_v1(&client);
        assert_eq!(error, None);
        assert_eq!(
            acked[0].answer,
            Some(json!({"cancelled": true})),
            "the answer goes back to the job"
        );
        assert_eq!(link.pending(), 0);
        let order: Vec<String> = v1
            .paths()
            .iter()
            .map(|p| p.rsplit('/').next().unwrap().to_string())
            .collect();
        assert_eq!(order, ["events", "transcript", "transcript", "complete"]);
        assert_eq!(net.applied_kinds(), 1, "nothing reached both controllers");
    }

    // COMPUTER-USE-01: the owner's "Check again" revision travels only in the beat's answer; an answer without it, or
    // with something else, asks for nothing.
    #[test]
    fn a_beat_answer_carries_the_owners_computer_use_request_revision() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink::new());
        let boot = Spool::next_boot(dir.path(), 0).unwrap();
        let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), boot).unwrap());
        assert_eq!(link.beat(1, json!({}), &[]).unwrap().computer_use_check, None);
        net.computer_use_check.store(7, Ordering::SeqCst);
        assert_eq!(link.beat(1, json!({}), &[]).unwrap().computer_use_check, Some(7));
    }

    #[test]
    fn a_replayed_beat_sequence_is_refused_and_a_restart_never_replays_one() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink::new());
        let boot = Spool::next_boot(dir.path(), 0).unwrap();
        let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), boot).unwrap());
        let held = [("j1".to_string(), "tok".to_string())];
        let beat = link.beat(2, json!({}), &held).unwrap();
        assert_eq!(beat.renewed, ["j1"]);
        assert_eq!(beat.lease_until, Some(2_000_000.0));
        link.beat(2, json!({}), &held).unwrap();
        // The same body again, as a delayed or replayed request: refused.
        let replay = net.bodies("/beat")[0].clone();
        assert_eq!(
            net.post("/api/v2/workers/w1/beat", &replay).unwrap_err().status,
            Some(409)
        );
        // A lost beat leaves a gap; the next one still goes forward.
        let lossy = Arc::new(FakeLink {
            lose_request: 2,
            ..FakeLink::new()
        });
        let link2 = LinkClient::new("w2", lossy.clone(), Spool::open(dir.path(), boot).unwrap());
        assert!(link2.beat(1, json!({}), &[]).is_ok());
        assert!(link2.beat(1, json!({}), &[]).is_err());
        assert!(link2.beat(1, json!({}), &[]).is_ok());
        // A restart takes a later boot, so its first beat (sequence 1) is taken.
        let restarted = Spool::next_boot(dir.path(), 0).unwrap();
        assert!(restarted > boot);
        let again = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), restarted).unwrap());
        assert!(again.beat(2, json!({}), &[]).is_ok());
        assert!(link.beat(2, json!({}), &[]).is_err(), "the old boot is behind now");
    }

    #[test]
    fn the_long_poll_fallback_delivers_the_same_frames_as_the_stream_across_drops() {
        let read_all = |net: Arc<FakeLink>| -> (Vec<u64>, bool) {
            let dir = tempfile::tempdir().unwrap();
            let link = LinkClient::new("w1", net, Spool::open(dir.path(), 1).unwrap());
            let mut seen = Vec::new();
            for _ in 0..20 {
                let _ = link.down(Duration::from_secs(1), &mut |f| {
                    seen.push(f.id);
                    true
                });
            }
            (seen, link.streaming())
        };
        let frames = |net: &FakeLink| {
            for n in 0..10 {
                net.queue("steer", json!({"job_id": "j1", "n": n}));
            }
        };
        // An event stream that drops after every third frame resumes after the last one it delivered.
        let streamed = Arc::new(FakeLink {
            stream_drops_after: Some(3),
            ..FakeLink::new()
        });
        frames(&streamed);
        let (ids, streaming) = read_all(streamed.clone());
        assert_eq!(ids, (1..=10).collect::<Vec<u64>>(), "each frame once, in order");
        assert!(streaming, "a stream that delivers is kept");
        assert!(
            streamed
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|(p, last)| p.ends_with("#sse") && last == &json!(6))
        );
        // A controller (or proxy) without event streams gets the long poll, and the same frames.
        let polled = Arc::new(FakeLink::new());
        frames(&polled);
        let (ids, streaming) = read_all(polled.clone());
        assert_eq!(ids, (1..=10).collect::<Vec<u64>>());
        assert!(!streaming);
        // `use_v1` ends link v2 on either path.
        polled.queue("use_v1", Value::Null);
        let dir = tempfile::tempdir().unwrap();
        let link = LinkClient::new("w1", polled, Spool::open(dir.path(), 1).unwrap()).long_poll_only();
        assert_eq!(link.down(Duration::from_secs(1), &mut |_| true), Err(LinkError::UseV1));
    }

    #[test]
    fn an_offer_not_accepted_within_one_second_is_withdrawn() {
        let offer = json!({"offer_id": "offer-1", "ttl_ms": 1000});
        assert!(offer_standing(5_000_000, 5_900_000, &offer));
        assert!(
            !offer_standing(5_000_000, 6_000_000, &offer),
            "a second later it is withdrawn"
        );
        assert!(
            !offer_standing(5_000_000, 6_100_000, &json!({})),
            "one second when the offer does not say"
        );
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink::new());
        net.queue("offer", offer);
        let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), 1).unwrap());
        let frames = link.poll(Duration::from_secs(1)).unwrap();
        assert_eq!(frames[0].kind, "offer");
        assert!(link.accept("offer-1").unwrap());
        assert!(!link.accept("offer-1").unwrap(), "an offer is taken once");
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
        // Bounded: a long run of one item is split into deltas of it in order, and what does not fit is dropped.
        let chunk = "x".repeat(MAX_DELTA_TEXT / 2 + 1);
        c.push("s1", "i1", &chunk, 0);
        c.push("s1", "i1", &chunk, 1);
        let body = c.take_due(COALESCE.as_micros() as u64).unwrap();
        assert_eq!(
            body["deltas"].as_array().map(Vec::len),
            Some(2),
            "split, not merged past the bound"
        );
        c.push("s1", "i1", &"y".repeat(MAX_DELTA_TEXT + 1), 0);
        assert_eq!((c.dropped, c.take_due(u64::MAX)), (1, None));
        for n in 0..MAX_PENDING_DELTAS + 3 {
            c.push("s1", &format!("i{n}"), "z", 0);
        }
        assert_eq!(c.dropped, 4);
        let body = c.take_due(u64::MAX).unwrap();
        assert_eq!(body["deltas"].as_array().map(Vec::len), Some(MAX_PENDING_DELTAS));
    }

    #[test]
    fn a_controller_without_link_v2_sends_the_worker_back_to_v1() {
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink::new());
        net.gone.store(true, Ordering::SeqCst);
        let link = LinkClient::new("w1", net, Spool::open(dir.path(), 1).unwrap());
        assert_eq!(link.beat(1, json!({}), &[]), Err(LinkError::UseV1));
        assert_eq!(link.poll(Duration::from_secs(1)), Err(LinkError::UseV1));
        assert_eq!(link.down(Duration::from_secs(1), &mut |_| true), Err(LinkError::UseV1));
        assert_eq!(link.accept("offer-1"), Err(LinkError::UseV1));
    }

    // COMPUTER-USE-REQUEST-01: the worker settles a step's request, posts what its session declined and reads the
    // machine's allow-list on its own routes; a controller without them answers 404, which the job host reads as no
    // answer.
    #[test]
    fn the_computer_use_routes_settle_note_and_read_the_allow_list() {
        use crate::execute::agent::ComputerUseSettle;
        let dir = tempfile::tempdir().unwrap();
        let net = Arc::new(FakeLink::new());
        let link = LinkClient::new("w1", net.clone(), Spool::open(dir.path(), 1).unwrap());
        assert!(link.settle("job-1").is_err(), "no route yet");
        assert!(link.allowed_apps().is_err());
        let answer = json!({"status": "waiting", "request": {"level": "desktop", "apps": ["Safari"], "sites": []},
            "apps": [{"app": "Safari", "state": "pending", "approval_id": "ap-1"}], "allow_list": []});
        *net.settle.lock().unwrap() = Some(answer.clone());
        assert_eq!(link.settle("job-1").unwrap(), answer);
        assert_eq!(
            net.bodies("/api/v2/workers/w1/computer-use/settle"),
            [json!({"job_id": "job-1"}), json!({"job_id": "job-1"})]
        );
        let seam = link.computer_use();
        seam.note(
            "job-1",
            &[
                ("site".into(), "https://evil.test".into()),
                ("app".into(), "Mail".into()),
            ],
        )
        .unwrap();
        assert_eq!(
            net.bodies("/api/v2/workers/w1/computer-use/notes"),
            [
                json!({"job_id": "job-1", "notes": [{"kind": "site", "name": "https://evil.test"},
                {"kind": "app", "name": "Mail"}]})
            ]
        );
        assert_eq!(ComputerUseSettle::settle(&seam, "job-2").unwrap()["status"], "waiting");
        *net.apps.lock().unwrap() = Some(json!({"apps": ["Safari", "com.apple.Notes", 3, "/bin/sh", ""]}));
        assert_eq!(link.allowed_apps().unwrap(), ["Safari", "com.apple.Notes"]);
        assert!(
            net.log
                .lock()
                .unwrap()
                .iter()
                .any(|(p, _)| p == "/api/v2/workers/w1/apps")
        );
    }
}
