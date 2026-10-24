"""Owner dependency policy survives every managed-project/dispatch boundary."""
from copy import deepcopy
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from swarmhub import projects
from swarmhub.board import get_board
from swarmhub.controller import Controller


METADATA = {"github_repo": "owner/dependency-fixture", "name": "dependency-fixture", "default_branch": "main", "available": True,
            "branches": [{"name": "main", "protected": True}]}
BASE = "a" * 40
PLAN = {"summary": "Implement approved fixture", "tasks": [{"id": "implement", "title": "Fixture", "prompt": "Implement approved fixture", "harness": "codex"}]}


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "fixture", "reason": "local_only", "usage": {}}


class DependencyPolicyIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.base_config = {"data_dir": str(Path(self.temp.name) / "controller"), "projects": {"fixture": {"authorization": "Unrelated local fixture"}},
                            "worker_tokens": {"worker": "/private/unused-fixture-token-path"}, "worker_projects": {"worker": ["fixture"]}}
        self.c = Controller(deepcopy(self.base_config), router=FirstRouter())
        self.addCleanup(lambda: self.c.store.close())
        self.c.register_worker({"id": "worker", "machine": "fixture-machine", "projects": ["fixture"], "harnesses": ["codex"], "capacity": 1}, "worker")
        preview = patch("swarmhub.projects.preview", return_value=deepcopy(METADATA))
        preview.start(); self.addCleanup(preview.stop)

    def create(self, **fields):
        return projects.create(self.c, {"github_repo": METADATA["github_repo"], "test_command": "npm --prefix apps/desktop run check",
                                        "worker_ids": ["worker"], "idempotency_key": "create-dependency-fixture", **fields})["project"]

    def advertise(self, project):
        self.c.register_worker({"id": "worker", "machine": "fixture-machine", "projects": ["fixture", project], "harnesses": ["codex"], "capacity": 1}, "worker")

    def restart(self):
        self.c.store.close()
        self.c = Controller(deepcopy(self.base_config), router=FirstRouter())

    def assert_policy(self, project, expected):
        self.assertIs(self.c.project(project)["auto_install_dependencies"], expected)
        self.assertIs(self.c.store.setting("managed_projects")[project]["auto_install_dependencies"], expected)
        public = next(p for p in projects.list_projects(self.c)["projects"] if p["id"] == project)
        self.assertIs(public["auto_install_dependencies"], expected)
        manifest = next(p for p in projects.manifests(self.c, "worker")["projects"] if p["id"] == project)
        self.assertIs(manifest["auto_install_dependencies"], expected)

    def finish(self, job, result):
        return self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def test_default_enabled_policy_survives_create_restart_manifest_and_actual_claim(self):
        project = self.create()
        self.assertIs(project["auto_install_dependencies"], True)
        self.assert_policy(project["id"], True)
        self.restart()
        self.assert_policy(project["id"], True)
        self.advertise(project["id"])
        self.c.submit({"project": project["id"], "idea": "Implement fixture", "idempotency_key": "run-default"})
        planner = self.c.claim("worker")["job"]
        self.assertEqual(planner["stage"], "plan")
        self.assertIs(planner["project_config"]["auto_install_dependencies"], True)

    def test_explicit_disabled_and_later_edits_survive_restart_and_claim(self):
        project = self.create(auto_install_dependencies=False)
        self.assert_policy(project["id"], False)
        self.restart()
        self.assert_policy(project["id"], False)
        edited = projects.update(self.c, project["id"], {"auto_install_dependencies": True, "idempotency_key": "enable-dependencies"})["project"]
        self.assertIs(edited["auto_install_dependencies"], True)
        self.restart(); self.assert_policy(project["id"], True)
        projects.update(self.c, project["id"], {"auto_install_dependencies": False, "idempotency_key": "disable-dependencies"})
        self.restart(); self.assert_policy(project["id"], False)
        self.advertise(project["id"])
        self.c.submit({"project": project["id"], "idea": "Plan only", "idempotency_key": "run-disabled"})
        self.assertIs(self.c.claim("worker")["job"]["project_config"]["auto_install_dependencies"], False)

    def test_legacy_managed_project_migrates_missing_policy_to_enabled_durably(self):
        project = self.create()
        with self.c.lock, self.c.store.transaction():
            definitions = self.c.store.setting("managed_projects")
            definitions[project["id"]].pop("auto_install_dependencies")
            self.c.store.set_setting("managed_projects", definitions)
        self.restart()
        self.assert_policy(project["id"], True)
        self.restart()
        self.assert_policy(project["id"], True)

    def test_nonboolean_owner_policy_is_rejected_without_overwriting_saved_value(self):
        project = self.create(auto_install_dependencies=False)
        for value in ("true", 1, None, {}):
            with self.subTest(value=value), self.assertRaises(ValueError):
                projects.update(self.c, project["id"], {"auto_install_dependencies": value})
            self.assert_policy(project["id"], False)

    def test_dependency_test_failure_retries_infrastructure_without_code_repair(self):
        project = self.create(); self.advertise(project["id"])
        card = get_board(self.c).create_card({"project": project["id"], "description": "Implement approved dependency fixture", "autopilot": True,
                                            "external_plan": deepcopy(PLAN), "base_commit": BASE})
        implementation = self.c.claim("worker")["job"]
        self.assertEqual(implementation["stage"], "implement")
        self.assertIs(implementation["project_config"]["auto_install_dependencies"], True)
        self.finish(implementation, {"ok": True, "summary": "Implementation checkpoint", "data": {"git": {"base_commit": BASE, "head": BASE}}})
        test = self.c.claim("worker")["job"]
        self.assertEqual(test["stage"], "test")
        self.assertIs(test["project_config"]["auto_install_dependencies"], True)
        self.finish(test, {"ok": False, "summary": "Declared dependency setup could not finish", "error": "dependency_install_failed",
                           "data": {"failure": {"category": "dependency", "reason": "dependency_install_failed"}}})
        state = self.c.get_run(card["run_id"])
        self.assertEqual(state["status"], "running")
        self.assertEqual(state["cycle"], 0)
        self.assertEqual(state["recovery"]["status"], "queued")
        self.assertEqual(state["recovery"]["stage"], "test")
        self.assertFalse(state["recovery"]["requires_owner"])
        self.assertEqual(len([job for job in state["jobs"] if job["stage"] == "implement"]), 1)
        self.assertFalse(any(event["kind"] == "repair.queued" for event in state["events"]))
        queued = [job for job in state["jobs"] if job["status"] in {"queued", "running"}]
        self.assertEqual([(job["id"], job["stage"]) for job in queued], [(test["id"], "test")])
        decisions = self.c.store.setting("recovery:" + state["id"])["history"]
        self.assertEqual([item["budget"] for item in decisions if item.get("applied")], ["infrastructure"])
        self.assertIsNone(self.c.claim("worker")["job"])
        self.assertEqual(get_board(self.c).card(card["id"])["recovery"]["status"], "queued")
        deadline = queued[0]["recovery_not_before"]
        self.restart()
        self.assertEqual(self.c.store.get("jobs", test["id"])["recovery_not_before"], deadline)

    def test_missing_dependency_tool_waits_for_healthy_alternative_without_model_replay(self):
        project = self.create(); self.advertise(project["id"])
        run = self.c.submit({"project": project["id"], "idea": "Implement approved fixture", "idempotency_key": "run-setup-failure",
                             "external_plan": deepcopy(PLAN), "base_commit": BASE})
        implementation = self.c.claim("worker")["job"]
        self.finish(implementation, {"ok": False, "summary": "Node.js is missing from this worker", "error": "dependency_tool_missing",
                                    "data": {"failure": {"category": "dependency", "reason": "dependency_tool_missing"}}})
        state = self.c.get_run(run["id"])
        self.assertEqual(state["status"], "implementing")
        self.assertEqual(state["cycle"], 0)
        self.assertEqual(state["recovery"]["status"], "waiting")
        self.assertEqual(state["recovery"]["stage"], "implement")
        self.assertFalse(state["recovery"]["requires_owner"])
        self.assertEqual(len([job for job in state["jobs"] if job["stage"] == "implement"]), 1)
        self.assertEqual(state["jobs"][-1]["attempt"], 1)
        self.assertFalse(state["jobs"][-1].get("attempt_history"))
        self.assertFalse(any(job["status"] in {"queued", "running"} for job in state["jobs"]))
        self.assertIsNone(self.c.claim("worker")["job"])


if __name__ == "__main__": unittest.main()
