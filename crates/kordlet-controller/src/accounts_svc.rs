//! The accounts service: keeps the quota ledger current (`ARCHITECTURE.md` 4.5, P5-02). Flag `QuotaDispatch`.
//!
//! Every [`SWEEP`] it reads the live state and submits `account` commands ([`sweep`], which is pure):
//!
//! - the accounts the owner configured (`accounts` in `controller.json`, [`configured`]) are defined or redefined;
//! - each worker's account observations (`accounts:<worker>`, from its heartbeat: the Claude stream's rate-limit
//!   events, the Codex rate-limit call, broker headers, a `usage_command`; `kordlet_exec::usage`) become window
//!   readings of the accounts bound to it, each applied once and never over a newer one;
//! - a running attempt with no reservation gets one on its binding's account; an ended attempt is trued up;
//! - an attempt that ended on a quota rejection (`quota.window_exhausted`, from the journaled completion) marks its
//!   windows full until the reset it names, or for [`kordlet_domain::sched::quota::REJECTION_PROBE_S`] when it names
//!   none. Recovery requeues such an attempt without spending a retry, and its checkpoint stays;
//! - a queued step whose pinned provider has no headroom on any worker parks until the earliest reset (its
//!   `recovery_not_before`, which every claim honours), and is released early when headroom returns.
//!
//! The account pool is off by default and is for accounts one person holds (`docs/v2/security.md`, "Provider
//! terms"): without `account_pool: true` only the first subscription account of each provider is defined. A
//! configured account never carries a credential: a subscription login lives on its machine and Kordlet never reads,
//! copies or proxies it. With the flag off the service does not start and nothing here runs.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use kordlet_domain::command::account::Cmd;
use kordlet_domain::config::Config;
use kordlet_domain::entities::account::KIND;
use kordlet_domain::sched::quota::{
    self, Ledger, REJECTION_PROBE_S, Window, accounts_of, attempt_key, parked, reserve_pct, step_of_key,
};
use kordlet_domain::{Actor, Command, Submission, View};
use kordlet_types::events::account::{AccountDefined, WindowRead, default_owner_reserve};
use kordlet_types::{Flag, Flags, TsUs, parse_rfc3339};
use serde_json::{Value, json};

/// How often the ledger is brought up to date.
pub const SWEEP: Duration = Duration::from_secs(10);
/// The service's name.
pub const SERVICE: &str = "accounts";

/// Keys that would put a credential into Kordlet's configuration; an account carrying one is refused.
const CREDENTIAL_KEYS: [&str; 10] = [
    "token",
    "api_key",
    "key",
    "password",
    "secret",
    "credential",
    "credentials",
    "oauth",
    "access_token",
    "refresh_token",
];

