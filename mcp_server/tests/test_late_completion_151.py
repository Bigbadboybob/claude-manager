import tempfile
import unittest
from pathlib import Path
from mcp_server.native_codex import Relay
from mcp_server.notifications import Queue

class LateCompletionRegression(unittest.TestCase):
    def test_old_same_thread_completion_does_not_lose_operator_turn(self):
        with tempfile.TemporaryDirectory() as tmp:
            q = Queue('fixture', Path(tmp))
            r = Relay('unused', q)
            r.thread = {'id':'thread-a'}
            r.state.load_thread({'id':'thread-a', 'status':{'type':'idle'}}, 100, select=True)
            r.observe({'method':'turn/completed','params':{'threadId':'thread-a','turn':{'id':'failure','status':'failed','error':{'codexErrorInfo':'usageLimitExceeded'}}}})
            r.observe({'result':{'turn':{'id':'old-late','status':'inProgress'}}}, method='turn/start', params={'threadId':'thread-a'})
            r.observe({'result':{'turn':{'id':'manual','status':'inProgress'}}}, method='turn/start', params={'threadId':'thread-a'})
            r.observe({'method':'turn/completed','params':{'threadId':'thread-a','turn':{'id':'old-late','status':'completed'}}})
            self.assertEqual(r.state.threads['thread-a'].turn_id, 'manual')
            r.observe({'method':'turn/completed','params':{'threadId':'thread-a','turn':{'id':'manual','status':'completed'}}})
            self.assertFalse(r.quota_parked(), 'manual success must release the park')

    def test_unrelated_failed_completion_cannot_replace_active_turn(self):
        with tempfile.TemporaryDirectory() as tmp:
            r = Relay('unused', Queue('fixture', Path(tmp)))
            r.thread = {'id': 'thread-a'}
            r.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'}}, 100, select=True)
            r.observe({'result': {'turn': {'id': 'old-failed', 'status': 'inProgress'}}},
                      method='turn/start', params={'threadId': 'thread-a'})
            r.observe({'result': {'turn': {'id': 'active', 'status': 'inProgress'}}},
                      method='turn/start', params={'threadId': 'thread-a'})
            r.observe({'method': 'turn/completed', 'params': {'threadId': 'thread-a', 'turn': {
                'id': 'old-failed', 'status': 'failed', 'error': {'codexErrorInfo': 'usageLimitExceeded'}}}})
            self.assertEqual(r.state.threads['thread-a'].turn_id, 'active')
            self.assertFalse(r.quota_parked())
            r.observe({'method': 'turn/completed', 'params': {'threadId': 'thread-a', 'turn': {
                'id': 'active', 'status': 'completed'}}})
            self.assertEqual(r.state.threads['thread-a'].completed_id, 'active')

    def test_completion_without_an_observed_start_is_still_recorded(self):
        with tempfile.TemporaryDirectory() as tmp:
            r = Relay('unused', Queue('fixture', Path(tmp)))
            r.thread = {'id': 'thread-a'}
            r.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'}}, 100, select=True)
            r.observe({'method': 'turn/completed', 'params': {'threadId': 'thread-a', 'turn': {
                'id': 'failure', 'status': 'failed', 'error': {'codexErrorInfo': 'usageLimitExceeded'}}}})
            self.assertFalse(r.quota_parked())
            self.assertEqual(r.state.snapshot()['error_kind'], 'usageLimitExceeded')
            self.assertFalse(r.state.snapshot()['turn_start_observed'])

    def test_older_completions_after_success_do_not_restore_park(self):
        with tempfile.TemporaryDirectory() as tmp:
            r = Relay('unused', Queue('fixture', Path(tmp)))
            r.thread = {'id': 'thread-a'}
            r.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'}}, 100, select=True)
            def complete(turn_id, status, error=None):
                turn = {'id': turn_id, 'status': status}
                if error is not None:
                    turn['error'] = {'codexErrorInfo': error}
                r.observe({'method': 'turn/completed', 'params': {'threadId': 'thread-a', 'turn': turn}})
            r.observe({'result': {'turn': {'id': 'failure', 'status': 'inProgress'}}},
                      method='turn/start', params={'threadId': 'thread-a'})
            complete('failure', 'failed', 'usageLimitExceeded')
            self.assertTrue(r.quota_parked())
            r.observe({'result': {'turn': {'id': 'manual', 'status': 'inProgress'}}},
                      method='turn/start', params={'threadId': 'thread-a'})
            complete('manual', 'completed')
            self.assertFalse(r.quota_parked())
            for old_id, status, error in (('failure', 'failed', 'usageLimitExceeded'),
                                          ('older-success', 'completed', None),
                                          ('older-failure', 'failed', 'usageLimitExceeded')):
                complete(old_id, status, error)
                self.assertFalse(r.quota_parked())
                if old_id == 'failure':
                    self.assertEqual(r.state.threads['thread-a'].turn_id, 'manual')
                    self.assertEqual(r.state.threads['thread-a'].last_status, 'completed')
            r.observe({'result': {'turn': {'id': 'next', 'status': 'inProgress'}}},
                      method='turn/start', params={'threadId': 'thread-a'})
            complete('next', 'failed', 'usageLimitExceeded')
            self.assertTrue(r.quota_parked())

    def test_ordered_thread_history_can_advance_a_completed_turn(self):
        with tempfile.TemporaryDirectory() as tmp:
            r = Relay('unused', Queue('fixture', Path(tmp)))
            r.thread = {'id': 'thread-a'}
            r.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'},
                                 'turns': [{'id': 'a', 'status': 'completed'}]}, 100, select=True)
            r.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'},
                                 'turns': [{'id': 'a', 'status': 'completed'},
                                           {'id': 'b', 'status': 'completed'}]}, 101, select=True)
            self.assertEqual(r.state.threads['thread-a'].completed_id, 'b')
            r.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'},
                                 'turns': [{'id': 'a', 'status': 'completed'}]}, 102, select=True)
            self.assertEqual(r.state.threads['thread-a'].completed_id, 'b')
if __name__ == '__main__': unittest.main(verbosity=2)
