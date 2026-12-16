import { test } from "node:test";
import assert from "node:assert/strict";

import {
  LEND_CHOICES,
  LOCKED_HINT,
  clockText,
  createScreenSender,
  idleText,
  lentText,
  localInputValue,
  nextClockTime,
  pickedTime,
  screenBody,
  screenLabel,
  screenRequest,
  screenStatus,
  showsDone,
} from "./screen.js";

/** A local time as wall seconds. */
const at = (y, mo, d, h, mi) => new Date(y, mo - 1, d, h, mi).getTime() / 1000;
const NOW_MS = at(2026, 12, 15, 9, 5) * 1000;
const NOW_S = NOW_MS / 1000;

test("each screen state has its board label", () => {
  assert.equal(screenLabel({ state: "free" }), "Free");
  assert.equal(screenLabel({ state: "owner_active" }), "Owner active");
  assert.equal(screenLabel({ state: "locked" }), "Locked");
  assert.equal(screenLabel({ state: "unknown" }), "Unknown");
  assert.equal(screenLabel({ state: "something new" }), "Unknown");
  assert.equal(screenLabel(null), "Unknown");
  assert.equal(screenLabel({ state: "in_use", card: { run_id: "run-1", job_id: "job-1", title: "Fix the login form" } }), "In use by Fix the login form");
  assert.equal(screenLabel({ state: "in_use", card: { run_id: "run-1", job_id: "job-1", title: "" } }), "In use by run-1");
  assert.equal(screenLabel({ state: "in_use", card: null }), "In use by a card");
  assert.equal(screenLabel({ state: "lent", lent: true, lent_until: at(2026, 12, 15, 14, 30) }, NOW_MS), "Lent until 14:30");
  assert.equal(screenLabel({ state: "lent", lent: true, lent_until: null }, NOW_MS), "Lent until taken back");
});

test("a lend's end reads as a short local time, with the date when it is not today", () => {
  assert.equal(clockText(at(2026, 12, 15, 14, 30), NOW_MS), "14:30");
  assert.equal(clockText(at(2026, 12, 15, 0, 5), NOW_MS), "00:05");
  assert.equal(clockText(at(2026, 12, 16, 8, 0), NOW_MS), "Dec 16, 08:00");
  assert.equal(clockText(at(2027, 1, 2, 18, 45), NOW_MS), "Jan 2, 18:45");
  assert.equal(lentText({ lent: false, lent_until: null }, NOW_MS), null);
  assert.equal(lentText({ lent: true, lent_until: null }, NOW_MS), "Lent until taken back");
  assert.equal(lentText({ lent: true, lent_until: at(2026, 12, 17, 9, 0) }, NOW_MS), "Lent until Dec 17, 09:00");
});

test("a card using a lent screen shows the card and keeps the lend in view; a locked screen says it is never used", () => {
  const inUse = screenStatus(
    { screen: { state: "in_use", card: { title: "Label the form" }, lent: true, lent_until: null, idle_threshold_s: 600 } },
    NOW_MS,
  );
  assert.deepEqual(inUse, {
    state: "in_use",
    label: "In use by Label the form",
    lend: "Lent until taken back",
    hint: null,
    idle: "Used after 10 min idle",
    lent: true,
  });
  const locked = screenStatus({ screen: { state: "locked", lent: true, lent_until: at(2026, 12, 15, 14, 30) } }, NOW_MS);
  assert.equal(locked?.label, "Locked");
  assert.equal(locked?.lend, "Lent until 14:30");
  assert.equal(locked?.hint, LOCKED_HINT);
  assert.equal(LOCKED_HINT, "A locked screen is never used.");
  const lent = screenStatus({ screen: { state: "lent", lent: true, lent_until: null } }, NOW_MS);
  assert.equal(lent?.label, "Lent until taken back");
  assert.equal(lent?.lend, null, "the label already says it");
  assert.equal(lent?.lent, true);
  const free = screenStatus({ screen: { state: "free", lent: false, idle_threshold_s: 3600 } }, NOW_MS);
  assert.deepEqual([free?.label, free?.lend, free?.lent, free?.idle], ["Free", null, false, "Used after 1 h idle"]);
  assert.equal(screenStatus({ screen: { state: "bogus" } })?.state, "unknown");
});

test("an older controller that answers no screen shows nothing", () => {
  assert.equal(screenStatus({ id: "worker-1" }), null);
  assert.equal(screenStatus({ id: "worker-1", screen: null }), null);
  assert.equal(screenStatus(null), null);
  assert.equal(idleText({}), null);
  assert.equal(idleText({ idle_threshold_s: 90 }), "Used after 90 s idle");
});

