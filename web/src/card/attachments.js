// The attachments of a card: what the owner sees on the card page and the calls behind it. The owner routes (v1, owner
// only; refused for a card in Trash):
//   POST /api/v1/cards/<id>/attachments?name=<file>&idempotency_key=<k>   the raw bytes; answers the entry
//   GET  /api/v1/cards/<id>/attachments/<aid>/file                         the bytes, for a preview
//   POST /api/v1/cards/<id>/attachments/<aid>/pin     {pinned, idempotency_key}   answers the card
//   POST /api/v1/cards/<id>/attachments/<aid>/remove  {idempotency_key}           answers the card
// A card's `attachments` list is oldest first; each entry has `pinned` and a `source` ("brainstorm": inherited when the
// draft was committed, "card": attached here). Only pinned files go to a step, which lists what it got in its own
// `attachments` (newest first) and `attachments_omitted` (how many older ones did not fit). Files are untrusted data:
// they are shown, never run, and a preview is a blob of the declared image type only.

import { cardBase } from "../brainstorm/attachments.js";

/** @typedef {import("../brainstorm/attachments.js").Attachment} Attachment */

/** The words of the remove confirmation. */
export const REMOVE_CONFIRM =
  "Remove this attachment from the card? Steps that start later will not receive it. The file itself stays in the history.";

/** @param {string} cardId @param {string} attachmentId @param {"pin" | "remove"} action */
export function actionPath(cardId, attachmentId, action) {
  return `${cardBase(cardId)}/attachments/${encodeURIComponent(attachmentId)}/${action}`;
}

/** The attachments of a card read from either shape of card (v2 view, or v1's `{card}` wrapper). @param {any} card @returns {Attachment[]} */
export function attachmentsOf(card) {
  const list = (card?.card ?? card)?.attachments;
  return Array.isArray(list) ? list.filter((a) => a && typeof a.id === "string") : [];
}

/** Pinned means sent to steps; an entry without the flag counts as pinned (new entries are). @param {Attachment} a */
export function isPinned(a) {
  return a.pinned !== false;
}

/** Where an attachment came from, in words. @param {Attachment} a */
export function sourceHint(a) {
  if (a.source === "brainstorm") return "Inherited from the brainstorm";
  return "Attached here";
}

/** What a step received, as a line of words, or `""` when it has none. @param {any} step */
export function stepAttachmentsText(step) {
  /** @type {Attachment[]} */
  const list = Array.isArray(step?.attachments) ? step.attachments : [];
  const omitted = Number(step?.attachments_omitted) > 0 ? Number(step.attachments_omitted) : 0;
  const parts = list.map((a) => String(a.name));
  if (omitted) parts.push(`${omitted} older not included`);
  return parts.join(", ");
}

/**
 * Sends pins and removals so that trying again repeats the same request: the key of an action on an attachment is kept
 * until the controller confirms it (or a read of the card shows it done), a second click while one is in flight waits
 * for the same request, and an answer that does not show the change is refused rather than trusted. An upload's key is
 * kept per file the same way.
 * @param {(method: string, path: string, o: {body: unknown, key: string}) => Promise<any>} call
 * @param {() => string} newKey
 */
export function createCardAttachmentActions(call, newKey) {
  /** @type {Map<string, {key: string, pending?: Promise<any>}>} */
  const entries = new Map();
  /** @type {Map<string, string>} */
  const uploads = new Map();
  /** @param {unknown[]} parts */
  const sig = (...parts) => JSON.stringify(parts);

  /** @param {string} signature @param {string} path @param {(key: string) => unknown} body @param {(card: any) => boolean} confirmed */
  function send(signature, path, body, confirmed) {
    let entry = entries.get(signature);
    if (!entry) {
      entry = { key: newKey() };
      entries.set(signature, entry);
    }
    if (entry.pending) return entry.pending;
    const saved = entry;
    const promise = Promise.resolve()
      .then(() => call("POST", path, { body: body(saved.key), key: saved.key }))
      .then((answer) => {
        if (!confirmed(answer?.card ?? answer)) throw new Error("The controller has not confirmed this change. Refresh before trying again.");
        entries.delete(signature);
        return /** @type {Attachment[]} */ (attachmentsOf(answer));
      })
      .finally(() => {
        saved.pending = undefined;
      });
    saved.pending = promise;
    return promise;
  }

  return {
    /** A card read from the controller retires the keys of the changes it shows done. @param {any} card */
    observe(card) {
      const id = (card?.card ?? card)?.id;
      if (!id) return;
      const list = attachmentsOf(card);
      for (const [signature, entry] of [...entries]) {
        if (entry.pending) continue;
        const [cardId, aid, action, wanted] = JSON.parse(signature);
        if (cardId !== id) continue;
        const found = list.find((a) => a.id === aid);
        if (action === "remove" ? !found : found && isPinned(found) === wanted) entries.delete(signature);
      }
    },
    /** @param {string} cardId @param {string} aid @param {boolean} pinned @returns {Promise<Attachment[]>} the card's list as the controller left it */
    pin(cardId, aid, pinned) {
      return send(
        sig(cardId, aid, "pin", pinned),
        actionPath(cardId, aid, "pin"),
        (key) => ({ pinned, idempotency_key: key }),
        (card) => {
          const found = attachmentsOf(card).find((a) => a.id === aid);
          return !!found && isPinned(found) === pinned;
        },
      );
    },
    /** @param {string} cardId @param {string} aid @returns {Promise<Attachment[]>} */
    remove(cardId, aid) {
      return send(sig(cardId, aid, "remove"), actionPath(cardId, aid, "remove"), (key) => ({ idempotency_key: key }), (card) => !attachmentsOf(card).some((a) => a.id === aid));
    },
    /** The key of an upload of this file: the same while it has not succeeded, so Retry never stores it twice. @param {string} cardId @param {{name: string, size: number, lastModified?: number}} file */
    uploadKey(cardId, file) {
      const signature = sig(cardId, file.name, file.size, file.lastModified ?? 0);
      let key = uploads.get(signature);
      if (!key) {
        key = newKey();
        uploads.set(signature, key);
      }
      return key;
    },
    /** @param {string} cardId @param {{name: string, size: number, lastModified?: number}} file */
    uploaded(cardId, file) {
      uploads.delete(sig(cardId, file.name, file.size, file.lastModified ?? 0));
    },
  };
}
