import { test } from "node:test";
import assert from "node:assert/strict";

import { RUN_MODE_CHOICES, ageText, hubSummary, routeCount, runModeOptions, runModeRequest, runModeText, slotsText } from "./index.js";

test("the run-mode line says the mode, what it does and who chose it", () => {
  assert.match(runModeText({ run_mode: "bypass", run_mode_source: "owner" }), /^Bypass mode \(set by you\): .*without Kordlet's sandbox/);
  assert.match(runModeText({ run_mode: "system", run_mode_source: "worker" }), /^System mode \(from the worker's configuration\)/);
  assert.equal(runModeText({}), "Run mode: not reported by this worker.");
});

test("the run-mode control chooses the owner's override, else the machine's configuration", () => {
  const { options, chosen } = runModeOptions({ run_mode_override: null, configured_run_mode: "bypass" });
  assert.deepEqual(options.map((o) => o.value), RUN_MODE_CHOICES);
  assert.equal(chosen, "default");
  assert.equal(options[2].label, "Its configuration (bypass)");
  assert.equal(runModeOptions({ run_mode_override: "system" }).chosen, "system");
  assert.equal(runModeOptions({ run_mode_override: "bypass" }).chosen, "bypass");
  assert.equal(runModeOptions({ run_mode_override: "anything" }).chosen, "default");
  assert.equal(runModeOptions({}).options[2].label, "Its configuration");
});

test("setting a run mode posts the owner's choice, and the configuration clears the override", () => {
  assert.deepEqual(runModeRequest("worker-1", "bypass"), {
    method: "POST",
    path: "/api/v2/machines/worker-1/run-mode",
    body: { mode: "bypass" },
  });
  assert.deepEqual(runModeRequest("worker 2", "system").path, "/api/v2/machines/worker%202/run-mode");
  assert.deepEqual(runModeRequest("worker-1", "default").body, { mode: null });
  assert.throws(() => runModeRequest("worker-1", "sandboxed"), /Unknown run mode/);
});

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

test("the machines view shares the screen helpers, colours a screen by its state and leaves out a screen it was not told", async () => {
  const core = await import("../../core/screen.js");
  const view = await import("./index.js");
  for (const name of ["screenLabel", "screenStatus", "screenRequest", "createScreenSender", "LEND_CHOICES", "LOCKED_HINT"]) {
    assert.equal(view[name], core[name], name);
  }
  assert.equal(view.screenTone("free"), "pill ok");
  for (const state of ["owner_active", "locked", "lent"]) assert.equal(view.screenTone(state), "pill warn", state);
  for (const state of ["in_use", "unknown"]) assert.equal(view.screenTone(state), "pill", state);
  assert.deepEqual(view.screenView({ id: "worker-1", status: "enabled" }, async () => {}), [], "an older controller: no screen line, no actions");
});
