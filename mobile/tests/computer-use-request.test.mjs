import test from "node:test";
import assert from "node:assert/strict";
import { createClient } from "../../web/core/protocol.js";
import { APPROVALS, CU, MACHINE, NOW_MS, card } from "../../web/tests/fixtures/computer-use.js";
import {
  allowListView,
  appApprovalItem,
  appDecision,
  cardComputerUse,
  changeMachineApps,
  draftOf,
  draftWith,
  newSender,
  requestApprovalItem,
  saveComputerUse,
} from "../src/screens/computerUse/model.ts";
import { actionKey, buttonLabel, inboxItems, needsUnlock } from "../src/screens/inbox/model.ts";
import { authHeaders } from "../src/stream/client.ts";

/** A v2 client as the phone makes it (bearer token), answering from `answer` and recording what it sent. */
function phone(answer) {
  const seen = [];
  const client = createClient({
    base: "https://k.example",
    headers: authHeaders({ url: "https://k.example", token: "tok-1" }),
    fetch: async (url, init) => {
      seen.push({ url, method: init.method, headers: init.headers, body: JSON.parse(init.body) });
      return answer(seen.length);
    },
  });
  let n = 0;
  const sender = newSender((m, p, o) => client.call(m, p, o), () => `k-phone-${++n}`);
  return { seen, sender };
}

test("the card screen reads each state as the web app does", () => {
  assert.equal(cardComputerUse(card(CU.none), NOW_MS).request, null);
  assert.equal(cardComputerUse(card(CU.desktop), NOW_MS).request.summary, "Desktop · apps Safari, com.apple.Notes · sites example.com");
  assert.match(cardComputerUse(card(CU.pendingRequest), NOW_MS).pending.text, /^brain:planner asked for Desktop/);
  assert.equal(cardComputerUse(card(CU.noCoverage), NOW_MS).waiting.missing.length, 2);
  assert.equal(cardComputerUse(card(CU.appDeclined), NOW_MS).declined[0].app, "Notes");
  assert.equal(cardComputerUse(card(CU.note), NOW_MS).notes[0].text, "Declined site example.org in the implement step");
});

test("Save on the phone checks the draft, posts it with its bearer token and keeps the key across a retry", async () => {
  const { seen, sender } = phone((n) => (n === 1 ? new Response("{}", { status: 502 }) : new Response(JSON.stringify(card(CU.browser)))));
  const draft = { level: "browser", apps: "Safari", sites: "https://example.com\n*.github.com" };
  await assert.rejects(saveComputerUse(sender, "card-cu", draft));
  const v = await saveComputerUse(sender, "card-cu", draft);
  assert.equal(v.state, "in_force");
  assert.equal(seen.length, 2);
  for (const r of seen) {
    assert.equal(r.url, "https://k.example/api/v2/cards/card-cu/computer-use");
    assert.equal(r.method, "POST");
    assert.equal(r.headers.Authorization ?? r.headers.authorization, "Bearer tok-1");
    assert.deepEqual(r.body, { level: "browser", apps: [], sites: ["https://example.com", "*.github.com"] }, "apps are not sent with Browser");
  }
  assert.equal(seen[0].headers["idempotency-key"], "k-phone-1");
  assert.equal(seen[1].headers["idempotency-key"], "k-phone-1");
  await assert.rejects(saveComputerUse(sender, "card-cu", { level: "browser", apps: "", sites: "example.com/login" }), /example.com\/login is not an origin or host pattern/);
  assert.equal(seen.length, 2, "an invalid draft is never sent");
});

test("a declined app or site from a session can be added to the card's draft", () => {
  const v = cardComputerUse(card(CU.note), NOW_MS);
  const d = draftWith(draftOf(v), v.notes[0]);
  assert.equal(d.sites, "example.com\nexample.org");
});

