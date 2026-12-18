export type Harness = "codex" | "claude";
export type PublicationMode = "idea_branch" | "verify" | "auto_merge" | "manual_merge";
/** What a plan or a new card publishes as (`publish_mode`, docs/v2/ideas.md). */
export type PublishMode = "idea_branch" | "per_card" | "verify";
/** The idea settings of a project's publication (docs/v2/ideas.md, Settings). */
export interface IdeaSettings { branch_prefix: string; pr_auto_merge: boolean; auto_fix: boolean; subagents: boolean }
/** One branch and one pull request for a committed plan (docs/v2/ideas.md, The idea). */
export interface Idea {
  branch: string; target_branch?: string | null; prefix?: string; pr_auto_merge?: boolean; ci_autofix?: boolean;
  status: "active" | "finishing" | "pr_open" | "merged" | "needs_owner" | "closed" | string;
  head?: string | null; card_ids: string[]; dropped_card_ids?: string[]; finish_card_id?: string | null;
  pr?: { number?: number; url?: string; state?: string; checks?: string | { state?: string; status?: string } } | null;
  /** The card the idea waits on while `needs_owner`; `because` is `failed`, `cancelled` or `trash`, and for the finish
   * card (`finish: true`) also `checks_failed`, `not_merged` or `checks_pending`. */
  stopped?: { card_id: string; title?: string | null; because?: string; finish?: boolean; at?: string } | null;
  /** Set while a re-plan is open; the idea stays `needs_owner` until the new plan is added. */
  replanning?: boolean;
  created_at?: string; updated_at?: string;
}
/** The owner's change to an idea (`POST /api/v1/brainstorms/<id>/idea`). */
export type IdeaChange = { pr_auto_merge: boolean } | { ci_autofix: boolean } | { action: "retry" | "finish_without"; card_id: string } | { action: "replan" | "abandon" };
export type FollowupKind = "auto" | "question" | "task" | "merge";
export interface FollowupAvailability { available: boolean; reason?: string; source_head?: string; target_branch?: string }
export interface FollowupActions { task: FollowupAvailability; merge: FollowupAvailability }
export interface FollowupAction {
  kind: FollowupKind;
  status: string;
  card_id?: string | null;
  run_id?: string | null;
  source_run_id?: string;
  source_head?: string;
  target_branch?: string;
  reason?: string;
}
// EMPTY-TARGET-PR-01: `pull_request` is a task without a target branch that opened a pull request and merged nothing.
export interface CompletionReceipt {
  action: "verify" | "merge" | "deploy" | "pull_request"; head: string; target_branch?: string;
  source_branch?: string; pr_number?: number; pr_url?: string;
}
export interface PublicationReceipt {
  status: string;
  target_branch?: string;
  source_head?: string;
  integrated_head?: string;
  run_id?: string;
  pr_url?: string;
}
export type RunStatus =
  | "planning"
  | "queued"
  | "running"
  | "completed"
  | "succeeded"
  | "failed"
  | "blocked"
  | "lost"
  | "cancelled";
