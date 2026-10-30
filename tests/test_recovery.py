"""Deterministic recovery with durable histories, exact source and scoped fleet."""
from copy import deepcopy
import json
from pathlib import Path
import tempfile
import unittest

from swarmhub.recovery import classify_failure, decide_recovery


class RecoveryTests(unittest.TestCase):
    def setUp(self):
        self.run = {"id": "run-fixture", "project": "demo", "status": "failed", "created_at": 1000,
                    "base_commit": "a" * 40, "cycle": 0, "execution_mode": "lane", "autopilot": True}
        self.job = {"id": "job-review", "run_id": self.run["id"], "project": "demo", "stage": "review",
                    "status": "failed", "attempt": 1, "cycle": 0, "worker_id": "worker-a", "harness": "claude",
                    "execution_identity": "job-review:lease-1", "requirements": {}, "result": {"ok": False,
                    "summary": "Review found an actual layout problem", "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}}}}
        self.point = {"verified": True, "job_id": "job-test", "run_id": self.run["id"], "project": "demo", "stage": "test",
                      "cycle": 0, "succeeded": True, "base_commit": "a" * 40, "head": "b" * 40,
                      "bundle": {"id": "artifact-source", "sha256": "c" * 64, "base_commit": "a" * 40, "head": "b" * 40}}
        self.fleet = [self.candidate("worker-b", "codex")]

    def candidate(self, worker, harness, **changes):
        return {"worker_id": worker, "machine": worker, "harness": harness, "eligible": True, "healthy": True,
                "project": "demo", "stages": ["plan", "implement", "review", "answer"], "capabilities": [], **changes}

    def decide(self, **changes):
        facts = {"now": 1010, "candidates": self.fleet, "checkpoints": [self.point], **changes}
        return decide_recovery(self.run, self.job, **facts)

    def infrastructure(self, category="network", reason="transport_unavailable"):
        self.job["result"]["data"]["failure"] = {"category": category, "reason": reason}

    def applied(self, decision):
        return {**deepcopy(decision), "applied": True}

    def next_attempt(self):
        self.job["attempt"] += 1
        self.job["execution_identity"] = "job-review:lease-" + str(self.job["attempt"])

    def test_normalized_failures_separate_infrastructure_code_authority_and_integrity(self):
        cases = [("network", "transport", "infrastructure"), ("runtime", "process_start_failed", "infrastructure"),
                 ("dependency", "dependency_tool_missing", "infrastructure"),
                 ("dependency", "dependency_scope", "authority"), ("dependency", "dependency_lock_changed", "integrity"),
                 ("evidence", "transport_unavailable", "infrastructure"), ("evidence", "checksum_mismatch", "integrity"),
                 ("evidence", "review_evidence_unavailable", "integrity"), ("review", "findings", "code"),
                 ("context", "identity_mismatch", "integrity"), ("context", "invalid_context", "integrity")]
        for category, reason, expected in cases:
            with self.subTest(category=category, reason=reason):
                self.infrastructure(category, reason)
                self.assertEqual(classify_failure(self.job)["category"], expected)

    def test_auto_code_repair_reuses_exact_test_checkpoint_and_never_publishes(self):
        decision = self.decide()
        self.assertEqual((decision["action"], decision["budget"]), ("repair", "code"))
        self.assertEqual(decision["target"], {"worker_id": "worker-b", "harness": "codex", "stage": "implement"})
        self.assertEqual(decision["checkpoint"]["job_id"], "job-test")
        self.assertEqual(decision["checkpoint"]["bundle"], self.point["bundle"])
        self.assertNotIn("prompt", json.dumps(decision))
        self.assertFalse(decision["applied"])

    def test_repair_cannot_duplicate_after_restart_or_changed_polling_metadata(self):
        original = self.decide()
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "recovery.json"
            path.write_text(json.dumps([self.applied(original)]))
            restored = json.loads(path.read_text())
        self.job["result"]["summary"] = "A later poll includes different prose and timestamps"
        decision = self.decide(history=restored, now=1020)
        self.assertEqual(decision["action"], "none")
        self.assertEqual(decision["reason"], "failure_already_handled")
        self.assertEqual(decision["failure_id"], original["failure_id"])
        self.next_attempt()
        replacement = self.decide(history=restored)
        self.assertEqual(replacement["action"], "repair")
        self.assertNotEqual(replacement["failure_id"], original["failure_id"])
        self.assertEqual(replacement["evidence"]["counts"]["code"], 1)

    def test_a_subscription_cost_estimate_is_not_spend(self):
        # Claude prices subscription sessions at API rates; on 2026-10-29 such estimates alone stopped a task at "$26".
        self.job["result"]["usage"] = {"total_cost_usd": 1000}
        decision = self.decide()
        self.assertEqual(decision["action"], "repair")
        self.assertEqual(decision["evidence"]["observed_cost_usd"], 0)

    def test_review_findings_get_six_repair_rounds_by_default(self):
        # On 2026-10-29 three Orbit tasks stopped after two repairs while each review found fewer, narrower problems.
        self.run["cycle"] = self.job["cycle"] = self.point["cycle"] = 5
        self.assertEqual(self.decide()["action"], "repair")
        self.run["cycle"] = self.job["cycle"] = self.point["cycle"] = 6
        self.assertEqual(self.decide()["reason"], "code_repair_budget_exhausted")

    def test_parallel_steps_that_conflict_get_a_combining_step_not_an_owner_stop(self):
        # 2026-10-29: two parallel Orbit steps both edited DESIGN_SYSTEM.md and Test stopped for the owner.
        self.job.update(stage="test", result={"ok": False, "error": "authority_required",
            "summary": "Dependency merge conflict; requires repair: apps/desktop/DESIGN_SYSTEM.md",
            "data": {"failure": {"category": "configuration", "reason": "authority_required", "repair_code": False}}})
        self.assertEqual(classify_failure(self.job)["reason"], "dependency_merge_conflict")
        decision = self.decide(checkpoints=[])
        self.assertEqual((decision["action"], decision["budget"], decision["target"]["stage"]), ("repair", "code", "implement"))
        self.assertNotIn("checkpoint", decision)
        self.job.update(stage="implement", result={"ok": False, "error": "dependency_merge_conflict",
            "summary": "Dependency merge conflict; requires repair: conflict markers remain in a.txt",
            "data": {"failure": {"category": "code", "reason": "dependency_merge_conflict"}}})
        self.assertIn(self.decide(checkpoints=[])["action"], {"retry", "failover"})

    def test_a_step_the_worker_cancelled_itself_is_retried_but_an_owner_cancel_is_not(self):
        # A stopping worker reports "cancelled"; the owner's cancel marks the step cancelled instead of failed.
        self.job.update(stage="implement", result={"ok": False, "error": "cancelled",
            "summary": "Job cancelled; any local changes are retained for inspection."})
        self.assertEqual(classify_failure(self.job)["reason"], "worker_unavailable")
        self.assertIn(self.decide(checkpoints=[])["action"], {"retry", "failover"})
        self.job["status"] = "cancelled"
        self.assertEqual(classify_failure(self.job)["category"], "cancelled")
        self.job.update(status="failed", stage="merge")
        self.assertEqual(classify_failure(self.job)["reason"], "publication_reconciliation_required")

    def test_deferred_wait_is_reconsidered_without_consuming_budget(self):
        self.infrastructure()
        wait = self.decide(candidates=[])
        self.assertEqual((wait["action"], wait["budget"]), ("wait", None))
        restored = json.loads(json.dumps([wait, wait]))
        retry = self.decide(history=restored, now=1020)
        self.assertEqual(retry["action"], "failover")
        self.assertEqual(retry["evidence"]["counts"], {"code": 0, "infrastructure": 0, "replan": 0})
        finished = self.decide(history=[*restored, self.applied(retry)], now=1030)
        self.assertEqual(finished["action"], "none")

    def test_infrastructure_never_spends_or_resets_existing_code_repair_budget(self):
        self.run["cycle"] = 2
        self.job["cycle"] = self.point["cycle"] = 2
        self.infrastructure("dependency", "dependency_tool_missing")
        retry = self.decide(policy={"max_code_repairs": 2})
        self.assertEqual((retry["action"], retry["budget"]), ("failover", "infrastructure"))
        self.assertEqual(retry["evidence"]["counts"]["code"], 2)
        self.job["result"]["data"].pop("failure")
        self.assertEqual(self.decide(history=[self.applied(retry)], policy={"max_code_repairs": 2})["reason"], "failure_already_handled")
        self.next_attempt()
        self.assertEqual(self.decide(history=[self.applied(retry)], policy={"max_code_repairs": 2})["reason"], "code_repair_budget_exhausted")

    def test_repeated_fingerprint_and_source_without_progress_escalates_across_restart(self):
        first = self.applied(self.decide())
        self.next_attempt(); second = self.applied(self.decide(history=[first]))
        self.next_attempt()
        restored = json.loads(json.dumps([first, second]))
        stopped = self.decide(history=restored, policy={"max_identical_failures": 2})
        self.assertEqual(stopped["reason"], "no_source_or_failure_progress")
        self.job["result"]["data"]["git"]["head"] = "d" * 40
        self.point["head"] = self.point["bundle"]["head"] = "d" * 40
        advanced = self.decide(history=restored, policy={"max_identical_failures": 2})
        self.assertEqual(advanced["action"], "repair")
        self.assertEqual(advanced["evidence"]["counts"]["code"], 2)

    def test_bad_cross_run_cycle_head_missing_or_unverified_checkpoints_stop_repair(self):
        for change in ({"run_id": "another"}, {"project": "other"}, {"cycle": 1}, {"head": "d" * 40},
                       {"base_commit": "d" * 40}, {"verified": False}, {"succeeded": False}, {"bundle": None}):
            with self.subTest(change=change):
                point = {**deepcopy(self.point), **change}
                self.assertEqual(self.decide(checkpoints=[point])["reason"], "verified_exact_checkpoint_required")
        self.assertEqual(self.decide(checkpoints=[])["reason"], "verified_exact_checkpoint_required")
        conflicting = {**deepcopy(self.point), "job_id": "another-test"}
        self.assertEqual(self.decide(checkpoints=[self.point, conflicting])["reason"], "verified_exact_checkpoint_required")

    def test_manual_retries_infrastructure_in_current_lane_but_never_repairs_code(self):
        self.run["autopilot"] = False
        self.assertEqual(self.decide()["reason"], "manual_lane_code_action_required")
        self.infrastructure("evidence", "transport_unavailable")
        decision = self.decide()
        self.assertEqual(decision["action"], "failover")
        self.assertEqual(decision["target"]["stage"], "review")
        self.assertEqual(decision["budget"], "infrastructure")

    def test_authentication_and_quota_prefer_authorized_healthy_alternatives(self):
        for category in ("authentication", "quota", "runtime", "model", "sandbox"):
            with self.subTest(category=category):
                self.infrastructure(category, "specific_provider_code")
                current = self.candidate("worker-a", "claude")
                forbidden = self.candidate("unauthorized", "codex", eligible=False)
                unhealthy = self.candidate("unhealthy", "codex", healthy=False)
                decision = self.decide(candidates=[current, forbidden, unhealthy, *self.fleet])
                self.assertEqual(decision["target"]["worker_id"], "worker-b")
                self.assertEqual(decision["action"], "failover")
                self.assertEqual(self.decide(candidates=[current])["action"], "wait")

    def test_pins_capabilities_harness_policy_and_busy_workers_do_not_expand_scope(self):
        self.infrastructure()
        self.job["requirements"] = {"worker_id": "worker-c", "machines": ["mac"], "capabilities": ["gui"]}
        for candidate in (self.candidate("worker-b", "codex", machine="mac", capabilities=["gui"]),
                          self.candidate("worker-c", "codex", machine="win", capabilities=["gui"]),
                          self.candidate("worker-c", "codex", machine="mac")):
            self.assertEqual(self.decide(candidates=[candidate])["action"], "wait")
        matching = self.candidate("worker-c", "codex", machine="mac", capabilities=["gui"], busy=True)
        self.assertEqual(self.decide(candidates=[matching])["reason"], "eligible_worker_busy")
        matching["busy"] = False
        self.assertEqual(self.decide(candidates=[matching])["action"], "failover")
        self.assertEqual(self.decide(candidates=[matching], policy={"failover_harnesses": []})["action"], "wait")
        self.job["status"] = "queued"
        self.assertEqual(self.decide(candidates=[matching])["reason"], "stage_not_failed")

    def test_publication_integrity_and_authority_never_auto_repeat_or_weaken_checks(self):
        for reason in ("source_mismatch", "reference_mismatch", "signature_mismatch", "identity_mismatch"):
            self.infrastructure("integrity", reason)
            self.assertEqual(self.decide()["action"], "stop")
        self.infrastructure("dependency", "dependency_not_authorized")
        self.assertEqual(self.decide()["category"], "authority")
        self.infrastructure()
        for stage in ("merge", "deploy"):
            self.job["stage"] = stage
            self.assertEqual(self.decide()["reason"], "publication_reconciliation_required")
        self.job["stage"] = "review"; self.run["publication_attempted"] = True
        self.assertEqual(self.decide()["reason"], "publication_reconciliation_required")

    def test_expired_lease_requires_fence_and_source_outcome_reconciliation(self):
        self.infrastructure("lease", "lease_expired")
        self.assertEqual(self.decide()["reason"], "lease_reconciliation_required")
        self.job["lease_fenced"] = True
        self.assertEqual(self.decide()["action"], "failover")
        self.job["stage"] = "implement"
        self.assertEqual(self.decide()["reason"], "lease_reconciliation_required")
        self.job["outcome_reconciled"] = True
        self.assertEqual(self.decide()["action"], "failover")

    def test_transient_integrity_failures_are_rechecked_twice_then_stop(self):
        self.infrastructure("integrity", "checksum_mismatch")
        first = self.decide()
        self.assertEqual((first["action"], first["category"], first["budget"]), ("failover", "integrity", "infrastructure"))
        self.next_attempt(); second = self.decide(history=[self.applied(first)])
        self.assertEqual(second["action"], "failover")
        self.next_attempt()
        self.assertEqual(self.decide(history=[self.applied(first), self.applied(second)])["action"], "stop")

    def test_elapsed_observed_cost_and_wait_bounds_are_finite_without_invented_cost(self):
        self.infrastructure()
        self.assertEqual(self.decide(now=1000 + 72 * 3600)["reason"], "elapsed_budget_exhausted")
        self.run["recovery_clock_at"] = 72 * 3600  # an owner retry restarts the clock
        self.assertEqual(self.decide(now=1000 + 72 * 3600)["action"], "failover")
        self.run.pop("recovery_clock_at")
        self.run["observed_cost_usd"] = 25
        self.assertEqual(self.decide()["reason"], "cost_budget_exhausted")
        self.run.pop("observed_cost_usd")
        decision = self.decide()
        self.assertIsNone(decision["evidence"]["observed_cost_usd"])
        self.assertFalse(decision["evidence"]["cost_known"])
        wait = self.decide(candidates=[])
        self.assertEqual(self.decide(candidates=[], history=[wait], now=1310)["reason"], "eligible_worker_wait_budget_exhausted")

    def test_plan_replans_are_bounded_and_history_never_gets_execution_authority(self):
        self.job["stage"] = "plan"
        self.infrastructure("plan", "invalid_plan")
        first = self.decide()
        self.assertEqual((first["action"], first["budget"]), ("replan", "replan"))
        self.next_attempt()
        self.assertEqual(self.decide(history=[self.applied(first)])["reason"], "replan_budget_exhausted")
        self.run["history_only"] = True
        self.assertEqual(self.decide()["reason"], "history_execution_not_authorized")

    def test_inputs_and_private_failure_material_are_not_mutated_or_published(self):
        self.infrastructure("network", "transport_unavailable")
        self.job["result"]["summary"] = "PRIVATE transcript body and bearer credential"
        self.job["result"]["data"]["failure"]["headers"] = {"Authorization": "PRIVATE"}
        self.job["lease_token"] = "PRIVATE-bearer-lease-token"
        self.point["path"] = "/private/secret-file"
        original = deepcopy((self.run, self.job, self.point, self.fleet))
        decision = self.decide()
        self.assertNotIn("PRIVATE", json.dumps(decision))
        self.assertNotIn("secret-file", json.dumps(decision))
        self.assertEqual((self.run, self.job, self.point, self.fleet), original)
        for cost in (-1, float("nan"), float("inf"), True):
            self.run["observed_cost_usd"] = cost
            with self.subTest(cost=cost), self.assertRaises(ValueError): self.decide()

    def test_unknown_diagnostic_fields_are_not_exposed_as_reason_or_provider_code(self):
        self.infrastructure("integrity", "PRIVATE-credential-shaped-reason")
        self.job["result"]["data"]["failure"]["provider_code"] = "PRIVATE-provider-value"
        classification = classify_failure(self.job)
        decision = self.decide()
        self.assertEqual(classification["reason"], "integrity_failure")
        self.assertNotIn("PRIVATE", json.dumps(classification))
        self.assertNotIn("PRIVATE", json.dumps(decision))

    def test_completed_and_imported_history_questions_can_only_retry_the_answer_stage(self):
        self.run["status"] = "completed"; self.job["stage"] = "answer"
        for history in (False, True):
            if history:
                self.run.update(kind="session_history", history_only=True)
            for category in ("code", "test", "review", "plan"):
                with self.subTest(history=history, category=category):
                    self.infrastructure(category, "finding")
                    decision = self.decide()
                    self.assertEqual(decision["budget"], "infrastructure")
                    self.assertEqual(decision["target"]["stage"], "answer")
                    self.assertNotIn(decision["action"], {"repair", "replan"})
                    self.assertNotIn("checkpoint", decision)

    def test_uncertain_implementation_timeout_and_cleanup_failure_require_reconciliation(self):
        self.job["stage"] = "implement"
        for reason in ("timeout", "completed_cleanup_failed"):
            with self.subTest(reason=reason):
                self.infrastructure("runtime", reason)
                self.assertEqual(self.decide()["reason"], "source_outcome_reconciliation_required")
                self.job["outcome_reconciled"] = True
                self.assertEqual(self.decide()["budget"], "infrastructure")
                self.job.pop("outcome_reconciled")

    def test_new_history_questions_have_independent_elapsed_retry_and_cost_bounds(self):
        self.run.update(status="completed", created_at=1, cycle=3, observed_cost_usd=1000, kind="session_history", history_only=True)
        self.job.update(stage="answer", created_at=10000)
        self.infrastructure()
        first = self.decide(now=10001)
        self.assertEqual(first["budget"], "infrastructure")
        self.assertEqual(first["evidence"]["elapsed_s"], 1)
        self.assertIsNone(first["evidence"]["observed_cost_usd"])
        old = self.applied(first)
        self.job.update(id="job-new-question", execution_identity="job-new-question:lease-1", created_at=20000)
        second = self.decide(now=20001, history=[old], policy={"max_infrastructure_retries": 1})
        self.assertEqual(second["budget"], "infrastructure")
        self.assertEqual(second["evidence"]["counts"]["infrastructure"], 0)

    def test_old_cycles_and_completed_workflows_cannot_repair_historical_failures(self):
        self.run["cycle"] = 1
        self.assertEqual(self.decide()["reason"], "workflow_failure_superseded")
        self.run.update(cycle=0, status="completed")
        self.assertEqual(self.decide()["action"], "none")

    def test_distinct_healthy_fleet_alternative_is_tried_before_no_progress_stop(self):
        self.infrastructure("authentication", "login_expired")
        first = self.applied(self.decide())
        self.next_attempt(); self.job["worker_id"] = "worker-b"; self.job["harness"] = "codex"
        fresh = self.candidate("worker-c", "claude")
        decision = self.decide(history=[first], candidates=[*self.fleet, fresh], policy={"max_identical_failures": 1})
        self.assertEqual(decision["target"]["worker_id"], "worker-c")
        self.assertEqual(decision["budget"], "infrastructure")

    def test_infrastructure_budget_and_observed_attempt_costs_survive_restart_without_duplicate_counting(self):
        self.infrastructure()
        self.job["result"]["usage"] = {"total_cost_usd": 10, "billed_cost_usd": 10}
        first = self.applied(self.decide())
        self.next_attempt()
        self.job["result"]["usage"]["billed_cost_usd"] = 20
        history = json.loads(json.dumps([first, first]))
        stopped = self.decide(history=history)
        self.assertEqual(stopped["reason"], "cost_budget_exhausted")
        self.assertEqual(stopped["evidence"]["observed_cost_usd"], 30)
        self.assertFalse(stopped["evidence"]["cost_complete"])
        self.assertEqual(stopped["evidence"]["counts"]["infrastructure"], 1)
        self.job["result"].pop("usage")
        self.assertEqual(self.decide(history=history, policy={"max_infrastructure_retries": 1})["reason"], "infrastructure_budget_exhausted")

    def test_generic_review_executor_error_and_test_integrity_error_cannot_spend_code_budget(self):
        self.job["result"]["error"] = "WorkerError"
        self.assertEqual(self.decide()["budget"], "infrastructure")
        self.job["stage"] = "test"; self.job["harness"] = None
        self.job["result"]["error"] = "tests_modified_source"
        decision = self.decide()
        self.assertEqual((decision["action"], decision["category"], decision["budget"]), ("stop", "integrity", None))

    def test_lease_reconciliation_wait_is_bounded_and_unchanged_pinned_base_needs_no_bundle(self):
        self.infrastructure("lease", "lease_expired")
        wait = self.decide()
        self.assertEqual(self.decide(history=[wait], now=1310)["reason"], "lease_reconciliation_wait_budget_exhausted")
        self.job["result"]["data"].pop("failure")
        self.job["result"]["data"]["git"]["head"] = "a" * 40
        self.point.update(head="a" * 40, bundle=None)
        decision = self.decide()
        self.assertEqual(decision["action"], "repair")
        self.assertNotIn("bundle", decision["checkpoint"])


if __name__ == "__main__":
    unittest.main()
