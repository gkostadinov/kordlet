// What the hub at / (`hub/`) shows and sends for ideas (docs/v2/ideas.md, IDEAS-01): the Advanced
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
  ideaStoppedActions,
  ideaStoppedCard,
  ideaStoppedHint,
  ideaStoppedText,
  ideaWaiting,
  projectPublishMode,
} from "../../../hub/model.js";
import { ideaSettings, limitSeconds, limitText, limitsText, projectPayload, publicationPayload } from "../../../hub/view-settings.js";
import { createBrainstorm, createTask, ideaUpdate } from "../../../hub/actions.js";
import { setMock } from "../../../hub/api.js";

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
  const idea = { status: "needs_owner", card_ids: ["a", "b", "c", "d"], dropped_card_ids: ["d"], branch: "kordlet/csv-export",
    stopped: { card_id: "b", title: "Export button", because: "failed", at: "2026-12-01T10:00:00Z" } };
  const cards = new Map([
    ["a", { id: "a", lane: "done", status: "completed" }],
    ["b", { id: "b", lane: "implement", status: "failed", title: "Export button" }],
    ["c", { id: "c", lane: "test", status: "testing" }],
    ["d", { id: "d", lane: "done", status: "completed" }],
  ]);
  assert.deepEqual(ideaProgress(idea, cards), { landed: 1, total: 3, dropped: 1 });
  assert.deepEqual(ideaProgress(idea, { a: { lane: "done" } }), { landed: 1, total: 3, dropped: 1 });
  assert.deepEqual(ideaProgress(null, cards), { landed: 0, total: 0, dropped: 0 });
  assert.deepEqual(ideaStoppedCard(idea, cards), { id: "b", title: "Export button", because: "failed", finish: false });
  assert.equal(ideaStoppedText(ideaStoppedCard(idea, cards)), "“Export button” failed.");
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

test("Retry, Finish without it and Re-plan go only to the card the idea's stopped record names, while it waits", () => {
  const stopped = { card_id: "b", title: "Export button", because: "cancelled", at: "2026-12-01T10:00:00Z" };
  // Another failed card of the idea is not the one it waits on; a parked card it waits on is.
  const cards = new Map([
    ["a", { id: "a", status: "failed", title: "Other failure" }],
    ["b", { id: "b", status: "parked", title: "Export button (renamed)" }],
  ]);
  const idea = { status: "needs_owner", card_ids: ["a", "b"], dropped_card_ids: [], stopped };
  assert.ok(ideaWaiting(idea));
  assert.deepEqual(ideaStoppedCard(idea, cards), { id: "b", title: "Export button", because: "cancelled", finish: false });
  assert.equal(ideaStoppedText(ideaStoppedCard(idea, cards)), "“Export button” was cancelled.");
  // The record's title wins; a record without one takes the card's, then the id.
  assert.equal(ideaStoppedCard({ ...idea, stopped: { card_id: "b" } }, cards).title, "Export button (renamed)");
  assert.equal(ideaStoppedCard({ ...idea, stopped: { card_id: "z", because: "trash" } }, cards).title, "z");
  assert.equal(ideaStoppedText({ title: "z", because: "trash" }), "“z” was moved to Trash.");
  assert.equal(ideaStoppedText({ title: "Finish", because: "auto_merge_on" }), "“Finish” stopped.");
  assert.match(ideaStoppedText({ title: "Finish", because: "not_merged" }), /Kordlet could not merge it/);
  // IDEAS-FIX-05 (5): failing checks say what to do before a Retry, as the attention item does.
  assert.equal(ideaStoppedText({ title: "Finish", because: "checks_failed" }), "“Finish” has a pull request whose required checks fail, and Kordlet does not fix them automatically (the idea's auto-fix is off or its restarts ran out): fix the checks on the idea branch or turn the idea's auto-fix on before you retry.");
  assert.match(ideaStoppedHint({ title: "Finish", because: "checks_failed", finish: true }, false), /before you retry\. Retry it, re-plan the rest or abandon the idea\.$/);
  // IDEAS-FIX-04 (5): required checks that stayed pending for a day.
  assert.equal(ideaStoppedText({ title: "Finish", because: "checks_pending" }), "“Finish” has a pull request whose required checks have been pending for a day.");
  // A re-plan that is open, an idea that is not waiting and a needs_owner idea without a record offer nothing.
  for (const other of [{ ...idea, replanning: true }, { ...idea, status: "active" }, { ...idea, status: "merged" }, { ...idea, stopped: null }, { ...idea, stopped: { card_id: "" } }, null]) {
    assert.ok(!ideaWaiting(other));
    assert.equal(ideaStoppedCard(other, cards), null);
  }
  assert.equal(ideaStoppedText(null), "");
  // Abandon and the settings last until the idea merged or closed, a re-plan included.
  assert.ok(ideaOpen({ ...idea, replanning: true }));
  for (const status of ["active", "finishing", "pr_open", "needs_owner"]) assert.ok(ideaOpen({ status }), status);
});

