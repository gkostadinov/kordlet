import type { Project, ProjectDraft, PublicationMode } from "./types";

export type FinishChoice = PublicationMode | "preserve";
export function initialFinishChoice(project?: Project): FinishChoice {
  return project ? project.publication?.mode ?? "preserve" : "auto_merge";
}
/** Existing policy stays unchanged unless the owner explicitly chooses a new mode. */
export function publicationChange(project: Project | undefined, choice: FinishChoice): Pick<ProjectDraft, "publication"> {
  if (project && (choice === "preserve" || choice === project.publication?.mode)) return {};
  if (choice !== "verify" && choice !== "auto_merge") return {};
  return { publication: { mode: choice } };
}
