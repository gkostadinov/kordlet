import { test } from "node:test";
import assert from "node:assert/strict";

import {
  MAX_ATTACHMENTS,
  MAX_BYTES,
  declaredType,
  errorText,
  fetchBlob,
  filePath,
  formatSize,
  kindOf,
  pastedName,
  upload,
  uploadPath,
  validateFile,
} from "./attachments.js";
import { attachmentsOf, isThinking, statusText } from "./index.js";

test("sizes are written in words", () => {
  assert.equal(formatSize(0), "0 B");
  assert.equal(formatSize(812), "812 B");
  assert.equal(formatSize(1536), "1.5 KB");
  assert.equal(formatSize(1024), "1 KB");
  assert.equal(formatSize(12 * 1024 + 300), "12 KB");
  assert.equal(formatSize(MAX_BYTES), "10 MB");
  assert.equal(formatSize(3.4 * 1024 * 1024), "3.4 MB");
  assert.equal(formatSize(-1), "");
});

test("the declared type is the browser's, or the extension's when the browser gave none", () => {
  assert.equal(declaredType({ name: "a.png", type: "image/png" }), "image/png");
  assert.equal(declaredType({ name: "a.PDF", type: "" }), "application/pdf");
  assert.equal(declaredType({ name: "a.jpeg", type: "application/octet-stream" }), "image/jpeg");
  assert.equal(declaredType({ name: "a.jpg", type: "image/jpg" }), "image/jpeg");
  assert.equal(declaredType({ name: "a.txt", type: "" }), "");
  assert.equal(declaredType({ name: "a", type: "Image/WebP; charset=x" }), "image/webp");
  assert.equal(kindOf("application/pdf"), "pdf");
  assert.equal(kindOf("image/gif"), "image");
  assert.equal(kindOf("image/svg+xml"), "");
});

test("a file is refused before upload for its type, size, emptiness and the count", () => {
  assert.equal(validateFile({ name: "a.png", type: "image/png", size: 10 }, 0), null);
  assert.equal(validateFile({ name: "a.pdf", type: "application/pdf", size: MAX_BYTES }, 7), null);
  assert.match(validateFile({ name: "a.pdf", type: "application/pdf", size: MAX_BYTES + 1 }, 0) ?? "", /a\.pdf.*10\.0?0? ?MB|limit is 10 MB/);
  assert.match(validateFile({ name: "big.png", type: "image/png", size: 12 * 1024 * 1024 }, 0) ?? "", /12 MB.*limit is 10 MB/);
  assert.match(validateFile({ name: "x.docx", type: "application/vnd.openxmlformats", size: 5 }, 0) ?? "", /only PNG, JPEG, WebP and GIF images and PDFs/);
  assert.match(validateFile({ name: "x.svg", type: "image/svg+xml", size: 5 }, 0) ?? "", /only PNG/);
  assert.match(validateFile({ name: "e.png", type: "image/png", size: 0 }, 0) ?? "", /empty/);
  assert.match(validateFile({ name: "a.png", type: "image/png", size: 5 }, MAX_ATTACHMENTS) ?? "", /at most 8 attachments/);
});

test("a pasted image gets a name the owner can tell apart", () => {
  assert.equal(pastedName("image/png", 1), "pasted-image-1.png");
  assert.equal(pastedName("image/jpeg", 2), "pasted-image-2.jpg");
  assert.equal(pastedName("application/pdf", 3), "pasted-document-3.pdf");
});

test("routes encode the draft, the file name and the attachment", () => {
  assert.equal(uploadPath("brainstorm-1", "my report #1.pdf"), "/api/v1/brainstorms/brainstorm-1/attachments?name=my%20report%20%231.pdf");
  assert.equal(filePath("b/1", "attachment-ab"), "/api/v1/brainstorms/b%2F1/attachments/attachment-ab/file");
});

test("an error is the server's sentence, v1's or v2's, else words from the status", () => {
  assert.equal(errorText(415, '{"error":"Unsupported type"}'), "Unsupported type");
  assert.equal(errorText(400, '{"error":{"code":"bad","message":"Bad name"}}'), "Bad name");
  assert.match(errorText(413, "<html>"), /too large/);
  assert.match(errorText(403, ""), /session/);
  assert.equal(errorText(500, ""), "The upload failed (HTTP 500).");
});

/** A stand-in for XMLHttpRequest that records what is sent and lets the test finish it. */
function fakeXhr() {
  const x = {
    headers: /** @type {Record<string, string>} */ ({}),
    upload: /** @type {any} */ ({}),
    status: 0,
    responseText: "",
    opened: /** @type {string[]} */ ([]),
    sent: /** @type {any} */ (null),
    /** @param {string} m @param {string} u */
    open(m, u) { x.opened = [m, u]; },
    /** @param {string} k @param {string} v */
    setRequestHeader(k, v) { x.headers[k] = v; },
    /** @param {any} b */
    send(b) { x.sent = b; },
    abort() { /** @type {any} */ (x).onabort?.(); },
  };
  return /** @type {any} */ (x);
}

