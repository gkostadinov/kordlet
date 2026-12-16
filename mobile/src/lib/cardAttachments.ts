import { attachmentLabel, isPDF, pickAttachments } from "./attachments.ts";
import type { PickedFile } from "./attachments.ts";
import type { BoardCard, CardAttachment, Job, StepAttachment } from "./types";
import { errorMessage } from "./security.ts";

/** A card's attachments in the order the controller stores them (oldest first). Absent means none. */
export const cardAttachments = (card: Pick<BoardCard, "attachments"> | null | undefined): CardAttachment[] => Array.isArray(card?.attachments) ? card.attachments : [];
export const pinnedCount = (items: CardAttachment[]): number => items.filter(item => item.pinned).length;

export const sourceLabel = (item: { source?: string }): string => item.source === "brainstorm" ? "Inherited from brainstorm" : "Attached here";
export const pinLabel = (item: { pinned: boolean }): string => item.pinned ? "Pinned · sent to the agents" : "Not pinned · kept out of runs";
export function cardAttachmentSummary(items: CardAttachment[]): string {
  if (!items.length) return "No files on this card.";
  const pinned = pinnedCount(items);
  return `${items.length} ${items.length === 1 ? "file" : "files"} · ${pinned} pinned for the agents`;
}
export const removeAttachmentPrompt = (item: { name: string }): string => `Remove ${item.name} from this card? Runs that start after this will not receive it; earlier runs keep their record.`;

/** What a run step received: the files' names and the count it could not take. Null when it received none. */
export interface StepReceipt { count: number; omitted: number; names: string[]; summary: string; detail: string[] }
export function stepAttachmentReceipt(step: Pick<Job, "attachments" | "attachments_omitted">): StepReceipt | null {
  const files: StepAttachment[] = Array.isArray(step.attachments) ? step.attachments : [];
  const omitted = Number.isInteger(step.attachments_omitted) && step.attachments_omitted! > 0 ? step.attachments_omitted! : 0;
  if (!files.length && !omitted) return null;
  const parts: string[] = [];
  if (files.length) parts.push(`Received ${files.length} ${files.length === 1 ? "attachment" : "attachments"}`);
  if (omitted) parts.push(files.length ? `${omitted} more not sent (over the step's limit)` : `${omitted} not sent (over the step's limit)`);
  return {
    count: files.length, omitted, names: files.map(file => file.name), summary: parts.join(" · "),
    detail: files.map(file => `${isPDF(file) ? "PDF" : "Image"} ${attachmentLabel(file)}${file.source === "brainstorm" ? " · from brainstorm" : ""}`),
  };
}

/** Picks files for a card through the shared picker. Without expo-document-picker the outcome carries the missing-package message. */
export async function pickForCard(load?: Parameters<typeof pickAttachments>[1]): Promise<{ files: PickedFile[]; rejected: string[]; error?: string }> {
  try { return await pickAttachments(0, load); } catch (failure) { return { files: [], rejected: [], error: errorMessage(failure) }; }
}

/** Upload keys of a card's picked files: a retry after a lost reply reuses the key until the controller confirms the file. */
export function uploadKeys(uuid: () => string) {
  const keys = new Map<string, string>();
  const id = (file: PickedFile) => JSON.stringify([file.uri, file.name, file.size]);
  return { keyFor: (file: PickedFile): string => { const k = id(file); let key = keys.get(k); if (!key) { key = uuid(); keys.set(k, key); } return key; }, confirmed: (file: PickedFile) => { keys.delete(id(file)); } };
}

type Action = "pin" | "unpin" | "remove";
/** Pin, unpin and remove of card attachments: one key per card, file and action, kept until the controller confirms it. */
const scopes = new WeakMap<object, Map<string, { key: string; pending?: Promise<BoardCard> }>>();
const entries = (scope: object) => { let map = scopes.get(scope); if (!map) { map = new Map(); scopes.set(scope, map); } return map; };
const signature = (cardId: string, attachmentId: string, action: Action) => JSON.stringify([cardId, attachmentId, action]);
/** An authoritative card read retires keys whose action it shows already applied or reversed. */
export function observeCardAttachments(scope: object, card: BoardCard): void {
  const map = entries(scope), byId = new Map(cardAttachments(card).map(item => [item.id, item]));
  for (const action of ["pin", "unpin", "remove"] as const) for (const [id, item] of byId) {
    // A key stays for the same action; once the file is in the state that action produces, the cycle is over.
    if ((action === "pin" && item.pinned) || (action === "unpin" && !item.pinned)) map.delete(signature(card.id, id, action));
  }
  for (const entry of [...map.keys()]) {
    const [cardId, id, action] = JSON.parse(entry) as [string, string, Action];
    if (cardId === card.id && action === "remove" && !byId.has(id)) map.delete(entry);
  }
}
export function requestAttachmentAction(scope: object, cardId: string, attachmentId: string, action: Action, uuid: () => string, send: (key: string) => Promise<BoardCard>): Promise<BoardCard> {
  const map = entries(scope), sig = signature(cardId, attachmentId, action);
  let saved = map.get(sig); if (!saved) { saved = { key: uuid() }; map.set(sig, saved); }
  if (saved.pending) return saved.pending;
  const request = saved;
  const promise = Promise.resolve().then(() => send(request.key)).then(card => {
    const entry = cardAttachments(card).find(item => item.id === attachmentId);
    const confirmed = card.id === cardId && (action === "remove" ? !entry : !!entry && entry.pinned === (action === "pin"));
    if (!confirmed) throw Error("The controller has not confirmed this attachment change. Refresh before retrying.");
    map.delete(sig); return card;
  }).finally(() => { request.pending = undefined; });
  request.pending = promise; return promise;
}
