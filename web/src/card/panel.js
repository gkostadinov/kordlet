// The Attachments area of the card page: the card's files with a preview or a chip, whether each is pinned (sent to
// the steps that start later), where it came from, and the owner's actions: attach, pin or unpin, remove (asked in
// place). The calls and their idempotency keys are in ./attachments.js; the previews are fetched with the app's
// credentials and shown from blob URLs, as for a brainstorm message.

import { newKey } from "../../core/protocol.js";
import { ACCEPT, cardBase, formatSize, upload, validateFile } from "../brainstorm/attachments.js";
import { createBlobCache } from "../brainstorm/sent.js";
import { DOCUMENT, PAPERCLIP, icon } from "../brainstorm/tray.js";
import { el, toast } from "../shell/index.js";
import { REMOVE_CONFIRM, attachmentsOf, createCardAttachmentActions, isPinned, sourceHint } from "./attachments.js";

/**
 * @param {import("../../app.js").App} app @param {string} cardId
 */
export function attachmentsPanel(app, cardId) {
  const base = cardBase(cardId);
  const cache = createBlobCache();
  const actions = createCardAttachmentActions((method, path, o) => app.api.call(method, path, o), newKey);
  /** @type {import("../brainstorm/attachments.js").Attachment[]} */
  let list = [];
  /** @type {{file: File, error: string, progress: number, run: {abort: () => void} | null}[]} */
  let uploads = [];
  /** @type {string | null} the attachment whose removal is being asked */
  let asking = null;
  /** @type {Set<string>} attachments with a pin or remove in flight */
  const busy = new Set();
  let destroyed = false;

  const input = /** @type {HTMLInputElement} */ (el("input", { type: "file", class: "att-input", accept: ACCEPT, multiple: "", tabindex: "-1", "aria-hidden": "true" }));
  const attach = el("button", { type: "button", class: "att-attach", "aria-label": "Attach a file to this card" }, [icon(PAPERCLIP), el("span", { text: "Attach" })]);
  attach.addEventListener("click", () => input.click());
  input.addEventListener("change", () => {
    add([...(input.files ?? [])]);
    input.value = "";
  });
  const alerts = el("div", { class: "att-alerts", role: "alert" });
  const items = el("ul", { class: "card-atts-list", "aria-label": "Card attachments" });
  const empty = el("p", { class: "muted card-atts-empty", text: "No attachments. Pinned files go to every step that starts after they are added." });
  const head = el("div", { class: "card-atts-head" }, [el("h3", { text: "Attachments" }), attach, input]);
  const box = el("section", { class: "card-atts", "aria-label": "Attachments" }, [head, alerts, items, empty]);

  box.addEventListener("dragover", (e) => {
    if (e.dataTransfer?.types?.includes("Files")) {
      e.preventDefault();
      box.classList.add("is-dragover");
    }
  });
  box.addEventListener("dragleave", () => box.classList.remove("is-dragover"));
  box.addEventListener("drop", (e) => {
    box.classList.remove("is-dragover");
    if (!e.dataTransfer?.files?.length) return;
    e.preventDefault();
    add([...e.dataTransfer.files]);
  });

  /** @param {string} text */
  function problem(text) {
    alerts.replaceChildren(el("p", { class: "att-problem", text }));
  }

  /** @param {File[]} files */
  function add(files) {
    /** @type {string[]} */
    const refused = [];
    for (const file of files) {
      const why = validateFile(file, 0);
      if (why) refused.push(why);
      else {
        const item = { file, error: "", progress: 0, run: /** @type {{abort: () => void} | null} */ (null) };
        uploads.push(item);
        start(item);
      }
    }
    alerts.replaceChildren(...refused.map((m) => el("p", { class: "att-problem", text: m })));
    draw();
  }

  /** @param {(typeof uploads)[number]} item */
  function start(item) {
    item.error = "";
    item.progress = 0;
    const run = upload({
      base,
      key: actions.uploadKey(cardId, item.file),
      file: item.file,
      onProgress: (loaded, total) => {
        item.progress = Math.floor((loaded / Math.max(1, total)) * 100);
        if (!destroyed) draw();
      },
    });
    item.run = run;
    run.promise.then(
      (entry) => {
        actions.uploaded(cardId, item.file);
        uploads = uploads.filter((u) => u !== item);
        if (!list.some((a) => a.id === entry.id)) list = [...list, entry];
        if (!destroyed) draw();
      },
      (e) => {
        item.run = null;
        if (e instanceof DOMException && e.name === "AbortError") return;
        item.error = e instanceof Error ? e.message : String(e);
        if (!destroyed) draw();
      },
    );
  }

  /** @param {import("../brainstorm/attachments.js").Attachment} a */
  async function open(a) {
    const tab = window.open("", "_blank");
    if (tab) tab.opener = null;
    try {
      const url = await cache.url(base, a);
      if (tab) tab.location.href = url;
      else window.open(url, "_blank");
    } catch (e) {
      tab?.close();
      problem(e instanceof Error ? e.message : String(e));
    }
  }

  /** Runs a pin or remove, keeps the list the controller answers with, and says why on failure. @param {string} id @param {() => Promise<any[]>} run */
  async function act(id, run) {
    busy.add(id);
    asking = null;
    alerts.replaceChildren();
    draw();
    try {
      list = await run();
    } catch (e) {
      problem(e instanceof Error ? e.message : String(e));
      toast(app, e instanceof Error ? e.message : String(e), "error");
    } finally {
      busy.delete(id);
      if (!destroyed) draw();
    }
  }

  /** @param {import("../brainstorm/attachments.js").Attachment} a */
  function row(a) {
    const size = formatSize(a.size);
    const pinned = isPinned(a);
    const working = busy.has(a.id);
    /** @type {HTMLElement} */
    let preview;
    if (a.kind === "image") {
      const frame = el("span", { class: "sent-frame", "data-loading": "" });
      preview = el("button", { type: "button", class: "sent-thumb", "aria-label": `Open ${a.name} in a new tab (${size})`, title: a.name }, [frame]);
      cache.url(base, a).then(
        (url) => {
          frame.replaceChildren(el("img", { src: url, alt: a.name }));
          frame.removeAttribute("data-loading");
        },
        (e) => {
          frame.removeAttribute("data-loading");
          frame.setAttribute("data-failed", "");
          frame.replaceChildren(el("span", { class: "sent-missing", text: "Preview unavailable" }));
          frame.title = e instanceof Error ? e.message : String(e);
        },
      );
    } else {
      preview = el("button", { type: "button", class: "sent-chip", "aria-label": `Open ${a.name} in a new tab (${size})`, title: a.name }, [
        icon(DOCUMENT),
        // The row says the name in full; the chip says what kind of file it is.
        el("span", { class: "sent-name", text: "PDF" }),
        el("span", { class: "sent-size", text: size }),
      ]);
    }
    preview.addEventListener("click", () => void open(a));
    const state = el("span", { class: "card-att-state", "data-pinned": String(pinned), text: pinned ? "Pinned" : "Not pinned" });
    const pin = el("button", {
      type: "button",
      class: "card-att-pin",
      "aria-pressed": String(pinned),
      "aria-label": `${pinned ? "Unpin" : "Pin"} ${a.name}`,
      title: pinned ? "Stop sending this file to steps" : "Send this file to steps again",
      text: pinned ? "Unpin" : "Pin",
    });
    pin.toggleAttribute("disabled", working);
    pin.addEventListener("click", () => void act(a.id, () => actions.pin(cardId, a.id, !pinned)));
    const remove = el("button", { type: "button", class: "card-att-remove", "aria-label": `Remove ${a.name}`, text: "Remove" });
    remove.toggleAttribute("disabled", working);
    remove.addEventListener("click", () => {
      asking = a.id;
      draw();
      /** @type {HTMLElement | null} */ (box.querySelector(".card-att-keep"))?.focus();
    });
    const lines = [
      el("div", { class: "card-att-main" }, [el("span", { class: "card-att-name", text: a.name, title: a.name }), el("span", { class: "card-att-meta", text: `${size} · ${sourceHint(a)}`, title: a.draft_id ? `From brainstorm ${a.draft_id}` : "" })]),
      el("div", { class: "card-att-actions" }, [state, pin, remove]),
    ];
    if (asking === a.id) {
      const yes = el("button", { type: "button", class: "card-att-confirm danger", text: "Remove" });
      const keep = el("button", { type: "button", class: "card-att-keep", text: "Keep" });
      yes.addEventListener("click", () => void act(a.id, () => actions.remove(cardId, a.id)));
      keep.addEventListener("click", () => {
        asking = null;
        draw();
      });
      const ask = el("div", { class: "card-att-ask", role: "group", "aria-label": `Remove ${a.name}`, tabindex: "-1" }, [el("p", { text: REMOVE_CONFIRM }), el("div", {}, [yes, keep])]);
      ask.addEventListener("keydown", (e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          asking = null;
          draw();
        }
      });
      lines.push(ask);
    }
    return el("li", { class: "card-att", "data-kind": a.kind, "data-pinned": String(pinned), "data-attachment": a.id }, [preview, el("div", { class: "card-att-body" }, lines)]);
  }

  /** @param {(typeof uploads)[number]} item */
  function uploadRow(item) {
    const body = [el("span", { class: "card-att-name", text: item.file.name }), el("span", { class: "card-att-meta", text: item.error ? "Not attached" : `Uploading ${item.progress}%` })];
    if (item.error) {
      const retry = el("button", { type: "button", class: "att-retry", "aria-label": `Retry the upload of ${item.file.name}`, text: "Retry" });
      retry.addEventListener("click", () => {
        start(item);
        draw();
      });
      const drop = el("button", { type: "button", class: "att-dismiss", text: "Dismiss" });
      drop.addEventListener("click", () => {
        actions.uploaded(cardId, item.file);
        uploads = uploads.filter((u) => u !== item);
        draw();
      });
      body.push(el("p", { class: "att-error", role: "alert", text: item.error }), el("div", {}, [retry, drop]));
    } else body.push(el("progress", { class: "att-progress", max: "100", value: String(item.progress), "aria-label": `Uploading ${item.file.name}` }));
    return el("li", { class: "card-att card-att-upload", "data-state": item.error ? "error" : "uploading" }, [el("div", { class: "card-att-body" }, body)]);
  }

  function draw() {
    items.replaceChildren(...list.map(row), ...uploads.map(uploadRow));
    empty.hidden = list.length + uploads.length > 0;
  }
  draw();

  return {
    el: box,
    /** Shows the card's attachments as the controller has them (a later read of the card calls this again). @param {any} card */
    set(card) {
      actions.observe(card);
      list = attachmentsOf(card);
      if (asking && !list.some((a) => a.id === asking)) asking = null;
      draw();
    },
    destroy() {
      destroyed = true;
      for (const u of uploads) u.run?.abort();
      cache.release();
    },
  };
}
