"""Repository-scoped private publishers cannot grant fleet-wide merge authority."""
from copy import deepcopy
import json
from pathlib import Path
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from unittest.mock import Mock, patch

from swarmhub.controller import Controller
from swarmhub.management import publication_scope, publication_scopes
from swarmhub import projects
from swarmhub.worker import Worker
from scripts.merge_github_pr import GitHubMerge, MergeBlocked


META = {"github_repo": "owner/repo", "name": "repo", "default_branch": "main", "available": True,
        "branches": [{"name": "main", "protected": True}, {"name": "release", "protected": False}]}
SCOPE = {"repo": "owner/repo", "branches": ["release"], "policy": "pull_request"}


class PublicationPolicyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": str(Path(self.temp.name) / "state"),
                       "projects": {"fixture": {"authorization": "Test only"}},
                       "worker_tokens": {"one": "/private/one.key", "two": "/private/two.key"},
                       "worker_projects": {"one": ["fixture"], "two": ["fixture"]}}
        self.c = Controller(deepcopy(self.config)); self.addCleanup(self.c.store.close)
        self.preview = patch("swarmhub.projects.preview", return_value=deepcopy(META)).start()
        self.addCleanup(patch.stopall)
        self.register()

    def register(self, scopes=None, worker="one", advertised=None):
        return self.c.register_worker({"id": worker, "machine": worker, "harnesses": ["codex"],
            "projects": ["fixture"] if advertised is None else advertised,
            "capabilities": ["github-pr-merge-v1"],
            "publication_scopes": deepcopy([SCOPE] if scopes is None else scopes)}, worker)

    def create(self, **publication):
        return projects.create(self.c, {"github_repo": "owner/repo", "idempotency_key": "create-once",
            "worker_ids": ["one"], "test_command": "npm test", "publication": {"mode": "auto_merge", **publication}})["project"]

    def ready_project(self):
        public = self.create()
        self.register(advertised=["fixture", public["id"]])
        return public["id"]

    def test_registration_stores_only_strict_bounded_metadata_and_replaces_revoked_scope(self):
        worker = self.c.snapshot()["workers"][0]
        self.assertEqual(worker["publication_scopes"], [SCOPE])
        self.assertEqual(self.c.nodes()["nodes"][0]["publication_scopes"], [SCOPE])
        for scopes in ([{**SCOPE, "command": ["/private/helper"]}], [{**SCOPE, "token_file": "/private/key"}],
                       [{**SCOPE, "repo": "https://github.com/owner/repo"}], [{**SCOPE, "policy": []}],
                       [{**SCOPE, "branches": ["*"]}], [SCOPE, SCOPE], [SCOPE] * 33,
                       [{**SCOPE, "branches": [str(i) for i in range(101)]}]):
            with self.subTest(scopes=scopes), self.assertRaises(ValueError):
                self.register(scopes)
            self.assertEqual(self.c.store.get("workers", "one")["publication_scopes"], [SCOPE])
        self.register([])
        self.assertIsNone(publication_scope(self.c.store.get("workers", "one"), "owner/repo"))

    def test_global_capability_and_another_repository_never_authorize_new_project(self):
        for scopes in ([], [{**SCOPE, "repo": "other/repo"}]):
            self.register(scopes)
            with self.subTest(scopes=scopes), self.assertRaisesRegex(ValueError, "privately authorized"):
                self.create()
            self.assertEqual(self.c.store.setting("managed_projects", {}), {})

    def test_automatic_policy_infers_only_private_branch_intersection_and_keeps_commands_fixed(self):
        public = self.create()
        project = self.c.project(public["id"])
        self.assertEqual(project["merge_branches"], ["release"])
        self.assertEqual(project["default_target_branch"], "release")
        self.assertEqual(project["merge_policy"], "pull_request")
        self.assertEqual(project["merge_worker"], "one")
        self.assertEqual(project["merge_commands"], [["@adapter:github-merge"]])
        self.assertTrue(project["auto_merge"])
        # Publication remains connecting until the selected publisher has the project.
        self.assertEqual(public["publication"]["status"], "needs_worker")
        self.register(advertised=["fixture", public["id"]])
        self.assertEqual(projects._public(self.c, public["id"], project)["publication"], {"mode": "auto_merge", "status": "ready"})
        manifest = projects.manifests(self.c, "one")["projects"][0]
        self.assertEqual(manifest["merge_branches"], ["release"])
        self.assertEqual(manifest["merge_commands"], [["@adapter:github-merge"]])

    def test_explicit_unenrolled_branch_and_policy_mismatch_are_rejected(self):
        for request in ({"branches": ["main"]}, {"branches": ["release", "main"]}, {"protection": "strict"},
                        {"branches": None}, {"branches": []}, {"branches": ["--all"]}, {"worker_id": "two"}):
            with self.subTest(request=request), self.assertRaises(ValueError):
                self.create(**request)
        self.assertEqual(self.c.store.setting("managed_projects", {}), {})

    def test_strict_private_policy_is_inferred_and_cannot_be_weakened_by_request(self):
        self.register([{**SCOPE, "policy": "protected_pr"}])
        with self.assertRaises(ValueError): self.create(protection="repository")
        public = self.create()
        self.assertEqual(self.c.project(public["id"])["merge_policy"], "protected_pr")
        self.assertEqual(self.c.project(public["id"])["publication"]["protection"], "strict")

    def test_publisher_selection_skips_global_only_or_wrong_repository_worker(self):
        self.register([{**SCOPE, "repo": "other/repo"}])
        self.register(worker="two")
        public = projects.create(self.c, {"github_repo": "owner/repo", "idempotency_key": "selected-once",
            "worker_ids": ["one", "two"], "test_command": "npm test", "publication": {"mode": "auto_merge"}})["project"]
        self.assertEqual(self.c.project(public["id"])["merge_worker"], "two")

    def test_stale_disabled_or_revoked_publisher_cannot_be_selected(self):
        for change in ("stale", "disabled", "revoked"):
            self.register()
            worker = self.c.store.get("workers", "one")
            worker["last_seen"] = time.time() - 60 if change == "stale" else time.time()
            self.c.store.put("workers", worker)
            self.c.store.put("nodes", {"id": "one", "enabled": change != "disabled", "revoked": change == "revoked", "projects": ["fixture"]})
            with self.subTest(change=change), self.assertRaises(ValueError): self.create()
            self.c.store.put("nodes", {"id": "one", "enabled": True, "revoked": False, "projects": ["fixture"]})

    def test_public_status_tracks_scope_policy_branch_freshness_and_revocation(self):
        project_id = self.ready_project()
        project = self.c.project(project_id)
        original = deepcopy(self.c.store.get("workers", "one"))
        for change in ({"publication_scopes": []}, {"publication_scopes": [{**SCOPE, "repo": "other/repo"}]},
                       {"publication_scopes": [{**SCOPE, "policy": "protected_pr"}]},
                       {"publication_scopes": [{**SCOPE, "branches": ["main"]}]},
                       {"last_seen": time.time()-60}, {"projects": ["fixture"]}):
            self.c.store.put("workers", {**original, **change})
            with self.subTest(change=change):
                publication = projects._public(self.c, project_id, project)["publication"]
                self.assertEqual(publication["status"], "needs_worker")
                self.assertIn("authorized", publication["reason"])
        self.c.store.put("workers", original)
        self.c.set_node("one", {"enabled": False})
        self.assertEqual(projects._public(self.c, project_id, project)["publication"]["status"], "needs_worker")
        self.c.set_node("one", {"enabled": True})
        self.c.deregister_node("one")
        self.assertEqual(projects._public(self.c, project_id, project)["publication"]["status"], "needs_worker")

    def test_verify_selection_withdraws_publication_and_unrelated_edit_preserves_policy(self):
        project_id = self.ready_project()
        projects.update(self.c, project_id, {"name": "Renamed"})
        self.assertEqual(self.c.project(project_id)["merge_branches"], ["release"])
        projects.update(self.c, project_id, {"publication": {"mode": "verify"}})
        project = self.c.project(project_id)
        self.assertFalse(project["merge_enabled"])
        self.assertEqual(project["merge_commands"], [])
        self.assertEqual(projects._public(self.c, project_id, project)["publication"], {"mode": "verify", "status": "ready"})


    def test_direct_push_for_non_default_branches_is_an_owner_switch_allowed_mid_run(self):
        project_id = self.ready_project()
        with patch.object(projects, "_busy", return_value=True):
            with self.assertRaises(Exception):
                projects.update(self.c, project_id, {"name": "Renamed while busy"})
            projects.update(self.c, project_id, {"direct_push": True})
            with self.assertRaises(ValueError):
                projects.update(self.c, project_id, {"direct_push": "yes"})
        project = self.c.project(project_id)
        self.assertIs(project["direct_push"], True)
        self.assertTrue(projects._public(self.c, project_id, project)["publication"]["direct_push"])
        manifest = next(item for item in projects.manifests(self.c, "one")["projects"] if item["id"] == project_id)
        self.assertIs(manifest["direct_push"], True)

