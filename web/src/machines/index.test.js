import { test } from "node:test";
import assert from "node:assert/strict";

import { ageText, hubSummary, routeCount, slotsText } from "./index.js";

test("the slots line shows what runs and what the governor closed only when the controller reports them", () => {
  const slots = { interactive: 1, agent: 4, command: 0 };
  assert.equal(slotsText({ slots }), "Slots in all: 1 interactive, 4 agent");
  assert.equal(slotsText({ slots, in_use: { agent: 2 }, closed: {} }), "Slots in use: 0 of 1 interactive, 2 of 4 agent");
  assert.equal(
    slotsText({ slots, in_use: { agent: 1 }, closed: { agent: "capacity.memory_pressure" } }),
    "Slots in use: 0 of 1 interactive, 1 of 4 agent. Closed: agent (capacity.memory_pressure)",
  );
  assert.equal(slotsText({}), "Slots in all: none");
});

test("attested routes are counted whether the controller answers them as a map or a list", () => {
  assert.equal(routeCount({ routes: null }), null);
  assert.equal(routeCount({}), null);
  assert.equal(routeCount({ routes: { "default|claude|default|default": { eligible: true } } }), 1);
  assert.equal(routeCount({ routes: [{}, {}] }), 2);
});

/** One listing as `GET /api/v2/hub/{which}` answers it. @param {unknown} items @param {Record<string, unknown>} [o] */
const listing = (items, o = {}) => ({ items, available: true, scanned_at_us: 1_700_000_000_000_000, failures: 0, ...o });

test("an age reads in whole minutes, hours or days", () => {
  assert.equal(ageText(null), "age unknown");
  assert.equal(ageText(30), "under a minute");
  assert.equal(ageText(600), "10 min");
  assert.equal(ageText(7200), "2 h");
  assert.equal(ageText(3 * 86400), "3 days");
});

test("the hub summary puts present agents first, leaves finished tasks out and counts what is stale", () => {
  const s = hubSummary({
    agents: listing([
      { id: "agent-b", machine: "worker-1", present: false },
      { id: "agent-a", machine: "host-a", present: true },
    ]),
    tasks: listing([
      { id: "t1", title: "Open", status: "queued" },
      { id: "t2", title: "Finished", status: "done" },
    ]),
    locks: listing([{ kind: "resource", name: "deploy-demo", stale: true }]),
    report: listing({ stale_locks: [{}], leftover_mutations: [{}, {}], old_registrations: [] }),
  });
  assert.deepEqual(s.agents.map((a) => a.id), ["agent-a", "agent-b"]);
  assert.equal(s.present, 1);
  assert.deepEqual(s.tasks.map((t) => t.id), ["t1"]);
  assert.equal(s.locks.length, 1);
  assert.deepEqual([s.staleLocks, s.leftovers, s.oldRegistrations], [1, 2, 0]);
  assert.equal(s.available, true);
  assert.equal(s.scannedAt?.getTime(), 1_700_000_000_000);
});

test("a share that does not answer is said so, with the last snapshot kept", () => {
  const down = listing([], { available: false });
  const s = hubSummary({ agents: down, tasks: down, locks: down, report: listing({}, { available: false }) });
  assert.equal(s.available, false);
  assert.ok(s.scannedAt, "the time of the last snapshot is kept");
  const never = hubSummary({ agents: listing([], { available: false, scanned_at_us: null }), tasks: null, locks: null, report: null });
  assert.equal(never.scannedAt, null);
  assert.deepEqual([never.agents, never.tasks, never.locks], [[], [], []]);
});
