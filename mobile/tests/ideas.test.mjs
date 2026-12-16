// What the phone shows and sends for ideas (docs/v2/ideas.md, IDEAS-01).
import test from "node:test";
import assert from "node:assert/strict";
import { ApiClient } from "../src/lib/api.ts";
import { advancedChanges, advancedDefaults, branchPrefixProblem, cardIdeaLabel, ideaChecksLabel, ideaOpen, ideaProgress, ideaSettings, ideaStatusLabel, ideaWaiting, projectPublishMode, publishModes, stoppedActions, stoppedIdeaCard, stoppedLabel, stoppedNote } from "../src/lib/ideas.ts";
import { projectDraft, publicationChange } from "../src/lib/projects.ts";
import { validateEditablePlan } from "../src/lib/brainstorm.ts";

test("a new card or brainstorm starts from the project's publication and sends only what changed", () => {
  assert.deepEqual(publishModes.map(mode => mode.id), ["idea_branch", "per_card", "verify"]);
  assert.equal(projectPublishMode({ publication: { mode: "idea_branch" } }), "idea_branch");
  assert.equal(projectPublishMode({ publication: { mode: "manual_merge" } }), "per_card");
  assert.equal(projectPublishMode({ completion_action: "verify" }), "verify");
  const defaults = advancedDefaults({ publication: { mode: "auto_merge", status: "ready" }, ci_autofix: false });
  assert.deepEqual(defaults, { publish_mode: "per_card", pr_auto_merge: false, ci_autofix: false, subagents: true });
  assert.deepEqual(advancedChanges(defaults, defaults), {});
  assert.deepEqual(advancedChanges(defaults, { publish_mode: "idea_branch", pr_auto_merge: true, subagents: false }), { publish_mode: "idea_branch", pr_auto_merge: true, subagents: false });
  assert.deepEqual(advancedChanges(defaults, { pr_auto_merge: true }), {});
});

test("an idea counts landed cards, leaves dropped ones out and names the stopped ones", () => {
  const idea = { status: "needs_owner", branch: "kordlet/csv", card_ids: ["a", "b", "c"], dropped_card_ids: ["c"], stopped: { card_id: "b", title: "Button", because: "failed", at: "2026-12-01T10:00:00Z" } };
  const tasks = [
    { id: "a", title: "Model", lane: "done", status: "completed" },
    { id: "b", title: "Button", lane: "implement", status: "failed" },
    { id: "c", title: "Docs", lane: "done", status: "completed" },
  ];
  assert.deepEqual(ideaProgress(idea, tasks), { landed: 1, total: 2, dropped: 1 });
  assert.deepEqual(stoppedIdeaCard(idea, tasks), { id: "b", title: "Button", because: "failed", finish: false });
  assert.equal(ideaStatusLabel("needs_owner"), "Needs you");
  assert.equal(ideaStatusLabel("finishing"), "Testing the whole branch");
  assert.equal(ideaChecksLabel({ checks: "pending" }), "Checks running");
  assert.equal(ideaChecksLabel({ checks: { state: "passed" } }), "Checks passed");
  assert.ok(ideaOpen(idea));
  assert.ok(!ideaOpen({ status: "merged" }));
  assert.equal(cardIdeaLabel({ idea_id: "d1" }, { idea, created_tasks: tasks }), "1/2 · kordlet/csv");
  assert.equal(cardIdeaLabel({ idea_id: "d1", idea: { branch: "kordlet/x", landed: 2, total: 3 } }, null), "2/3 · kordlet/x");
  assert.equal(cardIdeaLabel({ idea_id: null }, null), null);
});

