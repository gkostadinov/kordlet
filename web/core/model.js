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

/**
 * `WorkflowTemplates`: the lanes of each workflow template other than `code-change`, in order, as `templates/*.toml`
 * declares them without their `inbox` (a card waits in Backlog). A card on a template moves through these lanes on its
 * verified receipts. `model.test.js` checks this table against the template files.
 * @type {Record<string, string[]>}
 */
export const TEMPLATE_LANES = {
  experiment: ["design", "build", "run", "analyse", "done"],
  "ops-change": ["observe", "plan", "approve", "apply", "verify", "done"],
  "qa-visual": ["build", "capture", "review", "accept", "done"],
  research: ["gather", "analyse", "accept", "done"],
};

/** @type {Record<string, string>} */
const TEMPLATE_NAMES = {
  experiment: "Experiment",
  "ops-change": "Operations change",
  "qa-visual": "Visual QA",
  research: "Research",
};

/** @type {Record<string, string>} */
const LANE_NAMES = {
  held: "Held: possible duplicate",
  backlog: "Backlog",
  plan: "Plan",
  implement: "Implement",
  test: "Test",
  review: "Review",
  done: "Done",
  deploy: "Deploy",
  design: "Design",
  build: "Build",
  run: "Run",
  analyse: "Analyse",
  observe: "Observe",
  approve: "Approve",
  apply: "Apply",
  verify: "Verify",
  capture: "Capture",
  accept: "Accept",
  gather: "Gather",
};

/** @param {string} lane */
export function laneName(lane) {
  return LANE_NAMES[lane] ?? lane;
}

/** The workflow template whose lanes a card moves through; `null` for v1's lanes (`code-change`). @param {CardView} card */
export function cardTemplate(card) {
  return card.template && card.template !== "code-change" ? card.template : null;
}

/**
 * The rows of the board: v1's lanes first, then one row for each workflow template that has cards, with Backlog and the
 * template's lanes. A lane a card names that its row does not know is added before Done, so every card is on the board
 * in exactly one lane, whatever its template.
 * @param {CardView[]} cards
 * @returns {{template: string | null, label: string, lanes: string[]}[]}
 */
export function boardRows(cards) {
  /** @type {Map<string | null, string[]>} */
  const rows = new Map([[null, [...BOARD_LANES]]]);
  const templates = [...new Set(cards.map(cardTemplate).filter((t) => t !== null))].sort();
  for (const t of templates) rows.set(t, ["backlog", ...(TEMPLATE_LANES[t] ?? ["done"])]);
  for (const card of cards) {
    const lanes = /** @type {string[]} */ (rows.get(cardTemplate(card)));
    if (!lanes.includes(card.lane)) {
      const done = lanes.indexOf("done");
      lanes.splice(done < 0 ? lanes.length : done, 0, card.lane);
    }
  }
  return [...rows].map(([template, lanes]) => ({
    template,
    label: template === null ? "Code changes" : (TEMPLATE_NAMES[template] ?? template),
    lanes,
  }));
}

/**
 * The cards of one lane of one board row, most recently changed first.
 * @param {CardView[]} cards @param {string | null} template @param {string} lane
 */
export function laneCards(cards, template, lane) {
  return cards
    .filter((c) => c.lane === lane && cardTemplate(c) === template)
    .sort((a, b) => (a.updated_at < b.updated_at ? 1 : a.updated_at > b.updated_at ? -1 : 0));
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

/**
 * The model and reasoning effort a step ran with ("sonnet medium"), marked "auto" when the router chose them below
 * the owner's profile; empty when its profile named neither.
 * @param {{ model?: string | null, reasoning_effort?: string | null, auto_profile?: boolean | null }} step
 */
export function profileLabel(step) {
  const model = typeof step.model === "string" ? step.model.replace(/^claude-/, "") : "";
  const effort = typeof step.reasoning_effort === "string" ? step.reasoning_effort : "";
  const text = [model, effort].filter(Boolean).join(" ");
  return text && step.auto_profile ? `${text} (auto)` : text;
}
