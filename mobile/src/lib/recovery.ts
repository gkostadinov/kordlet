import type { RecoveryInfo } from "./types";

export function recoveryLabel(recovery?: RecoveryInfo): string | null {
  if (!recovery) return null;
  const labels: Record<string, string> = { queued: "Recovery queued", running: "Recovery in progress", waiting: "Recovery waiting", recovered: "Recovery completed", needs_owner: "Needs your attention" };
  return Object.hasOwn(labels, recovery.status) ? labels[recovery.status] : null;
}
export function visibleRecovery(value?: { status?: string; kind?: string; origin?: { source?: string }; recovery?: RecoveryInfo }, recovery = value?.recovery): RecoveryInfo | undefined {
  const history = value?.kind === "session_history" || value?.origin?.source === "session_history";
  return !history && value?.status === "completed" && recovery?.status === "recovered" ? undefined : recovery;
}
export function recoveryActive(recovery?: RecoveryInfo): boolean {
  return !!recovery && ["queued", "running", "waiting"].includes(recovery.status);
}
export function recoveryAttempts(recovery?: RecoveryInfo): string | null {
  return recovery && Number.isInteger(recovery.attempt) && recovery.attempt >= 0 && Number.isInteger(recovery.limit) && recovery.limit > 0
    ? `Attempts: ${recovery.attempt} of ${recovery.limit}` : null;
}
export function recoveryAction(recovery?: RecoveryInfo): "retry" | "repair" | "settings" | null {
  if (!recoveryLabel(recovery) || !recovery?.requires_owner || recoveryActive(recovery) || recovery.status === "recovered") return null;
  if (recovery.next_action === "settings") return "settings";
  if (!recovery.job_id || ["merge", "deploy", "health"].includes(recovery.stage ?? "")) return null;
  if (recovery.next_action === "repair" && recovery.stage !== "answer") return "repair";
  return recovery.next_action === "retry" ? "retry" : null;
}

/** Keep uncertain mutation identities across board/detail navigation, scoped to one connection. */
export class RecoveryRequests {
  private scopes = new WeakMap<object, Map<string, { key: string; pending?: Promise<{ ok: boolean }> }>>();
  request(scope: object, kind: "retry" | "repair", runId: string, jobId: string, createKey: () => string, send: (key: string) => Promise<{ ok: boolean }>): Promise<{ ok: boolean }> {
    let entries = this.scopes.get(scope);
    if (!entries) { entries = new Map(); this.scopes.set(scope, entries); }
    const identity = JSON.stringify([kind, runId, jobId]);
    let entry = entries.get(identity);
    if (!entry) { entry = { key: createKey() }; entries.set(identity, entry); }
    if (entry.pending) return entry.pending;
    const saved = entry;
    const request = Promise.resolve().then(() => send(saved.key)).then(result => {
      if (result.ok !== true) throw new Error("The controller did not confirm the recovery request.");
      entries.delete(identity); return result;
    }).finally(() => { saved.pending = undefined; });
    saved.pending = request;
    return request;
  }
}
export const recoveryRequests = new RecoveryRequests();
