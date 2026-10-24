"""Questions see current authoritative publication evidence, without old plans."""
from copy import deepcopy
import json
import tempfile
import unittest

from swarmhub.controller import Controller
from swarmhub.question_evidence import run_facts
from swarmhub.store import now


class QuestionEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "evidence_answer_workers": ["worker"], "projects": {"demo": {
            "authorization": "Only this question evidence fixture", "allowed_harnesses": ["codex"],
            "test_commands": [["@python", "check.py"]]}}}
        self.c = Controller(self.config); self.addCleanup(self.c.store.close)
        self.c.register_worker({"id": "worker", "machine": "ubuntu-fixture", "projects": ["demo"], "harnesses": ["codex"],
            "evidence_answers": True, "evidence_harnesses": ["codex"]}, "worker")
        self.parent = {"id": "run-parent", "project": "demo", "status": "completed", "cycle": 2,
            "idea": "The original human feature", "summary": "Original source was verified; no publication was requested at that time.",
            "brain_harness": "codex", "base_commit": "a" * 40, "verified_commit": "b" * 40, "target_branch": "release",
            "source_context": {"github_repo": "owner/repo", "branch": "main"}, "completion_action": "verify",
            "completion": {"action": "verify", "head": "b" * 40}, "created_at": now()}
        self.c.store.put("runs", self.parent)
        self.child = {"id": "run-child", "project": "demo", "status": "implementing", "cycle": 0,
            "idea": "Merge the verified results", "summary": "Integrating onto the current target", "brain_harness": "codex",
            "base_commit": "c" * 40, "target_branch": "release", "source_context": {"github_repo": "owner/repo", "branch": "release"},
            "continuation": {"source_run_id": self.parent["id"], "source_head": "b" * 40}, "created_at": now()}
        self.c.store.put("runs", self.child)
        self.c.store.put("messages", {"id": "msg-merge-action", "run_id": self.parent["id"], "role": "assistant",
            "source": "controller_action", "text": "Started a verified merge operation", "created_at": now(), "status": "queued",
            "action": {"kind": "merge", "status": "queued", "source_run_id": self.parent["id"], "run_id": self.child["id"],
                       "card_id": "card-child", "source_head": "b" * 40, "target_branch": "release"}})
        self.c.store.put("jobs", {"id": "job-child-impl", "run_id": self.child["id"], "project": "demo", "stage": "implement",
            "status": "running", "attempt": 1, "cycle": 0, "worker_id": "worker", "machine": "ubuntu-fixture", "harness": "codex",
            "lease_until": 9999999999, "created_at": now(), "result": {}})

    def question(self, text):
        return self.c.message(self.parent["id"], {"text": text, "kind": "question"})

    def merged(self):
        child = deepcopy(self.child)
        child.update(status="completed", verified_commit="d" * 40, merge_job_id="job-child-merge",
                     completion={"action": "merge", "head": "d" * 40, "target_branch": "release", "merge_job_id": "job-child-merge"})
        self.c.store.put("runs", child)
        impl = self.c.store.get("jobs", "job-child-impl"); impl["status"] = "succeeded"; self.c.store.put("jobs", impl)
        self.c.store.put("jobs", {"id": "job-child-merge", "run_id": child["id"], "project": "demo", "stage": "merge", "status": "succeeded",
            "cycle": 0, "created_at": now(), "result": {"ok": True, "data": {"merge": {"merged": True, "target_branch": "release",
                "head": "d" * 40, "pr_url": "https://github.com/owner/repo/pull/123"}}}})

    def test_pending_linked_merge_and_source_destination_are_in_readonly_question_prompt(self):
        response = self.question("Which branch is this using, and is the merge finished?")
        prompt = response["job"]["prompt"]
        facts = json.loads(prompt.split("Run:\n", 1)[1].split("\nController evidence:", 1)[0])
        self.assertEqual(facts["source_context"]["branch"], "main")
        self.assertEqual(facts["target_branch"], "release")
        self.assertEqual(facts["completion"]["action"], "verify")
        self.assertEqual(facts["linked_actions"][0]["status"], "running")
        self.assertEqual(facts["linked_actions"][0]["source_context"]["branch"], "release")
        self.assertEqual(facts["linked_actions"][0]["current_stage"]["machine"], "ubuntu-fixture")
        self.assertTrue(response["job"]["evidence_only"])
        self.assertEqual(response["job"]["stage"], "answer")

    def test_actual_child_merge_proof_is_refreshed_before_questions_and_fast_summary(self):
        self.merged()
        response = self.question("Did the linked merge really finish?")
        self.assertIn('"publication": {"status": "merged"', response["job"]["prompt"])
        self.assertIn("https://github.com/owner/repo/pull/123", response["job"]["prompt"])
        summary = self.question("status")["message"]["text"]
        self.assertTrue(summary.startswith("Merged into release."))
        self.assertIn("d" * 40, summary)
        self.assertIn("historical receipt did not publish", summary)
        self.assertEqual(self.c.store.get("runs", self.parent["id"])["completion"], self.parent["completion"])

    def test_details_omit_old_plan_dumps_and_show_current_checks_with_historical_counts(self):
        for index in range(15):
            self.c.store.put("jobs", {"id": "old-plan-" + str(index), "run_id": self.parent["id"], "project": "demo", "stage": "plan",
                "status": "failed", "cycle": 0, "created_at": now(), "result": {"summary": "OLD_PLAN_DUMP_NEVER " * 1000}})
        for stage in ("implement", "test", "review"):
            self.c.store.put("jobs", {"id": "current-" + stage, "run_id": self.parent["id"], "project": "demo", "stage": stage,
                "status": "succeeded", "cycle": 2, "worker_id": "worker", "harness": "codex", "created_at": now(),
                "result": {"summary": "CURRENT_CHECK_" + stage, "data": {"git": {"head": "b" * 40},
                    **({"commands": [{"argv": ["@python", "check.py"], "returncode": 0}]} if stage == "test" else {})}}})
        answer = self.question("details")["message"]["text"]
        self.assertNotIn("OLD_PLAN_DUMP_NEVER", answer)
        self.assertIn("CURRENT_CHECK_test", answer)
        self.assertIn("1 trusted commands; exits 0", answer)
        self.assertIn("Historical receipts omitted: 15 jobs", answer)
        self.assertIn("Current source cycle 2", answer)
        self.assertIn("Linked merge: running", answer)
        self.assertLess(len(answer), 5000)

    def test_fact_whitelist_excludes_private_context_headers_and_unknown_metadata(self):
        run = deepcopy(self.parent)
        run.update(private_context_ref={"token": "PRIVATE_CONTEXT_NEVER"}, token_file="/private/PRIVATE_CONTEXT_NEVER")
        run["completion"]["headers"] = {"Authorization": "PRIVATE_CONTEXT_NEVER"}
        child = deepcopy(self.child); child["private_context_ref"] = {"body": "PRIVATE_CONTEXT_NEVER"}
        self.c.store.put("runs", child)
        encoded = json.dumps(run_facts(self.c, run))
        self.assertNotIn("PRIVATE_CONTEXT_NEVER", encoded)
        self.assertNotIn("private_context_ref", encoded)


if __name__ == "__main__": unittest.main()
