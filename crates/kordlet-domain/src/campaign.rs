//! Campaigns, experiments and human actions: command family `campaign` (`ARCHITECTURE.md` 8.7, P8-07).
//!
//! State changes are `FieldsSet` events on the entity kinds [`CAMPAIGN`], [`TRIAL`] and [`HUMAN_ACTION`], so the
//! family has no event enum of its own. A campaign has an objective, a predicate, invariants and named pointers
//! (`current`, `last_healthy`, `last_verified`) with their history. A trial follows `crate::experiment`'s sequence,
//! each step chained on the previous receipt; a paired trial concludes only when both arms ran the same binary. A
//! human action carries its instruction, the evidence expected, a timeout and the leases it holds.
//!
//! The brief ([`brief`]) is computed from these documents and the live leases and approvals, never written by hand,
//! so it cannot lag: a session that starts after any number of wiped sessions reads the same state.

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
    /// `passed` or `failed`: a failed step's receipt is kept like any other.
    pub receipt_status: String,
    pub binary_sha256: Option<String>,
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

fn with_actor(mut e: NewEvent, actor: &str) -> NewEvent {
    e.actor = actor.to_string();
    e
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
            Ok(done(
                vec![with_actor(fields_set(CAMPAIGN, &id, fields, vec![]), "owner")],
                id,
            ))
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
            Ok(done(
                vec![with_actor(fields_set(CAMPAIGN, &campaign, fields, vec![]), "system")],
                campaign,
            ))
        }
        Cmd::OpenTrial { campaign, trial, pair } => {
            ctx.view.entity(CAMPAIGN, &campaign).ok_or(Rejection::NotFound)?;
            if !name_ok(&trial) || ctx.view.entity(TRIAL, &trial).is_some() {
                return Err(Rejection::Conflict("The trial exists or its id is not a name".into()));
            }
            if let Some((_, arm)) = &pair
                && !matches!(arm.as_str(), "off" | "on")
            {
                return Err(Rejection::BadRequest("an arm is off or on".into()));
            }
            let fields = set(&[
                ("id", json!(trial)),
                ("campaign", json!(campaign)),
                ("state", json!("")),
                ("last_receipt", Value::Null),
                ("receipts", json!([])),
                ("pair", json!(pair.as_ref().map(|(p, _)| p))),
                ("arm", json!(pair.as_ref().map(|(_, a)| a))),
            ]);
            Ok(done(
                vec![with_actor(fields_set(TRIAL, &trial, fields, vec![]), "system")],
                trial,
            ))
        }
        Cmd::TrialStep(args) => {
            let a = *args;
            let doc = ctx.view.entity(TRIAL, &a.trial).ok_or(Rejection::NotFound)?;
            check_step(
                &doc,
                &a.to,
                &a.receipt,
                a.prev_receipt.as_deref(),
                a.classification.as_deref(),
            )
            .map_err(|e| Rejection::Conflict(e.to_string()))?;
            if !matches!(a.receipt_status.as_str(), "passed" | "failed" | "unknown") {
                return Err(Rejection::BadRequest(
                    "a receipt status is passed, failed or unknown".into(),
                ));
            }
            let mut binary = doc.get("binary_sha256").cloned().unwrap_or(Value::Null);
            if let Some(b) = &a.binary_sha256 {
                binary = json!(b);
            }
            if a.to == "concluded"
                && let Some(pair) = doc.get("pair").and_then(Value::as_str)
            {
                let mine = doc.get("arm").and_then(Value::as_str).unwrap_or("");
                let other = ctx
                    .view
                    .query(
                        TRIAL_INDEX,
                        &[IndexArg::from(
                            doc.get("campaign").and_then(Value::as_str).unwrap_or(""),
                        )],
                    )
                    .into_iter()
                    .find(|d| {
                        d.doc.get("pair").and_then(Value::as_str) == Some(pair)
                            && d.doc.get("arm").and_then(Value::as_str) != Some(mine)
                    })
                    .ok_or_else(|| Rejection::Conflict("the pair's other arm is missing".into()))?;
                let mut me = doc.clone();
                me["binary_sha256"] = binary.clone();
                same_binary(&me, &other.doc).map_err(|e| Rejection::Conflict(e.to_string()))?;
            }
            let mut receipts = doc
                .get("receipts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            receipts.push(json!({"id": a.receipt, "state": a.to, "status": a.receipt_status, "at_us": now}));
            let fields = set(&[
                ("state", json!(a.to)),
                ("last_receipt", json!(a.receipt)),
                ("receipts", Value::Array(receipts)),
                ("binary_sha256", binary),
                ("classification", json!(a.classification)),
            ]);
            Ok(done(
                vec![with_actor(fields_set(TRIAL, &a.trial, fields, vec![]), "system")],
                a.trial,
            ))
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
            Ok(done(
                vec![with_actor(fields_set(HUMAN_ACTION, &a.id, fields, vec![]), "system")],
                a.id,
            ))
        }
        Cmd::CloseHumanAction { id, evidence } => {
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
            Ok(done(
                vec![with_actor(fields_set(HUMAN_ACTION, &id, fields, vec![]), "owner")],
                id,
            ))
        }
        Cmd::TimeoutHumanAction { id } => {
            let doc = ctx.view.entity(HUMAN_ACTION, &id).ok_or(Rejection::NotFound)?;
            let due = doc.get("deadline_us").and_then(Value::as_i64).is_some_and(|t| t <= now);
            if doc.get("status").and_then(Value::as_str) != Some("open") || !due {
                return Err(Rejection::Conflict("The action is not past its timeout".into()));
            }
            let release = crate::human_action::on_timeout(&doc);
            let fields = set(&[("status", json!("timed_out")), ("closed_at_us", json!(now))]);
            let mut d = Decision::events(vec![with_actor(
                fields_set(HUMAN_ACTION, &id, fields, vec![]),
                "system",
            )]);
            d.reply = crate::Reply::Campaign(Reply::TimedOut { id, release });
            Ok(d)
        }
    }
}

