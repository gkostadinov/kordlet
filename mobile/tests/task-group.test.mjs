import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { ApiClient } from "../src/lib/api.ts";
import { createdTaskLabel, taskGroupSummary } from "../src/lib/taskGroup.ts";
import { brainstormActivity, brainstormMessageLabel, isBrainstormSystemMessage } from "../src/lib/brainstormActivity.ts";
import { acceptDraftMutation, beginDraftMutation, draftEdits, DraftRequests, editDraftMessage, failDraftMutation } from "../src/lib/brainstorm.ts";

test("group completion counts actual task receipts and never invents success for a Done label alone", () => {
  const tasks = [{ id: "a", title: "Verified", lane: "done", status: "completed", completion: { action: "verify" } }, { id: "b", title: "Missing receipt", lane: "done", status: "completed" }, { id: "c", title: "Implementing", lane: "implement", status: "implementing", summary: "Worker is implementing" }];
  const summary = taskGroupSummary(tasks);
  assert.equal(summary.completed, 1); assert.equal(summary.total, 3); assert.equal(summary.primary.id, "c");
  assert.equal(createdTaskLabel(tasks[0]), "Verified only · not merged");
  assert.equal(createdTaskLabel({ ...tasks[0], completion: { action: "merge", target_branch: "release" } }), "Merged into release");
  assert.equal(createdTaskLabel({ ...tasks[0], publication: { status: "merged", target_branch: "release" } }), "Merged into release");
});

test("deleted, restored and dependency-waiting task states remain truthful in the parent conversation", () => {
  assert.equal(createdTaskLabel({ status: "waiting_dependencies" }), "Waiting for prerequisite");
  assert.equal(createdTaskLabel({ status: "running", deleted_at: "now" }), "Deleted");
  assert.equal(createdTaskLabel({ status: "completed", restore_paused: true }), "Restored · paused");
  assert.equal(createdTaskLabel({ status: "failed", recovery: { status: "queued" } }), "Recovery queued");
  assert.equal(createdTaskLabel({ status: "failed", ci_recovery: { status: "waiting" } }), "CI repair waiting");
  const tasks = [{ id: "a", status: "idle", deleted_at: "now" }, { id: "b", status: "idle", restore_paused: true }, { id: "c", status: "unavailable" }];
  assert.equal(taskGroupSummary(tasks).primary, null);
  const progress = taskGroupSummary([{ status: "failed" }, { status: "blocked" }, { status: "waiting_dependencies" }, { status: "failed", recovery: { status: "queued" } }, { status: "blocked", dependency_blocked_reason: "Waiting for the prerequisite" }]);
  assert.equal(progress.attention, 2); assert.equal(progress.waiting, 1);
});

test("committed group questions expose observed answer progress without claiming another planning or execution round", () => {
  const draft = { status: "committed", revision: 9, brain_harness: "claude", committed_followup: { available: false, active: true }, active_job: { status: "queued", harness: "codex", attempt: 0 } };
  assert.equal(brainstormActivity(draft).state, "queued");
  const working = brainstormActivity({ ...draft, active_job: { ...draft.active_job, status: "running", provider_started_at: "actual" } });
  assert.equal(working.title, "Codex is working…"); assert.match(working.detail, /recorded task facts without tools or implementation/);
  assert.equal(brainstormActivity({ ...draft, active_job: undefined, committed_followup: { available: true, mode: "question", read_only: true } }), null);
});

test("recorded fallback facts remain visible even when the provider job was blocked, with actual harness attribution elsewhere", () => {
  const message = { role: "assistant", source: "controller_evidence", status: "blocked", text: "No agent is available. Recorded task facts follow." };
  assert.equal(isBrainstormSystemMessage(message), false);
  assert.equal(brainstormMessageLabel(message, "claude"), "Recorded evidence");
  assert.equal(brainstormMessageLabel({ role: "assistant", source: "agent_evidence", harness: "codex" }, "claude"), "Codex");
});

test("committed questions keep their exact read-only POST and idempotency through an unknown response and newer revision", async () => {
  const calls = []; let failed = true;
  const api = new ApiClient({ url: "https://fixture.example", token: "disposable-fixture-token-12345" }, async (url, options) => {
    calls.push({ path: new URL(url).pathname, body: JSON.parse(options.body) });
    if (failed) { failed = false; return new Response("{}", { status: 503 }); }
    return new Response(JSON.stringify({ id: "draft", status: "committed", revision: 10 }));
  });
  const requests = new DraftRequests(); let keys = 0;
  editDraftMessage(api, "draft", 9, "How are all seven tasks doing?", {});
  const original = beginDraftMutation(api, "draft", { action: "message", revision: 9, value: { text: "How are all seven tasks doing?", answers: {} } });
  const send = key => api.answerBrainstorm("draft", { ...original.value, revision: original.revision }, key);
  await assert.rejects(requests.request(api, "message", "draft", original, () => `key-${++keys}`, send));
  failDraftMutation(api, "draft", "503", 503);
  const retry = beginDraftMutation(api, "draft", { action: "message", revision: 11, value: { text: "A different draft", answers: {} } });
  assert.deepEqual(retry, original);
  await requests.request(api, "message", "draft", retry, () => `key-${++keys}`, send);
  acceptDraftMutation(api, "draft", "message", 10);
  assert.equal(draftEdits(api, "draft").message, undefined);
  assert.deepEqual(calls[0], calls[1]); assert.equal(keys, 1);
  assert.deepEqual(calls[0].body, { text: "How are all seven tasks doing?", answers: {}, revision: 9, idempotency_key: "key-1" });
  assert.equal(calls[0].path, "/api/v1/brainstorms/draft/messages");
});

test("approved plan and task progress are immutable context before new replies; group Ask cannot reopen approval controls", () => {
  const screen = fs.readFileSync(new URL("../src/app/brainstorm/[id].tsx", import.meta.url), "utf8");
  assert.ok(screen.indexOf("<TaskGroupProgress") < screen.indexOf("draft.messages.slice"));
  assert.match(screen, /draft.status !== "committed" && !!draft.questions.length/);
  assert.match(screen, /questionOnly=\{draft.status === "committed"\}/);
  assert.match(screen, /draft.committed_followup\?\.available !== true/);
  assert.match(screen, /initial=\{draft.plan\}/);
  assert.match(screen, /visible=\{editing && !!draft && draft.status !== "committed"\}/);
  assert.doesNotMatch(fs.readFileSync(new URL("../src/components/TaskGroupProgress.tsx", import.meta.url), "utf8"), /api\.|mutate\(|fetch\(/);
});
