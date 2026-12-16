// A machine's screen, shared by web and mobile (SCREEN-GUARD-01). `GET /api/v2/machines` answers each machine's
// `screen`: whether a card may use its display now (`free`), a card uses it (`in_use`), the owner is at it
// (`owner_active`), it is locked, the owner lent it (`lent`) or nobody can tell (`unknown`). The owner lends the screen
// for an hour, until a time or until taken back, and takes it back, over `POST /api/v2/machines/<id>/screen` with an
// `Idempotency-Key`. A locked screen is never used, lent or not. An older controller answers no `screen`, and then
// nothing about the screen is shown and no action is offered.

/** The words of each state the controller answers; `in_use` and `lent` add the card or the end of the lend. */
export const SCREEN_LABELS = Object.freeze({
  free: "Free",
  owner_active: "Owner active",
  locked: "Locked",
  unknown: "Unknown",
});

/** The ways to lend a screen, as the controls offer them, with their words. */
export const LEND_CHOICES = Object.freeze([
  { value: "hour", label: "For 1 hour" },
  { value: "time", label: "Until a time you pick" },
  { value: "taken_back", label: "Until taken back" },
]);

/** The hint beside the lend controls. */
export const LOCKED_HINT = "A locked screen is never used.";

/** How long "For 1 hour" lends, and the furthest end the controller takes, in seconds. */
export const HOUR_S = 3600;
export const MAX_LEND_S = 7 * 86400;

/** The idle threshold the controller applies when the owner set none, and the bounds it takes, in seconds. */
export const DEFAULT_IDLE_THRESHOLD_S = 600;
export const MIN_IDLE_THRESHOLD_S = 60;
export const MAX_IDLE_THRESHOLD_S = 86400;

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/** Two digits. @param {number} n */
const two = (n) => String(n).padStart(2, "0");

/**
 * A wall time in seconds as the owner reads it, in local time: `14:30` today, else `Dec 16, 14:30`.
 * @param {number} secs @param {number} [nowMs]
 */
export function clockText(secs, nowMs = Date.now()) {
  const at = new Date(secs * 1000);
  const now = new Date(nowMs);
  const time = `${two(at.getHours())}:${two(at.getMinutes())}`;
  const today = at.getFullYear() === now.getFullYear() && at.getMonth() === now.getMonth() && at.getDate() === now.getDate();
  return today ? time : `${MONTHS[at.getMonth()]} ${at.getDate()}, ${time}`;
}

/**
 * The lend of a screen in words, or null when it is not lent.
 * @param {any} screen @param {number} [nowMs]
 */
export function lentText(screen, nowMs = Date.now()) {
  if (!screen || screen.lent !== true) return null;
  const until = screen.lent_until;
  return typeof until === "number" && Number.isFinite(until) ? `Lent until ${clockText(until, nowMs)}` : "Lent until taken back";
}

/**
 * A screen's state in the board's words: `Free`, `In use by <card>`, `Owner active`, `Locked`, `Lent until <time>`
 * (`Lent until taken back`) or `Unknown`.
 * @param {any} screen @param {number} [nowMs]
 */
export function screenLabel(screen, nowMs = Date.now()) {
  const state = screen?.state;
  if (state === "in_use") {
    const card = screen.card ?? {};
    const title = [card.title, card.run_id, card.job_id].find((t) => typeof t === "string" && t.trim());
    return `In use by ${title ? title.trim() : "a card"}`;
  }
  if (state === "lent") return lentText(screen, nowMs) ?? "Lent until taken back";
  return SCREEN_LABELS[/** @type {keyof typeof SCREEN_LABELS} */ (state)] ?? SCREEN_LABELS.unknown;
}

/** A duration in seconds as `10 min`, `1 h` or `90 s`. @param {number} s */
function durationText(s) {
  if (s % 3600 === 0) return `${s / 3600} h`;
  if (s % 60 === 0) return `${s / 60} min`;
  return `${s} s`;
}

/** When a card may use the screen without a lend, e.g. `Used after 10 min idle`. @param {any} screen */
export function idleText(screen) {
  const s = Number(screen?.idle_threshold_s);
  return Number.isInteger(s) && s > 0 ? `Used after ${durationText(s)} idle` : null;
}

/**
 * What the board shows of a machine's screen, or null when the controller answers none (an older one): the state,
 * its label, the lend when the label does not already say it (a card using a lent screen, a locked lent screen), the
 * locked hint, the idle threshold, and whether the screen can be taken back.
 * @param {any} m @param {number} [nowMs]
 */
