"""Real controller + real worker + a scripted Claude CLI: live transcript and steering end to end."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest

from swarmhub import live
from swarmhub.controller import Controller
from swarmhub.server import Server
from swarmhub.worker import Worker

FAKE_CLAUDE = r'''#!{python}
import json, sys, time, uuid, pathlib
args = sys.argv[1:]
if "--help" in args:
    print("  -n, --name <name>  Set a display name"); sys.exit(0)
prompt = sys.stdin.read()
session = args[args.index("--resume") + 1] if "--resume" in args else str(uuid.uuid4())
def emit(value):
    value.setdefault("session_id", session); print(json.dumps(value), flush=True)
emit({{"type": "system", "subtype": "init", "model": "fake-claude", "tools": ["Write"]}})
if "--resume" in args:
    pathlib.Path("steered.txt").write_text(prompt)
    emit({{"type": "assistant", "message": {{"id": "msg_r", "content": [{{"type": "text", "text": "Applying your guidance."}}]}}}})
    emit({{"type": "result", "subtype": "success", "result": "Guidance applied", "usage": {{"input_tokens": 1, "output_tokens": 1}}}})
    sys.exit(0)
if "Plan this human request" in prompt:
    plan = {{"summary": "One change", "tasks": [{{"id": "a", "title": "Write alpha", "prompt": "Create alpha.txt", "harness": "claude", "depends_on": []}}]}}
    emit({{"type": "result", "subtype": "success", "result": json.dumps(plan), "structured_output": plan, "usage": {{}}}})
    sys.exit(0)
if "Independently review" in prompt:
    verdict = {{"approved": True, "summary": "Looks right"}}
    emit({{"type": "result", "subtype": "success", "result": json.dumps(verdict), "structured_output": verdict, "usage": {{}}}})
    sys.exit(0)
emit({{"type": "assistant", "message": {{"id": "msg_1", "content": [{{"type": "text", "text": "Writing the alpha file."}}]}}}})
emit({{"type": "assistant", "message": {{"id": "msg_2", "content": [{{"type": "tool_use", "id": "toolu_1", "name": "Write", "input": {{"file_path": "alpha.txt"}}}}]}}}})
pathlib.Path("alpha.txt").write_text("alpha")
time.sleep(7)
emit({{"type": "user", "message": {{"content": [{{"type": "tool_result", "tool_use_id": "toolu_1", "content": "written"}}]}}}})
emit({{"type": "result", "subtype": "success", "result": "Implemented alpha", "usage": {{"input_tokens": 2, "output_tokens": 2}}}})
'''


class Router:
    def choose(self, job, workers):
        return {"worker_id": workers[0]["id"], "harness": job["harness"], "source": "test", "reason": "fixture", "usage": {}}


class LiveEndToEndTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = self.root = Path(self.temp.name)
        self.repo = root / "repo"
        self.repo.mkdir()
        for args in (("init", "-b", "main"), ("config", "user.name", "Test"), ("config", "user.email", "test@localhost")):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True)
        (self.repo / "README.md").write_text("fixture")
        subprocess.run(["git", "-C", str(self.repo), "add", "."], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(self.repo), "commit", "-m", "Base"], check=True, capture_output=True)
        self.fake = root / "claude"
        self.fake.write_text(FAKE_CLAUDE.format(python=sys.executable))
        self.fake.chmod(0o755)
        for name, value in (("admin.key", "admin-secret-" + "a" * 30), ("worker.key", "worker-secret-" + "b" * 30)):
            (root / name).write_text(value)
            (root / name).chmod(0o600)
        project = {"name": "demo", "authorization": "Implement this isolated fixture", "allowed_harnesses": ["claude"],
                   "planner_harness": "claude", "review_harness": "claude", "test_commands": [[sys.executable, "-c", "pass"]]}
        self.controller = Controller({"data_dir": str(root / "data"), "token_file": str(root / "admin.key"),
                                      "worker_tokens": {"worker-live": str(root / "worker.key")}, "projects": {"demo": project}}, router=Router())
        self.server = Server(("127.0.0.1", 0), self.controller)
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.worker = Worker({"id": "worker-live", "machine": "laptop", "controller": f"http://127.0.0.1:{self.server.server_port}",
                              "token_file": str(root / "worker.key"), "state_dir": str(root / "state"), "poll_s": 1,
                              "harnesses": {"claude": {"binary": str(self.fake)}},
                              "projects": {"demo": {"root": str(self.repo), "test_commands": [[sys.executable, "-c", "pass"]]}}})

    def tearDown(self):
        self.server.stopping = True
        self.server.shutdown()
        self.server.server_close()
        self.controller.store.close()
        self.temp.cleanup()

    def test_transcript_streams_and_queued_steering_resumes_the_session(self):
        run = self.controller.submit({"project": "demo", "idea": "Create alpha.txt", "idempotency_key": "e2e"})
        done = threading.Event()
        def loop():
            for _ in range(10):
                self.worker.run(once=True)
                if self.controller.get_run(run["id"])["status"] in {"completed", "failed", "blocked"}:
                    break
            done.set()
        threading.Thread(target=loop, daemon=True).start()
        deadline, implement = time.time() + 30, None
        while time.time() < deadline and implement is None:
            with self.controller.lock:
                jobs = [j for j in self.controller.store.all("jobs", run["id"]) if j["stage"] == "implement" and j["status"] == "running"]
            if jobs and live.job_transcript(self.controller, jobs[0]["id"])["entries"]:
                implement = jobs[0]
            time.sleep(0.2)
        self.assertIsNotNone(implement, "implementation never streamed a transcript")
        view = live.job_transcript(self.controller, implement["id"])
        self.assertTrue(view["job"]["steerable"], view["job"])
        self.assertIn("Writing the alpha file.", [e.get("text") for e in view["entries"]])
        self.assertIn("using Write", view["job"]["activity"] + " using Write")
        reply = self.controller.message(run["id"], {"text": "how is it going?"})
        self.assertEqual(reply["message"]["source"], "controller_live")
        self.assertIn("Write alpha", reply["message"]["text"])
        steer = live.steer(self.controller, implement["id"], {"text": "Also add a trailing newline", "mode": "queue"})["steer"]
        self.assertTrue(done.wait(60), "run did not finish")
        status = self.controller.get_run(run["id"])
        self.assertEqual(status["status"], "completed", status["summary"])
        job = self.controller.store.get("jobs", implement["id"])
        self.assertEqual([s["status"] for s in job["steering"]], ["applied"], job["steering"])
        self.assertEqual(job["result"]["data"].get("steering_turns"), 1)
        entries = {e["id"]: e for e in live.job_transcript(self.controller, implement["id"])["entries"]}
        self.assertEqual(entries["steer-" + steer["id"]]["status"], "applied")
        self.assertEqual(entries["toolu_1"]["status"], "ok")
        self.assertIn("Applying your guidance.", [e.get("text") for e in entries.values()])
        self.assertEqual(job["result"]["summary"], "Guidance applied")

    def test_interrupt_stops_the_turn_and_redirects_the_same_session(self):
        run = self.controller.submit({"project": "demo", "idea": "Create alpha.txt", "idempotency_key": "e2e-interrupt"})
        done = threading.Event()
        def loop():
            for _ in range(10):
                self.worker.run(once=True)
                if self.controller.get_run(run["id"])["status"] in {"completed", "failed", "blocked"}:
                    break
            done.set()
        threading.Thread(target=loop, daemon=True).start()
        deadline, implement = time.time() + 30, None
        while time.time() < deadline and implement is None:
            with self.controller.lock:
                jobs = [j for j in self.controller.store.all("jobs", run["id"]) if j["stage"] == "implement" and j["status"] == "running"]
            if jobs and any(e.get("session_id") or e["kind"] == "system" for e in live.job_transcript(self.controller, jobs[0]["id"])["entries"]):
                implement = jobs[0]
            time.sleep(0.2)
        self.assertIsNotNone(implement)
        started = time.time()
        steer = live.steer(self.controller, implement["id"], {"text": "Stop and write beta instead", "mode": "interrupt"})["steer"]
        self.assertTrue(done.wait(60), "run did not finish")
        job = self.controller.store.get("jobs", implement["id"])
        self.assertEqual(job["steering"][0]["status"], "applied", job["steering"])
        self.assertEqual(job["result"]["summary"], "Guidance applied")
        self.assertLess(time.time() - started, 30)
        entry = self.controller.store.transcript_entry(implement["id"], "steer-" + steer["id"])
        self.assertEqual((entry["kind"], entry["status"], entry.get("mode")), ("user", "applied", "interrupt"))


if __name__ == "__main__":
    unittest.main()
