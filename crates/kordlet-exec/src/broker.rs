//! The credential broker (`ARCHITECTURE.md` 5.4, P5-04). This file is a frozen safety surface (`frozen.d/`).
//!
//! The broker runs in the `fx` custody process, never as a child of a session. The controller releases a metered key
//! for one session as a `KeyLease`; the broker holds it in memory only, injects it into the session's requests,
//! enforces the lease's model allowlist and spend cap, records usage and rate-limit headers, and drops the key when
//! the session ends. Each session reaches the broker through its own socket in its private directory, served only to
//! a peer inside that session's process tree ([`serve_session`]); no loopback TCP port is opened. Nothing reusable
//! reaches a session: the key is never in an environment, an argv or a file, and [`child_env`] strips key-shaped
//! variables from every environment the broker hands out. In v2.0 the broker serves API-loop sessions only.
//!
//! The spend cap binds whatever the provider reports. A lease carries the model's [`Price`], and a lease without one
//! is refused: a turn is never counted as free. Before a turn is sent its worst case (every byte of its body a token,
//! plus [`INPUT_OVERHEAD_TOKENS`], and the whole of its capped `max_tokens` written) is reserved under the broker's
//! lock, so turns in flight at the same time cannot overshoot the cap together; after it, the reservation is settled
//! at what the turn cost: the provider's reported cost or its reported tokens at the lease's price, whichever is more
//! (`kordlet_eval::budget::turn_cost`'s rule). A turn the provider may have charged without saying what it used (a
//! timeout, a status other than success, an answer without usage) is counted at its reservation. A turn's body is
//! sent only with the fields its wire's allowlist names ([`OPENAI_FIELDS`], [`ANTHROPIC_FIELDS`]): a field that could
//! route to another model or multiply the output (`models`, `route`, `n`, `stream`, ...) is refused.
//!
//! [`Broker`] is the session state: pure, so the rules are tested apart from the socket.

use std::collections::BTreeMap;

/// A provider key, held in memory only: never printed, zeroed when dropped.
pub struct SecretKey(Vec<u8>);

impl SecretKey {
    pub fn new(key: &str) -> SecretKey {
        SecretKey(key.as_bytes().to_vec())
    }

    /// The key for one request header, borrowed for as long as the request is built.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretKey([redacted])")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

/// What a leased model costs, in dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub usd_per_mtok_in: f64,
    pub usd_per_mtok_out: f64,
}

impl Price {
    /// Both rates finite and above zero: a price of zero would count tokens as free.
    fn valid(&self) -> bool {
        [self.usd_per_mtok_in, self.usd_per_mtok_out]
            .iter()
            .all(|r| r.is_finite() && *r > 0.0)
    }

    /// What `input` and `output` tokens cost.
    pub fn of(&self, input: u64, output: u64) -> f64 {
        input as f64 * self.usd_per_mtok_in / 1e6 + output as f64 * self.usd_per_mtok_out / 1e6
    }
}

/// A key released for one session.
#[derive(Debug)]
pub struct KeyLease {
    pub session_id: String,
    /// The provider the key is for: only that provider's service carries the session's turns.
    pub provider: String,
    pub key: SecretKey,
    /// The models the session may call.
    pub models: Vec<String>,
    pub spend_cap_usd: f64,
    /// What the leased models cost; a lease without a price is refused.
    pub price: Option<Price>,
    /// The custody slot the key came from.
    pub slot: String,
    /// The key is lent until then (microseconds since the epoch): no turn is sent after it.
    pub expires_at_us: i64,
}

/// What a session used: the provider's counters, and its spend as the broker counts it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionUsage {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    /// The last rate-limit headers seen.
    pub rate_limit: Vec<(String, String)>,
}

/// Why the broker refused a lease or a request.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum BrokerRefusal {
    #[error("no key is leased for this session")]
    NoLease,
    #[error("the lease names no price for its models, so its turns cannot be counted")]
    NoPrice,
    #[error("the lease's spend cap is not a number of dollars")]
    BadCap,
    #[error("the session's key is for another provider")]
    Provider,
    #[error("the session's key lease has expired")]
    Expired,
    #[error("the session may not call model `{0}`")]
    Model(String),
    #[error("the session's spend cap of ${cap:.2} is reached (${spent:.2} spent or reserved, ${asked:.2} more asked)")]
    SpendCap { cap: f64, spent: f64, asked: f64 },
}

/// The worst case of one turn, reserved against the cap until the turn is settled.
#[derive(Debug, PartialEq)]
#[must_use = "a reservation is settled once the turn is over"]
pub struct Reservation {
    usd: f64,
}

impl Reservation {
    /// The reserved dollars.
    pub fn usd(&self) -> f64 {
        self.usd
    }
}

/// How a reserved turn ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The provider answered and reported what the turn used.
    Used {
        input_tokens: u64,
        output_tokens: u64,
        /// The provider's own cost, when it says.
        reported_usd: Option<f64>,
        headers: Vec<(String, String)>,
    },
    /// The provider may have charged without saying what: counted at the reservation.
    MaybeCharged,
    /// Nothing reached the provider.
    NotSent,
}

#[derive(Debug)]
struct Session {
    lease: KeyLease,
    usage: SessionUsage,
    reserved_usd: f64,
}

/// The broker's sessions.
#[derive(Debug, Default)]
pub struct Broker {
    sessions: BTreeMap<String, Session>,
}

impl Broker {
    pub fn new() -> Broker {
        Broker::default()
    }

    /// Takes a lease: refused without a price or with a cap that is not a number of dollars. A second lease for the
    /// same session replaces the first key (dropping it) but keeps what the session already used and reserved, and its
    /// cap never rises above the first lease's: a re-lease is not a fresh budget.
    pub fn lease(&mut self, mut lease: KeyLease) -> Result<(), BrokerRefusal> {
        if !lease.price.is_some_and(|p| p.valid()) {
            return Err(BrokerRefusal::NoPrice);
        }
        if !lease.spend_cap_usd.is_finite() || lease.spend_cap_usd < 0.0 {
            return Err(BrokerRefusal::BadCap);
        }
        let (usage, reserved_usd) = match self.sessions.remove(&lease.session_id) {
            Some(prev) => {
                lease.spend_cap_usd = lease.spend_cap_usd.min(prev.lease.spend_cap_usd);
                (prev.usage, prev.reserved_usd)
            }
            None => (SessionUsage::default(), 0.0),
        };
        self.sessions.insert(
            lease.session_id.clone(),
            Session {
                lease,
                usage,
                reserved_usd,
            },
        );
        Ok(())
    }

