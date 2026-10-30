import base64
import json
from pathlib import Path
import tempfile
import threading
import time
import unittest

from swarmhub.controller import Controller, Conflict, validate_plan


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"],
                "source": "test", "reason": "fixture", "usage": {"input_tokens": 10}}


class ControllerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {
            "authorization": "Implement and deploy the local test fixture", "parallel_steps": True, "allowed_harnesses": ["codex", "claude"],
            "test_commands": [["python3", "-m", "unittest"]], "deploy_commands": [["python3", "deploy.py"]],
            "health_url": "http://127.0.0.1:9999/health", "auto_deploy": True, "max_repairs": 1,
            "max_attempts": 1, "max_parallel": 2}}}
        self.c = Controller(self.config, router=FirstRouter())
        self.register("alpha")
        self.register("beta")

    def tearDown(self):
        self.c.store.close()
        self.temp.cleanup()

    def register(self, worker):
        self.c.register_worker({"id": worker, "machine": worker, "harnesses": ["codex", "claude"],
                                "projects": ["demo"], "capacity": 1}, worker)

    def submit(self, **kwargs):
        return self.c.submit({"project": "demo", "idea": "Add CSV export", "idempotency_key": "one", **kwargs})

    def finish(self, worker, job, result):
        result.setdefault("data", {}).setdefault("git", {"base_commit": "a" * 40, "head": "a" * 40})
        return self.c.complete(worker, {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def plan(self, worker="alpha", tasks=None):
        job = self.c.claim(worker)["job"]
        self.assertEqual(job["stage"], "plan")
        tasks = tasks or [{"id": "code", "title": "CSV", "prompt": "Implement CSV", "harness": "codex", "depends_on": []}]
        self.finish(worker, job, {"ok": True, "summary": json.dumps({"summary": "CSV export", "tasks": tasks})})

    def test_full_pipeline_and_history_question(self):
        run = self.submit(brain_harness="claude")
        planner = self.c.claim("alpha")["job"]
        self.assertEqual(planner["harness"], "claude")
        self.finish("alpha", planner, {"ok": True, "summary": json.dumps({"summary": "CSV", "tasks": [
            {"id": "code", "title": "CSV", "prompt": "Implement CSV", "harness": "codex", "depends_on": []}]})})
        code = self.c.claim("alpha")["job"]
        self.finish("alpha", code, {"ok": True, "summary": "CSV implemented"})
        tests = self.c.claim("alpha")["job"]
        self.assertEqual(tests["stage"], "test")
        self.finish("alpha", tests, {"ok": True, "summary": "Tests pass", "data": {"commands": [
            {"argv": ["python3", "-m", "unittest"], "returncode": 0}]}})
        review = self.c.claim("alpha")["job"]
        self.assertEqual(review["stage"], "review")
        self.finish("alpha", review, {"ok": True, "summary": '{"approved":true,"summary":"Looks complete"}'})
        deploy = self.c.claim("alpha")["job"]
        self.assertEqual(deploy["stage"], "deploy")
        self.finish("alpha", deploy, {"ok": True, "summary": "Deployment healthy", "data": {
            "commands": [{"argv": ["python3", "deploy.py"], "returncode": 0}],
            "health": {"ok": True, "url": "http://127.0.0.1:9999/health"}}})
        state = self.c.get_run(run["id"])
        self.assertEqual(state["status"], "completed")
        self.assertEqual([j["stage"] for j in state["jobs"]], ["plan", "implement", "test", "review", "deploy"])
        self.assertTrue(all("lease_token" not in j for j in state["jobs"]))
        self.assertIn("Deployment healthy", self.c.message(run["id"], {"text": "details"})["message"]["text"])
        self.c.message(run["id"], {"text": "Which files were changed?"})
        answer = self.c.claim("alpha")["job"]
        self.assertEqual(answer["stage"], "answer")
        self.assertEqual(answer["harness"], "claude")
        self.finish("alpha", answer, {"ok": True, "summary": "The CSV implementation files changed."})
        self.assertIn("CSV implementation", self.c.get_run(run["id"])["messages"][-1]["text"])

    def test_concurrent_claims_do_not_duplicate_and_dag_gates_tests(self):
        run = self.submit()
        self.plan(tasks=[{"id": k, "title": k, "prompt": "Implement " + k, "harness": "codex", "depends_on": []} for k in ["a", "b"]])
        claimed = {}
        def claim(w):
            # While the other claim is still routing, the router may name the other worker
            # for the free job; a worker then gets nothing and asks again, as it does when polling.
            for _ in range(50):
                claimed[w] = self.c.claim(w)["job"]
                if claimed[w]:
                    return
                time.sleep(0.01)
        threads = [threading.Thread(target=claim, args=(w,)) for w in ["alpha", "beta"]]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        self.assertNotEqual(claimed["alpha"]["id"], claimed["beta"]["id"])
        self.finish("alpha", claimed["alpha"], {"ok": True, "summary": "A"})
        self.assertIsNone(self.c.claim("alpha")["job"])
        self.finish("beta", claimed["beta"], {"ok": True, "summary": "B"})
        self.assertEqual(self.c.claim("alpha")["job"]["stage"], "test")

    def test_idempotency_and_scope(self):
        self.assertEqual(self.submit()["id"], self.submit()["id"])
        with self.assertRaises(Conflict):
            self.submit(idea="Different task")
        with self.assertRaises(ValueError):
            self.submit(brain_harness="unknown")
        with self.assertRaises(PermissionError):
            self.c.register_worker({"id": "beta"}, "alpha")

    def test_plan_preserves_required_machine_through_dispatch(self):
        run = self.submit()
        self.plan(tasks=[{"id": "on-beta", "title": "Required OS", "prompt": "Implement on beta", "harness": "codex",
                          "depends_on": [], "requirements": {"machines": ["beta"]}}])
        implementation = next(job for job in self.c.get_run(run["id"])["jobs"] if job["stage"] == "implement")
        self.assertEqual(implementation["requirements"], {"machines": ["beta"]})
        self.assertIsNone(self.c.claim("alpha")["job"])
        self.assertEqual(self.c.claim("beta")["job"]["id"], implementation["id"])

    def test_trusted_stage_policy_pins_tests_to_enrolled_machine(self):
        self.config["projects"]["demo"]["stage_workers"] = {"test": "beta"}
        self.submit(); self.plan()
        implementation = self.c.claim("alpha")["job"]
        self.finish("alpha", implementation, {"ok": True, "summary": "Implemented"})
        self.assertIsNone(self.c.claim("alpha")["job"])
        self.assertEqual(self.c.claim("beta")["job"]["stage"], "test")

    def test_followup_has_authoritative_machine_revision_and_bounded_prompt(self):
        run = self.submit(idea="\x00" * 20000)
        planner = self.c.claim("alpha")["job"]
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", planner["id"])
            saved.update(status="succeeded", result={"summary": "\x00" * 12000,
                "data": {"git": {"head": "b" * 40}, "health": {"ok": True, "revision": "b" * 40}}})
            self.c.store.put("jobs", saved)
        result = self.c.message(run["id"], {"text": "Which machine? " + "x" * 11900})
        prompt = result["job"]["prompt"]
        self.assertLessEqual(len(prompt), 30000)
        self.assertIn('"machine": "alpha"', prompt)
        self.assertIn('"head": "' + "b" * 40 + '"', prompt)
        self.assertNotIn(planner["lease_token"], prompt)

    def test_review_authentication_failure_fails_over_without_code_repair(self):
        self.config["projects"]["demo"]["max_attempts"] = 2
        run = self.submit()
        self.plan()
        implementation = self.c.claim("alpha")["job"]
        self.finish("alpha", implementation, {"ok": True, "summary": "Implemented"})
        tests = self.c.claim("alpha")["job"]
        self.finish("alpha", tests, {"ok": True, "summary": "Tests passed", "data": {"commands": [{"argv": ["python3", "-m", "unittest"], "returncode": 0}]}})
        review = self.c.claim("alpha")["job"]
        self.finish("alpha", review, {"ok": False, "summary": "Login required", "data": {"failure": {"category": "authentication"}}})
        state = self.c.get_run(run["id"])
        self.assertEqual(state["cycle"], 0)
        self.assertEqual(len([job for job in state["jobs"] if job["stage"] == "implement"]), 1)
        retry = self.c.claim("beta")["job"]
        self.assertEqual(retry["stage"], "review")
        self.assertEqual(retry["harness"], "codex")
        self.assertEqual(retry["attempt"], 2)

    def test_owner_lease_and_expiry_never_replay_uncertain_work(self):
        run = self.submit()
        job = self.c.claim("alpha")["job"]
        with self.assertRaises(PermissionError):
            self.finish("beta", job, {"ok": True, "summary": "stolen"})
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", job["id"])
            saved["lease_until"] = time.time() - 1
            self.c.store.put("jobs", saved)
        self.c.tick()
        self.assertEqual(self.c.get_run(run["id"])["status"], "blocked")
        self.assertIsNone(self.c.claim("beta")["job"])
        with self.assertRaises(Conflict):
            self.c.heartbeat("alpha", {"job_id": job["id"], "lease_token": job["lease_token"]})

    def test_expired_lease_is_fenced_before_recovery_tick(self):
        self.submit()
        job = self.c.claim("alpha")["job"]
        body = {"job_id": job["id"], "lease_token": job["lease_token"]}
        with self.c.store.transaction():
            saved = self.c.store.get("jobs", job["id"])
            saved["lease_until"] = time.time() - 0.1
            self.c.store.put("jobs", saved)
        attempts = [lambda: self.c.heartbeat("alpha", body),
                    lambda: self.c.complete("alpha", {**body, "result": {"ok": True, "summary": "Too late"}}),
                    lambda: self.c.worker_event("alpha", {**body, "kind": "progress"}),
                    lambda: self.c.upload_artifact("alpha", {**body, "name": "late.txt", "data": "dG9vIGxhdGU="})]
        for attempt in attempts:
            with self.assertRaises(Conflict):
                attempt()
        self.assertLess(self.c.store.get("jobs", job["id"])["lease_until"], time.time())

    def test_fake_tests_cannot_reach_deploy_and_repairs_are_bounded(self):
        run = self.submit()
        self.plan()
        code = self.c.claim("alpha")["job"]
        self.finish("alpha", code, {"ok": True, "summary": "Implemented"})
        test = self.c.claim("alpha")["job"]
        self.finish("alpha", test, {"ok": True, "summary": "Pretend tests passed"})
        repair = self.c.claim("alpha")["job"]
        self.assertEqual(repair["stage"], "implement")
        self.assertIn("Failure evidence", repair["prompt"])
        self.finish("alpha", repair, {"ok": True, "summary": "Repaired"})
        test = self.c.claim("alpha")["job"]
        self.finish("alpha", test, {"ok": False, "summary": "Still fails"})
        self.assertEqual(self.c.get_run(run["id"])["status"], "failed")
        self.assertFalse(any(j["stage"] == "deploy" for j in self.c.get_run(run["id"])["jobs"]))

    def test_cancel_pause_and_idempotent_completion(self):
        run = self.submit()
        self.c.control({"paused": True})
        self.assertIsNone(self.c.claim("alpha")["job"])
        self.c.control({"paused": False})
        job = self.c.claim("alpha")["job"]
        self.c.cancel(run["id"])
        self.assertTrue(self.c.heartbeat("alpha", {"job_id": job["id"], "lease_token": job["lease_token"]})["cancelled"])
        self.assertTrue(self.finish("alpha", job, {"ok": False, "summary": "Stopped"})["cancelled"])
        self.assertIsNone(self.c.claim("beta")["job"])

    def test_artifact_integrity_and_scope(self):
        run = self.submit()
        job = self.c.claim("alpha")["job"]
        data = {"job_id": job["id"], "lease_token": job["lease_token"], "name": "changes.bundle", "data": base64.b64encode(b"fixture").decode()}
        artifact = self.c.upload_artifact("alpha", data)
        self.assertEqual(self.c.download_artifact(artifact["id"], "beta")["data"], data["data"])
        with self.assertRaises(ValueError):
            self.c.upload_artifact("alpha", {**data, "name": "../bad.bundle"})
        with self.assertRaises(PermissionError):
            self.c.upload_artifact("beta", data)
        (Path(self.temp.name) / "artifacts" / (artifact["id"] + ".bundle")).write_bytes(b"modified")
        with self.assertRaises(Conflict):
            self.c.download_artifact(artifact["id"])


class PlanTests(unittest.TestCase):
    def test_cycles_unknowns_duplicate_ids_and_harness_rejected(self):
        def task(id, deps):
            return {"id": id, "title": id, "prompt": "Task", "harness": "codex", "depends_on": deps}
        for tasks in [[task("a", ["b"]), task("b", ["a"])], [task("a", ["missing"])], [task("a", []), task("a", [])]]:
            with self.assertRaises(ValueError):
                validate_plan({"tasks": tasks}, ["codex", "claude"])
        self.assertEqual(len(validate_plan({"tasks": [task("a", []), task("b", ["a"])]}, ["codex"])), 2)
