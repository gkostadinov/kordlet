import test from "node:test";
import assert from "node:assert/strict";
import { ApiClient } from "../src/lib/api.ts";
import { activityLabel } from "../src/lib/board.ts";
import { waitSkip } from "../src/lib/dependencies.ts";

const attention = (action) => ({ level: "warning", title: "An earlier task was cancelled", explanation: "This task builds on “Attach files”, which was cancelled, so it can't start.",
  actions: [action, { id: "delete", label: "Delete task", client: "delete-task", danger: true }] });
const skip = { id: "start-without-waiting", label: "Start without waiting", primary: true, method: "POST",
  path: "/api/v1/cards/card-later/start-without-waiting", body: { prerequisite: "card-early" }, confirm: "Kordlet stops waiting for “Attach files”." };
const card = (extra = {}) => ({ id: "card-later", status: "waiting_dependencies", attention: attention(skip), ...extra });

test("a card that waits on a task that will never finish offers to start without waiting", () => {
  assert.deepEqual(waitSkip(card()), { cardId: "card-later", prerequisite: "card-early", label: "Start without waiting",
    confirm: "Kordlet stops waiting for “Attach files”.", title: "An earlier task was cancelled",
    explanation: "This task builds on “Attach files”, which was cancelled, so it can't start." });
  // The card between this one and the cancelled task is the one that stops waiting.
  const between = { ...skip, label: "Start “Middle” without waiting", path: "/api/v1/cards/card-middle/start-without-waiting" };
  assert.equal(waitSkip(card({ attention: attention(between) })).cardId, "card-middle");
  assert.equal(activityLabel(card()), "Earlier task stopped");
  assert.equal(activityLabel({ status: "waiting_dependencies", attention: null }), "Waiting for prerequisite");
});

test("only a well-formed offer on a waiting card is shown", () => {
  for (const extra of [{ status: "queued" }, { deleted_at: "2026-12-15T00:00:00Z" }, { restore_paused: true }, { read_only: true }, { attention: null },
    { attention: attention({ ...skip, path: "/api/v1/cards/card-later/delete" }) },
    { attention: attention({ ...skip, path: "https://elsewhere.example/api/v1/cards/x/start-without-waiting" }) },
    { attention: attention({ ...skip, method: undefined }) },
    { attention: attention({ ...skip, body: { prerequisite: "../card" } }) },
    { attention: attention({ ...skip, body: {} }) }]) {
    assert.equal(waitSkip(card(extra)), null, JSON.stringify(extra));
  }
});

test("starting without waiting names the prerequisite and sends an idempotency key", async () => {
  const sent = [];
  const client = new ApiClient({ url: "https://fixture.example", token: "disposable-fixture-token-12345" }, async (url, options) => {
    sent.push({ path: new URL(url).pathname, method: options.method, body: JSON.parse(options.body) });
    return new Response(JSON.stringify({ id: "card-later", status: "planning" }));
  });
  await client.startWithoutWaiting("card-later", "card-early", "skip-key");
  assert.deepEqual(sent, [{ path: "/api/v1/cards/card-later/start-without-waiting", method: "POST", body: { prerequisite: "card-early", idempotency_key: "skip-key" } }]);
});
