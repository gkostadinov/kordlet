// Machines (BUILD_PLAN P10-04): every worker, online or not, with its slots per class, its harnesses and the
// permission mode each runs in. A machine in bypass mode carries a badge (`GET /api/v2/machines`), and the owner
// switches a machine between bypass and system mode here (RUN-MODE-01, `POST /api/v2/machines/<id>/run-mode`); the
// worker applies the change from its next job on. Attested routes are shown once the controller records them.
// Each machine's screen (SCREEN-GUARD-01) says whether a card may use its display: Free, In use by <card>, Owner active,
// Locked, Lent until <time> or Unknown, from the `screen` the listing answers (an older controller answers none, and
// the line is left out). The owner lends the screen (for an hour, until a time, until taken back) and takes it back
// here (`POST /api/v2/machines/<id>/screen`); a locked screen is never used, lent or not.

import { newKey } from "../../core/protocol.js";
import {
  LEND_CHOICES,
  LOCKED_HINT,
  MAX_LEND_S,
  createScreenSender,
  lentText,
  localInputValue,
  pickedTime,
  screenStatus,
} from "../../core/screen.js";
import { el, region, toast } from "../shell/index.js";

export {
  LEND_CHOICES,
  LOCKED_HINT,
  clockText,
  createScreenSender,
  idleText,
  lentText,
  localInputValue,
  nextClockTime,
  pickedTime,
  screenBody,
  screenLabel,
  screenPath,
  screenRequest,
  screenStatus,
  showsDone,
} from "../../core/screen.js";

/** The run modes a machine can be in, as the control offers them; `default` clears the owner's override. */
export const RUN_MODE_CHOICES = ["bypass", "system", "default"];

/**
 * What a machine's run mode means, in a line: the mode, what it does and who chose it.
 * @param {any} m
 */
export function runModeText(m) {
  const mode = m.run_mode ?? null;
  if (mode === null) return "Run mode: not reported by this worker.";
  const who = m.run_mode_source === "owner" ? "set by you" : "from the worker's configuration";
  return mode === "bypass"
    ? `Bypass mode (${who}): every project's agents run without Kordlet's sandbox and with their own permission checks off.`
    : `System mode (${who}): each project runs in its own sandbox with the permission profiles.`;
}

/**
 * The options of the run-mode control and which one is chosen: the owner's override, else the configuration.
 * @param {any} m
 */
export function runModeOptions(m) {
  const configured = m.configured_run_mode ?? null;
  const options = [
    { value: "bypass", label: "Bypass (whole machine)" },
    { value: "system", label: "System (per project sandbox)" },
    { value: "default", label: configured ? `Its configuration (${configured})` : "Its configuration" },
  ];
  const chosen = m.run_mode_override === "bypass" || m.run_mode_override === "system" ? m.run_mode_override : "default";
  return { options, chosen };
}

/**
 * The request that sets a machine's run mode: `default` clears the owner's override.
 * @param {string} id @param {string} choice
 */
export function runModeRequest(id, choice) {
  if (!RUN_MODE_CHOICES.includes(choice)) throw new Error(`Unknown run mode: ${choice}`);
  return {
    method: "POST",
    path: `/api/v2/machines/${encodeURIComponent(id)}/run-mode`,
    body: { mode: choice === "default" ? null : choice },
  };
}

/** The words of a permission mode. @param {string} mode */
export function modeText(mode) {
  return (
    {
      bypass_permissions: "bypasses permission checks",
      full_access: "full access, no sandbox",
      accept_edits: "accepts edits",
      workspace_write: "writes its workspace",
      read_only: "read only",
      unknown: "mode unknown",
      default: "asks",
      plan: "plans only",
    }[mode] ?? mode
  );
}

/**
 * The slots line of a machine: its slots per class and, with Slots on (`in_use` and `closed` present), how many of
 * each run now and which classes its governor closed, with why.
 * @param {any} m
 */
export function slotsText(m) {
  const slots = Object.entries(m.slots ?? {}).filter(([, n]) => Number(n) > 0);
  const inUse = m.in_use ?? null;
  const parts = slots.map(([k, n]) => (inUse ? `${Number(inUse[k] ?? 0)} of ${n} ${k}` : `${n} ${k}`));
  const closed = Object.entries(m.closed ?? {}).map(([k, why]) => `${k} (${why})`);
  const line = inUse ? `Slots in use: ${parts.join(", ") || "none"}` : `Slots in all: ${parts.join(", ") || "none"}`;
  return closed.length ? `${line}. Closed: ${closed.join(", ")}` : line;
}

/** How many routes the machine attested, or null when it never attested any. @param {any} m */
export function routeCount(m) {
  if (m.routes === null || m.routes === undefined) return null;
  return Array.isArray(m.routes) ? m.routes.length : Object.keys(m.routes).length;
}

