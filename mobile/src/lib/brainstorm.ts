import type { BrainstormDraft, BrainstormQuestion, PlanningPlan } from "./types";
import type { PendingAttachment } from "./attachments.ts";

export function readablePlan(value: unknown): PlanningPlan | null {
  if (!value || typeof value !== "object") return null;
  const plan = value as PlanningPlan;
  if (typeof plan.summary !== "string" || !Array.isArray(plan.tasks) || plan.tasks.length > 12) return null;
  if (plan.tasks.some(task => !task || typeof task.id !== "string" || typeof task.title !== "string" || typeof task.prompt !== "string" || (task.depends_on !== undefined && (!Array.isArray(task.depends_on) || task.depends_on.some(id => typeof id !== "string"))) || (task.acceptance_criteria !== undefined && (!Array.isArray(task.acceptance_criteria) || task.acceptance_criteria.some(item => typeof item !== "string"))))) return null;
  return { ...plan, tasks: plan.tasks.map(task => ({ ...task, depends_on: task.depends_on ?? [] })) };
}
export function validateEditablePlan(plan: PlanningPlan): PlanningPlan {
  if (!readablePlan(plan) || !plan.tasks.length || plan.summary.length > 2000 || JSON.stringify(plan).length > 60000) throw new Error("Use a plan summary and 1–12 tasks, within the draft size limit.");
  if (plan.contracts !== undefined && (typeof plan.contracts !== "string" || plan.contracts.length > 8000)) throw new Error("Keep the contracts within 8000 characters.");
  const ids = new Set(plan.tasks.map(task => task.id));
  if (ids.size !== plan.tasks.length) throw new Error("Each task needs a distinct ID.");
  for (const task of plan.tasks) {
    if (!/^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(task.id) || !task.title.trim() || task.title.length > 240 || !task.prompt.trim() || task.prompt.length > 12000) throw new Error("Each task needs a title and a bounded description.");
    if (task.depends_on.some(id => !ids.has(id) || id === task.id)) throw new Error("Task prerequisites must refer to another task in this plan.");
    if ((task.acceptance_criteria?.length ?? 0) > 8 || task.acceptance_criteria?.some(item => !item.trim() || item.length > 500)) throw new Error("Use up to eight acceptance criteria of 500 characters each.");
  }
  const visited = new Set<string>(), visiting = new Set<string>();
  function visit(id: string) {
    if (visiting.has(id)) throw new Error("Task prerequisites form a cycle.");
    if (visited.has(id)) return;
    visiting.add(id); for (const dependency of plan.tasks.find(task => task.id === id)!.depends_on) visit(dependency);
    visiting.delete(id); visited.add(id);
  }
  for (const id of ids) visit(id);
  // A plan's contracts (docs/v2/ideas.md) stay with it; a plan without them gets none.
  return { summary: plan.summary.trim(), tasks: plan.tasks.map(({ id, title, prompt, depends_on, acceptance_criteria }) => ({ id, title: title.trim(), prompt: prompt.trim(), depends_on: [...new Set(depends_on)], acceptance_criteria: acceptance_criteria?.map(item => item.trim()) ?? [] })),
    ...(typeof plan.contracts === "string" ? { contracts: plan.contracts.trim() } : {}) };
}
export function draftEditable(draft: BrainstormDraft): boolean { return !["thinking", "committed"].includes(draft.status); }
export function draftLabel(draft: Pick<BrainstormDraft, "status" | "deleted_at">): string {
  if (draft.deleted_at) return "In Trash";
  return ({ thinking: "Main brain is thinking", needs_answers: "Your answers are needed", needs_plan: "Shape the plan", ready: "Ready for To do", blocked: "Needs your attention", committed: "Added to To do" })[draft.status] || "Brainstorming";
}
export function answeredQuestions(questions: BrainstormQuestion[], answers?: Record<string, string | string[]>): { question: string; answer: string }[] {
  return Object.entries(answers ?? {}).map(([id, value]) => {
    const question = questions.find(item => item.id === id);
    const values = Array.isArray(value) ? value : [value];
    return { question: question?.prompt ?? id, answer: values.map(item => question?.options.find(option => option.id === item)?.label ?? item).join(", ") };
  });
}

