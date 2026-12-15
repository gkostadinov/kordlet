import test from "node:test";
import assert from "node:assert/strict";
import { authHeaders, createLive, streamWanted, usableBase } from "../src/stream/client.ts";
import { approvalPageUrl, approveAction, declineAllowed } from "../src/screens/approvals/policy.ts";
import { pushTarget, pushTitle } from "../src/push/payload.ts";

test("the stream runs only in the foreground and the token never goes in a URL", () => {
  assert.equal(streamWanted("active"), true);
  for (const s of ["background", "inactive", "unknown", "extension"]) assert.equal(streamWanted(s), false);
  assert.deepEqual(authHeaders({ url: "https://k.example", token: "t-123" }), { authorization: "Bearer t-123" });
  assert.equal(usableBase("https://k.example/"), "https://k.example");
  assert.equal(usableBase("http://localhost:8787"), "http://localhost:8787");
  for (const bad of ["http://k.example", "https://u:p@k.example", "https://k.example/?t=1", "ftp://k.example", "nope"]) {
    assert.equal(usableBase(bad), null, bad);
  }
});

test("the board loads once and then follows patches; the background stops the stream", async () => {
  const calls = [];
  let streams = 0;
  const card = (rev, lane) => ({ id: "c1", project: "demo", title: "T", lane, revision: rev, created_at: "a", updated_at: String(rev) });
  const fetchImpl = async (url, init) => {
    calls.push(url);
    assert.equal(init.headers.authorization, "Bearer tok-1");
    if (url.includes("/api/v2/cards")) {
      return new Response(JSON.stringify({ items: [card(1, "plan")], next: null, seq: 5 }), { status: 200 });
    }
    streams++;
    assert.equal(init.headers["last-event-id"], "5", "the stream follows from the sequence the board was read at");
    const body = new ReadableStream({
      start(c) {
        c.enqueue(new TextEncoder().encode(`id: 6\nevent: card.patched\ndata: ${JSON.stringify(card(2, "implement"))}\n\n`));
        c.close();
      },
    });
    return new Response(body, { status: 200 });
  };
  const live = createLive({ url: "https://k.example", token: "tok-1" }, fetchImpl);
  await live.setAppState("active");
  await new Promise((r) => setTimeout(r, 50));
  assert.equal(live.store.cards.get("c1").lane, "implement", "the patch moved the card");
  await live.setAppState("background");
  live.stop();
  assert.equal(calls.filter((u) => u.includes("/api/v2/cards")).length, 1, "the board was read once");
  assert.ok(streams >= 1);
});

test("approving takes what its tier demands on a phone", () => {
  const base = "https://k.example";
  assert.deepEqual(approveAction("T1", false, base, "a1"), { kind: "tap" });
  assert.deepEqual(approveAction("T2", true, base, "a1"), { kind: "tap" });
  assert.equal(approveAction("T2", false, base, "a1").kind, "unlock", "tier 2 needs the device unlocked");
  assert.deepEqual(approveAction("T3", true, base, "ap-1/x"), { kind: "sheet", url: approvalPageUrl(base, "ap-1/x") });
  assert.equal(approvalPageUrl("http://evil.example", "a1"), null, "the sheet opens only an HTTPS controller");
  assert.equal(approveAction("T3", true, "http://evil.example", "a1").kind, "human");
  assert.equal(approvalPageUrl(base + "/", "ap 1"), "https://k.example/app/approve.html?id=ap%201&channel=mobile");
  assert.equal(approveAction("T4", true, base, "a1").kind, "human");
  assert.equal(declineAllowed(false), false);
});

test("a push payload names only what changed, and the title never carries its text", () => {
  assert.deepEqual(pushTarget({ kind: "approval", id: "ap-1" }), { screen: "approval", id: "ap-1" });
  assert.deepEqual(pushTarget({ kind: "stop", id: "card-1" }), { screen: "card", id: "card-1" });
  assert.deepEqual(pushTarget({ kind: "approval", id: "../x" }), { screen: "inbox" });
  assert.deepEqual(pushTarget({ kind: "card", id: "javascript:x" }), { screen: "inbox" });
  assert.deepEqual(pushTarget("garbage"), { screen: "inbox" });
  assert.equal(pushTitle({ kind: "approval", id: "ap-1", text: "secret plan" }), "An approval is waiting for you");
});

