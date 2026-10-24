import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { ApiClient } from "../src/lib/api.ts";
import { acceptDraftMutation, beginDraftMutation, draftEdits, draftEditsVersion, draftMessageRevision, DraftRequests, editDraftMessage, failDraftMutation, observeBrainstorm, subscribeDraftEdits } from "../src/lib/brainstorm.ts";
import { brainstormActivity, brainstormSystemNotice, isBrainstormSystemMessage } from "../src/lib/brainstormActivity.ts";

const draft = { id: "draft-one", brain_harness: "claude", revision: 2, status: "needs_answers", messages: [], questions: [], answers: {} };

test("sending is immediate, shared across navigation and excludes a second mutation", () => {
  const scope = {}; const notifications = [];
  const off = subscribeDraftEdits(scope, draft.id, () => notifications.push(draftEditsVersion(scope, draft.id)));
  const body = { action: "message", revision: 2, value: { text: "Keep my reply", answers: { platform: "ios" } } };
  assert.deepEqual(beginDraftMutation(scope, draft.id, body), body);
  assert.equal(brainstormActivity(draft, draftEdits(scope, draft.id)).state, "sending");
  assert.equal(beginDraftMutation(scope, draft.id, { action: "commit", revision: 2 }), null);
  off(); // Unmounting the route does not clear the request or send state.
  assert.equal(draftEdits(scope, draft.id).sending, true);
  assert.equal(brainstormActivity(draft, draftEdits(scope, draft.id)).title, "Sending your reply…");
  assert.deepEqual(notifications, [1]);
  assert.equal(draftEdits({}, draft.id).sending, undefined);
});

test("pending assistant state follows queued, worker start and real retry metadata", () => {
  const thinking = { ...draft, status: "thinking" };
  assert.equal(brainstormActivity(thinking).state, "queued");
  assert.equal(brainstormActivity({ ...thinking, active_job: { status: "running", attempt: 1 } }).state, "starting");
  assert.equal(brainstormActivity({ ...thinking, active_job: { status: "running", started_at: "lease-time" } }).state, "starting");
  const running = brainstormActivity({ ...thinking, active_job: { status: "running", provider_started_at: "2026-10-24T10:00:00Z", attempt: 1, max_attempts: 3, worker_id: "macbook-worker" } });
  assert.equal(running.state, "working"); assert.match(running.detail, /Attempt 1 of 3/); assert.match(running.detail, /macbook-worker/);
  const retry = brainstormActivity({ ...thinking, active_job: { status: "queued", attempt: 1, max_attempts: 3, brainstorm_retry_reason: "structured_response_invalid" } });
  assert.equal(retry.state, "retrying"); assert.equal(retry.title, "Retrying this round");
  assert.equal(brainstormActivity({ ...draft, status: "ready" }), null);
});

test("accepted reply stays visibly queued until polling catches up, then terminal success clears it", () => {
  const scope = {}, id = draft.id;
  const local = draftEdits(scope, id); local.message = { revision: 2, text: "Answer", answers: { kind: "native" } };
  beginDraftMutation(scope, id, { action: "message", revision: 2, value: local.message });
  acceptDraftMutation(scope, id, "message", 3);
  assert.equal(local.sending, false); assert.equal(local.message, undefined); assert.equal(local.request, undefined);
  assert.equal(brainstormActivity(draft, local).title, "Reply queued");
  assert.equal(brainstormActivity({ ...draft, revision: 4, status: "ready" }, local), null);
});

test("poll failures keep the latest known queued or working state without inventing a failed round", () => {
  const thinking = { ...draft, status: "thinking", active_job: { status: "running", provider_started_at: "observed" } };
  const state = brainstormActivity(thinking, {}, true);
  assert.equal(state.state, "working"); assert.equal(state.connectionInterrupted, true);
  assert.equal(brainstormActivity(draft, {}, true), null);
});

