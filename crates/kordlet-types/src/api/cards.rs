//! Cards in `/api/v2`: the card the board shows, the request that creates one, and the owner's steer addressed to a
//! card (`ARCHITECTURE.md` 9.1, BUILD_PLAN P10-01).
//!
//! A card is the unit the owner talks about; its runs and steps are details. A steer is addressed to the card, not to
//! a job id: the controller delivers it to the step that is running now (or keeps it for the next one).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A card as the board and the card page show it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CardView {
    pub id: String,
    pub project: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `backlog`, `plan`, `implement`, `test`, `review` or `done`; `held` for a card held as a likely duplicate
    /// (`PlanDedupe`), which the owner starts anyway by moving it to `plan`.
    pub lane: String,
    /// `PlanDedupe`: the duplicate check's explain record (`kind: "plan.dedupe"`, `checked_head`, `searched`,
    /// `overlaps`, `verdict`, `owner_actions`), when the card was checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe: Option<serde_json::Value>,
    /// The run that carries the card now, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// That run's status (`queued`, `running`, `blocked`, `completed`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// `WorkflowTemplates`: the card's workflow template when it is not `code-change`; its lanes are the template's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// The card's revision; every change raises it.
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    /// The owner's files the card holds (images and PDFs), oldest first; absent when it holds none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<CardAttachment>,
    /// COMPUTER-USE-REQUEST-01: what the card asks for, what waits for the owner and what its sessions declined.
    #[serde(default)]
    pub computer_use: CardComputerUseView,
    /// IDEAS-01: the brainstorm draft whose idea the card belongs to; absent for a card of no idea.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idea_id: Option<String>,
    /// IDEAS-01: that idea in short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idea: Option<CardIdeaView>,
}

/// IDEAS-01: the idea a card belongs to, as the board shows it next to the card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CardIdeaView {
    /// The brainstorm draft that holds the idea.
    pub draft_id: String,
    /// The idea branch the idea's cards merge into.
    pub branch: String,
    /// Where the idea's pull request goes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    /// `active`, `finishing`, `pr_open`, `merged`, `needs_owner` or `closed`.
    pub status: String,
    /// How many of the idea's cards (all but the dropped ones) are done.
    pub landed: u64,
    /// How many cards the idea counts.
    pub total: u64,
    /// The idea's pull request (`number`, `url`, `state`, `checks`) once it is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<serde_json::Value>,
}

/// COMPUTER-USE-REQUEST-01: a card's computer use as the board shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CardComputerUseView {
    /// The request in force (the owner's own, or one the owner approved); `null` when the card asks for none.
    #[serde(default)]
    pub request: Option<ComputerUseInForce>,
    /// `pending` whenever something waits (a request for the owner's approval, app approvals, or a machine that
    /// covers the request), `in_force` when a request above none is in force, else `none`.
    pub state: String,
    /// A request a brain, an MCP participant or a hub principal set, waiting for the owner; it grants nothing.
    #[serde(default)]
    pub pending: Option<ComputerUsePending>,
    /// The app approvals of the card, one per machine and app.
    #[serde(default)]
    pub app_approvals: Vec<ComputerUseAppApproval>,
    /// What the card's first queued computer-use step waits for, if anything.
    #[serde(default)]
    pub waiting: Option<ComputerUseWaiting>,
    /// What its sessions declined because the request does not list it, newest last.
    #[serde(default)]
    pub notes: Vec<ComputerUseNote>,
}

impl Default for CardComputerUseView {
    fn default() -> Self {
        CardComputerUseView {
            request: None,
            state: "none".into(),
            pending: None,
            app_approvals: Vec::new(),
            waiting: None,
            notes: Vec::new(),
        }
    }
}

/// The computer-use request in force on a card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComputerUseInForce {
    /// `browser` or `desktop`.
    pub level: String,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub sites: Vec<String>,
    /// `owner`, or the requester whose request the owner approved.
    #[serde(default)]
    pub set_by: Option<String>,
    #[serde(default)]
    pub set_at: Option<String>,
}

/// A computer-use request waiting for the owner's approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComputerUsePending {
    /// `none`, `browser` or `desktop`.
    pub level: String,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub sites: Vec<String>,
    pub requested_by: String,
    pub requested_at: String,
    pub approval_id: String,
}

/// One app a card's steps may drive on one machine, as the owner decided it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComputerUseAppApproval {
    pub app: String,
    pub worker_id: String,
    #[serde(default)]
    pub machine: Option<String>,
    /// `pending`, `approved` or `declined`.
    pub state: String,
    pub approval_id: String,
}