test("the kinds the controller pushes open their own screen", () => {
  // `expo_message` in crates/kordlet-api/src/v2/push_native.rs: a blocked run and a waiting approval.
  assert.deepEqual(pushTarget({ kind: "run", id: "run-7" }), { screen: "run", id: "run-7" });
  assert.deepEqual(pushTarget({ kind: "approval", id: "ap-9" }), { screen: "approval", id: "ap-9" });
  assert.equal(pushTitle({ kind: "run", id: "run-7" }), "A run needs you", "the controller's BLOCKED_TITLE");
  assert.deepEqual(pushTarget({ kind: "run", id: "run/7" }), { screen: "inbox" });
  // The sentinel's page has no kind.
  assert.deepEqual(pushTarget({ id: "controller" }), { screen: "inbox" });
  // Nor has the daily digest (`kordlet_controller::push::digest_id`): it opens the inbox, whose top lists its stops.
  assert.deepEqual(pushTarget({ id: "digest-2026-11-21" }), { screen: "inbox" });
  assert.equal(pushTitle({ id: "digest-2026-11-21" }), "Kordlet needs you");
});

test("a stream wanted no longer never follows, a failed load retries, and stop ends everything", async () => {
  let pages = 0;
  let streams = 0;
  let fail = true;
  const fetchImpl = async (url) => {
    if (url.includes("/api/v2/cards")) {
      pages++;
      if (fail) throw new Error("offline");
      return new Response(JSON.stringify({ items: [], next: null, seq: 1 }), { status: 200 });
    }
    streams++;
    return new Response(new ReadableStream({ start() {} }), { status: 200 });
  };
  const live = createLive({ url: "https://k.example", token: "t" }, fetchImpl, 20);
  await live.setAppState("active");
  assert.equal(streams, 0, "no stream before a board was loaded");
  fail = false;
  await new Promise((r) => setTimeout(r, 60));
  assert.ok(pages >= 2, "a failed load was retried while active");
  assert.equal(streams, 1, "and then it follows");
  await live.setAppState("background");
  await live.setAppState("active");
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(pages, 2, "coming back follows from the last sequence without reloading");
  live.stop();
  await live.setAppState("active");
  assert.equal(streams, 2, "after stop nothing starts");

  // Going to the background while the first load is in flight leaves no stream behind.
  let release;
  const gate = new Promise((r) => (release = r));
  let late = 0;
  const slow = createLive({ url: "https://k.example", token: "t" }, async (url) => {
    if (url.includes("/api/v2/cards")) {
      await gate;
      return new Response(JSON.stringify({ items: [], next: null, seq: 1 }), { status: 200 });
    }
    late++;
    return new Response(new ReadableStream({ start() {} }), { status: 200 });
  });
  const first = slow.setAppState("active");
  await slow.setAppState("background");
  release();
  await first;
  assert.equal(late, 0, "a load that finished in the background starts no stream");
  slow.stop();
});

import { actionKey, buttonLabel, inboxItems } from "../src/screens/inbox/model.ts";

test("acting again on a run that blocked again is a new request; the same occurrence is the same one", () => {
  const blocked = (since, attempt = 1) => ({ stops: [{ run_id: "r2", job_id: "j2", attempt, since, task: "Fix login" }] });
  const [first] = inboxItems(blocked("2026-11-14T10:00:00Z"), null, true, "https://k.example");
  const [same] = inboxItems(blocked("2026-11-14T10:00:00Z"), null, true, "https://k.example");
  const [again] = inboxItems(blocked("2026-11-14T11:00:00Z", 2), null, true, "https://k.example");
  assert.equal(actionKey(first), actionKey(same), "a tap sent again is the same request");
  assert.notEqual(actionKey(first), actionKey(again), "the run blocked again: a new retry");
  assert.notEqual(actionKey(first), actionKey(first, true), "act and decline differ");
  const stop = (id) => inboxItems({ owner_stops: [{ id, run_id: "r1", primary: { id: "retry", label: "Run again" } }] }, null, true, "x")[0];
  assert.notEqual(actionKey(stop("w1")), actionKey(stop("w2")), "each stop is its own occurrence");
  for (const key of [actionKey(first), actionKey(stop("w/1 ?")), actionKey({ ...first, id: "x".repeat(400) })]) {
    assert.match(key, /^[A-Za-z0-9._:-]{8,128}$/, key);
  }
});

