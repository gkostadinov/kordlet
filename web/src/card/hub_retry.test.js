// How the hub at / (`hub/`) shows a failed attempt that Kordlet retried by itself (RETRY-DISPLAY-01): one calm line
// naming who failed, why in a few words and who retries; only a failure nothing retries stays red.

import { test } from "node:test";
import assert from "node:assert/strict";

import { failureWords, timelineRetries, passedOverLine, routeLabel } from "../../../hub/model.js";

const at = (second) => new Date(Date.UTC(2026, 11, 18, 10, 0, 0) + second * 1000).toISOString();
const ev = (id, second, kind, data) => ({ id, run_id: "run-1", kind, data, created_at: at(second) });
const machines = { "worker-win": "desk-win", "worker-mac": "laptop" };
const machineOf = (id) => machines[id] || id || "";
const SAFETY = "Agent failed (runtime): Context-only harness exposed or attempted a tool; answer rejected";
const isolation = { ok: false, summary: SAFETY, data: { failure: { category: "runtime", source: "isolation" } } };

test("a failure is named in a few plain words", () => {
  assert.equal(failureWords({ category: "runtime", source: "isolation" }), "safety check");
  assert.equal(failureWords(null, SAFETY), "safety check");
  assert.equal(failureWords({ category: "authentication" }), "sign-in failed");
  assert.equal(failureWords({}, "workspace routing discovery unauthorized (401)"), "sign-in failed");
  assert.equal(failureWords({ category: "model" }), "model not available");
  assert.equal(failureWords({ category: "quota" }), "usage limit reached");
  assert.equal(failureWords({ error: "agent_failed", category: "network" }), "network problem", "the category is more precise");
  assert.equal(failureWords({}, "Agent failed (sandbox): denied"), "blocked by the sandbox");
  assert.equal(failureWords({}, "something odd"), "");
  assert.equal(routeLabel("codex", "desk-win"), "Codex on desk-win");
  assert.equal(routeLabel("claude", ""), "Claude");
  assert.equal(routeLabel("", ""), "");
});

test("an answer that failed its safety check and was answered by another agent is one calm line", () => {
  const events = [
    ev(1, 0, "route.selected", { job_id: "job-a", worker_id: "worker-win", harness: "codex", reason: "instant_answer_dispatch" }),
    ev(2, 0, "job.started", { job_id: "job-a", worker_id: "worker-win", machine: "desk-win", stage: "answer", attempt: 1 }),
    ev(3, 1, "job.failed", { job_id: "job-a", stage: "answer", summary: SAFETY, harness: "codex", attempt: 1 }),
    ev(4, 1, "job.failover_queued", { job_id: "job-a", next_harness: "claude",
      previous: { worker_id: "worker-win", machine: "desk-win", harness: "codex", attempt: 1, reason: "worker_failure", result: isolation } }),
    ev(5, 1, "recovery.failover", { job_id: "job-a", reason: "agent_failed", category: "infra", target: { harness: "claude" } }),
    ev(6, 17, "job.started", { job_id: "job-a", worker_id: "worker-mac", machine: "laptop", stage: "answer", attempt: 2 }),
    ev(7, 30, "job.succeeded", { job_id: "job-a", stage: "answer", attempt: 2 }),
  ];
  const run = { id: "run-1", jobs: [{ id: "job-a", stage: "answer", status: "succeeded", attempt: 2, harness: "claude", worker_id: "worker-mac" }] };
  const lines = timelineRetries(events, run, machineOf);
  assert.deepEqual(lines.get(3), {
    tone: "attention",
    text: "Codex on desk-win couldn’t answer (safety check) — retrying with Claude on laptop",
    detail: SAFETY,
  });
  assert.equal(lines.get(4), null, "the requeue is told by the line");
  assert.equal(lines.get(5), null, "so is the recovery's failover");
  assert.ok(!lines.has(6) && !lines.has(7), "the later attempt keeps its own lines");
  // While the retry still waits for a machine, the line names the next agent only.
  const waiting = timelineRetries(events.slice(0, 5), { id: "run-1", jobs: [{ id: "job-a", stage: "answer", status: "queued", attempt: 1, harness: "claude" }] }, machineOf);
  assert.equal(waiting.get(3).text, "Codex on desk-win couldn’t answer (safety check) — retrying with Claude");
});

