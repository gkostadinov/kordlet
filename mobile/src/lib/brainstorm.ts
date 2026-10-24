import type { BrainstormDraft, BrainstormQuestion, PlanningPlan } from "./types";

export function readablePlan(value: unknown): PlanningPlan | null {
  if (!value || typeof value !== "object") return null;
  const plan = value as PlanningPlan;
  if (typeof plan.summary !== "string" || !Array.isArray(plan.tasks) || plan.tasks.length > 12) return null;
  if (plan.tasks.some(task => !task || typeof task.id !== "string" || typeof task.title !== "string" || typeof task.prompt !== "string" || (task.depends_on !== undefined && (!Array.isArray(task.depends_on) || task.depends_on.some(id => typeof id !== "string"))) || (task.acceptance_criteria !== undefined && (!Array.isArray(task.acceptance_criteria) || task.acceptance_criteria.some(item => typeof item !== "string"))))) return null;
  return { ...plan, tasks: plan.tasks.map(task => ({ ...task, depends_on: task.depends_on ?? [] })) };
}
export function validateEditablePlan(plan: PlanningPlan): PlanningPlan {
  if (!readablePlan(plan) || !plan.tasks.length || plan.summary.length > 2000 || JSON.stringify(plan).length > 60000) throw new Error("Use a plan summary and 1–12 tasks, within the draft size limit.");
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
  return { summary: plan.summary.trim(), tasks: plan.tasks.map(({ id, title, prompt, depends_on, acceptance_criteria }) => ({ id, title: title.trim(), prompt: prompt.trim(), depends_on: [...new Set(depends_on)], acceptance_criteria: acceptance_criteria?.map(item => item.trim()) ?? [] })) };
}
export function draftEditable(draft: BrainstormDraft): boolean { return !["thinking", "committed"].includes(draft.status); }
export function draftLabel(draft: Pick<BrainstormDraft, "status">): string {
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

export type DraftMutation = { action: "message" | "save" | "commit" | "mode" | "ci"; revision: number; value?: { text: string; answers: Record<string, string | string[]> } | PlanningPlan | boolean };
type LocalMessage = { revision: number; text: string; answers: Record<string, string | string[]> };
type LocalPlan = { revision: number; plan: PlanningPlan };
export interface DraftEdits { message?: LocalMessage; plan?: LocalPlan; request?: DraftMutation; error?: string; conflict?: boolean }
const edits = new WeakMap<object, Map<string, DraftEdits>>();
/** Unsubmitted edits and unconfirmed mutation snapshots live only in this login's memory. */
export function draftEdits(scope: object, id: string): DraftEdits {
  let drafts = edits.get(scope); if (!drafts) { drafts = new Map(); edits.set(scope, drafts); }
  let value = drafts.get(id); if (!value) { value = {}; drafts.set(id, value); } return value;
}
export function rebaseDraftEdits(scope: object, id: string, revision: number) {
  const local = draftEdits(scope, id); if (local.message) local.message.revision = revision;
  if (local.plan) local.plan.revision = revision; delete local.request; delete local.error; delete local.conflict;
}
export function retainDraftMutation(scope: object, id: string, value: DraftMutation): DraftMutation {
  const local = draftEdits(scope, id);
  if (!local.request) local.request = JSON.parse(JSON.stringify(value)) as DraftMutation;
  return local.request;
}
export function editDraftMessage(scope: object, id: string, revision: number, text: string, answers: Record<string, string | string[]>) {
  const local = draftEdits(scope, id); local.message = { revision: local.message?.revision ?? revision, text, answers };
}
export function editDraftPlan(scope: object, id: string, revision: number, plan: PlanningPlan) {
  const local = draftEdits(scope, id); local.plan = { revision: local.plan?.revision ?? revision, plan };
}