test("the inbox lists an app approval with Approve once, Approve and allow, and Decline, each its own request", () => {
  const [item] = inboxItems(null, { approvals: [APPROVALS.app] }, true, "https://k.example");
  assert.equal(item.title, "Computer use: Notes on studio");
  assert.equal(item.why, "“Fill in the expense report” asks to use Notes on studio");
  assert.deepEqual(item.action, { kind: "app", approvalId: "ap-app-1", workerId: "w-studio", machine: "studio", unlocked: true });
  assert.equal(buttonLabel(item), "Approve once");
  assert.deepEqual(item.more, [{ actionId: "allow", label: "Approve and allow on studio" }, { actionId: "decline", label: "Decline" }]);
  const keys = new Set([actionKey(item), actionKey(item, false, "allow"), actionKey(item, false, "decline")]);
  assert.equal(keys.size, 3, "each decision has a key of its own");
  const [locked] = inboxItems(null, { approvals: [APPROVALS.app] }, false, "https://k.example");
  assert.equal(buttonLabel(locked), "Unlock to approve");
  assert.equal(needsUnlock(locked), true);
  assert.deepEqual(appDecision("w-studio", "ap-app-1", "once"), {
    method: "POST",
    path: "/api/v2/machines/w-studio/apps/decide",
    body: { approval_id: "ap-app-1", accepted: true, allow_on_machine: false, channel: "mobile" },
  });
  assert.deepEqual(appDecision("w-studio", "ap-app-1", "allow").body.allow_on_machine, true);
  assert.deepEqual(appDecision("w-studio", "ap-app-1", "decline").body, { approval_id: "ap-app-1", accepted: false, allow_on_machine: false, channel: "mobile" });
  assert.equal(appApprovalItem(APPROVALS.request), null);
});

test("a computer-use request approval keeps Approve and says what it asks for", () => {
  const [item] = inboxItems(null, { approvals: [APPROVALS.request] }, true, "https://k.example");
  assert.equal(item.action.kind, "approve");
  assert.equal(item.title, "Computer use for “Fill in the expense report”");
  assert.equal(item.why, "Desktop · apps Safari, Notes · sites example.com · asked by brain:planner");
  assert.deepEqual(item.scope, { level: "Desktop", apps: ["Safari", "Notes"], sites: ["example.com"] });
  assert.equal(requestApprovalItem(APPROVALS.app), null);
});

test("phone approvals keep exact app entries containing commas and semicolons", () => {
  const name = "Research, Notes; sites example.org";
  const app = { ...APPROVALS.app, computer_use: { ...APPROVALS.app.computer_use, app: name } };
  assert.equal(appApprovalItem(app).facts.app, name);
  const request = { ...APPROVALS.request, computer_use: { kind: "request", card_id: "card-cu",
    request: { level: "desktop", apps: [name], sites: ["https://example.com:8443"] } } };
  const [item] = inboxItems(null, { approvals: [request] }, true, "https://k.example");
  assert.deepEqual(item.scope, { level: "Desktop", apps: [name], sites: ["https://example.com:8443"] });
  assert.equal(requestApprovalItem({ ...request, computer_use: null }), null, "never recovers exact scope from prose");
});

test("the Machines tab shows the allow-list to the owner and sends add and remove with a kept key", async () => {
  const v = allowListView(MACHINE, true);
  assert.deepEqual(v.apps, ["Safari", "com.apple.Notes", "Preview"]);
  assert.equal(v.editable, true);
  assert.equal(allowListView(undefined, true).editable, false, "no list, no editor");
  assert.equal(allowListView({ ...MACHINE, status: "pending" }, true).editable, false);
  assert.deepEqual(v.settle.map((l) => l.text), ["Claude Code approves listed sites ahead of time", "Codex approves listed apps and sites ahead of time"]);
  const { seen, sender } = phone((n) => (n === 1 ? new Response("{}", { status: 503 }) : new Response(JSON.stringify({ ok: true, worker_id: "w-studio", apps: [...v.apps, "Mail"] }))));
  await assert.rejects(changeMachineApps(sender, "w-studio", "studio", v.apps, "add", ["Mail"]));
  assert.deepEqual(await changeMachineApps(sender, "w-studio", "studio", v.apps, "add", ["Mail"]), [...v.apps, "Mail"]);
  assert.equal(seen[0].headers["idempotency-key"], seen[1].headers["idempotency-key"]);
  assert.deepEqual(seen.map((r) => [r.url, r.body]), [
    ["https://k.example/api/v2/machines/w-studio/apps", { action: "add", apps: ["Mail"] }],
    ["https://k.example/api/v2/machines/w-studio/apps", { action: "add", apps: ["Mail"] }],
  ]);
  await assert.rejects(changeMachineApps(sender, "w-studio", "studio", v.apps, "remove", ["Mail"]), /Mail is not allowed on studio/);
  await changeMachineApps(sender, "w-studio", "studio", v.apps, "remove", ["Preview"]);
  assert.deepEqual(seen[2].body, { action: "remove", apps: ["Preview"] });
});