test("lending posts for one hour, until a picked time or until taken back, and take back posts its action", () => {
  assert.deepEqual(LEND_CHOICES.map((c) => c.value), ["hour", "time", "taken_back"]);
  assert.deepEqual(screenRequest("worker-1", { action: "lend", choice: "hour" }, NOW_S), {
    method: "POST",
    path: "/api/v2/machines/worker-1/screen",
    body: { action: "lend", until: NOW_S + 3600 },
  });
  assert.equal(screenRequest("worker 2/x", { action: "take_back" }, NOW_S).path, "/api/v2/machines/worker%202%2Fx/screen");
  assert.deepEqual(screenBody({ action: "lend", choice: "taken_back" }, NOW_S), { action: "lend", until: null });
  const until = at(2026, 12, 15, 14, 30);
  assert.deepEqual(screenBody({ action: "lend", choice: "time", until }, NOW_S), { action: "lend", until });
  assert.deepEqual(screenBody({ action: "lend", choice: "hour" }, NOW_S + 0.75), { action: "lend", until: NOW_S + 3600 }, "whole seconds");
  assert.deepEqual(screenBody({ action: "take_back" }, NOW_S), { action: "take_back" });
  assert.deepEqual(screenBody({ action: "idle_threshold", seconds: 900 }, NOW_S), { action: "idle_threshold", seconds: 900 });
  assert.deepEqual(screenBody({ action: "idle_threshold", seconds: null }, NOW_S), { action: "idle_threshold", seconds: null });
});

test("a lend that ends in the past, more than 7 days ahead or at no time, and a threshold out of range, are refused", () => {
  const lend = (/** @type {any} */ until) => () => screenBody({ action: "lend", choice: "time", until }, NOW_S);
  assert.throws(lend(NOW_S - 60), /in the future/);
  assert.throws(lend(NOW_S), /in the future/);
  assert.throws(lend(NOW_S + 7 * 86400 + 1), /within the next 7 days/);
  assert.doesNotThrow(lend(NOW_S + 7 * 86400));
  assert.throws(lend(Number.NaN), /Pick the time/);
  assert.throws(lend(undefined), /Pick the time/);
  assert.throws(lend("14:30"), /Pick the time/);
  assert.throws(() => screenBody(/** @type {any} */ ({ action: "lend", choice: "forever" }), NOW_S), /Unknown way to lend/);
  assert.throws(() => screenBody(/** @type {any} */ ({ action: "borrow" }), NOW_S), /Unknown screen action/);
  for (const seconds of [59, 86401, 600.5, Number.NaN]) {
    assert.throws(() => screenBody({ action: "idle_threshold", seconds }, NOW_S), /from 1 minute to 24 hours/, String(seconds));
  }
});

test("a picked time is read from the date-time input or a 24-hour clock time", () => {
  assert.equal(pickedTime("2026-12-15T14:30"), at(2026, 12, 15, 14, 30));
  assert.ok(Number.isNaN(pickedTime("")));
  assert.ok(Number.isNaN(pickedTime("2026-02-30T10:00")), "no such day");
  assert.ok(Number.isNaN(pickedTime("tomorrow")));
  assert.equal(localInputValue(at(2026, 1, 5, 7, 3) * 1000), "2026-01-05T07:03");
  assert.equal(nextClockTime("18:00", NOW_MS), at(2026, 12, 15, 18, 0), "later today");
  assert.equal(nextClockTime("8.30", NOW_MS), at(2026, 12, 16, 8, 30), "already past today: tomorrow");
  assert.equal(nextClockTime(" 9:05 ", NOW_MS), at(2026, 12, 16, 9, 5), "now is not ahead");
  for (const bad of ["24:00", "12:60", "noon", "", "1230"]) assert.ok(Number.isNaN(nextClockTime(bad, NOW_MS)), bad);
});

test("a change is done when the screen shows it", () => {
  assert.equal(showsDone({ action: "lend", until: null }, { lent: true, lent_until: null }), true);
  assert.equal(showsDone({ action: "lend", until: null }, { lent: true, lent_until: NOW_S + 60 }), false);
  assert.equal(showsDone({ action: "lend", until: NOW_S + 60 }, { lent: true, lent_until: NOW_S + 60.4 }), true);
  assert.equal(showsDone({ action: "lend", until: NOW_S + 60 }, { lent: false, lent_until: null }), false);
  assert.equal(showsDone({ action: "take_back" }, { lent: false }), true);
  assert.equal(showsDone({ action: "take_back" }, { lent: true }), false);
  assert.equal(showsDone({ action: "idle_threshold", seconds: null }, { idle_threshold_s: 600 }), true);
  assert.equal(showsDone({ action: "idle_threshold", seconds: 900 }, { idle_threshold_s: 600 }), false);
  assert.equal(showsDone({ action: "take_back" }, null), false);
});