test("Retry, Finish without it and Re-plan go only to the card the idea's stopped record names, while it waits", () => {
  const tasks = [
    { id: "a", title: "Other failure", lane: "implement", status: "failed" },
    { id: "b", title: "Button (renamed)", lane: "merge", status: "parked" },
  ];
  // Another failed card is not the one the idea waits on; a parked card it waits on is.
  const idea = { status: "needs_owner", branch: "kordlet/csv", card_ids: ["a", "b"], stopped: { card_id: "b", title: "Button", because: "cancelled" } };
  assert.ok(ideaWaiting(idea));
  assert.deepEqual(stoppedIdeaCard(idea, tasks), { id: "b", title: "Button", because: "cancelled", finish: false });
  assert.equal(stoppedIdeaCard({ ...idea, stopped: { card_id: "b" } }, tasks).title, "Button (renamed)");
  assert.equal(stoppedIdeaCard({ ...idea, stopped: { card_id: "z", because: "trash" } }, tasks).title, "z");
  assert.equal(stoppedLabel("trash"), "In Trash");
  assert.equal(stoppedLabel("not_merged"), "PR not merged");
  assert.equal(stoppedLabel("checks_failed"), "PR checks failing: fix them or turn auto-fix on, then retry", "IDEAS-FIX-05 (5): says what to do next");
  assert.equal(stoppedLabel("checks_pending"), "PR checks pending", "IDEAS-FIX-04 (5): required checks pending for a day");
  assert.equal(stoppedLabel("auto_merge_on"), "Stopped", "a reason of the removed GitHub auto-merge reads as stopped");
  assert.equal(stoppedLabel(""), "Stopped");
  // An open re-plan, an idea that is not waiting and a record without a card offer nothing.
  for (const other of [{ ...idea, replanning: true }, { ...idea, status: "active" }, { ...idea, status: "closed" }, { ...idea, stopped: null }, { ...idea, stopped: { card_id: "" } }, null]) {
    assert.ok(!ideaWaiting(other));
    assert.equal(stoppedIdeaCard(other, tasks), null);
  }
  // Abandon and the settings last until the idea merged or closed, a re-plan included.
  assert.ok(ideaOpen({ ...idea, replanning: true }));
  for (const status of ["merged", "closed"]) assert.ok(!ideaOpen({ status }), status);
});

test("a stopped finish card is retried, re-planned or the idea abandoned, never finished without (IDEAS-FIX-02)", () => {
  const idea = { status: "needs_owner", branch: "kordlet/csv", card_ids: ["a"], stopped: { card_id: "f", title: "Finish: CSV", because: "failed", finish: true } };
  const finish = stoppedIdeaCard(idea, []);
  assert.deepEqual(finish, { id: "f", title: "Finish: CSV", because: "failed", finish: true });
  assert.deepEqual(stoppedActions(finish, false), ["retry", "replan", "abandon"]);
  assert.deepEqual(stoppedActions(finish, true), ["retry", "abandon"]);
  assert.ok(!stoppedNote(finish, false).includes("without"));
  assert.ok(!stoppedNote(finish, true).includes("close"));
  // Any other stopped card keeps Finish without it (Close the idea for an idea of one task), and Re-plan for a plan.
  const card = stoppedIdeaCard({ ...idea, stopped: { card_id: "a", title: "Model", because: "failed" } }, []);
  assert.deepEqual(stoppedActions(card, false), ["retry", "finish_without", "replan"]);
  assert.deepEqual(stoppedActions(card, true), ["retry", "finish_without"]);
  assert.deepEqual(stoppedActions(null, false), []);
  assert.equal(stoppedNote(null, false), "");
});

test("a project's idea settings change only when the owner changes them", () => {
  const project = { publication: { mode: "idea_branch", status: "ready", branch_prefix: "ideas/", pr_auto_merge: false } };
  const initial = ideaSettings(project);
  assert.deepEqual(initial, { branch_prefix: "ideas/", pr_auto_merge: false, auto_fix: true, subagents: true });
  assert.deepEqual(publicationChange(project, "idea_branch", initial, initial), {});
  // Idea settings alone keep the mode (and the publisher), so the controller takes them while the project has work.
  assert.deepEqual(publicationChange(project, "idea_branch", { ...initial, pr_auto_merge: true }, initial), { publication: { pr_auto_merge: true } });
  assert.deepEqual(publicationChange({ publication: { mode: "auto_merge", status: "ready" } }, "auto_merge", { ...initial, auto_fix: false, pr_auto_merge: true }, initial), { publication: { auto_fix: false } });
  assert.deepEqual(publicationChange(project, "auto_merge", { ...initial, auto_fix: false }, initial), { publication: { mode: "auto_merge", auto_fix: false } });
  assert.deepEqual(publicationChange(project, "verify", { ...initial, branch_prefix: "x/", auto_fix: false, subagents: false }, initial), { publication: { mode: "verify", subagents: false } });
  assert.deepEqual(publicationChange({ completion_action: "merge" }, "preserve", { ...ideaSettings(), subagents: false }, ideaSettings()), { publication: { subagents: false } });
  assert.equal(branchPrefixProblem("kordlet/"), null);
  for (const bad of ["", "Kordlet/", "kordlet", "/a/", "a//", "a/../", "refs/x/", `${"a".repeat(32)}/`]) assert.ok(branchPrefixProblem(bad), bad);
});

