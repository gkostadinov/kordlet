import type { IdeaSettings, Project, ProjectDraft, PublicationMode } from "./types";

export type FinishChoice = PublicationMode | "preserve";
/** A new project starts in the idea branch mode (docs/v2/ideas.md); an existing one keeps its own. */
export function initialFinishChoice(project?: Project): FinishChoice {
  return project ? project.publication?.mode ?? "preserve" : "idea_branch";
}
/**
 * Existing policy stays unchanged unless the owner explicitly chooses a new mode or changes an idea setting
 * (`settings` against `initial`, both from `ideaSettings`). The branch prefix and auto-merge go only with the idea
 * branch; auto-fix not with verify.
 */
export function publicationChange(project: Project | undefined, choice: FinishChoice, settings?: IdeaSettings, initial?: IdeaSettings): Pick<ProjectDraft, "publication"> {
  const mode = choice === "preserve" ? project?.publication?.mode : choice;
  const changed: Partial<IdeaSettings> = {};
  if (settings && initial) {
    for (const key of Object.keys(settings) as (keyof IdeaSettings)[]) if (settings[key] !== initial[key]) (changed as Record<string, unknown>)[key] = settings[key];
    if (mode !== "idea_branch") { delete changed.branch_prefix; delete changed.pr_auto_merge; }
    if (mode === "verify") delete changed.auto_fix;
  }
  const modeChanged = choice !== "preserve" && !(project && choice === project.publication?.mode);
  const sendable = choice === "verify" || choice === "auto_merge" || choice === "idea_branch";
  if (modeChanged && sendable) return { publication: { mode: choice, ...changed } };
  if (!Object.keys(changed).length) return {};
  return { publication: { ...(mode === "verify" || mode === "auto_merge" || mode === "idea_branch" ? { mode } : {}), ...changed } };
}
