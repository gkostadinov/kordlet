// What the hub at / (`hub/`) shows for a task change an answer proposed (CHAT-PROPOSALS-01): the controller's own
// lines, running work it stops called out, what became of it, and its timeline lines.

import { test } from "node:test";
import assert from "node:assert/strict";

import {
  pendingProposal,
  proposalLines,
  proposalHeading,
  proposalStatusText,
  proposalWarning,
  proposalEventLine,
} from "../../../hub/proposals.js";

const proposal = (extra = {}) => ({
  id: "prop-1",
  status: "pending",
  changes: [{ type: "move_step", job_id: "job-1", machine: "win-box" }],
  effects: [
    { text: "Move the running Implement from macbook to win-box", stops: false },
    { text: "Stops the running Implement on macbook — its work is kept, and it continues on win-box without spending an attempt", stops: true },
  ],
  stops_running: true,
  ...extra,
});

test("a pending proposal lists the controller's lines and calls out running work it stops", () => {
  const message = { id: "msg-1", role: "assistant", proposal: proposal() };
  assert.equal(pendingProposal(message)?.id, "prop-1");
  assert.deepEqual(proposalLines(message.proposal), [
    { text: "Move the running Implement from macbook to win-box", stops: false },
    { text: "Stops the running Implement on macbook — its work is kept, and it continues on win-box without spending an attempt", stops: true },
  ]);
  assert.equal(proposalHeading(message.proposal), "Proposed change · stops running work");
  assert.match(proposalWarning(message.proposal), /stops running work/);
  assert.match(proposalWarning(message.proposal), /Nothing happens until you apply/);
  assert.equal(proposalStatusText(message.proposal), "");

  const queued = proposal({ effects: [{ text: "Move the queued Implement to win-box", stops: false }], stops_running: false });
  assert.equal(proposalHeading(queued), "Proposed change");
  assert.equal(proposalWarning(queued), "");
  // Lines the controller did not write are not shown.
  assert.deepEqual(proposalLines({ effects: [null, { stops: true }, { text: "" }, { text: "Cancels the queued Review" }] }), [
    { text: "Cancels the queued Review", stops: false },
  ]);
});

test("a line that applies text carries that text in full, so the owner sees what Apply applies", () => {
  const rewrite = proposal({
    effects: [
      { text: "Replace the task text and plan again from Plan", stops: false, quote: "Fix the Safari login.\nKeep the session cookie." },
      { text: "Sends the note to the running Implement on macbook; it reads it at its next turn", stops: false, quote: "Use the new endpoint." },
      { text: "Cancels the queued Review", stops: false, quote: "" },
    ],
  });
  assert.deepEqual(proposalLines(rewrite), [
    { text: "Replace the task text and plan again from Plan", stops: false, quote: "Fix the Safari login.\nKeep the session cookie." },
    { text: "Sends the note to the running Implement on macbook; it reads it at its next turn", stops: false, quote: "Use the new endpoint." },
    { text: "Cancels the queued Review", stops: false },
  ]);
});

test("a decided proposal offers nothing to apply and says what became of it", () => {
  for (const status of ["applied", "refused", "cancelled"]) {
    assert.equal(pendingProposal({ proposal: proposal({ status }) }), null, status);
  }
  assert.equal(pendingProposal({ text: "no proposal" }), null);
  assert.equal(proposalStatusText(proposal({ status: "applied" })), "Applied");
  assert.equal(proposalStatusText(proposal({ status: "cancelled" })), "Dismissed");
  assert.equal(
    proposalStatusText(proposal({ status: "refused", reason: "win-box is offline" })),
    "Not applied — win-box is offline",
  );
});

test("applied and refused proposals appear in the timeline", () => {
  assert.deepEqual(proposalEventLine({ kind: "proposal.applied", data: { changes: ["move_step"], stops_running: true } }), {
    tone: "success",
    text: "You applied the proposed change · running work stopped",
  });
  assert.deepEqual(proposalEventLine({ kind: "proposal.applied", data: { changes: ["switch_agent", "add_note"], stops_running: false } }), {
    tone: "success",
    text: "You applied the proposed 2 changes",
  });
  assert.deepEqual(proposalEventLine({ kind: "proposal.refused", data: { reason: "The Implement has finished since this proposal was made" } }), {
    tone: "attention",
    text: "Proposed change not applied",
    detail: "The Implement has finished since this proposal was made",
  });
  assert.equal(proposalEventLine({ kind: "proposal.created", data: {} }), null);
  assert.equal(proposalEventLine({ kind: "proposal.cancelled", data: {} }), null);
  assert.equal(proposalEventLine({ kind: "job.started", data: {} }), null);
});
