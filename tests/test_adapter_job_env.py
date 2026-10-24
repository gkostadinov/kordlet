"""A real CLI subprocess receives only the explicit operational job metadata."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.adapters import run_harness


class AdapterJobEnvironmentTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.marker = self.root / "spawned"
        script = self.root / "fake_cli.py"
        script.write_text("""import json, os, pathlib, sys
sys.stdin.read()
pathlib.Path('spawned').write_text('executed')
keys = ['KORDLET_EVIDENCE_DIR', 'KORDLET_BASE_COMMIT', 'KORDLET_JOB_ID', 'KORDLET_RUN_ID',
        'KORDLET_TEST_INHERITED', 'KORDLET_TEST_UNENROLLED']
print(json.dumps({'type': 'result', 'subtype': 'success', 'result': json.dumps({key: os.environ.get(key) for key in keys})}))
""")
        # Only adapt the command prefix for a portable Python fake CLI. Process
        # creation, environment delivery and Claude stream parsing remain real.
        self.command = patch("swarmhub.adapters.build_command", return_value=[sys.executable, str(script)])
        self.command.start(); self.addCleanup(self.command.stop)
        self.metadata = {"KORDLET_EVIDENCE_DIR": str(self.root / "private evidence"),
            "KORDLET_BASE_COMMIT": "a" * 40, "KORDLET_JOB_ID": "job-fixture", "KORDLET_RUN_ID": "run-fixture"}

    def run_cli(self, settings, stage="implement"):
        return run_harness("claude", settings, "Fixture request", self.root, stage, timeout_s=5)

    def test_worker_metadata_reaches_real_child_without_replacing_inherited_environment(self):
        settings = {"_job_env": self.metadata, "env": {"KORDLET_TEST_UNENROLLED": "must-not-arrive"}}
        with patch.dict(os.environ, {"KORDLET_TEST_INHERITED": "preserved"}):
            before = dict(os.environ)
            result = self.run_cli(settings)
            self.assertEqual(dict(os.environ), before)
        self.assertTrue(result["ok"], result)
        observed = json.loads(result["summary"])
        self.assertEqual({key: observed[key] for key in self.metadata}, self.metadata)
        self.assertEqual(observed["KORDLET_TEST_INHERITED"], "preserved")
        self.assertIsNone(observed["KORDLET_TEST_UNENROLLED"])
        self.assertTrue(self.marker.is_file())
        self.assertEqual(settings["_job_env"], self.metadata)

    def test_absent_metadata_preserves_normal_child_environment(self):
        with patch.dict(os.environ, {"KORDLET_TEST_INHERITED": "unchanged"}):
            result = self.run_cli({"env": {"KORDLET_TEST_UNENROLLED": "ignored"}})
        self.assertTrue(result["ok"], result)
        observed = json.loads(result["summary"])
        self.assertEqual(observed["KORDLET_TEST_INHERITED"], "unchanged")
        self.assertIsNone(observed["KORDLET_TEST_UNENROLLED"])

    def test_illegal_keys_types_and_values_fail_before_child_execution(self):
        cases = (None, [], {"PATH": "untrusted"}, {"KORDLET_RUN_ID": 3},
                 {"KORDLET_JOB_ID": "bad\x00value"}, {"KORDLET_JOB_ID": "bad\nvalue"},
                 {"KORDLET_RUN_ID": "x" * 97}, {"KORDLET_EVIDENCE_DIR": "x" * 4097},
                 {"KORDLET_BASE_COMMIT": ""})
        for metadata in cases:
            with self.subTest(metadata_type=type(metadata).__name__):
                result = self.run_cli({"_job_env": metadata})
                self.assertFalse(result["ok"])
                self.assertEqual(result["error"], "process_start_failed")
                self.assertFalse(self.marker.exists())

    def test_readonly_and_evidence_stages_reject_metadata_before_execution(self):
        for stage in ("plan", "review", "answer", "evidence_answer", "test", "deploy", "merge"):
            with self.subTest(stage=stage):
                result = self.run_cli({"_job_env": self.metadata}, stage)
                self.assertFalse(result["ok"])
                self.assertEqual(result["error"], "process_start_failed")
                self.assertFalse(self.marker.exists())


if __name__ == "__main__":
    unittest.main()
