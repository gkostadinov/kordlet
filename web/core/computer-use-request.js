// What a card asks of the screen (COMPUTER-USE-REQUEST-01), in words and requests shared by web and mobile.
//
// A card asks for computer use at a level (None, Browser or Desktop), with the macOS apps (Desktop only) and the sites
// (Browser and Desktop) its sessions may use. The owner sets it on the card (`POST /api/v2/cards/<id>/computer-use`,
// in force at once); anyone else's request waits for the owner's approval (`computer_use_request`). A step goes only
// to a machine and agent whose checked level covers it, and starts only once every listed app is settled on that
// machine: allowed there by the owner (`POST /api/v2/machines/<id>/apps`), or approved for the card by the owner
// (`computer_use_app`, decided over `POST /api/v2/machines/<id>/apps/decide`). Inside a session an app or site the
// card did not list is declined and noted on the card, so the owner can add it.
//
// The validation mirrors the controller's (`kordlet_types::link::ComputerUseRequest::parse`, `valid_app`,
// `normalize_site`) with the same sentences, so the owner reads the error before anything is sent; the controller
// still decides. Everything the controller answers is read defensively: what is missing or malformed is left out.

/** @typedef {"none" | "browser" | "desktop"} RequestLevel */
/** @typedef {{level: RequestLevel, apps: string[], sites: string[]}} RequestBody */
/** @typedef {{method: "POST", path: string, body: any}} Request */

/** The most apps and sites one request lists, the longest app entry and site, and the longest machine allow-list. */
export const MAX_REQUEST_APPS = 12;
export const MAX_REQUEST_SITES = 12;
export const MAX_APP_CHARS = 128;
export const MAX_SITE_CHARS = 253;
export const MAX_ALLOWED_APPS = 64;

/** The levels a card may ask for, as the editor offers them. */
export const REQUEST_LEVELS = /** @type {const} */ ([
  { value: "none", label: "None" },
  { value: "browser", label: "Browser" },
  { value: "desktop", label: "Desktop" },
]);

/** The words of each requested level. */
export const REQUEST_LEVEL_LABELS = /** @type {const} */ ({ none: "None", browser: "Browser", desktop: "Desktop" });

/** What each level lets a card's sessions do, under the level picker. */
export const LEVEL_HINTS = /** @type {const} */ ({
  none: "The card's agents never use the screen.",
  browser: "The agent may use a browser, on the sites listed.",
  desktop: "The agent may use the desktop: the apps listed, and a browser on the sites listed.",
});

/** The hints under the two lists. */
export const APPS_HINT = `One per line: an app name such as Safari, or a bundle id such as com.apple.Notes. At most ${MAX_REQUEST_APPS}.`;
export const SITES_HINT = `One per line: an origin such as https://example.com, or a host pattern such as *.example.com. At most ${MAX_REQUEST_SITES}.`;
export const APPS_OFF_HINT = "Apps are only for a Desktop request.";
export const SITES_OFF_HINT = "Sites are for a Browser or Desktop request.";

/** The words of the agents (harness ids) a step may name. */
const AGENT_LABELS = /** @type {Record<string, string>} */ ({ codex: "Codex", claude: "Claude Code", omp: "oh-my-pi agent", paseo: "Paseo" });

/** The words of an agent. @param {unknown} harness */
export function agentLabel(harness) {
  const h = typeof harness === "string" ? harness : "";
  return AGENT_LABELS[h] ?? (h || "the agent");
}

/** @param {unknown} v @returns {Record<string, any> | null} */
const obj = (v) => (v && typeof v === "object" && !Array.isArray(v) ? /** @type {Record<string, any>} */ (v) : null);
/** @param {unknown} v */
const str = (v) => (typeof v === "string" ? v : "");
/** @param {unknown} v @returns {string[]} */
const strings = (v) => (Array.isArray(v) ? v.filter((x) => typeof x === "string" && x.trim() !== "").map((x) => x.trim()) : []);
/** @param {unknown} v @returns {RequestLevel} */
const levelOf = (v) => (v === "browser" || v === "desktop" ? v : "none");
/** @param {string} s */
const chars = (s) => [...s].length;
/** @param {string} s @param {number} n */
const clip = (s, n) => [...s].slice(0, n).join("");

// Rust's `char::is_control`: the C0 and C1 control characters.
// eslint-disable-next-line no-control-regex
const CONTROL = /[\u0000-\u001f\u007f-\u009f]/;

