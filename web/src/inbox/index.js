// The needs-you inbox (BUILD_PLAN P10-02): every place the work waits for the owner, built from the stops and the
// approvals, each with one primary action. It is read again when the stream says something changed, never polled.
// A stop that names a default (a recovery ladder's, `recovery_ladders`) says what Kordlet does by itself and when if
// nobody answers, and keeps its other buttons (Retry, Cancel) beside the primary "<default> now". The stops nobody
// answered past their pushed reminders (the daily digest, `GET /api/v2/stops/digest`) are listed first, under "Still
// waiting after reminders", with how long each has been open and when the last digest went, and only there.

import { newKey } from "../../core/protocol.js";
import { actBody, actPath, defaultLine, digestSection, stopButtons } from "../../core/stops.js";
import { appApprovalFacts, appDecisionChoices, appDecisionRequest, requestApprovalFacts } from "../../core/computer-use-request.js";
import { el, region, toast } from "../shell/index.js";

/**
 * One inbox item: what it is about, why it waits, its one primary action, and, for a stop, its other buttons and what
 * happens by itself if nobody answers.
 * @typedef {{label: string, act: () => Promise<unknown>}} More
 * @typedef {{id: string, title: string, why: string, action: string, act: () => Promise<unknown>, next?: string | null,
 *   more?: More[], facts?: string, scope?: {level: string, apps: string[], sites: string[]}}} Item
 */

/**
 * The items of the inbox from the stops and approvals answers, at `nowMs`.
 * @param {any} stops @param {any} approvals @param {(method: string, path: string, body?: unknown) => Promise<unknown>} call
 * @param {number} [nowMs] @param {Set<string>} [skip] the owner stops listed elsewhere already (the digest's)
 * @returns {Item[]}
 */
