//! Command family `account`: the account pool and its quota ledger (`ARCHITECTURE.md` 4.5,
//! `crate::sched::quota`). Flag `QuotaDispatch`.
//!
//! `Define` adds or replaces an account. `Read` records a window reading (from the provider's stream, an RPC, headers,
//! a usage command, or a rejection, which is authoritative). `Reserve` holds a share of a window for an attempt before
//! it is dispatched, after the ledger admitted it; `TrueUp` replaces the reservation with what the attempt used when
//! it ends. `Park` holds a queued step whose pinned provider has no headroom anywhere until the earliest reset (the
//! step's `recovery_not_before`, which every claim already honours, plus `quota_wait`); `Unpark` gives it back early
//! when headroom returns before the reset. Neither touches the step's attempts, results or retry counts.

use kordlet_types::events::account::{AccountDefined, AccountEvent, Reserved, TruedUp, WindowRead};
use kordlet_types::{EntityDoc, Envelope, Event, Flag, Flags, NewEvent, TsUs};
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::engine::{Ctx, Decision, Rejection, Submission};
use crate::entities::account::KIND;
use crate::entities::step;
use crate::view::{View, fields_set};

/// Commands of the `account` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Define(Box<AccountDefined>),
    Read(WindowRead),
    Reserve(Reserved),
    TrueUp(TruedUp),
    /// Hold a queued step until `until` (Unix seconds) for lack of quota.
    Park {
        step_id: String,
        until: i64,
        reason: String,
    },
    /// Release a parked step: headroom came back before the reset.
    Unpark {
        step_id: String,
    },
}

/// Replies of the `account` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Account { account_id: String },
    Step { step_id: String },
}

fn event(account_id: &str, e: AccountEvent) -> NewEvent {
    NewEvent {
        stream: format!("{}:{account_id}", KIND.as_str()),
        event: Event::Account(e),
        actor: "system".into(),
        cause: None,
        corr: None,
    }
}

fn answer(account_id: &str, e: AccountEvent) -> Decision {
    let mut d = Decision::events(vec![event(account_id, e)]);
    d.reply = crate::Reply::Account(Reply::Account {
        account_id: account_id.to_string(),
    });
    d
}

fn window_known(view: &dyn View, account_id: &str, window: &str) -> Result<(), Rejection> {
    let doc = view.entity(KIND, account_id).ok_or(Rejection::NotFound)?;
    if doc.get("windows").and_then(|w| w.get(window)).is_none() {
        return Err(Rejection::BadRequest(format!("the account has no window {window:?}")));
    }
    Ok(())
}

