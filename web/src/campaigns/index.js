// Campaigns (BUILD_PLAN P10-04): every campaign with its objective and status, and for the one chosen, the brief a
// session of it is told at its start — status, pointers, the trials not concluded, the open human actions and the
// invariants (`GET /api/v2/campaigns`, `/campaigns/<id>/brief`).

import { el, region } from "../shell/index.js";

/** The brief of a campaign as the route answers it. @param {any} b */
export function briefView(b) {
  /** @param {string} title @param {unknown[]} items @param {(x: any) => string} text */
  const list = (title, items, text) => [
    el("h4", { text: title }),
    items.length ? el("ul", {}, items.map((x) => el("li", { text: text(x) }))) : el("p", { class: "muted", text: "None." }),
  ];
  const pointers = Object.entries(b?.pointers ?? {});
  return el("div", { class: "brief" }, [
    el("p", { text: String(b?.objective ?? "") }),
    el("p", { class: "muted", text: `Status: ${b?.status ?? "unknown"}` }),
    ...list("Pointers", pointers, ([k, v]) => `${k}: ${v}`),
    ...list("Trials not concluded", b?.open_trials ?? [], (t) => `${t.id} · ${t.state}${t.next_state ? ` → ${t.next_state}` : ""}`),
    ...list("Waiting for you", b?.open_human_actions ?? [], (a) => String(a)),
    ...list("Invariants", b?.invariants ?? [], (i) => String(i)),
  ]);
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "campaigns");
  if (!host) return;
  const list = el("ul", { class: "campaigns", "aria-label": "Campaigns" });
  const detail = el("section", { class: "campaign-detail", "aria-live": "polite" });
  host.append(el("h2", { text: "Campaigns" }), list, detail);

  /** The campaign last chosen: an answer for an earlier choice is dropped. */
  let chosen = "";
  /** @param {string} id */
  async function show(id) {
    chosen = id;
    detail.replaceChildren(el("p", { class: "muted", text: "Loading…" }));
    try {
      const b = await app.api.call("GET", `/api/v2/campaigns/${encodeURIComponent(id)}/brief`);
      if (chosen === id) detail.replaceChildren(el("h3", { text: id }), briefView(b));
    } catch (e) {
      if (chosen === id) detail.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }

  async function refresh() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/campaigns"));
      const items = answer?.items ?? [];
      list.replaceChildren(
        ...(items.length
          ? items.map((/** @type {any} */ c) => {
              const b = el("button", { type: "button", class: "link", "data-campaign": c.id, text: c.id });
              b.addEventListener("click", () => void show(c.id));
              return el("li", { class: `campaign status-${c.status}` }, [b, el("span", { class: "muted", text: ` ${c.status} · ${c.objective}` })]);
            })
          : [el("li", { class: "muted", text: "No campaigns yet." })]),
      );
    } catch (e) {
      list.replaceChildren(el("li", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "campaigns") void refresh();
  });
}
