import asyncio
import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch
from mcp_server.native_codex import Relay
from mcp_server.notifications import Queue

class NarrowReview(unittest.IsolatedAsyncioTestCase):
    def relay(self, root):
        r = Relay('unused', Queue('fixture', Path(root)))
        r.thread = {'id':'thread-a'}
        r.ready.set()
        r.connected.set()
        r.state.connection(True)
        r.state.load_thread({'id':'thread-a','status':{'type':'idle'}}, 100, select=True)
        return r
    def start(self, r, turn):
        r.observe({'result':{'turn':{'id':turn,'status':'inProgress'}}}, method='turn/start', params={'threadId':'thread-a'})
    def end(self, r, turn, status, error=None):
        value = {'id':turn,'status':status}
        if error: value['error'] = error
        r.observe({'method':'turn/completed','params':{'threadId':'thread-a','turn':value}})

    async def test_unmatched_completion_after_active_reports_failure_like_main(self):
        with tempfile.TemporaryDirectory() as root:
            r = self.relay(root)
            self.start(r, 'older-active')
            self.end(r, 'newer-unobserved', 'failed', {'codexErrorInfo':'usageLimitExceeded'})
            published = []
            def capture(method, params, **kwargs):
                published.append(params['snapshot'])
                return {}
            r.call = AsyncMock(return_value={'data':[], 'nextCursor':None})
            with patch('mcp_server.native_codex.control_client.call', side_effect=capture):
                for _ in range(3):
                    await r.poll_background_once()
                    await r.publish_once()
            self.assertTrue(all(s['foreground'] == 'idle' for s in published))
            self.assertTrue(all(s['last_turn']['status'] == 'failed' for s in published))
            self.assertTrue(all(s['error_kind'] == 'usageLimitExceeded' for s in published))
            self.assertTrue(all(s['turn_start_observed'] is False for s in published))
            self.assertEqual(r.state.threads['thread-a'].turn_id, 'newer-unobserved')
            self.assertFalse(r.quota_parked())
            self.assertEqual([c.args[0] for c in r.call.await_args_list], ['thread/backgroundTerminals/list'] * 3)
            r.observe({'method':'thread/status/changed','params':{'threadId':'thread-a','status':{'type':'idle'}}})
            self.assertEqual(r.state.snapshot()['foreground'], 'idle')
            self.assertEqual(r.state.snapshot()['last_turn']['status'], 'failed')

    async def test_matched_failure_can_reconcile_after_relay_restart(self):
        with tempfile.TemporaryDirectory() as root:
            r = self.relay(root)
            self.start(r, 'failed')
            self.end(r, 'failed', 'failed', {'codexErrorInfo':'usageLimitExceeded'})
            park_path = r.queue.path / 'codex-park'
            park = json.loads(park_path.read_text())
            self.assertTrue(r.quota_parked())
            await r.close()
            r2 = self.relay(root)
            r2.observe({'result':{'thread':{'id':'thread-a','status':{'type':'idle'},
                'turns':[{'id':'failed','status':'failed','error':{'codexErrorInfo':'usageLimitExceeded'}}]}}},
                method='thread/resume', params={'threadId':'thread-a'}, select=True)
            self.assertTrue(r2.quota_parked())
            snapshot = r2.state.snapshot()
            self.assertTrue(snapshot['turn_start_observed'])
            self.assertEqual(snapshot['last_turn']['ended_at'], park['failed_at'])
            self.assertEqual(snapshot['turn_started_at'], park['turn_started_at'])
            self.assertEqual(snapshot['turn_seq'], park['relay_turn_seq'])
            park['allowed_event'] = 'reconcile'
            park_path.write_text(json.dumps(park))
            r2.reconcile_input_safe = lambda failure: True
            event = {'source':'codex-reconcile','id':'reconcile', 'codex_scope':{
                'thread_id':'thread-a','relay_turn_seq':r2.state.turn_seq,'failed_at':park['failed_at']}}
            self.assertTrue(r2.can_claim_event(event), 'confirmed parked failure must remain eligible for scoped recovery after relay restart')

    async def test_matched_park_survives_relay_restart_then_manual_success(self):
        with tempfile.TemporaryDirectory() as root:
            r = self.relay(root)
            self.start(r, 'failed')
            self.end(r, 'failed', 'failed', {'codexErrorInfo':'usageLimitExceeded'})
            self.assertTrue(r.quota_parked())
            first = json.loads((r.queue.path/'codex-park').read_text())
            await r.close()
            r2 = self.relay(root)
            self.assertTrue(r2.quota_parked())
            self.assertFalse(r2.can_claim_event({'source':'chat'}))
            self.start(r2, 'manual')
            self.end(r2, 'manual', 'completed')
            self.assertFalse(r2.quota_parked())
            self.end(r2, 'failed', 'failed', {'codexErrorInfo':'usageLimitExceeded'})
            self.assertFalse(r2.quota_parked())
            self.assertFalse((r2.queue.path/'codex-park').exists())
            self.assertEqual(first['turn_id'], 'failed')

    async def test_restart_does_not_transfer_parked_start_to_another_turn(self):
        with tempfile.TemporaryDirectory() as root:
            r = self.relay(root)
            self.start(r, 'failed')
            self.end(r, 'failed', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            await r.close()
            r2 = self.relay(root)
            r2.observe({'result': {'thread': {'id': 'thread-a', 'status': {'type': 'idle'}, 'turns': [
                {'id': 'failed', 'status': 'failed', 'error': {'codexErrorInfo': 'usageLimitExceeded'}},
                {'id': 'new', 'status': 'failed', 'error': {'codexErrorInfo': 'usageLimitExceeded'}}]}}},
                method='thread/resume', params={'threadId': 'thread-a'}, select=True)
            self.assertEqual(r2.state.threads['thread-a'].completed_id, 'new')
            self.assertFalse(r2.state.snapshot()['turn_start_observed'])

    async def test_legacy_park_without_start_receipt_is_not_promoted(self):
        with tempfile.TemporaryDirectory() as root:
            r = self.relay(root)
            self.start(r, 'failed')
            self.end(r, 'failed', 'failed', {'codexErrorInfo': 'usageLimitExceeded'})
            path = r.queue.path / 'codex-park'
            park = json.loads(path.read_text())
            park.pop('turn_start_observed')
            path.write_text(json.dumps(park))
            await r.close()
            r2 = self.relay(root)
            r2.observe({'result': {'thread': {'id': 'thread-a', 'status': {'type': 'idle'}, 'turns': [
                {'id': 'failed', 'status': 'failed', 'error': {'codexErrorInfo': 'usageLimitExceeded'}}]}}},
                method='thread/resume', params={'threadId': 'thread-a'}, select=True)
            self.assertFalse(r2.state.snapshot()['turn_start_observed'])

    async def test_restart_restores_wrapped_account_pool_failure(self):
        with tempfile.TemporaryDirectory() as root:
            r = self.relay(root)
            failure = {'codexErrorInfo': 'serverOverloaded', 'message':
                'stream disconnected before completion: No available accounts. Service is operating in degraded mode: all upstream accounts are unavailable'}
            self.start(r, 'failed')
            self.end(r, 'failed', 'failed', failure)
            park = json.loads((r.queue.path / 'codex-park').read_text())
            self.assertEqual(park['reason'], 'accounts_unavailable')
            await r.close()
            r2 = self.relay(root)
            r2.observe({'result': {'thread': {'id': 'thread-a', 'status': {'type': 'idle'}, 'turns': [
                {'id': 'failed', 'status': 'failed', 'error': failure}]}}},
                method='thread/resume', params={'threadId': 'thread-a'}, select=True)
            self.assertTrue(r2.state.snapshot()['turn_start_observed'])
            self.assertEqual(r2.state.snapshot()['error_kind'], 'accounts_unavailable')
            self.assertEqual(r2.state.snapshot()['last_turn']['ended_at'], park['failed_at'])

if __name__ == '__main__': unittest.main(verbosity=2)
