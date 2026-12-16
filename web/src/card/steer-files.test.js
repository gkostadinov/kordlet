import { test } from "node:test";
import assert from "node:assert/strict";

import { uploadPath } from "../brainstorm/attachments.js";
import { MAX_STEER_FILES, createSteerFiles, steerBody, uploadThenSteer } from "./steer-files.js";

const file = (name, type, size = 10) => ({ name, type, size, lastModified: 1 });
const png = (name = "button.png") => new File([new Uint8Array(10)], name, { type: "image/png" });
let n = 0;
const files = () => createSteerFiles({ newKey: () => `key-${++n}` });

test("a steer without files sends exactly today's body, and with files names their ids", () => {
  assert.deepEqual(steerBody("hello", "queue", []), { text: "hello", mode: "queue" });
  assert.equal(JSON.stringify(steerBody("hello", "queue", [])), '{"text":"hello","mode":"queue"}');
  assert.equal("attachments" in steerBody("hello", "queue", []), false);
  assert.deepEqual(steerBody("look", "interrupt", ["attachment-a", "attachment-b"]), { text: "look", mode: "interrupt", attachments: ["attachment-a", "attachment-b"] });
});

test("the upload route stores a steer's file unpinned, and is unchanged otherwise", () => {
  assert.equal(uploadPath("/api/v1/cards/c1", "a.png", "k", false), "/api/v1/cards/c1/attachments?name=a.png&idempotency_key=k&pinned=false");
  assert.equal(uploadPath("/api/v1/cards/c1", "a.png", "k"), "/api/v1/cards/c1/attachments?name=a.png&idempotency_key=k");
});

test("at most 4 files are held, with a clear message for the fifth", () => {
  const f = files();
  const { added, problems } = f.add([1, 2, 3, 4, 5].map((i) => png(`p${i}.png`)));
  assert.equal(added.length, MAX_STEER_FILES);
  assert.equal(f.items.length, 4);
  assert.deepEqual(problems, ["p5.png was not added: a steer carries at most 4 files."]);
  f.remove(f.items[0]);
  assert.equal(f.add([png("again.png")]).added.length, 1);
});

test("unsupported, empty and oversized files are refused before anything is sent", () => {
  const f = files();
  const { added, problems } = f.add([file("notes.txt", "text/plain"), file("empty.png", "image/png", 0), file("huge.pdf", "application/pdf", 11 * 1024 * 1024), file("ok.pdf", "application/pdf", 2048)]);
  assert.equal(problems.length, 3);
  assert.match(problems[0], /only PNG, JPEG, WebP and GIF images and PDFs/);
  assert.match(problems[1], /empty/);
  assert.match(problems[2], /limit is 10 MB/);
  assert.deepEqual(added.map((i) => [i.name, i.kind]), [["ok.pdf", "pdf"]]);
});

test("a pasted image gets a name the owner can tell apart", () => {
  const f = files();
  f.add([png("image.png")], { pasted: true });
  assert.equal(f.items[0].name, "pasted-image-1.png");
  assert.equal(f.items[0].file.name, "pasted-image-1.png");
});

test("files are uploaded in order, then the steer names their ids", async () => {
  const f = files();
  f.add([png("a.png"), file("b.pdf", "application/pdf")]);
  const log = [];
  const view = await uploadThenSteer({
    files: f.items,
    upload: async (item) => (log.push(`upload ${item.name}`), { id: `attachment-${item.name}` }),
    steer: async (ids) => (log.push(`steer ${ids.join(",")}`), { delivery: "queued" }),
  });
  assert.deepEqual(log, ["upload a.png", "upload b.pdf", "steer attachment-a.png,attachment-b.pdf"]);
  assert.equal(view.delivery, "queued");
});

test("a failed upload stops before the steer, and a retry uploads only what is missing", async () => {
  const f = files();
  f.add([png("a.png"), png("b.png")]);
  const uploads = [];
  const steers = [];
  let failB = true;
  const put = async (item) => {
    uploads.push(item.name);
    if (item.name === "b.png" && failB) throw new Error("The file is larger than 10 MB");
    return { id: `attachment-${item.name}` };
  };
  const steer = async (ids) => (steers.push(ids), { delivery: "queued" });
  await assert.rejects(uploadThenSteer({ files: f.items, upload: put, steer }), /b\.png could not be uploaded: The file is larger than 10 MB/);
  assert.deepEqual(steers, []);
  failB = false;
  await uploadThenSteer({ files: f.items, upload: put, steer });
  assert.deepEqual(uploads, ["a.png", "b.png", "b.png"], "a.png is not stored twice");
  assert.deepEqual(steers, [["attachment-a.png", "attachment-b.png"]]);
});

test("a steer without files calls no upload", async () => {
  const sent = [];
  await uploadThenSteer({ files: [], upload: async () => assert.fail("no upload"), steer: async (ids) => sent.push(steerBody("t", "queue", ids)) });
  assert.deepEqual(sent, [{ text: "t", mode: "queue" }]);
});
