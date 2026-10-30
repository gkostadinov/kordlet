"""Recovery transitions preserve receipts, authority and durable waits."""
import base64
from copy import deepcopy
import json
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.controller import Controller, single_step


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(item["id"] for item in workers)[0], "harness": job["harness"], "source": "fixture"}


class ControllerRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.project = {"authorization": "Only this isolated recovery fixture", "parallel_steps": True, "allowed_harnesses": ["codex", "claude"],
            "planner_harness": "codex", "review_harness": "claude", "max_attempts": 1, "max_repairs": 2,
            "completion_action": "verify", "test_commands": [["@python", "-m", "unittest"]],
            "recovery": {"enabled": True, "retry_after_s": 0}}
        self.config = {"data_dir": self.temp.name, "projects": {"demo": self.project}}
        self.c = Controller(self.config, router=FirstRouter()); self.addCleanup(lambda: self.c.store.close())
        self.worker("a", ["codex"]); self.worker("b", ["claude"])

    def worker(self, worker, harnesses):
        self.c.register_worker({"id": worker, "machine": worker, "projects": ["demo"], "harnesses": harnesses}, worker)

    def submit(self):
        return self.c.submit({"project": "demo", "idea": "Implement and verify a bounded feature", "base_commit": "a" * 40,
            "idempotency_key": "fixture", "external_plan": {"summary": "One task", "tasks": [
                {"id": "feature", "title": "Feature", "prompt": "Implement feature", "harness": "codex", "depends_on": []}]}})

    def finish(self, worker, job, result, git=True):
        if git: result.setdefault("data", {}).setdefault("git", {"base_commit": "a" * 40, "head": "a" * 40})
        return self.c.complete(worker, {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def quota(self, worker, job):
        return self.finish(worker, job, {"ok": False, "summary": "Provider unavailable", "data": {"failure": {"category": "quota"}}})

    def review(self):
        run = self.submit()
        impl = self.c.claim("a")["job"]; self.finish("a", impl, {"ok": True, "summary": "Implemented"})
        test = self.c.claim("a")["job"]
        self.finish("a", test, {"ok": True, "summary": "Trusted checks passed", "data": {"commands": [
            {"argv": self.project["test_commands"][0], "returncode": 0}]}})
        return run, self.c.claim("b")["job"]

    def test_a_review_answer_without_a_readable_verdict_is_reviewed_again(self):
        run, review = self.review()
        self.finish("b", review, {"ok": True, "summary": "Desktop review: not approved.\n\nBlocking issue: dead production code."})
        state = self.c.get_run(run["id"])
        self.assertEqual(state["recovery"]["status"], "queued")
        again = self.c.claim("a")["job"]  # another machine reviews it again
        self.assertEqual((again["id"], again["attempt"]), (review["id"], 2))
        self.assertEqual(again["attempt_history"][0]["result"]["error"], "review_verdict_unreadable")
        self.finish("a", again, {"ok": True, "summary": 'Reviewed every change.\n\n```json\n{"approved": true, "summary": "Looks right"}\n```'})
        self.assertEqual(self.c.get_run(run["id"])["status"], "completed")

    def test_a_step_the_worker_stopped_for_time_is_retried_with_twice_the_time(self):
        # On 2026-10-28 a 30-minute Orbit UI step ran out of time; the worker had stopped Claude itself,
        # yet recovery waited for a worker restart that never came and handed the task to the owner.
        run = self.submit()
        impl = self.c.claim("a")["job"]
        self.assertEqual(impl["limits"]["timeout_s"], 3600)  # one step does the whole card
        timeout = {"ok": False, "error": "timeout", "summary": "The worker stopped Codex after 1802 s because the step ran out of time.",
                   "data": {"agent_stopped": True}}
        self.finish("a", impl, deepcopy(timeout), git=False)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["recovery"]["status"], "queued", state["recovery"])
        again = self.c.claim("b")["job"]  # an Auto step may move to the other machine and harness
        self.assertEqual((again["id"], again["attempt"], again["limits"]["timeout_s"]), (impl["id"], 2, 7200))
        self.assertEqual(self.c.store.get("jobs", impl["id"])["outcome_reconciled_by"], "worker_stopped_agent")

    def test_a_timed_out_step_hands_its_finished_work_to_the_retry(self):
        # 2026-10-29: a step resolved every conflict, then ran out of time in a cold Rust build; its retry started over.
        run = self.submit()
        impl = self.c.claim("a")["job"]
        artifact = self.c.upload_artifact("a", {"job_id": impl["id"], "lease_token": impl["lease_token"], "name": "unfinished.bundle",
            "data": base64.b64encode(b"unfinished work").decode()})
        kept = {"base_commit": "a" * 40, "head": "b" * 40, "bundle": {"id": artifact["id"], "sha256": artifact["sha256"],
                "base_commit": "a" * 40, "head": "b" * 40}}
        self.finish("a", impl, {"ok": False, "error": "timeout", "summary": "The worker stopped Codex after 3602 s because the step ran out of time.",
                                "data": {"agent_stopped": True, "git": kept}})
        again = self.c.claim("b")["job"]
        self.assertEqual((again["id"], again["attempt"]), (impl["id"], 2))
        self.assertIn(kept["bundle"], again["workspace"]["bundles"])

    def test_a_plan_split_into_parts_becomes_one_step_whose_agent_runs_subagents(self):
        plan = {"summary": "Custom metric library", "tasks": [
            {"id": "store", "title": "Backend storage", "prompt": "Store metrics", "harness": "codex", "depends_on": []},
            {"id": "editor", "title": "Use them in the editor", "prompt": "Wire the editor", "harness": "codex", "depends_on": ["store"]},
            {"id": "docs", "title": "Docs", "prompt": "Document it", "harness": "codex", "depends_on": []}]}
        project = {k: v for k, v in self.project.items() if k != "parallel_steps"}
        combined = single_step(plan, project)
        self.assertEqual(len(combined["tasks"]), 1)
        task = combined["tasks"][0]
        self.assertEqual((task["title"], task["depends_on"]), ("Custom metric library", []))
        self.assertIn("subagents", task["prompt"])
        self.assertLess(task["prompt"].index("Store metrics"), task["prompt"].index("Wire the editor"))
        self.assertEqual(combined["planned_parts"], ["Backend storage", "Docs", "Use them in the editor"])
        self.assertEqual(single_step(plan, self.project), plan)  # the project opted into parallel steps
        apart = deepcopy(plan); apart["tasks"][2]["requirements"] = {"machines": ["windows"]}
        self.assertEqual(single_step(apart, project), apart)  # parts that need a different machine stay apart
        self.c.config["projects"]["demo"].pop("parallel_steps")
        self.c.submit({"project": "demo", "idea": "Add a custom metric library", "idempotency_key": "one-step"})
        planner = self.c.claim("a")["job"]
        self.assertEqual(planner["stage"], "plan")
        self.assertIn("Return ONE task", planner["prompt"])

    def lane_card(self, run, explicit):
        from swarmhub.board import get_board
        saved = self.c.store.get("runs", run["id"])
        saved.update(execution_mode="lane", card_id="card-" + run["id"][-8:])
        get_board(self.c)._put({"id": saved["card_id"], "project": "demo", "run_id": run["id"], "lane": "implement", "status": "implementing",
            "title": "Task", "description": saved["idea"], "created_at": saved["created_at"], "revision": 0, "autopilot": True,
            "assignee": {"harness": "codex"}, "assignment_explicit": explicit, "completion_action": "verify"})
        self.c.store.put("runs", saved)

    def test_an_owner_chosen_harness_survives_a_retry_and_auto_may_switch(self):
        for explicit, expected in ((True, "codex"), (False, "claude")):
            with self.subTest(explicit=explicit):
                self.c.store.close(); self.setUp()
                run = self.submit(); self.lane_card(run, explicit)
                impl = self.c.claim("a")["job"]
                self.finish("a", impl, {"ok": False, "error": "timeout", "summary": "The step ran out of time.", "data": {}}, git=False)
                with patch("swarmhub.controller.time.time", return_value=time.time() + 400):
                    self.c.heartbeat("a", {}); self.c.heartbeat("b", {})
                    self.c.tick()
                self.assertEqual(self.c.get_run(run["id"])["status"], "blocked")
                self.c.retry(run["id"], {"job_id": impl["id"], "idempotency_key": "owner-retry"})
                job = self.c.store.get("jobs", impl["id"])
                self.assertEqual((job["status"], job["harness"], job["limits"]["timeout_s"]), ("queued", expected, 7200))

    def test_an_auto_step_takes_a_free_machine_of_the_other_harness(self):
        for explicit in (False, True):
            with self.subTest(explicit=explicit):
                self.c.store.close(); self.setUp()
                self.submit(); self.assertEqual(self.c.claim("a")["job"]["stage"], "implement")  # the only Codex machine is now busy
                waiting = self.c.submit({"project": "demo", "idea": "A second bounded feature", "base_commit": "a" * 40,
                    "idempotency_key": "second", "external_plan": {"summary": "One task", "tasks": [
                        {"id": "other", "title": "Other", "prompt": "Implement the other feature", "harness": "codex", "depends_on": []}]}})
                if explicit:
                    self.lane_card(waiting, True)
                    self.assertIsNone(self.c.claim("b")["job"])  # the owner's Codex pick waits for Codex
                    continue
                taken = self.c.claim("b")["job"]
                self.assertEqual((taken["run_id"], taken["harness"]), (waiting["id"], "claude"))

    def test_a_timeout_whose_agent_may_still_run_still_waits_for_reconciliation(self):
        run = self.submit()
        impl = self.c.claim("a")["job"]
        self.finish("a", impl, {"ok": False, "error": "timeout", "summary": "The step ran out of time.", "data": {}}, git=False)
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["reason_code"], "source_outcome_reconciliation_required")
        self.assertIsNone(self.c.claim("a")["job"])

    def test_a_step_whose_harness_no_online_worker_offers_moves_to_one_that_is_offered(self):
        run = self.submit()
        job = next(j for j in self.c.store.all("jobs", run["id"]) if j["stage"] == "implement")
        job["harness"] = "claude"; self.c.store.put("jobs", job)
        stale = self.c.store.get("workers", "b"); stale["last_seen"] = 0; self.c.store.put("workers", stale)  # the only Claude machine is gone
        self.c.tick()
        self.assertEqual(self.c.store.get("jobs", job["id"])["harness"], "claude")
        later = time.time() + 601
        with patch("swarmhub.controller.time.time", return_value=later):
            self.c.heartbeat("a", {})  # the Codex machine stays online
            self.c.tick()
        moved = self.c.store.get("jobs", job["id"])
        self.assertEqual(moved["harness"], "codex")
        self.assertEqual(self.c.claim("a")["job"]["id"], job["id"])

    def test_a_busy_worker_that_offers_the_harness_is_waited_for(self):
        run = self.submit()
        job = next(j for j in self.c.store.all("jobs", run["id"]) if j["stage"] == "implement")
        job["harness"] = "claude"; self.c.store.put("jobs", job)
        with patch("swarmhub.controller.time.time", return_value=time.time() + 601):
            self.c.heartbeat("b", {})
            self.c.tick()
        self.assertEqual(self.c.store.get("jobs", job["id"])["harness"], "claude")

    def test_only_an_object_that_ends_the_answer_counts_as_a_verdict(self):
        from swarmhub.controller import structured
        self.assertEqual(structured({"summary": 'Prose first. {"approved": false, "summary": "Fix x"}'})["approved"], False)
        for text in ('{"approved": true} and then more prose', 'Config was {"tasks": 1} here.', "No verdict at all"):
            with self.assertRaises(ValueError): structured({"summary": text})

    def test_managed_default_static_optin_and_explicit_disable(self):
        self.project.pop("recovery"); run = self.submit()
        job = self.c.claim("a")["job"]; self.quota("a", job)
        self.assertNotIn("recovery", self.c.get_run(run["id"]))
        self.assertFalse(self.c._recovery_enabled(run))
        self.project["managed"] = True
        self.assertTrue(self.c._recovery_enabled(run))
        self.project["recovery"] = {"enabled": False}
        self.assertFalse(self.c._recovery_enabled(run))

    def test_infrastructure_retry_exceeds_legacy_attempt_limit_and_preserves_full_failure(self):
        run = self.submit(); job = self.c.claim("a")["job"]
        self.quota("a", job)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["cycle"], 0)
        self.assertEqual(state["recovery"]["status"], "queued")
        self.assertIn("Quota unavailable", state["recovery"]["summary"])
        retry = self.c.claim("b")["job"]
        self.assertEqual((retry["id"], retry["attempt"], retry["harness"]), (job["id"], 2, "claude"))
        self.assertEqual(retry["attempt_history"][0]["result"]["data"]["failure"]["category"], "quota")
        self.assertNotIn("dispatch_workspace", self.c.get_run(run["id"])["jobs"][-1])

    def test_first_wait_survives_restart_and_remains_free_until_worker_returns(self):
        run = self.submit(); job = self.c.claim("a")["job"]
        stale = self.c.store.get("workers", "b"); stale["last_seen"] = 0; self.c.store.put("workers", stale)
        self.quota("a", job)
        original = self.c.store.setting("recovery:" + run["id"])
        self.assertEqual(original["history"][0]["action"], "wait")
        self.c.store.close(); self.c = Controller(self.config, router=FirstRouter())
        future = time.time() + 20
        with patch("swarmhub.controller.time.time", return_value=future):
            self.worker("b", ["claude"]); self.c.tick()
        saved = self.c.store.setting("recovery:" + run["id"])
        self.assertEqual(saved["history"][0], original["history"][0])
        self.assertEqual(sum(item["applied"] for item in saved["history"]), 1)
        self.assertEqual(saved["waiting"], {})

    def test_active_workflow_defers_repair_without_rejecting_valid_completion(self):
        run, review = self.review()
        with self.c.lock, self.c.store.transaction():
            other = self.c._job(self.c.store.get("runs", run["id"]), "plan", "A conflicting pending stage", harness="codex")
        response = self.finish("b", review, {"ok": True, "summary": '{"approved":false,"summary":"Needs a source fix"}'})
        self.assertTrue(response["ok"])
        self.assertEqual(self.c.store.get("jobs", review["id"])["status"], "failed")
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["reason_code"], "workflow_jobs_active")
        state = self.c.store.setting("recovery:" + run["id"])
        self.assertFalse(any(item["applied"] for item in state["history"]))
        other["status"] = "cancelled"; self.c.store.put("jobs", other)
        for deferred in state["waiting"].values(): deferred["not_before"] = 0
        self.c.store.set_setting("recovery:" + run["id"], state); self.c.tick(); self.c.tick()
        repairs = [item for item in self.c.store.all("jobs", run["id"]) if item.get("recovery_action") == "repair"]
        self.assertEqual(len(repairs), 1)
        self.assertEqual(self.c.get_run(run["id"])["cycle"], 1)

    def test_pause_and_cancel_cannot_spend_recovery_or_start_new_source_attempt(self):
        run = self.submit(); job = self.c.claim("a")["job"]
        self.c.control({"paused": True}); self.quota("a", job)
        saved = self.c.store.setting("recovery:" + run["id"])
        self.assertFalse(any(item["applied"] for item in saved["history"]))
        self.assertIsNone(self.c.claim("b")["job"])
        self.c.cancel(run["id"]); self.c.control({"paused": False}); self.c.tick()
        self.assertEqual(self.c.get_run(run["id"])["status"], "cancelled")
        self.assertIsNone(self.c.claim("b")["job"])

    def test_disappeared_target_releases_routing_pin_without_changing_human_requirements(self):
        run = self.submit(); job = self.c.claim("a")["job"]; self.quota("a", job)
        self.worker("c", ["claude"])
        stale = self.c.store.get("workers", "b"); stale["last_seen"] = 0; self.c.store.put("workers", stale)
        self.c.tick()
        replacement = self.c.claim("c")["job"]
        self.assertIsNotNone(replacement)
        self.assertEqual(replacement["id"], job["id"])
        self.assertEqual(replacement["requirements"], {})
        self.assertEqual(sum(item["applied"] for item in self.c.store.setting("recovery:" + run["id"])["history"]), 1)

    def test_pre_git_dependency_test_failure_retries_same_pinned_source_without_code_cycle(self):
        run = self.submit(); impl = self.c.claim("a")["job"]; self.finish("a", impl, {"ok": True, "summary": "Implemented"})
        test = self.c.claim("a")["job"]
        original = deepcopy(test["workspace"])
        self.finish("a", test, {"ok": False, "summary": "Runtime executable missing", "data": {
            "failure": {"category": "dependency", "reason": "dependency_tool_missing"}}}, git=False)
        retry = self.c.claim("b")["job"]
        self.assertEqual((retry["stage"], retry["id"], retry["workspace"]), ("test", test["id"], original))
        self.assertEqual(self.c.get_run(run["id"])["cycle"], 0)

    def test_a_project_without_its_own_limit_gets_six_repairs_and_none_goes_past_ten(self):
        for limit, expected in ((None, 6), (2, 2), (50, 10)):
            with self.subTest(limit=limit):
                project = {key: value for key, value in self.project.items() if key != "max_repairs"}
                if limit is not None: project.update(max_repairs=limit, recovery={"enabled": True, "max_code_repairs": limit})
                self.assertEqual(self.c._recovery_policy(project)["max_code_repairs"], expected)

    def test_invalid_policy_stops_visibly_without_rolling_back_result(self):
        self.project["recovery"]["max_infrastructure_retries"] = "infinite"
        run = self.submit(); job = self.c.claim("a")["job"]
        self.assertTrue(self.quota("a", job)["ok"])
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "failed")
        public = self.c.get_run(run["id"])["recovery"]
        self.assertEqual(public["status"], "needs_owner")
        self.assertTrue(public["requires_owner"])

    def test_failed_step_with_unbundled_changes_still_recovers(self):
        # A failed agent uploads no bundle; its moved head is not a broken checkpoint.
        run = self.submit(); job = self.c.claim("a")["job"]
        self.finish("a", job, {"ok": False, "summary": "Agent failed (provider): You've hit your session limit", "data": {
            "failure": {"category": "quota"}, "git": {"base_commit": "a" * 40, "head": "b" * 40}}}, git=False)
        public = self.c.get_run(run["id"])["recovery"]
        self.assertNotEqual(public["reason_code"], "recovery_configuration_or_checkpoint_invalid")
        self.assertIn(public["status"], {"queued", "waiting"})

    def test_manual_review_finding_stops_for_owner_repair_in_implement(self):
        run, review = self.review()
        from swarmhub.board import get_board
        saved = self.c.store.get("runs", run["id"])
        saved.update(execution_mode="lane", card_id="manual-card", autopilot=False, requested_lane="review")
        get_board(self.c)._put({"id": "manual-card", "project": "demo", "run_id": run["id"], "lane": "review",
            "status": "reviewing", "title": "Manual task", "description": saved["idea"], "created_at": saved["created_at"],
            "revision": 0, "autopilot": False, "assignee": {"harness": "codex"}, "completion_action": "verify"})
        self.c.store.put("runs", saved)
        self.finish("b", review, {"ok": True, "summary": '{"approved":false,"summary":"Source change required"}'})
        state = self.c.get_run(run["id"])
        self.assertEqual((state["recovery"]["status"], state["recovery"]["next_action"]), ("needs_owner", "repair"))
        self.assertEqual(state["cycle"], 0)
        self.assertEqual(get_board(self.c)._raw("manual-card")["lane"], "review")
        self.assertFalse(any(item.get("recovery_action") == "repair" for item in state["jobs"]))

    def test_uncertain_implementation_and_vanished_queued_target_both_stop_boundedly(self):
        run = self.submit(); job = self.c.claim("a")["job"]
        self.finish("a", job, {"ok": False, "summary": "Cleanup not confirmed", "data": {
            "failure": {"category": "runtime", "reason": "completed_cleanup_failed"}}})
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["status"], "waiting")
        with patch("swarmhub.controller.time.time", return_value=time.time() + 301): self.c.tick()
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["status"], "needs_owner")
        self.assertEqual(self.c.store.get("jobs", job["id"])["attempt"], 1)

    def test_a_subscription_estimate_never_reaches_the_cost_limit(self):
        run = self.submit(); impl = self.c.claim("a")["job"]
        self.finish("a", impl, {"ok": True, "summary": "Implemented", "usage": {"total_cost_usd": 26}})
        test = self.c.claim("a")["job"]
        self.finish("a", test, {"ok": False, "summary": "Runtime missing", "data": {"failure": {"category": "dependency", "reason": "dependency_tool_missing"}}}, git=False)
        self.assertNotEqual(self.c.get_run(run["id"])["recovery"]["reason_code"], "cost_budget_exhausted")

    def test_successful_source_cost_counts_towards_later_recovery_limit(self):
        run = self.submit(); impl = self.c.claim("a")["job"]
        self.finish("a", impl, {"ok": True, "summary": "Implemented", "usage": {"total_cost_usd": 26, "billed_cost_usd": 26}})
        test = self.c.claim("a")["job"]
        self.finish("a", test, {"ok": False, "summary": "Runtime missing", "data": {"failure": {"category": "dependency", "reason": "dependency_tool_missing"}}}, git=False)
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["reason_code"], "cost_budget_exhausted")
        # The card names the limit, not a retry budget (2026-10-29 the Structure card said "used up its retry budget").
        from swarmhub.attention import _recovery_text
        self.assertIn("about $26.00 of its $25 cost limit", _recovery_text(self.c.store.get("runs", run["id"])))

    def test_missing_recovery_target_never_returns_to_known_bad_quota_pair_and_wait_is_finite(self):
        run = self.submit(); job = self.c.claim("a")["job"]; self.quota("a", job)
        stale = self.c.store.get("workers", "b"); stale["last_seen"] = 0; self.c.store.put("workers", stale)
        self.c.tick()
        self.assertIsNone(self.c.claim("a")["job"])
        queued = self.c.store.get("jobs", job["id"])
        self.assertEqual(queued["attempt"], 1)
        future = time.time() + 301
        with patch("swarmhub.controller.time.time", return_value=future): self.c.tick()
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["status"], "needs_owner")

    def test_old_completed_run_answer_recovery_cannot_gain_source_authority(self):
        run = self.submit()
        saved = self.c.store.get("runs", run["id"]); saved.update(status="completed", created_at="2000-01-01T00:00:00+00:00", cycle=5)
        self.c.store.put("runs", saved)
        self.config["evidence_answer_workers"] = ["a"]
        self.c.register_worker({"id": "a", "machine": "a", "projects": ["demo"], "harnesses": ["codex"],
            "evidence_answers": True, "evidence_harnesses": ["codex"]}, "a")
        with self.c.lock, self.c.store.transaction():
            question = self.c._job(saved, "answer", "Recorded context only", harness="codex", evidence_only=True)
            question.update(evidence_workers=["a"], evidence_context_sha256="d" * 64)
            self.c.store.put("jobs", question)
        answer = self.c.claim("a")["job"]
        self.assertEqual(answer["stage"], "answer")
        self.finish("a", answer, {"ok": False, "summary": "Cannot answer yet", "data": {"failure": {"category": "code", "reason": "finding"}}}, git=False)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["status"], "completed")
        self.assertEqual(state["recovery"]["stage"], "answer")
        self.assertEqual(self.c.claim("a")["job"]["stage"], "answer")
        self.assertEqual(sum(item["stage"] == "implement" for item in state["jobs"]), 1)

    def test_retarget_respects_narrow_recovery_provider_policy_and_busy_wait_bound(self):
        self.project["recovery"].update(allowed_harnesses=["claude"], failover_harnesses=["claude"])
        run = self.submit(); job = self.c.claim("a")["job"]; self.quota("a", job)
        stale = self.c.store.get("workers", "b"); stale["last_seen"] = 0; self.c.store.put("workers", stale)
        self.worker("c", ["codex"])
        self.c.tick()
        self.assertIsNone(self.c.claim("c")["job"])
        self.worker("b", ["claude"])
        other = self.c.submit({"project": "demo", "idea": "Other worker occupancy", "idempotency_key": "other", "brain_harness": "claude"})
        occupied = self.c.claim("b")["job"]
        # Model a capacity race after the recovery decision, before its lease.
        pending = self.c.store.get("jobs", job["id"])
        pending.update(recovery_not_before=0, recovery_target={"worker_id": "b", "harness": "claude"}, harness="claude")
        self.c.store.put("jobs", pending)
        if occupied and occupied["id"] == job["id"]:
            occupied.update(id="job-occupancy", run_id=other["id"], recovery_failure_id=None)
            self.c.store.put("jobs", occupied)
            pending["status"] = "queued"; self.c.store.put("jobs", pending)
        self.c.tick()
        held = self.c.store.get("jobs", job["id"])
        self.assertIn("recovery_queue_since", held)
        with patch("swarmhub.controller.time.time", return_value=time.time() + 301): self.c.tick()
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["status"], "needs_owner")

    def test_failed_implementation_repairs_same_dag_task_without_dropping_dependent_work(self):
        run = self.c.submit({"project": "demo", "idea": "Implement both dependent features", "base_commit": "a" * 40,
            "idempotency_key": "dag", "external_plan": {"summary": "Two tasks", "tasks": [
                {"id": "first", "title": "First", "prompt": "Implement first feature", "harness": "codex", "depends_on": []},
                {"id": "second", "title": "Second", "prompt": "Implement dependent feature", "harness": "codex", "depends_on": ["first"]}]}})
        first = self.c.claim("a")["job"]
        self.finish("a", first, {"ok": False, "summary": "A concrete code finding", "data": {"failure": {"category": "code"}}})
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["status"], "queued")
        repair = self.c.claim("a")["job"]
        self.assertEqual((repair["id"], repair["cycle"], repair["depends_on"]), (first["id"], 0, []))
        self.assertIn("Implement first feature", repair["prompt"])
        self.finish("a", repair, {"ok": True, "summary": "First task repaired"})
        second = self.c.claim("a")["job"]
        self.assertEqual((second["stage"], second["title"], second["depends_on"]), ("implement", "Second", [first["id"]]))
        self.assertFalse(any(item["stage"] == "test" for item in self.c.store.all("jobs", run["id"])))
        self.finish("a", second, {"ok": True, "summary": "Dependent task implemented"})
        self.assertEqual(self.c.claim("a")["job"]["stage"], "test")
        self.assertEqual(self.c.get_run(run["id"])["cycle"], 0)

    def test_parallel_steps_that_conflict_are_combined_by_a_new_step_and_tested_again(self):
        # 2026-10-29: two parallel steps both edited DESIGN_SYSTEM.md and the card stopped for the owner at Test.
        import base64
        def git_for(worker, job, head):
            metadata = self.c.upload_artifact(worker, {"job_id": job["id"], "lease_token": job["lease_token"],
                "name": job["id"] + ".bundle", "data": base64.b64encode(("source " + head).encode()).decode()})
            return {"base_commit": "a" * 40, "head": head * 40, "bundle": {
                "id": metadata["id"], "sha256": metadata["sha256"], "base_commit": "a" * 40, "head": head * 40}}
        run = self.c.submit({"project": "demo", "idea": "Add the attribute browser", "base_commit": "a" * 40,
            "idempotency_key": "parallel-conflict", "external_plan": {"summary": "Three steps", "tasks": [
                {"id": "model", "title": "Model", "prompt": "Build the model", "harness": "codex", "depends_on": []},
                {"id": "layout", "title": "Layout", "prompt": "Use it in layout", "harness": "codex", "depends_on": ["model"]},
                {"id": "project", "title": "Project", "prompt": "Use it in project", "harness": "codex", "depends_on": ["model"]}]}})
        first = self.c.claim("a")["job"]
        self.finish("a", first, {"ok": True, "summary": "Model built", "data": {"git": git_for("a", first, "b")}})
        leaves = {}
        for head in ("c", "d"):
            job = self.c.claim("a")["job"]
            self.finish("a", job, {"ok": True, "summary": job["title"] + " done", "data": {"git": git_for("a", job, head)}})
            leaves[job["id"]] = job
        test = self.c.claim("a")["job"]
        self.assertEqual(test["stage"], "test")
        self.finish("a", test, {"ok": False, "error": "authority_required",
            "summary": "Dependency merge conflict; requires repair: apps/desktop/DESIGN_SYSTEM.md",
            "data": {"failure": {"category": "configuration", "reason": "authority_required", "repair_code": False}}}, git=False)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["recovery"]["status"], "queued")
        self.assertFalse(state["recovery"]["requires_owner"])
        self.assertIn("Parallel steps changed the same lines; combining them", state["recovery"]["summary"])
        combine = self.c.claim("a")["job"]
        self.assertEqual((combine["stage"], combine["title"], combine["cycle"]), ("implement", "Combine parallel changes", 1))
        self.assertEqual([bundle["head"] for bundle in combine["workspace"]["bundles"]], ["c" * 40, "d" * 40])
        self.assertIn("Layout done", combine["prompt"]); self.assertIn("Project done", combine["prompt"])
        self.finish("a", combine, {"ok": True, "summary": "Combined", "data": {"git": git_for("a", combine, "e")}})
        retest = self.c.claim("a")["job"]
        self.assertEqual((retest["stage"], retest["cycle"]), ("test", 1))
        self.assertEqual([bundle["head"] for bundle in retest["workspace"]["bundles"]], ["e" * 40])

    def test_waiting_answer_recovery_never_backfills_failure_and_final_reply_is_single(self):
        run = self.submit()
        saved = self.c.store.get("runs", run["id"]); saved["status"] = "completed"
        self.c.store.put("runs", saved)
        self.config["evidence_answer_workers"] = ["a", "b"]
        self.c.register_worker({"id": "a", "machine": "a", "projects": ["demo"], "harnesses": ["codex"],
            "evidence_answers": True, "evidence_harnesses": ["codex"]}, "a")
        with self.c.lock, self.c.store.transaction():
            question = self.c._job(saved, "answer", "Recorded evidence only", harness="codex", evidence_only=True)
            question.update(evidence_workers=["a", "b"], evidence_context_sha256="e" * 64)
            self.c.store.put("jobs", question)
        first = self.c.claim("a")["job"]
        self.finish("a", first, {"ok": False, "summary": "Account unavailable", "data": {
            "failure": {"category": "authentication"}}}, git=False)
        self.c.tick(); self.c.tick()
        state = self.c.get_run(run["id"])
        replies = [message for message in state["messages"] if message.get("job_id") == question["id"]]
        self.assertEqual(replies, [])
        self.assertFalse(any(event["kind"] == "answer.failed" for event in state["events"]))
        public = next(item for item in state["jobs"] if item["id"] == question["id"])
        self.assertEqual(public["dispatch"]["reason"], "automatic_recovery_waiting")
        self.c.register_worker({"id": "b", "machine": "b", "projects": ["demo"], "harnesses": ["claude"],
            "evidence_answers": True, "evidence_harnesses": ["claude"]}, "b")
        with patch("swarmhub.controller.time.time", return_value=time.time() + 20):
            self.c.tick(); retry = self.c.claim("b")["job"]
        self.assertEqual(retry["id"], question["id"])
        self.finish("b", retry, {"ok": True, "summary": "Answered from the recorded evidence", "data": {"answer": {
            "source": "agent_evidence", "checkout": False, "tool_policy": "context_only", "context_sha256": "e" * 64}}}, git=False)
        self.c.tick()
        state = self.c.get_run(run["id"])
        replies = [message for message in state["messages"] if message.get("job_id") == question["id"]]
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0]["status"], "answered")
        self.assertFalse(any(event["kind"] == "answer.failed" for event in state["events"]))

    def test_two_failed_parallel_roots_repair_in_place_and_preserve_both_dependent_chains(self):
        tasks = [{"id": name, "title": name, "prompt": "Implement " + name, "harness": harness, "depends_on": deps}
                 for name, harness, deps in (("first", "codex", []), ("second", "codex", ["first"]),
                                             ("third", "claude", []), ("fourth", "claude", ["third"]))]
        run = self.c.submit({"project": "demo", "idea": "Implement every task in both chains", "base_commit": "a" * 40,
            "idempotency_key": "parallel-dag", "external_plan": {"summary": "Both chains", "tasks": tasks}})
        roots = [(worker, self.c.claim(worker)["job"]) for worker in ("a", "b")]
        self.assertEqual({item["title"] for _, item in roots}, {"first", "third"})
        for worker, item in roots:
            self.finish(worker, item, {"ok": False, "summary": "Concrete task finding", "data": {"failure": {"category": "code"}}})
        seen = set(); test = None
        for _ in range(8):
            for worker in ("a", "b"):
                item = self.c.claim(worker)["job"]
                if not item: continue
                if item["stage"] == "test":
                    test = item; break
                self.assertEqual(item["stage"], "implement")
                seen.add(item["title"])
                self.finish(worker, item, {"ok": True, "summary": "Original DAG task succeeded"})
            if test: break
        self.assertIsNotNone(test)
        self.assertEqual(seen, {"first", "second", "third", "fourth"})
        state = self.c.get_run(run["id"])
        self.assertEqual(state["cycle"], 0)
        self.assertEqual(sum(item["stage"] == "implement" for item in state["jobs"]), 4)

    def test_owner_repair_clears_only_source_notice_and_wait_without_resetting_automatic_history(self):
        self.project["max_repairs"] = 0
        run, review = self.review()
        self.finish("b", review, {"ok": True, "summary": '{"approved":false,"summary":"Source correction required"}'})
        self.assertEqual(self.c.get_run(run["id"])["recovery"]["status"], "needs_owner")
        ledger = self.c.store.setting("recovery:" + run["id"])
        ledger["waiting"][review["id"]] = {"failure_id": "source-wait", "not_before": 0}
        ledger["waiting"]["unrelated-question"] = {"failure_id": "question-wait", "not_before": 9999999999}
        self.c.store.set_setting("recovery:" + run["id"], ledger)
        history = deepcopy(ledger["history"])
        old = deepcopy(self.c.store.get("jobs", review["id"]))
        response = self.c.repair(run["id"], {"job_id": review["id"], "idempotency_key": "owner-repair-clear"})
        self.assertNotIn("recovery", self.c.get_run(run["id"]))
        saved = self.c.store.setting("recovery:" + run["id"])
        self.assertEqual(saved["history"], history)
        self.assertNotIn(review["id"], saved["waiting"])
        self.assertIn("unrelated-question", saved["waiting"])
        self.assertEqual(self.c.store.get("jobs", review["id"]), old)
        self.c.tick()
        implementation = self.c.claim("a")["job"]
        self.assertEqual(implementation["id"], response["job_id"])
        self.assertTrue(implementation["operator_repair"])
        self.assertNotIn("recovery", self.c.get_run(run["id"]))

    def test_owner_retry_clears_stale_notice_and_routing_but_keeps_other_attention_and_budgets(self):
        self.project["max_repairs"] = 0
        run = self.submit(); impl = self.c.claim("a")["job"]; self.finish("a", impl, {"ok": True, "summary": "Implemented"})
        test = self.c.claim("a")["job"]
        self.finish("a", test, {"ok": False, "summary": "A failed trusted check"})
        saved_job = self.c.store.get("jobs", test["id"])
        saved_job.update(recovery_failure_id="old-automatic-failure", recovery_target={"worker_id": "b", "harness": None},
                         recovery_not_before=time.time() + 3600, recovery_queue_since=time.time())
        self.c.store.put("jobs", saved_job)
        ledger = self.c.store.setting("recovery:" + run["id"])
        ledger["waiting"][test["id"]] = {"failure_id": "old-automatic-failure", "not_before": 0}
        self.c.store.set_setting("recovery:" + run["id"], ledger)
        history = deepcopy(ledger["history"])
        response = self.c.retry(run["id"], {"job_id": test["id"], "idempotency_key": "owner-retry-clear"})
        self.assertEqual(response["job_id"], test["id"])
        self.assertNotIn("recovery", self.c.get_run(run["id"]))
        resumed = self.c.claim("a")["job"] or self.c.claim("b")["job"]
        self.assertEqual((resumed["id"], resumed["attempt"]), (test["id"], 2))
        self.assertNotIn("recovery_target", resumed)
        self.assertEqual(self.c.store.setting("recovery:" + run["id"])["history"], history)
        self.assertNotIn(test["id"], self.c.store.setting("recovery:" + run["id"])["waiting"])
        # An explicit action on one failure must not erase a different question's notice.
        notice = {"job_id": "another-question", "status": "needs_owner", "requires_owner": True}
        current = self.c.store.get("runs", run["id"]); current["recovery"] = notice
        self.c.store.put("runs", current)
        with self.c.lock, self.c.store.transaction():
            self.c._clear_owner_recovery(current, resumed)
        self.assertEqual(self.c.get_run(run["id"])["recovery"], notice)


if __name__ == "__main__": unittest.main()
