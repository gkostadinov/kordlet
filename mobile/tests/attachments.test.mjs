import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { ApiClient } from "../src/lib/api.ts";
import {
  ATTACHMENT_TYPES, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS, PDF_METADATA_NOTE, PICKER_MISSING_MESSAGE,
  attachmentFilePath, attachmentFileURL, attachmentLabel, attachmentNote, attachmentProblem, attachmentSummary, attachmentsAvailable,
  attachmentsUploading, canPreviewAttachment, declaredType, fetchAttachmentBytes, formatBytes, loadAttachmentPreview, pickAttachments,
  readyAttachmentIds, safeAttachmentName, uploadAttachment,
} from "../src/lib/attachments.ts";
import { acceptDraftMutation, draftEdits, retainDraftMutation, setDraftAttachments } from "../src/lib/brainstorm.ts";
import { imageDataURI } from "../src/lib/images.ts";

const connection = { url: "https://controller.example.com", token: "disposable-test-credential-12345" };
const id = "attachment-" + "a".repeat(32), sha = "b".repeat(64);
const png = Uint8Array.from([137, 80, 78, 71, 13, 10, 26, 10]);
const gif = new TextEncoder().encode("GIF89a\u0001\u0000");
const image = { id, name: "shot.png", type: "image/png", kind: "image", size: png.length, sha256: sha };
const pdf = { id: "attachment-" + "c".repeat(32), name: "report.pdf", type: "application/pdf", kind: "pdf", size: 12345, sha256: "d".repeat(64) };
const receipt = { ...pdf, draft_id: "draft-one", project: "demo", pdf_metadata_kept: true, note: PDF_METADATA_NOTE, created_at: "2026-11-27T00:00:00Z" };

test("attachment limits and accepted types match the controller contract", () => {
  assert.deepEqual([...ATTACHMENT_TYPES], ["image/png", "image/jpeg", "image/webp", "image/gif", "application/pdf"]);
  assert.equal(MAX_ATTACHMENT_BYTES, 10 * 1024 * 1024);
  assert.equal(MAX_ATTACHMENTS, 8);
});
test("client-side validation checks type, size and emptiness, and infers a type from the extension when the picker gives none", () => {
  assert.equal(attachmentProblem({ name: "a.png", mimeType: "image/png", size: 10 }), null);
  assert.equal(attachmentProblem({ name: "a.PDF", mimeType: "application/octet-stream", size: 10 }), null);
  assert.equal(declaredType({ name: "photo.jpg" }), "image/jpeg");
  assert.equal(declaredType({ name: "photo", mimeType: "image/jpg" }), "image/jpeg");
  assert.equal(declaredType({ name: "a.pdf", mimeType: "application/pdf; charset=binary" }), "application/pdf");
  assert.match(attachmentProblem({ name: "notes.txt", mimeType: "text/plain", size: 10 }), /Only PNG, JPEG, WebP, GIF and PDF/);
  assert.match(attachmentProblem({ name: "pic.svg", mimeType: "image/svg+xml", size: 10 }), /Only PNG/);
  assert.match(attachmentProblem({ name: "big.pdf", mimeType: "application/pdf", size: MAX_ATTACHMENT_BYTES + 1 }), /limited to 10 MB/);
  assert.equal(attachmentProblem({ name: "edge.pdf", mimeType: "application/pdf", size: MAX_ATTACHMENT_BYTES }), null);
  assert.match(attachmentProblem({ name: "empty.png", mimeType: "image/png", size: 0 }), /empty/);
});
test("file names lose paths and control characters and stay bounded with their extension", () => {
  assert.equal(safeAttachmentName("../../etc/passwd.png"), "passwd.png");
  assert.equal(safeAttachmentName("C:\\Users\\user\\scan.pdf"), "scan.pdf");
  assert.equal(safeAttachmentName("a\nb\u0000.png"), "ab.png");
  assert.equal(safeAttachmentName(".."), "attachment");
  assert.equal(safeAttachmentName(undefined), "attachment");
  const long = safeAttachmentName("x".repeat(300) + ".pdf");
  assert.equal(long.length, 120); assert.ok(long.endsWith(".pdf"));
});
test("sizes and labels are human readable", () => {
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(1536), "1.5 KB");
  assert.equal(formatBytes(12345), "12 KB");
  assert.equal(formatBytes(10 * 1024 * 1024), "10 MB");
  assert.equal(formatBytes(-1), "unknown size");
  assert.equal(attachmentLabel(pdf), "report.pdf · 12 KB");
});
test("PDFs carry the kept-metadata note and other kinds show the controller's own note", () => {
  assert.equal(attachmentNote(pdf), "PDF metadata was kept as uploaded.");
  assert.equal(attachmentNote({ type: "image/jpeg", kind: "image" }, { note: "Location and camera metadata were removed." }), "Location and camera metadata were removed.");
  assert.equal(attachmentNote({ type: "image/png", kind: "image" }, {}), null);
});

