import type { BoardCard } from "./types";
type Action = "delete" | "restore";
const scopes = new WeakMap<object, Map<string, { key: string; pending?: Promise<BoardCard> }>>();
function entries(scope: object) { let value = scopes.get(scope); if (!value) { value = new Map(); scopes.set(scope, value); } return value; }
/** An authoritative read retires an uncertain previous-cycle action identity. */
export function observeTask(scope: object, card: BoardCard) {
  entries(scope).delete(JSON.stringify([card.id, card.deleted_at ? "delete" : "restore"]));
}
export function requestTaskLifecycle(scope: object, id: string, action: Action, uuid: () => string, send: (key: string) => Promise<BoardCard>): Promise<BoardCard> {
  const map = entries(scope), signature = JSON.stringify([id, action]);
  let saved = map.get(signature); if (!saved) { saved = { key: uuid() }; map.set(signature, saved); }
  if (saved.pending) return saved.pending;
  const request = saved;
  const promise = Promise.resolve().then(() => send(request.key)).then(card => {
    if (card.id !== id || (action === "delete" ? !card.deleted_at : card.deleted_at !== null)) throw Error("The controller has not confirmed this task action. Refresh before retrying.");
    observeTask(scope, card); return card;
  }).finally(() => { request.pending = undefined; });
  request.pending = promise; return promise;
}
