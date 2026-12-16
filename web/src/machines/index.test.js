import { test } from "node:test";
import assert from "node:assert/strict";

import { RUN_MODE_CHOICES, allowListView, computerUseView, machineView, register, ageText, hubSummary, routeCount, runModeOptions, runModeRequest, runModeText, slotsText } from "./index.js";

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

// ----------------------------------------------------------------------------------- computer use (COMPUTER-USE-01)
// A small stand-in for the DOM: enough of an element to build the view and click its button.
class FakeEl {
  /** @param {string} tag */
  constructor(tag) {
    this.tag = tag;
    /** @type {Record<string, string>} */ this.attrs = {};
    /** @type {any[]} */ this.kids = [];
    this.textContent = "";
    /** @type {Record<string, () => any>} */ this.handlers = {};
  }
  /** @param {string} k @param {string} v */
  setAttribute(k, v) { this.attrs[k] = v; }
  /** @param {string} k */
  removeAttribute(k) { delete this.attrs[k]; }
  /** @param {string} k */
  hasAttribute(k) { return k in this.attrs; }
  /** @param {any[]} kids */
  replaceChildren(...kids) { this.kids = kids; }
  /** @param {any[]} kids */
  append(...kids) { this.kids.push(...kids); }
  /** @param {string} e @param {() => any} f */
  addEventListener(e, f) { this.handlers[e] = f; }
  /** @returns {string} */
  get text() { return this.textContent + this.kids.map((k) => (typeof k === "string" ? k : k.text)).join(" "); }
  /** @param {(e: FakeEl) => boolean} f @returns {FakeEl[]} */
  find(f) { return [...(f(this) ? [this] : []), ...this.kids.flatMap((k) => (typeof k === "string" ? [] : k.find(f)))]; }
}
globalThis.document = /** @type {any} */ ({ createElement: (/** @type {string} */ t) => new FakeEl(t) });

const NOW = 1_800_000_000;
const machine = (/** @type {any} */ o = {}) => ({
  id: "w1", machine: "studio", status: "active", online: true, harnesses: ["codex", "claude"],
  computer_use: {
    codex: { level: "desktop", reason: null, verified_at: NOW - 600, checked_at: NOW - 300 },
    claude: { level: "none", reason: "Chrome extension not connected", verified_at: null, checked_at: null },
  },
  computer_use_check: { requested_at: null, pending: false },
  ...o,
});
const rowOf = (/** @type {any} */ v, /** @type {string} */ h) => /** @type {FakeEl} */ (v).find((e) => e.attrs["data-harness"] === h)[0];
const buttons = (/** @type {any} */ v) => /** @type {FakeEl} */ (v).find((e) => e.tag === "button");

test("each agent shows Desktop, Browser only or Not available, its reason and when it was last checked", () => {
  const m = machine({
    harnesses: ["codex", "claude", "omp"],
    computer_use: {
      codex: { level: "desktop", reason: null, verified_at: NOW - 600, checked_at: NOW - 300 },
      claude: { level: "browser", reason: "Screen Recording is not granted to kordlet-worker", checked_at: NOW - 7200 },
      omp: { level: "none", reason: "Chrome extension not connected", checked_at: null },
    },
  });
  const v = computerUseView(m, null, NOW);
  const codex = rowOf(v, "codex"), claude = rowOf(v, "claude"), omp = rowOf(v, "omp");
  assert.match(codex.text, /codex Desktop Checked 5 min ago/);
  assert.equal(codex.find((e) => e.attrs.title?.startsWith("Verified")).length, 1);
  assert.match(claude.text, /claude Browser only Screen Recording is not granted to kordlet-worker Checked 2 h ago/);
  assert.ok(claude.find((e) => e.attrs.class === "computer-use-reason muted").length, "the browser's reason is secondary");
  assert.match(omp.text, /omp Not available Chrome extension not connected Not checked yet/);
  assert.ok(omp.find((e) => e.attrs.class === "pill warn").length);
});

test("a malformed or missing entry reads as Not available, not checked yet", () => {
  const v = computerUseView(machine({ harnesses: ["codex", "claude"], computer_use: { codex: "desktop" } }), null, NOW);
  assert.match(rowOf(v, "codex").text, /codex Not available Not checked yet Not checked yet/);
  assert.match(rowOf(v, "claude").text, /claude Not available Not checked yet/);
  assert.match(computerUseView({ id: "p", status: "pending" }, null, NOW).text, /Not available: nothing is reported/);
});

test("Check again is there for the owner (a handler) and absent without one", () => {
  assert.equal(buttons(computerUseView(machine(), null, NOW)).length, 0);
  assert.equal(buttons(machineView(machine())).length, 0);
  const [b] = buttons(computerUseView(machine(), async () => {}, NOW));
  assert.equal(b.textContent, "Check again");
  assert.equal(b.attrs["aria-label"], "Check computer use again on studio");
  assert.equal(buttons(computerUseView({ ...machine(), status: "pending" }, async () => {}, NOW)).length, 0);
});

