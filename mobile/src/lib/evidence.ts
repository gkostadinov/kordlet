import type { CardDraft } from "./types";

export function quickDraft(
  text: string,
  targetBranch?: string | null,
): CardDraft {
  const task = text.trim();
  if (!task || task.length > 20000)
    throw new Error("Enter a task of up to 20,000 characters.");
  return {
    title: task.split(/\r?\n/)[0].slice(0, 180),
    description: task,
    ...(targetBranch !== undefined ? { target_branch: targetBranch } : {}),
    autopilot: true,
  };
}

export function firstAgentEvidence(
  createdAt: string,
  actionAt?: string | null,
) {
  if (!actionAt || !Number.isFinite(Date.parse(actionAt))) return null;
  const elapsed = (Date.parse(actionAt) - Date.parse(createdAt)) / 1000;
  return {
    started_at: actionAt,
    elapsed_seconds: Number.isFinite(elapsed) && elapsed >= 0 ? elapsed : null,
  };
}