test("without expo-document-picker attaching is unavailable and picking reports why", async () => {
  // This runtime has no expo-document-picker, so the defaults take the missing-dependency path.
  assert.equal(attachmentsAvailable(), false);
  assert.equal(attachmentsAvailable(() => null), false);
  await assert.rejects(pickAttachments(0), { message: "Attaching files needs expo-document-picker, which is not installed in this build." });
  assert.equal(PICKER_MISSING_MESSAGE, "Attaching files needs expo-document-picker, which is not installed in this build.");
  assert.equal(attachmentsAvailable(() => ({ getDocumentAsync: async () => ({ canceled: true }) })), true);
});
test("the picker is never imported statically, so builds without the package keep working", () => {
  const root = path.resolve(import.meta.dirname, "../src");
  const sources = [];
  (function walk(dir) { for (const entry of fs.readdirSync(dir, { withFileTypes: true })) entry.isDirectory() ? walk(path.join(dir, entry.name)) : /\.(ts|tsx)$/.test(entry.name) && sources.push(path.join(dir, entry.name)); })(root);
  for (const file of sources) assert.doesNotMatch(fs.readFileSync(file, "utf8"), /(import|from)\s*(\(|[^;\n]*)["']expo-document-picker["']/, file);
  assert.match(fs.readFileSync(path.join(root, "lib/attachments.ts"), "utf8"), /try \{[^}]*require\("expo-document-picker"\)/);
});
test("picking filters unsupported and oversized files, caps the count and treats a cancel as nothing picked", async () => {
  let options;
  const assets = [
    { uri: "file:///a.png", name: "a.png", mimeType: "image/png", size: 100 },
    { uri: "file:///n.txt", name: "n.txt", mimeType: "text/plain", size: 5 },
    { uri: "file:///b.pdf", name: "b.pdf", mimeType: "application/pdf", size: MAX_ATTACHMENT_BYTES + 1 },
    { uri: "file:///c.pdf", name: "c.pdf", size: 2048 },
  ];
  const load = () => ({ getDocumentAsync: async o => { options = o; return { canceled: false, assets }; } });
  const outcome = await pickAttachments(0, load);
  assert.deepEqual(options.type, [...ATTACHMENT_TYPES]); assert.equal(options.multiple, true);
  assert.deepEqual(outcome.files.map(file => [file.name, file.type]), [["a.png", "image/png"], ["c.pdf", "application/pdf"]]);
  assert.equal(outcome.rejected.length, 2);
  const capped = await pickAttachments(MAX_ATTACHMENTS - 1, load);
  assert.equal(capped.files.length, 1); assert.match(capped.rejected.at(-1), /at most 8/);
  await assert.rejects(pickAttachments(MAX_ATTACHMENTS, load), /at most 8/);
  assert.deepEqual(await pickAttachments(0, () => ({ getDocumentAsync: async () => ({ canceled: true, assets: null }) })), { files: [], rejected: [] });
});

test("uploads send raw bytes with the declared type to the draft's attachments endpoint using the bearer credential", async () => {
  let seen;
  const client = new ApiClient(connection, async (url, options) => {
    seen = { url, options };
    return new Response(JSON.stringify({ ...receipt }), { status: 200, headers: { "Content-Type": "application/json" } });
  });
  const progress = [];
  const blob = new Blob([new Uint8Array(12345)]);
  const result = await uploadAttachment(client, "draft-one", { uri: "file:///x/report 1.pdf", name: "report 1.pdf", type: "application/pdf", size: 12345 }, value => progress.push(value), { read: async () => blob });
  assert.equal(seen.url, "https://controller.example.com/api/v1/brainstorms/draft-one/attachments?name=report%201.pdf");
  assert.equal(seen.options.method, "POST");
  assert.equal(seen.options.headers.Authorization, `Bearer ${connection.token}`);
  assert.equal(seen.options.headers["Content-Type"], "application/pdf");
  assert.equal(seen.options.body, blob);
  assert.equal(seen.options.redirect, "error");
  assert.ok(!seen.url.includes(connection.token));
  assert.deepEqual(progress, [0, 1]);
  assert.equal(result.id, pdf.id);
});
test("upload refuses bad files before any network access and surfaces controller errors", async () => {
  let calls = 0;
  const failing = status => new ApiClient(connection, async () => { calls++; return new Response(JSON.stringify({ error: "That file type is not supported." }), { status }); });
  await assert.rejects(uploadAttachment(failing(415), "draft-one", { uri: "file:///n.txt", name: "n.txt", type: "text/plain", size: 4 }), /Only PNG/);
  await assert.rejects(uploadAttachment(failing(415), "draft-one", { uri: "file:///a.png", name: "a.png", type: "image/png", size: 4 }, undefined, { read: async () => new Blob([new Uint8Array(MAX_ATTACHMENT_BYTES + 1)]) }), /limited to 10 MB/);
  await assert.rejects(uploadAttachment(failing(415), "draft-one", { uri: "file:///a.png", name: "a.png", type: "image/png", size: 4 }, undefined, { read: async () => { throw new Error("gone"); } }), /could not be read/);
  assert.equal(calls, 0);
  const small = { read: async () => new Blob([png]) }, file = { uri: "file:///a.png", name: "a.png", type: "image/png", size: 8 };
  await assert.rejects(uploadAttachment(failing(415), "draft-one", file, undefined, small), { message: "That file type is not supported.", status: 415 });
  await assert.rejects(uploadAttachment(new ApiClient(connection, async () => new Response("<html>", { status: 413 })), "draft-one", file, undefined, small), { message: "This file is larger than the 10 MB attachment limit." });
  await assert.rejects(uploadAttachment(new ApiClient(connection, async () => new Response("{}", { status: 403 })), "draft-one", file, undefined, small), /Access was refused/);
  await assert.rejects(uploadAttachment(new ApiClient(connection, async () => { throw new TypeError("network"); }), "draft-one", file, undefined, small), /unreachable/);
  await assert.rejects(uploadAttachment(new ApiClient(connection, async () => new Response(JSON.stringify({ ...receipt, id: "../x" }))), "draft-one", file, undefined, small), /incomplete attachment receipt/);
  await assert.rejects(uploadAttachment(new ApiClient(connection, async () => new Response(JSON.stringify({ ...receipt, draft_id: "other" }))), "draft-one", file, undefined, small), /incomplete attachment receipt/);
});

test("attachment bytes are fetched with authentication and verified before they become an image", async () => {
  const requests = [];
  const client = new ApiClient(connection, async (url, options) => {
    requests.push({ url, options });
    return new Response(png, { headers: { "Content-Type": "image/png" } });
  });
  assert.equal(attachmentFilePath("draft-one", id), `/api/v1/brainstorms/draft-one/attachments/${id}/file`);
  assert.equal(attachmentFileURL("https://controller.example.com/", "draft one", id), `https://controller.example.com/api/v1/brainstorms/draft%20one/attachments/${id}/file`);
  assert.throws(() => attachmentFilePath("draft-one", "../../credential"), /unrecognised/);
  assert.equal((await fetchAttachmentBytes(client, "draft-one", image)).length, 8);
  assert.equal(requests[0].options.headers.Authorization, `Bearer ${connection.token}`);
  assert.equal(requests[0].options.redirect, "error");
  assert.ok(!requests[0].url.includes(connection.token));
  assert.equal(await loadAttachmentPreview(client, "draft-one", image), "data:image/png;base64,iVBORw0KGgo=");
  await assert.rejects(fetchAttachmentBytes(client, "draft-one", { ...image, id: "nope" }), /unrecognised/);
  await assert.rejects(client.attachmentFile("draft-one", { ...image, size: 9 }), /recorded size/);
  await assert.rejects(client.attachmentFile("draft-one", { ...image, type: "image/webp" }), /unexpected format/);
  const refused = new ApiClient(connection, async () => new Response("", { status: 404 }));
  await assert.rejects(refused.attachmentFile("draft-one", image), /unavailable/);
});
test("previews accept PNG, JPEG, WebP and GIF with matching bytes only and skip oversized images", async () => {
  const api = bytes => ({ attachmentFile: async () => bytes });
  assert.match(await loadAttachmentPreview(api(gif), "d", { ...image, type: "image/gif", size: gif.length }), /^data:image\/gif;base64,R0lGODlh/);
  assert.equal(imageDataURI(Uint8Array.from([255, 216, 255, 224]), "image/jpeg").slice(0, 23), "data:image/jpeg;base64,");
  const webp = new TextEncoder().encode("RIFF\0\0\0\0WEBPVP8 ");
  assert.match(imageDataURI(webp, "image/webp"), /^data:image\/webp;base64,/);
  await assert.rejects(loadAttachmentPreview(api(png), "d", { ...image, type: "image/gif" }), /does not match/);
  await assert.rejects(loadAttachmentPreview(api(new TextEncoder().encode("<svg></svg>")), "d", image), /does not match/);
  await assert.rejects(loadAttachmentPreview(api(png), "d", pdf), /no supported image preview/);
  assert.equal(canPreviewAttachment(image), true);
  assert.equal(canPreviewAttachment({ ...image, size: 5 * 1024 * 1024 }), false);
  assert.equal(canPreviewAttachment({ ...image, sha256: "short" }), false);
  assert.equal(canPreviewAttachment(pdf), false);
  assert.equal(canPreviewAttachment({ ...image, type: "image/svg+xml" }), false);
});

test("pending attachment state decides what may be sent and how it is summarised", () => {
  const items = [
    { key: "1", name: "a.png", type: "image/png", size: 8, status: "ready", receipt: { ...receipt, id } },
    { key: "2", name: "b.pdf", type: "application/pdf", size: 9, status: "uploading" },
    { key: "3", name: "c.pdf", type: "application/pdf", size: 9, status: "error", error: "x" },
  ];
  assert.deepEqual(readyAttachmentIds(items), [id]);
  assert.equal(attachmentsUploading(items), true);
  assert.equal(attachmentsUploading([items[0], items[2]]), false);
  assert.equal(attachmentSummary(items), "1 of 3 ready · 1 uploading · 1 failed · remove or retry before sending");
  assert.equal(attachmentSummary([]), null);
});
test("sent attachments leave the composer when their message is acknowledged, not when only the text matches", () => {
  const scope = {}, draft = "draft-one";
  setDraftAttachments(scope, draft, () => [
    { key: "1", name: "a.png", type: "image/png", size: 8, status: "ready", receipt: { ...receipt, id } },
    { key: "2", name: "late.pdf", type: "application/pdf", size: 9, status: "uploading" },
  ]);
  retainDraftMutation(scope, draft, { action: "message", revision: 1, value: { text: "see attached", answers: {}, attachments: [id] } });
  acceptDraftMutation(scope, draft, "message", 2);
  assert.deepEqual(draftEdits(scope, draft).attachments.map(item => item.key), ["2"]);
  setDraftAttachments(scope, draft, () => []);
  assert.equal(draftEdits(scope, draft).attachments, undefined);
});
