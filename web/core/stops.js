// The words and buttons of an owner stop, for web and mobile alike (ARCHITECTURE 4.10): one primary action, at most
// two more, and, for a recovery stop that names a default (`recovery_ladders`), what Kordlet does by itself and when
// if nobody answers. The stop record is the controller's (`GET /api/v2/stops`, `kordlet_types::api::stops::OwnerStop`);
// every button acts through `POST /api/v2/stops/<id>/act` with the action's id (`default` takes the default at once).

/**
 * One button of a stop.
 * @typedef {{id: string, label: string, primary: boolean}} StopButton
 */

/**
 * What a stop's default does and when.
 * @typedef {{remedy: string, label: string, atUs: number, due: boolean, text: string}} StopDefaultView
 */

/** A stop has at most two buttons besides its primary one. */
export const MAX_SECONDARY = 2;

/**
 * How long until `atMs` from `nowMs`, in the few words a row shows: "in under a minute", "in 42 min", "in 2 h 5 min",
 * "in 3 days". A time that has come is `null`.
 * @param {number} atMs @param {number} nowMs
 * @returns {string | null}
 */
export function untilWords(atMs, nowMs) {
  const ms = atMs - nowMs;
  if (!Number.isFinite(ms) || ms <= 0) return null;
  if (ms < 60_000) return "in under a minute";
  const min = Math.ceil(ms / 60_000);
  if (min < 60) return `in ${min} min`;
  const h = Math.floor(min / 60);
  const rest = min % 60;
  if (h < 48) return rest ? `in ${h} h ${rest} min` : `in ${h} h`;
  return `in ${Math.round(h / 24)} days`;
}

/**
 * The default of a stop, as the owner reads it: "Retry with a repair in 42 min", or "... shortly" once it is due
 * (the controller takes it on its next sweep). `null` for a stop that names none, or one whose default is malformed.
 * @param {any} stop @param {number} nowMs
 * @returns {StopDefaultView | null}
 */
export function stopDefault(stop, nowMs) {
  const d = stop?.default;
  if (!d || typeof d !== "object") return null;
  const label = typeof d.label === "string" ? d.label.trim() : "";
  const atUs = typeof d.at_us === "number" && Number.isFinite(d.at_us) ? d.at_us : null;
  if (!label || atUs === null) return null;
  const until = untilWords(atUs / 1000, nowMs);
  return {
    remedy: typeof d.remedy === "string" ? d.remedy : "",
    label,
    atUs,
    due: until === null,
    text: `${label} ${until ?? "shortly"}`,
  };
}

/**
 * The line a stop row shows under its cause when the stop names a default, or `null`.
 * @param {any} stop @param {number} nowMs
 */
export function defaultLine(stop, nowMs) {
  const d = stopDefault(stop, nowMs);
  return d ? `If nobody answers: ${d.text}.` : null;
}

/**
 * A stop's buttons, primary first: the primary action (for a stop with a default, "<default> now"), then at most two
 * secondary ones (Retry and Cancel), each once. A stop without a usable primary action has no buttons.
 * @param {any} stop
 * @returns {StopButton[]}
 */
export function stopButtons(stop) {
  const primary = stop?.primary;
  if (!primary || typeof primary.id !== "string" || !primary.id) return [];
  /** @type {StopButton[]} */
  const out = [{ id: primary.id, label: typeof primary.label === "string" && primary.label ? primary.label : "Act", primary: true }];
  for (const a of Array.isArray(stop.secondary) ? stop.secondary : []) {
    if (out.length > MAX_SECONDARY) break;
    if (!a || typeof a.id !== "string" || !a.id || out.some((b) => b.id === a.id)) continue;
    out.push({ id: a.id, label: typeof a.label === "string" && a.label ? a.label : a.id, primary: false });
  }
  return out;
}

/**
 * The body of `POST /api/v2/stops/<id>/act` for one button (`kordlet_types::api::stops::ActBody`).
 * @param {StopButton} button
 */
export function actBody(button) {
  return { action: button.id };
}

/** The path a stop's buttons post to. @param {string} stopId */
export function actPath(stopId) {
  return `/api/v2/stops/${encodeURIComponent(stopId)}/act`;
}

// ------------------------------------------------------------------------------------------------ the daily digest
// The owner stops nobody answered past their two pushed reminders (`GET /api/v2/stops/digest`, owner only). Once a day
// one push says how many there are; it has no kind, so the phone opens its inbox, which lists them first under
// `DIGEST_TITLE` with how long each has been open, its default if any and its buttons, and says when the last digest
// went. Each digest entry names its stop by `wait_id`, the id the stop's buttons post to.

/** The heading of the inbox section that lists the digest's stops. */
export const DIGEST_TITLE = "Still waiting after reminders";

/**
 * A length of time in the few words a row shows: "under a minute", "42 min", "5 h", "3 days". `null` for a value
 * that is not a number of seconds.
 * @param {unknown} seconds
 * @returns {string | null}
 */