export interface Project {
  ci_autofix?: boolean;
  publication?: { mode: PublicationMode; status: "ready" | "needs_worker"; reason?: string } & Partial<IdeaSettings>;
  id: string;
  name: string;
  auto_deploy: boolean;
  allowed_harnesses?: Harness[];
  planner_harness?: Harness;
  completion_action?: "verify" | "merge" | "deploy";
  default_branch?: string | null;
  github_repo?: string | null;
  managed?: boolean;
  kind?: "managed" | "fixture" | "operator" | "catalog";
  catalog?: boolean;
  history_only?: boolean;
  test_command?: string;
  selected_workers?: string[];
  readiness?: {
    status: "connecting" | "ready" | "needs_workers" | "needs_checks" | "needs_source" | "fixture";
    message: string;
    workers: { id: string; online: boolean; enabled: boolean; ready: boolean; status: string; reason: string }[];
  };
}
export interface ProjectDraft {
  publication?: { mode?: "verify" | "auto_merge" | "idea_branch" } & Partial<IdeaSettings>;
  github_repo: string;
  name?: string;
  planner_harness?: Harness;
  test_command?: string;
  worker_ids?: string[];
}
export interface ProjectPreview {
  github_repo: string;
  name: string;
  default_branch: string | null;
  branches: { name: string; protected: boolean }[];
  suggested_test_command?: string;
  available: boolean;
  reason?: string;
}
export interface Run {
  verified_commit?: string;
  ci_recovery?: CIRecoveryInfo;
  task_deleted?: boolean;
  restore_paused?: boolean;
  plan?: PlanningPlan | null;
  publication?: PublicationReceipt;
  retry?: RetryInfo;
  recovery?: RecoveryInfo;
  kind?: "session_history" | "brainstorm";
  brainstorm_id?: string;
  source_card_id?: string;
  card_id?: string;
  origin?: SessionOrigin;
  id: string;
  project: string;
  idea: string;
  status: RunStatus;
  summary: string;
  created_at: string;
  updated_at: string;
  brain_harness?: Harness;
  cycle?: number;
  completion_action?: "verify" | "merge" | "deploy";
  completion?: CompletionReceipt;
  target_branch?: string | null;
  followup_actions?: FollowupActions;
}
export interface Job {
  attempt_history?: { attempt?: number; result?: Job["result"] }[];
  /** Pinned card attachments this step received; absent when it received none. */
  attachments?: StepAttachment[];
  attachments_omitted?: number;
  retry?: RetryInfo;
  id: string;
  stage: string;
  title: string;
  status: RunStatus;
  harness?: Harness;
  worker_id?: string;
  attempt: number;
  started_at?: string;
  completed_at?: string;
  error?: string;
  dispatch?: { status: string; reason: string; message: string; eligible_workers: string[] };
  result?: {
    ok: boolean;
    summary: string;
    error?: string;
    session_id?: string;
    usage?: Record<string, number>;
    data?: {
      session?: HarnessSession;
      session_screenshots?: SessionScreenshots;
      capture?: { receipts?: EvidenceReceipt[] };
      git?: { head?: string; base_commit?: string };
      commands?: { argv: string[]; returncode: number }[];
      health?: { ok: boolean; status?: number; url?: string };
    };
  };
}
/** COMPUTER-USE-EVIDENCE-01: advisory tool-returned screenshots in the existing evidence store. */
export interface EvidenceReceipt {
  id: string; kind: string; schema_ver: number; subject: string; target: string | null;
  inputs: string[]; observed: Record<string, unknown>; artifacts: string[]; status: string;
  not_established: string; scope: Record<string, unknown>; produced_by: Record<string, unknown>;
  at_us: number; signature: string | null;
}
export interface SessionScreenshots { seen: number; kept: number; skipped: number; receipts: EvidenceReceipt[] }

