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
//! session counts its whole cap. Settled usage is kept for [`SETTLED_KEEP_US`] (at most [`MAX_SETTLED`]). When custody
//! is not isolated, nothing is opened and every open session is ended. No lock is held while the custody process is
//! called.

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
/// may name.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderTerms {
    pub slot: String,
    pub price: Price,
    pub max_spend_cap_usd: f64,
    pub models: Vec<String>,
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

/// The running replay attempts, each with its terms (`None` when its document holds none).
pub fn running_replays(view: &dyn View) -> Vec<(AttemptRef, Option<Terms>)> {
    view.running_steps()
        .into_iter()
        .filter(|s| s.stage() == REPLAY_STAGE)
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
/// and the frame handed to `fx`. An attempt whose session is open already counts as opened.
pub fn open(
    config: &CustodyConfig,
    grant: &LiveGrant,
    isolation: kordlet_secrets::custody::CustodyIsolation,
    attempt: &AttemptRef,
    terms: &Terms,
    now_us: i64,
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
    let answer = kordlet_net::ipc::call(&endpoint, &json!({"op": "open", "lease": frame}))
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

/// What the controller knows of one attempt's custody sessions.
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
}

impl AttemptAccount {
    /// What the attempt counts as spent now: its ended sessions, and the whole cap of the open one.
    pub fn charged_usd(&self) -> f64 {
        self.spent_usd + self.open_cap_usd.unwrap_or(0.0)
    }

    fn settle(&mut self, usage: Option<&Value>, now_us: i64) {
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
            }
            None => {
                self.spent_usd += cap;
                self.capped = true;
            }
        }
    }

    /// The settled usage: every session's, added up.
    pub fn usage(&self) -> Value {
        json!({"requests": self.requests, "input_tokens": self.input_tokens, "output_tokens": self.output_tokens,
            "cost_usd": self.spent_usd, "capped": self.capped, "sessions": self.sessions})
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
    /// counts its whole cap.
    fn observe_boot(&mut self, boot: &str, now_us: i64) {
        if self.boot.as_deref() == Some(boot) {
            return;
        }
        if self.boot.is_some() {
            for account in self.attempts.values_mut().filter(|a| a.open_cap_usd.is_some()) {
                account.settle(None, now_us);
            }
        }
        self.boot = Some(boot.to_string());
    }

    /// Drops the settled accounts older than [`SETTLED_KEEP_US`], then the oldest beyond [`MAX_SETTLED`].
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

/// What the custody sessions read from the controller: the running replay attempts with their terms, the journaled
/// custody fact, and the journal's clock.
pub trait ReplaySource: Send + Sync {
    fn running(&self) -> Vec<(AttemptRef, Option<Terms>)>;
    fn isolation(&self) -> kordlet_secrets::custody::CustodyIsolation;
    fn now_us(&self) -> i64;
}

/// The controller itself as the source.
struct Live(crate::Handle);

impl ReplaySource for Live {
    fn running(&self) -> Vec<(AttemptRef, Option<Terms>)> {
        running_replays(&*self.0.live())
    }

    fn isolation(&self) -> kordlet_secrets::custody::CustodyIsolation {
        let fact = self
            .0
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
        self.0.journal().clock().now().0
    }
}

/// The controller's custody sessions: the ones it opened, and the settled usage of the ones it ended.
pub struct FxSessions {
    config: CustodyConfig,
    grant: LiveGrant,
    source: Box<dyn ReplaySource>,
    accounts: Mutex<Accounts>,
}

impl FxSessions {
    /// The custody sessions of `config`, reading the replays, the custody fact and the clock from `source`.
    pub fn new(config: CustodyConfig, grant: LiveGrant, source: Box<dyn ReplaySource>) -> FxSessions {
        FxSessions {
            config,
            grant,
            source,
            accounts: Default::default(),
        }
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

    /// Asks the custody process for its boot id and takes it in (a restart settles the sessions opened before at
    /// their caps); `false` when it does not answer.
    fn check_boot(&self) -> bool {
        match boot(&self.config) {
            Some(id) => {
                let now = self.now_us();
                self.accounts().observe_boot(&id, now);
                true
            }
            None => false,
        }
    }

    /// Opens `attempt`'s session now unless it is open: only for a running replay step at that attempt whose
    /// document holds lease terms, clamped to its provider's bounds, with what remains of the attempt's cap. The relay
    /// of a turn calls it first.
    pub fn ensure(&self, attempt: &AttemptRef) -> Result<(), String> {
        if !self.check_boot() {
            return Err("the custody process could not be reached".into());
        }
        let spent = {
            let accounts = self.accounts();
            match accounts.attempts.get(attempt) {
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
        // Counted at its whole cap before it is opened, so a session fx opened but did not report is never free.
        let cap = terms.spend_cap_usd;
        {
            let mut accounts = self.accounts();
            let account = accounts.attempts.entry(attempt.clone()).or_default();
            if account.open_cap_usd.is_some() {
                return Ok(());
            }
            account.open_cap_usd = Some(cap);
            account.sessions += 1;
        }
        let opened = open(
            &self.config,
            &self.grant,
            self.isolation(),
            attempt,
            &terms,
            self.now_us(),
        );
        if let Err(why) = opened {
            // Ending it settles it: at its usage if fx holds it after all, at its whole cap if fx did not answer.
            let ended = end(&self.config, attempt);
            let now = self.now_us();
            let mut accounts = self.accounts();
            if let Some(account) = accounts.attempts.get_mut(attempt) {
                match ended {
                    Ended::Usage(usage) => account.settle(Some(&usage), now),
                    Ended::NotOpen => {
                        account.open_cap_usd = None;
                        account.sessions -= 1;
                    }
                    Ended::Unreachable => account.ending = true,
                }
            }
            return Err(why);
        }
        Ok(())
    }

    /// The settled usage of `attempt`'s sessions once every one has ended: what the custody process counted, added up
    /// (`capped` when one's usage was unknown and its whole cap counted).
    pub fn settled(&self, attempt: &AttemptRef) -> Option<Value> {
        let accounts = self.accounts();
        let account = accounts.attempts.get(attempt)?;
        (account.open_cap_usd.is_none() && account.sessions > 0).then(|| account.usage())
    }

    /// What `attempt` counts as spent now, its open session at its whole cap.
    pub fn charged_usd(&self, attempt: &AttemptRef) -> f64 {
        self.accounts()
            .attempts
            .get(attempt)
            .map_or(0.0, AttemptAccount::charged_usd)
    }

    /// One sweep: ends the open sessions that are no longer running (all of them when custody is not isolated) and
    /// those whose `end` was not answered before, then opens the running replay attempts' sessions.
    pub fn sweep(&self) {
        self.check_boot();
        let running = self.source.running();
        let isolated = self.isolation() == kordlet_secrets::custody::CustodyIsolation::Isolated;
        let gone: Vec<AttemptRef> = self
            .accounts()
            .attempts
            .iter()
            .filter(|(r, a)| {
                a.open_cap_usd.is_some() && (a.ending || !isolated || !running.iter().any(|(x, _)| x == *r))
            })
            .map(|(r, _)| r.clone())
            .collect();
        for attempt in gone {
            let ended = end(&self.config, &attempt);
            let now = self.now_us();
            let mut accounts = self.accounts();
            let Some(account) = accounts.attempts.get_mut(&attempt) else {
                continue;
            };
            match ended {
                Ended::Usage(usage) => account.settle(Some(&usage), now),
                Ended::NotOpen => account.settle(None, now),
                Ended::Unreachable => {
                    account.ending = true;
                    tracing::warn!(target: "kordlet::custody", step = %attempt.step_id, attempt = attempt.attempt,
                        "the replay's custody session could not be ended; it counts its whole cap until it is");
                }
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
        Box::new(Live(deps.handle.clone())),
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
        open(&config, &grant, isolated, &attempt(), &terms(), now).unwrap();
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
        let e = open(&config, &grant, shared, &attempt(), &terms(), now).unwrap_err();
        assert!(e.contains("shared"), "{e}");
        let other = Terms {
            provider: "q".into(),
            ..terms()
        };
        assert!(open(&config, &grant, isolated, &attempt(), &other, now).is_err());
        let e = open(&config, &grant, isolated, &attempt(), &terms(), now).unwrap_err();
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
            open(&config, &grant, isolated, &attempt(), &terms(), now),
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
        let e = open(&config, &grant, isolated, &attempt(), &terms(), now).unwrap_err();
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
    }

    impl ReplaySource for Arc<Source> {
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

    // Settled usage is kept for a while only.
    #[test]
    fn settled_usage_is_evicted_by_age() {
        let rig = Rig::new();
        rig.sessions.ensure(&attempt()).unwrap();
        rig.source.running.lock().unwrap().clear();
        rig.sessions.sweep();
        assert!(rig.sessions.settled(&attempt()).is_some());
        rig.source
            .now
            .fetch_add(SETTLED_KEEP_US + 1, std::sync::atomic::Ordering::SeqCst);
        rig.sessions.sweep();
        assert_eq!(rig.sessions.settled(&attempt()), None);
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
}
