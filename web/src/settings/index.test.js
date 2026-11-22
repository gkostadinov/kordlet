import { test } from "node:test";
import assert from "node:assert/strict";

import { grantState, grantText, sortGrants, usesText, windowText } from "./index.js";

const grant = {
  id: "grant-1",
  tier_ceiling: "T2",
  effect_types: ["vm.start", "vm.stop"],
  targets: ["vm:lab/1"],
  rate: 3,
  window_s: 3600,
  expires_at: "2026-12-01T00:00:00Z",
  revoked: false,
  active: true,
  uses: 2,
};

test("a grant says what it allows, where and how often", () => {
  assert.equal(grantText(grant), "vm.start, vm.stop on vm:lab/1 up to T2, at most 3 per hour");
  assert.equal(grantText({ ...grant, rate: 0 }), "vm.start, vm.stop on vm:lab/1 up to T2");
  assert.equal(windowText(86400 * 2), "2 days");
  assert.equal(windowText(90), "90 seconds");
});

test("its state and uses are said in words", () => {
  assert.equal(grantState(grant), "Active");
  assert.equal(grantState({ ...grant, active: false }), "Expired");
  assert.equal(grantState({ ...grant, revoked: true, active: false }), "Revoked");
  assert.equal(usesText(grant), "Used 2 times · valid until 2026-12-01T00:00:00Z");
  assert.equal(usesText({ ...grant, uses: 0, revoked: true }), "Never used · was valid until 2026-12-01T00:00:00Z");
});

test("active grants come first", () => {
  const old = { ...grant, id: "grant-2", active: false, expires_at: "2026-12-05T00:00:00Z" };
  assert.deepEqual(sortGrants([old, grant]).map((g) => g.id), ["grant-1", "grant-2"]);
});
