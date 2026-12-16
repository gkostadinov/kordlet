import type { BoardCard, BrainstormDraft, CardDraft, CreatedTask, Idea, IdeaSettings, Project, PublishMode } from "./types";

/** What a plan or a new card publishes as, in the order the phone offers them (docs/v2/ideas.md). */
export const publishModes: { id: PublishMode; title: string; note: string }[] = [
  { id: "idea_branch", title: "Idea branch", note: "One branch and one pull request per plan." },
  { id: "per_card", title: "Merge each card", note: "Each card publishes on its own, as the project does." },
  { id: "verify", title: "Verify only", note: "Nothing is published; the verified work stays with the worker." },
];

/** The publish mode a project's own publication gives a new plan or card. */
export function projectPublishMode(project?: Pick<Project, "publication" | "completion_action">): PublishMode {
  const mode = project?.publication?.mode;
  if (mode === "idea_branch") return "idea_branch";
  if (mode === "verify" || (!mode && project?.completion_action === "verify")) return "verify";
  return "per_card";
}

export interface AdvancedChoices { publish_mode: PublishMode; pr_auto_merge: boolean; ci_autofix: boolean; subagents: boolean }

/** The Advanced choices of a new card or brainstorm as the project sets them. */
export function advancedDefaults(project?: Pick<Project, "publication" | "completion_action" | "ci_autofix">): AdvancedChoices {
  const publication = project?.publication;
  return {
    publish_mode: projectPublishMode(project),
    pr_auto_merge: publication?.pr_auto_merge === true,
    ci_autofix: (publication?.auto_fix ?? project?.ci_autofix) !== false,
    subagents: publication?.subagents !== false,
  };
}

/**
 * The idea fields the owner changed from the project's: a controller without ideas never sees one the owner left alone,
 * and `pr_auto_merge` goes only with the idea branch.
 */
export function advancedChanges(defaults: AdvancedChoices, values: Partial<AdvancedChoices>): Pick<CardDraft, "publish_mode" | "pr_auto_merge" | "subagents"> {
  const changes: Pick<CardDraft, "publish_mode" | "pr_auto_merge" | "subagents"> = {};
  const mode = values.publish_mode ?? defaults.publish_mode;
  if (mode !== defaults.publish_mode) changes.publish_mode = mode;
  if (mode === "idea_branch" && values.pr_auto_merge !== undefined && values.pr_auto_merge !== defaults.pr_auto_merge) changes.pr_auto_merge = values.pr_auto_merge;
  if (values.subagents !== undefined && values.subagents !== defaults.subagents) changes.subagents = values.subagents;
  return changes;
}

type CardLike = Pick<CreatedTask, "id" | "lane" | "status"> & { deleted_at?: string | null; title?: string };
const landed = (card?: Pick<CardLike, "lane" | "status">) => !!card && (card.lane === "done" || card.status === "completed");

/** Cards of an idea that landed out of those it still counts. */
export function ideaProgress(idea: Pick<Idea, "card_ids" | "dropped_card_ids"> | null | undefined, cards: CardLike[]): { landed: number; total: number; dropped: number } {
  const dropped = new Set(idea?.dropped_card_ids ?? []);
  const counted = (idea?.card_ids ?? []).filter(id => !dropped.has(id));
  const byId = new Map(cards.map(card => [card.id, card]));
  return { landed: counted.filter(id => landed(byId.get(id))).length, total: counted.length, dropped: dropped.size };
}

export function ideaStatusLabel(status?: string): string {
  return ({ active: "Cards in progress", finishing: "Testing the whole branch", pr_open: "Pull request open", merged: "Merged", needs_owner: "Needs you", closed: "Closed" } as Record<string, string>)[status ?? ""] ?? (status || "Idea");
}

export function ideaChecksLabel(pr?: Idea["pr"]): string {
  const checks = typeof pr?.checks === "string" ? pr.checks : pr?.checks?.state ?? pr?.checks?.status ?? "";
  return ({ passed: "Checks passed", success: "Checks passed", pending: "Checks running", failed: "Checks failing", failure: "Checks failing", none: "No checks" } as Record<string, string>)[checks] ?? (checks ? `Checks: ${checks}` : "");
}

/** The owner can change an idea until it merged or closed. */
export const ideaOpen = (idea?: Pick<Idea, "status"> | null) => !!idea && !["merged", "closed"].includes(idea.status);

/**
 * Whether the idea waits for the owner's Retry, Finish without it or Re-plan: it is `needs_owner`, its `stopped`
 * record names the card, and no re-plan is open. The controller refuses those choices at any other time.
 */
