import type { Machine, PermissionModes } from "./types";
export const defaultPermissionModes: PermissionModes = { codex: "full_access", claude: "bypass_permissions" };
export const permissionOptions = {
  codex: [["full_access", "Full access"], ["workspace_write", "Workspace write"], ["read_only", "Read only"]],
  claude: [["bypass_permissions", "Bypass permissions"], ["accept_edits", "Accept edits"], ["default", "Standard permissions"]],
} as const;
export function permissionStatus(node: Pick<Machine, "permission_mode_status">): string {
  const value = node.permission_mode_status;
  if (typeof value === "string") return value === "effective" ? "Worker has applied the saved modes." : value === "pending" ? "Saved modes are waiting for the worker." : "Applies to the next coding job.";
  if (value?.status) return permissionStatus({ permission_mode_status: value.status });
  if (value) return (["codex", "claude"] as const).filter((key) => ["effective", "pending"].includes(value[key] || "")).map((key) => `${key === "codex" ? "Codex" : "Claude"}: ${value[key]}`).join(" · ") || "Applies to the next coding job.";
  return "Applies to the next coding job.";
}
