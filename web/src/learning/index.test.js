import { test } from "node:test";
import assert from "node:assert/strict";

import {
  MODES,
  casesText,
  custodyModeText,
  custodyNotice,
  disarmedText,
  effectiveText,
  durationText,
  isolationText,
  observedLines,
  powerReportText,
  powerText,
  refusalText,
  volumeText,
} from "./index.js";

test("power curves and isolation are said in words", () => {
  assert.equal(powerText([[20, 0.4], [40, 0.8]]), "20 cases: 40% · 40 cases: 80%");
  assert.equal(powerText([]), "No power test yet.");
  assert.match(isolationText("os_user"), /own OS user/);
  assert.match(isolationText("sandbox_only"), /bypass session could read it/);
  assert.equal(isolationText(null), "Isolation not recorded.");
});

/** What the eval role observed in one scope, as `GET /api/v2/learning/scopes` carries it. */
const observed = {
  mode: "observe",
  requested: "shadow: refused, custody isolation is shared_user",
  cases: 12,
  dev: 8,
  gate: 3,
  sealed: 1,
  admitted: 6,
  regression_only: 2,
  pending: 3,
  refused: 1,
  v1_builtin: 4,
  replay_per_window: 7.6,
  min_cases: 20,
  est_days_to_decision: 21.4,
  weaknesses: 1,
  skipped_model_steps: 0,
  at_us: 1,
};

test("a scope's cases are said in words with the time to the first decision", () => {
  assert.equal(
    casesText(observed),
    "12 cases (8 to learn from, 3 held back for checking, 1 sealed) · about 3 weeks to the first decision",
  );
  assert.match(casesText({ ...observed, est_days_to_decision: 0 }), /enough cases for a first decision now$/);
  assert.match(casesText({ ...observed, est_days_to_decision: null }), /not enough cases yet/);
  assert.match(casesText({ cases: 0, est_days_to_decision: null }), /^No cases yet/);
  assert.equal(volumeText(observed), "8 replay cases every 4 weeks; the gate needs 20.");
  assert.equal(volumeText({ replay_per_window: 0.3, min_cases: 20 }), "Less than 1 replay case every 4 weeks; the gate needs 20.");
  assert.deepEqual([1, 5, 21.4, 90].map(durationText), ["about a day", "about 5 days", "about 3 weeks", "about 3 months"]);
});

test("every observed field is shown, and an observe-only scope says why", () => {
  const lines = observedLines(observed);
  assert.deepEqual(lines.slice(1), [
    "6 ready to replay · 3 waiting for a check · 2 for regression checks only · 1 not usable · 4 from v1 history (a baseline only)",
    "8 replay cases every 4 weeks; the gate needs 20.",
    "Only observing: Kordlet collects cases and changes nothing.",
    "You asked for shadow. It is refused: the cases held back for checking are not kept apart from sessions on this machine.",
    "1 weak spot found in the cases to learn from.",
  ]);
  assert.equal(refusalText("auto: not served by this release"), "You asked for auto. This release does not run it yet.");
  assert.equal(refusalText(null), "");
  assert.deepEqual(observedLines(null), ["Nothing observed yet."]);
  for (const line of lines) assert.doesNotMatch(line, /shared_user|regression_only|est_days/, "no raw field names");
});

test("without custody isolation the page says learning only observes, and why", () => {
  assert.match(custodyNotice({ custody: "shared_user" }), /only observes[\s\S]*no custody isolation[\s\S]*shadow and auto are refused/);
  assert.equal(custodyNotice({ custody: "isolated" }), "");
  assert.equal(custodyNotice({}), "");
});

test("the mode switch says what custody allows and how far the power test is from auto", () => {
  assert.match(custodyModeText("isolated"), /every mode may be set/);
  assert.match(custodyModeText("shared_user"), /only off and observe/);
  assert.match(custodyModeText(null), /not been checked[\s\S]*only off and observe/);
  assert.equal(
    powerReportText({ at_volume: 0.5, volume: 62.4, passes: false }, 0.8),
    "At 62 replay cases every 4 weeks the gate would see a real improvement 50% of the time (auto needs 80%).",
  );
  assert.match(powerReportText({ at_volume: 0.85, volume: 62.4, passes: true }, 0.8), /85% of the time \(enough for auto\)/);
  assert.match(powerReportText(null, 0.8), /No power test reported yet/);
  assert.deepEqual([...MODES], ["off", "observe", "shadow", "auto"]);
});

test("a scope's mode says what it runs as when that differs", () => {
  assert.equal(effectiveText({ mode: "auto", effective: "auto" }), "auto");
  assert.equal(effectiveText({ mode: "auto", effective: "observe" }), "auto (runs as observe)");
  assert.equal(effectiveText({ mode: "observe" }), "observe");
});

test("a canary monitor that cannot compare is said to be off", () => {
  assert.match(disarmedText(["time_to_done"]), /does not watch how long cards take/);
  assert.equal(disarmedText([]), "");
  assert.equal(disarmedText(undefined), "");
});