    /// The provider a session's key is for.
    pub fn provider_of(&self, session: &str) -> Option<&str> {
        self.sessions.get(session).map(|s| s.lease.provider.as_str())
    }

    /// Reserves the worst case of one turn of `session` to `model` at `provider` (at most `input_tokens` read and
    /// `output_tokens` written) at `now_us` and answers the key for its request: refused once the lease has expired,
    /// when the key is for another provider, the model is not on the allowlist, or what is spent and reserved with
    /// this worst case passes the cap.
    pub fn reserve(
        &mut self,
        session: &str,
        provider: &str,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        now_us: i64,
    ) -> Result<(Reservation, &SecretKey), BrokerRefusal> {
        let s = self.sessions.get_mut(session).ok_or(BrokerRefusal::NoLease)?;
        if now_us >= s.lease.expires_at_us {
            return Err(BrokerRefusal::Expired);
        }
        if s.lease.provider != provider {
            return Err(BrokerRefusal::Provider);
        }
        if !s.lease.models.iter().any(|m| m == model) {
            return Err(BrokerRefusal::Model(model.to_string()));
        }
        let price = s.lease.price.ok_or(BrokerRefusal::NoPrice)?;
        let worst = price.of(input_tokens, output_tokens);
        let committed = s.usage.cost_usd + s.reserved_usd;
        if !worst.is_finite() || committed + worst > s.lease.spend_cap_usd {
            return Err(BrokerRefusal::SpendCap {
                cap: s.lease.spend_cap_usd,
                spent: committed,
                asked: worst,
            });
        }
        s.reserved_usd += worst;
        Ok((Reservation { usd: worst }, &s.lease.key))
    }

    /// Settles a reserved turn: the reservation is given back and the turn counted at what it cost (the reported cost
    /// or the reported tokens at the lease's price, whichever is more), at the reservation when the provider may have
    /// charged without saying, and at nothing when nothing was sent. A session ended meanwhile counted the reservation
    /// when it ended.
    pub fn settle(&mut self, session: &str, reservation: Reservation, outcome: Outcome) {
        let Some(s) = self.sessions.get_mut(session) else {
            return;
        };
        s.reserved_usd = (s.reserved_usd - reservation.usd).max(0.0);
        let cost = match outcome {
            Outcome::Used {
                input_tokens,
                output_tokens,
                reported_usd,
                headers,
            } => {
                s.usage.requests += 1;
                s.usage.input_tokens += input_tokens;
                s.usage.output_tokens += output_tokens;
                let rate: Vec<(String, String)> = headers
                    .into_iter()
                    .filter(|(k, _)| k.to_ascii_lowercase().contains("ratelimit"))
                    .collect();
                if !rate.is_empty() {
                    s.usage.rate_limit = rate;
                }
                let reported = reported_usd.filter(|c| c.is_finite() && *c >= 0.0).unwrap_or(0.0);
                let priced = s
                    .lease
                    .price
                    .map_or(reservation.usd, |p| p.of(input_tokens, output_tokens));
                reported.max(priced)
            }
            Outcome::MaybeCharged => {
                s.usage.requests += 1;
                reservation.usd
            }
            Outcome::NotSent => 0.0,
        };
        s.usage.cost_usd += if cost.is_finite() { cost.max(0.0) } else { f64::INFINITY };
    }

    /// Ends a session: its key is dropped (and zeroed) and its usage answered for the controller, any turn still in
    /// flight counted at its reservation.
    pub fn end(&mut self, session: &str) -> Option<SessionUsage> {
        self.sessions.remove(session).map(|s| {
            let mut usage = s.usage;
            usage.cost_usd += s.reserved_usd;
            usage
        })
    }

    /// What a session used so far, a turn in flight counted at its reservation; `None` for a session without a lease.
    pub fn usage(&self, session: &str) -> Option<SessionUsage> {
        self.sessions.get(session).map(|s| {
            let mut usage = s.usage.clone();
            usage.cost_usd += s.reserved_usd;
            usage
        })
    }

    /// Sessions holding a key now.
    pub fn active(&self) -> usize {
        self.sessions.len()
    }
}

/// A session's usage as the broker answers it to a relay: `{"requests", "input_tokens", "output_tokens", "cost_usd"}`.
pub fn usage_json(usage: &SessionUsage) -> serde_json::Value {
    serde_json::json!({"requests": usage.requests, "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens, "cost_usd": usage.cost_usd})
}

/// Tokens a provider may count beyond a body's bytes (the tool-use preamble a provider adds to the prompt): with them,
/// a body's byte count bounds what its input can cost.
pub const INPUT_OVERHEAD_TOKENS: u64 = 4096;

/// The fields an OpenAI-wire turn may send. Anything else is refused: OpenRouter's `models` and `route` would reach
/// models off the allowlist, `n` would multiply the output, and `stream` would leave the answer's usage uncounted.
pub const OPENAI_FIELDS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "max_tokens",
    "temperature",
    "top_p",
    "stop",
];

/// The fields an Anthropic-wire turn may send. Anything else is refused.
pub const ANTHROPIC_FIELDS: &[&str] = &[
    "model",
    "system",
    "messages",
    "tools",
    "tool_choice",
    "max_tokens",
    "temperature",
    "top_p",
    "top_k",
    "stop_sequences",
];

/// The body the broker sends for a session's turn: only the wire's allowed fields, a model named, and `max_tokens`
/// at most `cap` (the provider's output limit per turn; `cap` when the session names none). Answers the body and its
/// `max_tokens`.
pub fn outgoing_body(
    wire: crate::apiloop::transport::Wire,
    body: &serde_json::Value,
    cap: u32,
) -> Result<(serde_json::Value, u32), String> {
    let fields = match wire {
        crate::apiloop::transport::Wire::OpenAi => OPENAI_FIELDS,
        crate::apiloop::transport::Wire::Anthropic => ANTHROPIC_FIELDS,
    };
    let object = body.as_object().ok_or("the turn has no body")?;
    if object.contains_key("stream") {
        return Err("a streamed turn is refused: its usage could not be counted".into());
    }
    if let Some(field) = object.keys().find(|k| !fields.contains(&k.as_str())) {
        return Err(format!(
            "the turn's body has a field the broker does not send: `{field}`"
        ));
    }
    if !object.get("model").is_some_and(serde_json::Value::is_string) {
        return Err("the turn names no model".into());
    }
    let max_tokens = match object.get("max_tokens") {
        None => cap,
        Some(v) => {
            let asked = v
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("the turn's max_tokens is not a positive number")?;
            asked.min(u64::from(cap)) as u32
        }
    };
    let mut out = object.clone();
    out.insert("max_tokens".into(), serde_json::Value::from(max_tokens));
    Ok((serde_json::Value::Object(out), max_tokens))
}

/// Why the controller issued no key lease.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LeaseRefusal {
    /// Custody is not isolated from the agents on this host: the controller holds no metered key there.
    #[error("custody is shared with the agents on this host: no metered key is leased")]
    SharedCustody,
    /// The custody store has no usable key in the slot.
    #[error("the custody store has no key for this provider")]
    NoKey,
    /// The request names no price for its models: the broker could not count the session's turns.
    #[error("the lease names no price for its models")]
    NoPrice,
}

