"""Scratch-only sender: exercise the actual send_input auto-monitor path."""
import asyncio
import json
import os
import sys
from pathlib import Path
from mcp_server import async_monitor, server

uid, note, evidence = sys.argv[1:]
evidence = Path(evidence)

async def main():
    result = await server.send_input(uid, note, notify_on_done=True)
    (evidence / 'sender-accepted.json').write_text(json.dumps(result, indent=2))
    mid = result['monitor']['monitor_id']
    for _ in range(120):
        record = async_monitor._MONITORS[mid]
        if record.get('result') is not None:
            (evidence / 'sender-monitor-result.json').write_text(json.dumps({
                'monitor_id': mid, 'result': record['result'], 'state': record['state']
            }, indent=2))
            return
        await asyncio.sleep(0.5)
    raise TimeoutError('sender monitor did not receive a result')

asyncio.run(main())
