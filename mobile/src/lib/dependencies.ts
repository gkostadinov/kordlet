import type { BoardCard } from "./types";

/** The controller's offer to go on without an earlier task that will never finish (in Trash or cancelled). */
export interface WaitSkip {
  /** The card that stops waiting: this one, or the one between it and the earlier task. */
  cardId: string;
  /** The earlier task it stops waiting for. */
  prerequisite: string;
  label: string;
  confirm: string;
  title: string;
  explanation: string;
}

const ID = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/;
const PATH = /^\/api\/v1\/cards\/([A-Za-z0-9][A-Za-z0-9_.-]{0,95})\/start-without-waiting$/;

/** The "Start without waiting" action of a waiting card's attention, when the controller offers one. */
export function waitSkip(card: BoardCard): WaitSkip | null {
  if (card.status !== "waiting_dependencies" || card.deleted_at || card.restore_paused || card.read_only || card.managed_externally) return null;
  const attention = card.attention;
  const action = attention?.actions?.find(item => item.id === "start-without-waiting");
  const match = action?.method === "POST" && typeof action.path === "string" ? PATH.exec(action.path) : null;
  const prerequisite = action?.body?.prerequisite;
  if (!attention || !action || !match || typeof prerequisite !== "string" || !ID.test(prerequisite)) return null;
  return {
    cardId: match[1],
    prerequisite,
    label: action.label || "Start without waiting",
    confirm: action.confirm || "Kordlet stops waiting for the earlier task and plans this one from its target branch as it is now.",
    title: attention.title,
    explanation: attention.explanation,
  };
}
