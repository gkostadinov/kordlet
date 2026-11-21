// The needs-you inbox (BUILD_PLAN P10-02): every place the work waits for the owner, built from the stops and the
// approvals, each with one primary action. It is read again when the stream says something changed, never polled.
// A stop that names a default (a recovery ladder's, `recovery_ladders`) says what Kordlet does by itself and when if
// nobody answers, and keeps its other buttons (Retry, Cancel) beside the primary "<default> now".

import { newKey } from "../../core/protocol.js";
import { actBody, actPath, defaultLine, stopButtons } from "../../core/stops.js";
import { el, region, toast } from "../shell/index.js";

/**
 * One inbox item: what it is about, why it waits, its one primary action, and, for a stop, its other buttons and what
 * happens by itself if nobody answers.
 * @typedef {{label: string, act: () => Promise<unknown>}} More
 * @typedef {{id: string, title: string, why: string, action: string, act: () => Promise<unknown>, next?: string | null,
 *   more?: More[]}} Item
 */

/**
 * The items of the inbox from the stops and approvals answers, at `nowMs`.
 * @param {any} stops @param {any} approvals @param {(method: string, path: string, body?: unknown) => Promise<unknown>} call
 * @param {number} [nowMs]
 * @returns {Item[]}
 */
export function items(stops, approvals, call, nowMs = Date.now()) {
  /** @type {Item[]} */
  const out = [];
  for (const s of stops?.owner_stops ?? []) {
    const [primary, ...secondary] = stopButtons(s);
    if (!primary) continue;
    const path = actPath(String(s.id));
    out.push({
      id: `stop-${s.id}`,
      title: String(s.headline ?? "A run is waiting for you"),
      why: String(s.because ?? ""),
      action: primary.label,
      act: () => call("POST", path, actBody(primary)),
      next: defaultLine(s, nowMs),
      more: secondary.map((b) => ({ label: b.label, act: () => call("POST", path, actBody(b)) })),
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
  /** The last answers read, so the time left to a default is redrawn each minute without reading them again. */
  /** @type {[any, any]} */
  let last = [null, null];

  /**
   * One button of a row; while one of the row's buttons acts, all of them are held.
   * @param {string} label @param {() => Promise<unknown>} act @param {string} cls @param {HTMLElement[]} row
   */
  function button(label, act, cls, row) {
    const b = el("button", { type: "button", class: cls, text: label });
    b.addEventListener("click", async () => {
      for (const x of row) x.setAttribute("disabled", "");
      try {
        await act();
        toast(app, `${label}: done`);
        schedule();
      } catch (e) {
        for (const x of row) x.removeAttribute("disabled");
        toast(app, e instanceof Error ? e.message : String(e), "error");
      }
    });
    return b;
  }

  function draw() {
    const all = items(last[0], last[1], (m, p, b) => app.api.call(m, p, { body: b }));
    list.replaceChildren(
      ...(all.length
        ? all.map((item) => {
            /** @type {HTMLElement[]} */
            const row = [];
            row.push(button(item.action, item.act, "primary", row));
            for (const m of item.more ?? []) row.push(button(m.label, m.act, "secondary", row));
            const text = [el("strong", { text: item.title }), el("p", { text: item.why })];
            if (item.next) text.push(el("p", { class: "inbox-default", text: item.next }));
            return el("li", { class: "inbox-item", "data-item": item.id }, [
              el("div", { class: "inbox-text" }, text),
              el("div", { class: "inbox-actions" }, row),
            ]);
          })
        : [el("li", { class: "empty", text: "Nothing needs you." })]),
    );
    const badge = app.root?.querySelector('[data-badge="inbox"]');
    if (badge) badge.textContent = all.length ? String(all.length) : "";
  }

  async function refresh() {
    pending = false;
    /** @param {string} path */
    const get = (path) => app.api.call("GET", path).catch(() => null);
    last = await Promise.all([get("/api/v2/stops"), get("/api/v2/approvals")]);
    draw();
  }

  function schedule() {
    if (pending) return;
    pending = true;
    setTimeout(() => void refresh(), 300);
  }

  // The time left to a default counts down while the page is open, from the answers already read.
  setInterval(() => {
    if ((last[0]?.owner_stops ?? []).some((/** @type {any} */ s) => s?.default)) draw();
  }, 60_000);

  app.store.subscribe((what) => {
    if (["board", "card", "run", "approval"].includes(what)) schedule();
  });
}
