// Drafts that survive a restart (BUILD_PLAN P10-05), with the web client's offline policy: what the owner types is
// kept on the device until it is sent; nothing is ever queued to be sent later. A draft is per controller and per
// place (the Ask box, a card's guidance), bounded, and dropped once sent.

/** Where drafts are kept: the app gives it its secure store; tests give it a map. */
export interface DraftStore {
  get(key: string): Promise<string | null>;
  set(key: string, value: string): Promise<void>;
  remove(key: string): Promise<void>;
}

/** The most bytes (UTF-8) of a draft kept: secure stores may refuse values over 2048 bytes. */
export const MAX_DRAFT = 2000;

/** `text` cut to at most `MAX_DRAFT` bytes of UTF-8, never in the middle of a character. */
export function bounded(text: string): string {
  const encoder = new TextEncoder();
  if (encoder.encode(text).length <= MAX_DRAFT) return text;
  let out = "";
  let bytes = 0;
  for (const ch of text) {
    const n = encoder.encode(ch).length;
    if (bytes + n > MAX_DRAFT) break;
    out += ch;
    bytes += n;
  }
  return out;
}

/** The storage key of a draft: letters, digits, dots, dashes and underscores only, as secure stores require. */
export function draftKey(controller: string, place: string): string {
  const clean = (t: string) => t.replace(/[^A-Za-z0-9._-]/g, "_").slice(0, 80);
  return `kordlet.draft.${clean(controller)}.${clean(place)}`;
}

/** Keeps `text` as the draft of a place, or drops the draft when the text is empty. */
export async function saveDraft(store: DraftStore, key: string, text: string): Promise<void> {
  try {
    if (!text.trim()) await store.remove(key);
    else await store.set(key, bounded(text));
  } catch {
    // A draft is a convenience: a store that refuses never stops the owner typing.
  }
}

/** The draft of a place, or the empty string. */
export async function loadDraft(store: DraftStore, key: string): Promise<string> {
  try {
    return bounded((await store.get(key)) ?? "");
  } catch {
    return "";
  }
}
