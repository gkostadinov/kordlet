// What each agent on a machine can do on the screen (COMPUTER-USE-01), for the Machines tab: Desktop, Browser only or
// Not available with why, when it was last checked, and the owner's Check again. The words are shared with the web
// app (`web/core/computer-use.js`); this adds what the phone does with the route's answer.
//
// `GET /api/v2/machines` is owner-only: offer controls only while its latest refresh succeeded.

import {
  checkAria,
  checkButtonText,
  checkPending,
  checkedText,
  computerUseCheckRequest,
  computerUseRows,
} from "../../../../web/core/computer-use.js";

/** A successfully refreshed owner's list by id. A failed refresh revokes controls from any retained old answer. */
export function machinesById(answer: unknown, error: string | null = null): Map<string, Record<string, unknown>> {
  if (error !== null) return new Map();
  const items = (answer as { items?: unknown } | null)?.items;
  const out = new Map<string, Record<string, unknown>>();
  if (!Array.isArray(items)) return out;
  for (const m of items) if (m && typeof m === "object" && typeof (m as { id?: unknown }).id === "string") out.set((m as { id: string }).id, m as Record<string, unknown>);
  return out;
}

export interface ComputerUseLine {
  harness: string;
  level: "desktop" | "browser" | "none";
  label: string;
  reason: string | null;
  checked: string;
  verified: number | null;
}

export interface ComputerUseView {
  lines: ComputerUseLine[];
  /** Null when the Check again is not offered (not the owner's list, or the machine has not registered). */
  check: { label: string; accessibilityLabel: string; disabled: boolean } | null;
}

/**
 * What a machine card shows. `machine` is the route's entry for the node, `undefined` when the list did not load or
 * does not hold it; then every advertised agent reads as Not available and there is no Check again.
 */
export function computerUseView(
  node: { id: string; machine: string; harnesses: string[] },
  machine: Record<string, unknown> | undefined,
  sending: boolean,
  now = Date.now() / 1000,
): ComputerUseView {
  const m = machine ?? { id: node.id, machine: node.machine, harnesses: node.harnesses };
  const lines = (computerUseRows({ ...m, harnesses: node.harnesses }) as { harness: string; level: ComputerUseLine["level"]; label: string; reason: string | null; checkedAt: number | null; verifiedAt: number | null }[]).map((r) => ({
    harness: r.harness,
    level: r.level,
    label: r.label,
    reason: r.reason,
    checked: checkedText(r.checkedAt, now),
    verified: r.verifiedAt,
  }));
  const offered = machine !== undefined && machine.status !== "pending";
  return {
    lines,
    check: offered
      ? {
          label: checkButtonText(m, sending),
          accessibilityLabel: checkAria({ id: node.id, machine: node.machine }),
          disabled: sending || checkPending(m),
        }
      : null,
  };
}

/** The keys of Check again requests not yet confirmed, per machine: a retry of the same tap is the same request. */
export function newCheckKeys(): Map<string, string> {
  return new Map();
}

/**
 * Asks a machine's worker to check again. The key is kept until the controller confirms, so a retry after a lost
 * answer is the same request.
 */
export async function requestCheck(
  api: { call(method: string, path: string, options?: { body?: unknown; key?: string }): Promise<unknown> },
  id: string,
  keys: Map<string, string>,
  makeKey: () => string,
): Promise<unknown> {
  const r = computerUseCheckRequest(id);
  if (!keys.has(id)) keys.set(id, makeKey());
  const answer = await api.call(r.method, r.path, { body: r.body, key: keys.get(id) });
  keys.delete(id);
  return answer;
}
