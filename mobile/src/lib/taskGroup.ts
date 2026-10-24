import type { CreatedTask } from "./types";
import { completionText } from "./followups.ts";
import { humanStatus } from "./format.ts";
import { recoveryLabel } from "./recovery.ts";
import { ciRecoveryLabel } from "./ciRecovery.ts";

export function createdTaskLabel(task: CreatedTask): string {
  if (task.deleted_at) return "Deleted";
  if (task.restore_paused) return "Restored · paused";
  if (task.status === "waiting_dependencies") return "Waiting for prerequisite";
  if (task.lane === "done" && task.completion) return completionText(task.completion, task.publication);
  if (task.ci_recovery?.status !== "recovered" && ciRecoveryLabel(task.ci_recovery)) return ciRecoveryLabel(task.ci_recovery)!;
  if (task.recovery?.status !== "recovered" && recoveryLabel(task.recovery)) return recoveryLabel(task.recovery)!;
  return humanStatus(task.status);
}
export function taskGroupSummary(tasks: CreatedTask[]) {
  const completed = tasks.filter(task => task.lane === "done" && !!task.completion).length;
  const attention = tasks.filter(task => !task.deleted_at && !task.restore_paused
    && (task.recovery?.requires_owner || task.ci_recovery?.requires_owner || !task.dependency_blocked_reason && ["failed", "blocked", "lost", "unavailable"].includes(task.status))
    && !["queued", "running", "waiting"].includes(task.recovery?.status ?? "")
    && !["queued", "running", "waiting"].includes(task.ci_recovery?.status ?? "")).length;
  const waiting = tasks.filter(task => !task.deleted_at && !task.restore_paused && task.status === "waiting_dependencies").length;
  const remaining = tasks.filter(task => !task.deleted_at && !task.restore_paused && task.status !== "unavailable" && !(task.lane === "done" && task.completion));
  const active = remaining.find(task => ["planning", "implementing", "testing", "reviewing", "merging", "deploying", "running"].includes(task.status));
  return { completed, total: tasks.length, attention, waiting, primary: active ?? remaining[0] ?? null };
}