test("a plan whose sign-in failed and that ran again on the same agent says it retries", () => {
  const summary = "Agent failed (authentication): workspace routing discovery unauthorized (401)";
  const events = [
    ev(1, 0, "job.started", { job_id: "job-p", worker_id: "worker-win", machine: "desk-win", stage: "plan", attempt: 1 }),
    ev(2, 3, "job.failed", { job_id: "job-p", stage: "plan", summary, harness: "codex", attempt: 1 }),
    ev(3, 3, "recovery.retry", { job_id: "job-p", reason: "authentication", category: "infra" }),
  ];
  const run = { id: "run-1", jobs: [{ id: "job-p", stage: "plan", status: "queued", attempt: 1, harness: "codex" }] };
  const lines = timelineRetries(events, run, machineOf);
  assert.equal(lines.get(2).text, "Codex on desk-win couldn’t finish the plan (sign-in failed) — retrying automatically");
  assert.equal(lines.get(2).tone, "attention");
  assert.equal(lines.get(3), null);
  // Once the next attempt runs, the line names where.
  const later = [...events, ev(4, 20, "job.started", { job_id: "job-p", worker_id: "worker-mac", machine: "laptop", stage: "plan", attempt: 2 })];
  assert.equal(timelineRetries(later, run, machineOf).get(2).text,
    "Codex on desk-win couldn’t finish the plan (sign-in failed) — retrying with Codex on laptop");
});

test("only a failure with no retry after it keeps its red line", () => {
  const failed = ev(2, 3, "job.failed", { job_id: "job-i", stage: "implement", summary: "Agent failed (model): gone", harness: "codex", attempt: 2 });
  const done = { id: "run-1", jobs: [{ id: "job-i", stage: "implement", status: "failed", attempt: 2, harness: "codex" }] };
  assert.equal(timelineRetries([failed], done, machineOf).size, 0);
  // A retry the owner asked for follows a failure that needed them.
  const owner = ev(3, 60, "job.failover_queued", { job_id: "job-i", next_harness: "codex", previous: { reason: "operator_retry", harness: "codex" } });
  const requeued = { id: "run-1", jobs: [{ ...done.jobs[0], status: "queued" }] };
  assert.equal(timelineRetries([failed, owner], requeued, machineOf).size, 0);
  // A second failure of the retried attempt is red again; the first one names the retry.
  const first = ev(1, 0, "job.failed", { job_id: "job-i", stage: "implement", summary: "Agent failed (network): reset", harness: "codex", attempt: 1 });
  const retry = ev(1.5, 1, "recovery.retry", { job_id: "job-i", reason: "network" });
  const again = ev(1.7, 2, "job.started", { job_id: "job-i", worker_id: "worker-mac", machine: "laptop", stage: "implement", attempt: 2 });
  const lines = timelineRetries([first, retry, again, failed], { id: "run-1", jobs: [{ ...done.jobs[0], title: "Add the parser" }] }, machineOf);
  assert.equal(lines.get(1).text, "Codex couldn’t finish the implementation (network problem) — retrying with Codex on laptop · Add the parser");
  assert.ok(!lines.has(2), "the last failure stays red");
  // With the events cut short, the run's step still shows the retry: queued again after the failure.
  assert.equal(timelineRetries([failed], requeued, machineOf).get(2).text,
    "Codex couldn’t finish the implementation (model not available) — retrying automatically");
});

test("a restart on the current settings is not a failure", () => {
  const events = [
    ev(1, 0, "job.failed", { job_id: "job-r", stage: "review", summary: "Restart requested", harness: "codex", attempt: 1 }),
    ev(2, 0, "job.restart_queued", { job_id: "job-r", stage: "review", attempt: 1, reason: "owner_restart", harness: "codex", next_harness: "codex" }),
    ev(3, 5, "job.started", { job_id: "job-r", worker_id: "worker-mac", machine: "laptop", stage: "review", attempt: 2 }),
  ];
  const lines = timelineRetries(events, { id: "run-1", jobs: [{ id: "job-r", stage: "review", status: "running", attempt: 2, harness: "codex" }] }, machineOf);
  assert.deepEqual(lines.get(1), { tone: "running", text: "Review restarted on the current settings · Codex on laptop" });
  assert.equal(lines.get(2), null);
});

test("a claim that passed over a cautioned route says which and why", () => {
  const reason = "Codex on desk-win failed the context-only safety check recently; other eligible routes go first for up to 30 more minutes, or until it succeeds again";
  const line = passedOverLine({ worker_id: "worker-mac", passed_over: [{ worker_id: "worker-win", machine: "desk-win", harness: "codex", cause: "isolation", reason }] }, machineOf);
  assert.deepEqual(line, { tone: "muted", text: "Skipped Codex on desk-win (failed the safety check recently)", detail: reason });
  const signIn = passedOverLine({ passed_over: [{ worker_id: "worker-win", harness: "codex", cause: "authentication", reason: "r" }] }, machineOf);
  assert.equal(signIn.text, "Skipped Codex on desk-win (failed to sign in recently)");
  assert.equal(passedOverLine({ worker_id: "worker-mac" }), null);
  assert.equal(passedOverLine({ passed_over: [] }), null);
});