class PublisherAdvertisementTests(unittest.TestCase):
    def worker(self, private, enabled=True):
        worker = Worker.__new__(Worker)
        worker.id = worker.machine = "publisher"
        worker.harnesses = {}; worker.projects = {}; worker.evidence_answers = False
        worker.private_history = worker.private_history_node = None
        worker._hub_ready = True; worker.config = {}
        worker.managed_projects = SimpleNamespace(enabled=enabled, options={"publication": private}, observations=lambda: {})
        worker._local_harness_profiles = lambda: {}
        worker._request = Mock(return_value={})
        return worker

    def test_private_command_paths_and_extra_fields_never_enter_registration(self):
        worker = self.worker({"Owner/Repo": {"branches": ["release"], "policy": "pull_request",
            "command": ["/private/secret-marker-helper", "--allow-unprotected"], "token_file": "/private/reader.key"}})
        worker._advertise()
        body = worker._request.call_args.args[1]
        self.assertEqual(body["publication_scopes"], [SCOPE])
        self.assertIn("github-pr-merge-v1", body["capabilities"])
        self.assertNotIn("/private", json.dumps(body)); self.assertNotIn("secret-marker", json.dumps(body))

    def test_disabled_or_invalid_private_enrollment_is_not_advertised(self):
        for private, enabled in (({"owner/repo": {"branches": ["release"], "policy": "pull_request", "command": ["helper"]}}, False),
            ({"owner/repo": {"branches": ["*"], "policy": "pull_request", "command": ["helper"]}}, True),
            ({"owner/repo": {"branches": ["release"], "policy": "pull_request"}}, True)):
            worker = self.worker(private, enabled); worker._advertise()
            body = worker._request.call_args.args[1]
            self.assertEqual(body["publication_scopes"], [])
            self.assertNotIn("github-pr-merge-v1", body["capabilities"])


