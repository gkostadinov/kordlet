// Machines (BUILD_PLAN P10-04): every worker, online or not, with its slots per class, its harnesses and the
// permission mode each runs in. A machine whose agents run without permission checks carries a badge
// (`GET /api/v2/machines`). Attested routes are shown once the controller records them.

import { el, region } from "../shell/index.js";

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

/** One machine as the route answers it. @param {any} m */
export function machineView(m) {
  const routes = routeCount(m);
  return el("article", { class: `machine${m.online ? " online" : ""}`, "data-machine": String(m.id) }, [
    el("header", {}, [
      el("h3", { text: String(m.machine ?? m.id) }),
      el("span", {
        class: m.online ? "pill ok" : m.status === "revoked" || m.status === "disabled" ? "pill warn" : "pill",
        text: m.online ? "Online" : ({ revoked: "Revoked", disabled: "Disabled", pending: "Not registered yet" })[/** @type {string} */ (m.status)] ?? "Offline",
      }),
      ...(m.bypass ? [el("span", { class: "pill warn bypass", text: "Bypass", title: "Agents here run without their own permission checks" })] : []),
    ]),
    el("p", { class: "muted", text: `${m.id}${m.version ? ` · ${m.version}` : ""}` }),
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
  async function refresh() {
    void refreshHub();
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/machines"));
      const items = answer?.items ?? [];
      list.replaceChildren(...(items.length ? items.map(machineView) : [el("p", { class: "muted", text: "No machines have registered." })]));
    } catch (e) {
      list.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "machines") void refresh();
  });
}