/// The accounts the owner configured, and what was refused or left out, as notices for the log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Configured {
    pub accounts: Vec<AccountDefined>,
    pub notices: Vec<String>,
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The accounts of `controller.json`'s `accounts` list: `{id, provider, harness, cost_basis (subscription),
/// owner_reserve_pct (15 for a subscription), windows (five_hour and seven_day for a subscription, rpm when
/// metered), bindings, refresh_checked, spend_caps, account_ref}`.
pub fn configured(config: &Config) -> Configured {
    let mut out = Configured::default();
    let pool = config.v1.get("account_pool") == Some(&Value::Bool(true));
    let mut entries: Vec<&Value> = config
        .v1
        .get("accounts")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    entries.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let mut subscribed: BTreeSet<String> = BTreeSet::new();
    for e in entries {
        let Some(id) = e.get("id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
            out.notices.push("an account without an id is ignored".into());
            continue;
        };
        if CREDENTIAL_KEYS.iter().any(|k| e.get(*k).is_some()) {
            out.notices.push(format!(
                "account {id} carries a credential; Kordlet never holds or proxies one, so it is ignored"
            ));
            continue;
        }
        let cost_basis = e.get("cost_basis").and_then(Value::as_str).unwrap_or("subscription");
        if cost_basis == "subscription" && e.get("credential_ref").is_some() {
            out.notices.push(format!(
                "account {id} is a subscription with a credential_ref; its login lives on its machine, so it is \
                 ignored"
            ));
            continue;
        }
        let provider = e.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
        let harness = e.get("harness").and_then(Value::as_str).map(str::to_string);
        let pool_key = harness.clone().unwrap_or_else(|| provider.clone());
        if cost_basis == "subscription" && !pool && !subscribed.insert(pool_key.clone()) {
            out.notices.push(format!(
                "account {id} is a second {pool_key} subscription and the account pool is off; it is not used"
            ));
            continue;
        }
        let mut windows = strings(e.get("windows"));
        if windows.is_empty() {
            windows = match cost_basis {
                "subscription" => vec!["five_hour".into(), "seven_day".into()],
                "metered" => vec!["rpm".into()],
                _ => Vec::new(),
            };
        }
        out.accounts.push(AccountDefined {
            account_id: id.to_string(),
            provider,
            harness,
            cost_basis: cost_basis.to_string(),
            owner_reserve_pct: e
                .get("owner_reserve_pct")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| default_owner_reserve(cost_basis)),
            windows,
            bindings: strings(e.get("bindings")),
            refresh_checked: strings(e.get("refresh_checked")),
            spend_caps: e
                .get("spend_caps")
                .and_then(Value::as_object)
                .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect())
                .unwrap_or_default(),
            account_ref: e.get("account_ref").and_then(Value::as_str).map(str::to_string),
        });
    }
    out
}

/// Whether the account document already says what the definition says.
fn defined_as(doc: &Value, a: &AccountDefined) -> bool {
    doc["provider"] == json!(a.provider)
        && doc["harness"] == json!(a.harness)
        && doc["cost_basis"] == json!(a.cost_basis)
        && doc["owner_reserve_pct"].as_f64() == Some(a.owner_reserve_pct)
        && doc["bindings"] == json!(a.bindings)
        && doc["refresh_checked"] == json!(a.refresh_checked)
        && doc["spend_caps"] == json!(a.spend_caps)
        && doc["account_ref"] == json!(a.account_ref)
        && a.windows.iter().all(|w| doc["windows"].get(w).is_some())
}

/// The account window a reported limit is: the window of the same name, else by its length.
fn window_for(account: &Value, name: &str, minutes: Option<i64>) -> Option<String> {
    let has = |w: &str| account["windows"].get(w).is_some();
    if has(name) {
        return Some(name.to_string());
    }
    let by_length = match minutes {
        Some(300) => "five_hour",
        Some(10_080) => "seven_day",
        Some(1) => "rpm",
        _ => return None,
    };
    has(by_length).then(|| by_length.to_string())
}

fn ledger_source(observation_source: &str) -> &'static str {
    match observation_source {
        "configured_reader" => "command",
        "broker_headers" => "headers",
        _ => "provider",
    }
}

