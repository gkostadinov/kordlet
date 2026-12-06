// The attachments of the message being written: what was added, a thumbnail or a chip for each, and where each one
// stands (uploading with its progress, ready, or failed with the server's words and a retry). Uploading starts as
// soon as a file is added; the composer sends only when `canSend()` says nothing is in flight or failed.

import { el } from "../shell/index.js";
import {
  ACCEPT,
  MAX_ATTACHMENTS,
  declaredType,
  formatSize,
  kindOf,
  pastedName,
  upload,
  validateFile,
} from "./attachments.js";

const SVG = "http://www.w3.org/2000/svg";

/** A small outline icon. @param {string[]} paths path data, one per stroke */
export function icon(paths) {
  const svg = document.createElementNS(SVG, "svg");
  for (const [k, v] of Object.entries({ viewBox: "0 0 24 24", width: "16", height: "16", fill: "none", stroke: "currentColor",
    "stroke-width": "2", "stroke-linecap": "round", "stroke-linejoin": "round", "aria-hidden": "true", focusable: "false" })) {
    svg.setAttribute(k, v);
  }
  for (const d of paths) {
    const path = document.createElementNS(SVG, "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

export const PAPERCLIP = ["M21.4 11.1l-9.2 9.2a6 6 0 0 1-8.5-8.5l9.2-9.2a4 4 0 0 1 5.7 5.7l-9.2 9.2a2 2 0 0 1-2.8-2.8l8.5-8.5"];
export const DOCUMENT = ["M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z", "M14 3v5h5", "M9 13h6", "M9 17h6"];
const CLOSE = ["M6 6l12 12", "M18 6L6 18"];

/**
 * @typedef {{key: number, file: File, name: string, size: number, type: string, kind: string, previewUrl: string | null,
 *   status: "uploading" | "done" | "error", loaded: number, attachment: import("./attachments.js").Attachment | null,
 *   error: string, run: {abort: () => void} | null, node: HTMLElement}} Item
 */

/**
 * The tray of one draft's composer.
 * @param {{draftId: string, onChange?: () => void, onRemoved?: () => void}} o
 */
export function createTray({ draftId, onChange, onRemoved }) {
  /** @type {Item[]} */
  let items = [];
  let counter = 0;
  let pastes = 0;
  const alerts = el("div", { class: "att-alerts", role: "alert" });
  const list = el("ul", { class: "att-list", "aria-label": "Attachments", hidden: "" });
  const node = el("div", { class: "att-tray" }, [alerts, list]);

  /** Shows what could not be added, replacing what was shown before. @param {string[]} messages */
  function problems(messages) {
    alerts.replaceChildren(
      ...messages.map((m) => el("p", { class: "att-problem", text: m })),
      ...(messages.length ? [dismiss()] : []),
    );
  }
  function dismiss() {
    const b = el("button", { type: "button", class: "att-dismiss", text: "Dismiss" });
    b.addEventListener("click", () => problems([]));
    return b;
  }

  function changed() {
    list.hidden = items.length === 0;
    onChange?.();
  }

  /** @param {Item} item */
  function draw(item) {
    const thumb = el("div", { class: "att-thumb" });
    if (item.kind === "image" && item.previewUrl) {
      const img = /** @type {HTMLImageElement} */ (el("img", { src: item.previewUrl, alt: `Preview of ${item.name}` }));
      thumb.append(img);
    } else {
      thumb.append(icon(DOCUMENT), el("span", { class: "att-type", text: "PDF" }));
    }
    const status =
      item.status === "uploading" ? (item.loaded >= item.size ? "Processing…" : `Uploading ${Math.floor((item.loaded / Math.max(1, item.size)) * 100)}%`)
        : item.status === "done" ? "Ready" : "Failed";
    const meta = el("span", { class: "att-meta" }, [
      el("span", { text: formatSize(item.size) }),
      el("span", { class: "att-status", text: status, ...(item.status === "done" ? { role: "status" } : {}) }),
    ]);
    const body = el("div", { class: "att-body" }, [el("span", { class: "att-name", title: item.name, text: item.name }), meta]);
    if (item.status === "uploading") {
      const p = el("progress", { class: "att-progress", max: "100", "aria-label": `Uploading ${item.name}` });
      if (item.loaded < item.size) p.setAttribute("value", String(Math.floor((item.loaded / Math.max(1, item.size)) * 100)));
      body.append(p);
    }
    const note = item.attachment?.note;
    if (item.status === "done" && note) body.append(el("p", { class: "att-note", text: note }));
    if (item.status === "error") {
      const retry = el("button", { type: "button", class: "att-retry", "aria-label": `Retry the upload of ${item.name}`, text: "Retry" });
      retry.addEventListener("click", () => start(item));
      body.append(el("p", { class: "att-error", role: "alert", text: item.error }), retry);
    }
    const remove = el("button", { type: "button", class: "att-remove", "aria-label": `Remove ${item.name}`, title: "Remove" }, [icon(CLOSE)]);
    remove.addEventListener("click", () => removeItem(item));
    item.node.dataset.state = item.status;
    item.node.dataset.kind = item.kind;
    item.node.replaceChildren(thumb, body, remove);
  }

  /** @param {Item} item */
  function start(item) {
    item.status = "uploading";
    item.loaded = 0;
    item.error = "";
    const run = upload({
      draftId,
      file: item.file,
      onProgress: (loaded) => {
        if (!items.includes(item)) return;
        item.loaded = loaded;
        draw(item);
      },
    });
    item.run = run;
    draw(item);
    changed();
    run.promise.then(
      (attachment) => {
        if (!items.includes(item)) return;
        item.attachment = attachment;
        item.status = "done";
        item.run = null;
        draw(item);
        changed();
      },
      (e) => {
        if (!items.includes(item) || e?.name === "AbortError") return;
        item.status = "error";
        item.error = e instanceof Error ? e.message : String(e);
        item.run = null;
        draw(item);
        changed();
      },
    );
  }

  /** @param {Item} item */
  function release(item) {
    item.run?.abort();
    if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
  }

  /** @param {Item} item */
  function removeItem(item) {
    release(item);
    items = items.filter((i) => i !== item);
    item.node.remove();
    changed();
    onRemoved?.();
  }

  /**
   * Adds files: each is checked, and each that passes starts uploading. What does not pass is said in one alert.
   * @param {Iterable<File>} files @param {{pasted?: boolean}} [o]
   */
  function add(files, o = {}) {
    /** @type {string[]} */
    const refused = [];
    for (const original of files) {
      const type = declaredType(original);
      // A pasted image is called "image.png" by the browser; give it a name the owner can tell apart.
      const name = o.pasted && kindOf(type) ? pastedName(type, ++pastes) : original.name || pastedName(type, ++pastes);
      const file = name === original.name && original.type === type ? original : new File([original], name, { type });
      const why = validateFile(file, items.length);
      if (why) {
        refused.push(why);
        continue;
      }
      const kind = kindOf(type);
      const item = /** @type {Item} */ ({
        key: ++counter, file, name, size: file.size, type, kind, status: "uploading", loaded: 0, attachment: null, error: "", run: null,
        previewUrl: kind === "image" ? URL.createObjectURL(file) : null,
        node: el("li", { class: "att-item" }),
      });
      items.push(item);
      list.append(item.node);
      start(item);
    }
    problems(refused);
    changed();
  }

  /** Makes `zone` take dropped files, with a visible state while files are dragged over it. @param {HTMLElement} zone */
  function bindDrop(zone) {
    let depth = 0;
    /** @param {DragEvent} e */
    const hasFiles = (e) => Array.from(e.dataTransfer?.types ?? []).includes("Files");
    zone.addEventListener("dragenter", (e) => {
      if (!hasFiles(e)) return;
      e.preventDefault();
      depth += 1;
      zone.classList.add("is-dragover");
    });
    zone.addEventListener("dragover", (e) => {
      if (!hasFiles(e)) return;
      e.preventDefault();
      if (e.dataTransfer) e.dataTransfer.dropEffect = "copy";
    });
    zone.addEventListener("dragleave", (e) => {
      if (!hasFiles(e)) return;
      depth = Math.max(0, depth - 1);
      if (depth === 0) zone.classList.remove("is-dragover");
    });
    zone.addEventListener("drop", (e) => {
      if (!hasFiles(e)) return;
      e.preventDefault();
      depth = 0;
      zone.classList.remove("is-dragover");
      add(Array.from(e.dataTransfer?.files ?? []));
    });
  }

  /** Makes pasting an image (or a PDF) into `field` attach it; pasted text is left alone. @param {HTMLElement} field */
  function bindPaste(field) {
    field.addEventListener("paste", (e) => {
      const files = Array.from(/** @type {ClipboardEvent} */ (e).clipboardData?.files ?? []).filter((f) => kindOf(declaredType(f)));
      if (!files.length) return;
      e.preventDefault();
      add(files, { pasted: true });
    });
  }

  /** The file picker: a labelled button and the hidden input it opens. */
  function picker() {
    const input = /** @type {HTMLInputElement} */ (
      el("input", { type: "file", class: "att-input", accept: ACCEPT, multiple: "", tabindex: "-1", "aria-hidden": "true" })
    );
    const button = el("button", { type: "button", class: "att-attach", "aria-label": `Attach images or PDFs (up to ${MAX_ATTACHMENTS}, 10 MB each)`, title: "Attach images or PDFs" },
      [icon(PAPERCLIP), el("span", { class: "att-attach-text", text: "Attach" })]);
    button.addEventListener("click", () => input.click());
    input.addEventListener("change", () => {
      add(Array.from(input.files ?? []));
      input.value = "";
    });
    return { input, button };
  }

  return {
    node,
    add,
    bindDrop,
    bindPaste,
    picker,
    /** Every file is uploaded, none is failed or in flight. */
    canSend: () => items.every((i) => i.status === "done"),
    /** What stops the send, in words; `""` when nothing does. */
    blocker: () => {
      if (items.some((i) => i.status === "uploading")) return "Wait for the uploads to finish.";
      if (items.some((i) => i.status === "error")) return "Retry or remove the files that failed.";
      return "";
    },
    count: () => items.length,
    ids: () => items.flatMap((i) => (i.attachment ? [i.attachment.id] : [])),
    /** Empties the tray after a send. */
    clear() {
      for (const i of items) release(i);
      items = [];
      list.replaceChildren();
      problems([]);
      changed();
    },
    destroy() {
      for (const i of items) release(i);
    },
  };
}
