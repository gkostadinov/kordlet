// What the hub at / (`hub/`) shows and sends for a project's card agents' Kordlet access (AGENT-KORDLET-01): the
// project form's choice, the project list's row, and a message between two cards' agents in a card's chat.

import { test } from "node:test";
import assert from "node:assert/strict";

import { AGENT_KORDLET_ACCESS, agentAccessLabel, agentMessageLabel } from "../../../hub/model.js";
import { projectPayload } from "../../../hub/view-settings.js";

const form = (access) => ({
  name: "Demo",
  github_repo: "acme/demo",
  planner_harness: "codex",
  test_command: "npm test",
  auto_install_dependencies: true,
  worker_ids: [],
  allowed_harnesses: ["codex", "claude"],
  agent_kordlet_access: access,
});

test("the project form offers off, read and read with messaging, and sends the access only when it changed", () => {
  assert.deepEqual(AGENT_KORDLET_ACCESS.map(([id]) => id), ["off", "read", "read_message"]);
  const existing = { name: "Demo", planner_harness: "codex", test_command: "npm test", selected_workers: [], allowed_harnesses: ["codex", "claude"] };
  const initial = ["codex", "claude"];
  assert.equal("agent_kordlet_access" in projectPayload(existing, form("off"), initial, null), false, "an older project is off");
  assert.equal(projectPayload(existing, form("read_message"), initial, null).agent_kordlet_access, "read_message");
  const on = { ...existing, agent_kordlet_access: "read" };
  assert.equal("agent_kordlet_access" in projectPayload(on, form("read"), initial, null), false);
  assert.equal(projectPayload(on, form("off"), initial, null).agent_kordlet_access, "off");
  // A new project sends a choice other than off; off is the controller's default.
  assert.equal("agent_kordlet_access" in projectPayload(null, form("off"), initial, null), false);
  assert.equal(projectPayload(null, form("read"), initial, null).agent_kordlet_access, "read");
});

test("the project list names the access, and a project the controller sent none for is off", () => {
  assert.equal(agentAccessLabel({ agent_kordlet_access: "read_message" }), "Read the board and message other cards’ agents");
  assert.equal(agentAccessLabel({ agent_kordlet_access: "read" }), "Read the board");
  assert.equal(agentAccessLabel({}), "Off");
  assert.equal(agentAccessLabel({ agent_kordlet_access: "write" }), "Off");
});

test("a card's chat shows which card's agent wrote a message to which, and marks an answer", () => {
  const incoming = { kind: "agent_message", text: "rebase on mine", agent_message: { direction: "in", from_card: "card-a", from_title: "Add the parser", to_card: "card-b", to_title: "Change decode_plan", reply_to: null } };
  assert.equal(agentMessageLabel(incoming), "The agent of “Add the parser” → this card’s agent");
  const answer = { kind: "agent_message", agent_message: { direction: "out", from_card: "card-b", to_card: "card-a", to_title: "Add the parser", reply_to: "amsg-1" } };
  assert.equal(agentMessageLabel(answer), "This card’s agent → the agent of “Add the parser” · reply");
  assert.equal(agentMessageLabel({ kind: "agent_message" }), "The agent of “another card” → this card’s agent");
});
