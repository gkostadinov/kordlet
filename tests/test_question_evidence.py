"""Questions see current authoritative publication evidence, without old plans."""
from copy import deepcopy
import json
import tempfile
import unittest

from swarmhub.controller import Controller
from swarmhub.question_evidence import run_facts, status_text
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

    def waiting(self):
        commands = [["@python", "check" + str(index) + ".py"] for index in range(6)]
        self.config["projects"]["demo"]["test_commands"] = commands
        child = deepcopy(self.child)
        child.update(status="merging", summary="Waiting for GitHub checks on the existing PR", tested_commit="d" * 40,
            verified_commit="d" * 40, tested_job_id="job-child-test", review_job_id="job-child-review",
            publication_wait={"status": "waiting", "job_id": "job-child-merge", "pr_number": 258,
                "not_before": 9999999999, "attempt": 6, "limit": 90, "summary": "Waiting for GitHub checks"})
        self.c.store.put("runs", child)
        impl = self.c.store.get("jobs", "job-child-impl"); impl["status"] = "succeeded"; self.c.store.put("jobs", impl)
        for stage in ("test", "review"):
            self.c.store.put("jobs", {"id": "job-child-" + stage, "run_id": child["id"], "project": "demo", "stage": stage,
                "status": "succeeded", "attempt": 1, "cycle": 0, "created_at": now(),
                "result": {"ok": True, "summary": '{"approved":true,"summary":"Exact source independently reviewed"}' if stage == "review" else "Checks passed",
                    "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40},
                        **({"commands": [{"argv": argv, "returncode": 0} for argv in commands]} if stage == "test" else {})}}})
        self.c.store.put("jobs", {"id": "job-child-merge", "run_id": child["id"], "project": "demo", "stage": "merge",
            "status": "queued", "attempt": 6, "cycle": 0, "created_at": now(),
            "publication_pending": {"pending": True, "pr_number": 258, "pr_url": "https://github.com/owner/repo/pull/258",
                "head": "d" * 40, "target_branch": "release", "phase": "waiting_checks"},
            "publication_polling": {"polls": 6}, "result": {}})
        return child

    def test_requeued_publication_has_attempts_pinned_pr_and_validated_checks(self):
        child = self.waiting()
        facts = run_facts(self.c, self.parent)
        linked = facts["linked_actions"][0]
        self.assertEqual(linked["child_summary"], child["summary"])
        self.assertEqual(linked["publication_wait"]["pr_number"], 258)
        self.assertEqual(linked["publication_wait"]["not_before"], 9999999999)
        phase = linked["current_stage"]
        self.assertEqual((phase["status"], phase["attempt"]), ("queued", 6))
        self.assertEqual(phase["publication_pending"]["head"], "d" * 40)
        self.assertEqual(phase["publication_polling"]["polls"], 6)
        self.assertIn("after_prior_publication_attempt", phase["execution_state"])
        checks = linked["latest_checks"]
        self.assertEqual(checks["test"]["commands"], {"count": 6, "exit_codes": [0] * 6})
        self.assertTrue(checks["review"]["controller_validated"])
        self.assertTrue(checks["review"]["approved"])
        direct = run_facts(self.c, child)
        self.assertEqual(direct["publication_wait"]["pr_number"], 258)
        self.assertTrue(direct["latest_checks"]["review"]["approved"])
        text = status_text(self.c, self.parent)
        self.assertIn("Waiting for GitHub checks on PR #258 after merge attempt 6", text)
        self.assertIn("6 trusted commands passed", text)
        self.assertIn("Verified Review: approved", text)
        self.assertIn("Original source branch: main", text)
        self.assertIn("Linked source branch: release", text)

    def test_unvalidated_or_failed_checks_do_not_gain_approved_claims(self):
        self.waiting()
        review = self.c.store.get("jobs", "job-child-review")
        review["result"]["ok"] = False
        self.c.store.put("jobs", review)
        test = self.c.store.get("jobs", "job-child-test")
        test["result"]["data"]["commands"][0]["returncode"] = 1
        self.c.store.put("jobs", test)
        checks = run_facts(self.c, self.parent)["linked_actions"][0]["latest_checks"]
        self.assertFalse(checks["test"]["controller_validated"])
        self.assertNotIn("commands", checks["test"])
        self.assertFalse(checks["review"]["controller_validated"])
        self.assertNotIn("approved", checks["review"])

    def test_latest_blocked_destination_failure_is_bounded_and_available(self):
        self.waiting()
        merge = self.c.store.get("jobs", "job-child-merge")
        merge.update(status="blocked", result={"ok": False, "summary": "Destination changed; integrate and retest. " + "x" * 1000,
            "data": {"failure": {"category": "publication", "reason": "destination_changed", "headers": "PRIVATE_NEVER"}}})
        self.c.store.put("jobs", merge)
        latest = run_facts(self.c, self.parent)["linked_actions"][0]["latest_failure"]
        self.assertEqual((latest["stage"], latest["reason"]), ("merge", "destination_changed"))
        self.assertTrue(latest["summary"].startswith("Destination changed"))
        self.assertLessEqual(len(latest["summary"]), 400)
        self.assertNotIn("PRIVATE_NEVER", json.dumps(latest))

    def test_duplicate_links_compact_metadata_without_private_fields_or_unbounded_facts(self):
        child = self.waiting()
        child["summary"] = "Safe bounded summary " * 1000
        child["publication_wait"]["headers"] = "PRIVATE_NEVER"
        child["publication_wait"]["token_file"] = "PRIVATE_NEVER"
        self.c.store.put("runs", child)
        merge = self.c.store.get("jobs", "job-child-merge")
        merge["publication_pending"]["private_context_ref"] = "PRIVATE_NEVER"
        merge["publication_polling"]["lease_token"] = "PRIVATE_NEVER"
        self.c.store.put("jobs", merge)
        original = self.c.store.get("messages", "msg-merge-action")
        for index in range(20):
            duplicate = deepcopy(original); duplicate["id"] = "msg-duplicate-" + str(index)
            self.c.store.put("messages", duplicate)
        facts = run_facts(self.c, self.parent)
        self.assertEqual(len(facts["linked_actions"]), 1)
        self.assertEqual(facts["linked_actions"][0]["request_count"], 21)
        self.assertEqual(len(facts["linked_actions"][0]["child_summary"]), 400)
        encoded = json.dumps(facts, ensure_ascii=False)
        self.assertLessEqual(len(encoded), 8000)
        self.assertNotIn("PRIVATE_NEVER", encoded)
        self.assertNotIn("argv", encoded)
        self.assertNotIn("lease_token", encoded)

    def test_ci_progress_is_first_bounded_and_does_not_repeat_old_helper_failures(self):
        run = deepcopy(self.parent)
        run.update(status="blocked", ci_recovery={"status": "waiting", "summary": "Waiting for the repair's trusted checks.",
            "attempt": 1, "limit": 2, "reason_code": "ci_checks_waiting", "run_id": self.child["id"],
            "job_id": "job-child-test", "requires_owner": False, "diagnostics": "PRIVATE_DIAGNOSTICS_NEVER",
            "history": [{"text": "PRIVATE_TRANSCRIPT_NEVER"}], "headers": {"Authorization": "PRIVATE_SECRET_NEVER"}})
        facts = run_facts(self.c, run)
        self.assertEqual(set(facts["ci_recovery"]), {"status", "summary", "attempt", "limit", "reason_code", "run_id", "job_id", "requires_owner"})
        encoded = json.dumps(facts)
        self.assertNotIn("PRIVATE_", encoded)
        text = status_text(self.c, run)
        self.assertTrue(text.startswith("CI repair waiting (attempt 1 of 2)."))
        self.assertIn("Repair run: run-child", text)
        self.assertIn("No confirmed CI repair publication", text)
        self.assertNotIn("Merge follow-up:", text)
        self.assertNotIn("Original result:", text)
        self.assertLess(len(text), 700)

    def test_ci_fields_reject_invalid_types_and_redact_the_allowed_summary(self):
        run = deepcopy(self.parent)
        run["ci_recovery"] = {"status": "running", "summary": "Authorization: Bearer abcdefghijk-secret\x00 " + "x" * 4000,
            "attempt": True, "limit": float("inf"), "requires_owner": "yes", "reason_code": "known_reason",
            "private_context_ref": {"body": "PRIVATE_NEVER"}, "raw_events": ["PRIVATE_NEVER"]}
        value = run_facts(self.c, run)["ci_recovery"]
        self.assertEqual(value["status"], "running")
        self.assertLessEqual(len(value["summary"]), 400)
        self.assertNotIn("abcdefghijk-secret", value["summary"])
        self.assertNotIn("\x00", value["summary"])
        self.assertFalse({"attempt", "limit", "requires_owner"} & value.keys())
        self.assertNotIn("PRIVATE_NEVER", json.dumps(value))
        run["ci_recovery"]["status"] = "invented_success"
        self.assertEqual(run_facts(self.c, run)["ci_recovery"], {})

    def test_many_linked_ci_descriptions_remain_inside_the_fact_budget(self):
        self.waiting()
        for index in range(5):
            child = deepcopy(self.c.store.get("runs", self.child["id"]))
            child["id"] = "run-linked-" + str(index)
            child["summary"] = "Long controller summary " * 1000
            child["ci_recovery"] = {"status": "waiting", "summary": "Bounded repair status " * 1000,
                "attempt": 1, "limit": 2, "requires_owner": False, "run_id": child["id"],
                "diagnostics": ["PRIVATE_DIAGNOSTIC_NEVER"] * 100}
            self.c.store.put("runs", child)
            for job in self.c.store.all("jobs", self.child["id"]):
                copy = deepcopy(job)
                copy.update(id=job["id"] + "-" + str(index), run_id=child["id"])
                self.c.store.put("jobs", copy)
            message = deepcopy(self.c.store.get("messages", "msg-merge-action"))
            message["id"] += "-" + str(index)
            message["action"]["run_id"] = child["id"]
            self.c.store.put("messages", message)
        run = deepcopy(self.parent)
        run["ci_recovery"] = {"status": "waiting", "summary": "Root repair status " * 1000, "attempt": 1, "limit": 2}
        facts = run_facts(self.c, run)
        encoded = json.dumps(facts, ensure_ascii=False)
        self.assertLessEqual(len(encoded), 8000)
        self.assertEqual(facts["ci_recovery"]["status"], "waiting")
        self.assertNotIn("PRIVATE_DIAGNOSTIC_NEVER", encoded)
        self.assertGreater(facts["omitted_linked_actions"], 0)


