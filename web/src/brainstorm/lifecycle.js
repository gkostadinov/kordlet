// Deleting and restoring a brainstorm. A delete moves the draft to Trash: the controller keeps its conversation, plan
// and attachments, stops a round it was running, and a restore brings it back as it was. Over
// `POST /api/v1/brainstorms/<id>/delete` and `/restore` (owner only); `GET /api/v1/brainstorms?deleted=1` lists Trash.

/** @typedef {"delete" | "restore"} Action */

/** The words of the delete confirmation. */
export const DELETE_CONFIRM =
  "Move this brainstorm to Trash? Its conversation, plan and attachments are kept, and you can restore it from Trash. A planning round in progress is stopped.";

/** The path of an action on a draft. @param {string} id @param {Action} action */
export function lifecyclePath(id, action) {
  return `/api/v1/brainstorms/${encodeURIComponent(id)}/${action}`;
}

/** The drafts, or with `deleted` the drafts in Trash. @param {boolean} [deleted] */
export function listPath(deleted = false) {
  return deleted ? "/api/v1/brainstorms?deleted=1" : "/api/v1/brainstorms";
}

/** Whether a draft is in Trash. @param {any} draft */
export function isDeleted(draft) {
  return !!draft?.deleted_at;
}

/**
 * Sends deletes and restores so that trying again repeats the same request: the key of an action on a draft is kept
 * until the controller confirms it (or a read shows it done), a second click while one is in flight waits for the
 * same request, and an answer that does not show the draft deleted (or restored) is refused rather than trusted.
 * @param {(method: string, path: string, o: {body: unknown, key: string}) => Promise<any>} call
 * @param {() => string} newKey
 */
export function createLifecycle(call, newKey) {
  /** @type {Map<string, {key: string, pending?: Promise<any>}>} */
  const entries = new Map();
  /** @param {string} id @param {Action} action */
  const signature = (id, action) => JSON.stringify([id, action]);
  return {
    /** A draft read from the controller retires the key of the action it shows done. @param {any} draft */
    observe(draft) {
      if (draft?.id) entries.delete(signature(String(draft.id), isDeleted(draft) ? "delete" : "restore"));
    },
    /** @param {string} id @param {Action} action @returns {Promise<any>} the draft as the controller left it */
    request(id, action) {
      const sig = signature(id, action);
      let entry = entries.get(sig);
      if (!entry) {
        entry = { key: newKey() };
        entries.set(sig, entry);
      }
      if (entry.pending) return entry.pending;
      const saved = entry;
      const promise = Promise.resolve()
        .then(() => call("POST", lifecyclePath(id, action), { body: { idempotency_key: saved.key }, key: saved.key }))
        .then((answer) => {
          const draft = answer?.draft ?? answer;
          if (draft?.id !== id || isDeleted(draft) !== (action === "delete")) {
            throw new Error("The controller has not confirmed this action. Refresh before trying again.");
          }
          entries.delete(sig);
          return draft;
        })
        .finally(() => {
          saved.pending = undefined;
        });
      saved.pending = promise;
      return promise;
    },
  };
}
