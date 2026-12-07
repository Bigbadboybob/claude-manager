"""Scratch-only caller for a monitored asynchronous initial prompt."""
import asyncio
import json
import sys
from pathlib import Path
from mcp_server import async_monitor, server

note, evidence = sys.argv[1:]
evidence = Path(evidence)

async def main():
    result = await server.start_session(type='claude-code', label='initial crash fake',
        prompt=note, model='claude-opus-4-6', effort='high', allow_shared_workspace=True,
        notify_on_done=True)
    (evidence / 'initial-accepted.json').write_text(json.dumps(result, indent=2))
    mid = result['monitor']['monitor_id']
    for _ in range(180):
        record = async_monitor._MONITORS[mid]
        if record.get('result') is not None:
            (evidence / 'initial-monitor.json').write_text(json.dumps({
                'monitor_id': mid, 'result': record['result'], 'state': record['state']
            }, indent=2))
            return
        await asyncio.sleep(0.5)
    raise TimeoutError('initial monitor did not receive a result')

asyncio.run(main())
