import { test } from "node:test";
import assert from "node:assert/strict";

import { TranscriptModel, changedFiles, editDiff } from "./model.js";

test("entries are patched in place and kept in time order", () => {
  const m = new TranscriptModel();
  m.applyPage([
    { id: "b", kind: "message", ts: 20, seq: 2, text: "second" },
    { id: "a", kind: "tool", ts: 10, seq: 1, status: "running" },
  ]);
  assert.deepEqual(m.ordered().map((e) => e.id), ["a", "b"]);
  assert.equal(m.cursor, 2);
  assert.deepEqual(m.applyPage([{ id: "a", kind: "tool", ts: 10, seq: 3, status: "ok" }]), ["a"]);
  assert.equal(m.entries.get("a")?.status, "ok");
  assert.deepEqual(m.applyPage([{ id: "a", kind: "tool", ts: 10, seq: 3, status: "ok" }]), [], "an unchanged entry is not news");
});

test("deltas grow a provisional message that the stored entry replaces", () => {
  const m = new TranscriptModel();
  assert.equal(m.applyDelta("m1", "Hel"), "grown");
  assert.equal(m.applyDelta("m1", "lo"), "grown");
  assert.equal(m.entries.get("m1")?.text, "Hello");
  assert.equal(m.cursor, 0, "a provisional entry moves no cursor");
  m.applyPage([{ id: "m1", kind: "message", ts: 5, seq: 7, text: "Hello there" }]);
  assert.equal(m.entries.get("m1")?.provisional, undefined);
  assert.equal(m.cursor, 7);
  assert.equal(m.lastMessageText(), "Hello there");
  assert.equal(m.applyDelta("m1", " there"), "stored", "a stored entry is read again, never grown twice");
  assert.equal(m.entries.get("m1")?.text, "Hello there");
});

test("the oldest entries go first when the transcript is long", () => {
  const m = new TranscriptModel({ maxEntries: 2 });
  m.applyPage([1, 2, 3].map((i) => ({ id: `e${i}`, ts: i, seq: i, kind: "message", text: "x" })));
  assert.deepEqual(m.ordered().map((e) => e.id), ["e2", "e3"]);
  assert.ok(m.truncated);
});

test("changed files keep the latest change per path", () => {
  const files = changedFiles([
    { id: "t1", files: [{ path: "a.rs", change: "add" }] },
    { id: "t2", files: [{ path: "a.rs", change: "update" }, { path: "b.rs", change: "delete" }] },
  ]);
  assert.deepEqual(files, [
    { path: "a.rs", change: "update", entry: "t2" },
    { path: "b.rs", change: "delete", entry: "t2" },
  ]);
});

test("an edit input becomes removed and added lines", () => {
  const d = editDiff(JSON.stringify({ file_path: "x.js", old_string: "a\nb", new_string: "c" }));
  assert.deepEqual(d, {
    path: "x.js",
    lines: [
      { sign: "-", text: "a" },
      { sign: "-", text: "b" },
      { sign: "+", text: "c" },
    ],
  });
  assert.equal(editDiff('{"command": "ls"}'), null);
  assert.equal(editDiff("not json"), null);
});
