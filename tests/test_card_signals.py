"""Live board labels must be tied to the current stage and current worker lease."""
import json
import tempfile
import unittest
from swarmhub.board import BoardManager
from swarmhub.controller import Controller

class CardSignalTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(); self.addCleanup(temp.cleanup)
        self.c = Controller({"data_dir":temp.name,"projects":{"demo":{"authorization":"Signal fixture only","allowed_harnesses":["codex","claude"]}}})
        self.addCleanup(self.c.store.close)
        self.board = BoardManager(self.c)
        self.c.register_worker({"id":"worker","machine":"test","projects":["demo"],"harnesses":["codex","claude"]},"worker")
        self.card = self.board.create_card({"description":"Signal verification","autopilot":False,"lane":"plan"})
    def test_current_stage_waits_for_real_lease_and_action(self):
        queued = self.board.card(self.card['id'])
        self.assertIsNone(queued['current_stage_dispatched_at'])
        self.assertIsNone(queued['current_stage_started_at'])
        self.assertEqual(queued['active_jobs'][0]['status'],'queued')
        job = self.c.claim('worker')['job']
        dispatched = self.board.card(self.card['id'])
        self.assertTrue(dispatched['current_stage_dispatched_at'])
        self.assertIsNone(dispatched['current_stage_started_at'])
        self.c.worker_event('worker',{'job_id':job['id'],'lease_token':job['lease_token'],'kind':'session.started','data':{}})
        started = self.board.card(self.card['id'])
        self.assertTrue(started['current_stage_started_at'])
        self.assertNotIn('lease_token',started['active_jobs'][0])
        self.assertNotIn('prompt',started['active_jobs'][0])
        plan=json.dumps({'summary':'Plan','tasks':[{'id':'task','title':'Task','prompt':'Implement','harness':'codex','depends_on':[]}]})
        self.c.complete('worker',{'job_id':job['id'],'lease_token':job['lease_token'],'result':{'ok':True,'summary':plan,'data':{'git':{'base_commit':'a'*40,'head':'a'*40}}}})
        self.board.move_card(self.card['id'],{'lane':'implement'})
        next_stage = self.board.card(self.card['id'])
        self.assertTrue(next_stage['first_action_at'])
        self.assertIsNone(next_stage['current_stage_started_at'])
        self.assertIsNone(next_stage['current_stage_dispatched_at'])
        self.assertEqual(next_stage['active_jobs'][0]['stage'],'implement')
    def test_stale_attempt_action_does_not_look_like_new_agent_start(self):
        job=self.c.claim('worker')['job']
        self.c.worker_event('worker',{'job_id':job['id'],'lease_token':job['lease_token'],'kind':'session.started','data':{}})
        with self.c.store.transaction():
            stored=self.c.store.get('jobs',job['id']); stored.update(status='queued',worker_id=None); self.c.store.put('jobs',stored)
        queued=self.board.card(self.card['id'])
        self.assertIsNone(queued['current_stage_dispatched_at'])
        self.assertIsNone(queued['current_stage_started_at'])
        second=self.c.claim('worker')['job']
        again=self.board.card(self.card['id'])
        self.assertTrue(again['current_stage_dispatched_at'])
        self.assertIsNone(again['current_stage_started_at'])
