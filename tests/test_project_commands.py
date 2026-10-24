"""Multiline owner checks stay separate argv arrays and update atomically."""
from copy import deepcopy
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub import projects
from swarmhub.controller import Controller


CHECKS = ['npm run check', 'npm exec -- vitest run "tests/with spaces.test.ts"', 'npm run test:css-compat']
ARGV = [["npm", "run", "check"], ["npm", "exec", "--", "vitest", "run", "tests/with spaces.test.ts"], ["npm", "run", "test:css-compat"]]
META = {"github_repo": "owner/repo", "name": "repo", "default_branch": "main", "available": True,
        "branches": [{"name": "main", "protected": True}]}


class CommandParsingTests(unittest.TestCase):
    def test_old_single_command_and_portable_python_keep_their_contract(self):
        self.assertEqual(projects._command(' npm test -- "with spaces" '), ('npm test -- "with spaces"', [["npm", "test", "--", "with spaces"]]))
        self.assertEqual(projects._command("python3 -m pytest"), ("python3 -m pytest", [["@python", "-m", "pytest"]]))
        for empty in (None, "", " \n\n "):
            self.assertEqual(projects._command(empty), ("", []))

    def test_crlf_and_blank_lines_produce_canonical_text_and_independent_arguments(self):
        value = " \r\n" + "\r\n\r\n".join("  " + line + "  " for line in CHECKS) + "\r\n"
        with patch("swarmhub.projects.subprocess.run", side_effect=AssertionError("Parsing must not execute commands")):
            self.assertEqual(projects._command(value), ("\n".join(CHECKS), ARGV))
            self.assertEqual(projects._command("printf '$HOME'\nprintf '*.txt'"), ("printf '$HOME'\nprintf '*.txt'", [["printf", "$HOME"], ["printf", "*.txt"]]))

    def test_limits_include_each_line_and_total_input(self):
        self.assertEqual(len(projects._command("\n".join(["npm test"] * 30))[1]), 30)
        line = "node " + "x" * 1995
        self.assertEqual(len(projects._command(line)[0]), 2000)
        total = "\n".join([line[:-1]] * 6) + " "
        self.assertEqual(len(total), 12000)
        self.assertEqual(len(projects._command(total)[1]), 6)
        for value in ("\n".join(["npm test"] * 31), line + "x", total + " ", "node " + " ".join(["x"] * 100)):
            with self.subTest(length=len(value)), self.assertRaises(ValueError):
                projects._command(value)

    def test_invalid_line_controls_and_shell_operators_are_rejected(self):
        invalid = ["npm test\n'broken quote", "npm test\rnext", "npm\ttest", "npm test\x00", "npm test\x7f", "npm test\x85", 3, {}]
        invalid += ["npm test\nnode test " + operator + " other" for operator in (";", "&&", "||", "|", ">", ">>", "<", "&")]
        invalid += ["npm test\nENV=value npm test", "npm test\n--invalid argument"]
        for value in invalid:
            with self.subTest(value=value), self.assertRaises(ValueError):
                projects._command(value)


class ProjectCommandPersistenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": str(Path(self.temp.name) / "data"), "projects": {},
                       "worker_tokens": {"one": "/private/fixture-worker.key"}, "worker_projects": {"one": []}}
        self.c = Controller(deepcopy(self.config)); self.addCleanup(self.c.store.close)
        self.c.store.put("workers", {"id": "one", "machine": "fixture", "projects": [], "harnesses": ["codex"], "last_seen": time.time()})
        self.metadata = patch("swarmhub.projects.preview", return_value=deepcopy(META)); self.metadata.start(); self.addCleanup(self.metadata.stop)

    def create(self, command):
        return projects.create(self.c, {"github_repo": "owner/repo", "worker_ids": ["one"], "test_command": command, "idempotency_key": "create-checks"})["project"]

    def state(self):
        return deepcopy(self.c.config), list(self.c.store.db.iterdump())

    def test_create_restart_manifest_and_readiness_preserve_three_checks(self):
        public = self.create("\r\n".join(CHECKS))
        project_id = public["id"]
        self.assertEqual(public["test_command"], "\n".join(CHECKS))
        self.assertEqual(public["evidence_globs"], ["*.png", "*.json"])
        self.assertEqual(self.c.project(project_id)["test_commands"], ARGV)
        worker = self.c.store.get("workers", "one"); worker["projects"] = [project_id]; self.c.store.put("workers", worker)
        self.assertEqual(projects.list_projects(self.c)["projects"][0]["readiness"]["status"], "ready")
        restarted = Controller(deepcopy(self.config), store=self.c.store); projects.initialize(restarted)
        self.assertEqual(projects.list_projects(restarted)["projects"][0]["test_command"], "\n".join(CHECKS))
        self.assertEqual(projects.manifests(restarted, "one")["projects"][0]["test_commands"], ARGV)
        self.assertEqual(projects.manifests(restarted, "one")["projects"][0]["evidence_globs"], ["*.png", "*.json"])
        self.assertEqual(projects.update(restarted, project_id, {"test_command": "\n \n"})["project"]["readiness"]["status"], "needs_checks")

    def test_update_from_one_to_three_checks_is_durable_and_replayable(self):
        project_id = self.create("npm test")["id"]
        body = {"test_command": "\n".join(CHECKS), "idempotency_key": "update-checks"}
        updated = projects.update(self.c, project_id, body)
        restarted = Controller(deepcopy(self.config), store=self.c.store); projects.initialize(restarted)
        self.assertEqual(projects.update(restarted, project_id, body), updated)
        self.assertEqual(restarted.project(project_id)["test_commands"], ARGV)
        self.assertEqual(projects.manifests(restarted, "one")["projects"][0]["test_commands"], ARGV)

    def test_invalid_create_does_not_persist_a_partial_project_or_request(self):
        before = self.state()
        with self.assertRaises(ValueError):
            self.create("npm test\nnode check && node other")
        self.assertEqual(self.state(), before)
        self.assertEqual(self.create("\n".join(CHECKS))["test_command"], "\n".join(CHECKS))

    def test_invalid_update_leaves_all_settings_and_grants_unchanged(self):
        project_id = self.create("npm test")["id"]
        before = self.state()
        with self.assertRaises(ValueError):
            projects.update(self.c, project_id, {"name": "Must not persist", "worker_ids": [], "test_command": "npm test\n'broken", "idempotency_key": "atomic-update"})
        self.assertEqual(self.state(), before)
        updated = projects.update(self.c, project_id, {"test_command": "\n".join(CHECKS), "idempotency_key": "atomic-update"})
        self.assertEqual(updated["project"]["test_command"], "\n".join(CHECKS))

    def test_legacy_managed_evidence_default_is_migrated_durably(self):
        project_id = self.create("npm test")["id"]
        definitions = self.c.store.setting(projects._KEY)
        definitions[project_id].pop("evidence_globs")
        self.c.store.set_setting(projects._KEY, definitions)
        restarted = Controller(deepcopy(self.config), store=self.c.store); projects.initialize(restarted)
        expected = ["*.png", "*.json"]
        self.assertEqual(restarted.project(project_id)["evidence_globs"], expected)
        self.assertEqual(self.c.store.setting(projects._KEY)[project_id]["evidence_globs"], expected)
        self.assertEqual(projects.list_projects(restarted)["projects"][0]["evidence_globs"], expected)
        self.assertEqual(projects.manifests(restarted, "one")["projects"][0]["evidence_globs"], expected)
        with self.assertRaises(ValueError):
            projects.update(restarted, project_id, {"evidence_globs": ["/private/*.json"]})


if __name__ == "__main__":
    unittest.main()
