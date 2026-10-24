import test from "node:test";
import assert from "node:assert/strict";
import { activityLabel, completionLabel, externalProvider } from "../src/lib/board.ts";

test("current stage receipts distinguish dispatch from real execution", () => {
  const card = { status: "reviewing", first_action_at: "2026-10-24T01:00:00Z" };
  assert.equal(activityLabel(card), "Waiting for worker");
  assert.equal(activityLabel({ ...card, current_stage_dispatched_at: "2026-10-24T01:02:00Z" }), "Starting agent");
  assert.equal(activityLabel({ ...card, current_stage_started_at: "2026-10-24T01:02:01Z" }), "Processing");
  assert.equal(activityLabel({ status: "deploying" }), "Waiting for worker");
  assert.equal(activityLabel({ status: "planned" }), undefined);
});

test("Done describes the server's recorded completion action", () => {
  for (const [action, label] of [["verify", "Verified"], ["merge", "Merged"], ["deploy", "Deployed"]]) {
    assert.equal(completionLabel({ lane: "done", completion: { action } }), label);
    assert.equal(completionLabel({ lane: "review", completion: { action } }), undefined);
  }
  assert.equal(completionLabel({ lane: "done" }), "Complete");
});
test("external reports never borrow Kordlet verification or worker-start claims", () => {
  assert.equal(completionLabel({ lane:"done", managed_externally:true, completion:{action:"externally_reported",verified:false} }), "Reported complete · unverified");
  assert.equal(completionLabel({ lane:"done", managed_externally:true }), "Reported complete · unverified");
  assert.equal(activityLabel({ managed_externally:true, external_status:"active", status:"implementing" }), "Reported active");
  assert.equal(activityLabel({ managed_externally:true, external_status:"queued", status:"idle" }), "Reported queued");
});
test("unknown external tools do not silently become Codex", () => {
  assert.equal(externalProvider({ assignee:{}, origin:{tool:"external-tool"} }), "external-tool");
  assert.equal(externalProvider({ assignee:{} }), "Agent not reported");
  assert.equal(externalProvider({ assignee:{harness:"codex"}, origin:{tool:"codex-subagent"} }), "Codex");
});
