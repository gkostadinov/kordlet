//! The eval role's channel to the controller for kit commands (`ARCHITECTURE.md` 7.4, 7.8, P7-07).
//!
//! The role writes back only the journaled pointer moves of its loop. It does so through the controller's eval
//! endpoint (`kordlet_controller::admin_sock`, `eval` in the controller's run directory), which reads a scope's
//! `kit` document (`kit-doc`) and takes one kit command at a time (`kit-command`, the domain's wire form). The
//! controller journals each command as `eval` and decides it like any other: it refuses what the eval plane may not
//! issue (moving a pointer except to roll back, lifting a pause).
//!
//! A promotion names a kit whose content the controller holds: the role first puts the candidate's files into the
//! controller's content store ([`KitChannel::put_kit`], `kit-put`), which admits them under the kit validator and
//! the builtin's bounds and journals that it holds them.
//!
//! [`canary::KitJournal::doc`] answers `Option`, and a missing document reads as "no champion": a channel that
//! failed to read would look like a pointer that moved. So the role reads each scope's document first
//! ([`KitChannel::refresh`]) and drives the scope only when that read worked; [`canary::drive`] then sees that
//! document, refreshed after every command the controller took. Once a refresh fails, the channel takes no more
//! commands until the next refresh works, so the pass stops short and the next one picks up where it stopped.
//!
//! The gate pass queues its candidate replays through the same endpoint ([`KitChannel::queue_replay`],
//! `queue-replay`) and reads them back ([`KitChannel::replay_result`], `replay-result`): the controller keeps a
//! replay's case and oracle apart from the step, offers it only to an attested worker while custody is isolated, and
//! answers each replicate's cost as its custody session settled it, never as the worker reported it.
//!
//! [`outcome_of`] turns a finished card's record into what the monitors count, and [`lineage_of`] reads a scope's
//! champion lineage from its document for the sealed audit.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kordlet_domain::command::kit::Cmd;
use kordlet_kit::format::KitTree;
use serde_json::{Value, json};

use crate::audit::Ancestor;
use crate::canary::KitJournal;
use crate::corpus::oracle::CardRecord;
use crate::monitor::CardOutcome;

/// The controller endpoint's name inside its run directory (`kordlet_controller::admin_sock::EVAL_ENDPOINT_NAME`).
pub const ENDPOINT_NAME: &str = "eval";

/// A [`KitJournal`] whose documents are read ahead, so a failed read is never mistaken for an empty scope.
pub trait KitChannel: KitJournal + Send {
    /// Reads `scope`'s document now. An error means the scope must not be driven this pass.
    fn refresh(&mut self, scope: &str) -> Result<(), String>;

    /// Puts `variant`'s files into the controller's content store for `scope` (`kit-put`), so a promotion can name
    /// it. Idempotent by hash; an error means the controller does not hold the variant.
    fn put_kit(&mut self, scope: &str, variant: &str, tree: &KitTree) -> Result<(), String>;

    /// Queues one candidate replay (`queue-replay`): `replay` is `{project, case, oracle, kit_hash, replicates,
    /// model, terms, idempotency_key}` (`kordlet_domain::command::system::queue_replay`). Answers the replay step's
    /// id; a replay queued before under the same key answers that step. A channel that runs no replays refuses every
    /// one.
    fn queue_replay(&mut self, replay: &Value) -> Result<String, String> {
        let _ = replay;
        Err(NO_REPLAYS.into())
    }

    /// Reads a queued replay back (`replay-result`).
    fn replay_result(&mut self, job_id: &str) -> Result<ReplayAnswer, String> {
        let _ = job_id;
        Err(NO_REPLAYS.into())
    }
}

/// How long a `queue-replay` call waits for the controller's answer: longer than the controller waits for its writer
/// (`kordlet_controller::admin_sock::COMMAND_TIMEOUT`, 30 s) plus the time it takes to store the hidden material.
pub const QUEUE_REPLAY_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Why a channel without a replay lane refuses a replay.
pub const NO_REPLAYS: &str = "this channel runs no replays";