class NormalGitHubRuleTests(unittest.TestCase):
    def test_unprotected_mode_still_pins_base_and_waits_for_normal_pr_rules(self):
        with tempfile.TemporaryDirectory() as directory:
            head, base = "a"*40, "b"*40
            env = {"KORDLET_GITHUB_REPO": "owner/repo", "KORDLET_EXPECTED_COMMIT": head,
                "KORDLET_BASE_COMMIT": base, "KORDLET_TARGET_BRANCH": "release", "KORDLET_RUN_ID": "run-test",
                "KORDLET_EVIDENCE_DIR": directory}
            def command(argv, **kwargs):
                if argv[1:3] == ["check-ref-format", "--branch"]: return b"release\n"
                if argv[1:] == ["rev-parse", "HEAD"]: return head.encode()
                if argv[1] == "rev-parse": return b"c"*40
                return b""
            with patch("scripts.merge_github_pr.run", side_effect=command) as run:
                adapter = GitHubMerge(env, require_protection=False)
                def api(path, body=None, method=None):
                    if path == "/branches/release": return {"name": "release", "protected": False, "commit": {"sha": base}}
                    if path.startswith("/pulls?"): return [{"number": 4}]
                    if path == "/pulls/4": return {"head": {"sha": head}, "base": {"ref": "release"}, "merged": False, "mergeable": True, "mergeable_state": "blocked"}
                    raise AssertionError("Unexpected mutation: " + path)
                with patch.object(adapter, "api", side_effect=api) as remote, self.assertRaisesRegex(MergeBlocked, "normal checks/reviews"):
                    adapter.publish(wait_seconds=0)
                self.assertTrue(all(call.kwargs.get("method") != "PUT" and len(call.args) == 1 for call in remote.call_args_list))
                self.assertFalse((Path(directory) / "merge-result.json").exists())
                self.assertFalse(any("--admin" in call.args[0] or "--force" in call.args[0] for call in run.call_args_list))
                with patch.object(adapter, "api", return_value={"commit": {"sha": "d"*40}}), self.assertRaisesRegex(MergeBlocked, "Destination changed"):
                    adapter.publish(dry_run=True)


if __name__ == "__main__": unittest.main()