/** A sender over a scripted controller: each call takes the next answer (a value, or an Error to throw). */
function scripted(/** @type {any[]} */ answers, nowMs = () => NOW_MS) {
  /** @type {{method: string, path: string, body: any, key: string}[]} */
  const calls = [];
  let n = 0;
  const sender = createScreenSender(
    async (method, path, o) => {
      calls.push({ method, path, body: o.body, key: o.key });
      const a = answers.shift();
      if (a instanceof Error) throw a;
      return a;
    },
    () => `key-${++n}`,
    nowMs,
  );
  return { sender, calls };
}

/** An error as the client raises it. */
const failure = (/** @type {number} */ status, message = "failed") => Object.assign(new Error(message), { status });

test("a lend whose answer was lost is sent again with the same key and body, and a confirmed one retires it", async () => {
  const until = NOW_S + 3600;
  const ok = { ok: true, worker_id: "worker-1", screen: { lent: true, lent_until: until, idle_threshold_s: 600 } };
  const { sender, calls } = scripted([new Error("The controller is unreachable"), failure(503), ok, ok]);
  await assert.rejects(sender.request("worker-1", { action: "lend", choice: "hour" }), /unreachable/);
  await assert.rejects(sender.request("worker-1", { action: "lend", choice: "hour" }), /failed/);
  assert.deepEqual(await sender.request("worker-1", { action: "lend", choice: "hour" }), ok.screen);
  assert.deepEqual(calls.map((c) => c.key), ["key-1", "key-1", "key-1"]);
  assert.ok(calls.every((c) => c.body.until === until && c.path === "/api/v2/machines/worker-1/screen"));
  assert.equal(sender.unconfirmed, 0);
  await sender.request("worker-1", { action: "lend", choice: "hour" });
  assert.equal(calls[3].key, "key-2", "a confirmed lend is done: the next one is a new request");
});

test("a second tap while a change is in flight waits for the same request", async () => {
  /** @type {(v: any) => void} */
  let answer = () => {};
  const calls = [];
  const sender = createScreenSender(
    (method, path, o) => {
      calls.push(o.key);
      return new Promise((r) => (answer = r));
    },
    () => "only-key",
    () => NOW_MS,
  );
  const first = sender.request("worker-1", { action: "take_back" });
  const second = sender.request("worker-1", { action: "take_back" });
  assert.equal(first, second);
  await Promise.resolve();
  await Promise.resolve();
  answer({ ok: true, worker_id: "worker-1", screen: { lent: false, lent_until: null } });
  assert.deepEqual(await first, { lent: false, lent_until: null });
  assert.deepEqual(calls, ["only-key"]);
});

test("an answer that does not show the change, or names another machine, is refused and keeps the key", async () => {
  const { sender, calls } = scripted([
    { ok: true, worker_id: "worker-1", screen: { lent: true, lent_until: null } },
    { ok: true, worker_id: "worker-2", screen: { lent: false } },
    { ok: true, worker_id: "worker-1", screen: { lent: false, lent_until: null } },
  ]);
  await assert.rejects(sender.request("worker-1", { action: "take_back" }), /not confirmed/);
  await assert.rejects(sender.request("worker-1", { action: "take_back" }), /not confirmed/);
  await sender.request("worker-1", { action: "take_back" });
  assert.deepEqual(calls.map((c) => c.key), ["key-1", "key-1", "key-1"]);
});

test("a refusal, a read that shows the change done or a lend that ran out starts a new request", async () => {
  const { sender, calls } = scripted([failure(409, "conflict"), failure(503), failure(503)]);
  await assert.rejects(sender.request("worker-1", { action: "lend", choice: "taken_back" }), /conflict/);
  await assert.rejects(sender.request("worker-1", { action: "lend", choice: "taken_back" }));
  sender.observe({ id: "worker-1", screen: { state: "free", lent: false } });
  assert.equal(sender.unconfirmed, 1, "a read that does not show the lend leaves it unconfirmed");
  sender.observe({ id: "worker-1", screen: { state: "lent", lent: true, lent_until: null } });
  assert.equal(sender.unconfirmed, 0);
  assert.deepEqual(calls.map((c) => c.key), ["key-1", "key-2"]);

  let now = NOW_MS;
  const late = scripted([failure(503), failure(503)], () => now);
  const until = NOW_S + 120;
  await assert.rejects(late.sender.request("worker-1", { action: "lend", choice: "time", until }));
  now = (until + 1) * 1000;
  await assert.rejects(late.sender.request("worker-1", { action: "lend", choice: "time", until }), /in the future/);
  assert.equal(late.calls.length, 1, "a lend that ran out is not sent again");
  assert.equal(late.sender.unconfirmed, 0);
});

test("an invalid change is refused before anything is sent", async () => {
  const { sender, calls } = scripted([]);
  await assert.rejects(sender.request("worker-1", { action: "lend", choice: "time", until: Number.NaN }), /Pick the time/);
  await assert.rejects(sender.request("worker-1", { action: "idle_threshold", seconds: 5 }), /1 minute/);
  assert.equal(calls.length, 0);
  assert.equal(sender.unconfirmed, 0);
});
