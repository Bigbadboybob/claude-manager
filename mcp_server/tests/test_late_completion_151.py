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
            self.assertTrue(r.quota_parked())
if __name__ == '__main__': unittest.main(verbosity=2)