/**
 * The run-mode control of a machine: the choices and a Set button; what the controller refuses is said under it.
 * @param {any} m @param {(id: string, choice: string) => Promise<void>} onSet
 */
function runModeControl(m, onSet) {
  const { options, chosen } = runModeOptions(m);
  const select = /** @type {HTMLSelectElement} */ (
    el(
      "select",
      { "aria-label": `Run mode of ${m.machine ?? m.id}` },
      options.map((o) => el("option", { value: o.value, text: o.label })),
    )
  );
  select.value = chosen;
  const said = el("p", { class: "error", role: "alert" });
  const set = el("button", { type: "button", text: "Set" });
  set.addEventListener("click", async () => {
    set.setAttribute("disabled", "");
    said.textContent = "";
    try {
      await onSet(String(m.id), select.value);
    } catch (e) {
      said.textContent = e instanceof Error ? e.message : String(e);
    } finally {
      set.removeAttribute("disabled");
    }
  });
  return el("div", { class: "run-mode" }, [el("label", { text: "Run mode " }, [select]), set, said]);
}

/** The pill tone of a screen state. @param {string} state */
export function screenTone(state) {
  return state === "free" ? "pill ok" : state === "owner_active" || state === "locked" || state === "lent" ? "pill warn" : "pill";
}

/**
 * The lend controls of a machine's screen: how to lend it (and, for a time, which), Lend screen, Take back while it
 * is lent, the locked hint, and what the controller refuses under them.
 * @param {any} m @param {{lent: boolean}} status
 * @param {(id: string, change: import("../../core/screen.js").ScreenChange) => Promise<void>} onScreen
 */
function screenControl(m, status, onScreen) {
  const name = String(m.machine ?? m.id);
  const choice = /** @type {HTMLSelectElement} */ (
    el(
      "select",
      { class: "screen-lend-choice", "aria-label": `How long to lend the screen of ${name}` },
      LEND_CHOICES.map((c) => el("option", { value: c.value, text: c.label })),
    )
  );
  const now = Date.now();
  const until = /** @type {HTMLInputElement} */ (
    el("input", {
      type: "datetime-local",
      class: "screen-lend-until",
      "aria-label": `Lend the screen of ${name} until`,
      min: localInputValue(now),
      max: localInputValue(now + MAX_LEND_S * 1000),
      value: localInputValue(now + 3600 * 1000),
    })
  );
  const untilLabel = el("label", { class: "screen-lend-until-label", text: "Until ", hidden: "" }, [until]);
  choice.addEventListener("change", () => {
    if (choice.value === "time") untilLabel.removeAttribute("hidden");
    else untilLabel.setAttribute("hidden", "");
  });
  const said = el("p", { class: "error screen-error", role: "alert" });
  const lend = el("button", { type: "button", class: "screen-lend", text: "Lend screen" });
  const takeBack = status.lent ? el("button", { type: "button", class: "screen-take-back", text: "Take back" }) : null;
  const buttons = [lend, ...(takeBack ? [takeBack] : [])];
  /** @param {() => import("../../core/screen.js").ScreenChange} change */
  const act = async (change) => {
    for (const b of buttons) b.setAttribute("disabled", "");
    said.textContent = "";
    try {
      await onScreen(String(m.id), change());
    } catch (e) {
      said.textContent = e instanceof Error ? e.message : String(e);
    } finally {
      for (const b of buttons) b.removeAttribute("disabled");
    }
  };
  lend.addEventListener("click", () =>
    act(() =>
      choice.value === "time"
        ? { action: "lend", choice: "time", until: pickedTime(until.value) }
        : { action: "lend", choice: choice.value === "hour" ? "hour" : "taken_back" },
    ),
  );
  takeBack?.addEventListener("click", () => act(() => ({ action: "take_back" })));
  return el("div", { class: "screen-control" }, [
    el("label", { text: "Lend " }, [choice]),
    untilLabel,
    ...buttons,
    el("p", { class: "muted screen-lend-hint", text: LOCKED_HINT }),
    said,
  ]);
}

/**
 * The screen of a machine: its state and, when the owner may act (`onScreen`), the lend controls. Nothing when the
 * controller answers no screen.
 * @param {any} m @param {((id: string, change: import("../../core/screen.js").ScreenChange) => Promise<void>) | null} onScreen
 * @param {number} [nowMs]
 */