test("navigation retains observed draft and server progress without rewinding from an older receipt", () => {
  const scope = {}, id = draft.id;
  const observed = { ...draft, revision: 6, status: "thinking", active_job: { status: "queued", brainstorm_retry_reason: "network" } };
  observeBrainstorm(scope, id, observed);
  const local = draftEdits(scope, id);
  assert.equal(local.observedDraft, observed);
  assert.equal(brainstormActivity(local.observedDraft, local, true).state, "retrying");
  observeBrainstorm(scope, id, { ...draft, revision: 5, status: "ready" });
  observeBrainstorm(scope, id, { ...draft, id: "unrelated", revision: 8, status: "ready" });
  assert.equal(local.observedDraft, observed);
  assert.equal(draftEdits({}, id).observedDraft, undefined);
});

test("lost reply acknowledgement keeps text, answers, exact revision and UUID through navigation", async () => {
  const registry = new DraftRequests(), scope = {}, id = draft.id; let keys = 0, calls = 0;
  const local = draftEdits(scope, id); local.message = { revision: 2, text: "Keep the answer", answers: { target: ["ios"] } };
  const request = beginDraftMutation(scope, id, { action: "message", revision: 2, value: local.message });
  const seen = [];
  const send = async key => { calls++; seen.push({ key, request: structuredClone(request) }); if (calls === 1) throw Error("503"); return { id, revision: 5 }; };
  await assert.rejects(registry.request(scope, "message", id, request, () => `key-${++keys}`, send));
  failDraftMutation(scope, id, "Connection interrupted", 503);
  assert.equal(brainstormActivity(draft, local).state, "unconfirmed");
  assert.equal(local.message.text, "Keep the answer"); assert.deepEqual(local.message.answers, { target: ["ios"] });
  assert.equal(calls, 1); // Poll/navigation are reads, never automatic resubmission.
  const retry = beginDraftMutation(scope, id, { action: "retry", revision: 5 });
  assert.deepEqual(retry, request); assert.equal(retry.action, "message");
  await registry.request(scope, retry.action, id, retry, () => `key-${++keys}`, send);
  acceptDraftMutation(scope, id, retry.action, 5);
  assert.deepEqual(seen[0], seen[1]); assert.equal(keys, 1);
});

test("authoritative conflicts preserve edits but do not masquerade as uncertain network delivery", () => {
  const scope = {}, local = draftEdits(scope, draft.id);
  local.message = { revision: 2, text: "Kept on conflict", answers: { q: "answer" } };
  beginDraftMutation(scope, draft.id, { action: "message", revision: 2, value: local.message });
  failDraftMutation(scope, draft.id, "Revision changed", 409);
  assert.equal(local.sending, false); assert.equal(local.request, undefined); assert.equal(local.conflict, true);
  assert.equal(local.message.text, "Kept on conflict"); assert.equal(local.message.revision, 2);
  assert.equal(brainstormActivity(draft, local), null);
});

test("a next message typed during work survives polling/navigation and uses the latest revision only when explicitly sent", () => {
  const scope = {}, id = draft.id;
  editDraftMessage(scope, id, 3, "My next clarification", { platform: "ios" }, true);
  observeBrainstorm(scope, id, { ...draft, revision: 3, status: "thinking" });
  const local = draftEdits(scope, id);
  observeBrainstorm(scope, id, { ...draft, revision: 4, status: "ready" });
  assert.equal(local.message.text, "My next clarification");
  assert.equal(local.request, undefined); // Neither a poll nor typing starts a round.
  assert.equal(draftMessageRevision(local, 4), 4);
  assert.equal(draftEdits(scope, id).message.text, "My next clarification");
  const request = beginDraftMutation(scope, id, { action: "message", revision: draftMessageRevision(local, 4), value: { text: local.message.text, answers: local.message.answers } });
  assert.equal(request.revision, 4);
});

