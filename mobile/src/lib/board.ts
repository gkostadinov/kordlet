import type { Board, BoardCard, Lane, Worker } from "./types";
import { recoveryLabel } from "./recovery.ts";
import { completionText } from "./followups.ts";
import { ciRecoveryLabel } from "./ciRecovery.ts";

/** Existing work opens its conversation; cards without execution keep task controls. */
export function cardDestination(card: BoardCard) {
  const run = !card.deleted_at && !card.restore_paused && (card.managed_externally
    ? card.origin?.source === "session_history" && card.followup?.available ? card.followup.run_id : null
    : card.run_id);
  return run ? { pathname: "/run/[id]" as const, params: { id: run, card: card.id } }
    : { pathname: "/card/[id]" as const, params: { id: card.id } };
}

/** Every page refreshes ordinary cards; retain only explicitly loaded session history. */
export function mergeBoardPage(previous: Board | null, incoming: Board, append = false, preserveCursor = false): Board {
  const history = (card: BoardCard) => card.origin?.source === "session_history" || card.status === "imported_history";
  const oldHistory = previous?.cards.filter(history) ?? [];
  const newHistory = incoming.cards.filter(history);
  const fresh = new Map(incoming.cards.map((card) => [card.id, card]));
  const ordered = append ? [...oldHistory, ...newHistory] : [...newHistory, ...oldHistory];
  const cards = new Map(incoming.cards.filter((card) => !history(card)).map((card) => [card.id, card]));
  for (const card of ordered) if (!cards.has(card.id)) cards.set(card.id, fresh.get(card.id) ?? card);
  return { ...incoming, cards: [...cards.values()], next_cursor: !append && preserveCursor && previous ? previous.next_cursor : incoming.next_cursor };
}

/** Search only public metadata already loaded for the selected board. */
export function matchesCardMetadata(card: BoardCard, query: string, workers: Pick<Worker, "id" | "machine">[] = []): boolean {
  const term = query.trim().toLocaleLowerCase();
  if (!term) return true;
  const origin = card.origin;
  return [card.title, card.description, card.assignee?.harness, card.assignee?.worker_id,
    origin?.provider, origin?.tool, origin?.machine, origin?.thread_id,
    workers.find((worker) => worker.id === card.assignee?.worker_id)?.machine]
    .filter((value) => typeof value === "string").join(" ").toLocaleLowerCase().includes(term);
}
export const laneNames: Record<Lane, string> = {
  backlog: "To do",
  plan: "Plan",
  implement: "Implement",
  test: "Test",
  review: "Review",
  done: "Done",
};
export const laneDescriptions: Record<Lane, string> = {
  backlog:
    "Auto cards are picked up by agents. Manual cards wait for your next move.",
  plan: "The brain prepares a plan. It does not implement it.",
  implement: "Assigned agents work on the implementation.",
  test: "The configured tests verify the implementation.",
  review: "Independent review and configured completion checks.",
  done: "Finished work and external completion reports. Each card states what was verified.",
};

export function completionLabel(card: Pick<BoardCard, "lane" | "completion" | "publication" | "managed_externally" | "origin" | "status">): string | undefined {
  if (card.lane !== "done") return undefined;
  if (card.origin?.source === "session_history" || card.status === "imported_history" || card.completion?.action === "imported_history") return "Imported history · unverified";
  if (card.managed_externally || card.completion?.action === "externally_reported") return "Reported complete · unverified";
  return completionText(card.completion, card.publication);
}

export function externalProvider(card: Pick<BoardCard, "origin" | "assignee">): string {
  const name = card.origin?.tool || card.assignee.harness;
  return ["codex", "codex-subagent"].includes(name || "") ? "Codex" : ["claude", "claude-code", "claude_code", "claude-subagent"].includes(name || "") ? "Claude" : name || "Agent not reported";
}

export function activityLabel(card: Pick<BoardCard, "status" | "current_stage_dispatched_at" | "current_stage_started_at" | "managed_externally" | "external_status" | "recovery" | "ci_recovery"> & Partial<Pick<BoardCard, "attention">>): string | undefined {
  if (card.status === "deleted") return "In Trash";
  if (card.status === "restored_paused") return "Restored · paused";
  // An earlier task in Trash or cancelled never finishes: the card needs the owner, not more waiting.
  if (card.status === "waiting_dependencies") return card.attention?.actions?.some(action => action.id === "start-without-waiting") ? "Earlier task stopped" : "Waiting for prerequisite";
  if (card.status === "imported_history") return "Imported history · unverified";
  if (card.managed_externally) return ({ active: "Reported active", queued: "Reported queued", blocked: "Reported blocked", failed: "Reported failed", cancelled: "Reported stopped", done: "Reported complete · unverified" } as Record<string, string>)[card.external_status || ""] || "External session";
  if (card.ci_recovery?.status !== "recovered" && ciRecoveryLabel(card.ci_recovery)) return ciRecoveryLabel(card.ci_recovery)!;
  if (card.recovery && card.recovery.status !== "recovered" && recoveryLabel(card.recovery)) return recoveryLabel(card.recovery)!;
  if (!["planning", "implementing", "testing", "reviewing", "merging", "deploying", "queued", "running"].includes(card.status)) return undefined;
  if (card.current_stage_started_at) return "Processing";
  return card.current_stage_dispatched_at ? "Starting agent" : "Waiting for worker";
}
