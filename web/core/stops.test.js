// A stop's words and buttons: the default and when it is taken, the primary "<default> now", Retry and Cancel.
import { test } from "node:test";
import assert from "node:assert/strict";

import { actBody, actPath, defaultLine, stopButtons, stopDefault, untilWords } from "./stops.js";

const NOW = Date.UTC(2026, 0, 1, 12, 0, 0);
const MIN = 60_000;

/** A recovery stop that names a default taken `inMs` from now, as `GET /api/v2/stops` lists it. */
const withDefault = (/** @type {number} */ inMs) => ({
  id: "wait-1",
  run_id: "run-1",
  class: "owner.decision",
  code: "recovery_stopped",
  headline: "Automatic recovery stopped",
  because: "The tests failed twice the same way.",
  primary: { id: "default", label: "Start a repair turn now", tier: 0 },
  secondary: [
    { id: "retry", label: "Retry the step", tier: 0 },
    { id: "cancel", label: "Cancel the run", tier: 0 },
  ],
  default: { remedy: "repair_turn", label: "Start a repair turn", at_us: (NOW + inMs) * 1000 },
});

test("the time left to a default reads in minutes, hours and days", () => {
  assert.equal(untilWords(NOW + 30_000, NOW), "in under a minute");
  assert.equal(untilWords(NOW + 42 * MIN, NOW), "in 42 min");
  assert.equal(untilWords(NOW + 41 * MIN + 1, NOW), "in 42 min", "a started minute counts");
  assert.equal(untilWords(NOW + 60 * MIN, NOW), "in 1 h");
  assert.equal(untilWords(NOW + 125 * MIN, NOW), "in 2 h 5 min");
  assert.equal(untilWords(NOW + 3 * 24 * 60 * MIN, NOW), "in 3 days");
  assert.equal(untilWords(NOW, NOW), null, "a time that has come");
  assert.equal(untilWords(NOW - MIN, NOW), null);
});

test("a stop with a default says what happens and when", () => {
  const d = stopDefault(withDefault(42 * MIN), NOW);
  assert.deepEqual(d, {
    remedy: "repair_turn",
    label: "Start a repair turn",
    atUs: (NOW + 42 * MIN) * 1000,
    due: false,
    text: "Start a repair turn in 42 min",
  });
  assert.equal(defaultLine(withDefault(42 * MIN), NOW), "If nobody answers: Start a repair turn in 42 min.");
  // Due: the controller takes it on its next sweep.
  const due = stopDefault(withDefault(-MIN), NOW);
  assert.equal(due?.due, true);
  assert.equal(due?.text, "Start a repair turn shortly");
});

test("a stop without a default, or with a malformed one, says nothing more", () => {
  const plain = { ...withDefault(0), default: undefined };
  assert.equal(stopDefault(plain, NOW), null);
  assert.equal(defaultLine(plain, NOW), null);
  for (const bad of [null, "x", { label: "", at_us: 1 }, { label: "Retry", at_us: "soon" }, { label: "Retry" }]) {
    assert.equal(stopDefault({ ...plain, default: bad }, NOW), null, JSON.stringify(bad));
  }
});

test("a stop's buttons: the default now first, then Retry and Cancel, each acting through the stop's act route", () => {
  const buttons = stopButtons(withDefault(42 * MIN));
  assert.deepEqual(
    buttons.map((b) => [b.id, b.label, b.primary]),
    [
      ["default", "Start a repair turn now", true],
      ["retry", "Retry the step", false],
      ["cancel", "Cancel the run", false],
    ],
  );
  assert.deepEqual(actBody(buttons[0]), { action: "default" });
  assert.equal(actPath("wait/1 ?"), "/api/v2/stops/wait%2F1%20%3F/act");
});

test("at most two secondary buttons, each once, and none without a primary action", () => {
  const stop = withDefault(MIN);
  stop.secondary = [
    { id: "retry", label: "Retry the step", tier: 0 },
    { id: "retry", label: "Again", tier: 0 },
    { id: "default", label: "Dup of primary", tier: 0 },
    { id: "cancel", label: "Cancel the run", tier: 0 },
    { id: "extra", label: "Too many", tier: 0 },
  ];
  assert.deepEqual(
    stopButtons(stop).map((b) => b.id),
    ["default", "retry", "cancel"],
  );
  assert.deepEqual(stopButtons({ ...stop, primary: null }), []);
  assert.deepEqual(stopButtons(null), []);
});
