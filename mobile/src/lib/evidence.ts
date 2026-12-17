import type { Branches, CardDraft, HarnessSession, RunDetail, EvidenceReceipt } from "./types";

export function sessionResume(session: HarnessSession) {
  const contextOnly = session.stage === "evidence_answer";
  const command = !contextOnly && session.persistent === true && session.resumable === true
    && typeof session.copy_command === "string" && session.copy_command.trim()
    ? session.copy_command : null;
  return {
    command,
    label: contextOnly ? "Context only · not saved" : session.persistent === false
      ? "Ephemeral · not saved" : command ? "Saved session" : "Resume unavailable",
  };
}

export function repositoryDefault(branches?: Branches | null): string | undefined {
  return branches?.available && branches.default_branch && branches.branches.some((branch) => branch.name === branches.default_branch)
    ? branches.default_branch : undefined;
}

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

/** Advisory session evidence is kept in time order; an absent collection is never a failure. */
export function sessionScreenshotEvidence(run: RunDetail) {
  const head = [...run.jobs].reverse().map(job => job.result?.data?.git?.head).find(Boolean);
  const attempts = run.jobs.flatMap(job => [...(Array.isArray(job.attempt_history) ? job.attempt_history : []).map(attempt => ({ ...job, attempt: attempt.attempt ?? job.attempt, result: attempt.result })), job]);
  const seen = new Set<string>();
  const collections = attempts.flatMap(job => {
    const collection = job.result?.data?.session_screenshots;
    if (!collection) return [];
    const receipts = (Array.isArray(collection.receipts) ? collection.receipts : []).filter(receipt => receipt?.kind === "screenshot" && receipt.observed?.label === "live_capture");
    const identity = `${job.id}|${receipts.length ? receipts.map(r => r.id).sort().join(",") : job.attempt}`;
    if (seen.has(identity)) return [];
    seen.add(identity);
    const images = receipts.flatMap(receipt => (Array.isArray(receipt.artifacts) ? receipt.artifacts : []).flatMap(hash => {
      // An earlier attempt's kept image is listed with its `attempt`; it belongs to that attempt only.
      const candidates = (Array.isArray(run.artifacts) ? run.artifacts : []).filter(item => item?.job_id === job.id && item.sha256 === hash && item.kind === "image" && (typeof receipt.observed.file !== "string" || item.name === receipt.observed.file));
      const artifact = candidates.find(item => item.attempt != null && item.attempt === job.attempt) ?? candidates.find(item => item.attempt == null);
      return artifact ? [{ artifact, receipt, stale: !!head && receipt.scope?.commit !== head }] : [];
    })).sort((a, b) => a.receipt.at_us - b.receipt.at_us || a.artifact.name.localeCompare(b.artifact.name));
    const kept = Number.isSafeInteger(collection.kept) && collection.kept >= 0 ? collection.kept : 0;
    // The counts are the step's record; `missing` says how many kept images this view cannot show beside them.
    return [{ job, ...collection, seen: Number.isSafeInteger(collection.seen) && collection.seen >= 0 ? collection.seen : 0, kept, skipped: Number.isSafeInteger(collection.skipped) && collection.skipped >= 0 ? collection.skipped : 0, images, missing: Math.max(0, kept - images.length) }];
  });
  return collections.sort((a, b) => (a.images[0]?.receipt.at_us ?? Infinity) - (b.images[0]?.receipt.at_us ?? Infinity));
}

/** What the view says when the step's record counts kept images it cannot list. */
export function missingScreenshotsText(missing: number): string {
  return `${missing} kept ${missing === 1 ? "screenshot is" : "screenshots are"} not available in this view. Screenshots are optional.`;
}

export function screenshotReceiptText(receipt: EvidenceReceipt): string {
  const date = new Date(receipt.at_us / 1000);
  const time = Number.isFinite(date.getTime()) ? date.toISOString() : "Time unavailable";
  const tool = typeof receipt.observed.tool === "string" ? receipt.observed.tool : "Tool unavailable";
  const level = typeof receipt.observed.requested_level === "string" ? receipt.observed.requested_level : "Level unavailable";
  return `${time} · ${tool} · ${level} · live_capture`;
}