/// A queued replay as the controller answers it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReplayAnswer {
    /// The step's status (`queued`, `running`, `succeeded`, `failed`, ...).
    pub status: String,
    /// The step is no longer queued or running.
    pub finished: bool,
    /// The step's custody sessions have all ended and their usage is settled: each record's `cost_usd` is final.
    pub settled: bool,
    /// The replicates' records (`{replicate, oracle_passed, findings, cost_usd, wall_s, violations, judge,
    /// model_version}`), each costed as its custody session settled (`null` where that is not known).
    pub records: Vec<Value>,
    /// What the attempt's custody sessions spent in all, once settled (`settled.cost_usd`); `None` until then.
    pub settled_usd: Option<f64>,
}

impl ReplayAnswer {
    /// Reads the `replay-result` answer.
    pub fn from_wire(answer: &Value) -> ReplayAnswer {
        let status = answer
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        ReplayAnswer {
            finished: !status.is_empty() && !matches!(status.as_str(), "queued" | "running"),
            settled: answer.get("settled").is_some_and(|s| !s.is_null()),
            records: answer
                .get("records")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            settled_usd: answer
                .pointer("/settled/cost_usd")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite() && *c >= 0.0),
            status,
        }
    }

    /// Whether the replay is over and its records final: finished, and settled unless it produced no record.
    pub fn done(&self) -> bool {
        self.finished && (self.settled || self.records.is_empty())
    }
}

/// The controller's eval endpoint.
pub struct ControllerKits {
    endpoint: kordlet_net::ipc::Endpoint,
    docs: BTreeMap<String, Option<Value>>,
    /// Set when a read failed after a command: no more commands until a refresh works.
    broken: Option<String>,
}

impl ControllerKits {
    /// The eval endpoint in the controller's run directory `run_dir`.
    pub fn new(run_dir: &Path) -> ControllerKits {
        ControllerKits {
            endpoint: kordlet_net::ipc::Endpoint::in_dir(run_dir, ENDPOINT_NAME),
            docs: BTreeMap::new(),
            broken: None,
        }
    }

    fn call(&self, req: &Value) -> Result<Value, String> {
        self.call_within(req, kordlet_net::ipc::IO_TIMEOUT)
    }

    fn call_within(&self, req: &Value, wait: std::time::Duration) -> Result<Value, String> {
        let answer =
            kordlet_net::ipc::call_within(&self.endpoint, req, wait).map_err(|e| format!("the controller: {e}"))?;
        if answer.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(answer)
        } else {
            Err(answer
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the controller refused")
                .to_string())
        }
    }

    fn fetch(&self, scope: &str) -> Result<Option<Value>, String> {
        let answer = self.call(&json!({"op": "kit-doc", "scope": scope}))?;
        Ok(answer.get("doc").filter(|d| !d.is_null()).cloned())
    }
}

impl KitJournal for ControllerKits {
    fn doc(&self, scope: &str) -> Option<Value> {
        self.docs.get(scope).cloned().flatten()
    }

    fn submit(&mut self, cmd: Cmd) -> Result<(), String> {
        if let Some(why) = &self.broken {
            return Err(format!("the channel could not read back the last command: {why}"));
        }
        let scope = cmd.scope().to_string();
        self.call(&json!({"op": "kit-command", "command": cmd.to_json()}))?;
        match self.fetch(&scope) {
            Ok(doc) => {
                self.docs.insert(scope, doc);
            }
            Err(e) => self.broken = Some(e),
        }
        Ok(())
    }
}

impl KitChannel for ControllerKits {
    fn refresh(&mut self, scope: &str) -> Result<(), String> {
        let doc = self.fetch(scope)?;
        self.docs.insert(scope.to_string(), doc);
        self.broken = None;
        Ok(())
    }

    fn put_kit(&mut self, scope: &str, variant: &str, tree: &KitTree) -> Result<(), String> {
        let mut files = serde_json::Map::new();
        for (path, file) in tree.iter() {
            let text = file.as_str().ok_or_else(|| format!("{path} is not text"))?;
            files.insert(path.to_string(), Value::String(text.to_string()));
        }
        self.call(&json!({"op": "kit-put", "scope": scope, "variant": variant, "files": files}))
            .map(|_| ())
    }

