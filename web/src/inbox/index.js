// The needs-you inbox (BUILD_PLAN P10-02): every place the work waits for the owner, built from the stops and the
// approvals, each with one primary action. It is read again when the stream says something changed, never polled.

import { newKey } from "../../core/protocol.js";
import { el, region, toast } from "../shell/index.js";

/**
 * One inbox item: what it is about, why it waits, and its one action.
 * @typedef {{id: string, title: string, why: string, action: string, act: () => Promise<unknown>}} Item
 */

/**
 * The items of the inbox from the stops and approvals answers.
 * @param {any} stops @param {any} approvals @param {(method: string, path: string, body?: unknown) => Promise<unknown>} call
 * @returns {Item[]}
 */
export function items(stops, approvals, call) {
  /** @type {Item[]} */
  const out = [];
  for (const s of stops?.owner_stops ?? []) {
    if (!s.primary?.id) continue;
    out.push({
      id: `stop-${s.id}`,
      title: String(s.headline ?? "A run is waiting for you"),
      why: String(s.because ?? ""),
      action: String(s.primary.label ?? "Act"),
      act: () => call("POST", `/api/v2/stops/${encodeURIComponent(s.id)}/act`, { action: s.primary.id }),
    });
  }
  // A run that has an owner stop is listed once, with the stop's own action.
  const stopped = new Set((stops?.owner_stops ?? []).map((/** @type {any} */ s) => s.run_id));
  for (const s of stops?.stops ?? []) {
    if (!s.run_id || !s.job_id || stopped.has(s.run_id)) continue;
    out.push({
      id: `run-${s.run_id}`,
      title: String(s.task ?? s.headline ?? "A blocked run"),
      why: String(s.because ?? s.summary ?? ""),
      action: "Retry",
      // v1's retry names the step that stopped the run, and its own idempotency key.
      act: () =>
        call("POST", `/api/v1/runs/${encodeURIComponent(s.run_id)}/retry`, { job_id: s.job_id, idempotency_key: newKey() }),
    });
  }
  for (const a of approvals?.approvals ?? []) {
    // T3 and T4 are accepted only through the passkey ceremony.
    const passkey = a.tier === "T3" || a.tier === "T4";
    out.push({
      id: `approval-${a.id}`,
      title: String(a.subject ?? a.kind ?? "An approval"),
      why: String(a.preview ?? ""),
      action: passkey ? "Approve with a passkey" : "Approve",
      act: passkey
        ? () => {
            // The passkey assertion is made on the approval's own page, which shows exactly what it signs.
            globalThis.location.assign(`/app/approve.html?id=${encodeURIComponent(a.id)}`);
            // The page is leaving: nothing is done here, so nothing is reported as done.
            return new Promise(() => {});
          }
        : () => call("POST", `/api/v2/approvals/${encodeURIComponent(a.id)}/decide`, { accepted: true, channel: "web" }),
    });
  }
  return out;
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "inbox");
  if (!host) return;
  const list = el("ul", { class: "inbox" });
  host.append(el("h2", { text: "Needs you" }), list);
  let pending = false;

  async function refresh() {
    pending = false;
    /** @param {string} path */
    const get = (path) => app.api.call("GET", path).catch(() => null);
    const [stops, approvals] = await Promise.all([get("/api/v2/stops"), get("/api/v2/approvals")]);
    const all = items(stops, approvals, (m, p, b) => app.api.call(m, p, { body: b }));
    list.replaceChildren(
      ...(all.length
        ? all.map((item) => {
            const button = el("button", { type: "button", class: "primary", text: item.action });
            button.addEventListener("click", async () => {
              button.setAttribute("disabled", "");
              try {
                await item.act();
                toast(app, `${item.action}: done`);
                schedule();
              } catch (e) {
                button.removeAttribute("disabled");
                toast(app, e instanceof Error ? e.message : String(e), "error");
              }
            });
            return el("li", { class: "inbox-item", "data-item": item.id }, [
              el("div", { class: "inbox-text" }, [el("strong", { text: item.title }), el("p", { text: item.why })]),
              button,
            ]);
          })
        : [el("li", { class: "empty", text: "Nothing needs you." })]),
    );
    const badge = app.root?.querySelector('[data-badge="inbox"]');
    if (badge) badge.textContent = all.length ? String(all.length) : "";
  }

  function schedule() {
    if (pending) return;
    pending = true;
    setTimeout(() => void refresh(), 300);
  }

  app.store.subscribe((what) => {
    if (["board", "card", "run", "approval"].includes(what)) schedule();
  });
}
