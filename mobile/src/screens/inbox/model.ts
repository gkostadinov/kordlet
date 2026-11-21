// The needs-you inbox on the phone (BUILD_PLAN P10-05): every place the work waits for the owner, from the stops and
// the approvals, each with one action. The same rules as the web inbox: a run with an owner stop is listed once, by
// its stop; an approval says what approving it takes on this device (`../approvals/policy.ts`). A rule the owner said,
// waiting for their OK (`GET /api/v2/memory/preferences`), is listed with its quote and a Confirm button: nothing
// confirms it but that tap, on an unlocked device. A stop that names a default (a recovery ladder's) says what Kordlet
// does by itself and when if nobody answers, and keeps its other buttons (Retry, Cancel) beside the primary
// "<default> now", in the words of the shared client core (`web/core/stops.js`).

import { approveAction, type ApproveAction } from "../approvals/policy.ts";
import { pendingPreferences, preferenceWords } from "../../../../web/core/preferences.js";
import { defaultLine, stopButtons } from "../../../../web/core/stops.js";

/** One inbox item. */
export interface InboxItem {
  id: string;
  title: string;
  why: string;
  /**
   * What tells this time the work waits apart from an earlier one at the same place: the stop's own id (a new stop
   * each time), the blocked step with its attempt and the time the run blocked, the approval's id, or the
   * preference's id with the time it was offered.
   */
  occurrence: string;
  /** What the primary button does. */
  action:
    | { kind: "stop"; stopId: string; actionId: string; label: string }
    | { kind: "retry"; runId: string; jobId: string }
    | { kind: "approve"; approvalId: string; tier: string; how: ApproveAction }
    | { kind: "confirm"; preferenceId: string; unlocked: boolean };
  /** A stop's other buttons (Retry, Cancel), each acting through the stop's act route with its own action id. */
  more?: { actionId: string; label: string }[];
  /** For a stop that names a default: what happens by itself, and when, if nobody answers. */
  next?: string | null;
}

const str = (v: unknown, fallback = ""): string => (typeof v === "string" ? v : fallback);

/**
 * The owner's preferences waiting for a confirm, as inbox items, from the `/api/v2/memory/preferences` answer. The
 * quote is the title, in the owner's own words; where it came from is the why.
 */
export function preferenceItems(preferences: unknown, unlocked: boolean): InboxItem[] {
  return pendingPreferences(preferences).map((p) => {
    const w = preferenceWords(p);
    return {
      id: `preference-${p.id}`,
      title: `“${w.quote}”`,
      why: `You said this. ${w.source}. ${w.scope}. Confirm to keep it as your rule.`,
      occurrence: `${p.id}|${p.at_us ?? ""}`,
      action: { kind: "confirm", preferenceId: p.id, unlocked },
    };
  });
}

/**
 * The inbox from the `/api/v2/stops`, `/api/v2/approvals` and `/api/v2/memory/preferences` answers, for a device that
 * is `unlocked` or not, on the controller at `base`, at `nowMs`.
 */
export function inboxItems(
  stops: unknown,
  approvals: unknown,
  unlocked: boolean,
  base: string,
  preferences: unknown = null,
  nowMs: number = Date.now(),
): InboxItem[] {
  const out: InboxItem[] = [];
  const s = (stops ?? {}) as { owner_stops?: unknown[]; stops?: unknown[] };
  const owner = Array.isArray(s.owner_stops) ? (s.owner_stops as Record<string, any>[]) : [];
  for (const stop of owner) {
    const [primary, ...secondary] = stopButtons(stop);
    if (!primary) continue;
    out.push({
      id: `stop-${str(stop.id)}`,
      title: str(stop.headline, "A run is waiting for you"),
      why: str(stop.because),
      occurrence: str(stop.id),
      action: { kind: "stop", stopId: str(stop.id), actionId: primary.id, label: primary.label },
      more: secondary.map((b) => ({ actionId: b.id, label: b.label })),
      next: defaultLine(stop, nowMs),
    });
  }
  const stopped = new Set(owner.map((x) => x?.run_id));
  for (const stop of Array.isArray(s.stops) ? (s.stops as Record<string, any>[]) : []) {
    if (!stop?.run_id || !stop?.job_id || stopped.has(stop.run_id)) continue;
    out.push({
      id: `run-${stop.run_id}`,
      title: str(stop.task, str(stop.headline, "A blocked run")),
      why: str(stop.because, str(stop.summary)),
      occurrence: [stop.job_id, stop.attempt, stop.since].map((v) => (v == null ? "" : String(v))).join("|"),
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
      occurrence: id,
      action: { kind: "approve", approvalId: id, tier: str(ap.tier), how: approveAction(str(ap.tier), unlocked, base, id) },
    });
  }
  out.push(...preferenceItems(preferences, unlocked));
  return out;
}

/** A 32-bit FNV-1a hash, in base 36. */
function fnv(text: string, seed = 0x811c9dc5): string {
  let h = seed >>> 0;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h.toString(36);
}

/**
 * The idempotency key of acting on `item`: the same for a tap sent again while the item is the same occurrence, and a
 * new one when the same run or job waits again later, so a second Retry is never answered with the first one's
 * replay. A stop's other button (`actionId`, Retry or Cancel beside its primary one) has a key of its own, so pressing
 * one after another is never answered with the other's replay. Plain characters only, 8 to 128 of them
 * (`valid_idempotency_key`).
 */
export function actionKey(item: InboxItem, decline = false, actionId?: string): string {
  const which = `${item.id}\n${item.occurrence}${actionId ? `\n${actionId}` : ""}`;
  const plain = item.id.replace(/[^A-Za-z0-9._:-]/g, "_").slice(0, 60);
  return `mobile-${decline ? "decline" : "act"}-${plain}-${fnv(which)}${fnv(which, 0x9747b28c)}`;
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
    case "confirm":
      return item.action.unlocked ? "Confirm" : "Unlock to confirm";
  }
}

/** Whether an item's button cannot be tapped on this device as it is. */
export function needsUnlock(item: InboxItem): boolean {
  const a = item.action;
  return (a.kind === "approve" && a.how.kind === "unlock") || (a.kind === "confirm" && !a.unlocked);
}
