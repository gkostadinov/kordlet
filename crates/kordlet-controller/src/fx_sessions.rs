//! The custody sessions of candidate replays (P5-04, P7-03): the controller opens an attempt's broker session in the
//! custody process (`kordlet fx`, its child on this host) when a worker has claimed the replay step, and ends it when
//! the step is no longer running at that attempt (it completed, failed, or lost its lease).
//!
//! A replay step carries its lease terms in its document ([`TERMS_FIELD`]: the provider, the models and the spend cap).
//! The controller adds the provider's custody slot and price from its configuration ([`CustodyConfig`]), reads the
//! key from its custody store (`kordlet_exec::broker::issue_lease`, only while the journaled custody fact is
//! `isolated`), seals the lease to `fx`'s public key (`kordlet_exec::broker::seal_for_fx`, bound to the attempt, the
//! slot and the expiry) and hands the frame to `fx`'s control socket, under the attempt's session name
//! (`kordlet_exec::broker::session_for`) that the relay of the attempt's turns names too. The key is in the
//! controller's memory only while the lease is sealed.
//!
//! The terms are clamped to the provider's configuration ([`ProviderTerms`]): the spend cap to its
//! `max_spend_cap_usd`, the models to its allowlist (a lease with none of them left is not issued). Only the eval role's
//! queue command writes `replay_terms` (`kordlet_domain::engine` refuses them from every other decision).
//!
//! The service opens on a sweep every [`SWEEP`], and the relay of a turn asks it first ([`FxSessions::ensure`]), so a
//! worker's first turn never waits for the sweep. The custody process is asked for its boot id first: when it
//! restarted, the sessions it held are gone, so each counts as having spent its whole cap (its usage is unknown) and
//! its attempt is opened again with what remains of the cap. One spend cap holds for an attempt across all its leases:
//! each new lease gets the cap minus what the attempt's earlier sessions spent. An attempt's settled usage
//! ([`FxSessions::settled`]) adds up all its sessions, as `fx` counted them (`capped` when a session's usage was
//! unknown and its cap counted), and is answered once every session has ended: a replay's cost is that, never what the
//! worker reported. An `end` the custody process did not answer is tried again on the next sweep; until then the
//! session counts its whole cap. Settled usage is kept in memory for [`SETTLED_KEEP_US`] (at most [`MAX_SETTLED`]).
//!
//! Each attempt's account is journaled on its step (`Cmd::RecordReplaySpend` as the actor `custody`): before a lease
//! is opened, with the new session at its whole cap, and whenever a session settles. A restarted controller reads it
//! back when it first meets the attempt: a session the record holds open is taken back as it is while the custody
//! process that opened it still runs (the record names its boot id); otherwise it is ended there and settled at the
//! usage it reports, or at its whole cap when the custody process (its child, restarted with it) lost it, and the
//! attempt is never leased its whole cap again; the settled usage survives for the eval role (`crate::admin_sock`).
//! The open names the boot id checked just before, and a custody process of another start refuses it. Records are
//! journaled one at a time, each the account as it is when written. When the worker reports that a replicate's session ended ([`FxSessions::end_replicate`]), its
//! custody session is ended at once and what it settled at is kept as that replicate's usage. When custody
//! is not isolated, nothing is opened and every open session is ended. No lock is held while the custody process is
//! called.
//!
//! **Production steps (P5-04).** A production step on the `api-loop` harness whose worker enrolls a metered provider
//! sends its turns through the controller too ([`FxSessions::production_turn`], from the link's `model-turn` route).
//! Its session is opened by its first turn ([`FxSessions::ensure_production`]) through the custody provider the worker
//! names, only when that provider has production terms ([`ProductionTerms`], off by default) and only while custody is
//! isolated; the lease names the provider's model allowlist and the lowest of what is left of the step's, the card
//! run's, and the account's day and month caps ([`production_cap`]). Each record names the controller account, and the
//! domain moves that account's ledger by it (`kordlet_domain::command::system::CUSTODY_ACCOUNT_SPEND_SETTING`). The
//! session stays open while the step runs at that attempt and is ended and settled by the sweep after (also one whose
//! step stopped while the controller was down: the ledger lists the open records); an attempt relays at most its
//! provider's `max_turns`, each turn journaled. The lease allows only the model of the attempt's first turn. A lease is
//! computed under its account's lock, held through journaling its open record, and the record writer refuses an open
//! record past the caps it names. A session the custody process lost counts its whole cap against the step's, the card
//! run's and the account's caps, but not against the attempt's own, so a custody restart never fails a step that has
//! budget.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kordlet_domain::View;
use kordlet_domain::entities::step::REPLAY_STAGE;
use kordlet_exec::broker::Price;
use kordlet_net::LiveGrant;
#[cfg(test)]
use kordlet_secrets::SecretStore as _;
use kordlet_types::link::AttemptRef;
use serde_json::{Value, json};

/// How often the service looks at the running replay steps.
pub const SWEEP: Duration = Duration::from_secs(2);

/// The field of a replay step's document that holds its lease terms: `{"provider", "models", "spend_cap_usd"}`.
pub const TERMS_FIELD: &str = "replay_terms";

/// How long a lease runs at most: under the custody process's own bound (`kordlet_worker::fx::MAX_LEASE_US`, 12 h).
pub const LEASE_US: i64 = 11 * 3_600 * 1_000_000;

/// The most settled usages kept for the eval role.
pub const MAX_SETTLED: usize = 4_096;

/// How long an attempt's settled usage is kept for the eval role after its last session ended.
pub const SETTLED_KEEP_US: i64 = 7 * 24 * 3_600 * 1_000_000;

/// What the controller knows of the custody process: its control socket, its public key, the custody store the
/// controller reads metered keys from, and each provider's slot and price.
#[derive(Debug, Clone, PartialEq)]
pub struct CustodyConfig {
    pub fx_socket: PathBuf,
    pub fx_seal_key: kordlet_secrets::seal::SealKey,
    pub store_dir: PathBuf,
    pub providers: BTreeMap<String, ProviderTerms>,
}

/// A provider's custody slot, its models' price, the largest spend cap one attempt may have, and the models a lease
/// may name. With [`ProviderTerms::production`] it also carries the turns of production steps on the `api-loop`
/// harness; without it (the default) it carries replays only.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderTerms {
    pub slot: String,
    pub price: Price,
    pub max_spend_cap_usd: f64,
    pub models: Vec<String>,
    pub production: Option<ProductionTerms>,
}

/// What production steps may spend through a provider (`[custody.providers.<id>.production]`): the controller account
/// their spend is recorded against and the caps a lease is clamped to. Each lease gets the lowest of what is left of:
/// the step's cap (all its attempts), the card run's cap (all its steps; the account's own `card` cap when it is
/// lower), the account's day and month caps (UTC; the account's own `day` and `month` caps when they are lower), and
/// the provider's per-attempt [`ProviderTerms::max_spend_cap_usd`]. An attempt relays at most `max_turns` turns.
#[derive(Debug, Clone, PartialEq)]
pub struct ProductionTerms {
    pub account: String,
    pub step_cap_usd: f64,
    pub card_cap_usd: f64,
    pub day_cap_usd: Option<f64>,
    pub month_cap_usd: Option<f64>,
    pub max_turns: u32,
}

/// The default cap of one production step, in dollars.
pub const DEFAULT_STEP_CAP_USD: f64 = 5.0;
/// The default cap of one card run's brokered turns, in dollars (v1's per-card cap).
pub const DEFAULT_CARD_CAP_USD: f64 = 25.0;
/// The default and the highest number of turns one production attempt relays (the API loop's own bound).
pub const DEFAULT_MAX_TURNS: u32 = 60;

/// Why no production turn is brokered while custody is not isolated, and what the owner does about it.
pub const SHARED_CUSTODY_REFUSAL: &str = "the controller's custody is not isolated (shared_user): it holds no metered \
    key, so no production step's turns are brokered. Owner action: run every agent on the controller's host as its \
    own OS user listed in custody.host_agent_uids (or move the agents off that host) so the custody check reads isolated";

/// Why no production turn is brokered without a custody process, and what the owner does about it.
pub const NO_CUSTODY_REFUSAL: &str = "the controller has no custody process configured ([custody] fx_socket, \
    fx_config, fx_seal_key and store_dir): no metered key is brokered. Owner action: configure the custody process and \
    the provider under [custody.providers.<id>] with its [custody.providers.<id>.production] terms";

/// What the spend caps of a production attempt read from the journal.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProductionFacts {
    /// What the step's other attempts charge (`kordlet_domain::command::system::charged_of`).
    pub step_other_usd: f64,
    /// What the other steps of the step's run charge.
    pub run_other_usd: f64,
    /// What the account has charged today, this month and in all.
    pub account: kordlet_domain::command::system::AccountSpend,
    /// The account's own dollar caps (`card`, `day`, `month`), when the journal defines the account with any.
    pub account_caps: BTreeMap<String, f64>,
}

/// The cap of a new production lease of an attempt that has spent `attempt_spent` already, `attempt_lost` of it the
/// whole caps of sessions the custody process lost (a restart of it: their usage is unknown): the lowest of what is
/// left of each cap ([`ProductionTerms`]), or the cap that is spent, named. A lost session counts its whole cap against
/// the step's, the card run's and the account's caps, but not against the attempt's own: a restart of the custody
/// process never fails a step that still has budget.
pub fn production_cap(
    provider: &ProviderTerms,
    terms: &ProductionTerms,
    facts: &ProductionFacts,
    attempt_spent: f64,
    attempt_lost: f64,
) -> Result<f64, String> {
    let lower = |own: Option<f64>, name: &str| -> Option<f64> {
        match (
            own,
            facts
                .account_caps
                .get(name)
                .copied()
                .filter(|c| c.is_finite() && *c >= 0.0),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    };
    let step_spent = facts.step_other_usd + attempt_spent;
    let mut left = vec![
        (
            "the step's spend cap",
            terms.step_cap_usd,
            terms.step_cap_usd - step_spent,
        ),
        (
            "the attempt's spend cap",
            provider.max_spend_cap_usd,
            provider.max_spend_cap_usd - (attempt_spent - attempt_lost).max(0.0),
        ),
    ];
    if let Some(card) = lower(Some(terms.card_cap_usd), "card") {
        left.push((
            "the card run's spend cap",
            card,
            card - facts.run_other_usd - step_spent,
        ));
    }
    if let Some(day) = lower(terms.day_cap_usd, "day") {
        left.push(("the account's day spend cap", day, day - facts.account.day_usd));
    }
    if let Some(month) = lower(terms.month_cap_usd, "month") {
        left.push(("the account's month spend cap", month, month - facts.account.month_usd));
    }
    let (name, cap, rest) =
        left.into_iter()
            .min_by(|a, b| a.2.total_cmp(&b.2))
            .unwrap_or(("the step's spend cap", 0.0, 0.0));
    if !rest.is_finite() || rest <= 0.0 {
        return Err(format!(
            "{name} of ${cap:.2} is spent: no more of this step's turns are brokered. Owner action: raise it under \
             [custody.providers.<id>.production] or the account's spend caps, or wait for the next day or month"
        ));
    }
    Ok(rest)
}

impl ProviderTerms {
    /// `terms` within this provider's bounds: the cap at most [`ProviderTerms::max_spend_cap_usd`], the models those
    /// of the allowlist; `None` when no model is left.
    pub fn clamp(&self, terms: &Terms) -> Option<Terms> {
        let models: Vec<String> = terms
            .models
            .iter()
            .filter(|m| self.models.contains(m))
            .cloned()
            .collect();
        if models.is_empty() {
            return None;
        }
        Some(Terms {
            provider: terms.provider.clone(),
            models,
            spend_cap_usd: terms.spend_cap_usd.min(self.max_spend_cap_usd).max(0.0),
        })
    }
}

/// A replay step's lease terms, from its document.
#[derive(Debug, Clone, PartialEq)]
pub struct Terms {
    pub provider: String,
    pub models: Vec<String>,
    pub spend_cap_usd: f64,
}

impl Terms {
    /// The terms in a step's document, if it holds well-formed ones.
    pub fn of(doc: &Value) -> Option<Terms> {
        let t = doc.get(TERMS_FIELD)?;
        let models: Vec<String> = t
            .get("models")?
            .as_array()?
            .iter()
            .map(|m| m.as_str().map(str::to_string))
            .collect::<Option<_>>()?;
        let spend_cap_usd = t
            .get("spend_cap_usd")?
            .as_f64()
            .filter(|c| c.is_finite() && *c >= 0.0)?;
        Some(Terms {
            provider: t.get("provider")?.as_str()?.to_string(),
            models,
            spend_cap_usd,
        })
    }
}

/// The running replay attempts, each with its terms (`None` when its document holds none). A replay on a worker's own
/// harness login (`kordlet_types::model_call::login_replay`) is never one: no custody session is opened for it.
pub fn running_replays(view: &dyn View) -> Vec<(AttemptRef, Option<Terms>)> {
    view.running_steps()
        .into_iter()
        .filter(|s| s.stage() == REPLAY_STAGE && !kordlet_types::model_call::login_replay(&s.to_v1()))
        .map(|s| {
            let attempt = AttemptRef {
                step_id: s.id().to_string(),
                attempt: s.attempt(),
            };
            (attempt, Terms::of(&s.to_v1()))
        })
        .collect()
}

/// Opens `attempt`'s session in the custody process with a lease of `terms` (as given: the caller clamped them), at
/// `now_us`: the key read from the custody store's slot of the provider (only while `isolated`), sealed to `fx`'s key,
/// and the frame handed to `fx`. An attempt whose session is open already counts as opened. With `boot`, the open
/// names the start of `fx` its caller checked, and any other start refuses it before the frame is spent.
pub fn open(
    config: &CustodyConfig,
    grant: &LiveGrant,
    isolation: kordlet_secrets::custody::CustodyIsolation,
    attempt: &AttemptRef,
    terms: &Terms,
    now_us: i64,
    boot: Option<&str>,
) -> Result<(), String> {
    let provider = config
        .providers
        .get(&terms.provider)
        .ok_or("the replay names a provider the controller has no custody terms for")?;
    let slot: kordlet_secrets::Slot = provider
        .slot
        .parse()
        .map_err(|_| "the provider's slot is not a slot name".to_string())?;
    let store = kordlet_secrets::file::FileStore::new(&config.store_dir);
    let request = kordlet_exec::broker::LeaseRequest {
        session_id: kordlet_exec::broker::session_for(attempt),
        provider: terms.provider.clone(),
        models: terms.models.clone(),
        spend_cap_usd: terms.spend_cap_usd,
        price: Some(provider.price),
        expires_at_us: now_us.saturating_add(LEASE_US),
    };
    let lease =
        kordlet_exec::broker::issue_lease(isolation, &store, grant, &slot, request).map_err(|e| e.to_string())?;
    let frame = kordlet_exec::broker::seal_for_fx(
        &lease,
        &config.fx_seal_key,
        attempt.clone(),
        &mut kordlet_secrets::sign::OsEntropy,
    )?;
    drop(lease);
    let endpoint = kordlet_net::ipc::Endpoint::Unix(config.fx_socket.clone());
    let mut request = json!({"op": "open", "lease": frame});
    if let Some(boot) = boot {
        request["boot"] = json!(boot);
    }
    let answer = kordlet_net::ipc::call(&endpoint, &request)
        .map_err(|_| "the custody process could not be reached".to_string())?;
    match answer.get("ok") {
        Some(Value::Bool(true)) => Ok(()),
        _ => {
            let why = answer.get("error").and_then(Value::as_str).unwrap_or("refused");
            if why.contains("already open") {
                Ok(())
            } else {
                Err(format!("the custody process refused the lease: {why}"))
            }
        }
    }
}

/// How an `end` went.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    /// The custody process ended the session: its settled usage.
    Usage(Value),
    /// The custody process holds no such session (and kept no usage for it).
    NotOpen,
    /// The custody process did not answer.
    Unreachable,
}

