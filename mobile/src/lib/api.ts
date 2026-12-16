import type {
  Board,
  BoardCard,
  Branches,
  CardDraft,
  Lane,
  Connection,
  Machine,
  Run,
  RunDetail,
  Snapshot,
  Usage,
  Artifact,
  Job,
  Project,
  ProjectDraft,
  ProjectPreview,
  PermissionModes,
  ExecutionSettings,
  ExecutionProfile,
  Harness,
  FollowupKind,
  Message,
  BrainstormDraft,
  IdeaChange,
  PlanningPlan,
  AttachmentReceipt,
  MessageAttachment,
} from "./types";
import { scopeBase } from "./attachments.ts";
import type { AttachmentScope } from "./attachments.ts";
import { MAX_ARTIFACT_PREVIEW_BYTES, validateImageArtifact } from "./images.ts";

/** A brainstorm's idea fields, sent only when the owner changed them (docs/v2/ideas.md). */
export type BrainstormSettings = Partial<Pick<BrainstormDraft, "publish_mode" | "pr_auto_merge" | "subagents" | "ci_autofix">> & { target_branch?: string | null };

export class ApiError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export class ApiClient {
  private readonly connection: Connection;
  private readonly transport: typeof fetch;
  constructor(connection: Connection, transport: typeof fetch = fetch) {
    this.connection = connection;
    this.transport = transport.bind(globalThis);
  }