test("an upload posts the raw file with its declared type and reports progress", async () => {
  const x = fakeXhr();
  const file = { name: "r.pdf", type: "application/pdf", size: 100 };
  /** @type {number[][]} */
  const seen = [];
  const { promise } = upload({ draftId: "brainstorm-1", file: /** @type {any} */ (file), xhr: x, onProgress: (l, t) => seen.push([l, t]) });
  assert.deepEqual(x.opened, ["POST", "/api/v1/brainstorms/brainstorm-1/attachments?name=r.pdf"]);
  assert.equal(x.headers["Content-Type"], "application/pdf");
  assert.equal(x.sent, file);
  x.upload.onprogress({ loaded: 40, total: 100, lengthComputable: true });
  x.upload.onprogress({ loaded: 100, total: 0, lengthComputable: false });
  assert.deepEqual(seen, [[40, 100], [100, 100]]);
  x.status = 200;
  x.responseText = JSON.stringify({ id: "attachment-1", name: "r.pdf", note: "PDF metadata was kept as uploaded.", pdf_metadata_kept: true });
  x.onload();
  const answer = await promise;
  assert.equal(answer.id, "attachment-1");
  assert.equal(answer.pdf_metadata_kept, true);
});

test("a refused upload rejects with the server's message, a dropped one with a sentence, an abort with AbortError", async () => {
  const refused = fakeXhr();
  const a = upload({ draftId: "d", file: /** @type {any} */ ({ name: "a.png", type: "image/png", size: 1 }), xhr: refused });
  refused.status = 415;
  refused.responseText = '{"error":"Unsupported media type"}';
  refused.onload();
  await assert.rejects(a.promise, /Unsupported media type/);

  const dropped = fakeXhr();
  const b = upload({ draftId: "d", file: /** @type {any} */ ({ name: "a.png", type: "image/png", size: 1 }), xhr: dropped });
  dropped.onerror();
  await assert.rejects(b.promise, /could not reach the controller/);

  const aborted = fakeXhr();
  const c = upload({ draftId: "d", file: /** @type {any} */ ({ name: "a.png", type: "image/png", size: 1 }), xhr: aborted });
  c.abort();
  await assert.rejects(c.promise, (e) => /** @type {Error} */ (e).name === "AbortError");

  const odd = fakeXhr();
  const d = upload({ draftId: "d", file: /** @type {any} */ ({ name: "a.png", type: "image/png", size: 1 }), xhr: odd });
  odd.status = 200;
  odd.responseText = "<html>";
  odd.onload();
  await assert.rejects(d.promise, /cannot read/);
});

test("a stored file is fetched with the session and given only a type the server accepts", async () => {
  /** @type {any[]} */
  const calls = [];
  /** @param {any} u @param {any} o */
  const doFetch = async (u, o) => {
    calls.push([u, o]);
    return new Response(new Uint8Array([1, 2, 3]), { status: 200, headers: { "content-type": "text/html" } });
  };
  const blob = await fetchBlob("brainstorm-1", { id: "attachment-1", name: "a.png", type: "image/png", kind: "image", size: 3 }, /** @type {any} */ (doFetch));
  assert.equal(blob.type, "image/png");
  assert.equal(blob.size, 3);
  assert.equal(calls[0][0], "/api/v1/brainstorms/brainstorm-1/attachments/attachment-1/file");
  assert.equal(calls[0][1].credentials, "same-origin");
  await assert.rejects(fetchBlob("d", { id: "x", name: "p.html", type: "text/html", kind: "image", size: 1 }, /** @type {any} */ (doFetch)), /not a type this page opens/);
  const gone = async () => new Response('{"error":"No such attachment"}', { status: 404 });
  await assert.rejects(fetchBlob("d", { id: "x", name: "a.png", type: "image/png", kind: "image", size: 1 }, /** @type {any} */ (gone)), /No such attachment/);
});

test("a message's attachments are its well-formed references; a draft is thinking while a round is queued or running", () => {
  assert.deepEqual(attachmentsOf({}), []);
  assert.deepEqual(attachmentsOf({ attachments: [{ id: "attachment-1", name: "a.png" }, null, { id: 3 }, { name: "x" }] }).map((r) => r.id), ["attachment-1"]);
  assert.equal(isThinking({ status: "thinking" }), true);
  assert.equal(isThinking({ status: "ready", active_job: { status: "running" } }), true);
  assert.equal(isThinking({ status: "ready" }), false);
  assert.equal(statusText({ status: "thinking" }), "The lead agent is replying");
  assert.equal(statusText({ status: "committed" }), "Added to To do");
});
