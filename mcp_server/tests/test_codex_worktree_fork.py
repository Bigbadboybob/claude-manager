"""CM startup forks must keep history and never open the parent as fallback."""

import json
import unittest
from unittest.mock import AsyncMock, patch

from mcp_server.native_codex import fork_frontend, split_args

SOURCE = "00000000-aaaa-4000-8000-000000000001"
CHILD = "00000000-aaaa-4000-8000-000000000002"
CWD = "/tmp/another worktree"
POLICY = {"approvalPolicy": "never", "approvalsReviewer": "user",
          "permissions": ":danger-full-access"}
ARGS = ["fork", "--no-alt-screen", "-m", "gpt-6.3-astra",
        "-c", 'model_reasoning_effort="xhigh"', SOURCE]


class WorktreeForkTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.backend = AsyncMock()
        self.parent = {"id": SOURCE, "cwd": "/source"}
        self.result = {
            "thread": {"id": CHILD, "forkedFromId": SOURCE, "path": "/sessions/child",
                       "cwd": CWD, "ephemeral": False},
            "model": "gpt-6.3-astra", "reasoningEffort": "xhigh",
            "cwd": CWD, "runtimeWorkspaceRoots": [CWD],
            "approvalPolicy": "never", "approvalsReviewer": "user",
            "sandbox": {"type": "dangerFullAccess"},
            "activePermissionProfile": {"id": ":danger-full-access"},
        }

    async def prepare(self, args=ARGS, policy=POLICY, error=None):
        self.backend.recv.side_effect = [
            json.dumps({"id": "cm-bootstrap-initialize", "result": {}}),
            json.dumps({"method": "startup/notification"}),
            json.dumps({"id": "cm-bootstrap-thread/read", "result": {"thread": self.parent}}),
            error if error is not None else json.dumps({
                "id": "cm-bootstrap-thread/fork", "result": self.result,
            }),
        ]
        with patch("mcp_server.native_codex.unix_connect") as connect, \
             patch("mcp_server.native_codex.os.getcwd", return_value=CWD):
            connect.return_value.__aenter__.return_value = self.backend
            _, frontend = split_args(args, policy)
            return await fork_frontend("/private", args, frontend, policy, "gpt-6.3-astra", "xhigh")

    def sent(self):
        return [json.loads(c.args[0]) for c in self.backend.send.await_args_list]

    async def test_one_fork_then_only_resume_new_child(self):
        frontend = await self.prepare()
        self.assertEqual(frontend, split_args(["resume", *ARGS[1:-1], CHILD], POLICY)[1])
        self.assertNotIn(SOURCE, frontend)
        calls = self.sent()
        self.assertEqual([c["method"] for c in calls],
                         ["initialize", "initialized", "thread/read", "thread/fork"])
        self.assertEqual(calls[2]["params"], {"threadId": SOURCE, "includeTurns": False})
        self.assertEqual(calls[3]["params"], {
            "threadId": SOURCE, "cwd": CWD, "runtimeWorkspaceRoots": [CWD],
            "model": "gpt-6.3-astra", "config": {"model_reasoning_effort": "xhigh"},
            "excludeTurns": True, "deferGoalContinuation": True,
        })

    async def test_no_bootstrap_for_normal_launch_resume_or_unmanaged_fork(self):
        for args, policy in [([], POLICY), (["resume", CHILD], POLICY), (ARGS, None)]:
            with patch("mcp_server.native_codex.os.getcwd", return_value=CWD):
                self.assertEqual(await self.prepare(args, policy), split_args(args, policy)[1])
        self.assertFalse(self.sent())

    async def test_same_directory_keeps_native_path(self):
        self.parent["cwd"] = CWD
        self.assertEqual((await self.prepare())[-2:], ["fork", SOURCE])
        self.assertEqual(self.sent()[-1]["method"], "thread/read")

    async def test_bad_source_never_forks(self):
        self.parent["id"] = CHILD
        with self.assertRaises(RuntimeError):
            await self.prepare()
        self.assertEqual(self.sent()[-1]["method"], "thread/read")

    async def test_lost_reply_or_refusal_never_retries(self):
        for error in (TimeoutError(), json.dumps({"id": "cm-bootstrap-thread/fork", "error": {}}),
                      json.dumps({"id": 8, "method": "item/permissions/requestApproval"})):
            self.backend.reset_mock()
            with self.assertRaises(RuntimeError):
                await self.prepare(error=error)
            self.assertEqual([c["method"] for c in self.sent()].count("thread/fork"), 1)

    async def test_unverified_child_never_reaches_terminal(self):
        for key, value in {"cwd": "/source", "runtimeWorkspaceRoots": [CWD, "/source"],
                           "model": "other", "reasoningEffort": "low", "approvalPolicy": "on-request",
                           "approvalsReviewer": "auto_review", "sandbox": {"type": "readOnly"},
                           "activePermissionProfile": None}.items():
            with self.subTest(key=key), patch.dict(self.result, {key: value}), self.assertRaises(RuntimeError):
                await self.prepare()
        for key, value in {"id": SOURCE, "forkedFromId": "wrong", "path": None,
                           "ephemeral": True, "cwd": "/source"}.items():
            with self.subTest(key=key), patch.dict(self.result["thread"], {key: value}), self.assertRaises(RuntimeError):
                await self.prepare()
