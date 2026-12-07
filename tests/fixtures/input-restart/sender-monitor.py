"""Scratch-only sender: exercise the actual send_input auto-monitor path."""
import asyncio
import json
import os
import sys
import time
from pathlib import Path
from mcp_server import async_monitor, server
from mcp_server.notifications import Queue, consume

uid, note, evidence = sys.argv[1:]
evidence = Path(evidence)

async def main():
    native_test = os.environ.get('CM_PLAIN_MONITOR_FAULT') == '1'
    native_events = []
    class FakeNative:
        engine = 'fixture'
        def identity(self): return {'thread_id': 'fake-sender'}
        async def send(self, event):
            native_events.append(event['id'])
            return {'kind': 'fake_ack'}
        async def observed(self, event): return event['id'] in native_events
    consumer = asyncio.create_task(consume(Queue(os.environ['CM_TUI_SESSION_ID']), FakeNative())) if native_test else None
    result = await server.send_input(uid, note, notify_on_done=True)
    (evidence / 'sender-accepted.json').write_text(json.dumps(result, indent=2))
    mid = result['monitor']['monitor_id']
    for _ in range(240):
        record = async_monitor._MONITORS[mid]
        event = Queue(os.environ['CM_TUI_SESSION_ID']).get(f'monitor:{mid}')
        if (record.get('result') is not None and event is not None
                and (not native_test or (event['status'] == 'observed' and record['state'] == 'delivered'))):
            if native_test:
                await asyncio.sleep(2)
                assert native_events == [f'monitor:{mid}'], native_events
            (evidence / 'sender-monitor-result.json').write_text(json.dumps({
                'monitor_id': mid, 'result': record['result'], 'state': record['state'],
                'event': event, 'native_events': native_events,
                'observed_at_ms': time.time_ns() // 1_000_000,
            }, indent=2))
            if consumer:
                consumer.cancel()
                await asyncio.gather(consumer, return_exceptions=True)
            return
        await asyncio.sleep(0.5)
    raise TimeoutError('sender monitor did not receive a result')

asyncio.run(main())
