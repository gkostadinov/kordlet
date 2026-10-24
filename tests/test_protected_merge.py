"""A configured merge helper cannot make a queued or wrong-head PR appear Done."""
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch
from swarmhub.github_api import GitHubUnavailable
from swarmhub.worker import Worker, WorkerError


class ProtectedMergeTests(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory();self.addCleanup(tmp.cleanup);self.root=Path(tmp.name)
        self.worker=Worker.__new__(Worker);self.worker._secrets=[]
        self.worker._git=Mock(return_value=Mock(returncode=0));self.worker._evidence_dir=Mock(return_value=self.root)
        self.worker._command_environment=Mock(return_value={})
        self.head='a'*40
        self.local={"merge_commands":[["enrolled-helper"]],"merge_enabled":True,"merge_policy":"protected_pr","merge_branches":["main"],"github_repo":"owner/repo"}
        self.job={"stage":"merge","target_branch":"main","workspace":{"expected_commit":self.head},"project_config":dict(self.local),"limits":{"timeout_s":30}}
        self.receipt={"merged":True,"target_branch":"main","head":self.head,"pr_number":7}
        (self.root/'merge-result.json').write_text(json.dumps(self.receipt))
        self.process=patch('swarmhub.worker.run_process',return_value={"returncode":0,"error":None,"duration_s":.1}).start();self.addCleanup(patch.stopall)

    def run_merge(self):
        return self.worker._command_stage(self.job,self.root,self.local,lambda:False,lambda *_:None)

    def test_protected_merge_requires_live_exact_pr_verification(self):
        verified={**self.receipt,"pr_url":"https://github.com/owner/repo/pull/7"}
        with patch('swarmhub.worker.GitHubAPI') as api:
            api.return_value.merged_pull_request.return_value=verified
            result=self.run_merge()
            api.return_value.merged_pull_request.assert_called_once_with(7,'main',self.head)
        self.assertTrue(result['ok']);self.assertEqual(result['data']['merge']['verified_via'],'github_api')

    def test_pending_wrong_head_wrong_target_or_unavailable_pr_is_not_success(self):
        for reason in ['not merged','wrong head','wrong branch','unavailable']:
            with self.subTest(reason=reason),patch('swarmhub.worker.GitHubAPI') as api:
                api.return_value.merged_pull_request.side_effect=GitHubUnavailable(reason)
                with self.assertRaises(GitHubUnavailable):self.run_merge()

    def test_missing_pr_number_is_not_a_protected_merge_receipt(self):
        (self.root/'merge-result.json').write_text(json.dumps({k:v for k,v in self.receipt.items() if k!='pr_number'}))
        with self.assertRaises(ValueError):self.run_merge()

    def test_policy_mismatch_and_never_policy_stop_before_commands(self):
        for values in ({'merge_policy':'never'},{'merge_policy':None},{'github_repo':'other/repo'}):
            with self.subTest(values=values):
                self.job['project_config']={**self.local,**values}
                with self.assertRaises(WorkerError):self.run_merge()
        self.process.assert_not_called()

    def test_deploy_health_enrollment_is_checked_before_side_effects(self):
        local={"deploy_commands":[["deploy-helper"]],"auto_deploy":True,"health_url":"https://example.invalid/health","health_commit_field":"revision"}
        job={"stage":"deploy","project_config":dict(local),"limits":{"timeout_s":30}}
        cases=[{"health_url":"https://other.invalid/health"},{"health_commit_field":None},{"health_commit_field":"other"}]
        for changes in cases:
            with self.subTest(changes=changes):
                job["project_config"]={**local,**changes}
                with self.assertRaises(WorkerError):
                    self.worker._command_stage(job,self.root,local,lambda:False,lambda *_:None)
        self.process.assert_not_called()