/// Ends `attempt`'s session in the custody process.
pub fn end(config: &CustodyConfig, attempt: &AttemptRef) -> Ended {
    let endpoint = kordlet_net::ipc::Endpoint::Unix(config.fx_socket.clone());
    let session = kordlet_exec::broker::session_for(attempt);
    match kordlet_net::ipc::call(&endpoint, &json!({"op": "end", "session": session})) {
        Ok(answer) if answer.get("ok") == Some(&Value::Bool(true)) => {
            Ended::Usage(answer.get("usage").cloned().unwrap_or(Value::Null))
        }
        Ok(_) => Ended::NotOpen,
        Err(_) => Ended::Unreachable,
    }
}

/// The custody process's boot id, or `None` when it does not answer.
pub fn boot(config: &CustodyConfig) -> Option<String> {
    let endpoint = kordlet_net::ipc::Endpoint::Unix(config.fx_socket.clone());
    let answer = kordlet_net::ipc::call(&endpoint, &json!({"op": "boot"})).ok()?;
    answer.get("boot").and_then(Value::as_str).map(str::to_string)
}

/// What the controller knows of one attempt's custody sessions. It is journaled on the replay step
/// (`kordlet_domain::command::system::CUSTODY_SPEND_FIELD`, [`AttemptAccount::to_json`]) before a lease is opened and
/// whenever a session settles, and read back when the controller first meets the attempt after a start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttemptAccount {
    /// The cap of the session open now (or whose `end` is still to be answered), counted whole until it settles.
    pub open_cap_usd: Option<f64>,
    /// Whether that session's `end` is still to be answered.
    pub ending: bool,
    /// What the attempt's ended sessions spent: their settled cost, and the whole cap of each whose usage is unknown.
    pub spent_usd: f64,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Whether a session's usage was unknown and its whole cap counted.
    pub capped: bool,
    /// How many sessions the attempt had.
    pub sessions: u32,
    /// When its last session ended.
    pub ended_at_us: Option<i64>,
    /// Each replicate's settled usage, as its session was ended at the worker's report ([`FxSessions::end_replicate`]):
    /// `null` when its usage is unknown.
    pub replicates: BTreeMap<u32, Value>,
    /// An oracle of the attempt is about to go out or went out ([`FxSessions::close_attempt`]): no session of the
    /// attempt is opened again and no turn of it is relayed. Not journaled: after a restart the journaled release
    /// mark refuses the turn first.
    pub closed: bool,
    /// A production attempt's custody provider and controller account (`None` for a replay): an attempt keeps both.
    pub provider: Option<String>,
    pub account: Option<String>,
    /// The turns a production attempt has relayed, journaled as each is relayed so a restart never refills the budget.
    pub turns: u64,
    /// The model a production attempt's turns use: its first turn names it, and its leases allow only it.
    pub model: Option<String>,
    /// The caps a production attempt's open session was leased within (`kordlet_domain::command::system::
    /// SPEND_CAPS_FIELD`): the record writer refuses an open record past them.
    pub caps: Option<Value>,
    /// The boot id of the custody process the open session was opened in: a restarted controller takes the session
    /// back while that start still runs, and settles it otherwise.
    pub boot: Option<String>,
    /// The part of `spent_usd` that is whole caps of sessions whose usage is unknown (the custody process lost them).
    pub lost_usd: f64,
}

impl AttemptAccount {
    /// What the attempt counts as spent now: its ended sessions, and the whole cap of the open one.
    pub fn charged_usd(&self) -> f64 {
        self.spent_usd + self.open_cap_usd.unwrap_or(0.0)
    }

    /// Settles the open session at `usage`, or at its whole cap when `usage` holds no cost; answers what this session
    /// cost as settled (`null` when its usage is unknown).
    fn settle(&mut self, usage: Option<&Value>, now_us: i64) -> Value {
        let cap = self.open_cap_usd.take().unwrap_or(0.0);
        self.ending = false;
        self.ended_at_us = Some(now_us);
        let cost = usage
            .and_then(|u| u.get("cost_usd"))
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0);
        let count = |k: &str| usage.and_then(|u| u.get(k)).and_then(Value::as_u64).unwrap_or(0);
        match cost {
            Some(cost) => {
                self.spent_usd += cost;
                self.requests += count("requests");
                self.input_tokens += count("input_tokens");
                self.output_tokens += count("output_tokens");
                json!({"requests": count("requests"), "input_tokens": count("input_tokens"),
                    "output_tokens": count("output_tokens"), "cost_usd": cost, "capped": false})
            }
            None => {
                self.spent_usd += cap;
                self.lost_usd += cap;
                self.capped = true;
                Value::Null
            }
        }
    }

    /// The settled usage: every session's, added up.
    pub fn usage(&self) -> Value {
        json!({"requests": self.requests, "input_tokens": self.input_tokens, "output_tokens": self.output_tokens,
            "cost_usd": self.spent_usd, "capped": self.capped, "sessions": self.sessions})
    }

    /// The account as the step journals it.
    pub fn to_json(&self) -> Value {
        let replicates: serde_json::Map<String, Value> = self
            .replicates
            .iter()
            .map(|(r, u)| (r.to_string(), u.clone()))
            .collect();
        let mut out = json!({"open_cap_usd": self.open_cap_usd, "spent_usd": self.spent_usd, "requests": self.requests,
            "input_tokens": self.input_tokens, "output_tokens": self.output_tokens, "capped": self.capped,
            "sessions": self.sessions, "ended_at_us": self.ended_at_us, "replicates": replicates});
        if let Some(boot) = &self.boot {
            out["boot"] = json!(boot);
        }
        if self.lost_usd > 0.0 {
            out["lost_usd"] = json!(self.lost_usd);
        }
        // A production attempt names its provider, model and account (the domain moves the account's ledger by the
        // record), the caps its open session was leased within, and how many turns it relayed.
        if let Some(account) = &self.account {
            out["kind"] = json!("production");
            out["provider"] = json!(self.provider);
            out["account"] = json!(account);
            out["turns"] = json!(self.turns);
            out["model"] = json!(self.model);
            if let Some(caps) = &self.caps {
                out[kordlet_domain::command::system::SPEND_CAPS_FIELD] = caps.clone();
            }
        }
        out
    }

    /// The account of `attempt` journaled on the replay step `doc`, if it holds a well-formed one. A cost that is not
    /// a finite non-negative number makes the record unreadable, never free.
    pub fn journaled(doc: &Value, attempt: i64) -> Option<AttemptAccount> {
        let a = doc
            .get(kordlet_domain::command::system::CUSTODY_SPEND_FIELD)?
            .get(attempt.to_string())?;
        let money = |k: &str| a.get(k).and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0);
        let count = |k: &str| a.get(k).and_then(Value::as_u64).unwrap_or(0);
        let open_cap_usd = match a.get("open_cap_usd") {
            None | Some(Value::Null) => None,
            Some(_) => Some(money("open_cap_usd")?),
        };
        let replicates = a
            .get("replicates")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(r, u)| Some((r.parse::<u32>().ok()?, u.clone())))
                    .collect()
            })
            .unwrap_or_default();
        Some(AttemptAccount {
            open_cap_usd,
            ending: false,
            spent_usd: money("spent_usd")?,
            requests: count("requests"),
            input_tokens: count("input_tokens"),
            output_tokens: count("output_tokens"),
            capped: a.get("capped").and_then(Value::as_bool).unwrap_or(false),
            sessions: u32::try_from(count("sessions")).unwrap_or(u32::MAX),
            ended_at_us: a.get("ended_at_us").and_then(Value::as_i64),
            replicates,
            closed: false,
            provider: a.get("provider").and_then(Value::as_str).map(str::to_string),
            account: a.get("account").and_then(Value::as_str).map(str::to_string),
            turns: count("turns"),
            model: a.get("model").and_then(Value::as_str).map(str::to_string),
            caps: a
                .get(kordlet_domain::command::system::SPEND_CAPS_FIELD)
                .filter(|c| c.is_object())
                .cloned(),
            boot: a.get("boot").and_then(Value::as_str).map(str::to_string),
            lost_usd: money("lost_usd").unwrap_or(0.0),
        })
    }
}

/// The controller's custody sessions: each attempt's account, and the boot id of the custody process they were
/// opened in.
#[derive(Debug, Default)]
struct Accounts {
    boot: Option<String>,
    attempts: std::collections::HashMap<AttemptRef, AttemptAccount>,
}

impl Accounts {
    /// Takes in the custody process's boot id: when it changed, every session opened before is gone, unsettled, and
    /// counts its whole cap. Answers the attempts it settled, to journal.
    fn observe_boot(&mut self, boot: &str, now_us: i64) -> Vec<(AttemptRef, AttemptAccount)> {
        if self.boot.as_deref() == Some(boot) {
            return Vec::new();
        }
        let mut settled = Vec::new();
        if self.boot.is_some() {
            for (attempt, account) in self.attempts.iter_mut().filter(|(_, a)| a.open_cap_usd.is_some()) {
                account.settle(None, now_us);
                settled.push((attempt.clone(), account.clone()));
            }
        }
        self.boot = Some(boot.to_string());
        settled
    }

    /// Drops the settled accounts older than [`SETTLED_KEEP_US`], then the oldest beyond [`MAX_SETTLED`]. The
    /// journal keeps them.
    fn evict(&mut self, now_us: i64) {
        self.attempts
            .retain(|_, a| a.open_cap_usd.is_some() || a.ended_at_us.is_none_or(|at| now_us - at < SETTLED_KEEP_US));
        let settled = self.attempts.values().filter(|a| a.open_cap_usd.is_none()).count();
        if settled > MAX_SETTLED {
            let mut ended: Vec<(i64, AttemptRef)> = self
                .attempts
                .iter()
                .filter(|(_, a)| a.open_cap_usd.is_none())
                .map(|(r, a)| (a.ended_at_us.unwrap_or(0), r.clone()))
                .collect();
            ended.sort_by_key(|(at, _)| *at);
            for (_, r) in ended.into_iter().take(settled - MAX_SETTLED) {
                self.attempts.remove(&r);
            }
        }
    }
}

