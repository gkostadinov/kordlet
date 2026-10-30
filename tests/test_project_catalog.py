"""Codex project catalog imports are durable metadata, never execution policy."""
from copy import deepcopy
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.controller import Conflict, Controller
from swarmhub import projects


class ProjectCatalogTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.config = {"data_dir": str(self.root / "data"), "projects": {
            "fixture": {"authorization": "Separate fixture"}},
            "worker_tokens": {name: "/private/" + name + ".key" for name in ("answer", "other", "revoked")},
            "worker_projects": {name: ["fixture"] for name in ("answer", "other", "revoked")},
            "session_history": {"answer_workers": ["answer", "revoked", "unknown"]}}
        self.c = Controller(deepcopy(self.config))
        self.addCleanup(self.c.store.close)
        with self.c.lock, self.c.store.transaction():
            self.c.store.put("nodes", {"id": "revoked", "projects": ["fixture"], "revoked": True, "enabled": False})

    def entry(self, **changes):
        value = {"source_id": "codex-project-a", "name": "Research", "machine": "macbook", "path": "/Users/example/Development/Research"}
        value.update(changes)
        return value

    def import_entries(self, *entries, **body):
        return projects.import_catalog(self.c, {"entries": list(entries or [self.entry()]), **body})

    def test_import_is_history_only_without_jobs_network_or_source_provisioning(self):
        with patch("swarmhub.projects.preview", side_effect=AssertionError("No GitHub reads")), patch.object(self.c, "submit", side_effect=AssertionError("No jobs")):
            response = self.import_entries()
        self.assertEqual(response["imported"], 1)
        public = response["projects"][0]
        self.assertTrue(public["catalog"])
        self.assertTrue(public["history_only"])
        self.assertFalse(public["managed"])
        self.assertEqual(public["kind"], "catalog")
        self.assertEqual(public["readiness"]["status"], "needs_source")
        self.assertIn("History ready", public["readiness"]["message"])
        self.assertNotIn("/Users/example", json.dumps(public))
        definition = self.c.project(public["id"])
        self.assertEqual(definition["completion_action"], "verify")
        self.assertEqual(definition["merge_policy"], "never")
        for key in ("test_commands", "deploy_commands", "merge_commands"):
            self.assertEqual(definition[key], [])
        self.assertFalse(definition["auto_deploy"])
        self.assertEqual(self.c.store.all("jobs"), [])
        self.assertEqual(self.c.store.all("runs"), [])
        self.assertEqual(projects.manifests(self.c, "answer")["projects"], [])

    def test_mixed_local_then_repository_batch_handles_nullable_remotes(self):
        response = self.import_entries(self.entry(), self.entry(source_id="repository", name="Repository",
            path="/home/user/repository", github_repo="owner/repository"))
        self.assertEqual(response["imported"], 2)
        replay = self.import_entries(self.entry(), self.entry(source_id="repository", name="Repository",
            path="/home/user/repository", github_repo="owner/repository"))
        self.assertEqual(replay["imported"], 0)

    def test_restart_dedup_and_idempotency_preserve_exact_directory(self):
        response = self.import_entries(idempotency_key="import-a")
        project_id = response["projects"][0]["id"]
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        self.assertEqual(restarted.project(project_id)["history_directories"], [
            {"machine": "macbook", "path": self.entry()["path"], "subtree": False}])
        self.assertIn(project_id, restarted.config["history_worker_projects"]["answer"])
        self.assertNotIn(project_id, restarted.config["worker_projects"]["answer"])
        replay = projects.import_catalog(restarted, {"entries": [self.entry()], "idempotency_key": "import-a"})
        self.assertEqual(replay, response)
        repeated = projects.import_catalog(restarted, {"entries": [self.entry()]})
        self.assertEqual(repeated["imported"], 0)
        self.assertEqual(repeated["projects"][0]["id"], project_id)
        with self.assertRaises(Conflict):
            projects.import_catalog(restarted, {"entries": [self.entry(name="Changed")], "idempotency_key": "import-a"})

    def test_only_explicit_existing_nonrevoked_history_workers_receive_grants(self):
        project_id = self.import_entries()["projects"][0]["id"]
        self.assertIn(project_id, self.c.config["history_worker_projects"]["answer"])
        self.assertIn(project_id, self.c.store.setting("history_worker_projects")["answer"])
        self.assertNotIn(project_id, self.c.config["worker_projects"]["answer"])
        self.assertIsNone(self.c.store.get("nodes", "answer"))
        self.assertNotIn(project_id, self.c.config["worker_projects"]["other"])
        self.assertNotIn(project_id, self.c.store.get("nodes", "revoked")["projects"])
        self.assertNotIn("other", self.c.config["history_worker_projects"])
        self.assertNotIn("revoked", self.c.config["history_worker_projects"])
        self.assertTrue(self.c.store.get("nodes", "revoked")["revoked"])
        self.assertIsNone(self.c.store.get("nodes", "unknown"))

    def test_managed_orbit_reused_by_repo_and_name_ipad_remains_distinct(self):
        metadata = {"available": True, "github_repo": "owner/orbit", "name": "Orbit", "default_branch": "main",
                    "branches": [{"name": "main", "protected": True}]}
        with patch("swarmhub.projects.preview", return_value=metadata):
            managed = projects.create(self.c, {"github_repo": "owner/orbit", "name": "Orbit", "test_command": "npm test", "worker_ids": ["other"], "idempotency_key": "managed"})["project"]["id"]
        response = self.import_entries(self.entry(name="Orbit", github_repo="owner/orbit"),
            self.entry(source_id="codex-ipad", name="Orbit iPad", path="/Users/example/Development/Orbit-iPad", github_repo="owner/orbit"))
        self.assertEqual(response["reused"], 1)
        self.assertEqual(response["imported"], 1)
        self.assertEqual(response["projects"][0]["id"], managed)
        self.assertNotEqual(response["projects"][1]["id"], managed)
        self.assertTrue(response["projects"][1]["history_only"])
        self.assertEqual(self.c.project(managed)["test_commands"], [["npm", "test"]])
        self.assertNotIn(managed, self.c.config["worker_projects"]["answer"], "A history binding must not expand code execution workers")
        self.assertIn(managed, self.c.config["history_worker_projects"]["answer"])
        projects.update(self.c, managed, {"test_command": "cargo test"})
        projects.add_history_binding(self.c, managed, "ubuntu", "/home/example/Orbit")
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        self.assertEqual(restarted.project(managed)["test_commands"], [["cargo", "test"]])
        self.assertEqual(len(restarted.project(managed)["history_directories"]), 2)
        self.assertIn(managed, restarted.config["history_worker_projects"]["answer"])
        self.assertNotIn(managed, restarted.config["worker_projects"]["answer"])

    def test_directory_alias_and_source_name_updates_preserve_project_identity(self):
        first = self.import_entries()["projects"][0]["id"]
        response = self.import_entries(self.entry(source_id="alias", path=self.entry()["path"] + "/"))
        self.assertEqual(response["projects"][0]["id"], first)
        self.assertEqual(response["reused"], 1)
        changed = self.import_entries(self.entry(name="Renamed", machine="ubuntu", path="/home/example/Research"))
        self.assertEqual(changed["projects"][0]["id"], first)
        self.assertEqual(changed["projects"][0]["name"], "Renamed")
        self.assertEqual(len(self.c.project(first)["history_directories"]), 2)

    def test_windows_bindings_are_portable_absolute_and_case_insensitive_for_dedup(self):
        response = self.import_entries(self.entry(machine="windows", path="C:\\Users\\Owner\\Development\\Project"))
        project_id = response["projects"][0]["id"]
        projects.add_history_binding(self.c, project_id, "windows", "c:/users/owner/development/project/")
        self.assertEqual(len(self.c.project(project_id)["history_directories"]), 1)
        projects.add_history_binding(self.c, project_id, "macbook", "/Users/example/Project")
        self.assertEqual(len(self.c.project(project_id)["history_directories"]), 2)

    def test_rejects_relative_uri_device_credentials_and_traversal_paths(self):
        for path in ("relative/project", "C:relative", "/a/../b", "/a/./b", "C:\\a\\..\\b", "/", "C:\\",
                     "https://user:password@example.invalid/project", "file:///private/source", "\\\\?\\C:\\source", "\\\\user:password@host\\share\\folder", "/a\ncommand"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                self.import_entries(self.entry(path=path))
        self.assertEqual(self.c.store.setting("project_catalog", {}), {})

    def test_strict_schema_rejects_escalation_and_catalog_edit_endpoint(self):
        for fields in ({"auto_deploy": True}, {"root": "/private/source"}, {"github_token_file": "/private/key"},
                       {"test_commands": [["run"]]}, {"subtree": True}):
            with self.subTest(fields=fields), self.assertRaises(ValueError):
                self.import_entries(self.entry(**fields))
        public = self.import_entries()["projects"][0]
        with self.assertRaises(ValueError):
            projects.update(self.c, public["id"], {"test_command": "publish"})
        with self.assertRaises(ValueError):
            self.import_entries(self.entry(source_id="https://private.example/key"))
        with self.assertRaises(ValueError):
            self.import_entries(*[self.entry(source_id="source-" + str(i)) for i in range(101)])

    def test_source_repo_cannot_silently_change_and_batch_rolls_back_memory_and_db(self):
        original = self.import_entries(self.entry(github_repo="owner/repo"))["projects"][0]["id"]
        before_projects = deepcopy(self.c.config["projects"])
        before_grants = deepcopy(self.c.config["worker_projects"])
        before_history = deepcopy(self.c.config["history_worker_projects"])
        with self.assertRaises(Conflict):
            self.import_entries(self.entry(source_id="new-source", name="New", path="/different/project"),
                                self.entry(github_repo="different/repo"))
        self.assertEqual(self.c.config["projects"], before_projects)
        self.assertEqual(self.c.config["worker_projects"], before_grants)
        self.assertEqual(self.c.config["history_worker_projects"], before_history)
        self.assertEqual(list(self.c.store.setting("project_catalog")), [original])

    def test_binding_operator_project_survives_restart_without_policy_changes(self):
        before = deepcopy(self.c.project("fixture"))
        projects.add_history_binding(self.c, "fixture", "macbook", "/Users/example/fixture")
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        value = restarted.project("fixture")
        self.assertEqual({key: item for key, item in value.items() if key != "history_directories"}, before)
        self.assertEqual(value["history_directories"], [{"machine": "macbook", "path": "/Users/example/fixture", "subtree": False}])


if __name__ == "__main__":
    unittest.main()
