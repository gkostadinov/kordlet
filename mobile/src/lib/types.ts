export type Harness = "codex" | "claude";
export type RunStatus =
  | "planning"
  | "queued"
  | "running"
  | "completed"
  | "succeeded"
  | "failed"
  | "blocked"
  | "cancelled";
export interface Project {
  id: string;
  name: string;
  auto_deploy: boolean;
  allowed_harnesses?: Harness[];
}
export interface Run {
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
  completion?: { action: "verify" | "merge" | "deploy"; head: string };
}
export interface Job {
  id: string;
  stage: string;
  title: string;
  status: RunStatus;
  harness?: Harness;
  worker_id?: string;
  attempt: number;
  started_at?: string;
  result?: {
    ok: boolean;
    summary: string;
    session_id?: string;
    usage?: Record<string, number>;
    data?: {
      git?: { head?: string; base_commit?: string };
      commands?: { argv: string[]; returncode: number }[];
      health?: { ok: boolean; status?: number; url?: string };
    };
  };
}
export interface Message {
  id?: string;
  role: string;
  text: string;
  created_at?: string;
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
}
export interface Worker {
  id: string;
  machine: string;
  harnesses: Harness[];
  projects: string[];
  capacity: number;
  online: boolean;
  active_jobs: number;
}
export interface Snapshot {
  runs: Run[];
  workers: Worker[];
  projects: Project[];
  paused: boolean;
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
  id: string;
  project: string;
  title: string;
  description: string;
  lane: Lane;
  assignee: { harness: Harness; worker_id?: string };
  assignment_explicit?: boolean;
  completion_action?: "verify" | "merge" | "deploy";
  completion?: { action: "verify" | "merge" | "deploy"; head: string };
  target_branch: string | null;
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
}
export interface Board {
  cards: BoardCard[];
  lanes: Lane[];
}
export interface Branches {
  available: boolean;
  branches: { name: string; protected: boolean }[];
  reason?: string;
}
export interface CardDraft {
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
