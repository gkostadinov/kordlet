// The needs-you inbox on the phone (BUILD_PLAN P10-05): every place the work waits for the owner, from the stops and
// the approvals, each with one action. The same rules as the web inbox: a run with an owner stop is listed once, by
// its stop; an approval says what approving it takes on this device (`../approvals/policy.ts`).

import { approveAction, type ApproveAction } from "../approvals/policy.ts";

/** One inbox item. */
export interface InboxItem {
  id: string;
  title: string;
  why: string;
  /** What the primary button does. */
  action:
    | { kind: "stop"; stopId: string; actionId: string; label: string }
    | { kind: "retry"; runId: string; jobId: string }
    | { kind: "approve"; approvalId: string; tier: string; how: ApproveAction };
}

const str = (v: unknown, fallback = ""): string => (typeof v === "string" ? v : fallback);

/**
 * The inbox from the `/api/v2/stops` and `/api/v2/approvals` answers, for a device that is `unlocked` or not, on the
 * controller at `base`.
 */
export function inboxItems(stops: unknown, approvals: unknown, unlocked: boolean, base: string): InboxItem[] {
  const out: InboxItem[] = [];
  const s = (stops ?? {}) as { owner_stops?: unknown[]; stops?: unknown[] };
  const owner = Array.isArray(s.owner_stops) ? (s.owner_stops as Record<string, any>[]) : [];
  for (const stop of owner) {
    const primary = stop?.primary;
    if (!primary || typeof primary.id !== "string") continue;
    out.push({
      id: `stop-${str(stop.id)}`,
      title: str(stop.headline, "A run is waiting for you"),
      why: str(stop.because),
      action: { kind: "stop", stopId: str(stop.id), actionId: primary.id, label: str(primary.label, "Act") },
    });
  }
  const stopped = new Set(owner.map((x) => x?.run_id));
  for (const stop of Array.isArray(s.stops) ? (s.stops as Record<string, any>[]) : []) {
    if (!stop?.run_id || !stop?.job_id || stopped.has(stop.run_id)) continue;
    out.push({
      id: `run-${stop.run_id}`,
      title: str(stop.task, str(stop.headline, "A blocked run")),
      why: str(stop.because, str(stop.summary)),
      action: { kind: "retry", runId: str(stop.run_id), jobId: str(stop.job_id) },
    });
  }
  const a = (approvals ?? {}) as { approvals?: unknown[] };
  for (const ap of Array.isArray(a.approvals) ? (a.approvals as Record<string, any>[]) : []) {
    const id = str(ap.id);
    if (!id) continue;
    out.push({
      id: `approval-${id}`,
      title: `${str(ap.tier)} ${str(ap.kind)} on ${(Array.isArray(ap.targets) ? ap.targets : []).join(", ")}`,
      why: str(ap.subject),
      action: { kind: "approve", approvalId: id, tier: str(ap.tier), how: approveAction(str(ap.tier), unlocked, base, id) },
    });
  }
  return out;
}

/** The words of an item's button. */
export function buttonLabel(item: InboxItem): string {
  switch (item.action.kind) {
    case "stop":
      return item.action.label;
    case "retry":
      return "Retry";
    case "approve":
      return {
        tap: "Approve",
        unlock: "Unlock to approve",
        sheet: "Approve with a passkey",
        human: "Do it yourself",
      }[item.action.how.kind];
  }
}
