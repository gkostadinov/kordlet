import type { BoardCard, BrainstormDraft } from "./types";
type Action = "delete" | "restore";
type Item = { id: string; deleted_at?: string | null };
/** Delete and restore of one kind of item: a key per item and action, kept until the controller confirms it. */
function lifecycle<T extends Item>(noun: string, restored: (item: T) => boolean) {
  const scopes = new WeakMap<object, Map<string, { key: string; pending?: Promise<T> }>>();
  function entries(scope: object) { let value = scopes.get(scope); if (!value) { value = new Map(); scopes.set(scope, value); } return value; }
  /** An authoritative read retires an uncertain previous-cycle action identity. */
  function observe(scope: object, item: T) {
    entries(scope).delete(JSON.stringify([item.id, item.deleted_at ? "delete" : "restore"]));
  }
  function request(scope: object, id: string, action: Action, uuid: () => string, send: (key: string) => Promise<T>): Promise<T> {
    const map = entries(scope), signature = JSON.stringify([id, action]);
    let saved = map.get(signature); if (!saved) { saved = { key: uuid() }; map.set(signature, saved); }
    if (saved.pending) return saved.pending;
    const request = saved;
    const promise = Promise.resolve().then(() => send(request.key)).then(item => {
      if (item.id !== id || (action === "delete" ? !item.deleted_at : !restored(item))) throw Error(`The controller has not confirmed this ${noun} action. Refresh before retrying.`);
      observe(scope, item); return item;
    }).finally(() => { request.pending = undefined; });
    request.pending = promise; return promise;
  }
  return { observe, request };
}
const tasks = lifecycle<BoardCard>("task", card => card.deleted_at === null);
export const observeTask = tasks.observe;
export const requestTaskLifecycle = tasks.request;
// A restored draft has no `deleted_at` at all; a card has it as null.
const brainstorms = lifecycle<BrainstormDraft>("brainstorm", draft => !draft.deleted_at);
export const observeBrainstormLifecycle = brainstorms.observe;
export const requestBrainstormLifecycle = brainstorms.request;
