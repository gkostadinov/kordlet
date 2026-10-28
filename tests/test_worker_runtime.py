"""Real fake-CLI subprocesses and typed setup/evidence failures, without providers."""
import base64
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import urllib.error

from swarmhub.adapters import _job_environment
from swarmhub.recovery import classify_failure, decide_recovery
from swarmhub.review_evidence import ReviewEvidenceError
from swarmhub.runtime_preflight import PreflightResult
from swarmhub.worker import Worker, WorkerError, ControllerError


class WorkerRuntimeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve(); self.repo = self.root / "source"; self.repo.mkdir()
        for args in (("init", "-b", "main"), ("config", "user.name", "Fixture"), ("config", "user.email", "fixture@example.invalid")):
            self.git(*args)
        (self.repo / "README").write_text("original\n"); self.git("add", "."); self.git("commit", "-m", "fixture")
        self.base = self.git("rev-parse", "HEAD")
        key = self.root / "worker.key"; key.write_text("private-runtime-test-worker-123456789"); key.chmod(0o600)
        self.worker = Worker({"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1", "token_file": str(key),
            "state_dir": str(self.root / "state"), "runtime_preflight": {"enabled": True},
            "harnesses": {"codex": {"binary": sys.executable}}, "projects": {"demo": {"root": str(self.repo), "test_commands": [["@python", "-c", "print('checked')"]]}}})

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repo), *args], capture_output=True, text=True, check=True).stdout.strip()

    def job(self, stage="implement", identity="job-runtime"):
        return {"id": identity, "run_id": "run-runtime", "project": "demo", "stage": stage, "harness": "codex", "prompt": "Approved fixture",
                "lease_token": "private-runtime-test-lease-123456789", "workspace": {"base_commit": self.base, "bundles": []},
                "project_config": {"test_commands": self.worker.projects["demo"]["test_commands"]}}

    def test_actual_fake_provider_receives_only_internal_runtime_path_and_preserved_auth_limits(self):
        binary_dir = self.root / "runtime/bin"; binary_dir.mkdir(parents=True)
        node = binary_dir / "node"; node.write_text("trusted fixture")
        provider = self.root / "provider.py"
        provider.write_text("import os,sys,json\n"
            "prompt=sys.stdin.read()\n"
            "assert os.environ['PATH'].split(os.pathsep)[0]==" + repr(str(binary_dir)) + "\n"
            "assert os.environ['ACME_VITEST_MAX_WORKERS']=='3'\n"
            "assert os.environ['HARNESS_AUTH_FIXTURE']=='private-fixture-auth-123456789'\n"
            "assert 'private-fixture-auth-123456789' not in prompt\n"
            "print(json.dumps({'type':'item.completed','item':{'type':'agent_message','text':'Selected runtime reached provider'}}))\n"
            "print(json.dumps({'type':'turn.completed','usage':{}}))\n")
        with patch.dict(os.environ, {"ACME_VITEST_MAX_WORKERS": "3", "HARNESS_AUTH_FIXTURE": "private-fixture-auth-123456789"}):
            environment = dict(os.environ); environment["PATH"] = str(binary_dir) + os.pathsep + environment.get("PATH", "")
            runtime = PreflightResult(True, environment=environment, tools={"node": [str(node)], "python": [sys.executable]}, versions={"node": "24.0.0"})
            with patch("swarmhub.runtime_preflight.preflight", return_value=runtime), \
                 patch("swarmhub.adapters.build_command", return_value=[sys.executable, str(provider)]):
                result = self.worker.execute(self.job())
        self.assertTrue(result["ok"], result.get("summary"))
        self.assertEqual(result["summary"], "Selected runtime reached provider")
        self.assertNotIn(str(self.root), json.dumps(result["data"]["runtime"]))
        self.assertNotIn("HARNESS_AUTH_FIXTURE", json.dumps(result["data"]["runtime"]))
        self.assertEqual(self.git("status", "--porcelain"), "")

    def test_missing_runtime_stops_before_dependency_install_or_provider_with_normalized_receipt(self):
        runtime = PreflightResult(False, reason="npm_missing", category="runtime", requirements_sha256="a" * 64)
        with patch("swarmhub.runtime_preflight.preflight", return_value=runtime), \
             patch("swarmhub.worker.run_harness", side_effect=AssertionError("Provider must not start")), \
             patch.object(self.worker, "_prepare_dependencies", side_effect=AssertionError("Install must not start")):
            result = self.worker.execute(self.job())
        self.assertEqual(result["data"]["failure"]["reason"], "runtime_missing")
        self.assertFalse(result["data"]["failure"]["repair_code"])
        self.assertEqual(classify_failure({"stage": "implement", "result": result})["category"], "infrastructure")

    def test_local_adapter_is_expanded_before_runtime_requirement_read(self):
        local = self.worker.projects["demo"]; local["test_commands"] = [["@adapter:check"]]
        local["command_adapters"] = {"check": ["@python", "-c", "print('checked')"]}
        runtime = PreflightResult(True, environment=dict(os.environ), tools={"python": [sys.executable]})
        with patch("swarmhub.runtime_preflight.preflight", return_value=runtime) as preflight:
            result = self.worker.execute(self.job("test"))
        self.assertTrue(result["ok"], result.get("summary"))
        self.assertEqual(preflight.call_args.args[1], [["@python", "-c", "print('checked')"]])
        self.assertEqual(result["data"]["commands"][0]["argv"], ["@adapter:check"])

    def test_read_only_and_publication_stages_never_preflight_or_receive_runtime_environment(self):
        self.worker._runtime = PreflightResult(True, environment={"PATH": "private-runtime-must-not-leak"})
        for stage in ("plan", "review", "answer", "deploy", "merge"):
            job = self.job(stage)
            with patch("swarmhub.runtime_preflight.preflight", side_effect=AssertionError("No runtime probe")):
                self.assertIsNone(self.worker._prepare_runtime(job, self.repo, self.worker.projects["demo"], lambda: False))
            self.assertNotEqual(self.worker._command_environment(job, self.worker.projects["demo"])["PATH"], "private-runtime-must-not-leak")

    def test_internal_runtime_path_cannot_expand_existing_four_key_job_env_whitelist(self):
        with self.assertRaises(ValueError): _job_environment({"_runtime_path": [str(self.root)], "_job_env": {"TOKEN": "forbidden"}}, "implement")
        with self.assertRaises(ValueError): _job_environment({"_runtime_path": [str(self.root)]}, "evidence_answer")
        with self.assertRaises(ValueError): _job_environment({"_runtime_path": ["relative"]}, "implement")

    def test_tampered_bundle_is_only_rechecked_and_default_worker_error_needs_authority(self):
        job = self.job("test"); job["workspace"]["bundles"] = [{"id": "artifact-fixture", "head": "b" * 40,
            "base_commit": self.base, "sha256": "a" * 64}]
        with patch.object(self.worker, "_request", return_value={"data": base64.b64encode(b"tampered").decode(), "sha256": "a" * 64}):
            result = self.worker.execute(job)
        self.assertEqual(result["data"]["failure"], {"category": "integrity", "reason": "checksum_mismatch", "repair_code": False})
        job.update(result=result, status="failed")
        run = {"id": job["run_id"], "project": "demo", "status": "failed", "cycle": 0, "base_commit": self.base, "created_at": 0}
        decision = decide_recovery(run, job, now=1)
        self.assertEqual((decision["category"], decision["reason"]), ("integrity", "eligible_worker_unavailable"))
        self.assertNotEqual(decision["action"], "repair")
        with patch.object(self.worker, "_workspace", side_effect=WorkerError("Fixture policy refusal")):
            refused = self.worker.execute(self.job(identity="job-refused"))
        self.assertEqual(classify_failure({"stage": "test", "result": refused})["category"], "authority")

    def test_review_transport_reason_is_preserved_and_invalid_evidence_stays_integrity(self):
        for reason, category in (("transport_unavailable", "infrastructure"), ("evidence_unverified", "integrity")):
            with patch("swarmhub.review_evidence.download_review_inputs", side_effect=ReviewEvidenceError("Safe review fixture", reason)):
                result = self.worker.execute(self.job("review", "job-" + reason))
            self.assertEqual(result["data"]["failure"]["reason"], reason)
            self.assertEqual(classify_failure({"stage": "review", "result": result})["category"], category)

    def test_controller_transport_and_invalid_json_are_distinct_and_http_errors_closed(self):
        response = type("Response", (), {"__enter__": lambda s: s, "__exit__": lambda *_: None, "read": lambda *_: b"not json"})()
        with patch.object(self.worker._opener, "open", return_value=response), self.assertRaises(ControllerError) as error:
            self.worker._request("/api/v1/artifacts/fixture")
        self.assertFalse(error.exception.transient)
        with patch.object(self.worker._opener, "open", side_effect=urllib.error.URLError("private fixture")), self.assertRaises(ControllerError) as error:
            self.worker._request("/api/v1/artifacts/fixture")
        self.assertTrue(error.exception.transient)
        stream = io.BytesIO(b"private fixture response")
        with patch.object(self.worker._opener, "open", side_effect=urllib.error.HTTPError("http://private", 503, "fixture", {}, stream)), self.assertRaises(ControllerError) as error:
            self.worker._request("/api/v1/artifacts/fixture")
        self.assertTrue(error.exception.transient); self.assertTrue(stream.closed)

    def test_ordinary_evidence_failure_is_code_but_source_mutation_always_integrity(self):
        local = self.worker.projects["demo"]; local["runtime_preflight"] = False
        local["evidence_commands"] = [["@python", "-c", "raise SystemExit(2)"]]
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": "Fixture implementation", "data": {}}):
            result = self.worker.execute(self.job(identity="job-evidence-code"))
        self.assertEqual(result["data"]["failure"], {"category": "code", "reason": "code_findings"})
        self.assertIn("git", result["data"])
        local["evidence_commands"] = [["@python", "-c", "from pathlib import Path;Path('README').write_text('changed');raise SystemExit(2)"]]
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": "Fixture implementation", "data": {}}):
            result = self.worker.execute(self.job(identity="job-evidence-integrity"))
        self.assertEqual(result["data"]["failure"]["category"], "integrity")
        self.assertEqual(result["error"], "evidence_modified_source")


if __name__ == "__main__": unittest.main()
