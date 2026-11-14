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
  assert.equal(approvalPageUrl(base + "/", "ap 1"), "https://k.example/app/approve.html?id=ap%201&channel=mobile");
  assert.equal(approveAction("T4", true, base, "a1").kind, "human");
  assert.equal(declineAllowed(false), false);
});

test("a push payload names only what changed, and the title never carries its text", () => {
  assert.deepEqual(pushTarget({ kind: "approval", id: "ap-1" }), { screen: "approval", id: "ap-1" });
  assert.deepEqual(pushTarget({ kind: "stop", id: "card-1" }), { screen: "card", id: "card-1" });
  assert.deepEqual(pushTarget({ kind: "approval", id: "../x" }), { screen: "inbox" });
  assert.deepEqual(pushTarget("garbage"), { screen: "inbox" });
  assert.equal(pushTitle({ kind: "approval", id: "ap-1", text: "secret plan" }), "An approval is waiting for you");
});
