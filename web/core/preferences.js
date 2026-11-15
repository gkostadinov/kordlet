// The owner's preferences waiting for a confirm (BUILD_PLAN P6-03), in words shared by web and mobile: rules the
// owner set in their own messages, found by consolidation, each with the verbatim quote and where it came from
// (`GET /api/v2/memory/preferences`). Only a tap on Confirm makes one a rule (`POST .../<id>/confirm`).

/**
 * One preference as the route answers it.
 * @typedef {{id: string, scope: string, quote: string, source: string, status: string, fact_id?: string | null, at_us: number}} Preference
 */

/** The heading both clients show over the list. */
export const PREFERENCES_TITLE = "Rules you said, waiting for your OK";

/**
 * The preferences still waiting for a confirm, from the route's answer. Anything malformed is left out.
 * @param {unknown} answer
 * @returns {Preference[]}
 */
export function pendingPreferences(answer) {
  const items = /** @type {{items?: unknown}} */ (answer ?? {}).items;
  if (!Array.isArray(items)) return [];
  return items.filter(
    (/** @type {any} */ p) =>
      p && typeof p.id === "string" && p.id && typeof p.quote === "string" && p.quote.trim() && (p.status ?? "unconfirmed") === "unconfirmed",
  );
}

/**
 * Where a preference came from, in words. The locator stays secondary: a message, a note file, or as it is.
 * @param {string} source
 */
export function sourceText(source) {
  const s = String(source ?? "");
  if (s.startsWith("message:")) return "From one of your messages";
  if (s.startsWith("file:")) {
    const name = s.slice(5).split("@")[0].split("/").pop();
    return name ? `From your note ${name}` : "From one of your notes";
  }
  return s ? `From ${s}` : "Source not recorded";
}

/**
 * Where a preference would apply, in words.
 * @param {string} scope
 */
export function scopeText(scope) {
  const s = String(scope ?? "");
  if (s === "global") return "Applies everywhere";
  const [kind, ...rest] = s.split(":");
  const id = rest.join(":");
  const what = { project: "project", machine: "machine", target: "target", task: "task" }[kind];
  return what && id ? `Applies to ${what} ${id}` : `Applies to ${s || "an unknown scope"}`;
}

/**
 * The words of one preference: the quote leads, then where it came from and where it applies.
 * @param {Preference} p
 * @param {(us: number) => string} [when] the date in the reader's words
 */
export function preferenceWords(p, when) {
  const at = Number.isFinite(p.at_us) && p.at_us > 0 && when ? when(p.at_us) : "";
  return {
    quote: p.quote.trim(),
    source: [sourceText(p.source), at].filter(Boolean).join(", "),
    scope: scopeText(p.scope),
  };
}

/**
 * The words of a failed confirm, and whether it can never succeed (the preference expired).
 * @param {unknown} e
 * @returns {{text: string, expired: boolean}}
 */
export function confirmFailure(e) {
  if (/** @type {{code?: unknown}} */ (e ?? {}).code === "preference_expired") {
    return { text: "This rule expired before you confirmed it. It can no longer be confirmed.", expired: true };
  }
  return { text: e instanceof Error ? e.message : String(e), expired: false };
}
