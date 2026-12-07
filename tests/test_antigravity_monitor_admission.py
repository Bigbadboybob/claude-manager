"""Antigravity monitor admission and conservative turn evidence."""
import asyncio
import os
import unittest
from unittest.mock import patch

from mcp_server import async_monitor, monitor, server
from mcp_server.transcripts import antigravity


class AntigravityMonitorTests(unittest.IsolatedAsyncioTestCase):
    async def test_turn_and_final_watches_register_for_distinct_sessions(self):
        resolved = {"engine": "antigravity", "state": "pending"}
        with patch.dict(os.environ, {"CM_TUI_SESSION_ID": "caller"}), \
             patch.object(async_monitor, "_MONITORS", {}), \
             patch.object(monitor.control_client, "call", return_value=resolved), \
             patch.object(async_monitor, "persist_state"), \
             patch.object(async_monitor, "_run_monitor", side_effect=lambda *a, **k: asyncio.sleep(60)):
            turn = async_monitor.register_monitor(["a"], until="turn_end")
            final = async_monitor.register_monitor(["b"], until="final")
            self.assertNotEqual(turn["monitor_id"], final["monitor_id"])
            self.assertEqual(turn["already_idle"], [])
            self.assertEqual(final["until"], "final")
            tasks = [m["task"] for m in async_monitor._MONITORS.values()]
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    def test_quiet_pty_and_transcript_growth_are_not_turn_evidence(self):
        resolved = {"engine": "antigravity", "state": "ready", "idle": True,
                    "agent_state": {"source": "pty", "state": "idle"}}
        self.assertFalse(monitor.engine_turn_complete(resolved))
        resolved["agent_state"] = {"source": "hooks", "state": "working", "turn_seq": 1}
        self.assertFalse(monitor.engine_turn_complete(resolved))
        resolved["agent_state"].update(state="idle", last_turn={"ended_at": 12}, latest_start_at=11)
        self.assertTrue(monitor.engine_turn_complete(resolved))

    async def test_wait_does_not_treat_quiet_unverified_pty_as_idle(self):
        resolved = {"engine": "antigravity", "state": "ready", "idle": True, "pty_idle": True,
                    "agent_state": {"source": "pty", "state": "idle"}}
        with patch.object(monitor.control_client, "call", return_value=resolved):
            result = await server.wait_for_session_idle("a", timeout_s=1, poll_interval_s=.5)
        self.assertTrue(result["timed_out"])
        self.assertFalse(result["idle"])
        self.assertEqual(result["status"], "unknown")

    def test_interrupted_turn_and_attention_states_complete_turn_watch(self):
        base = {"engine": "antigravity", "state": "ready", "agent_state": {
            "source": "hooks", "state": "idle", "turn_seq": 4,
            "latest_start_at": 10, "last_turn": {"ended_at": 11, "status": "interrupted"}}}
        self.assertTrue(monitor.engine_turn_complete(base))
        base["agent_state"]["state"] = "waiting-on-human"
        self.assertTrue(monitor.engine_turn_complete(base))
        base["agent_state"]["state"] = "errored"
        self.assertTrue(monitor.engine_turn_complete(base))
        base["agent_state"]["state"] = "working"
        self.assertFalse(monitor.engine_turn_complete(base))

    def test_transcript_renders_only_user_and_model_messages(self):
        rows = '\n'.join((
            '{"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>hello</USER_REQUEST>"}',
            '{"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"wake"}',
            '{"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"answer"}',
        ))
        messages, _ = antigravity.parse_lines(rows, 0, 20, 1)
        self.assertEqual([(m.role.value, m.content) for m in messages], [("user", "hello"), ("assistant", "answer")])
