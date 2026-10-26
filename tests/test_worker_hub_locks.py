import json
from pathlib import Path
import sys
import tempfile
import unittest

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
        self.worker._record_hub_lock("kordlet:managed:w:acme", True)
        self.worker._record_hub_lock("kordlet:managed:w:other", True)
        self.worker._record_hub_lock("kordlet:managed:w:other", False)
        self.assertEqual(json.loads((self.worker.state / "hub-locks.json").read_text()), ["kordlet:managed:w:acme"])
        self.worker._release_stale_hub_locks()
        self.assertEqual(self.bridge.released, ["kordlet:managed:w:acme"])
        self.assertEqual(json.loads((self.worker.state / "hub-locks.json").read_text()), [])

    def test_nothing_recorded_means_nothing_released(self):
        self.worker._release_stale_hub_locks()
        self.assertEqual(self.bridge.released, [])


if __name__ == "__main__":
    unittest.main()