/// What a lease is for: the session, the provider, the models it may call, its spend cap and the models' price.
#[derive(Debug, Clone, PartialEq)]
pub struct LeaseRequest {
    pub session_id: String,
    pub provider: String,
    pub models: Vec<String>,
    pub spend_cap_usd: f64,
    pub price: Option<Price>,
    /// Until when the key is lent (microseconds since the epoch).
    pub expires_at_us: i64,
}

/// The controller's side of a key lease: the provider key comes from the custody store's `slot` and from nowhere else,
/// and only while custody is isolated (`kordlet_secrets::custody`): with `shared_user` the store is not even read, nor
/// for a request without a price.
pub fn issue_lease(
    isolation: kordlet_secrets::custody::CustodyIsolation,
    store: &dyn kordlet_secrets::SecretStore,
    grant: &kordlet_net::LiveGrant,
    slot: &kordlet_secrets::Slot,
    request: LeaseRequest,
) -> Result<KeyLease, LeaseRefusal> {
    if isolation != kordlet_secrets::custody::CustodyIsolation::Isolated {
        return Err(LeaseRefusal::SharedCustody);
    }
    if !request.price.is_some_and(|p| p.valid()) {
        return Err(LeaseRefusal::NoPrice);
    }
    let secret = store.read(grant, slot).map_err(|_| LeaseRefusal::NoKey)?;
    let key = secret
        .expose_str()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or(LeaseRefusal::NoKey)?;
    Ok(KeyLease {
        session_id: request.session_id,
        provider: request.provider,
        key: SecretKey::new(key),
        models: request.models,
        spend_cap_usd: request.spend_cap_usd,
        price: request.price,
        slot: slot.as_str().to_string(),
        expires_at_us: request.expires_at_us,
    })
}

#[derive(serde::Serialize)]
struct TermsOut<'a> {
    session_id: &'a str,
    provider: &'a str,
    models: &'a [String],
    spend_cap_usd: f64,
    usd_per_mtok_in: f64,
    usd_per_mtok_out: f64,
    slot: &'a str,
    expires_at_us: i64,
    key: &'a str,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TermsIn {
    session_id: String,
    provider: String,
    models: Vec<String>,
    spend_cap_usd: f64,
    usd_per_mtok_in: f64,
    usd_per_mtok_out: f64,
    slot: String,
    expires_at_us: i64,
    key: String,
}

/// A lease's terms (its slot and expiry among them, so the slot is bound to the provider inside the seal) and key as
/// the plaintext the controller seals for `fx` ([`seal_for_fx`]); `None` for a lease
/// without a price or whose key is not text. The plaintext is zeroed when dropped.
pub fn lease_terms(lease: &KeyLease) -> Option<kordlet_secrets::Secret> {
    let price = lease.price?;
    let terms = TermsOut {
        session_id: &lease.session_id,
        provider: &lease.provider,
        models: &lease.models,
        spend_cap_usd: lease.spend_cap_usd,
        usd_per_mtok_in: price.usd_per_mtok_in,
        usd_per_mtok_out: price.usd_per_mtok_out,
        slot: &lease.slot,
        expires_at_us: lease.expires_at_us,
        key: std::str::from_utf8(lease.key.expose()).ok()?,
    };
    // JSON writes a byte as at most six: the buffer is sized for the worst case, so it is never reallocated (which
    // would leave a copy of the key behind), and the key is written into it once.
    let strings = lease.session_id.len()
        + lease.provider.len()
        + lease.slot.len()
        + lease.models.iter().map(|m| m.len() + 3).sum::<usize>()
        + lease.key.expose().len();
    let mut out = zeroize::Zeroizing::new(Vec::with_capacity(strings * 6 + 512));
    serde_json::to_writer(&mut *out, &terms).ok()?;
    Some(kordlet_secrets::Secret::from_bytes(std::mem::take(&mut *out)))
}

/// The lease an opened plaintext carries, or why it is not one. The key moves into the lease without a copy.
pub fn lease_from_terms(terms: &kordlet_secrets::Secret) -> Result<KeyLease, String> {
    let t: TermsIn =
        serde_json::from_slice(terms.expose()).map_err(|_| "the lease's terms cannot be read".to_string())?;
    Ok(KeyLease {
        session_id: t.session_id,
        provider: t.provider,
        key: SecretKey(t.key.into_bytes()),
        models: t.models,
        spend_cap_usd: t.spend_cap_usd,
        price: Some(Price {
            usd_per_mtok_in: t.usd_per_mtok_in,
            usd_per_mtok_out: t.usd_per_mtok_out,
        }),
        slot: t.slot,
        expires_at_us: t.expires_at_us,
    })
}

