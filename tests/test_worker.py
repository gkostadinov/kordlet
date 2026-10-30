import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

from swarmhub.adapters import run_process
from swarmhub.worker import ControllerError, Worker, WorkerError


class MemoryWorker(Worker):
    def __init__(self, config, artifacts):
        super().__init__(config)
        self.artifacts = artifacts

    def _request(self, path, body=None):
        if path.endswith("/artifacts"):
            raw = base64.b64decode(body["data"])
            job_id = body["job_id"]
            item = {"id": "artifact-" + job_id + "-" + body["name"], "job_id": job_id, "name": body["name"], "run_id": "run-test",
                    "project": "demo", "sha256": hashlib.sha256(raw).hexdigest(), "data": body["data"]}
            self.artifacts[item["id"]] = item
            return item
        if path.startswith("/api/v1/artifacts/"):
            return self.artifacts[path.rsplit("/", 1)[-1]]
        return {"ok": True}


class WorkerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git(self.repo, "init", "-b", "main")
        self.git(self.repo, "config", "user.name", "Test")
        self.git(self.repo, "config", "user.email", "test@localhost")
        (self.repo / "check.py").write_text("from pathlib import Path\nassert Path('a.txt').read_text()=='alpha'\nassert Path('b.txt').read_text()=='beta'\n")
        self.git(self.repo, "add", ".")
        self.git(self.repo, "commit", "-m", "Base")
        self.base = self.git(self.repo, "rev-parse", "HEAD")
        self.key = self.root / "worker.key"
        self.key.write_text("a-private-worker-secret-123456789\n")
        self.key.chmod(0o600)
        self.artifacts = {}

    def tearDown(self):
        self.temp.cleanup()

    @staticmethod
    def git(path, *args):
        result = subprocess.run(["git", "-C", str(path), *args], capture_output=True, text=True)
        if result.returncode:
            raise AssertionError(result.stderr)
        return result.stdout.strip()

    def worker(self, name="worker-a", repo=None, **project):
        c = {"id": name, "machine": name, "controller": "http://127.0.0.1:1",
             "token_file": str(self.key), "state_dir": str(self.root / (name + "-state")),
             "harnesses": {"codex": {"binary": sys.executable}, "claude": {"binary": sys.executable}},
             "projects": {"demo": {"root": str(repo or self.repo), "test_commands": [[sys.executable, "check.py"]], **project}}}
        return MemoryWorker(c, self.artifacts)

    def test_disabled_harness_is_not_advertised_but_login_status_remains_observable(self):
        worker = self.worker()
        worker.harnesses["claude"].update(enabled=False, unavailable_reason="login_required")
        with patch.object(worker, "_request", return_value={}) as request:
            worker._advertise()
        self.assertEqual(request.call_args.args[1]["harnesses"], ["codex"])
        from swarmhub.usage import collect
        worker._merge_accounts(collect({"claude": worker.harnesses["claude"]}))
        observation = worker._heartbeat_body()["accounts"][0]
        self.assertEqual(observation["provider"], "claude")
        self.assertEqual(observation["reason"], "login_required")

    def test_account_cache_preserves_stream_reading_during_unavailable_poll(self):
        worker = self.worker()
        from swarmhub.usage import normalize_claude_rate_limit
        from swarmhub.store import now
        worker._merge_accounts([normalize_claude_rate_limit({"type": "rate_limit_event", "rate_limit_info": {
            "status": "allowed_warning", "rateLimitType": "five_hour", "utilization": .9, "resetsAt": time.time() + 5000}})])
        worker._merge_accounts([{"provider": "claude", "availability": "unavailable", "observed_at": now(), "reason": "no_reader"}])
        value = worker._heartbeat_body()["accounts"][0]
        self.assertEqual(value["availability"], "available")
        self.assertEqual(value["limits"][0]["used_percent"], 90)

    def job(self, name, stage="implement", bundles=None, expected=None, **overrides):
        return {"id": name, "run_id": "run-test", "project": "demo", "stage": stage,
                "lease_token": "lease-token-1234567890", "harness": "codex", "prompt": name,
                "workspace": {"base_commit": self.base, "bundles": bundles or [], "expected_commit": expected},
                "project_config": {"test_commands": [[sys.executable, "check.py"]]}, **overrides}

    def implement(self, worker, job, filename, text):
        def harness(*args, **kwargs):
            cwd = args[3]
            (cwd / filename).write_text(text)
            return {"ok": True, "summary": "Implemented " + filename, "session_id": "test-session", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            result = worker.execute(job)
        self.assertTrue(result["ok"], result)
        return result["data"]["git"]

    def test_parallel_changes_transfer_between_clones_and_tested_snapshot_is_exact(self):
        clone = self.root / "clone"
        self.git(self.root, "clone", str(self.repo), str(clone))
        a = self.worker("worker-a")
        b = self.worker("worker-b", clone)
        change_a = self.implement(a, self.job("job-a"), "a.txt", "alpha")
        change_b = self.implement(b, self.job("job-b"), "b.txt", "beta")
        tester = self.worker("worker-test", clone)
        job = self.job("job-test", "test", [change_a["bundle"], change_b["bundle"]])
        result = tester.execute(job)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["commands"][0]["returncode"], 0)
        tested = result["data"]["git"]
        reviewer = self.worker("worker-review")
        review = self.job("job-review", "review", [tested["bundle"]], tested["head"])
        def read_only(*args, **kwargs):
            cwd = args[3]
            self.assertEqual(self.git(cwd, "rev-parse", "HEAD"), tested["head"])
            self.assertEqual((cwd / "a.txt").read_text(), "alpha")
            self.assertEqual((cwd / "b.txt").read_text(), "beta")
            return {"ok": True, "summary": '{"approved":true,"summary":"Reviewed exact snapshot"}', "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=read_only):
            reviewed = reviewer.execute(review)
        self.assertTrue(reviewed["ok"], reviewed)
        self.assertEqual(reviewed["data"]["git"]["head"], tested["head"])
        self.assertEqual(self.git(self.repo, "status", "--porcelain"), "")
        self.assertFalse((self.repo / "a.txt").exists())

    def test_bundle_digest_and_run_scope_checked_before_import(self):
        worker = self.worker()
        change = self.implement(worker, self.job("job-source"), "a.txt", "alpha")
        metadata = change["bundle"]
        self.artifacts[metadata["id"]]["data"] = base64.b64encode(b"tampered").decode()
        result = worker.execute(self.job("job-tampered", "test", [metadata]))
        self.assertFalse(result["ok"])
        self.assertIn("checksum", result["summary"])

    def test_dependency_conflict_is_explicit_and_not_silently_resolved(self):
        worker = self.worker()
        one = self.implement(worker, self.job("job-one"), "same.txt", "one")
        two = self.implement(worker, self.job("job-two"), "same.txt", "two")
        result = worker.execute(self.job("job-conflict", "test", [one["bundle"], two["bundle"]]))
        self.assertFalse(result["ok"])
        self.assertIn("merge conflict", result["summary"])
        self.assertEqual(result["data"]["failure"]["reason"], "dependency_merge_conflict")

    def test_an_implementation_step_resolves_conflicting_inputs_and_keeps_every_step(self):
        # 2026-10-29: two parallel Orbit steps both edited DESIGN_SYSTEM.md; the step that combines them resolves it.
        worker = self.worker()
        one = self.implement(worker, self.job("job-one"), "same.txt", "one")
        two = self.implement(worker, self.job("job-two"), "same.txt", "two")
        three = self.implement(worker, self.job("job-three"), "other.txt", "three")
        prompts = []
        def combine(*args, **kwargs):
            prompts.append(args[2]); cwd = args[3]
            self.assertIn("<<<<<<< ", (cwd / "same.txt").read_text())
            (cwd / "same.txt").write_text("one and two")
            self.git(cwd, "add", "same.txt"); self.git(cwd, "commit", "--no-edit")
            self.git(cwd, "merge", "--no-edit", three["head"])
            return {"ok": True, "summary": "Combined", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=combine):
            result = worker.execute(self.job("job-combine", "implement", [one["bundle"], two["bundle"], three["bundle"]]))
        self.assertTrue(result["ok"], result)
        self.assertIn('Git conflicts in: ["same.txt"]', prompts[0])
        self.assertIn(three["head"], prompts[0])
        head = result["data"]["git"]["head"]
        for change in (one, two, three):
            self.git(self.repo, "merge-base", "--is-ancestor", change["head"], head)
        self.assertEqual(self.git(self.repo, "show", head + ":same.txt"), "one and two")

    def test_conflict_markers_left_by_the_agent_fail_the_step_for_another_attempt(self):
        worker = self.worker()
        one = self.implement(worker, self.job("job-one"), "same.txt", "one")
        two = self.implement(worker, self.job("job-two"), "same.txt", "two")
        def unresolved(*args, **kwargs):
            (args[3] / "notes.txt").write_text("did something else")
            return {"ok": True, "summary": "Done", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=unresolved):
            result = worker.execute(self.job("job-combine", "implement", [one["bundle"], two["bundle"]]))
        self.assertFalse(result["ok"])
        self.assertEqual(result["data"]["failure"], {"category": "code", "reason": "dependency_merge_conflict", "repair_code": False})
        self.assertIn("same.txt", result["summary"])
        def resolved_without_commit(*args, **kwargs):
            (args[3] / "same.txt").write_text("one and two")
            return {"ok": True, "summary": "Done", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=resolved_without_commit):
            result = worker.execute(self.job("job-combine-2", "implement", [one["bundle"], two["bundle"]]))
        self.assertTrue(result["ok"], result)
        parents = self.git(self.repo, "rev-list", "--parents", "-n", "1", result["data"]["git"]["head"]).split()
        self.assertEqual(set(parents[1:]), {one["head"], two["head"]})

    def destination_update(self, change, filename="newer.txt", text="newer"):
        # The release branch moved after the change was verified: a newer commit sits on the old base.
        (self.repo / filename).write_text(text)
        self.git(self.repo, "add", filename); self.git(self.repo, "commit", "-m", "Newer destination work")
        newer = self.git(self.repo, "rev-parse", "HEAD")
        self.artifacts[change["bundle"]["id"]]["suffix"] = ".bundle"
        job = self.job("job-update")
        job["workspace"] = {"base_commit": newer, "bundles": [], "integration": {
            "base_commit": self.base, "head": change["head"], "bundle": change["bundle"], "mechanical": True}}
        return job, newer

    def test_a_change_that_still_applies_to_a_moved_destination_needs_no_agent(self):
        # 2026-10-29: each catch-up ran a 40-minute agent while releases/v1.7.0 moved on again; four lost races stopped the card.
        worker = self.worker()
        change = self.implement(worker, self.job("job-change"), "feature.txt", "feature")
        job, newer = self.destination_update(change)
        with patch("swarmhub.worker.run_harness") as harness:
            result = worker.execute(job)
        harness.assert_not_called()
        self.assertTrue(result["ok"], result)
        self.assertTrue(result["data"]["integration"]["identical"])
        head = result["data"]["git"]["head"]
        self.assertEqual(self.git(self.repo, "rev-parse", head + "^"), newer)
        self.assertEqual((self.git(self.repo, "show", head + ":feature.txt"), self.git(self.repo, "show", head + ":newer.txt")), ("feature", "newer"))

    def test_a_destination_that_already_has_part_of_the_change_is_not_called_identical(self):
        worker = self.worker()
        change = self.implement(worker, self.job("job-change"), "check.py", "print('changed')\n")
        job, _ = self.destination_update(change, "check.py", "print('changed')\n")
        with patch("swarmhub.worker.run_harness") as harness:
            result = worker.execute(job)
        harness.assert_not_called()
        self.assertTrue(result["ok"], result)
        self.assertFalse(result["data"]["integration"]["identical"])

    def test_a_change_that_conflicts_with_the_moved_destination_gets_an_agent(self):
        worker = self.worker()
        change = self.implement(worker, self.job("job-change"), "check.py", "print('change')\n")
        job, _ = self.destination_update(change, "check.py", "print('newer')\n")
        prompts = []
        def resolve(*args, **kwargs):
            prompts.append(args[2])
            self.assertIn("<<<<<<< ", (args[3] / "check.py").read_text())
            (args[3] / "check.py").write_text("print('newer')\nprint('change')\n")
            return {"ok": True, "summary": "Resolved", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=resolve):
            result = worker.execute(job)
        self.assertTrue(result["ok"], result)
        self.assertEqual(len(prompts), 1)
        self.assertNotIn("integration", result["data"])

    def test_a_step_that_runs_out_of_time_keeps_its_work_for_the_retry(self):
        # 2026-10-29: a Claude step resolved every conflict, then hit the time limit in a cold Rust build; the retry started over.
        worker = self.worker()
        def slow(*args, **kwargs):
            (args[3] / "feature.txt").write_text("half done")
            return {"ok": False, "error": "timeout", "summary": "The worker stopped Claude after 1802 s because the step ran out of time.",
                    "data": {"agent_stopped": True}}
        with patch("swarmhub.worker.run_harness", side_effect=slow):
            result = worker.execute(self.job("job-slow"))
        self.assertFalse(result["ok"])
        kept = result["data"]["git"]
        self.assertEqual(self.git(self.repo, "show", kept["head"] + ":feature.txt"), "half done")
        prompts = []
        def finish(*args, **kwargs):
            prompts.append(args[2])
            self.assertEqual((args[3] / "feature.txt").read_text(), "half done")
            (args[3] / "feature.txt").write_text("done")
            return {"ok": True, "summary": "Finished", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=finish):
            result = worker.execute(self.job("job-slow", bundles=[kept["bundle"]], attempt=2))
        self.assertTrue(result["ok"], result)
        self.assertIn("ran out of time", prompts[0])
        self.assertEqual(self.git(self.repo, "show", result["data"]["git"]["head"] + ":feature.txt"), "done")

    def test_unresolved_conflicts_are_not_kept_when_a_step_runs_out_of_time(self):
        worker = self.worker()
        one = self.implement(worker, self.job("job-one"), "same.txt", "one")
        two = self.implement(worker, self.job("job-two"), "same.txt", "two")
        timeout = {"ok": False, "error": "timeout", "summary": "The step ran out of time.", "data": {}}
        with patch("swarmhub.worker.run_harness", return_value=timeout):
            result = worker.execute(self.job("job-combine", "implement", [one["bundle"], two["bundle"]]))
        self.assertFalse(result["ok"])
        self.assertNotIn("bundle", result["data"]["git"])

    def test_controller_cannot_supply_new_shell_commands(self):
        worker = self.worker()
        job = self.job("job-untrusted", "test")
        job["project_config"]["test_commands"] = [[sys.executable, "-c", "raise RuntimeError('untrusted')"]]
        with patch("swarmhub.worker.run_process", wraps=run_process) as process:
            result = worker.execute(job)
        self.assertFalse(any(call.args[0] == job["project_config"]["test_commands"][0] for call in process.call_args_list))
        self.assertFalse(result["ok"])
        self.assertIn("local project enrollment", result["summary"])

    def test_portable_python_uses_worker_interpreter_after_exact_enrollment_match(self):
        argv = ["@python", "-c", "import sys; assert sys.version_info >= (3, 10)"]
        worker = self.worker(test_commands=[argv])
        job = self.job("job-portable-python", "test", project_config={"test_commands": [argv]})
        with patch("swarmhub.worker.run_process", wraps=run_process) as process:
            result = worker.execute(job)
        self.assertTrue(result["ok"], result)
        self.assertTrue(any(call.args[0] == [sys.executable, *argv[1:]] for call in process.call_args_list))
        self.assertEqual(result["data"]["commands"][0]["argv"], argv)

    def test_read_only_agents_cannot_return_success_after_modifying_checkout(self):
        worker = self.worker()
        def harness(*args):
            (args[3] / "unwanted.txt").write_text("changed")
            return {"ok": True, "summary": "done"}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            result = worker.execute(self.job("job-readonly", "review"))
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "readonly_modified")

    def test_agent_cannot_redirect_worker_git_operations_to_another_checkout(self):
        worker = self.worker()
        def redirect(*args, **kwargs):
            (args[3] / ".git").write_text("gitdir: " + str(self.repo / ".git") + "\n")
            (args[3] / "untrusted.txt").write_text("Do not stage in the original checkout")
            return {"ok": True, "summary": "Attempted metadata redirect", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=redirect):
            result = worker.execute(self.job("job-redirect"))
        self.assertFalse(result["ok"])
        self.assertIn("worktree metadata", result["summary"])
        self.assertEqual(self.git(self.repo, "status", "--porcelain"), "")
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.base)

    def test_existing_checkout_is_retained_and_never_replayed(self):
        worker = self.worker()
        self.implement(worker, self.job("job-existing"), "a.txt", "alpha")
        with patch("swarmhub.worker.run_harness") as harness:
            repeated = worker.execute(self.job("job-existing"))
        harness.assert_not_called()
        self.assertFalse(repeated["ok"])
        self.assertIn("already exists", repeated["summary"])

    def test_fenced_retry_uses_a_separate_checkout_for_new_attempt(self):
        worker = self.worker()
        first = self.implement(worker, self.job("job-retry", attempt=1), "a.txt", "first")
        second = self.implement(worker, self.job("job-retry", attempt=2), "a.txt", "second")
        self.assertNotEqual(first["head"], second["head"])
        directory = worker.state / "worktrees" / "demo" / "run-test"
        self.assertEqual((directory / "job-retry-attempt-1" / "a.txt").read_text(), "first")
        self.assertEqual((directory / "job-retry-attempt-2" / "a.txt").read_text(), "second")

    def test_failed_evidence_preserves_source_and_agent_result_for_recovery(self):
        worker = self.worker(evidence_commands=[["@python", "-c", "print('capture failed');raise SystemExit(2)"]])
        def implement(*args, **kwargs):
            (args[3] / "a.txt").write_text("alpha")
            return {"ok": True, "summary": "Requested source implemented", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=implement):
            failed = worker.execute(self.job("job-evidence", attempt=1))
        self.assertFalse(failed["ok"])
        self.assertEqual(failed["error"], "evidence_command_failed")
        self.assertIn("capture failed", failed["summary"])
        self.assertIn("Requested source implemented", failed["summary"])
        self.assertIn("bundle", failed["data"]["git"])
        worker.projects["demo"]["evidence_commands"] = []
        def resume(*args, **kwargs):
            self.assertEqual((args[3] / "a.txt").read_text(), "alpha")
            return {"ok": True, "summary": "Resumed checkpoint", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=resume):
            recovered = worker.execute(self.job("job-evidence", attempt=2, bundles=[failed["data"]["git"]["bundle"]]))
        self.assertTrue(recovered["ok"])
        self.assertEqual(recovered["data"]["git"]["head"], failed["data"]["git"]["head"])

    def test_extra_evidence_files_are_skipped_instead_of_discarding_the_step(self):
        worker = self.worker(evidence_globs=["*.png"])
        def implement(*args, **kwargs):
            (args[3] / "a.txt").write_text("alpha")
            evidence = Path(args[1]["_job_env"]["KORDLET_EVIDENCE_DIR"])
            for index in range(15):
                (evidence / f"shot-{index:02}.png").write_bytes(b"png" + bytes([index]))
            return {"ok": True, "summary": "Implemented with screenshots", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=implement):
            result = worker.execute(self.job("job-shots", attempt=1))
        self.assertTrue(result["ok"], result)
        self.assertEqual(len(result["artifacts"]), 12)
        self.assertEqual(result["data"]["skipped_evidence_artifacts"], 3)
        self.assertIn("bundle", result["data"]["git"])

    def test_reservation_rejection_stops_before_creating_worktree(self):
        worker = self.worker(reservation_command=[sys.executable, "-c", "raise SystemExit(3)"],
                             release_command=[sys.executable, "-c", "pass"])
        result = worker.execute(self.job("job-reservation"))
        self.assertFalse(result["ok"])
        self.assertIn("reservation", result["summary"])
        self.assertFalse((worker.state / "worktrees").exists())

    def test_deployment_requires_local_authorization_and_records_health_evidence(self):
        class Health(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass
            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"ok")
        server = ThreadingHTTPServer(("127.0.0.1", 0), Health)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/health"
            argv = [[sys.executable, "-c", "print('deployed')"]]
            local = dict(deploy_commands=argv, health_url=url, auto_deploy=True)
            worker = self.worker(**local)
            job = self.job("job-deploy", "deploy")
            job["project_config"].update(local)
            result = worker.execute(job)
            self.assertTrue(result["ok"], result)
            self.assertEqual(result["data"]["commands"][0]["argv"], argv[0])
            self.assertEqual(result["data"]["health"], {"ok": True, "url": url, "status": 200})
            denied = self.worker("worker-denied", **{**local, "auto_deploy": False})
            job["id"] = "job-denied"
            rejected = denied.execute(job)
            self.assertFalse(rejected["ok"])
            self.assertIn("not authorized", rejected["summary"])
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=1)

    def test_remote_plaintext_and_public_state_are_rejected(self):
        worker = self.worker()
        c = dict(worker.config, controller="http://remote.example:8787")
        with self.assertRaises(ValueError):
            Worker(c)
        if os.name != "nt":
            worker.state.chmod(0o755)
            with self.assertRaises(ValueError):
                Worker(worker.config)

    def test_uncertain_completion_is_persisted_and_only_receipt_is_retried(self):
        worker = self.worker()
        job = self.job("job-receipt", lease_until=time.time() + 90)
        completions = []
        def request(path, body=None):
            if path.endswith("/complete"):
                completions.append(body)
                if len(completions) == 1:
                    raise ControllerError("transport outcome uncertain")
            return {"ok": True}
        with patch.object(worker, "_request", side_effect=request), patch.object(worker, "execute", return_value={"ok": True, "summary": "done"}) as execute:
            with self.assertRaises(ControllerError):
                worker._run_job(job)
            self.assertTrue((worker.receipts / "job-receipt.json").exists())
            worker._flush_receipts()
            execute.assert_called_once()
        self.assertEqual(completions[0], completions[1])
        self.assertFalse(list(worker.receipts.glob("*.json")))

    def test_expired_receipt_is_quarantined_without_execution(self):
        worker = self.worker()
        receipt = worker.receipts / "former-job.json"
        receipt.write_text(json.dumps({"job_id": "former-job", "lease_token": "former-lease", "result": {"ok": True, "summary": "former result"}}))
        with patch.object(worker, "_request", side_effect=ControllerError("former lease", 409)), patch.object(worker, "execute") as execute:
            worker._flush_receipts()
            execute.assert_not_called()
        self.assertFalse(receipt.exists())
        self.assertEqual(len(list((worker.receipts / "rejected").glob("*.json"))), 1)

    def test_real_http_controller_worker_pipeline_completes_all_gates(self):
        from swarmhub.controller import Controller
        from swarmhub.server import Server
        class Router:
            def choose(self, job, workers):
                return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "test"}
        admin = self.root / "admin.key"
        admin.write_text("private-controller-secret-123456789")
        admin.chmod(0o600)
        project = {"name": "demo", "authorization": "Implement and deploy this isolated test fixture", "parallel_steps": True,
                   "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex", "review_harness": "claude",
                   "test_commands": [[sys.executable, "check.py"]],
                   "deploy_commands": [[sys.executable, "-c", "print('deployed')"]], "auto_deploy": True}
        config = {"data_dir": str(self.root / "controller-data"), "token_file": str(admin),
                  "worker_tokens": {"worker-http": str(self.key)}, "projects": {"demo": project}}
        controller = Controller(config, router=Router())
        server = Server(("127.0.0.1", 0), controller)
        endpoint = f"http://127.0.0.1:{server.server_port}"
        project["health_url"] = endpoint + "/health"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            memory = self.worker("worker-http", **{k: v for k, v in project.items() if k != "name"})
            c = dict(memory.config, controller=endpoint)
            worker = Worker(c)
            run = controller.submit({"project": "demo", "idea": "Add independent alpha and beta files", "idempotency_key": "http-test"})
            def harness(harness, settings, prompt, cwd, stage, *args, **kwargs):  # _run_job adds steering=
                if stage == "plan":
                    return {"ok": True, "summary": json.dumps({"summary": "Two parallel changes", "tasks": [
                        {"id": "a", "title": "Alpha", "prompt": "create alpha file", "harness": "codex", "depends_on": []},
                        {"id": "b", "title": "Beta", "prompt": "create beta file", "harness": "claude", "depends_on": []}]})}
                if stage == "implement":
                    if "\n\ncreate alpha file\n\nPrior task evidence" in prompt:
                        (cwd / "a.txt").write_text("alpha")
                    else:
                        (cwd / "b.txt").write_text("beta")
                    return {"ok": True, "summary": "Implemented requested file"}
                if stage == "review":
                    self.assertEqual((cwd / "a.txt").read_text(), "alpha")
                    self.assertEqual((cwd / "b.txt").read_text(), "beta")
                    return {"ok": True, "summary": json.dumps({"approved": True, "summary": "Verified exact tested snapshot"})}
                raise AssertionError(stage)
            with patch("swarmhub.worker.run_harness", side_effect=harness):
                for _ in range(8):
                    worker.run(once=True)
                    status = controller.get_run(run["id"])
                    if status["status"] in {"completed", "blocked", "failed"}:
                        break
            self.assertEqual(status["status"], "completed", {"summary": status["summary"], "jobs": [(j["stage"], j["status"]) for j in status["jobs"]]})
            self.assertEqual([job["stage"] for job in status["jobs"]], ["plan", "implement", "implement", "test", "review", "deploy"])
            heads = [job["result"]["data"]["git"]["head"] for job in status["jobs"] if job["stage"] in {"test", "review", "deploy"}]
            self.assertEqual(len(set(heads)), 1)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=1)
            controller.store.close()


if __name__ == "__main__":
    unittest.main()
