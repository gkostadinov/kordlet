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