export function screenStatus(m, nowMs = Date.now()) {
  const screen = m?.screen;
  if (!screen || typeof screen !== "object") return null;
  const known = ["free", "in_use", "owner_active", "locked", "lent"];
  const state = known.includes(screen.state) ? String(screen.state) : "unknown";
  const lent = screen.lent === true || state === "lent";
  return {
    state,
    label: screenLabel(screen, nowMs),
    lend: lent && state !== "lent" ? lentText({ ...screen, lent: true }, nowMs) : null,
    hint: state === "locked" ? LOCKED_HINT : null,
    idle: idleText(screen),
    lent,
  };
}

/**
 * A change of a machine's screen, as the controls ask for it.
 * @typedef {{action: "lend", choice: "hour" | "taken_back"}
 *   | {action: "lend", choice: "time", until: number}
 *   | {action: "take_back"}
 *   | {action: "idle_threshold", seconds: number | null}} ScreenChange
 */

/** The route that changes a machine's screen. @param {string} id */
export function screenPath(id) {
  return `/api/v2/machines/${encodeURIComponent(id)}/screen`;
}

/**
 * The body of a change, checked as the controller checks it: a lend ends in the future and at most 7 days ahead, an
 * idle threshold is whole seconds from 60 to 86400 (null for the default). Anything else is refused here.
 * @param {ScreenChange} change @param {number} nowS the wall time now, in seconds
 * @returns {{action: string, until?: number | null, seconds?: number | null}}
 */
export function screenBody(change, nowS) {
  const action = change?.action;
  if (action === "take_back") return { action: "take_back" };
  if (action === "idle_threshold") {
    const seconds = change.seconds;
    if (seconds === null) return { action: "idle_threshold", seconds: null };
    if (!Number.isInteger(seconds) || seconds < MIN_IDLE_THRESHOLD_S || seconds > MAX_IDLE_THRESHOLD_S) {
      throw new Error("Choose an idle time from 1 minute to 24 hours.");
    }
    return { action: "idle_threshold", seconds };
  }
  if (action === "lend") {
    const choice = change.choice;
    if (choice === "taken_back") return { action: "lend", until: null };
    if (choice === "hour") return { action: "lend", until: Math.floor(nowS) + HOUR_S };
    if (choice === "time") {
      const until = /** @type {any} */ (change).until;
      if (typeof until !== "number" || !Number.isFinite(until)) throw new Error("Pick the time the lend ends.");
      if (until <= nowS) throw new Error("Pick a time in the future.");
      if (until > nowS + MAX_LEND_S) throw new Error("Pick a time within the next 7 days.");
      return { action: "lend", until: Math.floor(until) };
    }
    throw new Error(`Unknown way to lend a screen: ${choice}`);
  }
  throw new Error(`Unknown screen action: ${action}`);
}

/**
 * The request that changes a machine's screen.
 * @param {string} id @param {ScreenChange} change @param {number} nowS
 */
export function screenRequest(id, change, nowS) {
  return { method: "POST", path: screenPath(id), body: screenBody(change, nowS) };
}

/**
 * Whether a screen as the controller answers it shows a change done.
 * @param {{action: string, until?: number | null, seconds?: number | null}} body @param {any} screen
 */
export function showsDone(body, screen) {
  if (!screen || typeof screen !== "object") return false;
  if (body.action === "take_back") return screen.lent === false;
  if (body.action === "lend") {
    if (screen.lent !== true) return false;
    const until = screen.lent_until ?? null;
    return body.until === null ? until === null : typeof until === "number" && Math.abs(until - Number(body.until)) < 1;
  }
  if (body.action === "idle_threshold") return screen.idle_threshold_s === (body.seconds ?? DEFAULT_IDLE_THRESHOLD_S);
  return false;
}

/**
 * The time a `<input type="datetime-local">` holds (`2026-12-15T14:30`, local time), in wall seconds; NaN when empty
 * or not a time.
 * @param {string} value
 */
export function pickedTime(value) {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})$/.exec(String(value ?? "").trim());
  if (!m) return Number.NaN;
  const [y, mo, d, h, mi] = m.slice(1).map(Number);
  const at = new Date(y, mo - 1, d, h, mi, 0, 0);
  return at.getMonth() === mo - 1 && at.getDate() === d ? at.getTime() / 1000 : Number.NaN;
}

