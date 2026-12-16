// What each agent on a machine can do on the screen (COMPUTER-USE-01), in words shared by web and mobile: Desktop,
// Browser only, or Not available with why, when it was last checked, and the owner's Check again request
// (`GET /api/v2/machines` carries `computer_use` and `computer_use_check`; `POST /api/v2/machines/<id>/computer-use-check`).
// Anything missing or unknown reads as Not available: the screen never claims more than the controller said.

/**
 * @typedef {"desktop" | "browser" | "none"} Level
 * @typedef {{harness: string, level: Level, label: string, reason: string | null, verifiedAt: number | null, checkedAt: number | null}} Row
 */

/** The words of each level. */
export const LEVEL_LABELS = /** @type {const} */ ({ desktop: "Desktop", browser: "Browser only", none: "Not available" });

/** What a level without a stated reason says. */
export const NOT_CHECKED = "Not checked yet";

/** @param {unknown} v @returns {number | null} */
function seconds(v) {
  return typeof v === "number" && Number.isFinite(v) && v > 0 ? v : null;
}

/** @param {unknown} v */
function text(v) {
  return typeof v === "string" && v.trim() ? v.trim() : null;
}

/**
 * One agent's entry, read defensively: a missing or unknown level, or an entry that is not an object, is Not available.
 * @param {string} harness @param {unknown} entry
 * @returns {Row}
 */
export function computerUseRow(harness, entry) {
  const e = entry && typeof entry === "object" && !Array.isArray(entry) ? /** @type {Record<string, unknown>} */ (entry) : {};
  const level = /** @type {Level} */ (e.level === "desktop" || e.level === "browser" ? e.level : "none");
  const said = text(e.reason);
  return {
    harness,
    level,
    label: LEVEL_LABELS[level],
    // Desktop needs no reason; Browser only may say why it is not Desktop; Not available always says why.
    reason: level === "desktop" ? null : said ?? (level === "none" ? NOT_CHECKED : null),
    verifiedAt: seconds(e.verified_at),
    checkedAt: seconds(e.checked_at),
  };
}

/**
 * The rows of a machine: one per agent in `computer_use`, then any other agent the machine advertises, which reads
 * as Not available because nothing was said about it.
 * @param {any} m
 * @returns {Row[]}
 */
export function computerUseRows(m) {
  const cu = m && typeof m.computer_use === "object" && m.computer_use && !Array.isArray(m.computer_use) ? m.computer_use : {};
  const names = new Set(Object.keys(cu));
  const advertised = [...(Array.isArray(m?.harnesses) ? m.harnesses : []), ...Object.keys(m?.permission_modes ?? {})];
  for (const h of advertised) if (typeof h === "string" && h) names.add(h);
  return [...names].sort().map((h) => computerUseRow(h, cu[h]));
}

/**
 * "Checked 5 min ago", or "Not checked yet" when there is no time.
 * @param {number | null} checkedAt unix seconds @param {number} [now] unix seconds
 */
export function checkedText(checkedAt, now = Date.now() / 1000) {
  if (checkedAt === null) return NOT_CHECKED;
  const s = Math.max(0, now - checkedAt);
  if (s < 60) return "Checked just now";
  if (s < 3600) return `Checked ${Math.floor(s / 60)} min ago`;
  if (s < 172800) return `Checked ${Math.floor(s / 3600)} h ago`;
  return `Checked ${Math.floor(s / 86400)} days ago`;
}

/** Whether a Check again is already waiting for the worker. @param {any} m */
export function checkPending(m) {
  return m?.computer_use_check?.pending === true;
}

/** The label of the Check again control: it says when the request is in flight or waiting. @param {any} m @param {boolean} [sending] */
export function checkButtonText(m, sending = false) {
  return sending || checkPending(m) ? "Check requested" : "Check again";
}

/** The accessible name of the control. @param {any} m */
export function checkAria(m) {
  return `Check computer use again on ${m?.machine ?? m?.id}`;
}

/**
 * The request that asks a machine's worker to check its computer use again (owner only; a mutation, sent with an
 * Idempotency-Key like the run-mode request).
 * @param {string} id
 */
export function computerUseCheckRequest(id) {
  return { method: /** @type {"POST"} */ ("POST"), path: `/api/v2/machines/${encodeURIComponent(id)}/computer-use-check`, body: {} };
}
