import { test } from "node:test";
import assert from "node:assert/strict";

import { digest, items } from "./index.js";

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

/** The daily digest (`GET /api/v2/stops/digest`) listing the first stop, open for three days, sent an hour ago. */
const digestAnswer = {
  generated_at: new Date(NOW).toISOString(),
  count: 1,
  stops: [
    {
      wait_id: "wait-1",
      run_id: "run-1",
      headline: "Automatic recovery stopped",
      blocks: "This card",
      primary: { id: "default", label: "Start a repair turn now", tier: 0 },
      reminders: 3,
      open_for_s: 3 * 86_400,
      default: { remedy: "repair_turn", label: "Start a repair turn", at_us: (NOW + 42 * 60_000) * 1000 },
    },
  ],
  last: { id: "digest-2026-01-01", day: 20_454, sent_us: (NOW - 60 * 60_000) * 1000, stops: ["wait-1"] },
};

test("the digest's stops are listed first, with how long they are open, their default and buttons, and only there", async () => {
  const { calls, call } = recorder();
  const section = digest(digestAnswer, stops, call, NOW);
  assert.ok(section);
  assert.equal(section.title, "Still waiting after reminders");
  assert.equal(section.last, "The last digest went 1 h ago, with 1 stop.");
  const [row, ...more] = section.items;
  assert.equal(more.length, 0);
  assert.equal(row.id, "stop-wait-1");
  assert.equal(row.title, "Automatic recovery stopped");
  assert.equal(row.facts, "Open for 3 days · 3 reminders sent · Holds up this card");
  assert.equal(row.why, "The tests failed twice the same way.");
  assert.equal(row.next, "If nobody answers: Start a repair turn in 42 min.");
  assert.equal(row.action, "Start a repair turn now");
  assert.deepEqual(
    (row.more ?? []).map((m) => m.label),
    ["Retry the step", "Cancel the run"],
  );
  await row.act();
  for (const m of row.more ?? []) await m.act();
  assert.deepEqual(calls, [
    ["POST", "/api/v2/stops/wait-1/act", { action: "default" }],
    ["POST", "/api/v2/stops/wait-1/act", { action: "retry" }],
    ["POST", "/api/v2/stops/wait-1/act", { action: "cancel" }],
  ]);
  // The rest of the inbox leaves out the digest's stop, and the run it blocks is still not listed again by v1's list.
  const rest = items(stops, null, call, NOW, section.ids);
  assert.deepEqual(
    rest.map((i) => i.id),
    ["stop-wait-2"],
  );
});

test("a digest that could not be read hides the section and leaves every stop in the inbox", () => {
  assert.equal(digest(null, stops, async () => {}, NOW), null);
  assert.equal(items(stops, null, async () => {}, NOW).length, 2);
  // A digest with nothing in it still says when the last one went.
  const empty = digest({ stops: [], last: null }, stops, async () => {}, NOW);
  assert.deepEqual(empty?.items, []);
  assert.equal(empty?.last, "No digest has gone yet.");
});

test("an app approval offers Approve once, Approve and allow on the machine, and Decline, on the machine's decide route", async () => {
  const { APPROVALS } = await import("../../tests/fixtures/computer-use.js");
  const { calls, call } = recorder();
  const [item] = items(null, { approvals: [APPROVALS.app] }, call, NOW);
  assert.equal(item.title, "Computer use: Notes on studio");
  assert.equal(item.why, "“Fill in the expense report” asks to use Notes on studio");
  assert.equal(item.action, "Approve once");
  assert.deepEqual((item.more ?? []).map((m) => m.label), ["Approve and allow on studio", "Decline"]);
  await item.act();
  for (const m of item.more ?? []) await m.act();
  const path = "/api/v2/machines/w-studio/apps/decide";
  assert.deepEqual(calls, [
    ["POST", path, { approval_id: "ap-app-1", accepted: true, allow_on_machine: false, channel: "web" }],
    ["POST", path, { approval_id: "ap-app-1", accepted: true, allow_on_machine: true, channel: "web" }],
    ["POST", path, { approval_id: "ap-app-1", accepted: false, allow_on_machine: false, channel: "web" }],
  ]);
});

test("a computer-use request approval says the level, apps and sites and who asked, and keeps Approve", async () => {
  const { APPROVALS } = await import("../../tests/fixtures/computer-use.js");
  const { calls, call } = recorder();
  const [item] = items(null, { approvals: [APPROVALS.request] }, call, NOW);
  assert.equal(item.title, "Computer use for “Fill in the expense report”");
  assert.equal(item.why, "Desktop · apps Safari, Notes · sites example.com · asked by brain:planner");
  assert.deepEqual(item.scope, { level: "Desktop", apps: ["Safari", "Notes"], sites: ["example.com"] });
  assert.equal(item.action, "Approve");
  await item.act();
  assert.deepEqual(calls, [["POST", "/api/v2/approvals/ap-req-1/decide", { accepted: true, channel: "web" }]]);
});
