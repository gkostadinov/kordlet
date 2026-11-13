//! Campaigns, experiments and human actions: command family `campaign` (`ARCHITECTURE.md` 8.7, P8-07).
//!
//! State changes are `FieldsSet` events on the entity kinds [`CAMPAIGN`], [`TRIAL`] and [`HUMAN_ACTION`], so the
//! family has no event enum of its own. A campaign has an objective, a predicate, invariants and named pointers
//! (`current`, `last_healthy`, `last_verified`) with their history. A trial follows `crate::experiment`'s sequence,
//! each step chained on the previous receipt by its content id (64 hex characters; the caller checks the signed
//! receipt behind it before submitting); only a `passed` receipt moves the trial on, a failed or unknown one is kept
//! and the step is tried again. The binary is pinned once, at `built` or `deployed`, and a paired trial concludes only
//! when both arms (one `off`, one `on`, unique within the pair) ran that same binary. A human action carries its
//! instruction, the evidence expected, a timeout and the leases it holds: each an active lease of a Kordlet attempt,
//! checked when it opens. Only the owner closes one; a timed-out one answers its release again until nothing is
//! left, so a crash between the timeout and the release loses nothing. Events carry the submitter as their actor.
//!
//! The brief ([`brief`]) is computed from these documents and the live leases and approvals, never written by hand,
//! so it cannot lag: a session that starts after any number of wiped sessions reads the same state.

use kordlet_types::EntityDoc;
use kordlet_types::{EntityKind, IndexArg, IndexSpec, NewEvent};
use serde_json::{Map, Value, json};

use crate::engine::{Ctx, Decision, Rejection};
use crate::experiment::{STATES, check_step, same_binary};
use crate::view::{View, fields_set};

/// The entity kinds of this family.
pub const CAMPAIGN: EntityKind = EntityKind::new("campaign");
pub const TRIAL: EntityKind = EntityKind::new("experiment");
pub const HUMAN_ACTION: EntityKind = EntityKind::new("human_action");
/// Trials by campaign.
pub const TRIAL_INDEX: &str = "experiment_campaign";
/// Human actions by campaign.
pub const ACTION_INDEX: &str = "human_action_campaign";
/// The pointers a campaign keeps.
pub const POINTERS: &[&str] = &["current", "last_healthy", "last_verified"];

/// Commands of the `campaign` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    Create {
        id: String,
        objective: String,
        predicate: String,
        invariants: Vec<String>,
    },
    MovePointer {
        campaign: String,
        pointer: String,
        to: String,
    },
    OpenTrial {
        campaign: String,
        trial: String,
        pair: Option<(String, String)>,
    },
    TrialStep(Box<TrialStepArgs>),
    OpenHumanAction(Box<HumanActionArgs>),
    CloseHumanAction {
        id: String,
        evidence: String,
        /// Who submits it, from the authenticated identity: only `owner` closes a human action.
        by: String,
    },
    TimeoutHumanAction {
        id: String,
    },
}

/// One trial transition.
#[derive(Debug, Clone, PartialEq)]
pub struct TrialStepArgs {
    pub trial: String,
    pub to: String,
    pub receipt: String,
    pub prev_receipt: Option<String>,
    /// `passed`, `failed` or `unknown`: only `passed` moves the trial on; the others are kept like any receipt.
    pub receipt_status: String,
    /// Pinned once, at `built` or `deployed`.
    pub binary_sha256: Option<String>,
    /// Only on `concluded`.
    pub classification: Option<String>,
}

/// A human action.
#[derive(Debug, Clone, PartialEq)]
pub struct HumanActionArgs {
    pub id: String,
    pub campaign: String,
    pub instruction: String,
    pub evidence_expected: String,
    pub timeout_s: i64,
    /// `{resource, lease_id}` of the leases it holds.
    pub leases: Vec<Value>,
    pub safe_release: Vec<String>,
}

/// Replies of the `campaign` family.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Done {
        id: String,
    },
    /// A human action timed out: these resource commands release its leases through the safe steps.
    TimedOut {
        id: String,
        release: Vec<crate::command::resource::Cmd>,
    },
}

