import { imageDataURI, validateImageAttachment } from "./images.ts";
import type { AttachmentReceipt, MessageAttachment } from "./types";

/** Message attachments: PNG, JPEG, WebP, GIF images and PDFs, at most 8 per message and 10 MB each. */
export const ATTACHMENT_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf"] as const;
export const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
export const MAX_ATTACHMENTS = 8;
export const PDF_METADATA_NOTE = "PDF metadata was kept as uploaded.";
export const PICKER_MISSING_MESSAGE = "Attaching files needs expo-document-picker, which is not installed in this build.";
export const UNSUPPORTED_TYPE_MESSAGE = "Only PNG, JPEG, WebP, GIF and PDF files can be attached.";

const extensionTypes: Record<string, string> = { png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", webp: "image/webp", gif: "image/gif", pdf: "application/pdf" };

export interface PickedFile { uri: string; name: string; type: string; size: number }
/** One attachment in a composer, from pick to upload receipt. */
export interface PendingAttachment {
  key: string; name: string; type: string; size: number; uri?: string;
  status: "uploading" | "ready" | "error"; progress?: number; error?: string; receipt?: AttachmentReceipt;
}

// The few bits of expo-document-picker used here. The package is loaded lazily and may be absent from a build.
interface PickerAsset { uri: string; name?: string; mimeType?: string; size?: number }
interface PickerResult { canceled: boolean; assets?: PickerAsset[] | null }
interface PickerModule { getDocumentAsync(options: { type?: string | string[]; multiple?: boolean; copyToCacheDirectory?: boolean }): Promise<PickerResult> }
declare const require: (id: string) => unknown;

/** The optional picker, or null when this build does not include it. Metro treats a require in try/catch as optional. */
export function loadPicker(): PickerModule | null {
  try {
    const loaded = require("expo-document-picker") as Partial<PickerModule> | null;
    return loaded && typeof loaded.getDocumentAsync === "function" ? loaded as PickerModule : null;
  } catch {
    return null;
  }
}
export function attachmentsAvailable(load: () => PickerModule | null = loadPicker): boolean { return load() !== null; }

/** The controller-facing name: no path parts or control characters, bounded, extension kept. */
export function safeAttachmentName(name: string | undefined): string {
  const base = (name ?? "").split(/[\\/]/).pop()!.replace(/[\u0000-\u001f\u007f]/g, "").trim();
  if (!base || /^\.+$/.test(base)) return "attachment";
  if (base.length <= 120) return base;
  const dot = base.lastIndexOf(".");
  const extension = dot > 0 && base.length - dot <= 10 ? base.slice(dot) : "";
  return base.slice(0, 120 - extension.length) + extension;
}

/** The declared type of a picked file: the picker's type, or the extension when the picker gave none or a generic one. */
export function declaredType(file: { name?: string; mimeType?: string; type?: string }): string {
  const given = (file.mimeType ?? file.type ?? "").split(";")[0].trim().toLowerCase();
  if (given && given !== "application/octet-stream" && given !== "*/*") return given === "image/jpg" ? "image/jpeg" : given;
  return extensionTypes[(file.name ?? "").split(".").pop()!.toLowerCase()] ?? given;
}

/** A user-readable reason this file cannot be attached, or null when it can. */
export function attachmentProblem(file: { name?: string; mimeType?: string; type?: string; size?: number }): string | null {
  const name = safeAttachmentName(file.name);
  if (!(ATTACHMENT_TYPES as readonly string[]).includes(declaredType(file))) return `${name}: ${UNSUPPORTED_TYPE_MESSAGE}`;
  if (file.size !== undefined && (!Number.isFinite(file.size) || file.size < 1)) return `${name}: This file is empty.`;
  if (file.size !== undefined && file.size > MAX_ATTACHMENT_BYTES) return `${name}: This file is ${formatBytes(file.size)}; attachments are limited to 10 MB.`;
  return null;
}

export function formatBytes(size: number): string {
  if (!Number.isFinite(size) || size < 0) return "unknown size";
  if (size < 1024) return `${Math.round(size)} B`;
  const units = ["KB", "MB", "GB"];
  let value = size / 1024, unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  return `${value >= 10 ? Math.round(value) : Math.round(value * 10) / 10} ${units[unit]}`;
}
export const attachmentLabel = (attachment: { name: string; size: number }): string => `${attachment.name} · ${formatBytes(attachment.size)}`;
export const isPDF = (attachment: { type: string; kind?: string }): boolean => attachment.type === "application/pdf" || attachment.kind === "pdf";
/** The metadata note shown with an attachment; the controller's own note for other kinds, such as removed JPEG location data. */
export function attachmentNote(attachment: { type: string; kind?: string }, receipt?: { note?: string }): string | null {
  return isPDF(attachment) ? PDF_METADATA_NOTE : receipt?.note?.slice(0, 200) || null;
}
/** Whether the controller's recorded attachment can be previewed as an image on this device. */
export function canPreviewAttachment(attachment: MessageAttachment): boolean {
  try { validateImageAttachment(attachment); return true; } catch { return false; }
}

export function remainingAttachmentSlots(count: number): number { return Math.max(0, MAX_ATTACHMENTS - count); }
export const readyAttachmentIds = (items: PendingAttachment[]): string[] => items.filter(item => item.status === "ready" && item.receipt).map(item => item.receipt!.id);
export const attachmentsUploading = (items: PendingAttachment[]): boolean => items.some(item => item.status === "uploading");
export function attachmentSummary(items: PendingAttachment[]): string | null {
  if (!items.length) return null;
  const uploading = items.filter(item => item.status === "uploading").length, failed = items.filter(item => item.status === "error").length;
  const parts = [`${readyAttachmentIds(items).length} of ${items.length} ready`];
  if (uploading) parts.push(`${uploading} uploading`);
  if (failed) parts.push(`${failed} failed · remove or retry before sending`);
  return parts.join(" · ");
}

export interface PickOutcome { files: PickedFile[]; rejected: string[] }
/** Opens the system file picker. Throws the missing-dependency message when this build has no picker. */
export async function pickAttachments(existing = 0, load: () => PickerModule | null = loadPicker): Promise<PickOutcome> {
  const picker = load();
  if (!picker) throw new Error(PICKER_MISSING_MESSAGE);
  const slots = remainingAttachmentSlots(existing);
  if (!slots) throw new Error(`A message can carry at most ${MAX_ATTACHMENTS} attachments.`);
  const result = await picker.getDocumentAsync({ type: [...ATTACHMENT_TYPES], multiple: true, copyToCacheDirectory: true });
  if (result.canceled || !result.assets?.length) return { files: [], rejected: [] };
  const files: PickedFile[] = [], rejected: string[] = [];
  for (const asset of result.assets) {
    const problem = attachmentProblem({ name: asset.name, mimeType: asset.mimeType, size: asset.size });
    if (problem) rejected.push(problem);
    else if (files.length >= slots) rejected.push(`${safeAttachmentName(asset.name)}: A message can carry at most ${MAX_ATTACHMENTS} attachments.`);
    else files.push({ uri: asset.uri, name: safeAttachmentName(asset.name), type: declaredType(asset), size: asset.size ?? 0 });
  }
  return { files, rejected };
}

/** Reads a picked local file (file:, content:, blob: or data: uri) into memory. */
export async function readLocalFile(uri: string): Promise<Blob> {
  const response = await fetch(uri);
  return await response.blob();
}

/** What a file is attached to. A bare string is a brainstorm draft id, as before cards could carry files. */
export type AttachmentScope = string | { kind: "brainstorm" | "card"; id: string };
export const cardScope = (id: string): AttachmentScope => ({ kind: "card", id });
export const scopeId = (scope: AttachmentScope): string => typeof scope === "string" ? scope : scope.id;
/** Controller path of the scope's own resource: `/api/v1/brainstorms/<id>` or `/api/v1/cards/<id>`. No credential. */
export function scopeBase(scope: AttachmentScope): string {
  const kind = typeof scope === "string" ? "brainstorm" : scope.kind;
  return `/api/v1/${kind === "card" ? "cards" : "brainstorms"}/${encodeURIComponent(scopeId(scope))}`;
}
/** Whether a receipt names this scope as its owner. */
const receiptBelongs = (receipt: AttachmentReceipt, scope: AttachmentScope): boolean =>
  typeof scope !== "string" && scope.kind === "card" ? receipt.card_id === scope.id : receipt.draft_id === scopeId(scope);

/** The upload surface of the authenticated API client. `key` makes a retried card upload the same request. */
export interface AttachmentApi {
  uploadAttachment(scope: AttachmentScope, name: string, mime: string, body: Blob | Uint8Array, signal?: AbortSignal, key?: string, options?: { pinned?: boolean }): Promise<AttachmentReceipt>;
  attachmentFile(scope: AttachmentScope, attachment: MessageAttachment, signal?: AbortSignal): Promise<Uint8Array>;
}

/**
 * Uploads one picked file as raw bytes with its declared type. Progress is coarse (0 when reading starts, 1 when the
 * controller has acknowledged it): the platform fetch exposes no upload progress.
 */
export async function uploadAttachment(api: Pick<AttachmentApi, "uploadAttachment">, scope: AttachmentScope, file: PickedFile, onProgress?: (fraction: number) => void, options: { signal?: AbortSignal; read?: (uri: string) => Promise<Blob>; key?: string; pinned?: boolean } = {}): Promise<AttachmentReceipt> {
  const problem = attachmentProblem({ name: file.name, type: file.type, size: file.size || undefined });
  if (problem) throw new Error(problem);
  onProgress?.(0);
  let body: Blob;
  try { body = await (options.read ?? readLocalFile)(file.uri); } catch { throw new Error(`${file.name}: This file could not be read from the device.`); }
  const sizeProblem = attachmentProblem({ name: file.name, type: file.type, size: body.size });
  if (sizeProblem) throw new Error(sizeProblem);
  const receipt = await api.uploadAttachment(scope, safeAttachmentName(file.name), declaredType(file), body, options.signal, options.key, options.pinned === false ? { pinned: false } : undefined);
  if (!receipt || !/^attachment-[a-f0-9]{32}$/.test(receipt.id) || !receiptBelongs(receipt, scope))
    throw new Error("The controller returned an incomplete attachment receipt. Remove the file and attach it again.");
  onProgress?.(1);
  return receipt;
}

const attachmentPath = (scope: AttachmentScope, id: string): string => {
  if (!/^attachment-[a-f0-9]{32}$/.test(id)) throw new Error("This attachment has an unrecognised identifier.");
  return `${scopeBase(scope)}/attachments/${encodeURIComponent(id)}`;
};
/** Controller path of an attachment's bytes. It carries no credential: fetch it with the bearer header. */
export const attachmentFilePath = (scope: AttachmentScope, id: string): string => `${attachmentPath(scope, id)}/file`;
/** Absolute controller URL of an attachment's bytes, for display and diagnostics only; it is not directly fetchable. */
export const attachmentFileURL = (baseUrl: string, scope: AttachmentScope, id: string): string => `${baseUrl.replace(/\/+$/, "")}${attachmentFilePath(scope, id)}`;

/** Authenticated bytes of an attachment, verified against its recorded size by the client. */
export async function fetchAttachmentBytes(api: Pick<AttachmentApi, "attachmentFile">, scope: AttachmentScope, attachment: MessageAttachment, signal?: AbortSignal): Promise<Uint8Array> {
  attachmentPath(scope, attachment.id);
  return await api.attachmentFile(scope, attachment, signal);
}
/** A data URI for an image attachment: the fetched bytes must match the recorded type, or nothing is shown. */
export async function loadAttachmentPreview(api: Pick<AttachmentApi, "attachmentFile">, scope: AttachmentScope, attachment: MessageAttachment, signal?: AbortSignal): Promise<string> {
  validateImageAttachment(attachment);
  return imageDataURI(await fetchAttachmentBytes(api, scope, attachment, signal), attachment.type);
}
