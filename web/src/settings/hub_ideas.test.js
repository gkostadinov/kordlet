// What the hub at / (`swarmhub/static/hub/`) shows and sends for ideas (docs/v2/ideas.md, IDEAS-01): the Advanced
// choices of a new task or brainstorm, an idea's progress and chip, and the project's idea settings.

import { test } from "node:test";
import assert from "node:assert/strict";

import {
  PUBLISH_MODES,
  advancedChanges,
  advancedDefaults,
  branchPrefixProblem,
  cardIdea,
  ideaChecksText,
  ideaChipText,
  ideaOpen,
  ideaProgress,
  ideaState,
  ideaStoppedCards,
  projectPublishMode,
} from "../../../swarmhub/static/hub/model.js";
import { ideaSettings, publicationPayload } from "../../../swarmhub/static/hub/view-settings.js";
import { createBrainstorm, createTask, ideaUpdate } from "../../../swarmhub/static/hub/actions.js";
import { setMock } from "../../../swarmhub/static/hub/api.js";

test("a new task or brainstorm starts from the project's publication", () => {
  assert.deepEqual(PUBLISH_MODES.map((mode) => mode.id), ["idea_branch", "per_card", "verify"]);
  assert.equal(projectPublishMode({ publication: { mode: "idea_branch" } }), "idea_branch");
  assert.equal(projectPublishMode({ publication: { mode: "auto_merge" } }), "per_card");
  assert.equal(projectPublishMode({ publication: { mode: "manual_merge" } }), "per_card");
  assert.equal(projectPublishMode({ publication: { mode: "verify" } }), "verify");
  assert.equal(projectPublishMode({ completion_action: "verify" }), "verify");
  assert.equal(projectPublishMode(null), "per_card");
  assert.deepEqual(advancedDefaults({ publication: { mode: "idea_branch", pr_auto_merge: true, auto_fix: false, subagents: false } }), {
    publish_mode: "idea_branch",
    target_branch: "",
    pr_auto_merge: true,
    ci_autofix: false,
    subagents: false,
  });
  // A project from before ideas: auto-fix follows its `ci_autofix`, subagents are on, auto-merge is off.
  assert.deepEqual(advancedDefaults({ ci_autofix: false, publication: { mode: "auto_merge" } }), {
    publish_mode: "per_card",
    target_branch: "",
    pr_auto_merge: false,
    ci_autofix: false,
    subagents: true,
  });
});

test("only the Advanced choices the owner changed are sent", () => {
  const defaults = advancedDefaults({ publication: { mode: "auto_merge" } });
  assert.deepEqual(advancedChanges(defaults, { ...defaults }), {});
  assert.deepEqual(
    advancedChanges(defaults, { ...defaults, publish_mode: "idea_branch", pr_auto_merge: true, target_branch: " release ", subagents: false }),
    { publish_mode: "idea_branch", pr_auto_merge: true, target_branch: "release", subagents: false },
  );
  // Auto-merge means something only on the idea branch.
  assert.deepEqual(advancedChanges(defaults, { ...defaults, pr_auto_merge: true }), {});
  assert.deepEqual(advancedChanges(defaults, { ...defaults, ci_autofix: false }), { ci_autofix: false });
});

test("a task and a brainstorm carry the changed choices and nothing else", async () => {
  const calls = [];
  setMock({
    request(path, options) {
      calls.push([path, options]);
      if (path.startsWith("/board")) return { cards: [], brainstorms: [] };
      if (path === "/cards") return { card: { id: "card-1", project: "demo" } };
      if (path === "/brainstorms") return { id: "draft-1", project: "demo" };
      if (path === "/brainstorms/draft-1/idea") return { draft: { id: "draft-1", idea: { status: "active" } } };
      return {};
    },
  });
  try {
    await createTask({ project: "demo", text: "Add CSV export", ciAutofix: true, settings: { publish_mode: "idea_branch", pr_auto_merge: true, ignored: 1 } });
    await createTask({ project: "demo", text: "Fix the header", ciAutofix: true });
    await createBrainstorm({ project: "demo", idea: "Reports", settings: { publish_mode: "verify", subagents: false } });
    await createBrainstorm({ project: "demo", idea: "Plain" });
    await ideaUpdate({ id: "draft-1" }, { action: "finish_without", card_id: "card-2" });
    const posts = calls.filter(([, options]) => options.method === "POST").map(([path, options]) => [path, options.body]);
    assert.equal(posts[0][1].publish_mode, "idea_branch");
    assert.equal(posts[0][1].pr_auto_merge, true);
    assert.ok(!("ignored" in posts[0][1]));
    for (const key of ["publish_mode", "pr_auto_merge", "subagents"]) assert.ok(!(key in posts[1][1]), key);
    assert.equal(posts[2][1].publish_mode, "verify");
    assert.equal(posts[2][1].subagents, false);
    assert.deepEqual(Object.keys(posts[3][1]).sort(), ["idea", "idempotency_key", "project"]);
    assert.equal(posts[4][0], "/brainstorms/draft-1/idea");
    assert.equal(posts[4][1].action, "finish_without");
    assert.equal(posts[4][1].card_id, "card-2");
    assert.ok(posts[4][1].idempotency_key);
  } finally {
    setMock(null);
  }
});

