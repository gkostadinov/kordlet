// The files of a steering message: what the composer holds before Send, the checks made when a file is added, and the
// one action that uploads them and then steers. A steer carries at most 4 images or PDFs; each is uploaded to the card
// unpinned (it shows in the card's file history, later steps do not get it) and the steer names the ids. The upload
// keys are kept per file, so a retry never stores a file twice; a file already uploaded is not uploaded again.

import { newKey } from "../../core/protocol.js";
import { ACCEPT, cardBase, declaredType, formatSize, kindOf, pastedName, upload, validateFile } from "../brainstorm/attachments.js";
import { DOCUMENT, PAPERCLIP, icon } from "../brainstorm/tray.js";
import { el } from "../shell/index.js";

export { ACCEPT };
/** What one steer may carry. */
export const MAX_STEER_FILES = 4;

/** @typedef {import("../brainstorm/attachments.js").Attachment} Attachment */
/** @typedef {{file: File, name: string, size: number, kind: string, key: string, entry: Attachment | null, previewUrl?: string}} SteerFile */

/**
 * The body of a steer: today's `{text, mode}`, plus `attachments` only when there are files.
 * @param {string} text @param {string} mode @param {string[]} ids
 */
export function steerBody(text, mode, ids) {
  /** @type {{text: string, mode: string, attachments?: string[]}} */
  const body = { text, mode };
  if (ids.length) body.attachments = ids;
  return body;
}

/** @param {{newKey?: () => string}} [o] */
export function createSteerFiles(o = {}) {
  const makeKey = o.newKey ?? newKey;
  /** @type {SteerFile[]} */
  let items = [];
  let pastes = 0;
  return {
    get items() {
      return items;
    },
    /**
     * Adds what passes the checks; says why for the rest.
     * @param {Iterable<File>} files @param {{pasted?: boolean}} [opts] @returns {{added: SteerFile[], problems: string[]}}
     */
    add(files, opts = {}) {
      /** @type {SteerFile[]} */
      const added = [];
      /** @type {string[]} */
      const problems = [];
      for (const original of files) {
        const label = original.name || "This file";
        if (items.length >= MAX_STEER_FILES) {
          problems.push(`${label} was not added: a steer carries at most ${MAX_STEER_FILES} files.`);
          continue;
        }
        const why = validateFile(original, 0);
        if (why) {
          problems.push(why);
          continue;
        }
        const type = declaredType(original);
        const name = opts.pasted && kindOf(type) ? pastedName(type, ++pastes) : original.name || pastedName(type, ++pastes);
        const file = name === original.name && original.type === type ? original : new File([original], name, { type, lastModified: original.lastModified });
        /** @type {SteerFile} */
        const item = { file, name, size: original.size, kind: kindOf(type), key: makeKey(), entry: null };
        items.push(item);
        added.push(item);
      }
      return { added, problems };
    },
    /** @param {SteerFile} item */
    remove(item) {
      items = items.filter((i) => i !== item);
      if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
    },
    /** Hands the files over (to a message being sent), leaving the composer empty. @returns {SteerFile[]} */
    take() {
      const out = items;
      items = [];
      return out;
    },
  };
}

/**
 * Uploads the files not yet stored, one after another, then steers with their ids. A failed upload stops everything:
 * nothing is steered, and a retry uploads only what is still missing.
 * @template T
 * @param {{files: SteerFile[], upload: (item: SteerFile) => Promise<Attachment>, steer: (ids: string[]) => Promise<T>}} o
 * @returns {Promise<T>}
 */
export async function uploadThenSteer({ files, upload: put, steer }) {
  for (const item of files) {
    if (item.entry) continue;
    try {
      item.entry = await put(item);
    } catch (e) {
      throw new Error(`${item.name} could not be uploaded: ${e instanceof Error ? e.message : String(e)}`);
    }
  }
  return steer(files.map((f) => /** @type {Attachment} */ (f.entry).id));
}

/** The card-file upload of one pending file: unpinned, with the file's own key. @param {string} cardId @returns {(item: SteerFile) => Promise<Attachment>} */
export function cardUploader(cardId) {
  return (item) => upload({ base: cardBase(cardId), key: item.key, pinned: false, file: item.file }).promise;
}

/**
 * The strip of pending files above the Send button: a thumbnail or a chip each, with a remove button.
 * @param {SteerFile[]} items @param {(item: SteerFile) => void} onRemove
 */
export function pendingStrip(items, onRemove) {
  const list = el("ul", { class: "steer-files", "aria-label": "Files to send with this guidance" });
  for (const item of items) {
    const size = formatSize(item.size);
    /** @type {HTMLElement} */
    let preview;
    if (item.kind === "image") {
      item.previewUrl ??= URL.createObjectURL(item.file);
      preview = el("span", { class: "sent-frame" }, [el("img", { src: item.previewUrl, alt: item.name })]);
    } else {
      preview = el("span", { class: "sent-chip" }, [icon(DOCUMENT), el("span", { class: "sent-name", text: "PDF" })]);
    }
    const remove = el("button", { type: "button", class: "steer-file-remove", "aria-label": `Remove ${item.name}`, text: "×" });
    remove.addEventListener("click", () => onRemove(item));
    list.append(el("li", { class: `steer-file steer-file-${item.kind}`, "data-name": item.name }, [preview, el("span", { class: "steer-file-name", title: item.name, text: `${item.name} · ${size}` }), remove]));
  }
  return list;
}

/** The attach button's icon. */
export const attachIcon = () => icon(PAPERCLIP);