test("an old unknown reply acknowledgement cannot clear the newly typed next message", () => {
  const scope = {}, id = draft.id;
  editDraftMessage(scope, id, 2, "Original sent answer", { q: "original" });
  const original = beginDraftMutation(scope, id, { action: "message", revision: 2, value: { text: "Original sent answer", answers: { q: "original" } } });
  failDraftMutation(scope, id, "503", 503);
  editDraftMessage(scope, id, 5, "Next message while the old receipt is unknown", { q: "original" }, true);
  const retry = beginDraftMutation(scope, id, { action: "message", revision: 5, value: { text: "This must not replace the original", answers: {} } });
  assert.deepEqual(retry, original);
  acceptDraftMutation(scope, id, "message", 3);
  const local = draftEdits(scope, id);
  assert.equal(local.request, undefined); assert.equal(local.message.text, "Next message while the old receipt is unknown");
  assert.equal(draftMessageRevision(local, 6), 6);
  assert.deepEqual(local.message.answers, { q: "original" });
});

test("failed and controller messages are system notices, including legacy provider parse errors", () => {
  const message = { role: "assistant", status: "failed", text: "parse failure: " + "x".repeat(2000) };
  assert.equal(isBrainstormSystemMessage(message), true);
  assert.deepEqual(brainstormSystemNotice(message), { title: "The reply couldn’t be completed", detail: message.text.slice(0, 1000) });
  assert.equal(isBrainstormSystemMessage({ role: "system", source: "controller", text: "Please retry" }), true);
  assert.equal(isBrainstormSystemMessage({ role: "assistant", source: "controller", text: "Round status" }), true);
  assert.equal(isBrainstormSystemMessage({ role: "user", text: "The previous parse failure happened" }), false);
  assert.equal(isBrainstormSystemMessage({ role: "assistant", text: "Here is the plan", status: "answered" }), false);
});

test("Retry round is revision-bound, has no fake human text, and reuses unknown request identity", async () => {
  const calls = []; let fails = true;
  const api = new ApiClient({ url: "https://fixture.example", token: "fixture-disposable-token-12345" }, async (url, options) => {
    calls.push({ path: new URL(url).pathname, body: JSON.parse(options.body) });
    if (fails) { fails = false; return new Response(JSON.stringify({ error: "Temporary interruption" }), { status: 503 }); }
    return new Response(JSON.stringify({ ...draft, revision: 4, status: "thinking" }));
  });
  const registry = new DraftRequests(); let keys = 0;
  const request = beginDraftMutation(api, "draft/one", { action: "retry", revision: 3 });
  const send = key => api.retryBrainstorm("draft/one", request.revision, key);
  await assert.rejects(registry.request(api, "retry", "draft/one", request, () => `key-${++keys}`, send));
  failDraftMutation(api, "draft/one", "Temporary interruption", 503);
  const retried = beginDraftMutation(api, "draft/one", { action: "retry", revision: 8 });
  assert.deepEqual(retried, request);
  await registry.request(api, "retry", "draft/one", retried, () => `key-${++keys}`, send);
  assert.deepEqual(calls, [
    { path: "/api/v1/brainstorms/draft%2Fone/retry", body: { revision: 3, idempotency_key: "key-1" } },
    { path: "/api/v1/brainstorms/draft%2Fone/retry", body: { revision: 3, idempotency_key: "key-1" } },
  ]);
  assert.equal(keys, 1);
});

test("native reply UI keeps status in-thread, system details collapsed, and retry capability authoritative", () => {
  const read = path => fs.readFileSync(new URL(path, import.meta.url), "utf8");
  const screen = read("../src/app/brainstorm/[id].tsx"), status = read("../src/components/BrainstormActivity.tsx");
  assert.equal((screen.match(/<BrainstormReplyActivity/g) ?? []).length, 1);
  assert.match(screen, /<BrainstormReplyActivity activity=\{activity\} compact/);
  assert.match(screen, /section="composer"/); assert.match(screen, /section="questions"/);
  assert.match(screen, /draft.retry\?\.available === true/); assert.match(screen, /mutate\("retry"\)/);
  const feed = read("../src/components/ConversationFeed.tsx");
  assert.match(feed, /KeyboardAvoidingView/); assert.match(feed, /edges=\{\["bottom"\]\}/); assert.match(feed, /keyboardShouldPersistTaps="handled"/);
  assert.match(status, /accessibilityLiveRegion="polite"/); assert.match(status, /useState\(false\)/);
  assert.doesNotMatch(status, /Markdown|Animated|setInterval|ActivityIndicator/);
});
