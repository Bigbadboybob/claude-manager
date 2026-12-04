"""No provider calls: prove one-use model overrides and their durable evidence."""

import asyncio
import json
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

from mcp_server.codex_capacity import CapacityFork
from mcp_server.notifications import Queue, atomic_write


class CapacityForkTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.queue = Queue("uid", Path(self.tmp.name))
        self.fork = CapacityFork(self.queue, clock=lambda: 100)
        self.thread = SimpleNamespace(last_status="failed", error_kind="serverOverloaded",
                                      retrying=False, ended_at=90)
        self.snapshot = {"background": {"complete": True}, "pending_requests": False,
                         "child_active": False}
        self.relay = SimpleNamespace(
            state=SimpleNamespace(threads={"source": self.thread}, turn_seq=7,
                                  snapshot=lambda: self.snapshot),
            thread={"id": "source"}, ready=asyncio.Event(), selecting=set(),
            state_enabled=True, requests={}, launch_model="gpt-6-astra")
        self.relay.ready.set()
        self.daemon_receipt = Path(self.tmp.name) / "recovery.json"
        self.request = {"request_id": "cap-1", "session_uid": "uid", "pid": 10,
                        "incarnation": 1, "thread_id": "source", "model": "gpt-6.1-sol",
                        "turn_seq": 8, "relay_turn_seq": 7, "failure_at": 90,
                        "receipt_path": str(self.daemon_receipt)}

    def arm(self, phase="submitted"):
        result = self.fork.request({**self.request, "action": "arm"}, self.relay)
        self.assertEqual(result["status"], "armed")
        atomic_write(self.daemon_receipt, {
            "model_request_id": "cap-1", "requested_model": "gpt-6.1-sol", "turn_seq": 8,
            "relay_turn_seq": 7,
            "failure_at": 90,
            "model_phase": "armed", "phase": phase})
        return result

    async def test_confirmed_override_consumed_once_and_changes_live_pin(self):
        self.arm()
        params = {"threadId": "source", "model": "gpt-6-astra", "effort": "high"}
        changed = await self.fork.prepare(1, params, self.relay)
        self.assertEqual(changed, {**params, "model": "gpt-6.1-sol"})
        self.assertEqual(self.relay.launch_model, "gpt-6-astra")
        self.assertEqual((await self.fork.prepare(2, params, self.relay)), params)
        self.assertEqual(self.fork.read("cap-1")["status"], "submitted")
        self.fork.complete(1, {"result": {"model": "gpt-6.1-sol",
                                        "thread": {"id": "fork", "path": "/rollout"}}}, self.relay)
        self.assertEqual(self.relay.launch_model, "gpt-6.1-sol")
        self.assertEqual(self.fork.request({**self.request, "action": "status"}, self.relay)["status"], "confirmed")
        reloaded = CapacityFork(self.queue)
        self.assertEqual(reloaded.request({**self.request, "action": "arm"}, self.relay)["status"], "confirmed")
        self.assertIsNone(reloaded.armed)

    async def test_real_relay_applies_override_after_launch_pin_and_retains_effort(self):
        from mcp_server.native_codex import Relay

        relay = Relay("unused", self.queue, model="gpt-6-astra", effort="high")
        relay.state = self.relay.state
        relay.thread = self.relay.thread
        relay.ready.set()
        relay.connected.set()
        relay.upstream = SimpleNamespace(send=AsyncMock())
        relay.capacity_fork = self.fork
        self.arm()

        class Frontend:
            def __aiter__(self):
                async def messages():
                    yield json.dumps({"id": 10, "method": "thread/fork",
                                      "params": {"threadId": "source", "model": "gpt-6-astra"}})
                return messages()

        await relay.serve_frontend(Frontend())
        sent = json.loads(relay.upstream.send.call_args.args[0])
        self.assertEqual(sent["params"]["model"], "gpt-6.1-sol")
        self.assertEqual(sent["params"]["config"]["model_reasoning_effort"], "high")
        self.assertEqual(sent["params"]["threadId"], "source")
        self.assertEqual(relay.launch_model, "gpt-6-astra", "pin changes only after confirmed response")

    async def test_unconfirmed_or_wrong_fork_never_changes_pin(self):
        for response in ({"error": {"message": "lost"}},
                         {"result": {"model": "gpt-6-astra", "thread": {"id": "fork"}}},
                         {"result": {"model": "gpt-6.1-sol", "thread": {"id": "source"}}}):
            self.fork = CapacityFork(self.queue, clock=lambda: 100)
            self.fork.path("cap-1").unlink(missing_ok=True)
            self.arm()
            await self.fork.prepare(1, {"threadId": "source"}, self.relay)
            self.fork.complete(99, response, self.relay)
            self.assertEqual(self.fork.read("cap-1")["status"], "submitted")
            self.fork.complete(1, response, self.relay)
            self.assertEqual(self.fork.read("cap-1")["status"], "uncertain")
            self.assertEqual(self.relay.launch_model, "gpt-6-astra")

    async def test_changed_turn_thread_or_background_refuses_arm(self):
        for update in ({"relay_turn_seq": 8}, {"relay_turn_seq": None}, {"failure_at": 91}, {"thread_id": "other"},
                       {"session_uid": "other"}):
            result = self.fork.request({**self.request, **update, "action": "arm"}, self.relay)
            self.assertEqual(result["status"], "refused")
        self.snapshot["background"]["jobs"] = [{"pid": 10}]
        self.assertEqual(self.fork.request({**self.request, "action": "arm"}, self.relay)["status"], "refused")
        self.assertIsNone(self.fork.read("cap-1"))

    async def test_daemon_input_counter_can_differ_without_weakening_relay_boundary(self):
        armed = self.arm()
        self.assertEqual(armed["identity"]["turn_seq"], 8)
        self.assertEqual(armed["identity"]["relay_turn_seq"], 7)
        params = {"threadId": "source", "model": "gpt-6-astra"}
        self.assertEqual((await self.fork.prepare(1, params, self.relay))["model"], "gpt-6.1-sol")

    async def test_refusal_reports_observed_relay_counter(self):
        self.relay.state.turn_seq = 9
        result = self.fork.request({**self.request, "action": "arm"}, self.relay)
        self.assertEqual(result, {"status": "refused", "reason": "failed_boundary_changed",
                                  "observed_relay_turn_seq": 9})
        self.assertIsNone(self.fork.read("cap-1"))

    async def test_submission_requires_both_counters_to_match_armed_identity(self):
        for field in ("turn_seq", "relay_turn_seq", "failure_at"):
            with self.subTest(field=field):
                self.fork = CapacityFork(self.queue, clock=lambda: 100)
                self.fork.path("cap-1").unlink(missing_ok=True)
                self.arm()
                receipt = json.loads(self.daemon_receipt.read_text())
                receipt[field] += 1
                atomic_write(self.daemon_receipt, receipt)
                params = {"threadId": "source", "model": "gpt-6-astra"}
                self.assertEqual(await self.fork.prepare(1, params, self.relay), params)
                self.assertEqual(self.fork.read("cap-1")["reason"], "command_submission_not_proven")

    async def test_duplicate_id_must_match_and_cannot_rearm_consumption(self):
        armed = self.arm()
        self.assertEqual(self.fork.request({**self.request, "action": "arm"}, self.relay), armed)
        conflict = self.fork.request({**self.request, "model": "gpt-6.1-terra", "action": "arm"}, self.relay)
        self.assertEqual(conflict["reason"], "request_id_conflict")
        await self.fork.prepare(1, {"threadId": "source"}, self.relay)
        self.assertEqual(self.fork.request({**self.request, "action": "arm"}, self.relay)["status"], "submitted")
        self.assertIsNone(self.fork.armed)

    async def test_no_submission_evidence_cancels_without_overriding_manual_fork(self):
        self.arm(phase="write_failed_or_uncertain")
        params = {"threadId": "source", "model": "gpt-6-astra"}
        self.assertEqual(await self.fork.prepare(1, params, self.relay), params)
        self.assertEqual(self.fork.read("cap-1")["status"], "cancelled")

    async def test_new_turn_between_arm_and_fork_cancels_override(self):
        self.arm()
        self.relay.state.turn_seq = 8
        params = {"threadId": "source", "model": "gpt-6-astra"}
        self.assertEqual(await self.fork.prepare(1, params, self.relay), params)
        self.assertEqual(self.fork.read("cap-1")["reason"], "failed_boundary_changed")

    async def test_unrelated_and_ephemeral_forks_do_not_consume_override(self):
        self.arm()
        for params in ({"threadId": "other"}, {"threadId": "source", "ephemeral": True}):
            self.assertEqual(await self.fork.prepare(1, params, self.relay), params)
            self.assertIsNotNone(self.fork.armed)
        self.fork.clock = lambda: 131
        params = {"threadId": "source"}
        self.assertEqual(await self.fork.prepare(1, params, self.relay), params)
        self.assertEqual(self.fork.read("cap-1")["status"], "expired")

    async def test_submission_journal_can_arrive_after_fork_request(self):
        self.arm(phase="claimed")
        task = asyncio.create_task(self.fork.prepare(1, {"threadId": "source"}, self.relay))
        await asyncio.sleep(0.02)
        self.assertFalse(task.done())
        receipt = json.loads(self.daemon_receipt.read_text())
        atomic_write(self.daemon_receipt, {**receipt, "phase": "submitted"})
        self.assertEqual((await task)["model"], "gpt-6.1-sol")
