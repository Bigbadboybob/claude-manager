"""S8 additive create_subtask options and old-host compatibility."""
import unittest
from unittest import mock

from mcp_server import control_client, server


class SubtaskItems(unittest.TestCase):
    def test_options_and_legacy_fields_are_preserved(self):
        result = {"task_id": "child", "worktree_path": "/legacy", "base_sha": "abc",
                  "item": {"board": "work", "n": 4}, "launched": True,
                  "session_uid": "worker", "worker": {"worktree_path": "/member"}}
        with mock.patch.object(control_client, "call", return_value=result) as call:
            got = server.create_subtask("child", "brief", place=True, launch=True, base="main", worktree_mode="branch")
        self.assertEqual(got, result)
        self.assertEqual(call.call_args.args[0], "create_subtask")
        self.assertEqual(call.call_args.args[1], {"name": "child", "prompt": "brief", "worktree_mode": "branch",
                                               "place": True, "launch": True, "base": "main"})

    def test_opt_out_is_explicit_and_no_item_is_normal(self):
        result = {"task_id": "child", "item": None, "launched": False}
        with mock.patch.object(control_client, "call", return_value=result) as call:
            self.assertEqual(server.create_subtask("child", place=False), result)
        self.assertFalse(call.call_args.args[1]["place"])
        self.assertNotIn("placement_warning", result)

    def test_old_brain_keeps_task_and_reports_ignored_launch_and_base(self):
        with mock.patch.object(control_client, "call", return_value={"task_id": "legacy", "launched": False}):
            result = server.create_subtask("child", launch=True, base="main", worktree_mode="branch")
        self.assertEqual(result["task_id"], "legacy")
        self.assertIsNone(result["item"])
        self.assertIn("legacy create_subtask", result["placement_warning"])
        self.assertIn("no worker was started", result["placement_warning"])
        self.assertIn("IGNORED base", result["warning"])