fn pct_ok(p: f64) -> bool {
    p.is_finite() && (0.0..=100.0).contains(&p)
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    if !ctx.flags.on(Flag::QuotaDispatch) {
        return Err(Rejection::BadRequest("not built".to_string()));
    }
    match cmd {
        Cmd::Define(a) => {
            if a.account_id.trim().is_empty() || a.windows.is_empty() || !pct_ok(a.owner_reserve_pct) {
                return Err(Rejection::BadRequest(
                    "an account needs an id, a window and a reserve between 0 and 100".into(),
                ));
            }
            if !matches!(a.cost_basis.as_str(), "subscription" | "metered" | "local") {
                return Err(Rejection::BadRequest(
                    "cost_basis is subscription, metered or local".into(),
                ));
            }
            // Subscriptions count $0 toward the caps and are shown as quota windows: only a metered account has caps.
            if !a.spend_caps.is_empty() && a.cost_basis != "metered" {
                return Err(Rejection::BadRequest("only a metered account has dollar caps".into()));
            }
            if a.spend_caps
                .iter()
                .any(|(k, v)| !matches!(k.as_str(), "card" | "day" | "month") || !v.is_finite() || *v < 0.0)
            {
                return Err(Rejection::BadRequest("a cap is card, day or month, in dollars".into()));
            }
            let id = a.account_id.clone();
            Ok(answer(&id, AccountEvent::Defined(a)))
        }
        Cmd::Read(mut r) => {
            window_known(ctx.view, &r.account_id, &r.window)?;
            let seen = ctx
                .view
                .entity(KIND, &r.account_id)
                .and_then(|d| d["windows"][r.window.as_str()]["observed_at"].as_i64());
            if let (Some(seen), Some(at)) = (seen, r.observed_at)
                && at <= seen
            {
                return Err(Rejection::Conflict("a newer reading is already applied".into()));
            }
            if r.utilization_pct.is_some_and(|p| !p.is_finite() || p < 0.0) {
                return Err(Rejection::BadRequest("utilization is a percentage".into()));
            }
            // A provider reports more than 100% when a window is overdrawn: that is a full window, not a bad reading.
            r.utilization_pct = r.utilization_pct.map(|p| p.min(100.0));
            let id = r.account_id.clone();
            Ok(answer(&id, AccountEvent::WindowRead(r)))
        }
        Cmd::Reserve(r) => {
            window_known(ctx.view, &r.account_id, &r.window)?;
            if !pct_ok(r.amount_pct) {
                return Err(Rejection::BadRequest("a reservation is a percentage".into()));
            }
            let id = r.account_id.clone();
            Ok(answer(&id, AccountEvent::Reserved(r)))
        }
        Cmd::TrueUp(t) => {
            window_known(ctx.view, &t.account_id, &t.window)?;
            if !pct_ok(t.used_pct) {
                return Err(Rejection::BadRequest("what an attempt used is a percentage".into()));
            }
            let id = t.account_id.clone();
            Ok(answer(&id, AccountEvent::TruedUp(t)))
        }
        Cmd::Park { step_id, until, reason } => {
            let doc = queued_step(ctx.view, &step_id)?;
            let own = doc.get("recovery_not_before").and_then(Value::as_f64);
            if own.is_some_and(|o| o >= until as f64) || until <= ctx.now.0.div_euclid(TsUs::SECOND) {
                return Err(Rejection::Conflict("the step already waits as long".into()));
            }
            // The first park remembers the step's own not-before time, so an early release restores it.
            let prior = match doc.get("quota_wait") {
                Some(w) if w.is_object() => w.get("prior_not_before").cloned().unwrap_or(Value::Null),
                _ => own.map_or(Value::Null, |o| json!(o)),
            };
            let mut set = Map::new();
            set.insert("recovery_not_before".into(), json!(until as f64));
            set.insert(
                "quota_wait".into(),
                json!({"until": until, "reason": reason, "prior_not_before": prior}),
            );
            Ok(step_answer(&step_id, fields_set(step::KIND, &step_id, set, Vec::new())))
        }
        Cmd::Unpark { step_id } => {
            let doc = queued_step(ctx.view, &step_id)?;
            let Some(wait) = doc.get("quota_wait").filter(|w| w.is_object()) else {
                return Err(Rejection::Conflict("the step is not parked for quota".into()));
            };
            let mut set = Map::new();
            let mut unset = vec!["quota_wait".to_string()];
            match wait.get("prior_not_before").and_then(Value::as_f64) {
                Some(prior) => {
                    set.insert("recovery_not_before".into(), json!(prior));
                }
                None => unset.push("recovery_not_before".into()),
            }
            Ok(step_answer(&step_id, fields_set(step::KIND, &step_id, set, unset)))
        }
    }
}

fn queued_step(view: &dyn View, step_id: &str) -> Result<Value, Rejection> {
    let doc = view.step(step_id).ok_or(Rejection::NotFound)?.to_v1();
    if doc.get("status").and_then(Value::as_str) != Some("queued") {
        return Err(Rejection::Conflict("only a queued step waits for quota".into()));
    }
    Ok(doc)
}

