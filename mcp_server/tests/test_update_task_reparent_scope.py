"""`update_task(parent_task_id=...)` on the direct-API route.

The cli-routed branch writes straight to the planning API, so it never
passed through the daemon's descendant-scope check: an agent could move a
foreign task into its own tree, or hang its tasks under someone else's. A
reparent now asks the daemon (`task.scope_check`) first: both the task and
its new parent must be in the caller's tree (or the caller is global), and
an unanswerable check refuses the move.
"""

from __future__ import annotations

import asyncio
import unittest
from unittest import mock


class _FakeClient:
    def __init__(self):
        self.updates: list = []

    def update_task(self, task_id, **fields):
        self.updates.append((task_id, fields))
        return {"id": task_id, **fields}


class UpdateTaskReparentScopeTests(unittest.TestCase):
    def setUp(self):
        from mcp_server import control_client
        control_client._task_scope_brains.clear()
        control_client._task_scope_modes.clear()

    def _run(self, in_scope, **kwargs):
        from mcp_server import server, control_client

        client = _FakeClient()
        calls: list = []

        def fake_call(method, params, **_kw):
            calls.append((method, params))
            if isinstance(in_scope, Exception):
                if method == "task.object_scope_check":
                    raise control_client.TransportError(str(in_scope))
                raise in_scope
            return {"global": False, "in_scope": in_scope}

        with mock.patch.object(server, "PlanningClient", return_value=client), \
                mock.patch.object(control_client, "call", side_effect=fake_call):
            try:
                result = server.update_task(**kwargs)
            except ValueError as exc:
                return None, str(exc), client, calls
        return result, None, client, calls

    def test_reparent_into_a_foreign_tree_is_refused(self):
        _, err, client, calls = self._run(
            {"sub-a": True, "foreign": False}, task_id="sub-a", parent_task_id="foreign"
        )
        self.assertIn("foreign not the caller's task", err)
        self.assertEqual(client.updates, [], "the API is never written")
        self.assertEqual(calls[-1], ("task.scope_check", {"task_ids": ["sub-a", "foreign"]}))

    def test_pulling_a_foreign_task_in_is_refused(self):
        _, err, client, _ = self._run(
            {"foreign": False, "orch": True}, task_id="foreign", parent_task_id="orch"
        )
        self.assertIn("foreign", err)
        self.assertEqual(client.updates, [])

    def test_a_move_within_the_tree_goes_through(self):
        result, err, client, _ = self._run(
            {"sub-a": True, "sub-b": True}, task_id="sub-a", parent_task_id="sub-b"
        )
        self.assertIsNone(err)
        self.assertEqual(client.updates, [("sub-a", {"parent_task_id": "sub-b"})])
        self.assertEqual(result["id"], "sub-a")

    def test_an_unanswerable_check_refuses(self):
        _, err, client, _ = self._run(
            RuntimeError("no daemon"), task_id="sub-a", parent_task_id="sub-b"
        )
        self.assertIn("scope check unavailable", err)
        self.assertEqual(client.updates, [])

    def test_detach_and_other_fields_need_no_check(self):
        _, err, client, calls = self._run({}, task_id="sub-a", parent_task_id="null", name="x")
        self.assertIsNone(err)
        self.assertEqual(calls, [("task.object_scope_check", {"task_id": "sub-a", "parent_task_id": None})])
        self.assertEqual(client.updates, [("sub-a", {"name": "x", "parent_task_id": None})])

    def test_detach_both_links_without_other_edits(self):
        # Exercise FastMCP's argument decoding, which can turn "null" into
        # None before the Python tool sees it.
        from mcp_server import server, control_client

        client = _FakeClient()
        with mock.patch.object(server, "PlanningClient", return_value=client), \
                mock.patch.object(control_client, "call", return_value={"task_object_scope": "shadow"}):
            asyncio.run(server.mcp.call_tool("update_task", {
                "task_id": "sub-a", "parent_task_id": ":detach", "initiative_id": ":detach",
            }))
        self.assertEqual(client.updates, [
            ("sub-a", {"parent_task_id": None, "initiative_id": None})
        ])

    def test_absent_links_remain_untouched(self):
        _, err, client, _ = self._run({}, task_id="sub-a", name="x")
        self.assertIsNone(err)
        self.assertEqual(client.updates, [("sub-a", {"name": "x"})])

    def test_direct_shadow_and_old_brain_keep_existing_non_reparent_allow(self):
        from mcp_server import server, control_client
        for scope in ({"task_object_scope": "shadow", "allowed": True},
                      control_client.ControlError("unknown_method", "old brain"),
                      control_client.TransportError("daemon unreachable")):
            client = _FakeClient()
            with mock.patch.object(server, "PlanningClient", return_value=client), \
                    mock.patch.object(control_client, "call", side_effect=scope if isinstance(scope, Exception) else None,
                                      return_value=scope):
                server.update_task(task_id="foreign", name="changed")
            self.assertEqual(len(client.updates), 1)

    def test_direct_item_denial_never_writes_and_item_reparent_can_cross_task_tree(self):
        from mcp_server import server, control_client
        client = _FakeClient()
        with mock.patch.object(server, "PlanningClient", return_value=client), \
                mock.patch.object(control_client, "call", return_value={
                    "task_object_scope": "item", "allowed": False, "error": "outside_item_scope"}):
            with self.assertRaisesRegex(ValueError, "outside_item_scope"):
                server.update_task(task_id="foreign", name="changed")
        self.assertEqual(client.updates, [])
        with mock.patch.object(server, "PlanningClient", return_value=client), \
                mock.patch.object(control_client, "call", return_value={
                    "task_object_scope": "item", "allowed": True}) as call:
            server.update_task(task_id="foreign", parent_task_id="other-held")
        self.assertEqual(len(client.updates), 1)
        self.assertEqual(call.call_count, 1, "item authority replaces the old reparent guard")

    def test_direct_item_denial_stays_denied_when_next_auth_call_times_out(self):
        from mcp_server import server, control_client
        client = _FakeClient()
        with mock.patch.object(server, "PlanningClient", return_value=client), \
                mock.patch.object(control_client, "call", side_effect=[
                    {"daemon_id":"brain-a", "task_object_scope":"item", "allowed":False},
                    control_client.TransportError("timed out")]):
            with self.assertRaises(ValueError):
                server.update_task(task_id="foreign", name="first")
            with self.assertRaises(control_client.ControlError) as denied:
                server.update_task(task_id="foreign", name="retry")
        self.assertEqual(denied.exception.code, "conflict")
        self.assertIn("authorization check unavailable", str(denied.exception))
        self.assertEqual(client.updates, [])

    def test_registry_startup_structured_errors_use_legacy_unless_item_mode_was_seen(self):
        from mcp_server import server, control_client
        for code in ("unauthorized", "internal"):
            control_client._task_scope_brains.clear()
            control_client._task_scope_modes.clear()
            client = _FakeClient()
            with mock.patch.object(server, "PlanningClient", return_value=client), \
                    mock.patch.object(control_client, "call", side_effect=control_client.ControlError(code, "caller not registered yet")):
                server.update_task(task_id="foreign", name="legacy")
            self.assertEqual(len(client.updates), 1)
            with mock.patch.object(control_client, "call", return_value={
                    "daemon_id":"brain-a", "task_object_scope":"item", "allowed":False}):
                control_client.task_object_scope_check("foreign")
            with mock.patch.object(server, "PlanningClient", return_value=client), \
                    mock.patch.object(control_client, "call", side_effect=control_client.ControlError(code, "caller not registered yet")):
                with self.assertRaises(control_client.ControlError) as refused:
                    server.update_task(task_id="foreign", name="must refuse")
            self.assertEqual(refused.exception.code, "conflict")
            self.assertEqual(len(client.updates), 1)

    def test_direct_modes_are_per_brain_and_unknown_method_identifies_old_brain(self):
        from mcp_server import control_client
        from pathlib import Path
        with mock.patch.object(control_client, "resolve_socket_for_method", return_value=Path("/brain-a")), \
                mock.patch.object(control_client, "call", return_value={
                    "daemon_id":"brain-a", "task_object_scope":"item", "allowed":False}):
            control_client.task_object_scope_check("foreign")
        with mock.patch.object(control_client, "resolve_socket_for_method", return_value=Path("/brain-b")), \
                mock.patch.object(control_client, "call", side_effect=control_client.TransportError("down")):
            self.assertIsNone(control_client.task_object_scope_check("foreign"))
        with mock.patch.object(control_client, "resolve_socket_for_method", return_value=Path("/brain-a")), \
                mock.patch.object(control_client, "call", side_effect=control_client.ControlError("unknown_method", "old brain")):
            self.assertIsNone(control_client.task_object_scope_check("foreign"))
        with mock.patch.object(control_client, "resolve_socket_for_method", return_value=Path("/brain-a")), \
                mock.patch.object(control_client, "call", side_effect=control_client.TransportError("down")):
            self.assertIsNone(control_client.task_object_scope_check("foreign"))


if __name__ == "__main__":
    unittest.main()
