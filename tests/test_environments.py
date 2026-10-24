import unittest
import tempfile

from swarmhub import environments
from swarmhub.controller import Controller, Conflict


HEAD = "c" * 40


class FirstRouter:
    def choose(self, job, workers):
        return {"worker_id": sorted(w["id"] for w in workers)[0], "harness": job["harness"], "source": "test", "reason": "fixture", "usage": {}}


class EnvironmentTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.config = {"data_dir": self.temp.name, "projects": {"demo": {
            "authorization": "fixture", "allowed_harnesses": ["codex"], "test_commands": [["true"]],
            "environments": {
                "staging": {"auto": True, "deploy_commands": [["./deploy", "staging"]], "health_url": "https://staging.example.test/health",
                            "health_commit_field": "revision"},
                "production": {"deploy_commands": [["./deploy", "production"]], "health_url": "https://example.test/health",
                               "health_commit_field": "revision", "deploy_worker": "alpha"}}}}}
        self.c = Controller(self.config, router=FirstRouter())
        self.c.register_worker({"id": "alpha", "machine": "mac", "harnesses": ["codex"], "projects": ["demo"]}, "alpha")
        run = self.c.submit({"project": "demo", "idea": "Ship it", "idempotency_key": "env"})
        with self.c.lock, self.c.store.transaction():
            for job in self.c.store.all("jobs", run["id"]):
                job["status"] = "cancelled"
                self.c.store.put("jobs", job)
            tested = self.c._job(self.c.store.get("runs", run["id"]), "test", "fixture")
            tested.update(status="succeeded", result={"ok": True, "summary": "ok", "data": {"git": {"head": HEAD}}})
            self.c.store.put("jobs", tested)
            run = self.c.store.get("runs", run["id"])
            run.update(status="completed", verified_commit=HEAD, completion={"action": "merge", "head": HEAD})
            self.c.store.put("runs", run)
        self.run_id = run["id"]

    def tearDown(self):
        self.c.store.close()
        self.temp.cleanup()

    def run_(self):
        return self.c.store.get("runs", self.run_id)

    def deploy(self, name, health_url, ok=True, revision=HEAD):
        job = self.c.claim("alpha")["job"]
        self.assertEqual((job["stage"], job["environment"]), ("deploy", name))
        self.assertEqual(job["project_config"]["deploy_commands"], [["./deploy", name]])
        self.assertTrue(job["project_config"]["auto_deploy"])
        result = {"ok": ok, "summary": "deployed" if ok else "deploy script exited 1",
                  "data": {"commands": [{"argv": ["./deploy", name], "returncode": 0 if ok else 1}],
                           "health": {"ok": True, "url": health_url, "revision": revision}, "git": {"base_commit": HEAD, "head": HEAD}}}
        return self.c.complete("alpha", {"job_id": job["id"], "lease_token": job["lease_token"], "result": result})

    def test_intent_parsing(self):
        for text, expected in (("deploy to staging", "staging"), ("Ship it to prod!", "production"), ("please deploy this to production now", "production"),
                               ("promote to live", "production"), ("deploy", None), ("why did staging fail?", None)):
            self.assertEqual(environments.deploy_intent(text), expected, text)

    def test_owner_chat_deploys_staging_then_production_waits_for_approval(self):
        reply = self.c.message(self.run_id, {"text": "deploy to staging"}, action_context={"owner": True, "deploy": True, "actor": "operator"})
        self.assertIn("Deploying", reply["message"]["text"])
        self.deploy("staging", "https://staging.example.test/health")
        run = self.run_()
        self.assertEqual(run["status"], "completed")
        self.assertEqual(run["deployments"][-1]["status"], "healthy")
        approval = run["approvals"][-1]
        self.assertEqual((approval["environment"], approval["status"]), ("production", "pending"))
        texts = [m["text"] for m in self.c.store.all("messages", self.run_id)]
        self.assertTrue(any("Live on staging" in t for t in texts))
        self.assertTrue(any("waiting for your approval" in t for t in texts))
        self.assertIsNone(self.c.claim("alpha")["job"])
        decided = environments.decide(self.c, self.run_id, approval["id"], {"decision": "approve"}, actor="operator")
        self.assertEqual(decided["approval"]["status"], "approved")
        self.deploy("production", "https://example.test/health")
        self.assertEqual([d["environment"] for d in self.run_()["deployments"]], ["staging", "production"])

    def test_brain_request_for_production_needs_owner_approval(self):
        reply = self.c.message(self.run_id, {"text": "deploy to production"}, action_context={"owner": False, "deploy": True, "actor": "brain:x"})
        self.assertEqual(reply["message"]["status"], "awaiting_approval")
        self.assertIsNone(self.c.claim("alpha")["job"])
        with self.assertRaises(PermissionError):
            self.c.message(self.run_id, {"text": "deploy to staging"}, action_context={"owner": False, "deploy": False})
        approval = self.run_()["approvals"][-1]
        rejected = environments.decide(self.c, self.run_id, approval["id"], {"decision": "reject"}, actor="operator")
        self.assertEqual(rejected["approval"]["status"], "rejected")
        self.assertIsNone(self.c.claim("alpha")["job"])

    def test_failed_and_unverified_deploys_are_reported_not_replayed(self):
        self.c.message(self.run_id, {"text": "deploy to staging"}, action_context={"owner": True, "deploy": True})
        self.deploy("staging", "https://staging.example.test/health", ok=False)
        run = self.run_()
        self.assertEqual((run["status"], run["deployments"][-1]["status"]), ("completed", "failed"))
        self.assertIsNone(self.c.claim("alpha")["job"])
        self.assertFalse(run.get("approvals"))
        again = self.c.message(self.run_id, {"text": "deploy to production"}, action_context={"owner": True, "deploy": True})
        self.assertIn("Deploying", again["message"]["text"])

    def test_blocked_reasons(self):
        reply = self.c.message(self.run_id, {"text": "deploy to staging"}, action_context={"owner": True, "deploy": True})
        second = self.c.message(self.run_id, {"text": "deploy to production"}, action_context={"owner": True, "deploy": True})
        self.assertIn("already in progress", second["message"]["text"])
        del self.config["projects"]["demo"]["environments"]["production"]
        self.assertIn("No production environment", environments.block_reason(self.c, self.run_(), "production"))
        self.assertTrue(reply["job"]["id"])

    def test_board_completion_auto_deploys_staging(self):
        with self.c.lock, self.c.store.transaction():
            job = environments.after_completion(self.c, self.run_())
        self.assertEqual(job["environment"], "staging")
        with self.assertRaises(Conflict):
            approval = {"id": "approval-x", "environment": "production", "head": "d" * 40, "status": "pending"}
            with self.c.lock, self.c.store.transaction():
                run = self.run_(); run["approvals"] = [approval]; self.c.store.put("runs", run)
            environments.decide(self.c, self.run_id, "approval-x", {"decision": "approve"}, actor="operator")


if __name__ == "__main__":
    unittest.main()
