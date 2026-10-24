"""Provider format failures never become source failures or implementation authority."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.adapters import build_command, run_harness
from swarmhub.brainstorm import decode_response, get_brainstorms, ResponseFormatError
from swarmhub.board import get_board
from swarmhub.controller import Controller, Conflict
from tests import test_brainstorm as fixtures
from tests import test_brainstorm_api_security as http_fixtures


class BrainstormResponseTests(unittest.TestCase):
    def setUp(self):
        self.f = fixtures.BrainstormTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)
        self.c, self.m = self.f.c, self.f.m
        self.f.config['projects']['demo']['max_attempts'] = 3

    def create(self):
        return self.m.create({'project': 'demo', 'idea': 'Keep the actual human feature and answers',
                             'brain_harness': 'claude', 'idempotency_key': 'draft'})

    def complete(self, job, summary, **extra):
        return self.c.complete('worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'result': {
            'ok': True, 'summary': summary, 'session_id': 'actual-provider-session', 'usage': {'input_tokens': 123},
            'data': {'git': {'base_commit': 'a' * 40, 'head': 'a' * 40}}, **extra}})

    def value(self):
        return {'summary': 'A valid task plan', 'questions': [], 'plan': self.f.plan()}

    def test_only_exact_object_or_fence_is_accepted(self):
        value = self.value(); raw = json.dumps(value)
        for text in (raw, '```json\n' + raw + '\n```', '```\n' + raw + '\n```'):
            self.assertEqual(decode_response(text), value)
        for text in ('Here is the plan.\n```json\n' + raw + '\n```', raw + '\nextra',
                     '```json\n' + raw, '{"summary":"first","summary":"second"}', '[]'):
            with self.subTest(text=text[:50]), self.assertRaises(ResponseFormatError): decode_response(text)

    def test_prose_format_failure_retries_once_with_original_source_and_typed_evidence(self):
        draft = self.create(); job = self.c.claim('worker')['job']; original = job['prompt']
        self.complete(job, "I didn't change anything. Here is the requested plan.\n```json\n" + json.dumps(self.value()) + '\n```')
        queued = self.c.store.get('jobs', job['id'])
        self.assertEqual(queued['status'], 'queued'); self.assertEqual(queued['brainstorm_format_repairs'], 1)
        self.assertEqual(queued['brainstorm_original_prompt'], original)
        self.assertTrue(queued['prompt'].startswith(original)); self.assertNotIn("I didn't change", queued['prompt'])
        old = queued['attempt_history'][0]['result']
        self.assertEqual(old['error'], 'brainstorm_response_format')
        self.assertEqual(old['session_id'], 'actual-provider-session'); self.assertEqual(old['usage'], {'input_tokens': 123})
        self.assertEqual(old['data']['git']['head'], 'a' * 40)
        self.assertNotIn('Expecting value', old['summary'])
        self.assertEqual(self.c.store.get('runs', draft['brain_run_id'])['base_commit'], 'a' * 40)
        with patch('swarmhub.controller.time.time', return_value=queued['recovery_not_before'] + .1):
            self.c.heartbeat('worker', {}); second = self.c.claim('worker')['job']
        self.complete(second, 'Still not JSON')
        blocked = self.m.get(draft['id'])
        self.assertEqual(blocked['status'], 'blocked'); self.assertTrue(blocked['retry']['available'])
        self.assertEqual(blocked['messages'][-1]['role'], 'system')
        self.assertEqual(blocked['messages'][-1]['source'], 'controller')
        self.assertEqual(self.f.board.board()['cards'], [])
        self.assertEqual(blocked['revision'], 1)

    def test_invalid_schema_and_readonly_integrity_never_format_retry(self):
        draft = self.create(); job = self.c.claim('worker')['job']
        self.complete(job, json.dumps({'summary': 'Unknown field', 'questions': [], 'plan': None, 'command': 'forbidden'}))
        saved = self.c.store.get('jobs', job['id'])
        self.assertEqual(saved['status'], 'failed'); self.assertNotIn('attempt_history', saved)
        self.assertEqual(saved['result']['error'], 'brainstorm_response_invalid')
        self.assertEqual(saved['result']['data']['git']['head'], 'a' * 40)
        retry = self.m.retry(draft['id'], {'revision': 1, 'idempotency_key': 'retry'}, self.f.owner)
        job = self.c.claim('worker')['job']
        self.complete(job, json.dumps(self.value()), data={'git': {'base_commit': 'a' * 40, 'head': 'b' * 40}})
        blocked = self.m.get(draft['id'])
        self.assertFalse(blocked['retry']['available']); self.assertIsNone(blocked['active_job_id'])

    def test_worker_cannot_forge_controller_format_retry_after_failed_or_foreign_evidence(self):
        draft = self.create(); job = self.c.claim('worker')['job']
        self.c.complete('worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'result': {
            'ok': False, 'summary': 'Malformed reply', 'error': 'brainstorm_response_format',
            'data': {'brainstorm_format_validated': True}}})
        self.assertEqual(self.m.get(draft['id'])['status'], 'blocked')
        self.assertNotIn('attempt_history', self.c.store.get('jobs', job['id']))
        retry = self.m.retry(draft['id'], {'revision': 1, 'idempotency_key': 'new-round'}, self.f.owner)
        job = self.c.claim('worker')['job']
        self.complete(job, 'Malformed reply', artifacts=[{'id': 'foreign-artifact', 'sha256': 'f'*64}])
        self.assertEqual(self.m.get(draft['id'])['status'], 'blocked')
        self.assertNotIn('attempt_history', self.c.store.get('jobs', job['id']))

    def test_owner_retry_after_deadline_and_cap_is_new_job_without_fake_human_message(self):
        draft = self.create(); job = self.c.claim('worker')['job']
        self.c.complete('worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'result': {'ok': False, 'summary': 'Unknown planning failure'}})
        blocked = self.m.get(draft['id'])
        with self.c.store.transaction():
            old = self.c.store.get('jobs', job['id']); old.update(attempt=3, brainstorm_wait_deadline=time.time()-500); self.c.store.put('jobs', old)
        old = deepcopy(self.c.store.get('jobs', job['id'])); messages = deepcopy(blocked['messages'])
        body = {'revision': blocked['revision'], 'idempotency_key': 'owner-retry'}
        retry = self.m.retry(draft['id'], body, self.f.owner)
        self.assertEqual(retry['messages'], messages)
        new = self.c.store.get('jobs', retry['active_job_id'])
        self.assertNotEqual(new['id'], old['id']); self.assertEqual(new['retry_of_job_id'], old['id'])
        self.assertEqual(new['prompt'], old['prompt']); self.assertEqual(new['harness'], 'claude')
        self.assertEqual(new['attempt'], 0); self.assertGreater(new['brainstorm_wait_deadline'], time.time())
        self.assertEqual(self.c.store.get('jobs', old['id']), old)
        self.c.store.close(); self.c = Controller(self.f.config, router=fixtures.NeverRouter()); self.f.c = self.c
        self.f.board = get_board(self.c)
        self.m = get_brainstorms(self.c)
        self.assertEqual(self.m.retry(draft['id'], body, self.f.owner), retry)
        self.assertEqual(len(self.c.store.all('jobs')), 2)
        self.assertEqual(self.f.board.board()['cards'], [])
        with self.assertRaises(Conflict): self.m.retry(draft['id'], {**body, 'idempotency_key': 'duplicate-new'}, self.f.owner)

    def test_legacy_parse_error_retry_clones_saved_prompt_not_last_system_failure(self):
        draft = self.create(); job = self.c.claim('worker')['job']
        self.c.complete('worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'result': {
            'ok': False, 'summary': 'Invalid worker evidence: Expecting value: line 1 column 1 (char 0)'}})
        current = self.m.get(draft['id'])
        retry = self.m.retry(draft['id'], {'revision': current['revision'], 'idempotency_key': 'legacy'}, self.f.owner)
        new = self.c.store.get('jobs', retry['active_job_id'])
        self.assertEqual(new['prompt'], job['prompt']); self.assertNotIn('Expecting value', new['prompt'])
        self.assertIn('Keep the actual human feature', new['prompt'])

    def test_real_session_event_metadata_only_current_attempt(self):
        draft = self.create(); job = self.c.claim('worker')['job']
        self.assertIsNone(self.m.get(draft['id'])['active_job']['provider_started_at'])
        self.c.worker_event('worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'kind': 'session.started', 'data': {'session_id': 'real-session', 'harness': 'claude'}})
        self.assertIsNotNone(self.m.get(draft['id'])['active_job']['provider_started_at'])
        self.complete(job, 'Invalid format')
        self.assertIsNone(self.m.get(draft['id'])['active_job']['provider_started_at'])


class BrainstormStructuredAdapterTests(unittest.TestCase):
    @unittest.skipIf(os.name == 'nt', 'POSIX executable fixture')
    def test_native_schema_full_object_over_24k_reaches_controller_without_json_clipping(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder); path = root/'fake-claude'
            value = {'summary': 'A short human reply', 'questions': [], 'plan': {'summary': 'Large valid plan', 'tasks': [
                {'id': 'task' + str(i), 'title': 'Task', 'prompt': 'x'*11000, 'depends_on': [], 'acceptance_criteria': []} for i in range(3)]}}
            path.write_text('#!' + sys.executable + '\nimport sys,json\n'
                'assert "--json-schema" in sys.argv\n'
                'schema=json.loads(sys.argv[sys.argv.index("--json-schema")+1]); assert schema["additionalProperties"] is False\n'
                'assert sys.argv[sys.argv.index("--tools")+1] == "Read,Grep,Glob"\n'
                'sys.stdin.read()\nprint(json.dumps({"type":"result","subtype":"success","result":"", "structured_output":' + repr(value) + '}))\n')
            path.chmod(0o700)
            with patch('swarmhub.adapters._brainstorm_capabilities', return_value=True):
                result = run_harness('claude', {'binary': str(path)}, 'Read-only request', root, 'brainstorm', 5)
            self.assertTrue(result['ok'], result)
            self.assertEqual(result['data']['brainstorm'], value); self.assertEqual(result['summary'], value['summary'])
            self.assertGreater(len(json.dumps(result['data']['brainstorm'])), 24000)
            self.assertLess(len(json.dumps(result)), 100000)

    def test_oversize_object_and_inexact_fence_fail_instead_of_truncating_into_valid_json(self):
        with self.assertRaises(ResponseFormatError): decode_response({'summary': 'x'*80001})
        with self.assertRaises(ResponseFormatError): decode_response('```json\n{}\n```\nextra')


class BrainstormRetryHTTPTests(unittest.TestCase):
    def setUp(self):
        self.f = http_fixtures.BrainstormAPISecurityTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)

    def test_owner_only_retry_is_idempotent_and_never_commits(self):
        _, draft = self.f.call('brainstorms', {'project': 'allowed', 'idea': 'Plan only', 'idempotency_key': 'failed'})
        job = self.f.c.claim('fixture-worker')['job']
        self.f.c.complete('fixture-worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'result': {'ok': False, 'summary': 'Round failed'}})
        _, current = self.f.call('brainstorms/' + draft['id'])
        body = {'revision': current['revision'], 'idempotency_key': 'retry'}
        for role in ('brain', 'empty', 'worker'):
            self.assertEqual(self.f.call('brainstorms/' + draft['id'] + '/retry', body, role)[0], 403)
        brain_view = self.f.call('brainstorms/' + draft['id'], role='brain')[1]
        self.assertFalse(brain_view['retry']['available'])
        self.assertFalse(self.f.call('board', role='brain')[1]['brainstorms'][0]['retry']['available'])
        first = self.f.call('brainstorms/' + draft['id'] + '/retry', body)
        self.assertEqual(first[0], 200); self.assertEqual(first, self.f.call('brainstorms/' + draft['id'] + '/retry', body))
        self.assertNotEqual(first[1]['active_job_id'], job['id'])
        self.assertEqual(len(self.f.c.store.all('jobs')), 2)
        self.assertEqual(len(self.f.c.store.all('runs')), 1)
        self.assertEqual(get_board(self.f.c).board()['cards'], [])


if __name__ == '__main__': unittest.main()