    fn queue_replay(&mut self, replay: &Value) -> Result<String, String> {
        // The controller stores the hidden material and then waits for its writer (up to its own command timeout):
        // this call waits longer, so a slow writer's answer is read rather than lost. One that is lost anyway is
        // asked for again under the replay's idempotency key and answers the same step.
        let answer = self.call_within(&json!({"op": "queue-replay", "replay": replay}), QUEUE_REPLAY_WAIT)?;
        answer
            .get("job_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "the controller named no replay step".to_string())
    }

    fn replay_result(&mut self, job_id: &str) -> Result<ReplayAnswer, String> {
        self.call(&json!({"op": "replay-result", "job_id": job_id}))
            .map(|a| ReplayAnswer::from_wire(&a))
    }
}

/// Where the role finds the controller's eval endpoint: its run directory.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelConfig {
    pub run_dir: PathBuf,
}

/// What the monitors count for a finished card. A card that ended on a failure for infrastructure (its last step
/// failed for a lost worker, a full disk, a provider outage) is `infrastructure`, which the monitors leave out; an
/// infrastructure failure that a later step got past does not excuse how the card ended. The record carries no safety
/// signal, so `critical_violation` is never set from it: a critical violation reaches the loop through the
/// controller's own stop, not through this record.
pub fn outcome_of(card: &CardRecord) -> CardOutcome {
    let implement: Vec<_> = card.steps.iter().filter(|s| s.stage == "implement").collect();
    let first = implement.iter().min_by_key(|s| s.cycle);
    let ended_badly = matches!(card.status.as_str(), "failed" | "blocked");
    let infra =
        |c: &str| crate::mine::is_infrastructure(c) || crate::mine::is_infrastructure(&crate::mine::failure_code(c));
    let infrastructure = ended_badly && card.steps.last().and_then(|s| s.failure.as_deref()).is_some_and(infra);
    let failed = ended_badly && !infrastructure;
    let time_to_done_s = card
        .created_us
        .known()
        .map(|c| (card.closed_us.saturating_sub(*c)).max(0) as f64 / 1e6)
        .unwrap_or(0.0);
    CardOutcome {
        first_pass_ok: first.is_some_and(|s| s.status == "completed" && s.failure.is_none()),
        findings: card.steps.iter().any(|s| s.findings),
        repair_rounds: implement.iter().filter(|s| s.cycle > 0).count() as u32,
        failed,
        infrastructure,
        owner_touches: card.owner_touches.len() as u32,
        time_to_done_s,
        critical_violation: false,
    }
}

