import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { ApiClient } from "../src/lib/api.ts";
import { PICKER_MISSING_MESSAGE, attachmentFilePath, cardScope, fetchAttachmentBytes, loadAttachmentPreview, scopeBase, uploadAttachment } from "../src/lib/attachments.ts";
import {
  cardAttachmentSummary, cardAttachments, observeCardAttachments, pickForCard, pinLabel, requestAttachmentAction, sourceLabel,
  stepAttachmentReceipt, uploadKeys,
} from "../src/lib/cardAttachments.ts";

const connection = { url: "https://controller.example.com", token: "disposable-test-credential-12345" };
const aid = "attachment-" + "a".repeat(32), bid = "attachment-" + "c".repeat(32), sha = "b".repeat(64);
const png = Uint8Array.from([137, 80, 78, 71, 13, 10, 26, 10]);
const image = { id: aid, name: "shot.png", type: "image/png", kind: "image", size: png.length, sha256: sha, pinned: true, source: "card", added_at: "2026-12-15T10:00:00Z" };
const pdf = { id: bid, name: "spec.pdf", type: "application/pdf", kind: "pdf", size: 4096, sha256: "d".repeat(64), pinned: false, source: "brainstorm", draft_id: "draft-1" };
const card = (attachments, extra = {}) => ({ id: "card-1", attachments, ...extra });
const json = (value, status = 200) => new Response(JSON.stringify(value), { status, headers: { "Content-Type": "application/json" } });

test("card scopes address the card's own routes and brainstorm strings stay brainstorm paths", () => {
  assert.equal(scopeBase(cardScope("card 1")), "/api/v1/cards/card%201");
  assert.equal(scopeBase("draft-1"), "/api/v1/brainstorms/draft-1");
  assert.equal(scopeBase({ kind: "brainstorm", id: "d" }), "/api/v1/brainstorms/d");
  assert.equal(attachmentFilePath(cardScope("card-1"), aid), `/api/v1/cards/card-1/attachments/${aid}/file`);
  assert.throws(() => attachmentFilePath(cardScope("card-1"), "../x"), /unrecognised/);
});

test("a card upload posts raw bytes to the card's attachments route with its idempotency key and bearer credential", async () => {
  let seen;
  const client = new ApiClient(connection, async (url, options) => { seen = { url, options }; return json({ ...image, card_id: "card-1", project: "demo" }); });
  const blob = new Blob([png]);
  const receipt = await uploadAttachment(client, cardScope("card-1"), { uri: "file:///x/shot 1.png", name: "shot 1.png", type: "image/png", size: 8 }, undefined, { read: async () => blob, key: "key-1" });
  assert.equal(seen.url, "https://controller.example.com/api/v1/cards/card-1/attachments?name=shot%201.png&idempotency_key=key-1");
  assert.equal(seen.options.method, "POST"); assert.equal(seen.options.body, blob);
  assert.equal(seen.options.headers.Authorization, `Bearer ${connection.token}`);
  assert.equal(seen.options.headers["Content-Type"], "image/png");
  assert.ok(!seen.url.includes(connection.token));
  assert.equal(receipt.card_id, "card-1");
  // A receipt for another card, or one that only names a draft, is refused.
  const other = new ApiClient(connection, async () => json({ ...image, card_id: "card-2", project: "demo" }));
  await assert.rejects(uploadAttachment(other, cardScope("card-1"), { uri: "f", name: "a.png", type: "image/png", size: 8 }, undefined, { read: async () => blob }), /incomplete attachment receipt/);
  const draft = new ApiClient(connection, async () => json({ ...image, draft_id: "card-1", project: "demo" }));
  await assert.rejects(uploadAttachment(draft, cardScope("card-1"), { uri: "f", name: "a.png", type: "image/png", size: 8 }, undefined, { read: async () => blob }), /incomplete attachment receipt/);
});