function acknowledged(value: unknown): boolean {
  if (!value || typeof value !== "object") return false;
  const row = value as Record<string, unknown>;
  const draft = (row.draft && typeof row.draft === "object" ? row.draft : row) as Record<string, unknown>;
  return typeof draft.id === "string" && !!draft.id && Number.isInteger(draft.revision);
}

/** Memory-only stable identities; changed revisions/bodies are distinct requests. */
export class DraftRequests {
  private scopes = new WeakMap<object, Map<string, { key: string; pending?: Promise<unknown> }>>();
  request<T>(scope: object, action: string, id: string, body: unknown, uuid: () => string, send: (key: string) => Promise<T>): Promise<T> {
    let entries = this.scopes.get(scope); if (!entries) { entries = new Map(); this.scopes.set(scope, entries); }
    const identity = JSON.stringify([action, id, body]);
    let entry = entries.get(identity); if (!entry) { entry = { key: uuid() }; entries.set(identity, entry); }
    if (entry.pending) return entry.pending as Promise<T>;
    const saved = entry;
    const result = Promise.resolve().then(() => send(saved.key)).then(value => {
      if (!acknowledged(value)) throw new Error("The controller returned an incomplete draft receipt. Refresh, then retry this same action if needed.");
      entries.delete(identity); return value;
    }).finally(() => { saved.pending = undefined; });
    saved.pending = result; return result;
  }
}
export const draftRequests = new DraftRequests();

