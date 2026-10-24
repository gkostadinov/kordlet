"""Evidence-only leases cannot regain cleaned-project/source/artifact authority."""
import base64
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.adapters import (EVIDENCE_CODEX_FEATURES, _evidence_capabilities,
                               build_command, evidence_supported, run_harness)
from swarmhub.controller import Controller
from swarmhub.worker import Worker, WorkerError


class WorkerEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        key = self.root / "test.key"
        key.write_text("private-test-only-worker-key-1234567890")
        key.chmod(0o600)
        self.config = {"id": "evidence-node", "machine": "test-os", "controller": "http://127.0.0.1:1",
                       "token_file": str(key), "state_dir": str(self.root / "worker"), "projects": {},
                       "harnesses": {"codex": {"binary": sys.executable}}, "evidence_answers": True}
        self.worker = Worker(self.config)

    def job(self, **updates):
        prompt = "Use recorded evidence only. Question: how was it done?"
        return {"id": "job-evidence", "run_id": "run-evidence", "project": "cleaned-project", "stage": "answer",
                "worker_id": "evidence-node", "lease_token": "a-worker-lease-token-long-enough", "lease_until": time.time() + 90,
                "evidence_only": True, "evidence_workers": ["evidence-node"], "prompt": prompt,
                "evidence_context_sha256": hashlib.sha256(prompt.encode()).hexdigest(), "harness": "codex",
                "workspace": {}, "project_config": {}, "context": [], "limits": {"timeout_s": 60}, **updates}

    def test_context_only_worker_uses_empty_ephemeral_directory_without_git_or_commands(self):
        seen = {}
        def harness(*args):
            cwd = args[3]
            seen["cwd"] = cwd
            self.assertEqual(list(cwd.iterdir()), [])
            self.assertEqual(args[4], "evidence_answer")
            self.assertEqual(args[2], self.job()["prompt"])
            return {"ok": True, "summary": "Recorded Windows implementation, then Ubuntu test and review.",
                    "data": {"git": {"head": "invented"}, "commands": ["invented"]}, "artifacts": [{"id": "invented"}]}
        with patch("swarmhub.worker.evidence_supported", return_value=True), \
             patch("swarmhub.worker.run_harness", side_effect=harness), \
             patch.object(self.worker, "_git", side_effect=AssertionError("must not inspect Git")), \
             patch.object(self.worker, "_workspace", side_effect=AssertionError("must not create checkout")), \
             patch("swarmhub.worker.run_process", side_effect=AssertionError("must not run project commands")):
            result = self.worker.execute(self.job())
        self.assertTrue(result["ok"])
        self.assertFalse(seen["cwd"].exists())
        self.assertNotIn("git", result["data"])
        self.assertNotIn("commands", result["data"])
        self.assertNotIn("artifacts", result)
        self.assertEqual(result["data"]["answer"], {"source": "agent_evidence", "checkout": False,
            "context_sha256": self.job()["evidence_context_sha256"], "tool_policy": "context_only"})

    def test_local_opt_in_lease_scope_checksum_and_no_extra_context_are_mandatory(self):
        cases = [dict(stage="implement"), dict(evidence_workers=[]), dict(worker_id=None),
                 dict(lease_until=time.time() - 1), dict(evidence_context_sha256="bad"),
                 dict(workspace={"base_commit": "a" * 40}), dict(project_config={"deploy_commands": [["evil"]]}),
                 dict(context=[{"summary": "unhashed extra input"}])]
        with patch("swarmhub.worker.evidence_supported", return_value=True), patch("swarmhub.worker.run_harness") as harness:
            for updates in cases:
                with self.subTest(fields=list(updates)):
                    self.assertFalse(self.worker.execute(self.job(**updates))["ok"])
            self.worker.evidence_answers = False
            self.assertFalse(self.worker.execute(self.job())["ok"])
            self.assertEqual(harness.call_count, 0)

    def test_cleaned_project_still_rejects_every_normal_execution_stage(self):
        for stage in ("plan", "implement", "test", "review", "merge", "deploy", "answer"):
            with self.subTest(stage=stage), self.assertRaises(WorkerError):
                self.worker.execute(self.job(stage=stage, evidence_only=False))

    def test_directory_modification_rejects_answer_and_is_cleaned(self):
        seen = {}
        def modifies(*args):
            seen["cwd"] = args[3]
            (args[3] / "bad.txt").write_text("unexpected write")
            return {"ok": True, "summary": "Should be rejected", "data": {}}
        with patch("swarmhub.worker.evidence_supported", return_value=True), patch("swarmhub.worker.run_harness", side_effect=modifies):
            result = self.worker.execute(self.job())
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "readonly_modified")
        self.assertFalse(seen["cwd"].exists())

    def test_opt_in_advertises_only_harnesses_supporting_verified_isolation(self):
        with patch("swarmhub.worker.evidence_supported", return_value=True), patch.object(self.worker, "_request", return_value={}) as request:
            self.worker._advertise()
        body = request.call_args.args[1]
        self.assertTrue(body["evidence_answers"])
        self.assertEqual(body["evidence_harnesses"], ["codex"])
        self.assertEqual(body["projects"], [])
        with patch("swarmhub.worker.evidence_supported", return_value=False), patch.object(self.worker, "_request", return_value={}) as request:
            self.worker._advertise()
        self.assertEqual(request.call_args.args[1]["evidence_harnesses"], [])


