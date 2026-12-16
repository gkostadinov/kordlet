// Attachments of a brainstorm message: what may be attached, the checks made before a byte is sent, the upload with
// its progress, and the fetch of a stored file back as a blob (the owner routes need the app's credentials, so a file
// cannot be an `<img src>` or a plain link when the session is not a cookie).
//
// The routes (owner only, like the other `/api/v1/brainstorms` routes):
//   POST /api/v1/brainstorms/<draft>/attachments?name=<file name>   the raw bytes, `Content-Type` the declared type
//   GET  /api/v1/brainstorms/<draft>/attachments/<id>/file          the bytes
// and a message names what it carries by `attachments: [<id>, ...]`.

/** What one message may carry. */
export const MAX_ATTACHMENTS = 8;
/** The largest file, in bytes (10 MiB). */
export const MAX_BYTES = 10 * 1024 * 1024;
/** The types the server accepts. */
export const ACCEPT_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf"];
/** The `accept` of a file picker. */
export const ACCEPT = ACCEPT_TYPES.join(",");

/** The type a file name's extension stands for, for a file the browser gave no type. */
const BY_EXTENSION = /** @type {Record<string, string>} */ ({
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  webp: "image/webp",
  gif: "image/gif",
  pdf: "application/pdf",
});

/** @typedef {{id: string, name: string, type: string, kind: string, size: number, sha256?: string}} AttachmentRef */
/** @typedef {AttachmentRef & {draft_id?: string, card_id?: string, pinned?: boolean, source?: string, added_at?: string, pdf_metadata_kept?: boolean, note?: string, created_at?: string}} Attachment */

/** A size in words: "812 B", "12.4 KB", "10 MB". @param {number} bytes */
export function formatSize(bytes) {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n < 0) return "";
  if (n < 1024) return `${Math.round(n)} B`;
  /** @param {number} v */
  const trim = (v) => (v >= 10 ? String(Math.round(v)) : v.toFixed(1).replace(/\.0$/, ""));
  if (n < 1024 * 1024) return `${trim(n / 1024)} KB`;
  if (n < 1024 * 1024 * 1024) return `${trim(n / (1024 * 1024))} MB`;
  return `${trim(n / (1024 * 1024 * 1024))} GB`;
}

/** The type a file will be declared as: the browser's, or by its extension; `""` when it is neither. @param {{name: string, type?: string}} file */
export function declaredType(file) {
  const type = String(file.type ?? "").toLowerCase().split(";")[0].trim();
  if (type && type !== "application/octet-stream" && type !== "*/*") return type === "image/jpg" ? "image/jpeg" : type;
  const dot = String(file.name).lastIndexOf(".");
  return (dot < 0 ? "" : BY_EXTENSION[String(file.name).slice(dot + 1).toLowerCase()]) ?? type;
}

/** `"image"` or `"pdf"` for an accepted type, otherwise `""`. @param {string} type */
export function kindOf(type) {
  if (type === "application/pdf") return "pdf";
  return ACCEPT_TYPES.includes(type) ? "image" : "";
}

/**
 * Why `file` cannot be attached, as a sentence for the owner, or `null` when it can. Checked before anything is sent,
 * so the owner is told at once and no bytes leave the browser for a file the server would refuse.
 * @param {{name: string, type?: string, size: number}} file @param {number} alreadyAttached files already in the message
 * @returns {string | null}
 */
export function validateFile(file, alreadyAttached) {
  const name = file.name || "This file";
  if (alreadyAttached >= MAX_ATTACHMENTS) {
    return `${name} was not added: a message holds at most ${MAX_ATTACHMENTS} attachments.`;
  }
  if (!kindOf(declaredType(file))) {
    return `${name} was not added: only PNG, JPEG, WebP and GIF images and PDFs can be attached.`;
  }
  if (file.size === 0) return `${name} was not added: the file is empty.`;
  if (file.size > MAX_BYTES) {
    return `${name} was not added: it is ${formatSize(file.size)}, and the limit is ${formatSize(MAX_BYTES)} per file.`;
  }
  return null;
}

/** A name for a pasted image, which the browser calls `image.png`. @param {string} type @param {number} n */
export function pastedName(type, n) {
  const ext = { "image/png": "png", "image/jpeg": "jpg", "image/webp": "webp", "image/gif": "gif", "application/pdf": "pdf" }[type] ?? "png";
  return `pasted-${kindOf(type) === "pdf" ? "document" : "image"}-${n}.${ext}`;
}

/**
 * The base path of a scope's attachments: a brainstorm draft's, or a card's. A scope is a draft id (the brainstorm
 * routes, as before) or a base path that starts with `/api/` (`/api/v1/cards/<id>`), so the helpers below serve both.
 * @param {string} scope
 */