test("a pending check disables the button and says Check requested", () => {
  const [b] = buttons(computerUseView(machine({ computer_use_check: { requested_at: NOW, pending: true } }), async () => {}, NOW));
  assert.equal(b.textContent, "Check requested");
  assert.ok("disabled" in b.attrs);
});

test("a click asks for one check of the machine; a refusal is shown and the button can be used again", async () => {
  /** @type {string[]} */ const asked = [];
  let fail = true;
  const v = computerUseView(machine(), async (id) => {
    asked.push(id);
    if (fail) throw new Error("Only the owner can do this");
  }, NOW);
  const [b] = buttons(v);
  const click = b.handlers.click();
  assert.ok("disabled" in b.attrs && b.textContent === "Check requested", "locked while the request is in flight");
  await click;
  assert.deepEqual(asked, ["w1"]);
  assert.equal(v.find((e) => e.attrs.role === "alert")[0].textContent, "Only the owner can do this");
  assert.ok(!("disabled" in b.attrs));
  assert.equal(b.textContent, "Check again");
  fail = false;
  await b.handlers.click();
  assert.deepEqual(asked, ["w1", "w1"]);
  assert.equal(v.find((e) => e.attrs.role === "alert")[0].textContent, "");
});

test("an open Machines view picks up the worker's completed check and stops polling after leaving or signing out", async () => {
  const savedSet = globalThis.setInterval, savedClear = globalThis.clearInterval;
  const host = new FakeEl("section");
  // The shell restores the active area before this region registers.
  host.setAttribute("data-active", "");
  let onStore;
  let tick = null;
  let completed = false;
  let reads = 0;
  globalThis.setInterval = (f, delay) => {
    assert.equal(delay, 15_000);
    tick = f;
    return 17;
  };
  globalThis.clearInterval = (id) => { assert.equal(id, 17); tick = null; };
  try {
    register({
      root: { querySelector: () => host },
      store: { subscribe: (f) => { onStore = f; } },
      api: { call: async (_method, path) => {
        if (path !== "/api/v2/machines") throw { status: 404 };
        reads += 1;
        return { items: [machine({ computer_use_check: { pending: !completed } })] };
      } },
    });
    await new Promise(setImmediate);
    assert.equal(reads, 1, "restoring Machines loads its reports");
    assert.equal(host.find((e) => e.attrs["aria-label"] === "Check computer use again on studio")[0].textContent, "Check requested");
    completed = true;
    tick();
    await new Promise(setImmediate);
    assert.equal(reads, 2);
    assert.equal(host.find((e) => e.attrs["aria-label"] === "Check computer use again on studio")[0].textContent, "Check again");
    onStore("area", "board");
    assert.equal(tick, null);
    onStore("area", "machines");
    assert.ok(tick);
    onStore("signed-out", "*");
    assert.equal(tick, null);
  } finally {
    globalThis.setInterval = savedSet;
    globalThis.clearInterval = savedClear;
  }
});

// ------------------------------------------------------------------------- the apps a machine allows (COMPUTER-USE-REQUEST-01)

test("a machine shows the apps it allows and what its agents settle ahead of time; only the owner gets the editor", () => {
  const m = machine({ apps: ["Safari", "com.apple.Notes"], computer_use_settle: { codex: { apps: true, sites: true } } });
  const v = allowListView(m, null);
  assert.deepEqual(v.find((e) => e.attrs.class === "allow-app").map((e) => e.attrs["data-app"]), ["Safari", "com.apple.Notes"]);
  assert.equal(buttons(v).length, 0);
  assert.match(v.text, /Codex approves listed apps and sites ahead of time/);
  assert.match(allowListView(machine(), null).text, /None yet: every app a card lists waits for your approval/);
  const owner = allowListView(m, async () => {});
  assert.deepEqual(buttons(owner).map((b) => b.attrs["aria-label"] ?? b.textContent), ["Remove Safari from the apps studio allows", "Remove com.apple.Notes from the apps studio allows", "Add app"]);
});

test("the editor removes an app, adds a typed one, and says what it refuses without sending it", async () => {
  /** @type {any[]} */ const sent = [];
  const m = machine({ apps: ["Safari"] });
  const v = allowListView(m, async (id, name, current, action, apps) => void sent.push([id, name, current, action, apps]));
  const [remove] = buttons(v);
  await remove.handlers.click();
  const form = v.find((e) => e.tag === "form")[0];
  const input = /** @type {any} */ (v.find((e) => e.tag === "input")[0]);
  const alert = v.find((e) => e.attrs.role === "alert")[0];
  input.value = "safari.app";
  await form.handlers.submit(/** @type {any} */ ({ preventDefault() {} }));
  assert.equal(alert.textContent, "safari.app is already allowed on studio.");
  input.value = "Mail";
  await form.handlers.submit(/** @type {any} */ ({ preventDefault() {} }));
  assert.equal(input.value, "", "an added app clears the field");
  assert.deepEqual(sent, [
    ["w1", "studio", ["Safari"], "remove", ["Safari"]],
    ["w1", "studio", ["Safari"], "add", ["Mail"]],
  ]);
});
