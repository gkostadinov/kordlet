import json
import base64
import os
from pathlib import Path
import tarfile
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

from swarmhub.__main__ import initialize
from swarmhub.config import load
from swarmhub.controller import Controller
from swarmhub.portable import backup, restore
from swarmhub.server import Server


class ServerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        config_path = initialize(str(self.root / "state"))["config"]
        self.config = load(config_path, "controller")
        self.config["projects"] = {"demo": {"authorization": "Local fixture only"}}
        self.c = Controller(self.config)
        self.server = Server(("127.0.0.1", 0), self.c)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.url = "http://127.0.0.1:" + str(self.server.server_port)
        self.admin = Path(self.config["token_file"]).read_text().strip()
        self.worker = Path(self.config["worker_tokens"]["worker-local"]).read_text().strip()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.c.store.close()
        self.temp.cleanup()

    def call(self, path, token=None, body=None, origin=None):
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        if origin:
            headers["Origin"] = origin
        req = urllib.request.Request(self.url + path, headers=headers,
                                     data=json.dumps(body).encode() if body is not None else None)
        return urllib.request.urlopen(req, timeout=3)

    def test_private_api_and_worker_scope(self):
        self.assertEqual(self.call("/health").status, 200)
        with self.call("/hub/app.js") as response:
            self.assertEqual(response.headers.get_content_type(), "text/javascript")
            self.assertIn(b"Mission control entry point", response.read())
        with self.assertRaises(urllib.error.HTTPError) as error:
            self.call("/api/v1/snapshot")
        self.assertEqual(error.exception.code, 403)
        with self.assertRaises(urllib.error.HTTPError) as error:
            self.call("/api/v1/runs", self.worker, {"project": "demo", "idea": "Injected", "idempotency_key": "x"})
        self.assertEqual(error.exception.code, 403)
        with self.assertRaises(urllib.error.HTTPError) as error:
            self.call("/api/v1/control", self.admin, {"paused": True}, "https://evil.example")
        self.assertEqual(error.exception.code, 403)
        self.assertEqual(self.call("/api/v1/snapshot", self.admin).status, 200)

    def test_json_evidence_roundtrips_without_overwriting_its_metadata(self):
        self.c.register_worker({"id": "worker-local", "machine": "local", "projects": ["demo"], "harnesses": ["codex"]}, "worker-local")
        self.c.submit({"project": "demo", "idea": "JSON evidence", "idempotency_key": "json-evidence"})
        job = self.c.claim("worker-local")["job"]
        raw = b'{"source":"verified-fixture","ok":true}'
        metadata = self.c.upload_artifact("worker-local", {"job_id": job["id"], "lease_token": job["lease_token"],
            "name": "receipt.json", "data": base64.b64encode(raw).decode()})
        self.assertEqual(self.c._artifact_meta(metadata["id"])["id"], metadata["id"])
        self.assertEqual(base64.b64decode(self.c.download_artifact(metadata["id"])["data"]), raw)
        with self.call("/api/v1/artifacts/" + metadata["id"] + "/file", self.admin) as response:
            self.assertEqual(response.read(), raw)

    def test_migration_preserves_ids_history_and_credentials(self):
        run = self.c.submit({"project": "demo", "idea": "Migration test", "idempotency_key": "migration"})
        self.c.control({"paused": True})
        archive = self.root / "backup.tgz"
        backup(self.config, str(archive))
        self.assertEqual(archive.stat().st_mode & 0o077, 0)
        restored = restore(str(archive), str(self.root / "moved"))
        c2_config = load(restored["config"], "controller")
        self.assertEqual(Path(c2_config["token_file"]).read_text().strip(), self.admin)
        c2 = Controller(c2_config)
        try:
            self.assertEqual(c2.get_run(run["id"])["idea"], "Migration test")
            self.assertTrue(c2.snapshot()["paused"])
        finally:
            c2.store.close()
        with self.assertRaises(ValueError):
            restore(str(archive), str(self.root / "moved"))

    def test_migration_keeps_private_project_credentials_and_worker_tls(self):
        github = self.root / "github.key"
        github.write_text("private-repository-credential-123456789"); github.chmod(0o600)
        self.config["projects"]["demo"]["github_token_file"] = str(github)
        cert, key = self.root / "server.crt", self.root / "server.key"
        cert.write_text("fixture certificate"); key.write_text("fixture private TLS transport key")
        self.config["worker_listener"] = {"host": "127.0.0.1", "port": 9443, "cert_file": str(cert), "key_file": str(key)}
        self.c.control({"paused": True})
        archive = self.root / "transport-backup.tgz"
        backup(self.config, str(archive))
        restored = restore(str(archive), str(self.root / "transport-moved"))
        config = load(restored["config"], "controller")
        self.assertEqual(Path(config["projects"]["demo"]["github_token_file"]).read_text().strip(), github.read_text())
        self.assertEqual(Path(config["worker_listener"]["key_file"]).read_text(), key.read_text())
        self.assertEqual(Path(config["worker_listener"]["key_file"]).stat().st_mode & 0o077, 0)

    def test_backup_refuses_active_work(self):
        self.c.register_worker({"id": "worker-local", "machine": "local", "projects": ["demo"], "harnesses": ["codex"]}, "worker-local")
        self.c.submit({"project": "demo", "idea": "Active test", "idempotency_key": "active"})
        self.c.claim("worker-local")
        with self.assertRaises(ValueError):
            backup(self.config, str(self.root / "bad.tgz"))