fn set(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

fn hex64(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn done(events: Vec<NewEvent>, id: String) -> Decision {
    let mut d = Decision::events(events);
    d.reply = crate::Reply::Campaign(Reply::Done { id });
    d
}

fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Registration point: decides one command of this family.
pub(crate) fn handle(ctx: &mut Ctx<'_>, cmd: Cmd) -> Result<Decision, Rejection> {
    let now = ctx.now.0;
    match cmd {
        Cmd::Create {
            id,
            objective,
            predicate,
            invariants,
        } => {
            if !name_ok(&id) || objective.trim().is_empty() {
                return Err(Rejection::BadRequest("a campaign needs an id and an objective".into()));
            }
            if ctx.view.entity(CAMPAIGN, &id).is_some() {
                return Err(Rejection::Conflict("The campaign exists".into()));
            }
            let fields = set(&[
                ("id", json!(id)),
                ("objective", json!(objective)),
                ("predicate", json!(predicate)),
                ("invariants", json!(invariants)),
                ("status", json!("open")),
                ("pointers", json!({})),
                ("pointer_history", json!([])),
            ]);
            Ok(done(vec![fields_set(CAMPAIGN, &id, fields, vec![])], id))
        }
        Cmd::MovePointer { campaign, pointer, to } => {
            let doc = ctx.view.entity(CAMPAIGN, &campaign).ok_or(Rejection::NotFound)?;
            if !POINTERS.contains(&pointer.as_str()) || to.trim().is_empty() {
                return Err(Rejection::BadRequest(
                    "a pointer is current, last_healthy or last_verified".into(),
                ));
            }
            let mut pointers = doc.get("pointers").cloned().unwrap_or(json!({}));
            let from = pointers.get(&pointer).cloned().unwrap_or(Value::Null);
            pointers[&pointer] = json!(to);
            let mut history = doc
                .get("pointer_history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            history.push(json!({"pointer": pointer, "from": from, "to": to, "at_us": now}));
            let fields = set(&[("pointers", pointers), ("pointer_history", Value::Array(history))]);
            Ok(done(vec![fields_set(CAMPAIGN, &campaign, fields, vec![])], campaign))
        }
        Cmd::OpenTrial { campaign, trial, pair } => {
            ctx.view.entity(CAMPAIGN, &campaign).ok_or(Rejection::NotFound)?;
            if !name_ok(&trial) || ctx.view.entity(TRIAL, &trial).is_some() {
                return Err(Rejection::Conflict("The trial exists or its id is not a name".into()));
            }
            let siblings = ctx.view.query(TRIAL_INDEX, &[IndexArg::from(campaign.as_str())]);
            if let Some((name, arm)) = &pair {
                if !name_ok(name) || !matches!(arm.as_str(), "off" | "on") {
                    return Err(Rejection::BadRequest("a pair has a name and an arm, off or on".into()));
                }
                let taken = siblings.iter().any(|d| {
                    d.doc.get("pair").and_then(Value::as_str) == Some(name.as_str())
                        && d.doc.get("arm").and_then(Value::as_str) == Some(arm.as_str())
                });
                if taken {
                    return Err(Rejection::Conflict("That arm of the pair is already open".into()));
                }
            }
            let fields = set(&[
                ("id", json!(trial)),
                ("campaign", json!(campaign)),
                ("state", json!("")),
                ("last_receipt", Value::Null),
                ("receipts", json!([])),
                ("pair", json!(pair.as_ref().map(|(p, _)| p))),
                ("arm", json!(pair.as_ref().map(|(_, a)| a))),
                ("seq", json!(siblings.len() + 1)),
                ("opened_us", json!(now)),
            ]);
            Ok(done(vec![fields_set(TRIAL, &trial, fields, vec![])], trial))
        }
        Cmd::TrialStep(args) => {
            let a = *args;
            let doc = ctx.view.entity(TRIAL, &a.trial).ok_or(Rejection::NotFound)?;
            if !hex64(&a.receipt) || a.prev_receipt.as_deref().is_some_and(|p| !hex64(p)) {
                return Err(Rejection::BadRequest(
                    "a receipt is named by its content id (64 hex characters)".into(),
                ));
            }
            if !matches!(a.receipt_status.as_str(), "passed" | "failed" | "unknown") {
                return Err(Rejection::BadRequest(
                    "a receipt status is passed, failed or unknown".into(),
                ));
            }
            if a.classification.is_some() && a.to != "concluded" {
                return Err(Rejection::BadRequest("only a concluded trial is classified".into()));
            }
            check_step(
                &doc,
                &a.to,
                &a.receipt,
                a.prev_receipt.as_deref(),
                a.classification.as_deref(),
            )
            .map_err(|e| Rejection::Conflict(e.to_string()))?;
            let passed = a.receipt_status == "passed";
            let pinned = doc.get("binary_sha256").and_then(Value::as_str).map(str::to_string);
            let mut binary = pinned.clone();
            if let Some(b) = &a.binary_sha256 {
                if !matches!(a.to.as_str(), "built" | "deployed") || !hex64(b) {
                    return Err(Rejection::BadRequest(
                        "the binary's sha256 (64 hex characters) is given at built or deployed".into(),
                    ));
                }
                if pinned.as_deref().is_some_and(|p| p != b) {
                    return Err(Rejection::Conflict("The trial's binary is already pinned".into()));
                }
                if passed {
                    binary = Some(b.clone());
                }
            }
            if a.to == "concluded"
                && passed
                && let Some(pair) = doc.get("pair").and_then(Value::as_str)
            {
                let mine = doc.get("arm").and_then(Value::as_str).unwrap_or("");
                let campaign = doc.get("campaign").and_then(Value::as_str).unwrap_or("");
                let others: Vec<EntityDoc> = ctx
                    .view
                    .query(TRIAL_INDEX, &[IndexArg::from(campaign)])
                    .into_iter()
                    .filter(|d| {
                        d.doc.get("pair").and_then(Value::as_str) == Some(pair)
                            && d.doc.get("arm").and_then(Value::as_str) != Some(mine)
                    })
                    .collect();
                let [other] = others.as_slice() else {
                    return Err(Rejection::Conflict("the pair's other arm is missing".into()));
                };
                let mut me = doc.clone();
                me["binary_sha256"] = json!(binary);
                same_binary(&me, &other.doc).map_err(|e| Rejection::Conflict(e.to_string()))?;
            }
            let mut receipts = doc
                .get("receipts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            receipts.push(json!({"id": a.receipt, "state": a.to, "status": a.receipt_status, "at_us": now}));
            // A failed or unknown receipt is kept and chains the next try, but the trial stays where it was.
            let mut fields = set(&[("last_receipt", json!(a.receipt)), ("receipts", Value::Array(receipts))]);
            if passed {
                fields.insert("state".into(), json!(a.to));
                fields.insert("binary_sha256".into(), json!(binary));
                if a.to == "concluded" {
                    fields.insert("classification".into(), json!(a.classification));
                }
            }
            Ok(done(vec![fields_set(TRIAL, &a.trial, fields, vec![])], a.trial))
        }
        Cmd::OpenHumanAction(args) => {
            let a = *args;
            ctx.view.entity(CAMPAIGN, &a.campaign).ok_or(Rejection::NotFound)?;
            if !name_ok(&a.id) || a.instruction.trim().is_empty() || a.evidence_expected.trim().is_empty() {
                return Err(Rejection::BadRequest(
                    "a human action needs an id, an instruction and the evidence expected".into(),
                ));
            }
            if !(60..=7 * 86_400).contains(&a.timeout_s) {
                return Err(Rejection::BadRequest(
                    "a human action times out between a minute and a week".into(),
                ));
            }
            if ctx.view.entity(HUMAN_ACTION, &a.id).is_some() {
                return Err(Rejection::Conflict("The human action exists".into()));
            }
            // Every lease is named exactly, once, and is an active lease of a Kordlet attempt: never another
            // session's (an external holder's) lease, which its timeout would otherwise release.
            let named =
                crate::human_action::leases_named(&json!({"leases": a.leases})).map_err(Rejection::BadRequest)?;
            let mut seen = std::collections::BTreeSet::new();
            for (resource, lease_id) in &named {
                let lease = ctx
                    .view
                    .entity(crate::entities::resource::KIND, resource)
                    .and_then(|d| d.get("leases").and_then(|l| l.get(lease_id)).cloned());
                let ok = lease.as_ref().is_some_and(|l| {
                    l.get("state").and_then(Value::as_str) == Some("active")
                        && l.get("holder")
                            .and_then(Value::as_str)
                            .is_some_and(|h| h.starts_with("kordlet:"))
                });
                if !ok || !seen.insert((resource, lease_id)) {
                    return Err(Rejection::Conflict(format!(
                        "{resource}/{lease_id} is not an active lease of a Kordlet attempt, or is named twice"
                    )));
                }
            }
            let fields = set(&[
                ("id", json!(a.id)),
                ("campaign", json!(a.campaign)),
                ("instruction", json!(a.instruction)),
                ("evidence_expected", json!(a.evidence_expected)),
                ("deadline_us", json!(now + a.timeout_s * 1_000_000)),
                ("leases", json!(a.leases)),
                ("safe_release", json!(a.safe_release)),
                ("status", json!("open")),
            ]);
            Ok(done(vec![fields_set(HUMAN_ACTION, &a.id, fields, vec![])], a.id))
        }
        Cmd::CloseHumanAction { id, evidence, by } => {
            if by != "owner" {
                return Err(Rejection::Forbidden("Only the owner closes a human action".into()));
            }
            let doc = ctx.view.entity(HUMAN_ACTION, &id).ok_or(Rejection::NotFound)?;
            if doc.get("status").and_then(Value::as_str) != Some("open") || evidence.trim().is_empty() {
                return Err(Rejection::Conflict(
                    "Only an open action closes, with its evidence".into(),
                ));
            }
            let fields = set(&[
                ("status", json!("done")),
                ("evidence", json!(evidence)),
                ("closed_at_us", json!(now)),
            ]);
            Ok(done(vec![fields_set(HUMAN_ACTION, &id, fields, vec![])], id))
        }
        Cmd::TimeoutHumanAction { id } => {
            let doc = ctx.view.entity(HUMAN_ACTION, &id).ok_or(Rejection::NotFound)?;
            let status = doc.get("status").and_then(Value::as_str).unwrap_or_default();
            let due = doc.get("deadline_us").and_then(Value::as_i64).is_some_and(|t| t <= now);
            let release = |d: &Value| crate::human_action::on_timeout(d, ctx.view, now).map_err(Rejection::BadRequest);
            let (events, release) = match status {
                "open" if due => {
                    let mut closed = doc.clone();
                    closed["closed_at_us"] = json!(now);
                    let release = release(&closed)?;
                    let fields = set(&[("status", json!("timed_out")), ("closed_at_us", json!(now))]);
                    (vec![fields_set(HUMAN_ACTION, &id, fields, vec![])], release)
                }
                // Asked again (after a crash, or by the sweep): the release of what is still held, nothing new.
                "timed_out" => (Vec::new(), release(&doc)?),
                _ => return Err(Rejection::Conflict("The action is not past its timeout".into())),
            };
            let mut d = Decision::events(events);
            d.reply = crate::Reply::Campaign(Reply::TimedOut { id, release });
            Ok(d)
        }
    }
}

/// An open trial as the brief shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenTrial {
    pub id: String,
    pub state: String,
    pub last_receipt: Option<String>,
    /// The state it may move to next (a failed step is tried again: the same state).
    pub next_state: String,
    /// `off` or `on` for an arm of a pair.
    pub arm: Option<String>,
}

/// What a session of a campaign is told at its start: computed, never written.
#[derive(Debug, Clone, PartialEq)]
pub struct CampaignBrief {
    pub objective: String,
    pub status: String,
    pub pointers: Value,
    /// Every trial not concluded, in the order they were opened (both arms of a pair).
    pub open_trials: Vec<OpenTrial>,
    pub open_human_actions: Vec<String>,
    pub invariants: Vec<String>,
}

/// The brief of a campaign from the view.
pub fn brief(view: &dyn View, campaign: &str) -> Option<CampaignBrief> {
    let doc = view.entity(CAMPAIGN, campaign)?;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let mut trials = view.query(TRIAL_INDEX, &[IndexArg::from(campaign)]);
    trials.sort_by_key(|t| (t.doc.get("seq").and_then(Value::as_u64).unwrap_or(0), t.id.clone()));
    let open_trials = trials
        .iter()
        .filter(|t| {
            !matches!(
                t.doc.get("state").and_then(Value::as_str),
                Some("concluded" | "restored")
            )
        })
        .map(|t| {
            let state = s(&t.doc, "state");
            let next_state = if state.is_empty() {
                STATES[0].to_string()
            } else {
                STATES
                    .iter()
                    .position(|x| *x == state)
                    .and_then(|i| STATES.get(i + 1))
                    .map_or_else(String::new, |x| x.to_string())
            };
            OpenTrial {
                id: t.id.clone(),
                state,
                last_receipt: t.doc.get("last_receipt").and_then(Value::as_str).map(str::to_string),
                next_state,
                arm: t.doc.get("arm").and_then(Value::as_str).map(str::to_string),
            }
        })
        .collect();
    let mut actions: Vec<String> = view
        .query(ACTION_INDEX, &[IndexArg::from(campaign)])
        .into_iter()
        .filter(|d| d.doc.get("status").and_then(Value::as_str) == Some("open"))
        .map(|d| d.id)
        .collect();
    actions.sort();
    Some(CampaignBrief {
        objective: s(&doc, "objective"),
        status: s(&doc, "status"),
        pointers: doc.get("pointers").cloned().unwrap_or(json!({})),
        open_trials,
        open_human_actions: actions,
        invariants: doc
            .get("invariants")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
    })
}

fn by_campaign(doc: &Value) -> Vec<IndexArg> {
    doc.get("campaign")
        .and_then(Value::as_str)
        .map(|c| vec![IndexArg::from(c)])
        .unwrap_or_default()
}

/// Registration point: the indexes this family declares.
pub fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec {
            name: TRIAL_INDEX,
            kind: TRIAL,
            columns: &["campaign"],
            extract: by_campaign,
        },
        IndexSpec {
            name: ACTION_INDEX,
            kind: HUMAN_ACTION,
            columns: &["campaign"],
            extract: by_campaign,
        },
    ]
}

#[cfg(test)]
mod tests {
    use kordlet_types::{Entropy, Flags, TsUs};

    use super::*;
    use crate::engine::{Actor, Command, Submission};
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

    struct Seq(u8);

    impl Entropy for Seq {
        fn fill(&mut self, buf: &mut [u8]) {
            for b in buf {
                self.0 = self.0.wrapping_add(1);
                *b = self.0;
            }
        }
    }

    fn run(view: &mut MemView, now: i64, cmd: Cmd) -> Result<crate::Reply, Rejection> {
        let config = crate::config::Config::default();
        let flags = Flags::none();
        let mut entropy = Seq(0);
        let mut ctx = Ctx {
            view,
            now: TsUs(now),
            config: &config,
            flags: &flags,
            prompts: &NoKit,
            entropy: &mut entropy,
        };
        let d = crate::engine::decide(&mut ctx, Submission::new(Command::Campaign(cmd), Actor::new("test")))?;
        view.apply_events(&d.events);
        Ok(d.reply)
    }

    /// The content id a receipt named `name` would have.
    fn rid(name: &str) -> String {
        kordlet_types::hash::sha256_hex(name.as_bytes())
    }

    fn bin(name: &str) -> String {
        kordlet_types::hash::sha256_hex(format!("binary {name}").as_bytes())
    }

    fn step(trial: &str, to: &str, receipt: &str, prev: Option<&str>, status: &str) -> Cmd {
        Cmd::TrialStep(Box::new(TrialStepArgs {
            trial: trial.into(),
            to: to.into(),
            receipt: rid(receipt),
            prev_receipt: prev.map(rid),
            receipt_status: status.into(),
            binary_sha256: (to == "built").then(|| bin("1")),
            classification: (to == "concluded").then(|| "progress".to_string()),
        }))
    }

    fn campaign(view: &mut MemView, id: &str) {
        run(
            view,
            1,
            Cmd::Create {
                id: id.into(),
                objective: "boot the board".into(),
                predicate: "booted".into(),
                invariants: vec!["router reachable".into()],
            },
        )
        .unwrap();
    }

    fn open(view: &mut MemView, c: &str, trial: &str, pair: Option<(&str, &str)>) -> Result<crate::Reply, Rejection> {
        run(
            view,
            2,
            Cmd::OpenTrial {
                campaign: c.into(),
                trial: trial.into(),
                pair: pair.map(|(p, a)| (p.to_string(), a.to_string())),
            },
        )
    }

    #[test]
    fn a_hundred_trials_resume_from_derived_state_and_a_failed_step_is_kept_and_tried_again() {
        let mut view = MemView::new();
        campaign(&mut view, "boot");
        for n in 0..100 {
            let trial = format!("t{n}");
            open(&mut view, "boot", &trial, None).unwrap();
            // A session dies after any number of steps; the next one reads the brief and carries on.
            let mut prev: Option<String> = None;
            for (i, state) in STATES.iter().take(15).enumerate() {
                let b = brief(&view, "boot").unwrap();
                assert_eq!(b.open_trials.len(), 1);
                assert_eq!(b.open_trials[0].next_state, *state, "the brief knows where to resume");
                assert_eq!(b.open_trials[0].last_receipt, prev.as_deref().map(rid));
                if i == 5 {
                    let failed = format!("{trial}-r{i}f");
                    run(&mut view, 3, step(&trial, state, &failed, prev.as_deref(), "failed")).unwrap();
                    let b = brief(&view, "boot").unwrap();
                    assert_eq!(b.open_trials[0].next_state, *state, "a failed step does not move it on");
                    prev = Some(failed);
                }
                let receipt = format!("{trial}-r{i}");
                run(&mut view, 3, step(&trial, state, &receipt, prev.as_deref(), "passed")).unwrap();
                prev = Some(receipt);
            }
        }
        let b = brief(&view, "boot").unwrap();
        assert!(b.open_trials.is_empty(), "every trial concluded");
        let t = view.entity(TRIAL, "t50").unwrap();
        assert_eq!(t["receipts"].as_array().unwrap().len(), 16);
        assert_eq!(t["receipts"][5]["status"], "failed", "a failed receipt is kept");
        assert_eq!(t["classification"], "progress");
        assert!(
            run(
                &mut view,
                4,
                step("t50", "restored", "t50-r1", Some("t50-r14"), "passed")
            )
            .is_err(),
            "no receipt reuse"
        );
        run(
            &mut view,
            4,
            step("t50", "restored", "t50-r15", Some("t50-r14"), "passed"),
        )
        .unwrap();
        assert_eq!(
            view.entity(TRIAL, "t50").unwrap()["classification"],
            "progress",
            "a later step never erases the classification"
        );
        // Trials are listed in the order they were opened, not by id.
        campaign(&mut view, "order");
        open(&mut view, "order", "o10", None).unwrap();
        open(&mut view, "order", "o2", None).unwrap();
        let ids: Vec<String> = brief(&view, "order")
            .unwrap()
            .open_trials
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, ["o10", "o2"]);
        let bad = Cmd::TrialStep(Box::new(TrialStepArgs {
            trial: "o2".into(),
            to: "hypothesised".into(),
            receipt: "r-1".into(),
            prev_receipt: None,
            receipt_status: "passed".into(),
            binary_sha256: None,
            classification: None,
        }));
        assert!(run(&mut view, 5, bad).is_err(), "a receipt is named by its content id");
    }

    #[test]
    fn a_pair_concludes_only_on_one_pinned_binary_with_one_arm_each() {
        let mut view = MemView::new();
        campaign(&mut view, "c");
        open(&mut view, "c", "off", Some(("p1", "off"))).unwrap();
        open(&mut view, "c", "on", Some(("p1", "on"))).unwrap();
        assert!(
            open(&mut view, "c", "on2", Some(("p1", "on"))).is_err(),
            "one trial per arm"
        );
        assert!(
            open(&mut view, "c", "x", Some(("p 1", "on"))).is_err(),
            "a pair is a name"
        );
        assert_eq!(brief(&view, "c").unwrap().open_trials.len(), 2, "both arms are shown");
        let walk = |view: &mut MemView, t: &str, b: &str| {
            let mut prev: Option<String> = None;
            for (i, state) in STATES.iter().take(14).enumerate() {
                let r = format!("{t}-{i}");
                let mut s = step(t, state, &r, prev.as_deref(), "passed");
                if let Cmd::TrialStep(a) = &mut s {
                    a.binary_sha256 = (*state == "built").then(|| bin(b));
                }
                run(view, 2, s).unwrap();
                prev = Some(r);
            }
            prev
        };
        let off_last = walk(&mut view, "off", "A");
        let on_last = walk(&mut view, "on", "B");
        assert!(
            run(
                &mut view,
                3,
                step("on", "concluded", "on-c", on_last.as_deref(), "passed")
            )
            .is_err(),
            "different binaries"
        );
        // The binary is pinned at built and cannot be named again at conclusion or changed afterwards.
        let mut late = step("on", "concluded", "on-c2", on_last.as_deref(), "passed");
        if let Cmd::TrialStep(a) = &mut late {
            a.binary_sha256 = Some(bin("A"));
        }
        assert!(run(&mut view, 3, late).is_err(), "no binary at conclusion");
        run(
            &mut view,
            3,
            step("off", "concluded", "off-c", off_last.as_deref(), "passed"),
        )
        .expect_err("the other arm ran B");
        // A second campaign whose arms ran the same binary concludes.
        campaign(&mut view, "same");
        open(&mut view, "same", "s-off", Some(("p", "off"))).unwrap();
        open(&mut view, "same", "s-on", Some(("p", "on"))).unwrap();
        let a = walk(&mut view, "s-off", "Z");
        walk(&mut view, "s-on", "Z");
        run(
            &mut view,
            3,
            step("s-off", "concluded", "s-off-c", a.as_deref(), "passed"),
        )
        .unwrap();
        assert_eq!(view.entity(TRIAL, "s-off").unwrap()["state"], "concluded");
    }

    #[test]
    fn a_human_action_names_only_live_attempt_leases_is_closed_by_the_owner_and_its_release_survives_a_crash() {
        let mut view = MemView::new();
        campaign(&mut view, "c");
        let lease = |holder: &str| json!({"holder": holder, "state": "active", "hold": null});
        view.put_doc(EntityDoc {
            kind: crate::entities::resource::KIND,
            id: "board:lab".into(),
            rev: 1,
            status: None,
            doc: json!({"id": "board:lab", "leases": {"l1": lease("kordlet:s1:1"), "ext": lease("external:other")}}),
        });
        let action = |id: &str, leases: Vec<Value>| {
            Cmd::OpenHumanAction(Box::new(HumanActionArgs {
                id: id.into(),
                campaign: "c".into(),
                instruction: "Plug the serial cable into port 2".into(),
                evidence_expected: "a photo of the port".into(),
                timeout_s: 600,
                leases,
                safe_release: vec!["power off".into()],
            }))
        };
        let l1 = json!({"resource": "board:lab", "lease_id": "l1"});
        for bad in [
            vec![json!({"resource": "board:lab", "lease_id": "ext"})],
            vec![json!({"resource": "board:lab", "lease_id": "gone"})],
            vec![json!({"resource": "board:lab"})],
            vec![l1.clone(), l1.clone()],
        ] {
            assert!(run(&mut view, 1, action("bad", bad.clone())).is_err(), "{bad:?}");
        }
        run(&mut view, 1, action("plug-in", vec![l1.clone()])).unwrap();
        assert!(
            run(&mut view, 1, action("plug-in", vec![l1])).is_err(),
            "never reopened"
        );
        assert_eq!(brief(&view, "c").unwrap().open_human_actions, ["plug-in"]);
        let close = |by: &str| Cmd::CloseHumanAction {
            id: "plug-in".into(),
            evidence: "photo".into(),
            by: by.into(),
        };
        assert!(matches!(
            run(&mut view, 2, close("agent:s1")),
            Err(Rejection::Forbidden(_))
        ));
        assert!(
            run(&mut view, 100_000_000, Cmd::TimeoutHumanAction { id: "plug-in".into() }).is_err(),
            "not yet"
        );
        let timeout = |view: &mut MemView| match run(
            view,
            700_000_001,
            Cmd::TimeoutHumanAction { id: "plug-in".into() },
        )
        .unwrap()
        {
            crate::Reply::Campaign(Reply::TimedOut { release, .. }) => release,
            other => panic!("{other:?}"),
        };
        assert_eq!(timeout(&mut view).len(), 1);
        assert!(brief(&view, "c").unwrap().open_human_actions.is_empty());
        // The release was lost in a crash: asking again answers it again, and records nothing new.
        assert_eq!(timeout(&mut view).len(), 1, "re-derived from the live lease");
        assert!(
            run(&mut view, 3, close("owner")).is_err(),
            "a timed-out action is not closed"
        );
    }
}
