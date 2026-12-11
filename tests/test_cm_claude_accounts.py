"""Account switching must follow Claude Code's files and lock, and never leak tokens."""

import contextlib
import email.utils
from datetime import datetime, timezone
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import sqlite3
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/cm-claude-accounts"
loader = importlib.machinery.SourceFileLoader("cm_claude_accounts", str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
accounts = importlib.util.module_from_spec(spec)
sys.modules[loader.name] = accounts  # dataclasses resolve annotations through it
loader.exec_module(accounts)


# Every test class, including those that do not inherit Harness, shares this
# notifier sandbox. Unknown notification commands fail before any subprocess.
_notifier_dir = None
_notifier_paths = set()
_test_subprocess_paths = set()
_original_run = accounts.subprocess.run
_original_notify = accounts.notify
_original_launch_reset_sweep = accounts.launch_reset_sweep


def guarded_subprocess_run(argv, *args, **kwargs):
    command = argv[0] if isinstance(argv, (list, tuple)) and argv else argv
    if not isinstance(command, (str, os.PathLike)) or str(command) not in _test_subprocess_paths:
        raise AssertionError(f"tests must never invoke an unapproved subprocess: {command}")
    return _original_run(argv, *args, **kwargs)


def guarded_notify(state, paths, message, command):
    if str(command) not in _notifier_paths:
        raise AssertionError(f"test tried an unapproved notifier: {command}")
    return _original_notify(state, paths, message, command)


def setUpModule():
    global _notifier_dir, _notifier_patches
    _notifier_dir = tempfile.TemporaryDirectory(prefix="cm-accounts-notifier-")
    fake = Path(_notifier_dir.name) / "fake-notify"
    fake.write_text("#!/bin/sh\nexit 0\n")
    fake.chmod(0o700)
    _notifier_paths.add(str(fake))
    _test_subprocess_paths.add(str(fake))
    _notifier_patches = [mock.patch.object(accounts, "DEFAULT_NOTIFY", fake),
                         mock.patch.object(accounts, "notify", guarded_notify),
                         mock.patch.object(accounts.subprocess, "run", guarded_subprocess_run),
                         mock.patch.object(accounts.urllib.request, "urlopen",
                                           side_effect=accounts.urllib.error.URLError('test network disabled')),
                         mock.patch.object(accounts, "launch_reset_sweep")]
    for patch in _notifier_patches:
        patch.start()


def tearDownModule():
    for patch in reversed(_notifier_patches):
        patch.stop()
    _notifier_paths.clear()
    _test_subprocess_paths.clear()
    _notifier_dir.cleanup()


class NotifierGuardTests(unittest.TestCase):
    def test_real_notifier_cannot_be_invoked(self):
        self.assertNotEqual(Path(accounts.DEFAULT_NOTIFY).name, "cm-notify")
        with self.assertRaisesRegex(AssertionError, "unapproved notifier"):
            accounts.notify({}, None, "test", "/home/lucas/.cm/bin/cm-notify")
        with self.assertRaisesRegex(AssertionError, "unapproved subprocess"):
            accounts.subprocess.run(["/home/lucas/.cm/bin/cm-notify", "test"])
        with self.assertRaisesRegex(AssertionError, "unapproved subprocess"):
            accounts.subprocess.run(["/bin/sh", "-c", "/home/lucas/.cm/bin/cm-notify test"])


def login(tag, refresh_expires_in=30 * 86400):
    now_ms = int(time.time() * 1000)
    return {
        "accessToken": f"sk-ant-oat-ACCESS-{tag}",
        "refreshToken": f"sk-ant-ort-REFRESH-{tag}",
        "expiresAt": now_ms + 8 * 3600 * 1000,
        "refreshTokenExpiresAt": now_ms + refresh_expires_in * 1000,
        "scopes": ["user:inference"],
        "subscriptionType": "max",
        "rateLimitTier": "default_claude_max_20x",
    }


def profile(name):
    return {"accountUuid": f"{name}-uuid-0000", "emailAddress": f"{name}@example.com",
            "organizationUuid": f"{name}-org"}


class Harness(unittest.TestCase):
    """Fake Claude files and a fake Anthropic profile endpoint."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / ".claude").mkdir()
        self.paths = accounts.Paths(root / ".claude", root / ".claude.json", root / "store")
        self.mcp = {"some-server": {"accessToken": "mcp-secret"}}
        self.paths.claude_json.write_text(json.dumps({"numStartups": 7, "projects": {"x": 1}}))
        self.paths.claude_json.chmod(0o600)
        self.tokens = set()
        # Fake Anthropic profile endpoint: access token -> account uuid.
        self.anthropic = {}
        self.fetches = []

        def fetch(token):
            self.fetches.append([d.exists() for d in self.paths.refresh_locks])
            if token not in self.anthropic:
                raise accounts.AccountError("Anthropic rejected the current access token (HTTP 401)")
            return self.anthropic[token]

        self.enterContext(mock.patch.object(accounts, "fetch_account_uuid", side_effect=fetch))

    # Simulate Owner's /login: Claude Code writes both files.
    def do_login(self, name, tag=None):
        oauth = login(tag or name)
        self.tokens.update({oauth["accessToken"], oauth["refreshToken"]})
        self.anthropic[oauth["accessToken"]] = profile(name)["accountUuid"]
        creds = self.paths.credentials
        data = json.loads(creds.read_text()) if creds.exists() else {"mcpOAuth": self.mcp}
        data["claudeAiOauth"] = oauth
        creds.write_text(json.dumps(data))
        creds.chmod(0o600)
        cj = json.loads(self.paths.claude_json.read_text())
        cj["oauthAccount"] = profile(name)
        self.paths.claude_json.write_text(json.dumps(cj))

    # Simulate a session's token refresh: rotates both tokens, profile untouched.
    def session_refresh(self, tag, owner=None):
        data = json.loads(self.paths.credentials.read_text())
        data["claudeAiOauth"] = login(tag)
        if owner:
            self.anthropic[data["claudeAiOauth"]["accessToken"]] = profile(owner)["accountUuid"]
        self.tokens.update({data["claudeAiOauth"]["accessToken"], data["claudeAiOauth"]["refreshToken"]})
        self.paths.credentials.write_text(json.dumps(data))

    def run_cli(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stderr(err):
            code = accounts.main(list(argv), paths=self.paths, out=out)
        text = out.getvalue() + err.getvalue()
        for token in self.tokens | {"mcp-secret"}:
            self.assertNotIn(token, text)
        return code, text

    def live(self):
        return json.loads(self.paths.credentials.read_text())

    def live_email(self):
        return json.loads(self.paths.claude_json.read_text())["oauthAccount"]["emailAddress"]

    def state(self):
        return json.loads(self.paths.state.read_text())

    def capture_two(self):
        self.do_login("alice")
        self.assertEqual(self.run_cli("capture")[0], 0)
        self.do_login("bob")
        self.assertEqual(self.run_cli("capture")[0], 0)


class AccountsTests(Harness):
    def test_capture_saves_by_uuid_privately(self):
        self.do_login("alice")
        code, text = self.run_cli("capture")
        self.assertEqual(code, 0)
        self.assertIn("alice@example.com", text)
        saved = self.paths.accounts / "alice-uuid-0000.json"
        self.assertEqual(stat.S_IMODE(saved.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.paths.store.stat().st_mode), 0o700)
        record = json.loads(saved.read_text())
        self.assertEqual(record["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")
        self.assertNotIn("mcpOAuth", record)
        self.assertEqual(self.state()["active"], "alice-uuid-0000")

    def write_profile_of(self, name):
        cj = json.loads(self.paths.claude_json.read_text())
        cj["oauthAccount"] = profile(name)
        self.paths.claude_json.write_text(json.dumps(cj))

    def saved_refresh(self, name):
        record = json.loads((self.paths.accounts / f"{name}-uuid-0000.json").read_text())
        return record["claudeAiOauth"]["refreshToken"]

    def test_capture_trusts_tokens_not_a_lagging_profile(self):
        self.capture_two()
        self.write_profile_of("alice")  # tokens are bob's; the profile lags
        code, text = self.run_cli("capture")
        self.assertEqual(code, 0, text)
        self.assertIn("captured bob@example.com", text)
        self.assertIn("names another account", text)
        self.assertEqual(self.saved_refresh("alice"), "sk-ant-ort-REFRESH-alice")
        saved_bob = json.loads((self.paths.accounts / "bob-uuid-0000.json").read_text())
        self.assertEqual(saved_bob["oauthAccount"]["emailAddress"], "bob@example.com")

    def test_stale_profile_after_refresh_is_not_taken_as_a_login(self):
        # Review scenario 1: on bob, a session writes alice's profile back,
        # then bob's tokens rotate. Nothing may be saved under alice.
        self.capture_two()
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.assertEqual(self.run_cli("switch", "bob@example.com")[0], 0)
        self.write_profile_of("alice")
        self.session_refresh("bob-2", owner="bob")
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        self.assertRegex(text, r"switched bob@example\.com \S+ -> alice@example\.com")
        self.assertNotIn("already on", text)
        self.assertEqual(self.saved_refresh("alice"), "sk-ant-ort-REFRESH-alice")
        self.assertEqual(self.saved_refresh("bob"), "sk-ant-ort-REFRESH-bob-2")
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")
        self.assertNotIn("external-login", [h["event"] for h in self.state()["history"]])

    def test_profile_write_failure_still_records_the_switch(self):
        # Review scenario 2: the credentials changed, so state must follow
        # even if ~/.claude.json cannot be updated.
        self.capture_two()
        with mock.patch.object(accounts, "write_profile",
                               side_effect=accounts.AccountError("kept changing")):
            code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        self.assertIn("warning: login switched", text)
        self.assertEqual(self.state()["active"], "alice-uuid-0000")
        self.assertEqual(self.live_email(), "bob@example.com")  # display lags; harmless
        self.session_refresh("alice-2", owner="alice")
        self.assertEqual(self.run_cli("switch", "bob@example.com")[0], 0)
        self.assertEqual(self.saved_refresh("alice"), "sk-ant-ort-REFRESH-alice-2")
        self.assertEqual(self.saved_refresh("bob"), "sk-ant-ort-REFRESH-bob")

    def test_confirmation_runs_outside_the_lock_and_retries_after_a_refresh(self):
        self.capture_two()
        self.session_refresh("bob-3", owner="bob")
        self.fetches.clear()
        real = self.anthropic.copy()

        def refresh_during_fetch(token):
            self.fetches.append([d.exists() for d in self.paths.refresh_locks])
            if len(self.fetches) == 1:
                self.session_refresh("bob-4", owner="bob")  # lands mid-identification
            return {**real, **self.anthropic}[token]

        with mock.patch.object(accounts, "fetch_account_uuid", side_effect=refresh_during_fetch):
            code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        self.assertEqual(self.fetches, [[False, False], [False, False]])
        self.assertEqual(self.saved_refresh("bob"), "sk-ant-ort-REFRESH-bob-4")

    def test_expired_unmatched_login_is_refused_without_asking_anthropic(self):
        self.capture_two()
        self.session_refresh("bob-5", owner="bob")
        data = self.live()
        data["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) - 1000
        self.paths.credentials.write_text(json.dumps(data))
        before = self.paths.credentials.read_text()
        self.fetches.clear()
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 1)
        self.assertIn("access token has expired", text)
        self.assertEqual(self.fetches, [])
        self.assertEqual(self.paths.credentials.read_text(), before)

    def test_switch_swaps_in_place_and_keeps_other_secrets_and_settings(self):
        self.capture_two()
        inode = self.paths.credentials.stat().st_ino
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        live = self.live()
        self.assertEqual(live["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")
        self.assertEqual(live["mcpOAuth"], self.mcp)
        self.assertEqual(self.paths.credentials.stat().st_ino, inode)
        self.assertEqual(stat.S_IMODE(self.paths.credentials.stat().st_mode), 0o600)
        cj = json.loads(self.paths.claude_json.read_text())
        self.assertEqual(cj["oauthAccount"]["emailAddress"], "alice@example.com")
        self.assertEqual((cj["numStartups"], cj["projects"]), (7, {"x": 1}))
        self.assertEqual(self.state()["active"], "alice-uuid-0000")
        self.assertEqual(self.state()["history"][-1]["event"], "switch")

    def test_switch_writes_back_rotated_tokens_so_switching_back_works(self):
        self.capture_two()
        self.session_refresh("bob-2", owner="bob")  # saved copy is now stale
        self.assertEqual(self.run_cli("switch", "alice")[0], 0)  # accepts uuid prefix
        saved_bob = json.loads((self.paths.accounts / "bob-uuid-0000.json").read_text())
        self.assertEqual(saved_bob["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob-2")
        self.assertEqual(self.run_cli("switch", "bob@example.com")[0], 0)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob-2")

    def test_external_login_is_captured_not_overwritten(self):
        self.capture_two()
        self.do_login("carol")  # Owner ran /login outside the tool
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        saved = json.loads((self.paths.accounts / "carol-uuid-0000.json").read_text())
        self.assertEqual(saved["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-carol")
        self.assertRegex(text, r"switched carol@example\.com \S+ -> alice@example\.com")
        self.assertEqual(self.state()["history"][-2]["event"], "external-login")

    def test_unidentifiable_login_is_refused_and_nothing_changes(self):
        self.capture_two()
        self.session_refresh("mystery")
        cj = json.loads(self.paths.claude_json.read_text())
        del cj["oauthAccount"]
        self.paths.claude_json.write_text(json.dumps(cj))
        before = self.paths.credentials.read_text()
        state = json.loads(self.paths.state.read_text())
        state["active"] = None
        self.paths.state.write_text(json.dumps(state))
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 1)
        self.assertIn("cannot confirm which account", text)
        self.assertEqual(self.paths.credentials.read_text(), before)

    def test_expired_target_login_is_refused_and_marked(self):
        self.do_login("alice")
        self.run_cli("capture")
        record_path = self.paths.accounts / "alice-uuid-0000.json"
        record = json.loads(record_path.read_text())
        record["claudeAiOauth"]["refreshTokenExpiresAt"] = int(time.time() * 1000) - 1000
        record_path.write_text(json.dumps(record))
        self.do_login("bob")
        self.run_cli("capture")
        before = self.paths.credentials.read_text()
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 1)
        self.assertIn("has expired", text)
        self.assertEqual(self.paths.credentials.read_text(), before)
        self.assertTrue(json.loads(record_path.read_text())["needs_login"])
        self.assertIn("needs /login", self.run_cli("list")[1])

    def test_switch_holds_claude_code_refresh_lock_while_writing(self):
        self.capture_two()
        seen = []
        real = accounts.write_in_place

        def checking_write(path, data):
            seen.append([d.is_dir() for d in self.paths.refresh_locks])
            # A session trying to refresh now gets EEXIST, as with proper-lockfile.
            with self.assertRaises(FileExistsError):
                os.mkdir(self.paths.refresh_locks[0])
            real(path, data)

        with mock.patch.object(accounts, "write_in_place", checking_write):
            self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.assertEqual(seen, [[True, True]])
        self.assertFalse(any(d.exists() for d in self.paths.refresh_locks))

    def test_switch_waits_for_a_refreshing_session(self):
        self.capture_two()
        lock = self.paths.refresh_locks[0]
        os.mkdir(lock)

        def session_finishes_refresh():
            time.sleep(0.5)
            self.session_refresh("bob-3", owner="bob")
            os.rmdir(lock)

        worker = threading.Thread(target=session_finishes_refresh)
        worker.start()
        code, text = self.run_cli("switch", "alice@example.com")
        worker.join()
        self.assertEqual(code, 0, text)
        saved_bob = json.loads((self.paths.accounts / "bob-uuid-0000.json").read_text())
        self.assertEqual(saved_bob["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob-3")

    def test_busy_lock_times_out_without_changes(self):
        self.capture_two()
        os.mkdir(self.paths.refresh_locks[1])  # legacy lock held by a session
        before = self.paths.credentials.read_text()
        with mock.patch.object(accounts, "LOCK_WAIT_SECONDS", 0.3), \
                mock.patch.object(accounts.RefreshLock.__init__, "__defaults__", (0.3,)):
            code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 1)
        self.assertIn("refresh lock busy", text)
        self.assertEqual(self.paths.credentials.read_text(), before)
        # The current lock taken before the legacy one failed was released again.
        self.assertFalse(self.paths.refresh_locks[0].exists())

    def test_list_marks_active_and_hides_tokens(self):
        self.capture_two()
        code, text = self.run_cli("list")
        self.assertEqual(code, 0)
        lines = text.splitlines()
        self.assertTrue(any(l.startswith("* bob@example.com") for l in lines))
        self.assertTrue(any(l.startswith("  alice@example.com") for l in lines))

    def test_remove_refuses_active_account(self):
        self.capture_two()
        self.assertEqual(self.run_cli("remove", "bob@example.com")[0], 1)
        self.assertEqual(self.run_cli("remove", "alice@example.com")[0], 0)
        self.assertFalse((self.paths.accounts / "alice-uuid-0000.json").exists())



def iso_in(seconds):
    return datetime.fromtimestamp(time.time() + seconds, timezone.utc).isoformat().replace("+00:00", "Z")


def usage(*limits, five_hour=None):
    """The usage endpoint's shape (2026-11-07): a limits list; five_hour is
    null on plans without a 5-hour limit."""
    return {"five_hour": five_hour, "seven_day": None, "extra": {"ignored": True},
            "limits": [{"kind": kind, "group": scope or "all", "scope": scope, "percent": pct,
                        "is_active": active, "severity": "normal", "resets_at": iso_in(reset_in)}
                       for kind, scope, pct, reset_in, active in limits]}


WEEKLY_ONLY = usage(("weekly_all", None, 89, 3 * 86400, True),
                    ("weekly_scoped", "opus", 40, 3 * 86400, False))


class PollHarness(Harness):
    """Adds a fake usage endpoint and a real fake notifier script."""

    def setUp(self):
        super().setUp()
        root = self.paths.store.parent
        self.sent = root / "sent.txt"
        self.notifier = root / "notify.sh"
        self.notifier.write_text(f'#!/bin/sh\nprintf "%s|%s\\n" "$CM_NOTIFY_TAG" "$1" >> {self.sent}\n')
        self.notifier.chmod(0o700)
        _notifier_paths.add(str(self.notifier))
        _test_subprocess_paths.add(str(self.notifier))
        self.addCleanup(_notifier_paths.discard, str(self.notifier))
        self.addCleanup(_test_subprocess_paths.discard, str(self.notifier))
        self.usage = {}  # access token -> usage response
        self.usage_error = None
        self.usage_calls = []

        def fetch(token):
            self.usage_calls.append(token)
            if self.usage_error:
                raise self.usage_error
            if token not in self.usage:
                raise accounts.TokenRejected("Anthropic rejected the current access token (HTTP 401)")
            return self.usage[token]

        self.enterContext(mock.patch.object(accounts, "fetch_usage", side_effect=fetch))
        # Never reach Anthropic's token endpoint from a test.
        self.enterContext(mock.patch.object(accounts, "refresh_login",
                                            side_effect=accounts.AccountError("no token renewal in tests")))
        # Most tests read usage on every poll; UsageIntervalTests covers the cache.
        self.enterContext(mock.patch.object(accounts, "USAGE_INTERVAL_SECONDS", 0))

    def poll(self):
        return self.run_cli("poll", "--notify-command", str(self.notifier))

    def alerts(self):
        return self.sent.read_text().splitlines() if self.sent.exists() else []

    def live_token(self):
        return self.live()["claudeAiOauth"]["accessToken"]

    def assert_no_tokens_on_disk(self):
        for path in (self.paths.state, self.paths.store / "alerts.log", self.sent):
            if path.exists():
                data = path.read_bytes()
                for token in self.tokens:
                    self.assertNotIn(token.encode(), data, path)


def move(source, target):
    return f"login:{source}-uuid-0000:{source}-org>login:{target}-uuid-0000:{target}-org"


class AccountMoveApprovalTests(PollHarness):
    """A switch approves Claude Code's "session belongs to another account"
    move in ~/.claude.json, so running sessions are not stopped by the dialog."""

    def moves(self):
        return json.loads(self.paths.claude_json.read_text()).get("approvedAccountMoves")

    def test_switch_approves_the_move_before_the_tokens_change(self):
        self.capture_two()
        seen = []
        real = accounts.write_in_place

        def spy(path, data):
            if path == self.paths.credentials:
                seen.append(self.moves())
            return real(path, data)

        with mock.patch.object(accounts, "write_in_place", side_effect=spy):
            code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        self.assertEqual(seen, [{move("bob", "alice"): True}])
        cj = json.loads(self.paths.claude_json.read_text())
        self.assertEqual(cj["oauthAccount"]["emailAddress"], "alice@example.com")
        self.assertEqual((cj["numStartups"], cj["projects"]), (7, {"x": 1}))
        self.assertEqual(stat.S_IMODE(self.paths.claude_json.stat().st_mode), 0o600)
        self.assertEqual(self.state()["history"][-1]["moves_approved"], 1)

    def test_sources_include_logins_this_host_had_and_logins_already_approved(self):
        self.capture_two()
        cj = json.loads(self.paths.claude_json.read_text())
        cj["approvedAccountMoves"] = {move("carol", "bob"): True, "kept-as-is": False}
        self.paths.claude_json.write_text(json.dumps(cj))
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.assertEqual(self.moves(), {move("carol", "bob"): True, "kept-as-is": False,
                                        move("bob", "alice"): True, move("carol", "alice"): True})
        # bob's login leaves this host; sessions started under it still continue.
        (self.paths.accounts / "bob-uuid-0000.json").unlink()
        self.do_login("dave")
        self.assertEqual(self.run_cli("capture")[0], 0)
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        moves = self.moves()
        for source in ("bob", "carol", "dave"):
            self.assertIs(moves.get(move(source, "alice")), True, source)
        self.assertNotIn(move("alice", "alice"), moves)
        self.assertIn("login:bob-uuid-0000:bob-org", self.state()["known_logins"])

    def test_poll_restores_approvals_a_session_dropped(self):
        self.capture_two()
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.usage[self.live_token()] = WEEKLY_ONLY
        cj = json.loads(self.paths.claude_json.read_text())
        del cj["approvedAccountMoves"]  # a session wrote back its stale copy
        self.paths.claude_json.write_text(json.dumps(cj))
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertIn("approved account moves into alice@example.com", text)
        self.assertEqual(self.moves(), {move("bob", "alice"): True})
        mtime = self.paths.claude_json.stat().st_mtime_ns
        code, text = self.poll()
        self.assertNotIn("approved account moves", text)
        self.assertEqual(self.paths.claude_json.stat().st_mtime_ns, mtime)  # nothing to add, no write

    def test_setting_off_writes_nothing(self):
        self.capture_two()
        self.assertEqual(self.run_cli("config", "approve_account_moves", "false")[0], 0)
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.assertIsNone(self.moves())

    def test_unreadable_approvals_cost_a_warning_not_the_switch(self):
        self.capture_two()
        cj = json.loads(self.paths.claude_json.read_text())
        cj["approvedAccountMoves"] = ["not", "an", "object"]
        self.paths.claude_json.write_text(json.dumps(cj))
        code, text = self.run_cli("switch", "alice@example.com")
        self.assertEqual(code, 0, text)
        self.assertIn("could not pre-approve the account move", text)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")
        self.assertEqual(self.moves(), ["not", "an", "object"])

    def test_a_login_without_an_organization_is_skipped(self):
        self.do_login("alice")
        self.assertEqual(self.run_cli("capture")[0], 0)
        record_path = self.paths.accounts / "alice-uuid-0000.json"
        record = json.loads(record_path.read_text())
        del record["oauthAccount"]["organizationUuid"]
        record_path.write_text(json.dumps(record))
        self.do_login("bob")
        self.assertEqual(self.run_cli("capture")[0], 0)
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.assertIsNone(self.moves())


class PollTests(PollHarness):
    """poll reads only the live login, never refreshes, and alerts once."""

    def test_plan_without_a_5_hour_limit_is_read_from_the_limits_list(self):
        self.do_login("alice")
        self.run_cli("capture")
        self.usage[self.live_token()] = WEEKLY_ONLY
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        reading = self.state()["usage"]["alice-uuid-0000"]
        self.assertEqual([(l["kind"], l["scope"], l["percent"]) for l in reading["limits"]],
                         [("weekly_all", None, 89), ("weekly_scoped", "opus", 40)])
        self.assertEqual(self.alerts(), [])  # 89% < 90% weekly threshold
        code, text = self.run_cli("status")
        self.assertIn("week 89% (resets in 3.0d, binding)", text)
        self.assertIn("week:opus 40%", text)
        self.assertNotIn("5h", text)
        self.assertIn("last poll 0m ago: ok", text)

    def test_poll_keeps_the_active_accounts_recent_readings(self):
        self.do_login("alice")
        self.run_cli("capture")
        token = self.live_token()
        now = int(time.time())
        self.usage[token] = usage(("session", None, 50, 3600, True))
        self.poll()
        for age, percent in ((1500, 10), (700, 20), (120, 30)):
            state = self.state()
            state["usage"]["alice-uuid-0000"] = {
                "at": now - age, "limits": accounts.parse_limits(usage(("session", None, percent, 3600, True)))}
            self.paths.state.write_text(json.dumps(state))
            self.poll()
        recent = self.state()["usage_recent"]
        self.assertEqual(list(recent), ["alice-uuid-0000"])
        self.assertEqual([r["limits"][0]["percent"] for r in recent["alice-uuid-0000"]
                          if r["limits"][0]["percent"] != 50], [20, 30])

    def test_older_fixed_field_shape_still_parses(self):
        limits = accounts.parse_limits({"five_hour": {"utilization": 12, "resets_at": iso_in(600)},
                                        "seven_day": {"utilization": 50, "resets_at": None}})
        self.assertEqual([(l["kind"], l["percent"]) for l in limits],
                         [("session", 12), ("weekly_all", 50)])
        self.assertEqual(accounts.parse_limits({"limits": [{"kind": "x"}, "junk", {"percent": 3}]}), [])

    def test_threshold_alerts_once_per_reset_period(self):
        self.do_login("alice")
        self.run_cli("capture")
        token = self.live_token()
        self.usage[token] = usage(("session", None, 85, 3600, True), ("weekly_all", None, 50, 86400, False))
        self.poll()
        self.poll()
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn(f"{accounts.notify_tag()}|alice@example.com (alice-uu) is at 85% of its 5h limit",
                      self.alerts()[0])
        # A new 5-hour window is a new period: alert again.
        self.usage[token] = usage(("session", None, 81, 5 * 3600, True))
        self.poll()
        self.assertEqual(len(self.alerts()), 2)
        self.assert_no_tokens_on_disk()

    def test_thresholds_are_configurable(self):
        self.do_login("alice")
        self.run_cli("capture")
        state = self.state()
        state["config"] = {"thresholds": {"weekly": 85}}
        self.paths.state.write_text(json.dumps(state))
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.poll()
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("89% of its week limit", self.alerts()[0])

    def test_expired_access_token_is_skipped_without_any_request(self):
        self.do_login("alice")
        self.run_cli("capture")
        creds = self.live()
        creds["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) - 1000
        self.paths.credentials.write_text(json.dumps(creds))
        before = self.paths.credentials.read_text()
        self.fetches.clear()
        code, text = self.poll()
        self.assertEqual(code, 0)
        self.assertIn("skipped", text)
        self.assertEqual((self.usage_calls, self.fetches), ([], []))
        self.assertEqual(self.paths.credentials.read_text(), before)  # never refreshed
        self.assertEqual(self.state()["poll"]["reason"], "access token expired")

    def test_rejected_token_is_a_skip_not_a_failure(self):
        self.do_login("alice")
        self.run_cli("capture")
        for _ in range(4):
            self.assertEqual(self.poll()[0], 0)
        self.assertNotIn("failures", self.state()["poll"])
        self.assertEqual(self.alerts(), [])

    def test_a_session_refresh_is_saved_so_switch_can_identify_it_later(self):
        self.capture_two()
        self.run_cli("switch", "alice@example.com")
        self.session_refresh("alice-2", owner="alice")
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.fetches.clear()
        self.assertEqual(self.poll()[0], 0)
        # Confirmed with Anthropic outside Claude Code's lock, then saved.
        self.assertEqual(self.fetches, [[False, False]])
        saved = json.loads((self.paths.accounts / "alice-uuid-0000.json").read_text())
        self.assertEqual(saved["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice-2")
        # The token has since expired; switch identifies it by token, no network.
        creds = self.live()
        creds["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) - 1000
        self.paths.credentials.write_text(json.dumps(creds))
        saved["claudeAiOauth"]["expiresAt"] = creds["claudeAiOauth"]["expiresAt"]
        self.paths.accounts.joinpath("alice-uuid-0000.json").write_text(json.dumps(saved))
        code, text = self.run_cli("switch", "bob@example.com")
        self.assertEqual(code, 0, text)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")

    def test_poll_repairs_a_stale_profile(self):
        self.capture_two()
        self.run_cli("switch", "alice@example.com")
        cj = json.loads(self.paths.claude_json.read_text())
        cj["oauthAccount"] = profile("bob")  # a session wrote its old profile back
        self.paths.claude_json.write_text(json.dumps(cj))
        self.usage[self.live_token()] = WEEKLY_ONLY
        code, text = self.poll()
        self.assertIn("repaired the profile", text)
        self.assertEqual(self.live_email(), "alice@example.com")
        self.assertEqual(json.loads(self.paths.claude_json.read_text())["numStartups"], 7)

    def test_only_the_live_login_is_polled(self):
        self.capture_two()  # bob active; alice's saved token must never be used
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.usage["sk-ant-oat-ACCESS-alice"] = WEEKLY_ONLY
        self.poll()
        self.assertEqual(self.usage_calls, ["sk-ant-oat-ACCESS-bob"])
        code, text = self.run_cli("status")
        self.assertIn("no usage reading yet (read only while active)", text)

    def test_inactive_account_whose_reset_passed_shows_likely_refilled(self):
        self.capture_two()
        self.run_cli("switch", "alice@example.com")
        self.usage[self.live_token()] = usage(("weekly_all", None, 95, 1, True))
        self.poll()
        self.run_cli("switch", "bob@example.com")
        time.sleep(1.1)
        code, text = self.run_cli("status")
        alice = text.split("alice@example.com", 1)[1].splitlines()[1]
        self.assertIn("week 95% -> likely refilled", alice)

    def test_repeated_failures_alert_once_then_recovery_alerts(self):
        self.do_login("alice")
        self.run_cli("capture")
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.usage_error = accounts.AccountError("usage request failed (HTTP 500)")
        for _ in range(5):
            self.assertEqual(self.poll()[0], 1)
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("failed 3 times in a row: usage request failed (HTTP 500)", self.alerts()[0])
        self.assertIn("5 failures in a row", self.run_cli("status")[1])
        self.usage_error = None
        self.assertEqual(self.poll()[0], 0)
        self.assertIn("recovered after 5 failures", self.alerts()[1])

    def test_expired_saved_login_alerts_once(self):
        self.do_login("alice", tag="alice-old")
        self.run_cli("capture")
        saved = json.loads((self.paths.accounts / "alice-uuid-0000.json").read_text())
        saved["claudeAiOauth"]["refreshTokenExpiresAt"] = int(time.time() * 1000) - 1000
        self.paths.accounts.joinpath("alice-uuid-0000.json").write_text(json.dumps(saved))
        self.do_login("bob")
        self.run_cli("capture")
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.poll()
        self.poll()
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("alice@example.com (alice-uu) needs a new login", self.alerts()[0])

    def test_new_login_is_saved_when_anthropic_confirms_its_profile(self):
        self.capture_two()
        self.do_login("carol")  # /login without `capture`
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.assertEqual(self.poll()[0], 0)
        self.assertEqual(self.state()["active"], "carol-uuid-0000")
        self.assertTrue((self.paths.accounts / "carol-uuid-0000.json").exists())

    def test_unsaved_login_with_a_mismatched_profile_alerts_and_saves_nothing(self):
        self.capture_two()
        self.do_login("carol")
        cj = json.loads(self.paths.claude_json.read_text())
        cj["oauthAccount"] = profile("bob")
        self.paths.claude_json.write_text(json.dumps(cj))
        lock_held = []
        real_notify = accounts.notify

        def checking_notify(*a):
            lock_held.append(any(d.exists() for d in self.paths.refresh_locks))
            real_notify(*a)

        with mock.patch.object(accounts, "notify", checking_notify):
            self.assertEqual(self.poll()[0], 1)
            self.assertEqual(self.poll()[0], 1)
        self.assertEqual(lock_held, [False])  # never alerts inside Claude Code's lock
        self.assertFalse((self.paths.accounts / "carol-uuid-0000.json").exists())
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("account carol-uu, which is not saved", self.alerts()[0])

    def test_missing_notifier_logs_the_alert_and_status_says_so(self):
        self.do_login("alice")
        self.run_cli("capture")
        self.usage[self.live_token()] = usage(("session", None, 99, 600, True))
        self.notifier.unlink()
        self.assertEqual(self.poll()[0], 0)
        log = (self.paths.store / "alerts.log").read_text()
        self.assertIn("99% of its 5h limit", log)
        self.assertEqual(stat.S_IMODE((self.paths.store / "alerts.log").stat().st_mode), 0o600)
        self.assertIn("NOT delivered (notifier failed (FileNotFoundError))", self.run_cli("status")[1])
        self.assert_no_tokens_on_disk()

    def test_reset_time_jitter_does_not_repeat_an_alert(self):
        # Seen on the laptop 2026-11-09: 1794636000.02, then 1794635999.68.
        self.do_login("alice")
        self.run_cli("capture")
        token = self.live_token()
        for stamp in ("2030-11-14T06:00:00.020Z", "2030-11-14T05:59:59.680Z"):
            self.usage[token] = {"five_hour": None, "limits": [
                {"kind": "weekly_all", "group": "all", "scope": None, "percent": 96,
                 "is_active": True, "severity": "warning", "resets_at": stamp}]}
            self.poll()
        self.assertEqual(len(self.alerts()), 1)

    def test_model_scoped_limit_is_named_by_model(self):
        # weekly_scoped scope shape seen on the laptop 2026-11-09.
        self.do_login("alice")
        self.run_cli("capture")
        self.usage[self.live_token()] = {"five_hour": None, "limits": [
            {"kind": "weekly_scoped", "group": "model",
             "scope": {"model": {"id": None, "display_name": "Fable"}, "surface": None},
             "percent": 97, "is_active": False, "severity": "warning",
             "resets_at": iso_in(86400)}]}
        code, text = self.poll()
        self.assertIn("week:Fable 97%", text)
        self.assertIn("97% of its week:Fable limit", self.alerts()[0])
        self.assertIn("alice-uuid-0000:weekly_scoped:Fable:model", self.state()["limit_alerts"])
        self.assertNotIn("display_name", self.run_cli("status")[1])

    def test_undelivered_alert_is_retried_hourly_until_delivered(self):
        self.do_login("alice")
        self.run_cli("capture")
        self.usage[self.live_token()] = usage(("session", None, 90, 4 * 3600, True))
        hidden = self.notifier.with_suffix(".off")
        self.notifier.rename(hidden)
        log = self.paths.store / "alerts.log"
        self.poll()
        self.poll()
        self.assertEqual(len(log.read_text().splitlines()), 1)  # not every 5 minutes

        def age_alerts():
            state = self.state()
            for entry in state["limit_alerts"].values():
                entry["at"] -= 3601
            self.paths.state.write_text(json.dumps(state))

        age_alerts()
        self.poll()
        self.assertEqual(len(log.read_text().splitlines()), 2)
        self.assertEqual(self.alerts(), [])
        hidden.rename(self.notifier)
        age_alerts()
        self.poll()
        self.assertEqual(len(self.alerts()), 1)  # delivered now
        age_alerts()
        self.poll()
        self.assertEqual(len(self.alerts()), 1)  # and never again this period

    def test_rate_limit_backs_off_without_counting_a_failure(self):
        # Seen on the laptop 2026-11-09: HTTP 429 on the 7th call in ~30 min.
        self.do_login("alice")
        self.run_cli("capture")
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.usage_error = accounts.RateLimited("usage requests are rate limited (HTTP 429)")
        code, text = self.poll()
        self.assertEqual(code, 0)
        self.assertIn("no usage request for 15 min", text)
        self.usage_error = None
        for _ in range(3):  # inside the backoff: no request at all
            self.assertIn("backing off", self.poll()[1])
        self.assertEqual(len(self.usage_calls), 1)
        poll = self.state()["poll"]
        self.assertNotIn("failures", poll)
        self.assertEqual(self.alerts(), [])
        # Back off longer each time, and honor a longer Retry-After.
        self.usage_error = accounts.RateLimited("usage requests are rate limited (HTTP 429)")
        self.expire_backoff()
        self.assertIn("for 30 min", self.poll()[1])
        self.usage_error = accounts.RateLimited("rate limited (HTTP 429)", retry_after=3 * 3600)
        self.expire_backoff()
        self.assertIn("for 180 min", self.poll()[1])
        self.usage_error = None
        self.expire_backoff()
        self.assertEqual(self.poll()[0], 0)
        self.assertEqual(self.state()["poll"], {"at": mock.ANY, "ok": True, "account": "alice-uuid-0000"})

    def test_switch_clears_old_account_rate_limit_backoff_before_polling(self):
        self.capture_two()  # bob is active
        state = self.state()
        state["poll"] = {"at": int(time.time()), "ok": False, "skipped": True,
                          "reason": "usage requests are rate limited (HTTP 429)",
                          "rate_limited": 4, "backoff_until": int(time.time()) + 2 * 3600}
        self.paths.state.write_text(json.dumps(state))
        self.usage["sk-ant-oat-ACCESS-alice"] = WEEKLY_ONLY
        self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        self.assertNotIn("backoff_until", self.state()["poll"])
        self.assertNotIn("rate_limited", self.state()["poll"])
        self.usage_calls.clear()
        self.assertEqual(self.poll()[0], 0)
        self.assertEqual(self.usage_calls, ["sk-ant-oat-ACCESS-alice"])

    def test_rate_limit_backoff_still_holds_without_an_account_switch(self):
        self.do_login("alice")
        self.run_cli("capture")
        state = self.state()
        state["poll"] = {"at": int(time.time()), "ok": False, "skipped": True,
                          "reason": "usage requests are rate limited (HTTP 429)",
                          "rate_limited": 4, "backoff_until": int(time.time()) + 2 * 3600}
        self.paths.state.write_text(json.dumps(state))
        self.usage[self.live_token()] = WEEKLY_ONLY
        self.usage_calls.clear()
        code, text = self.poll()
        self.assertEqual(code, 0)
        self.assertIn("backing off", text)
        self.assertEqual(self.usage_calls, [])
        self.assertEqual(self.state()["poll"]["rate_limited"], 4)

    def expire_backoff(self):
        state = self.state()
        state["poll"]["backoff_until"] = int(time.time()) - 1
        self.paths.state.write_text(json.dumps(state))

    def test_rate_limited_profile_check_backs_off_too(self):
        self.do_login("alice")
        self.run_cli("capture")
        self.session_refresh("alice-2", owner="alice")
        with mock.patch.object(accounts, "fetch_account_uuid",
                               side_effect=accounts.RateLimited("profile requests are rate limited (HTTP 429)")):
            code, text = self.poll()
        self.assertEqual(code, 0)
        self.assertIn("backoff_until", self.state()["poll"])
        self.assertEqual(self.usage_calls, [])

    def test_retry_after_header_forms(self):
        self.assertEqual(accounts.parse_retry_after("120"), 120)
        self.assertIsNone(accounts.parse_retry_after(None))
        self.assertIsNone(accounts.parse_retry_after("soon"))
        future = email.utils.formatdate(time.time() + 600, usegmt=True)
        self.assertAlmostEqual(accounts.parse_retry_after(future), 600, delta=5)

    def test_failure_reason_reaches_the_journal(self):
        self.do_login("alice")
        self.run_cli("capture")
        self.usage_error = accounts.AccountError("usage request failed (HTTP 500)")
        code, text = self.poll()
        self.assertEqual(code, 1)
        self.assertIn("poll failed: usage request failed (HTTP 500)", text)

    def test_alerts_name_the_sending_host(self):
        with mock.patch.object(accounts.socket, "gethostname", return_value="pop-os.lan"):
            self.assertEqual(accounts.notify_tag(), "claude-accounts@pop-os")
            self.run_cli("test-alert", "--notify-command", str(self.notifier))
        self.assertEqual(self.alerts(), ["claude-accounts@pop-os|test alert from cm-claude-accounts"])

    def test_test_alert_reports_delivery(self):
        self.assertEqual(self.run_cli("test-alert", "--notify-command", str(self.notifier))[0], 0)
        self.assertEqual(self.alerts(), [f"{accounts.notify_tag()}|test alert from cm-claude-accounts"])
        self.notifier.unlink()
        code, text = self.run_cli("test-alert", "--notify-command", str(self.notifier))
        self.assertEqual(code, 1)
        self.assertIn("NOT delivered", text)

    def test_poll_waits_for_a_running_switch(self):
        self.capture_two()
        self.usage["sk-ant-oat-ACCESS-alice"] = WEEKLY_ONLY
        self.usage["sk-ant-oat-ACCESS-bob"] = WEEKLY_ONLY
        real_write = accounts.write_in_place
        results = {}

        def slow_write(path, data):
            real_write(path, data)
            poller = threading.Thread(target=lambda: results.setdefault("poll", self.poll()))
            poller.start()
            poller.join(0.5)
            results["blocked"] = poller.is_alive()  # the store lock holds it back
            results["thread"] = poller

        with mock.patch.object(accounts, "write_in_place", slow_write):
            self.assertEqual(self.run_cli("switch", "alice@example.com")[0], 0)
        results["thread"].join(5)
        self.assertTrue(results["blocked"])
        self.assertEqual(results["poll"][0], 0)
        self.assertEqual(self.usage_calls, ["sk-ant-oat-ACCESS-alice"])
        self.assertEqual(self.state()["usage"].keys(), {"alice-uuid-0000"})



class AutoswitchHarness(PollHarness):
    """alice (active, week 95%), bob and carol saved."""

    def setUp(self):
        super().setUp()
        self.capture_two()
        self.do_login("carol")
        self.run_cli("capture")
        self.run_cli("switch", "alice@example.com")
        self.usage[self.live_token()] = usage(("weekly_all", None, 95, 3 * 86400, True))

    def set_reading(self, name, *limits, age=3600, **config):
        state = self.state()
        state.setdefault("usage", {})[f"{name}-uuid-0000"] = {
            "at": int(time.time()) - age,
            "limits": accounts.parse_limits(usage(*limits))}
        if config:
            state["config"] = config
        self.paths.state.write_text(json.dumps(state))

    def set_config(self, **config):
        state = self.state()
        state["config"] = config
        self.paths.state.write_text(json.dumps(state))

    def age_last_switch(self, seconds):
        state = self.state()
        for h in state["history"]:
            if h["event"] == "switch":
                h["at"] -= seconds
        self.paths.state.write_text(json.dumps(state))

    def alerts_reset(self):
        state = self.state()
        state["limit_alerts"] = {}
        self.paths.state.write_text(json.dumps(state))


class AutoswitchTests(AutoswitchHarness):
    """On threshold: suggest the account with most room; auto switches behind a flag."""

    def test_429_after_a_fast_burn_reading_still_switches(self):
        self.set_reading("bob", ("weekly_all", None, 10, 2 * 86400, True), autoswitch="auto")
        state = self.state()
        state["config"] = {"autoswitch": "auto", "usage_interval_minutes": 9,
                            "thresholds": {"session": 98, "weekly": 98}}
        now = int(time.time())
        previous = {"at": now - 600,
                    "limits": accounts.parse_limits(usage(("session", None, 80, 3600, True)))}
        reading = {"at": now - 600,
                   "limits": accounts.parse_limits(usage(("session", None, 90, 3600, True)))}
        state["usage"]["alice-uuid-0000"] = reading
        state["usage_previous"] = {"alice-uuid-0000": previous}
        state["poll"] = {"at": now - 600, "ok": True}
        for event in state["history"]:
            if event.get("event") == "switch":
                event["at"] -= 3600
        self.paths.state.write_text(json.dumps(state))
        self.usage_error = accounts.RateLimited("usage requests are rate limited (HTTP 429)")
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.live_email(), "bob@example.com")

    def test_suggests_the_account_with_most_room(self):
        self.set_reading("bob", ("weekly_all", None, 40, 2 * 86400, True))
        self.age_last_switch(31 * 60)  # so only the mode keeps it from switching
        code, text = self.poll()  # carol has no reading: ranks after bob
        self.assertEqual(code, 0)
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("95% of its week limit", self.alerts()[0])
        self.assertIn("Suggest: cm-claude-accounts switch bob@example.com (week 40% 1.0h ago)",
                      self.alerts()[0])
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")  # suggest never switches
        self.assertIn("over threshold: week 95%. Suggest: cm-claude-accounts switch bob@example.com",
                      self.run_cli("status")[1])

    def test_a_passed_reset_counts_as_refilled(self):
        self.set_reading("bob", ("weekly_all", None, 99, -60, True))
        self.poll()
        self.assertIn("switch bob@example.com (likely refilled)", self.alerts()[0])

    def test_unread_account_is_suggested_when_known_ones_are_full(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True))
        self.poll()
        self.assertIn("switch carol@example.com (no usage reading yet)", self.alerts()[0])

    def test_no_room_anywhere_says_so(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True))
        self.set_reading("carol", ("session", None, 85, 3600, True))
        self.poll()
        self.assertIn("No other saved account has room", self.alerts()[0])

    def test_expired_logins_are_never_suggested(self):
        for name in ("bob", "carol"):
            path = self.paths.accounts / f"{name}-uuid-0000.json"
            rec = json.loads(path.read_text())
            rec["claudeAiOauth"]["refreshTokenExpiresAt"] = int(time.time() * 1000) - 1000
            path.write_text(json.dumps(rec))
        self.poll()
        self.assertTrue(any("No other saved account has room" in a for a in self.alerts()))

    def test_off_alerts_without_advice(self):
        self.set_config(autoswitch="off")
        self.poll()
        self.assertEqual(len(self.alerts()), 1)
        self.assertNotIn("Suggest", self.alerts()[0])

    def test_auto_switches_after_the_dwell_time(self):
        self.set_reading("bob", ("weekly_all", None, 40, 2 * 86400, True), autoswitch="auto")
        self.age_last_switch(31 * 60)
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")
        self.assertEqual(self.live_email(), "bob@example.com")
        self.assertEqual(self.state()["active"], "bob-uuid-0000")
        self.assertEqual(self.state()["history"][-1]["reason"], "auto: week 95%")
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("switched alice@example.com (alice-uu) -> bob@example.com (bob-uuid) "
                      "automatically (week 95%; target week 40% 1.0h ago)", self.alerts()[0])

    def test_auto_waits_for_the_dwell_time(self):
        self.set_reading("bob", ("weekly_all", None, 40, 2 * 86400, True), autoswitch="auto")
        self.poll()  # the setUp switch to alice was moments ago
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertIn("automatic switch waits until 30 min after the last switch", self.alerts()[0])

    def test_a_full_model_scoped_limit_alerts_but_does_not_switch(self):
        self.usage[self.live_token()] = usage(("weekly_all", None, 50, 3 * 86400, True),
                                              ("weekly_scoped", "Fable", 97, 3 * 86400, False))
        self.set_reading("bob", ("weekly_all", None, 40, 2 * 86400, True), autoswitch="auto")
        self.age_last_switch(31 * 60)
        self.poll()
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("97% of its week:Fable limit", self.alerts()[0])
        self.assertNotIn("Suggest", self.alerts()[0])
        status = self.run_cli("status")[1]
        self.assertIn("over threshold: week:Fable 97%\n", status)
        # Opting in makes a scoped limit count, for both target and trigger.
        self.set_config(autoswitch="auto", switch_on_scoped=True)
        self.alerts_reset()
        self.poll()
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")

    def test_auto_without_a_target_only_alerts(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True), autoswitch="auto")
        self.set_reading("carol", ("weekly_all", None, 97, 86400, True))
        self.age_last_switch(31 * 60)
        self.poll()
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertIn("No other saved account has room", self.alerts()[0])


def peer_export(active=None, **readings):
    """Another host's `export`: readings given as name=(age, *limits)."""
    now = int(time.time())
    accts = {}
    for name, (age, *limits) in readings.items():
        accts[f"{name}-uuid-0000"] = {
            "email": f"{name}@example.com", "login": "login valid 20d",
            "reading": {"at": now - age, "limits": accounts.parse_limits(usage(*limits))}}
    return {"version": 1, "host": "peerhost", "at": now,
            "active": f"{active}-uuid-0000" if active else None, "accounts": accts, "poll": {}}


class PeerTests(AutoswitchHarness):
    """Hosts share readings (never logins) to choose better targets."""

    def setUp(self):
        super().setUp()
        self.peer_data = {}
        self.peer_calls = []

        def fetch(host):
            self.peer_calls.append(host)
            data = self.peer_data.get(host)
            if isinstance(data, Exception):
                raise data
            if data is None:
                raise accounts.AccountError(f"{host}: export failed (exit 255)")
            return data

        self.enterContext(mock.patch.object(accounts, "fetch_peer", side_effect=fetch))

    def test_export_lists_readings_and_never_tokens(self):
        self.poll()
        code, text = self.run_cli("export")
        self.assertEqual(code, 0)
        data = json.loads(text)
        self.assertEqual(data["version"], 1)
        self.assertEqual(data["active"], "alice-uuid-0000")
        self.assertEqual(set(data["accounts"]), {"alice-uuid-0000", "bob-uuid-0000", "carol-uuid-0000"})
        self.assertEqual(data["accounts"]["alice-uuid-0000"]["reading"]["limits"][0]["percent"], 95)
        self.assertIsNone(data["accounts"]["bob-uuid-0000"]["reading"])
        for uuid, record in accounts.load_accounts(self.paths).items():
            self.assertEqual(data["accounts"][uuid]["login_fingerprint"], accounts.login_fingerprint(record))
            self.assertNotIn(record["claudeAiOauth"]["refreshToken"], text)
        self.assertNotIn("sk-ant", text)

    def test_export_does_not_wait_for_the_store_lock(self):
        fd = os.open(self.paths.store / "lock", os.O_CREAT | os.O_RDWR, 0o600)
        self.addCleanup(os.close, fd)
        accounts.fcntl.flock(fd, accounts.fcntl.LOCK_EX)
        result = {}
        t = threading.Thread(target=lambda: result.update(r=self.run_cli("export")))
        t.start()
        t.join(5)
        self.assertFalse(t.is_alive(), "export blocked on the store lock")
        self.assertEqual(result["r"][0], 0)

    def test_a_fresher_reading_from_a_peer_wins(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True), age=2 * 86400)
        self.set_config(peers=["cm-sessions"])
        self.peer_data["cm-sessions"] = peer_export(bob=(300, ("weekly_all", None, 30, 86400, True)))
        self.poll()
        self.assertIn("switch bob@example.com (week 30% 5m ago on cm-sessions)", self.alerts()[0])
        self.assertEqual(self.peer_calls, ["cm-sessions"])

    def test_peers_are_only_read_when_a_switch_is_being_considered(self):
        self.set_config(peers=["cm-sessions"])
        self.usage[self.live_token()] = usage(("weekly_all", None, 20, 3 * 86400, True))
        self.poll()
        self.assertEqual(self.peer_calls, [])

    def test_an_account_active_on_another_host_ranks_after_idle_ones(self):
        self.set_config(peers=["cm-sessions"])
        self.peer_data["cm-sessions"] = peer_export(
            active="bob", bob=(60, ("weekly_all", None, 10, 86400, True)),
            carol=(3600, ("weekly_all", None, 60, 86400, True)))
        self.poll()
        self.assertIn("switch carol@example.com (week 60% 1.0h ago on cm-sessions)", self.alerts()[0])
        # When the busy account is the only one with room, it is still suggested, flagged.
        self.peer_data["cm-sessions"] = peer_export(
            active="bob", bob=(60, ("weekly_all", None, 10, 86400, True)),
            carol=(60, ("weekly_all", None, 99, 86400, True)))
        self.alerts_reset()
        self.age_alerts_sent()
        self.poll()
        self.assertIn("switch bob@example.com (week 10% 1m ago on cm-sessions; active on cm-sessions)",
                      self.alerts()[-1])

    def age_alerts_sent(self):
        if self.sent.exists():
            self.sent.unlink()

    def test_unreachable_peer_does_not_break_poll_and_status_says_so(self):
        self.set_config(peers=["cm-sessions", "cm-manager"])
        self.peer_data["cm-sessions"] = peer_export(bob=(300, ("weekly_all", None, 30, 86400, True)))
        code, _ = self.poll()
        self.assertEqual(code, 0)
        self.assertIn("switch bob@example.com", self.alerts()[0])
        del self.peer_data["cm-sessions"]  # now unreachable: the last good copy is kept
        code, text = self.run_cli("status")
        self.assertEqual(code, 0)
        self.assertIn("peer cm-manager: export failed (exit 255)\n", text)
        self.assertIn("peer cm-sessions: export failed (exit 255); using its reading from", text)
        self.assertIn("week 30% (resets in 24.0h, binding)  [read 5m ago on cm-sessions]", text)

    def test_status_shows_peer_activity_and_peer_only_accounts(self):
        self.set_config(peers=["cm-sessions"])
        data = peer_export(active="bob", bob=(60, ("weekly_all", None, 10, 86400, True)),
                           dave=(60, ("weekly_all", None, 50, 86400, True)))
        self.peer_data["cm-sessions"] = data
        text = self.run_cli("status")[1]
        self.assertIn("bob@example.com (bob-uuid)", text)
        self.assertRegex(text, r"bob@example.com \(bob-uuid\).*; active on cm-sessions")
        self.assertIn("dave@example.com (dave-uui): saved on cm-sessions only, not here", text)
        self.assertIn("peer cm-sessions: active bob@example.com", text)
        self.assertEqual(self.run_cli("status", "--local")[0], 0)
        self.assertEqual(self.peer_calls, ["cm-sessions"])  # --local reads no peer

    def test_dropping_a_peer_forgets_its_readings(self):
        self.set_config(peers=["cm-sessions"])
        self.peer_data["cm-sessions"] = peer_export(bob=(60, ("weekly_all", None, 10, 86400, True)))
        self.run_cli("status")
        self.assertEqual(self.run_cli("config", "peers", "default")[0], 0)
        self.assertNotIn("cm-sessions", self.state().get("peers", {}))