/// The window readings in the workers' observations that are newer than what each account window holds.
fn readings(view: &dyn View, accounts: &[Value]) -> Vec<WindowRead> {
    let mut newest: BTreeMap<(String, String), WindowRead> = BTreeMap::new();
    for account in accounts {
        let id = account["id"].as_str().unwrap_or("");
        let harness = account["harness"].as_str().unwrap_or("");
        for worker in strings(account.get("bindings")) {
            // Two accounts of one CLI on one worker: only an observation that names this account's pseudonym is
            // this account's; otherwise the reading is nobody's and the windows stay as they are.
            let rivals = accounts
                .iter()
                .filter(|a| a["harness"].as_str() == Some(harness) && strings(a.get("bindings")).contains(&worker))
                .count();
            let observed = view.setting(&format!("accounts:{worker}")).unwrap_or(Value::Null);
            for obs in observed.as_array().into_iter().flatten() {
                if obs["provider"].as_str() != Some(harness) || obs["availability"].as_str() != Some("available") {
                    continue;
                }
                let matches = match account["account_ref"].as_str() {
                    Some(r) => obs["account_ref"].as_str() == Some(r),
                    None => rivals == 1,
                };
                let Some(at) = obs["observed_at"]
                    .as_str()
                    .and_then(parse_rfc3339)
                    .map(|t| t.0.div_euclid(TsUs::SECOND))
                else {
                    continue;
                };
                if !matches {
                    continue;
                }
                for limit in obs["limits"].as_array().into_iter().flatten() {
                    let Some(window) = window_for(
                        account,
                        limit["name"].as_str().unwrap_or(""),
                        limit["window_minutes"].as_f64().map(|m| m as i64),
                    ) else {
                        continue;
                    };
                    let Some(used) = limit["used_percent"].as_f64().filter(|u| u.is_finite() && *u >= 0.0) else {
                        continue;
                    };
                    let seen = account["windows"][window.as_str()]["observed_at"].as_i64();
                    if seen.is_some_and(|s| s >= at) {
                        continue;
                    }
                    let read = WindowRead {
                        account_id: id.to_string(),
                        window: window.clone(),
                        utilization_pct: Some(used.min(100.0)),
                        reset_at: limit["reset_at"].as_f64().filter(|r| r.is_finite()).map(|r| r as i64),
                        source: ledger_source(obs["source"].as_str().unwrap_or("")).to_string(),
                        observed_at: Some(at),
                    };
                    // Several buckets of one window, or several workers: the newest wins, then the fuller one.
                    let key = (id.to_string(), window);
                    let better = newest.get(&key).is_none_or(|old| {
                        (old.observed_at, old.utilization_pct.unwrap_or(0.0))
                            < (read.observed_at, read.utilization_pct.unwrap_or(0.0))
                    });
                    if better {
                        newest.insert(key, read);
                    }
                }
            }
        }
    }
    newest.into_values().collect()
}

/// Whether a step's last result is a quota rejection, with the window and the reset it names.
pub fn quota_rejection(step: &Value) -> Option<(Option<String>, Option<i64>)> {
    let result = step.get("result")?;
    let data = result.get("data").unwrap_or(&Value::Null);
    let failure = data
        .get("failure")
        .or_else(|| result.get("failure"))
        .unwrap_or(&Value::Null);
    let quota = matches!(result["error"].as_str(), Some("window_exhausted" | "quota_exhausted"))
        || data["failure_code"].as_str() == Some("quota.window_exhausted")
        || failure["category"].as_str() == Some("quota")
        || matches!(failure["code"].as_str(), Some("quota_exhausted" | "window_exhausted"));
    if !quota {
        return None;
    }
    let reset = [&failure["reset_at"], &data["reset_at"], &result["reset_at"]]
        .into_iter()
        .find_map(|v| v.as_f64().filter(|r| r.is_finite() && *r > 0.0))
        .map(|r| r as i64);
    let window = [&failure["window"], &data["window"]]
        .into_iter()
        .find_map(|v| v.as_str().map(str::to_string));
    Some((window, reset))
}

