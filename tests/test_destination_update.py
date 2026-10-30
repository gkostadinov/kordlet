"""A destination that moved before anything was published is brought up to date automatically.

On 2026-10-28 an Orbit task passed tests and review, but releases/v1.7.0 had moved
on while it ran. The merge adapter refused before pushing anything, Kordlet treated
that as an unknown publication outcome, and the task waited on the owner for good.
"""
from copy import deepcopy
import json
import time
import unittest
from unittest.mock import patch

import test_ci_recovery as ci_fixtures
from swarmhub import ci_recovery
from swarmhub.controller import Conflict
from swarmhub.worker import WorkerError
from tests import test_publication_pending as pending_fixtures


class DestinationUpdateTests(unittest.TestCase):
    def setUp(self):
        self.ci = ci_fixtures.CIRecoveryTests(); self.ci.setUp(); self.addCleanup(self.ci.doCleanups)
        self.c, self.board = self.ci.c, self.ci.board
        self.root, self.merge = self.ci.root, self.ci.merge

    def moved(self, job, target="e" * 40, **destination):
        run = self.c.store.get("runs", job["run_id"])
        return {"ok": False, "error": "destination_changed", "summary": "release moved on after this change was tested, so nothing was published.",
                "data": {"git": {"base_commit": run["base_commit"], "head": run["verified_commit"]},
                         "commands": [{"argv": ["@adapter:github-merge"], "returncode": 1, "duration_s": 1.0, "error": None}],
                         "destination": {"target_branch": "release", "target_head": target, "observed_at": time.time(),
                                         "verified_via": "github_api", **destination},
                         "failure": {"category": "publication", "reason": "destination_changed"}}}

    def state(self):
        return self.c.store.setting("ci_recovery:" + self.root["id"])

    def test_moved_destination_is_integrated_retested_and_merged_without_the_owner(self):
        self.ci.complete(self.merge, self.moved(self.merge))
        child = self.c.store.get("runs", self.state()["active_run_id"])
        self.assertEqual((child["base_commit"], child["recovery_kind"], child["source_context"]["branch"]), ("e" * 40, "destination_update", "release"))
        impl = [job for job in self.c.store.all("jobs", child["id"]) if job["stage"] == "implement"][0]
        self.assertFalse(impl.get("ci_source_repair_required"))
        self.assertIn("Integrate only the previously verified task's change", impl["prompt"])
        integration = self.c._workspace(impl, child)["integration"]
        self.assertEqual(integration["head"], "d" * 40)
        self.assertTrue(self.board.card(child["card_id"])["title"].startswith("Update for release: "))
        root_card = self.board.card(self.root["card_id"])
        self.assertEqual((root_card["attention"]["level"], root_card["attention"]["title"]), ("info", "Bringing the change up to date"))
        self.assertFalse(any(action.get("primary") for action in root_card["attention"]["actions"]))
        merge = self.ci.drive_to_merge(child)
        self.ci.complete(merge, self.ci.merge_success(merge))
        root = self.c.store.get("runs", self.root["id"])
        self.assertEqual((root["status"], root["completion"]["reason"], root["completion"]["via_run_id"]), ("completed", "destination_update", child["id"]))
        self.assertEqual(root["ci_recovery"]["reason_code"], "destination_updated")
        self.assertIn("brought up to date with release", root["summary"])
        self.assertEqual(self.board.card(root["card_id"])["lane"], "done")

    def test_a_merge_a_stopping_worker_never_started_is_queued_again_not_left_merging(self):
        # 2026-10-29: the Ubuntu worker took Structure's update merge while restarting; it sat at "merging" for hours.
        merge = self.merge
        interrupted = {"ok": False, "summary": "Job cancelled before execution.", "error": "cancelled"}
        for _ in range(3):
            self.ci.complete(merge, interrupted)
            job = self.c.store.get("jobs", merge["id"])
            self.assertEqual((job["status"], job["attempt_history"][-1]["reason"]), ("queued", "worker_stopped_before_merge"))
            self.assertEqual(self.c.store.get("runs", self.root["id"])["status"], "merging")
            with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.ci.f.remote_metadata):
                merge = self.c.claim("worker")["job"]
            self.assertEqual(merge["id"], job["id"])
        self.ci.complete(merge, interrupted)
        self.assertEqual(self.c.store.get("runs", self.root["id"])["status"], "blocked")
        self.assertEqual(self.c.store.get("jobs", merge["id"])["status"], "failed")

    def test_an_earlier_linked_task_that_merges_after_a_ci_rerun_completes_the_original(self):
        # On 2026-10-28 the update's PR failed CI only because the runner's disk was full; its CI repair found nothing to change.
        self.ci.complete(self.merge, self.moved(self.merge))
        update = self.c.store.get("runs", self.state()["active_run_id"])
        merge = self.ci.drive_to_merge(update)
        failure = self.ci.failure(merge, "e" * 40, 21)
        self.ci.complete(merge, failure)
        repair = self.c.store.get("runs", self.state()["active_run_id"])
        self.assertNotEqual(repair["id"], update["id"])
        from swarmhub.publication import reconcile
        row = {"number": 21, "html_url": "https://github.com/owner/repo/pull/21", "state": "open", "merged": False, "draft": False,
               "head": {"sha": "f" * 40, "ref": "codex/kordlet/" + update["id"], "repo": {"full_name": "owner/repo"}},
               "base": {"ref": "release", "repo": {"full_name": "owner/repo"}}}
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=lambda path: row if path == "/pulls/21" else {"name": "release", "commit": {"sha": "e" * 40}}):
            reconcile(self.c, update["id"], {"job_id": merge["id"], "pr_number": 21, "idempotency_key": "ci-rerun-passed"})
        resumed = self.c.claim("worker")["job"]
        self.assertEqual(resumed["id"], merge["id"])
        self.ci.complete(resumed, self.ci.merge_success(resumed, 21))
        self.c.tick()
        root = self.c.store.get("runs", self.root["id"])
        self.assertEqual((root["status"], root["completion"]["via_run_id"]), ("completed", update["id"]))
        self.assertEqual(self.board.card(self.root["card_id"])["lane"], "done")
        closed = self.c.store.get("runs", repair["id"])
        self.assertEqual((closed["status"], closed["ci_recovery"]["status"]), ("cancelled", "superseded"))
        self.assertFalse(any(job["status"] in {"queued", "running"} for job in self.c.store.all("jobs", repair["id"])))
        self.assertEqual(self.board.card(repair["card_id"])["lane"], "done")
        self.assertIsNone(self.c.claim("worker")["job"])

    def pushed(self, job):
        run = self.c.store.get("runs", job["run_id"])
        return {"ok": True, "summary": "Pushed the verified head", "data": {"git": {"base_commit": run["base_commit"], "head": run["verified_commit"]},
                "commands": [{"argv": ["@adapter:github-merge"], "returncode": 0, "duration_s": 1.0, "error": None}],
                "merge": {"merged": True, "head": run["verified_commit"], "target_branch": "release", "method": "direct_push",
                          "merge_commit": run["verified_commit"], "tree": "8" * 40, "verified_via": "github_api"}}}

    def test_a_release_branch_completes_from_a_direct_push_only_when_enrolled_and_never_for_main(self):
        # Owner rule (2026-10-29): only the default branch merges through a PR.
        for settings, merged in (({}, False), ({"direct_push": True, "default_branch": "release"}, False),
                                 ({"direct_push": True, "default_branch": "main"}, True)):
            with self.subTest(settings=settings):
                self.ci.setUp(); self.c, self.board, self.root, self.merge = self.ci.c, self.ci.board, self.ci.root, self.ci.merge
                self.ci.f.project.update(settings)
                self.ci.complete(self.merge, self.pushed(self.merge))
                root = self.c.store.get("runs", self.root["id"])
                self.assertEqual(root["status"] == "completed", merged, root.get("summary"))
                if merged:
                    self.assertEqual(self.c.store.get("jobs", self.merge["id"])["result"]["data"]["merge"]["method"], "direct_push")

    def test_a_repair_carried_forward_by_a_newer_update_shows_that_update_as_moving(self):
        self.ci.complete(self.merge, self.moved(self.merge))
        update = self.c.store.get("runs", self.state()["active_run_id"])
        merge = self.ci.drive_to_merge(update)
        self.ci.complete(merge, self.ci.failure(merge, "e" * 40, 21))
        repair = self.c.store.get("runs", self.state()["active_run_id"])
        merge = self.ci.drive_to_merge(repair, "1" * 40)
        self.ci.complete(merge, self.moved(merge, "2" * 40))
        newest = self.c.store.get("runs", self.state()["active_run_id"])
        self.assertNotIn(newest["id"], {update["id"], repair["id"]})
        self.c.tick()
        attention = self.board.card(repair["card_id"])["attention"]
        self.assertEqual((attention["level"], attention["title"]), ("info", "Bringing the change up to date"))

    def test_a_stopped_update_task_is_one_entry_on_its_own_card_not_a_second_one_on_the_original(self):
        # On 2026-10-29 both cards sat under Needs you; the original offered to start yet another update.
        self.ci.complete(self.merge, self.moved(self.merge))
        update = self.c.store.get("runs", self.state()["active_run_id"])
        with self.c.store.transaction():
            for job in self.c.store.all("jobs", update["id"]):
                if job["status"] in {"queued", "running"}: job["status"] = "cancelled"; self.c.store.put("jobs", job)
            update.update(status="blocked", summary="Automatic recovery stopped: code repair budget exhausted."); self.c.store.put("runs", update)
        self.c.tick()
        self.assertEqual(self.c.store.get("runs", self.root["id"])["ci_recovery"]["reason_code"], "destination_update_stopped")
        attention = self.board.card(self.root["card_id"])["attention"]
        self.assertEqual((attention["level"], attention["title"]), ("info", "The update task stopped"))
        self.assertFalse(any(action.get("primary") for action in attention["actions"]))
        self.assertIsNotNone(self.board.card(update["card_id"])["attention"])

    def test_unverified_or_unmoved_receipts_never_start_work(self):
        for change in ({"verified_via": "model"}, {"target_head": self.root["base_commit"]}, {"target_branch": "main"}, {"observed_at": 1}):
            with self.subTest(change=change):
                self.ci.setUp(); self.c, self.board, self.root, self.merge = self.ci.c, self.ci.board, self.ci.root, self.ci.merge
                result = self.moved(self.merge); result["data"]["destination"].update(change)
                self.ci.complete(self.merge, result)
                self.assertIsNone(self.state())
                self.assertEqual(self.c.store.get("runs", self.root["id"])["status"], "blocked")

    def test_repeated_moves_stop_at_the_update_limit_and_say_why(self):
        agent_updates = [{"kind": "destination_update", "run_id": "run-earlier-" + str(index)} for index in range(ci_recovery.UPDATE_LIMIT)]
        self.c.store.set_setting("ci_recovery:" + self.root["id"], {"attempts": 0, "updates": ci_recovery.UPDATE_LIMIT, "entries": agent_updates})
        self.ci.complete(self.merge, self.moved(self.merge))
        public = self.c.store.get("runs", self.root["id"])["ci_recovery"]
        self.assertEqual((public["status"], public["reason_code"]), ("needs_owner", "destination_update_stopped"))
        self.assertIn("moved on before each of the 4 merges", public["summary"])
        self.assertIn("4 needed an agent", public["summary"])

    def catch_up(self, child, head="f" * 40, identical=True):
        """The worker applied the verified change cleanly to the newer destination, with no agent; then Test passed."""
        impl = self.c.claim("worker")["job"]
        self.assertEqual((impl["stage"], impl["run_id"]), ("implement", child["id"]))
        self.assertTrue(self.c._workspace(impl, child)["integration"]["mechanical"])
        source = child["continuation"]
        self.ci.complete(impl, {"ok": True, "summary": "The verified change applied cleanly", "data": {"git": self.ci.f.git(impl, head),
            "integration": {"mechanical": True, "identical": identical, "source_head": source["source_head"],
                            "source_base_commit": source["source_base_commit"]}}})
        test = self.c.claim("worker")["job"]
        self.ci.complete(test, {"ok": True, "summary": "All trusted commands passed", "data": {"git": self.ci.f.git(test, head),
            "commands": [{"argv": self.ci.f.project["test_commands"][0], "returncode": 0}]}})
        return self.c.store.get("runs", child["id"])

    def next_merge(self):
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.ci.f.remote_metadata):
            self.board.tick()
        merge = self.c.claim("worker")["job"]
        self.assertEqual(merge["stage"], "merge")
        return merge

    def test_a_clean_update_only_reruns_tests_and_merges_with_the_earlier_approval(self):
        # 2026-10-29: every catch-up ran an agent and a fresh review for about an hour; releases/v1.7.0 moved on each time.
        self.ci.complete(self.merge, self.moved(self.merge))
        child = self.catch_up(self.c.store.get("runs", self.state()["active_run_id"]))
        reviews = [job for job in self.c.store.all("jobs", child["id"]) if job["stage"] == "review"]
        self.assertEqual([(job["status"], job["carried_review_job_id"]) for job in reviews], [("succeeded", self.root["review_job_id"])])
        merge = self.next_merge()
        self.ci.complete(merge, self.ci.merge_success(merge))
        self.assertEqual(self.c.store.get("runs", self.root["id"])["status"], "completed")

    def test_an_update_whose_lines_changed_is_reviewed_again_for_its_integration(self):
        self.ci.complete(self.merge, self.moved(self.merge))
        self.catch_up(self.c.store.get("runs", self.state()["active_run_id"]), identical=False)
        review = self.c.claim("worker")["job"]
        self.assertEqual(review["stage"], "review")
        self.assertIn("Judge the integration", review["prompt"])

    def test_clean_updates_keep_catching_a_busy_branch_until_their_own_limit_and_the_owner_renews_it(self):
        merge = self.merge
        for index in range(ci_recovery.QUICK_UPDATE_LIMIT):
            self.ci.complete(merge, self.moved(merge, format(index + 1, "x") * 40))
            child = self.c.store.get("runs", self.state()["active_run_id"])
            self.assertEqual(child["base_commit"], format(index + 1, "x") * 40)
            self.catch_up(child)
            merge = self.next_merge()
        self.ci.complete(merge, self.moved(merge, "0" * 40))
        public = self.c.store.get("runs", self.root["id"])["ci_recovery"]
        self.assertEqual(public["reason_code"], "destination_update_stopped")
        self.assertIn("(0 needed an agent)", public["summary"])
        stopped = self.c.store.get("runs", merge["run_id"])
        with self.c.store.transaction():  # the owner's "Bring up to date and merge"
            ci_recovery.handle_destination_moved(self.c, stopped, self.c.store.get("jobs", merge["id"]), self.moved(merge, "0" * 40)["data"]["destination"], owner=True)
        self.assertEqual(self.c.store.get("runs", self.root["id"])["ci_recovery"]["reason_code"], "destination_update")

    def test_a_merge_stopped_before_the_worker_reported_moves_can_be_brought_up_to_date(self):
        legacy = self.moved(self.merge)
        legacy.update(error="command_failed", summary="Merge command 1 failed.\nDestination changed; integrate and retest before publication")
        for key in ("destination", "failure"): legacy["data"].pop(key)
        with self.c.store.transaction():  # an older failed step of the run, as on the live Orbit card
            earlier = next(job for job in self.c.store.all("jobs", self.root["id"]) if job["stage"] == "review")
            earlier = {**earlier, "id": "job-earlier-review", "status": "failed", "cycle": -1, "result": {"ok": False, "summary": "Not approved"}}
            self.c.store.put("jobs", earlier)
        self.ci.complete(self.merge, legacy)
        attention = self.board.card(self.root["card_id"])["attention"]
        self.assertEqual(attention["title"], "release moved before the merge")
        action = attention["actions"][0]
        self.assertEqual((action["id"], action.get("primary"), action["path"]),
                         ("update-destination", True, "/api/v1/runs/" + self.root["id"] + "/update-destination"))
        self.assertNotIn("won't retry automatically", attention["explanation"])
        action = {**action, "body": {**action["body"], "idempotency_key": "attention-update"}}  # the page keys every action
        rows = {"/branches/release": {"name": "release", "commit": {"sha": "e" * 40}},
                "/compare/" + "d" * 40 + "...release": {"status": "diverged", "ahead_by": 1, "behind_by": 1}}
        def read(path):
            return deepcopy(rows[path]) if path in rows else [] if path.startswith("/pulls?") else self.fail(path)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=lambda path: [{"number": 3}] if path.startswith("/pulls?") else read(path)):
            with self.assertRaises(Conflict): ci_recovery.start_destination_update(self.c, self.root["id"], action["body"])
        closed = [{"number": 3, "state": "closed", "merged_at": None}]  # e.g. a PR the owner closed: no longer publishing
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=lambda path: closed if path.startswith("/pulls?") else read(path)):
            response = ci_recovery.start_destination_update(self.c, self.root["id"], action["body"])
        child = self.c.store.get("runs", response["linked_run_id"])
        self.assertEqual((child["base_commit"], child["recovery_kind"]), ("e" * 40, "destination_update"))
        with self.assertRaises(Conflict): ci_recovery.start_destination_update(self.c, self.root["id"], action["body"])

    def test_the_owner_can_update_a_change_whose_tested_head_github_never_saw(self):
        # 2026-10-30: a direct push publishes the tested head only when it merges, so the compare read 404'd and the button failed.
        agent_updates = [{"kind": "destination_update", "run_id": "run-earlier-" + str(index)} for index in range(ci_recovery.UPDATE_LIMIT)]
        self.c.store.set_setting("ci_recovery:" + self.root["id"], {"attempts": 0, "entries": agent_updates})
        self.ci.complete(self.merge, self.moved(self.merge))
        self.assertEqual(self.c.store.get("runs", self.root["id"])["ci_recovery"]["reason_code"], "destination_update_stopped")
        from swarmhub.github_api import GitHubNotFound
        def read(path):
            if path.startswith("/compare/"): raise GitHubNotFound("never pushed")
            return [] if path.startswith("/pulls?") else {"name": "release", "commit": {"sha": "3" * 40}}
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=read):
            response = ci_recovery.start_destination_update(self.c, self.root["id"], {"job_id": self.merge["id"], "idempotency_key": "owner"})
        child = self.c.store.get("runs", response["linked_run_id"])
        self.assertEqual((child["base_commit"], child["recovery_kind"]), ("3" * 40, "destination_update"))


