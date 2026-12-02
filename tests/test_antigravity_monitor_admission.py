"""Run on the Python runtime lane; cm-sessions only compiles this file."""
import os
import unittest
from unittest.mock import patch

from mcp_server import async_monitor, monitor, server


class AntigravityAdmissionTests(unittest.IsolatedAsyncioTestCase):
    async def test_final_and_turn_monitors_refuse_before_any_obligation(self):
        for until in ("final", "turn_end"):
            for edge in (True, False):
                with self.subTest(until=until, edge=edge), patch.dict(os.environ, {"CM_TUI_SESSION_ID": "caller"}), \
                     patch.object(async_monitor, "_MONITORS", {}), \
                     patch.object(monitor.control_client, "call", return_value={"engine": "antigravity", "state": "pending"}), \
                     patch.object(async_monitor, "persist_state") as persist, \
                     patch.object(async_monitor, "_capture_baseline") as baseline:
                    with self.assertRaises(async_monitor.RegistrationError) as error:
                        async_monitor.register_monitor(["agy"], until=until, edge=edge)
                    self.assertEqual(error.exception.code, "unsupported_engine")
                    self.assertEqual(async_monitor._MONITORS, {})
                    persist.assert_not_called()
                    baseline.assert_not_called()

    async def test_mixed_all_batch_cannot_partially_create_a_watch(self):
        with patch.dict(os.environ, {"CM_TUI_SESSION_ID": "caller"}), \
             patch.object(async_monitor, "_MONITORS", {}), \
             patch.object(monitor.control_client, "call", side_effect=[{"engine": "codex"}, {"engine": "antigravity"}]), \
             patch.object(async_monitor, "persist_state") as persist:
            with self.assertRaises(async_monitor.RegistrationError):
                async_monitor.register_monitor(["codex", "agy"], mode="all", until="final")
            persist.assert_not_called()
            self.assertEqual(async_monitor._MONITORS, {})

    async def test_session_and_batch_waits_refuse_pending_agy_immediately(self):
        with patch.object(monitor.control_client, "call", return_value={"engine": "antigravity", "state": "pending"}):
            for call in (
                server.wait_for_session_idle("agy"),
                server.wait_for_any_session_idle(["agy"]),
                monitor._monitor_sessions(["agy"], until="final"),
                server._await_reply("agy", engine="antigravity", transcript_path=None,
                                    anchor_cursor=None, generation=0, deadline=0, interval=1, grace=1),
            ):
                result = await call
                self.assertEqual(result["error"], "unsupported_engine")
                self.assertFalse(result["timed_out"])


if __name__ == "__main__":
    unittest.main()