export interface HarnessSession {
  harness: Harness;
  id: string;
  session_id: string;
  machine: string;
  worker_id: string;
  cwd: string;
  stage: string;
  persistent: boolean;
  resumable: boolean;
  shell: "posix" | "powershell";
  resume_argv: string[];
  copy_command: string | null;
  desktop_hint?: string;
}
/** A file attached to a brainstorm message, as the controller lists it on the public draft. */
export interface MessageAttachment { id: string; name: string; type: string; kind: "image" | "pdf"; size: number; sha256: string }
/** The controller's receipt for one uploaded attachment. */
export interface AttachmentReceipt extends MessageAttachment {
  /** A brainstorm upload names its draft, a card upload its card. */
  draft_id?: string; card_id?: string; project: string; pdf_metadata_kept?: boolean; note?: string; created_at?: string;
}
/** One file on a card: inherited from its brainstorm on commit, or attached on the card. Pinned files go to the agents. */
export interface CardAttachment extends MessageAttachment {
  pinned: boolean; source: "brainstorm" | "card"; added_at?: string; draft_id?: string;
}
/** A file a run step received, as the step records it (newest first, bounded). */
export interface StepAttachment extends MessageAttachment { source?: "brainstorm" | "card"; card_id?: string }
export interface Message {
  attachments?: MessageAttachment[];
  answers?: Record<string, string | string[]>;
  action?: FollowupAction;
  id?: string;
  role: string;
  text: string;
  created_at?: string;
  job_id?: string;
  in_reply_to?: string;
  status?: "answered" | "failed" | "blocked";
  source?: "agent" | "agent_evidence" | "controller_evidence" | "controller";
  harness?: Harness;
  kind?: string;
  agent_message?: AgentMessageMeta;
}
/** Who wrote a message between two cards' agents, to whom (AGENT-KORDLET-01). */
export interface AgentMessageMeta {
  id?: string;
  direction?: "in" | "out";
  from_card?: string;
  from_title?: string;
  to_card?: string;
  to_title?: string;
  reply_to?: string | null;
}
export interface RunEvent {
  id: number;
  kind: string;
  created_at: string;
  data: Record<string, unknown>;
}
export interface RunDetail extends Run {
  jobs: Job[];
  events: RunEvent[];
  messages: Message[];
  artifacts?: Artifact[];
}
export interface Artifact {
  id: string;
  name: string;
  kind: "image" | "text" | "git_bundle";
  mime: string;
  sha256: string;
  size: number;
  run_id: string;
  job_id: string;
  worker_id?: string;
  machine?: string;
  /** Set on an earlier attempt's kept session image, which belongs to that attempt only. */
  attempt?: number | null;
}
export interface Worker {
  id: string;
  machine: string;
  harnesses: Harness[];
  projects: string[];
  capacity: number;
  online: boolean;
  active_jobs: number;
  enabled?: boolean;
}
export interface Snapshot {
  runs: Run[];
  workers: Worker[];
  projects: Project[];
  paused: boolean;
  history?: { availability: string; last_success_at?: string | null; imported?: number; unmatched?: number; scanning?: boolean };
}
export interface Machine {
  id: string;
  machine: string;
  status: string;
  enabled: boolean;
  online: boolean;
  harnesses: Harness[];
  projects: string[];
  active_jobs: number;
  last_seen?: number;
  permission_modes?: PermissionModes;
  permission_mode_status?: string | { status?: string; codex?: string; claude?: string };
  execution_profiles?: Partial<Record<Harness, Partial<ExecutionProfile>>>;
  effective_profiles?: Partial<Record<Harness, Partial<ExecutionProfile>>>;
}
export interface PermissionModes {
  codex: "full_access" | "workspace_write" | "read_only";
  claude: "bypass_permissions" | "accept_edits" | "default";
}
export interface ExecutionProfile { permission_mode: string; model: string | null; reasoning_effort: string | null }
export interface ExecutionSettings {
  defaults: Record<Harness, ExecutionProfile>;
  options?: Partial<Record<Harness, { reasoning_efforts?: string[]; models?: (string | { id: string; name?: string; label?: string; reasoning_efforts?: string[]; visibility?: string })[] }>>;
}
export interface UsageLimit {
  name: string;
  used_percent: number;
  reset_at?: number | string;
  window_minutes?: number;
}
export interface Account {
  provider: Harness;
  worker_id: string;
  availability: "available" | "unavailable";
  observed_at?: string | null;
  reason?: string;
  limits: UsageLimit[];
  account_ref?: string;
}
export interface UsageTotal {
  harness: Harness;
  input_tokens: number;
  output_tokens: number;
  jobs: number;
  observed_jobs: number;
  cost_usd?: number;
}
export interface Usage {
  accounts: Account[];
  totals: UsageTotal[];
  observed_at: string;
  note: string;
}
export interface Connection {
  url: string;
  token: string;
  allowLocalDevelopment?: boolean;
  requireBiometrics?: boolean;
}

export type Lane =
  | "backlog"
  | "plan"
  | "implement"
  | "test"
  | "review"
  | "done";
