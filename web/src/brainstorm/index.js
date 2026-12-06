// Brainstorms: the drafts, and one draft as a conversation with the lead agent. A reply can carry attachments (PNG,
// JPEG, WebP and GIF images and PDFs): they are added by paste, drag and drop or the file picker, upload as soon as
// they are added, and go with the message as `attachments: [id, ...]`. Over `/api/v1/brainstorms`.

import { renderMarkdown } from "../../core/markdown.js";
import { newKey } from "../../core/protocol.js";
import { el, region, toast } from "../shell/index.js";
import { MAX_ATTACHMENTS, MAX_BYTES, formatSize } from "./attachments.js";
import { createBlobCache, renderSent } from "./sent.js";
import { createTray } from "./tray.js";

/** @typedef {import("../../app.js").App} App */

/** The words of a draft's status. @param {any} draft */
export function statusText(draft) {
  if (isThinking(draft)) return "The lead agent is replying";
  return (
    /** @type {Record<string, string>} */ ({
      ready: "Ready to add to To do",
      committed: "Added to To do",
      failed: "Needs a retry",
      idle: "Waiting for you",
    })[String(draft?.status)] ?? String(draft?.status ?? "")
  );
}

/** Whether the lead agent is working on a reply. @param {any} draft */
export function isThinking(draft) {
  return draft?.status === "thinking" || ["queued", "running"].includes(draft?.active_job?.status);
}

/** The references of a message's attachments, only the well-formed ones. @param {any} message */
export function attachmentsOf(message) {
  const refs = Array.isArray(message?.attachments) ? message.attachments : [];
  return refs.filter((/** @type {any} */ r) => r && typeof r.id === "string" && typeof r.name === "string");
}

