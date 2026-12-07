import json
import asyncio
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import AsyncMock

from mcp_server.codex_state import error_kind, usage_reset_at
from mcp_server.native_codex import Relay
from mcp_server.notifications import NotSubmitted, Queue, consume


class CodexErrorClassificationTests(unittest.TestCase):
    def test_usage_reset_is_parsed_from_the_explicit_provider_message(self):
        from datetime import datetime
        value = usage_reset_at({"message": "You’ve hit your usage limit. Try again at Dec 10th, 2026 7:28 AM."})
        self.assertEqual(datetime.fromtimestamp(value), datetime(2026, 12, 10, 7, 28))
        self.assertIsNone(usage_reset_at({"message": "usage limit, try later"}))

    def test_exact_transport_and_pool_errors(self):
        examples = {
            "websocket closed by server before response.completed": "transient_transport",
            "stream disconnected before completion: websocket closed by server before response.completed": "transient_transport",
            "stream disconnected before completion: No available accounts. Service is operating in degraded mode: all upstream accounts are unavailable": "accounts_unavailable",
            "unexpected status 502 Bad Gateway: Previous response owner account is unavailable; retry later.": "owner_account_unavailable",
            "websocket_connection_limit_reached": "transient_transport",
            "stream disconnected before completion: websocket_connection_limit_reached": "transient_transport",
            "unexpected status 503 Service Unavailable: upstream unavailable": "transient_transport",
        }
        for text, expected in examples.items():
            with self.subTest(text=text):
                self.assertEqual(error_kind({"codexErrorInfo": "other", "message": text}), expected)

    def test_nonretryable_and_lost_continuation_are_not_transport(self):
        for message in (
            "stream disconnected before completion: Previous response was not found; retry without previous_response_id.",
            "stream disconnected before completion: X-OpenAI-Internal-Codex-Responses-Lite requires `parallel_tool_calls` to be false.",
            "unrecognized failure",
        ):
            self.assertNotEqual(error_kind({"codexErrorInfo": "other", "message": message}), "transient_transport")
        self.assertEqual(error_kind({"codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 503}},
                                     "message": "upstream error"}), "transient_transport")
        self.assertEqual(error_kind({"codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 502}},
                                     "message": "Previous response owner account is unavailable; retry later."}),
                         "owner_account_unavailable")
        self.assertEqual(error_kind({"codexErrorInfo": "cyber_policy", "message": "websocket_connection_limit_reached"}),
                         "cyber_policy")
        self.assertEqual(error_kind({"codexErrorInfo": "other", "message": "unexpected status 503: unauthorized"}), "auth")
        self.assertEqual(error_kind({"codexErrorInfo": "other", "message": "unexpected status 503: requires parallel_tool_calls false"}), "invalid_request")


