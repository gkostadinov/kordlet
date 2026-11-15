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
//! The service opens on a sweep every [`SWEEP`], and the relay of a turn asks it first ([`FxSessions::ensure`]), so a
//! worker's first turn never waits for the sweep. Each ended session's settled usage, as `fx` counted it, is kept for
//! the eval role ([`FxSessions::settled`]): a replay's cost is that, never what the worker reported. When custody is not
//! isolated, nothing is opened and every open session is ended.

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

/// What the controller knows of the custody process: its control socket, its public key, the custody store the
/// controller reads metered keys from, and each provider's slot and price.
#[derive(Debug, Clone, PartialEq)]
pub struct CustodyConfig {
    pub fx_socket: PathBuf,
    pub fx_seal_key: kordlet_secrets::seal::SealKey,
    pub store_dir: PathBuf,
    pub providers: BTreeMap<String, ProviderTerms>,
}

/// A provider's custody slot and its models' price.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderTerms {
    pub slot: String,
    pub price: Price,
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

/// Opens `attempt`'s session in the custody process with a lease of `terms`, at `now_us`: the key read from the custody
/// store's slot of the provider (only while `isolated`), sealed to `fx`'s key, and the frame handed to `fx`. An attempt
/// whose session is open already counts as opened.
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

/// Ends `attempt`'s session in the custody process: its settled usage, or `None` when it was not open.
pub fn end(config: &CustodyConfig, attempt: &AttemptRef) -> Option<Value> {
    let endpoint = kordlet_net::ipc::Endpoint::Unix(config.fx_socket.clone());
    let session = kordlet_exec::broker::session_for(attempt);
    let answer = kordlet_net::ipc::call(&endpoint, &json!({"op": "end", "session": session})).ok()?;
    (answer.get("ok") == Some(&Value::Bool(true))).then(|| answer.get("usage").cloned().unwrap_or(Value::Null))
}

/// The controller's custody sessions: the ones it opened, and the settled usage of the ones it ended.
pub struct FxSessions {
    config: CustodyConfig,
    grant: LiveGrant,
    handle: crate::Handle,
    opened: Mutex<std::collections::HashMap<AttemptRef, ()>>,
    settled: Mutex<std::collections::HashMap<AttemptRef, Value>>,
}

impl FxSessions {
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

    /// Opens `attempt`'s session now unless it is open: only for a running replay step at that attempt whose
    /// document holds lease terms. The relay of a turn calls it first.
    pub fn ensure(&self, attempt: &AttemptRef) -> Result<(), String> {
        let mut opened = self.opened.lock().unwrap_or_else(|p| p.into_inner());
        if opened.contains_key(attempt) {
            return Ok(());
        }
        let live = self.handle.live();
        let (_, terms) = running_replays(&*live)
            .into_iter()
            .find(|(a, _)| a == attempt)
            .ok_or("no replay step is running at this attempt")?;
        let terms = terms.ok_or("the replay step holds no lease terms")?;
        open(
            &self.config,
            &self.grant,
            self.isolation(),
            attempt,
            &terms,
            self.now_us(),
        )?;
        opened.insert(attempt.clone(), ());
        Ok(())
    }

    /// The settled usage of `attempt`'s session, once it has ended: what the custody process counted.
    pub fn settled(&self, attempt: &AttemptRef) -> Option<Value> {
        self.settled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(attempt)
            .cloned()
    }

    /// One sweep: opens the running replay attempts' sessions, and ends the opened ones that are no longer running
    /// (or all of them when custody is not isolated).
    pub fn sweep(&self) {
        let live = self.handle.live();
        let running = running_replays(&*live);
        let isolated = self.isolation() == kordlet_secrets::custody::CustodyIsolation::Isolated;
        let gone: Vec<AttemptRef> = {
            let opened = self.opened.lock().unwrap_or_else(|p| p.into_inner());
            opened
                .keys()
                .filter(|a| !isolated || !running.iter().any(|(r, _)| r == *a))
                .cloned()
                .collect()
        };
        for attempt in gone {
            let usage = end(&self.config, &attempt);
            self.opened.lock().unwrap_or_else(|p| p.into_inner()).remove(&attempt);
            let mut settled = self.settled.lock().unwrap_or_else(|p| p.into_inner());
            settled.insert(attempt, usage.unwrap_or(Value::Null));
            while settled.len() > MAX_SETTLED {
                let first = settled.keys().next().cloned();
                if let Some(first) = first {
                    settled.remove(&first);
                }
            }
        }
        if !isolated {
            return;
        }
        for (attempt, _) in running {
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
    let sessions = Arc::new(FxSessions {
        config,
        grant: deps.grant.clone(),
        handle: deps.handle.clone(),
        opened: Default::default(),
        settled: Default::default(),
    });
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
}
