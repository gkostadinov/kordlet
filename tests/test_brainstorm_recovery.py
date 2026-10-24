"""A selected read-only brain may move hosts; its draft and authority cannot."""
from copy import deepcopy
import json
from datetime import datetime, timezone
import time
import unittest
from unittest.mock import patch

from swarmhub.brainstorm import BRAINSTORM_WAIT_SECONDS, get_brainstorms
from swarmhub.board import get_board
from swarmhub.controller import Controller, Conflict
from tests import test_brainstorm as fixtures


class BrainstormRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.f = fixtures.BrainstormTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)
        self.c, self.m = self.f.c, self.f.m
        self.f.config["projects"]["demo"]["max_attempts"] = 3
        self.c.register_worker({"id": "worker-two", "machine": "same-provider-peer", "projects": ["demo"], "harnesses": ["claude"]}, "worker-two")
        self.c.register_worker({"id": "codex-only", "machine": "different-provider", "projects": ["demo"], "harnesses": ["codex"]}, "codex-only")

    def create(self, key="draft", **extra):
        return self.m.create({"project": "demo", "idea": "Clarify a feature without implementing it", "brain_harness": "claude", "idempotency_key": key, **extra})

    def fail_job(self, job, result=None):
        value = result or {"ok": False, "summary": "Temporary provider connection failure", "error": "network",
            "data": {"failure": {"category": "network", "reason": "transport_unavailable"}}}
        return self.c.complete(job["worker_id"], {"job_id": job["id"], "lease_token": job["lease_token"], "result": value})

    def later_claim(self, worker, after):
        with patch("swarmhub.controller.time.time", return_value=after):
            self.c.heartbeat(worker, {})
            return self.c.claim(worker)["job"]

    def success(self, job, question=None):
        self.c.complete(job["worker_id"], {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "One selected brain produced a plan", "session_id": "provider-session-" + str(job["attempt"]),
            "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}, "brainstorm": {
                "summary": "Plan is ready", "questions": [question] if question else [], "plan": self.f.plan()}}}})

    def test_second_host_uses_same_harness_backoff_and_same_unchanged_round(self):
        draft = self.create(autopilot=True); job = self.c.claim("worker")["job"]
        prompt, revision = job["prompt"], draft["revision"]
        self.fail_job(job)
        queued = self.c.store.get("jobs", job["id"]); current = self.m.get(draft["id"])
        self.assertEqual((current["status"], current["revision"], current["active_job_id"]), ("thinking", revision, job["id"]))
        self.assertEqual((queued["harness"], queued["prompt"], queued["brainstorm_revision"]), ("claude", prompt, revision))
        self.assertEqual(len(queued["attempt_history"]), 1); self.assertNotIn("result_hash", queued)
        self.assertEqual(current["active_job"]["max_attempts"], 3)
        self.assertEqual(current["active_job"]["recovery_not_before"], queued["recovery_not_before"])
        self.assertIsNone(self.c.claim("worker-two")["job"]); self.assertIsNone(self.c.claim("codex-only")["job"])
        self.assertIsNone(self.later_claim("codex-only", queued["recovery_not_before"] + .01))
        retry = self.later_claim("worker-two", queued["recovery_not_before"] + .01)
        self.assertEqual((retry["id"], retry["attempt"], retry["harness"]), (job["id"], 2, "claude"))
        self.assertNotEqual(retry["lease_token"], job["lease_token"])
        self.success(retry)
        ready = self.m.get(draft["id"])
        self.assertEqual((ready["status"], ready["revision"]), ("ready", revision + 1))
        self.assertEqual(self.f.board.board()["cards"], [])
        self.assertTrue(all(saved["stage"] == "brainstorm" for saved in self.c.store.all("jobs")))

    def test_repeated_identical_failures_on_new_leases_consume_attempts_and_stop(self):
        draft = self.create(); original = self.c.claim("worker")["job"]
        self.fail_job(original)
        queued = self.c.store.get("jobs", original["id"])
        second = self.later_claim("worker-two", queued["recovery_not_before"] + .01)
        self.fail_job(second)
        queued = self.c.store.get("jobs", original["id"])
        self.assertEqual(queued["status"], "queued")
        third = self.later_claim("worker", queued["recovery_not_before"] + .01)
        self.assertEqual(third["attempt"], 3); self.fail_job(third)
        final = self.m.get(draft["id"])
        self.assertEqual((final["status"], final["revision"], final["active_job_id"]), ("blocked", 1, None))
        self.assertEqual(len(self.c.store.get("jobs", original["id"])["attempt_history"]), 2)
        self.assertIsNone(self.c.claim("worker")["job"])

    def test_lease_expiry_fences_old_completion_and_retries_selected_brain(self):
        draft = self.create(); first = self.c.claim("worker")["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", first["id"]); saved["lease_until"] = time.time() - 1; self.c.store.put("jobs", saved)
        self.c.tick(); queued = self.c.store.get("jobs", first["id"])
        self.assertEqual(queued["status"], "queued")
        retry = self.later_claim("worker-two", queued["recovery_not_before"] + .01)
        with self.assertRaises(PermissionError): self.success(first)
        self.assertEqual(self.m.get(draft["id"])["revision"], 0)
        self.success(retry); self.assertEqual(self.m.get(draft["id"])["status"], "ready")
        self.assertTrue(any(event["kind"] == "job.lease_expired" for event in self.c.store.events(run_id=first["run_id"])))

    def test_restart_preserves_retry_deadline_answers_revision_and_prompt(self):
        draft = self.create()
        question = {"id": "audience", "prompt": "Who is this for?", "type": "single_choice", "required": True,
            "options": [{"id": "team", "label": "Team"}, {"id": "public", "label": "Public"}]}
        first = self.c.claim("worker")["job"]; self.success(first, question)
        ready = self.m.get(draft["id"])
        round_two = self.m.message(draft["id"], {"answers": {"audience": "team"}, "revision": ready["revision"], "idempotency_key": "answer"})
        first = self.c.claim("worker")["job"]; self.fail_job(first)
        queued = self.c.store.get("jobs", first["id"])
        self.assertEqual(self.m.get(draft["id"])["messages"], round_two["messages"])
        self.c.store.close(); self.c = Controller(self.f.config, router=fixtures.NeverRouter()); self.f.c = self.c; self.f.board = get_board(self.c); self.m = get_brainstorms(self.c)
        restored = self.m.get(draft["id"])
        self.assertEqual((restored["revision"], restored["answers"], restored["plan"]), (round_two["revision"], {"audience": "team"}, round_two["plan"]))
        saved = self.c.store.get("jobs", first["id"])
        self.assertEqual((saved["prompt"], saved["brainstorm_wait_deadline"]), (queued["prompt"], queued["brainstorm_wait_deadline"]))
        with self.assertRaises(Conflict): self.m.commit(draft["id"], {"revision": restored["revision"], "idempotency_key": "must-not-commit"}, self.f.owner)
        retry = self.later_claim("worker-two", queued["recovery_not_before"] + .01); self.success(retry, question)
        final = self.m.get(draft["id"])
        self.assertEqual(final["answers"], {"audience": "team"}); self.assertEqual(final["revision"], round_two["revision"] + 1)
        self.assertEqual(self.f.board.board()["cards"], [])

    def test_first_queue_and_retry_queue_expire_without_any_available_worker(self):
        for retried in (False, True):
            draft = self.create(key="queue-" + str(retried))
            if retried:
                first = self.c.claim("worker")["job"]; self.fail_job(first)
            job = self.c.store.get("jobs", draft["active_job_id"])
            self.assertLessEqual(job["brainstorm_wait_deadline"] - time.time(), BRAINSTORM_WAIT_SECONDS)
            with patch("swarmhub.controller.time.time", return_value=job["brainstorm_wait_deadline"] + .01):
                self.c.tick()
            final = self.m.get(draft["id"])
            self.assertEqual(final["status"], "blocked"); self.assertIsNone(final["active_job_id"])
            self.assertIn("bounded wait", final["messages"][-1]["text"])

    def test_disabled_recovery_schema_unknown_integrity_and_authority_do_not_retry(self):
        failures = [
            {"ok": False, "summary": "Unknown provider result", "error": "agent_failed"},
            {"ok": False, "summary": "Read-only checkout changed", "error": "readonly_modified"},
            {"ok": False, "summary": "Invalid worker evidence: malformed response"},
            *[{"ok": False, "summary": "Safe failure", "data": {"failure": {"category": category, "reason": reason}}} for category, reason in
              (("configuration", "config_conflict"), ("authority", "permission_denied"), ("integrity", "source_mismatch"))],
            {"ok": True, "summary": json.dumps({"summary": "Invalid question schema", "questions": "bad", "plan": None}),
             "data": {"git": {"base_commit": "a" * 40, "head": "a" * 40}}}]
        for index, failure in enumerate(failures):
            draft = self.create(key="stop-" + str(index)); job = self.c.claim("worker")["job"]
            self.fail_job(job, failure)
            with self.subTest(index=index):
                self.assertEqual(self.m.get(draft["id"])["status"], "blocked")
                self.assertNotIn("attempt_history", self.c.store.get("jobs", job["id"]))
        self.f.config["projects"]["demo"]["recovery"] = {"enabled": False}
        draft = self.create(key="disabled"); job = self.c.claim("worker")["job"]; self.fail_job(job)
        self.assertEqual(self.m.get(draft["id"])["status"], "blocked")

    def test_disabling_queued_retry_or_cancelling_never_starts_new_work(self):
        draft = self.create(); job = self.c.claim("worker")["job"]; self.fail_job(job)
        self.f.config["projects"]["demo"]["recovery"] = {"enabled": False}; self.c.tick()
        self.assertEqual(self.m.get(draft["id"])["status"], "blocked"); self.assertIsNone(self.c.claim("worker-two")["job"])
        self.f.config["projects"]["demo"].pop("recovery")
        draft = self.create(key="cancel"); job = self.c.claim("worker")["job"]; self.fail_job(job)
        self.c.cancel(job["run_id"])
        with patch("swarmhub.controller.time.time", return_value=time.time() + 1000): self.c.tick()
        self.assertEqual(self.c.store.get("runs", job["run_id"])["status"], "cancelled")
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "cancelled")
        self.assertIsNone(self.c.claim("worker-two")["job"])

    def test_late_failure_for_old_revision_cannot_change_the_current_draft(self):
        draft = self.create(); job = self.c.claim("worker")["job"]
        raw = self.m._raw(draft["id"]); raw["revision"] += 1
        with self.c.store.transaction(): self.m._put(raw)
        before = deepcopy(self.m._raw(draft["id"]))
        with self.c.store.transaction(): self.m.failure(self.c.store.get("runs", job["run_id"]), {**job, "result": {"ok": False, "summary": "Late obsolete failure"}})
        self.assertEqual(self.m._raw(draft["id"]), before)

    def test_lost_retry_receipt_is_idempotent_after_restart_but_different_old_result_is_fenced(self):
        draft = self.create(); first = self.c.claim("worker")["job"]
        self.fail_job(first)
        self.c.store.close(); self.c = Controller(self.f.config, router=fixtures.NeverRouter()); self.f.c = self.c; self.m = get_brainstorms(self.c)
        self.assertTrue(self.fail_job(first)["idempotent"])
        with self.assertRaises(PermissionError):
            self.fail_job(first, {"ok": False, "summary": "Different late result", "error": "network"})
        queued = self.c.store.get("jobs", first["id"])
        retry = self.later_claim("worker-two", queued["recovery_not_before"] + .01)
        self.assertFalse(self.fail_job(retry).get("idempotent", False))
        self.assertEqual(self.c.store.get("jobs", first["id"])["status"], "queued")
        self.assertEqual(self.m.get(draft["id"])["revision"], 0)

    def test_legacy_queued_round_gets_original_creation_deadline_not_a_fresh_window(self):
        draft = self.create(); created = time.time() - BRAINSTORM_WAIT_SECONDS - 5
        with self.c.store.transaction():
            job = self.c.store.get("jobs", draft["active_job_id"]); job.pop("brainstorm_wait_deadline")
            job["created_at"] = datetime.fromtimestamp(created, timezone.utc).isoformat(); self.c.store.put("jobs", job)
        self.c.tick()
        saved = self.c.store.get("jobs", job["id"])
        self.assertAlmostEqual(saved["brainstorm_wait_deadline"], created + BRAINSTORM_WAIT_SECONDS, places=4)
        self.assertEqual(self.m.get(draft["id"])["status"], "blocked")

    def test_deadline_crossed_between_dispatch_checks_does_not_grant_a_new_lease(self):
        draft = self.create(); job = self.c.store.get("jobs", draft["active_job_id"])
        real = self.c._eligible; calls = 0
        def eligible(*args):
            nonlocal calls
            calls += 1
            if calls > 1:
                with patch("swarmhub.controller.time.time", return_value=job["brainstorm_wait_deadline"] + .01): return real(*args)
            return real(*args)
        with patch.object(self.c, "_eligible", side_effect=eligible): self.assertIsNone(self.c.claim("worker")["job"])
        self.assertEqual(self.c.store.get("jobs", job["id"])["attempt"], 0)
        with patch("swarmhub.controller.time.time", return_value=job["brainstorm_wait_deadline"] + .01): self.c.tick()
        self.assertEqual(self.m.get(draft["id"])["status"], "blocked")

    def test_project_single_attempt_limit_remains_stricter_than_the_global_cap(self):
        self.f.config["projects"]["demo"]["max_attempts"] = 1
        draft = self.create(); first = self.c.claim("worker")["job"]; self.fail_job(first)
        self.assertEqual(first["max_attempts"], 1); self.assertEqual(self.m.get(draft["id"])["status"], "blocked")
        self.assertNotIn("attempt_history", self.c.store.get("jobs", first["id"]))


if __name__ == "__main__": unittest.main()