export function items(stops, approvals, call, nowMs = Date.now(), skip = new Set()) {
  /** @type {Item[]} */
  const out = [];
  for (const s of stops?.owner_stops ?? []) {
    if (skip.has(String(s?.id))) continue;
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
    // An app a card's step asks to use on a machine (COMPUTER-USE-REQUEST-01): approve it once, approve it and allow
    // it on that machine for every card, or decline it, on the machine's own decide route.
    const app = appApprovalFacts(a);
    if (app) {
      const [once, ...others] = appDecisionChoices(app);
      /** @param {"once" | "allow" | "decline"} choice */
      const decide = (choice) => {
        const r = appDecisionRequest(app.workerId, String(a.id), choice, "web");
        return call(r.method, r.path, r.body);
      };
      out.push({
        id: `approval-${a.id}`,
        title: `Computer use: ${app.app} on ${app.machine}`,
        why: app.text,
        action: once.label,
        act: () => decide("once"),
        more: others.map((c) => ({ label: c.label, act: () => decide(c.id) })),
      });
      continue;
    }
    const request = requestApprovalFacts(a);
    // T3 and T4 are accepted only through the passkey ceremony.
    const passkey = a.tier === "T3" || a.tier === "T4";
    out.push({
      id: `approval-${a.id}`,
      title: request ? `Computer use for ${request.title ? `“${request.title}”` : `card ${request.cardId}`}` : String(a.subject ?? a.kind ?? "An approval"),
      why: request ? `${request.summary}${request.requestedBy ? ` · asked by ${request.requestedBy}` : ""}` : String(a.preview ?? ""),
      ...(request?.level ? { scope: { level: request.label, apps: request.apps, sites: request.sites } } : {}),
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

/**
 * The digest section from the digest and stops answers, at `nowMs`: its title, its stops as inbox items (each with
 * what the digest says about it in `facts`) and when the last digest went; `null` when the digest could not be read.
 * @param {any} answer @param {any} stops @param {(method: string, path: string, body?: unknown) => Promise<unknown>} call
 * @param {number} [nowMs]
 * @returns {{title: string, last: string, ids: Set<string>, items: Item[]} | null}
 */
export function digest(answer, stops, call, nowMs = Date.now()) {
  const section = digestSection(answer, stops, nowMs);
  if (!section) return null;
  return {
    title: section.title,
    last: section.last,
    ids: new Set(section.stops.map((s) => s.id)),
    items: section.stops.map((s) => {
      const [primary, ...secondary] = s.buttons;
      const path = actPath(s.id);
      return {
        id: `stop-${s.id}`,
        title: s.title,
        why: s.why,
        facts: s.facts,
        action: primary.label,
        act: () => call("POST", path, actBody(primary)),
        next: s.next,
        more: secondary.map((b) => ({ label: b.label, act: () => call("POST", path, actBody(b)) })),
      };
    }),
  };
}

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "inbox");
  if (!host) return;
  const list = el("ul", { class: "inbox" });
  // The daily digest's stops come first, so they are at the top of the inbox.
  const digestTitle = el("h3", { text: "" });
  const digestLast = el("p", { class: "inbox-digest-last", text: "" });
  const digestList = el("ul", { class: "inbox" });
  const digestHost = el("section", { class: "inbox-digest", "data-section": "digest", hidden: "" }, [
    digestTitle,
    digestLast,
    digestList,
  ]);
  host.append(el("h2", { text: "Needs you" }), digestHost, list);
  let pending = false;
  /** The last answers read, so the time left to a default is redrawn each minute without reading them again. */
  /** @type {[any, any, any]} */
  let last = [null, null, null];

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

  /** One row of the inbox. @param {Item} item */
  function rowOf(item) {
    /** @type {HTMLElement[]} */
    const row = [];
    row.push(button(item.action, item.act, "primary", row));
    for (const m of item.more ?? []) row.push(button(m.label, m.act, "secondary", row));
    const text = [el("strong", { text: item.title })];
    if (item.facts) text.push(el("p", { class: "inbox-facts", text: item.facts }));
    text.push(el("p", { text: item.why }));
    if (item.scope) {
      const scope = item.scope;
      text.push(el("p", { text: `Level: ${scope.level}` }));
      for (const [label, entries] of /** @type {[string, string[]][]} */ ([["Apps", scope.apps], ["Sites", scope.sites]])) {
        text.push(el("div", {}, [el("span", { text: `${label}:` }), entries.length
          ? el("ul", { "aria-label": label }, entries.map((entry) => el("li", { text: entry })))
          : el("span", { text: " None" })]));
      }
    }
    if (item.next) text.push(el("p", { class: "inbox-default", text: item.next }));
    return el("li", { class: "inbox-item", "data-item": item.id }, [
      el("div", { class: "inbox-text" }, text),
      el("div", { class: "inbox-actions" }, row),
    ]);
  }

  function draw() {
    /** @param {string} m @param {string} p @param {unknown} [b] */
    const call = (m, p, b) => app.api.call(m, p, { body: b });
    const section = digest(last[2], last[0], call);
    // A digest that could not be read hides its section, and its stops are then listed with the rest; a digest with
    // no stop in it has nothing to show.
    const all = items(last[0], last[1], call, Date.now(), section?.ids);
    if (section?.items.length) {
      digestTitle.textContent = section.title;
      digestLast.textContent = section.last;
      digestList.replaceChildren(...section.items.map(rowOf));
      digestHost.removeAttribute("hidden");
    } else {
      digestHost.setAttribute("hidden", "");
    }
    const count = all.length + (section?.items.length ?? 0);
    list.replaceChildren(
      ...(all.length
        ? all.map(rowOf)
        : [el("li", { class: "empty", text: count ? "Nothing else needs you." : "Nothing needs you." })]),
    );
    const badge = app.root?.querySelector('[data-badge="inbox"]');
    if (badge) badge.textContent = count ? String(count) : "";
  }

  async function refresh() {
    pending = false;
    /** @param {string} path */
    const get = (path) => app.api.call("GET", path).catch(() => null);
    last = await Promise.all([get("/api/v2/stops"), get("/api/v2/approvals"), get("/api/v2/stops/digest")]);
    draw();
  }

  function schedule() {
    if (pending) return;
    pending = true;
    setTimeout(() => void refresh(), 300);
  }

  // The time left to a default counts down while the page is open, from the answers already read.
  setInterval(() => {
    // How long a digest stop has been open, and since when the last digest went, grow with the clock too.
    if (last[2]?.stops?.length || (last[0]?.owner_stops ?? []).some((/** @type {any} */ s) => s?.default)) draw();
  }, 60_000);

  app.store.subscribe((what) => {
    if (["board", "card", "run", "approval"].includes(what)) schedule();
  });
}