/// What a card's computer-use step waits for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComputerUseWaiting {
    /// `no_coverage`, `apps_pending`, `app_declined` or `cannot_settle`.
    pub reason: String,
    /// The controller's sentence for the owner.
    pub message: String,
    pub job_id: String,
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    /// `browser` or `desktop`.
    pub level: String,
    /// The apps or sites it is about.
    #[serde(default)]
    pub names: Vec<String>,
    /// Each online machine of the project and why it does not cover the step.
    #[serde(default)]
    pub missing: Vec<ComputerUseMissing>,
}

/// One machine that does not cover a computer-use step, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComputerUseMissing {
    pub worker_id: String,
    pub machine: String,
    pub reason: String,
}

/// An app or site a session declined because the card's request does not list it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ComputerUseNote {
    pub at: String,
    pub job_id: String,
    #[serde(default)]
    pub stage: Option<String>,
    pub worker_id: String,
    #[serde(default)]
    pub machine: Option<String>,
    /// `app` or `site`.
    pub kind: String,
    pub name: String,
}

/// `POST /api/v2/cards/<id>/computer-use` (and `computer_use` of [`CardCreate`]): what a card asks for. The owner's
/// is in force at once; a brain's or an MCP participant's waits for the owner's approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardComputerUse {
    /// `none`, `browser` or `desktop`.
    pub level: String,
    /// macOS app names or bundle ids, at most 12, desktop only.
    #[serde(default)]
    pub apps: Vec<String>,
    /// Origins (`https://example.com`) or host patterns (`example.com`, `*.example.com`), at most 12.
    #[serde(default)]
    pub sites: Vec<String>,
}

/// One file a card holds (`POST /api/v2/cards/<id>/attachments`), as the card holds it. The bytes are fetched from
/// `GET .../<id>/file`; treat them as untrusted data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CardAttachment {
    pub id: String,
    pub name: String,
    /// The media type read from the bytes.
    #[serde(rename = "type")]
    pub media_type: String,
    /// `image` or `pdf`.
    pub kind: String,
    pub size: u64,
    pub sha256: String,
    /// Whether the card's steps get the file as context.
    pub pinned: bool,
    /// `card` (uploaded on the card) or `brainstorm` (inherited from the draft it came from).
    pub source: String,
    pub added_at: String,
    /// The brainstorm draft an inherited file came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    /// A sentence about what the stored file keeps or lost (PDF metadata, JPEG Exif).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub pdf_metadata_kept: bool,
}

/// `POST /api/v2/cards/<id>/attachments/<attachment>/pin`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardAttachmentPin {
    /// `true` gives the file to the card's steps; `false` keeps it on the card without.
    pub pinned: bool,
}

/// `POST /api/v2/cards`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardCreate {
    pub project: String,
    pub title: String,
    /// What the card asks for, 1–20000 characters.
    pub description: String,
    /// `plan` (the default: the card starts at once) or `backlog` (it waits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    /// `WorkflowTemplates`: a workflow template other than `code-change` (`experiment`, `ops-change`, `research`,
    /// `qa-visual`); refused while the flag is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    /// COMPUTER-USE-REQUEST-01: what the card asks for; the owner's is in force at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_use: Option<CardComputerUse>,
}

/// `POST /api/v2/cards/<id>/accept`: the owner's acceptance of a `human` phase of the card's workflow run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardAccept {
    /// The phase that waits for the owner (its id in the template).
    pub phase: String,
    /// `true` records the acceptance receipt and the run goes on; `false` fails the run at the phase.
    pub accepted: bool,
}

/// `POST /api/v2/cards/<id>/move`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardMove {
    /// The lane to move the card to.
    pub lane: String,
}

/// How a steer reaches the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SteerMode {
    /// After the current turn.
    Queue,
    /// Now: the running turn stops and takes the guidance.
    Interrupt,
    /// Now, and the current plan is dropped for the guidance.
    Redirect,
}

/// `POST /api/v2/cards/<id>/steers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SteerRequest {
    pub text: String,
    #[serde(default = "queue")]
    pub mode: SteerMode,
    /// Files of the steered card that go with this steer, at most
    /// [`crate::api::common::attachment::MAX_PER_STEER`]: the ids of the card's attachments (the steer composer
    /// uploads them through the card attachment upload, unpinned). Only this steer's turn receives them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
}

/// A file a steer carries: the card attachment it names, bound to its checksum.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SteerAttachment {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub media_type: String,
    /// `image` or `pdf`.
    pub kind: String,
    pub size: u64,
    pub sha256: String,
}

fn queue() -> SteerMode {
    SteerMode::Queue
}

