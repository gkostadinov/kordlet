import test from "node:test";
import assert from "node:assert/strict";
import { createClient, newKey } from "../../web/core/protocol.js";
import { computerUseView, machinesById, newCheckKeys, requestCheck } from "../src/screens/machines/computerUse.ts";

const NOW = 1_800_000_000;
const node = { id: "w1", machine: "studio", harnesses: ["codex", "claude"] };
const machine = (o = {}) => ({
  id: "w1", machine: "studio", status: "active",
  computer_use: {
    codex: { level: "desktop", reason: null, verified_at: NOW - 600, checked_at: NOW - 300 },
    claude: { level: "none", reason: "Chrome extension not connected", verified_at: null, checked_at: null },
  },
  computer_use_check: { requested_at: null, pending: false },
  ...o,
});
const line = (v, h) => v.lines.find((l) => l.harness === h);

test("the Machines tab shows Desktop, Browser only and Not available with the reason and the last check", () => {
  const v = computerUseView(node, machine({
    computer_use: {
      codex: { level: "desktop", reason: null, checked_at: NOW - 30 },
      claude: { level: "browser", reason: null, checked_at: NOW - 7200 },
    },
  }), false, NOW);
  assert.deepEqual([line(v, "codex").label, line(v, "codex").reason, line(v, "codex").checked], ["Desktop", null, "Checked just now"]);
  assert.deepEqual([line(v, "claude").label, line(v, "claude").reason, line(v, "claude").checked], ["Browser only", null, "Checked 2 h ago"]);
  const n = computerUseView(node, machine(), false, NOW);
  assert.deepEqual([line(n, "claude").label, line(n, "claude").reason, line(n, "claude").checked], ["Not available", "Chrome extension not connected", "Not checked yet"]);
});

test("a malformed entry, or a machine the list does not hold, reads as Not available", () => {
  const bad = computerUseView(node, machine({ computer_use: { codex: "desktop", claude: { level: "full" } } }), false, NOW);
  for (const h of ["codex", "claude"]) assert.deepEqual([line(bad, h).label, line(bad, h).reason], ["Not available", "Not checked yet"]);
  const absent = computerUseView(node, undefined, false, NOW);
  assert.deepEqual(absent.lines.map((l) => l.label), ["Not available", "Not available"]);
  assert.deepEqual([...machinesById({ items: [machine(), null, { id: 3 }] }).keys()], ["w1"]);
  assert.equal(machinesById(null).size, 0);
});

test("Check again is offered only from the owner's list, names the machine and locks while pending or sending", () => {
  assert.equal(computerUseView(node, undefined, false, NOW).check, null, "no list, no control");
  assert.equal(computerUseView(node, machine({ status: "pending" }), false, NOW).check, null);
  const c = computerUseView(node, machine(), false, NOW).check;
  assert.deepEqual(c, { label: "Check again", accessibilityLabel: "Check computer use again on studio", disabled: false });
  assert.deepEqual(computerUseView(node, machine(), true, NOW).check, { ...c, label: "Check requested", disabled: true });
  const p = computerUseView(node, machine({ computer_use_check: { pending: true, requested_at: NOW } }), false, NOW).check;
  assert.deepEqual([p.label, p.disabled], ["Check requested", true]);
});

test("a failed refresh withdraws Check again and retained reports until a fresh owner's list succeeds", () => {
  // useResource intentionally retains data after a failed poll. Retained success cannot preserve authority.
  const retained = { items: [machine()] };
  const view = (error) => computerUseView(node, machinesById(retained, error).get(node.id), false, NOW);
  assert.equal(view(null).check.label, "Check again");
  for (const error of ["Only the owner can do this", "The controller is unreachable"]) {
    const failed = view(error);
    assert.equal(failed.check, null);
    assert.ok(failed.lines.every((row) => row.level === "none"));
  }
  assert.equal(view(null).check.label, "Check again", "a later successful poll restores the control");
});

test("a check is a POST of {} with an Idempotency-Key that a retry after a failure keeps", async () => {
  const seen = [];
  let fail = true;
  const api = createClient({
    fetch: async (url, init) => {
      seen.push({ url, init });
      return fail
        ? new Response(JSON.stringify({ error: { code: "forbidden", message: "Only the owner can do this" } }), { status: 403 })
        : new Response(JSON.stringify({ ok: true, worker_id: "w1", rev: 4, requested_at: NOW }), { status: 200 });
    },
  });
  const keys = newCheckKeys();
  await assert.rejects(requestCheck(api, "w1", keys, newKey), /Only the owner/);
  fail = false;
  assert.deepEqual(await requestCheck(api, "w1", keys, newKey), { ok: true, worker_id: "w1", rev: 4, requested_at: NOW });
  assert.equal(seen.length, 2);
  for (const { url, init } of seen) {
    assert.equal(url, "/api/v2/machines/w1/computer-use-check");
    assert.equal(init.method, "POST");
    assert.equal(init.body, "{}");
  }
  assert.equal(seen[0].init.headers["idempotency-key"], seen[1].init.headers["idempotency-key"]);
  assert.equal(keys.size, 0, "a confirmed check spends its key");
  await requestCheck(api, "w1", keys, newKey);
  assert.notEqual(seen[2].init.headers["idempotency-key"], seen[0].init.headers["idempotency-key"]);
});