/// The broker session of an attempt in the custody process: a name derived from the attempt alone, so the
/// controller's relay of the attempt's turns (`crate::apiloop::transport::FxTurns`) and whatever opened the session
/// name the same one without telling each other.
pub fn session_for(attempt: &kordlet_types::link::AttemptRef) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(format!("{}\0{}", attempt.step_id, attempt.attempt));
    format!("r-{}", &hex::encode(digest)[..32])
}

/// The controller's link frame of `lease` for one attempt: its key and terms sealed to `fx`'s key `to`
/// (`kordlet_secrets::seal`), bound to the attempt, the slot the key came from and the expiry, so the worker that
/// relays it reads nothing and changes nothing.
pub fn seal_for_fx(
    lease: &KeyLease,
    to: &kordlet_secrets::seal::SealKey,
    attempt: kordlet_types::link::AttemptRef,
    entropy: &mut dyn kordlet_types::Entropy,
) -> Result<kordlet_types::link::KeyLease, String> {
    let terms = lease_terms(lease).ok_or("the lease has no price or its key is not text")?;
    kordlet_secrets::seal::seal_lease(to, attempt, &lease.slot, lease.expires_at_us, terms.expose(), entropy)
        .map_err(|e| e.to_string())
}

/// One session's model turns, carried by the broker: the session sends a turn's body without any credential over its
/// own socket ([`crate::apiloop::transport::BrokeredModel`]), and the broker checks it against the session's lease
/// (the provider, the model on its allowlist, the fields its wire allows, the turn's worst case within the cap),
/// attaches the key in the wire's header for as long as the request is built, sends it to the provider, settles what
/// the turn cost, and answers the provider's JSON. The key is never in an answer, an error or a log line.
pub struct TurnService {
    broker: std::sync::Arc<std::sync::Mutex<Broker>>,
    session: String,
    provider: crate::apiloop::transport::HttpModel,
}

impl TurnService {
    /// The service of `session`, sending to `provider` (its address, wire and bounds; its `key_file` is not read: the
    /// key comes from the lease). Refused when the session has no lease, or its lease is for another provider.
    pub fn new(
        broker: std::sync::Arc<std::sync::Mutex<Broker>>,
        session: &str,
        provider: crate::apiloop::transport::HttpModel,
    ) -> Result<TurnService, BrokerRefusal> {
        {
            let b = broker.lock().unwrap_or_else(|p| p.into_inner());
            match b.provider_of(session) {
                None => return Err(BrokerRefusal::NoLease),
                Some(p) if p != provider.provider().id => return Err(BrokerRefusal::Provider),
                Some(_) => {}
            }
        }
        Ok(TurnService {
            broker,
            session: session.to_string(),
            provider,
        })
    }

    /// What the session used so far.
    pub fn usage(&self) -> Option<SessionUsage> {
        self.broker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .usage(&self.session)
    }

    /// Answers one turn request `{"session", "body"}`: `{"ok": true, "response": <the provider's JSON>}`, or
    /// `{"ok": false, "error": <why>}`. A request for another session than the one this socket serves is refused.
    pub fn handle(&self, req: &serde_json::Value) -> serde_json::Value {
        match self.turn(req) {
            Ok(response) => serde_json::json!({"ok": true, "response": response}),
            Err(error) => serde_json::json!({"ok": false, "error": error}),
        }
    }

    fn turn(&self, req: &serde_json::Value) -> Result<serde_json::Value, String> {
        if req.get("session").and_then(serde_json::Value::as_str) != Some(self.session.as_str()) {
            return Err("this socket serves another session".into());
        }
        let settings = self.provider.provider();
        let (body, max_tokens) = outgoing_body(
            settings.wire,
            req.get("body").unwrap_or(&serde_json::Value::Null),
            settings.max_tokens,
        )?;
        let model = body
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let bytes = serde_json::to_vec(&body).map_err(|_| "the turn cannot be written".to_string())?;
        let input_worst = bytes.len() as u64 + INPUT_OVERHEAD_TOKENS;
        let (reservation, request) = {
            let mut broker = self.broker.lock().unwrap_or_else(|p| p.into_inner());
            let (reservation, key) = broker
                .reserve(
                    &self.session,
                    &settings.id,
                    model,
                    input_worst,
                    u64::from(max_tokens),
                    kordlet_proc::clock::wall_us().0,
                )
                .map_err(|refusal| refusal.to_string())?;
            let built = std::str::from_utf8(key.expose())
                .map_err(|_| "the leased key is not text".to_string())
                .and_then(|key| self.provider.request_with_key(&body, Some(key)));
            match built {
                Ok(request) => (reservation, request),
                Err(e) => {
                    broker.settle(&self.session, reservation, Outcome::NotSent);
                    return Err(e);
                }
            }
        };
        let sent = self.provider.send_charged(request);
        let outcome = match &sent {
            Err(failure) if failure.maybe_charged => Outcome::MaybeCharged,
            Err(_) => Outcome::NotSent,
            Ok(response) => match crate::apiloop::transport::usage_of(settings.wire, response) {
                Some(u) if u.input_tokens > 0 || u.output_tokens > 0 || u.cost_usd.is_some() => Outcome::Used {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    reported_usd: u.cost_usd,
                    headers: Vec::new(),
                },
                _ => Outcome::MaybeCharged,
            },
        };
        self.broker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .settle(&self.session, reservation, outcome);
        sent.map_err(|f| f.message)
    }
}

/// Serves one session's turns on `listener` (the socket in the session's private directory) until the listener's
/// stopper is used, to processes of user `uid` (the worker's; `fx` may run as another user) inside the session's
/// process tree rooted at `session_root` only: a connection from anywhere else is closed before its request is read.
pub fn serve_session(
    listener: kordlet_net::ipc::LocalListener,
    uid: u32,
    session_root: kordlet_proc::tree::ProcIdentity,
    service: TurnService,
) {
    kordlet_net::ipc::serve(
        listener,
        kordlet_net::ipc::PeerRule::tree_of(uid, session_root),
        move |_peer: &kordlet_proc::PeerCred, req: serde_json::Value| service.handle(&req),
    );
}

/// Whether an environment variable looks like it carries a credential.
pub fn key_shaped(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "AUTH"]
        .iter()
        .any(|w| n.contains(w))
}