test("a plan keeps its contracts and the idea routes carry only the owner's change", async () => {
  const plan = { summary: "S", tasks: [{ id: "t1", title: "T", prompt: "P", depends_on: [] }], contracts: " Rows are CSV. " };
  assert.equal(validateEditablePlan(plan).contracts, "Rows are CSV.");
  assert.ok(!("contracts" in validateEditablePlan({ ...plan, contracts: undefined })));
  assert.throws(() => validateEditablePlan({ ...plan, contracts: "x".repeat(8001) }));
  const calls = [];
  const api = new ApiClient({ url: "https://fixture.example", token: "disposable-test-key-1234567890" }, async (url, options) => {
    calls.push([url, JSON.parse(options.body)]); return new Response(JSON.stringify({ id: "d1", revision: 2 }));
  });
  await api.createBrainstorm("demo", "Reports", "codex", "k1");
  await api.createBrainstorm("demo", "Reports", "codex", "k2", { publish_mode: "idea_branch", subagents: false });
  await api.configureBrainstormIdea("d1", { pr_auto_merge: true }, 2, "k3");
  await api.updateIdea("d1", { action: "retry", card_id: "c1" }, "k4");
  assert.deepEqual(Object.keys(calls[0][1]).sort(), ["brain_harness", "idea", "idempotency_key", "project"]);
  assert.equal(calls[1][1].publish_mode, "idea_branch");
  assert.equal(calls[1][1].subagents, false);
  assert.ok(calls[2][0].endsWith("/api/v1/brainstorms/d1"));
  assert.deepEqual(calls[2][1], { pr_auto_merge: true, revision: 2, idempotency_key: "k3" });
  assert.ok(calls[3][0].endsWith("/api/v1/brainstorms/d1/idea"));
  assert.deepEqual(calls[3][1], { action: "retry", card_id: "c1", idempotency_key: "k4" });
});

test("a project edit sends only the fields the owner changed, so idea settings alone are taken while it has work", async () => {
  const project = { id: "demo", name: "Demo", auto_deploy: false, planner_harness: "claude", test_command: "npm test", selected_workers: ["w-1", "w-2"], publication: { mode: "idea_branch", status: "ready" } };
  const form = { github_repo: "owner/repo", name: "Demo", planner_harness: "claude", test_command: "npm test" };
  const initial = ideaSettings(project);
  const autoFixOff = publicationChange(project, "idea_branch", { ...initial, auto_fix: false }, initial);
  assert.deepEqual(projectDraft(project, form, autoFixOff), { github_repo: "owner/repo", publication: { auto_fix: false } });
  assert.deepEqual(projectDraft(project, { ...form, worker_ids: ["w-2", "w-1"] }, {}), { github_repo: "owner/repo" });
  assert.deepEqual(
    projectDraft(project, { ...form, name: "Renamed", planner_harness: "codex", test_command: "make check", worker_ids: ["w-1"] }, {}),
    { github_repo: "owner/repo", name: "Renamed", planner_harness: "codex", test_command: "make check", worker_ids: ["w-1"] },
  );
  // A new project sends its whole choice.
  assert.deepEqual(
    projectDraft(undefined, { ...form, name: "", test_command: "" }, publicationChange(undefined, "idea_branch")),
    { github_repo: "owner/repo", planner_harness: "claude", publication: { mode: "idea_branch" } },
  );
  // The update carries the setting alone (the repository is the project's and is not sent).
  const calls = [];
  const api = new ApiClient({ url: "https://fixture.example", token: "disposable-test-key-1234567890" }, async (_url, options) => {
    calls.push(JSON.parse(options.body)); return new Response(JSON.stringify({ project: { id: "demo" }, created: false }));
  });
  const { github_repo: _repository, ...updates } = projectDraft(project, form, autoFixOff);
  await api.updateProject("demo", updates, "edit-key");
  assert.deepEqual(calls[0], { publication: { auto_fix: false }, idempotency_key: "edit-key" });
});
