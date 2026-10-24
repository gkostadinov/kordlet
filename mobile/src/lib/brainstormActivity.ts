import type { BrainstormDraft, Message } from "./types";
import type { DraftEdits } from "./brainstorm";

export interface BrainstormActivity {
  state: "sending" | "queued" | "starting" | "working" | "retrying" | "unconfirmed";
  title: string;
  detail: string;
  connectionInterrupted: boolean;
}
/** Observed server state wins over an uncertain delivery; neither grants a new POST. */
export function brainstormActivity(draft: BrainstormDraft, local: DraftEdits = {}, connectionError = false): BrainstormActivity | null {
  const roundRequest = local.request && ["message", "retry"].includes(local.request.action);
  if (roundRequest && local.sending) return { state: "sending", title: local.request?.action === "retry" ? "Requesting another round…" : "Sending your reply…", detail: "Waiting for the controller receipt.", connectionInterrupted: connectionError };
  const job = draft.active_job;
  const provider = draft.brain_harness === "claude" ? "Claude" : "Codex";
  if (draft.status === "thinking") {
    let state: BrainstormActivity["state"] = "queued", title = "Reply queued";
    if (job?.status === "running") {
      state = job.provider_started_at ? "working" : "starting";
      title = job.provider_started_at ? `${provider} is working…` : `Preparing ${provider}’s reply…`;
    } else if ((job?.attempt ?? 0) > 1 || job?.brainstorm_retry_reason) {
      state = "retrying"; title = "Retrying this round";
    }
    const limit = job?.max_attempts, attempt = job?.attempt;
    const receipt = attempt && limit ? `Attempt ${attempt} of ${limit}. ` : "";
    return { state, title, detail: `${receipt}${job?.worker_id ? `Worker: ${job.worker_id}. ` : ""}${state === "working" ? "The selected main brain is preparing its reply." : "Waiting for the selected main brain; your answers are kept."}`, connectionInterrupted: connectionError || !!(roundRequest && local.error) };
  }
  if (roundRequest) return { state: "unconfirmed", title: "Delivery unconfirmed", detail: "The reply may have been accepted. Refresh or retry the same request; your text and answers are kept.", connectionInterrupted: true };
  if ((local.acknowledgedRoundRevision ?? -1) > draft.revision) return { state: "queued", title: "Reply queued", detail: "The controller accepted this round. Refreshing its latest status.", connectionInterrupted: connectionError };
  return null;
}

export function isBrainstormSystemMessage(message: Message): boolean {
  return message.source === "controller" || ["system", "controller"].includes(message.role) || ["failed", "blocked"].includes(message.status ?? "");
}
/** Old controllers stored failures as assistant text. Keep them out of provider dialogue. */
export function brainstormSystemNotice(message: Message): { title: string; detail: string } {
  const failed = ["failed", "blocked"].includes(message.status ?? "");
  return { title: failed ? "The reply couldn’t be completed" : "Kordlet update", detail: message.text.slice(0, 1000) };
}
