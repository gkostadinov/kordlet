// Brainstorms: the drafts, and one draft as a conversation with the lead agent. A reply can carry attachments (PNG,
// JPEG, WebP and GIF images and PDFs): they are added by paste, drag and drop or the file picker, upload as soon as
// they are added, and go with the message as `attachments: [id, ...]`. The owner can move a draft to Trash, after a
// confirmation, and restore it from Trash. Over `/api/v1/brainstorms`.

import { renderMarkdown } from "../../core/markdown.js";
import { newKey } from "../../core/protocol.js";
import { el, region, toast } from "../shell/index.js";
import { MAX_ATTACHMENTS, MAX_BYTES, formatSize } from "./attachments.js";
import { DELETE_CONFIRM, createLifecycle, isDeleted, listPath } from "./lifecycle.js";
import { createBlobCache, renderSent } from "./sent.js";
import { createTray } from "./tray.js";
import { renderIdea } from "./idea.js";

/** @typedef {import("../../app.js").App} App */

/** The words of a draft's status. @param {any} draft */
export function statusText(draft) {
  if (isDeleted(draft)) return "In Trash";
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

/** When a draft went to Trash, in words. @param {any} draft */
export function deletedText(draft) {
  const d = new Date(String(draft?.deleted_at ?? ""));
  return Number.isNaN(d.getTime()) ? "Deleted" : `Deleted ${d.toLocaleString([], { dateStyle: "medium", timeStyle: "short" })}`;
}

/** @param {unknown} e */
const words = (e) => (e instanceof Error ? e.message : String(e));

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
  /** Whether the list shows Trash instead of the drafts. */
  let trashOpen = false;
  /** The drafts in Trash; `null` until Trash is first read. @type {any[] | null} */
  let trash = null;
  /** The drafts whose restore is in flight. @type {Set<string>} */
  const restoring = new Set();
  const lifecycle = createLifecycle((method, p, o) => app.api.call(method, p, o), newKey);

  const list = el("ul", { class: "bs-items" });
  const trashToggle = el("button", { type: "button", class: "bs-trash-toggle", "aria-pressed": "false", text: "Trash" });
  const nav = el("nav", { class: "bs-list", "aria-label": "Brainstorms" }, [el("div", { class: "bs-list-head" }, [trashToggle]), list]);
  const none = el("p", { class: "muted", text: "Pick a brainstorm, or start one from the hub.", hidden: "" });
  const trashNote = el("p", {
    class: "muted bs-trash-note",
    hidden: "",
    text: "Deleted brainstorms keep their conversation, plan and attachments. Restore one to bring it back as it was; a planning round the delete stopped can be retried after.",
  });
  const main = el("div", { class: "bs-main" }, [none, trashNote]);
  const listError = el("p", { class: "error", role: "alert" });
  host.append(el("h2", { text: "Brainstorms" }), listError, el("div", { class: "bs-layout" }, [nav, main]));

  trashToggle.addEventListener("click", () => {
    trashOpen = !trashOpen;
    listError.textContent = "";
    show();
    void (trashOpen ? refreshTrash() : refreshList());
  });

  /** Shows the list and the main area for the view: the drafts with the selected one, or Trash. */
  function show() {
    trashToggle.textContent = trashOpen ? "Back to brainstorms" : "Trash";
    trashToggle.setAttribute("aria-pressed", String(trashOpen));
    trashNote.hidden = !trashOpen;
    none.hidden = trashOpen || !!selected;
    for (const [k, p] of panels) p.node.hidden = trashOpen || k !== selected;
    drawList();
  }

  /** @param {any} d */
  function trashItem(d) {
    const title = String(d.title ?? d.id);
    const busy = restoring.has(d.id);
    const restore = el("button", { type: "button", class: "bs-restore", "aria-label": `Restore ${title}`, text: busy ? "Restoring…" : "Restore" });
    if (busy) restore.setAttribute("disabled", "");
    restore.addEventListener("click", () => void restoreDraft(d.id));
    return el("li", {}, [
      el("div", { class: "bs-trash-item", "data-draft": d.id }, [
        el("span", { class: "bs-item-title", text: title }),
        el("span", { class: "bs-item-meta", text: `${d.project ?? ""} · ${deletedText(d)}` }),
        restore,
      ]),
    ]);
  }

  function drawList() {
    if (trashOpen) {
      const empty = trash === null ? "Loading Trash…" : "Trash is empty.";
      list.replaceChildren(...(trash?.length ? trash.map(trashItem) : [el("li", { class: "muted", text: empty })]));
      return;
    }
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
    if (!panels.has(id)) {
      const p = panel(id);
      panels.set(id, p);
      main.append(p.node);
    }
    show();
    void refresh(id);
  }

  /** @param {any} draft */
  function apply(draft) {
    if (!draft?.id) return;
    lifecycle.observe(draft);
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
      const answer = /** @type {any} */ (await app.api.call("GET", listPath()));
      drafts = (answer?.drafts ?? []).filter((/** @type {any} */ d) => !isDeleted(d));
      for (const d of drafts) lifecycle.observe(d);
      listError.textContent = "";
      if (!drafts.some((d) => d.id === selected)) selected = drafts[0]?.id ?? "";
      if (selected) select(selected);
      else show();
    } catch (e) {
      listError.textContent = words(e);
    }
  }

  async function refreshTrash() {
    try {
      const answer = /** @type {any} */ (await app.api.call("GET", listPath(true)));
      const read = /** @type {any[]} */ ((answer?.drafts ?? []).filter(isDeleted));
      for (const d of read) lifecycle.observe(d);
      trash = read;
      listError.textContent = "";
    } catch (e) {
      trash ??= [];
      listError.textContent = words(e);
    }
    drawList();
  }

  /** A draft the owner moved to Trash leaves the list, and its panel goes with what was typed in it. @param {any} gone */
  function removed(gone) {
    const id = String(gone.id);
    drafts = drafts.filter((d) => d.id !== id);
    loaded.delete(id);
    const p = panels.get(id);
    p?.tray.destroy();
    p?.node.remove();
    panels.delete(id);
    if (trash) trash = [gone, ...trash.filter((d) => d.id !== id)];
    toast(app, `“${String(gone.title ?? id)}” moved to Trash. You can restore it from Trash.`);
    if (selected === id) selected = drafts[0]?.id ?? "";
    if (selected) select(selected);
    else show();
    /** @type {HTMLElement} */ (list.querySelector("[aria-current]") ?? trashToggle).focus();
  }

  /** Brings a draft back from Trash; it is selected when the owner goes back to the drafts. @param {string} id */
  async function restoreDraft(id) {
    if (restoring.has(id)) return;
    restoring.add(id);
    drawList();
    panels.get(id)?.sync();
    try {
      const back = await lifecycle.request(id, "restore");
      trash = trash?.filter((d) => d.id !== id) ?? null;
      if (!drafts.some((d) => d.id === id)) drafts = [back, ...drafts];
      selected = id;
      apply(back);
      toast(app, `“${String(back.title ?? id)}” restored. It is back in Brainstorms.`);
    } catch (e) {
      const text = `${words(e)} Restoring again repeats the same request.`;
      if (trashOpen) listError.textContent = text;
      else panels.get(id)?.fail(text);
    } finally {
      restoring.delete(id);
      panels.get(id)?.sync();
      show();
    }
  }

  /** The conversation and composer of one draft, built once so what is typed and attached survives a refresh. @param {string} id */
  function panel(id) {
    const head = el("header", { class: "bs-head" });
    // A committed plan's idea: its branch, progress and pull request, read-only (docs/v2/ideas.md).
    const idea = el("div", { class: "bs-idea-host" });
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
    // Delete asks first, in place; while the draft is in Trash the header offers Restore and nothing can be sent.
    const remove = el("button", { type: "button", class: "bs-delete", text: "Delete" });
    const restore = el("button", { type: "button", class: "bs-restore", text: "Restore" });
    const confirmDelete = el("button", { type: "button", class: "bs-confirm-delete", text: "Move to Trash" });
    const keep = el("button", { type: "button", text: "Keep" });
    const confirmFault = el("p", { class: "error bs-fault", role: "alert" });
    const confirm = el("div", { class: "bs-confirm", role: "group", "aria-label": "Delete this brainstorm", hidden: "" }, [
      el("p", { text: DELETE_CONFIRM }),
      confirmFault,
      el("div", { class: "bs-confirm-buttons" }, [confirmDelete, keep]),
    ]);
    const node = el("div", { class: "bs-panel", "data-panel": id }, [head, idea, confirm, chat]);
    tray.bindDrop(chat);
    tray.bindPaste(input);
    input.setAttribute("aria-describedby", hint.id);

    let sending = false;
    let deleting = false;
    let signature = "";
    let ideaSignature = "";
    /** @type {{signature: string, key: string} | null} */
    let pending = null;
    /** @type {any} */
    let draft = loaded.get(id) ?? drafts.find((d) => d.id === id) ?? {};

    /** @param {boolean} open */
    function asking(open) {
      confirm.hidden = !open;
      confirmFault.textContent = "";
      (open ? keep : remove).focus();
    }
    remove.addEventListener("click", () => asking(true));
    keep.addEventListener("click", () => asking(false));
    confirm.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && !deleting) asking(false);
    });
    confirmDelete.addEventListener("click", async () => {
      if (deleting) return;
      deleting = true;
      confirmFault.textContent = "";
      sync();
      try {
        removed(await lifecycle.request(id, "delete"));
      } catch (err) {
        confirmFault.textContent = `${words(err)} Moving it again repeats the same request.`;
      } finally {
        deleting = false;
        sync();
      }
    });
    restore.addEventListener("click", () => void restoreDraft(id));

    /** Send is off while an upload is in flight or failed, while the agent replies, in Trash, and with nothing to send. */
    function sync() {
      const thinking = isThinking(draft);
      const gone = isDeleted(draft);
      const empty = !input.value.trim() && tray.count() === 0;
      const blocker = tray.blocker();
      send.toggleAttribute("disabled", sending || gone || !!blocker || thinking || empty);
      attach.toggleAttribute("disabled", gone);
      input.toggleAttribute("disabled", gone);
      confirmDelete.toggleAttribute("disabled", deleting);
      keep.toggleAttribute("disabled", deleting);
      confirmDelete.textContent = deleting ? "Moving to Trash…" : "Move to Trash";
      restore.toggleAttribute("disabled", restoring.has(id));
      hint.textContent = gone ? "This brainstorm is in Trash. Restore it to continue." : blocker || (thinking ? "The lead agent is replying; you can send once it has." : "");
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
      const sig = JSON.stringify([next.title, next.status, next.deleted_at ?? null, next.messages]);
      if (sig !== signature) {
        const atBottom = log.scrollHeight - log.scrollTop - log.clientHeight < 80;
        signature = sig;
        if (isDeleted(next)) confirm.hidden = true;
        head.replaceChildren(
          el("h3", { class: "bs-title", text: String(next.title ?? next.id) }),
          el("span", { class: "bs-status", text: statusText(next) }),
          el("div", { class: "bs-head-actions" }, [isDeleted(next) ? restore : remove]),
        );
        log.replaceChildren(...(next.messages ?? []).map(message));
        if (!(next.messages ?? []).length) log.append(el("p", { class: "muted", text: "No messages yet." }));
        if (atBottom) log.scrollTop = log.scrollHeight;
      }
      const cards = app.store.cards;
      const ideaIds = next.idea ? [...(next.idea.card_ids ?? []), next.idea.finish_card_id] : [];
      const ideaSig = JSON.stringify([next.idea ?? null, ideaIds.map((c) => [c, cards.get(c)?.lane, cards.get(c)?.title])]);
      if (ideaSig !== ideaSignature) {
        ideaSignature = ideaSig;
        const block = renderIdea(next.idea, cards);
        idea.replaceChildren(...(block ? [block] : []));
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
    return { node, update, fail, sync, tray, input };
  }

  app.store.subscribe((what, name) => {
    if (what !== "area") return;
    if (timer) clearInterval(timer);
    timer = null;
    if (name !== "brainstorm") return;
    void (trashOpen ? refreshTrash() : refreshList());
    timer = setInterval(() => {
      if (selected && !trashOpen && !document.hidden) void refresh(selected);
    }, 5000);
  });
}
