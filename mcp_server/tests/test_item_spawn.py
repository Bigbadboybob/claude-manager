"""Item-first calls must never silently reach an old brain's legacy spawn."""
from __future__ import annotations

import unittest
from unittest import mock

from mcp_server import control_client, server


class ItemSpawnTools(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.calls = []
        self.result = {'session_uid': 'child', 'item': 7, 'workspace_kind': 'stream',
                       'branch': 'cm-ws/lane-1234567', 'worktree_path': '/work/member',
                       'prompt_source': 'item', 'prompt_delivery': {'status': 'pending'}}
        self.support = True
        self.patchers = [
            mock.patch.object(control_client, 'call', side_effect=self.call),
            mock.patch.object(control_client, 'resolve_socket_route', return_value=control_client.SocketRoute('/daemon', True)),
            mock.patch.object(control_client, 'resolve_socket_for_method', return_value='/daemon'),
            mock.patch.object(server.async_monitor, 'register_monitor', return_value={'monitor_id': 'watch'}),
        ]
        for patcher in self.patchers:
            patcher.start()
            self.addCleanup(patcher.stop)

    def call(self, method, params, **kwargs):
        self.calls.append((method, params, kwargs))
        if method == 'ping':
            return {'pong': True, 'item_spawn_v1': self.support}
        return dict(self.result)

    async def test_item_start_has_default_label_explicit_board_and_completion_monitor(self):
        result = await server.start_session(item=7, board='work', request_id='mint')
        self.assertEqual([c[0] for c in self.calls], ['ping', 'mcp_start_session', 'session.setup'])
        params = self.calls[1][1]
        self.assertEqual(params, {'label': 'item-7', 'item': 7, 'board': 'work', 'request_id': 'mint'})
        self.assertGreaterEqual(self.calls[1][2]['timeout'], 150)
        self.assertEqual(result['workspace_kind'], 'stream')
        self.assertEqual(result['monitor'], {'monitor_id': 'watch'})

    async def test_old_brain_refuses_before_any_spawn(self):
        self.support = False
        for operation in (server.start_session(item=7), server.fork_session('source', item=7)):
            result = await operation
            self.assertIn('needs a brain deploy', result['message'])
        self.assertEqual([c[0] for c in self.calls], ['ping', 'ping'])

    async def test_item_task_conflicts_fail_before_mutations(self):
        for kwargs in ({'task_id': 'task'}, {'isolated': True}, {'allow_shared_workspace': True}, {'type': 'bash'}):
            self.assertEqual((await server.start_session(item=7, **kwargs))['error'], 'invalid_params')
        for kwargs in ({'task_id': 'task'}, {'task_name': 'task'}, {'top_level': True}, {'parent_task_id': 'task'}):
            self.assertEqual((await server.fork_session('source', item=7, **kwargs))['error'], 'invalid_params')
        self.assertEqual(self.calls, [])

    async def test_item_fork_forwards_work_and_monitors_auto_delivered_brief(self):
        result = await server.fork_session('source', item=7, board='work', request_id='fork')
        self.assertEqual([c[0] for c in self.calls], ['ping', 'session.fork'])
        self.assertEqual(self.calls[1][1], {'source_uid': 'source', 'item': 7, 'board': 'work', 'base': 'source', 'request_id': 'fork'})
        self.assertEqual(result['monitor'], {'monitor_id': 'watch'})

    async def test_item_defaults_board_and_preserves_explicit_prompt(self):
        self.result['prompt_source'] = 'caller'
        await server.start_session(item=7, prompt='Specific instructions', notify_on_done=False)
        self.assertNotIn('board', self.calls[1][1])
        self.assertEqual(self.calls[1][1]['prompt'], 'Specific instructions')

    async def test_schema_instruction_is_appended_to_item_brief(self):
        await server.start_session(item=7, schema={'type': 'object'}, notify_on_done=False)
        params = self.calls[1][1]
        self.assertNotIn('prompt', params)
        self.assertIn('JSON', params['item_prompt_suffix'])
