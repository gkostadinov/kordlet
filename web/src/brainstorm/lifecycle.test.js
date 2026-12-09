import { test } from "node:test";
import assert from "node:assert/strict";

import { DELETE_CONFIRM, createLifecycle, isDeleted, lifecyclePath, listPath } from "./lifecycle.js";
import { deletedText, statusText } from "./index.js";

/** A stand-in for the client's `call` that records each request and answers from `answers` in turn. */
function fakeCall(/** @type {Array<any | Error>} */ ...answers) {
  /** @type {any[]} */
  const calls = [];
  /** @param {string} method @param {string} path @param {any} o */
  const call = async (method, path, o) => {
    calls.push({ method, path, body: o.body, key: o.key });
    const next = answers.shift();
    if (next instanceof Error) throw next;
    return next;
  };
  return { call, calls };
}

/** Keys k-1, k-2, … */
function keys() {
  let n = 0;
  return () => `k-${++n}`;
}

test("routes encode the draft; Trash is the list with deleted=1", () => {
  assert.equal(lifecyclePath("brainstorm-1", "delete"), "/api/v1/brainstorms/brainstorm-1/delete");
  assert.equal(lifecyclePath("b/1 x", "restore"), "/api/v1/brainstorms/b%2F1%20x/restore");
  assert.equal(listPath(), "/api/v1/brainstorms");
  assert.equal(listPath(true), "/api/v1/brainstorms?deleted=1");
  assert.equal(isDeleted({ deleted_at: "2026-12-09T14:00:00Z" }), true);
  assert.equal(isDeleted({ deleted_at: null }), false);
  assert.equal(isDeleted({}), false);
  assert.equal(isDeleted(null), false);
});

test("the confirmation says the draft goes to Trash and can be restored", () => {
  assert.match(DELETE_CONFIRM, /Trash/);
  assert.match(DELETE_CONFIRM, /restore/);
  assert.match(DELETE_CONFIRM, /kept/);
});

test("a delete posts once with the same key in the header and the body, and returns the draft", async () => {
  const f = fakeCall({ draft: { id: "brainstorm-1", deleted_at: "2026-12-09T14:00:00Z" } });
  const life = createLifecycle(f.call, keys());
  const draft = await life.request("brainstorm-1", "delete");
  assert.equal(draft.deleted_at, "2026-12-09T14:00:00Z");
  assert.deepEqual(f.calls, [{ method: "POST", path: "/api/v1/brainstorms/brainstorm-1/delete", body: { idempotency_key: "k-1" }, key: "k-1" }]);
});

test("a failed delete keeps its key, so trying again repeats the same request; a confirmed one ends the cycle", async () => {
  const f = fakeCall(
    new Error("The controller did not answer."),
    { draft: { id: "d", deleted_at: "t1" } },
    { draft: { id: "d" } },
    { draft: { id: "d", deleted_at: "t2" } },
  );
  const life = createLifecycle(f.call, keys());
  await assert.rejects(life.request("d", "delete"), /did not answer/);
  await life.request("d", "delete");
  await life.request("d", "restore");
  await life.request("d", "delete");
  assert.deepEqual(f.calls.map((c) => [c.path.split("/").pop(), c.key]), [["delete", "k-1"], ["delete", "k-1"], ["restore", "k-2"], ["delete", "k-3"]]);
});

test("a second click while a request is in flight waits for the same request", async () => {
  /** @type {(v: any) => void} */
  let finish = () => {};
  let sent = 0;
  const call = () => {
    sent += 1;
    return new Promise((resolve) => {
      finish = resolve;
    });
  };
  const life = createLifecycle(call, keys());
  const a = life.request("d", "delete");
  const b = life.request("d", "delete");
  assert.equal(a, b);
  await Promise.resolve();
  finish({ draft: { id: "d", deleted_at: "t" } });
  assert.equal((await a).id, "d");
  assert.equal(sent, 1);
});

test("an answer that does not show the draft deleted or restored is refused, and its key is kept", async () => {
  const f = fakeCall(
    { draft: { id: "d" } },
    { draft: { id: "other", deleted_at: "t" } },
    { draft: { id: "d", deleted_at: "t" } },
    { draft: { id: "d", deleted_at: "t" } },
  );
  const life = createLifecycle(f.call, keys());
  await assert.rejects(life.request("d", "delete"), /not confirmed/);
  await assert.rejects(life.request("d", "delete"), /not confirmed/);
  await life.request("d", "delete");
  await assert.rejects(life.request("d", "restore"), /not confirmed/);
  assert.deepEqual(f.calls.map((c) => c.key), ["k-1", "k-1", "k-1", "k-2"]);
});

test("a read that shows the action done retires its key; one that does not keeps it", async () => {
  const f = fakeCall(new Error("lost reply"), new Error("lost again"), { draft: { id: "d", deleted_at: "t" } });
  const life = createLifecycle(f.call, keys());
  await assert.rejects(life.request("d", "delete"));
  life.observe({ id: "d" }); // still not deleted: the delete is still uncertain and keeps its key
  await assert.rejects(life.request("d", "delete"));
  life.observe({ id: "d", deleted_at: "t" }); // the read shows it deleted: the next delete is a new cycle
  await life.request("d", "delete");
  assert.deepEqual(f.calls.map((c) => c.key), ["k-1", "k-1", "k-2"]);
});

test("a draft in Trash says so, and when it went there", () => {
  assert.equal(statusText({ status: "blocked", deleted_at: "2026-12-09T14:00:00Z" }), "In Trash");
  assert.equal(statusText({ status: "thinking", deleted_at: "2026-12-09T14:00:00Z" }), "In Trash");
  assert.equal(statusText({ status: "ready" }), "Ready to add to To do");
  assert.match(deletedText({ deleted_at: "2026-12-09T14:00:00Z" }), /^Deleted .*2026/);
  assert.equal(deletedText({}), "Deleted");
  assert.equal(deletedText({ deleted_at: "not a time" }), "Deleted");
});