class CIQuestionEvidenceTests(unittest.TestCase):
    """Compose the real Controller repair fixture; do not mock delegation checks."""
    def setUp(self):
        import test_ci_recovery as fixtures
        self.fixture = fixtures.CIRecoveryTests()
        self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.c = self.fixture.c

    def repaired(self):
        original = deepcopy(self.c.store.get("runs", self.fixture.root["id"]))
        original_test = deepcopy(self.c.store.get("jobs", original["tested_job_id"]))
        child = self.fixture.start()
        merge = self.fixture.drive_to_merge(child)
        self.fixture.complete(merge, self.fixture.merge_success(merge))
        return original, original_test, self.c.store.get("runs", original["id"]), self.c.store.get("runs", child["id"])

    def test_exact_child_publication_is_separate_from_immutable_original_checks(self):
        original, original_test, root, child = self.repaired()
        facts = run_facts(self.c, root)
        completion = facts["completion"]
        self.assertTrue(completion["delegation_validated"])
        self.assertEqual(completion["via_run_id"], child["id"])
        self.assertEqual(completion["source_head"], original["verified_commit"])
        self.assertEqual(completion["head"], child["verified_commit"])
        self.assertNotEqual(completion["head"], original["verified_commit"])
        self.assertEqual(completion["reason"], "ci_repair")
        self.assertEqual(facts["latest_checks"]["test"]["head"], original["verified_commit"])
        self.assertEqual(facts["latest_checks"]["test"]["id"], original_test["id"])
        delegated = facts["delegated_run"]["latest_checks"]
        self.assertEqual(delegated["test"]["head"], child["verified_commit"])
        self.assertEqual(delegated["test"]["id"], child["tested_job_id"])
        self.assertTrue(delegated["test"]["controller_validated"])
        self.assertTrue(delegated["review"]["controller_validated"])
        self.assertEqual(self.c.store.get("jobs", original_test["id"]), original_test)
        self.assertEqual(self.c.store.get("runs", root["id"])["verified_commit"], original["verified_commit"])
        text = status_text(self.c, root)
        self.assertTrue(text.startswith("CI repair completed and merged into release."))
        self.assertIn("Published source: " + child["verified_commit"], text)
        self.assertIn("Original verified source (unchanged): " + original["verified_commit"], text)
        self.assertIn(child["id"], text)
        self.assertNotIn("No confirmed merge", text)
        self.assertNotIn("Original result:", text)
        detailed = status_text(self.c, root, detailed=True)
        self.assertIn("Repair run verification receipts for published source " + child["verified_commit"], detailed)
        self.assertIn("Original run source cycle", detailed)
        self.assertIn(child["tested_job_id"], detailed)
        self.assertIn(child["review_job_id"], detailed)
        self.assertLess(len(text), 800)
        response = self.c.message(root["id"], {"text": "status", "kind": "question"})
        self.assertTrue(response["message"]["text"].startswith("CI repair completed and merged into release."))
        self.assertIn(child["verified_commit"], response["message"]["text"])

    def test_delegated_id_or_claimed_publication_without_private_lineage_never_claims_success(self):
        _, _, root, child = self.repaired()
        self.c.store.set_setting("ci_recovery:" + root["id"], {"completed_run_id": "another-run"})
        facts = run_facts(self.c, root)
        self.assertFalse(facts["completion"]["delegation_validated"])
        self.assertNotIn("delegated_run", facts)
        self.assertEqual(facts["publication"], {})
        text = status_text(self.c, root)
        self.assertTrue(text.startswith("CI repair completion needs verification"))
        self.assertNotIn("Published source:", text)
        self.assertNotIn("completed and merged", text)

    def test_later_project_check_changes_do_not_erase_a_confirmed_historical_publication(self):
        _, _, root, child = self.repaired()
        self.c.project(root["project"])["test_commands"] = [["python3", "new-owner-check.py"]]
        facts = run_facts(self.c, root)
        self.assertTrue(facts["completion"]["delegation_validated"])
        self.assertEqual(facts["delegated_run"]["latest_checks"]["test"]["validation_basis"], "completed_controller_receipt")
        self.assertIn("Published source: " + child["verified_commit"], status_text(self.c, root))

    def test_tampered_child_evidence_fails_closed_and_private_fields_do_not_enter_questions(self):
        _, _, root, child = self.repaired()
        root["completion"].update(headers={"Authorization": "PRIVATE_NEVER"}, diagnostics="PRIVATE_NEVER")
        root["ci_recovery"].update(summary="CI repaired. " * 2000, history=["PRIVATE_NEVER"],
            private_context_ref={"body": "PRIVATE_NEVER"}, diagnostics="PRIVATE_NEVER")
        root["idea"] = "An old idea " * 2000
        root["summary"] = "An old summary " * 2000
        before = run_facts(self.c, root)
        self.assertTrue(before["completion"]["delegation_validated"])
        self.assertLessEqual(len(json.dumps(before, ensure_ascii=False)), 8000)
        self.assertNotIn("PRIVATE_NEVER", json.dumps(before))
        test = self.c.store.get("jobs", child["tested_job_id"])
        test["result"]["data"]["commands"][0]["returncode"] = 1
        self.c.store.put("jobs", test)
        after = run_facts(self.c, root)
        self.assertFalse(after["completion"]["delegation_validated"])
        self.assertEqual(after["publication"], {})
        self.assertNotIn("delegated_run", after)


if __name__ == "__main__": unittest.main()