test("a stopped finish card is retried, re-planned or the idea abandoned, never finished without (IDEAS-FIX-02)", () => {
  const idea = { status: "needs_owner", card_ids: ["a"], dropped_card_ids: [],
    stopped: { card_id: "f", title: "Finish: CSV export", because: "failed", finish: true } };
  const finish = ideaStoppedCard(idea, new Map());
  assert.deepEqual(finish, { id: "f", title: "Finish: CSV export", because: "failed", finish: true });
  assert.deepEqual(ideaStoppedActions(finish, false), ["retry", "replan", "abandon"]);
  assert.deepEqual(ideaStoppedActions(finish, true), ["retry", "abandon"]);
  assert.equal(ideaStoppedHint(finish, false), "“Finish: CSV export” failed. Retry it, re-plan the rest or abandon the idea.");
  assert.equal(ideaStoppedHint(finish, true), "“Finish: CSV export” failed. Retry it or abandon the idea.");
  // Any other stopped card keeps Finish without it (Close the idea for an idea of one task), and Re-plan for a plan.
  const card = ideaStoppedCard({ ...idea, stopped: { card_id: "a", title: "Export", because: "failed" } }, new Map());
  assert.deepEqual(ideaStoppedActions(card, false), ["retry", "finish_without", "replan"]);
  assert.deepEqual(ideaStoppedActions(card, true), ["retry", "finish_without"]);
  assert.ok(ideaStoppedHint(card, false).includes("finish the idea without it"));
  assert.deepEqual(ideaStoppedActions(null, false), []);
  assert.equal(ideaStoppedHint(null, false), "");
});

