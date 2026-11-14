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

/** One machine as the route answers it. @param {any} m */
export function machineView(m) {
  const slots = Object.entries(m.slots ?? {}).filter(([, n]) => Number(n) > 0);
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
    el("p", { text: `Slots in all: ${slots.map(([k, n]) => `${n} ${k}`).join(", ") || "none"}` }),
    el(
      "ul",
      { class: "machine-harnesses" },
      Object.entries(m.permission_modes ?? {}).map(([h, mode]) => el("li", { text: `${h}: ${modeText(String(mode))}` })),
    ),
    el("p", { class: "muted", text: m.routes === null || m.routes === undefined ? "Attested routes: not recorded yet." : `Attested routes: ${m.routes.length}` }),
  ]);
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "machines");
  if (!host) return;
  const list = el("div", { class: "machines" });
  host.append(el("h2", { text: "Machines" }), list);
  async function refresh() {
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
