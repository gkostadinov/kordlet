// A card live on the phone (BUILD_PLAN P10-05): the running step's transcript and steering. The transcript model is
// the web client's (`web/src/transcript/model.js`), so both apply stored entries and token deltas the same way; this
// module adds what the phone shows of each entry and how a steer is sent.

import { TranscriptModel, shellView, shortDir, type Entry } from "../../../../web/src/transcript/model.js";

export { TranscriptModel };

/** The longest guidance accepted. */
export const MAX_GUIDANCE = 8000;

/** How a steer reaches the agent. */
export type SteerMode = "queue" | "interrupt";

/** The body of a steer, or why it cannot be sent. */
export function steerBody(text: string, mode: SteerMode): { text: string; mode: SteerMode } | { error: string } {
  const t = text.trim();
  if (!t) return { error: "Write the guidance first." };
  if (t.length > MAX_GUIDANCE) return { error: `Guidance is at most ${MAX_GUIDANCE} characters.` };
  return { text: t, mode };
}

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
    case "user":
      return { id: e.id, label: "You", text: clip(e.text, 2000), running: false, tone: "you" };
    case "result":
      return { id: e.id, label: e.status === "error" ? "Ended with an error" : "Turn complete", text: "", running: false, tone: e.status === "error" ? "error" : "muted" };
    case "error":
      return { id: e.id, label: "Error", text: clip(e.text), running: false, tone: "error" };
    default:
      return { id: e.id, label: e.kind ?? "Event", text: clip(e.text), running: false, tone: "muted" };
  }
}
