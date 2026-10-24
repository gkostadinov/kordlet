import type { BoardCard, Lane } from "./types";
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

export function completionLabel(card: Pick<BoardCard, "lane" | "completion" | "managed_externally">): string | undefined {
  if (card.lane !== "done") return undefined;
  if (card.managed_externally || card.completion?.action === "externally_reported") return "Reported complete · unverified";
  return card.completion?.action === "verify" ? "Verified"
    : card.completion?.action === "merge" ? "Merged"
    : card.completion?.action === "deploy" ? "Deployed" : "Complete";
}

export function externalProvider(card: Pick<BoardCard, "origin" | "assignee">): string {
  const name = card.origin?.tool || card.assignee.harness;
  return ["codex", "codex-subagent"].includes(name || "") ? "Codex" : ["claude", "claude-code", "claude_code", "claude-subagent"].includes(name || "") ? "Claude" : name || "Agent not reported";
}

export function activityLabel(card: Pick<BoardCard, "status" | "current_stage_dispatched_at" | "current_stage_started_at" | "managed_externally" | "external_status">): string | undefined {
  if (card.managed_externally) return ({ active: "Reported active", queued: "Reported queued", blocked: "Reported blocked", failed: "Reported failed", cancelled: "Reported stopped", done: "Reported complete · unverified" } as Record<string, string>)[card.external_status || ""] || "External session";
  if (!["planning", "implementing", "testing", "reviewing", "merging", "deploying", "queued", "running"].includes(card.status)) return undefined;
  if (card.current_stage_started_at) return "Processing";
  return card.current_stage_dispatched_at ? "Starting agent" : "Waiting for worker";
}
