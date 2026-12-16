// A card live on the phone (BUILD_PLAN P10-05): the running step's transcript and steering. The transcript model is
// the web client's (`web/src/transcript/model.js`), so both apply stored entries and token deltas the same way; this
// module adds what the phone shows of each entry and how a steer is sent.

import { TranscriptModel, shellView, shortDir, type Entry } from "../../../../web/src/transcript/model.js";
import type { PickedFile } from "../../lib/attachments.ts";
import type { MessageAttachment } from "../../lib/types";

export { TranscriptModel };

/** The longest guidance accepted. */
export const MAX_GUIDANCE = 8000;

/** How a steer reaches the agent. */
export type SteerMode = "queue" | "interrupt";

/** The most files one steer can carry. */
export const MAX_STEER_ATTACHMENTS = 4;
export const STEER_ATTACHMENT_LIMIT_MESSAGE = `A steer can carry at most ${MAX_STEER_ATTACHMENTS} attachments`;
const ATTACHMENT_ID = /^attachment-[a-f0-9]{32}$/;

/** The body of a steer, or why it cannot be sent. `attachments` appears only when there are files. */
export function steerBody(
  text: string,
  mode: SteerMode,
  attachments?: readonly string[],
): { text: string; mode: SteerMode; attachments?: string[] } | { error: string } {
  const t = text.trim();
  if (!t) return { error: "Write the guidance first." };
  if (t.length > MAX_GUIDANCE) return { error: `Guidance is at most ${MAX_GUIDANCE} characters.` };
  if (!attachments?.length) return { text: t, mode };
  if (attachments.length > MAX_STEER_ATTACHMENTS) return { error: `${STEER_ATTACHMENT_LIMIT_MESSAGE}.` };
  if (new Set(attachments).size !== attachments.length || !attachments.every((a) => ATTACHMENT_ID.test(a)))
    return { error: "An attachment of this steer is not recognised. Remove it and attach it again." };
  return { text: t, mode, attachments: [...attachments] };
}

/** The files waiting to go with a steer, after adding `picked` to `existing`: at most 4, none twice. */
export function addSteerFiles(existing: readonly PickedFile[], picked: readonly PickedFile[]): { files: PickedFile[]; rejected: string[] } {
  const files = [...existing];
  const rejected: string[] = [];
  for (const file of picked) {
    if (files.some((f) => f.uri === file.uri && f.name === file.name && f.size === file.size)) continue;
    if (files.length >= MAX_STEER_ATTACHMENTS) rejected.push(`${file.name}: ${STEER_ATTACHMENT_LIMIT_MESSAGE}.`);
    else files.push(file);
  }
  return { files, rejected };
}

/** How many more files a steer can take. */
export const steerSlots = (count: number): number => Math.max(0, MAX_STEER_ATTACHMENTS - count);

/**
 * Upload each file (unpinned, to the steered card), then post the steer with their ids. An upload that fails stops
 * everything: the steer is not sent, and the files already uploaded stay in `uploaded` so a retry does not send them
 * again. Without files the steer is sent as before.
 */
export async function sendSteer<R>(args: {
  text: string;
  mode: SteerMode;
  files: readonly PickedFile[];
  uploaded?: Map<string, string>;
  upload: (file: PickedFile) => Promise<{ id: string }>;
  send: (body: { text: string; mode: SteerMode; attachments?: string[] }) => Promise<R>;
}): Promise<{ ok: true; body: { text: string; mode: SteerMode; attachments?: string[] }; result: R } | { ok: false; error: string; stage: "check" | "upload" | "send" }> {
  const first = steerBody(args.text, args.mode);
  if ("error" in first) return { ok: false, error: first.error, stage: "check" };
  if (args.files.length > MAX_STEER_ATTACHMENTS) return { ok: false, error: `${STEER_ATTACHMENT_LIMIT_MESSAGE}.`, stage: "check" };
  const uploaded = args.uploaded ?? new Map<string, string>();
  const ids: string[] = [];
  for (const file of args.files) {
    const k = JSON.stringify([file.uri, file.name, file.size]);
    let id = uploaded.get(k);
    if (!id) {
      try {
        id = (await args.upload(file)).id;
      } catch (e) {
        return { ok: false, error: e instanceof Error ? e.message : String(e), stage: "upload" };
      }
      uploaded.set(k, id);
    }
    ids.push(id);
  }
  const body = steerBody(args.text, args.mode, ids);
  if ("error" in body) return { ok: false, error: body.error, stage: "check" };
  try {
    return { ok: true, body, result: await args.send(body) };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e), stage: "send" };
  }
}

