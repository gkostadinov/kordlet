import test from "node:test";
import assert from "node:assert/strict";
import { ApiClient } from "../src/lib/api.ts";
import { PICKER_MISSING_MESSAGE, cardScope, uploadAttachment } from "../src/lib/attachments.ts";
import { pickForCard } from "../src/lib/cardAttachments.ts";
import { MAX_STEER_ATTACHMENTS, addSteerFiles, lineOf, sendSteer, steerBody } from "../src/screens/live/model.ts";

const id = (c) => "attachment-" + c.repeat(32);
const file = (n, extra = {}) => ({ uri: `file:///cache/${n}.png`, name: `${n}.png`, type: "image/png", size: 100, ...extra });
const connection = { url: "https://controller.example.com", token: "disposable-test-credential-12345" };
const json = (value, status = 200) => new Response(JSON.stringify(value), { status, headers: { "Content-Type": "application/json" } });

test("a steer without files has exactly today's body; with files it adds the ids", () => {
  assert.deepEqual(steerBody("  use the cache  ", "interrupt"), { text: "use the cache", mode: "interrupt" });
  assert.deepEqual(steerBody("go", "queue", []), { text: "go", mode: "queue" });
  assert.ok(!("attachments" in steerBody("go", "queue", [])));
  assert.deepEqual(steerBody("go", "queue", [id("a"), id("b")]), { text: "go", mode: "queue", attachments: [id("a"), id("b")] });
  assert.ok("error" in steerBody("", "queue", [id("a")]));
});

test("a steer carries at most 4 well formed, distinct attachment ids", () => {
  const five = ["a", "b", "c", "d", "e"].map(id);
  assert.equal(MAX_STEER_ATTACHMENTS, 4);
  assert.ok("attachments" in steerBody("go", "queue", five.slice(0, 4)));
  assert.match(steerBody("go", "queue", five).error, /at most 4 attachments/);
  assert.match(steerBody("go", "queue", ["../x"]).error, /not recognised/);
  assert.match(steerBody("go", "queue", [id("a"), id("a")]).error, /not recognised/);
});

test("picked files are added up to 4, without duplicates, and the rest are refused with a reason", () => {
  const first = addSteerFiles([], [file(1), file(2), file(2)]);
  assert.equal(first.files.length, 2);
  const more = addSteerFiles(first.files, [file(3), file(4), file(5)]);
  assert.deepEqual(more.files.map((f) => f.name), ["1.png", "2.png", "3.png", "4.png"]);
  assert.deepEqual(more.rejected, ["5.png: A steer can carry at most 4 attachments."]);
});

test("files are uploaded first, in order, then the steer is posted with their ids", async () => {
  const log = [];
  const result = await sendSteer({
    text: "look at this", mode: "queue", files: [file(1), file(2)],
    upload: async (f) => { log.push(`upload ${f.name}`); return { id: id(f.name[0] === "1" ? "a" : "b") }; },
    send: async (body) => { log.push(`send ${JSON.stringify(body)}`); return "queued"; },
  });
  assert.equal(result.ok, true);
  assert.deepEqual(log, ["upload 1.png", "upload 2.png", `send ${JSON.stringify({ text: "look at this", mode: "queue", attachments: [id("a"), id("b")] })}`]);
  // No files: no upload, today's body.
  const plain = await sendSteer({ text: "go", mode: "queue", files: [], upload: async () => assert.fail("no upload"), send: async (b) => b });
  assert.deepEqual(plain.result, { text: "go", mode: "queue" });
});

test("an upload failure shows its error and sends nothing; a retry does not upload the first file again", async () => {
  let sent = 0, uploads = 0, fail = true;
  const uploaded = new Map();
  const args = {
    text: "go", mode: "queue", files: [file(1), file(2)], uploaded,
    upload: async (f) => { uploads++; if (f.name === "2.png" && fail) throw new Error("2.png: The controller refused the file."); return { id: id(f.name[0] === "1" ? "a" : "b") }; },
    send: async () => { sent++; return "ok"; },
  };
  const failed = await sendSteer(args);
  assert.deepEqual(failed, { ok: false, error: "2.png: The controller refused the file.", stage: "upload" });
  assert.equal(sent, 0);
  fail = false;
  const retried = await sendSteer(args);
  assert.equal(retried.ok, true);
  assert.equal(uploads, 3, "only the failed file was uploaded again");
  assert.equal(sent, 1);
  // Bad text stops before any upload; too many files likewise.
  const bad = await sendSteer({ ...args, text: " ", upload: async () => assert.fail("no upload") });
  assert.equal(bad.stage, "check");
  const many = await sendSteer({ ...args, files: [1, 2, 3, 4, 5].map(file), upload: async () => assert.fail("no upload") });
  assert.match(many.error, /at most 4/);
});

test("a steer upload is stored unpinned on the steered card and an ordinary card upload is unchanged", async () => {
  const urls = [];
  const client = new ApiClient(connection, async (url) => { urls.push(url); return json({ id: id("a"), name: "a.png", type: "image/png", kind: "image", size: 8, sha256: "b".repeat(64), pinned: false, card_id: "card-1", project: "demo" }); });
  const blob = new Blob([Uint8Array.from([137, 80, 78, 71, 13, 10, 26, 10])]);
  const f = { uri: "f", name: "a.png", type: "image/png", size: 8 };
  await uploadAttachment(client, cardScope("card-1"), f, undefined, { read: async () => blob, key: "k1", pinned: false });
  await uploadAttachment(client, cardScope("card-1"), f, undefined, { read: async () => blob, key: "k2" });
  assert.equal(urls[0], "https://controller.example.com/api/v1/cards/card-1/attachments?name=a.png&idempotency_key=k1&pinned=false");
  assert.equal(urls[1], "https://controller.example.com/api/v1/cards/card-1/attachments?name=a.png&idempotency_key=k2");
});

test("without expo-document-picker, attaching gives the missing-package message and no files", async () => {
  const outcome = await pickForCard(() => null);
  assert.equal(outcome.error, PICKER_MISSING_MESSAGE);
  assert.deepEqual(outcome.files, []);
});

test("a steer bubble shows its files, and a rejected steer its reason; others render as before", () => {
  const files = [
    { id: id("a"), name: "button.png", type: "image/png", kind: "image", size: 10, sha256: "c".repeat(64) },
    { id: id("b"), name: "spec.pdf", type: "application/pdf", kind: "pdf", size: 20, sha256: "d".repeat(64) },
    { nope: true },
  ];
  const line = lineOf({ id: "s1", kind: "user", text: "The button still looks like this", status: "applied", steer_id: "steer-1", attachments: files });
  assert.equal(line.label, "You");
  assert.deepEqual(line.attachments.map((a) => a.name), ["button.png", "spec.pdf"]);
  assert.equal(line.note, undefined);
  const rejected = lineOf({ id: "s2", kind: "user", text: "again", status: "rejected", reason: "Steering unavailable: attachment unavailable (button.png)", attachments: [files[0]] });
  assert.equal(rejected.note, "Steering unavailable: attachment unavailable (button.png)");
  assert.deepEqual(lineOf({ id: "s3", kind: "user", text: "plain", status: "applied" }), { id: "s3", label: "You", text: "plain", running: false, tone: "you" });
});