/** A local time as a `datetime-local` value, for the input's bounds. @param {number} ms */
export function localInputValue(ms) {
  const at = new Date(ms);
  return `${at.getFullYear()}-${two(at.getMonth() + 1)}-${two(at.getDate())}T${two(at.getHours())}:${two(at.getMinutes())}`;
}

/**
 * The next time a 24-hour clock time (`18:00`, `7:5`) comes, in wall seconds: today when it is still ahead, else
 * tomorrow; NaN when the text is not a time.
 * @param {string} text @param {number} [nowMs]
 */
export function nextClockTime(text, nowMs = Date.now()) {
  const m = /^(\d{1,2})[:.](\d{1,2})$/.exec(String(text ?? "").trim());
  if (!m) return Number.NaN;
  const h = Number(m[1]);
  const mi = Number(m[2]);
  if (h > 23 || mi > 59) return Number.NaN;
  const now = new Date(nowMs);
  const at = new Date(now.getFullYear(), now.getMonth(), now.getDate(), h, mi, 0, 0);
  if (at.getTime() <= nowMs) at.setDate(at.getDate() + 1);
  return at.getTime() / 1000;
}

/** A refusal the controller made for good (a 4xx but a timeout or rate limit): its key is not reused. @param {unknown} e */
function refused(e) {
  const status = e && typeof e === "object" && "status" in e ? Number(e.status) : 0;
  return status >= 400 && status < 500 && status !== 408 && status !== 429;
}

/**
 * Sends screen changes so that trying again repeats the same request: the key and body of a change are kept until the
 * controller confirms it, refuses it for good, or a read shows it done; a second tap while one is in flight waits for
 * the same request; an answer that does not show the change done is refused rather than trusted. A kept lend whose
 * end has passed is dropped, so trying again sends a new one.
 * @param {(method: string, path: string, o: {body: unknown, key: string}) => Promise<any>} call
 * @param {() => string} newKey
 * @param {() => number} [nowMs]
 */
export function createScreenSender(call, newKey, nowMs = () => Date.now()) {
  /** @type {Map<string, {id: string, key: string, request: ReturnType<typeof screenRequest>, pending?: Promise<any>}>} */
  const entries = new Map();
  /** @param {string} id @param {ScreenChange} change */
  const signature = (id, change) =>
    JSON.stringify([
      id,
      change?.action,
      change?.action === "lend" ? change.choice : null,
      change?.action === "lend" && change.choice === "time" ? change.until : null,
      change?.action === "idle_threshold" ? change.seconds : null,
    ]);
  return {
    /** A machine read from the controller retires the key of a change it shows done. @param {any} m */
    observe(m) {
      const id = m?.id === undefined || m?.id === null ? "" : String(m.id);
      if (!id || !m.screen) return;
      for (const [sig, e] of entries) {
        if (e.id === id && !e.pending && showsDone(e.request.body, m.screen)) entries.delete(sig);
      }
    },
    /** How many changes wait for a confirmation (for tests and the UI). */
    get unconfirmed() {
      return entries.size;
    },
    /**
     * @param {string} id @param {ScreenChange} change
     * @returns {Promise<any>} the screen as the controller left it
     */
    request(id, change) {
      const sig = signature(id, change);
      const nowS = nowMs() / 1000;
      let entry = entries.get(sig);
      if (entry?.pending) return entry.pending;
      const until = entry?.request.body.until;
      if (entry && typeof until === "number" && until <= nowS) {
        entries.delete(sig);
        entry = undefined;
      }
      if (!entry) {
        let request;
        try {
          request = screenRequest(id, change, nowS);
        } catch (e) {
          return Promise.reject(e);
        }
        entry = { id, key: newKey(), request };
        entries.set(sig, entry);
      }
      const saved = entry;
      const promise = Promise.resolve()
        .then(() => call(saved.request.method, saved.request.path, { body: saved.request.body, key: saved.key }))
        .then(
          (answer) => {
            if (answer?.ok !== true || String(answer.worker_id) !== id || !showsDone(saved.request.body, answer.screen)) {
              throw new Error("The controller has not confirmed this change. Refresh before trying again.");
            }
            entries.delete(sig);
            return answer.screen;
          },
          (e) => {
            if (refused(e)) entries.delete(sig);
            throw e;
          },
        )
        .finally(() => {
          saved.pending = undefined;
        });
      saved.pending = promise;
      return promise;
    },
  };
}