class FetchPeerTests(unittest.TestCase):
    def run_with(self, returncode=0, stdout="", exc=None):
        calls = []

        def fake_run(argv, **kw):
            calls.append((argv, kw))
            if exc:
                raise exc
            return mock.Mock(returncode=returncode, stdout=stdout, stderr="secret-ish detail")

        with mock.patch.object(accounts.subprocess, "run", side_effect=fake_run):
            return calls, accounts.fetch_peer("cm-sessions")

    def test_reads_export_over_batch_ssh(self):
        calls, data = self.run_with(stdout=json.dumps(peer_export()))
        argv, kw = calls[0]
        self.assertEqual(argv[:5], ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5"])
        self.assertEqual(argv[5:], ["cm-sessions", accounts.REMOTE_EXPORT])
        self.assertEqual(kw["stdin"], accounts.subprocess.DEVNULL)
        self.assertEqual(data["version"], 1)

    def test_failures_name_the_host_only(self):
        cases = [dict(returncode=255), dict(stdout="not json"), dict(stdout='{"version": 9}'),
                 dict(exc=accounts.subprocess.TimeoutExpired("ssh", 20))]
        for case in cases:
            with self.assertRaises(accounts.AccountError) as cm:
                self.run_with(**case)
            self.assertTrue(str(cm.exception).startswith("cm-sessions: "), cm.exception)
            self.assertNotIn("secret-ish", str(cm.exception))

    def test_option_like_host_names_are_refused(self):
        for bad in ("-oProxyCommand=sh", "a b", "", "x;y"):
            with self.assertRaises(accounts.AccountError):
                accounts.fetch_peer(bad)


class SafeguardTests(AutoswitchHarness):
    """auto never switches blind, honours exclusions, and caps switches per day."""

    def auto_ready(self, **config):
        self.set_config(autoswitch="auto", **config)
        self.age_last_switch(31 * 60)

    def test_auto_does_not_switch_to_an_unread_account_by_default(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True))
        self.auto_ready()
        self.poll()
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertIn("Suggest: cm-claude-accounts switch carol@example.com (no usage reading yet); "
                      "automatic switch needs a usage reading for the target", self.alerts()[0])

    def test_auto_allow_unread_lets_it_switch_blind(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True))
        self.auto_ready(auto_allow_unread=True)
        self.poll()
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-carol")

    def test_excluded_accounts_are_never_targets(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True))
        self.set_reading("carol", ("weekly_all", None, 50, 86400, True))
        code, text = self.run_cli("exclude", "bob@example.com")
        self.assertEqual(code, 0)
        self.assertIn("will never be a switch target", text)
        self.poll()
        self.assertIn("switch carol@example.com", self.alerts()[0])
        self.assertRegex(self.run_cli("status")[1], r"bob@example.com.*; never a switch target")
        self.run_cli("include", "bob")
        self.assertNotIn("exclude", self.state()["config"])

    def test_excluding_everything_else_means_no_room(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True))
        self.run_cli("exclude", "bob@example.com")
        self.run_cli("exclude", "carol@example.com")
        self.auto_ready(exclude=self.state()["config"]["exclude"])
        self.poll()
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertIn("No other saved account has room", self.alerts()[0])

    def test_automatic_switches_are_capped_per_day(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True))
        self.auto_ready(max_auto_switches_per_day=2)
        state = self.state()
        old = int(time.time()) - 3 * 3600
        state["history"] += [{"at": old, "event": "switch", "account": "x", "reason": "auto: week 95%"}
                             for _ in range(2)]
        self.paths.state.write_text(json.dumps(state))
        self.poll()
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertIn("automatic switches paused: 2 in the last 24 h", self.alerts()[0])
        # Manual switches don't count, and day-old ones age out.
        state = self.state()
        for h in state["history"]:
            if h.get("reason", "").startswith("auto:"):
                h["at"] -= 86400
        state["history"].append({"at": int(time.time()) - 7200, "event": "switch", "account": "x"})
        state["limit_alerts"] = {}
        self.paths.state.write_text(json.dumps(state))
        self.poll()
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")


class ConfigTests(AutoswitchHarness):
    def setUp(self):
        super().setUp()
        self.enterContext(mock.patch.object(accounts, "fetch_peer", side_effect=accounts.AccountError("offline test")))

    def test_show_set_and_reset(self):
        code, text = self.run_cli("config")
        self.assertEqual(code, 0)
        self.assertIn("autoswitch                 suggest (default)", text)
        self.assertIn("thresholds.weekly          90 (default)", text)
        self.assertEqual(self.run_cli("config", "autoswitch", "auto")[0], 0)
        self.assertEqual(self.run_cli("config", "min_dwell_minutes", "45")[0], 0)
        self.assertEqual(self.run_cli("config", "auto_allow_unread", "true")[0], 0)
        self.assertEqual(self.run_cli("config", "thresholds.weekly", "97")[0], 0)
        self.assertEqual(self.run_cli("config", "peers", "cm-sessions,cm-manager")[0], 0)
        cfg = self.state()["config"]
        self.assertEqual(cfg, {"autoswitch": "auto", "min_dwell_minutes": 45, "auto_allow_unread": True,
                               "thresholds": {"weekly": 97.0}, "peers": ["cm-sessions", "cm-manager"]})
        self.assertIn("auto_allow_unread          true", self.run_cli("config")[1])
        self.run_cli("config", "thresholds.weekly", "default")
        self.run_cli("config", "autoswitch", "default")
        cfg = self.state()["config"]
        self.assertNotIn("thresholds", cfg)
        self.assertNotIn("autoswitch", cfg)

    def test_invalid_values_change_nothing(self):
        for argv in (("autoswitch", "yes"), ("min_dwell_minutes", "5m"), ("thresholds.weekly", "150"),
                     ("peers", "a,-oProxyCommand=x"), ("bogus", "1"), ("thresholds.Bad-Kind", "50")):
            code, text = self.run_cli("config", *argv)
            self.assertEqual(code, 1, argv)
        self.assertEqual(self.state().get("config", {}), {})

    def test_threshold_setting_takes_effect(self):
        self.run_cli("config", "thresholds.weekly", "97")
        self.poll()  # alice is at 95%
        self.assertEqual(self.alerts(), [])

    def test_history_shows_switches_and_settings(self):
        self.run_cli("config", "autoswitch", "off")
        code, text = self.run_cli("history", "-n", "5")
        self.assertEqual(code, 0)
        self.assertIn("switch carol@example.com (carol-uu) -> alice@example.com (alice-uu)", text)
        self.assertIn("config autoswitch = off", text)
        self.assertRegex(text, r"\d{4}-\d\d-\d\d \d\d:\d\dZ  capture")


class InstallTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.enterContext(mock.patch.dict(os.environ, {"HOME": str(self.home)}))
        self.calls = []
        self.enterContext(mock.patch.object(accounts, "systemctl",
                                            side_effect=lambda *a: self.calls.append(a)))

    def run_cli(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stderr(io.StringIO()):
            return accounts.main(list(argv), paths=accounts.Paths(
                self.home / ".claude", self.home / ".claude.json", self.home / "store"), out=out), out.getvalue()

    def test_installs_script_and_timer(self):
        code, text = self.run_cli("install")
        self.assertEqual(code, 0, text)
        target = self.home / ".local/bin/cm-claude-accounts"
        self.assertEqual(target.read_bytes(), SCRIPT.read_bytes())
        self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o755)
        for unit in accounts.UNITS:
            self.assertTrue((self.home / ".config/systemd/user" / unit).is_file())
        self.assertEqual(self.calls, [("daemon-reload",), ("enable", "--now", accounts.UNITS[1]),
                                      ("enable", accounts.UNITS[2]), ("restart", accounts.UNITS[2])])
        self.assertFalse((self.home / "store").exists())  # install touches no saved logins

    def test_no_timer_only_copies(self):
        code, _ = self.run_cli("install", "--no-timer")
        self.assertEqual(code, 0)
        self.assertEqual(self.calls, [])
        self.assertFalse((self.home / ".config/systemd").exists())

    def test_refuses_outside_a_checkout(self):
        with mock.patch.object(accounts, "__file__", str(self.home / "elsewhere/cm-claude-accounts")):
            code, _ = self.run_cli("install")
        self.assertEqual(code, 1)
        self.assertEqual(self.calls, [])


def host_export(host, active=None, saved=(), **readings):
    """Another host's check-in: saved accounts, readings as name=(age, *limits)."""
    now = int(time.time())
    accts = {}
    for name in set(saved) | set(readings) | ({active} if active else set()):
        reading = None
        if name in readings:
            age, *limits = readings[name]
            reading = {"at": now - age, "limits": accounts.parse_limits(usage(*limits))}
        accts[f"{name}-uuid-0000"] = {"email": f"{name}@example.com", "login": "login valid 20d",
                                      "reading": reading}
    return {"version": 1, "host": host, "at": now, "active": f"{active}-uuid-0000" if active else None,
            "accounts": accts, "mode": "suggest", "apply": None, "events": [], "sessions": None, "poll": {}}


class HubHarness(AutoswitchHarness):
    """This harness is the laptop ("laptop"); a second store is the hub on cm-manager."""

    def setUp(self):
        super().setUp()
        root = self.paths.store.parent
        self.hub_paths = accounts.Paths(root / "hub-home/.claude", root / "hub-home/.claude.json",
                                        root / "hub-home/store")
        self.hub_down = False
        self.checkins = []

        def remote(hub, export):
            self.checkins.append((hub, export))
            if self.hub_down:
                raise accounts.AccountError(f"{hub}: unreachable (TimeoutExpired)")
            with accounts.Hub(self.hub_paths) as h:
                return json.loads(json.dumps(accounts.hub_checkin(h, json.loads(json.dumps(export)))))

        self.enterContext(mock.patch.object(accounts, "remote_checkin", side_effect=remote))
        self.set_config(hub="cm-manager", host_name="laptop")

    def hub(self, *argv, stdin=None):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stderr(err), mock.patch.object(sys, "stdin", io.StringIO(stdin or "")):
            code = accounts.main(["hub", *argv], paths=self.hub_paths, out=out)
        text = out.getvalue() + err.getvalue()
        for token in self.tokens:
            self.assertNotIn(token, text)
        return code, text

    def other_host(self, export):
        with accounts.Hub(self.hub_paths) as h:
            accounts.hub_checkin(h, export)

    def hub_files_have_no_tokens(self):
        for path in self.hub_paths.store.rglob("*"):
            if path.is_file():
                data = path.read_bytes()
                for token in self.tokens:
                    self.assertNotIn(token.encode(), data, path)


