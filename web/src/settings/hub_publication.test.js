// What the hub at / (`hub/`) says about who publishes a project's merges (PUBLISHER-ANY-01), about
// a task without a target branch, which opens a pull request instead of merging (EMPTY-TARGET-PR-01), and about
// merge branches the owner names before they exist (NEW-TARGET-BRANCH-01).

import { test } from "node:test";
import assert from "node:assert/strict";

import { completionText } from "../../../hub/model.js";
import {
  ANY_PUBLISHER,
  newBranchNames,
  newBranchState,
  projectPayload,
  publicationPayload,
  publisherChoices,
  publisherText,
  repoKey,
  withNewBranches,
} from "../../../hub/view-settings.js";
import { EMPTY_TARGET_LABEL, pullRequestBaseText } from "../../../hub/dialogs.js";
import { state } from "../../../hub/store.js";

test("a project names its pinned publisher or any available machine", () => {
  state.nodes.list = [{ id: "w-mac", machine: "macbook" }, { id: "w-ubuntu", machine: "ubuntu" }];
  const project = (publication) => ({ publication: { mode: "auto_merge", ...publication } });
  assert.equal(publisherText(project({ worker_id: "w-ubuntu", publisher: "pinned" })), "ubuntu");
  assert.equal(publisherText(project({ worker_id: "w-gone" })), "w-gone");
  assert.equal(publisherText(project({ publisher: "any", available_workers: [] })), "Any available machine");
  assert.equal(
    publisherText(project({ publisher: "any", available_workers: ["w-mac", "w-ubuntu"] })),
    "Any available machine (now: macbook, ubuntu)",
  );
  assert.equal(ANY_PUBLISHER, "any");
  state.nodes.list = [];
});

test("a task without a target branch says it opened a pull request, not that it merged", () => {
  const done = (completion) => ({ status: "completed", completion });
  assert.equal(
    completionText(done({ action: "pull_request", pr_number: 12, target_branch: "main", source_branch: "kordlet/fix-it" })),
    "Pull request opened · #12",
  );
  assert.equal(completionText(done({ action: "pull_request" })), "Pull request opened");
  assert.equal(completionText(done({ action: "merge", target_branch: "main" })), "Merged · main");
  assert.equal(EMPTY_TARGET_LABEL, "New branch and pull request");
});

test("the publisher choice lists only the project's machines and says which may publish its repository", () => {
  const scope = (repo) => ({ repo, branches: ["main"], policy: "pull_request" });
  const nodes = [
    { id: "w-mac", machine: "macbook", online: true, publication_scopes: [scope("acme/demo")] },
    { id: "w-ubuntu", machine: "ubuntu", online: false, publication_scopes: [scope("acme/other")] },
    { id: "w-nas", machine: "nas", online: true, publication_scopes: [scope("acme/demo")] },
    { id: "w-old", machine: "old", online: false, status: "revoked", publication_scopes: [scope("acme/demo")] },
  ];
  const choices = publisherChoices(nodes, ["w-mac", "w-ubuntu", "w-old"], "https://github.com/Acme/Demo.git");
  assert.deepEqual(
    choices.map((choice) => [choice.id, choice.scoped, choice.text]),
    [
      ["w-mac", true, "macbook · can publish acme/demo"],
      ["w-ubuntu", false, "ubuntu · no access to publish acme/demo · offline"],
    ],
  );
  // A pinned machine that is no longer selected stays listed and says so, so saving never changes the pin silently.
  const pinned = publisherChoices(nodes, ["w-mac"], "acme/demo", "w-nas");
  assert.deepEqual(pinned.map((choice) => [choice.id, choice.selected, choice.text]), [
    ["w-mac", true, "macbook · can publish acme/demo"],
    ["w-nas", false, "nas · not selected for this project"],
  ]);
  assert.deepEqual(publisherChoices(nodes, [], "acme/demo", ANY_PUBLISHER), []);
  assert.equal(repoKey(" https://github.com/Owner/Repo/ "), "owner/repo");
});

test("a task without a target branch opens its pull request into the branch its work started from", () => {
  assert.equal(
    pullRequestBaseText({ source_context: { branch: "release" } }, { default_branch: "main" }),
    "into release, the branch its work started from",
  );
  assert.equal(pullRequestBaseText({}, { default_branch: "main" }), "into the branch its work starts from (normally main)");
  assert.equal(pullRequestBaseText({}, null), "into the branch its work starts from");
});

test("new merge branches are sent as publication.new_branches only when the owner names some", () => {
  assert.deepEqual(newBranchNames("releases/v1.8.0\n releases/v1.9.0 , releases/v1.8.0,,\n"), ["releases/v1.8.0", "releases/v1.9.0"]);
  assert.deepEqual(newBranchNames(""), []);
  const existing = {
    id: "demo", name: "Demo", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true,
    selected_workers: ["w-1"], publication: { mode: "auto_merge", worker_id: null },
  };
  const form = {
    name: "Demo", github_repo: "", planner_harness: "claude", test_command: "npm test", auto_install_dependencies: true,
    worker_ids: ["w-1"], allowed_harnesses: ["codex", "claude"],
  };
  const settings = { branch_prefix: "kordlet/", pr_auto_merge: false, auto_fix: true, subagents: true };
  const unchanged = publicationPayload({ existing, mode: "auto_merge", initialMode: "auto_merge", publisher: "any",
    initialPublisher: "any", settings, initialSettings: settings });
  assert.equal(unchanged, null);
  // Named alone: only the branches go, so the controller takes them while the project has work.
  assert.deepEqual(projectPayload(existing, form, ["codex", "claude"], withNewBranches(unchanged, ["releases/v1.8.0"])),
    { publication: { new_branches: ["releases/v1.8.0"] } });
  // Nothing named: nothing is added.
  assert.deepEqual(projectPayload(existing, form, ["codex", "claude"], withNewBranches(unchanged, [])), {});
  // With a publisher change, beside it.
  const pinned = publicationPayload({ existing, mode: "auto_merge", initialMode: "auto_merge", publisher: "w-1",
    initialPublisher: "any", settings, initialSettings: settings });
  assert.deepEqual(withNewBranches(pinned, ["releases/v1.8.0"]),
    { mode: "auto_merge", worker_id: "w-1", new_branches: ["releases/v1.8.0"] });
});

test("a named new merge branch says whether it was created yet", () => {
  assert.equal(
    newBranchState({ name: "releases/v1.8.0", from: "main", created: null, exists: false }),
    "not created yet: the first task that merges into it creates it from main",
  );
  assert.equal(
    newBranchState({ name: "releases/v1.8.0", from: "main", created: { commit: "0123456789abcdef0123456789abcdef01234567" }, exists: true }),
    "created from main at 0123456",
  );
  assert.equal(newBranchState({ name: "releases/v1.8.0", from: "main", created: null, exists: true }), "exists on GitHub");
});
