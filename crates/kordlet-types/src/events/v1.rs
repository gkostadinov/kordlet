//! Events v1 can see on its cursor: one variant per v1-visible kind.
//!
//! v1 writes `events(id, run_id, kind, data, created_at)` (`swarmhub/store.py`). Every kind any v1 module emits is
//! a variant here, including each value of the dynamic families (`run.<status>`, `job.<status>`,
//! `recovery.<action>`, `answer.<status>`, `deploy.<status>`, `approval.<status>`, `hub_intake.<availability>`,
//! `worker.<kind>`). Each variant carries the event's `run_id` and its `data` object exactly as v1 writes them; the
//! payload stored in the v2 journal is `{"data": {...}, "run_id": "..." | null}`.
//!
//! A v1 kind not in this list (a later v1 release, or a hand-written row) is read as an opaque event, never dropped.

use serde_json::{Map, Value};

use crate::event::{DecodeError, EventFamily};

/// The run and data of one v1 event, as v1 wrote them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct V1Body {
    pub run_id: Option<String>,
    pub data: Map<String, Value>,
}

impl V1Body {
    /// A body with the given run and data.
    pub fn new(run_id: Option<&str>, data: Map<String, Value>) -> Self {
        V1Body {
            run_id: run_id.map(str::to_string),
            data,
        }
    }
}

macro_rules! v1_events {
    ($($variant:ident => $kind:literal,)+) => {
        /// The kind of a v1 event, without its body.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum V1Kind {
            $($variant,)+
        }

        impl V1Kind {
            /// Every v1-visible kind.
            pub const ALL: &'static [V1Kind] = &[$(V1Kind::$variant,)+];

            /// The kind text v1 stores, for example `job.succeeded`.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(V1Kind::$variant => $kind,)+
                }
            }

            /// The kind for v1's text; `None` for a kind this binary does not know.
            pub fn from_v1(kind: &str) -> Option<V1Kind> {
                match kind {
                    $($kind => Some(V1Kind::$variant),)+
                    _ => None,
                }
            }
        }

        /// A v1-visible event, exactly as v1 writes it.
        #[derive(Debug, Clone, PartialEq)]
        pub enum V1Event {
            $($variant(V1Body),)+
        }

        impl V1Event {
            /// An event of the given kind.
            pub fn new(kind: V1Kind, body: V1Body) -> Self {
                match kind {
                    $(V1Kind::$variant => V1Event::$variant(body),)+
                }
            }

            /// The kind of this event.
            pub fn v1_kind(&self) -> V1Kind {
                match self {
                    $(V1Event::$variant(_) => V1Kind::$variant,)+
                }
            }

            /// The run and data.
            pub fn body(&self) -> &V1Body {
                match self {
                    $(V1Event::$variant(b) => b,)+
                }
            }

            /// The run and data, mutably.
            pub fn body_mut(&mut self) -> &mut V1Body {
                match self {
                    $(V1Event::$variant(b) => b,)+
                }
            }

            /// The run and data, by value.
            pub fn into_body(self) -> V1Body {
                match self {
                    $(V1Event::$variant(b) => b,)+
                }
            }
        }
    };
}

