// A stop's words and buttons: the default and when it is taken, the primary "<default> now", Retry and Cancel.
import { test } from "node:test";
import assert from "node:assert/strict";

import {
  actBody,
  actPath,
  DIGEST_TITLE,
  defaultLine,
  digestFacts,
  digestSection,
  digestStops,
  durationWords,
  lastDigestLine,
  stopButtons,
  stopDefault,
  untilWords,
} from "./stops.js";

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

// ------------------------------------------------------------------------------------------------ the daily digest

const DAY_S = 86_400;

/**
 * The digest as `GET /api/v2/stops/digest` answers it at `NOW`: the recovery stop of `withDefault` open for three days
 * after four reminders, then a stop that names no default, open for five hours, and the last digest sent two hours ago.
 */
const digestAnswer = () => ({
  generated_at: new Date(NOW).toISOString(),
  count: 2,
  stops: [
    {
      wait_id: "wait-1",
      run_id: "run-1",
      class: "owner.decision",
      code: "recovery_stopped",
      headline: "Automatic recovery stopped",
      blocks: "This card",
      primary: { id: "default", label: "Start a repair turn now", tier: 0 },
      reminders: 4,
      open_for_s: 3 * DAY_S,
      default: { remedy: "repair_turn", label: "Start a repair turn", at_us: (NOW + 42 * MIN) * 1000 },
    },
    {
      wait_id: "wait-2",
      run_id: "run-2",
      class: "owner.unverifiable",
      code: "outcome_unconfirmed",
      headline: "The merge did not confirm",
      blocks: "This card's publication",
      primary: { id: "check_again", label: "Check again", tier: 0 },
      reminders: 2,
      open_for_s: 5 * 3600,
    },
  ],
  last: { id: "digest-2026-01-01", day: 20_454, sent_us: (NOW - 2 * 60 * MIN) * 1000, stops: ["wait-1", "wait-2"] },
  schedule: { hour: 8, utc_offset_minutes: 0 },
  next_at: new Date(NOW + 20 * 60 * MIN).toISOString(),
});

test("a length of time reads in minutes, hours and days", () => {
  assert.equal(durationWords(30), "under a minute");
  assert.equal(durationWords(42 * 60 + 59), "42 min");
  assert.equal(durationWords(5 * 3600 + 120), "5 h");
  assert.equal(durationWords(47 * 3600), "47 h");
  assert.equal(durationWords(3 * DAY_S + 3600), "3 days");
  for (const bad of [null, undefined, "3", -1, NaN, Infinity]) assert.equal(durationWords(bad), null, String(bad));
});

test("a digest stop says how long it has been open, the reminders sent and what it holds up", () => {
  const [first, second] = digestAnswer().stops;
  assert.equal(digestFacts(first), "Open for 3 days · 4 reminders sent · Holds up this card");
  assert.equal(digestFacts(second), "Open for 5 h · 2 reminders sent · Holds up this card's publication");
  assert.equal(digestFacts({ reminders: 1 }), "1 reminder sent", "what the entry does not know is left out");
  assert.equal(digestFacts({}), "");
});

test("the digest lists its stops oldest first with their default and their buttons, completed from the stops list", () => {
  const stops = { owner_stops: [withDefault(42 * MIN)] };
  const [first, second, ...rest] = digestStops(digestAnswer(), stops, NOW);
  assert.equal(rest.length, 0);
  assert.equal(first.id, "wait-1");
  assert.equal(first.title, "Automatic recovery stopped");
  assert.equal(first.why, "The tests failed twice the same way.", "the reason comes from the stop itself");
  assert.equal(first.facts, "Open for 3 days · 4 reminders sent · Holds up this card");
  assert.equal(first.next, "If nobody answers: Start a repair turn in 42 min.");
  assert.deepEqual(
    first.buttons.map((b) => [b.id, b.label, b.primary]),
    [
      ["default", "Start a repair turn now", true],
      ["retry", "Retry the step", false],
      ["cancel", "Cancel the run", false],
    ],
  );
  // A stop the stops list does not carry keeps its primary button and says nothing it does not know.
  assert.equal(second.id, "wait-2");
  assert.equal(second.why, "");
  assert.equal(second.next, null);
  assert.deepEqual(
    second.buttons.map((b) => b.id),
    ["check_again"],
  );
});

test("how long a digest stop has been open grows from when the digest was read", () => {
  const [first] = digestStops(digestAnswer(), null, NOW + DAY_S * 1000);
  assert.equal(first.facts, "Open for 4 days · 4 reminders sent · Holds up this card");
});

test("a digest entry without a wait id or a primary action is left out, and each stop is listed once", () => {
  const answer = digestAnswer();
  answer.stops.push({ wait_id: "", primary: { id: "x", label: "X" } }, { wait_id: "wait-3", primary: null });
  answer.stops.push({ ...answer.stops[0] });
  assert.deepEqual(
    digestStops(answer, null, NOW).map((s) => s.id),
    ["wait-1", "wait-2"],
  );
  assert.deepEqual(digestStops(null, null, NOW), []);
});

test("the section says when the last digest went, or that none has", () => {
  assert.equal(lastDigestLine(digestAnswer(), NOW), "The last digest went 2 h ago, with 2 stops.");
  const one = digestAnswer();
  one.last = { id: "digest-2026-01-01", sent_at: new Date(NOW - 30_000).toISOString(), stops: ["wait-1"] };
  assert.equal(lastDigestLine(one, NOW), "The last digest went just now, with 1 stop.");
  assert.equal(lastDigestLine({ ...digestAnswer(), last: null }, NOW), "No digest has gone yet.");
  assert.equal(lastDigestLine({ last: { id: "digest-x" } }, NOW), "A digest went earlier.");
  assert.equal(
    lastDigestLine({ last: { sent_us: (NOW + MIN) * 1000, stops: [] } }, NOW),
    "The last digest went just now, with 0 stops.",
    "a time ahead of this device's clock",
  );
});

test("the digest section has its title, its stops and the last digest, and none when the digest could not be read", () => {
  const section = digestSection(digestAnswer(), null, NOW);
  assert.equal(section?.title, DIGEST_TITLE);
  assert.equal(DIGEST_TITLE, "Still waiting after reminders");
  assert.equal(section?.stops.length, 2);
  assert.equal(section?.last, "The last digest went 2 h ago, with 2 stops.");
  const empty = digestSection({ stops: [], last: null }, null, NOW);
  assert.deepEqual(empty, { title: DIGEST_TITLE, stops: [], last: "No digest has gone yet." });
  for (const bad of [null, "x", {}, { stops: "no" }]) assert.equal(digestSection(bad, null, NOW), null);
});