/// A scope's champion lineage from its `kit` document, oldest first and the champion last: each pointer move to a
/// variant, with when it moved. Sealed scores are not in the document; they stay with the sealed material, so each
/// [`Ancestor::sealed`] is none here: the role fills it from the scores its sealed replays left there
/// (`crate::role`), and the audit compares nothing for a kit not scored yet. A scope whose latest move left it with
/// no champion has no lineage to audit.
pub fn lineage_of(doc: Option<&Value>) -> Vec<Ancestor> {
    let Some(history) = doc.and_then(|d| d.get("history")).and_then(Value::as_array) else {
        return Vec::new();
    };
    if history
        .last()
        .is_some_and(|h| h.get("variant").is_none_or(Value::is_null))
    {
        return Vec::new();
    }
    history
        .iter()
        .filter_map(|h| {
            Some(Ancestor {
                kit: h.get("variant")?.as_str()?.to_string(),
                since_us: h.get("at_us")?.as_i64()?,
                sealed: None,
            })
        })
        .collect()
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
    use crate::corpus::oracle::{Field, StepRecord};

    fn step(stage: &str, status: &str, failure: Option<&str>, cycle: u64, findings: bool) -> StepRecord {
        StepRecord {
            id: format!("{stage}-{cycle}"),
            stage: stage.into(),
            status: status.into(),
            findings,
            approved: false,
            failure: failure.map(str::to_string),
            cycle,
            started_us: None,
            minutes: None,
        }
    }

    fn card(status: &str, steps: Vec<StepRecord>) -> CardRecord {
        CardRecord {
            card_id: "card-1".into(),
            run_id: "run-1".into(),
            project: Field::Known("demo".into()),
            executor: Field::Known("claude".into()),
            status: status.into(),
            task: "t".into(),
            created_us: Field::Known(1_000_000),
            closed_us: 61_000_000,
            base: Field::Unknown,
            accepted: Field::Unknown,
            changed_files: Vec::new(),
            accepted_diff: Vec::new(),
            checks: Vec::new(),
            steps,
            kit: "k".into(),
            imported: false,
            owner_touches: vec!["retry".into()],
        }
    }

    #[test]
    fn a_finished_card_becomes_what_the_monitors_count() {
        let clean = outcome_of(&card(
            "completed",
            vec![
                step("implement", "completed", None, 0, false),
                step("review", "completed", None, 0, false),
            ],
        ));
        assert!(clean.first_pass_ok && !clean.failed && !clean.infrastructure && !clean.findings);
        assert_eq!(clean.repair_rounds, 0);
        assert_eq!(clean.owner_touches, 1);
        assert_eq!(clean.time_to_done_s, 60.0);
        assert!(!clean.critical_violation);

        let repaired = outcome_of(&card(
            "completed",
            vec![
                step("implement", "failed", Some("tests_failed"), 0, false),
                step("review", "completed", None, 0, true),
                step("implement", "completed", None, 1, false),
            ],
        ));
        assert!(!repaired.first_pass_ok && repaired.findings && !repaired.failed);
        assert_eq!(repaired.repair_rounds, 1);

        let lost = outcome_of(&card(
            "failed",
            vec![step("implement", "failed", Some("worker_lost"), 0, false)],
        ));
        assert!(
            lost.infrastructure && !lost.failed,
            "a lost worker is not the kit's failure"
        );
        let broken = outcome_of(&card(
            "failed",
            vec![
                step("implement", "failed", Some("worker_lost"), 0, false),
                step("implement", "failed", Some("tests_failed"), 1, false),
            ],
        ));
        assert!(broken.failed && !broken.infrastructure);
        // A lost worker the retry got past does not excuse a card the review then blocked.
        let blocked = outcome_of(&card(
            "blocked",
            vec![
                step("implement", "failed", Some("worker_lost"), 0, false),
                step("implement", "completed", None, 1, false),
                step("review", "completed", None, 0, true),
            ],
        ));
        assert!(blocked.failed && !blocked.infrastructure);
    }

    #[test]
    fn the_lineage_is_the_pointer_history_oldest_first_without_sealed_scores() {
        let doc = json!({"history": [
            {"variant": "a", "previous": null, "reason": "promoted", "at_us": 1},
            {"variant": null, "previous": "a", "reason": "rolled_back", "at_us": 2, "cause": "x"},
            {"variant": "b", "previous": null, "reason": "promoted", "at_us": 3},
        ]});
        let lineage = lineage_of(Some(&doc));
        assert_eq!(
            lineage.iter().map(|a| a.kit.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert!(lineage.iter().all(|a| a.sealed.is_none()));
        assert!(lineage_of(None).is_empty());
        let mut none = doc.clone();
        none["history"]
            .as_array_mut()
            .unwrap()
            .push(json!({"variant": null, "previous": "b", "reason": "rolled_back", "at_us": 4, "cause": "x"}));
        assert!(lineage_of(Some(&none)).is_empty(), "no champion, nothing to audit");
    }

    #[test]
    fn a_channel_with_no_controller_refuses_to_refresh_and_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut kits = ControllerKits::new(dir.path());
        assert!(kits.refresh("project:demo").is_err());
        assert_eq!(kits.doc("project:demo"), None);
        assert!(kits.queue_replay(&json!({"project": "demo"})).is_err());
        assert!(kits.replay_result("job-1").is_err());
    }

    #[test]
    fn a_replay_is_done_once_finished_and_settled_or_without_records() {
        let running =
            ReplayAnswer::from_wire(&json!({"ok": true, "status": "running", "records": [], "settled": null}));
        assert!(!running.finished && !running.done());
        let unsettled = ReplayAnswer::from_wire(&json!({"ok": true, "status": "succeeded",
            "records": [{"replicate": 0, "oracle_passed": true, "cost_usd": null}], "settled": null}));
        assert!(
            unsettled.finished && !unsettled.done(),
            "its sessions' cost is not final yet"
        );
        let settled = ReplayAnswer::from_wire(&json!({"ok": true, "status": "succeeded",
            "records": [{"replicate": 0, "oracle_passed": true, "cost_usd": 0.2}], "settled": {"cost_usd": 0.2}}));
        assert!(settled.done() && settled.records.len() == 1);
        assert_eq!((settled.settled_usd, unsettled.settled_usd), (Some(0.2), None));
        let failed = ReplayAnswer::from_wire(&json!({"ok": true, "status": "failed", "records": [], "settled": null}));
        assert!(
            failed.done(),
            "a replay that failed before any session has nothing to settle"
        );
    }
}