export function screenView(m, onScreen, nowMs = Date.now()) {
  const status = screenStatus(m, nowMs);
  if (!status) return [];
  const owner = onScreen && m.status !== "pending" && m.status !== "revoked";
  return [
    el("div", { class: "screen", "data-screen": status.state }, [
      el("p", { class: "screen-line" }, [
        "Screen ",
        el("span", { class: `${screenTone(status.state)} screen-state`, "data-screen-state": status.state, text: status.label }),
      ]),
      ...(status.lend ? [el("p", { class: "muted screen-lent", text: status.lend })] : []),
      ...(status.idle ? [el("p", { class: "muted screen-idle", text: status.idle })] : []),
      ...(owner ? [screenControl(m, status, onScreen)] : []),
    ]),
  ];
}

/**
 * One machine as the route answers it, with its run-mode control when `onRunMode` is given and its screen's lend
 * controls when `onScreen` is given.
 * @param {any} m @param {((id: string, choice: string) => Promise<void>) | null} [onRunMode]
 * @param {((id: string, change: import("../../core/screen.js").ScreenChange) => Promise<void>) | null} [onScreen]
 */
export function machineView(m, onRunMode = null, onScreen = null) {
  const routes = routeCount(m);
  return el("article", { class: `machine${m.online ? " online" : ""}`, "data-machine": String(m.id) }, [
    el("header", {}, [
      el("h3", { text: String(m.machine ?? m.id) }),
      el("span", {
        class: m.online ? "pill ok" : m.status === "revoked" || m.status === "disabled" ? "pill warn" : "pill",
        text: m.online ? "Online" : ({ revoked: "Revoked", disabled: "Disabled", pending: "Not registered yet" })[/** @type {string} */ (m.status)] ?? "Offline",
      }),
      ...(m.bypass
        ? [
            el("span", {
              class: "pill warn bypass",
              text: "Bypass",
              title: "Agents here run without Kordlet's sandbox and their own permission checks",
            }),
          ]
        : []),
    ]),
    el("p", { class: "muted", text: `${m.id}${m.version ? ` · ${m.version}` : ""}` }),
    el("p", { class: m.run_mode === "bypass" ? "warn run-mode-text" : "muted run-mode-text", text: runModeText(m) }),
    ...(onRunMode && m.status !== "pending" ? [runModeControl(m, onRunMode)] : []),
    ...screenView(m, onScreen),
    el("p", { class: m.closed && Object.keys(m.closed).length ? "warn" : "", text: slotsText(m) }),
    el(
      "ul",
      { class: "machine-harnesses" },
      Object.entries(m.permission_modes ?? {}).map(([h, mode]) => el("li", { text: `${h}: ${modeText(String(mode))}` })),
    ),
    el("p", { class: "muted", text: routes === null ? "Attested routes: not recorded yet." : `Attested routes: ${routes}` }),
  ]);
}

// ------------------------------------------------------------------------------------------------- the agent hub
// What the controller's read-only indexer of the agent hub saw (BUILD_PLAN P9-02, stage H0): every agent session,
// open task and lock, and the stale-lock report (`GET /api/v2/hub/{agents,tasks,locks,report}`). Nothing here
// changes the hub: stale locks and leftover folders are only reported. A controller that indexes no hub answers 404,
// and the section then says so.

/** Whole minutes or hours of an age in seconds. @param {number | null | undefined} s */
export function ageText(s) {
  if (s === null || s === undefined || !Number.isFinite(s)) return "age unknown";
  if (s < 60) return "under a minute";
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 172800) return `${Math.floor(s / 3600)} h`;
  return `${Math.floor(s / 86400)} days`;
}

/**
 * The hub's state from its four listings, in the words the section shows. Present agents come first; tasks that are
 * done or cancelled are left out; a lock is stale when the indexer says so.
 * @param {{agents: any, tasks: any, locks: any, report: any}} l
 */
export function hubSummary(l) {
  const agents = [...(l.agents?.items ?? [])].sort(
    (a, b) => Number(Boolean(b.present)) - Number(Boolean(a.present)) || String(a.id).localeCompare(String(b.id)),
  );
  const tasks = (l.tasks?.items ?? []).filter((/** @type {any} */ t) => !["done", "cancelled", "completed"].includes(String(t.status)));
  const locks = l.locks?.items ?? [];
  const report = l.report?.items ?? {};
  const snapshot = [l.agents, l.tasks, l.locks, l.report].find((x) => x && x.scanned_at_us != null);
  const available = [l.agents, l.tasks, l.locks, l.report].every((x) => !x || x.available !== false);
  return {
    agents,
    present: agents.filter((a) => a.present).length,
    tasks,
    locks,
    staleLocks: (report.stale_locks ?? []).length,
    leftovers: (report.leftover_mutations ?? []).length,
    oldRegistrations: (report.old_registrations ?? []).length,
    available,
    scannedAt: snapshot ? new Date(Number(snapshot.scanned_at_us) / 1000) : null,
  };
}

