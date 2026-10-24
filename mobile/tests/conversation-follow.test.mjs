import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { ConversationFollow, conversationFollower } from "../src/lib/conversationFollow.ts";
import { runDestination } from "../src/lib/conversation.ts";
import { cardDestination } from "../src/lib/board.ts";
import { acceptFollowup, beginFollowup, followupDraft, observeRun } from "../src/lib/followups.ts";

test("first conversation layout opens the latest reply even when content grows across multiple layout passes", () => {
  const follow = new ConversationFollow();
  assert.equal(follow.layout(100, 0), null);
  assert.equal(follow.layout(100, 500), 0);
  assert.equal(follow.layout(1600, 500), 1100);
  follow.scroll(1100, true);
  assert.equal(follow.layout(2100, 500), 1600);
  assert.equal(follow.following, true);
});

test("reading earlier messages pauses following and new replies, refresh and resize preserve that position", () => {
  const follow = new ConversationFollow(); follow.layout(2000, 500); follow.scroll(1500, true);
  follow.scroll(1230);
  assert.equal(follow.following, false);
  assert.equal(follow.layout(2400, 500), null); assert.equal(follow.restore(), 1230);
  assert.equal(follow.layout(2400, 300), null); assert.equal(follow.restore(), 1230);
  assert.equal(follow.layout(2400, 700), null); assert.equal(follow.restore(), 1230);
});

test("a small deliberate scroll up also pauses; scrolling down to the latest or explicit Send resumes", () => {
  const follow = new ConversationFollow(); follow.layout(2000, 500); follow.scroll(1500, true);
  follow.scroll(1492); assert.equal(follow.following, false);
  assert.equal(follow.layout(2050, 500), null);
  follow.scroll(1540); assert.equal(follow.following, true);
  follow.pause(); follow.scroll(900, true);
  assert.equal(follow.resume(), 1550); assert.equal(follow.following, true);
  assert.equal(follow.layout(2600, 500), 2100);
});

test("keyboard and image/layout changes follow only while following, with no animated jumps", () => {
  const follow = new ConversationFollow(); follow.layout(2000, 500); follow.scroll(1500, true);
  assert.equal(follow.layout(2000, 240), 1760); // Keyboard opens.
  follow.scroll(1760, true);
  assert.equal(follow.layout(2400, 240), 2160); // Image/layout settles.
  follow.scroll(2160, true);
  assert.equal(follow.layout(2400, 500), 1900); // Keyboard closes.
  follow.scroll(1900, true); assert.equal(follow.following, true);
  follow.pause(); follow.scroll(800, true);
  assert.equal(follow.layout(2600, 240), null); assert.equal(follow.restore(), 800);
});

test("content collapse clamps a paused position but never silently resumes following", () => {
  const follow = new ConversationFollow(); follow.layout(3000, 500); follow.scroll(2000, true); follow.pause();
  assert.equal(follow.layout(1000, 500), 500); assert.equal(follow.restore(), 500);
  follow.scroll(500, true); assert.equal(follow.following, false);
  assert.equal(follow.layout(1800, 500), null);
});

test("a user scroll up wins a race with a scheduled layout-follow frame", () => {
  const follow = new ConversationFollow(); follow.layout(2000, 500); follow.scroll(1500, true);
  follow.layout(2400, 500); // Follow frame has been scheduled but not delivered.
  follow.scroll(1490, true); assert.equal(follow.following, false);
  assert.equal(follow.restore(), 1490);
  follow.resume(); follow.scroll(1900, true);
  follow.layout(2400, 700); follow.scroll(1700, true); // Exact new end is layout-driven.
  assert.equal(follow.following, true);
});

