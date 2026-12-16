// The read-only idea of a committed plan in mission control (docs/v2/ideas.md, IDEAS-01).

import { test } from "node:test";
import assert from "node:assert/strict";

import { checksText, ideaStatusText, ideaView } from "./idea.js";

test("the idea view counts landed cards, leaves dropped ones out and links the pull request", () => {
  const cards = new Map([
    ["a", { id: "a", lane: "done" }],
    ["b", { id: "b", lane: "implement" }],
    ["c", { id: "c", lane: "done" }],
    ["f", { id: "f", title: "Finish CSV export" }],
  ]);
  const idea = {
    branch: "kordlet/csv-export",
    target_branch: "main",
    status: "pr_open",
    card_ids: ["a", "b", "c"],
    dropped_card_ids: ["c"],
    finish_card_id: "f",
    pr: { number: 42, url: "https://github.com/acme/demo/pull/42", state: "open", checks: "pending" },
  };
  assert.deepEqual(ideaView(idea, cards), {
    branch: "kordlet/csv-export",
    target: "main",
    status: "Pull request open",
    progress: "1 of 2 cards landed · 1 dropped",
    finish: { id: "f", title: "Finish CSV export" },
    pr: { url: "https://github.com/acme/demo/pull/42", text: "Pull request #42", checks: "checks running" },
  });
  const early = ideaView({ branch: "kordlet/x", status: "active", card_ids: ["b"], pr: null }, cards);
  assert.equal(early?.progress, "0 of 1 cards landed");
  assert.equal(early?.finish, null);
  assert.equal(early?.pr, null);
  assert.equal(ideaView(null, cards), null);
  assert.equal(ideaView("x", cards), null);
});

test("an idea's status and checks read as words", () => {
  assert.equal(ideaStatusText("needs_owner"), "Needs you");
  assert.equal(ideaStatusText("merged"), "Merged");
  assert.equal(ideaStatusText("unknown_state"), "unknown_state");
  assert.equal(checksText({ checks: "passed" }), "checks passed");
  assert.equal(checksText({ checks: { state: "failed" } }), "checks failing");
  assert.equal(checksText({}), "");
});
