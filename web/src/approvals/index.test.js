import { test } from "node:test";
import assert from "node:assert/strict";

import { needsPasskey, splitPreview } from "./index.js";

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