class QuotaStormTests(unittest.IsolatedAsyncioTestCase):
    async def test_common_consumer_holds_all_automatic_sources(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.ready.set()
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "inProgress"}, 100)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}, 101, completed=True)
            relay.call = AsyncMock()
            for source in ("session-schedule", "chat", "session_monitor", "rotation"):
                queue.publish(source, source, f"[{source}] wake", f"[{source}]")
            worker = asyncio.create_task(consume(queue, relay))
            try:
                await asyncio.sleep(0.25)
                self.assertTrue(all(queue.get(source)["status"] == "pending" for source in
                                    ("session-schedule", "chat", "session_monitor", "rotation")))
                relay.call.assert_not_awaited()
            finally:
                worker.cancel()
                await asyncio.gather(worker, return_exceptions=True)

    async def test_quota_failure_does_not_submit_scheduled_wakes(self):
        with tempfile.TemporaryDirectory() as tmp:
            relay = Relay("unused", Queue("fixture", Path(tmp)))
            relay.thread = {"id": "thread-a"}
            relay.ready.set()
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "inProgress"}, 100)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}, 101, completed=True)
            relay.call = AsyncMock(return_value={"turn": {"id": "new"}})
            for n in range(3):
                with self.assertRaises(NotSubmitted):
                    await relay.send({"binding": {"thread_id": "thread-a"}, "text": f"scheduled wake {n}", "source": "session-schedule"})
            relay.call.assert_not_awaited()

    async def test_park_survives_relay_restart(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.ready.set()
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.observe({"result": {"turn": {"id": "turn-a", "status": "inProgress"}}},
                          method="turn/start", params={"threadId": "thread-a"})
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "turn-a", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}}})
            restarted = Relay("unused", queue)
            restarted.thread = {"id": "thread-a"}
            restarted.ready.set()
            restarted.call = AsyncMock()
            with self.assertRaises(NotSubmitted):
                await restarted.send({"binding": {"thread_id": "thread-a"}, "text": "wake", "source": "session-schedule"})
            restarted.call.assert_not_awaited()

    async def test_only_exact_reconciliation_event_can_cross_park(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            failed_at = time.time() - 10
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "inProgress"}, failed_at - 1)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}, failed_at, completed=True)
            (queue.path / "codex-park").write_text(json.dumps({
                "thread_id": "thread-a", "turn_id": "turn-a", "failed_at": failed_at, "allowed_event": "ready-1"}))
            scope = {"thread_id": "thread-a", "relay_turn_seq": relay.state.turn_seq, "failed_at": failed_at}
            self.assertFalse(relay.can_claim_event({"id": "ready-1", "source": "chat"}))
            self.assertFalse(relay.can_claim_event({"id": "other", "source": "codex-reconcile", "codex_scope": scope}))
            self.assertTrue(relay.can_claim_event({"id": "ready-1", "source": "codex-reconcile", "codex_scope": scope}))
            completed = queue.path.parent.parent / "input-deliveries" / queue.path.name / "completed" / str(int(failed_at // 86400))
            completed.mkdir(parents=True)
            input_receipt = completed / "later.json"
            input_receipt.write_text('{}')
            self.assertFalse(relay.can_claim_event({"id": "ready-1", "source": "codex-reconcile", "codex_scope": scope}))
            input_receipt.unlink()
            relay.requests["frontend"] = ("turn/start", {"threadId": "thread-a"})
            self.assertFalse(relay.can_claim_event({"id": "ready-1", "source": "codex-reconcile", "codex_scope": scope}))
            relay.requests.clear()
            relay.state.turn("thread-a", {"id": "turn-b", "status": "inProgress"}, 102)
            self.assertFalse(relay.can_claim_event({"id": "ready-1", "source": "codex-reconcile", "codex_scope": scope}))

    async def test_marked_resume_is_the_only_turn_that_unparks(self):
        with tempfile.TemporaryDirectory() as tmp:
            queue = Queue("fixture", Path(tmp))
            relay = Relay("unused", queue)
            relay.thread = {"id": "thread-a"}
            relay.ready.set()
            failed_at = time.time() - 10
            relay.state.load_thread({"id": "thread-a", "status": {"type": "idle"}}, 100, select=True)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "inProgress"}, failed_at - 1)
            relay.state.turn("thread-a", {"id": "turn-a", "status": "failed", "error": {"codexErrorInfo": "usageLimitExceeded"}}, failed_at, completed=True)
            park_path = queue.path / "codex-park"
            park_path.write_text(json.dumps({"thread_id": "thread-a", "turn_id": "turn-a", "failed_at": failed_at,
                                             "allowed_event": "ready-1"}))
            async def start_turn(method, params):
                turn = {"id": "resume-1", "status": "inProgress"}
                # Relay.call observes a correlated turn/start response before
                # returning it; keep that behavior when replacing the RPC.
                relay.observe({"result": {"turn": turn}}, method=method, params=params)
                return {"turn": turn}
            relay.call = AsyncMock(side_effect=start_turn)
            event = {"id": "ready-1", "source": "codex-reconcile", "text": "marked reconciliation",
                     "binding": {"thread_id": "thread-a"},
                     "codex_scope": {"thread_id": "thread-a", "relay_turn_seq": relay.state.turn_seq, "failed_at": failed_at}}
            await relay.send(event)
            self.assertEqual(json.loads(park_path.read_text())["recovery_turn_id"], "resume-1")
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "unrelated", "status": "completed"}}})
            self.assertTrue(park_path.exists())
            relay.observe({"method": "turn/completed", "params": {"threadId": "thread-a", "turn": {
                "id": "resume-1", "status": "completed"}}})
            self.assertFalse(park_path.exists())
            relay.call.assert_awaited_once()