/** The hub section's body. @param {ReturnType<typeof hubSummary>} s */
export function hubView(s) {
  const when = s.scannedAt ? s.scannedAt.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) : null;
  const state = s.available
    ? el("p", { class: "muted", text: when ? `Last read at ${when}.` : "Not read yet." })
    : el("p", {
        class: "error",
        text: when ? `The hub share does not answer; this is what it held at ${when}.` : "The hub share does not answer and has not been read yet.",
      });
  const agentItems = s.agents.map((/** @type {any} */ a) =>
    el("li", { "data-agent": String(a.id) }, [
      el("span", { class: a.present ? "pill ok" : "pill", text: a.present ? "Present" : "Away" }),
      ` ${a.tool || a.tool_raw || "agent"} on ${a.machine}${a.project ? ` · ${a.project}` : ""} · heartbeat ${ageText(a.heartbeat_age_s)} ago`,
    ]),
  );
  const taskItems = s.tasks.map((/** @type {any} */ t) =>
    el("li", { "data-task": String(t.id) }, [
      `${t.title || t.id} · ${t.status}${t.stage ? ` · ${t.stage}` : ""}${t.owner ? ` · held by ${t.owner}` : ""}`,
      ...(t.kordlet_origin ? [el("span", { class: "pill", text: "From Kordlet" })] : []),
    ]),
  );
  const lockItems = s.locks.map((/** @type {any} */ k) =>
    el("li", { "data-lock": `${k.kind}:${k.name}` }, [
      `${k.kind} ${k.name}${k.holder ? ` · ${k.holder}` : ""} · ${ageText(k.age_s)}`,
      ...(k.stale ? [el("span", { class: "pill warn", text: "Stale" })] : []),
    ]),
  );
  const list = (/** @type {string} */ title, /** @type {HTMLElement[]} */ items, /** @type {string} */ none) => [
    el("h3", { text: title }),
    items.length ? el("ul", { class: "hub-list" }, items) : el("p", { class: "muted", text: none }),
  ];
  const report = [s.staleLocks && `${s.staleLocks} stale locks`, s.leftovers && `${s.leftovers} leftover lock folders`, s.oldRegistrations && `${s.oldRegistrations} old registrations`].filter(Boolean);
  return [
    state,
    ...list(`Agents (${s.present} present of ${s.agents.length})`, agentItems, "No agent has registered."),
    ...list(`Open tasks (${s.tasks.length})`, taskItems, "No open tasks."),
    ...list(`Locks (${s.locks.length})`, lockItems, "No locks are held."),
    el("p", {
      class: report.length ? "" : "muted",
      text: report.length
        ? `To clean up, by the owner only: ${report.join(", ")}. Kordlet reports them and never removes them.`
        : "Nothing stale to clean up.",
    }),
  ];
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "machines");
  if (!host) return;
  const list = el("div", { class: "machines" });
  const hub = el("section", { class: "hub", "aria-label": "Agent hub" });
  host.append(el("h2", { text: "Machines" }), list, el("h2", { text: "Agent hub" }), hub);
  async function refreshHub() {
    try {
      const [agents, tasks, locks, report] = await Promise.all(
        ["agents", "tasks", "locks", "report"].map((w) => app.api.call("GET", `/api/v2/hub/${w}`)),
      );
      hub.replaceChildren(...hubView(hubSummary({ agents, tasks, locks, report })));
    } catch (e) {
      if (e && typeof e === "object" && "status" in e && e.status === 404) {
        hub.replaceChildren(el("p", { class: "muted", text: "This controller does not index an agent hub." }));
        return;
      }
      hub.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  /** Sets a machine's run mode, says so and shows the machines again. @param {string} id @param {string} choice */
  async function setRunMode(id, choice) {
    const r = runModeRequest(id, choice);
    const answer = /** @type {any} */ (await app.api.call(r.method, r.path, { body: r.body }));
    toast(app, `${id} runs in ${answer?.run_mode ?? choice} mode from its next job`);
    void refresh();
  }
  const screens = createScreenSender((method, path, o) => app.api.call(method, path, o), newKey);
  /** Lends a machine's screen or takes it back, says so and shows the machines again. @param {string} id @param {import("../../core/screen.js").ScreenChange} change */
  async function setScreen(id, change) {
    const screen = await screens.request(id, change);
    toast(app, change.action === "take_back" ? `The screen of ${id} is taken back` : `The screen of ${id}: ${lentText(screen) ?? "updated"}`);
    void refresh();
  }
  async function refresh() {
    void refreshHub();
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/machines"));
      const items = answer?.items ?? [];
      for (const m of items) screens.observe(m);
      list.replaceChildren(
        ...(items.length
          ? items.map((/** @type {any} */ m) => machineView(m, setRunMode, setScreen))
          : [el("p", { class: "muted", text: "No machines have registered." })]),
      );
    } catch (e) {
      list.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "machines") void refresh();
  });
}