/// One pass: the commands that bring the ledger up to date with the live state. Nothing with the flag off.
pub fn sweep(view: &dyn View, config: &Config, flags: &Flags, now: TsUs) -> Vec<Cmd> {
    if !flags.on(Flag::QuotaDispatch) {
        return Vec::new();
    }
    let now_s = now.0.div_euclid(TsUs::SECOND);
    let mut out = Vec::new();
    let defined = configured(config);
    let mut accounts = Vec::new();
    for a in defined.accounts {
        match view.entity(KIND, &a.account_id) {
            Some(doc) if defined_as(&doc, &a) => accounts.push(doc),
            Some(doc) => {
                accounts.push(doc);
                out.push(Cmd::Define(Box::new(a)));
            }
            None => out.push(Cmd::Define(Box::new(a))),
        }
    }
    let mut ledger = Ledger::new(view, config, flags);
    // Ended attempts: true-up, and a rejection marks the windows it emptied.
    let mut ended: BTreeSet<String> = BTreeSet::new();
    for account in &accounts {
        let harness = account["harness"].as_str().unwrap_or("");
        for name in account["windows"]
            .as_object()
            .map(|w| w.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
        {
            for key in Window::of(account, &name).reservations.keys() {
                let step = view.step(step_of_key(key)).map(|s| s.to_v1());
                let live = step
                    .as_ref()
                    .is_some_and(|s| s["status"].as_str() == Some("running") && attempt_key(s) == *key);
                if live || !ended.insert(key.clone()) {
                    continue;
                }
                // The estimate stands in for what the attempt used until the next reading replaces it.
                let holding = ledger.true_up(harness, key, |_, reserved| reserved);
                let rejected = step
                    .as_ref()
                    .filter(|s| attempt_key(s) == *key)
                    .and_then(quota_rejection);
                let mut full = Vec::new();
                for t in &holding {
                    if let Some((window, reset)) = &rejected
                        && window.as_ref().is_none_or(|w| *w == t.window)
                    {
                        let doc = view.entity(KIND, &t.account_id).unwrap_or(Value::Null);
                        let known = Window::of(&doc, &t.window).reset_at.filter(|r| *r > now_s);
                        let until = reset
                            .filter(|r| *r > now_s)
                            .or(known)
                            .unwrap_or(now_s + REJECTION_PROBE_S);
                        full.push(Cmd::Read(WindowRead {
                            account_id: t.account_id.clone(),
                            window: t.window.clone(),
                            utilization_pct: Some(100.0),
                            reset_at: Some(until),
                            source: "rejection".into(),
                            observed_at: Some(now_s),
                        }));
                    }
                }
                out.extend(holding.into_iter().map(Cmd::TrueUp));
                out.extend(full);
            }
        }
    }
    out.extend(readings(view, &accounts).into_iter().map(Cmd::Read));
    // Running attempts without a reservation: reserve on the binding's account.
    for s in view.running_steps() {
        let doc = s.to_v1();
        let harness = doc["harness"].as_str().unwrap_or("");
        let worker = doc["worker_id"].as_str().unwrap_or("");
        if harness.is_empty() || worker.is_empty() || reserve_pct(&doc) <= 0.0 {
            continue;
        }
        let all = accounts_of(view, harness);
        if quota::holder(&all, &attempt_key(&doc)).is_some() {
            continue;
        }
        let bound: Vec<&Value> = all
            .iter()
            .filter(|a| strings(a.get("bindings")).iter().any(|b| b == worker))
            .collect();
        let chosen = bound
            .iter()
            .find(|a| doc["account"].as_str().is_some_and(|x| a["id"].as_str() == Some(x)))
            .or_else(|| bound.first());
        if let Some(account) = chosen.and_then(|a| a["id"].as_str()) {
            out.extend(ledger.reserve(&s, account).into_iter().map(Cmd::Reserve));
        }
    }
    // Quota waits of pinned steps.
    let parks: BTreeMap<String, quota::Park> = parked(view, config, now)
        .into_iter()
        .map(|p| (p.step_id.clone(), p))
        .collect();
    for s in view.queued_steps() {
        let doc = s.to_v1();
        let own = doc["recovery_not_before"].as_f64().unwrap_or(0.0);
        match parks.get(s.id()) {
            Some(p) if (p.until as f64) > own => out.push(Cmd::Park {
                step_id: p.step_id.clone(),
                until: p.until,
                reason: p.reason.clone(),
            }),
            Some(_) => {}
            None if doc["quota_wait"].is_object() => out.push(Cmd::Unpark {
                step_id: s.id().to_string(),
            }),
            None => {}
        }
    }
    out
}

/// Registration point: the projections this module contributes.
pub fn projection() -> Vec<Box<dyn kordlet_journal::Projection>> {
    Vec::new()
}

/// Registration point: the projections with their own database this module contributes.
pub fn async_projection() -> Vec<Box<dyn kordlet_journal::AsyncProjection>> {
    Vec::new()
}

/// Registration point: starts the sweep when `QuotaDispatch` is on.
pub fn service(deps: &crate::ServiceDeps) -> Option<crate::ServiceHandle> {
    if !deps.config.flags.on(Flag::QuotaDispatch) {
        return None;
    }
    for notice in configured(&deps.config.domain).notices {
        tracing::warn!(%notice, "account configuration");
    }
    let handle = deps.handle.clone();
    let clock = deps.clock.clone();
    let config = deps.config.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWEEP).await;
            let live = handle.live();
            let cmds = sweep(&*live, &config.domain, &config.flags, clock.now());
            for cmd in cmds {
                // A refusal (a reading that lost a race with a newer one, a step that left the queue) is the
                // ledger already being right; the next sweep looks again.
                let _ = handle
                    .submit(Submission::new(Command::Account(cmd), Actor::new("system")))
                    .await;
            }
        }
    });
    Some(crate::ServiceHandle {
        name: SERVICE,
        state: None,
        task,
    })
}