export function scopeBase(scope) {
  return scope.startsWith("/api/") ? scope : brainstormBase(scope);
}

/** The base path of a draft. @param {string} draftId */
export function brainstormBase(draftId) {
  return `/api/v1/brainstorms/${encodeURIComponent(draftId)}`;
}

/** The base path of a card. @param {string} cardId */
export function cardBase(cardId) {
  return `/api/v1/cards/${encodeURIComponent(cardId)}`;
}

/** The route that stores a file; `key` makes a repeat of the same upload one upload; `pinned: false` stores a card file unpinned (a steer's file). @param {string} scope @param {string} name @param {string} [key] @param {boolean} [pinned] */
export function uploadPath(scope, name, key, pinned) {
  return `${scopeBase(scope)}/attachments?name=${encodeURIComponent(name)}${key ? `&idempotency_key=${encodeURIComponent(key)}` : ""}${pinned === false ? "&pinned=false" : ""}`;
}

/** The route of a stored file's bytes. @param {string} scope @param {string} id */
export function filePath(scope, id) {
  return `${scopeBase(scope)}/attachments/${encodeURIComponent(id)}/file`;
}

/**
 * The server's sentence from an error body: v1's `{"error": "text"}`, v2's `{"error": {"message": "text"}}`, else a
 * sentence from the status. @param {number} status @param {string} text the response body
 */
export function errorText(status, text) {
  try {
    const body = JSON.parse(text);
    const e = body?.error ?? body?.message;
    if (typeof e === "string" && e) return e;
    if (e && typeof e.message === "string" && e.message) return e.message;
  } catch {
    // Not JSON: fall through to the status.
  }
  if (status === 413) return "The file is too large for the server.";
  if (status === 415) return "The server does not accept this type of file.";
  if (status === 401 || status === 403) return "Your session has ended. Sign in again, then retry.";
  return `The upload failed (HTTP ${status}).`;
}

/**
 * Uploads one file with its progress. `XMLHttpRequest` is used for `upload.onprogress`; the session cookie is sent
 * as it is for every same-origin request of the app.
 * The file goes to a draft (`draftId`) or to any scope's base path (`base`, such as `cardBase(id)`), with an optional
 * idempotency `key`.
 * @param {{draftId?: string, base?: string, key?: string, pinned?: boolean, file: File, onProgress?: (loaded: number, total: number) => void, xhr?: XMLHttpRequest}} o
 * @returns {{promise: Promise<Attachment>, abort: () => void}}
 */
export function upload({ draftId, base, key, pinned, file, onProgress, xhr = new XMLHttpRequest() }) {
  const promise = new Promise((resolve, reject) => {
    xhr.open("POST", uploadPath(base ?? draftId ?? "", file.name, key, pinned));
    xhr.setRequestHeader("Content-Type", declaredType(file));
    xhr.setRequestHeader("Accept", "application/json");
    xhr.upload.onprogress = (e) => onProgress?.(e.loaded, e.lengthComputable ? e.total : file.size);
    xhr.onload = () => {
      if (xhr.status >= 200 && xhr.status < 300) {
        try {
          const data = JSON.parse(xhr.responseText);
          if (data && typeof data.id === "string") {
            resolve(data);
            return;
          }
        } catch {
          // Fall through.
        }
        reject(new Error("The server answered the upload with something this page cannot read."));
      } else {
        reject(new Error(errorText(xhr.status, xhr.responseText)));
      }
    };
    xhr.onerror = () => reject(new Error("The upload could not reach the controller. Check the connection, then retry."));
    xhr.ontimeout = () => reject(new Error("The upload timed out. Retry it."));
    xhr.onabort = () => reject(new DOMException("Aborted", "AbortError"));
    xhr.send(file);
  });
  return { promise, abort: () => xhr.abort() };
}

/**
 * A stored file as a blob, for a thumbnail or a new tab. The blob carries the type the message declared for it, and
 * only if that is one the server accepts: a file served as anything else (HTML, say) is never turned into a page of
 * this app. @param {string} draftId a draft id or a scope base path @param {AttachmentRef} ref @param {typeof fetch} [doFetch]
 * @returns {Promise<Blob>}
 */
export async function fetchBlob(draftId, ref, doFetch = globalThis.fetch.bind(globalThis)) {
  if (!ACCEPT_TYPES.includes(ref.type)) throw new Error(`${ref.name} is not a type this page opens.`);
  const response = await doFetch(filePath(draftId, ref.id), { credentials: "same-origin", cache: "no-store" });
  if (!response.ok) throw new Error(errorText(response.status, await response.text().catch(() => "")));
  return new Blob([await response.arrayBuffer()], { type: ref.type });
}