/// What the custody sessions read from the controller and write to it: the running replay attempts with their terms,
/// the journaled custody fact, the journal's clock, and each attempt's journaled spend record.
pub trait ReplaySource: Send + Sync {
    fn running(&self) -> Vec<(AttemptRef, Option<Terms>)>;
    fn isolation(&self) -> kordlet_secrets::custody::CustodyIsolation;
    fn now_us(&self) -> i64;
    /// The attempt's journaled account, when the step holds one.
    fn journaled(&self, attempt: &AttemptRef) -> Option<AttemptAccount>;
    /// Journals the attempt's account (`kordlet_domain::command::system::Cmd::RecordReplaySpend`, actor `custody`).
    fn record(&self, attempt: &AttemptRef, account: &AttemptAccount) -> Result<(), String>;
    /// The running API-loop production attempts (`kordlet_domain::command::system::brokered_step`): their sessions stay
    /// open while they run. None by default.
    fn running_production(&self) -> Vec<AttemptRef> {
        Vec::new()
    }
    /// What the caps of a production lease of `attempt`, charged to `account`, read from the journal; `None` unless a
    /// production step is running at that attempt. None by default.
    fn production_facts(&self, attempt: &AttemptRef, account: &str) -> Option<ProductionFacts> {
        let _ = (attempt, account);
        None
    }
    /// The production attempts whose journaled record holds a session open
    /// (`kordlet_domain::command::system::open_production`), running or not: a restarted controller ends and settles
    /// the ones whose step stopped while it was down. None by default.
    fn open_production(&self) -> Vec<AttemptRef> {
        Vec::new()
    }
}

/// What a step's custody records charge, all attempts but `skip`.
fn charged_by(doc: &Value, skip: Option<i64>) -> f64 {
    doc.get(kordlet_domain::command::system::CUSTODY_SPEND_FIELD)
        .and_then(Value::as_object)
        .map(|records| {
            records
                .iter()
                .filter(|(attempt, _)| skip.is_none_or(|s| attempt.parse::<i64>().ok() != Some(s)))
                .map(|(_, record)| kordlet_domain::command::system::charged_of(record))
                .sum()
        })
        .unwrap_or(0.0)
}

/// The running API-loop production attempts of `view`.
pub fn running_production(view: &dyn View) -> Vec<AttemptRef> {
    view.running_steps()
        .into_iter()
        .filter(|s| kordlet_domain::command::system::brokered_step(&s.to_v1()))
        .map(|s| AttemptRef {
            step_id: s.id().to_string(),
            attempt: s.attempt(),
        })
        .collect()
}

/// What the caps of a production lease of `attempt` charged to `account` read from `view` at `now`: what the step's
/// other attempts and its run's other steps charge, the account's ledger and its own dollar caps. `None` unless the
/// step is a running API-loop production step at that attempt.
pub fn production_facts(
    view: &dyn View,
    attempt: &AttemptRef,
    account: &str,
    now: kordlet_types::TsUs,
) -> Option<ProductionFacts> {
    let step = view.step(&attempt.step_id)?;
    let doc = step.to_v1();
    let running = step.status() == Some(kordlet_domain::entities::step::StepStatus::Running);
    if !running || step.attempt() != attempt.attempt || !kordlet_domain::command::system::brokered_step(&doc) {
        return None;
    }
    let run_other_usd = view
        .steps_of_run(step.run_id())
        .iter()
        .filter(|s| s.id() != step.id())
        .map(|s| charged_by(&s.to_v1(), None))
        .sum();
    let account_caps = view
        .entity(kordlet_domain::entities::account::KIND, account)
        .and_then(|a| a.get("spend_caps").and_then(Value::as_object).cloned())
        .map(|caps| {
            caps.into_iter()
                .filter_map(|(k, v)| Some((k, v.as_f64().filter(|c| c.is_finite() && *c >= 0.0)?)))
                .collect()
        })
        .unwrap_or_default();
    Some(ProductionFacts {
        step_other_usd: charged_by(&doc, Some(attempt.attempt)),
        run_other_usd,
        account: kordlet_domain::command::system::account_spend(view, account, now),
        account_caps,
    })
}

/// How long a spend record waits for the writer.
pub const RECORD_TIMEOUT: Duration = Duration::from_secs(10);

/// The controller itself as the source.
struct Live {
    handle: crate::Handle,
    rt: tokio::runtime::Handle,
}

impl ReplaySource for Live {
    fn running(&self) -> Vec<(AttemptRef, Option<Terms>)> {
        running_replays(&*self.handle.live())
    }

    fn isolation(&self) -> kordlet_secrets::custody::CustodyIsolation {
        let fact = self
            .handle
            .journal()
            .readers()
            .setting(crate::release::CUSTODY_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.get("isolation").and_then(Value::as_str).map(str::to_string));
        if fact.as_deref() == Some("isolated") {
            kordlet_secrets::custody::CustodyIsolation::Isolated
        } else {
            kordlet_secrets::custody::CustodyIsolation::SharedUser
        }
    }

    fn now_us(&self) -> i64 {
        self.handle.journal().clock().now().0
    }

    fn journaled(&self, attempt: &AttemptRef) -> Option<AttemptAccount> {
        let step = self.handle.live().step(&attempt.step_id)?;
        AttemptAccount::journaled(&step.to_v1(), attempt.attempt)
    }

    fn record(&self, attempt: &AttemptRef, account: &AttemptAccount) -> Result<(), String> {
        use kordlet_domain::command::system::{CUSTODY_ACTOR, Cmd};
        let cmd = Cmd::RecordReplaySpend {
            step_id: attempt.step_id.clone(),
            attempt: attempt.attempt,
            account: account.to_json(),
        };
        let sub = kordlet_domain::Submission::new(
            kordlet_domain::Command::System(cmd),
            kordlet_domain::Actor::new(CUSTODY_ACTOR),
        );
        let handle = self.handle.clone();
        match self
            .rt
            .block_on(async move { tokio::time::timeout(RECORD_TIMEOUT, handle.submit_detailed(sub)).await })
        {
            Ok(Ok(kordlet_domain::Reply::RejectedAfterCommit(r))) => Err(format!("rejected: {}", r.status())),
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the writer did not answer in time".into()),
        }
    }

    fn running_production(&self) -> Vec<AttemptRef> {
        running_production(&*self.handle.live())
    }

    fn production_facts(&self, attempt: &AttemptRef, account: &str) -> Option<ProductionFacts> {
        production_facts(
            &*self.handle.live(),
            attempt,
            account,
            kordlet_types::TsUs(self.now_us()),
        )
    }

    fn open_production(&self) -> Vec<AttemptRef> {
        kordlet_domain::command::system::open_production(&*self.handle.live())
            .into_iter()
            .map(|(_, step_id, attempt)| AttemptRef { step_id, attempt })
            .collect()
    }
}

/// What a production attempt's account takes when its session opens: its custody provider, controller account and
/// model, and the caps its lease was computed within (the record writer refuses an open record past them).
struct ProductionOpen<'a> {
    provider: &'a str,
    account: &'a str,
    model: &'a str,
    caps: Value,
}

/// The controller's custody sessions: the ones it opened, and the settled usage of the ones it ended.
pub struct FxSessions {
    config: CustodyConfig,
    grant: LiveGrant,
    source: Box<dyn ReplaySource>,
    accounts: Mutex<Accounts>,
    /// Held while a spend record is journaled: each record is the attempt's account as it is when written, so a record
    /// taken earlier never lands after a later one.
    records: Mutex<()>,
    /// One lock per controller account, held by a production lease from reading the journal's caps through journaling
    /// its open record, so two first turns of one account never both get the whole cap left.
    account_locks: Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>,
}

impl FxSessions {
    /// The custody sessions of `config`, reading the replays, the custody fact and the clock from `source`.
    pub fn new(config: CustodyConfig, grant: LiveGrant, source: Box<dyn ReplaySource>) -> FxSessions {
        FxSessions {
            config,
            grant,
            source,
            accounts: Default::default(),
            records: Mutex::new(()),
            account_locks: Default::default(),
        }
    }

