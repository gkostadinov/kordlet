import base64
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
import urllib.error

from swarmhub.review_evidence import recorded_context, download_review_inputs, ReviewEvidenceError


class ReviewEvidenceTests(unittest.TestCase):
    def test_new_receipts_survive_old_verbose_results_and_metadata_is_canonical(self):
        jobs = [{"id": 'job-' + str(i), 'stage': 'implement', 'status': 'succeeded', 'result': {'summary': 'old ' * 3000}} for i in range(30)]
        jobs.append({'id': 'test-new', 'stage': 'test', 'status': 'succeeded', 'result': {'summary': 'Four checks passed', 'data': {
            'git': {'head': 'b' * 40, 'base_commit': 'a' * 40}, 'commands': [{'argv': ['npm', 'test'], 'returncode': 0}]
        }, 'artifacts': [{'id': 'artifact-one', 'name': '../../forged.png', 'sha256': 'f' * 64}]}})
        meta = {'id': 'artifact-one', 'job_id': 'test-new', 'run_id': 'run-one', 'project': 'demo', 'suffix': '.png',
                'sha256': 'f' * 64, 'name': 'actual.png', 'size': 100}
        result = recorded_context(jobs, lambda _: meta)
        self.assertLessEqual(len(json.dumps(result, ensure_ascii=False)), 24000)
        self.assertEqual(result[-1]['id'], 'test-new')
        self.assertEqual(result[-1]['commands'][0]['returncode'], 0)
        self.assertEqual(result[-1]['artifacts'][0]['name'], 'actual.png')
        self.assertEqual(result[-1]['git']['head'], 'b' * 40)

    def fixture(self, raw=b'\x89PNG\r\n\x1a\nfixture'):
        digest = hashlib.sha256(raw).hexdigest()
        meta = {'id': 'artifact-one', 'name': 'desktop.png', 'sha256': digest, 'suffix': '.png',
                'job_id': 'job-impl', 'run_id': 'run-one', 'project': 'demo'}
        context = {'id': 'job-impl', 'stage': 'implement', 'status': 'succeeded', 'git': {'head': 'b' * 40}, 'artifacts': [meta]}
        job = {'id': 'job-review', 'run_id': 'run-one', 'project': 'demo', 'context': [context]}
        response = {**meta, 'data': base64.b64encode(raw).decode()}
        return job, response

    def test_only_exact_head_evidence_downloads_with_safe_filenames_and_bound_hash(self):
        job, response = self.fixture()
        job['context'].insert(0, {**job['context'][0], 'git': {'head': 'c' * 40}})
        calls = []
        def fetch(path): calls.append(path); return response
        with tempfile.TemporaryDirectory() as d:
            files = download_review_inputs(job, 'b' * 40, Path(d) / 'private', fetch)
            self.assertEqual(len(files), 1)
            self.assertEqual(calls, ['/api/v1/artifacts/artifact-one'])
            self.assertEqual(Path(files[0]['path']).name, 'artifact-one.png')
            self.assertEqual(files[0]['source_head'], 'b' * 40)
            self.assertEqual(hashlib.sha256(Path(files[0]['path']).read_bytes()).hexdigest(), response['sha256'])

    def test_cross_run_project_job_suffix_and_tampering_fail_closed(self):
        for change in ({'run_id': 'run-other'}, {'project': 'other'}, {'job_id': 'other'}, {'suffix': '.json'},
                       {'data': base64.b64encode(b'tampered').decode()}):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as d:
                job, response = self.fixture()
                with self.assertRaises(ValueError):
                    download_review_inputs(job, 'b' * 40, Path(d) / 'evidence', lambda _: {**response, **change})
                self.assertFalse(list(Path(d).rglob('*.png')))

    def test_repeated_named_evidence_uses_the_newer_committed_test_capture(self):
        job, response = self.fixture()
        old = {**job['context'][0], 'artifacts': [{**job['context'][0]['artifacts'][0], 'id': 'artifact-older'}]}
        job['context'].insert(0, old)
        job['context'][-1]['stage'] = 'test'
        calls = []
        def fetch(path): calls.append(path); return response
        with tempfile.TemporaryDirectory() as d:
            files = download_review_inputs(job, 'b' * 40, Path(d) / 'evidence', fetch)
        self.assertEqual(len(files), 1)
        self.assertEqual(calls, ['/api/v1/artifacts/artifact-one'])

    def test_json_is_bounded_validated_and_no_old_or_failed_inputs_are_fetched(self):
        job, response = self.fixture(b'{"fixture":true}')
        job['context'][0]['artifacts'][0]['suffix'] = response['suffix'] = '.json'
        with tempfile.TemporaryDirectory() as d:
            manifest = download_review_inputs(job, 'b' * 40, Path(d) / 'evidence', lambda _: response)
            self.assertEqual(json.loads(Path(manifest[0]['path']).read_text()), {'fixture': True})
        job['context'][0]['status'] = 'failed'
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(download_review_inputs(job, 'b' * 40, Path(d) / 'evidence', lambda _: self.fail('No fetch')), [])

    def test_output_directory_symlink_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            path = Path(d); (path / 'actual').mkdir()
            try: (path / 'link').symlink_to(path / 'actual', target_is_directory=True)
            except OSError: self.skipTest('Symlinks unavailable')
            job, response = self.fixture()
            with self.assertRaises(ValueError): download_review_inputs(job, 'b' * 40, path / 'link', lambda _: response)
            self.assertEqual(list((path / 'actual').iterdir()), [])

    def test_only_temporary_fetch_errors_are_transport_failures(self):
        errors = [(TimeoutError(), 'transport_unavailable'),
                  (urllib.error.URLError('offline'), 'transport_unavailable'),
                  (urllib.error.HTTPError('private', 503, 'busy', {}, None), 'transport_unavailable'),
                  (urllib.error.HTTPError('private', 403, 'denied', {}, None), 'evidence_unverified'),
                  (ValueError('bad json'), 'evidence_unverified')]
        for error, reason in errors:
            with self.subTest(reason=reason, error=type(error).__name__), tempfile.TemporaryDirectory() as d:
                job, _ = self.fixture()
                def fetch(_): raise error
                with self.assertRaises(ReviewEvidenceError) as caught:
                    download_review_inputs(job, 'b' * 40, Path(d) / 'evidence', fetch)
                self.assertEqual(caught.exception.reason, reason)
                self.assertNotIn('private', str(caught.exception))

    def test_invalid_success_response_never_becomes_transport_retry(self):
        for change in ({'data': '!invalid-base64'}, {'data': 42}, {'sha256': 'f' * 64}):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as d:
                job, response = self.fixture()
                with self.assertRaises(ReviewEvidenceError) as caught:
                    download_review_inputs(job, 'b' * 40, Path(d) / 'evidence', lambda _: {**response, **change})
                self.assertEqual(caught.exception.reason, 'evidence_unverified')
