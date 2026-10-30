import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from swarmhub.hub import HubError
from swarmhub.worker import Worker


class FakeBridge:
    def __init__(self):
        self._owned, self.released = set(), []

    def acquire(self, resource):
        self._owned.add(resource)

    def release(self, resource):
        self.released.append(resource)
        self._owned.discard(resource)


class StaleHubLockTests(unittest.TestCase):
    """A job killed while holding its project lock must not block that project after a restart."""
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = Path(self.temp.name)
        key = root / "worker.key"
        key.write_text("a-private-worker-secret-123456789\n")
        key.chmod(0o600)
        self.worker = Worker({"id": "w", "machine": "w", "controller": "http://127.0.0.1:1", "token_file": str(key),
                              "state_dir": str(root / "state"), "harnesses": {"codex": {"binary": sys.executable}}, "evidence_answers": True, "projects": {}})
        self.bridge = FakeBridge()
        self.worker._hub_bridge = lambda: self.bridge

    def tearDown(self):
        self.temp.cleanup()

    def test_recorded_locks_are_released_at_startup_and_forgotten(self):
        self.worker._record_hub_lock("kordlet:managed:w:orbit", True)
        self.worker._record_hub_lock("kordlet:managed:w:other", True)
        self.worker._record_hub_lock("kordlet:managed:w:other", False)
        self.assertEqual(json.loads((self.worker.state / "hub-locks.json").read_text()), ["kordlet:managed:w:orbit"])
        self.worker._release_stale_hub_locks()
        self.assertEqual(self.bridge.released, ["kordlet:managed:w:orbit"])
        self.assertEqual(json.loads((self.worker.state / "hub-locks.json").read_text()), [])

    def test_a_stale_lock_is_released_before_the_next_job_takes_it_but_a_held_one_is_kept(self):
        # 2026-10-29: the hub was down when the macbook worker restarted, so its own lock refused every Orbit job.
        self.worker._record_hub_lock("kordlet:managed:w:orbit", True)
        self.worker._record_hub_lock("kordlet:managed:w:held", True)
        self.bridge.acquire("kordlet:managed:w:held")
        self.worker._release_stale_hub_locks()
        self.assertEqual(self.bridge.released, ["kordlet:managed:w:orbit"])
        self.assertEqual(json.loads((self.worker.state / "hub-locks.json").read_text()), ["kordlet:managed:w:held"])

    def test_a_refused_project_lock_lets_another_machine_take_the_job(self):
        repo = Path(self.temp.name) / "repo"; repo.mkdir()
        for args in (["init", "-b", "main"], ["config", "user.name", "Test"], ["config", "user.email", "test@localhost"],
                     ["commit", "--allow-empty", "-m", "Base"]):
            subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True)
        self.worker.projects["demo"] = {"root": str(repo), "hub_resource": "kordlet:managed:{worker_id}:{project_id}",
                                        "test_commands": [[sys.executable, "-c", "pass"]]}
        def refuse(resource):
            raise HubError("Hub command rejected; no automatic mutation retry. Inspect hub state before retrying.")
        self.bridge.acquire = refuse
        base = subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
        result = self.worker.execute({"id": "job-test", "run_id": "run-test", "project": "demo", "stage": "test", "attempt": 1,
            "lease_token": "lease-token-1234567890", "workspace": {"base_commit": base, "bundles": []},
            "project_config": {"test_commands": [[sys.executable, "-c", "pass"]]}})
        self.assertFalse(result["ok"])
        self.assertEqual(result["data"]["failure"]["reason"], "worker_unavailable")
        from swarmhub.recovery import classify_failure
        self.assertEqual(classify_failure({"stage": "test", "result": result})["category"], "infrastructure")

    def test_nothing_recorded_means_nothing_released(self):
        self.worker._release_stale_hub_locks()
        self.assertEqual(self.bridge.released, [])


if __name__ == "__main__":
    unittest.main()