test("the phone inbox lists each stop once and says what approving takes here", () => {
  const stops = {
    owner_stops: [{ id: "s1", run_id: "r1", headline: "Tests failed twice", because: "flaky", primary: { id: "retry", label: "Run again" } }],
    stops: [
      { run_id: "r1", job_id: "j1", task: "duplicate of s1" },
      { run_id: "r2", job_id: "j2", task: "Fix login", because: "blocked" },
      { run_id: "r3" },
    ],
  };
  const approvals = {
    approvals: [
      { id: "a2", tier: "T2", kind: "deploy.run", targets: ["env:staging"], subject: "Deploy" },
      { id: "a3", tier: "T3", kind: "host.reboot", targets: ["host:x"], subject: "Reboot" },
    ],
  };
  const locked = inboxItems(stops, approvals, false, "https://k.example");
  assert.deepEqual(locked.map((i) => i.id), ["stop-s1", "run-r2", "approval-a2", "approval-a3"]);
  assert.deepEqual(locked.map(buttonLabel), ["Run again", "Retry", "Unlock to approve", "Approve with a passkey"]);
  assert.equal(locked[2].title, "T2 deploy.run on env:staging", "the controller's facts lead; the subject is the why");
  assert.equal(buttonLabel(inboxItems(null, approvals, true, "https://k.example")[0]), "Approve");
  assert.deepEqual(inboxItems(null, null, true, "https://k.example"), []);
});

import { needsUnlock, preferenceItems } from "../src/screens/inbox/model.ts";

test("a rule the owner said waits in the inbox with its quote and a Confirm that only a tap on an unlocked phone sends", () => {
  const preferences = {
    items: [
      { id: "PR-0123456789ab", scope: "global", quote: "Never push to main without a review.", source: "message:m-41", status: "unconfirmed", at_us: 5 },
      { id: "PR-confirmed", scope: "global", quote: "Old rule", source: "message:m-1", status: "confirmed", at_us: 1 },
      { id: "PR-2", scope: "project:demo", quote: "Use pnpm here.", source: "message:m-42", status: "unconfirmed", at_us: 6 },
    ],
  };
  const approvals = { approvals: [{ id: "a2", tier: "T2", kind: "deploy.run", targets: ["env:staging"], subject: "Deploy" }] };
  const unlocked = inboxItems(null, approvals, true, "https://k.example", preferences);
  assert.deepEqual(unlocked.map((i) => i.id), ["approval-a2", "preference-PR-0123456789ab", "preference-PR-2"], "approvals first; confirmed rules are gone");
  const [, rule, project] = unlocked;
  assert.equal(rule.title, "“Never push to main without a review.”", "the quote is the title, in the owner's words");
  assert.equal(rule.why, "You said this. From one of your messages. Applies everywhere. Confirm to keep it as your rule.");
  assert.match(project.why, /Applies to project demo/);
  assert.doesNotMatch(rule.title + rule.why, /PR-|message:/, "no raw ids or locators as words");
  assert.equal(buttonLabel(rule), "Confirm");
  assert.equal(needsUnlock(rule), false);
  const locked = preferenceItems(preferences, false);
  assert.equal(buttonLabel(locked[0]), "Unlock to confirm");
  assert.equal(needsUnlock(locked[0]), true, "a locked phone cannot confirm");
  assert.deepEqual(preferenceItems(null, true), []);
  assert.deepEqual(preferenceItems({ items: [{ id: "PR-x", quote: " " }] }, true), [], "an empty quote is not offered");
});

test("confirming a rule again is the same request; the same rule offered again later is a new one", () => {
  const offer = (at_us) =>
    preferenceItems({ items: [{ id: "PR-1", scope: "global", quote: "Ask first.", source: "message:m", status: "unconfirmed", at_us }] }, true)[0];
  assert.equal(actionKey(offer(5)), actionKey(offer(5)));
  assert.notEqual(actionKey(offer(5)), actionKey(offer(9)));
  assert.match(actionKey(offer(5)), /^[A-Za-z0-9._:-]{8,128}$/);
});