v1_events! {
    // Controller.
    ControllerStarted => "controller.started",
    ControllerPaused => "controller.paused",
    ControllerResumed => "controller.resumed",
    ExecutionDefaultsUpdated => "execution.defaults_updated",
    HistoryUpdated => "history.updated",
    HistoryImported => "history.imported",
    HubIntakeAvailable => "hub_intake.available",
    HubIntakeUnavailable => "hub_intake.unavailable",
    // Nodes and workers.
    NodeEnrolled => "node.enrolled",
    NodeEnabled => "node.enabled",
    NodeDraining => "node.draining",
    NodeRevoked => "node.revoked",
    NodeExecutionUpdated => "node.execution_updated",
    WorkerRegistered => "worker.registered",
    WorkerProgress => "worker.progress",
    WorkerSessionStarted => "worker.session.started",
    WorkerCommandStarted => "worker.command.started",
    WorkerCommandCompleted => "worker.command.completed",
    WorkerReservation => "worker.reservation",
    WorkerArtifactCreated => "worker.artifact.created",
    ArtifactCreated => "artifact.created",
    // Runs and plans.
    RunCreated => "run.created",
    RunCompleted => "run.completed",
    RunFailed => "run.failed",
    RunBlocked => "run.blocked",
    RunCancelled => "run.cancelled",
    RunContinuationCreated => "run.continuation_created",
    RunRetryRequested => "run.retry_requested",
    RunRepairRequested => "run.repair_requested",
    PlanAccepted => "plan.accepted",
    PlanSubmittedExternal => "plan.submitted_external",
    // Jobs.
    JobQueued => "job.queued",
    JobStarted => "job.started",
    JobSucceeded => "job.succeeded",
    JobFailed => "job.failed",
    JobBlocked => "job.blocked",
    JobCancelAcknowledged => "job.cancel_acknowledged",
    JobDispatchBlocked => "job.dispatch_blocked",
    JobFailoverQueued => "job.failover_queued",
    JobHarnessFallback => "job.harness_fallback",
    JobLeaseExpired => "job.lease_expired",
    JobPublicationPending => "job.publication_pending",
    JobSteer => "job.steer",
    JobSteerUpdated => "job.steer_updated",
    // v2 only (SCREEN-GUARD-01): a computer-use step the worker's screen guard stopped or refused went back to the
    // queue without spending an attempt. It is on the run's stream as its other job events are; v1 never writes it.
    JobScreenRequeued => "job.screen_requeued",
    // v2 only (COMPUTER-USE-REQUEST-01): a step whose computer-use request was not settled on the machine that claimed
    // it (an app waits for the owner's approval or was declined, or the agent cannot approve a listed app or site
    // ahead of time) went back to the queue without spending an attempt.
    JobComputerUseRequeued => "job.computer_use_requeued",
    // v2 only (RESTART-STEP-01): the owner asked a running agent step to restart on the current execution settings, and
    // the step went back to the queue from the checkpoint its worker kept, without spending an attempt.
    JobRestartRequested => "job.restart_requested",
    JobRestartQueued => "job.restart_queued",
    // v2 only (CHAT-PROPOSALS-01): the owner moved a queued or running agent step to another machine or agent; a
    // running one restarts there through the restart above.
    JobReassigned => "job.reassigned",
    // Routing and recovery.
    RouteSelected => "route.selected",
    RecoveryNone => "recovery.none",
    RecoveryWait => "recovery.wait",
    RecoveryRetry => "recovery.retry",
    RecoveryFailover => "recovery.failover",
    RecoveryRepair => "recovery.repair",
    RecoveryReplan => "recovery.replan",
    RecoveryStop => "recovery.stop",
    RecoveryTargetRefreshed => "recovery.target_refreshed",
    RepairQueued => "repair.queued",
    // Publication, CI and destination.
    PublicationWaiting => "publication.waiting",
    PublicationWaitStopped => "publication.wait_stopped",
    PublicationObservedAfterCancel => "publication.observed_after_cancel",
    PublicationReconciled => "publication.reconciled",
    PublicationReconciliationRequired => "publication.reconciliation_required",
    CiRecoveryQueued => "ci_recovery.queued",
    CiRecoveryCompleted => "ci_recovery.completed",
    CiRecoverySuperseded => "ci_recovery.superseded",
    DestinationUpdateRequested => "destination_update.requested",
    DestinationUpdateQueued => "destination_update.queued",
    // v2 only (DEST-UPDATE-01): a merge stopped on a moved destination waits for the update or merge into that
    // destination ahead of it, and is brought up to date when its turn comes.
    DestinationUpdateWaiting => "destination_update.waiting",
    ReviewCarried => "review.carried",
    // Answers.
    AnswerAnswered => "answer.answered",
    AnswerBlocked => "answer.blocked",
    AnswerFailed => "answer.failed",
    AnswerQueued => "answer.queued",
    AnswerEvidenceDelegated => "answer.evidence_delegated",
    AnswerRetryRequested => "answer.retry_requested",
    // v2 only (CHAT-PROPOSALS-01): a task change an answer proposed, and what the owner did with it.
    ProposalCreated => "proposal.created",
    ProposalApplied => "proposal.applied",
    ProposalRefused => "proposal.refused",
    ProposalCancelled => "proposal.cancelled",
    // Deploys and approvals.
    DeployQueued => "deploy.queued",
    DeployHealthy => "deploy.healthy",
    DeployUnverified => "deploy.unverified",
    DeployFailed => "deploy.failed",
    ApprovalRequested => "approval.requested",
    ApprovalApproved => "approval.approved",
    ApprovalRejected => "approval.rejected",
    // Board and tasks.
    CardCreated => "card.created",
    CardDeleted => "card.deleted",
    CardHidden => "card.hidden",
    CardRestored => "card.restored",
    CardCompleted => "card.completed",
    CardExternalUpdated => "card.external_updated",
    CardExternalImported => "card.external_imported",
    // v2 only (COMPUTER-USE-REQUEST-01): a card's computer-use request was set or changed (in force at once when the
    // owner set it, else waiting for the owner's approval), the owner decided a waiting one, or a session declined an
    // app or site the request does not list.
    CardComputerUseRequested => "card.computer_use_requested",
    CardComputerUseDecided => "card.computer_use_decided",
    CardComputerUseNoted => "card.computer_use_noted",
    // v2 only (AUTO-TITLE-01): a card's accepted plan renamed a card whose title was a placeholder or an earlier
    // plan's.
    CardRetitled => "card.retitled",
    MessageAction => "message.action",
    // Brainstorms.
    BrainstormCreated => "brainstorm.created",
    BrainstormRoundCompleted => "brainstorm.round_completed",
    BrainstormRoundRetryRequested => "brainstorm.round_retry_requested",
    BrainstormFollowupQueued => "brainstorm.followup_queued",
    BrainstormRetryQueued => "brainstorm.retry_queued",
    BrainstormCommitted => "brainstorm.committed",
    BrainstormDeleted => "brainstorm.deleted",
    BrainstormRestored => "brainstorm.restored",
    // v2 only (IDEAS-01): a brainstorm's idea changed state or settings: it needs the owner, the owner acted on it,
    // or a requested pull request auto-merge was asked for or decided.
    BrainstormIdeaChanged => "brainstorm.idea_changed",
    // Projects and sign-in.
    ProjectCreated => "project.created",
    ProjectUpdated => "project.updated",
    ProjectArchived => "project.archived",
    ProjectRestored => "project.restored",
    ProjectCatalogImported => "project.catalog_imported",
    // v2 only (NEW-TARGET-BRANCH-01): a merge created a branch the owner named for the project before it existed.
    ProjectBranchCreated => "project.branch_created",
    AuthPasskeyRegistered => "auth.passkey_registered",
    AuthPasskeyRevoked => "auth.passkey_revoked",
}

