"""Workers follow the controller's code: verified bundles, safe swaps, no update loops."""
import gzip
import hashlib
import io
import json
from pathlib import Path
import shutil
import sys
import tarfile
import tempfile
import threading
import unittest
from unittest.mock import patch
import urllib.request

from swarmhub import release
from swarmhub.controller import Controller
from swarmhub.server import Server
from swarmhub.worker import Worker


def _tarball(entries):
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w") as archive:
        for name, data in entries.items():
            info = tarfile.TarInfo(name); info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    return gzip.compress(raw.getvalue())


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "install"
        (self.root / "swarmhub").mkdir(parents=True)
        (self.root / "swarmhub" / "old_module.py").write_text("OLD = True\n")
        (self.root / ".venv").mkdir()
        (self.root / ".venv" / "marker").write_text("keep")

    def test_version_and_bundle_are_reproducible(self):
        self.assertEqual(release.compute_version(release.source_root()), release.version())
        first, digest = release.bundle()
        release.bundle.cache_clear()
        second, again = release.bundle()
        self.assertEqual((first, digest), (second, again))
        self.assertEqual(digest, hashlib.sha256(first).hexdigest())

    def test_install_swaps_code_keeps_local_state_and_previous_copy(self):
        data, digest = release.bundle()
        previous = release.install(data, digest, release.version(), self.root)
        self.assertEqual(release.compute_version(self.root), release.version())
        self.assertFalse((self.root / "swarmhub" / "old_module.py").exists())
        self.assertEqual((self.root / ".venv" / "marker").read_text(), "keep")
        self.assertTrue((previous / "swarmhub" / "old_module.py").exists())

    def test_tampered_or_unsafe_bundles_are_refused_and_nothing_changes(self):
        data, digest = release.bundle()
        with self.assertRaises(ValueError):
            release.install(data + b"x", digest, release.version(), self.root)
        evil = _tarball({"../escape.py": b"x"})
        with self.assertRaises(ValueError):
            release.install(evil, hashlib.sha256(evil).hexdigest(), "0" * 64, self.root)
        broken = _tarball({"swarmhub/__init__.py": b"raise SystemExit(3)\n", "swarmhub/worker.py": b""})
        with self.assertRaises(ValueError):
            release.install(broken, hashlib.sha256(broken).hexdigest(), "0" * 64, self.root)
        self.assertTrue((self.root / "swarmhub" / "old_module.py").exists())

    def test_only_recent_previous_installs_are_kept(self):
        parent = self.root.parent
        for index in range(5):
            folder = parent / f"kordlet-previous-{index}"; folder.mkdir()
            __import__("os").utime(folder, (index, index))
        (parent / "kordlet-update-stale").mkdir()
        release.prune(parent)
        self.assertEqual(sorted(path.name for path in parent.glob("kordlet-*")), ["kordlet-previous-2", "kordlet-previous-3", "kordlet-previous-4"])

    def test_git_checkouts_never_self_update(self):
        (self.root / ".git").mkdir()
        self.assertEqual(release.self_update_blocker(self.root), "source is a git checkout")


class WorkerUpdateTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        key = Path(self.temp.name) / "w.key"; key.write_text("a-private-worker-secret-123456789\n"); key.chmod(0o600)
        self.worker = Worker({"id": "w", "machine": "w", "controller": "http://127.0.0.1:1", "token_file": str(key),
                              "state_dir": str(Path(self.temp.name) / "state"), "evidence_answers": True,
                              "harnesses": {"codex": {"binary": sys.executable}}, "projects": {}})
        self.worker._request = lambda path, body=None: {"version": "b" * 64, "bundle_sha256": "c" * 64}
        self.worker._download = lambda path, limit: b"bundle"

    def test_new_release_installs_and_requests_restart(self):
        with patch("swarmhub.release.self_update_blocker", return_value=None), \
             patch("swarmhub.release.install", return_value=Path("/tmp/previous")) as install:
            self.assertTrue(self.worker._maybe_update("b" * 64))
        install.assert_called_once_with(b"bundle", "c" * 64, "b" * 64)
        self.assertTrue(self.worker.restart_requested and self.worker.stop.is_set())

    def test_same_version_opt_out_and_failures_do_not_loop(self):
        self.assertFalse(self.worker._maybe_update(release.version()))
        self.worker.config["auto_update"] = False
        self.assertFalse(self.worker._maybe_update("b" * 64))
        self.worker.config["auto_update"] = True
        with patch("swarmhub.release.self_update_blocker", return_value=None), \
             patch("swarmhub.release.install", side_effect=ValueError("Release bundle failed its import check")) as install:
            self.assertFalse(self.worker._maybe_update("b" * 64))
            self.assertFalse(self.worker._maybe_update("b" * 64))
        self.assertEqual(install.call_count, 1)
        self.assertEqual(self.worker._heartbeat_body()["update"]["status"], "failed")
        self.assertFalse(self.worker._updating)


class ControllerReleaseTests(unittest.TestCase):
    def test_heartbeat_advertises_and_workers_download_the_release(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name, value in (("admin.key", "admin-" + "a" * 32), ("worker.key", "worker-" + "b" * 32)):
                (root / name).write_text(value); (root / name).chmod(0o600)
            c = Controller({"data_dir": str(root / "data"), "token_file": str(root / "admin.key"), "worker_tokens": {"w": str(root / "worker.key")},
                            "projects": {"demo": {"authorization": "fixture", "allowed_harnesses": ["codex"], "test_commands": [["true"]]}}})
            server = Server(("127.0.0.1", 0), c)
            threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
            try:
                c.register_worker({"id": "w", "machine": "w", "projects": ["demo"], "harnesses": ["codex"], "version": release.version()}, "w")
                self.assertEqual(c.heartbeat("w", {})["release"], release.version())
                self.assertEqual(c.store.get("workers", "w")["version"], release.version())
                url = f"http://127.0.0.1:{server.server_port}/api/v1/release"
                auth = {"Authorization": "Bearer worker-" + "b" * 32}
                meta = json.load(urllib.request.urlopen(urllib.request.Request(url, headers=auth), timeout=5))
                data = urllib.request.urlopen(urllib.request.Request(url + "/bundle", headers=auth), timeout=10).read()
                self.assertEqual((meta["version"], hashlib.sha256(data).hexdigest()), (release.version(), meta["bundle_sha256"]))
            finally:
                server.shutdown(); server.server_close(); c.store.close()


if __name__ == "__main__":
    unittest.main()