export function durationWords(seconds) {
  if (typeof seconds !== "number" || !Number.isFinite(seconds) || seconds < 0) return null;
  if (seconds < 60) return "under a minute";
  const min = Math.floor(seconds / 60);
  if (min < 60) return `${min} min`;
  const h = Math.floor(min / 60);
  if (h < 48) return `${h} h`;
  return `${Math.floor(h / 24)} days`;
}

/**
 * One stop of the digest, as the inbox shows it.
 * @typedef {{id: string, runId: string | null, title: string, why: string, facts: string, next: string | null,
 *   buttons: StopButton[]}} DigestStopView
 */

/**
 * What a digest row says about its stop: how long it has been open, how many reminders went and what it holds up,
 * "Open for 3 days · 4 reminders sent · Holds up this card". Parts the entry does not know are left out.
 * @param {any} entry
 */
export function digestFacts(entry) {
  const parts = [];
  const open = durationWords(entry?.open_for_s);
  if (open) parts.push(`Open for ${open}`);
  const n = entry?.reminders;
  if (typeof n === "number" && Number.isInteger(n) && n > 0) parts.push(n === 1 ? "1 reminder sent" : `${n} reminders sent`);
  const blocks = typeof entry?.blocks === "string" ? entry.blocks.trim() : "";
  if (blocks) parts.push(`Holds up ${blocks.charAt(0).toLowerCase()}${blocks.slice(1)}`);
  return parts.join(" · ");
}

/**
 * The digest's stops, oldest first as the controller lists them, each merged with the same stop of the `/api/v2/stops`
 * answer (`stops`, may be null) for what the digest leaves out (its reason and its other buttons). An entry without a
 * wait id or a usable primary action is left out, and each stop is listed once.
 * @param {any} digest @param {any} stops @param {number} nowMs
 * @returns {DigestStopView[]}
 */
export function digestStops(digest, stops, nowMs) {
  /** @type {Map<string, any>} */
  const owner = new Map();
  for (const s of Array.isArray(stops?.owner_stops) ? stops.owner_stops : []) {
    if (s && typeof s.id === "string") owner.set(s.id, s);
  }
  // How long a stop has been open was counted when the digest was read (`generated_at`); it grows from there.
  const read = typeof digest?.generated_at === "string" ? Date.parse(digest.generated_at) : NaN;
  const since = Number.isFinite(read) ? Math.max(0, Math.floor((nowMs - read) / 1000)) : 0;
  /** @type {DigestStopView[]} */
  const out = [];
  for (const entry of Array.isArray(digest?.stops) ? digest.stops : []) {
    const id = typeof entry?.wait_id === "string" ? entry.wait_id : "";
    if (!id || out.some((x) => x.id === id)) continue;
    const listed = owner.get(id);
    const stop = { ...(listed ?? {}), ...entry, id, secondary: listed?.secondary ?? [] };
    if (!stop.default && listed?.default) stop.default = listed.default;
    const buttons = stopButtons(stop);
    if (!buttons.length) continue;
    out.push({
      id,
      runId: typeof stop.run_id === "string" ? stop.run_id : null,
      title: typeof stop.headline === "string" && stop.headline ? stop.headline : "A run is waiting for you",
      why: typeof listed?.because === "string" ? listed.because : "",
      facts: digestFacts(
        typeof entry.open_for_s === "number" ? { ...entry, open_for_s: entry.open_for_s + since } : entry,
      ),
      next: defaultLine(stop, nowMs),
      buttons,
    });
  }
  return out;
}

/**
 * When the last digest went, as the section says it: "The last digest went 2 h ago, with 3 stops.", or "No digest
 * has gone yet.". A time ahead of this device's clock reads as "just now"; a last digest without a time as "A digest
 * went earlier.".
 * @param {any} digest @param {number} nowMs
 */
export function lastDigestLine(digest, nowMs) {
  const last = digest?.last;
  if (!last || typeof last !== "object") return "No digest has gone yet.";
  let sentMs = typeof last.sent_us === "number" && Number.isFinite(last.sent_us) ? last.sent_us / 1000 : NaN;
  if (!Number.isFinite(sentMs) && typeof last.sent_at === "string") sentMs = Date.parse(last.sent_at);
  const ago = Number.isFinite(sentMs) ? durationWords(Math.max(0, nowMs - sentMs) / 1000) : null;
  const listed = Array.isArray(last.stops) ? last.stops.length : null;
  const count = listed === null ? "" : listed === 1 ? ", with 1 stop" : `, with ${listed} stops`;
  if (ago === null) return `A digest went earlier${count}.`;
  return `The last digest went ${ago === "under a minute" ? "just now" : `${ago} ago`}${count}.`;
}

/**
 * The digest section of the inbox, or `null` when the digest could not be read (an older controller, or a caller who
 * is not the owner): its title, its stops and when the last digest went.
 * @param {any} digest @param {any} stops @param {number} nowMs
 * @returns {{title: string, stops: DigestStopView[], last: string} | null}
 */
export function digestSection(digest, stops, nowMs) {
  if (!digest || typeof digest !== "object" || !Array.isArray(digest.stops)) return null;
  return { title: DIGEST_TITLE, stops: digestStops(digest, stops, nowMs), last: lastDigestLine(digest, nowMs) };
}