/**
 * Whether `name` may be an app entry: 1 to 128 characters after trimming, no control character, no `*`, no `/` and
 * no `\` (a name or a bundle id, never a path).
 * @param {unknown} name
 */
export function validApp(name) {
  if (typeof name !== "string") return false;
  const n = name.trim();
  const count = chars(n);
  return count >= 1 && count <= MAX_APP_CHARS && !CONTROL.test(n) && !/[*/\\]/.test(n);
}

/** The form two app entries are compared in: trimmed, without a trailing `.app`, lower case. @param {string} name */
function appKey(name) {
  let n = name.trim();
  if (n.endsWith(".app") || n.endsWith(".APP")) n = n.slice(0, -4);
  return n.toLowerCase();
}

/** Whether two app entries name the same app (`Safari.app` is `safari`). @param {string} a @param {string} b */
export function appMatches(a, b) {
  return b.trim() !== "" && appKey(a) === appKey(b);
}

/** @param {string} label */
const labelOk = (label) => label.length >= 1 && label.length <= 63 && /^[A-Za-z0-9-]+$/.test(label) && !label.startsWith("-") && !label.endsWith("-");

/**
 * A site entry in its normal form (an origin such as `https://example.com` or a host pattern such as `*.example.com`,
 * lower case, no trailing `/`), or the sentence that says why it is refused: a path, a query, user info or a scheme
 * other than http or https; a wildcard only as a whole first label `*` with at least two labels after it.
 * @param {string} entry @returns {{ok: true, site: string} | {ok: false, error: string}}
 */
