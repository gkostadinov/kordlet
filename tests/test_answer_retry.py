"""Question recovery preserves its conversation and source identity."""
import copy
import tempfile
import time
import unittest

from swarmhub.controller import Conflict, Controller
from swarmhub.session_history import SessionHistory


class Reader:
    def __init__(self, item): self.item = item
    def list_page(self, **kwargs): return {"items": [copy.deepcopy(self.item)], "next_cursor": None}


class AnswerRetryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(); self.addCleanup(temporary.cleanup)
        self.config = {"data_dir": temporary.name, "projects": {"demo": {
            "authorization": "Private question fixture", "history_only": True,
            "allowed_harnesses": ["codex"], "history_directories": [
                {"machine": "macbook", "path": "/home/user/project", "subtree": False},
                {"machine": "macbook", "path": "/home/user/project/approved", "subtree": False}]}},
            "worker_tokens": {"reader": "/private/fixture-reader.key"},
            "session_history": {"enabled": True, "answer_workers": ["reader"]},
            "history_worker_projects": {"reader": ["demo"]}}
        self.c = Controller(self.config); self.addCleanup(self.c.store.close)
        self.c.store.put("nodes", {"id": "reader", "machine": "macbook", "projects": [], "enabled": True})
        self.c.store.put("workers", {"id": "reader", "machine": "macbook", "projects": [], "capacity": 1,
            "harnesses": ["codex"], "evidence_answers": True, "evidence_harnesses": ["codex"],
            "private_history": True, "private_history_node": "macbook", "last_seen": time.time()})
        self.meta = {"session_key": "a" * 64, "source_session_id": "fixture-session", "provider": "codex",
            "machine": "macbook", "project": "/home/user/project", "title": "Prior discussion",
            "message_count": 3, "first_message_at": "2026-01-01T00:00:00Z",
            "last_message_at": "2026-01-02T00:00:00Z", "updated_at": "2026-01-02T00:01:00Z"}
        self.reader = Reader(self.meta); self.history = SessionHistory(self.c, self.reader)
        self.history.refresh()
        self.run = self.c.store.all("runs")[0]
        self.original = copy.deepcopy(self.run)
        self.c.message(self.run["id"], {"text": "Why this decision?", "idempotency_key": "question"})
        self.job = self.c.claim("reader")["job"]
        self.c.complete("reader", {"job_id": self.job["id"], "lease_token": self.job["lease_token"],
            "result": {"ok": False, "summary": "Private context unavailable", "data": {
                "failure": {"category": "context", "transient": False}}}})

    def retry(self, key="retry"):
        return self.c.retry(self.run["id"], {"job_id": self.job["id"], "idempotency_key": key})

    def test_retry_keeps_question_reply_identity_and_completed_summary(self):
        before = self.c.get_run(self.run["id"])
        user, reply = before["messages"]
        result = self.retry()
        self.assertEqual(self.retry(), result)
        queued = self.c.get_run(self.run["id"])
        self.assertEqual([(m["id"], m["in_reply_to"]) for m in queued["messages"] if m["role"] == "assistant"],
                         [(reply["id"], user["id"])])
        self.assertEqual(queued["status"], self.original["status"])
        self.assertEqual(queued["summary"], self.original["summary"])
        claimed = self.c.claim("reader")["job"]
        self.assertEqual(claimed["id"], self.job["id"])
        self.assertEqual(claimed["attempt"], 2)
        self.assertEqual(claimed["workspace"], {})
        self.c.complete("reader", {"job_id": claimed["id"], "lease_token": claimed["lease_token"],
            "result": {"ok": True, "summary": "A scoped answer.", "data": {"answer": {
                "source": "agent_evidence", "checkout": False, "tool_policy": "context_only",
                "context_sha256": claimed["evidence_context_sha256"]}}}})
        final = self.c.get_run(self.run["id"])
        self.assertEqual(len(final["messages"]), 2)
        self.assertEqual(final["messages"][1]["text"], "A scoped answer.")
        self.assertEqual(final["messages"][1]["id"], reply["id"])
        self.assertEqual(final["summary"], self.original["summary"])
        self.assertEqual(final["jobs"][0]["attempt_history"][-1]["result"]["ok"], False)

    def test_retry_refreshes_same_source_with_approved_directory_only(self):
        self.reader.item = {**self.meta, "project": "/home/user/project/approved", "updated_at": "2026-01-03T00:00:00Z"}
        self.history.refresh()
        self.retry()
        saved = self.c.store.get("jobs", self.job["id"])
        self.assertEqual(saved["private_context_ref"]["project_path"], "/home/user/project/approved")
        self.assertEqual(saved["private_context_ref"]["source_session_id"], self.meta["source_session_id"])
        public = self.c.get_run(self.run["id"])
        self.assertNotIn("private_context_ref", public["jobs"][0])
        self.assertNotIn("private_context_ref_sha256", public["jobs"][0])

    def test_retried_question_receipt_survives_restart_and_conflicting_key_rejected(self):
        expected = self.retry()
        self.c.store.close(); self.c = Controller(self.config); self.addCleanup(self.c.store.close)
        self.assertEqual(self.retry(), expected)
        with self.assertRaises(Conflict):
            self.c.retry(self.run["id"], {"job_id": "other-job", "idempotency_key": "retry"})
        self.assertEqual(len(self.c.store.all("jobs", self.run["id"])), 1)

    def test_read_only_answer_can_retry_after_publication_but_cannot_replay_it(self):
        self.c.store.put("jobs", {"id": "prior-deploy", "run_id": self.run["id"], "stage": "deploy",
                                  "status": "succeeded", "attempt": 1})
        saved = self.c.store.get("jobs", self.job["id"])
        self.assertTrue(self.c.retry_advice(self.run, saved)["available"])
        self.retry()
        self.assertEqual(self.c.store.get("jobs", "prior-deploy")["status"], "succeeded")
        with self.assertRaises(Conflict):
            self.c.retry(self.run["id"], {"job_id": "prior-deploy", "idempotency_key": "deploy-retry"})

    def test_attempt_limit_and_active_job_reject_without_duplicate_question(self):
        saved = self.c.store.get("jobs", self.job["id"]); saved["attempt"] = 5
        self.c.store.put("jobs", saved)
        self.assertFalse(self.c.retry_advice(self.run, saved)["available"])
        with self.assertRaises(Conflict): self.retry()
        saved["attempt"] = 2; saved["status"] = "queued"; self.c.store.put("jobs", saved)
        with self.assertRaises(Conflict): self.retry()
        self.assertEqual(len(self.c.store.all("messages", self.run["id"])), 2)


if __name__ == "__main__": unittest.main()
