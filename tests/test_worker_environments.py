from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

from swarmhub.worker import Worker


class QuietWorker(Worker):
    def _request(self, path, body=None):
        return {"ok": True}


class WorkerEnvironmentTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = Path(self.temp.name)
        self.repo = root / "repo"
        self.repo.mkdir()
        for args in (("init", "-b", "main"), ("config", "user.name", "Test"), ("config", "user.email", "test@localhost")):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True)
        (self.repo / "app.txt").write_text("v1")
        subprocess.run(["git", "-C", str(self.repo), "add", "."], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(self.repo), "commit", "-m", "Base"], check=True, capture_output=True)
        self.base = subprocess.run(["git", "-C", str(self.repo), "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()
        key = root / "worker.key"
        key.write_text("a-private-worker-secret-123456789\n")
        key.chmod(0o600)
        self.root, self.key = root, key
        base = self.base
        class Health(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass
            def do_GET(self):
                body = json.dumps({"revision": base}).encode()
                self.send_response(200); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Health)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}/health"

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.temp.cleanup()

    def worker(self, environments):
        return QuietWorker({"id": "worker-a", "machine": "worker-a", "controller": "http://127.0.0.1:1", "token_file": str(self.key),
                            "state_dir": str(self.root / "state"), "harnesses": {"codex": {"binary": sys.executable}},
                            "projects": {"demo": {"root": str(self.repo), "test_commands": [[sys.executable, "-c", "pass"]],
                                                  "environments": environments}}})

    def job(self, name, environment):
        argv = [[sys.executable, "-c", "print('deployed " + environment + "')"]]
        return {"id": name, "run_id": "run-test", "project": "demo", "stage": "deploy", "environment": environment,
                "lease_token": "lease-token-1234567890", "workspace": {"base_commit": self.base, "bundles": [], "expected_commit": self.base},
                "project_config": {"environment": environment, "deploy_commands": argv, "health_url": self.url,
                                   "health_commit_field": "revision", "auto_deploy": True}}, argv

    def test_environment_deploy_uses_its_own_enrollment(self):
        job, argv = self.job("job-staging", "staging")
        worker = self.worker({"staging": {"deploy_commands": argv, "health_url": self.url, "health_commit_field": "revision"}})
        result = worker.execute(job)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["health"]["revision"], self.base)
        self.assertEqual(result["data"]["commands"][0]["argv"], argv[0])

    def test_unenrolled_or_mismatched_environment_is_refused(self):
        job, argv = self.job("job-production", "production")
        refused = self.worker({"staging": {"deploy_commands": argv, "health_url": self.url, "health_commit_field": "revision"}}).execute(job)
        self.assertFalse(refused["ok"])
        self.assertIn("not enrolled", refused["summary"])
        other, _ = self.job("job-production-2", "production")
        other["project_config"]["deploy_commands"] = [[sys.executable, "-c", "print('other')"]]
        mismatch = self.worker({"production": {"deploy_commands": argv, "health_url": self.url, "health_commit_field": "revision"}}).execute(other)
        self.assertFalse(mismatch["ok"])


if __name__ == "__main__":
    unittest.main()
