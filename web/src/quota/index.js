// Quota (BUILD_PLAN P10-03): each account's windows, how much is used and when it resets, and the share kept for
// the owner (`GET /api/v2/accounts`). Subscriptions are shown in shares of their windows, never in money.

import { el, region } from "../shell/index.js";

/** When a window resets, in words relative to now. @param {string | null | undefined} at @param {number} [now] */
export function resetsIn(at, now = Date.now()) {
  if (!at) return "reset time unknown";
  const ms = Date.parse(at) - now;
  if (!Number.isFinite(ms)) return "reset time unknown";
  if (ms <= 0) return "resets now";
  const m = Math.round(ms / 60_000);
  if (m < 60) return `resets in ${m}m`;
  const h = Math.floor(m / 60);
  return h < 48 ? `resets in ${h}h ${m % 60}m` : `resets in ${Math.round(h / 24)}d`;
}

/** @param {any} w */
function windowRow(w) {
  const used = typeof w.utilization_pct === "number" ? Math.max(0, Math.min(100, w.utilization_pct)) : null;
  const meter = el("meter", { min: "0", max: "100", value: String(used ?? 0), "aria-label": `${w.name} used` });
  return el("li", { class: "quota-window", "data-window": String(w.name) }, [
    el("span", { class: "quota-name", text: String(w.name) }),
    meter,
    el("span", {
      class: "quota-text",
      text: `${used === null ? "use unknown" : `${Math.round(used)}% used`} · ${resetsIn(w.resets_at)}${w.reserved_pct ? ` · ${Math.round(w.reserved_pct)}% kept for you` : ""}`,
    }),
  ]);
}

/** The accounts as the route answers them. @param {any[]} accounts */
export function accountsView(accounts) {
  if (!accounts.length) return el("p", { class: "muted", text: "No accounts are pooled yet." });
  return el(
    "div",
    { class: "accounts" },
    accounts.map((a) =>
      el("section", { class: "account", "data-account": String(a.id) }, [
        el("h3", { text: `${a.id} · ${a.provider}` }),
        el("p", { class: "muted", text: a.cost_basis === "subscription" ? "Subscription" : String(a.cost_basis ?? "") }),
        el("ul", { class: "quota-windows" }, (a.windows ?? []).map(windowRow)),
      ]),
    ),
  );
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "quota");
  if (!host) return;
  const refresh = el("button", { type: "button", text: "Refresh" });
  const body = el("div", {}, [el("p", { class: "muted", text: "Loading…" })]);
  host.append(el("h2", { text: "Quota" }), refresh, body);
  async function load() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v2/accounts"));
      body.replaceChildren(accountsView(Array.isArray(answer?.accounts) ? answer.accounts : []));
    } catch (e) {
      body.replaceChildren(el("p", { class: "error", text: e instanceof Error ? e.message : String(e) }));
    }
  }
  refresh.addEventListener("click", () => void load());
  app.store.subscribe((what, id) => {
    if (what === "area" && id === "quota") void load();
  });
  void load();
}