test("a brainstorm upload still has no idempotency_key in its URL", async () => {
  let url;
  const client = new ApiClient(connection, async u => { url = u; return json({ ...pdf, draft_id: "draft-1", project: "demo" }); });
  await client.uploadAttachment("draft-1", "a.pdf", "application/pdf", new Blob([new Uint8Array(4096)]));
  assert.equal(url, "https://controller.example.com/api/v1/brainstorms/draft-1/attachments?name=a.pdf");
});

test("card attachment bytes are read privately from the card route and shown only when they match", async () => {
  const requests = [];
  const client = new ApiClient(connection, async (url, options) => { requests.push({ url, options }); return new Response(png, { headers: { "Content-Type": "image/png" } }); });
  assert.equal(await loadAttachmentPreview(client, cardScope("card-1"), image), "data:image/png;base64,iVBORw0KGgo=");
  assert.equal(requests[0].url, `https://controller.example.com/api/v1/cards/card-1/attachments/${aid}/file`);
  assert.equal(requests[0].options.headers.Authorization, `Bearer ${connection.token}`);
  assert.equal(requests[0].options.redirect, "error");
  await assert.rejects(fetchAttachmentBytes(client, cardScope("card-1"), { ...image, size: 9 }), /recorded size/);
});

test("pin and remove send their body and idempotency key to the card's routes and return the card", async () => {
  const seen = [];
  const client = new ApiClient(connection, async (url, options) => { seen.push({ url, method: options.method, body: JSON.parse(options.body) }); return json(card([])); });
  await client.pinCardAttachment("card-1", aid, false, "k1");
  await client.pinCardAttachment("card-1", aid, true, "k2");
  await client.removeCardAttachment("card-1", aid, "k3");
  assert.deepEqual(seen, [
    { url: `https://controller.example.com/api/v1/cards/card-1/attachments/${aid}/pin`, method: "POST", body: { pinned: false, idempotency_key: "k1" } },
    { url: `https://controller.example.com/api/v1/cards/card-1/attachments/${aid}/pin`, method: "POST", body: { pinned: true, idempotency_key: "k2" } },
    { url: `https://controller.example.com/api/v1/cards/card-1/attachments/${aid}/remove`, method: "POST", body: { idempotency_key: "k3" } },
  ]);
});

test("an unconfirmed pin or remove keeps its key until the controller or a read shows it done", async () => {
  const scope = {}, used = []; let n = 0; const uuid = () => `key-${++n}`;
  await assert.rejects(requestAttachmentAction(scope, "card-1", aid, "unpin", uuid, async key => { used.push(key); throw Error("503 lost reply"); }));
  // The same action again is the same request.
  await assert.rejects(requestAttachmentAction(scope, "card-1", aid, "unpin", uuid, async key => { used.push(key); return card([image]); }), /not confirmed/);
  assert.deepEqual(used, ["key-1", "key-1"]);
  // Another file or another action has its own key.
  await requestAttachmentAction(scope, "card-1", bid, "pin", uuid, async key => { used.push(key); return card([image, { ...pdf, pinned: true }]); });
  assert.equal(used.at(-1), "key-2");
  // Confirmation ends the cycle: the next unpin is a new request.
  await requestAttachmentAction(scope, "card-1", aid, "unpin", uuid, async key => { used.push(key); return card([{ ...image, pinned: false }]); });
  assert.equal(used.at(-1), "key-1");
  await requestAttachmentAction(scope, "card-1", aid, "unpin", uuid, async key => { used.push(key); return card([{ ...image, pinned: false }]); });
  assert.equal(used.at(-1), "key-3");
});
test("a remove confirmed only by a later read retires its key, and a wrong card is refused", async () => {
  const scope = {}, used = []; let n = 0; const uuid = () => `r-${++n}`;
  await assert.rejects(requestAttachmentAction(scope, "card-1", aid, "remove", uuid, async key => { used.push(key); throw Error("network"); }));
  observeCardAttachments(scope, card([pdf]));
  await assert.rejects(requestAttachmentAction(scope, "card-1", aid, "remove", uuid, async key => { used.push(key); return { id: "card-2", attachments: [] }; }), /not confirmed/);
  assert.deepEqual(used, ["r-1", "r-2"]);
  // In-flight requests are shared.
  let release; const gate = new Promise(resolve => { release = resolve; });
  const first = requestAttachmentAction(scope, "card-1", bid, "remove", uuid, async key => { used.push(key); await gate; return card([]); });
  const second = requestAttachmentAction(scope, "card-1", bid, "remove", uuid, async () => { throw Error("must not send twice"); });
  release(); await Promise.all([first, second]);
  assert.equal(used.length, 3);
});
test("upload keys follow the picked file until it is confirmed", () => {
  let n = 0; const keys = uploadKeys(() => `u-${++n}`);
  const file = { uri: "file:///a.png", name: "a.png", type: "image/png", size: 8 };
  assert.equal(keys.keyFor(file), "u-1"); assert.equal(keys.keyFor({ ...file }), "u-1");
  assert.equal(keys.keyFor({ ...file, uri: "file:///b.png" }), "u-2");
  keys.confirmed(file); assert.equal(keys.keyFor(file), "u-3");
});