class EvidenceIsolationTests(unittest.TestCase):
    def test_codex_context_command_ignores_inherited_configuration_and_disables_execution_integrations(self):
        with patch("swarmhub.adapters.resolve_binary", return_value="codex"), patch("swarmhub.adapters.evidence_supported", return_value=True):
            command = build_command("codex", {}, Path("/empty"), "evidence_answer")
        for flag in ("--ignore-user-config", "--ignore-rules", "--ephemeral", "--strict-config"):
            self.assertIn(flag, command)
        for feature in EVIDENCE_CODEX_FEATURES:
            index = command.index(feature)
            self.assertEqual(command[index - 1], "--disable")
        self.assertEqual(command[command.index("--sandbox") + 1], "read-only")
        self.assertIn("mcp_servers={}", command)
        self.assertIn('web_search="disabled"', command)
        self.assertEqual(command[-1], "-")

    def test_claude_context_command_preserves_auth_but_disables_tools_and_customizations(self):
        with patch("swarmhub.adapters.resolve_binary", return_value="claude"), patch("swarmhub.adapters.evidence_supported", return_value=True):
            command = build_command("claude", {}, Path("/empty"), "evidence_answer")
        self.assertEqual(command[command.index("--tools") + 1], "")
        self.assertEqual(command[command.index("--mcp-config") + 1], '{"mcpServers":{}}')
        for flag in ("--strict-mcp-config", "--safe-mode", "--restricted", "--no-chrome", "--no-session-persistence", "--disable-slash-commands"):
            self.assertIn(flag, command)
        self.assertNotIn("--bare", command)
        self.assertEqual(command[command.index("--permission-mode") + 1], "plan")
        self.assertFalse(any("bypass" in arg or "danger" in arg for arg in command))

    def test_missing_cli_controls_or_extra_args_fail_closed_without_model(self):
        _evidence_capabilities.cache_clear()
        with patch("swarmhub.adapters.subprocess.run", return_value=subprocess.CompletedProcess([], 0, "old help", "")) as process:
            with self.assertRaises(ValueError):
                _evidence_capabilities("codex", "/test/old-codex", 0)
            self.assertEqual(process.call_count, 1)
            self.assertEqual(process.call_args.args[0][-1], "--help")
        self.assertFalse(evidence_supported("codex", {"args": ["--enable", "shell_tool"]}))

    def test_unexpected_codex_tool_event_is_rejected_and_cancellation_requested(self):
        observed = {}
        def process(*args, **kwargs):
            kwargs["on_line"]("stdout", json.dumps({"type": "item.started", "item": {"type": "command_execution", "command": "never accepted"}}))
            observed["cancelled"] = kwargs["cancelled"]()
            return {"returncode": 0, "error": None, "duration_s": 0}
        with patch("swarmhub.adapters.build_command", return_value=["test-cli"]), patch("swarmhub.adapters.run_process", side_effect=process):
            result = run_harness("codex", {}, "evidence", Path("/empty"), "evidence_answer")
        self.assertFalse(result["ok"])
        self.assertTrue(observed["cancelled"])
        self.assertEqual(result["data"]["failure"]["source"], "isolation")

    def test_claude_nonempty_tool_inventory_is_rejected(self):
        def process(*args, **kwargs):
            kwargs["on_line"]("stdout", json.dumps({"type": "system", "subtype": "init", "tools": ["Bash"]}))
            self.assertTrue(kwargs["cancelled"]())
            return {"returncode": 0, "error": None, "duration_s": 0}
        with patch("swarmhub.adapters.build_command", return_value=["test-cli"]), patch("swarmhub.adapters.run_process", side_effect=process):
            self.assertFalse(run_harness("claude", {}, "evidence", Path("/empty"), "evidence_answer")["ok"])


class EvidenceLeaseIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": self.temp.name, "evidence_answer_workers": ["evidence-node"], "projects": {"history": {
            "authorization": "Historical fixture only", "allowed_harnesses": ["codex", "claude"], "planner_harness": "claude"},
            "current": {"authorization": "Different project"}}}
        self.c = Controller(self.config)
        self.addCleanup(self.c.store.close)
        self.c.register_worker({"id": "evidence-node", "machine": "current-os", "harnesses": ["codex"],
            "projects": ["current"], "evidence_answers": True, "evidence_harnesses": ["codex"]}, "evidence-node")
        self.run = self.c.submit({"project": "history", "idea": "Historical implementation", "idempotency_key": "history"})
        with self.c.store.transaction():
            for job in self.c.store.all("jobs", self.run["id"]):
                job["status"] = "cancelled"
                self.c.store.put("jobs", job)
            self.run.update(status="completed", summary="The feature was implemented on Windows and verified on Ubuntu.")
            self.c.store.put("runs", self.run)

    def test_unenrolled_historical_source_can_only_lease_hashed_context_answer(self):
        response = self.c.message(self.run["id"], {"text": "how was it done?"})
        self.assertEqual(response["job"]["status"], "queued")
        job = self.c.claim("evidence-node")["job"]
        self.assertTrue(job["evidence_only"])
        self.assertEqual(job["harness"], "codex")
        self.assertEqual(job["requested_harness"], "claude")
        self.assertEqual(job["workspace"], {})
        self.assertEqual(job["project_config"], {})
        self.assertEqual(job["context"], [])
        self.assertNotIn("exact checked-out tested source", job["prompt"])
        self.assertIn("how was it done?", job["prompt"])
        self.assertEqual(hashlib.sha256(job["prompt"].encode()).hexdigest(), job["evidence_context_sha256"])
        body = {"job_id": job["id"], "lease_token": job["lease_token"]}
        with self.assertRaises(PermissionError):
            self.c.upload_artifact("evidence-node", {**body, "name": "unauthorized.txt", "data": base64.b64encode(b"x").decode()})
        proof = {"source": "agent_evidence", "checkout": False, "tool_policy": "context_only", "context_sha256": job["evidence_context_sha256"]}
        self.c.complete("evidence-node", {**body, "result": {"ok": True, "summary": "The controller records Windows implementation and Ubuntu verification.", "data": {"answer": proof}}})
        state = self.c.get_run(self.run["id"])
        self.assertEqual(state["messages"][-1]["source"], "agent_evidence")
        self.assertEqual(state["messages"][-1]["status"], "answered")
        self.assertEqual(state["summary"], self.run["summary"])
        self.assertEqual(self.c.store.get("workers", "evidence-node")["projects"], ["current"])
        self.assertIsNone(self.c.claim("evidence-node")["job"])

    def test_removed_project_and_completed_lease_retry_keep_evidence_scope(self):
        self.c.message(self.run["id"], {"text": "how was it done?"})
        del self.config["projects"]["history"]
        first = self.c.claim("evidence-node")["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", first["id"])
            saved["lease_until"] = time.time() - 1
            self.c.store.put("jobs", saved)
        self.c.tick()
        retry = self.c.claim("evidence-node")["job"]
        self.assertEqual(retry["attempt"], 2)
        self.assertEqual(retry["evidence_context_sha256"], first["evidence_context_sha256"])
        self.assertEqual(retry["workspace"], {})
        proof = {"source": "agent_evidence", "checkout": False, "tool_policy": "context_only", "context_sha256": retry["evidence_context_sha256"]}
        self.c.complete("evidence-node", {"job_id": retry["id"], "lease_token": retry["lease_token"], "result": {
            "ok": True, "summary": "Answered from archived controller records", "data": {"answer": proof}}})
        state = self.c.get_run(self.run["id"])
        self.assertEqual(state["status"], "completed")
        self.assertEqual(state["summary"], self.run["summary"])
        self.assertEqual(state["messages"][-1]["source"], "agent_evidence")

    def test_context_receipt_mismatch_is_rejected(self):
        self.c.message(self.run["id"], {"text": "how was it done?"})
        job = self.c.claim("evidence-node")["job"]
        self.c.complete("evidence-node", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {
            "ok": True, "summary": "An unbound answer", "data": {"answer": {"source": "agent_evidence", "checkout": False,
                "tool_policy": "context_only", "context_sha256": "bad"}}}})
        self.assertEqual(self.c.store.get("jobs", job["id"])["status"], "failed")
        self.assertIn("Invalid worker evidence", self.c.get_run(self.run["id"])["messages"][-1]["text"])

    def test_owner_allowlist_and_worker_opt_in_both_required(self):
        self.config["evidence_answer_workers"] = []
        response = self.c.message(self.run["id"], {"text": "Question one"})
        self.assertEqual(response["job"]["status"], "blocked")
        self.config["evidence_answer_workers"] = ["evidence-node"]
        self.c.register_worker({"id": "evidence-node", "machine": "current-os", "harnesses": ["codex"], "projects": ["current"]}, "evidence-node")
        response = self.c.message(self.run["id"], {"text": "Question two"})
        self.assertEqual(response["job"]["status"], "queued")
        self.assertIsNone(self.c.claim("evidence-node")["job"])

    def test_legacy_queued_question_migrates_without_creating_another_question(self):
        self.config["evidence_answer_workers"] = []
        # Previously written queue state, before source cleanup.
        with self.c.store.transaction():
            job = self.c._job(self.run, "answer", "Run:\\nHistorical facts\\nQuestion:\\nhow was it done?", harness="claude")
        self.config["evidence_answer_workers"] = ["evidence-node"]
        self.c.tick()
        claimed = self.c.claim("evidence-node")["job"]
        self.assertEqual(claimed["id"], job["id"])
        self.assertTrue(claimed["evidence_only"])
        self.assertEqual(len([j for j in self.c.get_run(self.run["id"])["jobs"] if j["stage"] == "answer"]), 1)

    def test_revoked_or_disabled_node_and_stage_pins_still_apply(self):
        self.c.message(self.run["id"], {"text": "how was it done?"})
        with self.c.store.transaction():
            self.c.store.put("nodes", {"id": "evidence-node", "enabled": False})
        self.assertIsNone(self.c.claim("evidence-node")["job"])
        with self.c.store.transaction():
            self.c.store.put("nodes", {"id": "evidence-node", "enabled": True})
        self.config["projects"]["history"]["stage_workers"] = {"answer": "required-other-node"}
        self.assertIsNone(self.c.claim("evidence-node")["job"])


if __name__ == "__main__":
    unittest.main()