#[cfg(test)]
mod tests {
    use kordlet_domain::engine::Ctx;
    use kordlet_domain::entities::step::Step;
    use kordlet_domain::entities::worker::Worker;
    use kordlet_domain::sched::quota::{Admission, SAFETY_MARGIN_PCT, admit};
    use kordlet_domain::view::MemView;
    use kordlet_domain::{PromptKey, PromptVars, Prompts, Rendered};
    use kordlet_types::Entropy;

    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn at(s: i64) -> TsUs {
        TsUs::from_secs(s)
    }

    struct NoKit;

    impl Prompts for NoKit {
        fn render(&self, key: PromptKey, _: &PromptVars) -> Rendered {
            Rendered {
                text: key.name().to_string(),
                kit_hash: "none".into(),
            }
        }
        fn data(&self, _: &str) -> Option<&str> {
            None
        }
        fn data_paths(&self, _: &str) -> Vec<&str> {
            Vec::new()
        }
    }

    struct Counter(u8);

    impl Entropy for Counter {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    fn on() -> Flags {
        Flags::from_iter([Flag::QuotaDispatch])
    }

    /// Decides one command with the engine and applies it, as the controller's writer does.
    fn submit(view: &mut MemView, config: &Config, flags: &Flags, now: TsUs, cmd: Cmd) -> bool {
        let mut entropy = Counter(0);
        let mut ctx = Ctx {
            view,
            now,
            config,
            flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        match kordlet_domain::decide(&mut ctx, Submission::new(Command::Account(cmd), Actor::new("system"))) {
            Ok(d) => {
                view.apply_events(&d.events);
                true
            }
            Err(_) => false,
        }
    }

    /// One sweep, its commands submitted in order, as the service does.
    fn tick(view: &mut MemView, config: &Config, flags: &Flags, now: TsUs) -> Vec<Cmd> {
        let cmds = sweep(view, config, flags, now);
        for cmd in cmds.clone() {
            submit(view, config, flags, now, cmd);
        }
        cmds
    }

    fn config(accounts: Value) -> Config {
        Config::from_v1(
            &json!({"projects": {"demo": {"allowed_harnesses": ["claude"]}}, "accounts": accounts,
            "account_pool": true}),
        )
    }

    fn worker(id: &str) -> Value {
        json!({"id": id, "machine": format!("{id}-host"), "harnesses": ["claude"], "projects": ["demo"],
            "capabilities": [], "capacity": 4, "last_seen": NOW, "cli_versions": {"claude": "2.1.0"}})
    }

    fn job(id: &str, status: &str) -> Value {
        let mut j = json!({"id": id, "run_id": "run-1", "project": "demo", "stage": "implement", "status": status,
            "harness": "claude", "depends_on": [], "requirements": {}, "attempt": 1, "cycle": 0, "result": {}});
        if status == "running" {
            j["worker_id"] = json!("w1");
        }
        j
    }

    fn world(workers: &[&str], jobs: Vec<Value>) -> MemView {
        let mut view = MemView::new();
        for w in workers {
            view.put(&Worker::from_v1(&worker(w)).unwrap());
        }
        for j in jobs {
            view.put(&Step::from_v1(&j).unwrap());
        }
        view
    }

    fn put_step(view: &mut MemView, doc: &Value) {
        view.put(&Step::from_v1(doc).unwrap());
    }

    fn observe(view: &mut MemView, worker: &str, observed_at: i64, used: f64, reset: i64) {
        let obs = json!([{"provider": "claude", "availability": "available", "source": "harness_stream",
            "observed_at": kordlet_types::rfc3339(at(observed_at)),
            "limits": [{"name": "five_hour", "used_percent": used, "reset_at": reset, "window_minutes": 300}]}]);
        view.put_setting(&format!("accounts:{worker}"), obs);
    }

    fn window(view: &MemView, account: &str, name: &str) -> Value {
        view.entity(KIND, account).unwrap()["windows"][name].clone()
    }

    #[test]
    fn configured_accounts_default_the_reserve_keep_the_pool_off_and_never_carry_a_credential() {
        let accounts = json!([
            {"id": "max", "provider": "claude-code", "harness": "claude", "bindings": ["w1"]},
            {"id": "max-2", "provider": "claude-code", "harness": "claude", "bindings": ["w1"]},
            {"id": "leaky", "provider": "codex", "harness": "codex", "token": "sk-x"},
            {"id": "proxied", "provider": "codex", "harness": "codex", "credential_ref": "keychain:codex"},
            {"id": "api", "provider": "anthropic-api", "cost_basis": "metered", "credential_ref": "broker:a",
                "spend_caps": {"card": 25.0}}]);
        let mut off = config(accounts.clone());
        off.v1.remove("account_pool");
        let c = configured(&off);
        let ids: Vec<&str> = c.accounts.iter().map(|a| a.account_id.as_str()).collect();
        assert_eq!(ids, ["api", "max"]);
        let max = &c.accounts[1];
        assert_eq!(max.owner_reserve_pct, 15.0);
        assert_eq!(max.windows, ["five_hour", "seven_day"]);
        assert_eq!(c.accounts[0].owner_reserve_pct, 0.0);
        assert_eq!(c.notices.len(), 3, "{:?}", c.notices);
        assert!(
            c.notices.iter().all(|n| !n.contains("sk-x")),
            "a credential never reaches a log"
        );
        // The pool is the owner's choice.
        assert_eq!(configured(&config(accounts)).accounts.len(), 3);
    }

    #[test]
    fn with_the_flag_off_nothing_runs() {
        let config = config(json!([{"id": "max", "provider": "claude-code", "harness": "claude",
            "bindings": ["w1"]}]));
        let mut view = world(&["w1"], vec![job("s1", "running")]);
        observe(&mut view, "w1", NOW, 99.0, NOW + 600);
        assert!(sweep(&view, &config, &Flags::none(), at(NOW)).is_empty());
        // What the service would submit with the flag on is refused with it off: the ledger stays empty.
        for cmd in sweep(&view, &config, &on(), at(NOW)) {
            assert!(!submit(&mut view, &config, &Flags::none(), at(NOW), cmd));
        }
        assert!(view.entity(KIND, "max").is_none());
    }

    #[test]
    fn worker_observations_become_readings_once_and_an_ambiguous_one_is_nobodys() {
        let one = config(json!([{"id": "max", "provider": "claude-code", "harness": "claude", "bindings": ["w1"]}]));
        let mut view = world(&["w1"], Vec::new());
        tick(&mut view, &one, &on(), at(NOW));
        observe(&mut view, "w1", NOW - 10, 42.0, NOW + 600);
        let cmds = tick(&mut view, &one, &on(), at(NOW));
        assert_eq!(cmds.len(), 1, "{cmds:?}");
        let w = window(&view, "max", "five_hour");
        assert_eq!(
            (w["utilization_pct"].as_f64(), w["source"].as_str()),
            (Some(42.0), Some("provider"))
        );
        assert!(tick(&mut view, &one, &on(), at(NOW + 10)).is_empty(), "applied once");
        // A second account of the same CLI on the same worker: an observation without a pseudonym is nobody's.
        let two = config(json!([
            {"id": "max", "provider": "claude-code", "harness": "claude", "bindings": ["w1"]},
            {"id": "max-2", "provider": "claude-code", "harness": "claude", "bindings": ["w1"]}]));
        tick(&mut view, &two, &on(), at(NOW + 20));
        observe(&mut view, "w1", NOW + 20, 60.0, NOW + 600);
        let reads: Vec<Cmd> = tick(&mut view, &two, &on(), at(NOW + 30))
            .into_iter()
            .filter(|c| matches!(c, Cmd::Read(_)))
            .collect();
        assert!(reads.is_empty(), "{reads:?}");
    }

    #[test]
    fn exhaustion_mid_run_loses_no_work_burns_no_retry_budget_and_a_pinned_step_parks_until_the_reset() {
        let config = config(json!([
            {"id": "max", "provider": "claude-code", "harness": "claude", "bindings": ["w1"],
                "refresh_checked": ["2.1.0"]},
            {"id": "pro", "provider": "claude-code", "harness": "claude", "bindings": ["w2"],
                "refresh_checked": ["2.1.0"]}]));
        let mut view = world(&["w1", "w2"], vec![job("s1", "running")]);
        tick(&mut view, &config, &on(), at(NOW));
        // The running attempt gets its reservation on its binding's account.
        tick(&mut view, &config, &on(), at(NOW + 10));
        assert_eq!(window(&view, "max", "five_hour")["reservations"]["s1:1"], 5.0);
        assert!(window(&view, "pro", "five_hour")["reservations"].get("s1:1").is_none());
        // Mid-run the provider rejects: the worker checkpointed, recovery requeued the step (no retry spent: the
        // attempt number stays), and the completion names the reset.
        let reset = NOW + 1800;
        let mut failed = job("s1", "queued");
        failed["checkpoint"] = json!({"ref": "c1", "head": "abc"});
        failed["result"] = json!({"ok": false, "error": "window_exhausted",
            "data": {"failure_code": "quota.window_exhausted", "failure": {"category": "quota", "reset_at": reset}}});
        put_step(&mut view, &failed);
        let before = view.step("s1").unwrap().to_v1();
        let cmds = tick(&mut view, &config, &on(), at(NOW + 20));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::TrueUp(_))), "{cmds:?}");
        let w = window(&view, "max", "five_hour");
        assert_eq!(
            (w["utilization_pct"].as_f64(), w["reset_at"].as_i64()),
            (Some(100.0), Some(reset))
        );
        assert_eq!(w["source"], "rejection");
        assert_eq!(w["reservations"], json!({}));
        // Another account has headroom: the step resumes there at once and does not park.
        let step = view.step("s1").unwrap();
        let w1 = view.worker("w1").unwrap();
        let w2 = view.worker("w2").unwrap();
        assert!(matches!(
            admit(&view, &step, &w1, &config, at(NOW + 20)),
            Admission::Defer { .. }
        ));
        assert_eq!(admit(&view, &step, &w2, &config, at(NOW + 20)), Admission::Admit);
        let cmds = tick(&mut view, &config, &on(), at(NOW + 30));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Park { .. })), "{cmds:?}");
        // The other account runs out too, later: the pinned step parks until the earliest reset.
        observe(&mut view, "w2", NOW + 35, 100.0, reset + 3600);
        tick(&mut view, &config, &on(), at(NOW + 40));
        let cmds = tick(&mut view, &config, &on(), at(NOW + 50));
        assert!(
            cmds.iter()
                .any(|c| matches!(c, Cmd::Park { until, .. } if *until == reset)),
            "{cmds:?}"
        );
        let parked = view.step("s1").unwrap().to_v1();
        assert_eq!(parked["recovery_not_before"], json!(reset as f64));
        assert_eq!(parked["quota_wait"]["until"], json!(reset));
        // Nothing of the work or the budget moved.
        for (k, v) in before.as_object().unwrap() {
            if k != "recovery_not_before" && k != "quota_wait" {
                assert_eq!(&parked[k], v, "{k}");
            }
        }
        assert!(tick(&mut view, &config, &on(), at(NOW + 60)).is_empty(), "parked once");
        // At the reset max is unknown again and admits under the ceiling: the wait is released.
        let cmds = tick(&mut view, &config, &on(), at(reset));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::Unpark { .. })), "{cmds:?}");
        let released = view.step("s1").unwrap().to_v1();
        assert!(released.get("quota_wait").is_none_or(Value::is_null));
        assert!(
            released["recovery_not_before"]
                .as_f64()
                .is_none_or(|n| n < reset as f64)
        );
    }

    #[test]
    fn the_owner_reserve_is_never_spent_by_kordlet() {
        let config = config(
            json!([{"id": "max", "provider": "claude-code", "harness": "claude", "bindings": ["w1"],
            "refresh_checked": ["2.1.0"]}]),
        );
        let jobs: Vec<Value> = (0..30).map(|i| job(&format!("s{i:02}"), "queued")).collect();
        let mut view = world(&["w1"], jobs);
        tick(&mut view, &config, &on(), at(NOW));
        observe(&mut view, "w1", NOW, 30.0, NOW + 4 * 3600);
        tick(&mut view, &config, &on(), at(NOW + 1));
        let room = 100.0 - 15.0 - SAFETY_MARGIN_PCT;
        let spent = |view: &MemView| {
            let w = window(view, "max", "five_hour");
            let reserved: f64 = w["reservations"]
                .as_object()
                .unwrap()
                .values()
                .filter_map(Value::as_f64)
                .sum();
            w["utilization_pct"].as_f64().unwrap() + reserved
        };
        let mut ran = 0;
        for round in 0..12 {
            let now = at(NOW + 10 + round * 10);
            // The dispatcher: every queued step the ledger admits starts on w1.
            let worker = view.worker("w1").unwrap();
            let admitted: Vec<Step> = {
                let mut ledger = Ledger::new(&view, &config, &on());
                view.queued_steps()
                    .into_iter()
                    .filter(|s| match ledger.account_for(s, &worker, now) {
                        Ok(Some(a)) => !ledger.reserve(s, &a).is_empty(),
                        _ => false,
                    })
                    .collect()
            };
            for s in admitted {
                let mut doc = s.to_v1();
                doc["status"] = json!("running");
                doc["worker_id"] = json!("w1");
                put_step(&mut view, &doc);
                ran += 1;
            }
            tick(&mut view, &config, &on(), now);
            assert!(spent(&view) <= room + 1e-9, "round {round}: {}", spent(&view));
            // Half of what runs finishes; its true-up keeps the total where it was.
            for s in view.running_steps().into_iter().step_by(2) {
                let mut doc = s.to_v1();
                doc["status"] = json!("done");
                put_step(&mut view, &doc);
            }
            tick(&mut view, &config, &on(), now);
            assert!(spent(&view) <= room + 1e-9, "round {round}: {}", spent(&view));
        }
        assert_eq!(ran, 10, "50% of headroom at 5% a step");
        assert!(
            (spent(&view) - room).abs() < 1e-9,
            "everything up to the owner's reserve was used"
        );
    }

    #[test]
    fn a_rejection_without_a_reset_holds_the_window_for_a_probe_interval() {
        let mut failed = job("s1", "queued");
        failed["result"] = json!({"ok": false, "error": "window_exhausted"});
        assert_eq!(quota_rejection(&failed), Some((None, None)));
        assert_eq!(quota_rejection(&job("s1", "queued")), None);
        let config = config(json!([{"id": "max", "provider": "claude-code", "harness": "claude",
            "bindings": ["w1"]}]));
        let mut view = world(&["w1"], vec![job("s1", "running")]);
        tick(&mut view, &config, &on(), at(NOW));
        tick(&mut view, &config, &on(), at(NOW + 1));
        put_step(&mut view, &failed);
        tick(&mut view, &config, &on(), at(NOW + 2));
        let w = window(&view, "max", "seven_day");
        assert_eq!(w["reset_at"].as_i64(), Some(NOW + 2 + REJECTION_PROBE_S));
    }
}
