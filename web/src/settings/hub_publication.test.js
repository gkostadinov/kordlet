// What the hub at / (`swarmhub/static/hub/`) says about who publishes a project's merges (PUBLISHER-ANY-01) and about
// a task without a target branch, which opens a pull request instead of merging (EMPTY-TARGET-PR-01).

import { test } from "node:test";
import assert from "node:assert/strict";

import { completionText } from "../../../swarmhub/static/hub/model.js";
import { ANY_PUBLISHER, publisherText } from "../../../swarmhub/static/hub/view-settings.js";
import { EMPTY_TARGET_LABEL } from "../../../swarmhub/static/hub/dialogs.js";
import { state } from "../../../swarmhub/static/hub/store.js";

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