test("a project's idea settings start from its publication and save only what changed", () => {
  assert.deepEqual(ideaSettings(null), { branch_prefix: "kordlet/", pr_auto_merge: false, auto_fix: true, subagents: true });
  const existing = { publication: { mode: "idea_branch", branch_prefix: "ideas/", pr_auto_merge: true, subagents: false }, ci_autofix: false };
  const initialSettings = ideaSettings(existing);
  assert.deepEqual(initialSettings, { branch_prefix: "ideas/", pr_auto_merge: true, auto_fix: false, subagents: false });
  const base = { existing, mode: "idea_branch", initialMode: "idea_branch", publisher: "any", initialPublisher: "any", initialSettings };
  assert.equal(publicationPayload({ ...base, settings: { ...initialSettings } }), null);
  // Idea settings alone keep the mode and the publisher, so the controller takes them while the project has work.
  assert.deepEqual(publicationPayload({ ...base, settings: { ...initialSettings, subagents: true } }), { subagents: true });
  assert.deepEqual(
    publicationPayload({ ...base, publisher: "w-1", initialPublisher: "w-1", settings: { ...initialSettings, auto_fix: true, pr_auto_merge: false, branch_prefix: "next/" } }),
    { auto_fix: true, pr_auto_merge: false, branch_prefix: "next/" },
  );
  // A changed publisher goes with the mode, and a changed mode keeps the pinned publisher.
  assert.deepEqual(publicationPayload({ ...base, publisher: "w-2", initialPublisher: "w-1", settings: { ...initialSettings } }), { mode: "idea_branch", worker_id: "w-2" });
  assert.deepEqual(
    publicationPayload({ ...base, mode: "auto_merge", publisher: "w-1", initialPublisher: "w-1", settings: { ...initialSettings, auto_fix: true } }),
    { mode: "auto_merge", worker_id: "w-1", auto_fix: true },
  );
  // Verify has no publisher, so a publisher left over from before changes nothing.
  const verify = { ...base, mode: "verify", initialMode: "verify" };
  assert.equal(publicationPayload({ ...verify, publisher: "w-1", settings: { ...initialSettings } }), null);
  assert.deepEqual(publicationPayload({ ...verify, settings: { ...initialSettings, subagents: true, auto_fix: true } }), { subagents: true });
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

test("a project edit sends only the fields the owner changed, so idea settings alone are taken while it has work", () => {
  const existing = {
    id: "demo", name: "Demo", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true,
    selected_workers: ["w-1", "w-2"], publication: { mode: "idea_branch", pr_auto_merge: false },
  };
  const form = {
    name: "Demo", github_repo: "", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true,
    worker_ids: ["w-2", "w-1"], allowed_harnesses: ["codex", "claude"],
  };
  const allowed = ["claude", "codex"];
  assert.deepEqual(projectPayload(existing, form, allowed, null), {});
  // Only the auto-fix switch changed: the body is the setting alone, which the controller accepts during work.
  const initialSettings = ideaSettings(existing);
  const publication = publicationPayload({ existing, mode: "idea_branch", initialMode: "idea_branch", publisher: "any", initialPublisher: "any",
    settings: { ...initialSettings, auto_fix: false }, initialSettings });
  assert.deepEqual(projectPayload(existing, form, allowed, publication), { publication: { auto_fix: false } });
  // Each other field goes when it changed.
  assert.deepEqual(
    projectPayload(existing, { ...form, name: "Renamed", planner_harness: "codex", test_command: "make check", auto_install_dependencies: false, worker_ids: ["w-1"], allowed_harnesses: ["codex"] }, allowed, null),
    { name: "Renamed", planner_harness: "codex", test_command: "make check", auto_install_dependencies: false, worker_ids: ["w-1"], allowed_harnesses: ["codex"] },
  );
  // An emptied name keeps the project's; a project read without a lead or a selection counts from the defaults.
  assert.deepEqual(projectPayload({ name: "Demo", test_command: "", selected_workers: [] }, { ...form, name: "", planner_harness: "codex", test_command: "", auto_install_dependencies: true, worker_ids: [] }, ["codex", "claude"], null), {});
  // A new project sends the whole form.
  assert.deepEqual(
    projectPayload(null, { ...form, name: "", github_repo: "acme/demo", test_command: "" }, ["codex", "claude"], { mode: "idea_branch", worker_id: null }),
    { github_repo: "acme/demo", planner_harness: "claude", test_command: "", auto_install_dependencies: true, worker_ids: ["w-2", "w-1"], publication: { mode: "idea_branch", worker_id: null } },
  );
});

test("a project's step time limits are shown, read from the form and sent only when changed", () => {
  const existing = {
    id: "demo", name: "Demo", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true,
    selected_workers: ["w-1"], step_limits: { timeout_s: 1800, implement_timeout_s: 3600 },
  };
  const form = {
    name: "Demo", github_repo: "", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true,
    worker_ids: ["w-1"], allowed_harnesses: ["codex", "claude"], implement_timeout_s: null, timeout_s: null,
  };
  const allowed = ["codex", "claude"];
  // Boxes left as shown send nothing; the same value typed again sends nothing either.
  assert.deepEqual(projectPayload(existing, form, allowed, null), {});
  assert.deepEqual(projectPayload(existing, { ...form, implement_timeout_s: 3600 }, allowed, null), {});
  // Three hours for implementation, 45 minutes for the other steps.
  assert.deepEqual(
    projectPayload(existing, { ...form, implement_timeout_s: limitSeconds("3", 3600), timeout_s: limitSeconds("45", 60) }, allowed, null),
    { implement_timeout_s: 10800, timeout_s: 2700 },
  );
  // A new project cannot set them; the controller takes them on an edit only.
  assert.deepEqual(
    projectPayload(null, { ...form, github_repo: "acme/demo", implement_timeout_s: 10800 }, allowed, null),
    { github_repo: "acme/demo", name: "Demo", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true, worker_ids: ["w-1"] },
  );
  // A change to the other steps' limit keeps the implementation limit shown, which would otherwise follow it.
  assert.deepEqual(
    projectPayload(existing, { ...form, timeout_s: 7200 }, allowed, null),
    { timeout_s: 7200, implement_timeout_s: 3600 },
  );
  assert.equal(limitSeconds("1,5", 3600), 5400);
  assert.equal(limitSeconds("", 3600), null);
  assert.equal(limitSeconds("soon", 60), null);
  assert.equal(limitText(10800), "3 h");
  assert.equal(limitText(5400), "1 h 30 min");
  assert.equal(limitText(1800), "30 min");
  assert.equal(limitText(null), "");
  assert.equal(limitsText({ step_limits: { timeout_s: 1800, implement_timeout_s: 10800 } }), "Implementation 3 h · other steps 30 min");
  assert.equal(limitsText({}), "");
});
