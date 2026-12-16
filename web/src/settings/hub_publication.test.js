// What the hub at / (`swarmhub/static/hub/`) says about who publishes a project's merges (PUBLISHER-ANY-01).

import { test } from "node:test";
import assert from "node:assert/strict";

import { ANY_PUBLISHER, publisherText } from "../../../swarmhub/static/hub/view-settings.js";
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

