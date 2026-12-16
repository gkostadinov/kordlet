import { test } from "node:test";
import assert from "node:assert/strict";
import { createClient, newKey } from "./protocol.js";
import { checkAria, checkButtonText, checkPending, checkedText, computerUseCheckRequest, computerUseRow, computerUseRows } from "./computer-use.js";

test("the three levels read as Desktop, Browser only and Not available, each with its reason", () => {
  assert.deepEqual(computerUseRow("codex", { level: "desktop", reason: null, verified_at: 100, checked_at: 200 }), {
    harness: "codex", level: "desktop", label: "Desktop", reason: null, verifiedAt: 100, checkedAt: 200,
  });
  const browser = computerUseRow("claude", { level: "browser", reason: "Screen Recording is not granted to kordlet-worker", checked_at: 5 });
  assert.equal(browser.label, "Browser only");
  assert.equal(browser.reason, "Screen Recording is not granted to kordlet-worker");
  const none = computerUseRow("claude", { level: "none", reason: "Chrome extension not connected" });
  assert.equal(none.label, "Not available");
  assert.equal(none.reason, "Chrome extension not connected");
  assert.equal(none.checkedAt, null);
});

test("a missing, unknown or malformed entry reads as Not available with Not checked yet", () => {
  for (const bad of [undefined, null, "desktop", 7, [], {}, { level: "full" }, { level: "DESKTOP" }, { level: 1, reason: "  " }]) {
    const r = computerUseRow("codex", bad);
    assert.equal(r.level, "none", JSON.stringify(bad));
    assert.equal(r.label, "Not available");
    assert.equal(r.reason, "Not checked yet");
  }
  assert.equal(computerUseRow("codex", { level: "full", reason: "odd" }).reason, "odd");
  assert.equal(computerUseRow("codex", { level: "desktop", checked_at: "yesterday" }).checkedAt, null);
});

test("the rows are the machine's agents, sorted; an advertised agent with no entry is Not available", () => {
  const rows = computerUseRows({ harnesses: ["claude", "codex"], computer_use: { codex: { level: "desktop" }, paseo: 3 } });
  assert.deepEqual(rows.map((r) => [r.harness, r.label]), [["claude", "Not available"], ["codex", "Desktop"], ["paseo", "Not available"]]);
  assert.deepEqual(computerUseRows({}), []);
  assert.deepEqual(computerUseRows({ computer_use: "x" }), []);
});

test("the last check reads as a time, or Not checked yet", () => {
  assert.equal(checkedText(null, 1000), "Not checked yet");
  assert.equal(checkedText(990, 1000), "Checked just now");
  assert.equal(checkedText(1000 - 300, 1000), "Checked 5 min ago");
  assert.equal(checkedText(1000 - 7200, 1000), "Checked 2 h ago");
  assert.equal(checkedText(1000 - 3 * 86400, 1000), "Checked 3 days ago");
});

test("Check again is one request per machine, with a body of {} and a name that says which machine", () => {
  assert.deepEqual(computerUseCheckRequest("worker 1"), { method: "POST", path: "/api/v2/machines/worker%201/computer-use-check", body: {} });
  assert.equal(checkAria({ id: "w1", machine: "studio" }), "Check computer use again on studio");
  assert.equal(checkAria({ id: "w1" }), "Check computer use again on w1");
});

test("a pending check, or one in flight, reads Check requested", () => {
  assert.equal(checkPending({ computer_use_check: { pending: true, requested_at: 5 } }), true);
  assert.equal(checkPending({ computer_use_check: { pending: false } }), false);
  assert.equal(checkPending({}), false);
  assert.equal(checkButtonText({}), "Check again");
  assert.equal(checkButtonText({}, true), "Check requested");
  assert.equal(checkButtonText({ computer_use_check: { pending: true } }), "Check requested");
});

test("sent through the client it is a POST of {} with the Idempotency-Key, which a retry keeps", async () => {
  /** @type {{url: string, init: any}[]} */ const seen = [];
  const api = createClient({
    fetch: /** @type {any} */ (async (/** @type {string} */ url, /** @type {any} */ init) => {
      seen.push({ url, init });
      return new Response(JSON.stringify({ ok: true, worker_id: "w1", rev: 3, requested_at: 1 }), { status: 200 });
    }),
  });
  const r = computerUseCheckRequest("w1");
  const key = newKey();
  await api.call(r.method, r.path, { body: r.body, key });
  await api.call(r.method, r.path, { body: r.body, key });
  assert.equal(seen[0].url, "/api/v2/machines/w1/computer-use-check");
  assert.equal(seen[0].init.method, "POST");
  assert.equal(seen[0].init.body, "{}");
  assert.equal(seen[0].init.headers["idempotency-key"], key);
  assert.equal(seen[1].init.headers["idempotency-key"], key);
});
