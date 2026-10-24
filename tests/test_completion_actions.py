"""Done is a configured evidence boundary, never an optimistic lane mutation."""
import json
import tempfile
import unittest
from unittest.mock import patch
from swarmhub.board import BoardManager
from swarmhub.controller import Controller, Conflict


class CompletionActionTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(); self.addCleanup(tmp.cleanup)
        self.project = {"authorization":"Local completion fixture only","allowed_harnesses":["codex","claude"],
                        "test_commands":[["test-fixture"]],"merge_commands":[["merge-fixture"]],"merge_enabled":True,
                        "merge_branches":["main"],"max_attempts":1,"max_repairs":0}
        self.c = Controller({"data_dir":tmp.name,"projects":{"demo":self.project}}); self.addCleanup(self.c.store.close)
        self.board = BoardManager(self.c)
        self.c.register_worker({"id":"worker","machine":"local","projects":["demo"],"harnesses":["codex","claude"]},"worker")
        self.head = "a" * 40
        self.plan = {"summary":"Plan","tasks":[{"id":"task","title":"Task","prompt":"Implement","harness":"claude","depends_on":[]}]}

    def finish(self, job, data=None, summary="Finished"):
        self.c.complete("worker",{"job_id":job["id"],"lease_token":job["lease_token"],"result":{
            "ok":True,"summary":summary,"data":{"git":{"base_commit":self.head,"head":self.head},**(data or {})}}})

    def card_at_review(self, action="merge", auto=False, permissions=None):
        self.project["completion_action"] = action
        if action == "deploy":
            self.project.update(auto_deploy=True,deploy_commands=[["deploy-fixture"]],health_url="https://example.invalid/health",health_commit_field="revision")
        body={"description":"Verify completion behavior","autopilot":auto,"lane":"plan","target_branch":"main"}
        if permissions is not None: body["_terminal_permissions"]=permissions
        card=self.board.create_card(body)
        self.finish(self.c.claim("worker")["job"],summary=json.dumps(self.plan))
        if not auto:self.board.move_card(card["id"],{"lane":"implement"})
        self.finish(self.c.claim("worker")["job"])
        if not auto:self.board.move_card(card["id"],{"lane":"test"})
        self.finish(self.c.claim("worker")["job"],{"commands":[{"argv":["test-fixture"],"returncode":0}]})
        if not auto:self.board.move_card(card["id"],{"lane":"review"})
        review=self.c.claim("worker")["job"]
        self.finish(review,summary='{"approved":true,"summary":"Exact source reviewed"}')
        return self.board.card(card["id"])

    def request_done(self, card):
        with patch.object(self.board,"branches",return_value={"available":True,"branches":[{"name":"main","protected":True}]}):
            return self.board.move_card(card["id"],{"lane":"done"})

    def enroll_protected_publisher(self):
        self.project.update(merge_policy="protected_pr",github_repo="owner/repo",merge_worker="worker")
        self.c.register_worker({"id":"worker","machine":"local","projects":["demo"],"harnesses":["codex","claude"],
            "capabilities":["github-pr-merge-v1"],
            "publication_scopes":[{"repo":"owner/repo","branches":["main"],"policy":"protected_pr"}]},"worker")

    def finish_merge(self, card):
        self.request_done(card)
        job=self.c.claim("worker")["job"];self.assertEqual(job["stage"],"merge")
        self.finish(job,{"commands":[{"argv":["merge-fixture"],"returncode":0}],"merge":{"merged":True,"target_branch":"main","head":self.head}})
        return self.board.card(card["id"])

    def test_explicit_verify_completes_without_publication_rights_or_branch_discovery(self):
        self.project.update(merge_policy="never",merge_enabled=False)
        card=self.card_at_review("verify",permissions={"merge":False,"deploy":False})
        self.assertEqual(card["status"],"verified")
        with patch.object(self.board,"branches",side_effect=AssertionError("verify must not call GitHub")):
            done=self.board.move_card(card["id"],{"lane":"done"})
        self.assertEqual(done["lane"],"done"); self.assertEqual(done["completion"]["action"],"verify")
        self.assertEqual(done["completion"]["head"],self.head)
        self.assertFalse(any(job["stage"] in {"merge","deploy"} for job in self.c.store.all("jobs",card["run_id"])))

    def test_auto_verify_finishes_immediately_after_exact_review(self):
        card=self.card_at_review("verify",auto=True)
        self.assertEqual(card["lane"],"done")
        self.assertEqual(card["completion"]["action"],"verify")
        self.assertEqual(self.request_done(card)["id"],card["id"])

    def test_missing_merge_enrollment_never_falls_back_to_verify(self):
        card=self.card_at_review();self.project["merge_enabled"]=False
        state=self.board.card(card["id"])
        self.assertEqual(state["lane"],"review");self.assertIn("not enrolled",state["transition_blocked"]["done"])
        with self.assertRaises(Conflict):self.request_done(card)

    def test_merge_then_revision_bound_deploy_and_health_before_done(self):
        card=self.card_at_review("deploy")
        merged=self.finish_merge(card)
        self.assertEqual(merged["lane"],"review");self.assertEqual(merged["status"],"deploying")
        self.assertEqual(self.request_done(merged)["status"],"deploying")
        job=self.c.claim("worker")["job"];self.assertEqual(job["stage"],"deploy")
        self.assertEqual(job["workspace"]["expected_commit"],self.head)
        self.finish(job,{"commands":[{"argv":["deploy-fixture"],"returncode":0}],"health":{"url":self.project["health_url"],"ok":True,"revision":self.head}})
        done=self.board.card(card["id"]);self.assertEqual(done["lane"],"done")
        self.assertEqual(done["completion"]["action"],"deploy");self.assertTrue(done["completion"]["health"]["ok"])
        self.assertEqual([job["stage"] for job in self.c.store.all("jobs",card["run_id"])], ["plan","implement","test","review","merge","deploy"])

    def test_wrong_deployed_revision_cannot_complete(self):
        card=self.card_at_review("deploy");self.finish_merge(card);job=self.c.claim("worker")["job"]
        self.finish(job,{"commands":[{"argv":["deploy-fixture"],"returncode":0}],"health":{"url":self.project["health_url"],"ok":True,"revision":"b"*40}})
        self.assertNotEqual(self.board.card(card["id"])["lane"],"done")

    def test_unenrolled_or_unauthorized_deploy_is_blocked_before_merging(self):
        card=self.card_at_review("deploy",permissions={"merge":True,"deploy":False})
        self.assertIn("not authorized",self.board.card(card["id"])["transition_blocked"]["done"])
        with self.assertRaises(Conflict):self.request_done(card)
        self.assertIsNone(self.c.claim("worker")["job"])
        self.project.pop("health_commit_field")
        self.assertNotEqual(self.board.card(card["id"])["lane"],"done")

    def test_configuration_changes_cannot_escalate_a_card(self):
        card=self.card_at_review("merge")
        self.project.update(completion_action="deploy",auto_deploy=True,deploy_commands=[["deploy-fixture"]],health_url="https://example.invalid/health",health_commit_field="revision")
        done=self.finish_merge(card)
        self.assertEqual(done["completion_action"],"merge");self.assertEqual(done["completion"]["action"],"merge")
        self.assertFalse(any(job["stage"] == "deploy" for job in self.c.store.all("jobs",card["run_id"])))

    def test_restricting_project_policy_blocks_prior_publish_card(self):
        card=self.card_at_review("merge");self.project["completion_action"]="verify"
        self.assertIn("restricts",self.board.card(card["id"])["transition_blocked"]["done"])
        with self.assertRaises(Conflict):self.request_done(card)

    def test_external_plan_lane_and_harness_survive_atomic_submission(self):
        body={"description":"External plan","external_plan":self.plan,"base_commit":self.head,"idempotency_key":"external-card"}
        card=self.board.create_card(body)
        self.assertEqual(card["lane"],"implement");self.assertEqual(card["status"],"implementing")
        self.assertEqual(self.board.create_card(body)["id"],card["id"])
        self.assertEqual(self.c.claim("worker")["job"]["harness"],"claude")
        manual=self.board.create_card({**body,"description":"Manual external plan","autopilot":False,"lane":"plan","idempotency_key":"external-manual"})
        self.assertEqual(manual["lane"],"plan");self.assertEqual(manual["status"],"planned")

    def test_protected_policy_requires_controller_verifiable_receipt_shape(self):
        card=self.card_at_review("merge");self.enroll_protected_publisher()
        self.request_done(card);job=self.c.claim("worker")["job"]
        self.assertEqual(job["project_config"]["merge_policy"],"protected_pr")
        self.finish(job,{"commands":[{"argv":["merge-fixture"],"returncode":0}],"merge":{
            "merged":True,"target_branch":"main","head":self.head,"pr_number":7}})
        state=self.board.card(card["id"])
        self.assertEqual(state["status"],"blocked");self.assertEqual(state["lane"],"review")
        self.assertIn("GitHub",state["summary"])

    def test_live_protected_receipt_can_complete_the_exact_merge(self):
        card=self.card_at_review("merge");self.enroll_protected_publisher()
        self.request_done(card);job=self.c.claim("worker")["job"]
        self.finish(job,{"commands":[{"argv":["merge-fixture"],"returncode":0}],"merge":{
            "merged":True,"target_branch":"main","head":self.head,"pr_number":7,
            "pr_url":"https://github.com/owner/repo/pull/7","verified_via":"github_api"}})
        self.assertEqual(self.board.card(card["id"])["lane"],"done")

    def test_protected_policy_without_enrolled_publisher_never_issues_a_lease(self):
        card=self.card_at_review("merge");self.project.update(merge_policy="protected_pr",github_repo="owner/repo")
        self.request_done(card)
        self.assertIsNone(self.c.claim("worker")["job"])
        state=self.board.card(card["id"])
        self.assertEqual(state["status"],"blocked")
        self.assertNotEqual(state["lane"],"done")
        self.assertIn("enrollment",state["summary"])

    def test_merge_receipt_with_another_head_never_reaches_done(self):
        card=self.card_at_review("merge");self.request_done(card);job=self.c.claim("worker")["job"]
        self.finish(job,{"commands":[{"argv":["merge-fixture"],"returncode":0}],"merge":{
            "merged":True,"target_branch":"main","head":"b"*40}})
        self.assertEqual(self.board.card(card["id"])["status"],"blocked")
        self.assertNotEqual(self.board.card(card["id"])["lane"],"done")
