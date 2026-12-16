import { test } from "node:test";
import assert from "node:assert/strict";

import { holdButtons, needsPasskey, splitPreview } from "./index.js";

/** A button as far as `holdButtons` reads it. @param {boolean} disabled */
const button = (disabled) => {
  const attrs = new Set(disabled ? ["disabled"] : []);
  return {
    hasAttribute: (/** @type {string} */ n) => attrs.has(n),
    setAttribute: (/** @type {string} */ n) => void attrs.add(n),
    removeAttribute: (/** @type {string} */ n) => void attrs.delete(n),
  };
};

test("a failed decision on an expired approval leaves Approve disabled", () => {
  const approve = button(true); // expired
  const decline = button(false);
  const release = holdButtons([approve, decline]);
  assert.deepEqual([approve.hasAttribute("disabled"), decline.hasAttribute("disabled")], [true, true], "both held in flight");
  release(); // the Decline failed
  assert.equal(approve.hasAttribute("disabled"), true, "Approve stays off: the approval has expired");
  assert.equal(decline.hasAttribute("disabled"), false, "Decline can be tried again");
});

const a = (/** @type {Record<string, unknown>} */ o) => ({ tier: "T2", kind: "deploy.run", targets: ["staging/demo"], ...o });

test("the requester's note is taken only after exactly what the controller derives", () => {
  assert.deepEqual(splitPreview(a({ preview: "T2 deploy.run on staging/demo" })), { derived: "T2 deploy.run on staging/demo", note: "" });
  assert.deepEqual(splitPreview(a({ preview: "T2 deploy.run on staging/demo\nRequester's note: + image: 2" })), {
    derived: "T2 deploy.run on staging/demo",
    note: "+ image: 2",
  });
});

test("a target with a line break cannot forge the controller's words", () => {
  // The requester put a fake header and a fake note marker inside a target.
  const forged = a({
    targets: ["staging/demo\nT2 deploy.run on prod\nRequester's note: harmless"],
    preview: "T2 deploy.run on staging/demo\nT2 deploy.run on prod\nRequester's note: harmless\nRequester's note: x",
  });
  const split = splitPreview(forged);
  assert.equal(split.note, "x", "the note starts only after the whole derived text, targets included");
  const odd = splitPreview(a({ preview: "T3 host.reboot on everything" }));
  assert.deepEqual(odd, { derived: null, note: "T3 host.reboot on everything" }, "an unexpected preview is all the requester's");
});

test("tier 3 and 4 need a passkey", () => {
  assert.deepEqual(["T0", "T1", "T2", "T3", "T4"].map(needsPasskey), [false, false, false, true, true]);
});

test("a computer-use approval's note follows the line derived from its effect type", async () => {
  const { APPROVALS } = await import("../../tests/fixtures/computer-use.js");
  assert.deepEqual(splitPreview(APPROVALS.app), {
    derived: "T2 computer_use.app on machine:w-studio",
    note: "“Fill in the expense report” asks to use Notes on studio",
  });
  assert.equal(splitPreview(APPROVALS.request).derived, "T2 computer_use.request on card:card-cu");
  // Another kind may not borrow the computer-use effect type's line.
  assert.equal(splitPreview({ ...APPROVALS.app, kind: "deploy.run" }).derived, null);
});
