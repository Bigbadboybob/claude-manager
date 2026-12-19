"""Messaging tool contract and stable workflow identity; all RPCs are mocked."""
import asyncio
import copy
import json
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from unittest.mock import patch

from mcp_server import control_client, server


class MessagingToolsTests(unittest.TestCase):
    def test_successor_write_and_redirect_warning_survive_slim_view(self):
        warning = {"from": {"id": "old", "name": "Old"}, "to": {"id": "new", "name": "New"},
                   "note": {"untrusted_text": "Use New"}}
        with patch.object(server, "_chat_call", return_value={"redirected": warning}) as call:
            result = server.chat_people(action="successor", participant="Old", successor="New",
                                        note="Use New", request_id="replace")
        self.assertEqual(call.call_args.args[0], "people")
        self.assertEqual(call.call_args.args[1]["successor"], "New")
        self.assertEqual(result["redirected"], warning)
        with patch.object(server, "_chat_call", return_value={}) as call:
            server.chat_people(action="successor", participant="Old", clear=True, request_id="clear")
        self.assertTrue(call.call_args.args[1]["clear"])
        with patch.object(server, "_chat_call", return_value={"items": []}), \
                self.assertRaisesRegex(RuntimeError, "updated brain"):
            server.chat_people(action="successor", participant="Old", clear=True, request_id="old-brain")

    def test_socket_gap_has_unknown_outcome_and_preserves_id_in_both_views(self):
        notice = {"active": True, "kind": "brain_restart"}
        for view in ["slim", "full"]:
            with self.subTest(view=view), patch.object(server, "_local_deploy_notice", return_value=notice), \
                 patch.object(control_client, "call", side_effect=control_client.TransportError("io daemon.sock: EOF")) as call:
                result = server.chat_send("hello", "keep-id", channel="general", view=view)
            call.assert_called_once()
            self.assertEqual(result["status"], "temporarily_unavailable")
            self.assertEqual(result["delivery_status"], "unknown")
            self.assertEqual(result["request_id"], "keep-id")
            self.assertNotIn("event_id", result)

    def test_socket_error_without_marker_and_nontransport_errors_stay_errors(self):
        cases = [
            (None, control_client.TransportError("io daemon.sock: EOF")),
            ({"active": True}, control_client.ControlError("unauthorized", "bad token")),
            ({"active": True}, control_client.TransportError("malformed response: bad JSON")),
        ]
        for notice, error in cases:
            with self.subTest(error=str(error)), patch.object(server, "_local_deploy_notice", return_value=notice), \
                 patch.object(control_client, "call", side_effect=error), self.assertRaises(type(error)):
                server.chat_open()

    def test_local_marker_must_be_active_recent_and_from_pinned_root(self):
        now = datetime.now(UTC)
        with tempfile.TemporaryDirectory() as root, \
             patch.object(control_client, "resolve_socket_for_method", return_value=Path(root) / "daemon.sock"), \
             patch.object(server.Path, "home", return_value=Path(root)):
            path = Path(root) / "maintenance.json"
            record = {"active": True, "kind": "brain_restart", "socket_path": str(Path(root) / "daemon.sock"),
                      "started_at": (now - timedelta(minutes=1)).isoformat(),
                      "expect_until": (now + timedelta(minutes=2)).isoformat()}
            path.write_text(json.dumps(record))
            self.assertEqual(server._local_deploy_notice(), record)
            for change in [{"active": False}, {"expect_until": (now - timedelta(minutes=16)).isoformat()},
                           {"started_at": (now + timedelta(minutes=1)).isoformat()}, {"kind": "unknown"},
                           {"socket_path": "/some/other/daemon.sock"}]:
                path.write_text(json.dumps(record | change))
                self.assertIsNone(server._local_deploy_notice())
            path.write_text("invalid JSON")
            self.assertIsNone(server._local_deploy_notice())

    def test_definitive_deploy_refusal_and_sync_notice_survive_slim_projection(self):
        refusal = {"status": "temporarily_unavailable", "delivery_status": "not_sent", "request_id": "id",
                   "retry_after_seconds": 30, "notice": {"kind": "brain_restart"}}
        with patch.object(control_client, "call", return_value=refusal):
            result = server.chat_send("hi", "id", channel="general")
            self.assertEqual(result["notice"], refusal["notice"])
            self.assertEqual(result["delivery_status"], "not_sent")
        sync = {"enabled": True, "connected": False, "error": "hub_restarting_for_deploy",
                "notice": {"message": "hub restarting for deploy"}, "diagnostic_error": "storage_error: Broken pipe"}
        with patch.object(control_client, "call", return_value={"sync": sync, "replication": "pending_sync", "event_id": "real-id"}):
            result = server.chat_send("hi", "id", channel="general")
        self.assertEqual(result["replication"], "pending_sync")
        self.assertEqual(result["sync"]["notice"], sync["notice"])
        self.assertNotIn("diagnostic_error", result["sync"])

    def test_startup_retry_preserves_request_until_ready(self):
        for code, message in [("conflict", "messaging_starting: retry shortly"),
                              ("messaging_starting", "retry shortly")]:
            with self.subTest(code=code):
                error = control_client.ControlError(code, message)
                with patch.object(control_client, "call", side_effect=[error, error, {}]) as call, \
                     patch.object(server.time, "sleep") as sleep:
                    server.chat_send("Same body", "same-request", channel="general",
                                     origin_daemon_id="home", mentions=["peer"])
                self.assertEqual(call.call_count, 3)
                self.assertTrue(all(c == call.call_args_list[0] for c in call.call_args_list))
                self.assertEqual(call.call_args.args[1]["request_id"], "same-request")
                self.assertEqual(call.call_args.args[1]["body"], "Same body")
                self.assertEqual([c.args[0] for c in sleep.call_args_list], [0.25, 0.5])

    def test_startup_retry_stops_at_deadline_and_keeps_error(self):
        clock = [0.0]
        error = control_client.ControlError("conflict", "messaging_starting: retry shortly")
        def sleep(delay):
            self.assertGreater(delay, 0)
            self.assertLessEqual(delay, 2.0)
            clock[0] += delay
        with patch.object(control_client, "call", side_effect=error) as call, \
             patch.object(server.time, "monotonic", side_effect=lambda: clock[0]), \
             patch.object(server.time, "sleep", side_effect=sleep):
            with self.assertRaises(control_client.ControlError) as raised:
                server.chat_open()
        # The raw startup refusal reads as a plain explanation and retry hint.
        self.assertEqual(raised.exception.code, "messaging_starting")
        self.assertEqual(raised.exception.message,
                         "CM messaging on this host is still starting, likely during a CM restart. "
                         "Nothing was sent; retry the same request (same request_id) in about 30 seconds.")
        self.assertEqual(clock[0], 30.0)
        self.assertGreater(call.call_count, 1)

    def test_startup_refusal_uses_the_daemons_starting_line(self):
        error = control_client.ControlError("conflict", "messaging_starting: retry shortly")
        lines = [
            ("CM redeploy in progress since 16:26Z (expected until ~16:35Z): CM messaging on this host is still "
             "starting. Nothing was sent; retry the same request (same request_id) in about 30 seconds.", True),
            ("CM messaging on this host failed to start (still not open after 10 minutes), so nothing can be sent "
             "from here; this is a local problem, not the hub. Tell Swarm-Coord.", True),
            # Never relay a "sends are saved" line for a refused send.
            ("CM messaging hub is restarting or unreachable: sends are saved locally …", False),
        ]
        for note, verbatim in lines:
            clock = [0.0]
            def call(method, params=None, **_):
                if method == "ping":
                    return {"pong": True, "maintenance": note}
                raise error
            def sleep(delay):
                clock[0] += delay
            with self.subTest(note=note), patch.object(control_client, "call", side_effect=call), \
                 patch.object(server.time, "monotonic", side_effect=lambda: clock[0]), \
                 patch.object(server.time, "sleep", side_effect=sleep):
                with self.assertRaises(control_client.ControlError) as raised:
                    server.chat_send("hi", "r-1", channel="general")
            self.assertEqual(raised.exception.message, note if verbatim else server._MESSAGING_STARTING)

    def test_the_maintenance_line_reaches_every_chat_tool_and_ping(self):
        note = "CM messaging hub is restarting or unreachable: sends are saved locally …"
        sync = {"enabled": True, "connected": False, "error": "storage_error: Broken pipe", "pending": 1}
        responses = {
            "messaging.send": {"event": {"id": "e1", "created_at": "t", "data": {}}, "sync": sync, "maintenance": note},
            "messaging.read": {"items": [], "next_cursor": None, "receipt": {}, "maintenance": note},
            "messaging.open": {"actor_id": "agent:x:a", "maintenance": note},
            "ping": {"pong": True, "maintenance": note},
        }
        with patch.object(control_client, "call", side_effect=lambda m, p=None, **_: copy.deepcopy(responses[m])):
            self.assertEqual(server.chat_send("hi", "r-2", channel="general")["maintenance"], note)
            self.assertEqual(server.chat_send("hi", "r-3", channel="general", view="full")["maintenance"], note)
            self.assertEqual(server.chat_read(channel="general")["maintenance"], note)
            self.assertEqual(server.chat_read(channel="general", view="full")["maintenance"], note)
            self.assertEqual(server.chat_open()["maintenance"], note)
            self.assertEqual(server.ping()["maintenance"], note)

    def test_only_startup_refusal_is_retried(self):
        for error in [control_client.ControlError("conflict", "name_revision_conflict: stale"),
                      control_client.ControlError("outcome_unknown", "retry same request"),
                      control_client.TransportError("connection closed")]:
            with self.subTest(error=error), \
                 patch.object(control_client, "call", side_effect=error) as call, \
                 patch.object(server.time, "sleep") as sleep:
                with self.assertRaises(type(error)) as raised:
                    server.chat_open()
                self.assertIs(raised.exception, error)
                call.assert_called_once()
                sleep.assert_not_called()

    def test_rename_waits_for_messaging_startup(self):
        error = control_client.ControlError("conflict", "messaging_starting: retry shortly")
        with patch.object(control_client, "call", side_effect=[error, {}]) as call, \
             patch.object(server.time, "sleep"):
            server.chat_rename("Scout", 2, "rename-request", origin_daemon_id="home")
        self.assertEqual(call.call_args_list[0], call.call_args_list[1])
        self.assertEqual(call.call_args.args[0], "session.set_name")

    def test_react_routes_to_daemon_and_preserves_retry_identity(self):
        params = dict(message_id="host:message", emoji="✅", request_id="react-1",
                      remove=False, origin_daemon_id="host")
        with patch.object(control_client, "call", return_value={"reactions": {}}) as call:
            server.chat_react(**params)
            first = copy.deepcopy(call.call_args.args)
            server.chat_react(**params)
            self.assertEqual(call.call_args.args, first)
            self.assertEqual(call.call_args.args, ("messaging.react", params))
            self.assertIn("messaging.react", control_client.DAEMON_METHODS)

    def test_read_flags_and_reactions_survive_slim_projection(self):
        result = {"items": [{"id": "m", "actor": {"name": "Scout"}, "body": "hi",
                             "read": True, "reactions": {"✅": {"count": 1, "names": ["Owner"], "mine": True}}}],
                  "read_cursor": {"logical_time": "9", "event_id": "m"}}
        with patch.object(control_client, "call", return_value=result) as call:
            read = server.chat_read(inbox=True, mentions_only=True, mark_read=False)
            self.assertTrue(call.call_args.args[1]["mentions_only"])
            self.assertFalse(call.call_args.args[1]["mark_read"])
            self.assertEqual(read["items"][0]["reactions"], result["items"][0]["reactions"])
            self.assertTrue(read["items"][0]["read"])
            self.assertEqual(read["read_cursor"], result["read_cursor"])

    def test_chat_deadline_allows_daemon_timeout_to_reach_caller(self):
        error = control_client.ControlError("outcome_unknown", "retry the same request ID")
        with patch.object(control_client, "call", side_effect=error) as call:
            with self.assertRaises(control_client.ControlError) as raised:
                server.chat_send("Ready.", "same-request", channel="general")
            self.assertIs(raised.exception, error)
            self.assertGreater(call.call_args.kwargs["timeout"], 30.0)
            self.assertEqual(call.call_args.args[1]["request_id"], "same-request")

    def test_rename_uses_authenticated_identity_and_preserves_retry_and_revision(self):
        with patch.object(control_client, "call", return_value={"name": "health-triage-orchestrator"}) as call:
            params = dict(name="health-triage-orchestrator", expected_name_revision=4,
                          request_id="rename-1", origin_daemon_id="home")
            result = server.chat_rename(**params)
            self.assertEqual(call.call_args.args, ("session.set_name", params))
            self.assertIn("session.set_name", control_client.DAEMON_METHODS)
            self.assertEqual(result["name"], params["name"])
            server.chat_rename(**params)
            self.assertEqual(call.call_args.args, ("session.set_name", params))
            params.pop("origin_daemon_id")
            server.chat_rename(**params)
            self.assertEqual(call.call_args.args, ("session.set_name", params))

    def test_six_tools_route_to_daemon_and_keep_retry_identity(self):
        with patch.object(control_client, "call", return_value={"ok": True}) as call:
            server.chat_send("Ready.", "same-request", channel="general", name="Scout", origin_daemon_id="home")
            first = copy.deepcopy(call.call_args.args)
            server.chat_send("Ready.", "same-request", channel="general", name="Scout", origin_daemon_id="home")
            self.assertEqual(call.call_args.args, first)
            self.assertNotIn("norms_seen", call.call_args.args[1])
            for fn, kwargs in [(server.chat_open, {}), (server.chat_read, {"dms": True, "time": {"since": "10m"}}),
                               (server.chat_dms, {"peer": "agent-id", "cursor": {"last": "id"}}),
                               (server.chat_people, {"query": "Scout"}), (server.chat_channels, {"action": "create", "path": "work/parser", "request_id": "channel"})]:
                fn(**kwargs)
                self.assertIn(call.call_args.args[0], control_client.DAEMON_METHODS)
                self.assertTrue(call.call_args.args[0].startswith("messaging."))
            with patch.dict("os.environ", {"CM_DAEMON_SOCKET": "/tmp/test-daemon", "CM_TUI_SOCKET": "/tmp/test-tui"}):
                self.assertEqual(str(control_client.resolve_socket_for_method("messaging.read")), "/tmp/test-daemon")

    def test_membership_and_mentions_keep_structured_fields_and_retry_identity(self):
        with patch.object(control_client, "call", return_value={"ok": True}) as call:
            server.chat_send("Plain @here text", "plain", channel="general")
            self.assertNotIn("mention_here", call.call_args.args[1])
            server.chat_send("Please check", "broadcast", channel="general",
                             mentions=["agent-id"], mention_here=True)
            first = copy.deepcopy(call.call_args.args)
            self.assertTrue(first[1]["mention_here"])
            self.assertEqual(first[1]["mentions"], ["agent-id"])
            server.chat_send("Please check", "broadcast", channel="general",
                             mentions=["agent-id"], mention_here=True)
            self.assertEqual(call.call_args.args, first)
            for action in ("join", "leave", "members"):
                server.chat_channels(action=action, path="work", request_id=action)
                self.assertEqual(call.call_args.args[0], "messaging.channels")
                self.assertEqual(call.call_args.args[1]["action"], action)
            server.chat_channels(joined_only=True, query="parser")
            self.assertTrue(call.call_args.args[1]["joined_only"])
            self.assertEqual(call.call_args.args[1]["query"], "parser")
            server.chat_channels(action="update", path="welcome", default_join=True,
                                 expected_revision="r1", request_id="defaults")
            self.assertTrue(call.call_args.args[1]["default_join"])

    def test_reply_leaves_the_parent_author_mention_to_the_daemon(self):
        sent = {"event_id": "e2", "conversation_id": "c", "replication": "local_only",
                "notification": [], "mentions_resolved": [
                    {"id": "agent:h:a", "name": "Lead", "source": "reply", "reply_to": "e1"}]}
        with patch.object(control_client, "call", return_value=sent) as call:
            result = server.chat_send("Mine", "reply-1", channel="general", reply_to="e1")
        params = call.call_args.args[1]
        self.assertEqual(call.call_args.args[0], "messaging.send")
        self.assertEqual(params["reply_to"], "e1")
        self.assertIsNone(params.get("mentions"))
        self.assertEqual(result["mentions_resolved"], sent["mentions_resolved"])
        self.assertIn("reply_to=<message id> notifies", server.chat_send.__doc__)

    def test_add_member_keeps_target_identity_and_idempotency_through_mcp(self):
        with patch.object(control_client, "call", return_value={"ok": True}) as call:
            params = dict(action="add_member", conversation="channel-id",
                          participant_id="agent:host:session", request_id="add-1",
                          origin_daemon_id="host")
            server.chat_channels(**params)
            first = copy.deepcopy(call.call_args.args)
            self.assertEqual(first[0], "messaging.channels")
            self.assertEqual(first[1]["participant_id"], params["participant_id"])
            self.assertEqual(first[1]["action"], "add_member")
            server.chat_channels(**params)
            self.assertEqual(call.call_args.args, first)
            server.chat_channels(action="join", path="work", request_id="self-join")
            self.assertNotIn("participant_id", call.call_args.args[1])

    def run_wait(self, binding, sessions):
        clock = [0.0]
        async def sleep(_):
            clock[0] += 5
        async def to_thread(fn, *args, **kwargs):
            return fn(*args, **kwargs)
        def call(method, params):
            if method == "get_workflow_state":
                return {"status": "active", "active_role": "worker", "iteration": 1, "role_sessions": {"worker": binding}}
            return sessions
        with patch.object(control_client, "call", side_effect=call), patch.object(server.time, "monotonic", side_effect=lambda: clock[0]), patch.object(server.asyncio, "sleep", sleep), patch.object(server.asyncio, "to_thread", to_thread):
            return asyncio.run(server.wait_for_workflow_stop("run", timeout_s=15, stuck_after_s=5))

    def test_workflow_wait_uses_uid_even_after_name_changes(self):
        result = self.run_wait({"session_label": "worker", "daemon_session_uid": "actual"}, [
            {"session_uid": "wrong", "label": "worker", "idle": False},
            {"session_uid": "actual", "label": "Parser Gardener", "idle": True},
        ])
        self.assertTrue(result["stuck"])

    def test_legacy_workflow_wait_resolves_run_role_and_reports_ambiguity(self):
        session = {"session_uid": "actual", "label": "Renamed", "workflow_run_id": "run", "workflow_role": "worker", "idle": True}
        self.assertTrue(self.run_wait({"session_label": "old"}, [session])["stuck"])
        result = self.run_wait({"session_label": "old"}, [session, {**session, "session_uid": "duplicate"}])
        self.assertTrue(result["timed_out"])
        self.assertIn("binding_warning", result["state"])

    def test_workflow_wait_counts_only_explicit_agent_idle_as_stuck(self):
        binding = {"daemon_session_uid": "actual"}
        for state in ("working", "working-background", "waiting-on-human", "errored", "unknown", "starting"):
            with self.subTest(state=state):
                result = self.run_wait(binding, [{"session_uid": "actual", "idle": True,
                                                "agent_state": {"state": state}}])
                self.assertTrue(result["timed_out"])
                self.assertFalse(result["stuck"])
        result = self.run_wait(binding, [{"session_uid": "actual", "idle": False,
                                        "agent_state": {"state": "idle"}}])
        self.assertTrue(result["stuck"], "explicit state wins over compatibility idle")

    def test_stop_hook_reports_continuation_for_inbox_work(self):
        from mcp_server.hooks import cm_stop_hook as hook
        import io
        with patch.object(hook, "_session_uid", return_value="a"), patch.object(hook, "_drain_inbox", return_value=["Wake"]), patch.object(hook, "_report_turn_ended") as report, patch("sys.stdin", io.StringIO("{}")), patch("sys.stdout", io.StringIO()):
            self.assertEqual(hook.main(), 0)
        from unittest.mock import ANY
        report.assert_called_once_with("a", None, continuing=True, payload={}, observed_at=ANY)

    def test_milestone_b_tools_keep_daemon_routing_and_explicit_acknowledgements(self):
        calls = [
            (server.chat_norms, {"action": "diff", "since": {"global": "r1"}, "cursor": {"token": "page", "offset": 5}}),
            (server.chat_norms, {"action": "read", "channel": "cm-general", "ack_revision": "r1"}),
            (server.chat_norms, {"action": "publish", "scope": "channel:cid", "text": "Use short claims.", "expected_revision": "r1", "summary": "Define claims", "request_id": "norms", "origin_daemon_id": "home"}),
            (server.chat_monitor, {"scope": {"dm": "agent-id"}, "request_id": "watch", "after": {"position": "42"}}),
            (server.chat_monitors, {"action": "ack", "monitor_id": "m1", "receipt": {"through": 42}, "request_id": "ack"}),
            (server.chat_follow, {"action": "set", "dnd": True, "expected_revision": 2, "request_id": "prefs"}),
        ]
        with patch.object(control_client, "call", return_value={"status": "conflict", "current_revision": "r2"}) as call:
            for function, kwargs in calls:
                result = function(**kwargs)
                method, params = copy.deepcopy(call.call_args.args)
                self.assertIn(method, control_client.DAEMON_METHODS)
                self.assertNotIn("from", params)
                self.assertNotIn("norms_seen", params)
                self.assertEqual(result["status"], "conflict")
                function(**kwargs)
                self.assertEqual(call.call_args.args, (method, params))
                self.assertFalse(any(v is None for v in params.values()))

    def test_b_defaults_do_not_force_expiry_or_owner_alerts(self):
        with patch.object(control_client, "call", return_value={}) as call:
            server.chat_monitor({"channel": "general"}, "watch")
            params = call.call_args.args[1]
            self.assertEqual(params["mode"], "once")
            self.assertFalse(params["include_self"])
            self.assertNotIn("notify", params)
            self.assertNotIn("expires_in", params)
            server.chat_norms(action="read", limit_chars=5)
            self.assertNotIn("ack_revision", call.call_args.args[1])

    def test_channel_policy_confirmation_is_forwarded(self):
        with patch.object(control_client, "call", return_value={}) as call:
            server.chat_monitor({"channel": "general"}, "watch", mode="continuous",
                                confirm=True, reason="incident")
            self.assertTrue(call.call_args.args[1]["confirm"])
            self.assertEqual(call.call_args.args[1]["reason"], "incident")
            server.chat_follow(action="set", scope={"channel": "*"}, wake=True,
                               confirm=True, reason="incident", request_id="follow")
            self.assertTrue(call.call_args.args[1]["confirm"])
            self.assertEqual(call.call_args.args[1]["reason"], "incident")

    def test_group_dm_recipients_pass_through_without_losing_retry_identity(self):
        with patch.object(control_client, "call", return_value={}) as call:
            for fn, kwargs in [(server.chat_open, {}), (server.chat_read, {}),
                               (server.chat_send, {"body": "Quick group reply", "request_id": "group-1"})]:
                fn(dm=["agent-a", "agent-b"], **kwargs)
                self.assertEqual(call.call_args.args[1]["dm"], ["agent-a", "agent-b"])

    def test_search_filters_and_cursor_pass_through_in_both_views(self):
        cursor = {"snapshot": {"position": 42}, "filter": "f", "search_sender": "agent:h:a"}
        result = {"items": [{"id": "m", "actor": {"name": "Scout"}, "body": "final verdict"}],
                  "next_cursor": cursor, "receipt": {"ids": ["m"]},
                  "search_truncated": True, "partial_scope": True, "indexing": True, "retry_after": 2}
        with patch.object(control_client, "call", return_value=result) as call:
            server.chat_read(channel="general")
            self.assertNotIn("sender", call.call_args.args[1])
            self.assertNotIn("query", call.call_args.args[1])
            for view in ("full", "slim"):
                page = server.chat_read(channel="gpu-utilization", sender="EP", query="final verdict",
                                        time={"since": "1d"}, cursor=cursor, view=view)
                params = call.call_args.args[1]
                self.assertEqual(params["sender"], "EP")
                self.assertEqual(params["query"], "final verdict")
                self.assertEqual(params["time"], {"since": "1d"})
                self.assertEqual(params["cursor"], cursor)
                self.assertEqual(page["next_cursor"], cursor)
                self.assertEqual(page["receipt"], result["receipt"])
                for key in ("search_truncated", "partial_scope", "indexing", "retry_after"):
                    self.assertEqual(page[key], result[key])

    def test_channel_admin_and_pin_tools_preserve_intent_and_use_daemon(self):
        with patch.object(control_client, "call", return_value={}) as call:
            server.chat_read(channel="general")
            self.assertNotIn("pinned_only", call.call_args.args[1])  # existing pagination filters survive an MCP reconnect
        calls = [
            (server.chat_channels, {"action": "create", "path": "work", "name": "Work board", "description": "Coordination", "allow_agent_edits": False, "admins": ["agent:a"], "request_id": "create"}),
            (server.chat_channels, {"action": "update", "conversation": "channel-id", "name": "Review", "expected_revision": "r1", "origin_daemon_id": "home", "request_id": "update"}),
            (server.chat_pins, {"action": "set", "channel": "work", "message_id": "message", "expected_revision": "r1", "request_id": "pin"}),
            (server.chat_pins, {"conversation": "group", "cursor": {"snapshot": "frozen"}}),
            (server.chat_read, {"channel": "work", "pinned_only": True}),
        ]
        with patch.object(control_client, "call", return_value={}) as call:
            for fn, kwargs in calls:
                fn(**kwargs)
                method, params = copy.deepcopy(call.call_args.args)
                self.assertIn(method, control_client.DAEMON_METHODS)
                for key, value in kwargs.items():
                    self.assertEqual(params[key], value)
                fn(**kwargs)
                self.assertEqual(call.call_args.args, (method, params))
