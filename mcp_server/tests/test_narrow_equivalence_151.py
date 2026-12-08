"""Compare unmatched Codex completions with the selected main baseline."""
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path


PROGRAM = r'''
import asyncio, json, sys, tempfile
from pathlib import Path
from unittest.mock import AsyncMock, patch
from mcp_server.native_codex import Relay
from mcp_server.notifications import Queue, NotSubmitted

async def run():
    with tempfile.TemporaryDirectory() as root:
        r = Relay('unused', Queue('fixture', Path(root)))
        r.thread = {'id': 'thread-a'}
        r.ready.set()
        r.state.connection(True)
        r.state.load_thread({'id':'thread-a','status':{'type':'idle'}}, 100, select=True)
        if sys.argv[1] in ('after_completed', 'during_active'):
            r.observe({'result': {'turn': {'id':'old','status':'inProgress'}}},
                      method='turn/start', params={'threadId':'thread-a'})
        if sys.argv[1] == 'after_completed':
            r.observe({'method':'turn/completed','params':{'threadId':'thread-a',
                       'turn':{'id':'old','status':'completed'}}})
        info = {'codexErrorInfo': sys.argv[2]}
        if sys.argv[2] == 'other':
            info['message'] = 'stream disconnected before completion: connection reset'
        r.observe({'method':'turn/completed','params':{'threadId':'thread-a',
                  'turn':{'id':'missed','status':'failed','error':info}}})
        snap = r.state.snapshot()
        result = {k: snap[k] for k in ('foreground','turn_seq','turn_started_at','last_turn','retrying','error_kind')}
        result['park'] = (r.queue.path / 'codex-park').exists()
        result['history_worker'] = hasattr(r, 'history_tasks')
        result['history_hold'] = any(r.queue.path.glob('codex-history-*'))
        r.call = AsyncMock(return_value={'turn':{'id':'wake'}})
        try:
            await r.send({'id':'wake','source':'session-schedule','text':'wake',
                          'binding':{'thread_id':'thread-a'}})
            result['wake'] = 'sent'
        except NotSubmitted:
            result['wake'] = 'held'
        print(json.dumps(result, sort_keys=True))
with patch('mcp_server.native_codex.time.time', return_value=200):
    asyncio.run(run())
'''


class NarrowEquivalenceTests(unittest.TestCase):
    def test_unmatched_failure_matches_baseline_and_wakes_are_delivered(self):
        baseline = os.environ.get('CM_151_BASELINE_SOURCE')
        if not baseline:
            self.skipTest('set CM_151_BASELINE_SOURCE to the f1723def checkout')
        candidate = str(Path(__file__).resolve().parents[2])
        for scenario in ('fresh', 'after_completed', 'during_active'):
            for kind in ('usageLimitExceeded', 'other', 'rateLimitExceeded',
                         'serverOverloaded', 'previous_response_not_found'):
                with self.subTest(scenario=scenario, kind=kind):
                    results = []
                    for source in (baseline, candidate):
                        env = dict(os.environ, PYTHONPATH=os.pathsep.join([source, os.environ.get('CM_151_DEPS', '')]))
                        output = subprocess.check_output([sys.executable, '-c', PROGRAM, scenario, kind],
                                                         cwd=source, env=env, text=True, timeout=30)
                        results.append(json.loads(output))
                    self.assertEqual(results[0], results[1])
                    self.assertEqual(results[1]['wake'], 'sent')
                    self.assertFalse(results[1]['park'])
                    self.assertFalse(results[1]['history_worker'])
                    self.assertFalse(results[1]['history_hold'])
                    print(f'BASELINE EQUIVALENT {scenario} {kind}: {json.dumps(results[1], sort_keys=True)}')


if __name__ == '__main__':
    unittest.main()