/** Words for the files of a sent steer, e.g. "2 files". */
export const filesWords = (n: number): string => `${n} ${n === 1 ? "file" : "files"}`;

/** The words of a steer's delivery. */
export function deliveryWords(delivery: string, mode: SteerMode): string {
  switch (delivery) {
    case "queued":
      return mode === "interrupt" ? "Interrupting…" : "Queued · delivered at its next step";
    case "delivered":
    case "applied":
      return "Delivered";
    case "rejected":
      return "Not delivered";
    case "sending":
      return "Sending…";
    default:
      return delivery || "Sent";
  }
}

/**
 * One transcript entry as a line on the phone: a label, the text, and whether it is still running. A shell call also
 * has its command (`code`, without the plain `cd <dir> &&` prefixes agents put before it) and the directory those
 * prefixes lead to (`dir`, shortened); its text is the agent's description of the call, empty when it gave none. The
 * rules are mission control's (`shellView` in `web/src/transcript/model.js`).
 */
export interface Line {
  id: string;
  label: string;
  text: string;
  code?: string;
  dir?: string;
  running: boolean;
  tone: "normal" | "muted" | "error" | "you";
  /** The files a steer carried; absent when it carried none. */
  attachments?: MessageAttachment[];
  /** Why a steer was not delivered; absent otherwise. */
  note?: string;
}

/** The files an entry carries, as far as they are well formed. */
export function entryAttachments(e: { attachments?: unknown }): MessageAttachment[] {
  if (!Array.isArray(e.attachments)) return [];
  return e.attachments.filter(
    (a): a is MessageAttachment =>
      !!a && typeof a === "object" && typeof a.id === "string" && typeof a.name === "string" && typeof a.type === "string" && (a.kind === "image" || a.kind === "pdf") && typeof a.size === "number" && typeof a.sha256 === "string",
  );
}

const clip = (t: unknown, n = 600) => {
  const s = typeof t === "string" ? t : "";
  return s.length > n ? `${s.slice(0, n - 1)}…` : s;
};

/** What the phone shows of one entry. */
export function lineOf(e: Entry): Line {
  const running = e.status === "running";
  switch (e.kind) {
    case "message":
      return { id: e.id, label: "Agent", text: clip(e.text, 4000), running: !!e.provisional, tone: "normal" };
    case "reasoning":
      return { id: e.id, label: "Thinking", text: clip(e.text, 280), running, tone: "muted" };
    case "tool":
    case "command": {
      const name = e.kind === "command" ? "Run" : (e.tool?.name ?? "Tool");
      const tone = e.status === "error" ? "error" : "muted";
      const shell = shellView(e);
      if (shell) {
        const line: Line = { id: e.id, label: name, text: clip(shell.description, 240), code: clip(shell.command, 240), running, tone };
        if (shell.dir) line.dir = shortDir(shell.dir);
        return line;
      }
      const files = e.files?.length ? ` · ${e.files.length} file${e.files.length === 1 ? "" : "s"}` : "";
      return { id: e.id, label: name, text: clip(e.tool?.title || e.text, 240) + files, running, tone: e.status === "error" ? "error" : "muted" };
    }
    case "todo": {
      const items = e.items ?? [];
      return { id: e.id, label: "Plan", text: `${items.filter((i) => i.done).length} of ${items.length} done`, running: false, tone: "muted" };
    }
    case "user": {
      const line: Line = { id: e.id, label: "You", text: clip(e.text, 2000), running: false, tone: "you" };
      const files = entryAttachments(e as { attachments?: unknown });
      if (files.length) line.attachments = files;
      if (e.status === "rejected") line.note = clip(e.reason || "Not delivered", 400);
      return line;
    }
    case "result":
      return { id: e.id, label: e.status === "error" ? "Ended with an error" : "Turn complete", text: "", running: false, tone: e.status === "error" ? "error" : "muted" };
    case "error":
      return { id: e.id, label: "Error", text: clip(e.text), running: false, tone: "error" };
    default:
      return { id: e.id, label: e.kind ?? "Event", text: clip(e.text), running: false, tone: "muted" };
  }
}