export function normalizeSite(entry) {
  const trimmed = String(entry ?? "").trim();
  const refuse = () => ({ ok: /** @type {const} */ (false), error: `${clip(trimmed, 80)} is not an origin or host pattern` });
  if (!trimmed || chars(trimmed) > MAX_SITE_CHARS + 12) return refuse();
  const sep = trimmed.indexOf("://");
  const scheme = sep >= 0 ? trimmed.slice(0, sep).toLowerCase() : null;
  const rest = sep >= 0 ? trimmed.slice(sep + 3) : trimmed;
  if (scheme !== null && scheme !== "http" && scheme !== "https") return refuse();
  const cut = rest.search(/[/?#]/);
  const authority = cut >= 0 ? rest.slice(0, cut) : rest;
  const tail = cut >= 0 ? rest.slice(cut) : "";
  if (!(tail === "" || tail === "/")) return refuse();
  if (!authority || authority.includes("@")) return refuse();
  const colon = authority.lastIndexOf(":");
  let host = authority;
  /** @type {number | null} */
  let port = null;
  if (colon >= 0) {
    host = authority.slice(0, colon);
    const p = authority.slice(colon + 1);
    if (!/^\+?[0-9]+$/.test(p)) return refuse();
    port = Number(p.replace(/^\+/, ""));
    if (!(port > 0 && port <= 65535)) return refuse();
  }
  host = host.replace(/\.+$/, "").toLowerCase();
  if (!host || host.length > MAX_SITE_CHARS) return refuse();
  const labels = host.split(".");
  const wildcard = labels[0] === "*";
  if (host.includes("*") && !wildcard) {
    return { ok: false, error: `A wildcard covers at most one host label, as its whole first label: ${clip(trimmed, 80)}` };
  }
  const named = wildcard ? labels.slice(1) : labels;
  if (wildcard && named.length < 2) {
    return { ok: false, error: `A wildcard covers at most one host label, with at least two labels after it: ${clip(trimmed, 80)}` };
  }
  if (!named.length || !named.every(labelOk)) return refuse();
  return { ok: true, site: `${scheme ? `${scheme}://` : ""}${host}${port !== null ? `:${port}` : ""}` };
}

/**
 * Validates a request `{level, apps, sites}` as the controller does and gives its normal form: entries trimmed, apps
 * deduplicated without case, sites normalized and deduplicated. The error is the controller's sentence.
 * @param {unknown} value @returns {{ok: true, request: RequestBody} | {ok: false, error: string, field: "level" | "apps" | "sites"}}
 */
export function parseRequest(value) {
  const map = obj(value);
  if (!map) return { ok: false, error: "A computer-use request is an object with level, apps and sites", field: "level" };
  const extra = Object.keys(map).find((k) => !["level", "apps", "sites"].includes(k));
  if (extra) return { ok: false, error: `A computer-use request has no field ${extra}`, field: "level" };
  const lv = map.level;
  if (!(lv === undefined || lv === null || lv === "none" || lv === "browser" || lv === "desktop")) {
    return { ok: false, error: "The computer-use level is none, browser or desktop", field: "level" };
  }
  const level = levelOf(lv);
  /** @param {"apps" | "sites"} key @returns {string[] | string} */
  const list = (key) => {
    const v = map[key];
    if (v === undefined || v === null) return [];
    if (!Array.isArray(v)) return `${key} is a list`;
    if (v.some((x) => typeof x !== "string")) return `Each of ${key} is text`;
    return v.map((x) => String(x).trim());
  };
  const rawApps = list("apps");
  if (typeof rawApps === "string") return { ok: false, error: rawApps, field: "apps" };
  const rawSites = list("sites");
  if (typeof rawSites === "string") return { ok: false, error: rawSites, field: "sites" };
  if (rawApps.length > MAX_REQUEST_APPS) return { ok: false, error: `A request lists at most ${MAX_REQUEST_APPS} apps`, field: "apps" };
  if (rawSites.length > MAX_REQUEST_SITES) return { ok: false, error: `A request lists at most ${MAX_REQUEST_SITES} sites`, field: "sites" };
  /** @type {string[]} */
  const apps = [];
  for (const app of rawApps) {
    if (!validApp(app)) {
      return {
        ok: false,
        error: `An app is a macOS app name or bundle id of 1 to ${MAX_APP_CHARS} characters, without * or control characters`,
        field: "apps",
      };
    }
    if (!apps.some((a) => appMatches(a, app))) apps.push(app);
  }
  /** @type {string[]} */
  const sites = [];
  for (const raw of rawSites) {
    const n = normalizeSite(raw);
    if (!n.ok) return { ok: false, error: n.error, field: "sites" };
    if (!sites.includes(n.site)) sites.push(n.site);
  }
  if (apps.length && level !== "desktop") return { ok: false, error: "Apps are only for a desktop request", field: "apps" };
  if (sites.length && level === "none") return { ok: false, error: "A request with level none lists no sites", field: "sites" };
  return { ok: true, request: { level, apps, sites } };
}

/** The entries of a list typed one per line (blank lines left out). @param {string} text */
export function linesOf(text) {
  return String(text ?? "")
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
}

/** A request read from the controller (in force, pending or a step's), or null. @param {unknown} v */
function requestOf(v) {
  const r = obj(v);
  if (!r) return null;
  return { level: levelOf(r.level), apps: strings(r.apps), sites: strings(r.sites) };
}

/** "Desktop · apps Safari, Notes · sites example.com", or "No computer use". @param {{level: RequestLevel, apps: string[], sites: string[]} | null} r */
export function requestSummary(r) {
  if (!r || r.level === "none") return "No computer use";
  /** @type {string[]} */
  const parts = [REQUEST_LEVEL_LABELS[r.level]];
  if (r.apps.length) parts.push(`apps ${r.apps.join(", ")}`);
  if (r.sites.length) parts.push(`sites ${r.sites.join(", ")}`);
  return parts.join(" · ");
}

/** Who asked, in words: the owner is "you". @param {unknown} who */
export function askerText(who) {
  const w = str(who);
  if (!w || w === "owner") return "you";
  return w;
}

/**
 * How long ago a time was, in words, from v1 time text or unix seconds; null when it is not a time.
 * @param {unknown} at @param {number} [nowMs]
 */
export function agoText(at, nowMs = Date.now()) {
  const ms = typeof at === "number" ? at * 1000 : typeof at === "string" ? Date.parse(at) : Number.NaN;
  if (!Number.isFinite(ms)) return null;
  const s = Math.max(0, (nowMs - ms) / 1000);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 172800) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} days ago`;
}

/** The page of one approval in the web app. @param {string} id */
export function approvalHref(id) {
  return `/app/approve.html?id=${encodeURIComponent(id)}`;
}

const APP_STATE_TEXT = /** @type {Record<string, string>} */ ({ pending: "Waiting for you", approved: "Approved", declined: "Declined" });

/** What the owner can do about each wait, in a line under its message. */
const WAIT_HINTS = /** @type {Record<string, string>} */ ({
  no_coverage: "Run Check again on Machines, or ask for less on this card.",
  apps_pending: "Decide each app below, or in Needs you.",
  app_declined: "To use it there after all, allow it on that machine in Machines; or take it off the card.",
  cannot_settle: "This agent cannot approve these ahead of time: pick another agent, or take them off the card.",
});

/** What a wait says when the controller gave no message. @param {string} reason @param {string[]} names @param {string} machine */
function waitFallback(reason, names, machine) {
  const list = names.join(", ");
  const on = machine ? ` on ${machine}` : "";
  if (reason === "apps_pending") return `Waiting for your approval to use ${list || "its apps"}${on}`;
  if (reason === "app_declined") return `You declined ${list || "an app"}${on}, so this step runs on another machine`;
  if (reason === "cannot_settle") return `The agent${on} cannot approve ${list || "what the card lists"} ahead of time`;
  return "No machine has a checked level for what this card asks; run Check again on Machines";
}

/**
 * @typedef {{level: RequestLevel, label: string, apps: string[], sites: string[], summary: string}} RequestView
 * @typedef {{app: string, workerId: string, machine: string, state: "pending" | "approved" | "declined", stateText: string, approvalId: string, href: string | null}} AppApprovalView
 * @typedef {{kind: "app" | "site", name: string, workerId: string, machine: string, stage: string, jobId: string, text: string, where: string,
 *   canAddToCard: boolean}} NoteView
 * @typedef {{
 *   state: "none" | "in_force" | "pending",
 *   stateLabel: string,
 *   request: (RequestView & {setBy: string, setAt: string, byText: string}) | null,
 *   pending: (RequestView & {requestedBy: string, requestedAt: string, approvalId: string, href: string | null, text: string}) | null,
 *   appApprovals: AppApprovalView[],
 *   declined: AppApprovalView[],
 *   waiting: {reason: string, message: string, hint: string, stage: string, harness: string, agent: string, level: string, names: string[],
 *     missing: {workerId: string, machine: string, reason: string, text: string}[]} | null,
 *   notes: NoteView[],
 * }} CardComputerUse
 */

/**
 * What a card's `computer_use` says, for the card page and the phone's card screen: the request in force, the one
 * waiting for the owner, the app approvals, why a step waits and what the sessions were refused.
 * @param {unknown} card the card (v1 JSON or v2 CardView) @param {number} [nowMs] @returns {CardComputerUse}
 */
export function cardComputerUse(card, nowMs = Date.now()) {
  const cu = obj(obj(card)?.computer_use) ?? {};
  const view = (/** @type {{level: RequestLevel, apps: string[], sites: string[]}} */ r) => ({
    ...r,
    label: REQUEST_LEVEL_LABELS[r.level],
    summary: requestSummary(r),
  });
  const inForce = requestOf(cu.request);
  const rawForce = obj(cu.request) ?? {};
  const request =
    inForce && inForce.level !== "none"
      ? {
          ...view(inForce),
          setBy: str(rawForce.set_by),
          setAt: str(rawForce.set_at),
          byText:
            !rawForce.set_by || rawForce.set_by === "owner"
              ? `Set by you${agoText(rawForce.set_at, nowMs) ? `, ${agoText(rawForce.set_at, nowMs)}` : ""}`
              : `Asked by ${str(rawForce.set_by)}, approved by you`,
        }
      : null;
  const rawPending = obj(cu.pending);
  const pendingReq = requestOf(rawPending);
  const pending =
    rawPending && pendingReq
      ? {
          ...view(pendingReq),
          requestedBy: str(rawPending.requested_by),
          requestedAt: str(rawPending.requested_at),
          approvalId: str(rawPending.approval_id),
          href: str(rawPending.approval_id) ? approvalHref(str(rawPending.approval_id)) : null,
          text: `${askerText(rawPending.requested_by)} asked for ${pendingReq.level === "none" ? "no computer use" : requestSummary(pendingReq)}${
            agoText(rawPending.requested_at, nowMs) ? `, ${agoText(rawPending.requested_at, nowMs)}` : ""
          }. It waits for your approval and grants nothing until then.`,
        }
      : null;
  /** @type {AppApprovalView[]} */
  const appApprovals = [];
  for (const a of Array.isArray(cu.app_approvals) ? cu.app_approvals : []) {
    const e = obj(a);
    if (!e || !str(e.app)) continue;
    const state = e.state === "approved" || e.state === "declined" ? e.state : "pending";
    appApprovals.push({
      app: str(e.app),
      workerId: str(e.worker_id),
      machine: str(e.machine) || str(e.worker_id),
      state,
      stateText: APP_STATE_TEXT[state],
      approvalId: str(e.approval_id),
      href: state === "pending" && str(e.approval_id) ? approvalHref(str(e.approval_id)) : null,
    });
  }
  const w = obj(cu.waiting);
  const waiting = w
    ? (() => {
        const reason = ["no_coverage", "apps_pending", "app_declined", "cannot_settle"].includes(str(w.reason)) ? str(w.reason) : "no_coverage";
        const names = strings(w.names);
        const missing = (Array.isArray(w.missing) ? w.missing : [])
          .map(obj)
          .filter((m) => m !== null)
          .map((m) => {
            const machine = str(m?.machine) || str(m?.worker_id) || "A machine";
            const why = str(m?.reason);
            return { workerId: str(m?.worker_id), machine, reason: why, text: why ? `${machine}: ${why}` : machine };
          });
        const machine = appApprovals.find((a) => names.some((n) => appMatches(a.app, n)))?.machine ?? "";
        return {
          reason,
          message: str(w.message) || waitFallback(reason, names, machine),
          hint: WAIT_HINTS[reason],
          stage: str(w.stage),
          harness: str(w.harness),
          agent: agentLabel(w.harness),
          level: w.level === "browser" || w.level === "desktop" ? REQUEST_LEVEL_LABELS[/** @type {RequestLevel} */ (w.level)] : "",
          names,
          missing,
        };
      })()
    : null;
  /** @type {NoteView[]} */
  const notes = [];
  for (const n of Array.isArray(cu.notes) ? cu.notes : []) {
    const e = obj(n);
    if (!e || (e.kind !== "app" && e.kind !== "site") || !str(e.name)) continue;
    const kind = /** @type {"app" | "site"} */ (e.kind);
    const stage = str(e.stage);
    const machine = str(e.machine) || str(e.worker_id);
    const ago = agoText(e.at, nowMs);
    notes.push({
      kind,
      name: str(e.name),
      workerId: str(e.worker_id),
      machine,
      stage,
      jobId: str(e.job_id),
      text: `Declined ${kind} ${str(e.name)}${stage ? ` in the ${stage} step` : ""}`,
      where: [machine ? `on ${machine}` : "", ago ?? ""].filter(Boolean).join(", "),
      canAddToCard: kind === "site" ? Boolean(request) : request?.level === "desktop",
    });
  }
  notes.reverse(); // newest first
  const state = cu.state === "pending" || cu.state === "in_force" ? cu.state : request ? "in_force" : "none";
  return {
    state,
    stateLabel: state === "pending" ? "Waiting" : state === "in_force" ? "In force" : "None",
    request,
    pending,
    appApprovals,
    declined: appApprovals.filter((a) => a.state === "declined"),
    waiting,
    notes,
  };
}

// ------------------------------------------------------------------------------------------------- the editor

/** @typedef {{level: RequestLevel, apps: string, sites: string}} Draft */

/** The editor's first draft: the request in force, else nothing. @param {CardComputerUse} cu @returns {Draft} */
export function draftOf(cu) {
  const r = cu.request;
  return r ? { level: r.level, apps: r.apps.join("\n"), sites: r.sites.join("\n") } : { level: "none", apps: "", sites: "" };
}

/** Which lists the level takes: apps only with Desktop, sites with Browser and Desktop. @param {RequestLevel} level */
export function fieldsOf(level) {
  return { apps: level === "desktop", sites: level !== "none" };
}

/**
 * The body the editor sends for a draft, validated as the controller does: a list the level does not take is not
 * sent (its field is off), so switching to Browser never sends the apps typed for Desktop.
 * @param {Draft} draft @returns {{ok: true, body: RequestBody} | {ok: false, error: string, field: "level" | "apps" | "sites"}}
 */
export function draftBody(draft) {
  const f = fieldsOf(draft.level);
  const parsed = parseRequest({ level: draft.level, apps: f.apps ? linesOf(draft.apps) : [], sites: f.sites ? linesOf(draft.sites) : [] });
  return parsed.ok ? { ok: true, body: parsed.request } : parsed;
}

/** Whether a body asks for what is already in force (Save then has nothing to do). @param {RequestBody} body @param {CardComputerUse} cu */
export function sameAsInForce(body, cu) {
  const r = cu.request;
  if (!r) return body.level === "none";
  return (
    body.level === r.level &&
    body.apps.length === r.apps.length &&
    body.apps.every((a, i) => appMatches(a, r.apps[i])) &&
    JSON.stringify(body.sites) === JSON.stringify(r.sites)
  );
}

/**
 * A draft with a declined app or site added to its list, so the owner can save it on the card. The level is never
 * raised: an app is added only to a Desktop draft, a site only to a Browser or Desktop one.
 * @param {Draft} draft @param {{kind: "app" | "site", name: string}} note @returns {Draft}
 */
export function draftWith(draft, note) {
  const key = note.kind === "app" ? "apps" : "sites";
  if (!fieldsOf(draft.level)[key]) return draft;
  const lines = linesOf(draft[key]);
  const has = note.kind === "app" ? lines.some((l) => appMatches(l, note.name)) : lines.some((l) => l.toLowerCase() === note.name.toLowerCase());
  return has ? draft : { ...draft, [key]: [...lines, note.name].join("\n") };
}

/** The request that sets a card's computer use. @param {string} cardId @param {RequestBody} body @returns {Request} */
export function cardComputerUseRequest(cardId, body) {
  return { method: "POST", path: `/api/v2/cards/${encodeURIComponent(cardId)}/computer-use`, body: { level: body.level, apps: body.apps, sites: body.sites } };
}

// ------------------------------------------------------------------------------------------------ the approvals

/** The effect type each computer-use approval kind derives its preview's first line from. */
export const EFFECT_OF_KIND = /** @type {Record<string, string>} */ ({
  computer_use_request: "computer_use.request",
  computer_use_app: "computer_use.app",
});

/** The worker an approval targets (`machine:<worker_id>`), or "". @param {any} a */
export function approvalWorker(a) {
  const t = (Array.isArray(a?.targets) ? a.targets : []).find((/** @type {unknown} */ x) => typeof x === "string" && x.startsWith("machine:"));
  return t ? t.slice("machine:".length) : "";
}

/**
 * The note the controller placed after its derived line (`<tier> <effect> on <targets>\nRequester's note: ...`), or the
 * whole preview when it does not start with exactly that line.
 * @param {any} a
 */
export function approvalNote(a) {
  const preview = str(a?.preview);
  const targets = (Array.isArray(a?.targets) ? a.targets : []).join(", ");
  for (const kind of [str(a?.kind), EFFECT_OF_KIND[str(a?.kind)]]) {
    if (!kind) continue;
    const derived = `${str(a?.tier)} ${kind} on ${targets}`;
    if (preview === derived) return "";
    const marker = `${derived}\nRequester's note: `;
    if (preview.startsWith(marker)) return preview.slice(marker.length);
  }
  return preview;
}

/**
 * What an app approval (`computer_use_app`) is about, from its exact `computer_use` scope. Only the display title
 * comes from its preview. Older controllers without the scope field use the subject and preview as a fallback.
 * A present but malformed scope never falls back to prose. Null for any other kind or one that names no worker.
 * @param {any} a
 * @returns {{cardId: string, workerId: string, app: string, machine: string, title: string, text: string} | null}
 */
export function appApprovalFacts(a) {
  if (str(a?.kind) !== "computer_use_app") return null;
  const workerId = approvalWorker(a);
  if (!workerId) return null;
  if (Object.hasOwn(a, "computer_use")) {
    const scope = obj(a.computer_use);
    if (scope?.kind !== "app" || !str(scope.card_id) || str(scope.worker_id) !== workerId || !validApp(scope.app)) return null;
    const app = str(scope.app);
    const machine = str(scope.machine) || workerId;
    const cardId = str(scope.card_id);
    const note = approvalNote(a);
    const close = note.lastIndexOf("” asks to use ");
    const title = note.startsWith("“") && close > 0 ? note.slice(1, close) : "";
    return { cardId, workerId, app, machine, title, text: `${title ? `“${title}”` : `Card ${cardId}`} asks to use ${app} on ${machine}` };
  }
  const subject = str(a?.subject);
  const parts = subject.startsWith("computer_use_app:") ? subject.slice("computer_use_app:".length) : "";
  const first = parts.indexOf(":");
  const second = first >= 0 ? parts.indexOf(":", first + 1) : -1;
  const cardId = first >= 0 ? parts.slice(0, first) : "";
  let app = second >= 0 ? parts.slice(second + 1) : "";
  let machine = workerId;
  let title = "";
  const note = approvalNote(a);
  const ask = "” asks to use ";
  const at = note.lastIndexOf(ask);
  if (note.startsWith("“") && at > 0) {
    const tail = note.slice(at + ask.length);
    const said = app && tail.slice(0, app.length).toLowerCase() === app.toLowerCase() && tail.slice(app.length).startsWith(" on ") ? tail.slice(0, app.length) : "";
    if (said) {
      title = note.slice(1, at);
      app = said;
      machine = tail.slice(app.length + 4) || workerId;
    }
  }
  const text = `${title ? `“${title}”` : cardId ? `Card ${cardId}` : "A card"} asks to use ${app || "an app"} on ${machine}`;
  return { cardId, workerId, app, machine, title, text };
}

/** The three decisions of an app approval, as the buttons say them. @param {{machine: string}} facts */
export function appDecisionChoices(facts) {
  return /** @type {const} */ ([
    { id: "once", label: "Approve once" },
    { id: "allow", label: `Approve and allow on ${facts.machine}` },
    { id: "decline", label: "Decline" },
  ]);
}

/**
 * The request of an app decision: Approve once (`once`), Approve and allow on the machine (`allow`) or Decline.
 * @param {string} workerId @param {string} approvalId @param {"once" | "allow" | "decline"} choice @param {"web" | "mobile" | "cli"} channel
 * @returns {Request}
 */
export function appDecisionRequest(workerId, approvalId, choice, channel) {
  if (!["once", "allow", "decline"].includes(choice)) throw new Error(`Unknown decision: ${choice}`);
  return {
    method: "POST",
    path: `/api/v2/machines/${encodeURIComponent(workerId)}/apps/decide`,
    body: { approval_id: approvalId, accepted: choice !== "decline", allow_on_machine: choice === "allow", channel },
  };
}

/**
 * What a request approval (`computer_use_request`) asks for, from its exact `computer_use` scope. Only the display
 * title comes from the preview; commas and semicolons in app names never split the scope. Older controllers without
 * the scope field use the subject and preview as a fallback. A malformed present scope never falls back to prose.
 * @param {any} a
 * @returns {{cardId: string, title: string, level: RequestLevel | null, label: string, apps: string[], sites: string[], requestedBy: string, note: string,
 *   summary: string} | null}
 */
export function requestApprovalFacts(a) {
  if (str(a?.kind) !== "computer_use_request") return null;
  if (Object.hasOwn(a, "computer_use")) {
    const scope = obj(a.computer_use);
    const parsed = parseRequest(scope?.request);
    if (scope?.kind !== "request" || !str(scope.card_id) || !parsed.ok) return null;
    const { level, apps, sites } = parsed.request;
    const note = approvalNote(a);
    const head = "Computer use for “";
    const close = note.lastIndexOf("”: ");
    const title = note.startsWith(head) && close >= head.length ? note.slice(head.length, close) : "";
    return { cardId: str(scope.card_id), title, level, label: REQUEST_LEVEL_LABELS[level], apps, sites,
      requestedBy: str(a.requested_by), note, summary: requestSummary({ level, apps, sites }) };
  }
  const subject = str(a?.subject);
  const cardId = subject.startsWith("computer_use:") ? subject.slice("computer_use:".length) : "";
  const note = approvalNote(a);
  const head = "Computer use for “";
  const close = note.lastIndexOf("”: ");
  /** @type {RequestLevel | null} */
  let level = null;
  let title = "";
  /** @type {string[]} */
  let apps = [];
  /** @type {string[]} */
  let sites = [];
  if (note.startsWith(head) && close >= head.length) {
    const m = /^(None|Browser|Desktop)(?:, apps (.+?))?(?:; sites (.+))?$/.exec(note.slice(close + 3));
    if (m) {
      title = note.slice(head.length, close);
      level = /** @type {RequestLevel} */ (m[1].toLowerCase());
      apps = m[2] ? m[2].split(", ").filter(Boolean) : [];
      sites = m[3] ? m[3].split(", ").filter(Boolean) : [];
    }
  }
  return {
    cardId,
    title,
    level,
    label: level ? REQUEST_LEVEL_LABELS[level] : "",
    apps,
    sites,
    requestedBy: str(a?.requested_by),
    note,
    summary: level ? requestSummary({ level, apps, sites }) : note,
  };
}

// ---------------------------------------------------------------------------------------- a machine's allow-list

/** A machine's allow-list (`apps` in `GET /api/v2/machines`). @param {any} m @returns {string[]} */
export function allowList(m) {
  return strings(m?.apps);
}

/**
 * The agents of a machine that can approve listed apps or sites ahead of time (`computer_use_settle`), in words.
 * @param {any} m @returns {{harness: string, text: string}[]}
 */
export function settleLines(m) {
  const settle = obj(m?.computer_use_settle) ?? {};
  return Object.keys(settle)
    .sort()
    .map((h) => {
      const e = obj(settle[h]) ?? {};
      const what = [e.apps === true ? "apps" : "", e.sites === true ? "sites" : ""].filter(Boolean).join(" and ");
      return { harness: h, text: what ? `${agentLabel(h)} approves listed ${what} ahead of time` : `${agentLabel(h)} cannot approve apps or sites ahead of time` };
    });
}

/**
 * The request of a change to a machine's allow-list, checked first: `add` takes valid apps not on the list yet (up to
 * 64 in all), `remove` apps that are on it, `set` the whole list.
 * @param {string} id @param {string} name the machine's name, for the sentences @param {string[]} current
 * @param {"add" | "remove" | "set"} action @param {string[]} apps
 * @returns {{ok: true, request: Request} | {ok: false, error: string}}
 */
export function machineAppsChange(id, name, current, action, apps) {
  const list = apps.map((a) => String(a ?? "").trim()).filter(Boolean);
  if (!list.length && action !== "set") return { ok: false, error: "Type an app name or bundle id first." };
  for (const a of list) {
    if (!validApp(a)) return { ok: false, error: `An app is a macOS app name or bundle id of 1 to ${MAX_APP_CHARS} characters, without * or control characters` };
  }
  if (action === "add") {
    const known = list.find((a) => current.some((c) => appMatches(c, a)));
    if (known) return { ok: false, error: `${known} is already allowed on ${name}.` };
    const fresh = list.filter((a, i) => !list.slice(0, i).some((b) => appMatches(b, a)));
    if (current.length + fresh.length > MAX_ALLOWED_APPS) return { ok: false, error: `A machine allows at most ${MAX_ALLOWED_APPS} apps.` };
  } else if (action === "remove") {
    const unknown = list.find((a) => !current.some((c) => appMatches(c, a)));
    if (unknown) return { ok: false, error: `${unknown} is not allowed on ${name}.` };
  } else if (action === "set") {
    if (list.length > MAX_ALLOWED_APPS) return { ok: false, error: `A machine allows at most ${MAX_ALLOWED_APPS} apps.` };
  } else {
    return { ok: false, error: `Unknown change: ${action}` };
  }
  return { ok: true, request: { method: "POST", path: `/api/v2/machines/${encodeURIComponent(id)}/apps`, body: { action, apps: list } } };
}

// ------------------------------------------------------------------------------------------------ sending

/** A refusal the controller made for good (a 4xx but a timeout or rate limit): its key is not reused. @param {unknown} e */
function refused(e) {
  const status = e && typeof e === "object" && "status" in e ? Number(/** @type {any} */ (e).status) : 0;
  return status >= 400 && status < 500 && status !== 408 && status !== 429;
}

/**
 * Sends mutations so that trying again repeats the same request: the Idempotency-Key of a request (its method, path and
 * body) is kept until the controller answers it or refuses it for good, and a second tap while it is in flight waits
 * for the same request.
 * @param {(method: string, path: string, o: {body: unknown, key: string}) => Promise<any>} call
 * @param {() => string} newKey
 */
export function createKeyedSender(call, newKey) {
  /** @type {Map<string, {key: string, pending?: Promise<any>}>} */
  const entries = new Map();
  return {
    /** How many requests wait for an answer (for tests). */
    get unconfirmed() {
      return entries.size;
    },
    /** @param {Request} r @returns {Promise<any>} */
    send(r) {
      const sig = JSON.stringify([r.method, r.path, r.body]);
      let entry = entries.get(sig);
      if (entry?.pending) return entry.pending;
      if (!entry) {
        entry = { key: newKey() };
        entries.set(sig, entry);
      }
      const saved = entry;
      const promise = Promise.resolve()
        .then(() => call(r.method, r.path, { body: r.body, key: saved.key }))
        .then(
          (answer) => {
            entries.delete(sig);
            return answer;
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