/// What a session of a campaign is told at its start: computed, never written.
#[derive(Debug, Clone, PartialEq)]
pub struct CampaignBrief {
    pub objective: String,
    pub status: String,
    pub pointers: Value,
    /// The open trial: id, state and last receipt.
    pub open_trial: Option<(String, String, Option<String>)>,
    /// The state the open trial may move to next.
    pub next_state: Option<String>,
    pub open_human_actions: Vec<String>,
    pub invariants: Vec<String>,
}

/// The brief of a campaign from the view.
pub fn brief(view: &dyn View, campaign: &str) -> Option<CampaignBrief> {
    let doc = view.entity(CAMPAIGN, campaign)?;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let mut trials = view.query(TRIAL_INDEX, &[IndexArg::from(campaign)]);
    trials.sort_by(|a, b| a.id.cmp(&b.id));
    let open = trials.iter().rev().find(|t| {
        !matches!(
            t.doc.get("state").and_then(Value::as_str),
            Some("concluded" | "restored")
        )
    });
    let open_trial = open.map(|t| {
        (
            t.id.clone(),
            s(&t.doc, "state"),
            t.doc.get("last_receipt").and_then(Value::as_str).map(str::to_string),
        )
    });
    let next_state = open_trial.as_ref().map(|(_, state, _)| {
        if state.is_empty() {
            STATES[0].to_string()
        } else {
            STATES
                .iter()
                .position(|x| x == state)
                .and_then(|i| STATES.get(i + 1))
                .map_or_else(String::new, |x| x.to_string())
        }
    });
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
        open_trial,
        next_state,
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

    fn step(trial: &str, to: &str, receipt: &str, prev: Option<&str>) -> Cmd {
        Cmd::TrialStep(Box::new(TrialStepArgs {
            trial: trial.into(),
            to: to.into(),
            receipt: receipt.into(),
            prev_receipt: prev.map(str::to_string),
            receipt_status: if receipt.ends_with('f') {
                "failed".into()
            } else {
                "passed".into()
            },
            binary_sha256: Some("bin-1".into()),
            classification: (to == "concluded").then(|| "progress".to_string()),
        }))
    }

    #[test]
    fn a_hundred_trials_resume_from_derived_state_after_every_session_is_wiped() {
        let mut view = MemView::new();
        run(
            &mut view,
            1,
            Cmd::Create {
                id: "boot".into(),
                objective: "boot the board".into(),
                predicate: "booted".into(),
                invariants: vec!["router reachable".into()],
            },
        )
        .unwrap();
        for n in 0..100 {
            let trial = format!("t{n:03}");
            run(
                &mut view,
                2,
                Cmd::OpenTrial {
                    campaign: "boot".into(),
                    trial: trial.clone(),
                    pair: None,
                },
            )
            .unwrap();
            // A session dies after a random number of steps; the next one reads the brief and carries on.
            let mut prev: Option<String> = None;
            for (i, state) in STATES.iter().take(15).enumerate() {
                let b = brief(&view, "boot").unwrap();
                assert_eq!(b.next_state.as_deref(), Some(*state), "the brief knows where to resume");
                assert_eq!(b.open_trial.as_ref().map(|t| t.2.clone()), Some(prev.clone()));
                let receipt = format!("{trial}-r{i}{}", if i == 5 { "f" } else { "" });
                run(&mut view, 3, step(&trial, state, &receipt, prev.as_deref())).unwrap();
                prev = Some(receipt);
            }
        }
        let b = brief(&view, "boot").unwrap();
        assert!(b.open_trial.is_none(), "every trial concluded");
        let t = view.entity(TRIAL, "t050").unwrap();
        assert_eq!(t["receipts"].as_array().unwrap().len(), 15);
        assert_eq!(t["receipts"][5]["status"], "failed", "a failed receipt is kept");
        assert!(
            run(&mut view, 4, step("t050", "restored", "t050-r1", Some("t050-r14"))).is_err(),
            "no receipt reuse"
        );
    }

    #[test]
    fn a_pair_concludes_only_on_the_same_binary_and_a_timed_out_action_releases_its_leases() {
        let mut view = MemView::new();
        run(
            &mut view,
            1,
            Cmd::Create {
                id: "c".into(),
                objective: "o".into(),
                predicate: "p".into(),
                invariants: vec![],
            },
        )
        .unwrap();
        for (t, arm) in [("off", "off"), ("on", "on")] {
            run(
                &mut view,
                1,
                Cmd::OpenTrial {
                    campaign: "c".into(),
                    trial: t.into(),
                    pair: Some(("p1".into(), arm.into())),
                },
            )
            .unwrap();
        }
        let walk = |view: &mut MemView, t: &str, bin: &str| {
            let mut prev: Option<String> = None;
            for (i, state) in STATES.iter().take(14).enumerate() {
                let r = format!("{t}-{i}");
                let mut s = step(t, state, &r, prev.as_deref());
                if let Cmd::TrialStep(a) = &mut s {
                    a.binary_sha256 = Some(bin.into());
                }
                run(view, 2, s).unwrap();
                prev = Some(r);
            }
            prev
        };
        let off_last = walk(&mut view, "off", "bin-A");
        let on_last = walk(&mut view, "on", "bin-B");
        assert!(
            run(&mut view, 3, step("on", "concluded", "on-c", on_last.as_deref())).is_err(),
            "different binaries"
        );
        let _ = off_last;
        run(
            &mut view,
            1,
            Cmd::OpenHumanAction(Box::new(HumanActionArgs {
                id: "plug-in".into(),
                campaign: "c".into(),
                instruction: "Plug the serial cable into port 2".into(),
                evidence_expected: "a photo of the port".into(),
                timeout_s: 600,
                leases: vec![json!({"resource": "board:lab", "lease_id": "l1"})],
                safe_release: vec!["power off".into()],
            })),
        )
        .unwrap();
        assert_eq!(brief(&view, "c").unwrap().open_human_actions, ["plug-in"]);
        assert!(
            run(&mut view, 100_000_000, Cmd::TimeoutHumanAction { id: "plug-in".into() }).is_err(),
            "not yet"
        );
        match run(&mut view, 700_000_001, Cmd::TimeoutHumanAction { id: "plug-in".into() }).unwrap() {
            crate::Reply::Campaign(Reply::TimedOut { release, .. }) => assert_eq!(release.len(), 1),
            other => panic!("{other:?}"),
        }
        assert!(brief(&view, "c").unwrap().open_human_actions.is_empty());
    }
}
