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
  done: "Work completed under the project’s verification, merge or deployment policy.",
};

export function completionLabel(card: Pick<BoardCard, "lane" | "completion">): string | undefined {
  if (card.lane !== "done") return undefined;
  return card.completion?.action === "verify" ? "Verified"
    : card.completion?.action === "merge" ? "Merged"
    : card.completion?.action === "deploy" ? "Deployed" : "Complete";
}

export function activityLabel(card: Pick<BoardCard, "status" | "current_stage_dispatched_at" | "current_stage_started_at">): string | undefined {
  if (!["planning", "implementing", "testing", "reviewing", "merging", "deploying", "queued", "running"].includes(card.status)) return undefined;
  if (card.current_stage_started_at) return "Processing";
  return card.current_stage_dispatched_at ? "Starting agent" : "Waiting for worker";
}