/// The environment a session's child gets: the base without any key-shaped variable. The broker's key never enters
/// an environment.
pub fn child_env(base: &[(String, String)]) -> Vec<(String, String)> {
    base.iter().filter(|(k, _)| !key_shaped(k)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "sk-canary-0123456789";

    /// $1 per million input tokens, $5 per million output tokens.
    const PRICE: Price = Price {
        usd_per_mtok_in: 1.0,
        usd_per_mtok_out: 5.0,
    };

    /// The tests' clock: every lease is good for an hour after it.
    const NOW: i64 = 1_700_000_000_000_000;

    fn lease() -> KeyLease {
        KeyLease {
            slot: "metered/anthropic".into(),
            expires_at_us: NOW + 3_600_000_000,
            session_id: "sess-1".into(),
            provider: "anthropic".into(),
            key: SecretKey::new(CANARY),
            models: vec!["model-a".into()],
            spend_cap_usd: 1.0,
            price: Some(PRICE),
        }
    }

    fn used(input_tokens: u64, output_tokens: u64, reported_usd: Option<f64>) -> Outcome {
        Outcome::Used {
            input_tokens,
            output_tokens,
            reported_usd,
            headers: Vec::new(),
        }
    }

    // A lease without a price (or with a price of zero, or a cap that is not a number) is refused: its turns could not
    // be counted. A turn is counted at its reported cost or its reported tokens at the lease's price, whichever is
    // more, so a provider that reports no cost (the Anthropic and OpenAI APIs) still spends the cap.
    #[test]
    fn another_model_and_a_spent_cap_are_refused_and_usage_is_exact() {
        let mut b = Broker::new();
        assert_eq!(
            b.reserve("sess-1", "anthropic", "model-a", 0, 0, NOW).unwrap_err(),
            BrokerRefusal::NoLease
        );
        for refused in [
            KeyLease { price: None, ..lease() },
            KeyLease {
                price: Some(Price {
                    usd_per_mtok_in: 0.0,
                    ..PRICE
                }),
                ..lease()
            },
        ] {
            assert_eq!(b.lease(refused), Err(BrokerRefusal::NoPrice));
        }
        assert_eq!(
            b.lease(KeyLease {
                spend_cap_usd: f64::NAN,
                ..lease()
            }),
            Err(BrokerRefusal::BadCap)
        );
        assert_eq!(b.active(), 0);
        b.lease(lease()).unwrap();
        let (r, key) = b.reserve("sess-1", "anthropic", "model-a", 0, 0, NOW).unwrap();
        assert_eq!(key.expose(), CANARY.as_bytes());
        b.settle("sess-1", r, Outcome::NotSent);
        assert_eq!(
            b.reserve("sess-1", "openrouter", "model-a", 0, 0, NOW).unwrap_err(),
            BrokerRefusal::Provider
        );
        assert_eq!(
            b.reserve("sess-1", "anthropic", "model-b", 0, 0, NOW).unwrap_err(),
            BrokerRefusal::Model("model-b".into())
        );
        // Reported $0.60 is more than 100k + 20k tokens at the price ($0.20): $0.60 counts.
        let (r, _) = b
            .reserve("sess-1", "anthropic", "model-a", 100_000, 20_000, NOW)
            .unwrap();
        b.settle(
            "sess-1",
            r,
            Outcome::Used {
                input_tokens: 100_000,
                output_tokens: 20_000,
                reported_usd: Some(0.6),
                headers: vec![("anthropic-ratelimit-requests-remaining".into(), "49".into())],
            },
        );
        // No reported cost: 50k + 10k tokens at the price, $0.10, never $0.
        let (r, _) = b
            .reserve("sess-1", "anthropic", "model-a", 50_000, 10_000, NOW)
            .unwrap();
        b.settle("sess-1", r, used(50_000, 10_000, None));
        assert!(matches!(
            b.reserve("sess-1", "anthropic", "model-a", 400_000, 0, NOW),
            Err(BrokerRefusal::SpendCap { .. })
        ));
        // A re-lease keeps the spend and cannot raise the cap.
        b.lease(KeyLease {
            spend_cap_usd: 50.0,
            ..lease()
        })
        .unwrap();
        assert!(matches!(
            b.reserve("sess-1", "anthropic", "model-a", 400_000, 0, NOW),
            Err(BrokerRefusal::SpendCap { .. })
        ));
        let usage = b.end("sess-1").unwrap();
        assert_eq!(
            (usage.requests, usage.input_tokens, usage.output_tokens),
            (2, 150_000, 30_000)
        );
        assert!((usage.cost_usd - 0.7).abs() < 1e-9, "{}", usage.cost_usd);
        assert_eq!(usage.rate_limit.len(), 1, "the last headers seen");
        assert_eq!(b.active(), 0);
        assert_eq!(
            b.reserve("sess-1", "anthropic", "model-a", 0, 0, NOW).unwrap_err(),
            BrokerRefusal::NoLease,
            "the key is gone"
        );
    }

    // Turns in flight at the same time reserve their worst case together, so they cannot overshoot the cap between
    // them; a turn the provider may have charged without saying counts at its reservation, one that was never sent at
    // nothing, and a session that ends with a turn in flight counts that turn's reservation.
    #[test]
    fn turns_in_flight_reserve_their_worst_case_against_the_cap() {
        let mut b = Broker::new();
        b.lease(lease()).unwrap();
        // 200k input and 40k output tokens at most: $0.40 each.
        let (first, _) = b
            .reserve("sess-1", "anthropic", "model-a", 200_000, 40_000, NOW)
            .unwrap();
        let (second, _) = b
            .reserve("sess-1", "anthropic", "model-a", 200_000, 40_000, NOW)
            .unwrap();
        assert!((first.usd() - 0.4).abs() < 1e-9);
        assert!(
            matches!(
                b.reserve("sess-1", "anthropic", "model-a", 200_000, 40_000, NOW),
                Err(BrokerRefusal::SpendCap { .. })
            ),
            "$0.80 is reserved: a third $0.40 would pass the $1 cap"
        );
        b.settle("sess-1", first, Outcome::MaybeCharged);
        b.settle("sess-1", second, Outcome::NotSent);
        let (third, _) = b
            .reserve("sess-1", "anthropic", "model-a", 200_000, 40_000, NOW)
            .unwrap();
        assert_eq!(
            b.reserve("sess-1", "anthropic", "model-a", 1, 1, NOW + 3_600_000_000)
                .err(),
            Some(BrokerRefusal::Expired),
            "no turn once the lease has expired"
        );
        let usage = b.end("sess-1").unwrap();
        assert_eq!(usage.requests, 1, "the turn never sent is no request");
        assert!(
            (usage.cost_usd - 0.8).abs() < 1e-9,
            "the charged turn and the one in flight at the end: {}",
            usage.cost_usd
        );
        b.settle("sess-1", third, used(1, 1, None));
        assert_eq!(b.active(), 0, "a turn settled after its session ended changes nothing");
    }

    // The broker sends only the fields its wire allows: a field that could route the turn to another model (`models`,
    // `route`, `provider`), multiply its output (`n`) or stream it is refused, and `max_tokens` is capped at the
    // provider's limit, set to it when the session names none.
    #[test]
    fn a_turns_body_keeps_to_its_wires_fields_and_its_max_tokens_is_capped() {
        use crate::apiloop::transport::Wire;
        let body = serde_json::json!({"model": "m", "messages": [], "max_tokens": 100_000});
        let (out, max) = outgoing_body(Wire::OpenAi, &body, 4096).unwrap();
        assert_eq!((max, out["max_tokens"].as_u64()), (4096, Some(4096)));
        let (out, max) =
            outgoing_body(Wire::Anthropic, &serde_json::json!({"model": "m", "system": "s"}), 512).unwrap();
        assert_eq!((max, &out["max_tokens"]), (512, &serde_json::json!(512)));
        for (wire, extra, why) in [
            (Wire::OpenAi, serde_json::json!({"models": ["big"]}), "`models`"),
            (Wire::OpenAi, serde_json::json!({"route": "fallback"}), "`route`"),
            (
                Wire::OpenAi,
                serde_json::json!({"provider": {"order": ["x"]}}),
                "`provider`",
            ),
            (Wire::OpenAi, serde_json::json!({"n": 4}), "`n`"),
            (Wire::OpenAi, serde_json::json!({"stream": true}), "streamed"),
            (Wire::OpenAi, serde_json::json!({"stream": false}), "streamed"),
            (Wire::OpenAi, serde_json::json!({"system": "s"}), "`system`"),
            (Wire::Anthropic, serde_json::json!({"metadata": {}}), "`metadata`"),
            (Wire::Anthropic, serde_json::json!({"max_tokens": 0}), "max_tokens"),
            (Wire::Anthropic, serde_json::json!({"max_tokens": "9"}), "max_tokens"),
        ] {
            let mut body = serde_json::json!({"model": "m", "messages": []});
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let refused = outgoing_body(wire, &body, 4096).unwrap_err();
            assert!(refused.contains(why), "{extra}: {refused}");
        }
        assert!(outgoing_body(Wire::OpenAi, &serde_json::json!({"messages": []}), 4096).is_err());
        assert!(outgoing_body(Wire::OpenAi, &serde_json::json!([1]), 4096).is_err());
    }

    /// The forge's OpenAI-wire answer: a `finish` call that used 20 + 5 tokens and, when given, cost `cost`.
    fn answer(cost: Option<f64>) -> serde_json::Value {
        let mut usage = serde_json::json!({"prompt_tokens": 20, "completion_tokens": 5});
        if let Some(cost) = cost {
            usage["cost"] = serde_json::json!(cost);
        }
        serde_json::json!({"status": 200, "body": {
            "choices": [{"finish_reason": "tool_calls", "message": {"content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "finish", "arguments": "{\"summary\": \"ok\"}"}}]}}],
            "usage": usage}})
    }

    /// A broker serving one session's turns to an OpenAI-wire provider `p` faked by the forge, which answers the
    /// turns with `answers` in order. The session's lease allows `small` up to `cap` dollars, at $0.10 per million
    /// tokens in and $0.20 out, and its socket is served to this test's process tree.
    struct Served {
        _dir: tempfile::TempDir,
        server: kordlet_testkit::fake_endpoint::ForgeServer,
        broker: std::sync::Arc<std::sync::Mutex<Broker>>,
        endpoint: kordlet_net::ipc::Endpoint,
        stopper: kordlet_net::ipc::Stopper,
    }

    fn forge(dir: &std::path::Path, answers: Vec<serde_json::Value>) -> kordlet_testkit::fake_endpoint::ForgeServer {
        kordlet_testkit::fake_endpoint::ForgeServer::start(
            &dir.join("forge"),
            &serde_json::json!({"script": [{"match": "POST /v1/chat/completions", "responses": answers}]}),
        )
        .unwrap()
    }

    fn http_model(url: &str) -> crate::apiloop::transport::HttpModel {
        let section: toml::Table = toml::from_str(&format!(
            "[p]\npreset = \"openai-compatible\"\nendpoint = \"{url}\"\nmodel = \"small\"\ncost_basis = \"metered\"\n\
             roles_allowed = [\"consolidator\"]\ntimeout_s = 20\nloopback_unauthenticated = true\n"
        ))
        .unwrap();
        let providers =
            crate::apiloop::transport::ApiProviders::from_section(Some(&serde_json::to_value(section).unwrap()))
                .unwrap();
        crate::apiloop::transport::HttpModel::new(
            providers.get("p").unwrap().clone(),
            kordlet_testkit::sut::test_grant(),
            None,
        )
        .unwrap()
    }

    fn served_with(cap: f64, answers: Vec<serde_json::Value>, root: kordlet_proc::tree::ProcIdentity) -> Served {
        let dir = tempfile::tempdir().unwrap();
        let server = forge(dir.path(), answers);
        let provider = http_model(&server.url());
        let broker = std::sync::Arc::new(std::sync::Mutex::new(Broker::new()));
        broker
            .lock()
            .unwrap()
            .lease(KeyLease {
                session_id: "sess-1".into(),
                provider: "p".into(),
                key: SecretKey::new(CANARY),
                models: vec!["small".into()],
                spend_cap_usd: cap,
                price: Some(Price {
                    usd_per_mtok_in: 0.1,
                    usd_per_mtok_out: 0.2,
                }),
                slot: "metered/p".into(),
                expires_at_us: kordlet_proc::clock::wall_us().0 + 3_600_000_000,
            })
            .unwrap();
        let private = dir.path().join("session");
        kordlet_proc::private_dir(&private).unwrap();
        let endpoint = kordlet_net::ipc::Endpoint::in_dir(&private, "turns");
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        let service = TurnService::new(broker.clone(), "sess-1", provider).unwrap();
        let uid = kordlet_proc::peer::current_uid();
        std::thread::spawn(move || serve_session(listener, uid, root, service));
        Served {
            _dir: dir,
            server,
            broker,
            endpoint,
            stopper,
        }
    }

    fn served(cap: f64) -> Served {
        served_with(
            cap,
            vec![answer(Some(0.004)); 8],
            kordlet_proc::tree::current().unwrap(),
        )
    }

    fn session(s: &Served, id: &str, model: &str) -> crate::apiloop::transport::BrokeredModel {
        crate::apiloop::transport::BrokeredModel {
            wire: crate::apiloop::transport::Wire::OpenAi,
            model: model.into(),
            max_tokens: 100,
            relay: std::sync::Arc::new(crate::apiloop::transport::LocalSession {
                endpoint: s.endpoint.clone(),
                session: id.into(),
            }),
            timeout: std::time::Duration::from_secs(20),
        }
    }

    fn turn(model: &crate::apiloop::transport::BrokeredModel) -> Result<String, String> {
        let messages = [crate::apiloop::engine::Message::User("change it".into())];
        model
            .turn("sys", &messages, crate::apiloop::transport::Tools::Loop(&[]))
            .map(|(turn, _)| turn.tool_calls[0].name.clone())
    }

    /// Every file under `dir` that holds `needle`.
    fn files_holding(dir: &std::path::Path, needle: &[u8]) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files_holding(&path, needle));
            } else if std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle)) {
                found.push(path);
            }
        }
        found
    }

    // A session's turns reach the provider only through the broker: the session names the model and its socket,
    // never a key, a key file or the provider's address; the broker answers the provider's turn and records exactly
    // what the provider reported. The key is in no file, no environment variable and no answer.
    #[test]
    fn a_sessions_turns_go_through_the_broker_and_the_session_holds_no_key() {
        let s = served(1.0);
        let model = session(&s, "sess-1", "small");
        assert_eq!(turn(&model).unwrap(), "finish");
        assert_eq!(turn(&model).unwrap(), "finish");
        let requests = s.server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body["model"], "small");
        assert_eq!(requests[0].body["max_tokens"], 100, "within the provider's limit");
        assert!(
            !requests[0].body.to_string().contains(CANARY),
            "the key is a header, never in the body"
        );
        assert!(!format!("{model:?}").contains(CANARY));
        assert!(files_holding(s._dir.path(), CANARY.as_bytes()).is_empty());
        assert!(!std::env::vars().any(|(_, v)| v.contains(CANARY)));
        let usage = s.broker.lock().unwrap().end("sess-1").unwrap();
        assert_eq!((usage.requests, usage.input_tokens, usage.output_tokens), (2, 40, 10));
        assert!((usage.cost_usd - 0.008).abs() < 1e-9);
        // The session has ended: its key is gone, and the next turn is refused before anything is sent.
        let ended = turn(&model).unwrap_err();
        assert!(ended.contains("no key is leased"), "{ended}");
        assert_eq!(s.server.requests().len(), 2);
        s.stopper.stop();
    }

    // The broker refuses before anything is sent: a model the lease does not allow, a turn whose worst case would pass
    // the spend cap, a turn for another session on this session's socket, and a body with a field off its wire's
    // allowlist. No refusal names the key.
    #[test]
    fn another_model_a_spent_cap_and_another_session_are_refused_before_sending() {
        let s = served(0.005);
        let other = turn(&session(&s, "sess-1", "big")).unwrap_err();
        assert!(other.contains("may not call model `big`"), "{other}");
        let stranger = turn(&session(&s, "sess-2", "small")).unwrap_err();
        assert!(stranger.contains("another session"), "{stranger}");
        let rerouted = kordlet_net::ipc::call(
            &s.endpoint,
            &serde_json::json!({"session": "sess-1", "body": {"model": "small", "messages": [],
                "models": ["big"], "route": "fallback"}}),
        )
        .unwrap();
        assert_eq!(rerouted["ok"], false, "{rerouted}");
        assert!(s.server.requests().is_empty(), "nothing was sent");
        let model = session(&s, "sess-1", "small");
        assert_eq!(turn(&model).unwrap(), "finish");
        assert_eq!(
            turn(&model).unwrap(),
            "finish",
            "$0.004 spent of $0.005, and the turn's worst case fits the rest"
        );
        let capped = turn(&model).unwrap_err();
        assert!(capped.contains("spend cap"), "{capped}");
        assert_eq!(s.server.requests().len(), 2);
        for e in [other, stranger, capped, rerouted.to_string()] {
            assert!(!e.contains(CANARY));
        }
        s.stopper.stop();
    }

    // A provider that reports tokens without a cost spends the cap at the lease's price; a turn the provider answered
    // with an error status, or without any usage, may have been charged and counts at its reserved worst case.
    #[test]
    fn turns_without_a_reported_cost_are_priced_and_failed_turns_count_their_reservation() {
        let mut uncosted = answer(None);
        uncosted["body"]["usage"] = serde_json::json!({"prompt_tokens": 1_000_000, "completion_tokens": 0});
        let mut no_usage = answer(None);
        no_usage["body"].as_object_mut().unwrap().remove("usage");
        let failed = serde_json::json!({"status": 500, "body": {"error": "overloaded"}});
        let s = served_with(
            1.0,
            vec![uncosted, failed, no_usage],
            kordlet_proc::tree::current().unwrap(),
        );
        let model = session(&s, "sess-1", "small");
        assert_eq!(turn(&model).unwrap(), "finish");
        assert!(turn(&model).unwrap_err().contains("500"));
        assert_eq!(turn(&model).unwrap(), "finish");
        let usage = s.broker.lock().unwrap().end("sess-1").unwrap();
        assert_eq!(usage.requests, 3);
        // A million input tokens at $0.10, never $0; then two reservations of the turn's worst case: its body's bytes
        // and the overhead at $0.10 per million, its 100 output tokens at $0.20 per million.
        let reservation = usage.cost_usd - 0.1;
        assert!(
            reservation > 2.0 * INPUT_OVERHEAD_TOKENS as f64 * 0.1 / 1e6,
            "{}",
            usage.cost_usd
        );
        assert!(reservation < 0.01, "{}", usage.cost_usd);
        s.stopper.stop();
    }

    // A service is refused for a session without a lease or whose key is for another provider, and a session's
    // socket is served to its own process tree only: a peer outside it is turned away before its turn is read.
    #[test]
    fn a_service_for_another_provider_and_a_peer_outside_the_sessions_tree_are_refused() {
        let broker = std::sync::Arc::new(std::sync::Mutex::new(Broker::new()));
        assert_eq!(
            TurnService::new(broker.clone(), "sess-1", http_model("http://127.0.0.1:9")).err(),
            Some(BrokerRefusal::NoLease)
        );
        broker
            .lock()
            .unwrap()
            .lease(KeyLease {
                provider: "other".into(),
                ..lease()
            })
            .unwrap();
        assert_eq!(
            TurnService::new(broker, "sess-1", http_model("http://127.0.0.1:9")).err(),
            Some(BrokerRefusal::Provider)
        );
        let mut outsider = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let root = kordlet_proc::tree::identity(outsider.id()).unwrap();
        let s = served_with(1.0, vec![answer(Some(0.004))], root);
        assert!(turn(&session(&s, "sess-1", "small")).is_err());
        assert!(s.server.requests().is_empty(), "nothing was sent");
        let _ = outsider.kill();
        let _ = outsider.wait();
        s.stopper.stop();
    }

    // An attempt's broker session is named by the attempt alone: the same for the same attempt, another for another
    // attempt or step, and always a valid session id.
    #[test]
    fn an_attempts_session_is_named_by_the_attempt_alone() {
        let a = |step: &str, n: i64| kordlet_types::link::AttemptRef {
            step_id: step.into(),
            attempt: n,
        };
        let one = session_for(&a("job-1", 1));
        assert_eq!(one, session_for(&a("job-1", 1)));
        assert_ne!(one, session_for(&a("job-1", 2)));
        assert_ne!(one, session_for(&a("job-11", 1)));
        assert!(one.len() <= 64 && one.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    /// A custody store that counts its reads and holds one slot.
    struct Counted {
        reads: std::sync::atomic::AtomicUsize,
        value: Option<&'static str>,
    }

    impl kordlet_secrets::SecretStore for Counted {
        fn read(
            &self,
            _: &kordlet_net::LiveGrant,
            _: &kordlet_secrets::Slot,
        ) -> Result<kordlet_secrets::Secret, kordlet_secrets::SecretError> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.value {
                Some(v) => Ok(kordlet_secrets::Secret::from_string(v.to_string())),
                None => Err(kordlet_secrets::SecretError::NotFound),
            }
        }
        fn write(
            &self,
            _: &kordlet_net::LiveGrant,
            _: &kordlet_secrets::Slot,
            _: &kordlet_secrets::Secret,
        ) -> Result<(), kordlet_secrets::SecretError> {
            Ok(())
        }
    }

    // A lease's key comes from the custody store's slot only, and only while custody is isolated: with `shared_user`
    // the store is not even read, nor for a request without a price. An empty or missing slot is no lease.
    #[test]
    fn a_lease_is_issued_from_the_custody_store_only_where_custody_is_isolated() {
        use kordlet_secrets::custody::CustodyIsolation;
        let grant = kordlet_testkit::sut::test_grant();
        let slot: kordlet_secrets::Slot = "metered/provider-a".parse().unwrap();
        let request = || LeaseRequest {
            session_id: "sess-1".into(),
            provider: "provider-a".into(),
            models: vec!["small".into()],
            spend_cap_usd: 0.5,
            price: Some(PRICE),
            expires_at_us: NOW + 60_000_000,
        };
        let store = Counted {
            reads: Default::default(),
            value: Some(CANARY),
        };
        assert_eq!(
            issue_lease(CustodyIsolation::SharedUser, &store, &grant, &slot, request()).unwrap_err(),
            LeaseRefusal::SharedCustody
        );
        assert_eq!(
            store.reads.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the store is not read"
        );
        let unpriced = LeaseRequest {
            price: None,
            ..request()
        };
        assert_eq!(
            issue_lease(CustodyIsolation::Isolated, &store, &grant, &slot, unpriced).unwrap_err(),
            LeaseRefusal::NoPrice
        );
        assert_eq!(store.reads.load(std::sync::atomic::Ordering::SeqCst), 0);
        let lease = issue_lease(CustodyIsolation::Isolated, &store, &grant, &slot, request()).unwrap();
        assert_eq!(lease.key.expose(), CANARY.as_bytes());
        assert_eq!((lease.session_id.as_str(), lease.spend_cap_usd), ("sess-1", 0.5));
        assert!(!format!("{lease:?}").contains(CANARY));
        let empty = Counted {
            reads: Default::default(),
            value: None,
        };
        assert_eq!(
            issue_lease(CustodyIsolation::Isolated, &empty, &grant, &slot, request()).unwrap_err(),
            LeaseRefusal::NoKey
        );
    }

    #[test]
    fn the_key_never_shows_and_no_key_shaped_variable_reaches_a_child() {
        let b = {
            let mut b = Broker::new();
            b.lease(lease()).unwrap();
            b
        };
        let printed = format!("{b:?}");
        assert!(!printed.contains(CANARY), "{printed}");
        let base = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), CANARY.to_string()),
            ("GITHUB_TOKEN".to_string(), "t".to_string()),
            ("HOME".to_string(), "/home/x".to_string()),
        ];
        let env = child_env(&base);
        assert_eq!(
            env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["PATH", "HOME"]
        );
        assert!(!env.iter().any(|(_, v)| v.contains(CANARY)));
    }
}
