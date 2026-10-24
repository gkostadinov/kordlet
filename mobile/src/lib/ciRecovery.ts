import type { CIRecoveryInfo } from "./types";
export function ciRecoveryLabel(recovery?: CIRecoveryInfo): string | null {
  return recovery ? ({ queued: "CI repair queued", running: "Repairing CI", waiting: "CI repair waiting", recovered: "CI repaired", needs_owner: "CI needs attention" })[recovery.status] || null : null;
}
export function ciRecoveryAttempts(recovery: CIRecoveryInfo): string | null {
  return Number.isInteger(recovery.attempt) && Number.isInteger(recovery.limit) && recovery.attempt >= 0 && recovery.limit > 0
    ? `CI repair attempt ${recovery.attempt} of ${recovery.limit}` : null;
}