test("a delayed Send acknowledgement never pulls a person away after they scroll up to read", () => {
  const scope = {}, follow = conversationFollower(scope, "run:one");
  follow.layout(2000, 500); follow.scroll(1200, true); follow.pause();
  const request = beginFollowup(scope, "one", "Explain the result", "question", () => "stable-key");
  follow.resume(); follow.scroll(1500, true); // Explicit Send resumes once.
  follow.scroll(1100); // Person reads earlier context while POST is pending.
  acceptFollowup(scope, "one", request.signature, { id: "accepted", role: "user", text: "Explain the result" }, "answer-job");
  assert.equal(follow.following, false);
  assert.equal(follow.layout(2300, 500), null); assert.equal(follow.restore(), 1100);
});

test("navigation and conversation identities preserve isolated reading positions without disk or controller writes", () => {
  const scope = {}, first = conversationFollower(scope, "brainstorm:one");
  first.layout(3000, 600); first.scroll(1700, true); first.pause();
  assert.equal(conversationFollower(scope, "brainstorm:one").restore(), 1700);
  assert.equal(conversationFollower(scope, "brainstorm:one").following, false);
  assert.equal(conversationFollower(scope, "run:one").following, true);
  assert.equal(conversationFollower({}, "brainstorm:one").following, true);
});

test("invalid and short-content geometry cannot create negative or nonfinite scroll targets", () => {
  const follow = new ConversationFollow();
  assert.equal(follow.layout(NaN, Infinity), null);
  assert.equal(follow.layout(20, 500), 0);
  follow.scroll(-90); assert.equal(follow.offset, 0);
  follow.scroll(Infinity); assert.equal(follow.offset, 0);
});

test("ordinary brainstorm links keep canonical draft identity while explicit source-session details remain reachable", () => {
  const run = { id: "brain-run", kind: "brainstorm", brainstorm_id: "draft-one" };
  assert.deepEqual(runDestination(run), { pathname: "/brainstorm/[id]", params: { id: "draft-one" } });
  assert.deepEqual(runDestination(run, true), { pathname: "/run/[id]", params: { id: "brain-run", view: "details" } });
  assert.deepEqual(runDestination({ id: "work-one" }), { pathname: "/run/[id]", params: { id: "work-one" } });
});

test("Board opens existing work in context and retains card authority controls for drafts, restored and external tasks", () => {
  const card = { id: "card-one", run_id: "run-one" };
  assert.deepEqual(cardDestination(card), { pathname: "/run/[id]", params: { id: "run-one", card: "card-one" } });
  for (const flags of [{ run_id: null }, { restore_paused: true }, { deleted_at: "deleted" }, { managed_externally: true }]) {
    assert.deepEqual(cardDestination({ ...card, ...flags }), { pathname: "/card/[id]", params: { id: "card-one" } });
  }
});

test("a reconnect or remount can show the last public run without overwriting it with an older observation", () => {
  const scope = {}, run = { id: "one", updated_at: "2026-10-24T20:00:00Z", jobs: [] };
  observeRun(scope, "one", run); observeRun(scope, "one", { ...run, updated_at: "2026-10-24T19:00:00Z" });
  assert.equal(followupDraft(scope, "one").observedRun, run);
  assert.equal(followupDraft({}, "one").observedRun, undefined);
});

test("both native conversations share one bounded feed and fixed composer instead of page-bottom inputs", () => {
  const read = path => fs.readFileSync(new URL(path, import.meta.url), "utf8");
  const feed = read("../src/components/ConversationFeed.tsx");
  assert.equal((feed.match(/<ScrollView /g) ?? []).length, 1);
  assert.match(feed, /minHeight: 0/); assert.match(feed, /Back to latest/); assert.match(feed, /animated: false/);
  assert.match(feed, /onContentSizeChange/); assert.match(feed, /onLayout/); assert.match(feed, /onScrollBeginDrag/);
  for (const path of ["../src/app/run/[id].tsx", "../src/app/brainstorm/[id].tsx"]) {
    const screen = read(path); assert.match(screen, /<ConversationFeed/); assert.match(screen, /composer=\{/);
    assert.doesNotMatch(screen, /<ScrollView|followBottom/);
  }
});
