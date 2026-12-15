// A card that waits on earlier tasks: why it waits, and, when an earlier task will never finish (it is in Trash or
// its run was cancelled), the owner's way to go on without it. The controller offers that way as the card's attention
// action `start-without-waiting`; this page shows it with its confirmation and sends it as offered.

import { newKey } from "../../core/protocol.js";
import { el, toast } from "../shell/index.js";

const ID = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const PATH = /^\/api\/v1\/cards\/([A-Za-z0-9][A-Za-z0-9_.-]{0,95})\/start-without-waiting$/;

/**
 * @typedef {{cardId: string, prerequisite: string, label: string, confirm: string, title: string, explanation: string}} WaitSkip
 * `cardId` is the card that stops waiting: this one, or the one between it and the earlier task.
 */

/**
 * The "Start without waiting" offer of a waiting card (the v1 card, as `GET /api/v1/cards/<id>` answers it), or `null`.
 * Only a well-formed offer counts: a POST to a card's own route, naming one card.
 * @param {any} card @returns {WaitSkip | null}
 */
export function waitSkip(card) {
  if (!card || card.status !== "waiting_dependencies" || card.deleted_at || card.restore_paused || card.read_only) return null;
  const attention = card.attention;
  const actions = Array.isArray(attention?.actions) ? attention.actions : [];
  const action = actions.find((/** @type {any} */ a) => a && a.id === "start-without-waiting");
  const match = action && action.method === "POST" && typeof action.path === "string" ? PATH.exec(action.path) : null;
  const prerequisite = action?.body?.prerequisite;
  if (!match || typeof prerequisite !== "string" || !ID.test(prerequisite)) return null;
  return {
    cardId: match[1],
    prerequisite,
    label: String(action.label || "Start without waiting"),
    confirm: String(
      action.confirm || "Kordlet stops waiting for the earlier task and plans this one from its target branch as it is now.",
    ),
    title: String(attention.title || "An earlier task stopped"),
    explanation: String(attention.explanation || ""),
  };
}

/**
 * Sends the offer: the card stops waiting for that prerequisite. `key` is kept by the caller across a retry.
 * @param {(method: string, path: string, o: {body?: any, key?: string}) => Promise<any>} call
 * @param {WaitSkip} skip @param {string} key
 */
export function startWithoutWaiting(call, skip, key) {
  return call("POST", `/api/v1/cards/${encodeURIComponent(skip.cardId)}/start-without-waiting`, {
    body: { prerequisite: skip.prerequisite, idempotency_key: key },
    key,
  });
}

/**
 * The panel of card `cardId`: hidden unless the card waits on earlier tasks.
 * @param {import("../../app.js").App} app @param {string} cardId
 */
export function waitingPanel(app, cardId) {
  const box = el("section", { class: "waiting", hidden: "", "aria-label": "Earlier tasks" });
  let closed = false;

  async function refresh() {
    try {
      const card = await app.api.call("GET", `/api/v1/cards/${encodeURIComponent(cardId)}`);
      if (!closed) render(card);
    } catch {
      if (!closed) box.hidden = true;
    }
  }

  /** @param {any} card */
  function render(card) {
    if (card?.status !== "waiting_dependencies") {
      box.hidden = true;
      box.replaceChildren();
      return;
    }
    box.hidden = false;
    const skip = waitSkip(card);
    if (!skip) {
      const reason = card.dependency_blocked_reason || "This task starts when the tasks it depends on are done.";
      box.replaceChildren(el("p", { class: "muted", text: String(reason) }));
      return;
    }
    const text = el("p", { text: skip.explanation });
    const start = el("button", { type: "button", class: "primary", text: skip.label });
    const keep = el("button", { type: "button", class: "link", text: "Keep waiting", hidden: "" });
    const status = el("span", { class: "muted", role: "status" });
    // One key for this offer, so a retry after a lost answer is the same request.
    const key = newKey();
    let confirming = false;
    start.addEventListener("click", async () => {
      if (!confirming) {
        confirming = true;
        text.textContent = skip.confirm;
        keep.hidden = false;
        return;
      }
      start.setAttribute("disabled", "");
      keep.setAttribute("disabled", "");
      status.textContent = "Starting…";
      try {
        await startWithoutWaiting(app.api.call, skip, key);
        if (closed) return;
        status.textContent = "";
        toast(app, "No longer waits for the earlier task");
        await refresh();
      } catch (e) {
        status.textContent = e instanceof Error ? e.message : String(e);
        toast(app, status.textContent, "error");
        start.removeAttribute("disabled");
        keep.removeAttribute("disabled");
      }
    });
    keep.addEventListener("click", () => {
      confirming = false;
      text.textContent = skip.explanation;
      keep.hidden = true;
      status.textContent = "";
    });
    box.replaceChildren(el("h3", { text: skip.title }), text, el("div", { class: "waiting-actions" }, [start, keep, status]));
  }

  void refresh();
  return {
    el: box,
    refresh,
    close() {
      closed = true;
    },
  };
}
