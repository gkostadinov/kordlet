"""Owner job defaults never mutate local harness configuration or private settings."""
from copy import deepcopy
import base64
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import hashlib
import unittest
from unittest.mock import patch

from swarmhub.worker import Worker


class WorkerProfileTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve(); self.repo = self.root / "source"; self.repo.mkdir()
        for args in (("init", "-b", "main"), ("config", "user.name", "Test"), ("config", "user.email", "test@localhost")):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True)
        (self.repo / "source.txt").write_text("Fixture source")
        subprocess.run(["git", "-C", str(self.repo), "add", "."], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(self.repo), "commit", "-m", "Fixture"], check=True, capture_output=True)
        self.base = subprocess.run(["git", "-C", str(self.repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        key = self.root / "worker.key"; key.write_text("fixture-worker-secret-1234567890"); key.chmod(0o600)
        self.worker = Worker({"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1", "token_file": str(key),
            "state_dir": str(self.root / "state"), "evidence_answers": True,
            "harnesses": {"codex": {"binary": sys.executable, "model": "local-model", "reasoning_effort": "low", "args": []}},
            "projects": {"demo": {"root": str(self.repo)}}})

    def job(self, **updates):
        return {"id": "job-profile", "run_id": "run-profile", "project": "demo", "stage": "implement", "harness": "codex", "prompt": "Inspect fixture",
            "lease_token": "fixture-private-lease-token-123456", "workspace": {"base_commit": self.base, "bundles": []},
            "project_config": {}, "harness_profile": {"model": "owner-model", "reasoning_effort": "high", "permission_mode": "workspace_write"}, **updates}

    def test_coding_profile_is_detached_and_only_validated_owner_fields_are_merged(self):
        original = deepcopy(self.worker.harnesses)
        def harness(*args):
            settings = args[1]
            self.assertEqual(settings["binary"], sys.executable)
            self.assertEqual(settings["model"], "owner-model")
            self.assertEqual(settings["reasoning_effort"], "high")
            self.assertEqual(settings["permission_mode"], "workspace_write")
            settings["args"].append("mutate-detached-copy")
            return {"ok": True, "summary": "Fixture inspected", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            self.assertTrue(self.worker.execute(self.job())["ok"])
        self.assertEqual(self.worker.harnesses, original)

    def test_null_model_and_effort_preserve_local_defaults(self):
        settings = self.worker._harness_settings(self.job(harness_profile={"model": None, "reasoning_effort": None}), "codex")
        self.assertEqual(settings["model"], "local-model")
        self.assertEqual(settings["reasoning_effort"], "low")

    def test_implementation_exports_only_artifact_metadata_and_uploads_private_receipts(self):
        self.worker.projects["demo"].update(evidence_globs=["*.png", "*.json"], env={"DEPLOY_ONLY": "must-stay-out-of-model-env"})
        def harness(*args):
            env = args[1]["_job_env"]
            self.assertNotIn("DEPLOY_ONLY", env)
            self.assertEqual(env["KORDLET_BASE_COMMIT"], self.base)
            output = Path(env["KORDLET_EVIDENCE_DIR"])
            self.assertFalse(output.is_relative_to(args[3]))
            (output / "fixture.png").write_bytes(b"\x89PNG\r\n\x1a\nfixture")
            (output / "verification.json").write_text('{"fixture":true}')
            return {"ok": True, "summary": "Fixture rendered", "data": {}}
        def request(path, body=None):
            raw = base64.b64decode(body["data"])
            return {"id": "artifact-" + body["name"].replace('.', '-'), "job_id": body["job_id"],
                    "sha256": hashlib.sha256(raw).hexdigest(), "name": body["name"]}
        with patch("swarmhub.worker.run_harness", side_effect=harness), patch.object(self.worker, "_request", side_effect=request):
            result = self.worker.execute(self.job())
        self.assertTrue(result["ok"], result)
        self.assertEqual({x["name"] for x in result["artifacts"]}, {"fixture.png", "verification.json"})
        self.assertEqual(result["data"]["git"]["head"], self.base)

    def test_reviewer_receives_validated_images_for_exact_source_without_checkout_changes(self):
        raw = b"\x89PNG\r\n\x1a\nfixture"
        artifact = {"id": "artifact-view", "name": "view.png", "job_id": "job-implementation", "run_id": "run-profile",
                    "project": "demo", "suffix": ".png", "sha256": hashlib.sha256(raw).hexdigest()}
        job = self.job(stage="review", context=[{"id": "job-implementation", "stage": "implement", "status": "succeeded",
            "git": {"head": self.base}, "artifacts": [artifact]}])
        def harness(*args):
            self.assertIn("Private review evidence files for this exact source head", args[2])
            image = self.worker.state / "review-inputs/job-profile-attempt-1/artifact-view.png"
            self.assertEqual(image.read_bytes(), raw)
            self.assertNotIn("KORDLET_EVIDENCE_DIR", args[1].get("_job_env", {}))
            return {"ok": True, "summary": '{"approved":true,"summary":"Fixture reviewed"}', "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness), patch.object(self.worker, "_request", return_value={**artifact, "data": base64.b64encode(raw).decode()}):
            result = self.worker.execute(job)
        self.assertTrue(result["ok"], result)

    def test_evidence_answer_uses_owner_model_and_effort_with_same_strict_stage(self):
        prompt = "Controller facts only"
        job = self.job(stage="answer", prompt=prompt, evidence_only=True, evidence_workers=["worker"], worker_id="worker",
            lease_until=time.time() + 90, workspace={}, context=[], evidence_context_sha256=hashlib.sha256(prompt.encode()).hexdigest())
        def harness(*args):
            self.assertEqual(args[4], "evidence_answer")
            self.assertEqual(args[1]["model"], "owner-model")
            self.assertEqual(args[1]["reasoning_effort"], "high")
            self.assertEqual(list(args[3].iterdir()), [])
            return {"ok": True, "summary": "Recorded fact", "data": {}}
        with patch("swarmhub.worker.evidence_supported", return_value=True), patch("swarmhub.worker.run_harness", side_effect=harness):
            self.assertTrue(self.worker.execute(job)["ok"])

    def test_profile_cannot_change_binary_args_or_environment_and_registration_is_metadata_only(self):
        for key in ("binary", "args", "env", "token_file"):
            with self.subTest(key=key), patch("swarmhub.worker.run_harness") as harness:
                result = self.worker.execute(self.job(id="job-" + key, harness_profile={key: "untrusted"}))
                self.assertFalse(result["ok"])
                self.assertEqual(harness.call_count, 0)
        with patch.object(self.worker, "_request", return_value={}) as request, patch("swarmhub.worker.evidence_supported", return_value=True):
            self.worker._advertise()
        profile = request.call_args.args[1]["local_harness_profiles"]["codex"]
        self.assertEqual(set(profile), {"model", "reasoning_effort", "permission_mode"})
        self.assertNotIn("binary", profile)


if __name__ == "__main__": unittest.main()
