// The domain model the screens share: lanes, statuses and the words that tell the owner what a card needs.
// One place for this copy, for web and mobile alike (v1 kept two copies, static/hub/model.js:235-290).

/** @typedef {import("./types").CardView} CardView */
/** @typedef {import("./types").StepView} StepView */

/** The board's lanes, in order. */
export const LANES = /** @type {const} */ (["backlog", "plan", "implement", "test", "review", "done"]);

/**
 * The board's lanes with the held lane first: a card held as a likely duplicate (`PlanDedupe`) waits there for the
 * owner, who starts it anyway by moving it to Plan, or deletes it. The board shows the lane only while it holds a card.
 */
export const BOARD_LANES = /** @type {const} */ (["held", ...LANES]);

/** @type {Record<string, string>} */
const LANE_NAMES = {
  held: "Held: possible duplicate",
  backlog: "Backlog",
  plan: "Plan",
  implement: "Implement",
  test: "Test",
  review: "Review",
  done: "Done",
};

/** @param {string} lane */
export function laneName(lane) {
  return LANE_NAMES[lane] ?? lane;
}

/** Run statuses that need the owner. */
const NEEDS_YOU = new Set(["blocked", "awaiting_approval", "brainstorm_ready"]);
/** Run statuses that are over. */
const OVER = new Set(["completed", "failed", "cancelled"]);

/**
 * Where a card stands, in the few words a card face shows, and whether it needs the owner.
 * @param {CardView} card
 * @returns {{tone: "idle" | "working" | "needs-you" | "done" | "failed", text: string}}
 */
export function cardState(card) {
  const status = card.run_status ?? null;
  if (!status) {
    return card.lane === "done" ? { tone: "done", text: "Done" } : { tone: "idle", text: "Not started" };
  }
  if (NEEDS_YOU.has(status)) return { tone: "needs-you", text: status === "blocked" ? "Needs you" : "Waiting for you" };
  if (status === "failed") return { tone: "failed", text: "Failed" };
  if (status === "cancelled") return { tone: "idle", text: "Cancelled" };
  if (OVER.has(status)) return { tone: "done", text: "Done" };
  return { tone: "working", text: "Working" };
}

/** @param {CardView[]} cards */
export function needsYou(cards) {
  return cards.filter((c) => cardState(c).tone === "needs-you");
}

/**
 * The step a card's run is on now: the running one, else the latest.
 * @param {StepView[]} steps
 */
export function currentStep(steps) {
  const running = steps.filter((s) => s.status === "running");
  if (running.length) return running[running.length - 1];
  return steps.length ? steps[steps.length - 1] : null;
}

/**
 * What a held card's duplicate check found, in the words a card face shows: the cards it overlaps (how close the titles
 * are, and the files they share), what was searched, and the head it was checked at. `null` for a card not held.
 * @param {CardView} card
 * @returns {{overlaps: string[], searched: string[], head: string} | null}
 */
export function heldEvidence(card) {
  if (card.lane !== "held") return null;
  /** @type {any} */
  const record = card.dedupe ?? {};
  const overlaps = Array.isArray(record.overlaps) ? record.overlaps : [];
  const searched = Array.isArray(record.searched) ? record.searched : [];
  return {
    overlaps: overlaps.map((/** @type {any} */ o) => {
      const same = Math.round(Number(o.title_similarity ?? 0) * 100);
      const files = Array.isArray(o.shared_files) && o.shared_files.length ? `, shares ${o.shared_files.join(", ")}` : "";
      return `${String(o.card_id ?? "?")} (${same}% same title${files})`;
    }),
    searched: searched.map(String),
    head: typeof record.checked_head === "string" && record.checked_head ? record.checked_head.slice(0, 12) : "unknown",
  };
}

/** @param {StepView} step */
export function stepLabel(step) {
  const stage = laneName(step.stage);
  const attempt = step.attempt > 1 ? ` (attempt ${step.attempt})` : "";
  return `${stage}${attempt}: ${step.status}`;
}