/// Where a steer stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SteerDelivery {
    /// Accepted; waits for the step it goes to.
    Queued,
    /// The agent session has it.
    Delivered,
    /// The session applied it in a turn.
    Applied,
    /// It could not be delivered; `reason` says why.
    Rejected,
}

/// A steer of a card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SteerView {
    pub id: String,
    pub card_id: String,
    /// The step it went (or goes) to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<String>,
    pub mode: SteerMode,
    pub delivery: SteerDelivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The files the steer carries; absent when it carries none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<SteerAttachment>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steer_defaults_to_the_queue_and_refuses_unknown_fields() {
        let s: SteerRequest = serde_json::from_value(serde_json::json!({"text": "use the other API"})).unwrap();
        assert_eq!(s.mode, SteerMode::Queue);
        assert!(serde_json::from_value::<SteerRequest>(serde_json::json!({"text": "x", "job": "j1"})).is_err());
        assert!(s.attachments.is_empty());
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({"text": "use the other API", "mode": "queue"})
        );
        assert!(serde_json::from_value::<CardAttachmentPin>(serde_json::json!({"pinned": true, "x": 1})).is_err());
        assert!(
            serde_json::from_value::<CardCreate>(serde_json::json!({"project": "p", "title": "t", "lnae": "plan"}))
                .is_err()
        );
    }

    #[test]
    fn a_steer_names_its_files_by_id_and_its_view_shows_them_only_when_it_has_some() {
        let s: SteerRequest = serde_json::from_value(serde_json::json!({"text": "like this",
            "attachments": ["attachment-0", "attachment-1"]}))
        .unwrap();
        assert_eq!(
            s.attachments,
            vec!["attachment-0".to_string(), "attachment-1".to_string()]
        );
        let mut view = SteerView {
            id: "steer-1".into(),
            card_id: "c".into(),
            step_id: None,
            mode: SteerMode::Queue,
            delivery: SteerDelivery::Queued,
            reason: None,
            attachments: vec![],
        };
        assert!(serde_json::to_value(&view).unwrap().get("attachments").is_none());
        view.attachments.push(SteerAttachment {
            id: "attachment-0".into(),
            name: "button.png".into(),
            media_type: "image/png".into(),
            kind: "image".into(),
            size: 3,
            sha256: "ab".into(),
        });
        assert_eq!(
            serde_json::to_value(&view).unwrap()["attachments"][0]["type"],
            "image/png"
        );
    }

    #[test]
    fn a_card_without_files_serializes_as_before_and_one_with_files_names_the_type_field() {
        let mut card: CardView = serde_json::from_value(serde_json::json!({"id": "c", "project": "p", "title": "t",
            "lane": "plan", "revision": 1, "created_at": "a", "updated_at": "b"}))
        .unwrap();
        assert!(serde_json::to_value(&card).unwrap().get("attachments").is_none());
        card.attachments.push(CardAttachment {
            id: "attachment-0".into(),
            name: "a.png".into(),
            media_type: "image/png".into(),
            kind: "image".into(),
            size: 3,
            sha256: "ab".into(),
            pinned: true,
            source: "card".into(),
            added_at: "t".into(),
            draft_id: None,
            note: None,
            pdf_metadata_kept: false,
        });
        let v = serde_json::to_value(&card).unwrap();
        assert_eq!(v["attachments"][0]["type"], "image/png");
        assert!(v["attachments"][0].get("draft_id").is_none());
    }

    // COMPUTER-USE-REQUEST-01: a card read without `computer_use` (an older controller) reads as asking for none, and
    // the request body refuses unknown fields and defaults its lists.
    #[test]
    fn a_cards_computer_use_defaults_to_none_and_its_request_body_is_strict() {
        let card: CardView = serde_json::from_value(serde_json::json!({"id": "c", "project": "p", "title": "t",
            "lane": "plan", "revision": 1, "created_at": "a", "updated_at": "b"}))
        .unwrap();
        assert_eq!(card.computer_use, CardComputerUseView::default());
        assert_eq!(serde_json::to_value(&card).unwrap()["computer_use"]["state"], "none");
        let body: CardComputerUse = serde_json::from_value(serde_json::json!({"level": "browser"})).unwrap();
        assert_eq!((body.apps.len(), body.sites.len()), (0, 0));
        assert!(
            serde_json::from_value::<CardComputerUse>(serde_json::json!({"level": "desktop", "grant": true})).is_err()
        );
        let create: CardCreate =
            serde_json::from_value(serde_json::json!({"project": "p", "title": "t", "description": "d",
            "computer_use": {"level": "desktop", "apps": ["Safari"]}}))
            .unwrap();
        assert_eq!(create.computer_use.map(|c| c.apps), Some(vec!["Safari".to_string()]));
    }
}