export interface BoardCard {
  /** The brainstorm whose idea this card belongs to, and the controller's summary of that idea. */
  idea_id?: string | null;
  idea?: { branch?: string; status?: string; landed?: number; total?: number } | null;
  attachments?: CardAttachment[];
  ci_recovery?: CIRecoveryInfo;
  ci_autofix?: boolean;
  deleted_at?: string | null;
  restored_at?: string | null;
  restore_paused?: boolean;
  deletion?: { status: "cancellation_requested" | "hidden" | "restored"; active_job_ids: string[] };
  dependency_blocked_reason?: string | null;
  depends_on_cards?: string[];
  /** Prerequisites the owner stopped waiting for (in Trash or cancelled), oldest first. */
  dropped_prerequisites?: DroppedPrerequisite[];
  /** What needs the owner, with the actions that resolve it. */
  attention?: CardAttention | null;
  publication?: PublicationReceipt;
  retry?: RetryInfo;
  recovery?: RecoveryInfo;
  id: string;
  project: string;
  title: string;
  description: string;
  lane: Lane;
  assignee: { harness?: Harness; worker_id?: string };
  assignment_explicit?: boolean;
  completion_action?: "verify" | "merge" | "deploy";
  completion?: CompletionReceipt
    | { action: "externally_reported" | "imported_history"; verified: false; reported_at?: string };
  target_branch: string | null;
  followup_actions?: FollowupActions;
  source_context?: { github_repo: string; branch: string } | null;
  autopilot: boolean;
  run_id: string | null;
  status: string;
  summary: string;
  available_transitions: Lane[];
  transition_blocked?: Partial<Record<Lane, string>>;
  created_at: string;
  updated_at: string;
  dispatch_at?: string | null;
  first_action_at?: string | null;
  started_at?: string | null;
  current_stage_dispatched_at?: string | null;
  current_stage_started_at?: string | null;
  active_jobs?: Pick<Job, "id" | "stage" | "status" | "worker_id" | "harness" | "started_at">[];
  managed_externally?: boolean;
  /** What the card asks of the screen (COMPUTER-USE-REQUEST-01), read through `web/core/computer-use-request.js`. */
  computer_use?: unknown;
  read_only?: boolean;
  mutation_blocked?: string;
  origin?: SessionOrigin;
  followup?: { run_id: string | null; mode: "recorded_context"; available: boolean; reason?: string };
  external_status?: string;
  external_stage?: "plan" | "implement" | "test" | "review" | null;
  external_progress?: string;
  external_reported_at?: string;
}
export interface DroppedPrerequisite { card_id: string; title: string; because: "cancelled" | "trash"; at: string }
/** One way to resolve what needs the owner: an API call (`method`, `path`, `body`) or a local `client` action. */
export interface AttentionAction {
  id: string;
  label: string;
  primary?: boolean;
  danger?: boolean;
  method?: "POST";
  path?: string;
  body?: Record<string, unknown>;
  client?: string;
  /** Said before the call when it can't be undone. */
  confirm?: string;
  success?: string;
}
export interface CardAttention { level: "info" | "warning" | "error"; title: string; explanation: string; actions: AttentionAction[] }
export interface SessionOrigin {
  source: "agent_hub" | "session_history" | "brainstorm";
  draft_id?: string;
  provider?: string;
  tool?: string;
  machine?: string;
  thread_id?: string;
  project_path?: string;
  source_updated_at?: string;
  session_key?: string;
  task_id?: string;
  agent_id?: string;
  task_reference?: string;
  task_show_argv?: string[];
}
export interface Board {
  brainstorms?: BrainstormDraft[];
  cards: BoardCard[];
  lanes: Lane[];
  total?: number;
  history_total?: number;
  next_cursor?: string | null;
}
export interface PlanningTask { id: string; title: string; prompt: string; depends_on: string[]; acceptance_criteria?: string[]; harness?: Harness }
export interface PlanningPlan { summary: string; tasks: PlanningTask[]; /** Shared formats, interfaces and file owners, at most 8000 characters. */ contracts?: string }
export interface BrainstormQuestion { id: string; prompt: string; type: "text" | "single_choice" | "multi_choice"; required: boolean; options: { id: string; label: string; description?: string }[] }
export interface BrainstormDraft {
  ci_autofix?: boolean;
  publish_mode?: PublishMode; pr_auto_merge?: boolean; subagents?: boolean;
  /** Set when the plan was added to To do in idea mode. */
  idea?: Idea | null;
  /** Set on the draft of an idea of one task made on its own; it has no conversation. */
  origin?: { source: "card"; card_id: string };
  id: string; project: string; title: string; brain_harness: Harness; brain_run_id: string; revision: number;
  status: "thinking" | "needs_answers" | "needs_plan" | "ready" | "blocked" | "committed";
  messages: Message[]; questions: BrainstormQuestion[]; answers: Record<string, string | string[]>;
  plan: PlanningPlan | null; can_commit: boolean; commit_blocked_reason?: string | null;
  active_job_id?: string | null; active_job?: Pick<Job, "id" | "status" | "worker_id" | "harness" | "attempt" | "started_at"> & { machine?: string; provider_started_at?: string | null; max_attempts?: number; recovery_not_before?: number; brainstorm_wait_deadline?: number; brainstorm_retry_reason?: string };
  retry?: { available: boolean; job_id?: string; reason?: string };
  failure?: { reason_code: string; summary: string; job_id: string };
  created_cards: string[]; autopilot: boolean; target_branch?: string | null; created_at?: string; updated_at?: string;
  created_tasks?: CreatedTask[];
  committed_followup?: { available: boolean; read_only?: true; mode?: "question"; reason?: string; active?: boolean };
  /** Set while the draft is in Trash; absent once restored. */
  deleted_at?: string | null;
}
export interface CreatedTask {
  id: string; title: string; lane: Lane | null; status: string;
  autopilot?: boolean; run_id?: string | null; target_branch?: string | null; completion_action?: "verify" | "merge" | "deploy";
  deleted_at?: string | null; restore_paused?: boolean; dependency_blocked_reason?: string | null;
  completion?: CompletionReceipt; publication?: PublicationReceipt; summary?: string; recovery?: RecoveryInfo; ci_recovery?: CIRecoveryInfo;
  stages?: { stage: string; status: string; attempt: number }[];
}
export interface Branches {
  available: boolean;
  branches: { name: string; protected: boolean }[];
  reason?: string;
  default_branch?: string | null;
  source?: string;
  observed_at?: string;
}
export interface CardDraft {
  ci_autofix?: boolean;
  /** Sent on create only, and only when the owner changed them from the project's. */
  publish_mode?: PublishMode; pr_auto_merge?: boolean; subagents?: boolean;
  title: string;
  description: string;
  assignee?: { harness: Harness; worker_id?: string };
  target_branch?: string | null;
  autopilot: boolean;
}
export interface WorkspacePreferences {
  project?: string;
  harness?: Harness;
  target_branch?: string | null;
  projects?: Record<
    string,
    { harness?: Harness; target_branch?: string | null }
  >;
}

export interface RetryInfo {
  available: boolean;
  job_id?: string;
  stage?: string;
  reason?: string;
  blocked_reason?: string;
}

export interface RecoveryInfo {
  status: "queued" | "running" | "waiting" | "recovered" | "needs_owner";
  reason_code: string;
  summary: string;
  next_action?: "retry" | "repair" | "settings" | null;
  job_id?: string;
  attempt: number;
  limit: number;
  not_before?: number;
  stage?: string;
  requires_owner: boolean;
  updated_at: string;
}
export interface CIRecoveryInfo {
  status: "queued" | "running" | "waiting" | "recovered" | "needs_owner";
  summary: string; attempt: number; limit: number; reason_code: string; requires_owner: boolean;
  updated_at: string; run_id?: string; job_id?: string;
}
