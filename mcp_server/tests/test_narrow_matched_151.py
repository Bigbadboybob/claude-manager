import tempfile
import unittest
from pathlib import Path

from mcp_server.native_codex import Relay
from mcp_server.notifications import Queue


class MatchedTurnTests(unittest.TestCase):
    def relay(self, root):
        relay = Relay('unused', Queue('fixture', Path(root)))
        relay.thread = {'id': 'thread-a'}
        relay.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'}}, 100, select=True)
        return relay

    def start(self, relay, turn_id):
        relay.observe({'result': {'turn': {'id': turn_id, 'status': 'inProgress'}}},
                      method='turn/start', params={'threadId': 'thread-a'})

    def finish(self, relay, turn_id, status, error=None):
        turn = {'id': turn_id, 'status': status}
        if error is not None:
            turn['error'] = error
        relay.observe({'method': 'turn/completed', 'params': {'threadId': 'thread-a', 'turn': turn}})

    def test_matched_quota_then_manual_success_ignores_old_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            relay = self.relay(tmp)
            self.start(relay, 'failure')
            self.finish(relay, 'failure', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            self.assertTrue(relay.quota_parked())
            self.assertTrue(relay.state.snapshot()['turn_start_observed'])
            self.start(relay, 'manual')
            self.finish(relay, 'manual', 'completed')
            self.assertFalse(relay.quota_parked())
            self.finish(relay, 'failure', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            self.assertFalse(relay.quota_parked())
            self.assertEqual(relay.state.threads['thread-a'].completed_id, 'manual')
            self.assertEqual(relay.state.threads['thread-a'].last_status, 'completed')

    def test_unmatched_completion_does_not_replace_active_turn(self):
        with tempfile.TemporaryDirectory() as tmp:
            relay = self.relay(tmp)
            self.start(relay, 'older')
            self.start(relay, 'current')
            self.finish(relay, 'older', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            self.assertEqual(relay.state.threads['thread-a'].turn_id, 'current')
            self.assertFalse(relay.quota_parked())
            self.finish(relay, 'current', 'completed')
            self.assertEqual(relay.state.threads['thread-a'].completed_id, 'current')

    def test_old_failure_after_restart_does_not_restore_quota_park(self):
        with tempfile.TemporaryDirectory() as tmp:
            relay = self.relay(tmp)
            self.start(relay, 'failure')
            self.finish(relay, 'failure', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            self.start(relay, 'manual')
            self.finish(relay, 'manual', 'completed')
            self.assertFalse(relay.quota_parked())
            restarted = self.relay(tmp)
            restarted.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'},
                'turns': [{'id': 'manual', 'status': 'completed'}]}, 200, select=True)
            self.finish(restarted, 'failure', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            self.assertFalse(restarted.quota_parked())
            self.assertFalse(restarted.state.snapshot()['turn_start_observed'])

    def test_matched_transport_is_classified_for_recovery(self):
        with tempfile.TemporaryDirectory() as tmp:
            relay = self.relay(tmp)
            self.start(relay, 'transport')
            self.finish(relay, 'transport', 'failed', {'codexErrorInfo': 'other',
                'message': 'websocket closed by server before response.completed'})
            snapshot = relay.state.snapshot()
            self.assertEqual(snapshot['error_kind'], 'transient_transport')
            self.assertTrue(snapshot['turn_start_observed'])

    def test_in_progress_history_alone_does_not_prove_observed_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            relay = self.relay(tmp)
            relay.state.load_thread({'id': 'thread-a', 'status': {'type': 'idle'},
                'turns': [{'id': 'turn', 'status': 'inProgress'}]}, 100, select=True)
            self.finish(relay, 'turn', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            self.assertFalse(relay.state.snapshot()['turn_start_observed'])
            self.assertFalse(relay.quota_parked())


if __name__ == '__main__':
    unittest.main()
