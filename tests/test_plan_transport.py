"""Large native plans survive transport without weakening source or DAG admission."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

from swarmhub.adapters import build_command, run_harness
from swarmhub.config import redact
from swarmhub.controller import Controller, structured, validate_plan
from tests import test_controller_recovery as fixtures


class PlanTransportTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def plan(self):
        return {'summary': 'An implementation plan', 'tasks': [
            {'id': 'task' + str(i), 'title': 'Bounded task ' + str(i), 'prompt': 'Relevant feature detail. ' * 450,
             'harness': 'claude' if i % 2 else 'codex', 'depends_on': ['task'+str(i-1)] if i else []}
            for i in range(3)]}

    def fake(self, value, harness='claude', structured_output=True, suffix=''):
        target = self.root / ('fake-' + harness)
        if harness == 'claude':
            event = {'type': 'result', 'subtype': 'success', 'session_id': 'provider-plan-session',
                     'usage': {'input_tokens': 123}, 'result': '' if structured_output else '```json\n'+json.dumps(value)+'\n```'+suffix}
            if structured_output: event['structured_output'] = value
            code = 'assert "--json-schema" in sys.argv\nassert sys.argv[sys.argv.index("--tools")+1] == "Read,Grep,Glob"\nprint(' + repr(json.dumps(event)) + ')\n'
        else:
            code = 'print(' + repr(json.dumps({'type': 'thread.started', 'thread_id': 'provider-plan-session'})) + ')\n' + \
                'print(' + repr(json.dumps({'type': 'item.completed', 'item': {'type': 'agent_message', 'text': json.dumps(value)}})) + ')\n' + \
                'print(' + repr(json.dumps({'type': 'turn.completed', 'usage': {'input_tokens': 123}})) + ')\n'
        target.write_text('#!' + sys.executable + '\nimport json,sys\nsys.stdin.read()\n' + code)
        target.chmod(0o700)
        return {'binary': str(target)}

    def test_claude_native_plan_schema_preserves_readonly_permission_and_scope_requirements(self):
        argv = build_command('claude', {'binary': sys.executable, 'permission_mode': 'bypass_permissions'}, self.root, 'plan')
        self.assertEqual(argv[argv.index('--permission-mode')+1], 'plan')
        schema = json.loads(argv[argv.index('--json-schema')+1])
        self.assertFalse(schema['additionalProperties'])
        self.assertEqual(schema['properties']['tasks']['maxItems'], 12)
        task = schema['properties']['tasks']['items']
        self.assertEqual(task['properties']['harness']['enum'], ['codex', 'claude'])
        self.assertEqual(set(task['properties']['requirements']['properties']), {'worker_id','machines','capabilities'})

    @unittest.skipIf(os.name == 'nt', 'Executable subprocess fixture requires POSIX shebang')
    def test_native_claude_and_codex_plans_over_24k_arrive_as_full_objects_not_summary_json(self):
        value = self.plan(); self.assertGreater(len(json.dumps(value)), 24000)
        for harness in ('claude', 'codex'):
            result = run_harness(harness, self.fake(value,harness), 'Plan the authorized feature', self.root, 'plan', 5)
            with self.subTest(harness=harness):
                self.assertTrue(result['ok'], result)
                received = structured(redact(result))
                self.assertEqual(received['tasks'], value['tasks'])
                validate_plan(received, ['codex','claude'])
                self.assertEqual(result['summary'], value['summary'])
                self.assertEqual(result['session_id'], 'provider-plan-session')
                self.assertEqual(result['usage'], {'input_tokens':123})
                self.assertLess(len(json.dumps(result)), 100000)

    @unittest.skipIf(os.name == 'nt', 'Executable subprocess fixture requires POSIX shebang')
    def test_exact_large_fence_compatibility_and_prose_outro_is_never_salvaged(self):
        value = self.plan()
        result = run_harness('claude', self.fake(value,structured_output=False), 'Plan', self.root, 'plan', 5)
        self.assertEqual(structured(redact(result))['tasks'], value['tasks'])
        result = run_harness('claude', self.fake(value,structured_output=False,suffix='\nAdditional commentary outside JSON.'), 'Plan', self.root, 'plan', 5)
        self.assertNotIn('tasks', result['data'])
        self.assertNotIn('Additional commentary', result['summary'])
        with self.assertRaises(ValueError): structured(result)

    @unittest.skipIf(os.name == 'nt', 'Executable subprocess fixture requires POSIX shebang')
    def test_oversized_plan_cannot_be_clipped_into_an_accepted_document(self):
        value = self.plan(); value['tasks'][0]['prompt'] = 'x'*81000
        result = run_harness('claude', self.fake(value), 'Plan', self.root, 'plan', 5)
        self.assertNotIn('tasks', result['data'])
        with self.assertRaises(ValueError): structured(result)


class PlanRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.f = fixtures.ControllerRecoveryTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)
        self.c = self.f.c

    def submit(self):
        return self.c.submit({'project':'demo','idea':'A bounded requested feature','idempotency_key':'plan'})

    def fail(self, job, head='a'*40, git=True):
        result = {'ok': True, 'summary': 'This is not a task DAG', 'session_id':'plan-session', 'usage': {'input_tokens':2},
                  'data': {'git': {'base_commit':'a'*40,'head':head}} if git else {}}
        return self.c.complete('a', {'job_id':job['id'],'lease_token':job['lease_token'],'result':result})

    def test_invalid_first_plan_pins_unchanged_attested_base_and_replans_once_across_restart(self):
        run = self.submit(); job = self.c.claim('a')['job']; self.fail(job)
        old = deepcopy(self.c.store.get('jobs',job['id']))
        current = self.c.get_run(run['id'])
        self.assertEqual(current['base_commit'], 'a'*40)
        self.assertEqual(current['recovery']['reason_code'], 'bounded_replan')
        self.assertEqual(old['result']['session_id'],'plan-session')
        self.assertEqual(old['result']['usage'], {'input_tokens':2})
        replans = [j for j in self.c.store.all('jobs',run['id']) if j.get('recovery_action')=='replan']
        self.assertEqual(len(replans),1)
        self.assertEqual(self.c._workspace(replans[0],self.c.store.get('runs',run['id']))['base_commit'],'a'*40)
        self.assertFalse(any(j['stage']=='implement' for j in self.c.store.all('jobs',run['id'])))
        self.c.store.close(); self.c=Controller(self.f.config,router=fixtures.FirstRouter()); self.f.c=self.c
        self.c.tick(); self.c.tick()
        self.assertEqual(self.c.store.get('jobs',old['id']),old)
        self.assertEqual(len([j for j in self.c.store.all('jobs',run['id']) if j.get('recovery_action')=='replan']),1)
        retry=self.c.claim('a')['job']
        self.c.complete('a', {'job_id':retry['id'],'lease_token':retry['lease_token'],'result':{
            'ok':True,'summary':'A short plan', 'data':{'summary':'A short plan','tasks':[{'id':'feature','title':'Feature',
            'prompt':'Implement requested behavior','harness':'codex','depends_on':[]}], 'git':{'base_commit':'a'*40,'head':'a'*40}}}})
        self.assertEqual(len([j for j in self.c.store.all('jobs',run['id']) if j['stage']=='implement']),1)

    def test_changed_source_or_missing_git_never_becomes_a_replan_base(self):
        for head,git in [('b'*40,True),('a'*40,False)]:
            run=self.c.submit({'project':'demo','idea':'Separate source case','idempotency_key':'source-'+str(git)})
            job=self.c.claim('a')['job'];self.fail(job,head,git)
            saved=self.c.get_run(run['id'])
            self.assertIsNone(saved.get('base_commit'))
            # It stops or is rechecked from a fresh checkout, never replanned from the changed source.
            self.assertNotEqual(saved['recovery']['reason_code'], 'bounded_replan')
            self.assertFalse(any(j.get('recovery_action')=='replan' for j in self.c.store.all('jobs',run['id'])))

    def test_typed_large_data_plan_is_admitted_but_cycle_and_disallowed_harness_remain_blocked(self):
        run=self.submit();job=self.c.claim('a')['job']
        value={'summary':'Large plan','tasks':[{'id':'first','title':'First','prompt':'x'*11000,'harness':'codex','depends_on':[]},
                                           {'id':'second','title':'Second','prompt':'y'*11000,'harness':'claude','depends_on':['first']}]}
        self.c.complete('a',{'job_id':job['id'],'lease_token':job['lease_token'],'result':{'ok':True,'summary':'Large plan',
            'data':{**value,'git':{'base_commit':'a'*40,'head':'a'*40}}}})
        saved=self.c.get_run(run['id']);self.assertEqual(len(saved['plan']['tasks']),2)
        self.assertEqual(saved['plan']['tasks'][1]['prompt'],'y'*11000)
        for tasks in ([{'id':'bad','title':'Bad','prompt':'Unsafe cycle','harness':'codex','depends_on':['bad']}],
                      [{'id':'bad','title':'Bad','prompt':'Disallowed agent','harness':'other','depends_on':[]}]):
            with self.assertRaises(ValueError):validate_plan({'tasks':tasks},['codex','claude'])


if __name__=='__main__':unittest.main()