    /// The lock of controller account `name`.
    fn account_lock(&self, name: &str) -> Arc<Mutex<()>> {
        self.account_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    fn isolation(&self) -> kordlet_secrets::custody::CustodyIsolation {
        self.source.isolation()
    }

    fn now_us(&self) -> i64 {
        self.source.now_us()
    }

    fn accounts(&self) -> std::sync::MutexGuard<'_, Accounts> {
        self.accounts.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Journals `attempt`'s account as it is now, logging a failure: the journal then still holds the earlier record,
    /// which counts the open session at its whole cap, never less. The account is read under the records' lock, so
    /// records land in the order the account changed.
    fn journal(&self, attempt: &AttemptRef) {
        let _writing = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let Some(account) = self.accounts().attempts.get(attempt).cloned() else {
            return;
        };
        if let Err(why) = self.source.record(attempt, &account) {
            tracing::warn!(target: "kordlet::custody", step = %attempt.step_id, attempt = attempt.attempt, %why,
                "the replay's spending could not be journaled");
        }
    }

    /// Takes in what the journal holds of `attempt` when this process has not met it yet (it started since). A session
    /// the journal holds open was opened by an earlier start of this controller: while the custody process it was
    /// opened in still runs (the same boot id), it is taken back as it is, open, with its turns; otherwise it is ended
    /// at the custody process, settled at the usage it reports or, when it holds no such session (it restarted and lost
    /// it), at its whole cap. When the custody process does not answer, the session is marked to be ended, which the
    /// sweep retries.
    fn load(&self, attempt: &AttemptRef) {
        if self.accounts().attempts.contains_key(attempt) {
            return;
        }
        let Some(mut account) = self.source.journaled(attempt) else {
            return;
        };
        let mut settled = false;
        if account.open_cap_usd.is_some() {
            let known = self.accounts().boot.clone();
            let current = known.or_else(|| self.check_boot());
            let same = account.boot.is_some() && account.boot == current;
            if !same {
                match end(&self.config, attempt) {
                    Ended::Usage(usage) => {
                        account.settle(Some(&usage), self.now_us());
                        settled = true;
                    }
                    Ended::NotOpen => {
                        account.settle(None, self.now_us());
                        settled = true;
                    }
                    Ended::Unreachable => account.ending = true,
                }
            }
        }
        {
            let mut accounts = self.accounts();
            if accounts.attempts.contains_key(attempt) {
                return;
            }
            accounts.attempts.insert(attempt.clone(), account);
        }
        if settled {
            self.journal(attempt);
        }
    }

    /// Asks the custody process for its boot id and takes it in (a restart settles the sessions opened before at
    /// their caps); `None` when it does not answer.
    fn check_boot(&self) -> Option<String> {
        let id = boot(&self.config)?;
        let now = self.now_us();
        let settled = self.accounts().observe_boot(&id, now);
        for (attempt, _) in settled {
            self.journal(&attempt);
        }
        Some(id)
    }

    /// Opens `attempt`'s session now unless it is open: only for a running replay step at that attempt whose
    /// document holds lease terms, clamped to its provider's bounds, with what remains of the attempt's cap (also
    /// across a controller restart: the journaled spend counts). The new session is journaled at its whole cap before
    /// it is opened, and the open names the custody process's start checked first.
    pub fn ensure(&self, attempt: &AttemptRef) -> Result<(), String> {
        self.ensure_for(attempt, None)
    }

    /// [`FxSessions::ensure`] for a turn of `replicate`, which the relay of a turn calls first: refused once that
    /// replicate's session was ended ([`FxSessions::end_replicate`]), checked under the lock its end takes, so a turn
    /// racing the end never reopens a session for it.
    pub fn ensure_for(&self, attempt: &AttemptRef, replicate: Option<u32>) -> Result<(), String> {
        let ended = |a: &AttemptAccount| a.closed || replicate.is_some_and(|r| a.replicates.contains_key(&r));
        let boot_id = self.check_boot().ok_or("the custody process could not be reached")?;
        self.load(attempt);
        let spent = {
            let accounts = self.accounts();
            match accounts.attempts.get(attempt) {
                Some(a) if ended(a) => return Err("the replicate's session has ended".into()),
                Some(a) if a.open_cap_usd.is_some() => return Ok(()),
                Some(a) => a.spent_usd,
                None => 0.0,
            }
        };
        let (_, terms) = self
            .source
            .running()
            .into_iter()
            .find(|(a, _)| a == attempt)
            .ok_or("no replay step is running at this attempt")?;
        let terms = terms.ok_or("the replay step holds no lease terms")?;
        let provider = self
            .config
            .providers
            .get(&terms.provider)
            .ok_or("the replay names a provider the controller has no custody terms for")?;
        let mut terms = provider
            .clamp(&terms)
            .ok_or("the replay names no model its provider allows")?;
        terms.spend_cap_usd = (terms.spend_cap_usd - spent).max(0.0);
        if terms.spend_cap_usd <= 0.0 {
            return Err("the attempt's spend cap is spent".into());
        }
        self.open_session(attempt, &terms, &boot_id, None, &ended, None)
    }

    /// Opens `attempt`'s session with a lease of `terms` (clamped already) in the custody process of start `boot_id`,
    /// unless it is open; `production` names a production attempt's provider, account, model and the caps its lease
    /// was computed within, which its account takes before the record is journaled. `ended` refuses an attempt (or
    /// replicate) that ended meanwhile, checked under the lock before the open and again after it. `hold` (a production
    /// lease's account lock) is let go once the open record is journaled, before the custody process is called.
    fn open_session(
        &self,
        attempt: &AttemptRef,
        terms: &Terms,
        boot_id: &str,
        production: Option<ProductionOpen<'_>>,
        ended: &dyn Fn(&AttemptAccount) -> bool,
        hold: Option<std::sync::MutexGuard<'_, ()>>,
    ) -> Result<(), String> {
        // Counted at its whole cap, and journaled so, before it is opened: a session fx opened but did not report,
        // or one a restart forgot, is never free.
        let cap = terms.spend_cap_usd;
        let writing = self.records.lock().unwrap_or_else(|p| p.into_inner());
        let opening = {
            let mut accounts = self.accounts();
            let account = accounts.attempts.entry(attempt.clone()).or_default();
            if ended(account) {
                return Err("the replicate's session has ended".into());
            }
            if account.open_cap_usd.is_some() {
                return Ok(());
            }
            if let Some(open) = &production {
                account.provider = Some(open.provider.to_string());
                account.account = Some(open.account.to_string());
                account.model = Some(open.model.to_string());
                account.caps = Some(open.caps.clone());
            }
            account.open_cap_usd = Some(cap);
            account.boot = Some(boot_id.to_string());
            account.sessions += 1;
            account.clone()
        };
        let recorded = self.source.record(attempt, &opening);
        drop(writing);
        drop(hold);
        if let Err(why) = recorded {
            let mut accounts = self.accounts();
            if let Some(account) = accounts.attempts.get_mut(attempt) {
                account.open_cap_usd = None;
                account.sessions -= 1;
            }
            // A cap the record writer found spent (another lease took it first) names that spend cap.
            return Err(format!("the custody spending could not be journaled: {why}"));
        }
        let opened = open(
            &self.config,
            &self.grant,
            self.isolation(),
            attempt,
            terms,
            self.now_us(),
            Some(boot_id),
        );
        if let Err(why) = opened {
            // Ending it settles it: at its usage if fx holds it after all, at its whole cap if fx did not answer.
            let ended = end(&self.config, attempt);
            let now = self.now_us();
            let settled = {
                let mut accounts = self.accounts();
                accounts.attempts.get_mut(attempt).and_then(|account| {
                    match ended {
                        Ended::Usage(usage) => {
                            account.settle(Some(&usage), now);
                        }
                        Ended::NotOpen => {
                            account.open_cap_usd = None;
                            account.sessions -= 1;
                        }
                        Ended::Unreachable => {
                            account.ending = true;
                            return None;
                        }
                    }
                    Some(account.clone())
                })
            };
            if settled.is_some() {
                self.journal(attempt);
            }
            return Err(why);
        }
        // The attempt was closed, or this replicate ended, while the session opened: the close or the end may have
        // found nothing open at the custody process yet, so the session that opened now is ended here, not left open.
        let late = self.accounts().attempts.get(attempt).is_some_and(ended);
        if late {
            self.end_open(attempt);
            return Err("the replicate's session has ended".into());
        }
        Ok(())
    }

    /// Ends `attempt`'s open session now, as its worker reported that `replicate`'s session ended (the next replicate
    /// is leased what remains of the cap when its first turn comes), and keeps what it settled at as that replicate's
    /// usage: answers it (`null` when its usage is unknown or no session was open). A replicate whose usage is known
    /// already is answered as kept. The replicate is marked ended under the lock before its session is ended, so a turn
    /// of it that races the end is refused ([`FxSessions::ensure_for`]).
    pub fn end_replicate(&self, attempt: &AttemptRef, replicate: u32) -> Value {
        self.load(attempt);
        let open = {
            let mut accounts = self.accounts();
            let account = accounts.attempts.entry(attempt.clone()).or_default();
            if let Some(kept) = account.replicates.get(&replicate) {
                return kept.clone();
            }
            account.replicates.insert(replicate, Value::Null);
            account.open_cap_usd.is_some()
        };
        let ended = if open { Some(end(&self.config, attempt)) } else { None };
        let now = self.now_us();
        let account = {
            let mut accounts = self.accounts();
            let account = accounts.attempts.entry(attempt.clone()).or_default();
            let usage = match ended {
                Some(Ended::Usage(usage)) if account.open_cap_usd.is_some() => account.settle(Some(&usage), now),
                Some(Ended::NotOpen) if account.open_cap_usd.is_some() => account.settle(None, now),
                Some(Ended::Unreachable) => {
                    account.ending = true;
                    Value::Null
                }
                _ => Value::Null,
            };
            account.replicates.insert(replicate, usage);
            account.clone()
        };
        self.journal(attempt);
        account.replicates[&replicate].clone()
    }

    /// Closes `attempt` before one of its oracles goes out: under the lock [`FxSessions::ensure_for`] checks, no
    /// session of it is opened and no turn of it relayed any more, and a session still open is ended (settled as
    /// [`FxSessions::end_replicate`] settles one). A turn that passed the route's checks before this is refused here.
    pub fn close_attempt(&self, attempt: &AttemptRef) {
        self.load(attempt);
        let open = {
            let mut accounts = self.accounts();
            let account = accounts.attempts.entry(attempt.clone()).or_default();
            account.closed = true;
            account.open_cap_usd.is_some()
        };
        if open {
            self.end_open(attempt);
        }
    }

    /// Ends `attempt`'s session at the custody process now and settles it as [`FxSessions::end_replicate`] settles
    /// one: at its usage, or at its whole cap when nothing was open; an account already settled stays as it is.
    fn end_open(&self, attempt: &AttemptRef) {
        let ended = end(&self.config, attempt);
        let now = self.now_us();
        let settled = {
            let mut accounts = self.accounts();
            accounts.attempts.get_mut(attempt).and_then(|account| {
                match ended {
                    Ended::Usage(usage) if account.open_cap_usd.is_some() => {
                        account.settle(Some(&usage), now);
                    }
                    Ended::NotOpen if account.open_cap_usd.is_some() => {
                        account.settle(None, now);
                    }
                    Ended::Unreachable => {
                        account.ending = true;
                        return None;
                    }
                    _ => return None,
                }
                Some(account.clone())
            })
        };
        if settled.is_some() {
            self.journal(attempt);
        }
    }

    /// The settled usage of `attempt`'s sessions once every one has ended: what the custody process counted, added up
    /// (`capped` when one's usage was unknown and its whole cap counted).
    pub fn settled(&self, attempt: &AttemptRef) -> Option<Value> {
        self.load(attempt);
        let accounts = self.accounts();
        let account = accounts.attempts.get(attempt)?;
        (account.open_cap_usd.is_none() && account.sessions > 0).then(|| account.usage())
    }

    /// What `attempt` counts as spent now, its open session at its whole cap.
    pub fn charged_usd(&self, attempt: &AttemptRef) -> f64 {
        self.load(attempt);
        self.accounts()
            .attempts
            .get(attempt)
            .map_or(0.0, AttemptAccount::charged_usd)
    }

    /// The production terms of custody provider `id`, or why it carries no production turn (naming the owner action).
    fn production_terms(&self, id: &str) -> Result<(&ProviderTerms, &ProductionTerms), String> {
        let provider = self.config.providers.get(id).ok_or_else(|| {
            format!(
                "the controller has no custody provider `{id}`. Owner action: add [custody.providers.{id}] with its \
                 slot, price and models, and its [custody.providers.{id}.production] terms, or name a configured \
                 provider in the worker's custody_provider"
            )
        })?;
        let production = provider.production.as_ref().ok_or_else(|| {
            format!(
                "custody provider `{id}` carries no production turns. Owner action: add \
                 [custody.providers.{id}.production] with the account its spend is recorded against"
            )
        })?;
        Ok((provider, production))
    }

    /// Whether production turns of `model` through custody provider `provider` could be brokered now, checked without
    /// a model turn (a worker attests its brokered route with it: no key is lent before a step is claimed): custody
    /// isolated, the provider's production terms, the model on its allowlist, and the custody process answering. The
    /// reason names the owner action when not.
    pub fn production_ready(&self, provider: &str, model: &str) -> Result<(), String> {
        if self.isolation() != kordlet_secrets::custody::CustodyIsolation::Isolated {
            return Err(SHARED_CUSTODY_REFUSAL.into());
        }
        let (terms, _) = self.production_terms(provider)?;
        if !terms.models.iter().any(|m| m == model) {
            return Err(format!(
                "custody provider `{provider}` does not allow model `{model}`. Owner action: add it to \
                 [custody.providers.{provider}] models, or enroll an allowed model"
            ));
        }
        self.check_boot()
            .map(|_| ())
            .ok_or_else(|| "the custody process could not be reached".to_string())
    }

    /// Opens `attempt`'s production session through custody provider `provider_id` for `model` unless it is open: only
    /// for a running API-loop production step at that attempt, only while custody is isolated, only for a model on the
    /// provider's allowlist, with a lease of that model alone and the lowest of what is left of the caps
    /// ([`production_cap`]). An attempt keeps the provider and the model its first turn named. The account's lock is
    /// held from reading the journal's caps through journaling the open record, and the record writer refuses an open
    /// record past the caps it names, so two first turns of one account never both get the whole cap left.
    pub fn ensure_production(&self, attempt: &AttemptRef, provider_id: &str, model: &str) -> Result<(), String> {
        if self.isolation() != kordlet_secrets::custody::CustodyIsolation::Isolated {
            return Err(SHARED_CUSTODY_REFUSAL.into());
        }
        let (provider, production) = self.production_terms(provider_id)?;
        if !provider.models.iter().any(|m| m == model) {
            return Err(format!(
                "custody provider `{provider_id}` does not allow model `{model}`. Owner action: add it to \
                 [custody.providers.{provider_id}] models, or enroll an allowed model"
            ));
        }
        let boot_id = self.check_boot().ok_or("the custody process could not be reached")?;
        self.load(attempt);
        // A session a restart could not settle (the custody process did not answer then) is ended before another
        // opens.
        let ending = self.accounts().attempts.get(attempt).is_some_and(|a| a.ending);
        if ending {
            self.end_open(attempt);
        }
        let bound = |a: &AttemptAccount| -> Result<bool, String> {
            if a.provider.as_deref().is_some_and(|p| p != provider_id) {
                return Err("the attempt's turns go through another custody provider".into());
            }
            if a.model.as_deref().is_some_and(|m| m != model) {
                return Err(format!(
                    "the attempt's turns use model `{}`: a turn of it names no other model",
                    a.model.as_deref().unwrap_or_default()
                ));
            }
            if a.ending {
                return Err("the custody process could not be reached".into());
            }
            Ok(a.open_cap_usd.is_some())
        };
        if self.accounts().attempts.get(attempt).map(bound).transpose()? == Some(true) {
            return Ok(());
        }
        let lock = self.account_lock(&production.account);
        let hold = lock.lock().unwrap_or_else(|p| p.into_inner());
        let (spent, lost) = {
            let accounts = self.accounts();
            match accounts.attempts.get(attempt) {
                Some(a) if bound(a)? => return Ok(()),
                Some(a) => (a.spent_usd, a.lost_usd),
                None => (0.0, 0.0),
            }
        };
        let facts = self
            .source
            .production_facts(attempt, &production.account)
            .ok_or("no API-loop production step is running at this attempt")?;
        let cap = production_cap(provider, production, &facts, spent, lost)?;
        let terms = Terms {
            provider: provider_id.to_string(),
            models: vec![model.to_string()],
            spend_cap_usd: cap,
        };
        let mut caps = json!({"step": production.step_cap_usd, "card": production.card_cap_usd});
        if let Some(day) = production.day_cap_usd {
            caps["day"] = json!(day);
        }
        if let Some(month) = production.month_cap_usd {
            caps["month"] = json!(month);
        }
        let never = |_: &AttemptAccount| false;
        let open = ProductionOpen {
            provider: provider_id,
            account: &production.account,
            model,
            caps,
        };
        self.open_session(attempt, &terms, &boot_id, Some(open), &never, Some(hold))
    }

    /// Relays one turn of a production attempt through custody provider `provider`: its session opened first
    /// ([`FxSessions::ensure_production`], for the model the turn's body names), the attempt's turn budget counted (at
    /// most the provider's `max_turns`, journaled with each turn) and the turn's body (no key) handed to the custody
    /// process, which attaches the key, checks the model and the spend cap, calls the provider and answers (`{ok,
    /// response, usage}` or `{ok: false, error}`). The whole of it takes at most `wait`: a turn whose session took that
    /// long to open is not sent. `Err` is a refusal before anything reached the custody process, in plain words.
    pub fn production_turn(
        &self,
        attempt: &AttemptRef,
        provider: &str,
        body: &Value,
        wait: Duration,
    ) -> Result<Value, String> {
        let started = std::time::Instant::now();
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .ok_or("the turn names no model")?;
        self.ensure_production(attempt, provider, model)?;
        let wait = wait.saturating_sub(started.elapsed());
        if wait.is_zero() {
            return Err("the model turn took longer than its timeout before it was sent".into());
        }
        let (_, production) = self.production_terms(provider)?;
        let max = u64::from(production.max_turns);
        {
            let mut accounts = self.accounts();
            let account = accounts.attempts.entry(attempt.clone()).or_default();
            if account.turns >= max {
                return Err(format!(
                    "the step's turn budget of {max} relayed model turns is used. Owner action: raise max_turns under \
                     [custody.providers.{provider}.production], or split the work into smaller cards"
                ));
            }
            account.turns += 1;
        }
        // Journaled before it is sent: a restart counts the turn, never refills the budget.
        self.journal(attempt);
        let wait = wait.saturating_sub(started.elapsed());
        if wait.is_zero() {
            return Err("the model turn took longer than its timeout before it was sent".into());
        }
        use kordlet_exec::apiloop::transport::TurnRelay as _;
        kordlet_exec::apiloop::transport::FxTurns {
            endpoint: kordlet_net::ipc::Endpoint::Unix(self.config.fx_socket.clone()),
            session: kordlet_exec::broker::session_for(attempt),
            attempt: attempt.clone(),
        }
        .turn(body, wait)
    }

    /// One sweep: ends the open sessions that are no longer running (all of them when custody is not isolated) and
    /// those whose `end` was not answered before, then opens the running replay attempts' sessions. A production
    /// attempt's session stays open while its step runs at that attempt; it is opened by its first turn only. The
    /// production attempts whose journaled record holds a session open are taken in too, so one whose step stopped
    /// while the controller was down is ended and settled.
    pub fn sweep(&self) {
        self.check_boot();
        let running = self.source.running();
        for (attempt, _) in &running {
            self.load(attempt);
        }
        for attempt in self.source.open_production() {
            self.load(&attempt);
        }
        let production = self.source.running_production();
        let isolated = self.isolation() == kordlet_secrets::custody::CustodyIsolation::Isolated;
        let gone: Vec<AttemptRef> = self
            .accounts()
            .attempts
            .iter()
            .filter(|(r, a)| {
                let runs = running.iter().any(|(x, _)| x == *r) || production.contains(r);
                a.open_cap_usd.is_some() && (a.ending || !isolated || !runs)
            })
            .map(|(r, _)| r.clone())
            .collect();
        for attempt in gone {
            let ended = end(&self.config, &attempt);
            let now = self.now_us();
            let settled = {
                let mut accounts = self.accounts();
                let Some(account) = accounts.attempts.get_mut(&attempt) else {
                    continue;
                };
                match ended {
                    Ended::Usage(usage) => {
                        account.settle(Some(&usage), now);
                        Some(account.clone())
                    }
                    Ended::NotOpen => {
                        account.settle(None, now);
                        Some(account.clone())
                    }
                    Ended::Unreachable => {
                        account.ending = true;
                        tracing::warn!(target: "kordlet::custody", step = %attempt.step_id, attempt = attempt.attempt,
                            "the replay's custody session could not be ended; it counts its whole cap until it is");
                        None
                    }
                }
            };
            if settled.is_some() {
                self.journal(&attempt);
            }
        }
        let now = self.now_us();
        self.accounts().evict(now);
        if !isolated {
            return;
        }
        for (attempt, _) in running {
            // An attempt whose session ended is opened again only when its worker asks (`ensure`, from the relay),
            // with what remains of its cap.
            let known = self
                .accounts()
                .attempts
                .get(&attempt)
                .is_some_and(|a| a.open_cap_usd.is_some() || a.ended_at_us.is_some());
            if known {
                continue;
            }
            if let Err(why) = self.ensure(&attempt) {
                tracing::warn!(target: "kordlet::custody", step = %attempt.step_id, attempt = attempt.attempt, %why,
                    "the replay's custody session could not be opened");
            }
        }
    }
}

/// Registration point: starts the service when the controller has a custody process configured
/// (`Config::custody`); its state is the [`FxSessions`].
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    let config = deps.config.custody.clone()?;
    let sessions = Arc::new(FxSessions::new(
        config,
        deps.grant.clone(),
        Box::new(Live {
            handle: deps.handle.clone(),
            rt: tokio::runtime::Handle::current(),
        }),
    ));
    let state = sessions.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWEEP).await;
            let s = sessions.clone();
            let _ = tokio::task::spawn_blocking(move || s.sweep()).await;
        }
    });
    Some(crate::ServiceHandle {
        name: "fx_sessions",
        state: Some(state),
        task,
    })
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANARY: &str = "sk-controller-canary-0123456789";

    fn config(dir: &std::path::Path, seal_key: kordlet_secrets::seal::SealKey) -> CustodyConfig {
        CustodyConfig {
            fx_socket: dir.join("fx").join("fx.sock"),
            fx_seal_key: seal_key,
            store_dir: dir.join("store"),
            providers: BTreeMap::from([(
                "p".to_string(),
                ProviderTerms {
                    slot: "metered/p".into(),
                    price: Price {
                        usd_per_mtok_in: 0.1,
                        usd_per_mtok_out: 0.2,
                    },
                    max_spend_cap_usd: 1.0,
                    models: vec!["small".into(), "large".into()],
                    production: None,
                },
            )]),
        }
    }

    fn terms() -> Terms {
        Terms {
            provider: "p".into(),
            models: vec!["small".into()],
            spend_cap_usd: 0.5,
        }
    }

    fn attempt() -> AttemptRef {
        AttemptRef {
            step_id: "job-1".into(),
            attempt: 2,
        }
    }

    /// A custody process that records the frames it is handed and answers `answer`.
    fn fake_fx(socket: &std::path::Path, answer: Value) -> (Arc<Mutex<Vec<Value>>>, kordlet_net::ipc::Stopper) {
        let seen: Arc<Mutex<Vec<Value>>> = Default::default();
        let endpoint = kordlet_net::ipc::Endpoint::Unix(socket.to_path_buf());
        let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
        let stopper = listener.stopper();
        let recorded = seen.clone();
        std::thread::spawn(move || {
            kordlet_net::ipc::serve(
                listener,
                kordlet_net::ipc::PeerRule::same_user(),
                move |_: &kordlet_proc::PeerCred, req: Value| {
                    recorded.lock().unwrap().push(req);
                    answer.clone()
                },
            )
        });
        (seen, stopper)
    }

    // The controller opens an attempt's session with the key from its custody store, sealed to fx's key for that
    // attempt, the provider's slot and the lease's expiry: what fx opens is the step's terms with the configured price,
    // under the attempt's session name. The frame carries no key in clear.
    #[test]
    fn an_attempts_session_is_opened_with_a_lease_sealed_to_fx() {
        let dir = tempfile::tempdir().unwrap();
        let fx_key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
        let config = config(dir.path(), fx_key.seal_key());
        let store = kordlet_secrets::file::FileStore::new(&config.store_dir);
        store
            .write(
                &kordlet_testkit::sut::test_grant(),
                &"metered/p".parse().unwrap(),
                &kordlet_secrets::Secret::from_string(CANARY.into()),
            )
            .unwrap();
        let (seen, stopper) = fake_fx(&config.fx_socket, json!({"ok": true, "session": "s"}));
        let grant = kordlet_testkit::sut::test_grant();
        let now = 1_800_000_000_000_000;
        let isolated = kordlet_secrets::custody::CustodyIsolation::Isolated;
        open(&config, &grant, isolated, &attempt(), &terms(), now, None).unwrap();
        let frame: kordlet_types::link::KeyLease =
            serde_json::from_value(seen.lock().unwrap()[0]["lease"].clone()).unwrap();
        assert!(!serde_json::to_string(&frame).unwrap().contains(CANARY));
        assert_eq!((frame.attempt.clone(), frame.slot.as_str()), (attempt(), "metered/p"));
        assert_eq!(frame.expires_at_us, now + LEASE_US);
        let opened = kordlet_secrets::seal::open_lease(&fx_key, &frame, now).unwrap();
        let lease = kordlet_exec::broker::lease_from_terms(&opened).unwrap();
        assert_eq!(lease.key.expose(), CANARY.as_bytes());
        assert_eq!(lease.session_id, kordlet_exec::broker::session_for(&attempt()));
        assert_eq!((lease.models, lease.spend_cap_usd), (vec!["small".to_string()], 0.5));
        assert_eq!(lease.price, Some(config.providers["p"].price));
        stopper.stop();
    }

    // Nothing is opened where custody is shared_user (the store is not even read), for a provider without custody
    // terms, without a key in the slot, or when fx refuses; a session fx holds already counts as opened.
    #[test]
    fn a_lease_is_refused_on_shared_custody_and_without_terms_a_key_or_fx() {
        let dir = tempfile::tempdir().unwrap();
        let fx_key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
        let config = config(dir.path(), fx_key.seal_key());
        let grant = kordlet_testkit::sut::test_grant();
        let now = 1_800_000_000_000_000;
        let (seen, stopper) = fake_fx(
            &config.fx_socket,
            json!({"ok": false, "error": "the session is already open"}),
        );
        let shared = kordlet_secrets::custody::CustodyIsolation::SharedUser;
        let isolated = kordlet_secrets::custody::CustodyIsolation::Isolated;
        let e = open(&config, &grant, shared, &attempt(), &terms(), now, None).unwrap_err();
        assert!(e.contains("shared"), "{e}");
        let other = Terms {
            provider: "q".into(),
            ..terms()
        };
        assert!(open(&config, &grant, isolated, &attempt(), &other, now, None).is_err());
        let e = open(&config, &grant, isolated, &attempt(), &terms(), now, None).unwrap_err();
        assert!(e.contains("no key"), "{e}");
        assert!(seen.lock().unwrap().is_empty(), "nothing reached fx");
        let store = kordlet_secrets::file::FileStore::new(&config.store_dir);
        store
            .write(
                &kordlet_testkit::sut::test_grant(),
                &"metered/p".parse().unwrap(),
                &kordlet_secrets::Secret::from_string(CANARY.into()),
            )
            .unwrap();
        assert_eq!(
            open(&config, &grant, isolated, &attempt(), &terms(), now, None),
            Ok(()),
            "already open"
        );
        stopper.stop();
        let refusing = tempfile::tempdir().unwrap();
        let mut config = config.clone();
        config.fx_socket = refusing.path().join("fx.sock");
        let (_, stopper) = fake_fx(
            &config.fx_socket,
            json!({"ok": false, "error": "the key lease was used already"}),
        );
        let e = open(&config, &grant, isolated, &attempt(), &terms(), now, None).unwrap_err();
        assert!(e.contains("used already"), "{e}");
        stopper.stop();
    }

    // Only running replay steps are wanted, each with its terms when its document holds well-formed ones.
    #[test]
    fn the_running_replay_attempts_are_read_with_their_terms() {
        let mut view = kordlet_domain::view::MemView::new();
        let step = |id: &str, stage: &str, status: &str, terms: Value| {
            kordlet_domain::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1", "project": "demo",
                "stage": stage, "status": status, "attempt": 2, TERMS_FIELD: terms}))
            .unwrap()
        };
        let good = json!({"provider": "p", "models": ["small"], "spend_cap_usd": 0.5});
        view.put(&step("job-1", REPLAY_STAGE, "running", good.clone()));
        view.put(&step(
            "job-2",
            REPLAY_STAGE,
            "running",
            json!({"provider": "p", "models": "small"}),
        ));
        view.put(&step("job-3", REPLAY_STAGE, "queued", good.clone()));
        view.put(&step("job-4", "implement", "running", good));
        let running = running_replays(&view);
        assert_eq!(running.len(), 2);
        assert_eq!(running[0], (attempt(), Some(terms())));
        assert_eq!(running[1].1, None, "malformed terms");
    }

    /// A custody process the tests drive: its boot id, how it answers `open` (after `open_delay`) and `end`, and every
    /// request it was sent.
    struct FakeFx {
        boot: Mutex<String>,
        open: Mutex<Value>,
        open_delay: Mutex<Duration>,
        end: Mutex<Value>,
        seen: Mutex<Vec<Value>>,
    }

    impl FakeFx {
        fn new() -> Arc<FakeFx> {
            Arc::new(FakeFx {
                boot: Mutex::new("boot-1".into()),
                open: Mutex::new(json!({"ok": true, "session": "s"})),
                open_delay: Mutex::new(Duration::ZERO),
                end: Mutex::new(
                    json!({"ok": true, "usage": {"requests": 2, "input_tokens": 10, "output_tokens": 5,
                    "cost_usd": 0.1}}),
                ),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn serve(self: &Arc<Self>, socket: &std::path::Path) -> kordlet_net::ipc::Stopper {
            let endpoint = kordlet_net::ipc::Endpoint::Unix(socket.to_path_buf());
            let listener = kordlet_net::ipc::bind(&endpoint).unwrap();
            let stopper = listener.stopper();
            let fx = self.clone();
            std::thread::spawn(move || {
                kordlet_net::ipc::serve(
                    listener,
                    kordlet_net::ipc::PeerRule::same_user(),
                    move |_: &kordlet_proc::PeerCred, req: Value| {
                        fx.seen.lock().unwrap().push(req.clone());
                        match req["op"].as_str() {
                            Some("boot") => json!({"ok": true, "boot": *fx.boot.lock().unwrap()}),
                            Some("open") => {
                                std::thread::sleep(*fx.open_delay.lock().unwrap());
                                fx.open.lock().unwrap().clone()
                            }
                            Some("end") => fx.end.lock().unwrap().clone(),
                            Some("turn") => json!({"ok": true, "response": {"choices": []},
                                "usage": {"requests": 1, "input_tokens": 3, "output_tokens": 2, "cost_usd": 0.01}}),
                            _ => json!({"ok": false, "error": "unknown"}),
                        }
                    },
                )
            });
            stopper
        }

        fn ops(&self, op: &str) -> Vec<Value> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r["op"] == op)
                .cloned()
                .collect()
        }
    }

    /// The controller as the tests set it: the running replays, the custody fact and the clock.
    struct Source {
        running: Mutex<Vec<(AttemptRef, Option<Terms>)>>,
        isolated: std::sync::atomic::AtomicBool,
        now: std::sync::atomic::AtomicI64,
        /// The journal's spend records, each as its step's document holds it.
        journal: Mutex<std::collections::HashMap<AttemptRef, Value>>,
        /// Whether a record is refused (the writer did not answer).
        refuse_records: std::sync::atomic::AtomicBool,
        /// The running API-loop production attempts, and what their caps read.
        production: Mutex<Vec<AttemptRef>>,
        facts: Mutex<ProductionFacts>,
        /// Whether the account's day count is read from the journal's production records (as the domain's ledger
        /// counts them), and how long reading the facts takes.
        ledger_facts: std::sync::atomic::AtomicBool,
        facts_delay: Mutex<Duration>,
    }

    impl ReplaySource for Arc<Source> {
        fn open_production(&self) -> Vec<AttemptRef> {
            self.journal
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, r)| r["kind"] == "production" && r["open_cap_usd"].is_number())
                .map(|(a, _)| a.clone())
                .collect()
        }

        fn journaled(&self, attempt: &AttemptRef) -> Option<AttemptAccount> {
            let record = self.journal.lock().unwrap().get(attempt).cloned()?;
            let doc =
                json!({kordlet_domain::command::system::CUSTODY_SPEND_FIELD: {attempt.attempt.to_string(): record}});
            AttemptAccount::journaled(&doc, attempt.attempt)
        }

        fn record(&self, attempt: &AttemptRef, account: &AttemptAccount) -> Result<(), String> {
            if self.refuse_records.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("the writer did not answer in time".into());
            }
            self.journal.lock().unwrap().insert(attempt.clone(), account.to_json());
            Ok(())
        }

        fn running(&self) -> Vec<(AttemptRef, Option<Terms>)> {
            self.running.lock().unwrap().clone()
        }

        fn isolation(&self) -> kordlet_secrets::custody::CustodyIsolation {
            if self.isolated.load(std::sync::atomic::Ordering::SeqCst) {
                kordlet_secrets::custody::CustodyIsolation::Isolated
            } else {
                kordlet_secrets::custody::CustodyIsolation::SharedUser
            }
        }

        fn now_us(&self) -> i64 {
            self.now.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn running_production(&self) -> Vec<AttemptRef> {
            self.production.lock().unwrap().clone()
        }

        fn production_facts(&self, attempt: &AttemptRef, account: &str) -> Option<ProductionFacts> {
            assert_eq!(account, "metered-p", "the provider's account");
            let mut facts = self
                .production
                .lock()
                .unwrap()
                .contains(attempt)
                .then(|| self.facts.lock().unwrap().clone())?;
            if self.ledger_facts.load(std::sync::atomic::Ordering::SeqCst) {
                facts.account.day_usd = self
                    .journal
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|r| r["kind"] == "production")
                    .map(kordlet_domain::command::system::charged_of)
                    .sum();
            }
            std::thread::sleep(*self.facts_delay.lock().unwrap());
            Some(facts)
        }
    }

    struct Rig {
        _dir: tempfile::TempDir,
        fx_key: kordlet_secrets::seal::OpenKey,
        config: CustodyConfig,
        fx: Arc<FakeFx>,
        stopper: Option<kordlet_net::ipc::Stopper>,
        source: Arc<Source>,
        sessions: FxSessions,
    }

    impl Rig {
        fn new() -> Rig {
            let dir = tempfile::Builder::new().prefix("kfxs").tempdir_in("/tmp").unwrap();
            let fx_key = kordlet_secrets::seal::OpenKey::generate(&mut kordlet_secrets::sign::OsEntropy);
            let config = config(dir.path(), fx_key.seal_key());
            kordlet_secrets::file::FileStore::new(&config.store_dir)
                .write(
                    &kordlet_testkit::sut::test_grant(),
                    &"metered/p".parse().unwrap(),
                    &kordlet_secrets::Secret::from_string(CANARY.into()),
                )
                .unwrap();
            let fx = FakeFx::new();
            let stopper = Some(fx.serve(&config.fx_socket));
            let source = Arc::new(Source {
                running: Mutex::new(vec![(attempt(), Some(terms()))]),
                isolated: true.into(),
                now: 1_800_000_000_000_000.into(),
                journal: Default::default(),
                refuse_records: false.into(),
                production: Mutex::new(Vec::new()),
                facts: Mutex::new(ProductionFacts::default()),
                ledger_facts: false.into(),
                facts_delay: Mutex::new(Duration::ZERO),
            });
            let sessions = FxSessions::new(
                config.clone(),
                kordlet_testkit::sut::test_grant(),
                Box::new(source.clone()),
            );
            Rig {
                _dir: dir,
                fx_key,
                config,
                fx,
                stopper,
                source,
                sessions,
            }
        }

        /// The lease terms of the `n`th frame fx was handed.
        fn lease(&self, n: usize) -> kordlet_exec::broker::KeyLease {
            let frame: kordlet_types::link::KeyLease =
                serde_json::from_value(self.fx.ops("open")[n]["lease"].clone()).unwrap();
            let now = self.source.now_us();
            kordlet_exec::broker::lease_from_terms(
                &kordlet_secrets::seal::open_lease(&self.fx_key, &frame, now).unwrap(),
            )
            .unwrap()
        }

        fn stop_fx(&mut self) {
            if let Some(s) = self.stopper.take() {
                s.stop();
            }
            // The listener closes its socket on the way out; wait until nothing answers.
            let endpoint = kordlet_net::ipc::Endpoint::Unix(self.config.fx_socket.clone());
            while kordlet_net::ipc::call(&endpoint, &json!({"op": "boot"})).is_ok() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn start_fx(&mut self) {
            self.stopper = Some(self.fx.serve(&self.config.fx_socket));
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            if let Some(s) = self.stopper.take() {
                s.stop();
            }
        }
    }

    // A running attempt's session is opened once (by the sweep or the relay, whichever comes first), counted at its
    // whole cap while open; once the step is no longer running the sweep ends it, and its settled usage is what fx
    // counted.
    #[test]
    fn a_session_is_opened_once_and_ended_with_its_settled_usage() {
        let rig = Rig::new();
        rig.sessions.sweep();
        rig.sessions.ensure(&attempt()).unwrap();
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("open").len(), 1, "opened once");
        assert_eq!(rig.lease(0).spend_cap_usd, 0.5);
        assert_eq!(rig.sessions.settled(&attempt()), None, "not while open");
        assert_eq!(rig.sessions.charged_usd(&attempt()), 0.5, "its whole cap while open");
        rig.source.running.lock().unwrap().clear();
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("end").len(), 1);
        let settled = rig.sessions.settled(&attempt()).unwrap();
        assert_eq!(settled["cost_usd"], 0.1);
        assert_eq!(
            (settled["requests"].clone(), settled["sessions"].clone()),
            (json!(2), json!(1))
        );
        assert_eq!(settled["capped"], false);
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("end").len(), 1, "ended once");
        let other = AttemptRef {
            step_id: "job-9".into(),
            attempt: 1,
        };
        assert!(rig.sessions.ensure(&other).is_err(), "no replay runs at that attempt");
    }

    // A replay's terms are clamped to its provider's: the cap to its largest, the models to its allowlist; a replay
    // left with no model is not leased a key.
    #[test]
    fn the_terms_are_clamped_to_the_providers_cap_and_models() {
        let rig = Rig::new();
        *rig.source.running.lock().unwrap() = vec![(
            attempt(),
            Some(Terms {
                provider: "p".into(),
                models: vec!["small".into(), "huge".into()],
                spend_cap_usd: 50.0,
            }),
        )];
        rig.sessions.ensure(&attempt()).unwrap();
        let lease = rig.lease(0);
        assert_eq!((lease.spend_cap_usd, lease.models), (1.0, vec!["small".to_string()]));
        let next = AttemptRef {
            step_id: "job-2".into(),
            attempt: 1,
        };
        rig.source.running.lock().unwrap().push((
            next.clone(),
            Some(Terms {
                provider: "p".into(),
                models: vec!["huge".into()],
                spend_cap_usd: 0.5,
            }),
        ));
        let e = rig.sessions.ensure(&next).unwrap_err();
        assert!(e.contains("no model"), "{e}");
        assert_eq!(rig.fx.ops("open").len(), 1);
    }

    // When custody is no longer isolated, every open session is ended, and nothing is opened.
    #[test]
    fn every_session_is_ended_when_custody_is_not_isolated() {
        let rig = Rig::new();
        let second = AttemptRef {
            step_id: "job-2".into(),
            attempt: 1,
        };
        rig.source.running.lock().unwrap().push((second.clone(), Some(terms())));
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("open").len(), 2);
        rig.source.isolated.store(false, std::sync::atomic::Ordering::SeqCst);
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("end").len(), 2, "both ended");
        assert!(rig.sessions.settled(&attempt()).is_some() && rig.sessions.settled(&second).is_some());
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("open").len(), 2, "nothing opened again");
    }

    // An `end` fx does not answer is tried again on the next sweep; until then the session counts its whole cap and
    // nothing is settled.
    #[test]
    fn an_unanswered_end_is_retried_and_counts_the_whole_cap_until_then() {
        let mut rig = Rig::new();
        rig.sessions.ensure(&attempt()).unwrap();
        rig.source.running.lock().unwrap().clear();
        rig.stop_fx();
        rig.sessions.sweep();
        assert_eq!(rig.sessions.settled(&attempt()), None);
        assert_eq!(rig.sessions.charged_usd(&attempt()), 0.5);
        rig.start_fx();
        rig.sessions.sweep();
        assert_eq!(rig.fx.ops("end").len(), 1, "the retry reached fx");
        assert_eq!(rig.sessions.settled(&attempt()).unwrap()["cost_usd"], 0.1);
        assert_eq!(rig.sessions.charged_usd(&attempt()), 0.1);
    }

    // One spend cap holds for an attempt across its leases: a new lease gets what the earlier sessions left. When fx
    // restarts (another boot id), the session it held is gone: it counts its whole cap, unknown usage, and the attempt
    // is settled with every session added up; with nothing left of the cap, no new lease is issued.
    #[test]
    fn a_restart_settles_the_session_at_its_cap_and_a_new_lease_gets_what_remains() {
        let rig = Rig::new();
        rig.sessions.ensure(&attempt()).unwrap();
        let running = rig.source.running();
        rig.source.running.lock().unwrap().clear();
        rig.sessions.sweep();
        assert_eq!(rig.sessions.settled(&attempt()).unwrap()["cost_usd"], 0.1);
        *rig.source.running.lock().unwrap() = running;
        rig.sessions.ensure(&attempt()).unwrap();
        let second = rig.lease(1);
        assert!((second.spend_cap_usd - 0.4).abs() < 1e-9, "{}", second.spend_cap_usd);
        *rig.fx.boot.lock().unwrap() = "boot-2".into();
        rig.sessions.sweep();
        let settled = rig.sessions.settled(&attempt()).unwrap();
        assert!((settled["cost_usd"].as_f64().unwrap() - 0.5).abs() < 1e-9, "{settled}");
        assert_eq!(
            (settled["capped"].clone(), settled["sessions"].clone()),
            (json!(true), json!(2))
        );
        let e = rig.sessions.ensure(&attempt()).unwrap_err();
        assert!(e.contains("spent"), "{e}");
        assert_eq!(rig.fx.ops("open").len(), 2, "no third lease");
    }

    // Settled usage is kept in memory for a while only; the journal keeps it after that.
    #[test]
    fn settled_usage_is_evicted_by_age_and_read_back_from_the_journal() {
        let rig = Rig::new();
        rig.sessions.ensure(&attempt()).unwrap();
        rig.source.running.lock().unwrap().clear();
        rig.sessions.sweep();
        let settled = rig.sessions.settled(&attempt()).unwrap();
        rig.source
            .now
            .fetch_add(SETTLED_KEEP_US + 1, std::sync::atomic::Ordering::SeqCst);
        rig.sessions.sweep();
        assert!(rig.sessions.accounts().attempts.is_empty(), "evicted");
        assert_eq!(rig.sessions.settled(&attempt()), Some(settled));
    }

    // No lock is held while fx is called: while one attempt's open waits on fx, another's account is read at once.
    #[test]
    fn no_lock_is_held_while_fx_is_called() {
        let rig = Arc::new(Rig::new());
        *rig.fx.open_delay.lock().unwrap() = Duration::from_millis(600);
        let opening = {
            let rig = rig.clone();
            std::thread::spawn(move || rig.sessions.ensure(&attempt()))
        };
        std::thread::sleep(Duration::from_millis(150));
        let started = std::time::Instant::now();
        let _ = rig.sessions.charged_usd(&attempt());
        let _ = rig.sessions.settled(&attempt());
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "{:?}",
            started.elapsed()
        );
        opening.join().unwrap().unwrap();
    }

    // An attempt closed while one of its sessions is opening: the open that returns after the close ends the session it
    // opened and answers that the replicate's session has ended, so no session of a closed attempt stays open.
    #[test]
    fn a_session_that_opens_after_its_attempt_closed_is_ended_at_once() {
        let rig = Arc::new(Rig::new());
        *rig.fx.open_delay.lock().unwrap() = Duration::from_millis(500);
        let opening = {
            let rig = rig.clone();
            std::thread::spawn(move || rig.sessions.ensure_for(&attempt(), Some(0)))
        };
        std::thread::sleep(Duration::from_millis(150));
        rig.sessions.close_attempt(&attempt());
        let e = opening.join().unwrap().unwrap_err();
        assert!(e.contains("ended"), "{e}");
        assert_eq!(rig.fx.ops("open").len(), 1);
        assert_eq!(
            rig.fx.ops("end").len(),
            2,
            "the close's end and the late open's own end"
        );
        let account = rig.sessions.accounts().attempts.get(&attempt()).cloned().unwrap();
        assert!(account.open_cap_usd.is_none(), "nothing is left open: {account:?}");
    }

    impl Rig {
        /// The controller restarted: a new process meets the same journal, and its custody process (its child) is a
        /// new start holding no session.
        fn restart(&mut self) {
            self.restart_controller();
            *self.fx.boot.lock().unwrap() = "boot-after-restart".into();
            *self.fx.end.lock().unwrap() = json!({"ok": false, "error": "the session is not open"});
        }

        /// The controller restarted on its own: a new process meets the same journal, and the custody process (one in
        /// the same process, or one that outlived it) is the same start, holding its sessions.
        fn restart_controller(&mut self) {
            self.sessions = FxSessions::new(
                self.config.clone(),
                kordlet_testkit::sut::test_grant(),
                Box::new(self.source.clone()),
            );
        }
    }

    // A controller restart neither leases a running attempt its whole cap again nor loses its settled cost: the
    // session it held open was journaled at its whole cap before it was opened, so after the restart it counts that
    // cap, the next lease gets only what remains, and the settled usage is read back from the journal.
    #[test]
    fn a_controller_restart_keeps_the_attempts_spend_and_settled_usage() {
        let mut rig = Rig::new();
        rig.sessions.ensure(&attempt()).unwrap();
        let journaled = rig.source.journaled(&attempt()).unwrap();
        assert_eq!(journaled.open_cap_usd, Some(0.5), "journaled before it was opened");
        rig.restart();
        assert_eq!(
            rig.sessions.charged_usd(&attempt()),
            0.5,
            "the forgotten session counts its cap"
        );
        let e = rig.sessions.ensure(&attempt()).unwrap_err();
        assert!(e.contains("spent"), "{e}");
        assert_eq!(rig.fx.ops("open").len(), 1, "never leased its whole cap again");
        let settled = rig.sessions.settled(&attempt()).unwrap();
        assert_eq!(
            (settled["capped"].clone(), settled["sessions"].clone()),
            (json!(true), json!(1))
        );
        // A settled cost survives the next restart as it was.
        rig.restart();
        assert_eq!(rig.sessions.settled(&attempt()), Some(settled));
    }

    // A session that could not be journaled is not opened: nothing reaches fx.
    #[test]
    fn a_session_is_not_opened_unless_its_cap_is_journaled_first() {
        let rig = Rig::new();
        rig.source
            .refuse_records
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let e = rig.sessions.ensure(&attempt()).unwrap_err();
        assert!(e.contains("journaled"), "{e}");
        assert!(rig.fx.ops("open").is_empty());
        assert_eq!(rig.sessions.charged_usd(&attempt()), 0.0);
    }

    // Each replicate's session is ended at its worker's report and settles as that replicate's usage; the next
    // replicate is leased what remains; the open names the boot id checked just before.
    #[test]
    fn a_replicates_end_settles_its_own_usage_and_the_open_names_the_boot() {
        let rig = Rig::new();
        rig.sessions.ensure(&attempt()).unwrap();
        assert_eq!(rig.fx.ops("open")[0]["boot"], "boot-1");
        let first = rig.sessions.end_replicate(&attempt(), 0);
        assert_eq!(first["cost_usd"], 0.1);
        assert_eq!(
            rig.sessions.end_replicate(&attempt(), 0),
            first,
            "kept, not ended twice"
        );
        assert_eq!(rig.fx.ops("end").len(), 1);
        let e = rig.sessions.ensure_for(&attempt(), Some(0)).unwrap_err();
        assert!(e.contains("ended"), "an ended replicate's turn reopens nothing: {e}");
        assert_eq!(rig.fx.ops("open").len(), 1);
        rig.sessions.ensure_for(&attempt(), Some(1)).unwrap();
        assert!((rig.lease(1).spend_cap_usd - 0.4).abs() < 1e-9);
        *rig.fx.end.lock().unwrap() = json!({"ok": true, "usage": {"requests": 1, "cost_usd": 0.05}});
        assert_eq!(rig.sessions.end_replicate(&attempt(), 1)["cost_usd"], 0.05);
        let journaled = rig.source.journaled(&attempt()).unwrap();
        assert_eq!(journaled.replicates.len(), 2);
        assert!((journaled.spent_usd - 0.15).abs() < 1e-9);
        // Before an oracle goes out the attempt is closed: an open session is ended, and no turn of any replicate
        // opens one again.
        rig.sessions.ensure_for(&attempt(), Some(2)).unwrap();
        let opens = rig.fx.ops("open").len();
        rig.sessions.close_attempt(&attempt());
        assert_eq!(rig.fx.ops("end").len(), 3, "the open session was ended");
        for replicate in [Some(2), Some(3), None] {
            assert!(rig.sessions.ensure_for(&attempt(), replicate).is_err(), "{replicate:?}");
        }
        assert_eq!(rig.fx.ops("open").len(), opens, "nothing reopened");
    }

    /// Production terms of provider `p`: the account `metered-p`, a step cap of $2, a card run cap of $3, a day cap of
    /// $0.8 and two turns an attempt.
    fn production() -> ProductionTerms {
        ProductionTerms {
            account: "metered-p".into(),
            step_cap_usd: 2.0,
            card_cap_usd: 3.0,
            day_cap_usd: Some(0.8),
            month_cap_usd: None,
            max_turns: 2,
        }
    }

    /// The rig's sessions again, provider `p` carrying production turns on `terms`; no replay runs.
    fn with_production(rig: &Rig, terms: Option<ProductionTerms>) -> FxSessions {
        let mut config = rig.config.clone();
        config.providers.get_mut("p").unwrap().production = terms;
        rig.source.running.lock().unwrap().clear();
        rig.source.production.lock().unwrap().push(attempt());
        FxSessions::new(config, kordlet_testkit::sut::test_grant(), Box::new(rig.source.clone()))
    }

    // A production lease gets the lowest of what is left of each cap: the step's (its other attempts and this one),
    // the attempt's, the card run's (the account's own card cap when lower), the account's day and month; a cap that
    // is spent is named, with the owner's action.
    #[test]
    fn a_production_lease_gets_the_lowest_cap_left() {
        let rig = Rig::new();
        let provider = rig.config.providers["p"].clone();
        let terms = production();
        let none = ProductionFacts::default();
        assert_eq!(
            production_cap(&provider, &terms, &none, 0.0, 0.0).unwrap(),
            0.8,
            "the day's"
        );
        let caps = ProductionFacts {
            account_caps: BTreeMap::from([("day".to_string(), 0.6), ("card".to_string(), 0.4)]),
            ..ProductionFacts::default()
        };
        assert!(
            (production_cap(&provider, &terms, &caps, 0.0, 0.0).unwrap() - 0.4).abs() < 1e-9,
            "the account's card cap"
        );
        let spent = ProductionFacts {
            step_other_usd: 1.7,
            ..ProductionFacts::default()
        };
        assert!((production_cap(&provider, &terms, &spent, 0.1, 0.0).unwrap() - 0.2).abs() < 1e-9);
        let why = production_cap(&provider, &terms, &spent, 0.3, 0.0).unwrap_err();
        assert!(
            why.contains("the step's spend cap of $2.00 is spent") && why.contains("Owner action"),
            "{why}"
        );
        let day = ProductionFacts {
            account: kordlet_domain::command::system::AccountSpend {
                day_usd: 0.8,
                month_usd: 0.8,
                total_usd: 5.0,
            },
            ..ProductionFacts::default()
        };
        assert!(
            production_cap(&provider, &terms, &day, 0.0, 0.0)
                .unwrap_err()
                .contains("day spend cap")
        );
        let run = ProductionFacts {
            run_other_usd: 3.0,
            ..ProductionFacts::default()
        };
        assert!(
            production_cap(&provider, &terms, &run, 0.0, 0.0)
                .unwrap_err()
                .contains("card run's spend cap")
        );
    }

    // A production attempt's session is opened by its first turn, not by the sweep, through the provider the worker
    // names: journaled at its whole cap with its account first, leased the turn's model alone and the lowest
    // cap left; each turn goes to fx for that attempt's session with no key, at most `max_turns` of them. It stays open
    // while the step runs, and once it stops the sweep ends it and settles it at what fx counted, turns included.
    #[test]
    fn a_production_attempts_session_is_opened_by_its_first_turn_and_settled_when_the_step_stops() {
        let rig = Rig::new();
        let sessions = with_production(&rig, Some(production()));
        sessions.sweep();
        assert!(rig.fx.ops("open").is_empty(), "the sweep opens no production session");
        let body = json!({"model": "small", "messages": []});
        let answer = sessions
            .production_turn(&attempt(), "p", &body, Duration::from_secs(5))
            .unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        let lease = rig.lease(0);
        assert_eq!(lease.spend_cap_usd, 0.8);
        assert_eq!(lease.models, vec!["small".to_string()], "the turn's model alone");
        assert_eq!(lease.session_id, kordlet_exec::broker::session_for(&attempt()));
        let turn = &rig.fx.ops("turn")[0];
        assert_eq!(turn["session"], kordlet_exec::broker::session_for(&attempt()));
        assert_eq!(turn["attempt"], json!({"step_id": "job-1", "attempt": 2}));
        assert_eq!(turn["body"], body);
        assert!(!turn.to_string().contains(CANARY), "no key in a turn");
        let record = rig.source.journal.lock().unwrap()[&attempt()].clone();
        assert_eq!(
            (
                record["kind"].clone(),
                record["account"].clone(),
                record["provider"].clone()
            ),
            (json!("production"), json!("metered-p"), json!("p"))
        );
        assert_eq!(record["open_cap_usd"], 0.8);
        sessions.sweep();
        assert!(rig.fx.ops("end").is_empty(), "open while the step runs");
        sessions
            .production_turn(&attempt(), "p", &body, Duration::from_secs(5))
            .unwrap();
        let why = sessions
            .production_turn(&attempt(), "p", &body, Duration::from_secs(5))
            .unwrap_err();
        assert!(why.contains("turn budget of 2"), "{why}");
        assert_eq!(rig.fx.ops("turn").len(), 2);
        assert_eq!(rig.fx.ops("open").len(), 1, "opened once");
        rig.source.production.lock().unwrap().clear();
        sessions.sweep();
        assert_eq!(rig.fx.ops("end").len(), 1);
        let record = rig.source.journal.lock().unwrap()[&attempt()].clone();
        assert_eq!(
            (
                record["spent_usd"].clone(),
                record["open_cap_usd"].clone(),
                record["turns"].clone()
            ),
            (json!(0.1), Value::Null, json!(2))
        );
    }

    // No production turn is brokered on shared custody, through a provider the controller does not know or that has
    // no production terms, for a step that is not a running production step, or once a cap is spent; each refusal is
    // in plain words, the custody ones naming the owner's action. The readiness check says the same without a turn,
    // and checks the model against the allowlist.
    #[test]
    fn a_production_turn_is_refused_with_the_owner_action() {
        let rig = Rig::new();
        let body = json!({"model": "small", "messages": []});
        let wait = Duration::from_secs(5);
        let off = with_production(&rig, None);
        let why = off.production_turn(&attempt(), "p", &body, wait).unwrap_err();
        assert!(
            why.contains("[custody.providers.p.production]") && why.contains("Owner action"),
            "{why}"
        );
        assert!(off.production_ready("p", "small").is_err());
        let sessions = with_production(&rig, Some(production()));
        assert!(sessions.production_ready("p", "small").is_ok());
        assert!(
            sessions
                .production_ready("p", "huge")
                .unwrap_err()
                .contains("does not allow model")
        );
        let why = sessions.production_turn(&attempt(), "q", &body, wait).unwrap_err();
        assert!(
            why.contains("no custody provider `q`") && why.contains("Owner action"),
            "{why}"
        );
        let other = AttemptRef {
            step_id: "job-9".into(),
            attempt: 1,
        };
        assert!(
            sessions
                .production_turn(&other, "p", &body, wait)
                .unwrap_err()
                .contains("no API-loop production")
        );
        rig.source.facts.lock().unwrap().step_other_usd = 2.0;
        assert!(
            sessions
                .production_turn(&attempt(), "p", &body, wait)
                .unwrap_err()
                .contains("spend cap")
        );
        rig.source.facts.lock().unwrap().step_other_usd = 0.0;
        rig.source.isolated.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            sessions.production_turn(&attempt(), "p", &body, wait).unwrap_err(),
            SHARED_CUSTODY_REFUSAL
        );
        assert_eq!(
            sessions.production_ready("p", "small").unwrap_err(),
            SHARED_CUSTODY_REFUSAL
        );
        assert!(SHARED_CUSTODY_REFUSAL.contains("Owner action") && NO_CUSTODY_REFUSAL.contains("Owner action"));
        assert!(
            rig.fx.ops("open").is_empty() && rig.fx.ops("turn").is_empty(),
            "nothing reached fx"
        );
    }

    // What a production lease's caps read from the journal: the step's other attempts, its run's other steps, the
    // account's ledger and its own caps; nothing for a step that is not a running API-loop production step.
    #[test]
    fn the_production_facts_are_read_from_the_journal() {
        let mut view = kordlet_domain::view::MemView::new();
        let step = |id: &str, harness: &str, status: &str, attempt: i64, spend: Value| {
            kordlet_domain::entities::step::Step::from_v1(&json!({"id": id, "run_id": "run-1", "project": "demo",
                "stage": "implement", "status": status, "attempt": attempt, "harness": harness,
                kordlet_domain::command::system::CUSTODY_SPEND_FIELD: spend}))
            .unwrap()
        };
        view.put(&step(
            "job-1",
            "api-loop",
            "running",
            2,
            json!({"1": {"spent_usd": 0.5}, "2": {"spent_usd": 0.0, "open_cap_usd": 1.0}}),
        ));
        view.put(&step(
            "job-2",
            "api-loop",
            "succeeded",
            1,
            json!({"1": {"spent_usd": 0.25}}),
        ));
        view.put(&step("job-3", "codex", "running", 1, json!({})));
        let now = kordlet_types::TsUs(1_800_000_000_000_000);
        let facts = production_facts(&view, &attempt(), "metered-p", now).unwrap();
        assert_eq!((facts.step_other_usd, facts.run_other_usd), (0.5, 0.25));
        assert_eq!(running_production(&view), vec![attempt()]);
        let codex = AttemptRef {
            step_id: "job-3".into(),
            attempt: 1,
        };
        assert!(production_facts(&view, &codex, "metered-p", now).is_none());
        let stale = AttemptRef {
            step_id: "job-1".into(),
            attempt: 1,
        };
        assert!(
            production_facts(&view, &stale, "metered-p", now).is_none(),
            "not its current attempt"
        );
    }

    /// A rig whose provider `p` carries production turns on `terms` (also after a restart of its controller), with
    /// the attempt running as an API-loop production step and no replay.
    fn production_rig(terms: ProductionTerms) -> Rig {
        let mut rig = Rig::new();
        rig.config.providers.get_mut("p").unwrap().production = Some(terms);
        rig.source.running.lock().unwrap().clear();
        rig.source.production.lock().unwrap().push(attempt());
        rig.restart_controller();
        rig
    }

    fn turn_body(model: &str) -> Value {
        json!({"model": model, "messages": []})
    }

    fn record(rig: &Rig) -> Value {
        rig.source.journal.lock().unwrap()[&attempt()].clone()
    }

    /// Production terms whose lowest cap is the provider's per-attempt `max_spend_cap_usd` ($1): no day cap.
    fn attempt_capped() -> ProductionTerms {
        ProductionTerms {
            day_cap_usd: None,
            max_turns: 10,
            ..production()
        }
    }

    // BROKER-PROD-01: two first turns of two steps of one account at once share the account's day cap: the account's
    // lock spans reading the journal's caps through journaling the open record, so the second reads the first's open
    // record and is refused, and only one session is opened.
    #[test]
    fn two_first_turns_of_one_account_at_once_never_both_get_the_whole_cap() {
        let rig = production_rig(production());
        let second = AttemptRef {
            step_id: "job-2".into(),
            attempt: 1,
        };
        rig.source.production.lock().unwrap().push(second.clone());
        rig.source.ledger_facts.store(true, std::sync::atomic::Ordering::SeqCst);
        *rig.source.facts_delay.lock().unwrap() = Duration::from_millis(300);
        let rig = Arc::new(rig);
        let turns: Vec<_> = [attempt(), second]
            .into_iter()
            .map(|a| {
                let rig = rig.clone();
                std::thread::spawn(move || {
                    rig.sessions
                        .production_turn(&a, "p", &turn_body("small"), Duration::from_secs(10))
                })
            })
            .collect();
        let results: Vec<_> = turns.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
        let refused = results.iter().find_map(|r| r.clone().err()).unwrap();
        assert!(refused.contains("day spend cap of $0.80 is spent"), "{refused}");
        assert_eq!(rig.fx.ops("open").len(), 1, "one session opened");
    }

    // BROKER-PROD-01: a controller restart mid-step while the custody process keeps running (the same boot id) takes
    // the open session back as it is: the next turn is relayed on it, no new lease is issued even though the first
    // lease took the attempt's whole cap, and once the step stops the sweep settles it at what fx counted.
    #[test]
    fn a_controller_restart_mid_step_takes_back_the_session_fx_still_holds() {
        let mut rig = production_rig(attempt_capped());
        let wait = Duration::from_secs(5);
        rig.sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap();
        assert_eq!(rig.lease(0).spend_cap_usd, 1.0, "the attempt's whole cap");
        assert_eq!(record(&rig)["boot"], "boot-1", "the open record names fx's start");
        rig.restart_controller();
        let answer = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!((rig.fx.ops("open").len(), rig.fx.ops("turn").len()), (1, 2));
        assert!(rig.fx.ops("end").is_empty(), "the session was not ended");
        let open = record(&rig);
        assert_eq!(
            (
                open["open_cap_usd"].clone(),
                open["spent_usd"].clone(),
                open["turns"].clone()
            ),
            (json!(1.0), json!(0.0), json!(2))
        );
        rig.source.production.lock().unwrap().clear();
        rig.sessions.sweep();
        let settled = record(&rig);
        assert_eq!(
            (settled["open_cap_usd"].clone(), settled["spent_usd"].clone()),
            (Value::Null, json!(0.1))
        );
    }

    // BROKER-PROD-01: when the custody process restarted too, the session it lost counts its whole cap (its usage is
    // unknown) against the step's, the card run's and the account's caps, but the step still has budget, so the next
    // turn opens a new session rather than failing on the attempt's own cap.
    #[test]
    fn a_session_lost_with_an_fx_restart_counts_its_cap_but_does_not_fail_a_step_with_budget() {
        let mut rig = production_rig(attempt_capped());
        let wait = Duration::from_secs(5);
        rig.sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap();
        rig.restart();
        let answer = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(rig.fx.ops("open").len(), 2, "a new session");
        assert_eq!(rig.lease(1).spend_cap_usd, 1.0, "the step's $2 less the lost $1");
        let now = record(&rig);
        assert_eq!(
            (
                now["spent_usd"].clone(),
                now["lost_usd"].clone(),
                now["capped"].clone(),
                now["open_cap_usd"].clone()
            ),
            (json!(1.0), json!(1.0), json!(true), json!(1.0))
        );
        assert_eq!(now["boot"], "boot-after-restart");
        // With the step's cap spent by the lost session and the new one, nothing more is leased.
        *rig.fx.end.lock().unwrap() = json!({"ok": true, "usage": {"requests": 1, "cost_usd": 0.05}});
        rig.source.production.lock().unwrap().clear();
        rig.sessions.sweep();
        rig.source.production.lock().unwrap().push(attempt());
        rig.source.facts.lock().unwrap().step_other_usd = 0.95;
        let why = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap_err();
        assert!(why.contains("the step's spend cap of $2.00 is spent"), "{why}");
    }

    // BROKER-PROD-01: a step that stopped while the controller was down is ended and settled by the first sweep after
    // the restart, from the journal's list of open production records: at what fx counted while fx kept running, at
    // the whole cap when fx restarted and lost it.
    #[test]
    fn the_sweep_after_a_restart_settles_an_open_session_whose_step_stopped() {
        for fx_restarted in [false, true] {
            let mut rig = production_rig(attempt_capped());
            rig.sessions
                .production_turn(&attempt(), "p", &turn_body("small"), Duration::from_secs(5))
                .unwrap();
            if fx_restarted {
                rig.restart();
            } else {
                rig.restart_controller();
            }
            rig.source.production.lock().unwrap().clear();
            rig.sessions.sweep();
            let settled = record(&rig);
            assert_eq!(settled["open_cap_usd"], Value::Null, "{fx_restarted}: {settled}");
            let (spent, capped) = if fx_restarted { (1.0, true) } else { (0.1, false) };
            assert_eq!(
                (settled["spent_usd"].clone(), settled["capped"].clone()),
                (json!(spent), json!(capped)),
                "{fx_restarted}"
            );
            assert_eq!(rig.fx.ops("end").len(), 1, "{fx_restarted}");
        }
    }

    // BROKER-PROD-01: each relayed turn is journaled, so a controller restart does not refill the attempt's turn
    // budget.
    #[test]
    fn the_turn_budget_survives_a_controller_restart() {
        let mut rig = production_rig(production());
        let wait = Duration::from_secs(5);
        for _ in 0..2 {
            rig.sessions
                .production_turn(&attempt(), "p", &turn_body("small"), wait)
                .unwrap();
        }
        assert_eq!(record(&rig)["turns"], 2);
        rig.restart_controller();
        let why = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap_err();
        assert!(why.contains("turn budget of 2"), "{why}");
        assert_eq!(rig.fx.ops("turn").len(), 2);
    }

    // BROKER-PROD-01: a turn whose session took longer than its wait to open is not sent to fx at all (the route has
    // stopped waiting for it); the next turn is relayed on the session that opened.
    #[test]
    fn a_turn_that_timed_out_while_its_session_opened_is_not_sent() {
        let rig = production_rig(production());
        *rig.fx.open_delay.lock().unwrap() = Duration::from_millis(400);
        let why = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("small"), Duration::from_millis(200))
            .unwrap_err();
        assert!(why.contains("longer than its timeout"), "{why}");
        assert!(rig.fx.ops("turn").is_empty(), "nothing reached the provider");
        rig.sessions
            .production_turn(&attempt(), "p", &turn_body("small"), Duration::from_secs(5))
            .unwrap();
        assert_eq!((rig.fx.ops("open").len(), rig.fx.ops("turn").len()), (1, 1));
    }

    // BROKER-PROD-01: a production attempt is bound to the model its first turn names (its lease allows only that
    // one) and to its provider; a model off the provider's allowlist opens nothing.
    #[test]
    fn a_production_attempt_is_bound_to_its_first_turns_model() {
        let rig = production_rig(attempt_capped());
        let wait = Duration::from_secs(5);
        let why = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("huge"), wait)
            .unwrap_err();
        assert!(why.contains("does not allow model `huge`"), "{why}");
        assert!(rig.fx.ops("open").is_empty());
        rig.sessions
            .production_turn(&attempt(), "p", &turn_body("small"), wait)
            .unwrap();
        assert_eq!(rig.lease(0).models, vec!["small".to_string()]);
        let why = rig
            .sessions
            .production_turn(&attempt(), "p", &turn_body("large"), wait)
            .unwrap_err();
        assert!(why.contains("use model `small`"), "{why}");
        assert_eq!(record(&rig)["model"], "small");
        assert_eq!(rig.fx.ops("turn").len(), 1);
    }
}