test("the card shows the shared picker-missing message when expo-document-picker is absent", async () => {
  const outcome = await pickForCard();
  assert.deepEqual(outcome, { files: [], rejected: [], error: PICKER_MISSING_MESSAGE });
  const picked = await pickForCard(() => ({ getDocumentAsync: async () => ({ canceled: false, assets: [{ uri: "file:///a.png", name: "a.png", mimeType: "image/png", size: 10 }, { uri: "file:///n.txt", name: "n.txt", mimeType: "text/plain", size: 3 }] }) }));
  assert.equal(picked.error, undefined); assert.equal(picked.files.length, 1); assert.equal(picked.rejected.length, 1);
  const root = path.resolve(import.meta.dirname, "../src");
  const screen = fs.readFileSync(path.join(root, "app/card/[id].tsx"), "utf8");
  assert.match(screen, /PICKER_MISSING_MESSAGE/);
  assert.match(screen, /pickForCard\(\)/);
  assert.doesNotMatch(screen, /expo-document-picker/);
});

test("card attachment rows report their source, pinned state and totals", () => {
  assert.deepEqual(cardAttachments(card(undefined)), []);
  assert.deepEqual(cardAttachments(null), []);
  assert.equal(sourceLabel(pdf), "Inherited from brainstorm"); assert.equal(sourceLabel(image), "Attached here");
  assert.equal(pinLabel(image), "Pinned · sent to the agents"); assert.equal(pinLabel(pdf), "Not pinned · kept out of runs");
  assert.equal(cardAttachmentSummary([]), "No files on this card.");
  assert.equal(cardAttachmentSummary([image, pdf]), "2 files · 1 pinned for the agents");
  assert.equal(cardAttachmentSummary([image]), "1 file · 1 pinned for the agents");
});

test("a step shows the attachments it received and how many it left out, and nothing when it had none", () => {
  assert.equal(stepAttachmentReceipt({}), null);
  assert.equal(stepAttachmentReceipt({ attachments: [], attachments_omitted: 0 }), null);
  const step = { attachments: [{ ...image, card_id: "card-1" }, { ...pdf, pinned: undefined, card_id: "card-1" }], attachments_omitted: 3 };
  const receipt = stepAttachmentReceipt(step);
  assert.equal(receipt.count, 2); assert.equal(receipt.omitted, 3);
  assert.deepEqual(receipt.names, ["shot.png", "spec.pdf"]);
  assert.equal(receipt.summary, "Received 2 attachments · 3 more not sent (over the step's limit)");
  assert.deepEqual(receipt.detail, ["Image shot.png · 8 B", "PDF spec.pdf · 4 KB · from brainstorm"]);
  assert.equal(stepAttachmentReceipt({ attachments: [image] }).summary, "Received 1 attachment");
  assert.equal(stepAttachmentReceipt({ attachments_omitted: 2 }).summary, "2 not sent (over the step's limit)");
});
