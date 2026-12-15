import { test } from "node:test";
import assert from "node:assert/strict";

import { startWithoutWaiting, waitSkip } from "./waiting.js";

const offer = {
  id: "start-without-waiting",
  label: "Start without waiting",
  primary: true,
  method: "POST",
  path: "/api/v1/cards/card-later/start-without-waiting",
  body: { prerequisite: "card-early" },
  confirm: "Kordlet stops waiting for “Attach files”.",
};
/** @param {any} action */
const attention = (action) => ({
  level: "warning",
  title: "An earlier task was cancelled",
  explanation: "This task builds on “Attach files”, which was cancelled, so it can't start.",
  actions: [action, { id: "delete", label: "Delete task", client: "delete-task", danger: true }],
});
/** @param {any} [extra] */
const card = (extra = {}) => ({ id: "card-later", status: "waiting_dependencies", attention: attention(offer), ...extra });

test("a card that waits on a task that will never finish offers to start without waiting", () => {
  assert.deepEqual(waitSkip(card()), {
    cardId: "card-later",
    prerequisite: "card-early",
    label: "Start without waiting",
    confirm: "Kordlet stops waiting for “Attach files”.",
    title: "An earlier task was cancelled",
    explanation: "This task builds on “Attach files”, which was cancelled, so it can't start.",
  });
  // Further up the chain, the card between them is the one that stops waiting.
  const between = { ...offer, path: "/api/v1/cards/card-middle/start-without-waiting" };
  assert.equal(waitSkip(card({ attention: attention(between) }))?.cardId, "card-middle");
});

test("only a well-formed offer on a waiting card counts", () => {
  for (const extra of [
    { status: "queued" },
    { deleted_at: "2026-12-15T00:00:00Z" },
    { restore_paused: true },
    { read_only: true },
    { attention: null },
    { attention: attention({ ...offer, path: "/api/v1/cards/card-later/delete" }) },
    { attention: attention({ ...offer, path: "https://elsewhere.example/api/v1/cards/x/start-without-waiting" }) },
    { attention: attention({ ...offer, method: "GET" }) },
    { attention: attention({ ...offer, body: { prerequisite: "../card" } }) },
    { attention: attention({ ...offer, body: {} }) },
  ]) {
    assert.equal(waitSkip(card(extra)), null, JSON.stringify(extra));
  }
  assert.equal(waitSkip(null), null);
});

test("starting without waiting sends the prerequisite under one key", async () => {
  /** @type {any[]} */
  const calls = [];
  /** @param {string} method @param {string} path @param {any} o */
  const call = async (method, path, o) => {
    calls.push({ method, path, body: o.body, key: o.key });
    return { id: "card-later", status: "planning" };
  };
  const skip = waitSkip(card({ attention: attention({ ...offer, path: "/api/v1/cards/card.later/start-without-waiting" }) }));
  assert.ok(skip);
  await startWithoutWaiting(call, skip, "k-1");
  assert.deepEqual(calls, [
    {
      method: "POST",
      path: "/api/v1/cards/card.later/start-without-waiting",
      body: { prerequisite: "card-early", idempotency_key: "k-1" },
      key: "k-1",
    },
  ]);
});
