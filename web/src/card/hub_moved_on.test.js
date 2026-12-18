// How the hub at / (`hub/`) shows a merge whose branch moved on after testing (DEST-UPDATE-VIEW-01): the stopped merge
// reads as the change being brought up to date, not as a red failure, and the update task's start says what it does.

import { test } from "node:test";
import assert from "node:assert/strict";

import { cardState, movedOnLine } from "../../../hub/model.js";

const SUMMARY = "releases/v1.8.0 moved on after this change was tested, so nothing was published.";
const run = {
  target_branch: "releases/v1.8.0",
  jobs: [
    { id: "job-merge", stage: "merge", status: "failed", result: { ok: false, error: "destination_changed", summary: SUMMARY } },
    { id: "job-test", stage: "test", status: "failed", result: { ok: false, summary: "2 tests failed" } },
  ],
};

test("a merge whose branch moved on reads as being brought up to date", () => {
  const line = movedOnLine({ kind: "job.failed", data: { job_id: "job-merge", stage: "merge", summary: SUMMARY } }, run);
  assert.equal(line.tone, "attention");
  assert.equal(line.text, "releases/v1.8.0 moved on after testing — bringing the change up to date");
  assert.equal(line.detail, SUMMARY);
});

test("the update task's start says an agent merges the newer branch and fixes conflicts", () => {
  const line = movedOnLine({ kind: "destination_update.queued", data: { run_id: "run-2" } }, run);
  assert.equal(line.tone, "running");
  assert.match(line.text, /^Update task started: an agent merges the newer releases\/v1\.8\.0 in and fixes any conflicts/);
});

test("other failures keep their own lines", () => {
  assert.equal(movedOnLine({ kind: "job.failed", data: { job_id: "job-test", stage: "test", summary: "2 tests failed" } }, run), null);
  const other = { ...run, jobs: [{ id: "job-merge", stage: "merge", result: { ok: false, error: "merge_failed" } }] };
  assert.equal(movedOnLine({ kind: "job.failed", data: { job_id: "job-merge", stage: "merge", summary: "Push refused" } }, other), null);
  assert.equal(movedOnLine({ kind: "job.succeeded", data: { job_id: "job-merge" } }, run), null);
});

// DEST-UPDATE-01: a merge that found its branch moved while another change merged into it waits its turn; the card and
// the timeline say what it waits for instead of showing an update running.
test("a card whose update waits for another merge says so", () => {
  const card = { status: "blocked", ci_recovery: { status: "waiting", reason_code: "destination_update_waiting",
    summary: "Waiting for 'Other task' to merge into releases/v1.8.0, then this change is brought up to date" } };
  assert.deepEqual(cardState(card), { tone: "queued", label: "Waiting for another merge" });
  const updating = { status: "blocked", ci_recovery: { status: "queued", reason_code: "destination_update" } };
  assert.deepEqual(cardState(updating), { tone: "running", label: "Bringing up to date" });
});

test("the wait reads as waiting for the named task, then the update", () => {
  const line = movedOnLine({ kind: "destination_update.waiting", data: { target_branch: "releases/v1.8.0",
    waiting_for_title: "Other task", waiting_for_card_id: "card-2" } }, run);
  assert.equal(line.tone, "queued");
  assert.equal(line.text, "Waiting for 'Other task' to merge into releases/v1.8.0 first; then this change is brought up to date");
  const unnamed = movedOnLine({ kind: "destination_update.waiting", data: {} }, run);
  assert.equal(unnamed.text, "Waiting for another change to merge into releases/v1.8.0 first; then this change is brought up to date");
});
