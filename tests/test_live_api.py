import json
from pathlib import Path
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request

from swarmhub import live
from swarmhub.controller import Controller, Conflict
from swarmhub.server import Server


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"], "source": "test", "reason": "fixture", "usage": {}}


class LiveControllerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.config = {"data_dir": self.temp.name, "evidence_answer_workers": ["alpha"], "projects": {"demo": {
            "authorization": "Implement the local test fixture", "allowed_harnesses": ["codex", "claude"],
            "test_commands": [["python3", "-m", "unittest"]], "max_parallel": 2, "max_attempts": 1}}}
        self.c = Controller(self.config, router=FirstRouter())
        self.c.register_worker({"id": "alpha", "machine": "mac", "harnesses": ["codex", "claude"], "projects": ["demo"], "capacity": 1,
                                "evidence_answers": True, "evidence_harnesses": ["codex", "claude"], "interactive_lane": True}, "alpha")

    def tearDown(self):
        self.c.store.close()
        self.temp.cleanup()

    def running_job(self):
        self.c.submit({"project": "demo", "idea": "Add CSV export\nKeep filters", "idempotency_key": "one"})
        job = self.c.claim("alpha")["job"]
        self.assertEqual(job["stage"], "plan")
        return job

    def post(self, job, entries):
        return live.record(self.c, "alpha", {"job_id": job["id"], "lease_token": job["lease_token"], "entries": entries})

    def test_transcript_upserts_redacts_and_counts(self):
        job = self.running_job()
        self.post(job, [{"id": "t1", "kind": "tool", "ts": time.time(), "tool": {"name": "Bash", "title": "npm test", "input": "{}"}, "status": "running"},
                        {"id": "m1", "kind": "message", "ts": time.time(), "text": "Using token=supersecret123 now"}])
        self.post(job, [{"id": "t1", "kind": "tool", "ts": time.time(), "tool": {"name": "Bash", "title": "npm test"}, "status": "ok", "output": "ok", "exit_code": 0}])
        result = live.job_transcript(self.c, job["id"])
        by_id = {e["id"]: e for e in result["entries"]}
        self.assertEqual(by_id["t1"]["status"], "ok")
        self.assertNotIn("supersecret123", by_id["m1"]["text"])
        self.assertEqual(result["job"]["counts"]["tools"], 1)
        self.assertEqual(result["job"]["activity"], "running `npm test`")
        self.assertGreater(by_id["t1"]["seq"], by_id["m1"]["seq"])
        later = live.job_transcript(self.c, job["id"], after=by_id["m1"]["seq"])
        self.assertEqual([e["id"] for e in later["entries"]], ["t1"])
        with self.assertRaises(ValueError):
            self.post(job, [{"id": "bad id!", "kind": "message"}])
        with self.assertRaises(PermissionError):
            live.record(self.c, "alpha", {"job_id": job["id"], "lease_token": "x" * 40, "entries": []})

    def test_steering_lifecycle(self):
        job = self.running_job()
        with self.assertRaises(Conflict):  # no live session reported yet
            live.steer(self.c, job["id"], {"text": "Focus on the API first"})
        self.post(job, [{"id": "init-0", "kind": "system", "ts": time.time(), "text": "Session started"}])
        result = live.steer(self.c, job["id"], {"text": "Focus on the API first", "mode": "interrupt", "idempotency_key": "k1"})
        again = live.steer(self.c, job["id"], {"text": "Focus on the API first", "mode": "interrupt", "idempotency_key": "k1"})
        self.assertEqual(result["steer"]["id"], again["steer"]["id"])
        steer_id = result["steer"]["id"]
        beat = self.c.heartbeat("alpha", {"job_id": job["id"], "lease_token": job["lease_token"]})
        self.assertEqual([s["id"] for s in beat["steer"]], [steer_id])
        self.assertEqual(beat["steer"][0]["mode"], "interrupt")
        messages = [m for m in self.c.store.all("messages", job["run_id"]) if m.get("kind") == "steer"]
        self.assertEqual(len(messages), 1)
        response = self.post(job, [{"id": "steer-" + steer_id, "kind": "user", "ts": time.time(), "steer_id": steer_id, "text": "Focus on the API first", "turn": 1}])
        self.assertEqual(response["steer"], [])
        saved = self.c.store.get("jobs", job["id"])
        self.assertEqual(saved["steering"][0]["status"], "applied")
        entry = self.c.store.transcript_entry(job["id"], "steer-" + steer_id)
        self.assertEqual(entry["status"], "applied")
        self.post(job, [{"id": "again", "kind": "user", "ts": time.time(), "steer_id": steer_id, "text": "Focus on the API first"}])
        self.assertEqual(self.c.store.transcript_entry(job["id"], "steer-" + steer_id)["status"], "applied")
        rejected = live.steer(self.c, job["id"], {"text": "Second"})["steer"]["id"]
        self.post(job, [{"id": "x", "kind": "system", "ts": time.time(), "steer_id": rejected, "status": "error", "text": "Steering unavailable: no session"}])
        entry = self.c.store.transcript_entry(job["id"], "steer-" + rejected)
        self.assertEqual((entry["kind"], entry["status"], entry["text"]), ("user", "rejected", "Second"))
        self.assertIn("no session", entry["reason"])
        late = live.steer(self.c, job["id"], {"text": "Too late"})["steer"]["id"]
        self.c.complete("alpha", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": False, "summary": "stopped"}})
        saved = {s["id"]: s for s in self.c.store.get("jobs", job["id"])["steering"]}
        self.assertEqual(saved[late]["status"], "rejected")

    def test_progress_question_answers_instantly_with_live_activity(self):
        job = self.running_job()
        self.post(job, [{"id": "t1", "kind": "tool", "ts": time.time(), "tool": {"name": "Read", "title": "src/export.py"}, "status": "running"}])
        reply = self.c.message(job["run_id"], {"text": "how is it going?"})
        self.assertEqual(reply["message"]["source"], "controller_live")
        self.assertNotIn("job", reply)
        self.assertIn("reading `src/export.py`", reply["message"]["text"])
        self.assertIn("on mac", reply["message"]["text"])
        workspace = live.ask(self.c, {"text": "how is everything going"})
        self.assertIn("1 agent working", workspace["answer"])

    def test_questions_use_a_separate_interactive_lane(self):
        job = self.running_job()
        self.post(job, [{"id": "m", "kind": "message", "ts": time.time(), "text": "Reading the exporter."}])
        reply = self.c.message(job["run_id"], {"text": "Why did you choose JSON over CSV for the fixture?"})
        answer = self.c.store.get("jobs", reply["job"]["id"])
        self.assertTrue(answer["evidence_only"])
        self.assertIn("Reading the exporter.", answer["prompt"])
        self.assertIsNone(self.c.claim("alpha")["job"])  # the main lane never takes questions from lane workers
        claimed = self.c.claim("alpha", lane="interactive")["job"]
        self.assertEqual(claimed["id"], answer["id"])
        self.assertIsNone(self.c.claim("alpha", lane="interactive")["job"])

    def test_workspace_questions_go_to_a_context_only_brain(self):
        job = self.running_job()
        self.post(job, [{"id": "m", "kind": "message", "ts": time.time(), "text": "Wiring the CSV writer."}])
        result = live.ask(self.c, {"text": "Which task should I look at first and why?", "idempotency_key": "w1"})
        self.assertEqual(result["source"], "agent_pending")
        answer = self.c.store.get("jobs", result["job"]["id"])
        self.assertTrue(answer["evidence_only"])
        self.assertIn("Wiring the CSV writer.", answer["prompt"])
        self.assertEqual(live.ask(self.c, {"text": "Which task should I look at first and why?", "idempotency_key": "w1"})["job"]["id"], answer["id"])
        self.assertNotIn(result["run_id"], [run["id"] for run in self.c.snapshot()["runs"]])
        self.assertEqual(self.c.claim("alpha", lane="interactive")["job"]["id"], answer["id"])

    def test_markdown_export(self):
        job = self.running_job()
        self.post(job, [{"id": "t1", "kind": "tool", "ts": time.time(), "tool": {"name": "Bash", "title": "npm test", "input": "{}"}, "status": "ok", "output": "3 passed"},
                        {"id": "m1", "kind": "message", "ts": time.time(), "text": "All green."}])
        text = live.transcript_markdown(self.c, run_id=job["run_id"])
        self.assertIn("# Add CSV export", text)
        self.assertIn("**Bash** npm test", text)
        self.assertIn("3 passed", text)
        self.assertIn("All green.", live.transcript_markdown(self.c, job_id=job["id"]))

    def test_session_started_event_links_the_running_session(self):
        job = self.running_job()
        self.c.worker_event("alpha", {"job_id": job["id"], "lease_token": job["lease_token"], "kind": "session.started",
                                      "data": {"harness": "codex", "session_id": "01a1702a-c9e0-7652-ae39-fb17e73494c2"}})
        view = live.job_view(self.c, self.c.store.get("jobs", job["id"]))
        self.assertEqual(view["links"]["app_url"], "codex://threads/01a1702a-c9e0-7652-ae39-fb17e73494c2")
        self.assertEqual(view["links"]["resume_command"], "codex resume 01a1702a-c9e0-7652-ae39-fb17e73494c2")

    def test_live_payload(self):
        job = self.running_job()
        payload = live.live(self.c)
        self.assertEqual([j["id"] for j in payload["active"]], [job["id"]])
        self.assertEqual(payload["active"][0]["task_title"], "Add CSV export")
        self.assertEqual(payload["workers"][0]["jobs"][0]["id"], job["id"])
        self.assertTrue(payload["workers"][0]["online"])


class LiveServerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        root = Path(self.temp.name)
        (root / "admin.key").write_text("admin-token-" + "a" * 32)
        (root / "worker.key").write_text("worker-token-" + "b" * 32)
        for name in ("admin.key", "worker.key"):
            (root / name).chmod(0o600)
        config = {"data_dir": str(root / "data"), "token_file": str(root / "admin.key"), "worker_tokens": {"alpha": str(root / "worker.key")},
                  "projects": {"demo": {"authorization": "fixture", "allowed_harnesses": ["codex"], "test_commands": [["true"]]}}}
        self.c = Controller(config, router=FirstRouter())
        self.server = Server(("127.0.0.1", 0), self.c)
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        self.url = "http://127.0.0.1:" + str(self.server.server_port)
        self.admin, self.worker = "admin-token-" + "a" * 32, "worker-token-" + "b" * 32

    def tearDown(self):
        self.server.stopping = True
        self.server.shutdown()
        self.server.server_close()
        self.c.store.close()
        self.temp.cleanup()

    def call(self, path, token, body=None):
        request = urllib.request.Request(self.url + path, headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"},
                                         data=json.dumps(body).encode() if body is not None else None)
        with urllib.request.urlopen(request, timeout=5) as response:
            return json.loads(response.read())

    def test_stream_delivers_transcript_and_live_frames(self):
        self.call("/api/v1/workers/register", self.worker, {"id": "alpha", "machine": "mac", "harnesses": ["codex"], "projects": ["demo"], "interactive_lane": True})
        self.c.submit({"project": "demo", "idea": "Stream me", "idempotency_key": "s"})
        job = self.call("/api/v1/workers/alpha/claim", self.worker, {})["job"]
        request = urllib.request.Request(self.url + "/api/v1/stream", headers={"Authorization": "Bearer " + self.admin})
        stream = urllib.request.urlopen(request, timeout=5)
        self.assertEqual(stream.headers.get_content_type(), "text/event-stream")
        self.assertEqual(stream.headers["X-Accel-Buffering"], "no")
        self.assertEqual(stream.readline().decode().strip(), "event: hello")
        response = self.call("/api/v1/workers/alpha/transcript", self.worker, {"job_id": job["id"], "lease_token": job["lease_token"],
                             "entries": [{"id": "m1", "kind": "message", "ts": time.time(), "text": "Planning the export"}]})
        self.assertEqual(response, {"ok": True, "cancelled": False, "steer": []})
        kinds, deadline = set(), time.time() + 5
        while time.time() < deadline and not {"transcript", "live"} <= kinds:
            line = stream.readline().decode().strip()
            if line.startswith("event: "):
                kinds.add(line[7:])
            if line.startswith("data: ") and "Planning the export" in line and "entries" in line:
                self.assertIn('"seq"', line)
        stream.close()
        self.assertTrue({"transcript", "live"} <= kinds, kinds)
        live_payload = self.call("/api/v1/live", self.admin)
        self.assertEqual(live_payload["active"][0]["activity"], "Planning the export")
        with self.assertRaises(urllib.error.HTTPError) as error:
            self.call("/api/v1/live", self.worker)
        self.assertEqual(error.exception.code, 403)
        answer = self.call("/api/v1/ask", self.admin, {"text": "status?"})
        self.assertEqual(answer["source"], "controller_live")


if __name__ == "__main__":
    unittest.main()