export function ideaWaiting(idea?: Pick<Idea, "status" | "stopped" | "replanning"> | null): boolean {
  return !!idea && idea.status === "needs_owner" && !idea.replanning && typeof idea.stopped?.card_id === "string" && !!idea.stopped.card_id;
}

/**
 * The card the idea waits on (its `stopped` record), or null when it waits on none. Only this card can be retried or
 * finished without; other failed cards of the idea cannot. A stopped finish card (`finish`) is the idea's pull request.
 */
export function stoppedIdeaCard(idea: Pick<Idea, "status" | "stopped" | "replanning"> | null | undefined, cards: CardLike[]): { id: string; title: string; because: string; finish: boolean } | null {
  if (!ideaWaiting(idea)) return null;
  const { card_id: id, title, because, finish } = idea!.stopped!;
  return { id, title: title || cards.find(card => card.id === id)?.title || id, because: because ?? "", finish: finish === true };
}

export type StoppedAction = "retry" | "finish_without" | "replan" | "abandon";

/**
 * What the owner can do about the card an idea waits on, as the controller takes it. An idea of one task made on its
 * own (`oneCard`) has no plan to re-plan, and its task's "finish without" closes the idea. A stopped finish card is
 * retried, re-planned or the idea abandoned, never finished without.
 */
export function stoppedActions(stopped: { finish: boolean } | null, oneCard: boolean): StoppedAction[] {
  if (!stopped) return [];
  if (stopped.finish) return oneCard ? ["retry", "abandon"] : ["retry", "replan", "abandon"];
  return oneCard ? ["retry", "finish_without"] : ["retry", "finish_without", "replan"];
}

/** The note over the stopped card that says what the owner can do. */
export function stoppedNote(stopped: { finish: boolean } | null, oneCard: boolean): string {
  if (!stopped) return "";
  if (stopped.finish) {
    return oneCard
      ? "This idea's finish card stopped. Retry it, or abandon the idea."
      : "This idea's finish card stopped. Retry it, re-plan the rest, or abandon the idea.";
  }
  return oneCard
    ? "This idea's task stopped. Retry it with its finished work kept, or close the idea."
    : "A card of this idea stopped. Retry it with its finished work kept, finish the idea without it, or re-plan the rest.";
}

/** Why the idea's card stopped, in words. */
export function stoppedLabel(because: string): string {
  return ({
    failed: "Failed", cancelled: "Cancelled", trash: "In Trash",
    checks_failed: "PR checks failing: fix them or turn auto-fix on, then retry", not_merged: "PR not merged", checks_pending: "PR checks pending",
  } as Record<string, string>)[because] ?? "Stopped";
}

/** A board card's idea in a few words (`landed/total · branch`), or null for a card of no idea. */
export function cardIdeaLabel(card: Pick<BoardCard, "idea_id" | "idea">, draft?: Pick<BrainstormDraft, "idea" | "created_tasks"> | null): string | null {
  if (!card.idea_id) return null;
  const own = card.idea ?? null;
  const progress = draft?.idea ? ideaProgress(draft.idea, draft.created_tasks ?? []) : null;
  const branch = own?.branch || draft?.idea?.branch || "Idea";
  const done = Number.isInteger(own?.landed) ? own!.landed : progress?.landed;
  const total = Number.isInteger(own?.total) ? own!.total : progress?.total;
  return done !== undefined && total !== undefined ? `${done}/${total} · ${branch}` : branch;
}

/** The idea settings of a project's publication as the form starts them. */
export function ideaSettings(project?: Pick<Project, "publication" | "ci_autofix">): IdeaSettings {
  const publication = project?.publication;
  return {
    branch_prefix: typeof publication?.branch_prefix === "string" ? publication.branch_prefix : "kordlet/",
    pr_auto_merge: publication?.pr_auto_merge === true,
    auto_fix: (publication?.auto_fix ?? project?.ci_autofix) !== false,
    subagents: publication?.subagents !== false,
  };
}

/** Why a branch prefix is refused, or null when it is valid (lowercase, digits and `._-/`, 1–32, ends with `/`). */
export function branchPrefixProblem(value: string): string | null {
  if (!value.length || value.length > 32) return "Use 1 to 32 characters.";
  if (!/^[a-z0-9._\-/]+$/.test(value)) return "Use lowercase letters, digits and . _ - / only.";
  if (!value.endsWith("/")) return "End the prefix with /.";
  if (value.startsWith("/") || value.includes("//")) return "Leave no empty part between slashes.";
  if (value.includes("..")) return "Do not use .. in the prefix.";
  if (value.startsWith("refs/")) return "The prefix cannot start with refs/.";
  return null;
}
