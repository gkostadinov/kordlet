import { test } from "node:test";
import assert from "node:assert/strict";

import { items } from "./index.js";

const NOW = Date.UTC(2026, 0, 1, 12, 0, 0);

/** The calls the inbox's buttons make. */
function recorder() {
  /** @type {[string, string, unknown][]} */
  const calls = [];
  /** @param {string} m @param {string} p @param {unknown} [b] */
  const call = async (m, p, b) => void calls.push([m, p, b]);
  return { calls, call };
}

const stops = {
  owner_stops: [
    {
      id: "wait-1",
      run_id: "run-1",
      class: "owner.decision",
      code: "recovery_stopped",
      headline: "Automatic recovery stopped",
      because: "The tests failed twice the same way.",
      primary: { id: "default", label: "Start a repair turn now", tier: 0 },
      secondary: [
        { id: "retry", label: "Retry the step", tier: 0 },
        { id: "cancel", label: "Cancel the run", tier: 0 },
      ],
      default: { remedy: "repair_turn", label: "Start a repair turn", at_us: (NOW + 42 * 60_000) * 1000 },
    },
    {
      id: "wait-2",
      run_id: "run-2",
      class: "owner.unverifiable",
      code: "outcome_unconfirmed",
      headline: "The merge did not confirm",
      because: "No outcome was reported.",
      primary: { id: "check_again", label: "Check again", tier: 0 },
      secondary: [{ id: "cancel", label: "Cancel the run", tier: 0 }],
    },
  ],
  // The same run blocked in v1's list is listed once, by its stop.
  stops: [{ run_id: "run-1", job_id: "job-1", task: "x" }],
};

test("a stop with a default lists what happens and when, with the default now, Retry and Cancel", async () => {
  const { calls, call } = recorder();
  const [first, second, ...rest] = items(stops, null, call, NOW);
  assert.equal(rest.length, 0, "the blocked run with a stop is listed once");
  assert.equal(first.action, "Start a repair turn now");
  assert.equal(first.next, "If nobody answers: Start a repair turn in 42 min.");
  assert.deepEqual(
    (first.more ?? []).map((m) => m.label),
    ["Retry the step", "Cancel the run"],
  );
  await first.act();
  for (const m of first.more ?? []) await m.act();
  assert.deepEqual(calls, [
    ["POST", "/api/v2/stops/wait-1/act", { action: "default" }],
    ["POST", "/api/v2/stops/wait-1/act", { action: "retry" }],
    ["POST", "/api/v2/stops/wait-1/act", { action: "cancel" }],
  ]);
  // A stop without a default says nothing more and keeps its own buttons.
  assert.equal(second.next, null);
  assert.equal(second.action, "Check again");
  assert.deepEqual(
    (second.more ?? []).map((m) => m.label),
    ["Cancel the run"],
  );
});

test("the time left counts down with the clock", () => {
  const later = items(stops, null, async () => {}, NOW + 40 * 60_000)[0];
  assert.equal(later.next, "If nobody answers: Start a repair turn in 2 min.");
  const due = items(stops, null, async () => {}, NOW + 43 * 60_000)[0];
  assert.equal(due.next, "If nobody answers: Start a repair turn shortly.");
});
