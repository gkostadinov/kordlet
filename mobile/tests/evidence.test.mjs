import test from "node:test";
import assert from "node:assert/strict";
import { firstAgentEvidence, quickDraft } from "../src/lib/evidence.ts";
test("one prompt starts autopilot without pinning all swarm tasks to a default harness", () => {
  const draft = quickDraft(
    " Build the release checklist\nInclude exact acceptance checks. ",
    "preview",
  );
  assert.equal(draft.title, "Build the release checklist");
  assert.equal(draft.autopilot, true);
  assert.ok(!("assignee" in draft));
  assert.equal(draft.target_branch, "preview");
});
test("unset defaults stay absent so the controller can resolve project policy", () => {
  assert.ok(!("target_branch" in quickDraft("Build it")));
  assert.equal(quickDraft("Build it", null).target_branch, null);
  assert.throws(() => quickDraft("  "));
});
test("first-agent timing requires a real action receipt and never uses lease assignment", () => {
  const created = "2026-10-24T01:00:00Z";
  assert.equal(firstAgentEvidence(created, undefined), null);
  assert.equal(firstAgentEvidence(created, null), null);
  const actual = firstAgentEvidence(created, "2026-10-24T01:00:03.250Z");
  assert.equal(actual.elapsed_seconds, 3.25);
  assert.equal(firstAgentEvidence("invalid", created).elapsed_seconds, null);
});
