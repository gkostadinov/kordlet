// The store follows a card through a whole run from patches alone: no board refetch.
import { test } from "node:test";
import assert from "node:assert/strict";
import { Store } from "./store.js";
import { cardState, needsYou, currentStep } from "./model.js";

/** @param {Partial<import("./types").CardView>} over */
const card = (over) => ({
  id: "card-1", project: "demo", title: "Add CSV export", lane: "plan", revision: 1,
  created_at: "2026-11-14T10:00:00Z", updated_at: "2026-11-14T10:00:00Z", ...over,
});
const step = (id, stage, status) => ({ id, stage, status, attempt: 1, cycle: 1 });

test("a card is followed through plan, implement, test, review and done from patches only", () => {
  const store = new Store();
  let refetches = 0;
  const api = { listCards: () => { refetches++; return { items: [] }; } };
  store.load(/** @type {any} */ (api.listCards()).items, 100);
  const seen = [];
  store.subscribe((what, id) => seen.push(`${what}:${id}`));
  let seq = 100;
  const frame = (event, data) => ({ id: ++seq, event, data });
  store.apply(frame("card.patched", card({ revision: 1, run_id: "run-1", run_status: "planning" })));
  store.apply(frame("run.patched", { id: "run-1", project: "demo", card_id: "card-1", status: "planning", cycle: 1,
    created_at: "x", updated_at: "x", steps: [] }));
  const lanes = ["plan", "implement", "test", "review"];
  lanes.forEach((lane, i) => {
    store.apply(frame("step.progress", { run_id: "run-1", step: step(`job-${i}`, lane, "running") }));
    store.apply(frame("card.patched", card({ lane, revision: i + 2, run_id: "run-1", run_status: "running" })));
    store.apply(frame("step.progress", { run_id: "run-1", step: step(`job-${i}`, lane, "succeeded") }));
  });
  store.apply(frame("card.patched", card({ lane: "done", revision: 9, run_id: "run-1", run_status: "completed" })));
  assert.equal(refetches, 1, "the board was loaded once and never refetched");
  assert.equal(store.cards.get("card-1")?.lane, "done");
  assert.equal(cardState(/** @type {any} */ (store.cards.get("card-1"))).tone, "done");
  assert.equal(store.runs.get("run-1")?.steps.length, 4);
  assert.equal(currentStep(/** @type {any} */ (store.runs.get("run-1")).steps)?.stage, "review");
  assert.equal(store.seq, seq);
  assert.ok(seen.includes("card:card-1") && seen.includes("step:job-3"));
});

test("an older revision or an already applied sequence changes nothing", () => {
  const store = new Store();
  store.load([card({ revision: 5, lane: "test" })], 10);
  store.apply({ id: 11, event: "card.patched", data: card({ revision: 4, lane: "plan" }) });
  assert.equal(store.cards.get("card-1")?.lane, "test", "a stale revision is ignored");
  store.apply({ id: 9, event: "card.patched", data: card({ revision: 6, lane: "review" }) });
  assert.equal(store.cards.get("card-1")?.lane, "test", "a sequence before the load is ignored");
  store.apply({ id: 12, event: "resync", data: { last_seq: 12 } });
  assert.equal(store.stale, true);
});

test("a blocked card needs the owner", () => {
  const cards = [card({ id: "a", run_status: "blocked" }), card({ id: "b", run_status: "running" })];
  assert.deepEqual(needsYou(/** @type {any} */ (cards)).map((c) => c.id), ["a"]);
});

test("token deltas wait for their step's view and a delta resync drops them", () => {
  const store = new Store();
  /** @type {string[]} */
  const seen = [];
  store.subscribe((what, id) => seen.push(`${what}:${id}`));
  store.apply({ id: null, event: "delta", data: { step_id: "job-1", item_id: "m1", text: "unwatched" } });
  assert.deepEqual(seen, [], "a step nobody watches keeps no deltas");
  const unwatch = store.watch("job-1");
  store.watch("job-2");
  store.apply({ id: null, event: "delta", data: { step_id: "job-1", item_id: "m1", text: "Hel" } });
  store.apply({ id: null, event: "delta", data: { step_id: "job-1", item_id: "m1", text: "lo" } });
  assert.deepEqual(seen, ["delta:job-1", "delta:job-1"]);
  assert.equal(store.seq, null, "a delta moves no sequence");
  assert.deepEqual(store.takeDeltas("job-1").map((d) => d.text), ["Hel", "lo"]);
  assert.deepEqual(store.takeDeltas("job-1"), []);
  store.apply({ id: null, event: "delta", data: { step_id: "job-2", item_id: "m2", text: "x" } });
  store.apply({ id: null, event: "delta.resync", data: { missed: 3 } });
  assert.deepEqual(store.takeDeltas("job-2"), []);
  assert.equal(seen[seen.length - 1], "delta.resync:*");
  store.apply({ id: null, event: "delta", data: { step_id: "job-1", item_id: "m1", text: "x" } });
  unwatch();
  assert.deepEqual(store.takeDeltas("job-1"), [], "a view that stops watching takes its deltas with it");
});

test("a step that finishes late keeps its place in its run", () => {
  const store = new Store();
  const s = (/** @type {string} */ id, /** @type {string} */ status) => ({ id, stage: "implement", status, attempt: 1 });
  store.putRun(/** @type {any} */ ({ id: "run-1", steps: [s("a", "running"), s("b", "running")] }));
  store.putStep("run-1", /** @type {any} */ (s("a", "succeeded")));
  assert.deepEqual(store.runs.get("run-1")?.steps.map((x) => `${x.id}:${x.status}`), ["a:succeeded", "b:running"]);
});
