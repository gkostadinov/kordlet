// Made-up computer-use data (COMPUTER-USE-REQUEST-01) in the shapes the controller answers (the card's
// `computer_use`, the approvals and the machines), shared by the node tests of web and mobile and by the fixture
// capture (`tests/capture-computer-use.mjs`). Nothing here is real.

export const NOW_MS = Date.UTC(2026, 11, 16, 10, 0, 0);
const ago = (/** @type {number} */ min) => new Date(NOW_MS - min * 60_000).toISOString();

const base = { request: null, state: "none", pending: null, app_approvals: [], waiting: null, notes: [] };

/** The card's `computer_use` in each state the card page shows. */
export const CU = {
  none: { ...base },
  browser: {
    ...base,
    state: "in_force",
    request: { level: "browser", apps: [], sites: ["https://example.com", "*.github.com"], set_by: "owner", set_at: ago(30) },
  },
  desktop: {
    ...base,
    state: "in_force",
    request: { level: "desktop", apps: ["Safari", "com.apple.Notes"], sites: ["example.com"], set_by: "owner", set_at: ago(5) },
  },
  pendingRequest: {
    ...base,
    state: "pending",
    request: { level: "browser", apps: [], sites: ["example.com"], set_by: "owner", set_at: ago(120) },
    pending: {
      level: "desktop",
      apps: ["Safari", "Notes"],
      sites: ["example.com"],
      requested_by: "brain:planner",
      requested_at: ago(3),
      approval_id: "ap-req-1",
    },
  },
  noCoverage: {
    ...base,
    state: "pending",
    request: { level: "desktop", apps: ["Safari"], sites: [], set_by: "owner", set_at: ago(10) },
    waiting: {
      reason: "no_coverage",
      message: "No machine has a checked Desktop level for Codex; run Check again on Machines",
      job_id: "job-1",
      stage: "implement",
      harness: "codex",
      level: "desktop",
      names: [],
      missing: [
        { worker_id: "w-studio", machine: "studio", reason: "Codex is Browser only: Screen Recording is not granted to kordlet-worker" },
        { worker_id: "w-air", machine: "air", reason: "Codex was not checked yet" },
      ],
    },
  },
  appsPending: {
    ...base,
    state: "pending",
    request: { level: "desktop", apps: ["Safari", "Notes"], sites: [], set_by: "owner", set_at: ago(10) },
    app_approvals: [
      { app: "Safari", worker_id: "w-studio", machine: "studio", state: "approved", approval_id: "ap-app-0" },
      { app: "Notes", worker_id: "w-studio", machine: "studio", state: "pending", approval_id: "ap-app-1" },
    ],
    waiting: {
      reason: "apps_pending",
      message: "Waiting for your approval to use Notes on studio",
      job_id: "job-1",
      stage: "implement",
      harness: "codex",
      level: "desktop",
      names: ["Notes"],
      missing: [],
    },
  },
  appDeclined: {
    ...base,
    state: "pending",
    request: { level: "desktop", apps: ["Safari", "Notes"], sites: [], set_by: "owner", set_at: ago(10) },
    app_approvals: [
      { app: "Safari", worker_id: "w-studio", machine: "studio", state: "approved", approval_id: "ap-app-0" },
      { app: "Notes", worker_id: "w-studio", machine: "studio", state: "declined", approval_id: "ap-app-1" },
    ],
    waiting: {
      reason: "app_declined",
      message: "You declined Notes on studio, so this step runs on another machine",
      job_id: "job-1",
      stage: "implement",
      harness: "codex",
      level: "desktop",
      names: ["Notes"],
      missing: [],
    },
  },
  note: {
    ...base,
    state: "in_force",
    request: { level: "desktop", apps: ["Safari"], sites: ["example.com"], set_by: "owner", set_at: ago(60) },
    notes: [
      { at: ago(20), job_id: "job-1", stage: "implement", worker_id: "w-studio", machine: "studio", kind: "app", name: "Preview" },
      { at: ago(4), job_id: "job-1", stage: "implement", worker_id: "w-studio", machine: "studio", kind: "site", name: "example.org" },
    ],
  },
};

/** A card (v2 CardView, with the v1 keys the phone reads) with a given `computer_use`. */
export function card(/** @type {any} */ cu, id = "card-cu") {
  return {
    id,
    title: "Fill in the expense report",
    project: "demo",
    lane: "implement",
    status: "running",
    rev: 1,
    created_at: ago(240),
    updated_at: ago(1),
    run_id: null,
    computer_use: cu,
  };
}

/** The approvals the inbox lists: an app approval and a request approval, as `GET /api/v2/approvals` answers them. */
export const APPROVALS = {
  app: {
    id: "ap-app-1",
    kind: "computer_use_app",
    tier: "T2",
    subject: "computer_use_app:card-cu:w-studio:notes",
    preview: "T2 computer_use.app on machine:w-studio\nRequester's note: “Fill in the expense report” asks to use Notes on studio",
    payload_sha256: "9f2c7a1e5b3d4c6f8a0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f",
    targets: ["machine:w-studio"],
    blast_radius: "machine",
    requested_by: "worker:w-studio",
    status: "pending",
    expires_at: new Date(NOW_MS + 7 * 86400_000).toISOString(),
    offer_grant: false,
    computer_use: { kind: "app", card_id: "card-cu", worker_id: "w-studio", machine: "studio", app: "Notes", job_id: "job-1" },
  },
  request: {
    id: "ap-req-1",
    kind: "computer_use_request",
    tier: "T2",
    subject: "computer_use:card-cu",
    preview: "T2 computer_use.request on card:card-cu\nRequester's note: Computer use for “Fill in the expense report”: Desktop, apps Safari, Notes; sites example.com",
    payload_sha256: "1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e0f1a2b",
    targets: ["card:card-cu"],
    blast_radius: "card",
    requested_by: "brain:planner",
    status: "pending",
    expires_at: new Date(NOW_MS + 7 * 86400_000).toISOString(),
    offer_grant: false,
    computer_use: { kind: "request", card_id: "card-cu", request: { level: "desktop", apps: ["Safari", "Notes"], sites: ["example.com"] } },
  },
};

/** A machine as `GET /api/v2/machines` answers it, with its allow-list and what its agents settle. */
export const MACHINE = {
  id: "w-studio",
  machine: "studio",
  online: true,
  status: "active",
  version: "2.0.0",
  run_mode: "system",
  run_mode_source: "config",
  configured_run_mode: "system",
  run_mode_override: null,
  harnesses: ["claude", "codex"],
  permission_modes: { claude: "accept_edits", codex: "workspace_write" },
  slots: { light: 2, heavy: 1 },
  routes: [],
  computer_use: {
    codex: { level: "desktop", reason: null, verified_at: NOW_MS / 1000 - 600, checked_at: NOW_MS / 1000 - 300 },
    claude: { level: "browser", reason: "Accessibility is not granted to kordlet-worker", verified_at: null, checked_at: NOW_MS / 1000 - 900 },
  },
  computer_use_check: { requested_at: null, pending: false },
  computer_use_settle: { codex: { apps: true, sites: true }, claude: { apps: false, sites: true } },
  apps: ["Safari", "com.apple.Notes", "Preview"],
};