test("an idea counts the cards that landed, leaves dropped ones out and names what stopped", () => {
  const idea = { status: "needs_owner", card_ids: ["a", "b", "c", "d"], dropped_card_ids: ["d"], branch: "kordlet/csv-export" };
  const cards = new Map([
    ["a", { id: "a", lane: "done", status: "completed" }],
    ["b", { id: "b", lane: "implement", status: "failed", title: "Export button" }],
    ["c", { id: "c", lane: "test", status: "testing" }],
    ["d", { id: "d", lane: "done", status: "completed" }],
  ]);
  assert.deepEqual(ideaProgress(idea, cards), { landed: 1, total: 3, dropped: 1 });
  assert.deepEqual(ideaProgress(idea, { a: { lane: "done" } }), { landed: 1, total: 3, dropped: 1 });
  assert.deepEqual(ideaProgress(null, cards), { landed: 0, total: 0, dropped: 0 });
  assert.deepEqual(ideaStoppedCards(idea, cards).map((card) => card.id), ["b"]);
  assert.equal(ideaState("needs_owner").label, "Needs you");
  assert.equal(ideaState("pr_open").label, "Pull request open");
  assert.equal(ideaState("merged").tone, "success");
  assert.equal(ideaChecksText({ checks: "passed" }), "Checks passed");
  assert.equal(ideaChecksText({ checks: "pending" }), "Checks running");
  assert.equal(ideaChecksText({ checks: { state: "failed" } }), "Checks failing");
  assert.equal(ideaChecksText(null), "");
  assert.ok(ideaOpen(idea));
  assert.ok(!ideaOpen({ status: "merged" }));
  assert.ok(!ideaOpen({ status: "closed" }));
});

test("a card of an idea shows its branch and progress, from its own summary or its brainstorm", () => {
  const cards = new Map([["a", { id: "a", lane: "done" }], ["b", { id: "b", lane: "plan" }]]);
  const draft = { idea: { branch: "kordlet/csv-export", status: "active", card_ids: ["a", "b"], dropped_card_ids: [] } };
  const summary = cardIdea({ id: "b", idea_id: "draft-1" }, draft, cards);
  assert.deepEqual(summary, { draftId: "draft-1", branch: "kordlet/csv-export", status: "active", landed: 1, total: 2 });
  assert.equal(ideaChipText(summary), "1/2 · kordlet/csv-export");
  const own = cardIdea({ id: "b", idea_id: "draft-1", idea: { branch: "kordlet/x", status: "pr_open", landed: 3, total: 3 } }, null, cards);
  assert.equal(ideaChipText(own), "3/3 · kordlet/x");
  assert.equal(ideaChipText(cardIdea({ id: "c", idea_id: "draft-2" }, null, cards)), "Idea");
  assert.equal(cardIdea({ id: "c" }, draft, cards), null);
  assert.equal(ideaChipText(null), "");
});

test("a project's idea settings start from its publication and save only what changed", () => {
  assert.deepEqual(ideaSettings(null), { branch_prefix: "kordlet/", pr_auto_merge: false, auto_fix: true, subagents: true });
  const existing = { publication: { mode: "idea_branch", branch_prefix: "ideas/", pr_auto_merge: true, subagents: false }, ci_autofix: false };
  const initialSettings = ideaSettings(existing);
  assert.deepEqual(initialSettings, { branch_prefix: "ideas/", pr_auto_merge: true, auto_fix: false, subagents: false });
  const base = { existing, mode: "idea_branch", initialMode: "idea_branch", publisher: "any", initialPublisher: "any", initialSettings };
  assert.equal(publicationPayload({ ...base, settings: { ...initialSettings } }), null);
  assert.deepEqual(publicationPayload({ ...base, settings: { ...initialSettings, subagents: true } }), { mode: "idea_branch", worker_id: null, subagents: true });
  // Leaving the idea branch drops its own settings; verify drops auto-fix and the publisher too.
  assert.deepEqual(
    publicationPayload({ ...base, mode: "auto_merge", settings: { ...initialSettings, branch_prefix: "x/", pr_auto_merge: false } }),
    { mode: "auto_merge", worker_id: null },
  );
  assert.deepEqual(publicationPayload({ ...base, mode: "verify", settings: { ...initialSettings, auto_fix: true } }), { mode: "verify" });
  // A new project sends its whole choice; it starts in the idea branch mode with the defaults.
  const fresh = ideaSettings(null);
  assert.deepEqual(
    publicationPayload({ existing: null, mode: "idea_branch", initialMode: "idea_branch", publisher: "w-1", initialPublisher: "any", settings: fresh, initialSettings: fresh }),
    { mode: "idea_branch", worker_id: "w-1" },
  );
});

test("a branch prefix is checked as the controller checks it", () => {
  for (const ok of ["kordlet/", "ideas/v2/", "a.b_c-d/"]) assert.equal(branchPrefixProblem(ok), "", ok);
  for (const bad of ["", "Kordlet/", "kordlet", "/x/", "a//b/", "a/../", "refs/heads/", "x".repeat(32) + "/", "a b/"]) {
    assert.notEqual(branchPrefixProblem(bad), "", bad);
  }
});
