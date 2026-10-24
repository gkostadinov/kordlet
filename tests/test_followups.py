"""Action follow-ups are durable, authorized and bound to verified source."""
import base64
from copy import deepcopy
import hashlib
import json
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.controller import Controller, Conflict
from swarmhub.followups import request_kind


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "fixture"}


class FollowupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.project = {"authorization": "Only this isolated source fixture", "allowed_harnesses": ["codex", "claude"],
            "planner_harness": "codex", "review_harness": "claude", "test_commands": [["@python", "check.py"]],
            "completion_action": "verify", "merge_policy": "never", "max_repairs": 0}
        self.config = {"data_dir": self.temp.name, "projects": {"demo": self.project}}
        self.c = Controller(self.config, router=FirstRouter()); self.addCleanup(lambda: self.c.store.close())
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo"], "harnesses": ["codex", "claude"]}, "worker")
        self.owner = {"task": True, "merge": True, "deploy": True}

    def finish(self, job, result):
        return self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def git(self, job, head="b" * 40):
        base = self.c.store.get("runs", job["run_id"])["base_commit"]
        artifact = self.c.upload_artifact("worker", {"job_id": job["id"], "lease_token": job["lease_token"],
            "name": "source.bundle", "data": base64.b64encode(b"fixture exact immutable Git checkpoint bytes").decode()})
        return {"base_commit": base, "head": head, "bundle": {"id": artifact["id"], "sha256": artifact["sha256"],
            "base_commit": base, "head": head}}

    def verified(self):
        run = self.c.submit({"project": "demo", "idea": "The original human request", "idempotency_key": "parent",
            "base_commit": "a" * 40, "external_plan": {"summary": "One task", "tasks": [
                {"id": "feature", "title": "Feature", "prompt": "Implement feature", "harness": "codex", "depends_on": []}]}})
        impl = self.c.claim("worker")["job"]
        self.finish(impl, {"ok": True, "summary": "Implemented source", "data": {"git": self.git(impl)}})
        test = self.c.claim("worker")["job"]
        self.finish(test, {"ok": True, "summary": "Trusted checks passed", "data": {"git": self.git(test),
            "commands": [{"argv": self.project["test_commands"][0], "returncode": 0}]}})
        review = self.c.claim("worker")["job"]
        self.finish(review, {"ok": True, "summary": '{"approved":true,"summary":"Exact source independently reviewed"}',
                             "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}}})
        return self.c.store.get("runs", run["id"]), test

    def action(self, run, kind="task", text="Add a narrow second feature", key="followup", context=None):
        return self.c.message(run["id"], {"kind": kind, "text": text, "idempotency_key": key},
                              action_context=self.owner if context is None else context)

    def test_canonical_merge_is_deterministic_but_explicit_question_is_always_readonly(self):
        self.assertEqual(request_kind({"text": "  MERGE RESULTS "}), "merge")
        self.assertEqual(request_kind({"kind": "question", "text": "merge results"}), "question")
        self.assertEqual(request_kind({"text": "Did you merge results?"}), "question")
        run, _ = self.verified()
        before = len(self.c.store.all("runs"))
        response = self.action(run, kind="question", text="merge results")
        self.assertEqual(response["job"]["stage"], "answer")
        self.assertNotIn("action", response["message"])
        self.assertEqual(len(self.c.store.all("runs")), before)

    def test_unenrolled_merge_is_durable_blocked_action_not_an_answer(self):
        run, _ = self.verified()
        before = len(self.c.store.all("jobs", run["id"]))
        response = self.action(run, kind="auto", text="merge results")
        action = response["message"]["action"]
        self.assertEqual((action["kind"], action["status"]), ("merge", "blocked"))
        self.assertTrue(action["reason"])
        self.assertEqual(len(self.c.store.all("jobs", run["id"])), before)
        self.assertEqual(self.action(run, kind="merge", text="merge results"), response)
        read = self.c.get_run(run["id"])
        self.assertEqual(read["messages"][-1]["action"], action)

    def test_task_copies_only_own_verified_source_into_child_namespace_and_preserves_parent(self):
        run, test = self.verified()
        before = deepcopy(run); old_jobs = deepcopy(self.c.store.all("jobs", run["id"]))
        response = self.action(run)
        action = response["message"]["action"]
        self.assertEqual((action["kind"], action["status"]), ("task", "queued"))
        child = self.c.store.get("runs", action["run_id"])
        self.assertEqual(child["continuation"]["source_run_id"], run["id"])
        self.assertEqual(child["base_commit"], run["base_commit"])
        self.assertEqual(self.c.store.get("runs", run["id"]), before)
        self.assertEqual(self.c.store.all("jobs", run["id"]), old_jobs)
        reference = child["continuation"]["bundle"]
        original = test["result"]["data"]["git"]["bundle"] if "result" in test and test["result"] else self.c.store.get("jobs", test["id"])["result"]["data"]["git"]["bundle"]
        self.assertNotEqual(reference["id"], original["id"])
        self.assertEqual(reference["sha256"], original["sha256"])
        self.assertEqual(self.c._artifact_meta(reference["id"])["run_id"], child["id"])
        planner = self.c.claim("worker")["job"]
        self.assertEqual(planner["run_id"], child["id"])
        self.assertEqual(planner["workspace"]["expected_commit"], "b" * 40)
        self.assertEqual(planner["workspace"]["bundles"], [reference])
        self.assertIn("NEW follow-up task", planner["prompt"])
        self.assertIn("Original request context", planner["prompt"])
        self.finish(planner, {"ok": True, "summary": json.dumps({"summary": "Follow-up plan", "tasks": [
            {"id": "new", "title": "New feature", "prompt": "Implement only second feature", "harness": "codex"}]}),
            "data": {"git": {"base_commit": "a" * 40, "head": "b" * 40}}})
        implementation = self.c.claim("worker")["job"]
        self.assertEqual(implementation["workspace"]["bundles"], [reference])

    def test_action_idempotency_survives_restart_and_binds_kind_as_well_as_text(self):
        run, _ = self.verified(); first = self.action(run)
        self.c.store.close(); self.c = Controller(self.config, router=FirstRouter())
        self.assertEqual(self.action(run), first)
        self.assertEqual(len([item for item in self.c.store.all("runs") if item.get("continuation")]), 1)
        with self.assertRaises(Conflict): self.action(run, kind="merge")
        with self.assertRaises(Conflict): self.action(run, text="A different task")

    def test_no_context_history_and_mismatched_source_never_create_executable_continuations(self):
        run, test = self.verified()
        blocked = self.c.message(run["id"], {"kind": "task", "text": "Do work", "idempotency_key": "no-context"})
        self.assertEqual(blocked["message"]["action"]["status"], "blocked")
        run["kind"] = "session_history"; self.c.store.put("runs", run)
        self.assertEqual(self.action(run, key="history")["message"]["action"]["status"], "blocked")
        run.pop("kind"); self.c.store.put("runs", run)
        stored = self.c.store.get("jobs", test["id"])
        artifact = stored["result"]["data"]["git"]["bundle"]["id"]
        (self.c.artifacts_dir / (artifact + ".bundle")).write_bytes(b"tampered bytes")
        result = self.action(run, key="tampered")
        self.assertEqual(result["message"]["action"]["status"], "blocked")
        self.assertFalse(any(item.get("continuation") for item in self.c.store.all("runs")))

    def test_task_inherits_current_project_publication_policy_capped_by_current_actor(self):
        run, _ = self.verified()
        self.project.update(completion_action="merge", merge_policy="pull_request", merge_enabled=True)
        result = self.action(run)
        child = self.c.store.get("runs", result["message"]["action"]["run_id"])
        self.assertEqual(child["completion_action"], "merge")
        restricted = self.action(run, key="no-publication", context={"task": True, "merge": False, "deploy": False})
        child = self.c.store.get("runs", restricted["message"]["action"]["run_id"])
        self.assertEqual(child["completion_action"], "verify")
        self.assertFalse(child["terminal_permissions"]["merge"])

    def test_poll_refresh_tracks_child_status_without_mutating_original_completion(self):
        run, _ = self.verified(); response = self.action(run)
        child = self.c.store.get("runs", response["message"]["action"]["run_id"])
        child.update(status="completed", completion={"action": "verify", "head": "b" * 40})
        self.c.store.put("runs", child)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["messages"][-1]["action"]["status"], "completed")
        self.assertNotIn("publication", state)
        self.assertEqual(self.c.store.get("runs", run["id"]), run)

    def test_followup_planner_cannot_replace_the_pinned_source_head(self):
        run, _ = self.verified(); result = self.action(run)
        planner = self.c.claim("worker")["job"]
        self.assertEqual(planner["run_id"], result["message"]["action"]["run_id"])
        self.finish(planner, {"ok": True, "summary": json.dumps({"summary": "Wrong source", "tasks": [
            {"id": "wrong", "title": "Wrong", "prompt": "Do work", "harness": "codex"}]}),
            "data": {"git": {"base_commit": "a" * 40, "head": "d" * 40}}})
        self.assertFalse(any(job["stage"] == "implement" for job in self.c.store.all("jobs", planner["run_id"])))

    def test_publication_overlay_requires_actual_matching_merge_proof(self):
        run, _ = self.verified(); response = self.action(run)
        child = self.c.store.get("runs", response["message"]["action"]["run_id"])
        child.update(status="completed", verified_commit="d" * 40, target_branch="release", merge_job_id="job-merged",
                     completion={"action": "merge", "head": "d" * 40, "merge_job_id": "job-merged"})
        self.c.store.put("runs", child)
        proof = {"id": "job-merged", "run_id": child["id"], "project": "demo", "stage": "merge", "status": "succeeded",
            "result": {"ok": True, "data": {"merge": {"merged": True, "head": "d" * 40, "target_branch": "WRONG", "pr_url": "https://github.com/owner/repo/pull/1"}}}}
        self.c.store.put("jobs", proof)
        self.assertNotIn("publication", self.c.get_run(run["id"]))
        proof["result"]["data"]["merge"]["target_branch"] = "release"; self.c.store.put("jobs", proof)
        self.action(run, key="after-publication-without-an-intervening-get")
        self.assertEqual(self.c.store.get("runs", run["id"])["publication"]["integrated_head"], "d" * 40)
        state = self.c.get_run(run["id"])
        self.assertEqual(state["publication"]["target_branch"], "release")
        self.assertEqual(state["publication"]["source_head"], "b" * 40)
        self.assertEqual(state["publication"]["integrated_head"], "d" * 40)
        self.assertEqual(state.get("completion"), run.get("completion"))

    def enroll_publisher(self, run):
        self.project.update(github_repo="owner/repo", auto_merge=True, merge_enabled=True, completion_action="merge",
            merge_policy="pull_request", merge_commands=[["@adapter:github-merge"]], merge_worker="worker",
            merge_branches=["release"], default_target_branch="release",
            source_sync={"remote": "origin", "branches": ["main", "release"], "default_branch": "main"})
        parent = self.c.store.get("runs", run["id"])
        parent.update(target_branch="release", source_context={"github_repo": "owner/repo", "branch": "main"})
        self.c.store.put("runs", parent)
        self.c.register_worker({"id": "worker", "machine": "fixture", "projects": ["demo"], "harnesses": ["codex", "claude"],
            "capabilities": ["github-pr-merge-v1"], "publication_scopes": [{"repo": "owner/repo", "branches": ["release"], "policy": "pull_request"}]}, "worker")
        return parent

    def remote_metadata(self, path):
        if path.startswith("/branches/release"):
            self.assertFalse(self.c.store.db.in_transaction, "Remote target preflight must not hold the SQLite transaction")
            return {"name": "release", "protected": False, "commit": {"sha": "c" * 40}}
        if path.startswith("/branches?"):
            return [{"name": "release", "protected": False}, {"name": "main", "protected": True}]
        if path == "": return {"default_branch": "main"}
        self.fail("Unexpected metadata read " + path)

    def test_merge_action_integrates_current_target_then_tests_reviews_and_records_real_merge_proof(self):
        from swarmhub.board import get_board
        run, _ = self.verified(); parent = self.enroll_publisher(run)
        original = deepcopy(parent)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.remote_metadata):
            response = self.action(parent, kind="auto", text="merge results", key="merge-pipeline")
            action = response["message"]["action"]
            self.assertEqual((action["kind"], action["status"]), ("merge", "queued"))
            child = self.c.store.get("runs", action["run_id"])
            self.assertEqual(child["base_commit"], "c" * 40)
            self.assertEqual(child["source_context"], {"github_repo": "owner/repo", "branch": "release"})
            self.assertEqual(sum(job["stage"] == "implement" for job in self.c.store.all("jobs", child["id"])), 1)
            implementation = self.c.claim("worker")["job"]
            self.assertEqual(implementation["workspace"]["base_commit"], "c" * 40)
            self.assertEqual(implementation["workspace"]["bundles"], [])
            integration = implementation["workspace"]["integration"]
            self.assertEqual((integration["base_commit"], integration["head"]), ("a" * 40, "b" * 40))
            self.assertEqual(self.c._artifact_meta(integration["bundle"]["id"])["run_id"], child["id"])
            self.finish(implementation, {"ok": True, "summary": "Verified delta integrated onto current target", "data": {"git": self.git(implementation, "d" * 40)}})
            test = self.c.claim("worker")["job"]
            self.finish(test, {"ok": True, "summary": "Fresh trusted checks passed", "data": {"git": self.git(test, "d" * 40),
                "commands": [{"argv": self.project["test_commands"][0], "returncode": 0}]}})
            review = self.c.claim("worker")["job"]
            self.assertEqual(review["workspace"]["expected_commit"], "d" * 40)
            self.finish(review, {"ok": True, "summary": '{"approved":true,"summary":"Fresh target integration reviewed"}',
                "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40}}})
            get_board(self.c).tick()
            merge = self.c.claim("worker")["job"]
            self.assertEqual((merge["stage"], merge["target_branch"]), ("merge", "release"))
            self.finish(merge, {"ok": True, "summary": "GitHub confirmed the exact PR merge", "data": {
                "git": {"base_commit": "c" * 40, "head": "d" * 40},
                "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}],
                "merge": {"merged": True, "head": "d" * 40, "target_branch": "release", "pr_number": 1,
                          "pr_url": "https://github.com/owner/repo/pull/1", "verified_via": "github_api"}}})
        state = self.c.get_run(parent["id"])
        self.assertEqual(state["publication"]["source_head"], "b" * 40)
        self.assertEqual(state["publication"]["integrated_head"], "d" * 40)
        self.assertEqual(state["publication"]["target_branch"], "release")
        self.assertEqual(state["messages"][-1]["action"]["status"], "completed")
        self.assertEqual(self.c.get_run(child["id"])["completion"]["action"], "merge")
        actual_parent = self.c.store.get("runs", parent["id"]); actual_parent.pop("publication")
        self.assertEqual(actual_parent, original)

    def test_automatic_new_task_uses_current_target_and_distinct_texts_never_dedup_as_merge(self):
        run, _ = self.verified(); parent = self.enroll_publisher(run)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.remote_metadata):
            merge = self.action(parent, kind="merge", text="merge", key="merge-first")["message"]["action"]
            first = self.action(parent, text="Add the first follow-up feature", key="first-task")["message"]["action"]
            second = self.action(parent, text="Add the second follow-up feature", key="second-task")["message"]["action"]
        self.assertEqual(len({merge["run_id"], first["run_id"], second["run_id"]}), 3)
        for action, text in ((first, "Add the first follow-up feature"), (second, "Add the second follow-up feature")):
            child = self.c.store.get("runs", action["run_id"])
            self.assertEqual(child["idea"], text)
            self.assertEqual(child["base_commit"], "c" * 40)
            self.assertEqual(child["continuation"]["action_kind"], "task")
            implementation = next(job for job in self.c.store.all("jobs", child["id"]) if job["stage"] == "implement")
            self.assertIn(text, implementation["prompt"])
            self.assertEqual(self.c._workspace(implementation, child)["integration"]["head"], "b" * 40)

    def merged_parent_fixture(self):
        from swarmhub.board import get_board
        run, _ = self.verified()
        parent = self.enroll_publisher(run)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.remote_metadata):
            action = self.action(parent, kind="merge", text="merge", key="initial-completed-merge")["message"]["action"]
            child = self.c.store.get("runs", action["run_id"])
            impl = self.c.claim("worker")["job"]
            self.finish(impl, {"ok": True, "summary": "Integrated", "data": {"git": self.git(impl, "d" * 40)}})
            test = self.c.claim("worker")["job"]
            self.finish(test, {"ok": True, "summary": "Checked", "data": {"git": self.git(test, "d" * 40),
                "commands": [{"argv": self.project["test_commands"][0], "returncode": 0}]}})
            review = self.c.claim("worker")["job"]
            self.finish(review, {"ok": True, "summary": '{"approved":true,"summary":"Reviewed"}',
                "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40}}})
            get_board(self.c).tick(); merge = self.c.claim("worker")["job"]
            self.finish(merge, {"ok": True, "summary": "GitHub verified actual publication", "data": {
                "git": {"base_commit": "c" * 40, "head": "d" * 40},
                "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0}],
                "merge": {"merged": True, "head": "d" * 40, "target_branch": "release", "pr_number": 1,
                    "pr_url": "https://github.com/owner/repo/pull/1", "verified_via": "github_api", "merge_commit": "8" * 40, "tree": "9" * 40}}})
        self.c.get_run(parent["id"])
        return self.c.store.get("runs", parent["id"])

    def own_merged_fixture(self):
        parent = self.merged_parent_fixture()
        return self.c.store.get("runs", parent["publication"]["run_id"])

    def test_own_actual_merge_same_source_and_target_is_not_offered_or_prepared_again(self):
        from swarmhub.publication import prepare_merge_followup
        parent = self.own_merged_fixture()
        runs = len(self.c.store.all("runs"))
        action = self.c.get_run(parent["id"])["followup_actions"]["merge"]
        self.assertFalse(action["available"])
        self.assertIn("already merged", action["reason"])
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=AssertionError("duplicate merge must not query or write GitHub")):
            with self.assertRaisesRegex(ValueError, "already merged"):
                prepare_merge_followup(self.c, parent, {"kind": "merge", "text": "merge"}, self.owner)
            response = self.action(parent, kind="merge", text="merge", key="duplicate-own")
        self.assertEqual(response["message"]["action"]["status"], "blocked")
        self.assertEqual(len(self.c.store.all("runs")), runs)

    def test_verified_only_source_still_offers_merge(self):
        from swarmhub.publication import merge_readiness
        run, _ = self.verified(); parent = self.enroll_publisher(run)
        self.assertTrue(merge_readiness(self.c, parent)["available"])

    def test_previously_merged_source_can_target_a_different_enrolled_branch(self):
        from swarmhub.publication import merge_readiness, prepare_merge_followup
        parent = self.own_merged_fixture()
        self.project["merge_branches"].append("preview")
        self.project["source_sync"]["branches"].append("preview")
        worker = self.c.store.get("workers", "worker"); worker["publication_scopes"][0]["branches"].append("preview")
        self.c.store.put("workers", worker)
        parent["target_branch"] = "preview"; self.c.store.put("runs", parent)
        ready = merge_readiness(self.c, parent)
        self.assertTrue(ready["available"])
        with patch("swarmhub.github_api.GitHubAPI._read", return_value={"name": "preview", "commit": {"sha": "e" * 40}}):
            prepared = prepare_merge_followup(self.c, parent, {"kind": "merge", "text": "merge"}, self.owner)
        self.assertEqual(prepared["target_branch"], "preview")
        self.assertEqual(parent["completion"]["target_branch"], "release")

    def test_tampered_actual_merge_receipt_fails_closed_without_already_merged_claim(self):
        from swarmhub.publication import merge_readiness
        parent = self.own_merged_fixture()
        merge = self.c.store.get("jobs", parent["merge_job_id"])
        original = deepcopy(merge)
        for changes in ({"head": "f" * 40}, {"merged": False}, {"verified_via": "model"}, {"pr_url": "https://github.com/other/repo/pull/1"}):
            merge = deepcopy(original); merge["result"]["data"]["merge"].update(changes); self.c.store.put("jobs", merge)
            with self.subTest(changes=changes):
                ready = merge_readiness(self.c, parent)
                self.assertFalse(ready["available"])
                self.assertIn("could not be verified", ready["reason"])
                self.assertNotIn("already merged", ready["reason"])

    def test_new_task_from_merged_parent_skips_delta_only_after_current_target_ancestry_confirmation(self):
        parent = self.merged_parent_fixture()
        calls = []
        def remote(path):
            self.assertFalse(self.c.store.db.in_transaction)
            calls.append(path)
            if path == "/branches/release":
                return {"name": "release", "commit": {"sha": "e" * 40}}
            if path == "/compare/" + "d" * 40 + "..." + "e" * 40:
                return {"status": "ahead", "merge_base_commit": {"sha": "d" * 40}}
            self.fail("Unexpected GitHub metadata read " + path)
        text = "Add a NEW feature after the previously published result"
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=remote):
            response = self.action(parent, text=text, key="after-merged")
        child = self.c.store.get("runs", response["message"]["action"]["run_id"])
        self.assertEqual(child["base_commit"], "e" * 40)
        self.assertTrue(child["continuation"]["already_integrated"])
        self.assertEqual(child["idea"], text)
        implementation = next(job for job in self.c.store.all("jobs", child["id"]) if job["stage"] == "implement")
        workspace = self.c._workspace(implementation, child)
        self.assertEqual(workspace["base_commit"], "e" * 40)
        self.assertNotIn("integration", workspace)
        self.assertEqual(workspace["bundles"], [])
        self.assertIn(text, implementation["prompt"])
        self.assertEqual(calls, ["/branches/release", "/compare/" + "d" * 40 + "..." + "e" * 40])
        self.assertEqual(self.c.store.get("runs", parent["id"]), parent)

    def test_diverged_target_retains_exact_verified_delta_despite_parent_publication_receipt(self):
        parent = self.merged_parent_fixture()
        calls = []
        def remote(path):
            self.assertFalse(self.c.store.db.in_transaction)
            calls.append(path)
            if path == "/branches/release":
                return {"name": "release", "commit": {"sha": "e" * 40}}
            if path == "/compare/" + "d" * 40 + "..." + "e" * 40:
                return {"status": "diverged", "merge_base_commit": {"sha": "f" * 40}}
            self.fail("Unexpected GitHub metadata read " + path)
        text = "Add a new feature to the diverged branch"
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=remote):
            response = self.action(parent, text=text, key="after-diverged")
        child = self.c.store.get("runs", response["message"]["action"]["run_id"])
        self.assertFalse(child["continuation"]["already_integrated"])
        self.assertEqual(child["idea"], text)
        implementation = next(job for job in self.c.store.all("jobs", child["id"]) if job["stage"] == "implement")
        workspace = self.c._workspace(implementation, child)
        self.assertEqual(workspace["base_commit"], "e" * 40)
        self.assertEqual((workspace["integration"]["base_commit"], workspace["integration"]["head"]), ("a" * 40, "b" * 40))
        artifact = workspace["integration"]["bundle"]
        self.assertEqual(self.c._artifact_meta(artifact["id"])["run_id"], child["id"])
        self.assertEqual(hashlib.sha256((self.c.artifacts_dir / (artifact["id"] + ".bundle")).read_bytes()).hexdigest(), artifact["sha256"])
        self.assertEqual(calls, ["/branches/release", "/compare/" + "d" * 40 + "..." + "e" * 40])


if __name__ == "__main__": unittest.main()
