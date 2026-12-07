#!/usr/bin/env python3
"""Antigravity identity reports. No credentials, turn-end guesses or inbox drain."""

import json
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))


def main():
    uid = os.environ.get("CM_TUI_SESSION_ID")
    if not uid or os.environ.get("CM_AGENT_ENGINE") != "antigravity":
        return
    try:
        payload = json.loads(sys.stdin.read(256 * 1024))
        if not isinstance(payload, dict):
            return
        # CM uid and hook fields are routing hints only. The daemon authenticates
        # this synchronous socket peer against the launched agy incarnation,
        # its owned conversation descriptor and root metadata. No client clock.
        fields = ("conversationId", "transcriptPath", "workspacePaths", "modelName",
                  "rootConversationId", "agentId", "isSubagent", "fullyIdle",
                  "terminationReason")
        body = {key: payload[key] for key in fields if key in payload}
        conversation = os.environ.get("ANTIGRAVITY_CONVERSATION_ID")
        if conversation and conversation != body.get("conversationId"):
            return
        from mcp_server import control_client
        control_client.call("session.agent_report", {
            "session_uid": uid, "kind": "antigravity_hook",
            "event": sys.argv[1], "payload": body,
        }, timeout=3.0)
    except Exception:  # noqa: BLE001, S110 - telemetry must never block the CLI
        # A report failure must not turn a hook into a permission decision.
        pass


if __name__ == "__main__":
    main()
