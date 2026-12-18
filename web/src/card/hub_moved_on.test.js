// How the hub at / (`hub/`) shows a merge whose branch moved on after testing (DEST-UPDATE-VIEW-01): the stopped merge
// reads as the change being brought up to date, not as a red failure, and the update task's start says what it does.

import { test } from "node:test";
import assert from "node:assert/strict";

import { movedOnLine } from "../../../hub/model.js";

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