fn step_answer(step_id: &str, mut e: NewEvent) -> Decision {
    e.actor = "system".into();
    let mut d = Decision::events(vec![e]);
    d.reply = crate::Reply::Account(Reply::Step {
        step_id: step_id.to_string(),
    });
    d
}

/// Registration point: folds one event of the `AccountEvent` family into an entity document.
pub(crate) fn apply(doc: &mut EntityDoc, event: &AccountEvent) {
    let mut map = doc.doc.as_object().cloned().unwrap_or_default();
    let window = |map: &mut Map<String, Value>, name: &str| -> Map<String, Value> {
        map.get("windows")
            .and_then(|w| w.get(name))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let put = |map: &mut Map<String, Value>, name: &str, w: Map<String, Value>| {
        let windows = map.entry("windows").or_insert_with(|| json!({}));
        if let Some(ws) = windows.as_object_mut() {
            ws.insert(name.to_string(), Value::Object(w));
        }
    };
    match event {
        AccountEvent::Defined(a) => {
            map.insert("id".into(), json!(a.account_id));
            map.insert("provider".into(), json!(a.provider));
            map.insert("harness".into(), json!(a.harness));
            map.insert("cost_basis".into(), json!(a.cost_basis));
            map.insert("owner_reserve_pct".into(), json!(a.owner_reserve_pct));
            map.insert("bindings".into(), json!(a.bindings));
            map.insert("refresh_checked".into(), json!(a.refresh_checked));
            map.insert("spend_caps".into(), json!(a.spend_caps));
            map.insert("account_ref".into(), json!(a.account_ref));
            for name in &a.windows {
                let mut w = window(&mut map, name);
                w.entry("utilization_pct").or_insert(Value::Null);
                w.entry("reset_at").or_insert(Value::Null);
                w.entry("reservations").or_insert_with(|| json!({}));
                put(&mut map, name, w);
            }
        }
        AccountEvent::WindowRead(r) => {
            let mut w = window(&mut map, &r.window);
            // A reading replaces every local estimate made before it.
            w.insert("utilization_pct".into(), json!(r.utilization_pct));
            w.insert("read_pct".into(), json!(r.utilization_pct));
            w.insert("burn_pct".into(), json!(0.0));
            w.insert("reset_at".into(), json!(r.reset_at));
            w.insert("source".into(), json!(r.source));
            w.insert("observed_at".into(), json!(r.observed_at));
            put(&mut map, &r.window, w);
        }
        AccountEvent::Reserved(r) => {
            let mut w = window(&mut map, &r.window);
            let res = w.entry("reservations").or_insert_with(|| json!({}));
            if let Some(res) = res.as_object_mut() {
                res.insert(r.attempt.clone(), json!(r.amount_pct));
            }
            put(&mut map, &r.window, w);
        }
        AccountEvent::TruedUp(t) => {
            let mut w = window(&mut map, &t.window);
            let held = w
                .get_mut("reservations")
                .and_then(Value::as_object_mut)
                .and_then(|res| res.remove(&t.attempt))
                .is_some();
            // What the attempt used counts as local burn on top of the last reading until the next reading replaces
            // the estimate. An attempt is trued up once: a repeat finds no reservation and adds nothing.
            let read = w
                .get("read_pct")
                .and_then(Value::as_f64)
                .or_else(|| w.get("utilization_pct").and_then(Value::as_f64));
            if let (true, Some(read)) = (held, read) {
                let burn = w.get("burn_pct").and_then(Value::as_f64).unwrap_or(0.0) + t.used_pct;
                w.insert("read_pct".into(), json!(read));
                w.insert("burn_pct".into(), json!(burn));
                w.insert("utilization_pct".into(), json!((read + burn).min(100.0)));
            }
            put(&mut map, &t.window, w);
        }
    }
    doc.doc = Value::Object(map);
}

/// Registration point: submissions this family reacts with after events were applied.
pub(crate) fn react(
    view: &dyn View,
    applied: &[Envelope],
    now: TsUs,
    flags: &Flags,
    config: &Config,
) -> Vec<Submission> {
    let _ = (view, applied, now, flags, config);
    Vec::new()
}

#[cfg(test)]
mod tests {
    use kordlet_types::Entropy;

    use super::*;
    use crate::engine::{Actor, Command};
    use crate::prompts::{PromptKey, PromptVars, Prompts, Rendered};
    use crate::view::MemView;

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

    fn run(view: &mut MemView, flags: &Flags, cmd: Cmd) -> Result<(), Rejection> {
        let config = Config::default();
        let mut entropy = Counter(0);
        let mut ctx = Ctx {
            view,
            now: TsUs(1_800_000_000_000_000),
            config: &config,
            flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Account(cmd), Actor::new("owner")))?;
        view.apply_events(&d.events);
        Ok(())
    }

    #[test]
    fn an_account_is_defined_read_reserved_and_trued_up() {
        let flags = Flags::from_iter([Flag::QuotaDispatch]);
        let mut view = MemView::new();
        let define = Cmd::Define(Box::new(AccountDefined {
            account_id: "max".into(),
            provider: "claude-code".into(),
            harness: Some("claude".into()),
            cost_basis: "subscription".into(),
            owner_reserve_pct: 15.0,
            windows: vec!["five_hour".into()],
            bindings: vec!["w1".into()],
            refresh_checked: Vec::new(),
            spend_caps: Default::default(),
            account_ref: None,
        }));
        assert_eq!(
            run(&mut view, &Flags::none(), define.clone()).unwrap_err(),
            Rejection::BadRequest("not built".into())
        );
        run(&mut view, &flags, define).unwrap();
        fn doc(view: &MemView) -> Value {
            view.entity(KIND, "max").unwrap()
        }
        assert!(
            doc(&view)["windows"]["five_hour"]["utilization_pct"].is_null(),
            "unknown until read"
        );
        let read = |u: f64| {
            Cmd::Read(WindowRead {
                account_id: "max".into(),
                window: "five_hour".into(),
                utilization_pct: Some(u),
                reset_at: Some(1_800_001_000),
                source: "provider".into(),
                observed_at: None,
            })
        };
        run(&mut view, &flags, read(140.0)).unwrap();
        assert_eq!(
            doc(&view)["windows"]["five_hour"]["utilization_pct"],
            100.0,
            "an overdrawn window reads full"
        );
        assert!(run(&mut view, &flags, read(-1.0)).is_err());
        run(&mut view, &flags, read(40.0)).unwrap();
        run(
            &mut view,
            &flags,
            Cmd::Reserve(Reserved {
                account_id: "max".into(),
                window: "five_hour".into(),
                attempt: "s1:1".into(),
                amount_pct: 5.0,
            }),
        )
        .unwrap();
        assert_eq!(doc(&view)["windows"]["five_hour"]["reservations"]["s1:1"], 5.0);
        run(
            &mut view,
            &flags,
            Cmd::TrueUp(TruedUp {
                account_id: "max".into(),
                window: "five_hour".into(),
                attempt: "s1:1".into(),
                used_pct: 3.0,
            }),
        )
        .unwrap();
        let w = &doc(&view)["windows"]["five_hour"];
        assert_eq!(w["reservations"], json!({}));
        assert_eq!(w["utilization_pct"], 43.0);
        // A repeated true-up adds nothing; a bad one is refused; the next reading replaces the local burn.
        let true_up = |used: f64| {
            Cmd::TrueUp(TruedUp {
                account_id: "max".into(),
                window: "five_hour".into(),
                attempt: "s1:1".into(),
                used_pct: used,
            })
        };
        run(&mut view, &flags, true_up(3.0)).unwrap();
        assert_eq!(doc(&view)["windows"]["five_hour"]["utilization_pct"], 43.0);
        assert!(run(&mut view, &flags, true_up(f64::NAN)).is_err());
        run(&mut view, &flags, read(50.0)).unwrap();
        assert_eq!(doc(&view)["windows"]["five_hour"]["burn_pct"], 0.0);
        assert!(matches!(
            run(
                &mut view,
                &flags,
                Cmd::Reserve(Reserved {
                    account_id: "max".into(),
                    window: "seven_day".into(),
                    attempt: "x".into(),
                    amount_pct: 1.0
                })
            ),
            Err(Rejection::BadRequest(_))
        ));
    }

    #[test]
    fn a_reading_is_applied_once_and_caps_belong_to_metered_accounts() {
        let flags = Flags::from_iter([Flag::QuotaDispatch]);
        let mut view = MemView::new();
        let mut a = AccountDefined {
            account_id: "max".into(),
            provider: "claude-code".into(),
            harness: Some("claude".into()),
            cost_basis: "subscription".into(),
            owner_reserve_pct: 15.0,
            windows: vec!["five_hour".into()],
            bindings: vec!["w1".into()],
            refresh_checked: Vec::new(),
            spend_caps: [("card".to_string(), 25.0)].into_iter().collect(),
            account_ref: None,
        };
        assert!(run(&mut view, &flags, Cmd::Define(Box::new(a.clone()))).is_err());
        a.cost_basis = "metered".into();
        run(&mut view, &flags, Cmd::Define(Box::new(a))).unwrap();
        let read = |at: i64| {
            Cmd::Read(WindowRead {
                account_id: "max".into(),
                window: "five_hour".into(),
                utilization_pct: Some(30.0),
                reset_at: None,
                source: "provider".into(),
                observed_at: Some(at),
            })
        };
        run(&mut view, &flags, read(100)).unwrap();
        assert!(matches!(run(&mut view, &flags, read(100)), Err(Rejection::Conflict(_))));
        assert!(matches!(run(&mut view, &flags, read(99)), Err(Rejection::Conflict(_))));
        run(&mut view, &flags, read(101)).unwrap();
    }

    #[test]
    fn a_parked_step_keeps_its_work_and_an_early_release_restores_its_own_wait() {
        use crate::entities::step::Step;
        let flags = Flags::from_iter([Flag::QuotaDispatch]);
        let mut view = MemView::new();
        let job = json!({"id": "s1", "run_id": "run-1", "project": "demo", "stage": "implement", "status": "queued",
            "harness": "claude", "depends_on": [], "requirements": {}, "attempt": 2, "cycle": 0,
            "recovery_not_before": 1_700_000_000.0, "result": {"ok": false, "error": "window_exhausted"},
            "checkpoint": "c1"});
        view.put(&Step::from_v1(&job).unwrap());
        let until = 1_800_003_600;
        let park = |until| Cmd::Park {
            step_id: "s1".into(),
            until,
            reason: "max: five_hour is at 100%".into(),
        };
        run(&mut view, &flags, park(until)).unwrap();
        let doc = view.step("s1").unwrap().to_v1();
        assert_eq!(doc["recovery_not_before"], json!(until as f64));
        assert_eq!(doc["quota_wait"]["until"], json!(until));
        for (k, v) in [
            ("attempt", json!(2)),
            ("checkpoint", json!("c1")),
            ("result", job["result"].clone()),
        ] {
            assert_eq!(doc[k], v, "{k} is untouched");
        }
        assert!(
            matches!(run(&mut view, &flags, park(until)), Err(Rejection::Conflict(_))),
            "no repeat"
        );
        run(&mut view, &flags, park(until + 60)).unwrap();
        run(&mut view, &flags, Cmd::Unpark { step_id: "s1".into() }).unwrap();
        let doc = view.step("s1").unwrap().to_v1();
        assert_eq!(
            doc["recovery_not_before"],
            json!(1_700_000_000.0),
            "its own wait is back"
        );
        assert!(doc.get("quota_wait").is_none_or(Value::is_null));
        assert!(run(&mut view, &flags, Cmd::Unpark { step_id: "s1".into() }).is_err());
    }
}
