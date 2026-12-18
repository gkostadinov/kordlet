import type { Job, Message, Run, RunDetail } from "./types";

export function runDestination(run: Pick<Run, "id" | "kind" | "brainstorm_id">, details = false) {
  return run.kind === "brainstorm" && run.brainstorm_id && !details
    ? { pathname: "/brainstorm/[id]" as const, params: { id: run.brainstorm_id } }
    : { pathname: "/run/[id]" as const, params: { id: run.id, ...(details ? { view: "details" } : {}) } };
}

/** Whether another card's agent wrote the message, or this card's agent wrote it to another card: untrusted agent
 * data, shown as plain text, never as Kordlet's or the owner's words. */
export function isAgentMessage(message: Pick<Message, "role" | "kind">): boolean {
  return message.role === "agent" || message.kind === "agent_message";
}

/** The label of a message between cards' agents: who wrote it to whom. */
export function agentMessageLabel(message: Pick<Message, "agent_message">): string {
  const meta = message.agent_message ?? {};
  const other = (title?: string, id?: string) => `“${title || id || "another card"}”`;
  const head = meta.direction === "out"
    ? `This card’s agent → the agent of ${other(meta.to_title, meta.to_card)}`
    : `The agent of ${other(meta.from_title, meta.from_card)} → this card’s agent`;
  return `${head}${meta.reply_to ? " · reply" : ""} · agent data`;
}

/** The label above a run's message. */
export function messageLabel(message: Message): string {
  if (message.role === "user") return "You";
  if (isAgentMessage(message)) return agentMessageLabel(message);
  if (message.source === "controller_evidence") return "Recorded evidence";
  if (message.role === "system") return "Run status";
  return "Kordlet";
}

export function conversationMessages(run: RunDetail): Message[] {
  const messages = [...run.messages];
  for (const job of run.jobs) {
    if (job.stage !== "answer" || job.status !== "succeeded" || !job.result?.summary) continue;
    if (!messages.some((message) => message.job_id === job.id || (!message.job_id && message.text === job.result?.summary))) {
      messages.push({ id: `answer-${job.id}`, role: "assistant", text: job.result.summary, created_at: job.completed_at });
    }
  }
  return messages;
}

export function followupState(job: Job): { title: string; detail: string; error: boolean } | null {
  if (job.stage !== "answer" || job.status === "succeeded") return null;
  const provider = job.harness === "claude" ? "Claude" : job.harness === "codex" ? "Codex" : "an agent";
  if (job.dispatch?.reason === "automatic_recovery_waiting") return {
    title: "Answer recovery is waiting",
    detail: job.dispatch.message || "Your question is retained. Automatic recovery is waiting for an available worker.",
    error: false,
  };
  if (job.status === "queued") return {
    title: "Question saved · waiting for a worker",
    detail: job.dispatch?.message || `Waiting for an available worker with ${provider}. Your question is retained in this conversation.`,
    error: false,
  };
  if (job.status === "running") return {
    title: "Preparing your answer",
    detail: job.dispatch?.message || `${provider}${job.worker_id ? ` on ${job.worker_id}` : ""} has been assigned. Waiting for its reply.`,
    error: false,
  };
  if (["failed", "blocked", "cancelled", "lost"].includes(job.status)) return {
    title: job.status === "cancelled" ? "Follow-up stopped" : "The follow-up needs attention",
    detail: job.dispatch?.message || job.result?.error || job.result?.summary || job.error || "No answer was recorded. Check the worker details, then send your question again.",
    error: true,
  };
  return null;
}

export function providerAvailabilityReason(provider: string, worker: string, reason?: string): string {
  const name = provider === "claude" ? "Claude" : provider === "codex" ? "Codex" : provider;
  if (reason === "login_required") return `${name} needs sign-in on ${worker}. This is that worker’s agent account; your Kordlet connection is separate.`;
  if (reason === "unsupported") return `${name} does not report account limits through this worker.`;
  return reason?.replace(/_/g, " ") || "No account-limit observation is available. This does not mean the quota is empty.";
}