export type DraftMutation = { action: "message" | "retry" | "save" | "commit" | "mode" | "ci" | "settings"; revision: number; value?: { text: string; answers: Record<string, string | string[]>; attachments?: string[] } | PlanningPlan | boolean | DraftSettings };
/** The idea fields of a draft the owner changes before adding its plan to To do (docs/v2/ideas.md). */
export type DraftSettings = { publish_mode?: "idea_branch" | "per_card" | "verify"; pr_auto_merge?: boolean; subagents?: boolean; target_branch?: string | null };
type LocalMessage = { revision: number; text: string; answers: Record<string, string | string[]>; followLatest?: boolean };
type LocalPlan = { revision: number; plan: PlanningPlan };
export interface DraftEdits { attachments?: PendingAttachment[]; message?: LocalMessage; plan?: LocalPlan; request?: DraftMutation; error?: string; conflict?: boolean; sending?: boolean; acknowledgedRoundRevision?: number; observedDraft?: BrainstormDraft }
interface DraftEntry { value: DraftEdits; version: number; listeners: Set<() => void> }
const edits = new WeakMap<object, Map<string, DraftEntry>>();
function draftEntry(scope: object, id: string): DraftEntry {
  let drafts = edits.get(scope); if (!drafts) { drafts = new Map(); edits.set(scope, drafts); }
  let entry = drafts.get(id); if (!entry) { entry = { value: {}, version: 0, listeners: new Set() }; drafts.set(id, entry); } return entry;
}
/** Unsubmitted edits and unconfirmed mutation snapshots live only in this login's memory. */
export function draftEdits(scope: object, id: string): DraftEdits {
  return draftEntry(scope, id).value;
}
export function draftEditsVersion(scope: object, id: string): number { return draftEntry(scope, id).version; }
export function subscribeDraftEdits(scope: object, id: string, listener: () => void): () => void {
  const entry = draftEntry(scope, id); entry.listeners.add(listener); return () => { entry.listeners.delete(listener); };
}
export function notifyDraftEdits(scope: object, id: string) {
  const entry = draftEntry(scope, id); entry.version++; for (const listener of entry.listeners) listener();
}
/** Route remounts keep the last public receipt; older idempotent replies cannot rewind it. */
export function observeBrainstorm(scope: object, id: string, draft: BrainstormDraft) {
  const local = draftEdits(scope, id);
  if (draft.id !== id || !Number.isInteger(draft.revision) || draft === local.observedDraft || draft.revision < (local.observedDraft?.revision ?? -1)) return;
  local.observedDraft = draft; notifyDraftEdits(scope, id);
}
/** Synchronous, login-scoped guard also covers a second screen opened mid-request. */
export function beginDraftMutation(scope: object, id: string, value: DraftMutation): DraftMutation | null {
  const local = draftEdits(scope, id); if (local.sending) return null;
  const request = retainDraftMutation(scope, id, value);
  local.sending = true; delete local.error; notifyDraftEdits(scope, id); return request;
}
export function acceptDraftMutation(scope: object, id: string, action: DraftMutation["action"], revision: number) {
  const local = draftEdits(scope, id);
  const sent = local.request?.action === "message" ? local.request.value as LocalMessage | undefined : undefined;
  const matches = sent && local.message && local.message.text === sent.text && JSON.stringify(local.message.answers) === JSON.stringify(sent.answers);
  delete local.request; delete local.error; delete local.conflict; local.sending = false;
  if (action === "message" || action === "retry") local.acknowledgedRoundRevision = revision;
  if (action === "message" && matches) delete local.message;
  const sentIds = (sent as { attachments?: string[] } | undefined)?.attachments;
  if (action === "message" && sentIds?.length && local.attachments) {
    local.attachments = local.attachments.filter(item => !item.receipt || !sentIds.includes(item.receipt.id));
    if (!local.attachments.length) delete local.attachments;
  }
  if (action === "save") delete local.plan;
  notifyDraftEdits(scope, id);
}
export function failDraftMutation(scope: object, id: string, error: string, status?: number) {
  const local = draftEdits(scope, id); local.sending = false; local.error = error;
  if (status !== undefined && status >= 400 && status < 500 && ![408, 429].includes(status)) {
    delete local.request; local.conflict = status === 409;
  }
  notifyDraftEdits(scope, id);
}
export function rebaseDraftEdits(scope: object, id: string, revision: number) {
  const local = draftEdits(scope, id); if (local.message) local.message.revision = revision;
  if (local.plan) local.plan.revision = revision; delete local.request; delete local.error; delete local.conflict;
  notifyDraftEdits(scope, id);
}
export function retainDraftMutation(scope: object, id: string, value: DraftMutation): DraftMutation {
  const local = draftEdits(scope, id);
  if (!local.request) local.request = JSON.parse(JSON.stringify(value)) as DraftMutation;
  return local.request;
}
export function editDraftMessage(scope: object, id: string, revision: number, text: string, answers: Record<string, string | string[]>, followLatest = false) {
  const local = draftEdits(scope, id); local.message = { revision: local.message?.revision ?? revision, text, answers, ...(followLatest || local.message?.followLatest ? { followLatest: true } : {}) };
  notifyDraftEdits(scope, id);
}
/** A next message typed during a round is unsubmitted; an uncertain request stays pinned separately. */
export function draftMessageRevision(local: DraftEdits, latest: number): number { return local.message?.followLatest ? latest : local.message?.revision ?? latest; }
/** Pending attachments of the next reply: login-scoped memory like the unsent text, cleared once its message is acknowledged. */
export function setDraftAttachments(scope: object, id: string, update: (items: PendingAttachment[]) => PendingAttachment[]) {
  const local = draftEdits(scope, id); const next = update(local.attachments ?? []);
  if (next.length) local.attachments = next; else delete local.attachments;
  notifyDraftEdits(scope, id);
}
export function editDraftPlan(scope: object, id: string, revision: number, plan: PlanningPlan) {
  const local = draftEdits(scope, id); local.plan = { revision: local.plan?.revision ?? revision, plan };
}