  async request<T>(
    path: string,
    method: "GET" | "POST" | "DELETE" = "GET",
    body?: unknown,
    query?: { project: string; cursor?: string; limit?: number; history?: boolean; q?: string; deleted?: boolean },
  ): Promise<T> {
    if (!path.startsWith("/api/v1/") || /[?#]/.test(path))
      throw new Error("Unsupported controller request.");
    const abort = new AbortController();
    const timeout = setTimeout(() => abort.abort(), 15000);
    try {
      const endpoint = new URL(this.connection.url + path);
      if (query) {
        endpoint.searchParams.set("project", query.project);
        if (query.cursor !== undefined) endpoint.searchParams.set("cursor", query.cursor);
        if (query.limit !== undefined) endpoint.searchParams.set("limit", String(query.limit));
        if (query.history !== undefined) endpoint.searchParams.set("history", query.history ? "1" : "0");
        if (query.q) endpoint.searchParams.set("q", query.q.trim().slice(0, 200));
        if (query.deleted) endpoint.searchParams.set("deleted", "1");
      }
      const response = await this.transport(endpoint.toString(), {
        method,
        headers: {
          Authorization: `Bearer ${this.connection.token}`,
          Accept: "application/json",
          "Content-Type": "application/json",
        },
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: abort.signal,
        redirect: "error",
        cache: "no-store",
      });
      if (!response.ok) {
        if (response.status === 401 || response.status === 403)
          throw new ApiError(
            response.status,
            "Access was refused. Check your controller access key and its permissions.",
          );
        let message = "The controller could not complete this action.";
        try {
          const payload = await response.json();
          if (payload && typeof payload.error === "string")
            message = payload.error.slice(0, 240);
        } catch {
          /* An HTML proxy failure must not enter the conversation. */
        }
        throw new ApiError(response.status, message);
      }
      return (await response.json()) as T;
    } catch (error) {
      if (error instanceof ApiError) throw error;
      throw new Error(
        "The controller is unreachable. Check your connection or VPN, then refresh.",
      );
    } finally {
      clearTimeout(timeout);
    }
  }

  snapshot = () => this.request<Snapshot>("/api/v1/snapshot");
  projects = () => this.request<{ projects: Project[] }>("/api/v1/projects");
  previewProject = (github_repo: string) => this.request<ProjectPreview>("/api/v1/projects/preview", "POST", { github_repo });
  createProject = (draft: ProjectDraft, key: string) => this.request<{ project: Project; created: boolean }>("/api/v1/projects", "POST", { ...draft, idempotency_key: key });
  updateProject = (id: string, draft: Omit<ProjectDraft, "github_repo">, key: string) => this.request<{ project: Project; created?: false }>(`/api/v1/projects/${encodeURIComponent(id)}`, "POST", { ...draft, idempotency_key: key });
  async artifactImage(runId: string, artifact: Artifact, signal?: AbortSignal): Promise<Uint8Array> {
    validateImageArtifact(runId, artifact);
    const abort = new AbortController();
    const cancel = () => abort.abort();
    if (signal?.aborted) abort.abort();
    signal?.addEventListener("abort", cancel);
    const timeout = setTimeout(cancel, 15000);
    try {
      const response = await this.transport(`${this.connection.url}/api/v1/artifacts/${encodeURIComponent(artifact.id)}/file`, {
        headers: { Authorization: `Bearer ${this.connection.token}`, Accept: artifact.mime },
        signal: abort.signal, redirect: "error", cache: "no-store",
      });
      if (!response.ok) throw new ApiError(response.status, response.status === 401 || response.status === 403 ? "Access to this image was refused." : "This image is unavailable from the controller.");
      if (response.redirected || response.headers.get("content-type")?.split(";")[0].trim() !== artifact.mime)
        throw new Error("The image response has an unexpected format.");
      const length = Number(response.headers.get("content-length"));
      if (!Number.isInteger(length) || length !== artifact.size || length > MAX_ARTIFACT_PREVIEW_BYTES)
        throw new Error("The image response exceeds its recorded size or has no bounded length.");
      if (!response.headers.get("cache-control")?.includes("no-store"))
        throw new Error("The controller did not provide private image caching controls.");
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (bytes.length !== artifact.size) throw new Error("The image data does not match its recorded size.");
      return bytes;
    } catch (error) {
      if (error instanceof ApiError) throw error;
      if (abort.signal.aborted) throw new Error("Image loading was stopped. Tap View image to retry.");
      throw new Error("The image could not be loaded privately. Refresh or retry.");
    } finally { clearTimeout(timeout); signal?.removeEventListener("abort", cancel); }
  }
  /**
   * Raw-byte upload of one attachment of a brainstorm or a card: same bearer credential, bounded time, no redirects.
   * A card upload carries its idempotency key, so a retry after a lost reply is the same upload.
   */
  async uploadAttachment(scope: AttachmentScope, name: string, mime: string, body: Blob | Uint8Array, signal?: AbortSignal, key?: string, options: { pinned?: boolean } = {}): Promise<AttachmentReceipt> {
    const abort = new AbortController();
    const cancel = () => abort.abort();
    if (signal?.aborted) abort.abort();
    signal?.addEventListener("abort", cancel);
    const timeout = setTimeout(cancel, 120000);
    try {
      const response = await this.transport(`${this.connection.url}${scopeBase(scope)}/attachments?name=${encodeURIComponent(name)}${key ? `&idempotency_key=${encodeURIComponent(key)}` : ""}${options.pinned === false && typeof scope !== "string" && scope.kind === "card" ? "&pinned=false" : ""}`, {
        method: "POST",
        headers: { Authorization: `Bearer ${this.connection.token}`, Accept: "application/json", "Content-Type": mime },
        body: body as BodyInit, signal: abort.signal, redirect: "error", cache: "no-store",
      });
      if (!response.ok) {
        if (response.status === 401 || response.status === 403)
          throw new ApiError(response.status, "Access was refused. Check your controller access key and its permissions.");
        let message = response.status === 413 ? "This file is larger than the 10 MB attachment limit." : response.status === 415 ? "This file type cannot be attached." : "The controller could not accept this attachment.";
        try {
          const payload = await response.json();
          if (payload && typeof payload.error === "string") message = payload.error.slice(0, 240);
        } catch { /* An HTML proxy failure must not enter the conversation. */ }
        throw new ApiError(response.status, message);
      }
      return (await response.json()) as AttachmentReceipt;
    } catch (error) {
      if (error instanceof ApiError) throw error;
      if (abort.signal.aborted) throw new Error("The upload was stopped or timed out. Remove the file or retry.");
      throw new Error("The controller is unreachable. Check your connection or VPN, then retry the upload.");
    } finally { clearTimeout(timeout); signal?.removeEventListener("abort", cancel); }
  }
  /** Bytes of a recorded attachment, fetched with the bearer credential (never a URL that carries one). */
  async attachmentFile(scope: AttachmentScope, attachment: MessageAttachment, signal?: AbortSignal): Promise<Uint8Array> {
    const abort = new AbortController();
    const cancel = () => abort.abort();
    if (signal?.aborted) abort.abort();
    signal?.addEventListener("abort", cancel);
    const timeout = setTimeout(cancel, 30000);
    try {
      const response = await this.transport(`${this.connection.url}${scopeBase(scope)}/attachments/${encodeURIComponent(attachment.id)}/file`, {
        headers: { Authorization: `Bearer ${this.connection.token}`, Accept: attachment.type },
        signal: abort.signal, redirect: "error", cache: "no-store",
      });
      if (!response.ok) throw new ApiError(response.status, response.status === 401 || response.status === 403 ? "Access to this attachment was refused." : "This attachment is unavailable from the controller.");
      if (response.redirected || response.headers.get("content-type")?.split(";")[0].trim() !== attachment.type)
        throw new Error("The attachment response has an unexpected format.");
      const bytes = new Uint8Array(await response.arrayBuffer());
      if (bytes.length !== attachment.size) throw new Error("The attachment data does not match its recorded size.");
      return bytes;
    } catch (error) {
      if (error instanceof ApiError) throw error;
      if (abort.signal.aborted) throw new Error("Attachment loading was stopped. Tap to retry.");
      throw error instanceof Error && /attachment/.test(error.message) ? error : new Error("The attachment could not be loaded privately. Refresh or retry.");
    } finally { clearTimeout(timeout); signal?.removeEventListener("abort", cancel); }
  }
  run = (id: string) =>
    this.request<RunDetail>(`/api/v1/runs/${encodeURIComponent(id)}`);
  submit = (project: string, idea: string, brain: string, key: string) =>
    this.request<Run>("/api/v1/runs", "POST", {
      project,
      idea,
      brain_harness: brain,
      idempotency_key: key,
      source: "kordlet-mobile",
    });
  message = (id: string, text: string, key?: string, kind: FollowupKind = "auto") =>
    this.request<{ message: Message; job?: Job }>(
      `/api/v1/runs/${encodeURIComponent(id)}/messages`,
      "POST",
      { text, kind, ...(key ? { idempotency_key: key } : {}) },
    );
  brainstorm = (id: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}`);
  /** `settings` are the idea fields the owner changed from the project's (docs/v2/ideas.md); none by default. */
  createBrainstorm = (project: string, idea: string, brain: Harness, key: string, settings: BrainstormSettings = {}) => this.request<BrainstormDraft>("/api/v1/brainstorms", "POST", { project, idea, brain_harness: brain, ...settings, idempotency_key: key });
  /** Changes a draft's idea fields before its plan is added to To do. */
  configureBrainstormIdea = (id: string, fields: BrainstormSettings, revision: number, key: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}`, "POST", { ...fields, revision, idempotency_key: key });
  /** The owner's change to a committed plan's idea: auto-merge, auto-fix, or retry, finish without, re-plan, abandon. */
  updateIdea = (id: string, change: IdeaChange, key: string) => this.request<BrainstormDraft | { draft: BrainstormDraft }>(`/api/v1/brainstorms/${encodeURIComponent(id)}/idea`, "POST", { ...change, idempotency_key: key });
  answerBrainstorm = (id: string, body: { text?: string; answers?: Record<string, string | string[]>; attachments?: string[]; revision: number }, key: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}/messages`, "POST", { ...body, idempotency_key: key });
  retryBrainstorm = (id: string, revision: number, key: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}/retry`, "POST", { revision, idempotency_key: key });
  saveBrainstorm = (id: string, plan: PlanningPlan, revision: number, key: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}`, "POST", { plan, revision, idempotency_key: key });
  configureBrainstorm = (id: string, autopilot: boolean, revision: number, key: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}`, "POST", { autopilot, revision, idempotency_key: key });
  configureBrainstormCI = (id: string, ci_autofix: boolean, revision: number, key: string) => this.request<BrainstormDraft>(`/api/v1/brainstorms/${encodeURIComponent(id)}`, "POST", { ci_autofix, revision, idempotency_key: key });
  trash = (project: string) => this.request<{ cards: BoardCard[]; total: number }>("/api/v1/trash", "GET", undefined, { project });
  deleteCard = (id: string, key: string) => this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}/delete`, "POST", { idempotency_key: key });
  restoreCard = (id: string, key: string) => this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}/restore`, "POST", { idempotency_key: key });
  /** The card stops waiting for a prerequisite in Trash or a cancelled one, and starts from its target branch. */
  startWithoutWaiting = (id: string, prerequisite: string, key: string) => this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}/start-without-waiting`, "POST", { prerequisite, idempotency_key: key });
  /** A project's brainstorms, or with `deleted` the ones in its Trash. */
  brainstorms = (project: string, deleted = false) => this.request<{ drafts: BrainstormDraft[] }>("/api/v1/brainstorms", "GET", undefined, { project, deleted });
  deleteBrainstorm = (id: string, key: string) => this.request<{ draft: BrainstormDraft }>(`/api/v1/brainstorms/${encodeURIComponent(id)}/delete`, "POST", { idempotency_key: key });
  restoreBrainstorm = (id: string, key: string) => this.request<{ draft: BrainstormDraft }>(`/api/v1/brainstorms/${encodeURIComponent(id)}/restore`, "POST", { idempotency_key: key });
  /** Pin or unpin a card attachment; the reply is the card. */
  pinCardAttachment = (id: string, attachmentId: string, pinned: boolean, key: string) => this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}/attachments/${encodeURIComponent(attachmentId)}/pin`, "POST", { pinned, idempotency_key: key });
  /** Remove an attachment from a card; the reply is the card. */
  removeCardAttachment = (id: string, attachmentId: string, key: string) => this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}/attachments/${encodeURIComponent(attachmentId)}/remove`, "POST", { idempotency_key: key });
  configureCardCI = (id: string, ci_autofix: boolean) => this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}`, "POST", { ci_autofix });
  commitBrainstorm = (id: string, revision: number, key: string) => this.request<{ draft: BrainstormDraft; created_cards: BoardCard[]; idempotent?: boolean }>(`/api/v1/brainstorms/${encodeURIComponent(id)}/commit`, "POST", { revision, idempotency_key: key });
  cancel = (id: string) =>
    this.request(`/api/v1/runs/${encodeURIComponent(id)}/cancel`, "POST", {});
  retry = (id: string, job: string, key: string) => this.request<{ ok: boolean }>(`/api/v1/runs/${encodeURIComponent(id)}/retry`, "POST", { job_id: job, idempotency_key: key });
  repair = (id: string, job: string, key: string) => this.request<{ ok: boolean }>(`/api/v1/runs/${encodeURIComponent(id)}/repair`, "POST", { job_id: job, idempotency_key: key });
  control = (paused: boolean) =>
    this.request("/api/v1/control", "POST", { paused });
  machines = () => this.request<{ nodes: Machine[] }>("/api/v1/nodes");
  executionDefaults = () => this.request<ExecutionSettings>("/api/v1/execution/defaults");
  setExecutionDefaults = (defaults: ExecutionSettings["defaults"], key: string) => this.request<ExecutionSettings>("/api/v1/execution/defaults", "POST", { defaults, idempotency_key: key });
  setPermissions = (id: string, modes: { codex: PermissionModes["codex"] | null; claude: PermissionModes["claude"] | null }, key: string, profiles?: Partial<Record<Harness, Partial<ExecutionProfile> | null>>) =>
    this.request<{ node: Machine } | Machine>(`/api/v1/nodes/${encodeURIComponent(id)}/permissions`, "POST", { modes, ...(profiles ? { profiles } : {}), idempotency_key: key });
  setMachine = (id: string, enabled: boolean) =>
    this.request(`/api/v1/nodes/${encodeURIComponent(id)}`, "POST", {
      enabled,
    });
  revokeMachine = (id: string) =>
    this.request(`/api/v1/nodes/${encodeURIComponent(id)}`, "DELETE");
  enroll = (id: string, machine: string, projects: string[]) =>
    this.request<{ credential_path: string; instructions: string }>(
      "/api/v1/nodes",
      "POST",
      { id, machine, projects },
    );
  usage = () => this.request<Usage>("/api/v1/usage");
  board = (project: string, cursor?: string, options: { history?: boolean; q?: string } = {}) =>
    this.request<Board>("/api/v1/board", "GET", undefined, { project, cursor, limit: 10, history: !!options.history || !!options.q?.trim(), q: options.q });
  card = (id: string) =>
    this.request<BoardCard>(`/api/v1/cards/${encodeURIComponent(id)}`);
  createCard = (
    project: string,
    draft: CardDraft,
    lane: "backlog" | "plan",
    key?: string,
  ) =>
    this.request<BoardCard>("/api/v1/cards", "POST", {
      project,
      ...draft,
      lane,
      start_immediately: draft.autopilot || lane === "plan",
      ...(key ? { idempotency_key: key } : {}),
    });
  updateCard = (id: string, draft: CardDraft) =>
    this.request<BoardCard>(
      `/api/v1/cards/${encodeURIComponent(id)}`,
      "POST",
      draft,
    );
  moveCard = (id: string, lane: Lane) =>
    this.request<BoardCard>(
      `/api/v1/cards/${encodeURIComponent(id)}/move`,
      "POST",
      { lane },
    );
  branches = (project: string) =>
    this.request<Branches>(
      `/api/v1/projects/${encodeURIComponent(project)}/branches`,
    );
}