test("the phone's confirm is a keyed POST to the preference", async () => {
  const calls = [];
  const live = createLive(
    { url: "https://k.example", token: "t" },
    async (url, init) => {
      calls.push({ url, init });
      return new Response(JSON.stringify({ status: "confirmed", fact_id: "F-1" }), { status: 200 });
    },
  );
  const [item] = preferenceItems({ items: [{ id: "PR-1", scope: "global", quote: "Ask first.", source: "message:m", status: "unconfirmed", at_us: 5 }] }, true);
  await live.api.confirmPreference(item.action.preferenceId, actionKey(item));
  assert.equal(calls[0].url, "https://k.example/api/v2/memory/preferences/PR-1/confirm");
  assert.equal(calls[0].init.method, "POST");
  assert.equal(calls[0].init.headers["idempotency-key"], actionKey(item));
  live.stop?.();
});

import { palette, schemeOf } from "../src/theme/index.ts";
import { tokens } from "../src/theme/tokens.ts";

test("both schemes come from the token source web and mobile share, with every colour the ui kit names", () => {
  const light = palette("light");
  const dark = palette("dark");
  for (const p of [light, dark]) {
    for (const [name, value] of Object.entries(p)) assert.match(value, /^#[0-9a-f]{6}$/i, name);
  }
  assert.equal(light.accent, tokens.color.light.accent);
  assert.equal(dark.paper, tokens.color.dark.bg);
  assert.notEqual(light.paper, dark.paper);
  assert.equal(schemeOf("dark"), "dark");
  assert.equal(schemeOf(null), "light");
});

import { answerOf, askPath, MAX_QUESTION } from "../src/screens/ask/model.ts";

test("a question is sent encoded and bounded, and an answer is read defensively", () => {
  assert.equal(askPath("  how is it going?  "), "/api/v2/ask?q=how%20is%20it%20going%3F");
  assert.equal(askPath("   "), null);
  assert.equal(askPath("x".repeat(MAX_QUESTION + 1)), null);
  assert.deepEqual(answerOf({ text: "**3** running", tier: "T0", deeper: { available: false, reason: "live state only" } }), {
    text: "**3** running",
    source: "Answered from live state (T0).",
    limit: "live state only",
  });
  assert.deepEqual(answerOf(null), { text: "", source: "Answered from live state (T0).", limit: null });
});

import { deliveryWords, lineOf, steerBody, TranscriptModel } from "../src/screens/live/model.ts";

test("the phone shows the web client's transcript model and steers within bounds", () => {
  const m = new TranscriptModel();
  m.applyPage([
    { id: "t1", kind: "tool", ts: 1, seq: 1, status: "running", tool: { name: "Bash", title: "npm test" } },
    { id: "e1", kind: "tool", ts: 2, seq: 2, status: "ok", files: [{ path: "a.rs" }], tool: { name: "Edit", title: "a.rs" } },
  ]);
  m.applyDelta("m1", "Working on it");
  const lines = m.ordered().map(lineOf);
  assert.deepEqual(lines.map((l) => l.label), ["Bash", "Edit", "Agent"]);
  assert.equal(lines[0].running, true);
  assert.equal(lines[1].text, "a.rs · 1 file");
  assert.equal(lines[2].running, true, "a message still growing from deltas shows as running");
  assert.deepEqual(steerBody("  use the cache  ", "interrupt"), { text: "use the cache", mode: "interrupt" });
  assert.ok("error" in steerBody("   ", "queue"));
  assert.ok("error" in steerBody("x".repeat(8001), "queue"));
  assert.equal(deliveryWords("queued", "interrupt"), "Interrupting…");
  assert.equal(deliveryWords("applied", "queue"), "Delivered");
});

test("the phone shows a shell call's command without the cd before it, under the agent's description", () => {
  const wt = "/Users/user/.config/kordlet/worker-state/worktrees/.warm/repo-x/cards/c-1";
  const command = `cd ${wt} && cargo test -p kordlet-exec`;
  const m = new TranscriptModel();
  m.applyPage([
    { id: "b1", kind: "tool", ts: 1, seq: 1, status: "ok", tool: { name: "Bash", title: command, input: JSON.stringify({ command, description: "Run the exec tests" }) } },
    { id: "b2", kind: "tool", ts: 2, seq: 2, status: "error", tool: { name: "shell", title: "(cd /tmp && rm -f x)", input: "[]" } },
    { id: "c1", kind: "command", ts: 3, seq: 3, status: "running", tool: { title: "cd crates && cargo fmt --check" } },
  ]);
  const [bash, codex, run] = m.ordered().map(lineOf);
  assert.deepEqual(bash, { id: "b1", label: "Bash", text: "Run the exec tests", code: "cargo test -p kordlet-exec", dir: "…/cards/c-1", running: false, tone: "muted" });
  assert.deepEqual(codex, { id: "b2", label: "shell", text: "", code: "(cd /tmp && rm -f x)", running: false, tone: "error" }, "a subshell is shown as it is");
  assert.deepEqual(run, { id: "c1", label: "Run", text: "", code: "cargo fmt --check", dir: "crates", running: true, tone: "muted" });
});

import { draftKey, loadDraft, MAX_DRAFT, saveDraft } from "../src/lib/drafts.ts";

test("a draft is kept per controller and place, bounded, and dropped when emptied", async () => {
  const map = new Map();
  const store = { get: async (k) => map.get(k) ?? null, set: async (k, v) => void map.set(k, v), remove: async (k) => void map.delete(k) };
  const key = draftKey("https://k.example:8443", "live/card 1");
  assert.match(key, /^[A-Za-z0-9._-]+$/);
  assert.notEqual(key, draftKey("https://other.example", "live/card 1"));
  await saveDraft(store, key, "use the cache");
  assert.equal(await loadDraft(store, key), "use the cache");
  await saveDraft(store, key, "x".repeat(MAX_DRAFT + 10));
  assert.equal((await loadDraft(store, key)).length, MAX_DRAFT);
  await saveDraft(store, key, "é".repeat(MAX_DRAFT));
  const wide = await loadDraft(store, key);
  assert.equal(new TextEncoder().encode(wide).length, MAX_DRAFT, "bounded in bytes, never mid-character");
  await saveDraft(store, key, "   ");
  assert.equal(map.has(key), false);
  const broken = { get: async () => { throw new Error("locked"); }, set: async () => { throw new Error("locked"); }, remove: async () => {} };
  await saveDraft(broken, key, "x");
  assert.equal(await loadDraft(broken, key), "", "a store that refuses never breaks typing");
});

import { registerDevice } from "../src/push/register.ts";

test("a phone with no connection is not told notifications are on", async () => {
  const r = await registerDevice(null, "ExponentPushToken[abc]");
  assert.equal(r.ok, false);
  assert.match(r.message, /not connected/);
});

test("the token goes to the controller once, and a refusal is shown as one", async () => {
  const calls = [];
  const ok = await registerDevice({ call: async (...a) => void calls.push(a) }, "ExponentPushToken[abc]");
  assert.deepEqual(calls, [["POST", "/api/v2/push/devices", { body: { token: "ExponentPushToken[abc]" } }]]);
  assert.equal(ok.ok, true);
  const refused = await registerDevice({ call: async () => { throw new Error("Not an Expo push token"); } }, "x");
  assert.equal(refused.ok, false);
  assert.match(refused.message, /did not take it: Not an Expo push token/);
});

test("a stop that names a default says what happens and when, with the default now, Retry and Cancel", () => {
  const now = Date.UTC(2026, 0, 1, 12, 0, 0);
  const stop = {
    id: "w1",
    run_id: "r1",
    headline: "Automatic recovery stopped",
    because: "The tests failed twice the same way.",
    primary: { id: "default", label: "Start a repair turn now", tier: 0 },
    secondary: [
      { id: "retry", label: "Retry the step", tier: 0 },
      { id: "cancel", label: "Cancel the run", tier: 0 },
    ],
    default: { remedy: "repair_turn", label: "Start a repair turn", at_us: (now + 42 * 60_000) * 1000 },
  };
  const [item] = inboxItems({ owner_stops: [stop] }, null, true, "https://k.example", null, now);
  assert.equal(buttonLabel(item), "Start a repair turn now");
  assert.equal(item.action.actionId, "default");
  assert.deepEqual(item.more, [
    { actionId: "retry", label: "Retry the step" },
    { actionId: "cancel", label: "Cancel the run" },
  ]);
  assert.equal(item.next, "If nobody answers: Start a repair turn in 42 min.");
  // Each button is a request of its own; the same button pressed again is the same one.
  const keys = [actionKey(item), actionKey(item, false, "retry"), actionKey(item, false, "cancel")];
  assert.equal(new Set(keys).size, 3);
  assert.equal(actionKey(item, false, "retry"), keys[1]);
  for (const key of keys) assert.match(key, /^[A-Za-z0-9._:-]{8,128}$/, key);
  // A stop without a default reads as before.
  const [plain] = inboxItems({ owner_stops: [{ ...stop, default: undefined }] }, null, true, "x", null, now);
  assert.equal(plain.next, null);
  const later = inboxItems({ owner_stops: [stop] }, null, true, "x", null, now + 43 * 60_000)[0];
  assert.equal(later.next, "If nobody answers: Start a repair turn shortly.");
});

import { digestHeading } from "../src/screens/inbox/model.ts";

test("the daily digest's stops come first, with how long each has been open, its default and buttons, and only there", () => {
  const now = Date.UTC(2026, 0, 1, 12, 0, 0);
  const stop = (id, extra = {}) => ({
    id,
    run_id: `run-${id}`,
    headline: `Stop ${id}`,
    because: `Because ${id}.`,
    primary: { id: "retry", label: "Retry the step", tier: 0 },
    secondary: [{ id: "cancel", label: "Cancel the run", tier: 0 }],
    ...extra,
  });
  const recovery = stop("w1", {
    primary: { id: "default", label: "Start a repair turn now", tier: 0 },
    default: { remedy: "repair_turn", label: "Start a repair turn", at_us: (now + 42 * 60_000) * 1000 },
  });
  const stops = { owner_stops: [stop("w0"), recovery], stops: [{ run_id: "run-w1", job_id: "j1", task: "x" }] };
  // `GET /api/v2/stops/digest`: the recovery stop, open for three days after four reminders; the last digest an hour ago.
  const digest = {
    generated_at: new Date(now).toISOString(),
    count: 1,
    stops: [
      {
        wait_id: "w1",
        run_id: "run-w1",
        headline: "Stop w1",
        blocks: "This card",
        primary: recovery.primary,
        default: recovery.default,
        reminders: 4,
        open_for_s: 3 * 86_400,
      },
    ],
    last: { id: "digest-2026-01-01", day: 20_454, sent_us: (now - 3_600_000) * 1000, stops: ["w1"] },
  };
  const [first, second, ...rest] = inboxItems(stops, null, true, "https://k.example", null, now, digest);
  assert.equal(rest.length, 0, "the digest's stop is listed once, and its run is not listed again by v1's list");
  assert.equal(first.id, "stop-w1");
  assert.equal(first.digest, true);
  assert.equal(first.facts, "Open for 3 days · 4 reminders sent · Holds up this card");
  assert.equal(first.why, "Because w1.");
  assert.equal(first.next, "If nobody answers: Start a repair turn in 42 min.");
  assert.equal(buttonLabel(first), "Start a repair turn now");
  assert.deepEqual(first.more, [{ actionId: "cancel", label: "Cancel the run" }]);
  assert.equal(second.id, "stop-w0");
  assert.equal(second.digest, undefined);
  // The same stop has the same idempotency key in the digest as among the other stops.
  const [plain] = inboxItems({ owner_stops: [recovery] }, null, true, "https://k.example", null, now);
  assert.equal(actionKey(first), actionKey(plain));
  assert.equal(actionKey(first, false, "cancel"), actionKey(plain, false, "cancel"));
  assert.deepEqual(digestHeading(digest, stops, now), {
    title: "Still waiting after reminders",
    last: "The last digest went 1 h ago, with 1 stop.",
  });
  // How long a stop has been open grows from when the digest was read.
  assert.equal(inboxItems(stops, null, true, "x", null, now + 86_400_000, digest)[0].facts.split(" · ")[0], "Open for 4 days");
  // A digest that could not be read, or lists no stop, leaves the inbox as it was and shows no heading.
  assert.deepEqual(
    inboxItems(stops, null, true, "x", null, now, null).map((i) => i.id),
    ["stop-w0", "stop-w1"],
  );
  assert.equal(digestHeading(null, stops, now), null);
  assert.equal(digestHeading({ ...digest, stops: [] }, stops, now), null);
});
