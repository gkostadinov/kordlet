import { test } from "node:test";
import assert from "node:assert/strict";

import { isolationText, powerText } from "./index.js";

test("power curves and isolation are said in words", () => {
  assert.equal(powerText([[20, 0.4], [40, 0.8]]), "20 cases: 40% · 40 cases: 80%");
  assert.equal(powerText([]), "No power test yet.");
  assert.match(isolationText("os_user"), /own OS user/);
  assert.match(isolationText("sandbox_only"), /bypass session could read it/);
  assert.equal(isolationText(null), "Isolation not recorded.");
});
