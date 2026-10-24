"""Approved task groups retain one read-only conversation and exact provenance."""
from copy import deepcopy
import unittest
from unittest.mock import patch

import test_brainstorm as fixtures
from swarmhub.controller import Conflict
from swarmhub.task_management import get_tasks


class GroupFollowupTests(unittest.TestCase):
    def setUp(self):
        self.f = fixtures.BrainstormTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)
        self.c, self.m, self.board = self.f.c, self.f.m, self.f.board
        ready = self.f.ready()
        self.d = self.m.commit(ready['id'], {'revision': ready['revision'], 'idempotency_key': 'approve'}, self.f.owner)['draft']
        self.plan = deepcopy(self.d['plan']); self.cards = deepcopy(self.d['created_cards'])

    def ask(self, text='status', key='ask', **extra):
        return self.m.message(self.d['id'], {'text': text, 'revision': self.d['revision'], 'idempotency_key': key, **extra})

    def test_committed_status_is_immediate_truth_without_new_work_and_replay_is_exact(self):
        before = len(self.c.store.all('jobs'))
        response = self.ask()
        self.assertEqual(response['status'], 'committed')
        self.assertEqual(response['plan'], self.plan); self.assertEqual(response['created_cards'], self.cards)
        self.assertEqual(len(response['created_tasks']), 2)
        self.assertIn('0 of 2 tasks completed', response['messages'][-1]['text'])
        self.assertEqual(response['messages'][-1]['source'], 'controller_evidence')
        self.assertEqual(len(self.c.store.all('jobs')), before)
        self.assertEqual(self.ask(), response)
        with self.assertRaises(Conflict): self.ask('Different question')
        self.assertFalse(response['can_commit'])

    def test_plan_answers_and_commit_stay_immutable(self):
        with self.assertRaises(ValueError): self.ask(answers={'first': 'change approved answer'})
        with self.assertRaises(Conflict): self.m.update(self.d['id'], {'revision': self.d['revision'], 'plan': self.plan, 'idempotency_key': 'edit'})
        with self.assertRaises(Conflict): self.m.commit(self.d['id'], {'revision': self.d['revision'], 'idempotency_key': 'again'}, self.f.owner)

    def test_unavailable_worker_answers_from_records_without_checkout_or_new_tasks(self):
        response = self.ask('Why is the next task waiting?')
        self.assertEqual(response['status'], 'committed')
        self.assertFalse(response.get('active_job_id'))
        self.assertEqual(response['messages'][-1]['source'], 'controller_evidence')
        jobs = self.c.store.all('jobs', self.d['brain_run_id'])
        self.assertEqual(jobs[-1]['stage'], 'answer'); self.assertTrue(jobs[-1]['evidence_only'])
        self.assertNotIn('source_context', jobs[-1])
        self.assertEqual(len(self.board.board()['cards']), 2)

    def test_scoped_foreign_or_missing_card_never_enters_parent_context(self):
        raw = self.board._raw(self.cards[0]); raw['origin']['draft_id'] = 'different-draft'; self.board._put(raw)
        response = self.ask()
        self.assertEqual(response['created_tasks'][0]['status'], 'unavailable')
        self.assertNotIn(raw['title'], response['messages'][-1]['text'])

    def test_deleted_child_stays_deleted_in_group_and_status_never_resurrects_it(self):
        get_tasks(self.c).delete(self.cards[0], {'idempotency_key': 'trash'})
        response = self.ask()
        self.assertTrue(response['created_tasks'][0]['deleted_at'])
        self.assertIn('Deleted', response['messages'][-1]['text'])
        self.assertEqual(len(self.board.board()['cards']), 1)

    def test_foreign_execution_binding_cannot_leak_other_project_results(self):
        import json
        bindings = [('private', self.cards[0]), (self.d['project'], 'wrong-card')]
        for index, (project, card_id) in enumerate(bindings):
            with self.subTest(project=project, card_id=card_id):
                self.c.store.put('runs', {'id': 'foreign-run', 'project': project, 'status': 'failed', 'card_id': card_id,
                    'summary': 'FOREIGN_PRIVATE_SUMMARY', 'recovery': {'summary': 'FOREIGN_PRIVATE_RECOVERY'}})
                raw = self.board._raw(self.cards[0]); raw['run_id'] = 'foreign-run'; self.board._put(raw)
                current = self.m.get(self.d['id'])
                self.assertEqual(current['created_tasks'][0]['status'], 'unavailable')
                self.assertNotIn('FOREIGN_PRIVATE', json.dumps(current))
                response = self.m.message(self.d['id'], {'text': 'status', 'revision': current['revision'],
                    'idempotency_key': 'foreign-binding-' + str(index)})
                self.assertEqual(response['created_tasks'][0]['status'], 'unavailable')
                self.assertNotIn('FOREIGN_PRIVATE', json.dumps(response))

    def test_parent_execution_identity_must_match_before_answer_dispatch(self):
        original = self.c.store.get('runs', self.d['brain_run_id'])
        for field, value in [('project', 'private'), ('kind', 'other'), ('brainstorm_id', 'other-draft')]:
            damaged = deepcopy(original); damaged[field] = value; self.c.store.put('runs', damaged)
            self.assertFalse(self.m.get(self.d['id'])['committed_followup']['available'])
            with self.assertRaises(Conflict): self.ask('What happened?', key='identity-' + field)
        self.c.store.put('runs', original)
        self.assertEqual(len(self.c.store.all('jobs')), 1)

    def test_answer_failure_cannot_fail_or_reopen_the_approved_plan(self):
        self.c.config['evidence_answer_workers'] = ['worker']
        worker = self.c.store.get('workers', 'worker'); worker.update(evidence_harnesses=['codex'], evidence_answers=True)
        self.c.store.put('workers', worker)
        before = self.c.store.get('runs', self.d['brain_run_id'])['status']
        response = self.ask('Explain the next task')
        job = self.c.claim('worker')['job']
        self.c.complete('worker', {'job_id': job['id'], 'lease_token': job['lease_token'], 'result': {
            'ok': True, 'summary': 'Forged checkout receipt', 'data': {'git': {'base_commit': 'a' * 40, 'head': 'a' * 40}}}})
        done = self.m.get(self.d['id'])
        self.assertEqual(done['status'], 'committed'); self.assertEqual(done['plan'], self.plan)
        self.assertFalse(done.get('active_job_id')); self.assertEqual(done['messages'][-1]['role'], 'system')
        self.assertEqual(self.c.store.get('runs', self.d['brain_run_id'])['status'], before)
        self.assertEqual(len(self.board.board()['cards']), 2)

    def test_agent_answer_is_context_only_and_cannot_replace_approved_plan(self):
        self.c.config['evidence_answer_workers'] = ['worker']
        worker = self.c.store.get('workers', 'worker')
        worker.update(evidence_harnesses=['codex'], evidence_answers=True)
        self.c.store.put('workers', worker)
        response = self.ask('Explain which task is waiting and why')
        job = self.c.store.get('jobs', response['active_job_id'])
        self.assertTrue(job['evidence_only']); self.assertTrue(job['evidence_context_sha256'])
        self.assertNotIn('source_context', job)
        self.assertIn('No repository checkout', job['prompt']); self.assertIn(self.cards[0], job['prompt'])
        self.assertFalse(response['committed_followup']['available'])
        with self.assertRaises(Conflict):
            self.m.message(self.d['id'], {'text': 'Duplicate', 'revision': response['revision'], 'idempotency_key': 'another'})
        leased = self.c.claim('worker')['job']
        self.assertEqual(leased['id'], job['id'])
        result = {'ok': True, 'summary': 'The second card waits for its prerequisite.', 'data': {'answer': {
            'source': 'agent_evidence', 'checkout': False, 'tool_policy': 'context_only', 'context_sha256': job['evidence_context_sha256']}}}
        self.c.complete('worker', {'job_id': job['id'], 'lease_token': leased['lease_token'], 'result': result})
        completed = self.m.get(self.d['id'])
        self.assertFalse(completed.get('active_job_id')); self.assertEqual(completed['status'], 'committed')
        self.assertEqual(completed['plan'], self.plan); self.assertEqual(completed['created_cards'], self.cards)
        self.assertEqual(completed['messages'][-1]['text'], result['summary'])
        self.assertEqual(completed['messages'][-1]['harness'], 'codex')


if __name__ == '__main__': unittest.main()