/// The payload version of every v1 event.
pub const V1_VER: u32 = 1;

impl V1Event {
    /// An event from v1's stored text; `None` for a kind this binary does not know.
    pub fn from_v1(kind: &str, run_id: Option<&str>, data: Map<String, Value>) -> Option<Self> {
        V1Kind::from_v1(kind).map(|k| V1Event::new(k, V1Body::new(run_id, data)))
    }

    /// The kind text v1 stores.
    pub fn kind(&self) -> &'static str {
        self.v1_kind().as_str()
    }

    /// The run the event belongs to, if any.
    pub fn run_id(&self) -> Option<&str> {
        self.body().run_id.as_deref()
    }

    /// The event's data object.
    pub fn data(&self) -> &Map<String, Value> {
        &self.body().data
    }
}

/// Every v1 kind with its version, for [`EventFamily::KINDS`].
const fn kinds_table() -> [(&'static str, u32); V1_KIND_COUNT] {
    let mut out = [("", V1_VER); V1_KIND_COUNT];
    let mut i = 0;
    while i < V1_KIND_COUNT {
        out[i] = (V1Kind::ALL[i].as_str(), V1_VER);
        i += 1;
    }
    out
}

/// The number of v1-visible kinds.
pub const V1_KIND_COUNT: usize = V1Kind::ALL.len();
const V1_KINDS: [(&str, u32); V1_KIND_COUNT] = kinds_table();

impl EventFamily for V1Event {
    const KINDS: &'static [(&'static str, u32)] = &V1_KINDS;

    fn kind(&self) -> &'static str {
        self.v1_kind().as_str()
    }

    fn ver(&self) -> u32 {
        V1_VER
    }

    fn v1_visible(&self) -> bool {
        true
    }

    fn payload(&self) -> Value {
        let body = self.body();
        let mut out = Map::new();
        out.insert("data".to_string(), Value::Object(body.data.clone()));
        out.insert(
            "run_id".to_string(),
            body.run_id.clone().map_or(Value::Null, Value::String),
        );
        Value::Object(out)
    }

    fn decode(kind: &str, _ver: u32, payload: &Value) -> Result<Self, DecodeError> {
        let kind_of = V1Kind::from_v1(kind).ok_or_else(|| DecodeError::UnknownKind(kind.to_string()))?;
        let bad = |why: &str| DecodeError::BadPayload {
            kind: kind.to_string(),
            reason: why.to_string(),
        };
        let object = payload.as_object().ok_or_else(|| bad("the payload is not an object"))?;
        let data = match object.get("data") {
            Some(Value::Object(map)) => map.clone(),
            _ => return Err(bad("`data` is not an object")),
        };
        let run_id = match object.get("run_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(bad("`run_id` is not a string")),
        };
        Ok(V1Event::new(kind_of, V1Body { run_id, data }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    #[test]
    fn kinds_are_unique_and_round_trip() {
        let names: BTreeSet<&str> = V1Kind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(names.len(), V1Kind::ALL.len());
        for k in V1Kind::ALL {
            assert_eq!(V1Kind::from_v1(k.as_str()), Some(*k));
        }
        assert_eq!(V1Kind::from_v1("job.exploded"), None);
        assert_eq!(V1Event::KINDS.len(), V1_KIND_COUNT);
    }

    #[test]
    fn payload_shape() {
        let mut data = Map::new();
        data.insert("job_id".into(), json!("job-1"));
        let e = V1Event::from_v1("job.started", Some("run-1"), data).unwrap();
        assert_eq!(e.payload(), json!({"data": {"job_id": "job-1"}, "run_id": "run-1"}));
        assert_eq!(V1Event::decode("job.started", 1, &e.payload()).unwrap(), e);
        let no_run = V1Event::decode("controller.started", 1, &json!({"data": {}})).unwrap();
        assert_eq!(no_run.run_id(), None);
        assert!(V1Event::decode("job.started", 1, &json!({"data": []})).is_err());
        assert!(V1Event::decode("job.started", 1, &json!({"data": {}, "run_id": 3})).is_err());
        assert!(V1Event::decode("job.exploded", 1, &json!({"data": {}})).is_err());
    }
}
