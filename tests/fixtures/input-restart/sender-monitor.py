"""Scratch-only sender: exercise the actual send_input auto-monitor path."""
import asyncio
import json
import os
import sys
import time
from pathlib import Path
from mcp_server import async_monitor, server
from mcp_server.notifications import Queue

uid, note, evidence = sys.argv[1:]
evidence = Path(evidence)

async def main():
    result = await server.send_input(uid, note, notify_on_done=True)
    (evidence / 'sender-accepted.json').write_text(json.dumps(result, indent=2))
    mid = result['monitor']['monitor_id']
    for _ in range(240):
        record = async_monitor._MONITORS[mid]
        event = Queue(os.environ['CM_TUI_SESSION_ID']).get(f'monitor:{mid}')
        if record.get('result') is not None and event is not None:
            (evidence / 'sender-monitor-result.json').write_text(json.dumps({
                'monitor_id': mid, 'result': record['result'], 'state': record['state'],
                'event': event, 'observed_at_ms': time.time_ns() // 1_000_000,
            }, indent=2))
            return
        await asyncio.sleep(0.5)
    raise TimeoutError('sender monitor did not receive a result')

asyncio.run(main())
