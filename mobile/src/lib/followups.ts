import type { FollowupAction, FollowupAvailability, FollowupKind, Message, PublicationReceipt, Run, RunDetail } from "./types";

export function completionText(receipt?: { action: string; target_branch?: string; pr_number?: number }, publication?: PublicationReceipt): string {
  if (publication?.status === "merged") return publication.target_branch ? `Merged into ${publication.target_branch}` : "Merged";
  return receipt?.action === "verify" ? "Verified only · not merged"
    : receipt?.action === "merge" ? receipt.target_branch ? `Merged into ${receipt.target_branch}` : "Merged"
    // EMPTY-TARGET-PR-01: a task without a target branch opened a pull request and merged nothing.
    : receipt?.action === "pull_request" ? receipt.pr_number ? `Pull request opened · #${receipt.pr_number}` : "Pull request opened"
    : receipt?.action === "deploy" ? "Deployed" : "Complete";
}
export function hasPublishedTarget(run: Pick<Run, "completion" | "publication" | "followup_actions" | "verified_commit">, target?: string | null): boolean {
  const source = run.followup_actions?.merge?.source_head || run.verified_commit;
  if (!target || !/^[a-f0-9]{40}$/.test(source || "")) return false;
  const receipt = run.completion, publication = run.publication;
  return !!(publication?.status === "merged" && publication.target_branch === target && [publication.source_head, publication.integrated_head].includes(source)
    || ["merge", "deploy"].includes(receipt?.action ?? "") && receipt?.head === source && receipt?.target_branch === target);
}
export function actionTitle(action: FollowupAction): string {
  const kind = action.kind === "merge" ? "Merge request" : action.kind === "task" ? "New task" : "Follow-up";
  return `${kind} · ${action.status.replace(/_/g, " ")}`;
}
export function actionBlocked(action: FollowupAction): boolean {
  return ["blocked", "failed", "rejected", "unavailable"].includes(action.status);
}
/** Absence of a capability never grants execution authority. */
export function actionAvailable(capability?: FollowupAvailability): boolean {
  return capability?.available === true;
}

export interface FollowupDraft {
  text: string;
  sending: boolean;
  error: string | null;
  submittedJob: string | null;
  receipt?: Message;
  observedRun?: RunDetail;
}
interface Request { key: string; accepted: boolean }
interface Entry { state: FollowupDraft; requests: Map<string, Request>; listeners: Set<() => void> }
// Memory only, scoped to the authenticated client instance. No tokens, disk storage,
// URLs or automatic resubmission; navigation and polling preserve uncertain IDs.
const sessions = new WeakMap<object, Map<string, Entry>>();
const empty: FollowupDraft = { text: "", sending: false, error: null, submittedJob: null };
function entry(scope: object, run: string): Entry {
  let runs = sessions.get(scope);
  if (!runs) { runs = new Map(); sessions.set(scope, runs); }
  let value = runs.get(run);
  if (!value) {
    if (runs.size >= 32) {
      const oldest = [...runs].find(([, item]) => !item.state.sending && !item.listeners.size && [...item.requests.values()].every((request) => request.accepted));
      if (oldest) runs.delete(oldest[0]);
    }
    value = { state: { ...empty }, requests: new Map(), listeners: new Set() };
    runs.set(run, value);
  }
  return value;
}
function update(item: Entry, patch: Partial<FollowupDraft>) {
  item.state = { ...item.state, ...patch };
  for (const listener of item.listeners) listener();
}
export function followupDraft(scope: object, run: string): FollowupDraft { return entry(scope, run).state; }
export function subscribeFollowup(scope: object, run: string, listener: () => void): () => void {
  const item = entry(scope, run); item.listeners.add(listener);
  return () => { item.listeners.delete(listener); };
}
export function editFollowup(scope: object, run: string, text: string) { update(entry(scope, run), { text }); }
export function observeRun(scope: object, run: string, value: RunDetail) {
  const item = entry(scope, run), prior = item.state.observedRun;
  if (value.id !== run || value === prior || prior && Date.parse(value.updated_at) < Date.parse(prior.updated_at)) return;
  update(item, { observedRun: value });
}
export function beginFollowup(scope: object, run: string, text: string, kind: FollowupKind, uuid: () => string): { key: string; signature: string } | null {
  const item = entry(scope, run);
  if (item.state.sending || !text.trim()) return null;
  const signature = JSON.stringify([run, text.trim(), kind]);
  const prior = item.requests.get(signature);
  const request = prior && !prior.accepted ? prior : { key: uuid(), accepted: false };
  item.requests.set(signature, request);
  // Keep every unresolved identity for this run; prune acknowledged requests only.
  if (item.requests.size > 64) for (const [key, value] of item.requests) {
    if (key !== signature && value.accepted) { item.requests.delete(key); break; }
  }
  update(item, { sending: true, error: null, submittedJob: null });
  return { key: request.key, signature };
}
export function failFollowup(scope: object, run: string, error: string) { update(entry(scope, run), { sending: false, error }); }
export function acceptFollowup(scope: object, run: string, signature: string, message: Message, job?: string, clearText?: string) {
  const item = entry(scope, run);
  const request = item.requests.get(signature);
  if (request) request.accepted = true;
  update(item, { sending: false, error: null, receipt: message, submittedJob: job ?? null,
    ...(clearText !== undefined && item.state.text === clearText ? { text: "" } : {}) });
}
