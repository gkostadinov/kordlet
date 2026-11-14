// The domain model the screens share: lanes, statuses and the words that tell the owner what a card needs.
// One place for this copy, for web and mobile alike (v1 kept two copies, static/hub/model.js:235-290).

/** @typedef {import("./types").CardView} CardView */
/** @typedef {import("./types").StepView} StepView */

/** The board's lanes, in order. */
export const LANES = /** @type {const} */ (["backlog", "plan", "implement", "test", "review", "done"]);

/** @type {Record<string, string>} */
const LANE_NAMES = {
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

/** @param {StepView} step */
export function stepLabel(step) {
  const stage = laneName(step.stage);
  const attempt = step.attempt > 1 ? ` (attempt ${step.attempt})` : "";
  return `${stage}${attempt}: ${step.status}`;
}
