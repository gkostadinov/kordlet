// What the hub at / (`hub/`) offers and says for restarting a running step on the current settings (RESTART-STEP-01).

import { test } from "node:test";
import assert from "node:assert/strict";

import { restartableSteps, restartStepLines, restartNoun } from "../../../hub/model.js";

const card = (step, extra = {}) => ({ id: "c-1", run_id: "run-1", lane: "implement", active_step: step, ...extra });

test("only a running plan, implementation or review of a live card can restart", () => {
  const running = (stage) => ({ id: "job-1", stage, status: "running", harness: "codex", worker_id: "w-mac" });
  for (const stage of ["plan", "implement", "review"]) {
    assert.deepEqual(restartableSteps(card(running(stage))).map((step) => step.id), ["job-1"], stage);
  }
  for (const stage of ["test", "merge", "deploy", "answer"]) {
    assert.deepEqual(restartableSteps(card(running(stage))), [], stage);
  }
  assert.deepEqual(restartableSteps(card({ ...running("implement"), status: "queued" })), [], "a queued step has nothing to restart");
  assert.deepEqual(restartableSteps(card(running("implement"), { read_only: true })), []);
  assert.deepEqual(restartableSteps(card(running("implement"), { lane: "done" })), []);
  assert.deepEqual(restartableSteps(card(running("implement"), { run_id: null })), []);
  // With the run loaded, each running agent step of it can restart on its own.
  const run = { id: "run-1", jobs: [running("implement"), { ...running("implement"), id: "job-2" }, { ...running("test"), id: "job-3" }] };
  assert.deepEqual(restartableSteps(card(null), run).map((step) => step.id), ["job-1", "job-2"]);
});

test("the restart confirmation says the work is kept and no attempt is spent", () => {
  const [implement, settings, finished] = restartStepLines({ stage: "implement" }, "Codex on macbook");
  assert.equal(
    implement,
    "Implement is running (Codex on macbook). It stops now, its unfinished changes are saved as a checkpoint, and it starts again from that checkpoint.",
  );
  assert.match(settings, /current execution settings/);
  assert.match(settings, /does not use up one of the step’s attempts/);
  assert.match(finished, /result is kept and it does not restart/);
  assert.equal(
    restartStepLines({ stage: "review" })[0],
    "Review is running. It stops now and starts again. A review changes no files, so nothing is lost.",
  );
  assert.equal(restartNoun("implement"), "implementation");
});