class DestinationWorkerTests(unittest.TestCase):
    def setUp(self):
        self.fixture = pending_fixtures.PendingWorkerTests(); self.fixture.setUp(); self.addCleanup(self.fixture.doCleanups)
        self.worker, self.root, self.head = self.fixture.worker, self.fixture.root, self.fixture.head
        self.local, self.job = self.fixture.local, self.fixture.job
        self.job.update(id="job-merge", run_id="run-fixture")
        self.job["workspace"]["base_commit"] = "b" * 40
        (self.root / "merge-pending.json").unlink()
        self.fixture.process.return_value = {"returncode": 1, "error": None, "duration_s": .1}
        (self.root / "merge-destination-moved.json").write_text(json.dumps({"target_branch": "release", "target_head": "e" * 40,
            "tested_base": "b" * 40, "head": self.head, "source_branch": "codex/kordlet/run-fixture"}))
        self.rows = {"/branches/release": {"name": "release", "commit": {"sha": "f" * 40}}}
        self.pulls = []
        self.fixture.remote.return_value._read.side_effect = lambda path: deepcopy(self.pulls if path.startswith("/pulls?") else self.rows[path])

    def execute(self):
        return self.worker._command_stage(self.job, self.root, self.local, lambda: False, lambda *_: None)

    def test_github_confirmed_move_without_a_pull_request_is_reported_with_the_newest_head(self):
        result = self.execute()
        self.assertEqual(result["error"], "destination_changed")
        self.assertEqual(result["data"]["failure"], {"category": "publication", "reason": "destination_changed"})
        self.assertEqual({key: result["data"]["destination"][key] for key in ("target_branch", "target_head", "verified_via")},
                         {"target_branch": "release", "target_head": "f" * 40, "verified_via": "github_api"})

    def test_an_enrolled_release_branch_is_pushed_directly_and_verified_on_github(self):
        (self.root / "merge-destination-moved.json").unlink()
        receipt = {"merged": True, "target_branch": "release", "head": self.head, "method": "direct_push", "merge_commit": self.head, "tree": "8" * 40}
        (self.root / "merge-result.json").write_text(json.dumps(receipt))
        self.fixture.process.return_value = {"returncode": 0, "error": None, "duration_s": .1}
        self.fixture.remote.return_value.pushed_branch.return_value = {"merged": True, "target_branch": "release", "head": self.head,
                                                                        "method": "direct_push", "merge_commit": self.head}
        for side in (self.local, self.job["project_config"]):
            side.update(direct_push=True, default_branch="main")
        self.worker._command_environment.side_effect = lambda *_args, **_kwargs: {}
        result = self.execute()
        self.assertTrue(result["ok"], result)
        self.assertEqual((result["data"]["merge"]["method"], result["data"]["merge"]["verified_via"]), ("direct_push", "github_api"))
        env = self.fixture.process.call_args.kwargs["env"]
        self.assertEqual((env["KORDLET_MERGE_METHOD"], env["KORDLET_DEFAULT_BRANCH"]), ("direct", "main"))
        self.fixture.remote.return_value.pushed_branch.assert_called_once_with("release", self.head)
        self.job["project_config"]["direct_push"] = False  # the controller alone never authorizes it, nor the worker alone
        with self.assertRaises(WorkerError):
            self.execute()
        self.assertNotIn("KORDLET_MERGE_METHOD", self.fixture.process.call_args.kwargs["env"])

    def test_an_existing_pull_request_or_unmoved_branch_is_never_reported_as_unpublished(self):
        for rows, pulls in (({"/branches/release": {"name": "release", "commit": {"sha": "b" * 40}}}, []), (self.rows, [{"number": 9}])):
            self.rows, self.pulls = rows, pulls
            with self.subTest(pulls=pulls):
                result = self.execute()
                self.assertEqual(result["error"], "command_failed")
                self.assertNotIn("destination", result["data"])


if __name__ == "__main__":
    unittest.main()
