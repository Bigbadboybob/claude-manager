import asyncio
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from mcp_server.native_antigravity import AntigravityAdapter
from mcp_server.notifications import NotSubmitted, Queue, consume


class AntigravityAdapterTests(unittest.IsolatedAsyncioTestCase):
    def route(self, **changes):
        return {"conversation_id": "conversation-a", "transcript_path": "/tmp/a.jsonl",
                "generation": 1, "root_pid": os.getpid(), "root_start": 1,
                "port": 1234, "csrf": "fake-csrf", **changes}

    async def test_route_mismatch_refuses_before_subprocess(self):
        adapter = AntigravityAdapter("a")
        route = self.route()
        adapter.bound = adapter._binding(route)
        event = {"binding": adapter.identity(), "text": "wake"}
        with mock.patch.object(adapter, "_route", new=mock.AsyncMock(return_value=self.route(generation=2))), \
             mock.patch("asyncio.create_subprocess_exec", new=mock.AsyncMock()) as spawn:
            with self.assertRaises(NotSubmitted):
                await adapter.send(event)
            spawn.assert_not_called()

    async def test_receipts_stay_bound_to_the_submitted_conversation(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "transcript.jsonl"
            path.write_text(json.dumps({"source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
                "content": "sender=system priority=MESSAGE_PRIORITY_HIGH content=[cm-test]"}) + "\n")
            adapter = AntigravityAdapter("a")
            event = {"marker": "[cm-test]", "binding": {"adapter": adapter.adapter_name,
                     "conversation_id": "a", "transcript_path": str(path)}}
            adapter.bound = adapter._binding(self.route(conversation_id="b"))
            self.assertTrue(await adapter.observed(event))
            event["binding"]["transcript_path"] = str(path.parent / "other")
            self.assertFalse(await adapter.observed(event))

    async def test_consumer_restart_never_replays_a_submitted_wake(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("a", Path(tmp))
            queue.publish("one", "chat", "[cm-test] wake", "[cm-test]")
            adapter = AntigravityAdapter("a")
            adapter.bound = adapter._binding(self.route())
            adapter.diagnostics = mock.AsyncMock(return_value={})
            adapter.send = mock.AsyncMock(return_value={"kind": "agentapi_accepted"})
            adapter.observed = mock.AsyncMock(return_value=False)
            async def wait_submitted():
                for _ in range(200):
                    if queue.get("one")["status"] == "submitted":
                        return
                    await asyncio.sleep(.01)
                self.fail("wake not submitted")
            first = asyncio.create_task(consume(queue, adapter))
            await wait_submitted()
            first.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await first
            second = asyncio.create_task(consume(queue, adapter))
            await asyncio.sleep(.1)
            second.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await second
            self.assertEqual(adapter.send.await_count, 1)
            self.assertEqual(queue.get("one")["status"], "submitted")
