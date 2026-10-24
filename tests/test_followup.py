"""Follow-ups retain answers and errors without reopening cleaned source scope."""
from datetime import datetime, timedelta, timezone
import copy
import tempfile
import time
import unittest

from swarmhub.controller import ANSWER_QUEUE_SECONDS, Conflict, Controller
from swarmhub.store import now


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"],
                "source": "test", "reason": "local_fixture", "usage": {}}


class FollowupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.project = {"authorization": "Read local test fixture evidence only", "allowed_harnesses": ["codex", "claude"],
                        "planner_harness": "claude", "max_attempts": 2, "max_parallel": 2}
        self.config = {"data_dir": self.temp.name, "projects": {"demo": self.project,
                       "other": {"authorization": "Unrelated test project"}}}
        self.c = Controller(self.config, router=FirstRouter())
        self.addCleanup(lambda: self.c.store.close())

    def worker(self, name="codex-node", harnesses=None, projects=None, machine=None, capabilities=None):
        self.c.register_worker({"id": name, "machine": machine or name, "harnesses": harnesses or ["codex"],
                                "projects": projects or ["demo"], "capabilities": capabilities or [], "capacity": 1}, name)

    def history(self, status="completed"):
        run = self.c.submit({"project": "demo", "idea": "Implement a local feature", "idempotency_key": "history"})
        with self.c.store.transaction():
            for job in self.c.store.all("jobs", run["id"]):
                job.update(status="succeeded", worker_id="old-node", machine="old-machine", attempt=1,
                           result={"ok": True, "summary": "Historical source was verified", "session_id": "session-public-id",
                                   "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}},
                                   "artifacts": [{"id": "artifact-" + "c" * 32, "name": "actual-home.png", "kind": "image",
                                                  "machine": "old-machine", "sha256": "d" * 64}]})
                self.c.store.put("jobs", job)
            run.update(status=status, summary="Historical implementation completed and independently verified.",
                       base_commit="a" * 40, verified_commit="b" * 40)
            self.c.store.put("runs", run)
        return run

    def question(self, run, **body):
        return self.c.message(run["id"], {"text": "Which machine performed the work?", **body})

    def complete(self, job, ok=True, summary="The recorded machine was old-machine.", category=None):
        data = {"git": {"base_commit": "a" * 40, "head": "a" * 40}}
        if category:
            data["failure"] = {"category": category}
        return self.c.complete(job["worker_id"], {"job_id": job["id"], "lease_token": job["lease_token"],
                 "result": {"ok": ok, "summary": summary, "data": data}})

    def test_cleaned_historical_project_returns_durable_truth_without_checkout(self):
        self.worker(projects=["other"])
        run = self.history()
        original = copy.deepcopy(self.c.store.get("runs", run["id"]))
        response = self.question(run)
        job, msg = response["job"], response["message"]
        self.assertEqual(job["status"], "blocked")
        self.assertTrue(job["evidence_only"])
        self.assertEqual(job["attempt"], 0)
        self.assertEqual(job["dispatch"]["reason"], "no_enrolled_worker")
        self.assertEqual(msg["source"], "controller_evidence")
        self.assertEqual(msg["status"], "blocked")
        self.assertEqual(msg["job_id"], job["id"])
        self.assertIn("No agent was started", msg["text"])
        self.assertIn("No repository checkout was opened", msg["text"])
        self.assertIn("Source-cleanup and execution-enrollment restrictions remain in place", msg["text"])
        for fact in ("old-machine", "claude", "b" * 40, "actual-home.png", "d" * 64):
            self.assertIn(fact, msg["text"])
        self.assertEqual(self.c.store.get("runs", run["id"]), original)
        self.assertIsNone(self.c.claim("codex-node")["job"])
        state = self.c.get_run(run["id"])
        self.assertEqual(state["messages"][-1], msg)
        self.assertEqual(msg["in_reply_to"], state["messages"][-2]["id"])
        self.c.tick(); self.c.tick()
        self.assertEqual(sum(m.get("job_id") == job["id"] for m in self.c.get_run(run["id"])["messages"]), 1)

    def test_existing_queued_question_settles_once_after_restart(self):
        self.worker()
        run = self.history()
        job = self.question(run)["job"]
        self.c.register_worker({"id": "codex-node", "machine": "codex-node", "harnesses": ["codex"], "projects": ["other"]}, "codex-node")
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", job["id"])
            saved.pop("request_message_id")  # A job written by the previous release.
            self.c.store.put("jobs", saved)
        self.c.store.close()
        self.c = Controller(self.config, router=FirstRouter())
        self.c.tick()
        first = self.c.get_run(run["id"])
        self.c.tick()
        self.assertEqual(self.c.get_run(run["id"])["messages"], first["messages"])
        self.assertEqual(first["jobs"][-1]["status"], "blocked")
        self.assertEqual(first["messages"][-1]["in_reply_to"], first["messages"][-2]["id"])

    def test_removed_project_or_source_policy_only_yields_evidence(self):
        run = self.history()
        del self.config["projects"]["demo"]
        response = self.question(run)
        self.assertEqual(response["job"]["dispatch"]["reason"], "project_not_enrolled")
        self.assertEqual(response["job"]["status"], "blocked")
        self.assertEqual(response["message"]["source"], "controller_evidence")

    def test_removed_source_sync_does_not_silently_grant_new_checkout(self):
        self.worker()
        run = self.history()
        with self.c.store.transaction():
            run["source_context"] = {"github_repo": "owner/repo", "branch": "main"}
            self.c.store.put("runs", run)
        response = self.question(run)
        self.assertEqual(response["job"]["status"], "blocked")
        self.assertEqual(response["job"]["dispatch"]["reason"], "source_unavailable")
        self.assertEqual(response["job"]["attempt"], 0)
        self.assertIsNone(self.c.claim("codex-node")["job"])

    def test_unavailable_claude_falls_back_to_enrolled_codex_then_saves_linked_answer(self):
        self.worker()
        run = self.history()
        response = self.question(run)
        self.assertEqual(response["job"]["dispatch"]["reason"], "ready")
        job = self.c.claim("codex-node")["job"]
        self.assertEqual(job["stage"], "answer")
        self.assertEqual(job["requested_harness"], "claude")
        self.assertEqual(job["harness"], "codex")
        self.complete(job)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["status"], "completed")
        self.assertEqual(state["summary"], run["summary"])
        self.assertEqual(state["messages"][-1]["status"], "answered")
        self.assertEqual(state["messages"][-1]["source"], "agent")
        self.assertEqual(state["messages"][-1]["job_id"], job["id"])
        self.assertEqual(state["jobs"][-1]["dispatch"]["status"], "answered")

    def test_failover_cannot_relax_explicit_stage_machine_or_capability_scope(self):
        self.worker("pinned", ["codex"], machine="required-os", capabilities=["required-capability"])
        self.worker("elsewhere", ["claude"])
        self.project["stage_workers"] = {"answer": "pinned"}
        run = self.history()
        response = self.question(run)
        with self.c.store.transaction():
            job = self.c.store.get("jobs", response["job"]["id"])
            job["requirements"] = {"worker_id": "pinned", "machines": ["required-os"], "capabilities": ["required-capability"]}
            self.c.store.put("jobs", job)
        self.assertIsNone(self.c.claim("elsewhere")["job"])
        claimed = self.c.claim("pinned")["job"]
        self.assertEqual(claimed["harness"], "codex")
        self.assertEqual(claimed["requirements"], job["requirements"])

    def test_failover_opt_out_is_visible_and_never_dispatches_codex(self):
        self.worker()
        self.project["failover_harnesses"] = []
        run = self.history()
        response = self.question(run)
        self.assertEqual(response["job"]["status"], "blocked")
        self.assertEqual(response["job"]["dispatch"]["reason"], "harness_unavailable")
        self.assertIsNone(self.c.claim("codex-node")["job"])

    def test_auth_failure_retry_keeps_terminal_run_summary_and_persists_exhaustion(self):
        self.worker("claude-node", ["claude"])
        self.worker("codex-node", ["codex"])
        run = self.history()
        original = copy.deepcopy(self.c.store.get("runs", run["id"]))
        self.question(run)
        job = self.c.claim("claude-node")["job"]
        self.complete(job, False, "Claude login expired", "authentication")
        self.assertEqual(self.c.store.get("runs", run["id"]), original)
        retry = self.c.claim("codex-node")["job"]
        self.assertEqual(retry["attempt"], 2)
        self.assertEqual(retry["harness"], "codex")
        self.complete(retry, False, "Service unavailable", "network")
        state = self.c.get_run(run["id"])
        self.assertEqual(state["summary"], run["summary"])
        self.assertEqual(state["messages"][-1]["status"], "failed")
        self.assertIn("Service unavailable", state["messages"][-1]["text"])
        self.assertEqual(sum(m.get("job_id") == job["id"] for m in state["messages"]), 1)

    def test_completed_run_lease_expiry_retries_then_reports_exhaustion_and_fences_old_owner(self):
        self.worker()
        run = self.history()
        self.question(run)
        first = self.c.claim("codex-node")["job"]
        for attempt in (first,):
            with self.c.store.transaction():
                saved = self.c.store.get("jobs", attempt["id"])
                saved["lease_until"] = time.time() - 1
                self.c.store.put("jobs", saved)
        self.c.tick()
        with self.assertRaises(PermissionError):
            self.complete(first)
        retry = self.c.claim("codex-node")["job"]
        self.assertEqual(retry["attempt"], 2)
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", retry["id"])
            saved["lease_until"] = time.time() - 1
            self.c.store.put("jobs", saved)
        self.c.tick()
        state = self.c.get_run(run["id"])
        self.assertEqual(state["status"], "completed")
        self.assertEqual(state["summary"], run["summary"])
        self.assertEqual(state["messages"][-1]["status"], "failed")
        self.assertIn("attempt limit", state["messages"][-1]["text"])
        with self.assertRaises(Conflict):
            self.complete(retry)

    def test_retry_harness_uses_only_allowed_matching_scope(self):
        self.worker("pinned", ["claude"])
        self.worker("other-node", ["codex"])
        self.project["stage_workers"] = {"answer": "pinned"}
        self.project["failover_harnesses"] = ["codex", "claude"]
        run = self.history()
        self.question(run)
        first = self.c.claim("pinned")["job"]
        self.complete(first, False, "Login required", "authentication")
        saved = self.c.store.get("jobs", first["id"])
        self.assertEqual(saved["harness"], "claude")
        self.assertIsNone(self.c.claim("other-node")["job"])
        self.assertEqual(self.c.claim("pinned")["job"]["harness"], "claude")

    def test_offline_wait_is_visible_then_bounded_but_busy_queue_is_not_failed(self):
        self.worker()
        run = self.history()
        response = self.question(run)
        with self.c.store.transaction():
            worker = self.c.store.get("workers", "codex-node")
            worker["last_seen"] = 0
            self.c.store.put("workers", worker)
        self.assertEqual(self.c.get_run(run["id"])["jobs"][-1]["dispatch"]["reason"], "workers_offline")
        self.c.tick()
        self.assertEqual(self.c.store.get("jobs", response["job"]["id"])["status"], "queued")
        with self.c.store.transaction():
            job = self.c.store.get("jobs", response["job"]["id"])
            job["created_at"] = (datetime.now(timezone.utc) - timedelta(seconds=ANSWER_QUEUE_SECONDS + 1)).isoformat()
            self.c.store.put("jobs", job)
        self.c.tick()
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "blocked")
        self.assertEqual(self.c.get_run(run["id"])["messages"][-1]["source"], "controller_evidence")

    def test_busy_authorized_worker_keeps_question_queued_with_visible_wait(self):
        self.worker()
        run = self.history()
        first = self.question(run)["job"]
        self.c.claim("codex-node")
        second = self.question(run, text="Explain the source revision")["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", second["id"])
            saved["created_at"] = (datetime.now(timezone.utc) - timedelta(seconds=ANSWER_QUEUE_SECONDS + 1)).isoformat()
            self.c.store.put("jobs", saved)
        self.c.tick()
        state = self.c.get_run(run["id"])
        queued = next(j for j in state["jobs"] if j["id"] == second["id"])
        self.assertEqual(queued["status"], "queued")
        self.assertEqual(queued["dispatch"]["reason"], "workers_busy")
        self.assertEqual(self.c.store.get("jobs", first["id"])["status"], "running")

    def test_previously_silent_terminal_failure_gets_one_durable_error(self):
        self.worker()
        run = self.history()
        job = self.question(run)["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", job["id"])
            saved.update(status="blocked", result={"ok": False, "summary": "Old worker lease expired"})
            self.c.store.put("jobs", saved)
        self.c.tick(); self.c.tick()
        replies = [m for m in self.c.get_run(run["id"])["messages"] if m.get("job_id") == job["id"]]
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0]["status"], "failed")
        self.assertIn("Old worker lease expired", replies[0]["text"])

    def test_paused_dispatch_is_visible_without_model_or_silent_timeout(self):
        self.worker()
        run = self.history()
        self.c.control({"paused": True})
        response = self.question(run)
        self.assertEqual(response["job"]["dispatch"]["reason"], "controller_paused")
        self.assertEqual(response["job"]["status"], "queued")
        self.assertIsNone(self.c.claim("codex-node")["job"])

    def test_question_idempotency_survives_restart_and_returns_current_reply(self):
        self.worker()
        run = self.history()
        first = self.question(run, idempotency_key="one-question")
        self.assertEqual(self.question(run, idempotency_key="one-question")["job"]["id"], first["job"]["id"])
        self.c.store.close()
        self.c = Controller(self.config, router=FirstRouter())
        job = self.c.claim("codex-node")["job"]
        self.complete(job)
        replay = self.question(run, idempotency_key="one-question")
        self.assertEqual(replay["job"]["status"], "succeeded")
        self.assertEqual(replay["message"]["status"], "answered")
        with self.assertRaises(Conflict):
            self.question(run, text="A different question", idempotency_key="one-question")
        state = self.c.get_run(run["id"])
        self.assertEqual(len([j for j in state["jobs"] if j["stage"] == "answer"]), 1)
        self.assertEqual(len([m for m in state["messages"] if m["role"] == "user"]), 2)

    def test_immediate_summary_is_linked_and_idempotent_without_worker(self):
        run = self.history()
        response = self.question(run, text="summary", idempotency_key="summary-question")
        self.assertNotIn("job", response)
        self.assertEqual(response["message"]["source"], "controller_evidence")
        self.assertEqual(response, self.question(run, text="summary", idempotency_key="summary-question"))
        self.assertEqual(len(self.c.get_run(run["id"])["jobs"]), 1)


if __name__ == "__main__":
    unittest.main()
