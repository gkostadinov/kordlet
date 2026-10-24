import test from "node:test";
import assert from "node:assert/strict";
import { conversationMessages, followupState, providerAvailabilityReason } from "../src/lib/conversation.ts";

test("a queued question never claims an agent is already reading it", () => {
  const state = followupState({ stage: "answer", status: "queued", harness: "codex" });
  assert.match(state.title, /waiting for a worker/);
  assert.match(state.detail, /Codex/);
  assert.doesNotMatch(state.detail, /is reading/);
  assert.match(followupState({ stage: "answer", status: "running", harness: "claude", worker_id: "mac-worker" }).detail, /Claude on mac-worker/);
});
test("failed, lost and blocked answers remain visible without changing the run status", () => {
  for (const status of ["failed", "lost", "blocked", "cancelled"]) {
    assert.equal(followupState({ stage: "answer", status, error: "Worker unavailable" }).error, true);
  }
  assert.equal(followupState({ stage: "implement", status: "failed" }), null);
  assert.equal(followupState({ stage: "answer", status: "succeeded" }), null);
});
test("a completed job answer is visible when message replication lags, without duplication", () => {
  const result = { summary: "Verified on both machines." };
  const run = { messages: [], jobs: [{ id: "a", stage: "answer", status: "succeeded", result }] };
  assert.equal(conversationMessages(run)[0].text, result.summary);
  run.messages = [{ role: "assistant", text: result.summary }];
  assert.equal(conversationMessages(run).length, 1);
});
test("provider login requests identify the account and machine", () => {
  const reason = providerAvailabilityReason("claude", "mac-worker", "login_required");
  assert.match(reason, /Claude needs sign-in on mac-worker/);
  assert.match(reason, /Kordlet connection is separate/);
});
test("server dispatch explanations take precedence over generic waiting copy", () => {
  const state = followupState({ stage: "answer", status: "queued", dispatch: { status:"waiting", reason:"controller_paused", message:"Follow-up dispatch is paused by the operator.", eligible_workers:[] } });
  assert.equal(state.detail, "Follow-up dispatch is paused by the operator.");
});
