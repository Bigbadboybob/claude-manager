import unittest
import json
import tempfile
from pathlib import Path
from unittest.mock import patch

from mcp_server.native_codex import (
    apply_launch_model, apply_launch_permissions, launch_effort, launch_model, launch_permissions, require_launch_settings, split_args,
)

BYPASS = "--dangerously-bypass-approvals-and-sandbox"


class CodexResumeArgsTests(unittest.TestCase):
    def test_host_policy_is_explicit_and_invalid_policy_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp, patch(
            "mcp_server.native_codex.Path.home", return_value=Path(tmp)
        ):
            self.assertIsNone(launch_permissions())
            path = Path(tmp) / ".cm/codex-permissions.json"
            path.parent.mkdir()
            path.write_text(json.dumps({"mode": "full-access-auto-review"}))
            self.assertEqual(launch_permissions(), {
                "approvalPolicy": "on-request", "approvalsReviewer": "auto_review",
                "permissions": ":danger-full-access",
            })
            path.write_text(json.dumps({"mode": "full-access-no-review"}))
            self.assertEqual(launch_permissions(), {
                "approvalPolicy": "never", "approvalsReviewer": "user",
                "permissions": ":danger-full-access",
            })
            path.write_text('{"mode":"typo"}')
            with self.assertRaises(ValueError):
                launch_permissions()
            path.write_text('invalid JSON')
            with self.assertRaises(ValueError):
                launch_permissions()

    def test_opted_in_fresh_and_resume_policy_avoids_frontend_override(self):
        policy = {"approvalPolicy": "on-request", "approvalsReviewer": "auto_review",
                  "permissions": ":danger-full-access"}
        for args in ([BYPASS, "--no-alt-screen"],
                     ["resume", BYPASS, "--no-alt-screen", "saved-thread"],
                     ["resume", "--no-alt-screen", "saved-thread"]):
            with self.subTest(args=args):
                backend, frontend = split_args(args, policy)
                self.assertNotIn(BYPASS, frontend)
                self.assertNotIn('approval_policy="never"', backend)
                self.assertIn('approval_policy="on-request"', backend)
                self.assertIn('approvals_reviewer="auto_review"', backend)
                self.assertIn('sandbox_mode="danger-full-access"', backend)
                if args[0] == "resume":
                    self.assertEqual(frontend[-2:], ["resume", "saved-thread"])

    def test_explicit_thread_policy_replaces_saved_never_without_sandbox_conflict(self):
        original = {"threadId": "saved", "approvalPolicy": "never",
                    "sandbox": "workspace-write", "cwd": "/work", "model": "kept"}
        policy = {"approvalPolicy": "on-request", "approvalsReviewer": "auto_review",
                  "permissions": ":danger-full-access"}
        changed = apply_launch_permissions(original, policy)
        self.assertEqual(changed, {"threadId": "saved", "cwd": "/work", "model": "kept", **policy})
        self.assertEqual(original["sandbox"], "workspace-write")
        self.assertIs(apply_launch_permissions(original, None), original)

    def test_no_review_resume_preserves_frontend_compatibility_and_full_access(self):
        policy = {"approvalPolicy": "never", "approvalsReviewer": "user",
                  "permissions": ":danger-full-access"}
        backend, frontend = split_args(["resume", BYPASS, "--no-alt-screen", "saved-thread"], policy)
        self.assertEqual(frontend, ["--no-alt-screen", "-c", "check_for_update_on_startup=false", "resume", "saved-thread"])
        self.assertIn('approval_policy="never"', backend)
        self.assertIn('approvals_reviewer="user"', backend)
        self.assertNotIn('approvals_reviewer="auto_review"', backend)
        self.assertIn('sandbox_mode="danger-full-access"', backend)
        self.assertEqual(apply_launch_permissions({"threadId": "saved", "sandbox": "read-only"}, policy),
                         {"threadId": "saved", **policy})

    def test_fork_is_shaped_like_resume(self):
        # CM fork-into-a-task: `fork <id>` reaches the remote frontend as
        # a fork, never a resume, with no permission flag on the frontend.
        with patch("mcp_server.native_codex.os.getcwd", return_value="/work/fork with spaces"):
            backend, frontend = split_args(["fork", "-c", "x=1", "--no-alt-screen", "src-thread"])
        # The fork runs in its new worktree, never the source's directory.
        self.assertEqual(frontend, [
            "--no-alt-screen", "-c", "check_for_update_on_startup=false", "-c", 'tui.resume_cwd="current"',
            "--cd", "/work/fork with spaces", "fork", "src-thread",
        ])
        self.assertEqual(backend, ["-c", "x=1", "-c", "check_for_update_on_startup=false"])
        policy = {"approvalPolicy": "never", "approvalsReviewer": "user",
                  "permissions": ":danger-full-access"}
        backend, frontend = split_args(["fork", "src-thread"], policy)
        self.assertEqual(frontend[-2:], ["fork", "src-thread"])
        self.assertNotIn("resume", frontend)
        self.assertIn('sandbox_mode="danger-full-access"', backend)

    def test_fresh_session_retains_yolo_on_backend_and_frontend(self):
        backend, frontend = split_args([BYPASS, "--no-alt-screen"])
        self.assertEqual(backend, [
            "-c", 'approval_policy="never"',
            "-c", 'sandbox_mode="danger-full-access"',
            "-c", "check_for_update_on_startup=false",
        ])
        self.assertEqual(frontend, [BYPASS, "--no-alt-screen", "-c", "check_for_update_on_startup=false"])

    def test_remote_resume_inherits_permissions_with_old_or_new_viewer(self):
        for legacy in ([], [BYPASS]):
            with self.subTest(legacy=legacy):
                argv = ["resume", *legacy, "-c", "check_for_update_on_startup=false",
                        "-c", 'mcp_servers.claude-manager.command="launcher.sh"',
                        "--no-alt-screen", "saved-thread"]
                original = list(argv)
                backend, frontend = split_args(argv)
                self.assertEqual(argv, original)
                self.assertEqual(backend, [
                    "-c", "check_for_update_on_startup=false",
                    "-c", 'mcp_servers.claude-manager.command="launcher.sh"',
                    "-c", "check_for_update_on_startup=false",
                ])
                self.assertEqual(frontend, ["--no-alt-screen", "-c", "check_for_update_on_startup=false", "resume", "saved-thread"])

    def test_model_reaches_frontend_backend_and_thread_requests(self):
        for argv in ([BYPASS, "--no-alt-screen", "-m", "gpt-6-luna"],
                     ["resume", "--no-alt-screen", "-m", "gpt-6-luna", "saved-thread"]):
            with self.subTest(argv=argv):
                backend, frontend = split_args(argv)
                self.assertEqual(launch_model(argv), "gpt-6-luna")
                self.assertIn('model="gpt-6-luna"', backend)
                self.assertEqual(backend[backend.index("-m") + 1], "gpt-6-luna")
                self.assertEqual(frontend[frontend.index("-m") + 1], "gpt-6-luna")
                if argv[0] == "resume":
                    self.assertEqual(frontend[-2:], ["resume", "saved-thread"])
        self.assertIsNone(launch_model([BYPASS]))
        self.assertEqual(launch_model(["--model=x1"]), "x1")
        params = {"threadId": "saved", "model": "gpt-6-astra"}
        self.assertEqual(apply_launch_model(params, "gpt-6-luna"),
                         {"threadId": "saved", "model": "gpt-6-luna"})
        self.assertEqual(params["model"], "gpt-6-astra", "the request is copied, not mutated")
        self.assertIs(apply_launch_model(params, None), params)

    def test_launcher_refuses_unpinned_model_or_effort(self):
        effort = ["-c", 'model_reasoning_effort="high"']
        with self.assertRaisesRegex(ValueError, "explicit model and effort"):
            require_launch_settings([BYPASS, *effort])
        with self.assertRaisesRegex(ValueError, "explicit model and effort"):
            require_launch_settings([BYPASS, "-m", "gpt-6-luna"])
        self.assertEqual(require_launch_settings([BYPASS, "-m", "gpt-6-luna", *effort]), ("gpt-6-luna", "high"))

    def test_effort_reaches_frontend_backend_and_thread_requests(self):
        effort = ["-c", 'model_reasoning_effort="xhigh"']
        cases = (
            [BYPASS, "--no-alt-screen", "-m", "gpt-6-luna", *effort],
            ["resume", "--no-alt-screen", "-m", "gpt-6-luna", *effort, "saved-thread"],
            ["fork", "--no-alt-screen", "-m", "gpt-6-luna", *effort, "src-thread"],
        )
        for argv in cases:
            with self.subTest(argv=argv[0]), patch(
                "mcp_server.native_codex.os.getcwd", return_value="/work/fork"
            ):
                backend, frontend = split_args(argv)
                self.assertEqual(launch_effort(argv), "xhigh")
                self.assertEqual(launch_model(argv), "gpt-6-luna")
                # Both sides: the frontend sends each turn's effort from its
                # own config, the backend's default matches it.
                self.assertIn('model_reasoning_effort="xhigh"', backend)
                self.assertIn('model_reasoning_effort="xhigh"', frontend)
                self.assertIn('model="gpt-6-luna"', backend)
                self.assertEqual(backend[backend.index("-m") + 1], "gpt-6-luna")
                self.assertEqual(frontend[frontend.index("-m") + 1], "gpt-6-luna")
                if argv[0] in ("resume", "fork"):
                    self.assertEqual(frontend[-2:], [argv[0], argv[-1]])
        self.assertIsNone(launch_effort([BYPASS, "-c", "x=1"]))
        self.assertEqual(launch_effort(["-c", "model_reasoning_effort=low"]), "low")
        params = {"threadId": "saved", "config": {"x": 1}}
        self.assertEqual(
            apply_launch_model(params, "gpt-6-luna", "high"),
            {"threadId": "saved", "model": "gpt-6-luna",
             "config": {"x": 1, "model_reasoning_effort": "high"}},
        )
        self.assertEqual(params["config"], {"x": 1}, "the request is copied, not mutated")
        self.assertEqual(
            apply_launch_model({"config": None}, None, "low"),
            {"config": {"model_reasoning_effort": "low"}},
        )


if __name__ == "__main__":
    unittest.main()
