// The chat: a conversation with the hub (BUILD_PLAN P10-02). The composer stays at the bottom and keeps its draft
// across reloads; a question is answered first by the T0 card from live state (`GET /api/v2/ask`), and when a deeper
// answer is available it streams in after it.

import { renderMarkdown } from "../../core/markdown.js";
import { el, load, region, save, toast } from "../shell/index.js";

const DRAFT = "kordlet.draft.chat";

/** @param {import("../../app.js").App} app */
export function register(app) {
  const host = region(app, "chat");
  if (!host) return;
  const log = el("div", { class: "chat-log", "aria-live": "polite" });
  const form = /** @type {HTMLFormElement} */ (el("form", { class: "composer" }));
  const input = /** @type {HTMLTextAreaElement} */ (
    el("textarea", { name: "q", rows: "2", placeholder: "Ask how things are going, or what needs you…", "aria-label": "Message" })
  );
  input.value = load(DRAFT) ?? "";
  input.addEventListener("input", () => save(DRAFT, input.value));
  const send = el("button", { type: "submit", class: "primary", text: "Ask" });
  form.append(input, send);
  host.append(log, form);

  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      form.requestSubmit();
    }
  });
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    const q = input.value.trim();
    if (!q) return;
    log.append(el("div", { class: "msg msg-owner", text: q }));
    send.setAttribute("disabled", "");
    try {
      const card = await app.api.call("GET", `/api/v2/ask?q=${encodeURIComponent(q)}`);
      const answer = el("div", { class: "msg msg-hub" });
      answer.innerHTML = renderMarkdown(String(card?.text ?? ""));
      answer.append(el("p", { class: "source", text: `Answered from live state (${card?.tier ?? "T0"}).` }));
      if (card?.deeper && card.deeper.available === false && card.deeper.reason) {
        answer.append(el("p", { class: "source", text: String(card.deeper.reason) }));
      }
      log.append(answer);
      input.value = "";
      save(DRAFT, "");
    } catch (err) {
      toast(app, err instanceof Error ? err.message : String(err), "error");
    } finally {
      send.removeAttribute("disabled");
      log.scrollTop = log.scrollHeight;
    }
  });
}
