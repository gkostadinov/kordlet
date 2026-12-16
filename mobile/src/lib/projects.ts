import type { Harness, IdeaSettings, Project, ProjectDraft, PublicationMode } from "./types";

export type FinishChoice = PublicationMode | "preserve";
/** A new project starts in the idea branch mode (docs/v2/ideas.md); an existing one keeps its own. */
export function initialFinishChoice(project?: Project): FinishChoice {
  return project ? project.publication?.mode ?? "preserve" : "idea_branch";
}
/**
 * Existing policy stays unchanged unless the owner explicitly chooses a new mode or changes an idea setting
 * (`settings` against `initial`, both from `ideaSettings`). The branch prefix and auto-merge go only with the idea
 * branch; auto-fix not with verify. The mode goes only when the owner chose a new one: idea settings alone keep the
 * mode and the publisher, and the controller takes them while the project has work.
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
  return { publication: changed };
}

const sameSet = (a: string[], b: string[]) => a.length === b.length && a.every(item => b.includes(item));

/**
 * What a project save sends. A new project sends the whole form; an edit sends only the fields the owner changed, so
 * a change the controller takes while the project has work (idea settings alone) is not refused for the others.
 * `worker_ids` is given only when the owner touched the worker list.
 */
export function projectDraft(project: Project | undefined, form: { github_repo: string; name: string; planner_harness: Harness; test_command: string; worker_ids?: string[] }, publication: Pick<ProjectDraft, "publication">): ProjectDraft {
  const draft: ProjectDraft = { github_repo: form.github_repo };
  if (form.name && form.name !== (project?.name ?? "")) draft.name = form.name;
  if (!project || form.planner_harness !== (project.planner_harness ?? "codex")) draft.planner_harness = form.planner_harness;
  if (project ? form.test_command !== (project.test_command ?? "").trim() : !!form.test_command) draft.test_command = form.test_command;
  if (form.worker_ids && !(project?.selected_workers && sameSet(form.worker_ids, project.selected_workers))) draft.worker_ids = form.worker_ids;
  return { ...draft, ...publication };
}
