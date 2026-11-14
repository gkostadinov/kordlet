// Learning (BUILD_PLAN P10-04): what the self-improvement loop did, in four lists — learned (held past the canary
// window), trying (still inside it), every change, and what was reverted — each change with an undo while it is
// the scope's current state (`/api/v2/learning/*`).

import { el, region, toast } from "../shell/index.js";

export const LISTS = /** @type {const} */ ([
  ["learned", "Learned"],
  ["trying", "Trying"],
  ["changed", "Every change"],
  ["reverted", "Reverted"],
]);

/** The words of why a scope moved. @param {string} reason */
export function reasonText(reason) {
  return { promoted: "Promoted by the gate", rolled_back: "Rolled back by a monitor", owner: "Changed by you" }[reason] ?? reason;
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "learning");
  if (!host) return;
  const tabs = el("div", { class: "tabs", role: "tablist" });
  const body = el("ul", { class: "changes", "aria-label": "Changes" });
  host.append(el("h2", { text: "Learning" }), tabs, body);
  let current = "learned";

  for (const [name, label] of LISTS) {
    const b = el("button", { type: "button", role: "tab", "data-tab": name, "aria-selected": String(name === current), text: label });
    b.addEventListener("click", () => {
      current = name;
      for (const t of tabs.querySelectorAll("[data-tab]")) t.setAttribute("aria-selected", String(t.getAttribute("data-tab") === name));
      void refresh();
    });
    tabs.append(b);
  }

  /** @param {any} c */
  function row(c) {
    const kids = [
      el("strong", { text: c.scope }),
      el("span", { text: ` ${c.previous ?? "default"} → ${c.variant ?? "default"}` }),
      el("p", { class: "muted", text: `${reasonText(c.reason)} · ${new Date(c.at).toLocaleString()}` }),
    ];
    if (c.current) {
      const undo = el("button", { type: "button", text: "Undo" });
      undo.addEventListener("click", async () => {
        undo.setAttribute("disabled", "");
        try {
          await app.api.call("POST", `/api/v2/learning/${encodeURIComponent(c.id)}/undo`, { body: {} });
          toast(app, `${c.scope} is back to ${c.previous ?? "default"}`);
          void refresh();
        } catch (e) {
          undo.removeAttribute("disabled");
          toast(app, e instanceof Error ? e.message : String(e), "error");
        }
      });
      kids.push(undo);
    }
    return el("li", { class: "change", "data-change": c.id }, kids);
  }

  async function refresh() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", `/api/v2/learning/${current}`));
      const items = answer?.items ?? [];
      body.replaceChildren(...(items.length ? items.map(row) : [el("li", { class: "muted", text: "Nothing here yet." })]));
    } catch (e) {
      body.replaceChildren(el("li", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "learning") void refresh();
  });
}