/** @param {string} iso */
function clock(iso) {
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? "" : d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

/** @param {App} app */
export function register(app) {
  const host = region(app, "brainstorm");
  if (!host) return;
  const path = (/** @type {string} */ id) => `/api/v1/brainstorms/${encodeURIComponent(id)}`;
  /** @type {any[]} */
  let drafts = [];
  /** @type {string} */
  let selected = "";
  /** @type {Map<string, any>} */
  const loaded = new Map();
  /** @type {Map<string, ReturnType<typeof panel>>} */
  const panels = new Map();
  const cache = createBlobCache();
  /** @type {null | ReturnType<typeof setInterval>} */
  let timer = null;

  const list = el("ul", { class: "bs-items" });
  const nav = el("nav", { class: "bs-list", "aria-label": "Brainstorms" }, [list]);
  const none = el("p", { class: "muted", text: "Pick a brainstorm, or start one from the hub.", hidden: "" });
  const main = el("div", { class: "bs-main" }, [none]);
  const listError = el("p", { class: "error", role: "alert" });
  host.append(el("h2", { text: "Brainstorms" }), listError, el("div", { class: "bs-layout" }, [nav, main]));

  function drawList() {
    list.replaceChildren(
      ...(drafts.length
        ? drafts.map((d) => {
            const b = el("button", { type: "button", class: "bs-item", "data-draft": d.id }, [
              el("span", { class: "bs-item-title", text: String(d.title ?? d.id) }),
              el("span", { class: "bs-item-meta", text: `${d.project ?? ""} · ${statusText(loaded.get(d.id) ?? d)}` }),
            ]);
            if (d.id === selected) b.setAttribute("aria-current", "true");
            b.addEventListener("click", () => select(d.id));
            return el("li", {}, [b]);
          })
        : [el("li", { class: "muted", text: "No brainstorms yet." })]),
    );
  }

  /** @param {string} id */
  function select(id) {
    selected = id;
    drawList();
    for (const [k, p] of panels) p.node.hidden = k !== id;
    if (!panels.has(id)) {
      const p = panel(id);
      panels.set(id, p);
      main.append(p.node);
    }
    void refresh(id);
  }

  /** @param {any} draft */
  function apply(draft) {
    if (!draft?.id) return;
    loaded.set(draft.id, draft);
    const i = drafts.findIndex((d) => d.id === draft.id);
    if (i >= 0) drafts[i] = { ...drafts[i], ...draft };
    panels.get(draft.id)?.update(draft);
    drawList();
  }

  /** @param {string} id */
  async function refresh(id) {
    try {
      const draft = await app.api.call("GET", path(id));
      if (draft) apply(draft);
    } catch (e) {
      panels.get(id)?.fail(e instanceof Error ? e.message : String(e));
    }
  }

  async function refreshList() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", "/api/v1/brainstorms"));
      drafts = (answer?.drafts ?? []).filter((/** @type {any} */ d) => !d.deleted_at);
      listError.textContent = "";
      if (!drafts.some((d) => d.id === selected)) selected = drafts[0]?.id ?? "";
      drawList();
      none.hidden = !!selected;
      if (selected) select(selected);
    } catch (e) {
      listError.textContent = e instanceof Error ? e.message : String(e);
    }
  }

  /** The conversation and composer of one draft, built once so what is typed and attached survives a refresh. @param {string} id */
  function panel(id) {
    const head = el("header", { class: "bs-head" });
    const log = el("div", { class: "bs-log", role: "log", "aria-label": "Brainstorm conversation", "aria-live": "polite", tabindex: "0" });
    const tray = createTray({ draftId: id, onChange: () => sync(), onRemoved: () => input.focus() });
    const input = /** @type {HTMLTextAreaElement} */ (
      el("textarea", { class: "bs-input", rows: "2", maxlength: "12000", "aria-label": "Reply to the lead agent", placeholder: "Reply to the lead agent, or ask for changes to the plan…" })
    );
    const { input: fileInput, button: attach } = tray.picker();
    const send = el("button", { type: "submit", class: "primary bs-send", text: "Send" });
    const hint = el("p", { class: "bs-hint", id: `bs-hint-${id}` });
    const fault = el("p", { class: "error bs-fault", role: "alert" });
    const row = el("div", { class: "bs-row" }, [input, el("div", { class: "bs-buttons" }, [attach, send])]);
    const form = /** @type {HTMLFormElement} */ (el("form", { class: "bs-composer" }, [fault, tray.node, row, hint, fileInput]));
    const dropHint = el("div", { class: "att-drop-hint", "aria-hidden": "true" }, [
      el("strong", { text: "Drop to attach" }),
      el("span", { text: `Images and PDFs, up to ${MAX_ATTACHMENTS} per message, ${formatSize(MAX_BYTES)} each` }),
    ]);
    const chat = el("section", { class: "bs-chat", "aria-label": "Conversation" }, [log, form, dropHint]);
    const node = el("div", { class: "bs-panel", "data-panel": id }, [head, chat]);
    tray.bindDrop(chat);
    tray.bindPaste(input);
    input.setAttribute("aria-describedby", hint.id);

    let sending = false;
    let signature = "";
    /** @type {{signature: string, key: string} | null} */
    let pending = null;
    /** @type {any} */
    let draft = loaded.get(id) ?? drafts.find((d) => d.id === id) ?? {};

    /** Send is off while an upload is in flight or failed, while the agent replies, and with nothing to send. */
    function sync() {
      const thinking = isThinking(draft);
      const empty = !input.value.trim() && tray.count() === 0;
      const blocker = tray.blocker();
      send.toggleAttribute("disabled", sending || !!blocker || thinking || empty);
      hint.textContent = blocker || (thinking ? "The lead agent is replying; you can send once it has." : "");
      input.placeholder = draft.status === "committed" ? "Ask about the created tasks (read-only)…" : thinking ? "The lead agent is replying…" : "Reply to the lead agent, or ask for changes to the plan…";
    }
    input.addEventListener("input", sync);
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
        e.preventDefault();
        form.requestSubmit();
      }
    });

    form.addEventListener("submit", async (e) => {
      e.preventDefault();
      if (send.hasAttribute("disabled")) return;
      const text = input.value.trim();
      const ids = tray.ids();
      /** @type {Record<string, unknown>} */
      const body = { text, revision: draft.revision };
      if (ids.length) body.attachments = ids;
      // A retry of the same message reuses its key, so the server does it once.
      const sig = JSON.stringify([text, ids, draft.revision]);
      if (!pending || pending.signature !== sig) pending = { signature: sig, key: newKey() };
      body.idempotency_key = pending.key;
      sending = true;
      fault.textContent = "";
      sync();
      try {
        const answer = await app.api.call("POST", `${path(id)}/messages`, { body, key: pending.key });
        pending = null;
        input.value = "";
        tray.clear();
        if (answer && Array.isArray(answer.messages)) apply(answer);
        else await refresh(id);
      } catch (err) {
        fault.textContent = `${err instanceof Error ? err.message : String(err)} Your message and files are kept; sending again repeats the same request.`;
      } finally {
        sending = false;
        sync();
      }
    });

    /** @param {any} next */
    function update(next) {
      draft = next;
      const sig = JSON.stringify([next.title, next.status, next.messages]);
      if (sig !== signature) {
        const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 80;
        signature = sig;
        head.replaceChildren(
          el("h3", { class: "bs-title", text: String(next.title ?? next.id) }),
          el("span", { class: "bs-status", text: statusText(next) }),
        );
        log.replaceChildren(...(next.messages ?? []).map(message));
        if (!(next.messages ?? []).length) log.append(el("p", { class: "muted", text: "No messages yet." }));
        if (atBottom) log.scrollTop = log.scrollHeight;
      }
      sync();
    }

    /** @param {any} m */
    function message(m) {
      const mine = m.role === "user";
      const who = mine ? "You" : m.role === "system" ? "Kordlet" : "Lead agent";
      const node = el("div", { class: `msg bs-msg ${mine ? "msg-owner" : "msg-hub"}`, "data-role": String(m.role) }, [
        el("div", { class: "bs-msg-meta" }, [el("span", { class: "bs-msg-who", text: who }), el("time", { text: clock(m.created_at) })]),
      ]);
      if (m.text) {
        const text = el("div", { class: "bs-msg-text" });
        if (mine) text.textContent = String(m.text);
        else text.innerHTML = renderMarkdown(String(m.text));
        node.append(text);
      }
      const refs = attachmentsOf(m);
      if (refs.length) node.append(renderSent(id, refs, cache, (t) => toast(app, t, "error")));
      return node;
    }

    /** @param {string} text */
    function fail(text) {
      fault.textContent = text;
    }
    update(draft);
    return { node, update, fail, tray, input };
  }

  app.store.subscribe((what, name) => {
    if (what !== "area") return;
    if (timer) clearInterval(timer);
    timer = null;
    if (name !== "brainstorm") return;
    void refreshList();
    timer = setInterval(() => {
      if (selected && !document.hidden) void refresh(selected);
    }, 5000);
  });
}