class PoolTests(HubHarness):
    """Owner 2026-11-15: any account on any host. Logins live in the hub's pool
    and are lent to one host at a time."""

    def setUp(self):
        super().setUp()
        self.assertEqual(self.hub("policy", "pool", "on")[0], 0)
        self.age_last_switch(31 * 60)

    def pool_uuids(self):
        with accounts.Hub(self.hub_paths) as h:
            return sorted(h.pool())

    def saved_here(self):
        return sorted(p.stem for p in self.paths.accounts.glob("*.json"))

    def files_outside_pool_have_no_tokens(self):
        pool = self.hub_paths.store / "hub" / "pool"
        for path in self.hub_paths.store.rglob("*"):
            if path.is_file() and pool not in path.parents:
                data = path.read_bytes()
                for token in self.tokens:
                    self.assertNotIn(token.encode(), data, path)
        for path in pool.rglob("*.json"):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(pool.stat().st_mode), 0o700)

    def test_stall_alert_only_when_the_pool_has_no_real_cutover(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.set_reading("carol", ("weekly_all", None, 88, 5 * 86400, True), age=60)
        self.poll()
        self.poll()  # bob (room) and carol (a short bridge) go to the pool

        def checkin(pct, age):
            export = host_export("cm-sessions", active="dave",
                                 dave=(age, ("session", None, pct, 3 * 3600, True)))
            export["last_switch_at"] = 0
            self.other_host(export)

        checkin(40, 1800)
        self.assertEqual(self.hub("assign", "cm-sessions", "dave@example.com", "--auto")[0], 0)
        checkin(69, 300)
        checkin(70, 0)  # 60%/h over the half hour: the 80% threshold in ~10 min; bob can take over
        self.assertEqual([a for a in self.alerts() if "cm-sessions will stall" in a], [], self.alerts())
        self.hub("reserve", "bob", "--for", "laptop")
        checkin(61, 0)  # only carol's 2% of a week left: ~8 min at the default burn
        alerts = [a for a in self.alerts() if "cm-sessions will stall" in a]
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("cm-sessions will stall: dave@example.com 5h", alerts[0])

    def test_stall_alert_names_the_next_pool_refill_and_skips_short_waits(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.set_reading("bob", ("weekly_all", None, 95, 2 * 3600, True), age=60)
        self.set_reading("carol", ("weekly_all", None, 95, 3 * 86400, True), age=60)
        self.poll()
        self.poll()  # both full, in the pool; bob refills in 2 h

        def checkin(host, pct, age):
            name = {"cm-sessions": "dave", "f-sessions": "erin", "laptop2": "frank"}[host]
            export = host_export(host, active=name, **{name: (age, ("session", None, pct, 3 * 3600, True))})
            export["last_switch_at"] = 0
            self.other_host(export)

        checkin("cm-sessions", 40, 1800)
        checkin("cm-sessions", 70, 0)
        alerts = [a for a in self.alerts() if "cm-sessions will stall" in a]
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("; next account frees ~", alerts[0])
        self.assertIn("(bob@example.com, in 2.0h).", alerts[0])
        checkin("f-sessions", 40, 1800)
        checkin("f-sessions", 70, 0)
        self.assertEqual(len([a for a in self.alerts() if "f-sessions will stall" in a]), 1, self.alerts())
        with accounts.Hub(self.hub_paths) as h:  # bob now refills ~10 min after the hit
            cache = accounts.load_json(h.dir / "readings.json")
            cache["bob-uuid-0000"]["limits"][0]["resets_at"] = time.time() + 20 * 60
            accounts.atomic_write(h.dir / "readings.json", cache)
        checkin("laptop2", 40, 1800)
        checkin("laptop2", 70, 0)
        self.assertEqual([a for a in self.alerts() if "laptop2 will stall" in a], [], self.alerts())

    def test_move_switches_now_then_hands_back_to_auto(self):
        self.poll()
        self.poll()  # bob and carol go to the pool
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        code, text = self.hub("move", "laptop", "bob", "--wait", "0")
        self.assertEqual(code, 0, text)
        self.assertIn("laptop: to bob@example.com", text)
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual((h.desired["hosts"]["laptop"]["mode"], h.desired["hosts"]["laptop"]["once"]),
                             ("pin", True))
        self.poll()  # lent and switched
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")
        self.poll()  # reports bob: the one-shot pin turns back to auto
        with accounts.Hub(self.hub_paths) as h:
            entry = h.desired["hosts"]["laptop"]
        self.assertEqual((entry["mode"], entry["account"]), ("auto", "bob-uuid-0000"))
        self.assertNotIn("once", entry)
        self.assertIn("back to auto after the move", self.hub("history")[1])

    def test_move_widens_the_reservation_and_needs_a_donor_target(self):
        self.poll()
        self.poll()
        self.hub("reserve", "bob", "--for", "cm-manager")
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        code, text = self.hub("move", "laptop", "bob", "--wait", "0")
        self.assertEqual(code, 0, text)
        self.assertIn("bob@example.com: reservation now also for laptop", text)
        code, text = self.hub("move", "laptop", "dave", "--wait", "0")
        self.assertEqual(code, 1)
        self.assertIn("is active on cm-sessions and has no free lend copy", text)
        code, text = self.hub("move", "laptop", "dave", "--donor-to", "carol", "--wait", "0")
        self.assertEqual(code, 0, text)
        self.assertIn("cm-sessions: to carol@example.com (gives up dave@example.com)", text)
        with accounts.Hub(self.hub_paths) as h:
            hosts = h.desired["hosts"]
        self.assertEqual((hosts["cm-sessions"]["account"], hosts["cm-sessions"]["once"]), ("carol-uuid-0000", True))
        self.assertEqual((hosts["laptop"]["account"], hosts["laptop"]["mode"]), ("dave-uuid-0000", "pin"))

    def test_reserved_host_borrows_the_copy_when_the_primary_is_held_elsewhere(self):
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        self.hub("reserve", "bob", "--for", "cm-sessions")
        with accounts.Hub(self.hub_paths) as h:
            directory = h.copy_path("bob-uuid-0000").parent
            directory.mkdir(parents=True, exist_ok=True, mode=0o700)
            accounts.atomic_write(h.copy_path("bob-uuid-0000"), h.pool()["bob-uuid-0000"])
            copies = h.copies()
            copies["bob-uuid-0000"] = {"borrower": None, "fingerprint": "x"}
            h.save_copies(copies)
        self.hub("policy", "lend_caps.bob@example.com", "week=98,five_hour=98")
        with mock.patch.object(accounts, "copy_conflict_hosts", return_value=[]):
            with accounts.Hub(self.hub_paths) as h:
                cands = [c[1] for c in accounts.pool_candidates(h, "cm-sessions", h.reports(), time.time())]
            self.assertIn("bob-uuid-0000", cands)          # primary in the pool: take that
            self.assertNotIn("bob-uuid-0000~copy", cands)
            with accounts.Hub(self.hub_paths) as h:          # another host now holds the primary
                os.rename(h.pool_dir / "bob-uuid-0000.json", h.pool_dir / "lent" / "bob-uuid-0000.cm-manager.json")
                cands = [c[1] for c in accounts.pool_candidates(h, "cm-sessions", h.reports(), time.time())]
            self.assertIn("bob-uuid-0000~copy", cands)

    def test_move_onto_a_lend_copy_leaves_the_reservation_alone(self):
        self.poll()
        self.poll()
        self.hub("reserve", "bob", "--for", "cm-sessions")
        self.other_host(host_export("cm-sessions", active="bob", saved=["bob"]))
        with accounts.Hub(self.hub_paths) as h:
            directory = h.copy_path("bob-uuid-0000").parent
            directory.mkdir(parents=True, exist_ok=True, mode=0o700)
            accounts.atomic_write(h.copy_path("bob-uuid-0000"), h.pool().get("carol-uuid-0000"))
            copies = h.copies()
            copies["bob-uuid-0000"] = {"borrower": None, "fingerprint": "x"}
            h.save_copies(copies)
        self.hub("policy", "lend_caps.bob@example.com", "week=98,five_hour=98")
        with mock.patch.object(accounts, "available_lend_copy", return_value=True):
            code, text = self.hub("move", "laptop", "bob", "--wait", "0")
        self.assertEqual(code, 0, text)
        self.assertIn("laptop gets its lend copy", text)
        self.assertNotIn("reservation now also for laptop", text)
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.desired["reservations"]["bob-uuid-0000"]["for"], ["cm-sessions"])

    def test_move_wait_reports_when_hosts_switch(self):
        self.poll()
        self.poll()
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        self.hub("move", "cm-sessions", "carol", "--wait", "0")  # another move still in flight
        with mock.patch.object(accounts, "move_wait_sleep", side_effect=lambda _: self.poll()):
            code, text = self.hub("move", "laptop", "bob", "--wait", "60")
        self.assertEqual(code, 0, text)
        self.assertIn("switched", text)

    def test_next_refill_skips_an_account_whose_week_stays_nearly_full(self):
        self.set_reading("bob", ("session", None, 100, 30 * 60, True),
                         ("weekly_all", None, 89, 5 * 86400, False), age=60)  # weekly threshold 90
        self.set_reading("carol", ("weekly_all", None, 95, 2 * 3600, True), age=60)
        self.poll()
        self.poll()
        with accounts.Hub(self.hub_paths) as h:
            refill = accounts.next_pool_refill(h, "cm-sessions", h.reports(), time.time())
        self.assertEqual(refill[1], "carol@example.com")  # bob's 5h resets sooner, but its week is ~full

    def test_next_refill_counts_a_lend_copy_for_hosts_outside_its_reservation(self):
        self.set_reading("bob", ("session", None, 100, 30 * 60, True),
                         ("weekly_all", None, 30, 5 * 86400, False), age=60)
        self.poll()
        self.poll()  # bob in the pool
        self.hub("reserve", "bob", "--for", "cm-sessions")
        with accounts.Hub(self.hub_paths) as h:  # a lend copy of bob, as `import-lend-copy` leaves it
            directory = h.copy_path("bob-uuid-0000").parent
            directory.mkdir(parents=True, exist_ok=True, mode=0o700)
            accounts.atomic_write(h.copy_path("bob-uuid-0000"), h.pool()["bob-uuid-0000"])
            copies = h.copies()
            copies["bob-uuid-0000"] = {"borrower": None, "fingerprint": "x"}
            h.save_copies(copies)
        self.hub("policy", "lend_caps.bob@example.com", "week=98,five_hour=98")
        with accounts.Hub(self.hub_paths) as h:
            refill = accounts.next_pool_refill(h, "cm-manager", h.reports(), time.time())
        self.assertEqual(refill[1], "bob@example.com")  # bob's primary is cm-sessions'; its copy is not

    def test_a_borrowed_copy_with_a_roomy_fallback_is_a_way_out(self):
        self.poll()
        self.poll()

        def export(dave_pct):
            e = host_export("cm-manager", active="bob",
                            bob=(60, ("session", None, 99, 3 * 3600, True)),
                            dave=(60, ("session", None, dave_pct, 3600, True),
                                  ("weekly_all", None, 40, 5 * 86400, False)))
            e["last_switch_at"] = 0
            return e

        self.other_host(export(60))
        self.assertEqual(self.hub("assign", "--force", "--auto", "cm-manager", "bob")[0], 0)
        with accounts.Hub(self.hub_paths) as h:
            copies = h.copies()
            copies["bob-uuid-0000"] = {"borrower": "cm-manager", "fallback": "dave-uuid-0000"}
            h.save_copies(copies)
        for pct, expected in ((60, True), (85, False)):  # session threshold 80 in tests
            self.other_host(export(pct))
            with accounts.Hub(self.hub_paths) as h:
                reports = h.reports()
                got = accounts.hub_has_cutover(h, "cm-manager", reports["cm-manager"]["export"],
                                               reports, time.time())
            self.assertEqual(got, expected, pct)

    def test_next_refill_counts_a_nearly_full_window(self):
        self.set_reading("bob", ("session", None, 75, 40 * 60, True),  # under 80, but a ~5 min bridge
                         ("weekly_all", None, 30, 5 * 86400, False), age=60)
        self.set_reading("carol", ("weekly_all", None, 95, 2 * 3600, True), age=60)
        self.poll()
        self.poll()
        with accounts.Hub(self.hub_paths) as h:
            when, email = accounts.next_pool_refill(h, "cm-sessions", h.reports(), time.time())
        self.assertEqual(email, "bob@example.com")
        self.assertLess(when - time.time(), 3600)

    def test_status_lists_an_account_lent_but_not_yet_reported(self):
        self.poll()
        self.poll()  # bob and carol go to the pool
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        self.hub("assign", "--force", "cm-sessions", "bob")
        export = host_export("cm-sessions", active="dave", saved=["dave"])
        export["last_switch_at"] = 0
        self.other_host(export)  # the hub lends bob; cm-sessions has not reported it yet
        view = json.loads(self.hub("status", "--json")[1])
        bob = view["accounts"].get("bob-uuid-0000")
        self.assertIsNotNone(bob, sorted(view["accounts"]))
        self.assertEqual(bob["lent_to"], ["cm-sessions"])
        self.assertIn("lent to cm-sessions (switching)", self.hub("status")[1])
        code, text = self.hub("usage", "--json")
        self.assertIn("bob@example.com", [a["email"] for a in json.loads(text)["accounts"]])

    def test_a_fresh_login_replaces_a_refused_pool_login(self):
        self.poll()
        self.poll()  # bob and carol in the pool
        with accounts.Hub(self.hub_paths) as h:
            path = h.pool_dir / "bob-uuid-0000.json"
            rec = accounts.load_json(path)
            fresh = json.loads(json.dumps(rec))
            rec["needs_login"] = True
            rec["claudeAiOauth"]["refreshToken"] = "sk-ant-ort-REFRESH-bob-dead"
            accounts.atomic_write(path, rec)
        fresh["claudeAiOauth"]["refreshToken"] = "sk-ant-ort-REFRESH-bob-new"
        export = host_export("cm-manager", active="dave", saved=["dave"])
        export["last_switch_at"] = 0
        export["returning"] = {"bob-uuid-0000": fresh}
        self.other_host(export)
        with accounts.Hub(self.hub_paths) as h:
            stored = accounts.load_json(h.pool_dir / "bob-uuid-0000.json")
        self.assertEqual(stored["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob-new")
        self.assertNotIn("needs_login", stored)

    def test_spares_go_to_the_pool_and_tokens_stay_out_of_reports(self):
        self.poll()  # learns the policy
        code, text = self.poll()  # hands spares back
        self.assertIn("returned bob@example.com (bob-uuid) to the pool", text)
        self.assertEqual(self.saved_here(), ["alice-uuid-0000"])
        self.assertEqual(self.pool_uuids(), ["bob-uuid-0000", "carol-uuid-0000"])
        self.assertIn("saved on pool", self.hub("status")[1])
        self.files_outside_pool_have_no_tokens()
        self.assert_no_tokens_on_disk()

    def test_a_just_used_account_is_kept_for_half_an_hour(self):
        state = self.state()
        for h in state["history"]:
            if h["event"] == "switch":
                h["at"] = int(time.time()) - 60  # alice became active a minute ago
        self.paths.state.write_text(json.dumps(state))
        self.poll()
        self.poll()
        previous = [h["previous"] for h in self.state()["history"] if h["event"] == "switch"][-1]
        self.assertIn(previous, self.saved_here())

    def test_auto_borrows_the_pool_account_with_most_room(self):
        self.set_reading("bob", ("weekly_all", None, 40, 2 * 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 10, 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.assertEqual(self.hub("assign", "laptop", "alice@example.com", "--auto")[0], 0)
        self.poll()  # spares returned; alice is at 95%, so carol is lent and switched to
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-carol")
        self.assertEqual(self.pool_uuids(), ["bob-uuid-0000"])
        self.assertTrue(self.state()["history"][-1]["reason"].startswith("auto (pool): week 95%"))
        self.poll()  # confirms the lend
        self.assertEqual(list((self.hub_paths.store / "hub/pool/lent").glob("*.json")), [])
        self.assertIn("alice-uuid-0000", self.saved_here())  # kept 30 min after use
        self.assertIn("lent carol@example.com to laptop", self.hub("history")[1])
        self.files_outside_pool_have_no_tokens()
        self.assert_no_tokens_on_disk()

    def test_pin_to_a_pool_account_borrows_it(self):
        self.poll()
        self.poll()
        code, text = self.hub("assign", "laptop", "bob@example.com")
        self.assertEqual(code, 0, text)
        code, text = self.poll()
        self.assertIn("borrowed bob@example.com", text)
        self.assertIn("assignment rev", text)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")

    def test_a_lend_the_host_never_saved_goes_back_to_the_pool(self):
        self.poll()
        self.poll()
        self.hub("assign", "laptop", "bob@example.com")
        with mock.patch.object(accounts, "save_account", side_effect=OSError("disk full")):
            self.poll()
        self.assertNotIn("bob-uuid-0000", self.pool_uuids())
        self.poll()  # not listed by the host: the lend is undone, then made again
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")
        self.assertIn("not confirmed; back in the pool", self.hub("history")[1])

    def test_reservations_and_last_resort(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 60, 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.hub("assign", "laptop", "alice@example.com", "--auto")
        self.hub("reserve", "bob@example.com", "--for", "cm-manager", "--last-resort")
        self.hub("reserve", "carol@example.com", "--for", "cm-manager")
        with mock.patch.object(accounts, "pool_lend", return_value=None):
            self.poll()  # spares returned, nothing lent yet
        with accounts.Hub(self.hub_paths) as h:
            cands = accounts.pool_candidates(h, "laptop", h.reports(), time.time())
        self.assertEqual([c[1] for c in cands], ["bob-uuid-0000"])  # carol is not allowed at all
        self.assertTrue(cands[0][0][0])  # and bob only as a last resort
        self.assertIn("last resort; first reserved for cm-manager", self.hub("status")[1])

    def test_auto_never_lends_an_account_another_host_is_running_on(self):
        self.set_reading("carol", ("weekly_all", None, 10, 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()  # bob and carol in the pool
        self.other_host({**host_export("cm-sessions", active="bob", saved=["bob"]), "last_switch_at": 0})
        self.assertEqual(self.pool_uuids(), ["bob-uuid-0000", "carol-uuid-0000"])  # both logins kept
        with accounts.Hub(self.hub_paths) as h:
            cands = accounts.pool_candidates(h, "laptop", h.reports(), time.time())
        self.assertEqual([c[1] for c in cands], ["carol-uuid-0000"])

    def test_a_host_on_a_lend_copy_leaves_the_primary_lendable(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 10, 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()  # bob and carol in the pool
        self.other_host({**host_export("cm-sessions", active="bob", saved=["bob"]), "last_switch_at": 0})
        with accounts.Hub(self.hub_paths) as h:
            cands = accounts.pool_candidates(h, "laptop", h.reports(), time.time())
            self.assertNotIn("bob-uuid-0000", [c[1] for c in cands])  # running on the primary
            h.save_copies({"bob-uuid-0000": {"borrower": "cm-sessions", "fingerprint": "0" * 32}})
            cands = accounts.pool_candidates(h, "laptop", h.reports(), time.time())
        self.assertIn("bob-uuid-0000", [c[1] for c in cands])  # running on its lend copy

    def test_a_logged_out_host_with_saved_accounts_still_takes_its_pin(self):
        self.poll()
        creds = self.live()
        creds.pop("claudeAiOauth")
        self.paths.credentials.write_text(json.dumps(creds))
        self.hub("assign", "laptop", "bob@example.com")
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertIn("switched no login -> bob@example.com", text)

    def test_old_hosts_get_no_login_and_keep_the_pool_intact(self):
        self.poll()
        self.poll()
        old = host_export("cm-sessions", active="dave", saved=["dave", "carol"])
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["cm-sessions"] = {"account": "bob-uuid-0000", "email": "bob@example.com",
                                                 "mode": "pin", "at": 0}
            h.save("pin")
            reply = accounts.hub_checkin(h, old)
        self.assertNotIn("lend", reply)
        self.assertEqual(self.pool_uuids(), ["bob-uuid-0000", "carol-uuid-0000"])

    def test_a_lost_reply_never_puts_one_login_on_two_hosts(self):
        self.poll()
        returning = accounts.spares_to_return(self.paths, self.state(), time.time())
        self.poll()  # bob and carol go to the pool...
        for uuid, rec in returning.items():  # ...but say the reply was lost: copies are back
            (self.paths.accounts / f"{uuid}.json").write_text(json.dumps(rec))
        sessions = {**host_export("cm-sessions", active="dave", saved=["dave"]), "last_switch_at": 0}
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["cm-sessions"] = {"account": "bob-uuid-0000", "email": "bob@example.com",
                                                 "mode": "pin", "at": 0}
            h.save("pin")
            self.assertIn("lend", accounts.hub_checkin(h, sessions))  # bob's login goes to cm-sessions
        code, text = self.poll()  # the laptop hands in its stale copy of that same login
        self.assertIn("deleted a stale copy of bob@example.com", text)
        self.assertNotIn("bob-uuid-0000", self.saved_here())
        self.assertNotIn("bob-uuid-0000", self.pool_uuids())
        self.assertIn("returned a login already lent to cm-sessions", self.hub("history")[1])
        self.files_outside_pool_have_no_tokens()

    def test_auto_never_moves_a_host_onto_an_unread_account(self):
        self.poll()
        self.hub("assign", "laptop", "alice@example.com", "--auto")
        code, text = self.poll()  # bob and carol go to the pool with no reading
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertNotIn("borrowed", text)
        self.assertEqual(self.hub("policy", "auto_allow_unread", "true")[0], 0)
        self.poll()
        self.assertNotEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")

    def prepare_auto_pool_with_scoped_reading(self):
        self.set_reading("bob", ("weekly_all", None, 10, 2 * 86400, True))
        self.set_reading("carol", ("weekly_all", None, 20, 3 * 86400, True))
        self.poll()
        self.poll()  # bob and carol go to the pool
        self.hub("policy", "thresholds.weekly", "98")
        self.hub("assign", "laptop", "alice@example.com", "--auto")
        self.set_reading("alice", ("weekly_scoped", "Fable", 98, 2 * 86400, False))

    def lend_for_current_export(self):
        export = json.loads(self.run_cli("export")[1])
        with accounts.Hub(self.hub_paths) as h:
            return accounts.pool_lend(h, "laptop", export, h.reports(), time.time())

    def test_auto_scoped_limit_lends_for_non_leftover_but_not_leftover(self):
        self.prepare_auto_pool_with_scoped_reading()
        self.assertEqual(self.hub("policy", "leftover_hosts", "laptop")[0], 0)
        self.assertIsNone(self.lend_for_current_export())
        self.assertEqual(self.hub("policy", "leftover_hosts", "default")[0], 0)
        lend = self.lend_for_current_export()
        self.assertIsNotNone(lend)
        self.assertTrue(lend["switch"])

    def test_auto_scoped_limit_can_be_disabled(self):
        self.prepare_auto_pool_with_scoped_reading()
        self.assertEqual(self.hub("policy", "switch_on_scoped", "false")[0], 0)
        self.assertIsNone(self.lend_for_current_export())

    def test_the_hub_reads_pool_usage_with_valid_tokens_only(self):
        self.poll()
        self.poll()  # bob and carol in the pool
        pool = self.hub_paths.store / "hub" / "pool"
        for path in pool.glob("*.json"):
            rec = json.loads(path.read_text())
            rec["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) + (
                3600_000 if "bob" in path.name else -1000)
            path.write_text(json.dumps(rec))
        self.usage["sk-ant-oat-ACCESS-bob"] = usage(("weekly_all", None, 20, 86400, True))
        out = io.StringIO()
        accounts.read_pool_usage(self.hub_paths, out)
        self.assertIn("pool usage bob@example.com: week 20%", out.getvalue())
        self.assertNotIn("pool usage carol", out.getvalue())  # expired access token: never used to read
        cache = json.loads((self.hub_paths.store / "hub" / "readings.json").read_text())
        self.assertEqual(cache["bob-uuid-0000"]["host"], "pool")

    def test_a_new_login_is_noticed_during_a_usage_backoff(self):
        self.poll()
        state = self.state()
        state.setdefault("poll", {})["backoff_until"] = int(time.time()) + 900
        self.paths.state.write_text(json.dumps(state))
        self.do_login("carol")  # someone runs /login on the host
        self.usage["sk-ant-oat-ACCESS-carol"] = WEEKLY_ONLY
        self.usage_calls.clear()
        code, text = self.poll()
        self.assertNotIn("backing off", text)
        self.assertEqual(self.usage_calls, ["sk-ant-oat-ACCESS-carol"])
        self.assertEqual(self.state()["active"], "carol-uuid-0000")

    def candidates(self):
        with accounts.Hub(self.hub_paths) as h:
            return [c[1] for c in accounts.pool_candidates(h, "laptop", h.reports(), time.time())]

    def test_the_account_resetting_soonest_goes_first(self):
        # Owner 11-15: use every account to 99%; room left at a reset is lost.
        self.set_reading("bob", ("weekly_all", None, 40, 5 * 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 80, 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()
        self.assertEqual(self.candidates(), ["carol-uuid-0000", "bob-uuid-0000"])

    def test_switch_point_is_99_percent_and_old_readings_do_not_count(self):
        self.hub("policy", "thresholds.weekly", "99")
        self.set_reading("bob", ("weekly_all", None, 98, 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 10, 2 * 86400, True), age=4 * 3600,
                         hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()
        self.assertEqual(self.candidates(), ["bob-uuid-0000"])  # 1-2% left still counts; carol's number is 4h old

    def test_low_room_account_ranks_after_a_fresh_account(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.set_reading("bob", ("weekly_all", None, 97, 1.4 * 86400, True),
                         hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 0, 6.4 * 86400, True),
                         hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()
        self.assertEqual(self.candidates(), ["carol-uuid-0000", "bob-uuid-0000"])

    def test_room_tier_precedes_reservation_for_normal_and_leftover_hosts(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 50, 2 * 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()
        self.hub("reserve", "bob@example.com", "--for", "laptop")
        self.assertEqual(self.candidates(), ["carol-uuid-0000", "bob-uuid-0000"])
        self.hub("policy", "leftover_hosts", "laptop")
        self.assertEqual(self.candidates(), ["carol-uuid-0000", "bob-uuid-0000"])
        self.hub("policy", "leftover_room", "1")
        self.assertEqual(self.candidates(), ["bob-uuid-0000", "carol-uuid-0000"])

    def prepare_projection_pool(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.hub("policy", "thresholds.session", "98")
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 20, 2 * 86400, True), hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()
        self.hub("assign", "laptop", "alice@example.com", "--auto")

    def test_dwell_only_yields_to_a_full_post_switch_reading_and_still_caps(self):
        self.prepare_projection_pool()
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(0, ("session", None, 98, 3600, True)))
        export.update(last_switch_at=now - 60, auto_switches_24h=0)
        reading = export["accounts"]["alice-uuid-0000"]["reading"]
        with accounts.Hub(self.hub_paths) as h:
            for at, percent, count in ((now - 60, 98, 0), (now - 61, 98, 0),
                                       (now + 1, 98, 0), (now, 97, 0), (now, 98, 24)):
                reading["at"], reading["limits"][0]["percent"], export["auto_switches_24h"] = at, percent, count
                self.assertFalse(bool(accounts.pool_lend(h, "laptop", export, h.reports(), now)))
            reading["at"], reading["limits"][0]["percent"], export["auto_switches_24h"] = now, 98, 23
            self.assertTrue(bool(accounts.pool_lend(h, "laptop", export, h.reports(), now)))

    def test_projection_uses_previous_checkin_and_records_reason(self):
        self.prepare_projection_pool()
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(600, ("session", None, 83, 3600, True)))
        export.update(last_switch_at=now - 3600, auto_switches_24h=0)
        with accounts.Hub(self.hub_paths) as h, mock.patch.object(accounts.time, "time", return_value=now):
            self.assertNotIn("lend", accounts.hub_checkin(h, export))
            reading = export["accounts"]["alice-uuid-0000"]["reading"]
            reading["at"] = now
            reading["limits"][0]["percent"] = 92
            reply = accounts.hub_checkin(h, export)
            self.assertIn("5h 92% (projected 101% by next reading); target", reply["lend"]["reason"])
        self.assertIn("projected 101%", self.hub("history")[1])

    def test_projection_requires_room_on_the_top_candidate(self):
        self.prepare_projection_pool()
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(0, ("session", None, 92, 3600, True)))
        export.update(last_switch_at=now - 3600, auto_switches_24h=0)
        previous = json.loads(json.dumps(export))
        old = previous["accounts"]["alice-uuid-0000"]["reading"]
        old["at"] -= 600
        old["limits"][0]["percent"] = 83
        with accounts.Hub(self.hub_paths) as h:
            reports = h.reports()
            other = {**previous, "active": "bob-uuid-0000"}
            self.assertFalse(bool(accounts.pool_lend(h, "laptop", export, reports, now, other)))
            export["last_switch_at"] = now - 60
            self.assertFalse(bool(accounts.pool_lend(h, "laptop", export, reports, now, previous)))
            export["last_switch_at"] = now - 3600
            export["auto_switches_24h"] = 24
            self.assertFalse(bool(accounts.pool_lend(h, "laptop", export, reports, now, previous)))
            export["auto_switches_24h"] = 0
            cache = accounts.load_json(h.dir / "readings.json")
            for uuid in ("bob-uuid-0000", "carol-uuid-0000"):
                cache[uuid]["limits"][0]["percent"] = 97
                for report in reports.values():
                    info = (report.get("export", {}).get("accounts") or {}).get(uuid) or {}
                    if info.get("reading"):
                        info["reading"]["limits"][0]["percent"] = 97
            accounts.atomic_write(h.dir / "readings.json", cache)
            self.assertFalse(bool(accounts.pool_lend(h, "laptop", export, reports, now, previous)))
            # Over threshold still uses low-room accounts as a last resort.
            export["accounts"]["alice-uuid-0000"]["reading"]["limits"][0]["percent"] = 98
            self.assertTrue(bool(accounts.pool_lend(h, "laptop", export, reports, now, previous)))

    def test_failed_429_near_limit_checkin_lends_before_the_next_reading(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.hub("policy", "thresholds.session", "98")
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True), hub="cm-manager",
                         host_name="laptop")
        self.poll()
        self.poll()
        self.hub("assign", "laptop", "alice@example.com", "--auto")
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(0, ("session", None, 90, 3600, True)))
        export.update(last_switch_at=now - 3600,
                      poll={"at": now, "ok": False, "reason": "usage requests are rate limited (HTTP 429)"})
        with mock.patch.object(accounts, "USAGE_INTERVAL_SECONDS", 9 * 60):
            with accounts.Hub(self.hub_paths) as h:
                reply = accounts.hub_checkin(h, export)
        self.assertEqual(reply["lend"]["record"]["oauthAccount"]["accountUuid"], "bob-uuid-0000")

    def test_hub_failed_poll_uses_the_cached_reading_age(self):
        self.prepare_projection_pool()
        now = int(time.time())
        with mock.patch.object(accounts, "USAGE_INTERVAL_SECONDS", 9 * 60):
            for percent, age, expected in ((80, 30 * 60, True), (50, 10 * 60, False)):
                export = host_export("laptop", active="alice", saved=["alice"],
                                     alice=(age, ("session", None, percent, 5 * 3600, True)))
                export.update(last_switch_at=now - 3600,
                              poll={"at": now, "ok": False, "reason": "usage request failed (HTTP 500)"})
                with accounts.Hub(self.hub_paths) as h:
                    lend = accounts.pool_lend(h, "laptop", export, h.reports(), now)
                self.assertEqual(bool(lend), expected)

    def test_hub_failed_poll_uses_a_distinct_measured_burn_rate(self):
        self.prepare_projection_pool()
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(30 * 60, ("session", None, 80, 5 * 3600, True)))
        export.update(last_switch_at=now - 3 * 3600,
                      poll={"at": now, "ok": False,
                            "reason": "usage requests are rate limited (HTTP 429)"})
        reading = export["accounts"]["alice-uuid-0000"]["reading"]
        reset = reading["limits"][0]["resets_at"]
        with accounts.Hub(self.hub_paths) as h:
            db = accounts.usage_hub_db(h)
            db.execute("DELETE FROM limit_readings WHERE engine='claude' AND account=? AND source_host=?",
                       ("alice@example.com", "laptop"))
            db.execute("INSERT INTO limit_readings VALUES(?,?,?,?,?,?,?)",
                       ("claude", "alice@example.com", "five_hour", 79, reset,
                        reading["at"] - 10 * 60, "laptop"))
            db.commit()
            # 1% in ten minutes is a slow burn: the age-aware projection stays
            # below 98%, so the host remains on its current account.
            self.assertIsNone(accounts.pool_lend(h, "laptop", export, h.reports(), now))
            db.execute("UPDATE limit_readings SET percent=? WHERE engine='claude' AND account=? "
                       "AND source_host=? AND limit_kind=?",
                       (70, "alice@example.com", "laptop", "five_hour"))
            db.commit()
            # 10% in ten minutes is the measured 60%/h burn that must still
            # trigger a lend after a failed poll.
            self.assertIsNotNone(accounts.pool_lend(h, "laptop", export, h.reports(), now))

    def test_pending_copy_eviction_can_lend_a_replacement(self):
        self.prepare_projection_pool()
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(0, ("weekly_all", None, 99, 86400, True)))
        export.update(last_switch_at=now - 3600, auto_switches_24h=0)
        with accounts.Hub(self.hub_paths) as h:
            export["active"] = "bob-uuid-0000"
            export["accounts"]["bob-uuid-0000"] = export["accounts"].pop("alice-uuid-0000")
            export["accounts"]["bob-uuid-0000"]["email"] = "bob@example.com"
            copies = h.copies()
            copies["bob-uuid-0000"] = {"borrower": "laptop", "evicting": True,
                                        "fallback": "alice-uuid-0000", "lent_at": now - 60}
            h.save_copies(copies)
            carol = h.pool().get("carol-uuid-0000")
            self.assertIsNotNone(carol)
            accounts.atomic_write(h.dir / "readings.json", {
                "carol-uuid-0000": {"at": now, "limits": accounts.parse_limits(
                    usage(("weekly_all", None, 10, 86400, True)))}})
            reply = accounts.hub_checkin(h, export)
        self.assertEqual(reply["lend"]["record"]["oauthAccount"]["accountUuid"], "carol-uuid-0000")

    def test_projection_refuses_an_unread_target_even_when_policy_allows_it(self):
        self.prepare_projection_pool()
        self.hub("policy", "auto_allow_unread", "true")
        now = int(time.time())
        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(0, ("session", None, 92, 3600, True)))
        export.update(last_switch_at=now - 3600, auto_switches_24h=0)
        previous = json.loads(json.dumps(export))
        previous["accounts"]["alice-uuid-0000"]["reading"]["at"] -= 600
        previous["accounts"]["alice-uuid-0000"]["reading"]["limits"][0]["percent"] = 83
        with accounts.Hub(self.hub_paths) as h:
            cache = accounts.load_json(h.dir / "readings.json")
            cache.pop("bob-uuid-0000")
            cache["carol-uuid-0000"]["limits"][0]["percent"] = 97
            accounts.atomic_write(h.dir / "readings.json", cache)
            self.assertEqual(accounts.pool_candidates(h, "laptop", h.reports(), now)[0][1], "bob-uuid-0000")
            self.assertFalse(bool(accounts.pool_lend(h, "laptop", export, h.reports(), now, previous)))

    def test_projection_rejects_invalid_history_and_respects_counted_limits(self):
        now = int(time.time())
        reset = now + 3600
        limit = {"kind": "session", "scope": None, "group": "all", "percent": 92, "resets_at": reset}
        reading = {"at": now, "limits": [limit]}
        previous = {"at": now - 600, "limits": [{**limit, "percent": 83}]}
        config = {"thresholds": {"session": 98, "weekly": 98}, "switch_on_scoped": False}
        self.assertEqual(accounts.projected_limits(reading, previous, config, now)[0][1], 101)
        for change in ({"at": now}, {"at": now + 1}, {"limits": []},
                       {"limits": [{**limit, "percent": 93}]},
                       {"limits": [{**limit, "percent": 83, "resets_at": reset + 1}]},
                       {"limits": [{**limit, "percent": 83, "resets_at": None}]}):
            self.assertEqual(accounts.projected_limits(reading, {**previous, **change}, config, now), [])
        self.assertEqual(accounts.projected_limits(reading, {**previous, "at": now - 3600}, config, now), [])
        scoped = {**limit, "kind": "weekly_scoped", "scope": "Fable"}
        old_scoped = {**scoped, "percent": 83}
        self.assertEqual(accounts.projected_limits({"at": now, "limits": [scoped]},
                         {"at": now - 600, "limits": [old_scoped]}, config, now), [])
        config["switch_on_scoped"] = True
        self.assertTrue(accounts.projected_limits({"at": now, "limits": [scoped]},
                        {"at": now - 600, "limits": [old_scoped]}, config, now))
        config["account_threshold"] = 94
        self.assertTrue(accounts.projected_limits({"at": now, "limits": [{**scoped, "percent": 90}]},
                        {"at": now - 600, "limits": [{**scoped, "percent": 85}]}, config, now))

    def test_pool_candidates_exclude_a_full_scoped_limit(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.set_reading("bob", ("weekly_scoped", "Fable", 98, 2 * 86400, False),
                         hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 10, 3 * 86400, True),
                         hub="cm-manager", host_name="laptop")
        self.poll()
        self.poll()
        self.assertEqual(self.candidates(), ["carol-uuid-0000"])

    def test_account_threshold_excludes_only_that_pool_account(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.set_reading("bob", ("weekly_all", None, 95, 2 * 86400, True))
        self.set_reading("carol", ("weekly_all", None, 95, 3 * 86400, True))
        self.poll()
        self.poll()
        self.hub("policy", "account_thresholds.bob@example.com", "94")
        self.assertEqual(self.candidates(), ["carol-uuid-0000"])

    def test_account_threshold_triggers_auto_lend_but_global_threshold_does_not(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.set_reading("bob", ("weekly_all", None, 10, 2 * 86400, True))
        self.set_reading("carol", ("weekly_all", None, 20, 3 * 86400, True))
        self.poll()
        self.poll()
        self.hub("assign", "laptop", "alice@example.com", "--auto")
        self.hub("policy", "account_thresholds.alice@example.com", "94")
        export = json.loads(self.run_cli("export")[1])
        export["accounts"]["alice-uuid-0000"]["reading"]["limits"][0]["percent"] = 94.5
        with accounts.Hub(self.hub_paths) as h:
            lend = accounts.pool_lend(h, "laptop", export, h.reports(), time.time())
        self.assertIsNotNone(lend)
        self.assertTrue(lend["switch"])

        self.poll()  # return the borrowed login before checking the unmodified policy
        with accounts.Hub(self.hub_paths) as h:
            h.desired["policy"].pop("account_thresholds", None)
            h.save("remove test account threshold")
            lend = accounts.pool_lend(h, "laptop", export, h.reports(), time.time())
        self.assertIsNone(lend)

    def test_account_threshold_applies_to_scoped_weekly_limits(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.hub("policy", "switch_on_scoped", "true")
        self.set_reading("bob", ("weekly_scoped", "Fable", 95, 2 * 86400, False))
        self.set_reading("carol", ("weekly_all", None, 10, 3 * 86400, True))
        self.poll()
        self.poll()
        self.hub("policy", "account_thresholds.bob@example.com", "94")
        self.assertEqual(self.candidates(), ["carol-uuid-0000"])

    def test_account_threshold_does_not_change_the_session_limit(self):
        self.hub("policy", "thresholds.session", "98")
        self.hub("policy", "thresholds.weekly", "98")
        self.set_reading("bob", ("session", None, 96, 5 * 3600, True),
                         ("weekly_all", None, 10, 2 * 86400, True))
        self.set_reading("carol", ("weekly_all", None, 20, 3 * 86400, True))
        self.poll()
        self.poll()
        self.hub("policy", "account_thresholds.bob@example.com", "94")
        self.assertIn("bob-uuid-0000", self.candidates())

    def test_room_by_account_uses_account_threshold(self):
        self.hub("policy", "thresholds.weekly", "98")
        self.hub("policy", "account_thresholds.bob@example.com", "94")
        self.other_host(host_export("cm-sessions", active="bob", saved=["bob"],
                                    bob=(0, ("weekly_all", None, 95, 86400, True))))
        with accounts.Hub(self.hub_paths) as h:
            room = accounts.room_by_account(h.reports(), h.desired["policy"], time.time())
        self.assertFalse(room["bob-uuid-0000"][0])

    def test_the_hub_renews_pool_logins_before_they_expire(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.poll()
        self.poll()
        pool = self.hub_paths.store / "hub" / "pool"
        for path in pool.glob("*.json"):
            rec = json.loads(path.read_text())
            rec["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) + 60_000  # expires in a minute
            path.write_text(json.dumps(rec))
        self.tokens.update(["sk-ant-oat-RENEWED-bob", "sk-ant-ort-RENEWED-bob"])

        def renew(oauth):
            if "bob" not in oauth["refreshToken"]:
                raise accounts.TokenRejected("the login was refused (HTTP 400); it needs a new /login")
            return {**oauth, "accessToken": "sk-ant-oat-RENEWED-bob", "refreshToken": "sk-ant-ort-RENEWED-bob",
                    "expiresAt": int(time.time() * 1000) + 8 * 3600_000}

        self.usage["sk-ant-oat-RENEWED-bob"] = usage(("weekly_all", None, 30, 86400, True))
        out = io.StringIO()
        with mock.patch.object(accounts, "refresh_login", side_effect=renew):
            accounts.read_pool_usage(self.hub_paths, out)
        self.assertIn("pool login renewed: bob@example.com", out.getvalue())
        self.assertIn("pool usage bob@example.com: week 30%", out.getvalue())
        with accounts.Hub(self.hub_paths) as h:
            pool_now = h.pool()
        self.assertEqual(pool_now["bob-uuid-0000"]["claudeAiOauth"]["refreshToken"], "sk-ant-ort-RENEWED-bob")
        self.assertTrue(pool_now["carol-uuid-0000"].get("needs_login"))  # refused: never lent
        self.assertEqual(list((pool / "renewing").glob("*")), [])
        self.assertIn("carol@example.com: the login was refused", self.hub("history")[1])
        refused = [a for a in self.alerts() if "carol@example.com: the hub's saved login was refused" in a]
        self.assertEqual(len(refused), 1, self.alerts())  # Owner hears once
        self.assertIn("run `cm-claude-accounts login` and sign in as carol@example.com", refused[0])
        with mock.patch.object(accounts, "refresh_login", side_effect=renew):
            accounts.read_pool_usage(self.hub_paths, io.StringIO())
        self.assertEqual(len([a for a in self.alerts() if "carol@example.com: the hub's saved" in a]), 1)
        self.files_outside_pool_have_no_tokens()

    def test_renewals_stop_after_a_failure_that_is_not_a_refusal(self):
        self.poll()
        self.poll()
        pool = self.hub_paths.store / "hub" / "pool"
        for path in pool.glob("*.json"):
            rec = json.loads(path.read_text())
            rec["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) + 60_000
            path.write_text(json.dumps(rec))
        calls = []

        def renew(oauth):
            calls.append(oauth["refreshToken"])
            raise accounts.AccountError("token refresh response was not understood")

        with mock.patch.object(accounts, "refresh_login", side_effect=renew):
            accounts.read_pool_usage(self.hub_paths, io.StringIO())
            accounts.read_pool_usage(self.hub_paths, io.StringIO())
        self.assertEqual(len(calls), 2)  # the first run's two, then paused
        self.assertIn("pool renewals paused 6 h", self.hub("history")[1])
        self.assertEqual(self.pool_uuids(), ["bob-uuid-0000", "carol-uuid-0000"])  # both back, not lost

    def test_a_reserved_account_is_the_hosts_next_and_others_hand_it_over(self):
        self.set_reading("bob", ("weekly_all", None, 10, 2 * 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 50, 86400, True), hub="cm-manager", host_name="laptop")
        self.usage[self.live_token()] = usage(("weekly_all", None, 50, 3 * 86400, True))  # alice has room
        self.poll()
        self.poll()  # bob and carol in the pool
        self.hub("reserve", "bob@example.com", "--for", "laptop")
        self.assertEqual(self.candidates(), ["bob-uuid-0000", "carol-uuid-0000"])  # mine first, despite the reset
        self.hub("release", "bob@example.com")
        self.hub("reserve", "alice@example.com", "--for", "cm-sessions")
        self.hub("assign", "laptop", "alice@example.com", "--auto", "--force")
        self.poll()  # alice is reserved for another host: the laptop moves off it with room left
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-carol")
        self.assertIn("reserved for cm-sessions", self.state()["history"][-1]["reason"])

    def test_a_leftovers_host_takes_the_least_room_above_five_percent(self):
        self.set_reading("bob", ("weekly_all", None, 30, 2 * 86400, True), hub="cm-manager", host_name="laptop")
        self.set_reading("carol", ("weekly_all", None, 92, 4 * 86400, True), hub="cm-manager", host_name="laptop")
        self.usage[self.live_token()] = usage(("weekly_all", None, 50, 3 * 86400, True))
        self.poll()
        self.poll()  # bob and carol in the pool
        self.hub("policy", "thresholds.weekly", "99")
        self.assertEqual(self.candidates(), ["bob-uuid-0000", "carol-uuid-0000"])  # soonest reset
        self.hub("policy", "leftover_hosts", "laptop")
        self.assertEqual(self.candidates(), ["carol-uuid-0000", "bob-uuid-0000"])  # 7% left before 69%
        self.hub("policy", "leftover_room", "10")
        self.assertEqual(self.candidates(), ["bob-uuid-0000", "carol-uuid-0000"])  # carol is under 10%

    def test_a_blank_host_borrows_its_first_login(self):
        self.poll()
        self.poll()
        for p in self.paths.accounts.glob("*.json"):
            p.unlink()
        creds = self.live()
        creds.pop("claudeAiOauth")
        self.paths.credentials.write_text(json.dumps(creds))
        self.hub("assign", "laptop", "carol@example.com", "--force")
        code, text = self.poll()
        self.assertIn("switched no login -> carol@example.com", text)


    # --- 12-09 fixes: copies honour reservations and pins, no stale donors,
    # a wanted login goes back sooner, and a gone host can be retired.

    def make_stale(self, host, minutes=60):
        with accounts.Hub(self.hub_paths) as h:
            path = h.dir / "reports" / f"{host}.json"
            report = json.loads(path.read_text())
            report["at"] -= minutes * 60
            path.write_text(json.dumps(report))

    def add_copy(self, name, borrower=None):
        uuid = f"{name}-uuid-0000"
        with accounts.Hub(self.hub_paths) as h:
            h.copy_path(uuid).parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            accounts.atomic_write(h.copy_path(uuid), h.pool()[uuid])
            copies = h.copies()
            copies[uuid] = {"borrower": borrower, "fingerprint": "x"}
            h.save_copies(copies)
        self.hub("policy", f"lend_caps.{name}@example.com", "week=98,five_hour=98")

    def lend_primary(self, name, host):
        with accounts.Hub(self.hub_paths) as h:
            os.rename(h.pool_dir / f"{name}-uuid-0000.json",
                      h.pool_dir / "lent" / f"{name}-uuid-0000.{host}.json")

    def copy_candidates(self, host):
        with mock.patch.object(accounts, "copy_conflict_hosts", return_value=[]):
            with accounts.Hub(self.hub_paths) as h:
                return [c[1] for c in accounts.pool_candidates(h, host, h.reports(), time.time())
                        if c[1].endswith("~copy")]

    def test_a_reserved_accounts_copy_is_its_hosts_way_in_once_the_primary_is_gone(self):
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        self.hub("reserve", "bob", "--for", "cm-sessions")
        self.add_copy("bob")
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        # Primary in the pool: the copy is spare for the light hosts' dregs.
        self.assertEqual(self.copy_candidates("laptop"), ["bob-uuid-0000~copy"])
        # 12-09 20:26Z: the primary is out (on F's disk); the copy is
        # cm-sessions' only way in and must not go to the laptop.
        self.lend_primary("bob", "f-sessions")
        self.assertEqual(self.copy_candidates("laptop"), [])
        self.assertEqual(self.copy_candidates("cm-sessions"), ["bob-uuid-0000~copy"])
        # The reserved host holding the primary frees the copy again.
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave", "bob"]))
        self.assertEqual(self.copy_candidates("laptop"), ["bob-uuid-0000~copy"])
        # ...but not while its report is stale.
        self.make_stale("cm-sessions")
        self.assertEqual(self.copy_candidates("laptop"), [])
        # A last-resort reservation never kept copies from others.
        self.hub("reserve", "bob", "--for", "cm-sessions", "--last-resort")
        self.assertEqual(self.copy_candidates("laptop"), ["bob-uuid-0000~copy"])

    def test_a_copy_a_host_is_pinned_to_waits_for_that_host(self):
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        self.add_copy("bob")
        self.lend_primary("bob", "cm-manager")
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        self.assertEqual(self.copy_candidates("laptop"), ["bob-uuid-0000~copy"])
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["cm-sessions"] = {"account": "bob-uuid-0000", "mode": "pin",
                                                 "once": True, "at": int(time.time())}
            h.save("pin cm-sessions to bob")
        # 12-09 20:35Z: cm-manager (auto) took the copy cm-sessions was waiting for.
        self.assertEqual(self.copy_candidates("laptop"), [])
        self.assertEqual(self.copy_candidates("cm-sessions"), ["bob-uuid-0000~copy"])
        self.make_stale("cm-sessions")  # a dead host waits for nothing
        self.assertEqual(self.copy_candidates("laptop"), ["bob-uuid-0000~copy"])

    def test_move_never_pins_a_stale_host_and_asks_the_copy_borrower_instead(self):
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        self.hub("reserve", "bob", "--for", "cm-sessions")
        self.add_copy("bob", borrower="cm-manager")
        self.lend_primary("bob", "f-sessions")
        self.other_host(host_export("f-sessions", active="bob", saved=["bob"]))
        self.make_stale("f-sessions")
        self.other_host(host_export("cm-manager", active="bob", saved=["bob", "dave"]))
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        code, text = self.hub("move", "cm-sessions", "bob", "--wait", "0")
        self.assertEqual(code, 1)
        self.assertIn("primary is on f-sessions (stale) and its lend copy is borrowed by cm-manager", text)
        self.assertIn("--donor-to ACCOUNT for cm-manager", text)
        code, text = self.hub("move", "cm-sessions", "bob", "--donor-to", "carol", "--wait", "0")
        self.assertEqual(code, 0, text)
        self.assertIn("f-sessions: report 60 min old; not moved", text)
        self.assertIn("cm-manager: to carol@example.com (gives up bob@example.com)", text)
        self.assertIn("cm-sessions gets bob@example.com's lend copy once cm-manager returns it", text)
        with accounts.Hub(self.hub_paths) as h:
            hosts = h.desired["hosts"]
            self.assertNotIn("f-sessions", hosts)
            self.assertEqual((hosts["cm-manager"]["account"], hosts["cm-manager"]["once"]),
                             ("carol-uuid-0000", True))
            self.assertEqual(hosts["cm-sessions"]["account"], "bob-uuid-0000")
            # It takes the copy, so it does not join the primary's reservation twice.
            self.assertEqual(h.desired["reservations"]["bob-uuid-0000"]["for"], ["cm-sessions"])
            # The waiting host is announced to the borrower (bug 3, hub half).
            reply = accounts.hub_checkin(h, host_export("cm-manager", active="carol", saved=["bob", "carol"]))
        self.assertEqual(reply.get("wanted"), ["bob-uuid-0000"])

    def test_move_refuses_when_only_a_stale_host_has_the_account(self):
        self.poll()
        self.poll()
        with accounts.Hub(self.hub_paths) as h:
            primary = h.pool()["bob-uuid-0000"]
        self.lend_primary("bob", "f-sessions")
        self.other_host(host_export("f-sessions", active="bob", saved=["bob"]))
        self.make_stale("f-sessions")
        code, text = self.hub("move", "laptop", "bob", "--donor-to", "carol", "--wait", "0")
        self.assertEqual(code, 1)
        self.assertIn("primary is on f-sessions, whose report is stale", text)
        with accounts.Hub(self.hub_paths) as h:
            self.assertNotIn("f-sessions", h.desired["hosts"])
        # With the primary back in the pool the stale report does not matter.
        with accounts.Hub(self.hub_paths) as h:
            accounts.atomic_write(h.pool_dir / "bob-uuid-0000.json", primary)
        code, text = self.hub("move", "laptop", "bob", "--wait", "0")
        self.assertEqual(code, 0, text)
        self.assertNotIn("f-sessions", text)

    def test_a_login_another_host_waits_for_goes_back_after_a_minute(self):
        state = self.state()
        now = time.time()
        state["active"] = "alice-uuid-0000"
        state.setdefault("history", []).append({"event": "switch", "at": int(now) - 90,
                                                "account": "alice-uuid-0000",
                                                "previous": "bob-uuid-0000"})
        self.assertNotIn("bob-uuid-0000", accounts.spares_to_return(self.paths, state, now))
        self.assertAlmostEqual(accounts.return_due_in(state, now), 210, delta=2)
        state.setdefault("hub", {})["reply"] = {"wanted": ["bob-uuid-0000"]}
        self.assertIn("bob-uuid-0000", accounts.spares_to_return(self.paths, state, now))
        self.assertNotIn("alice-uuid-0000", accounts.spares_to_return(self.paths, state, now))
        state["history"][-1]["at"] = int(now) - 30
        self.assertNotIn("bob-uuid-0000", accounts.spares_to_return(self.paths, state, now))
        self.assertAlmostEqual(accounts.return_due_in(state, now), 30, delta=2)

    def test_checkin_reply_lists_only_accounts_other_live_hosts_wait_for(self):
        self.poll()
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["cm-sessions"] = {"account": "bob-uuid-0000", "mode": "pin", "at": 0}
            h.desired["hosts"]["f-sessions"] = {"account": "carol-uuid-0000", "mode": "pin", "at": 0}
            h.save("pins")
            self.assertEqual(accounts.hub_checkin(h, host_export("laptop", active="alice"))
                             .get("wanted"), ["bob-uuid-0000"])
            self.assertNotIn("wanted", accounts.hub_checkin(
                h, host_export("cm-sessions", active="dave", saved=["dave"])))

    def test_retire_host_forgets_a_gone_machine(self):
        self.poll()
        self.poll()
        self.other_host(host_export("f-sessions", active="bob", saved=["bob", "dave"]))
        self.lend_primary("bob", "f-sessions")
        self.hub("reserve", "carol", "--for", "cm-sessions,f-sessions")
        self.hub("reserve", "dave", "--for", "f-sessions")
        self.hub("policy", "leftover_hosts", "laptop,f-sessions")
        code, text = self.hub("retire-host", "f-sessions")
        self.assertEqual(code, 1)
        self.assertIn("--force to retire a live host", text)
        self.make_stale("f-sessions", minutes=120)
        code, text = self.hub("retire-host", "f-sessions")
        self.assertEqual(code, 0, text)
        self.assertIn("carol@example.com: reservation no longer for f-sessions", text)
        self.assertIn("dave@example.com: reservation no longer for f-sessions (now for nobody)", text)
        self.assertIn("bob@example.com: primary still lent to f-sessions", text)
        self.assertIn("leftover_hosts: f-sessions removed", text)
        with accounts.Hub(self.hub_paths) as h:
            self.assertNotIn("f-sessions", h.reports())
            self.assertNotIn("f-sessions", h.desired["hosts"])
            self.assertEqual(h.desired["reservations"]["carol-uuid-0000"]["for"], ["cm-sessions"])
            self.assertEqual(h.desired["policy"]["leftover_hosts"], ["laptop"])
            retired = h.dir / "retired-hosts"
            self.assertTrue((retired / "f-sessions.json").exists())
            self.assertEqual(stat.S_IMODE(retired.stat().st_mode), 0o700)
        self.assertNotIn("\n  f-sessions ", self.hub("status")[1])  # no host row
        self.assertEqual(self.hub("retire-host", "f-sessions")[0], 1)  # unknown now
        self.files_outside_pool_have_no_tokens()


class LendCopyTests(HubHarness):
    def setUp(self):
        super().setUp()
        self.assertEqual(self.hub("policy", "pool", "on")[0], 0)
        self.assertEqual(self.hub("policy", "lend_caps.bob@example.com", "week=80,five_hour=60")[0], 0)
        accounts.init_store(self.hub_paths)
        state = {"config": {"host_name": "cm-manager"}}
        accounts.atomic_write(self.hub_paths.state, state)
        self.primary = json.loads((self.paths.accounts / "bob-uuid-0000.json").read_text())
        accounts.save_account(self.hub_paths, self.primary)
        self.folder = self.paths.store.parent / "lend-incoming"
        (self.folder / "accounts").mkdir(parents=True, mode=0o700)
        self.copy = {"oauthAccount": profile("bob"), "claudeAiOauth": login("bob-copy")}
        self.tokens.update(self.copy["claudeAiOauth"][k] for k in ("accessToken", "refreshToken"))
        self.anthropic[self.copy["claudeAiOauth"]["accessToken"]] = "bob-uuid-0000"
        self.write_copy(self.copy)
        self.manager_reading(20, 30)
        self.assertEqual(self.hub("reserve", "bob@example.com", "--for", "cm-manager")[0], 0)

    def write_copy(self, record):
        accounts.atomic_write(self.folder / "accounts" / "bob-uuid-0000.json", record)

    def manager_reading(self, week, session):
        self.other_host(host_export("cm-manager", active="bob", saved=["bob"],
            bob=(0, ("weekly_all", None, week, 86400, True), ("session", None, session, 3600, True))))

    def import_copy(self):
        code, text = self.hub("import-lend-copy", "bob@example.com", str(self.folder))
        self.assertEqual(code, 0, text)

    def borrower_export(self, active="alice", saved=(), week=20, session=30):
        readings = {"alice": (0, ("weekly_all", None, 99, 86400, True))} if active == "alice" else {}
        if active == "bob":
            readings["bob"] = (0, ("weekly_all", None, week, 86400, True),
                               ("session", None, session, 3600, True))
        exp = host_export("borrower", active=active, saved=set(saved) | {"alice"}, **readings)
        exp["last_switch_at"] = 0
        return exp

    def lend(self, exp):
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["borrower"] = {"mode": "auto"}
            h.save()
            return accounts.hub_checkin(h, exp)

    def test_import_validation_permissions_and_status(self):
        self.write_copy(self.primary)
        self.assertEqual(self.hub("import-lend-copy", "bob@example.com", str(self.folder))[0], 1)
        self.write_copy(self.copy)
        self.anthropic[self.copy["claudeAiOauth"]["accessToken"]] = "other-uuid"
        self.assertEqual(self.hub("import-lend-copy", "bob@example.com", str(self.folder))[0], 1)
        self.anthropic[self.copy["claudeAiOauth"]["accessToken"]] = "bob-uuid-0000"
        self.assertEqual(self.hub("import-lend-copy", "unknown@example.com", str(self.folder))[0], 1)
        self.import_copy()
        self.assertEqual(self.hub("import-lend-copy", "bob@example.com", str(self.folder))[0], 1)
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(stat.S_IMODE(h.copy_path("bob-uuid-0000").stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(h.copy_path("bob-uuid-0000").parent.stat().st_mode), 0o700)
        view = json.loads(self.hub("status", "--json")[1])["accounts"]["bob-uuid-0000"]
        self.assertEqual(view["lend_copy"]["caps"], {"week": 80, "five_hour": 60})
        self.assertTrue(view["lend_copy"]["available"])
        self.assertIn("lend copy", self.hub("status")[1])
        self.assertEqual(json.loads((self.hub_paths.accounts / "bob-uuid-0000.json").read_text()), self.primary)

    def test_pin_assigns_an_available_lend_copy(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        self.other_host(self.borrower_export())
        with accounts.Hub(self.hub_paths) as h:
            h.desired["reservations"].pop("bob-uuid-0000", None)
            h.save()
            message = accounts.hub_assign(h, "borrower", "bob@example.com", "pin", False)
            self.assertIn("pin bob@example.com", message)
            reply = accounts.hub_checkin(h, self.borrower_export())
        self.assertEqual(reply["lend"]["record"]["oauthAccount"]["accountUuid"], "bob-uuid-0000")

    def test_missing_borrower_reading_waits_for_a_post_lend_lender_cap(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        self.assertIn("lend", self.lend(self.borrower_export()))
        borrower = self.borrower_export("bob", ["bob"])
        borrower["accounts"]["bob-uuid-0000"]["reading"] = None
        with accounts.Hub(self.hub_paths) as h:
            reports = h.reports()
            self.assertIsNone(accounts.borrowed_copy_over_cap(h, "borrower", borrower, reports, time.time()))
            lender = self.remote_holder(accounts.login_fingerprint(self.primary), week=80, age=0)
            reports["holder"] = {"at": int(time.time()), "export": lender}
            self.assertEqual(accounts.borrowed_copy_over_cap(h, "borrower", borrower, reports,
                                                             time.time()), "bob-uuid-0000")

    def test_older_lender_projection_does_not_override_fresher_borrower_reading(self):
        # Live 2026-12-04: the borrower read 94% a minute ago, another holder's
        # 18-minute-old 94% projected at the default burn rate crossed the 98
        # cap, and the hub tried to evict a copy that still had room.
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        self.assertIn("lend", self.lend(self.borrower_export()))
        borrower = self.borrower_export("bob", ["bob"], week=78)
        holder = self.remote_holder(week=78, age=1200)
        now = time.time()
        with accounts.Hub(self.hub_paths) as h:
            copies = h.copies()
            copies["bob-uuid-0000"]["lent_at"] = int(now) - 3600
            h.save_copies(copies)
            reports = h.reports()
            reports["holder"] = {"at": int(now), "export": holder}
            accounts.atomic_write(h.dir / "readings.json", {})  # only these reports count
            self.assertIsNone(accounts.borrowed_copy_over_cap(h, "borrower", borrower, reports, now))
            # The same projection still evicts when the borrower's reading is older.
            borrower["accounts"]["bob-uuid-0000"]["reading"]["at"] = int(now) - 1800
            self.assertEqual(accounts.borrowed_copy_over_cap(h, "borrower", borrower, reports, now),
                             "bob-uuid-0000")
            # And with no borrower reading the newest other reading decides.
            borrower["accounts"]["bob-uuid-0000"]["reading"] = None
            reports["third"] = {"at": int(now),
                                "export": host_export("third", saved=["bob"],
                                                      bob=(1, ("weekly_all", None, 70, 86400, True)))}
            self.assertIsNone(accounts.borrowed_copy_over_cap(h, "borrower", borrower, reports, now))

    def remote_holder(self, fingerprint=None, week=20, session=30, age=0):
        exp = host_export("holder", active="bob", saved=["bob"],
                          bob=(age, ("weekly_all", None, week, 86400, True),
                               ("session", None, session, 3600, True)))
        if fingerprint is not None:
            exp["accounts"]["bob-uuid-0000"]["login_fingerprint"] = fingerprint
        return exp

    def use_remote_holder(self, fingerprint=None):
        (self.hub_paths.accounts / "bob-uuid-0000.json").unlink()
        with accounts.Hub(self.hub_paths) as h:
            h.desired["reservations"].pop("bob-uuid-0000", None)
            h.save()
            (h.dir / "reports/cm-manager.json").unlink()
        self.other_host(self.remote_holder(fingerprint))

    def test_import_remote_holder_requires_distinct_reported_fingerprint(self):
        self.use_remote_holder()
        code, message = self.hub("import-lend-copy", "bob@example.com", str(self.folder))
        self.assertEqual(code, 1)
        self.assertIn("missing login fingerprint from holder", message)
        self.assertIn("update the host or wait for its next check-in", message)
        self.other_host(self.remote_holder(accounts.login_fingerprint(self.copy)))
        code, message = self.hub("import-lend-copy", "bob@example.com", str(self.folder))
        self.assertEqual(code, 1)
        self.assertIn("login matches an account held on holder", message)
        self.other_host(self.remote_holder(accounts.login_fingerprint(self.primary)))
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.copies()["bob-uuid-0000"]["fingerprint"], accounts.login_fingerprint(self.copy))

    def test_remote_active_holder_copy_lending_and_shared_caps(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(any(c[1] == "bob-uuid-0000~copy" for c in
                                accounts.pool_candidates(h, "borrower", h.reports(), time.time())))
            self.assertFalse(any(c[1] == "bob-uuid-0000~copy" for c in
                                 accounts.pool_candidates(h, "holder", h.reports(), time.time())))
        self.assertIn("lend", self.lend(self.borrower_export()))
        # A newer borrower reading cannot conceal the holder's recent cap.
        holder = self.remote_holder(accounts.login_fingerprint(self.primary), week=80, age=0)
        self.other_host(holder)
        borrower = self.borrower_export("bob", ["bob"], week=20)
        reply = self.lend(borrower)
        self.assertEqual(reply["entry"]["account"], "alice-uuid-0000")
        self.assertNotIn("lend", reply)
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(h.copies()["bob-uuid-0000"]["evicting"])
            self.assertIn("blocked_at", h.copies()["bob-uuid-0000"])
        returned = self.borrower_export("alice", ["bob"])
        returned["returning"] = {"bob-uuid-0000": self.copy}
        self.assertIn("bob-uuid-0000", self.lend(returned)["returned"])
        with accounts.Hub(self.hub_paths) as h:
            blocked = h.copies()["bob-uuid-0000"]["blocked_at"]
            self.assertFalse(any(c[1] == "bob-uuid-0000~copy" for c in
                                 accounts.pool_candidates(h, "borrower", h.reports(), blocked)))
        holder = self.remote_holder(accounts.login_fingerprint(self.primary))
        holder["accounts"]["bob-uuid-0000"]["reading"]["at"] = blocked + 1
        self.other_host(holder)
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(any(c[1] == "bob-uuid-0000~copy" for c in
                                accounts.pool_candidates(h, "borrower", h.reports(), blocked + 1)))

    def test_weekly_only_copy_lends_and_evicts_at_week_cap(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        holder = self.remote_holder(accounts.login_fingerprint(self.primary))
        holder["accounts"]["bob-uuid-0000"]["reading"]["limits"] = accounts.parse_limits(
            usage(("weekly_all", None, 20, 86400, True),
                  ("weekly_scoped", "opus", 30, 86400, False)))
        self.other_host(holder)
        reply = self.lend(self.borrower_export())
        self.assertEqual(reply["lend"]["record"]["oauthAccount"]["accountUuid"], "bob-uuid-0000")
        borrower = self.borrower_export("bob", ["bob"])
        reading = borrower["accounts"]["bob-uuid-0000"]["reading"]
        reading["limits"] = accounts.parse_limits(usage(("weekly_all", None, 79, 86400, True),
                                                       ("weekly_scoped", "opus", 30, 86400, False)))
        reply = self.lend(borrower)
        self.assertNotIn("lend", reply)
        self.assertNotEqual((reply.get("entry") or {}).get("account"), "alice-uuid-0000")
        reading["limits"] = accounts.parse_limits(usage(("weekly_all", None, 80, 86400, True),
                                                       ("weekly_scoped", "opus", 30, 86400, False)))
        reply = self.lend(borrower)
        self.assertEqual(reply["entry"]["account"], "alice-uuid-0000")
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(h.copies()["bob-uuid-0000"]["evicting"])

    def test_copy_without_weekly_reading_is_never_lent(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        holder = self.remote_holder(accounts.login_fingerprint(self.primary))
        reading = holder["accounts"]["bob-uuid-0000"]["reading"]
        reading["limits"] = accounts.parse_limits(usage(("weekly_scoped", "opus", 20, 86400, False)))
        self.other_host(holder)
        # Replace the cached earlier complete reading with the current one.
        with accounts.Hub(self.hub_paths) as h:
            accounts.atomic_write(h.dir / "readings.json", {"bob-uuid-0000": reading})
            self.assertFalse(any(c[1] == "bob-uuid-0000~copy" for c in
                                 accounts.pool_candidates(h, "borrower", h.reports(), time.time())))
        self.assertNotIn("lend", self.lend(self.borrower_export()))

    def test_borrower_without_weekly_reading_is_not_evicted(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        self.assertIn("lend", self.lend(self.borrower_export()))
        borrower = self.borrower_export("bob", ["bob"])
        borrower["accounts"]["bob-uuid-0000"]["reading"]["limits"] = accounts.parse_limits(
            usage(("weekly_scoped", "opus", 20, 86400, False)))
        reply = self.lend(borrower)
        self.assertEqual((reply.get("entry") or {}).get("mode"), "auto")
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.copies()["bob-uuid-0000"]["borrower"], "borrower")

    def test_holder_fingerprint_conflict_blocks_copy_and_records_event(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        self.other_host(self.remote_holder(accounts.login_fingerprint(self.copy)))
        with accounts.Hub(self.hub_paths) as h:
            self.assertFalse(any(c[1] == "bob-uuid-0000~copy" for c in
                                 accounts.pool_candidates(h, "borrower", h.reports(), time.time())))
            events = [e for e in h.events() if "conflicts with login held on holder" in e.get("text", "")]
            self.assertEqual(len(events), 1)
        self.other_host(self.remote_holder(accounts.login_fingerprint(self.copy)))
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(len([e for e in h.events() if "conflicts with login held on holder" in e.get("text", "")]), 1)
        self.other_host(self.remote_holder(accounts.login_fingerprint(self.primary)))
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(any(c[1] == "bob-uuid-0000~copy" for c in
                                accounts.pool_candidates(h, "borrower", h.reports(), time.time())))
        self.hub_files_have_no_tokens_except_copy()

    def test_conflict_detects_borrower_rotation_and_survives_return(self):
        self.use_remote_holder(accounts.login_fingerprint(self.primary))
        self.import_copy()
        self.assertIn("lend", self.lend(self.borrower_export()))
        rotated = {**self.copy, "claudeAiOauth": {**self.copy["claudeAiOauth"],
                   "refreshToken": "new-copy-refresh-token"}}
        self.tokens.add(rotated["claudeAiOauth"]["refreshToken"])
        exp = self.borrower_export("bob", ["bob"])
        exp["accounts"]["bob-uuid-0000"]["login_fingerprint"] = accounts.login_fingerprint(rotated)
        self.lend(exp)
        self.other_host(self.remote_holder(accounts.login_fingerprint(rotated)))
        exp = self.borrower_export("alice", ["bob"])
        exp["returning"] = {"bob-uuid-0000": rotated}
        self.assertIn("bob-uuid-0000", self.lend(exp)["returned"])
        with accounts.Hub(self.hub_paths) as h:
            self.assertFalse(any(c[1] == "bob-uuid-0000~copy" for c in
                                 accounts.pool_candidates(h, "another", h.reports(), time.time())))
            self.assertEqual(len([e for e in h.events() if "conflicts with login held on holder" in e.get("text", "")]), 1)
        self.hub_files_have_no_tokens_except_copy()

    def hub_files_have_no_tokens_except_copy(self):
        with accounts.Hub(self.hub_paths) as h:
            for path in h.dir.rglob("*"):
                if path.is_file() and path != h.copy_path("bob-uuid-0000"):
                    for token in self.tokens:
                        self.assertNotIn(token.encode(), path.read_bytes(), path)

    def test_order_and_reserved_host_is_untouched(self):
        self.import_copy()
        carol = json.loads((self.paths.accounts / "carol-uuid-0000.json").read_text())
        with accounts.Hub(self.hub_paths) as h:
            h.pool_put(carol)
            h.desired["reservations"]["carol-uuid-0000"] = {"for": ["other"], "last_resort": True}
            accounts.atomic_write(h.dir / "readings.json", {"carol-uuid-0000": {"at": int(time.time()),
                "limits": accounts.parse_limits(usage(("weekly_all", None, 20, 86400, True)))}})
            candidates = accounts.pool_candidates(h, "borrower", h.reports(), time.time())
            self.assertEqual([c[1] for c in candidates], ["carol-uuid-0000", "bob-uuid-0000~copy"])
            self.assertFalse(any(c[1].endswith("~copy") for c in accounts.pool_candidates(h, "cm-manager", h.reports(), time.time())))
        self.assertEqual(json.loads((self.hub_paths.accounts / "bob-uuid-0000.json").read_text()), self.primary)

    def test_low_room_pool_account_ranks_after_lend_copies(self):
        # 11-28 12:29Z: a 97% 5h account ranked ahead of a copy with room.
        self.import_copy()
        carol = json.loads((self.paths.accounts / "carol-uuid-0000.json").read_text())
        with accounts.Hub(self.hub_paths) as h:
            h.pool_put(carol)
            # Test default session threshold is 80: 75% lasts ~5 min, 50% ~30 min.
            for pct, expected in ((75, ["bob-uuid-0000~copy", "carol-uuid-0000"]),
                                  (50, ["carol-uuid-0000", "bob-uuid-0000~copy"])):
                with self.subTest(session=pct):
                    accounts.atomic_write(h.dir / "readings.json", {"carol-uuid-0000": {"at": int(time.time()),
                        "limits": accounts.parse_limits(usage(("session", None, pct, 3600, True),
                                                              ("weekly_all", None, 20, 86400, True)))}})
                    candidates = accounts.pool_candidates(h, "borrower", h.reports(), time.time())
                    self.assertEqual([c[1] for c in candidates], expected)

    def drop_bob_from_manager_report(self, h):
        """The copy becomes bob's only login: no report lists bob."""
        report = h.reports()["cm-manager"]
        del report["export"]["accounts"]["bob-uuid-0000"]
        report["export"]["active"] = None
        accounts.atomic_write(h.dir / "reports/cm-manager.json", report)

    def cache_bob_week(self, h, week):
        accounts.atomic_write(h.dir / "readings.json", {"bob-uuid-0000": {"at": int(time.time()),
            "limits": accounts.parse_limits(usage(("weekly_all", None, week, 86400, True)))}})

    def test_idle_copy_with_no_reporting_host_is_still_listed(self):
        # 12-10 00:40Z: bender192801@outlook.com's copy, back in the pool after an
        # eviction, was its only login; the usage panel dropped the account.
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            self.drop_bob_from_manager_report(h)
            self.assertNotIn("bob-uuid-0000", accounts.hub_emails(h.reports()))
            for week, room in ((56, True), (99, False)):
                with self.subTest(week=week):
                    self.cache_bob_week(h, week)
                    bob = accounts.hub_status_view(h, time.time())["accounts"]["bob-uuid-0000"]
                    self.assertEqual(bob["email"], "bob@example.com")
                    self.assertEqual(bob["room"], room)
                    self.assertEqual(bob["reading"]["limits"][0]["percent"], week)
                    self.assertTrue(bob["lend_copy"]["available"])
                    self.assertIn("bob@example.com", [a["email"] for a in
                                  accounts.usage_snapshot_accounts(h, time.time())
                                  if a["engine"] == "claude"])
            h.copy_path("bob-uuid-0000").unlink()
            self.assertNotIn("bob-uuid-0000", accounts.hub_status_view(h, time.time())["accounts"])
        self.hub_files_have_no_tokens_except_copy()

    def test_low_room_alert_counts_an_idle_copy(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            self.drop_bob_from_manager_report(h)
            self.cache_bob_week(h, 20)
            h.desired["policy"]["low_room_accounts"] = 50  # alert whatever the other test accounts hold
            h.desired["low_alert"] = {}  # setUp's check-ins already alerted once
            h.save()
            accounts.hub_check_low(h, h.reports(), time.time())
        low = [a for a in self.alerts() if "running low" in a]
        self.assertEqual(len(low), 1, self.alerts())
        self.assertRegex(low[0], r"have room \([^)]*bob@example\.com")

    def test_caps_switch_and_return_to_copy_slot(self):
        for week, session in ((80, 30), (20, 60)):
            with self.subTest(week=week, session=session):
                if not (self.hub_paths.store / "hub/lend-copies.json").exists():
                    self.import_copy()
                first = self.lend(self.borrower_export())
                self.assertEqual(first["lend"]["record"]["claudeAiOauth"]["refreshToken"], self.copy["claudeAiOauth"]["refreshToken"])
                with accounts.Hub(self.hub_paths) as h:
                    self.assertFalse(any(c[1].endswith("~copy") for c in
                                         accounts.pool_candidates(h, "another", h.reports(), time.time())))
                    view = accounts.hub_status_view(h, time.time())
                    self.assertEqual(view["accounts"]["bob-uuid-0000"]["lend_copy"]["borrower"], "borrower")
                carol = json.loads((self.paths.accounts / "carol-uuid-0000.json").read_text())
                with accounts.Hub(self.hub_paths) as h:
                    h.pool_put(carol)
                    accounts.atomic_write(h.dir / "readings.json", {"carol-uuid-0000": {"at": int(time.time()),
                        "limits": accounts.parse_limits(usage(("weekly_all", None, 20, 86400, True)))}})
                self.manager_reading(week, session)
                exp = self.borrower_export("bob", ["bob"], week, session)
                exp["last_switch_at"] = time.time()  # caps bypass dwell and daily switch limit
                exp["auto_switches_24h"] = 24
                reply = self.lend(exp)
                self.assertEqual(reply["lend"]["record"]["oauthAccount"]["accountUuid"], "carol-uuid-0000")
                exp = self.borrower_export("carol", ["bob", "carol"])
                exp["returning"] = {"bob-uuid-0000": self.copy}
                reply = self.lend(exp)
                self.assertIn("bob-uuid-0000", reply["returned"])
                with accounts.Hub(self.hub_paths) as h:
                    self.assertEqual(json.loads(h.copy_path("bob-uuid-0000").read_text()), self.copy)
                    self.assertFalse((h.pool_dir / "bob-uuid-0000.json").exists())
                    self.assertIsNone(h.copies()["bob-uuid-0000"]["borrower"])
                    # Remove the unconfirmed carol lend for the next iteration.
                    (h.pool_dir / "lent" / "carol-uuid-0000.borrower.json").unlink(missing_ok=True)
                with accounts.Hub(self.hub_paths) as h:
                    copies = h.copies()
                    copies["bob-uuid-0000"]["blocked_at"] = int(time.time()) - 1
                    h.save_copies(copies)
                self.manager_reading(20, 30)
                with accounts.Hub(self.hub_paths) as h:
                    report = h.reports()["cm-manager"]
                    report["export"]["accounts"]["bob-uuid-0000"]["reading"]["at"] = int(time.time()) + 1
                    accounts.atomic_write(h.dir / "reports/cm-manager.json", report)

    def test_same_second_reading_cannot_hide_borrower_cap(self):
        self.import_copy()
        self.lend(self.borrower_export())
        now = int(time.time())
        borrower = self.borrower_export("bob", ["bob"], week=20, session=60)
        manager = host_export("cm-manager", active="bob", saved=["bob"],
                              bob=(0, ("weekly_all", None, 20, 86400, True),
                                   ("session", None, 30, 3600, True)))
        borrower["accounts"]["bob-uuid-0000"]["reading"]["at"] = now
        manager["accounts"]["bob-uuid-0000"]["reading"]["at"] = now
        with accounts.Hub(self.hub_paths) as h:
            carol = json.loads((self.paths.accounts / "carol-uuid-0000.json").read_text())
            h.pool_put(carol)
            accounts.atomic_write(h.dir / "readings.json", {"carol-uuid-0000": {"at": now,
                "limits": accounts.parse_limits(usage(("weekly_all", None, 20, 86400, True)))}})
            reports = h.reports()
            reports["cm-manager"] = {"at": now, "export": manager}
            reports["borrower"] = {"at": now, "export": borrower}
            reply = accounts.pool_lend(h, "borrower", borrower, reports, now)
            self.assertEqual(reply["record"]["oauthAccount"]["accountUuid"], "carol-uuid-0000")

    def test_existing_host_borrows_switches_and_returns_copy(self):
        self.import_copy()
        for name in ("bob", "carol"):
            (self.paths.accounts / f"{name}-uuid-0000.json").unlink()
        self.age_last_switch(3600)
        self.usage[self.live_token()] = usage(("weekly_all", None, 99, 86400, True))
        self.usage[self.copy["claudeAiOauth"]["accessToken"]] = usage(
            ("weekly_all", None, 20, 86400, True), ("session", None, 30, 3600, True))
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["laptop"] = {"mode": "auto"}
            h.save()
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.live_email(), "bob@example.com")
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.copies()["bob-uuid-0000"]["borrower"], "laptop")
            carol = {"oauthAccount": profile("carol"), "claudeAiOauth": login("carol-target")}
            h.pool_put(carol)
            accounts.atomic_write(h.dir / "readings.json", {"carol-uuid-0000": {"at": int(time.time()),
                "limits": accounts.parse_limits(usage(("weekly_all", None, 20, 86400, True)))}})
        self.usage[carol["claudeAiOauth"]["accessToken"]] = usage(("weekly_all", None, 20, 86400, True))
        self.usage[self.copy["claudeAiOauth"]["accessToken"]] = usage(
            ("weekly_all", None, 20, 86400, True), ("session", None, 60, 3600, True))
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.live_email(), "carol@example.com")
        self.age_last_switch(3600)
        state = self.state()
        for event in state["history"]:
            if event.get("event") == "borrowed":
                event["at"] -= 3600
        accounts.atomic_write(self.paths.state, state)
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        with accounts.Hub(self.hub_paths) as h:
            returned = json.loads(h.copy_path("bob-uuid-0000").read_text())
            self.assertEqual(returned["claudeAiOauth"], self.copy["claudeAiOauth"])
            self.assertEqual(returned["oauthAccount"], self.copy["oauthAccount"])
            self.assertIsNone(h.copies()["bob-uuid-0000"]["borrower"])
        self.assertEqual(json.loads((self.hub_paths.accounts / "bob-uuid-0000.json").read_text()), self.primary)

    def test_reborrow_checks_all_newest_readings_when_timestamps_tie(self):
        self.import_copy()
        now = int(time.time())
        with accounts.Hub(self.hub_paths) as h:
            copies = h.copies()
            copies["bob-uuid-0000"]["blocked_at"] = now - 1
            h.save_copies(copies)
            report = h.reports()["cm-manager"]
            report["export"]["accounts"]["bob-uuid-0000"]["reading"]["at"] = now
            accounts.atomic_write(h.dir / "reports/cm-manager.json", report)
            accounts.atomic_write(h.dir / "readings.json", {"bob-uuid-0000": {"at": now,
                "limits": accounts.parse_limits(usage(("weekly_all", None, 20, 86400, True),
                                                      ("session", None, 60, 3600, True)))}})
            self.assertFalse(any(c[1].endswith("~copy") for c in
                                 accounts.pool_candidates(h, "borrower", h.reports(), now)))

    def test_copy_is_not_lent_without_a_held_fallback(self):
        self.import_copy()
        exp = host_export("borrower")
        exp["last_switch_at"] = 0
        reply = self.lend(exp)
        self.assertNotIn("lend", reply)
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(h.copy_path("bob-uuid-0000").exists())
            self.assertIsNone(h.copies()["bob-uuid-0000"]["borrower"])

    def test_copy_can_use_another_held_login_if_the_previous_one_is_unusable(self):
        self.import_copy()
        exp = self.borrower_export("alice", ["alice", "carol"])
        exp["accounts"]["alice-uuid-0000"]["login"] = "needs /login"
        self.assertIn("lend", self.lend(exp))
        exp = self.borrower_export("bob", ["alice", "bob", "carol"], session=60)
        exp["accounts"]["alice-uuid-0000"]["login"] = "needs /login"
        reply = self.lend(exp)
        self.assertEqual(reply["entry"]["account"], "carol-uuid-0000")

    def test_cap_with_empty_pool_switches_to_held_account_and_returns_copy(self):
        self.import_copy()
        for name in ("bob", "carol"):
            (self.paths.accounts / f"{name}-uuid-0000.json").unlink()
        self.age_last_switch(3600)
        self.usage[self.live_token()] = usage(("weekly_all", None, 99, 86400, True))
        copy_token = self.copy["claudeAiOauth"]["accessToken"]
        self.usage[copy_token] = usage(("weekly_all", None, 20, 86400, True),
                                       ("session", None, 30, 3600, True))
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["laptop"] = {"mode": "auto"}
            h.save()
        self.assertEqual(self.poll()[0], 0)
        self.assertEqual(self.live_email(), "bob@example.com")
        # The old login normally becomes a spare after 5 minutes. The hub
        # must leave it on this host so it can be used for eviction later.
        self.age_last_switch(3600)
        state = self.state()
        for event in state["history"]:
            if event.get("event") == "borrowed":
                event["at"] -= 3600
        accounts.atomic_write(self.paths.state, state)
        self.assertEqual(self.poll()[0], 0)
        self.assertTrue((self.paths.accounts / "alice-uuid-0000.json").exists())
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.pool(), {})
            self.assertEqual(h.copies()["bob-uuid-0000"]["fallback"], "alice-uuid-0000")
        self.usage[copy_token] = usage(("weekly_all", None, 20, 86400, True),
                                       ("session", None, 60, 3600, True))
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.live_email(), "alice@example.com")  # 99% is still a valid fallback
        self.assertEqual(self.state()["hub"]["reply"]["entry"]["mode"], "pin")
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.desired["hosts"]["laptop"]["mode"], "auto")
        self.age_last_switch(3600)
        self.assertEqual(self.poll()[0], 0)
        with accounts.Hub(self.hub_paths) as h:
            self.assertIsNone(h.copies()["bob-uuid-0000"]["borrower"])
            self.assertEqual(json.loads(h.copy_path("bob-uuid-0000").read_text())["claudeAiOauth"],
                             self.copy["claudeAiOauth"])
            blocked = h.copies()["bob-uuid-0000"]["blocked_at"]
            self.assertFalse(any(c[1].endswith("~copy") for c in
                                 accounts.pool_candidates(h, "laptop", h.reports(), time.time())))
        # A reading taken after the eviction, with both limits under cap,
        # makes the copy eligible again.
        with accounts.Hub(self.hub_paths) as h:
            report = h.reports()["cm-manager"]
            reading = report["export"]["accounts"]["bob-uuid-0000"]["reading"]
            reading["at"] = blocked + 1
            accounts.atomic_write(h.dir / "reports/cm-manager.json", report)
            self.assertTrue(any(c[1].endswith("~copy") for c in
                                accounts.pool_candidates(h, "laptop", h.reports(), blocked + 1)))
        self.usage[copy_token] = usage(("weekly_all", None, 20, 86400, True),
                                       ("session", None, 30, 3600, True))
        self.age_last_switch(3600)
        self.assertEqual(self.poll()[0], 0)
        self.assertEqual(self.live_email(), "bob@example.com")

    def test_eviction_prefers_the_previous_account_over_another_held_login(self):
        self.import_copy()
        exp = host_export("borrower", active="zoe", saved=["alice", "zoe"],
                          zoe=(0, ("weekly_all", None, 99, 86400, True)))
        exp["last_switch_at"] = 0
        self.assertIn("lend", self.lend(exp))
        exp = self.borrower_export("bob", ["alice", "bob", "zoe"], session=60)
        reply = self.lend(exp)
        self.assertEqual(reply["entry"]["account"], "zoe-uuid-0000")

    def test_eviction_retries_and_overrides_pin_until_return(self):
        self.import_copy()
        self.assertIn("lend", self.lend(self.borrower_export()))
        with accounts.Hub(self.hub_paths) as h:
            h.desired["hosts"]["borrower"] = {"mode": "pin", "account": "bob-uuid-0000"}
            h.save()
            exp = self.borrower_export("bob", ["bob"], session=60)
            reply = accounts.hub_checkin(h, exp)
            self.assertEqual(reply["entry"]["account"], "alice-uuid-0000")
            # A lost reply and a later below-cap reading must not cancel eviction.
            exp = self.borrower_export("bob", ["bob"], session=30)
            exp["accounts"]["bob-uuid-0000"]["reading"]["at"] += 1
            reports = h.reports()
            reports["borrower"] = {"at": int(time.time()), "export": exp}
            self.assertIsNone(accounts.borrowed_copy_over_cap(h, "borrower", exp, reports, time.time()))
            reply = accounts.hub_checkin(h, exp)
            self.assertEqual(reply["entry"]["account"], "alice-uuid-0000")
            # Even the persisted pin to bob must not block its return.
            exp = self.borrower_export("alice", ["alice", "bob"])
            exp["returning"] = {"bob-uuid-0000": self.copy}
            reply = accounts.hub_checkin(h, exp)
            self.assertIn("bob-uuid-0000", reply["returned"])
            self.assertEqual(h.desired["hosts"]["borrower"]["account"], "bob-uuid-0000")
            self.assertTrue(h.copy_path("bob-uuid-0000").exists())

    def test_missing_borrower_reading_does_not_evict(self):
        self.import_copy()
        self.assertIn("lend", self.lend(self.borrower_export()))
        exp = self.borrower_export("bob", ["bob"])
        exp["accounts"]["bob-uuid-0000"]["reading"] = None
        reply = self.lend(exp)
        self.assertEqual((reply.get("entry") or {}).get("mode"), "auto")
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.copies()["bob-uuid-0000"]["borrower"], "borrower")

    def test_lost_return_ack_cannot_replace_primary(self):
        self.import_copy()
        self.lend(self.borrower_export())
        with accounts.Hub(self.hub_paths) as h:
            accounts.pool_settle(h, "borrower", self.borrower_export("bob", ["bob"]), [])
            h.pool_put(self.primary)
            rotated = {**self.copy, "claudeAiOauth": {**self.copy["claudeAiOauth"],
                       "refreshToken": "rotated-copy-token"}}
            self.tokens.add("rotated-copy-token")
            discard = []
            returned = accounts.pool_take_returns(h, "borrower", self.borrower_export("carol"),
                                                  {"bob-uuid-0000": rotated}, discard)
            self.assertEqual(returned, ["bob-uuid-0000"])
            discard = []
            returned = accounts.pool_take_returns(h, "borrower", self.borrower_export("carol"),
                                                  {"bob-uuid-0000": rotated}, discard)
            self.assertEqual(returned, [])
            self.assertEqual(discard, ["bob-uuid-0000"])
            self.assertEqual(h.pool()["bob-uuid-0000"], self.primary)
            self.assertEqual(json.loads(h.copy_path("bob-uuid-0000").read_text()), rotated)

    def test_unconfirmed_copy_returns_without_touching_primary(self):
        self.import_copy()
        self.lend(self.borrower_export())
        with accounts.Hub(self.hub_paths) as h:
            h.pool_put(self.primary)
            accounts.pool_settle(h, "borrower", self.borrower_export(), [])
            self.assertEqual(h.pool()["bob-uuid-0000"], self.primary)
            self.assertEqual(json.loads(h.copy_path("bob-uuid-0000").read_text()), self.copy)
            self.assertIsNone(h.copies()["bob-uuid-0000"]["borrower"])

    def test_copy_fails_closed_on_missing_or_stale_readings(self):
        self.import_copy()
        for reading in (None, {"at": time.time(), "limits": []},
                        {"at": time.time() - 4 * 3600,
                         "limits": accounts.parse_limits(usage(("session", None, 1, 3600, True),
                                                              ("weekly_all", None, 1, 86400, True)))}):
            self.assertFalse(accounts.lend_copy_has_room(reading, {"week": 80, "five_hour": 60}, time.time()))
        self.assertEqual(self.hub("policy", "lend_caps.bob@example.com", "week=80,five_hour=101")[0], 1)

    def test_renewal_collision_preserves_both_logins(self):
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            rec = {**self.primary, "claudeAiOauth": {**self.primary["claudeAiOauth"],
                   "expiresAt": int(time.time() * 1000) + 1000}}
            h.pool_put(rec)
        returned = {**self.primary, "claudeAiOauth": login("bob-other")}
        def renew(oauth):
            with accounts.Hub(self.hub_paths) as h:
                h.pool_put(returned)
            return {**oauth, "refreshToken": oauth["refreshToken"] + "-rotated"}
        with mock.patch.object(accounts, "refresh_login", side_effect=renew):
            accounts.read_pool_usage(self.hub_paths, io.StringIO())
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.pool()["bob-uuid-0000"], returned)
            preserved = json.loads((h.pool_dir / "renewing" / "bob-uuid-0000.json").read_text())
            self.assertTrue(preserved["claudeAiOauth"]["refreshToken"].endswith("bob-rotated"))
            self.assertEqual(json.loads(h.copy_path("bob-uuid-0000").read_text()), self.copy)

    def test_refused_copy_renewal_does_not_touch_primary(self):
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            h.pool_put(self.primary)
            path = h.copy_path("bob-uuid-0000")
            rec = json.loads(path.read_text())
            rec["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) + 1000
            accounts.atomic_write(path, rec)
        with mock.patch.object(accounts, "refresh_login", side_effect=accounts.TokenRejected("refused")):
            accounts.read_pool_usage(self.hub_paths, io.StringIO())
        with accounts.Hub(self.hub_paths) as h:
            self.assertEqual(h.pool()["bob-uuid-0000"], self.primary)
            self.assertTrue(json.loads(h.copy_path("bob-uuid-0000").read_text())["needs_login"])

    def test_renewal_keeps_both_slots(self):
        self.import_copy()
        with accounts.Hub(self.hub_paths) as h:
            h.pool_put(self.primary)
            for path in (h.pool_dir / "bob-uuid-0000.json", h.copy_path("bob-uuid-0000")):
                rec = json.loads(path.read_text())
                rec["claudeAiOauth"]["expiresAt"] = int(time.time() * 1000) + 1000
                accounts.atomic_write(path, rec)
        def renew(oauth):
            return {**oauth, "refreshToken": oauth["refreshToken"] + "-rotated",
                    "expiresAt": int(time.time() * 1000) + 3600000}
        with mock.patch.object(accounts, "refresh_login", side_effect=renew):
            accounts.read_pool_usage(self.hub_paths, io.StringIO())
        with accounts.Hub(self.hub_paths) as h:
            primary = h.pool()["bob-uuid-0000"]
            copy = json.loads(h.copy_path("bob-uuid-0000").read_text())
        self.assertTrue(primary["claudeAiOauth"]["refreshToken"].endswith("bob-rotated"))
        self.assertTrue(copy["claudeAiOauth"]["refreshToken"].endswith("bob-copy-rotated"))
        self.assertEqual(json.loads((self.hub_paths.accounts / "bob-uuid-0000.json").read_text()), self.primary)


class HubTests(HubHarness):
    def test_check_in_reports_without_tokens_and_status_shows_it(self):
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.checkins[0][0], "cm-manager")
        code, text = self.hub("status")
        self.assertEqual(code, 0)
        self.assertIn("laptop         on alice@example.com; wants no assignment (manual); checked in 0m ago",
                      text)
        self.assertIn("alice@example.com              active on laptop; NO ROOM; saved on laptop", text)
        self.assertIn("week 95% (resets in 3.0d, binding)  [read 0m ago on laptop]", text)
        self.assertIn("1. trading system: live and real-money work", text)
        view = json.loads(self.hub("status", "--json")[1])
        self.assertEqual(view["hosts"]["laptop"]["active"], "alice-uuid-0000")
        self.hub_files_have_no_tokens()
        self.assertIn("hub cm-manager as laptop: checked in 0m ago, rev 0, no assignment (manual)",
                      self.run_cli("status", "--local")[1])

    def threshold_alerts(self):
        # The laptop also stalls (manual, nothing to switch to): that is a separate owner-alert.
        return [e for e in json.loads(self.hub("alerts", "--json")[1])
                if "of its week limit" in str(e.get("text"))]

    def test_threshold_alerts_go_to_the_coordinator_not_owner(self):
        self.poll()
        self.assertEqual(self.alerts(), [])  # no Telegram
        code, text = self.hub("alerts")
        self.assertIn("alert       laptop       alice@example.com (alice-uu) is at 95% of its week limit", text)
        self.poll()  # delivered once, not again
        self.assertEqual(len(self.threshold_alerts()), 1)

    def test_alerts_wait_while_the_hub_is_down(self):
        self.hub_down = True
        code, text = self.poll()
        self.assertEqual(code, 0)
        self.assertIn("1 alert(s) waiting for the hub", self.run_cli("status", "--local")[1])
        self.assertIn("hub cm-manager as laptop: cm-manager: unreachable", self.run_cli("status", "--local")[1])
        self.hub_down = False
        self.poll()
        self.assertEqual(len(self.threshold_alerts()), 1)
        self.assertNotIn("waiting for the hub", self.run_cli("status", "--local")[1])

    def test_login_problems_still_reach_owner(self):
        path = self.paths.accounts / "carol-uuid-0000.json"
        rec = json.loads(path.read_text())
        rec["claudeAiOauth"]["refreshTokenExpiresAt"] = int(time.time() * 1000) - 1000
        path.write_text(json.dumps(rec))
        self.poll()
        self.assertTrue(any("carol@example.com (carol-uu) needs a new login" in a for a in self.alerts()))

    def test_pin_switches_once_and_reports(self):
        self.poll()
        code, text = self.hub("assign", "laptop", "bob@example.com")
        self.assertEqual(code, 0, text)
        self.assertIn("laptop: pin bob@example.com (rev 1; applies at its next check-in)", text)
        code, text = self.poll()  # reports, gets rev 1, switches
        self.assertIn("assignment rev 1: switched", text)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")
        self.assertEqual(self.state()["history"][-1]["reason"], "hub rev 1")
        self.usage[self.live_token()] = usage(("weekly_all", None, 30, 3 * 86400, True))
        self.poll()
        self.assertEqual(self.state()["apply"]["result"], "ok")
        text = self.hub("history")[1]
        self.assertIn("laptop: pin bob@example.com", text)
        self.assertIn("apply       laptop       rev 1: switched", text)
        self.assertIn("active      laptop       alice@example.com -> bob@example.com", text)
        self.assertEqual(self.hub("assign", "laptop", "bob")[1].strip(), "laptop: already pin bob@example.com")
        self.hub_files_have_no_tokens()

    def test_pin_converges_after_a_local_switch(self):
        self.poll()
        self.hub("assign", "laptop", "alice@example.com")
        self.run_cli("switch", "carol@example.com")
        self.poll()
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")

    def test_pinned_host_never_autoswitches(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True))
        self.poll()
        self.hub("assign", "laptop", "alice@example.com")
        state = self.state()
        state["config"]["autoswitch"] = "auto"  # local setting is ignored under a hub
        self.paths.state.write_text(json.dumps(state))
        self.age_last_switch(31 * 60)
        self.poll()  # fetches the pin; a mode change applies from the next cycle
        self.alerts_reset()
        self.poll()
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.assertIn("Pinned by the coordinator", self.hub("alerts")[1])

    def test_hub_auto_mode_honours_reservations(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True))
        self.set_reading("carol", ("weekly_all", None, 50, 86400, True))
        self.poll()
        self.assertEqual(self.hub("reserve", "bob@example.com", "--for", "cm-manager", "--note", "coord")[0], 0)
        self.hub("assign", "laptop", "alice@example.com", "--auto")
        self.poll()  # picks up rev 2 (auto, bob reserved)
        self.age_last_switch(31 * 60)
        self.alerts_reset()
        self.poll()
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-carol")
        self.assertIn("reserved for cm-manager (coord)", self.hub("status")[1])

    def test_assign_refuses_unusable_targets_unless_forced(self):
        self.poll()
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        cases = [(("ghost", "bob@example.com"), "has never checked in"),
                 (("laptop", "dave@example.com"), "has no valid saved login on laptop"),
                 (("laptop", "nobody@example.com"), "matches 0 accounts")]
        for argv, why in cases:
            code, text = self.hub("assign", *argv)
            self.assertEqual(code, 1, argv)
            self.assertIn(why, text)
        self.hub("reserve", "bob", "--for", "cm-sessions")
        code, text = self.hub("assign", "laptop", "bob")
        self.assertIn("reserved for cm-sessions", text)
        self.assertEqual(self.hub("assign", "laptop", "bob", "--force")[0], 0)
        self.assertEqual(self.hub("assign", "laptop", "none")[0], 0)
        self.assertNotIn("laptop", json.loads(self.hub("status", "--json")[1])["hosts"]["laptop"].get("desired") or {})

    def test_forced_pin_to_an_account_missing_here_is_blocked_not_applied(self):
        self.poll()
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        self.hub("assign", "laptop", "dave@example.com", "--force")
        code, text = self.poll()
        self.assertIn("blocked: dave@example.com is not saved on laptop; needs /login + capture", text)
        self.assertEqual(self.live_token(), "sk-ant-oat-ACCESS-alice")
        self.poll()
        self.assertIn("last apply: blocked: dave@example.com is not saved on laptop", self.hub("status")[1])

    def test_drain_moves_each_host_to_the_best_other_account(self):
        self.set_reading("bob", ("weekly_all", None, 20, 86400, True))
        self.set_reading("carol", ("weekly_all", None, 10, 86400, True))
        self.poll()
        # cm-sessions is already on carol, so the laptop goes to bob (fewest hosts).
        self.other_host(host_export("cm-sessions", active="carol", saved=["alice", "bob", "carol"]))
        code, text = self.hub("drain", "alice@example.com", "--dry-run")
        self.assertEqual(code, 0, text)
        self.assertIn("laptop: alice@example.com -> bob@example.com (20% worst limit)", text)
        self.assertIn("dry run: nothing changed", text)
        self.assertEqual(json.loads(self.hub("status", "--json")[1])["revision"], 0)
        code, text = self.hub("drain", "alice@example.com")
        self.assertEqual(code, 0, text)
        self.poll()
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob")
        self.assertIn("DRAINING", self.hub("status")[1])
        code, text = self.hub("assign", "cm-sessions", "alice")
        self.assertIn("is draining", text)
        self.hub("undrain", "alice")
        self.assertEqual(self.hub("assign", "cm-sessions", "alice")[0], 0)

    def test_drain_never_uses_an_account_reserved_for_others(self):
        self.set_reading("bob", ("weekly_all", None, 10, 86400, True))
        self.set_reading("carol", ("weekly_all", None, 60, 86400, True))
        self.poll()
        self.other_host(host_export("cm-sessions", active="dave", saved=["dave"]))
        self.hub("reserve", "bob", "--for", "cm-sessions")
        code, text = self.hub("drain", "alice", "--dry-run")
        self.assertIn("laptop: alice@example.com -> carol@example.com", text)

    def test_drain_with_nowhere_to_go_says_so(self):
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True))
        self.set_reading("carol", ("weekly_all", None, 97, 86400, True))
        self.poll()
        code, text = self.hub("drain", "alice")
        self.assertEqual(code, 1)
        self.assertIn("laptop: alice@example.com -> stays (no other usable account with room)", text)

    def test_owner_hears_when_accounts_run_low_once(self):
        notifier = self.notifier
        self.hub("policy", "notify_command", str(notifier))
        self.set_reading("bob", ("weekly_all", None, 97, 86400, True))
        self.poll()  # alice 95, bob 97, carol unread: 1 of 3 has room
        low = [a for a in self.alerts() if "running low" in a]
        self.assertEqual(len(low), 1, self.alerts())
        self.assertIn("Claude accounts running low: 1 of 3 have room (carol@example.com)", low[0])
        self.poll()
        self.assertEqual(len([a for a in self.alerts() if "running low" in a]), 1)
        self.other_host(host_export("cm-sessions", active="carol", carol=(60, ("weekly_all", None, 99, 86400, True))))
        low = [a for a in self.alerts() if "running low" in a]
        self.assertEqual(len(low), 2)
        self.assertIn("0 of 3 have room", low[1])

    def stall_checkin(self, host, account, pct, age, reset_in=3 * 3600, **extra):
        export = host_export(host, active=account,
                             **{account: (age, ("session", None, pct, reset_in, True),
                                          ("weekly_all", None, 20, 5 * 86400, False))})
        export.update(extra)
        self.other_host(export)

    def stall_alerts(self):
        return [a for a in self.alerts() if "will stall" in a]

    def test_owner_hears_once_before_a_host_stalls_with_no_cutover(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.stall_checkin("cm-sessions", "rob", 50, 1800)
        self.assertEqual(self.stall_alerts(), [])  # no burn rate yet
        self.stall_checkin("cm-sessions", "rob", 70, 0)  # 40%/h: the 80% threshold in ~15 min
        alerts = self.stall_alerts()
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("cm-sessions will stall: rob@example.com 5h 70% hits its limit at ~", alerts[0])
        self.assertIn("(in 15 min)", alerts[0])
        self.assertIn("reopens ~", alerts[0])
        self.assertIn("Nothing in the pool to switch it to.", alerts[0])
        self.stall_checkin("cm-sessions", "rob", 99, 0)  # stalled now: same window, no repeat
        self.assertEqual(len(self.stall_alerts()), 1, self.alerts())
        with accounts.Hub(self.hub_paths) as h:
            self.assertTrue(any(e.get("kind") == "owner-alert" and "will stall" in e.get("text", "")
                                for e in h.events()))

    def test_already_full_host_alerts_and_other_hosts_are_listed(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.other_host(host_export("cm-manager", active="bob",
                                    bob=(60, ("weekly_all", None, 18, 5 * 86400, True))))
        self.stall_checkin("cm-sessions", "rob", 99, 0)
        alerts = self.stall_alerts()
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("5h 99% hits its limit now", alerts[0])
        self.assertIn("Other hosts: cm-manager on bob@example.com (week 18%)", alerts[0])

    def test_no_stall_alert_when_the_limit_resets_soon_or_burn_is_slow(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.stall_checkin("cm-sessions", "rob", 99, 0, reset_in=10 * 60)
        self.stall_checkin("f-sessions", "bob", 50, 1800)
        self.stall_checkin("f-sessions", "bob", 51, 0)  # 2%/h: hours away
        self.assertEqual(self.stall_alerts(), [], self.alerts())

    def test_whole_percent_steps_do_not_fake_a_fast_burn(self):
        # 12-02 08:20Z: brasil 96 -> 97% between readings 3 min apart looked like
        # 20%/h and pinged Owner; over the hour it was about 2%/h.
        self.hub("policy", "notify_command", str(self.notifier))
        for pct, age in ((85, 3500), (86, 1800), (86, 180), (87, 0)):
            self.other_host(host_export("cm-manager", active="brasil",
                                        brasil=(age, ("weekly_all", None, pct, 5 * 86400, True))))
        self.assertEqual(self.stall_alerts(), [], self.alerts())

    def test_stall_alert_ignores_reset_jitter_and_old_keys(self):
        self.hub("policy", "notify_command", str(self.notifier))
        with accounts.Hub(self.hub_paths) as h:  # an alert recorded under the old key format
            accounts.atomic_write(h.dir / "stall-alerts.json", {
                "cm-manager|rob-uuid-0000|5h|123": {"at": int(time.time()) - 60,
                                                  "resets_at": time.time() + 3 * 3600, "delivered": True}})
        self.stall_checkin("cm-manager", "rob", 99, 0)
        self.assertEqual(self.stall_alerts(), [], self.alerts())
        self.stall_checkin("cm-sessions", "rob", 99, 0, reset_in=3 * 3600)
        self.stall_checkin("cm-sessions", "rob", 99, 0, reset_in=3 * 3600 - 61)  # reset reported a minute off
        self.assertEqual(len(self.stall_alerts()), 1, self.alerts())

    def test_no_projection_from_a_stale_reading(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.stall_checkin("cm-sessions", "rob", 40, 3 * 3600 - 600)  # rob was in use hours ago
        self.stall_checkin("cm-sessions", "rob", 70, 2 * 3600)  # fast then; reading now 2 h old
        self.assertEqual(self.stall_alerts(), [], self.alerts())

    def test_stall_alert_skip_hosts(self):
        self.hub("policy", "notify_command", str(self.notifier))
        self.assertEqual(self.hub("policy", "stall_alert_skip_hosts", "laptop2,laptop3")[0], 0)
        self.stall_checkin("laptop2", "rob", 99, 0)
        self.assertEqual(self.stall_alerts(), [], self.alerts())

    def test_hub_wait_returns_on_a_change_or_the_timeout(self):
        first = accounts.hub_wait(self.hub_paths, "laptop", None, 100)
        self.assertFalse(first["changed"])
        same = accounts.hub_wait(self.hub_paths, "laptop", first["token"], 0)
        self.assertEqual((same["changed"], same["token"]), (False, first["token"]))
        bumps = []

        def sleep(_):
            bumps.append(1)
            if len(bumps) == 3:
                with accounts.Hub(self.hub_paths) as h:
                    h.save("a change")

        changed = accounts.hub_wait(self.hub_paths, "laptop", first["token"], 100, sleep=sleep)
        self.assertTrue(changed["changed"])
        self.assertNotEqual(changed["token"], first["token"])
        self.assertEqual(len(bumps), 3)

    def test_checkin_accepts_a_wait_payload(self):
        payload = json.dumps({"version": 1, "host": "laptop", "wait": {"since": None, "timeout": 0}})
        code, text = self.hub("checkin", "laptop", stdin=payload)
        self.assertEqual(code, 0, text)
        reply = json.loads(text)
        self.assertEqual((reply["host"], reply["changed"]), ("laptop", False))
        code, text = self.hub("checkin", "laptop", stdin=json.dumps(
            {"version": 1, "host": "laptop", "wait": {"since": 5, "timeout": 0}}))
        self.assertEqual(code, 1)
        code, text = self.hub("checkin", "other", stdin=payload)
        self.assertEqual(code, 1)  # host must match, as for a check-in

    def test_listen_polls_on_changes_and_when_a_held_login_is_due(self):
        polls, waits = [], []
        replies = iter([{"token": "a", "changed": False},   # start: catch-up poll
                        {"token": "a", "changed": False},   # token after that poll
                        {"token": "b", "changed": True},    # hub changed: poll
                        {"token": "b2", "changed": False},  # token after our poll
                        {"token": "b2", "changed": False}]) # quiet timeout: no poll

        def wait(state, since, timeout):
            waits.append((since, timeout))
            return next(replies)

        code = accounts.cmd_listen(self.paths, io.StringIO(), rounds=3, wait=wait,
                                   poll=lambda: polls.append(1), sleep=lambda _: None)
        self.assertEqual(code, 0)
        self.assertEqual(len(polls), 2)
        self.assertEqual([w[0] for w in waits], [None, None, "a", None, "b2"])
        state = self.state()
        state.setdefault("history", []).append({"event": "switch", "at": int(time.time()) - 290,
                                                "account": "bob-uuid-0000", "previous": "alice-uuid-0000"})
        self.paths.state.write_text(json.dumps(state))
        due = accounts.return_due_in(state, time.time())
        self.assertTrue(0 < due <= 10, due)

    def test_listen_backs_off_when_the_hub_is_unreachable(self):
        sleeps = []

        def wait(state, since, timeout):
            raise accounts.AccountError("cm-manager: unreachable (TimeoutExpired)")

        accounts.cmd_listen(self.paths, io.StringIO(), rounds=2, wait=wait,
                            poll=lambda: self.fail("no poll without the hub"), sleep=sleeps.append)
        self.assertEqual(sleeps, [accounts.LISTEN_RETRY_SECONDS] * 2)
        polls, outcomes = [], iter([accounts.AccountError("down"), {"token": "c", "changed": False},
                                    {"token": "c", "changed": False}])

        def flaky(state, since, timeout):
            item = next(outcomes)
            if isinstance(item, Exception):
                raise item
            return item

        accounts.cmd_listen(self.paths, io.StringIO(), rounds=2, wait=flaky,
                            poll=lambda: polls.append(1), sleep=lambda _: None)
        self.assertEqual(len(polls), 1)  # back from an error: catch up once

    def test_policy_and_critical_list(self):
        policy_text = self.hub("policy")[1]
        self.assertIn("switch_on_scoped", policy_text)
        self.assertIn("min_lend_room", policy_text)
        status_policy = json.loads(self.hub("status", "--json")[1])["policy"]
        self.assertTrue(status_policy["switch_on_scoped"])
        self.assertEqual(status_policy["min_lend_room"], 5.0)
        self.assertEqual(self.hub("policy", "switch_on_scoped", "false")[0], 0)
        self.assertEqual(self.hub("policy", "min_lend_room", "7.5")[0], 0)
        self.assertEqual(self.hub("policy", "switch_on_scoped", "maybe")[0], 1)
        self.assertEqual(self.hub("policy", "min_lend_room", "-1")[0], 1)
        self.assertEqual(self.hub("policy", "min_lend_room", "wat")[0], 1)
        self.assertEqual(self.hub("policy", "default_mode", "auto")[0], 0)
        self.assertEqual(self.hub("policy", "default_mode", "sometimes")[0], 1)
        self.assertEqual(self.hub("policy", "thresholds.weekly", "95")[0], 0)
        self.assertIn("thresholds.weekly      95", self.hub("policy")[1])
        self.assertEqual(self.hub("policy", "account_thresholds.Bob@Example.com", "94")[0], 0)
        self.assertIn("account_thresholds.bob@example.com 94", self.hub("policy")[1])
        status_policy = json.loads(self.hub("status", "--json")[1])["policy"]
        self.assertEqual(status_policy["account_thresholds"], {"bob@example.com": 94.0})
        self.assertEqual(self.hub("policy", "account_thresholds.bad-value", "94")[0], 1)
        self.assertEqual(self.hub("policy", "account_thresholds.bobexample.com", "94")[0], 1)
        self.assertEqual(self.hub("policy", "account_thresholds.bob@example.com", "default")[0], 0)
        self.assertNotIn("account_thresholds", json.loads(self.hub("status", "--json")[1])["policy"])
        code, text = self.hub("critical", "add", "the F build")
        self.assertIn("3. the F build", text)
        code, text = self.hub("critical", "remove", "1")
        self.assertNotIn("trading", text)
        self.assertIn("2. the F build", text)
        self.assertEqual(self.hub("critical", "remove", "9")[0], 1)
        self.poll()  # policy default_mode reaches the host
        self.assertEqual(self.state()["hub"]["reply"]["policy"]["default_mode"], "auto")
        self.hub("policy", "account_thresholds.alice@example.com", "94")
        self.assertIn("switch at 94% (Owner's reserve)", self.hub("status")[1])

    def test_checkin_refuses_a_mismatched_or_bad_export(self):
        export = host_export("cm-sessions")
        self.assertEqual(self.hub("checkin", "laptop", stdin=json.dumps(export))[0], 1)
        self.assertEqual(self.hub("checkin", "cm-sessions", stdin="not json")[0], 1)
        bad = dict(export, host="a;b")
        self.assertEqual(self.hub("checkin", "a;b", stdin=json.dumps(bad))[0], 1)
        code, text = self.hub("checkin", "cm-sessions", stdin=json.dumps(export))
        self.assertEqual(code, 0, text)
        self.assertEqual(json.loads(text)["version"], 1)

    def test_coordinator_command_is_woken_per_alert(self):
        wake = self.hub_paths.store.parent / "wake.txt"
        script = self.hub_paths.store.parent / "wake.sh"
        script.parent.mkdir(parents=True, exist_ok=True)
        script.write_text(f'#!/bin/sh\nprintf "%s\\n" "$1" >> {wake}\n')
        script.chmod(0o700)
        _test_subprocess_paths.add(str(script))
        self.addCleanup(_test_subprocess_paths.discard, str(script))
        self.hub("policy", "coordinator_command", str(script))
        self.poll()  # gets the policy
        self.alerts_reset()
        self.hub_down = True
        self.poll()  # queues an alert
        export = self.export_now()
        self.assertEqual(len(export["events"]), 1)
        self.hub("checkin", "laptop", stdin=json.dumps(export))
        self.assertIn("laptop: alice@example.com (alice-uu) is at 95%", wake.read_text())

    def export_now(self):
        return json.loads(self.run_cli("export")[1])

    def test_peers_from_the_hub_reading_count_for_targets(self):
        self.set_config(hub="cm-manager", host_name="laptop", autoswitch="suggest")
        self.other_host(host_export("cm-sessions", active="carol", bob=(60, ("weekly_all", None, 5, 86400, True))))
        self.poll()  # first check-in brings bob's reading
        self.alerts_reset()
        self.poll()
        self.assertIn("switch bob@example.com (week 5% 1m ago on cm-sessions)", self.hub("alerts")[1])


class UsageIntervalTests(HubHarness):
    def test_pre_switch_rate_limit_sweep_signal_cannot_switch_the_new_account(self):
        now = int(time.time())
        state = self.state()
        state["config"] = {"autoswitch": "auto", "usage_interval_minutes": 9,
                            "thresholds": {"session": 98, "weekly": 98}}
        state["active"] = "alice-uuid-0000"
        state["usage"] = {
            "alice-uuid-0000": {"at": now, "limits": accounts.parse_limits(
                usage(("session", None, 90, 3600, True)))},
            "bob-uuid-0000": {"at": now, "limits": accounts.parse_limits(
                usage(("session", None, 10, 3600, True)))}}
        state["history"] = [{"at": now - 3600, "event": "switch",
                              "account": "alice-uuid-0000", "previous": "bob-uuid-0000"}]
        state["rate_limit_signal_at"] = now - 1
        state["rate_limit_signal_account"] = "bob-uuid-0000"
        self.paths.state.write_text(json.dumps(state))
        with mock.patch.object(accounts, "cmd_switch") as switch:
            accounts.decide(self.paths, state, accounts.load_accounts(self.paths),
                            state["usage"]["alice-uuid-0000"]["limits"], "auto",
                            io.StringIO(), lambda message: None)
        switch.assert_not_called()

        export = host_export("laptop", active="alice", saved=["alice"],
                             alice=(0, ("session", None, 90, 3600, True)))
        export["rate_limit_signal_at"] = now - 1
        export["rate_limit_signal_account"] = "bob-uuid-0000"
        export["events"] = [{"message": "rate_limit"}]
        config = {"thresholds": {"session": 98, "weekly": 98}}
        self.assertEqual(accounts.usage_failure_limits(export, None, config, now), [])

    def test_failed_poll_projection_includes_the_cached_reading_age(self):
        now = int(time.time())
        config = {"thresholds": {"session": 98, "weekly": 98}}
        old = {"at": now - 30 * 60,
               "limits": accounts.parse_limits(usage(("session", None, 80, 5 * 3600, True)))}
        horizon = accounts.failed_projection_horizon(old, now, 9 * 60)
        self.assertEqual(horizon, 39 * 60)
        self.assertTrue(accounts.usage_risk_limits(old, None, config, now,
                                                   horizon=horizon, failed=True))
        fresh = {"at": now - 10 * 60,
                 "limits": accounts.parse_limits(usage(("session", None, 50, 5 * 3600, True)))}
        horizon = accounts.failed_projection_horizon(fresh, now, 9 * 60)
        self.assertFalse(accounts.usage_risk_limits(fresh, None, config, now,
                                                    horizon=horizon, failed=True))
        previous = {"at": now - 40 * 60,
                    "limits": accounts.parse_limits(usage(("weekly_all", None, 70, 5 * 86400, True)))}
        observed = {"at": now - 30 * 60,
                    "limits": accounts.parse_limits(usage(("weekly_all", None, 80, 5 * 86400, True)))}
        observed["limits"][0]["resets_at"] = previous["limits"][0]["resets_at"]
        horizon = accounts.failed_projection_horizon(observed, now, 9 * 60)
        self.assertTrue(accounts.usage_risk_limits(observed, previous, config, now,
                                                   horizon=horizon, failed=True))

    def test_projection_and_failed_reading_mark_a_fast_burn_account_over(self):
        now = int(time.time())
        previous = {"at": now - 600,
                    "limits": accounts.parse_limits(usage(("session", None, 80, 3600, True)))}
        reading = {"at": now,
                   "limits": accounts.parse_limits(usage(("session", None, 90, 3600, True)))}
        reading["limits"][0]["resets_at"] = previous["limits"][0]["resets_at"]
        config = {"thresholds": {"session": 98, "weekly": 98}}
        projected = accounts.projected_limits(reading, previous, config, now)
        self.assertEqual(projected[0][1], 100)
        risk = accounts.usage_risk_limits(reading, None, config, now, horizon=540, failed=True)
        self.assertEqual(risk[0]["percent"], 98)
        state = {"active": "alice-uuid-0000", "usage": {"alice-uuid-0000": reading},
                 "usage_previous": {"alice-uuid-0000": previous},
                 "config": {"thresholds": {"session": 98, "weekly": 98}}}
        self.assertTrue(accounts.near_switch_point(state, reading, now, 540))

    def test_near_switch_point_looks_two_intervals_ahead(self):
        now = int(time.time())
        config = {"thresholds": {"session": 98, "weekly": 98}}

        def state_for(kind, percent, previous_percent=None, spacing=600):
            reading = {"at": now,
                       "limits": accounts.parse_limits(
                           usage((kind, None, percent, 5 * 3600 if kind == "session" else 5 * 86400, True)))}
            previous = None
            if previous_percent is not None:
                previous = {"at": now - spacing,
                            "limits": accounts.parse_limits(
                                usage((kind, None, previous_percent,
                                       5 * 3600 if kind == "session" else 5 * 86400, True)))}
                reading["limits"][0]["resets_at"] = previous["limits"][0]["resets_at"]
            return {"active": "alice-uuid-0000", "config": config,
                    "usage": {"alice-uuid-0000": reading},
                    "usage_previous": {"alice-uuid-0000": previous} if previous else {}}, reading

        # 10 points in 10.5 minutes is about 57%/h.  Two 9-minute intervals
        # project 79% to about 96%, inside the two-point safety margin.
        state, reading = state_for("session", 79, 69, spacing=630)
        self.assertTrue(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("session", 79, 79)
        self.assertFalse(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("session", 60)
        self.assertFalse(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("weekly_all", 95, 95)
        self.assertFalse(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("weekly_all", 95)
        self.assertTrue(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("weekly_all", 90)
        self.assertFalse(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("weekly_all", 92)
        self.assertTrue(accounts.near_switch_point(state, reading, now, 9 * 60))
        state, reading = state_for("session", 96)
        self.assertTrue(accounts.near_switch_point(state, reading, now, 9 * 60))
        self.assertLess(accounts.NEAR_LIMIT_INTERVAL_SECONDS, 2 * 60)

    def test_fast_polling_survives_a_one_percent_step(self):
        # cm-sessions on isaiah, 12-03: 86% then 87% two minutes later put it
        # back on 9-minute polls, and the next reading was 98%.
        start = int(time.time()) - 3600
        reset = start + 4 * 3600
        state = {"active": "alice-uuid-0000",
                 "config": {"thresholds": {"session": 98, "weekly": 98}}}

        def reading(at, percent):
            return {"at": at, "limits": [{"kind": "session", "scope": None, "group": "session",
                                          "percent": percent, "resets_at": reset}]}
        r76, r86, r87 = reading(start, 76), reading(start + 674, 86), reading(start + 804, 87)
        state["usage_previous"] = {"alice-uuid-0000": r86}
        state["usage_recent"] = {"alice-uuid-0000": [r76, r86]}
        self.assertTrue(accounts.near_switch_point(state, r87, r87["at"] + 115, 9 * 60))
        # Right after a switch there is only a 2-min-old reading: assume a busy host.
        state["usage_recent"] = {}
        self.assertTrue(accounts.near_switch_point(state, r87, r87["at"] + 115, 9 * 60))
        # A slow account keeps its slow polls.
        state["usage_recent"] = {"alice-uuid-0000": [reading(start, 86), r86]}
        self.assertFalse(accounts.near_switch_point(state, r87, r87["at"] + 115, 9 * 60))

    def test_usage_is_read_at_most_once_per_interval_while_check_ins_continue(self):
        with mock.patch.object(accounts, "USAGE_INTERVAL_SECONDS", 9 * 60):
            self.poll()
            self.poll()
            self.assertEqual(len(self.usage_calls), 1)
            self.assertEqual(len(self.checkins), 2)
            state = self.state()
            state["usage"]["alice-uuid-0000"]["at"] -= 9 * 60
            self.paths.state.write_text(json.dumps(state))
            self.poll()
            self.assertEqual(len(self.usage_calls), 2)

    def test_log_line_says_when_the_reading_is_cached(self):
        with mock.patch.object(accounts, "USAGE_INTERVAL_SECONDS", 9 * 60):
            _, fresh = self.poll()
            self.assertNotIn("cached", fresh)
            state = self.state()
            state["usage"]["alice-uuid-0000"]["at"] -= 70  # alice is at 95%: still cached within 110 s
            state.setdefault("config", {})["thresholds"] = {"weekly": 99}  # 95% is below the switch point
            self.paths.state.write_text(json.dumps(state))
            _, cached = self.poll()
            self.assertEqual(len(self.usage_calls), 1)
            self.assertIn("(cached, read 1m ago)", cached)
            state = self.state()
            state["usage"]["alice-uuid-0000"]["at"] -= 120
            self.paths.state.write_text(json.dumps(state))
            self.poll()  # 190 s old and near the limit: read again, well before 9 min
            self.assertEqual(len(self.usage_calls), 2)

    def test_check_in_continues_while_backing_off(self):
        self.usage_error = accounts.RateLimited("usage requests are rate limited (HTTP 429)")
        self.poll()
        self.poll()  # backing off: no usage request, but it still checks in
        self.assertEqual(len(self.usage_calls), 1)
        self.assertEqual(len(self.checkins), 2)


class RemoteCheckinTests(unittest.TestCase):
    def test_ssh_carries_the_export_on_stdin(self):
        calls = []

        def fake_run(argv, **kw):
            calls.append((argv, kw))
            return mock.Mock(returncode=0, stdout=json.dumps({"version": 1, "revision": 3}))

        export = host_export("laptop")
        with mock.patch.object(accounts.subprocess, "run", side_effect=fake_run):
            reply = accounts.remote_checkin("cm-manager", export)
        argv, kw = calls[0]
        self.assertEqual(argv, ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "cm-manager",
                                accounts.REMOTE_CHECKIN + " laptop"])
        self.assertEqual(json.loads(kw["input"]), export)
        self.assertEqual(reply["revision"], 3)
        with self.assertRaises(accounts.AccountError):
            accounts.remote_checkin("-oProxyCommand=x", export)


def ts_iso(offset):
    return datetime.fromtimestamp(time.time() + offset, timezone.utc).isoformat().replace("+00:00", "Z")


class SweepTests(AutoswitchHarness):
    """After a switch, re-prompt idle agent sessions stopped by an API error, once."""

    def setUp(self):
        super().setUp()  # switched to alice moments ago
        self.tdir = self.paths.store.parent / "transcripts"
        self.tdir.mkdir()
        self.sessions = []
        self.sent_inputs = []
        self.daemon_down = False

        def rpc(method, params, timeout=10.0):
            if self.daemon_down:
                raise accounts.AccountError("CM daemon unavailable (FileNotFoundError)")
            if method == "list_sessions":
                return [dict(s) for s in self.sessions]
            if method == "resolve_authorized_session":
                return {"transcript_path": str(self.tdir / f"{params['session_uid']}.jsonl")}
            if method == "send_input":
                self.sent_inputs.append(params)
                return {"ok": True}
            if method == "send_key":
                self.keys.append(params)
                for s in self.sessions:
                    if s["session_uid"] in params["session_uids"] and s["session_uid"] not in self.stuck:
                        s["agent_state"] = {"state": "errored", "since": time.time(), "detail": {}}
                return {"results": [{"session_uid": u, "status": "ok"} for u in params["session_uids"]],
                        "sent": len(params["session_uids"])}
            raise AssertionError(method)

        self.keys = []
        self.stuck = set()
        self.enterContext(mock.patch.object(accounts, "daemon_rpc", side_effect=rpc))
        self.enterContext(mock.patch.object(accounts, "sweep_sleep", lambda s: None))

    def session(self, uid, last=None, error="rate_limit", offset=60, idle=True, **fields):
        item = {"session_uid": uid, "label": uid, "type": "claude-code", "state": "ready", "idle": idle,
                "managed_by_uid": "ts-lead", "continuous_task_id": None, "workflow_run_id": None}
        item.update(fields)
        self.sessions.append(item)
        lines = [{"type": "user", "message": {"content": "do work"}, "timestamp": ts_iso(-7200)}]
        if last == "error":
            lines.append({"type": "assistant", "isApiErrorMessage": True, "error": error,
                          "uuid": f"e-{uid}", "timestamp": ts_iso(offset),
                          "message": {"content": [{"type": "text", "text": "API Error"}]}})
        elif last == "ok":
            lines.append({"type": "assistant", "timestamp": ts_iso(offset),
                          "message": {"content": [{"type": "text", "text": "done"}]}})
        (self.tdir / f"{uid}.jsonl").write_text("\n".join(json.dumps(l) for l in lines) + "\n")

    def prompted(self):
        return [p["session_uid"] for p in self.sent_inputs]

    def test_errored_agent_session_is_reprompted_once_and_logged(self):
        self.session("w1", "error", "authentication_failed", offset=5)
        self.poll()
        self.assertEqual(self.prompted(), ["w1"])
        self.assertEqual(self.sent_inputs[0]["text"], accounts.REPROMPT_TEXT)
        self.assertTrue(self.sent_inputs[0]["submit"])
        self.poll()
        self.assertEqual(self.prompted(), ["w1"])  # once per switch
        log = (self.paths.store / "alerts.log").read_text()
        self.assertIn("sweep: re-prompted w1 [w1] after authentication_failed", log)
        self.assertIn("re-prompted 1 session(s) stopped by an API error around the last switch: "
                      "w1 (authentication_failed)", log)
        self.assertEqual(self.state()["history"][-1]["event"], "sweep")
        self.assertEqual(self.state()["sessions"]["live"], 1)

    def test_stopped_on_the_limit_before_the_switch_counts_recently_only(self):
        self.session("recent", "error", "rate_limit", offset=-3600)
        self.session("old", "error", "rate_limit", offset=-20 * 3600)
        self.session("login", "error", "authentication_failed", offset=-3600)
        self.session("other", "error", "overloaded_error", offset=-3600)
        self.poll()
        self.assertEqual(sorted(self.prompted()), ["login", "recent"])

    def new_login(self, ago=60, event="external-login"):
        """A /login (or a saved refresh) here, after a switch long enough ago to be out of the window."""
        self.age_last_switch(3 * 3600)
        state = self.state()
        state["history"].append({"at": int(time.time()) - ago, "event": event,
                                 "account": "alice-uuid-0000"})
        self.paths.state.write_text(json.dumps(state))

    def test_a_new_login_reprompts_sessions_that_failed_on_the_old_one(self):
        # 12-11: Reliability-Lead sat on authentication_failed from 12:34Z until a hand nudge
        # at 14:38Z, an hour after Owner's /login put a working login back.
        self.new_login()
        self.session("authfail", "error", "authentication_failed", offset=-2 * 3600)
        self.session("limit", "error", "rate_limit", offset=-2 * 3600)
        self.session("after", "error", "authentication_failed", offset=5)
        self.session("stale", "error", "authentication_failed", offset=-20 * 3600)
        self.poll()
        self.assertEqual(self.prompted(), ["authfail"])
        self.assertEqual(self.sent_inputs[0]["text"], accounts.REPROMPT_LOGIN_TEXT)
        self.poll()
        self.assertEqual(self.prompted(), ["authfail"])  # once per login
        self.assertIn("around the last new login: authfail (authentication_failed)",
                      (self.paths.store / "alerts.log").read_text())

    def test_a_saved_refresh_counts_and_a_later_switch_reprompts_again(self):
        self.new_login(event="poll-saved-login")
        self.session("authfail", "error", "authentication_failed", offset=-600)
        self.poll()
        self.assertEqual(self.prompted(), ["authfail"])
        self.run_cli("switch", "bob@example.com")
        self.poll()
        self.assertEqual(self.prompted(), ["authfail", "authfail"])
        self.assertEqual(self.sent_inputs[1]["text"], accounts.REPROMPT_TEXT)

    def test_an_old_login_opens_no_window(self):
        self.new_login(ago=31 * 60)
        self.session("authfail", "error", "authentication_failed", offset=-3600)
        self.poll()
        self.assertEqual(self.prompted(), [])

    def test_busy_sessions_and_normal_endings_are_left_alone(self):
        self.session("busy", "error", offset=5, idle=False)
        self.session("fine", "ok", offset=5)
        self.poll()
        self.assertEqual(self.prompted(), [])

    def test_shells_and_scheduler_owned_sessions_are_never_prompted(self):
        self.session("shell", "error", offset=5, type="bash")
        self.session("cont", "error", offset=5, continuous_task_id="bug-triage")
        self.session("wf", "error", offset=5, workflow_run_id="run-1")
        self.poll()
        self.assertEqual(self.prompted(), [])

    def test_owner_sessions_are_prompted_unless_turned_off(self):
        # Owner, 12-11: re-prompt everyone after a switch, their own sessions included.
        self.session("owner", "error", offset=5, managed_by_uid=None)
        self.assertEqual(self.run_cli("config", "sweep_owner_sessions", "false")[0], 0)
        self.poll()
        self.assertEqual(self.prompted(), [])
        self.assertEqual(self.run_cli("config", "sweep_owner_sessions", "true")[0], 0)
        self.poll()
        self.assertEqual(self.prompted(), ["owner"])

    def menu(self, since_ago=600, waiting_for="dialog open", limit_menu=None):
        detail = {"waiting_for": waiting_for}
        if limit_menu:
            detail["limit_menu"] = limit_menu
        return {"state": "waiting-on-human", "since": time.time() - since_ago, "source": "presence",
                "detail": detail}

    def test_a_session_waiting_on_a_person_is_never_typed_into(self):
        self.session("perm", "error", offset=5, agent_state=self.menu(waiting_for="permission prompt"))
        self.session("fresh", "error", offset=5, agent_state=self.menu(since_ago=30))
        self.session("trying", "error", offset=5, agent_state=self.menu(limit_menu="escape_sent"))
        self.session("other", "error", "authentication_failed", offset=5, agent_state=self.menu())
        self.poll()
        self.assertEqual(self.prompted(), [])
        self.assertEqual(self.keys, [])

    def test_limit_menu_is_closed_then_the_session_reprompted(self):
        self.session("ownermenu", "error", offset=-1800, managed_by_uid=None, agent_state=self.menu())
        self.session("gaveup", "error", offset=5, agent_state=self.menu(since_ago=30, limit_menu="needs_human"))
        self.session("plain", "error", offset=5)
        self.poll()
        self.assertEqual([k["key"] for k in self.keys], ["escape"])
        self.assertEqual(sorted(self.keys[0]["session_uids"]), ["gaveup", "ownermenu"])
        self.assertEqual(sorted(self.prompted()), ["gaveup", "ownermenu", "plain"])
        log = (self.paths.store / "alerts.log").read_text()
        self.assertIn("closed Claude's usage-limit menu on ownermenu", log)
        self.poll()  # once per switch: no second Escape or re-prompt
        self.assertEqual(len(self.keys), 1)
        self.assertEqual(len(self.prompted()), 3)

    def test_a_menu_that_stays_open_goes_to_owner_once(self):
        self.stuck = {"stuck"}
        self.session("stuck", "error", offset=5, agent_state=self.menu(limit_menu="needs_human"))
        self.poll()
        self.assertEqual(len(self.keys), 1)
        self.assertEqual(self.prompted(), [])
        alerts = [a for a in self.alerts() if "still on Claude's usage-limit menu" in a]
        self.assertEqual(len(alerts), 1)
        self.assertIn("never option 3", alerts[0])
        self.poll()
        self.assertEqual(len(self.keys), 1)
        self.assertEqual(len([a for a in self.alerts() if "still on Claude's usage-limit menu" in a]), 1)

    def test_billing_and_hold_errors_go_to_owner_not_reprompted(self):
        self.session("held", "error", "account_on_hold", offset=5)
        self.poll()
        self.assertEqual(self.prompted(), [])
        self.assertTrue(any("billing or account problem, not re-prompted: held (account_on_hold)" in a
                            for a in self.alerts()))

    def test_nothing_happens_outside_the_window_or_when_disabled(self):
        self.session("w1", "error", offset=-60)
        self.age_last_switch(31 * 60)
        self.poll()
        self.assertEqual(self.prompted(), [])
        self.age_last_switch(-31 * 60)
        self.run_cli("config", "sweep", "false")
        self.poll()
        self.assertEqual(self.prompted(), [])

    def test_each_new_switch_allows_one_more(self):
        self.session("w1", "error", offset=5)
        self.poll()
        self.run_cli("switch", "bob@example.com")
        self.session_error_again("w1")
        self.poll()
        self.assertEqual(self.prompted(), ["w1", "w1"])

    def test_a_full_history_does_not_repeat_the_reprompt(self):
        # The history keeps the newest HISTORY_LIMIT entries. When its oldest entries are
        # switches, each sweep's own entry pushes one out; the per-switch key must not change
        # with it, or every check-in re-prompts the same sessions (cm-sessions, 12-05 17:22Z).
        state = self.state()
        history = state["history"]
        start = history[0]["at"] - 3 * 86400
        old = [{"at": start + i, "event": "switch", "account": "old"} for i in range(accounts.HISTORY_LIMIT)]
        state["history"] = (old + history)[-accounts.HISTORY_LIMIT:]
        self.paths.state.write_text(json.dumps(state))
        self.session("w1", "error", offset=5)
        self.poll()
        self.session_error_again("w1")  # the re-prompt hit the limit again
        self.poll()
        self.poll()
        self.assertEqual(self.prompted(), ["w1"])

    def session_error_again(self, uid):
        path = self.tdir / f"{uid}.jsonl"
        with open(path, "a") as f:
            f.write(json.dumps({"type": "assistant", "isApiErrorMessage": True, "error": "rate_limit",
                                "uuid": f"e2-{uid}", "timestamp": ts_iso(5),
                                "message": {"content": [{"type": "text", "text": "API Error"}]}}) + "\n")

    def test_daemon_down_does_not_break_poll(self):
        self.daemon_down = True
        self.session("w1", "error", offset=5)
        code, text = self.poll()
        self.assertEqual(code, 0, text)
        self.assertIsNone(self.state()["sessions"])

    def test_cap_per_run(self):
        for i in range(accounts.SWEEP_MAX_PER_RUN + 3):
            self.session(f"w{i}", "error", offset=5)
        self.poll()
        self.assertEqual(len(self.prompted()), accounts.SWEEP_MAX_PER_RUN)
        self.poll()
        self.assertEqual(len(self.prompted()), accounts.SWEEP_MAX_PER_RUN + 3)


class DaemonRpcTests(unittest.TestCase):
    def test_framing_token_and_errors(self):
        import socket as socketlib
        import struct
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name)
        (home / ".cm").mkdir()
        (home / ".cm/operator-token").write_text("tok-123\n")
        sock_path = str(home / "d.sock")
        server = socketlib.socket(socketlib.AF_UNIX)
        server.bind(sock_path)
        server.listen(2)
        seen = []

        def serve():
            for reply in ({"ok": True, "result": [{"session_uid": "a"}]},
                          {"ok": False, "error": {"code": "unauthorized", "message": "x"}}):
                conn, _ = server.accept()
                with conn:
                    n = struct.unpack(">I", conn.recv(4))[0]
                    data = b""
                    while len(data) < n:
                        data += conn.recv(n - len(data))
                    seen.append(json.loads(data))
                    body = json.dumps(reply).encode()
                    conn.sendall(struct.pack(">I", len(body)) + body)

        thread = threading.Thread(target=serve, daemon=True)
        thread.start()
        with mock.patch.dict(os.environ, {"HOME": str(home), "CM_DAEMON_SOCKET": sock_path}):
            self.assertEqual(accounts.daemon_rpc("list_sessions", {}), [{"session_uid": "a"}])
            with self.assertRaises(accounts.AccountError) as cm:
                accounts.daemon_rpc("send_input", {"session_uid": "a"})
            self.assertIn("unauthorized", str(cm.exception))
        thread.join(5)
        server.close()
        self.assertEqual(seen[0]["caller"], {"token_id": "tok-123"})
        self.assertEqual(seen[0]["method"], "list_sessions")
        with mock.patch.dict(os.environ, {"HOME": str(home), "CM_DAEMON_SOCKET": str(home / "none.sock")}):
            with self.assertRaises(accounts.AccountError):
                accounts.daemon_rpc("list_sessions", {})


class LoginHarness(Harness):
    """A fake `claude` that logs in as a chosen account in its scratch dir."""

    def setUp(self):
        super().setUp()
        self.do_login("alice")
        self.run_cli("capture")
        root = self.paths.store.parent
        self.fake_claude = root / "fake-claude.sh"
        _test_subprocess_paths.add(str(self.fake_claude))
        self.addCleanup(_test_subprocess_paths.discard, str(self.fake_claude))

    def claude_that_logs_in_as(self, name, refresh_expires_in=30 * 86400):
        oauth = login(f"scratch-{name}", refresh_expires_in)
        self.tokens.update({oauth["accessToken"], oauth["refreshToken"]})
        self.anthropic[oauth["accessToken"]] = profile(name)["accountUuid"]
        creds = json.dumps({"claudeAiOauth": oauth})
        prof = json.dumps({"oauthAccount": profile(name), "numStartups": 1})
        self.fake_claude.write_text(
            "#!/bin/sh\n"
            f"printf '%s' '{creds}' > \"$CLAUDE_CONFIG_DIR/.credentials.json\"\n"
            f"printf '%s' '{prof}' > \"$CLAUDE_CONFIG_DIR/.claude.json\"\n")
        self.fake_claude.chmod(0o700)

    def login_cli(self):
        return self.run_cli("login", "--claude-command", str(self.fake_claude))


class LoginTests(LoginHarness):
    """`login` adds an account in a scratch config dir; the host's login never moves."""

    def test_saves_the_new_account_without_touching_the_host(self):
        before = self.paths.credentials.read_bytes(), self.paths.claude_json.read_bytes()
        self.claude_that_logs_in_as("bob")
        code, text = self.login_cli()
        self.assertEqual(code, 0, text)
        self.assertIn("saved bob@example.com (bob-uuid); this host stays on its current account", text)
        self.assertEqual((self.paths.credentials.read_bytes(), self.paths.claude_json.read_bytes()), before)
        saved = json.loads((self.paths.accounts / "bob-uuid-0000.json").read_text())
        self.assertEqual(saved["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-scratch-bob")
        self.assertEqual(saved["oauthAccount"]["emailAddress"], "bob@example.com")
        self.assertEqual(self.state()["active"], "alice-uuid-0000")
        self.assertFalse((self.paths.store / "login-scratch").exists())
        # and switching to it works
        self.assertEqual(self.run_cli("switch", "bob@example.com")[0], 0)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-scratch-bob")

    def test_no_login_made_is_an_error_and_cleans_up(self):
        self.fake_claude.write_text("#!/bin/sh\nexit 0\n")
        self.fake_claude.chmod(0o700)
        code, text = self.login_cli()
        self.assertEqual(code, 1)
        self.assertIn("no login was made in the scratch session", text)
        self.assertFalse((self.paths.store / "login-scratch").exists())

    def test_the_active_account_is_not_overwritten(self):
        self.claude_that_logs_in_as("alice")
        code, text = self.login_cli()
        self.assertEqual(code, 1)
        self.assertIn("already this host's active login", text)
        saved = json.loads((self.paths.accounts / "alice-uuid-0000.json").read_text())
        self.assertEqual(saved["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")
        self.assertFalse((self.paths.store / "login-scratch").exists())

    def test_runs_without_holding_the_store_lock(self):
        flag = self.paths.store.parent / "lock-was-free"
        lock = self.paths.store / "lock"
        self.fake_claude.write_text(
            "#!/bin/sh\n"
            f"python3 -c 'import fcntl,os; fd=os.open(\"{lock}\", os.O_RDWR); "
            f"fcntl.flock(fd, fcntl.LOCK_EX|fcntl.LOCK_NB); open(\"{flag}\",\"w\")'\n")
        self.fake_claude.chmod(0o700)
        self.login_cli()
        self.assertTrue(flag.exists(), "the store lock was held while claude ran")

    def test_login_into_a_folder_leaves_this_hosts_store_alone(self):
        folder = self.paths.store.parent / "outgoing"
        before = sorted(p.name for p in self.paths.accounts.iterdir())
        self.claude_that_logs_in_as("alice")  # even this host's active account
        code, text = self.run_cli("login", "--into", str(folder), "--claude-command", str(self.fake_claude))
        self.assertEqual(code, 0, text)
        self.claude_that_logs_in_as("bob")
        code, text = self.run_cli("login", "--into", str(folder), "--claude-command", str(self.fake_claude))
        self.assertEqual(code, 0, text)
        self.assertEqual(sorted(p.name for p in (folder / "accounts").iterdir()),
                         ["alice-uuid-0000.json", "bob-uuid-0000.json"])
        self.assertEqual(sorted(p.name for p in self.paths.accounts.iterdir()), before)
        self.assertEqual(oct((folder / "accounts").stat().st_mode & 0o777), "0o700")
        self.assertFalse((folder / "login-scratch").exists())

    def outgoing_with(self, *names):
        folder = self.paths.store.parent / "outgoing"
        for name in names:
            self.claude_that_logs_in_as(name)
            self.assertEqual(self.run_cli("login", "--into", str(folder),
                                          "--claude-command", str(self.fake_claude))[0], 0)
        return folder

    def test_import_saves_logins_and_deletes_the_folder_but_never_the_active_one(self):
        folder = self.outgoing_with("alice", "bob")
        code, text = self.run_cli("import", str(folder))
        self.assertEqual(code, 0, text)
        self.assertIn("imported bob@example.com", text)
        self.assertIn("skipped alice@example.com (alice-uu): it is this host's active login", text)
        bob = json.loads((self.paths.accounts / "bob-uuid-0000.json").read_text())
        self.assertEqual(bob["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-scratch-bob")
        alice = json.loads((self.paths.accounts / "alice-uuid-0000.json").read_text())
        self.assertEqual(alice["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")
        self.assertFalse(folder.exists())
        self.assertEqual(self.run_cli("switch", "bob@example.com")[0], 0)

    def test_switch_works_on_a_host_with_a_blank_login(self):
        self.run_cli("import", str(self.outgoing_with("bob")))
        blank = {"claudeAiOauth": {"accessToken": "", "refreshToken": "", "expiresAt": 0}}
        self.paths.credentials.write_text(json.dumps(blank))
        inode = self.paths.credentials.stat().st_ino
        code, text = self.run_cli("switch", "bob@example.com")
        self.assertEqual(code, 0, text)
        self.assertIn("switched no login -> bob@example.com", text)
        self.assertEqual(self.live()["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-scratch-bob")
        self.assertEqual(self.paths.credentials.stat().st_ino, inode)
        self.assertEqual(self.state()["active"], "bob-uuid-0000")
        alice = json.loads((self.paths.accounts / "alice-uuid-0000.json").read_text())
        self.assertEqual(alice["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-alice")

    def test_transfer_sends_imports_then_deletes_and_keeps_the_folder_on_failure(self):
        folder = self.outgoing_with("bob")
        calls = []

        def fake_run(argv, **kw):
            calls.append(argv)
            return mock.Mock(returncode=self.fail_at if len(calls) == self.fail_step else 0,
                             stdout="", stderr="boom")

        self.fail_step, self.fail_at = 2, 1
        with mock.patch.object(accounts.subprocess, "run", side_effect=fake_run):
            code, text = self.run_cli("transfer", str(folder), "cm-sessions")
        self.assertEqual(code, 1)
        self.assertIn("failed at `scp`", text)
        self.assertTrue((folder / "accounts" / "bob-uuid-0000.json").exists())

        calls.clear()
        self.fail_step = 0
        with mock.patch.object(accounts.subprocess, "run", side_effect=fake_run):
            code, text = self.run_cli("transfer", str(folder), "cm-sessions")
        self.assertEqual(code, 0, text)
        self.assertEqual([c[0] for c in calls], ["ssh", "scp", "ssh"])
        remote = calls[0][-1].split()[-1].rsplit("/accounts", 1)[0]
        self.assertTrue(remote.startswith(accounts.INCOMING_PREFIX))
        self.assertEqual(calls[1][-1], f"cm-sessions:{remote}/accounts/")
        self.assertEqual(calls[2][-1], f"{accounts.REMOTE_IMPORT} {remote}")
        self.assertFalse(folder.exists())
        self.assertEqual(self.run_cli("transfer", str(folder), "a;b")[0], 1)


class ReloginTests(LoginHarness):
    """`relogin` walks the saved logins that are dead or expire soon through a scratch /login each."""

    def setUp(self):
        super().setUp()
        self.save_login("bob", 2 * 86400)     # due: expires in 2 days
        self.save_login("carol", 20 * 86400)  # not due

    def save_login(self, name, refresh_expires_in):
        self.claude_that_logs_in_as(name, refresh_expires_in)
        code, text = self.login_cli()
        self.assertEqual(code, 0, text)

    def saved_expiry_days(self, name):
        rec = json.loads((self.paths.accounts / f"{name}-uuid-0000.json").read_text())
        return (rec["claudeAiOauth"]["refreshTokenExpiresAt"] / 1000 - time.time()) / 86400

    def relogin(self, *argv, answers=()):
        with mock.patch("builtins.input", side_effect=[*answers, EOFError]) as asked:
            code, text = self.run_cli("relogin", *argv, "--claude-command", str(self.fake_claude))
        return code, text, asked

    def test_logs_in_again_only_the_due_accounts_and_checks_each(self):
        self.claude_that_logs_in_as("bob")
        code, text, _ = self.relogin(answers=[""])
        self.assertEqual(code, 0, text)
        self.assertIn("Accounts to log in again (1), most urgent first:", text)
        self.assertIn("bob@example.com", text)
        self.assertNotIn("carol@example.com", text)
        self.assertNotIn("alice@example.com", text)
        self.assertIn("OK: bob@example.com valid until", text)
        self.assertIn("Logged in again: 1  (bob@example.com)", text)
        self.assertGreater(self.saved_expiry_days("bob"), 25)
        self.assertEqual(self.state()["active"], "alice-uuid-0000")
        self.assertFalse((self.paths.store / "login-scratch").exists())

    def test_signing_in_as_the_wrong_account_is_not_counted(self):
        self.claude_that_logs_in_as("carol")
        code, text, _ = self.relogin(answers=["", "s"])
        self.assertEqual(code, 1, text)
        self.assertIn("That didn't save a fresh login for bob@example.com", text)
        self.assertIn("Not saved: bob@example.com", text)
        self.assertLess(self.saved_expiry_days("bob"), 3)

    def test_quit_or_no_terminal_runs_nothing(self):
        self.fake_claude.write_text("#!/bin/sh\nexit 3\n")
        self.fake_claude.chmod(0o700)
        for answers in (["q"], []):  # [] -> EOFError at once, as with no terminal
            code, text, _ = self.relogin(answers=answers)
            self.assertEqual(code, 0, text)
            self.assertIn("Skipped: bob@example.com", text)
            self.assertNotIn("Claude Code opens next", text)

    def test_days_widen_the_list_but_never_include_this_hosts_own_login(self):
        code, text, asked = self.relogin("31", answers=["s", "s"])
        self.assertEqual(code, 0, text)
        self.assertIn("Accounts to log in again (2)", text)
        self.assertLess(text.index("1. bob@example.com"), text.index("2. carol@example.com"))
        self.assertIn("alice@example.com is this host's own login", text)
        self.assertEqual(asked.call_count, 2)

    def test_one_named_account_even_if_not_due_or_not_saved_yet(self):
        self.claude_that_logs_in_as("carol")
        code, text, _ = self.relogin("carol@example.com", answers=[""])
        self.assertEqual(code, 0, text)
        self.assertIn("Accounts to log in again (1)", text)
        self.assertIn("OK: carol@example.com", text)
        self.claude_that_logs_in_as("dave")
        code, text, _ = self.relogin("dave@example.com", answers=[""])
        self.assertEqual(code, 0, text)
        self.assertIn("dave@example.com", text)
        self.assertIn("not saved", text)
        self.assertIn("OK: dave@example.com", text)
        code, text, _ = self.relogin("zzz")
        self.assertEqual(code, 1)
        self.assertIn("matches 0 saved accounts", text)

    def test_dead_pool_logins_come_first(self):
        record = {"oauthAccount": profile("erin"), "claudeAiOauth": login("pool-erin", -86400)}
        self.tokens.update({record["claudeAiOauth"]["accessToken"], record["claudeAiOauth"]["refreshToken"]})
        with accounts.Hub(self.paths) as hub:
            hub.pool_put(record)
        code, text, _ = self.relogin(answers=["s", "s"])
        self.assertEqual(code, 0, text)
        self.assertIn("Accounts to log in again (2)", text)
        self.assertIn("1. erin@example.com", text)
        self.assertIn("login expired", text)
        self.assertIn("2. bob@example.com", text)


class UsageDashboardTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name)
        self.paths = accounts.Paths(root / '.claude', root / '.claude.json', root / 'host')
        self.hub_paths = accounts.Paths(root / 'other/.claude', root / 'other/.claude.json', root / 'hub')
        accounts.init_store(self.paths)
        self.now = 1795400000
        self.hour = (self.now // 3600 - 2) * 3600
        self.enterContext(mock.patch.object(accounts.time, 'time', return_value=self.now))
        self.dbpath = root / 'codex.db'
        with sqlite3.connect(self.dbpath) as db:
            db.executescript('''
                CREATE TABLE accounts(id TEXT,email TEXT,alias TEXT,status TEXT,plan_type TEXT,
                  access_token_encrypted TEXT,refresh_token_encrypted TEXT);
                CREATE TABLE usage_history(id INTEGER PRIMARY KEY,account_id TEXT,window TEXT,
                  used_percent REAL,reset_at INTEGER,recorded_at INTEGER,window_minutes INTEGER);
                CREATE TABLE request_usage_hourly_rollups(bucket_epoch INTEGER,account_id TEXT,model TEXT,
                  input_tokens INTEGER,output_tokens INTEGER,cached_input_tokens INTEGER,reasoning_tokens INTEGER,
                  request_count INTEGER,cost_usd REAL, is_deleted INTEGER DEFAULT 0);
                INSERT INTO accounts VALUES('a','codex@example.com','802','active','plus','SECRET_A','SECRET_B');
                INSERT INTO usage_history VALUES(1,'a','primary',4,1795410000,1795399700,10080);
                INSERT INTO usage_history VALUES(2,'a','primary',8,1795410000,1795399800,10080);
            ''')
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,0)',
                       (self.hour, 'a', 'o3', 10, 20, 3, 4, 2, .01))
        self.state = {'config': {'host_name':'cm-sessions', 'codex_lb_store':str(self.dbpath)},
                      'history':[{'event':'capture', 'at':self.hour-1, 'account':'alice'}]}
        self.export = {'version':1, 'host':'cm-sessions', 'active':'alice', 'at':self.now,
                       'accounts':{'alice':{'email':'alice@example.com', 'login':'ok',
                          'reading':{'at':self.now-100, 'limits':[{'kind':'session', 'scope':None,
                             'percent':38.0,'resets_at':self.now+3600}]}}}, 'events':[]}
        project = self.paths.claude_dir / 'projects' / 'one'
        (project / 'subagents').mkdir(parents=True)
        def line(req, mid, inp, out):
            return json.dumps({'requestId':req, 'timestamp':self.hour+30, 'message':{'id':mid,
               'model':'claude-test', 'usage':{'input_tokens':inp, 'output_tokens':out,
                   'cache_read_input_tokens':3, 'cache_creation_input_tokens':4},
               'content':'DO NOT EXPORT'}}) + '\n'
        self.line = line
        self.transcript = project / 'session.jsonl'
        self.transcript.write_text(line('r1','m1',1,2) + line('r1','m1',11,12))
        (project / 'subagents' / 'agent.jsonl').write_text(line('r2','m2',5,6))

    def collect(self):
        export = json.loads(json.dumps(self.export))
        accounts.usage_collect(self.paths, self.state, export)
        return export

    def checkin(self, export):
        with accounts.Hub(self.hub_paths) as hub:
            return accounts.hub_checkin(hub, export)

    def test_hub_plans_counts_only_and_is_read_only(self):
        def record(name, tier='max', rate='default_claude_max_20x'):
            oauth = login(name)
            oauth.update(subscriptionType=tier, rateLimitTier=rate)
            return {'claudeAiOauth':oauth, 'oauthAccount':profile(name)}
        export = {'version':1, 'host':'cm-manager', 'active':None, 'events':[],
            'accounts':{name+'-uuid-0000':{'email':name+'@example.com', 'login':'ok'}
                        for name in ('alice','bob','carol','dave','mystery')},
            'usage':{'codex':{'accounts':[
                {'id':'manager-id', 'email':'SHARED@example.com', 'plan_type':'pro', 'alias':'private-alias'},
                {'id':'anon-id', 'email':None, 'plan_type':'pro'},
                {'id':'other-id', 'email':'other@example.com', 'plan_type':'promax'}]}}}
        self.checkin(export)
        second = {'version':1, 'host':'cm-sessions', 'active':None, 'events':[], 'accounts':{},
                  'usage':{'codex':{'accounts':[{'id':'other-host-id','email':'shared@example.com',
                                                'plan_type':'pro'}]}}}
        self.checkin(second)
        for host in ('f-sessions','laptop'):
            self.checkin({'version':1, 'host':host, 'active':None, 'events':[], 'accounts':{}})
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record('alice'))
            accounts.atomic_write(hub.pool_dir / 'lent' / 'bob-uuid-0000.cm-sessions.json', record('bob'))
            hub.copy_path('carol-uuid-0000').parent.mkdir(parents=True, exist_ok=True)
            accounts.atomic_write(hub.copy_path('carol-uuid-0000'), record('carol', 'pro', 'default_claude_pro'))
            accounts.save_account(self.hub_paths, record('dave'))
        def contents():
            return {str(p.relative_to(self.hub_paths.store)):p.read_bytes()
                    for p in self.hub_paths.store.rglob('*') if p.is_file()}
        before = contents()
        out = io.StringIO()
        self.assertEqual(accounts.main(['hub','plans','--json'], paths=self.hub_paths, out=out), 0)
        self.assertEqual(contents(), before)
        self.assertFalse((self.hub_paths.store / 'hub' / 'plan-tiers.json').exists())
        raw = out.getvalue()
        for forbidden in ('@example.com', 'uuid', 'alice', 'bob', 'carol', 'dave', 'mystery',
                          'private-alias', 'manager-id', 'sk-ant'):
            self.assertNotIn(forbidden, raw)
        doc = json.loads(raw)
        self.assertEqual(doc['schema'], 1)
        self.assertEqual(doc['generated_at'], self.now)
        self.assertEqual(doc['claude'], {'accounts':5, 'unknown':1, 'by_tier':[
            {'subscription_type':'max', 'rate_limit_tier':'default_claude_max_20x', 'count':3},
            {'subscription_type':'pro', 'rate_limit_tier':'default_claude_pro', 'count':1}]})
        self.assertEqual(doc['codex'], {'accounts':3, 'unknown':1, 'by_plan':[
            {'plan_type':'pro', 'count':1}, {'plan_type':'promax', 'count':1}],
            'hosts_with_codex_data':['cm-manager','cm-sessions'],
            'hosts_without_codex_data':['f-sessions','laptop']})

    def test_plan_tier_cache_survives_lending_and_never_stores_credentials(self):
        record = {'claudeAiOauth':login('alice'), 'oauthAccount':profile('alice')}
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record)
        with mock.patch.object(accounts, 'reset_cli_user_agent', return_value='claude-cli/test'), \
             mock.patch.object(accounts.urllib.request, 'urlopen', side_effect=OSError('offline')):
            accounts.refresh_reset_grants(self.hub_paths)
        path = self.hub_paths.store / 'hub' / 'plan-tiers.json'
        cache = json.loads(path.read_text())
        self.assertEqual(cache['alice-uuid-0000'], {'subscription_type':'max',
                         'rate_limit_tier':'default_claude_max_20x', 'seen_at':self.now})
        self.assertNotIn(record['claudeAiOauth']['accessToken'], path.read_text())
        self.assertNotIn(record['claudeAiOauth']['refreshToken'], path.read_text())
        (self.hub_paths.store / 'hub' / 'pool' / 'alice-uuid-0000.json').unlink()
        export = json.loads(json.dumps(self.export))
        export['accounts'] = {'alice-uuid-0000':export['accounts']['alice']}
        export['active'] = 'alice-uuid-0000'
        self.checkin(export)
        out = io.StringIO()
        self.assertEqual(accounts.main(['hub','plans','--json'], paths=self.hub_paths, out=out), 0)
        claude = json.loads(out.getvalue())['claude']
        self.assertEqual((claude['accounts'], claude['unknown']), (1, 0))
        self.assertEqual(claude['by_tier'][0]['count'], 1)

    def test_collection_snapshot_and_acknowledgement(self):
        export = self.collect()
        text = json.dumps(export)
        self.assertNotIn('SECRET_A', text)
        self.assertNotIn('DO NOT EXPORT', text)
        self.assertLess(len(text), 256 * 1024)
        row = export['usage']['claude_tokens'][0]
        self.assertEqual((row['input'],row['output'],row['cache_read'],row['cache_write'],row['requests']), (16,18,6,8,2))
        self.assertEqual(row['account'], 'alice@example.com')
        self.assertEqual(export['usage']['codex']['limits'][0]['used_percent'], 8)
        reply = self.checkin(export)
        accounts.usage_ack_local(self.paths, self.state, reply)
        self.state['hub'] = {'reply':reply}
        self.assertEqual(self.collect()['usage']['claude_tokens'], [])
        self.assertEqual(self.collect()['usage']['codex']['rollups'], [])
        with accounts.Hub(self.hub_paths) as hub:
            doc = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')
        self.assertEqual(set(doc), {'schema','generated_at','since','granularity','accounts','limit_history','tokens','outlook'})
        self.assertEqual(doc['schema'], 1)
        fixture = Path(__file__).parent / 'fixtures/usage-dashboard.json'
        self.assertEqual(json.loads(fixture.read_text()), json.loads(
            (Path(__file__).resolve().parents[1] / 'tui/tests/fixtures/usage-snapshot.json').read_text()))
        self.assertEqual(doc['tokens']['series'], [
            {'bucket':self.hour,'engine':'claude','host':'cm-sessions','account':'alice@example.com','email':'alice@example.com',
             'input':16,'output':18,'cache_read':6,'cache_write':8,'reasoning':0,'requests':2},
            {'bucket':self.hour,'engine':'codex','host':'cm-sessions','account':'codex@example.com','email':'codex@example.com',
             'input':7,'output':20,'cache_read':3,'cache_write':0,'reasoning':4,'requests':2}])
        self.assertEqual({a['engine'] for a in doc['accounts']}, {'claude','codex'})
        self.assertEqual({x['kind'] for x in doc['limit_history']}, {'five_hour','primary'})
        # A later final content block revises an already acknowledged hour.
        with self.transcript.open('a') as f:
            f.write(self.line('r1','m1',21,22))
        changed = self.collect()
        self.assertEqual(changed['usage']['claude_tokens'][0]['input'], 26)
        self.checkin(changed)
        with accounts.Hub(self.hub_paths) as hub:
            day = accounts.usage_snapshot(hub, self.now, self.hour, 'day')
        self.assertEqual(day['tokens']['series'][0]['input'], 26)
        self.assertEqual(day['tokens']['series'][0]['bucket'], self.hour // 86400 * 86400)

    def test_existing_codex_rows_are_normalized_per_row_without_modifying_storage(self):
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            rows = [
                ('codex', 'cm-sessions', 'codex@example.com', 'one', self.hour, 100, 18, 80, 0, 9, 2, None),
                ('codex', 'cm-sessions', 'codex@example.com', 'two', self.hour, 1, 2, 4, 0, 1, 1, None),
                ('claude', 'cm-sessions', 'alice@example.com', 'claude', self.hour, 5, 2, 100, 3, 0, 1, None),
            ]
            db.executemany('INSERT INTO token_hours VALUES(?,?,?,?,?,?,?,?,?,?,?,?)', rows)
            db.commit()
            for granularity in ('hour', 'day'):
                doc = accounts.usage_snapshot(hub, self.now, self.hour, granularity)
                codex = next(r for r in doc['tokens']['series'] if r['engine'] == 'codex')
                self.assertEqual((codex['input'], codex['output'], codex['cache_read'], codex['reasoning']),
                                 (20, 20, 84, 10))
                claude = next(r for r in doc['tokens']['series'] if r['engine'] == 'claude')
                self.assertEqual((claude['input'], claude['cache_read']), (5, 100))
                totals = [r for r in doc['tokens']['totals'] if r['engine'] == 'codex']
                self.assertEqual(len(totals), 12)  # four windows, each with three dimensions
                self.assertTrue(all((r['input'], r['output'], r['cache_read'], r['reasoning']) ==
                                    (20, 20, 84, 10) for r in totals))
            self.assertEqual(db.execute("SELECT input,cache_read FROM token_hours WHERE model='one'").fetchone(),
                             (100, 80))
            db.close()

    def test_deleted_codex_rollups_are_collected_and_not_duplicated(self):
        with sqlite3.connect(self.dbpath) as db:
            # Deleted and live rows can share a bucket/account/model; a deleted
            # account can also be absent from the current accounts table.
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,1)',
                       (self.hour, 'a', 'o3', 9, 8, 8, 2, 1, .02))
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,1)',
                       (self.hour, 'gone', 'o4', 6, 5, 5, 1, 1, .03))
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,1)',
                       (self.hour, 'gone-too', 'o4', 8, 7, 6, 2, 2, .04))
        export = self.collect()
        rollups = export['usage']['codex']['rollups']
        self.assertEqual(len(rollups), 3)
        shared = next(r for r in rollups if r['account_id'] == 'a')
        self.assertEqual((shared['input'], shared['cache_read'], shared['output'], shared['requests']),
                         (19, 11, 28, 3))
        self.assertEqual(next(r for r in rollups if r['account_id'] == 'gone')['input'], 6)
        self.checkin(export)
        self.checkin(json.loads(json.dumps(export)))  # retry is an upsert
        with accounts.Hub(self.hub_paths) as hub:
            doc = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')
            db = accounts.usage_hub_db(hub)
            self.assertEqual({r[0] for r in db.execute("SELECT account FROM token_hours WHERE model='o4'")},
                             {'codex-id:gone', 'codex-id:gone-too'})
            db.close()
        self.assertNotIn('codex-id:', json.dumps(doc))
        unknown = [r for r in doc['tokens']['series'] if r['engine'] == 'codex' and r['account'] is None]
        self.assertEqual(len(unknown), 1)
        self.assertEqual((unknown[0]['input'], unknown[0]['output'], unknown[0]['requests']), (3, 12, 3))
        total = next(r for r in doc['tokens']['totals'] if r['window'] == 'all' and
                     r['engine'] == 'codex' and r['host'] is None and r['email'] is None)
        self.assertEqual((total['input'], total['cache_read'], total['output'], total['requests']),
                         (11, 22, 40, 6))

    def test_codex_rebackfill_reset_is_retry_safe_and_host_scoped(self):
        with sqlite3.connect(self.dbpath) as db:
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,1)',
                       (self.hour, 'gone', 'o4', 6, 5, 5, 1, 1, .03))
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,1)',
                       (self.hour, 'gone-too', 'o4', 8, 7, 6, 2, 2, .04))
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            db.executemany('INSERT INTO token_hours VALUES(?,?,?,?,?,?,?,?,?,?,?,?)', [
                ('codex', 'cm-sessions', '', 'o4', self.hour, 8, 7, 6, 0, 2, 2, .04),
                ('codex', 'cm-sessions', 'previous@example.com', 'o4', self.hour, 6, 5, 5, 0, 1, 1, .03),
                ('codex', 'cm-sessions', 'codex-id:prior', 'old', self.hour, 3, 1, 1, 0, 0, 1, .01),
                ('codex', 'other-host', '', 'o4', self.hour, 8, 7, 6, 0, 2, 2, .04),
                ('claude', 'cm-sessions', '', 'claude', self.hour, 2, 1, 0, 0, 0, 1, None),
            ])
            db.commit()
            db.close()
        self.state['usage_collection'] = {'watermarks': {'codex': self.hour,
                                                         'codex_cursor': [self.hour, 'a', 'o3']}}
        for _ in range(2):  # repeated requests do not remove data before the host reconnects
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub', 'usage-reset-codex', 'cm-sessions'],
                                           paths=self.hub_paths, out=out), 0)
        stale = self.collect()
        reply = self.checkin(stale)
        self.assertEqual((reply['usage_watermarks']['codex'], reply['usage_watermarks']['codex_cursor']),
                         (-1, None))
        self.assertEqual(self.checkin(json.loads(json.dumps(stale)))['usage_watermarks']['codex_cursor'], None)
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            self.assertEqual(db.execute("SELECT COUNT(*) FROM token_hours WHERE engine='codex' AND "
                                        "host='cm-sessions'").fetchone()[0], 3)
            db.close()
        accounts.usage_ack_local(self.paths, self.state, reply)
        restarted = self.collect()
        self.assertEqual((restarted['usage']['codex_watermark'], restarted['usage']['codex_cursor']), (-1, None))
        broken = json.loads(json.dumps(restarted))
        broken['usage']['codex']['rollups'] = [{'account_id': 'gone'}]
        self.assertNotIn('usage_watermarks', self.checkin(broken))
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            self.assertEqual(db.execute("SELECT COUNT(*) FROM token_hours WHERE engine='codex' AND "
                                        "host='cm-sessions'").fetchone()[0], 3)
            self.assertEqual(db.execute('SELECT COUNT(*) FROM codex_rebackfill').fetchone()[0], 1)
            db.close()
        completed = self.checkin(restarted)
        self.assertEqual(completed['usage_watermarks']['codex'], self.hour)
        self.checkin(json.loads(json.dumps(restarted)))  # lost reply: replay is idempotent
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            self.assertEqual(db.execute("SELECT account FROM token_hours WHERE engine='codex' AND "
                "host='cm-sessions' ORDER BY account").fetchall(),
                [('codex-id:gone',), ('codex-id:gone-too',), ('codex@example.com',)])
            self.assertEqual(db.execute("SELECT COUNT(*) FROM token_hours WHERE host='other-host' AND account=''")
                             .fetchone()[0], 1)
            self.assertEqual(db.execute("SELECT COUNT(*) FROM token_hours WHERE engine='claude' AND host='cm-sessions' "
                                        "AND account=''").fetchone()[0], 1)
            self.assertEqual(db.execute('SELECT COUNT(*) FROM codex_rebackfill').fetchone()[0], 0)
            db.close()
            doc = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')
        total = next(r for r in doc['tokens']['totals'] if r['window'] == 'all' and
                     r['engine'] == 'codex' and r['host'] == 'cm-sessions')
        self.assertEqual((total['input'], total['cache_read'], total['output']), (10, 14, 32))

    def test_laptop_opt_in_and_missing_sources(self):
        self.state['config']['host_name'] = 'laptop'
        self.assertNotIn('usage', self.collect())
        self.state['config']['usage_collect'] = True
        self.state['config']['codex_lb_store'] = str(self.dbpath.parent / 'missing')
        self.assertIn('claude_tokens', self.collect()['usage'])
        self.assertNotIn('codex', self.collect()['usage'])

    def test_disabled_laptop_checkin_does_not_create_collection_state(self):
        self.state['config'].update(host_name='laptop', hub='cm-manager')
        with mock.patch.object(accounts, 'export_view', return_value=self.export.copy()), \
             mock.patch.object(accounts, 'remote_checkin', return_value={
                 'version': 1, 'usage_watermarks': {'codex': -1, 'claude_ack': []}}):
            accounts.hub_exchange(self.paths, self.state, io.StringIO())
        self.assertNotIn('usage_collection', self.state)
        self.assertFalse((self.paths.store / 'usage-collect.db').exists())

    def test_large_hour_pages_without_losing_rows_and_resends_open_hour(self):
        with sqlite3.connect(self.dbpath) as db:
            db.executemany('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,0)',
                [(self.hour, 'a', f'model-{i:03}', 1, 1, 0, 0, 1, 0) for i in range(305)])
            db.execute('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,0)',
                (self.now // 3600 * 3600, 'a', 'open-model', 1, 2, 0, 0, 1, 0))
        first = self.collect()
        self.assertLess(len(json.dumps(first)), 256 * 1024)
        self.assertTrue(any(r['model'] == 'open-model' for r in first['usage']['codex']['rollups']))
        reply = self.checkin(first)
        self.assertLess(reply['usage_watermarks']['codex'], self.hour)
        self.state['hub'] = {'reply':reply}
        second = self.collect()
        self.assertTrue(any(r['model'] == 'open-model' for r in second['usage']['codex']['rollups']))
        reply = self.checkin(second)
        self.assertEqual(reply['usage_watermarks']['codex'], self.hour)
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            self.assertEqual(db.execute("SELECT COUNT(*) FROM token_hours WHERE engine='codex'").fetchone()[0], 307)
            db.close()

    def test_retention_and_cli_json(self):
        old = self.now - 40 * 86400
        self.export['accounts']['alice']['reading']['at'] = old
        self.checkin(self.export)
        self.export['accounts']['alice']['reading']['at'] = old + 60
        self.export['accounts']['alice']['reading']['limits'][0]['percent'] = 49
        self.checkin(self.export)
        # Compaction runs at most hourly, even if an older reading arrives later.
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            self.assertEqual(db.execute('SELECT COUNT(*) FROM limit_readings').fetchone()[0], 2)
            self.assertEqual(db.execute('PRAGMA journal_mode').fetchone()[0], 'wal')
            db.close()
        with mock.patch.object(accounts.time, 'time', return_value=self.now + 3601):
            self.checkin(self.export)
        out = io.StringIO()
        self.assertEqual(accounts.main(['hub','usage','--json','--since','0','--granularity','day'],
                                       paths=self.hub_paths, out=out), 0)
        doc = json.loads(out.getvalue())
        self.assertEqual(doc['granularity'], 'day')
        self.assertEqual(doc['limit_history'][0]['points'], [[old + 60, 49.0]])

    def test_missing_watermarks_do_not_restart_codex_backfill(self):
        with sqlite3.connect(self.dbpath) as db:
            db.executemany('INSERT INTO request_usage_hourly_rollups VALUES(?,?,?,?,?,?,?,?,?,0)',
                [(self.hour, 'a', f'model-{i:03}', 1, 1, 0, 0, 1, 0) for i in range(305)])
        self.state['config']['hub'] = 'cm-manager'
        sent = []

        def exchange(_hub, export):
            sent.append(json.loads(json.dumps(export)))
            if len(sent) == 2:  # An old hub or a failed usage.db ingest.
                return {'version': 1}
            return self.checkin(export)

        with mock.patch.object(accounts, 'export_view', side_effect=lambda *_: json.loads(json.dumps(self.export))), \
             mock.patch.object(accounts, 'remote_checkin', side_effect=exchange):
            accounts.hub_exchange(self.paths, self.state, io.StringIO())
            cursor = self.state['usage_collection']['watermarks']['codex_cursor']
            accounts.hub_exchange(self.paths, self.state, io.StringIO())
            self.assertEqual(self.state['usage_collection']['watermarks']['codex_cursor'], cursor)
            accounts.hub_exchange(self.paths, self.state, io.StringIO())
        first = sent[0]['usage']['codex']['rollups']
        second = sent[1]['usage']['codex']['rollups']
        third = sent[2]['usage']['codex']['rollups']
        self.assertEqual(len(first), 300)
        self.assertEqual(second, third)
        self.assertFalse({r['model'] for r in first} & {r['model'] for r in second})
        self.assertEqual(self.state['usage_collection']['watermarks']['codex'], self.hour)

    def test_history_and_hub_emails_are_cached_after_accounts_leave(self):
        self.export['accounts'] = {}
        self.state['history'] = [
            {'event': 'borrowed', 'at': self.hour - 3, 'account': 'borrowed', 'email': 'past@example.com'},
            {'event': 'switch', 'at': self.hour - 2, 'account': 'borrowed'},
        ]
        self.state['hub'] = {'reply': {'readings': {'other': {'email': 'other@example.com'}},
                                       'account_emails': {'third': 'third@example.com'}}}
        self.assertEqual(self.collect()['usage']['claude_tokens'][0]['account'], 'past@example.com')
        # The label-bearing events and hub reply may both disappear while the
        # switch remains in history and newly discovered lines are backfilled.
        self.state['history'] = [self.state['history'][1]]
        self.state['hub'] = {'reply': {}}
        self.state['history'].append({'event': 'switch', 'at': self.hour + 10, 'account': 'other'})
        self.state['history'].append({'event': 'switch', 'at': self.hour + 20, 'account': 'third'})
        with self.transcript.open('a') as f:
            f.write(self.line('r3', 'm3', 1, 1))
        rows = self.collect()['usage']['claude_tokens']
        self.assertEqual({r['account'] for r in rows}, {'past@example.com', 'third@example.com'})
        with sqlite3.connect(self.paths.store / 'usage-collect.db') as db:
            self.assertEqual(dict(db.execute('SELECT uuid,email FROM account_emails')),
                             {'borrowed': 'past@example.com', 'other': 'other@example.com',
                              'third': 'third@example.com'})

    def test_recent_transcripts_are_scanned_before_backfill(self):
        old = self.transcript
        recent = self.paths.claude_dir / 'projects' / 'one' / 'subagents' / 'agent.jsonl'
        os.utime(old, (self.now - 100, self.now - 100))
        os.utime(recent, (self.now, self.now))
        with mock.patch.object(accounts, 'USAGE_SCAN_BYTES', len(recent.read_bytes())):
            rows = self.collect()['usage']['claude_tokens']
        self.assertEqual(rows[0]['input'], 5)
        self.assertEqual(rows[0]['requests'], 1)

    def test_hub_reports_keep_only_codex_accounts_and_limits(self):
        export = self.collect()
        self.checkin(export)
        with accounts.Hub(self.hub_paths) as hub:
            saved = hub.reports()['cm-sessions']['export']['usage']
            self.assertEqual(set(saved), {'codex'})
            self.assertEqual(set(saved['codex']), {'accounts', 'limits'})
            self.assertEqual(len(accounts.usage_snapshot(hub, self.now, self.hour, 'hour')['tokens']['series']), 2)

    def test_hub_ingest_succeeds_during_a_read_transaction(self):
        self.checkin(self.collect())
        with accounts.Hub(self.hub_paths) as hub:
            reader = accounts.usage_hub_db(hub)
        try:
            reader.execute('BEGIN')
            reader.execute('SELECT COUNT(*) FROM limit_readings').fetchone()
            self.export['accounts']['alice']['reading']['at'] = self.now
            reply = self.checkin(self.collect())
            self.assertIn('usage_watermarks', reply)
        finally:
            reader.close()

    def test_failed_ingest_does_not_store_bulk_usage(self):
        export = self.collect()
        with mock.patch.object(accounts, 'usage_ingest', side_effect=sqlite3.OperationalError('locked')):
            reply = self.checkin(export)
        self.assertNotIn('usage_watermarks', reply)
        with accounts.Hub(self.hub_paths) as hub:
            self.assertEqual(set(hub.reports()['cm-sessions']['export']['usage']['codex']),
                             {'accounts', 'limits'})

    def test_usage_command_without_database_returns_empty_history(self):
        with accounts.Hub(self.hub_paths) as hub:
            accounts.atomic_write(hub.dir / 'reports' / 'cm-sessions.json',
                                  {'at': self.now, 'export': self.export})
            db_path = hub.dir / 'usage.db'
        out = io.StringIO()
        self.assertEqual(accounts.main(['hub', 'usage', '--json', '--since', '0'],
                                       paths=self.hub_paths, out=out), 0)
        doc = json.loads(out.getvalue())
        self.assertEqual(doc['accounts'][0]['email'], 'alice@example.com')
        self.assertEqual(doc['limit_history'], [])
        self.assertEqual(doc['tokens'], {'totals': [], 'series': []})
        self.assertFalse(db_path.exists())

    def test_usage_command_does_not_initialize_an_absent_hub(self):
        self.assertFalse(self.hub_paths.store.exists())
        out = io.StringIO()
        self.assertEqual(accounts.main(['hub', 'usage', '--json'], paths=self.hub_paths, out=out), 0)
        doc = json.loads(out.getvalue())
        self.assertEqual(doc['accounts'], [])
        self.assertEqual(doc['limit_history'], [])
        self.assertEqual(doc['tokens'], {'totals': [], 'series': []})
        self.assertFalse(self.hub_paths.store.exists())

    def test_usage_history_query_runs_after_releasing_hub_lock(self):
        self.checkin(self.collect())
        original = accounts.usage_snapshot

        def snapshot(hub, *args):
            with (hub.dir / 'lock').open('r+') as lock:
                accounts.fcntl.flock(lock, accounts.fcntl.LOCK_EX | accounts.fcntl.LOCK_NB)
                return original(hub, *args)

        with mock.patch.object(accounts, 'usage_snapshot', side_effect=snapshot):
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub', 'usage', '--json'], paths=self.hub_paths, out=out), 0)
        self.assertTrue(json.loads(out.getvalue())['tokens']['series'])

    def test_usage_history_database_opens_read_only(self):
        self.checkin(self.collect())
        connect = sqlite3.connect
        opened = []

        def connect_read_only(path, *args, **kwargs):
            opened.append(path)
            self.assertTrue(str(path).endswith('?mode=ro'))
            self.assertTrue(kwargs.get('uri'))
            db = connect(path, *args, **kwargs)
            with self.assertRaises(sqlite3.OperationalError):
                db.execute('CREATE TABLE must_not_be_created(id INTEGER)')
            return db

        with mock.patch.object(accounts.sqlite3, 'connect', side_effect=connect_read_only):
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub', 'usage', '--json'], paths=self.hub_paths, out=out), 0)
        self.assertEqual(len(opened), 1)
        self.assertTrue(json.loads(out.getvalue())['tokens']['series'])

    def test_old_hub_and_host_compatibility(self):
        first = self.collect()
        # An old hub does not acknowledge; the next attempt must retry.
        accounts.usage_ack_local(self.paths, self.state, {'version':1})
        self.assertEqual(self.collect()['usage']['claude_tokens'], first['usage']['claude_tokens'])
        old = dict(self.export)
        reply = self.checkin(old)
        self.assertEqual(reply['version'], accounts.HUB_VERSION)
        with accounts.Hub(self.hub_paths) as hub:
            self.assertEqual(accounts.usage_snapshot(hub, self.now, 0, 'hour')['limit_history'][0]['kind'], 'five_hour')


    def test_codex_credit_api_uses_only_public_fields_and_weekly_window(self):
        body = {'accounts': [{'accountId': 'a', 'availableResetCredits': 2,
                              'resetCreditNearestExpiresAt': 1796000000,
                              'auth': {'accessToken': 'NEVER-COPY-THIS'}}]}
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps(body).encode()
        with mock.patch.object(accounts.urllib.request, 'urlopen', return_value=response) as network:
            export = self.collect()
        self.assertEqual(network.call_args.kwargs['timeout'], 1)
        self.assertEqual(network.call_args.args[0], 'http://127.0.0.1:2455/api/accounts')
        self.assertNotIn('NEVER-COPY-THIS', json.dumps(export))
        self.assertEqual(export['usage']['codex']['limits'][0]['window_minutes'], 10080)
        self.checkin(export)
        with accounts.Hub(self.hub_paths) as hub:
            doc = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')
        codex = next(a for a in doc['accounts'] if a['engine'] == 'codex')
        self.assertEqual(codex['limits'][0]['window_minutes'], 10080)
        self.assertEqual(codex['limits'][0]['switch_at'], 100.0)
        self.assertEqual(codex['resets'], [{'type':'codex','count':2,'expires_at':1796000000,'as_of':self.now}])
        self.state['config']['codex_lb_api'] = 'off'
        with mock.patch.object(accounts.urllib.request, 'urlopen') as network:
            self.assertNotIn('reset_credits', self.collect()['usage']['codex'])
            network.assert_not_called()
        self.state['config']['codex_lb_api'] = 'http://example.com/api/accounts'
        with mock.patch.object(accounts.urllib.request, 'urlopen') as network:
            self.assertNotIn('reset_credits', self.collect()['usage']['codex'])
            network.assert_not_called()

    def test_shared_codex_pools_merge_account_but_preserve_host_token_history(self):
        def export(host, account_id, email, status, weekly_at, weekly_percent, session_at, credits):
            return {'version':1, 'host':host, 'active':None, 'at':self.now, 'accounts':{}, 'events':[],
                'usage':{'codex':{
                    'accounts':[{'id':account_id, 'email':email, 'alias':host, 'status':status, 'plan_type':'plus'},
                                {'id':'anonymous', 'email':None, 'alias':'unknown', 'status':'paused'}],
                    'limits':[
                        {'account_id':account_id, 'window':'primary', 'used_percent':weekly_percent,
                         'reset_at':self.now+86400, 'recorded_at':weekly_at, 'window_minutes':10080},
                        {'account_id':account_id, 'window':'secondary', 'used_percent':40,
                         'reset_at':self.now+3600, 'recorded_at':session_at, 'window_minutes':300}],
                    'reset_credits':[{'accountId':account_id, 'availableResetCredits':credits,
                                      'resetCreditNearestExpiresAt':self.now+86400}],
                    'rollups':[{'bucket_epoch':self.hour, 'account_id':account_id, 'model':'o3',
                                'input':100, 'cache_read':20, 'output':4, 'requests':1}]}}}
        manager = export('cm-manager', 'manager-id', 'Bender2@Example.com', 'active',
                         self.now-120, 30, self.now-10, 2)
        sessions = export('cm-sessions', 'sessions-id', 'bender2@example.com', 'paused',
                          self.now-20, 60, self.now-90, 1)
        with mock.patch.object(accounts.time, 'time', return_value=self.now-5):
            self.checkin(manager)
        self.checkin(sessions)
        with accounts.Hub(self.hub_paths) as hub:
            doc = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')
        codex = [a for a in doc['accounts'] if a['engine'] == 'codex']
        self.assertEqual(len(codex), 3)  # shared login plus two distinct anonymous accounts
        shared = next(a for a in codex if a['email'])
        self.assertEqual(shared['email'], 'bender2@example.com')
        self.assertEqual(shared['pool_host'], 'cm-manager')  # freshest reading, not report
        self.assertEqual(shared['pool_hosts'], ['cm-manager', 'cm-sessions'])
        self.assertEqual(shared['pool_status'], {'cm-manager':'active', 'cm-sessions':'paused'})
        self.assertEqual(shared['status'], 'active')
        limits = {l['kind']: l for l in shared['limits']}
        self.assertEqual((limits['primary']['percent'], limits['primary']['read_at']), (60, self.now-20))
        self.assertEqual(limits['secondary']['read_at'], self.now-10)
        self.assertEqual(shared['resets'][0]['count'], 1)  # newest report, not sum
        self.assertEqual(shared['resets'][0]['as_of'], self.now)
        outlook = next(o for o in doc['outlook'] if o['engine'] == 'codex')
        self.assertEqual((outlook['accounts'], outlook['accounts_with_room']), (3, 1))
        self.assertAlmostEqual(outlook['room_weeks'], .4)
        self.assertEqual(len(outlook['refills']), 1)
        self.assertEqual({r['host'] for r in doc['tokens']['series']}, {'cm-manager', 'cm-sessions'})
        self.assertEqual([r['input'] for r in doc['tokens']['series']], [80, 80])
        totals = [r for r in doc['tokens']['totals'] if r['window'] == 'all' and r['host'] is None
                  and r['email'] is None and r['engine'] == 'codex']
        self.assertEqual(totals[0]['input'], 160)

    def test_shared_codex_missing_readings_and_newest_unknown_credit(self):
        def check(host, status, at, credit):
            codex = {'accounts':[{'id':host, 'email':'Mixed@Example.com', 'status':status}], 'limits':[]}
            if credit:
                codex['reset_credits'] = [{'accountId':host, 'availableResetCredits':1}]
            export = {'version':1, 'host':host, 'active':None, 'accounts':{}, 'events':[],
                      'usage':{'codex':codex}}
            with mock.patch.object(accounts.time, 'time', return_value=at):
                self.checkin(export)
        check('cm-manager', 'paused', self.now-10, True)
        check('cm-sessions', 'disabled', self.now, False)
        with accounts.Hub(self.hub_paths) as hub:
            account = next(a for a in accounts.usage_snapshot(hub, self.now, 0, 'hour')['accounts']
                           if a['engine'] == 'codex')
        self.assertEqual(account['pool_host'], 'cm-sessions')
        self.assertEqual(account['status'], 'disabled')
        self.assertEqual(account['pool_status'], {'cm-manager':'paused', 'cm-sessions':'disabled'})
        self.assertIsNone(account['resets'])
        self.assertEqual(account['limits'], [])

    def test_claude_thresholds_windows_and_cached_lent_resets(self):
        self.export['accounts']['alice']['reading']['limits'].append(
            {'kind':'weekly_all','scope':None,'percent':75.0,'resets_at':self.now+86400})
        self.checkin(self.export)
        with accounts.Hub(self.hub_paths) as hub:
            hub.desired['policy']['thresholds'] = {'session':98, 'weekly':98}
            hub.desired['policy']['account_thresholds'] = {'alice@example.com':94}
            hub.save()
            accounts.atomic_write(hub.dir / 'reset-grants.json', {'alice': {
                'email':'alice@example.com', 'resets':[{'type':'claude_full','count':1,
                'expires_at':self.now+86400, 'as_of':self.now-30, 'usable_now':True}]}})
        with accounts.Hub(self.hub_paths) as hub:
            account = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')['accounts'][0]
        self.assertEqual([(x['kind'],x['window_minutes'],x['switch_at']) for x in account['limits']],
                         [('five_hour',300,98.0), ('weekly_all',10080,94.0)])
        self.assertEqual(account['resets'][0]['type'], 'claude_full')
        self.assertEqual(account['resets'][0]['as_of'], self.now-30)

    def test_weekly_projection_and_outlook_count_refills_before_dry(self):
        reset = self.now + 3 * 3600
        sample = [{'engine':'claude','email':'alice@example.com','active_on':['cm-sessions'],
                   'room':True,'status':None,'limits':[{'kind':'weekly_all','window_minutes':10080,
                       'percent':90.0,'switch_at':98.0,'resets_at':reset}]}]
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            db.executemany('INSERT INTO limit_readings VALUES(?,?,?,?,?,?,?)', [
                ('claude','alice@example.com','weekly_all',84.0,reset,self.now-3*3600,'cm-sessions'),
                ('claude','alice@example.com','weekly_all',90.0,reset,self.now,'cm-sessions'),
                ('claude','alice@example.com','weekly_all',1.0,reset-7*86400,self.now-4*3600,'cm-sessions')])
            db.commit()
            outlook = accounts.usage_enrich(sample, db, self.now)
            db.close()
        self.assertEqual(sample[0]['projection'], {'kind':'weekly_all','rate_per_hour':2.0,
            'basis_hours':3.0,'at_switch':None,'at_reset_percent':96.0})
        claude = outlook[0]
        self.assertAlmostEqual(claude['room_weeks'], .08)
        self.assertAlmostEqual(claude['burn_per_hour'], .02)
        self.assertEqual(claude['refills'], [{'at':reset,'email':'alice@example.com','frees':.9}])
        self.assertEqual(claude['dry_at'], self.now+49*3600)
        self.assertEqual(outlook[1]['engine'], 'codex')

    def test_projection_requires_two_current_window_readings_and_30_minutes(self):
        reset = self.now + 86400
        sample = [{'engine':'codex','email':'codex@example.com','active_on':[], 'status':'active',
                   'room':None,'limits':[{'kind':'primary','window_minutes':10080,'percent':50.0,
                                          'switch_at':100.0,'resets_at':reset}]}]
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            db.executemany('INSERT INTO limit_readings VALUES(?,?,?,?,?,?,?)', [
                ('codex','codex@example.com','primary',49.0,reset,self.now-1000,'host'),
                ('codex','codex@example.com','primary',50.0,reset,self.now,'host'),
                ('codex','codex@example.com','primary',1.0,reset-7*86400,self.now-4000,'host')])
            db.commit()
            outlook = accounts.usage_enrich(sample, db, self.now)
            first_projection = sample[0]['projection']
            db.execute('INSERT INTO limit_readings VALUES(?,?,?,?,?,?,?)',
                       ('codex','codex@example.com','primary',48.0,reset,self.now-3600,'host'))
            db.commit()
            active_outlook = accounts.usage_enrich(sample, db, self.now)
            db.close()
        self.assertIsNone(first_projection)
        self.assertEqual(outlook[1]['accounts_with_room'], 1)
        self.assertEqual(outlook[1]['burn_per_hour'], 0)
        self.assertIsNone(outlook[1]['dry_at'])
        self.assertEqual(sample[0]['projection']['rate_per_hour'], 2.0)
        self.assertEqual(sample[0]['projection']['at_reset_percent'], 98.0)
        self.assertAlmostEqual(active_outlook[1]['burn_per_hour'], .02)

    def test_projection_reports_switch_time_when_it_precedes_reset(self):
        reset = self.now + 10 * 3600
        sample = [{'engine':'claude','email':'alice@example.com','active_on':['host'], 'room':True,
                   'limits':[{'kind':'weekly_all','window_minutes':10080,'percent':90.0,
                              'switch_at':98.0,'resets_at':reset}]}]
        with accounts.Hub(self.hub_paths) as hub:
            db = accounts.usage_hub_db(hub)
            db.executemany('INSERT INTO limit_readings VALUES(?,?,?,?,?,?,?)', [
                ('claude','alice@example.com','weekly_all',84.0,reset,self.now-3*3600,'host'),
                ('claude','alice@example.com','weekly_all',90.0,reset,self.now,'host')])
            db.commit()
            accounts.usage_enrich(sample, db, self.now)
            db.close()
        self.assertEqual(sample[0]['projection']['at_switch'], self.now + 4 * 3600)
        self.assertEqual(sample[0]['projection']['at_reset_percent'], 100.0)

    def test_binding_projection_respects_disabled_scoped_switching(self):
        reset = self.now + 86400
        self.export['accounts']['alice']['reading']['limits'].extend([
            {'kind':'weekly_all', 'scope':None, 'percent':70.0, 'resets_at':reset},
            {'kind':'weekly_scoped', 'scope':'Fable', 'percent':95.0, 'resets_at':reset}])
        self.checkin(self.export)
        with accounts.Hub(self.hub_paths) as hub:
            hub.desired['policy']['switch_on_scoped'] = False
            hub.save()
            db = accounts.usage_hub_db(hub)
            accounts.usage_add_readings(db, 'claude', 'alice@example.com', [
                ('weekly_all', 60.0, reset, self.now-3600),
                ('weekly_fable', 80.0, reset, self.now-3600)], 'cm-sessions')
            db.commit()
            db.close()
            doc = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')
        alice = next(a for a in doc['accounts'] if a['email'] == 'alice@example.com')
        self.assertEqual(alice['projection']['kind'], 'weekly_all')
        self.assertNotIn('_switch_on_scoped', alice)

    def test_reset_sweep_is_cached_throttled_and_never_persists_tokens(self):
        record = {'claudeAiOauth': login('sweep'), 'oauthAccount': profile('alice')}
        token = record['claudeAiOauth']['accessToken']
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record)
        payload = {'cedar_ember': {'grants': [
            {'id':'launch-2610-fable', 'type':'full', 'resets_left':2, 'resets_total':2,
             'ends_at':self.now+86400, 'usable_now':False, 'gives_back_weekly':True},
            {'id':'launch-2610-fable-6mo', 'type':'full', 'resets_left':1, 'resets_total':1,
             'ends_at':self.now+2*86400, 'usable_now':True, 'gives_back_weekly':False},
            {'id':'full-reset-2611', 'type':'weekly', 'resets_left':1, 'resets_total':1,
             'ends_at':self.now+3*86400, 'usable_now':False, 'gives_back_weekly':False},
            {'id':'full-reset-empty', 'type':'weekly', 'resets_left':0, 'resets_total':1,
             'ends_at':self.now+100, 'usable_now':True},
            {'id':'SECRET-GRANT-ID', 'type':'full-reset-weekly', 'resets_left':5, 'usable_now':True}]}}
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps(payload).encode()
        with mock.patch.object(accounts, '_reset_cli_ua', None), \
             mock.patch.object(accounts.subprocess, 'run', return_value=mock.Mock(stdout='2.3.456 (Claude Code)')) as version, \
             mock.patch.object(accounts.urllib.request, 'urlopen', return_value=response) as network:
            self.assertEqual(accounts.refresh_reset_grants(self.hub_paths), 1)
            req = network.call_args.args[0]
            self.assertEqual(req.full_url, accounts.RESET_URL)
            self.assertEqual(req.get_header('User-agent'), 'claude-cli/2.3.456 (external, cli)')
            self.assertEqual(network.call_args.kwargs['timeout'], 5.0)
            self.assertEqual(accounts.refresh_reset_grants(self.hub_paths), 0)
            self.assertEqual(network.call_count, 1)
            self.assertEqual(accounts.reset_cli_user_agent(), 'claude-cli/2.3.456 (external, cli)')
            version.assert_called_once_with(['claude', '--version'], capture_output=True, text=True, timeout=mock.ANY)
        with accounts.Hub(self.hub_paths, read_only=True) as hub:
            cache = accounts.load_json(hub.dir / 'reset-grants.json')
        text = json.dumps(cache)
        self.assertNotIn(token, text)
        self.assertNotIn('SECRET-GRANT-ID', text)
        self.assertNotIn('launch-2610-fable', text)
        self.assertNotIn('full-reset-2611', text)
        entry = cache['alice-uuid-0000']
        self.assertEqual(entry['resets'], [
            {'type':'claude_fable', 'count':3, 'usable_now':True, 'expires_at':self.now+86400, 'as_of':mock.ANY},
            {'type':'claude_full', 'count':1, 'usable_now':False, 'expires_at':self.now+3*86400, 'as_of':mock.ANY}])
        with mock.patch.object(accounts, '_reset_cli_ua', 'claude-cli/2.1.326 (external, cli)'), \
             mock.patch.object(accounts.urllib.request, 'urlopen',
                               side_effect=accounts.urllib.error.URLError('secret should not be logged')):
            self.assertEqual(accounts.refresh_reset_grants(self.hub_paths, force=True), 1)
        out = io.StringIO()
        self.assertEqual(accounts.main(['hub','resets','--json'], paths=self.hub_paths, out=out), 0)
        self.assertNotIn(token, out.getvalue())
        self.assertNotIn('secret should not be logged', out.getvalue())
        shown = json.loads(out.getvalue())['accounts'][0]
        self.assertEqual(shown['error'], 'URLError')
        self.assertEqual(shown['resets'][0]['count'], 3)  # retain last good value
        with mock.patch.object(accounts, '_reset_cli_ua', 'claude-cli/2.1.326 (external, cli)'), \
             mock.patch.object(accounts.urllib.request, 'urlopen', return_value=response) as network:
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub','resets','--refresh','--json'], paths=self.hub_paths, out=out), 0)
            reset_calls = [c for c in network.call_args_list
                           if getattr(c.args[0], 'full_url', '').startswith(accounts.RESET_URL)]
            self.assertEqual(len(reset_calls), 1)  # explicit refresh bypasses the six-hour sweep interval
        self.assertIsNone(json.loads(out.getvalue())['accounts'][0]['error'])

    def test_reset_sweep_refreshes_host_owned_and_lend_copy_logins(self):
        records = []
        for name, location in (("owned", "host"), ("copy", "copy")):
            record = {'claudeAiOauth': login(name), 'oauthAccount': profile(name)}
            if location == "host":
                accounts.init_store(self.hub_paths)
                accounts.save_account(self.hub_paths, record)
            else:
                with accounts.Hub(self.hub_paths) as hub:
                    hub.copy_path(record['oauthAccount']['accountUuid']).parent.mkdir(parents=True, exist_ok=True)
                    accounts.atomic_write(hub.copy_path(record['oauthAccount']['accountUuid']), record)
                    copies = hub.copies()
                    copies[record['oauthAccount']['accountUuid']] = {'borrower': None}
                    hub.save_copies(copies)
            records.append(record)
        response = mock.MagicMock()
        response.__enter__.return_value.read.return_value = json.dumps(
            {'cedar_ember': {'grants': []}}).encode()
        with mock.patch.object(accounts, '_reset_cli_ua', 'claude-cli/test'), \
             mock.patch.object(accounts.urllib.request, 'urlopen', return_value=response) as network:
            self.assertEqual(accounts.refresh_reset_grants(self.hub_paths, force=True), 2)
        self.assertEqual(network.call_count, 2)
        for record in records:
            request = next(call.args[0] for call in network.call_args_list
                           if call.args[0].get_header('Authorization') ==
                           'Bearer ' + record['claudeAiOauth']['accessToken'])
            self.assertEqual(request.full_url, accounts.RESET_URL)
        cache = accounts.load_json(self.hub_paths.store / 'hub' / 'reset-grants.json')
        text = json.dumps(cache)
        for record in records:
            self.assertNotIn(record['claudeAiOauth']['accessToken'], text)

    def test_usage_snapshot_marks_old_reset_counts_unknown(self):
        self.checkin(self.export)
        with accounts.Hub(self.hub_paths) as hub:
            accounts.atomic_write(hub.dir / 'reset-grants.json', {'alice': {
                'email': 'alice@example.com', 'resets': [{'type': 'claude_full', 'count': 2,
                'expires_at': self.now + 86400, 'as_of': self.now - 7 * 3600, 'usable_now': True}],
                'as_of': self.now - 7 * 3600, 'attempted_at': self.now - 7 * 3600}})
            account = accounts.usage_snapshot(hub, self.now, self.hour, 'hour')['accounts'][0]
        self.assertIsNone(account['resets'])

    def test_usage_open_starts_one_bounded_refresh_for_stale_counts(self):
        self.checkin(self.export)
        record = {'claudeAiOauth': login('alice'), 'oauthAccount': profile('alice')}
        record['oauthAccount']['accountUuid'] = 'alice'
        accounts.init_store(self.hub_paths)
        accounts.save_account(self.hub_paths, record)
        with accounts.Hub(self.hub_paths) as hub:
            accounts.atomic_write(hub.dir / 'reset-grants.json', {'alice': {
                'email': 'alice@example.com', 'resets': [{'type': 'claude_full', 'count': 1,
                'expires_at': self.now + 86400, 'as_of': self.now - 11 * 60}],
                'as_of': self.now - 11 * 60, 'attempted_at': self.now - 11 * 60}})
        with mock.patch.object(accounts.subprocess, 'Popen') as spawn, \
             mock.patch.object(accounts, 'launch_reset_sweep', side_effect=_original_launch_reset_sweep) as launch:
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub', 'usage', '--json'], paths=self.hub_paths, out=out), 0)
            self.assertIn('accounts', json.loads(out.getvalue()))
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub', 'usage', '--json'], paths=self.hub_paths, out=out), 0)
        self.assertEqual(spawn.call_count, 1)
        self.assertEqual(launch.call_count, 2)

    def test_reset_cli_user_agent_falls_back_and_caches(self):
        for result in (FileNotFoundError(), accounts.subprocess.TimeoutExpired(['claude'], 2),
                       mock.Mock(stdout=''), mock.Mock(stdout='invalid')):
            with self.subTest(result=result), mock.patch.object(accounts, '_reset_cli_ua', None):
                kwargs = {'side_effect': result} if isinstance(result, Exception) else {'return_value': result}
                with mock.patch.object(accounts.subprocess, 'run', **kwargs) as run:
                    self.assertEqual(accounts.reset_cli_user_agent(), 'claude-cli/2.1.326 (external, cli)')
                    self.assertEqual(accounts.reset_cli_user_agent(), 'claude-cli/2.1.326 (external, cli)')
                    run.assert_called_once()

    def test_reset_grants_classification_and_zero_count(self):
        grants = {'cedar_ember': {'grants': [
            {'id':'full-reset-but-fable', 'type':'weekly', 'resets_left':2, 'usable_now':False, 'ends_at':200},
            {'id':'other', 'type':'full', 'gives_back_weekly':True, 'resets_left':1, 'usable_now':True, 'ends_at':100},
            {'id':'full-reset-2611', 'type':'weekly', 'resets_left':0, 'usable_now':True, 'ends_at':50},
            {'id':'launch-fable-empty', 'type':'full', 'resets_left':0, 'usable_now':True, 'ends_at':10}]}}
        self.assertEqual(accounts.reset_grants_parse(grants, 42), [
            {'type':'claude_fable', 'count':3, 'usable_now':True, 'expires_at':100, 'as_of':42},
            {'type':'claude_full', 'count':0, 'usable_now':False, 'expires_at':None, 'as_of':42}])

    def test_reset_sweep_skips_expired_tokens(self):
        record = {'claudeAiOauth': login('expired'), 'oauthAccount': profile('alice')}
        record['claudeAiOauth']['expiresAt'] = (self.now-1)*1000
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record)
        with mock.patch.object(accounts.urllib.request, 'urlopen') as network:
            self.assertEqual(accounts.refresh_reset_grants(self.hub_paths, force=True), 0)
            network.assert_not_called()

    def test_reset_sweep_does_not_wait_indefinitely_for_hub_lock(self):
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put({'claudeAiOauth': login('locked'), 'oauthAccount': profile('alice')})
            with mock.patch.object(accounts.urllib.request, 'urlopen') as network:
                self.assertEqual(accounts.refresh_reset_grants(self.hub_paths), 0)
                network.assert_not_called()

    def test_checkin_schedules_sweep_only_after_unlock_and_swallows_failure(self):
        export = json.loads(json.dumps(self.export))
        called = []

        def schedule(paths):
            with (paths.store / 'hub' / 'lock').open('r+') as lock:
                accounts.fcntl.flock(lock, accounts.fcntl.LOCK_EX | accounts.fcntl.LOCK_NB)
                called.append(True)
            raise RuntimeError('worker launch failure')

        with mock.patch.object(sys, 'stdin', io.StringIO(json.dumps(export))), \
             mock.patch.object(accounts, 'launch_reset_sweep', side_effect=schedule):
            out = io.StringIO()
            self.assertEqual(accounts.main(['hub','checkin','cm-sessions'], paths=self.hub_paths, out=out), 0)
        self.assertEqual(called, [True])
        self.assertEqual(json.loads(out.getvalue())['version'], accounts.HUB_VERSION)

    def test_reset_worker_is_detached_and_contains_no_credentials_in_argv(self):
        record = {'claudeAiOauth': login('background'), 'oauthAccount': profile('alice')}
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record)
        with mock.patch.object(accounts.subprocess, 'Popen') as spawn:
            _original_launch_reset_sweep(self.hub_paths)
        argv = spawn.call_args.args[0]
        self.assertEqual(argv[-4:], ['hub','resets','--refresh','--due-only'])
        self.assertNotIn(record['claudeAiOauth']['accessToken'], ' '.join(argv))
        self.assertTrue(spawn.call_args.kwargs['start_new_session'])
        self.assertEqual(spawn.call_args.kwargs['stderr'], accounts.subprocess.DEVNULL)

    def test_billing_probe_classifies_blocked_ok_and_unknown_without_token(self):
        record = {'claudeAiOauth': login('billing'), 'oauthAccount': profile('billing')}
        token = record['claudeAiOauth']['accessToken']
        ok_response = mock.MagicMock(status=200)
        blocked = accounts.urllib.error.HTTPError(accounts.BILLING_URL, 403, 'forbidden', {},
            io.BytesIO(json.dumps({'error': {'type':'permission_error',
                'message':'OAuth authentication is currently not allowed for this organization.'}}).encode()))
        unknown = accounts.urllib.error.HTTPError(accounts.BILLING_URL, 429, 'busy', {},
            io.BytesIO(b'{"error":{"type":"rate_limit_error","message":"try later"}}'))
        with mock.patch.object(accounts, 'reset_cli_user_agent', return_value='claude-cli/test'), \
             mock.patch.object(accounts.urllib.request, 'urlopen', side_effect=[ok_response, blocked, unknown]) as network:
            self.assertEqual(accounts.billing_probe(record, self.now)['status'], 'ok')
            self.assertEqual(accounts.billing_probe(record, self.now)['status'], 'blocked')
            self.assertEqual(accounts.billing_probe(record, self.now)['status'], 'unknown')
        request = network.call_args_list[0].args[0]
        self.assertEqual(request.get_header('Anthropic-beta'), 'oauth-2025-04-20,claude-code-20250219')
        self.assertEqual(json.loads(request.data)['messages'][0]['content'], 'ok')
        self.assertNotIn(token, json.dumps([accounts.billing_probe.__name__]))

    def test_billing_cache_clears_and_notifies_only_once_per_day(self):
        record = {'claudeAiOauth': login('billing'), 'oauthAccount': profile('billing')}
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record)
        blocked = {'status':'blocked', 'detail':'permission_error: payment past due'}
        with mock.patch.object(accounts, 'billing_probe', return_value=blocked), \
             mock.patch.object(accounts, 'notify', return_value=True) as notify:
            accounts.billing_refresh(self.hub_paths)
            self.assertEqual(notify.call_count, 1)
            accounts.atomic_write(self.hub_paths.store / 'hub' / 'billing.json',
                                  {'billing-uuid-0000': {'status':'blocked', 'checked_at':self.now-3600,
                                   'detail':'old', 'since':self.now-3600, 'notified_at':self.now}})
            accounts.billing_refresh(self.hub_paths)
            self.assertEqual(notify.call_count, 1)
        with mock.patch.object(accounts, 'billing_probe', return_value={'status':'ok', 'detail':'200 OK'}):
            accounts.atomic_write(self.hub_paths.store / 'hub' / 'billing.json',
                                  {'billing-uuid-0000': {'status':'blocked', 'checked_at':self.now-3600,
                                   'detail':'old', 'since':self.now-3600, 'notified_at':self.now}})
            accounts.billing_refresh(self.hub_paths)
        cache = json.loads((self.hub_paths.store / 'hub' / 'billing.json').read_text())
        self.assertEqual(cache['billing-uuid-0000']['status'], 'ok')
        self.assertIsNone(cache['billing-uuid-0000']['since'])
        self.assertTrue(any(e['kind'] == 'billing' and 'cleared' in e['text']
                            for e in accounts.Hub(self.hub_paths, read_only=True).events()))

    def test_blocked_candidates_and_suspect_switch_require_billing_ok(self):
        record = {'claudeAiOauth': login('target'), 'oauthAccount': profile('target')}
        export = {'version':1, 'host':'cm-sessions', 'active':'active-uuid-0000',
                  'last_switch_at':self.now-1800, 'auto_switches_24h':0,
                  'poll':{'at':self.now-100, 'ok':False, 'reason':'HTTP 429 rate limited'},
                  'accounts':{'active-uuid-0000': {'email':'active@example.com',
                      'reading':{'at':self.now-1400, 'limits':[]}, 'login':'ok'}}, 'events':[]}
        with accounts.Hub(self.hub_paths) as hub:
            hub.pool_put(record)
            hub.desired['policy'].update(pool=True, auto_allow_unread=True)
            hub.desired['hosts']['cm-sessions'] = {'mode':'auto'}
            accounts.atomic_write(hub.dir / 'billing.json',
                                  {'target-uuid-0000': {'status':'blocked', 'checked_at':self.now,
                                   'detail':'past due', 'since':self.now}})
            self.assertEqual(accounts.pool_candidates(hub, 'cm-sessions', {}, self.now), [])
            with mock.patch.object(accounts, 'POOL_DWELL_SECONDS', 3600):
                result = accounts.pool_lend(hub, 'cm-sessions', export, {}, self.now)
            self.assertIsNone(result)
            accounts.atomic_write(hub.dir / 'billing.json',
                                  {'target-uuid-0000': {'status':'ok', 'checked_at':self.now-60,
                                   'detail':'200 OK', 'since':None}})
            result = accounts.pool_lend(hub, 'cm-sessions', export, {}, self.now)
            self.assertIsNotNone(result)
            self.assertTrue(result['switch'])
            self.assertIn('suspected past due', result['reason'])
            export['auto_switches_24h'] = accounts.POOL_MAX_SWITCHES_PER_DAY
            self.assertIsNone(accounts.pool_lend(hub, 'cm-sessions', export, {}, self.now))

    def test_billing_suspect_needs_a_long_gap_after_an_old_switch(self):
        def export(switch_age, reading_age):
            return {'active': 'active-uuid-0000',
                    'last_switch_at': self.now - switch_age,
                    'poll': {'at': self.now - 60, 'ok': False,
                             'reason': 'HTTP 429 rate limited'},
                    'accounts': {'active-uuid-0000': {
                        'reading': {'at': self.now - reading_age, 'limits': []}}}}

        # A fresh switch keeps the existing 20-minute guard.
        self.assertTrue(accounts.billing_host_suspect(
            export(30 * 60, 21 * 60), self.now)[0])
        # Long after a switch, one 429 and a 30-minute-old reading are not
        # enough to imply the host is stuck in the backoff loop.
        self.assertFalse(accounts.billing_host_suspect(
            export(3 * 3600, 30 * 60), self.now)[0])
        self.assertTrue(accounts.billing_host_suspect(
            export(3 * 3600, 46 * 60), self.now)[0])

    def test_billing_suspect_ignores_429s_on_an_account_at_its_limit(self):
        def export(percent, resets_in):
            return {'active': 'active-uuid-0000',
                    'last_switch_at': self.now - 3 * 3600,
                    'poll': {'at': self.now - 60, 'ok': False,
                             'reason': 'HTTP 429 rate limited'},
                    'accounts': {'active-uuid-0000': {
                        'reading': {'at': self.now - 50 * 60, 'limits': [
                            {'kind': 'session', 'percent': percent,
                             'resets_at': self.now + resets_in}]}}}}

        # At its 5h limit the usage endpoint answers 429 too: not billing.
        self.assertFalse(accounts.billing_host_suspect(export(99, 3600), self.now)[0])
        # Once that limit has reset, a 429 streak is suspicious again.
        self.assertTrue(accounts.billing_host_suspect(export(99, -60), self.now)[0])
        # Below the limit, the existing gap rule still applies.
        self.assertTrue(accounts.billing_host_suspect(export(40, 3600), self.now)[0])


class LoginExpiryAndStallTests(HubHarness):
    """12-11: a wave of logins ran out; cm-manager lost its own and its poll
    stopped reading the pool; cm-sessions, in manual mode, stalled while the
    stall alert said the pool was empty."""

    def setUp(self):
        super().setUp()
        self.assertEqual(self.hub("policy", "pool", "on")[0], 0)
        self.hub("policy", "notify_command", str(self.notifier))
        self.age_last_switch(31 * 60)

    def pool_record(self, name):
        with accounts.Hub(self.hub_paths) as h:
            return h.pool()[f"{name}-uuid-0000"]

    def set_login_end(self, name, seconds):
        with accounts.Hub(self.hub_paths) as h:
            rec = h.pool()[f"{name}-uuid-0000"]
            rec["claudeAiOauth"]["refreshTokenExpiresAt"] = int((time.time() + seconds) * 1000)
            h.pool_put(rec)

    def test_a_fresher_returned_login_replaces_a_pool_login_about_to_run_out(self):
        self.poll()
        self.poll()  # bob and carol in the pool
        self.set_login_end("bob", 20 * 86400)
        fresh = {**self.pool_record("bob"), "claudeAiOauth": login("bob-fresh")}
        self.tokens.update({fresh["claudeAiOauth"]["accessToken"], fresh["claudeAiOauth"]["refreshToken"]})
        export = host_export("cm-sessions", active="dave")
        with accounts.Hub(self.hub_paths) as h:  # 20 days left: the host keeps its own login
            self.assertEqual(accounts.pool_take_returns(h, "cm-sessions", export, {"bob-uuid-0000": fresh}, []), [])
        self.set_login_end("bob", 3 * 86400)
        with accounts.Hub(self.hub_paths) as h:  # 3 days left: the 30-day login takes its place
            self.assertEqual(accounts.pool_take_returns(h, "cm-sessions", export, {"bob-uuid-0000": fresh}, []),
                             ["bob-uuid-0000"])
        self.assertEqual(self.pool_record("bob")["claudeAiOauth"]["refreshToken"], "sk-ant-ort-REFRESH-bob-fresh")
        short = {**fresh, "claudeAiOauth": login("bob-short", refresh_expires_in=2 * 86400)}
        self.tokens.update({short["claudeAiOauth"]["accessToken"], short["claudeAiOauth"]["refreshToken"]})
        self.set_login_end("bob", 3 * 86400 - 3600)
        with accounts.Hub(self.hub_paths) as h:  # not a day longer: no change
            self.assertEqual(accounts.pool_take_returns(h, "cm-sessions", export, {"bob-uuid-0000": short}, []), [])

    def test_the_hub_host_reads_the_pool_without_a_login_of_its_own(self):
        self.poll()
        self.poll()
        self.hub_paths.claude_dir.mkdir(parents=True, exist_ok=True)
        self.hub_paths.claude_json.write_text("{}")
        accounts.atomic_write(self.hub_paths.state, {"config": {"hub": "local", "host_name": "cm-manager"}})
        self.assertEqual(sorted(self.hub_paths.accounts.glob("*.json")), [])
        calls = []
        with mock.patch.object(accounts, "read_pool_usage", side_effect=lambda *a: calls.append("read")), \
                mock.patch.object(accounts, "hub_check_login_expiry", side_effect=lambda *a: calls.append("expiry")):
            out = io.StringIO()
            with contextlib.redirect_stderr(io.StringIO()):
                accounts.main(["poll", "--notify-command", str(self.notifier)], paths=self.hub_paths, out=out)
        self.assertIn("no saved accounts", out.getvalue())
        self.assertEqual(calls, ["read", "expiry"])

    def test_the_pool_reader_reads_an_account_whose_limit_reset_first(self):
        self.poll()
        self.poll()
        now = time.time()
        cache = {"bob-uuid-0000": {"at": int(now) - 600, "host": "pool",  # read 10 min ago, reset since
                                   "limits": accounts.parse_limits(usage(("weekly_all", None, 99, -60, True)))},
                 "carol-uuid-0000": {"at": int(now) - 3600, "host": "pool",  # due by the interval
                                     "limits": accounts.parse_limits(usage(("weekly_all", None, 20, 86400, True)))}}
        accounts.atomic_write(self.hub_paths.store / "hub" / "readings.json", cache)
        self.usage["sk-ant-oat-ACCESS-bob"] = usage(("weekly_all", None, 1, 7 * 86400, True))
        self.usage["sk-ant-oat-ACCESS-carol"] = usage(("weekly_all", None, 21, 86400, True))
        out = io.StringIO()
        with mock.patch.object(accounts, "POOL_READS_PER_RUN", 1):
            accounts.read_pool_usage(self.hub_paths, out)
        self.assertIn("pool usage bob@example.com: week 1%", out.getvalue())
        self.assertNotIn("pool usage carol", out.getvalue())

    def stalling_host(self, mode, account_cap=None):
        self.hub("policy", "thresholds.weekly", "98")
        self.hub("policy", "thresholds.session", "98")
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.set_reading("carol", ("weekly_all", None, 97, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        if account_cap:
            self.hub("policy", "account_thresholds.dave@example.com", str(account_cap))

        def checkin(pct, age):
            export = host_export("cm-sessions", active="dave",
                                 dave=(age, ("weekly_all", None, pct, 3 * 86400, True)))
            export["last_switch_at"] = 0
            self.other_host(export)

        checkin(60, 1800)
        self.assertEqual(self.hub("assign", "cm-sessions", "dave@example.com", f"--{mode}")[0], 0)
        checkin(80, 300)
        checkin(96, 0)
        return [a for a in self.alerts() if a.split("|", 1)[1].startswith("cm-sessions ")]

    def test_a_stall_alert_in_manual_mode_names_the_ready_pool_accounts(self):
        alerts = self.stalling_host("manual")
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertRegex(alerts[0], r"cm-sessions will stall: dave@example.com week 80% hits its limit at ~\d\d:\d\dZ")
        self.assertIn("cm-sessions is in manual mode, so the hub will not switch it", alerts[0])
        self.assertIn("Ready in the pool: bob@example.com (", alerts[0])
        self.assertIn("`cm-claude-accounts hub move cm-sessions ACCOUNT`", alerts[0])
        self.assertNotIn("Nothing in the pool", alerts[0])
        self.assertNotIn("carol@example.com (", alerts[0])  # 1% left: not worth a switch

    def test_a_reserve_cap_is_not_called_a_stall(self):
        alerts = self.stalling_host("manual", account_cap=94)
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertRegex(alerts[0], r"cm-sessions reaches a reserve cap: dave@example.com week 80% reaches "
                                    r"the 94% cap set for this account at ~\d\d:\d\dZ")
        self.assertIn("its sessions keep running, on into the reserve", alerts[0])
        self.assertNotIn("will stall", alerts[0])
        self.assertNotIn("hits its limit", alerts[0])

    def test_a_host_without_a_login_is_reported_once_after_ten_minutes(self):
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        self.other_host(host_export("cm-x"))
        self.other_host(host_export("cm-x"))
        self.assertEqual([a for a in self.alerts() if "cm-x" in a], [])
        path = self.hub_paths.store / "hub" / "no-login.json"
        seen = json.loads(path.read_text())
        seen["cm-x"]["since"] -= 11 * 60
        path.write_text(json.dumps(seen))
        self.other_host(host_export("cm-x"))
        self.other_host(host_export("cm-x"))
        alerts = [a for a in self.alerts() if "cm-x" in a]
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("cm-x has had no Claude login since", alerts[0])
        self.assertIn("It is in manual mode", alerts[0])
        self.assertIn("Ready in the pool: bob@example.com (week 10%)", alerts[0])
        self.other_host(host_export("cm-x", active="dave"))
        self.assertNotIn("cm-x", json.loads(path.read_text()))

    def test_one_daily_alert_lists_the_logins_to_renew_in_the_order_needed(self):
        self.set_reading("bob", ("weekly_all", None, 95, 6 * 86400, True), age=60)
        self.set_reading("carol", ("weekly_all", None, 10, 6 * 86400, True), age=60)
        self.poll()
        self.poll()
        self.set_login_end("bob", 2 * 86400)  # runs out first, but has no room until its reset
        self.set_login_end("carol", 5 * 86400)
        accounts.hub_check_login_expiry(self.hub_paths)
        accounts.hub_check_login_expiry(self.hub_paths)  # once a day
        alerts = [a for a in self.alerts() if "Claude logins to renew" in a]
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("Claude logins to renew (2, in the order they are needed", alerts[0])
        self.assertIn("`cm-claude-relogin`", alerts[0])
        self.assertLess(alerts[0].index("carol@example.com"), alerts[0].index("bob@example.com"))
        self.assertIn("(needed from ", alerts[0].split("bob@example.com", 1)[1])
        accounts.hub_check_login_expiry(self.hub_paths, now=time.time() + 86401)
        self.assertEqual(len([a for a in self.alerts() if "Claude logins to renew" in a]), 2)

    def expiring_host(self, mode, hours=6):
        self.set_reading("bob", ("weekly_all", None, 10, 5 * 86400, True), age=60)
        self.poll()
        self.poll()
        export = host_export("cm-sessions", active="dave", dave=(60, ("weekly_all", None, 20, 3 * 86400, True)))
        export["accounts"]["dave-uuid-0000"]["login_expires_at"] = time.time() + hours * 3600
        export["last_switch_at"] = 0
        self.other_host(export)
        self.assertEqual(self.hub("assign", "cm-sessions", "dave@example.com", f"--{mode}")[0], 0)
        return export

    def test_a_manual_host_hears_before_its_active_login_runs_out(self):
        self.expiring_host("manual")
        accounts.hub_check_login_expiry(self.hub_paths)
        accounts.hub_check_login_expiry(self.hub_paths)
        alerts = [a for a in self.alerts() if "whose login runs out" in a]
        self.assertEqual(len(alerts), 1, self.alerts())
        self.assertIn("cm-sessions is running on dave@example.com, whose login runs out at", alerts[0])
        self.assertIn("`cm-claude-accounts hub move cm-sessions ACCOUNT`", alerts[0])
        self.assertIn("`cm-claude-relogin dave@example.com`", alerts[0])

    def test_an_auto_host_moves_off_a_login_about_to_run_out(self):
        export = self.expiring_host("auto")
        with accounts.Hub(self.hub_paths) as h:
            lend = accounts.pool_lend(h, "cm-sessions", export, h.reports(), time.time())
        self.assertIsNotNone(lend)
        self.assertTrue(lend["switch"])
        self.assertEqual(lend["record"]["oauthAccount"]["accountUuid"], "bob-uuid-0000")
        self.assertIn("login runs out at", lend["reason"])
        export = self.expiring_host("auto", hours=48)
        with accounts.Hub(self.hub_paths) as h:
            self.assertIsNone(accounts.pool_lend(h, "cm-sessions", export, h.reports(), time.time()))


if __name__ == "__main__":
    unittest.main()
