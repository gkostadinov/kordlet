"""Integrate only the verified delta into an advanced branch using real Git."""
import base64
import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.worker import Worker


class LocalWorker(Worker):
    def _request(self, path, body=None):
        if path.endswith('/artifacts'):
            raw = base64.b64decode(body['data'])
            item = {'id': 'artifact-' + body['job_id'], 'job_id': body['job_id'], 'run_id': self.current['run_id'],
                    'project': 'demo', 'sha256': hashlib.sha256(raw).hexdigest(), 'suffix': '.bundle',
                    'kind': 'git_bundle', 'data': body['data']}
            self.artifacts[item['id']] = item
            return item
        return self.artifacts[path.rsplit('/', 1)[-1]]


class PublicationIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve(); self.repo = self.root / 'original'; self.repo.mkdir()
        for args in (('init', '-b', 'main'), ('config', 'user.name', 'Integration fixture'),
                     ('config', 'user.email', 'fixture@example.invalid')): self.git(self.repo, *args)
        (self.repo / 'feature.txt').write_text('original\n')
        self.git(self.repo, 'add', '.'); self.git(self.repo, 'commit', '-m', 'Original base')
        self.base = self.git(self.repo, 'rev-parse', 'HEAD')
        key = self.root / 'worker.key'; key.write_text('private-integration-fixture-key-123456789'); key.chmod(0o600)
        self.worker = LocalWorker({'id': 'worker', 'machine': 'fixture', 'state_dir': str(self.root / 'state'),
            'token_file': str(key), 'controller': 'http://127.0.0.1:1', 'harnesses': {'codex': {'binary': sys.executable}},
            'projects': {'demo': {'root': str(self.repo)}}})
        self.worker.artifacts = {}
        job = self.job('job-parent', 'run-parent', self.base)
        def implement(*args):
            (args[3] / 'feature.txt').write_text('verified change\n')
            return {'ok': True, 'summary': 'Verified fixture source', 'data': {}}
        with patch('swarmhub.worker.run_harness', side_effect=implement):
            result = self.execute(job)
        self.assertTrue(result['ok'], result)
        self.parent = result['data']['git']
        original = self.worker.artifacts[self.parent['bundle']['id']]
        self.input = {**original, 'id': 'artifact-integration', 'run_id': 'run-child', 'job_id': 'job-seed'}
        self.worker.artifacts[self.input['id']] = self.input
        (self.repo / 'newer-release-work.txt').write_text('preserve this newer change\n')
        self.git(self.repo, 'add', '.'); self.git(self.repo, 'commit', '-m', 'Release moved forward')
        self.target = self.git(self.repo, 'rev-parse', 'HEAD')

    @staticmethod
    def git(root, *args):
        return subprocess.run(['git', '-C', str(root), *args], check=True, capture_output=True, text=True).stdout.strip()

    def job(self, job_id, run_id, base):
        return {'id': job_id, 'run_id': run_id, 'project': 'demo', 'stage': 'implement', 'attempt': 1,
                'harness': 'codex', 'prompt': 'Only integrate the requested fixture change',
                'lease_token': 'private-local-integration-lease-123456789',
                'workspace': {'base_commit': base, 'bundles': []}, 'project_config': {}}

    def integration_job(self):
        job = self.job('job-child', 'run-child', self.target)
        job['workspace']['integration'] = {'base_commit': self.base, 'head': self.parent['head'],
            'bundle': {**self.parent['bundle'], 'id': self.input['id']}}
        return job

    def execute(self, job):
        self.worker.current = job
        return self.worker.execute(job)

    def test_advanced_destination_keeps_newer_work_and_only_verified_delta(self):
        inspected = []
        def inspect(*args):
            cwd = args[3]; inspected.append(cwd)
            self.assertEqual((cwd / 'feature.txt').read_text(), 'verified change\n')
            self.assertEqual((cwd / 'newer-release-work.txt').read_text(), 'preserve this newer change\n')
            self.assertEqual(self.git(cwd, 'rev-parse', 'HEAD'), self.target)
            return {'ok': True, 'summary': 'Exact delta integrated onto current target', 'data': {}}
        with patch('swarmhub.worker.run_harness', side_effect=inspect): result = self.execute(self.integration_job())
        self.assertTrue(result['ok'], result)
        self.assertEqual(result['data']['git']['base_commit'], self.target)
        self.assertEqual(self.git(inspected[0], 'rev-parse', 'HEAD^'), self.target)
        old_history = subprocess.run(['git', '-C', str(inspected[0]), 'merge-base', '--is-ancestor',
            self.parent['head'], result['data']['git']['head']], capture_output=True)
        self.assertEqual(old_history.returncode, 1, 'Old branch history must not be merged into the destination')
        self.assertEqual(self.git(self.repo, 'status', '--porcelain'), '')
        self.assertEqual(self.git(self.repo, 'rev-parse', 'HEAD'), self.target)
        self.assertEqual((self.repo / 'feature.txt').read_text(), 'original\n')

    def test_tampered_or_cross_run_integration_never_invokes_model(self):
        for change in ({'data': base64.b64encode(b'tampered').decode()}, {'run_id': 'run-other'}):
            with self.subTest(change=change):
                self.worker.artifacts[self.input['id']] = {**self.input, **change}
                job = self.integration_job(); job['id'] += '-' + str(len(change.get('data', 'other')))
                with patch('swarmhub.worker.run_harness') as harness: result = self.execute(job)
                harness.assert_not_called()
                self.assertFalse(result['ok'])
                self.assertEqual(result['data']['failure']['category'], 'integrity')


if __name__ == '__main__': unittest.main()
