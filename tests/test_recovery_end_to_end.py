"""Real HTTP, Git bundles, CLI processes and tests exercise automatic recovery.

The CLIs are explicit deterministic fixtures, not provider/model evaluations.
Only their portable command prefixes are substituted; no workflow/result path
is mocked. Source, state, credentials and screenshots are temporary and private.
"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

from swarmhub.controller import Controller
from swarmhub.server import Server, Handler
from swarmhub.worker import Worker


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "fixture"}


class RecoveryEndToEndTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.repo = self.root / "original"; self.repo.mkdir()
        for args in (("init", "-b", "main"), ("config", "user.name", "Recovery fixture"),
                     ("config", "user.email", "fixture@example.invalid")):
            self.git(*args)
        (self.repo / "feature.txt").write_text("initial")
        (self.repo / "check.py").write_text("from pathlib import Path\nassert Path('feature.txt').read_text() == 'ready'\n")
        self.git("add", "."); self.git("commit", "-m", "Recovery fixture")
        self.base = self.git("rev-parse", "HEAD")
        self.key = self.root / "fixture.key"
        self.key.write_text("private-local-fixture-credential-123456789"); self.key.chmod(0o600)
        self.command = ["@python", "check.py"]
        self.config = {"data_dir": str(self.root / "controller"), "token_file": str(self.key),
            "worker_tokens": {name: str(self.key) for name in ("worker-a", "worker-b")},
            "projects": {"demo": {"authorization": "Only this isolated automatic recovery fixture", "parallel_steps": True,
                "allowed_harnesses": ["codex", "claude"], "planner_harness": "codex", "review_harness": "claude",
                "completion_action": "verify", "max_repairs": 2, "max_attempts": 1,
                "test_commands": [self.command], "recovery": {"enabled": True, "retry_after_s": 0}}}}
        # Different credentials are necessary: API roles are credential-bound.
        self.worker_keys = {}
        for name in ("worker-a", "worker-b"):
            key = self.root / (name + ".key")
            key.write_text("private-local-" + name + "-credential-123456789"); key.chmod(0o600)
            self.worker_keys[name] = key; self.config["worker_tokens"][name] = str(key)
        self.server = None; self.c = None; self.workers = {}
        self.requests = []
        self.fail_artifact_read = False
        self.tamper_artifact_read = False
        original_handle = Handler._handle
        requests = self.requests
        def handle(handler, method):
            requests.append((method, handler.path))
            if (self.fail_artifact_read and method == 'GET' and handler.path.startswith('/api/v1/artifacts/')
                    and self.c._artifact_meta(handler.path.rsplit('/', 1)[-1]).get('suffix') == '.json'):
                self.fail_artifact_read = False
                return handler._reply(503, {'error': 'Temporary fixture artifact outage'})
            if (self.tamper_artifact_read and method == 'GET' and handler.path.startswith('/api/v1/artifacts/')
                    and self.c._artifact_meta(handler.path.rsplit('/', 1)[-1]).get('suffix') == '.json'):
                self.tamper_artifact_read = False
                role, worker_id = handler._identity()
                response = self.c.download_artifact(handler.path.rsplit('/', 1)[-1], worker_id)
                # Keep the original trusted hash; altered bytes must be rejected.
                response['data'] = 'eyJ0YW1wZXJlZCI6dHJ1ZX0='
                return handler._reply(200, response)
            return original_handle(handler, method)
        self.handler_patch = patch.object(Handler, '_handle', handle)
        self.handler_patch.start(); self.addCleanup(self.handler_patch.stop)
        self.start_controller()
        self.addCleanup(self.stop_controller)
        self.marker = self.root / "fixture-cli-state.json"
        self.cli = self.root / "fixture_cli.py"
        self.cli.write_text('''import json, os, pathlib, sys
prompt = sys.stdin.read()
kind, marker = sys.argv[1:3]
marker = pathlib.Path(marker)
state = json.loads(marker.read_text()) if marker.exists() else {}
def emit(value): print(json.dumps(value), flush=True)
if "Stage: implement\\n" in prompt:
    if "DEPENDENT_TASK" in prompt.split("\\n\\nPrior task evidence", 1)[0]:
        assert pathlib.Path("feature.txt").read_text() == "ready", "Dependent task lost repaired source"
        pathlib.Path("dependent.txt").write_text("complete")
        if kind == "claude":
            emit({"type":"result","subtype":"success","result":"Dependent fixture completed"})
        else:
            emit({"type":"item.completed","item":{"type":"agent_message","text":"Dependent fixture completed"}})
            emit({"type":"turn.completed","usage":{}})
        sys.exit(0)
    if not state.get("quota_injected"):
        state["quota_injected"] = True; marker.write_text(json.dumps(state))
        emit({"type":"turn.failed","error":{"message":"rate limit fixture 429"}})
        sys.exit(1)
    state["implementations"] = state.get("implementations", 0) + 1
    if state["implementations"] > 1:
        assert pathlib.Path("feature.txt").read_text() == "broken", "Repair lost failed source checkpoint"
    marker.write_text(json.dumps(state))
    pathlib.Path("feature.txt").write_text("broken" if state["implementations"] == 1 and not state.get("success_first") else "ready")
    if os.environ.get("KORDLET_EVIDENCE_DIR"):
        (pathlib.Path(os.environ["KORDLET_EVIDENCE_DIR"]) / "fixture.json").write_text(json.dumps({"fixture":True}))
    text = "Fixture implementation recorded"
elif "Stage: review\\n" in prompt:
    state["reviews"] = state.get("reviews", 0) + 1; marker.write_text(json.dumps(state))
    text = json.dumps({"approved":True,"summary":"Fixture reviewed exact tested head"})
else:
    raise SystemExit("Unexpected fixture stage")
if kind == "codex":
    emit({"type":"item.completed","item":{"type":"agent_message","text":text}})
    emit({"type":"turn.completed","usage":{}})
else:
    emit({"type":"result","subtype":"success","result":text})
''')
        for name, harness in (("worker-a", "codex"), ("worker-b", "claude")):
            worker = Worker({"id": name, "machine": name, "controller": self.url,
                "token_file": str(self.worker_keys[name]), "state_dir": str(self.root / (name + "-state")),
                "runtime_preflight": {"enabled": True},
                "harnesses": {harness: {"binary": sys.executable}},
                "projects": {"demo": {"root": str(self.repo), "test_commands": [self.command], "evidence_globs": ["*.json"]}}})
            self.workers[name] = worker
            worker.register()

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repo), *args], capture_output=True, text=True,
                              check=True).stdout.strip()

    def start_controller(self):
        self.c = Controller(self.config, router=FirstRouter())
        self.server = Server(("127.0.0.1", 0), self.c)
        self.url = "http://127.0.0.1:" + str(self.server.server_port)
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": .02}, daemon=True)
        self.thread.start()
        for worker in self.workers.values(): worker.base = self.url

    def stop_controller(self):
        if self.server:
            self.server.shutdown(); self.server.server_close(); self.thread.join(2)
            self.server = None
        if self.c:
            self.c.store.close(); self.c = None

    def next_job(self):
        self.c.tick()
        for name, worker in self.workers.items():
            job = worker._request(worker._api("claim"), {})["job"]
            if job: return worker, job
        return None, None

    def execute(self, worker, job):
        with patch("swarmhub.adapters.build_command", side_effect=lambda harness, *_:
                   [sys.executable, str(self.cli), harness, str(self.marker)]):
            worker._run_job(job)

    def test_quota_failover_code_repair_and_restart_complete_without_operator_retry(self):
        run = self.c.submit({"project": "demo", "idea": "Implement fixture feature and verify it",
            "base_commit": self.base, "idempotency_key": "recovery-fixture",
            "external_plan": {"summary": "One bounded fixture change", "tasks": [
                {"id": "feature", "title": "Feature", "prompt": "Update feature.txt within this fixture",
                 "harness": "codex", "depends_on": []}]}})
        worker, job = self.next_job()
        self.assertEqual((worker.id, job["stage"]), ("worker-a", "implement"))
        self.execute(worker, job)
        state = self.c.get_run(run["id"])
        self.assertIn(state["recovery"]["status"], ("queued", "waiting"))
        decisions = self.c.store.setting('recovery:' + run['id'], {})['history']
        self.assertEqual(len([d for d in decisions if d.get('applied')]), 1)
        decision = next(d for d in decisions if d.get('applied'))
        self.assertEqual((decision['job_id'], decision['execution_identity'], decision['budget']), (job['id'], job['id'] + ':1', 'infrastructure'))
        self.assertEqual(decision['origin'], {'worker_id': 'worker-a', 'harness': 'codex'})
        # The applied decision and exact source dependencies survive a fresh
        # controller process/state connection. No Retry/Repair API is called.
        self.stop_controller(); self.start_controller()
        stages = []
        for _ in range(12):
            worker, job = self.next_job()
            if job is None: break
            stages.append((worker.id, job["stage"]))
            if len(stages) == 1:
                self.assertEqual((worker.id, job["harness"], job["stage"]), ("worker-b", "claude", "implement"))
            self.execute(worker, job)
            if self.c.get_run(run["id"])["status"] == "completed": break
        state = self.c.get_run(run["id"])
        self.assertEqual(state["status"], "completed", state.get("summary"))
        self.assertEqual(state["cycle"], 1)
        self.assertEqual(json.loads(self.marker.read_text())["implementations"], 2)
        self.assertIn(("worker-b", "implement"), stages)
        tests = [j for j in state["jobs"] if j["stage"] == "test"]
        self.assertEqual([j["result"]["ok"] for j in tests], [False, True])
        repair = next(j for j in state["jobs"] if j["stage"] == "implement" and j["cycle"] == 1)
        self.assertEqual(repair["repair_checkpoint_head"], tests[0]["result"]["data"]["git"]["head"])
        review = next(j for j in state["jobs"] if j["stage"] == "review")
        self.assertEqual(review["result"]["data"]["git"]["head"], tests[-1]["result"]["data"]["git"]["head"])
        self.assertEqual(state["recovery"]["status"], "recovered")
        self.assertFalse(any(j["stage"] in {"merge", "deploy"} for j in state["jobs"]))
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertEqual(self.git("rev-parse", "HEAD"), self.base)
        self.assertEqual((self.repo / "feature.txt").read_text(), "initial")
        self.assertFalse(any(list(w.receipts.glob("*.json")) for w in self.workers.values()))
        self.assertFalse(any(method == "POST" and path.rsplit("/", 1)[-1] in {"retry", "repair"}
                             for method, path in self.requests))

    def test_review_transport_outage_retries_exact_test_head_without_code_repair(self):
        self.marker.write_text(json.dumps({'quota_injected': True, 'success_first': True}))
        run = self.c.submit({'project': 'demo', 'idea': 'Verify the isolated fixture evidence', 'base_commit': self.base,
            'idempotency_key': 'review-transport', 'external_plan': {'summary': 'One fixture', 'tasks': [
                {'id': 'feature', 'title': 'Feature', 'prompt': 'Implement the isolated fixture', 'harness': 'codex', 'depends_on': []}]}})
        for _ in range(4):
            worker, job = self.next_job()
            self.assertIsNotNone(job)
            if job['stage'] == 'review': break
            self.execute(worker, job)
        self.assertEqual(job['stage'], 'review')
        head = job['workspace']['expected_commit']
        self.assertTrue(any(item.get('artifacts') for item in job['context']))
        self.fail_artifact_read = True
        self.execute(worker, job)
        self.assertNotIn('reviews', json.loads(self.marker.read_text()))
        state = self.c.get_run(run['id'])
        self.assertEqual(state['cycle'], 0)
        self.assertEqual(state['recovery']['status'], 'queued')
        decisions = self.c.store.setting('recovery:' + run['id'], {})['history']
        self.assertEqual(decisions[-1]['budget'], 'infrastructure')
        self.assertEqual(decisions[-1]['reason'], 'bounded_failover')
        self.assertEqual(decisions[-1]['category'], 'infrastructure')
        self.assertEqual(decisions[-1]['source_head'], head)
        self.stop_controller(); self.start_controller()
        worker, retry = self.next_job()
        self.assertEqual(retry['stage'], 'review')
        self.assertEqual(retry['workspace']['expected_commit'], head)
        self.execute(worker, retry)
        state = self.c.get_run(run['id'])
        self.assertEqual(state['status'], 'completed', state.get('summary'))
        self.assertEqual(state['cycle'], 0)
        self.assertEqual(json.loads(self.marker.read_text())['implementations'], 1)
        self.assertEqual(json.loads(self.marker.read_text())['reviews'], 1)
        self.assertFalse(any(j['stage'] in {'merge', 'deploy'} for j in state['jobs']))
        self.assertEqual(self.git('status', '--porcelain'), '')
        self.assertFalse(any(method == 'POST' and path.rsplit('/', 1)[-1] in {'retry', 'repair'} for method, path in self.requests))

    def test_evidence_integrity_failure_is_rechecked_twice_then_never_retries_or_repairs_after_restart(self):
        self.marker.write_text(json.dumps({'quota_injected': True, 'success_first': True}))
        run = self.c.submit({'project': 'demo', 'idea': 'Verify fixture evidence integrity', 'base_commit': self.base,
            'idempotency_key': 'review-integrity', 'external_plan': {'summary': 'One fixture', 'tasks': [
                {'id': 'feature', 'title': 'Feature', 'prompt': 'Implement fixture', 'harness': 'codex', 'depends_on': []}]}})
        for _ in range(4):
            worker, job = self.next_job()
            self.assertIsNotNone(job)
            if job['stage'] == 'review': break
            self.execute(worker, job)
        self.assertEqual(job['stage'], 'review')
        self.tamper_artifact_read = True
        self.execute(worker, job)
        # Each retry checks the evidence again; it stays tampered, so the task stops.
        for _ in range(4):
            worker, job = self.next_job()
            if job is None: break
            self.assertEqual(job['stage'], 'review')
            self.tamper_artifact_read = True
            self.execute(worker, job)
        state = self.c.get_run(run['id'])
        self.assertEqual((state['status'], state['cycle'], state['recovery']['status']), ('blocked', 0, 'needs_owner'))
        self.assertTrue(state['recovery']['requires_owner'])
        self.assertIsNone(state['recovery']['next_action'])
        self.assertNotIn('reviews', json.loads(self.marker.read_text()))
        self.assertEqual(json.loads(self.marker.read_text())['implementations'], 1)
        self.stop_controller(); self.start_controller()
        self.assertEqual(self.next_job(), (None, None))
        self.assertEqual(len(self.c.get_run(run['id'])['jobs']), 4)
        self.assertEqual(self.git('status', '--porcelain'), '')
        self.assertEqual(self.git('rev-parse', 'HEAD'), self.base)

    def test_implementation_code_repair_preserves_same_task_and_queued_dag_dependents(self):
        (self.repo / 'evidence.py').write_text("from pathlib import Path\nassert Path('feature.txt').read_text() == 'ready'\n")
        (self.repo / 'check.py').write_text("from pathlib import Path\nassert Path('feature.txt').read_text() == 'ready'\nassert Path('dependent.txt').read_text() == 'complete'\n")
        self.git('add', '.'); self.git('commit', '-m', 'DAG fixture checks')
        self.base = self.git('rev-parse', 'HEAD')
        for worker in self.workers.values():
            worker.projects['demo']['evidence_commands'] = [['@python', 'evidence.py']]
        self.marker.write_text(json.dumps({'quota_injected': True}))
        run = self.c.submit({'project': 'demo', 'idea': 'Complete both dependent fixture tasks', 'base_commit': self.base,
            'idempotency_key': 'implementation-dag', 'external_plan': {'summary': 'Both tasks required', 'tasks': [
                {'id': 'feature', 'title': 'Feature', 'prompt': 'Implement fixture feature', 'harness': 'codex', 'depends_on': []},
                {'id': 'dependent', 'title': 'Dependent feature', 'prompt': 'DEPENDENT_TASK: add dependent.txt',
                 'harness': 'claude', 'depends_on': ['feature']}]}})
        worker, first = self.next_job(); self.assertEqual(first['stage'], 'implement')
        self.execute(worker, first)
        state = self.c.get_run(run['id'])
        self.assertEqual(state['cycle'], 0)
        original = next(j for j in state['jobs'] if j['id'] == first['id'])
        self.assertEqual(original['status'], 'queued')
        self.assertEqual(original['attempt'], 1)
        failed_head = original['attempt_history'][-1]['checkpoint']['head']
        self.assertEqual(original['repair_checkpoint_head'], failed_head)
        self.stop_controller(); self.start_controller()
        for _ in range(8):
            worker, job = self.next_job()
            self.assertIsNotNone(job)
            self.execute(worker, job)
            if self.c.get_run(run['id'])['status'] == 'completed': break
        state = self.c.get_run(run['id'])
        self.assertEqual(state['status'], 'completed', state.get('summary'))
        self.assertEqual(state['cycle'], 0)
        implementations = [j for j in state['jobs'] if j['stage'] == 'implement']
        self.assertEqual(len(implementations), 2)
        repaired = next(j for j in implementations if j['id'] == first['id'])
        dependent = next(j for j in implementations if j['id'] != first['id'])
        self.assertEqual((repaired['attempt'], dependent['attempt']), (2, 1))
        self.assertEqual(dependent['depends_on'], [repaired['id']])
        self.assertTrue(all(j['status'] == 'succeeded' for j in implementations))
        decisions = self.c.store.setting('recovery:' + run['id'])['history']
        self.assertEqual([d['budget'] for d in decisions if d.get('applied')], ['code'])
        self.assertEqual(json.loads(self.marker.read_text())['implementations'], 2)
        self.assertEqual(self.git('status', '--porcelain'), '')
        self.assertFalse((self.repo / 'dependent.txt').exists())
        self.assertFalse(any(method == 'POST' and path.rsplit('/', 1)[-1] in {'retry', 'repair'} for method, path in self.requests))


if __name__ == "__main__": unittest.main()
