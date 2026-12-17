"""CM-owned Codex app-server and the normal remote terminal frontend.

The local websocket relay shares the frontend's upstream connection: approval
requests keep their normal UI, and successful thread/start/resume/fork replies
identify the conversation the user actually selected. CM normally inserts named
tool outputs; after compaction it also restores recent chat in one user message.
"""

from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import math
import os
import re
import shutil
import signal
import socket
import struct
import sys
import tempfile
import time
import uuid
from contextlib import suppress
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from websockets.asyncio.client import unix_connect
from websockets.asyncio.server import unix_serve
from websockets.exceptions import ConnectionClosed

from mcp_server import control_client
from mcp_server.codex_capacity import CapacityFork
from mcp_server.codex_startup import UPDATE_OFF, dismiss_cached_update
from mcp_server.codex_state import CodexState, error_kind
from mcp_server.notifications import (
    NotSubmitted,
    Queue,
    atomic_write,
    consume_supervised,
    transcript_observed,
)


# Codex 0.165's remote client limits both a frame and a message to 128 MiB.
# Use the trusted app-server's response envelope to avoid decoding the catalog.
# The prefix and suffix searches are bounded independently of the reply size.
_CATALOG_LIMIT = 128 << 20
_CATALOG_FAST_PATH = 1 << 20
_RPC_OBJECT = rb'^\s*\{\s*(?:"jsonrpc"\s*:\s*"2\.0"\s*,\s*)?'
_RPC_ID = rb'"id"\s*:\s*("(?:[^"\\]|\\.)*"|-?[0-9]+)'
_CATALOG_RESULT = rb'"result"\s*:\s*\{\s*"(?:marketplaces|marketplaceLoadErrors|featuredPluginIds)"\s*:'
_ID_BEFORE_CATALOG = re.compile(_RPC_OBJECT + _RPC_ID + rb'\s*,\s*' + _CATALOG_RESULT)
_CATALOG_FIRST = re.compile(_RPC_OBJECT + _CATALOG_RESULT)
_ID_AFTER_CATALOG = re.compile(rb'\}\s*,\s*' + _RPC_ID + rb'\s*\}\s*$')


def _catalog_reply_id(raw):
    """Return a candidate ID. The request table must also identify plugin/list."""
    if len(raw) < _CATALOG_FAST_PATH:
        return None
    head = raw[:512]
    match = _ID_BEFORE_CATALOG.match(head)
    if not match and _CATALOG_FIRST.match(head):
        match = _ID_AFTER_CATALOG.search(raw[-512:])
    if not match:
        return None
    try:
        return json.loads(match[1])
    except ValueError:
        return None


def launch_permissions():
    """Optional operator-owned policy for CM starts/resumes on this host.

    Keeping this opt-in preserves intentionally restricted sessions on other
    installations. Codex still validates its managed requirements normally.
    """
    path = Path.home() / ".cm" / "codex-permissions.json"
    try:
        policy = json.loads(path.read_text())
    except FileNotFoundError:
        return None
    if policy == {"mode": "full-access-auto-review"}:
        approval_policy, reviewer = "on-request", "auto_review"
    elif policy == {"mode": "full-access-no-review"}:
        approval_policy, reviewer = "never", "user"
    else:
        raise ValueError(f"unsupported CM Codex permissions in {path}")
    return {
        "approvalPolicy": approval_policy,
        "approvalsReviewer": reviewer,
        "permissions": ":danger-full-access",
    }


# A frontend that lost its relay websocket retries a few times on its own,
# then gives up for good ("Reconnect failed — check the endpoint, then
# relaunch") while the app-server thread stays healthy. Observed 2026-09-15 on
# three of 63 live panes, one of them an orchestrator whose fires are pasted
# into that pane. CM relaunches the frontend against the same app-server after
# this many seconds without a terminal websocket, a bounded number of times.
# A fresh app-server answers `initialize` in well under a second when idle, but a
# burst of spawns (five continuous replacements in 70 s on 2026-09-17) pushed it past
# the old 10 s bound and the launcher exited 1 before any thread existed; the
# scheduler's supervisor then respawned, and each consumer respawn claimed and lost
# another queue batch. Only the first handshake gets the long bound; reconnect
# handshakes keep the short one so a dead backend is still detected quickly.
HANDSHAKE_TIMEOUT_SECS = 10
INITIALIZE_TIMEOUT_SECS = 60
FRONTEND_DETACH_GRACE_SECS = 45.0
FRONTEND_RESPAWN_LIMIT = 6


class _CompletedInputScan:
    """Bound work per poll without treating an unscanned receipt as safe.

    Input receipts are atomically renamed into day buckets. Directory identity
    and timestamps fence concurrent creation, replacement, and retention; any
    mutation restarts the cursor. Completed scans remain cached only while all
    those directory signatures still match.
    """

    BUDGET = 512
    MAX_BUCKETS = 512

    def __init__(self, path, failed_at):
        self.path = path
        self.failed_at = failed_at
        self.signatures = {path: self.signature(path)}
        self.dirs = os.scandir(path)
        self.files = None
        self.done = False
        self.blocked = False

    @staticmethod
    def signature(path):
        stat = path.stat()
        return stat.st_dev, stat.st_ino, stat.st_mtime_ns, stat.st_ctime_ns

    def unchanged(self):
        return all(self.signature(path) == sig for path, sig in self.signatures.items())

    def close(self):
        if self.files is not None:
            self.files.close()
            self.files = None
        if self.dirs is not None:
            self.dirs.close()
            self.dirs = None

    def poll(self):
        if not self.unchanged():
            raise OSError("input receipt directory changed")
        if self.blocked:
            return False
        if self.done:
            return True
        for _ in range(self.BUDGET):
            if self.files is not None:
                entry = next(self.files, None)
                if entry is None:
                    self.files.close()
                    self.files = None
                    continue
                if entry.name.endswith(".json") and entry.stat(follow_symlinks=False).st_mtime >= self.failed_at:
                    self.close()
                    self.blocked = True
                    return False
                continue
            entry = next(self.dirs, None)
            if entry is None:
                if not self.unchanged():
                    raise OSError("input receipt directory changed")
                self.close()
                self.done = True
                return True
            # A delivery allocated before the failure can complete later in
            # its original day bucket, so inspect every retained bucket.
            if not entry.name.isdecimal() or len(entry.name) > 20:
                continue
            if not entry.is_dir(follow_symlinks=False):
                raise OSError("invalid input receipt bucket")
            bucket = Path(entry.path)
            if len(self.signatures) >= self.MAX_BUCKETS:
                raise OSError("too many input receipt buckets")
            self.signatures[bucket] = self.signature(bucket)
            self.files = os.scandir(bucket)
        return False


class FrontendAttachment:
    """Relay-side bookkeeping of whether a terminal frontend is attached."""

    def __init__(self, clock=time.monotonic):
        self.clock = clock
        self.detached_since = clock()

    def attached(self):
        self.detached_since = None

    def detached(self):
        if self.detached_since is None:
            self.detached_since = self.clock()

    def detached_for(self):
        return (
            None if self.detached_since is None else self.clock() - self.detached_since
        )

    def exit_followed_detach(self, settle_secs=5.0):
        """A frontend that quit while already detached for longer than a clean
        close-then-exit takes was stranded, not dismissed by the operator."""
        gap = self.detached_for()
        return gap is not None and gap > settle_secs


def apply_launch_permissions(params, policy):
    """Set explicit thread policy, without conflicting legacy sandbox fields."""
    if policy is None:
        return params
    params = dict(params)
    params.pop("sandbox", None)
    params.update(policy)
    return params


def apply_launch_model(params, model, effort=None):
    """Pin CM's resolved model and effort on a thread start/resume/fork.

    CM never leaves a session on Codex's default model or reasoning
    effort; a resumed thread would otherwise keep whatever it was last
    using. The thread RPCs carry no effort field, so the effort rides as
    the ``model_reasoning_effort`` config override.
    """
    if not model and not effort:
        return params
    params = dict(params)
    if model:
        params["model"] = model
    if effort:
        config = params.get("config")
        params["config"] = {
            **(config if isinstance(config, dict) else {}),
            "model_reasoning_effort": effort,
        }
    return params


EFFORT_OVERRIDE = "model_reasoning_effort="


def launch_effort(args):
    """The effort a CM Codex argv selects (``-c model_reasoning_effort=``)."""
    for index, arg in enumerate(args):
        if arg in ("-c", "--config") and index + 1 < len(args):
            value = args[index + 1]
            if value.startswith(EFFORT_OVERRIDE):
                value = value[len(EFFORT_OVERRIDE):].strip()
                try:
                    parsed = json.loads(value)
                except ValueError:
                    parsed = value
                return parsed if isinstance(parsed, str) and parsed else None
    return None


def launch_model(args):
    """The model a CM Codex argv selects (``-m``/``--model``), if any."""
    for index, arg in enumerate(args):
        if arg in ("-m", "--model") and index + 1 < len(args):
            return args[index + 1]
        if arg.startswith("--model="):
            return arg.split("=", 1)[1]
    return None


def require_launch_settings(args):
    """Reject an unpinned CM launcher before either Codex process starts."""
    model, effort = launch_model(args), launch_effort(args)
    if not model or not effort:
        raise ValueError("CM Codex launch requires explicit model and effort")
    return model, effort


class NativeRPCError(RuntimeError):
    def __init__(self, error):
        super().__init__("Codex rejected native RPC")
        self.error = error

    @property
    def unsupported(self):
        message = self.error.get("message", "")
        return self.error.get("code") == -32601 or (
            self.error.get("code") == -32600
            and "thread/backgroundTerminals/list" in message
            and "unknown variant" in message
        )


def selectable(thread):
    """Wake routing identity is independent of the optional telemetry model."""
    if not isinstance(thread, dict) or not thread.get("id") or thread.get("ephemeral"):
        return False
    source = thread.get("source")
    subagent = source.get("subagent") if isinstance(source, dict) else None
    spawn = subagent.get("thread_spawn") if isinstance(subagent, dict) else None
    parent = spawn.get("parent_thread_id") if isinstance(spawn, dict) else None
    return not (thread.get("parentThreadId") or parent)


class Relay:
    engine = "codex"

    def __init__(
        self, socket: str, queue: Queue, permissions=None, model=None, effort=None
    ):
        self.socket = socket
        self.launch_model = model
        self.launch_effort = effort
        self.queue = queue
        self.capacity_fork = CapacityFork(queue)
        self.upstream = None
        self.frontend = None
        self.attachment = FrontendAttachment()
        self.thread = None
        self.init_request = None
        self.init_result = None
        self.requests = {}
        self.pending = {}
        self.server_requests = {}
        self.prefix = "cm-native-" + uuid.uuid4().hex + "-"
        self.sequence = 0
        self.ready = asyncio.Event()
        self.connected = asyncio.Event()
        self.closing = False
        self.reader = None
        self.identity_revision = 0
        self.selecting = set()
        self.state = CodexState()
        self.state_enabled = True
        self.legacy_report = None
        self.legacy_revision = 0
        self.legacy_published = 0
        self.legacy_until = 0.0
        self.legacy_probe_delay = 60.0
        self.report_epoch = str(uuid.uuid4())
        self.report_seq = 0
        self.report_dirty = asyncio.Event()
        self.background_dirty = asyncio.Event()
        self.publisher = None
        self.background_poller = None
        self.background_supported = None
        self.launch_permissions = permissions
        # Serialize native wakes with a manager's interrupt-and-stop operation.
        self.delivery_lock = asyncio.Lock()
        self.interrupt_waiters = 0
        self.compaction_tasks = set()

    def identity(self):
        return {
            "session_uid": self.queue.uid,
            "adapter": "codex-app-server-v1",
            "thread_id": (self.thread or {}).get("id"),
            "pid": os.getpid(),
            "transcript_path": (self.thread or {}).get("path"),
        }

    def health_status(self):
        return "ready" if self.ready.is_set() else "awaiting_thread"

    def can_claim(self):
        return not self.delivery_lock.locked() and not self.interrupt_waiters

    def reconcile_input_safe(self, failed_at):
        """Fail closed if an input was unresolved or written after failure."""
        if (not isinstance(failed_at, (int, float)) or isinstance(failed_at, bool)
                or not math.isfinite(failed_at) or failed_at <= 0):
            return False
        path = getattr(self.queue, "path", None)
        if path is None:
            return False
        base = path.parent.parent / "input-deliveries" / path.name
        try:
            try:
                watermark = json.loads((base / "last-input.json").read_text())
            except FileNotFoundError:
                watermark = {}  # Older receipts are checked below.
            else:
                at = watermark.get("at") if isinstance(watermark, dict) else None
                if (not isinstance(watermark, dict) or watermark.get("version") != 1
                        or watermark.get("session_uid") != self.queue.uid
                        or not isinstance(at, (int, float)) or isinstance(at, bool)
                        or not math.isfinite(at) or at <= 0 or at >= failed_at):
                    return False
            unresolved = base / "unresolved"
            try:
                with os.scandir(unresolved) as entries:
                    for index, item in enumerate(entries):
                        if index >= 256 or item.name.endswith(".json"):
                            return False
            except FileNotFoundError:
                pass
            completed = base / "completed"
            try:
                completed.stat()
            except FileNotFoundError:
                scan = getattr(self, "_completed_input_scan", None)
                if scan is not None:
                    scan.close()
                    self._completed_input_scan = None
                return True
            if failed_at > time.time():
                return False
            scan = getattr(self, "_completed_input_scan", None)
            if scan is None or scan.path != completed or scan.failed_at != failed_at:
                if scan is not None:
                    scan.close()
                scan = _CompletedInputScan(completed, failed_at)
                self._completed_input_scan = scan
            return scan.poll()
        except (OSError, ValueError, TypeError, OverflowError):
            scan = getattr(self, "_completed_input_scan", None)
            if scan is not None:
                scan.close()
                self._completed_input_scan = None
            return False

    def can_claim_event(self, event):
        if event.get("source") == "codex-reconcile":
            scope = event.get("codex_scope")
            thread = self.state.threads.get(self.state.foreground)
            if not (isinstance(scope, dict) and thread
                    and scope.get("thread_id") == self.state.foreground
                    and scope.get("relay_turn_seq") == self.state.turn_seq
                    and self.reconcile_input_safe(scope.get("failed_at"))
                    and thread.last_status == "failed"
                    and thread.turn_start_observed
                    and thread.turn_id == thread.completed_id
                    and not any(method == "turn/start" and isinstance(params, dict) and params.get("threadId") == self.state.foreground
                                for method, params in self.requests.values())):
                return False
        if not self.quota_parked():
            return True
        # A uniquely identified, authorized reconciliation event is
        # the sole exception to a durable quota hold. Recheck the bound turn.
        try:
            park = json.loads((self.queue.path / "codex-park").read_text())
        except (OSError, ValueError, AttributeError):
            return False
        if not isinstance(park, dict):
            return False
        thread = self.state.threads.get(self.state.foreground)
        return bool(event.get("source") == "codex-reconcile"
                    and event.get("id") == park.get("allowed_event")
                    and park.get("allowed_event")
                    and park.get("thread_id") == self.state.foreground
                    and park.get("failed_at") == event["codex_scope"].get("failed_at")
                    and thread and thread.last_status == "failed"
                    and thread.turn_id == thread.completed_id == park.get("turn_id"))

    def quota_parked(self):
        thread = self.state.threads.get(self.state.foreground)
        queue_path = getattr(self.queue, "path", None)
        return ((queue_path is not None and queue_path.joinpath("codex-park").exists()) or bool(thread and thread.last_status == "failed"
                    and thread.error_kind in {"usageLimitExceeded", "usage_limit_exceeded", "accounts_unavailable", "owner_account_unavailable"}
                    and thread.turn_start_observed and thread.turn_id == thread.completed_id))

    async def connect(self):
        self.upstream = await unix_connect(
            self.socket,
            uri="ws://localhost",
            compression=None,
            max_size=None,  # thread/resume may contain a long existing history
            open_timeout=5,
        )
        self.connected.set()
        self.state_connection(True)
        self.publisher = asyncio.create_task(self.publish_state())
        self.background_poller = asyncio.create_task(self.poll_background())
        self.reader = asyncio.create_task(self.read())

    async def call(self, method: str, params: dict, timeout=30):
        if not self.upstream:
            raise NotSubmitted("backend disconnected")
        self.sequence += 1
        request_id = self.prefix + str(self.sequence)
        future = asyncio.get_running_loop().create_future()
        self.pending[request_id] = future
        try:
            await self.upstream.send(
                json.dumps({"id": request_id, "method": method, "params": params})
            )
            result = await asyncio.wait_for(future, timeout)
            if "error" in result:
                raise NativeRPCError(result["error"])
            self.observe(result, method=method, params=params)
            return result["result"]
        finally:
            self.pending.pop(request_id, None)

    async def to_frontend(self, message):
        if self.frontend:
            with suppress(ConnectionClosed):
                await self.frontend.send(json.dumps(message))

    def _restore_parked_start(self, message, method, params):
        """Restore a parked boundary only from the same failed history turn."""
        if method not in {"thread/resume", "thread/read"}:
            return
        result = message.get("result")
        value = result.get("thread") if isinstance(result, dict) else None
        uid = value.get("id") if isinstance(value, dict) else None
        turns = value.get("turns") if isinstance(value, dict) else None
        if (not uid or uid != self.state.foreground or uid != (params or {}).get("threadId")
                or not isinstance(turns, list) or not turns or not isinstance(turns[-1], dict)):
            return
        latest = turns[-1]
        thread = self.state.threads.get(uid)
        if (not thread or latest.get("status") != "failed"
                or thread.turn_id != thread.completed_id or thread.turn_id != latest.get("id")):
            return
        path = getattr(self.queue, "path", None)
        if path is None:
            return
        try:
            with self.queue.locked():
                park = json.loads((path / "codex-park").read_text())
        except (OSError, ValueError, TypeError):
            return
        if not isinstance(park, dict):
            return
        failed_at, started_at, seq = park.get("failed_at"), park.get("turn_started_at"), park.get("relay_turn_seq")
        reason = park.get("reason")
        history_kind = error_kind(latest.get("error"))
        if (park.get("thread_id") != uid or park.get("turn_id") != latest.get("id")
                or park.get("turn_start_observed") is not True
                or reason not in {"usageLimitExceeded", "usage_limit_exceeded", "accounts_unavailable", "owner_account_unavailable"}
                or history_kind not in {None, "other", reason}
                or not isinstance(failed_at, (int, float)) or isinstance(failed_at, bool)
                or not math.isfinite(failed_at) or failed_at <= 0
                or not isinstance(started_at, (int, float)) or isinstance(started_at, bool)
                or not math.isfinite(started_at) or not 0 < started_at <= failed_at
                or not isinstance(seq, int) or isinstance(seq, bool) or not 0 < seq <= 2**63):
            return
        thread.turn_start_observed = True
        thread.started_at = started_at
        thread.ended_at = failed_at
        thread.error_kind = reason
        thread.resumes_at = park.get("resumes_at")
        self.state.turn_seq = max(self.state.turn_seq, seq)

    def observe(self, message, *, method=None, params=None, select=False):
        event = message.get("params", {})
        item = event.get("item", {}) if isinstance(event, dict) else {}
        if (message.get("method") == "item/completed"
                and isinstance(item, dict) and item.get("type") == "contextCompaction"
                and isinstance(item.get("id"), str) and item["id"]
                and self.thread and event.get("threadId") == self.thread.get("id")):
            task = asyncio.create_task(self.recover_compaction(event["threadId"], item["id"]))
            self.compaction_tasks.add(task)
            task.add_done_callback(self.compaction_tasks.discard)
        try:
            self.observe_legacy(
                message,
                select=select
                or method in {"thread/start", "thread/resume", "thread/fork"},
            )
            if self.state_enabled:
                completed_uid = (event.get("threadId") or event.get("conversationId")) if isinstance(event, dict) else None
                completed_turn = event.get("turn") if isinstance(event, dict) else None
                before = self.state.threads.get(completed_uid)
                # A start observed on this exact thread and turn is evidence
                # of an operator turn, even when it was not our notification.
                started_at = (before.started_at if before and isinstance(completed_turn, dict)
                              and before.turn_id == completed_turn.get("id")
                              and before.completed_id != before.turn_id else None)
                self.state.observe(
                    message, time.time(), method=method, params=params, select=select
                )
                self._restore_parked_start(message, method, params)
                thread = self.state.threads.get(completed_uid)
                if (message.get("method") == "turn/completed" and completed_uid == self.state.foreground
                        and isinstance(completed_turn, dict) and thread
                        and thread.turn_id == thread.completed_id == completed_turn.get("id")):
                    queue_path = getattr(self.queue, "path", None)
                    if (queue_path is not None and thread and thread.last_status == "failed"
                            and thread.error_kind in {"usageLimitExceeded", "usage_limit_exceeded", "accounts_unavailable", "owner_account_unavailable"}
                            and thread.turn_start_observed and thread.turn_id == thread.completed_id):
                        # Persist before the next notification can start a turn.
                        # No prompt or provider error text is stored here.
                        with self.queue.locked():
                            park = queue_path / "codex-park"
                            try:
                                previous = json.loads(park.read_text())
                            except FileNotFoundError:
                                previous = None
                            if previous is None or (isinstance(previous, dict)
                                    and previous.get("thread_id") == completed_uid
                                    and previous.get("turn_id") != thread.turn_id):
                                atomic_write(park, {
                                    "version": 1, "thread_id": completed_uid,
                                    "turn_id": thread.turn_id, "reason": thread.error_kind,
                                    "failed_at": thread.ended_at, "resumes_at": thread.resumes_at,
                                    "turn_start_observed": True,
                                    "turn_started_at": thread.started_at,
                                    "relay_turn_seq": self.state.turn_seq,
                                })
                    elif queue_path is not None and thread and thread.last_status == "completed":
                        # A later independently completed turn is positive
                        # evidence that an operator-driven resume succeeded.
                        park = queue_path / "codex-park"
                        with self.queue.locked():
                            try:
                                previous = json.loads(park.read_text())
                                if (previous.get("thread_id") == completed_uid
                                        and thread.turn_id != previous.get("turn_id")
                                        and isinstance(previous.get("failed_at"), (int, float))
                                        and thread.ended_at > previous["failed_at"]
                                        and (previous.get("recovery_turn_id") == thread.turn_id
                                             or (isinstance(started_at, (int, float))
                                                 and started_at > previous["failed_at"]))):
                                    park.unlink()
                            except (OSError, ValueError, AttributeError, TypeError):
                                pass
        except (
            Exception
        ) as exc:  # State reporting must never break native wake routing.
            self.state_failed("observe", exc)
        # Streaming deltas carry no state; avoid a daemon RPC per token.
        if (
            method
            in {
                "initialize",
                "thread/start",
                "thread/resume",
                "thread/fork",
                "thread/read",
                "turn/start",
            }
            or message.get("method")
            in {
                "thread/started",
                "thread/status/changed",
                "turn/started",
                "turn/completed",
                "error",
                "serverRequest/resolved",
                "thread/closed",
            }
            or ("id" in message and "method" in message)
        ):
            self.report_dirty.set()
        if select or message.get("method") == "turn/completed":
            self.background_dirty.set()

    async def recover_compaction(self, thread_id, item_id):
        """Restore recent inbound chat as user context once per live compaction.

        Claim before submission: turn/start has no idempotency guarantee, so a
        disconnected or timed-out submission is not retried as a duplicate.
        """
        try:
            try:
                result = await asyncio.to_thread(
                    control_client.call, "messaging.read",
                    {"inbox": True, "newest_first": True, "limit": 8, "mark_read": False},
                    timeout=5,
                )
                items = result.get("items") or []
                if not isinstance(items, list):
                    items = []
            except (control_client.ControlError, control_client.TransportError, OSError):
                items = []
            lines = []
            for item in reversed(items[:8]):
                if not isinstance(item, dict) or not isinstance(item.get("body"), str):
                    continue
                actor = item.get("actor") or {}
                if not isinstance(actor, dict):
                    actor = {}
                sender = actor.get("name") or actor.get("id") or "unknown"
                body = item["body"][:1200]
                if len(item["body"]) > 1200:
                    body += "… [truncated]"
                lines.append(f"- {str(item.get('created_at') or 'unknown time')[:64]} "
                             f"{str(sender)[:128]}: {body}")
            text = (
                "[CM compaction recovery] Context was compacted. Recent inbound chat "
                "is quoted below and may be truncated; check the source for full context.\n"
                "The newest lead instruction overrides older briefs. "
                "Use get_current_task and chat_read to recover current instructions and inbox.\n"
                + ("\n".join(lines) if lines else "Recent chat was unavailable or empty; use chat_read.")
            )
            # Same lock as native wakes: never race a manager's interrupt-and-stop.
            async with self.delivery_lock:
                if self.quota_parked():
                    print("CM Codex compaction recovery skipped: quota hold", file=sys.stderr)
                    return
                if self.interrupt_waiters:
                    print("CM Codex compaction recovery skipped: interrupt in progress", file=sys.stderr)
                    return
                if not self.ready.is_set() or self.selecting or (self.thread or {}).get("id") != thread_id:
                    print("CM Codex compaction recovery skipped: selected thread changed or unavailable", file=sys.stderr)
                    return
                key = hashlib.sha256(f"{thread_id}\0{item_id}".encode()).hexdigest()
                path = self.queue.path / f"{key}.compaction"
                with self.queue.locked():
                    if path.exists():
                        return
                    atomic_write(path, {"thread_id": thread_id, "item_id": item_id})
                await self.call("turn/start", {
                    "threadId": thread_id,
                    "input": [{"type": "text", "text": text}],
                })
        except Exception as exc:
            print(f"CM Codex compaction recovery failed: {type(exc).__name__}: {exc}", file=sys.stderr)

    def state_failed(self, operation, exc):
        was_enabled = self.state_enabled
        self.state_enabled = False
        if was_enabled:
            with suppress(Exception):
                print(
                    f"CM Codex state reporting disabled after {operation}: {type(exc).__name__}: {exc}",
                    file=sys.stderr,
                )

    def state_connection(self, connected):
        if self.state_enabled:
            try:
                self.state.connection(connected)
            except Exception as exc:
                self.state_failed("connection", exc)

    def observe_legacy(self, message, *, select=False):
        """Keep old-brain turn edges independent of the optional state model."""
        if not self.thread:
            return
        event, params = message.get("method"), message.get("params", {})
        if (
            select
            and (thread := message.get("result", {}).get("thread"))
            and thread.get("id") == self.thread["id"]
        ):
            continuing = thread.get("status", {}).get("type") == "active"
        elif (
            event in {"turn/started", "turn/completed"}
            and params.get("threadId") == self.thread["id"]
        ):
            continuing = event == "turn/started"
        else:
            return
        self.legacy_report = {
            "session_uid": self.queue.uid,
            "continuing": continuing,
            "transcript_path": self.thread.get("path"),
        }
        self.legacy_revision += 1

    async def publish_once(self):
        if (
            self.state_enabled
            and self.state.foreground
            and time.monotonic() >= self.legacy_until
        ):
            self.report_seq += 1
            snapshot = self.state.snapshot()
            snapshot["transcript_path"] = (self.thread or {}).get("path")
            park_path = getattr(self.queue, "path", None)
            if park_path is not None:
                try:
                    park = json.loads((park_path / "codex-park").read_text())
                    if park.get("reason") in {"usageLimitExceeded", "usage_limit_exceeded", "accounts_unavailable", "owner_account_unavailable"}:
                        snapshot["parked_reason"] = park["reason"]
                        if (isinstance(park.get("resumes_at"), (float, int))
                                and not isinstance(park["resumes_at"], bool)
                                and math.isfinite(park["resumes_at"]) and park["resumes_at"] > 0):
                            snapshot["resumes_at"] = park["resumes_at"]
                except (OSError, ValueError, AttributeError):
                    pass
            params = {
                "session_uid": self.queue.uid,
                "kind": "snapshot",
                "epoch": self.report_epoch,
                "seq": self.report_seq,
                "snapshot": snapshot,
            }
            try:
                await asyncio.to_thread(
                    control_client.call, "session.agent_report", params, timeout=2
                )
            except control_client.ControlError as exc:
                if exc.code not in {"unknown_method", "method_not_found", -32601}:
                    raise
                self.legacy_until = time.monotonic() + self.legacy_probe_delay
                self.legacy_probe_delay = min(self.legacy_probe_delay * 2, 600)
            else:
                self.legacy_until = 0
                self.legacy_probe_delay = 60
                return
        if self.legacy_report and self.legacy_revision != self.legacy_published:
            revision = self.legacy_revision
            await asyncio.to_thread(
                control_client.call,
                "session.turn_ended",
                dict(self.legacy_report),
                timeout=2,
            )
            self.legacy_published = revision

    async def publish_state(self):
        """One in-flight call. A retry always takes the latest model value."""
        delay = 0.5
        while not self.closing:
            with suppress(TimeoutError):
                await asyncio.wait_for(self.report_dirty.wait(), 30)
            self.report_dirty.clear()
            try:
                await self.publish_once()
                delay = 0.5
            except control_client.ControlError as exc:
                if exc.code not in {"conflict", "not_found", "internal"}:
                    self.state_failed("daemon rejected state report", exc)
                    continue
                self.report_dirty.set()
                await asyncio.sleep(delay)
                delay = min(delay * 2, 5)
            except control_client.TransportError:
                self.report_dirty.set()
                await asyncio.sleep(delay)
                delay = min(delay * 2, 5)
            except Exception as exc:
                self.state_failed("publish", exc)

    async def poll_background(self):
        while not self.closing:
            with suppress(TimeoutError):
                await asyncio.wait_for(self.background_dirty.wait(), 30)
            self.background_dirty.clear()
            try:
                await self.poll_background_once()
            except Exception as exc:
                self.state_failed("background poll", exc)

    async def poll_background_once(self):
        if (
            not self.state_enabled
            or not self.connected.is_set()
            or not self.state.foreground
            or self.background_supported is False
        ):
            return
        uid = self.state.foreground
        rows, cursors, cursor = [], set(), None
        complete = False
        try:
            for _ in range(16):
                result = await self.call(
                    "thread/backgroundTerminals/list",
                    {
                        "threadId": uid,
                        "cursor": cursor,
                        "limit": 100,
                    },
                    timeout=5,
                )
                if not isinstance(result, dict):
                    break
                page = result.get("data")
                if not isinstance(page, list) or not all(
                    isinstance(t, dict) for t in page
                ):
                    break
                self.background_supported = True
                rows.extend(page)
                if "nextCursor" not in result:
                    break
                cursor = result.get("nextCursor")
                if len(rows) > 256:
                    break
                if cursor is None:
                    complete = True
                    break
                if not isinstance(cursor, str) or cursor in cursors:
                    break
                cursors.add(cursor)
        except NativeRPCError as exc:
            if exc.unsupported:
                self.background_supported = False
        except (TimeoutError, ConnectionError, ConnectionClosed, OSError, NotSubmitted):
            pass
        self.state.background(uid, rows, time.time(), complete=complete)
        self.report_dirty.set()

    async def read(self):
        while not self.closing:
            await self.read_connection()
            if self.closing:
                return
            self.connected.clear()
            self.state_connection(False)
            self.report_dirty.set()
            self.queue.health(self.engine, "disconnected", **self.identity())
            for request_id in list(self.requests):
                await self.to_frontend(
                    {
                        "id": request_id,
                        "error": {
                            "code": -32001,
                            "message": "CM app-server connection lost; operation outcome is unknown",
                        },
                    }
                )
            self.requests.clear()
            self.selecting.clear()
            while not self.closing:
                try:
                    await self.reconnect()
                    break
                except (TimeoutError, OSError, ConnectionClosed, RuntimeError):
                    await asyncio.sleep(0.5)

    async def reconnect(self):
        """Rejoin the same owning backend; never resume on a second server."""
        self.upstream = await unix_connect(
            self.socket,
            uri="ws://localhost",
            compression=None,
            max_size=None,
            open_timeout=3,
        )

        async def handshake(method, params, timeout=HANDSHAKE_TIMEOUT_SECS):
            self.sequence += 1
            request_id = self.prefix + str(self.sequence)
            await self.upstream.send(
                json.dumps({"id": request_id, "method": method, "params": params})
            )
            while True:
                message = json.loads(
                    await asyncio.wait_for(self.upstream.recv(), timeout)
                )
                if message.get("id") == request_id and (
                    "result" in message or "error" in message
                ):
                    if "error" in message:
                        raise RuntimeError("native reconnect rejected")
                    self.observe(message, method=method, params=params)
                    return message["result"]
                message_id = message.get("id")
                if isinstance(message_id, str) and message_id.startswith(self.prefix):
                    continue
                self.observe(message)
                self.track_server_request(message)
                await self.to_frontend(message)

        try:
            if self.init_request is not None:
                await handshake(
                    "initialize", self.init_request, timeout=INITIALIZE_TIMEOUT_SECS
                )
                await self.upstream.send(json.dumps({"method": "initialized"}))
                if self.thread:
                    result = await handshake(
                        "thread/resume", {"threadId": self.thread["id"]}
                    )
                    if result["thread"]["id"] != self.thread["id"]:
                        raise RuntimeError("native reconnect changed thread identity")
                    self.thread = {
                        key: result["thread"].get(key)
                        for key in ("id", "path", "status")
                    }
                    self.ready.set()
            self.connected.set()
            self.state_connection(True)
            self.report_dirty.set()
            self.background_dirty.set()
            self.queue.health(self.engine, self.health_status(), **self.identity())
        except BaseException:
            await self.upstream.close()
            raise

    async def forward_catalog(self, request_id, raw):
        # Bytes sent as a text frame preserve UTF-8 and JSON formatting. A
        # parse and json.dumps here can push a valid reply over the client cap.
        frontend = self.frontend
        if frontend is None:
            return
        if len(raw) > _CATALOG_LIMIT:
            await self.to_frontend({
                "id": request_id,
                "error": {
                    "code": -32000,
                    "message": "Plugin catalog exceeds the terminal message limit",
                },
            })
            return
        with suppress(ConnectionClosed):
            await frontend.send(raw, text=True)

    async def fast_catalog(self, raw):
        request_id = _catalog_reply_id(raw)
        if request_id is None or (
            isinstance(request_id, str) and request_id.startswith(self.prefix)
        ):
            return False
        request = self.requests.get(request_id)
        if not request or request[0] != "plugin/list":
            return False
        if request_id in self.pending or request_id in self.capacity_fork.inflight:
            return False
        self.requests.pop(request_id)
        await self.forward_catalog(request_id, raw)
        return True

    async def read_connection(self):
        try:
            while True:
                raw = await self.upstream.recv(decode=False)
                if await self.fast_catalog(raw):
                    del raw
                    continue
                message = json.loads(raw)
                request_id = message.get("id")
                if request_id in self.pending and (
                    "result" in message or "error" in message
                ):
                    future = self.pending[request_id]
                    if not future.done():
                        future.set_result(message)
                    continue
                if isinstance(request_id, str) and request_id.startswith(self.prefix):
                    # A timed-out poll may reply later. Relay-owned IDs never
                    # enter the terminal frontend's RPC namespace.
                    continue
                self.capacity_fork.complete(request_id, message, self)
                request = (
                    self.requests.pop(request_id, None)
                    if "result" in message or "error" in message
                    else None
                )
                method, request_params = request if request else (None, None)
                if method == "initialize" and "result" in message:
                    self.init_result = message["result"]
                if method in {"thread/start", "thread/resume", "thread/fork"}:
                    self.selecting.discard(request_id)
                    thread = message.get("result", {}).get("thread")
                    # Codex's TUI also starts ephemeral title-generation jobs.
                    # Those are never the operator's conversation.
                    if thread and selectable(thread):
                        self.thread = {
                            key: thread.get(key) for key in ("id", "path", "status")
                        }
                        self.identity_revision += 1
                        self.ready.set()
                        self.queue.health(self.engine, "ready", **self.identity())
                self.observe(
                    message,
                    method=method,
                    params=request_params,
                    select=method in {"thread/start", "thread/resume", "thread/fork"},
                )
                self.track_server_request(message)
                if method == "plugin/list" and "result" in message and "method" not in message:
                    # Unusual envelope order or a small catalog. Never re-encode it.
                    await self.forward_catalog(request_id, raw)
                else:
                    await self.to_frontend(message)
                del raw, message
        except (ConnectionClosed, OSError, ValueError):
            pass
        finally:
            self.ready.clear()
            for future in self.pending.values():
                if not future.done():
                    future.set_exception(
                        ConnectionError("native backend connection lost")
                    )

    def track_server_request(self, message):
        if "id" in message and "method" in message:
            self.server_requests[message["id"]] = message
        if message.get("method") == "serverRequest/resolved":
            self.server_requests.pop(message.get("params", {}).get("requestId"), None)

    async def detached_for(self, grace):
        """Resolve once no terminal frontend has been attached for `grace` seconds."""
        while True:
            gap = self.attachment.detached_for()
            if gap is not None and gap >= grace:
                return
            await asyncio.sleep(1.0)

    async def serve_frontend(self, ws):
        if self.frontend:
            # The newest terminal wins: a frontend that dropped its websocket
            # without a close frame and reconnects from the same process must
            # not be refused because the relay still holds the dead socket.
            stale = self.frontend
            self.frontend = None
            with suppress(ConnectionClosed, OSError):
                await stale.close(
                    code=1012, reason="superseded by a newer CM terminal frontend"
                )
        self.frontend = ws
        self.attachment.attached()
        try:
            async for raw in ws:
                message = json.loads(raw)
                method = message.get("method")
                request_id = message.get("id")
                if isinstance(request_id, str) and request_id.startswith(self.prefix):
                    await ws.close(code=1008, reason="reserved RPC ID")
                    return
                if method == "initialize":
                    message.setdefault("params", {}).setdefault("capabilities", {})[
                        "experimentalApi"
                    ] = True
                    if self.init_result is not None:
                        await ws.send(
                            json.dumps({"id": request_id, "result": self.init_result})
                        )
                        continue
                    self.init_request = message["params"]
                if method == "initialized" and self.init_result is not None:
                    # Replaying initialized is harmless; unresolved approvals
                    # are replayed only to a newly attached frontend.
                    for request in list(self.server_requests.values()):
                        await ws.send(json.dumps(request))
                if "id" in message and method:
                    if method in {"thread/start", "thread/resume", "thread/fork"}:
                        message["params"] = apply_launch_model(
                            apply_launch_permissions(
                                message.get("params", {}), self.launch_permissions
                            ),
                            self.launch_model,
                            self.launch_effort,
                        )
                    if method == "thread/fork":
                        message["params"] = await self.capacity_fork.prepare(request_id, message["params"], self)
                    self.requests[request_id] = (method, message.get("params", {}))
                    if method in {
                        "thread/start",
                        "thread/resume",
                        "thread/fork",
                    } and not message.get("params", {}).get("ephemeral"):
                        self.selecting.add(request_id)
                # Keep approvals until the backend's serverRequest/resolved
                # acknowledgement; a dropped connection may lose this response.
                if not self.connected.is_set():
                    self.requests.pop(request_id, None)
                    self.selecting.discard(request_id)
                    if request_id is not None:
                        await ws.send(
                            json.dumps(
                                {
                                    "id": request_id,
                                    "error": {
                                        "code": -32002,
                                        "message": "CM app-server reconnecting; this operation was not submitted",
                                    },
                                }
                            )
                        )
                    continue
                if self.interrupt_waiters and method in {"turn/start", "thread/start", "thread/resume", "thread/fork"}:
                    async with self.delivery_lock:
                        await self.upstream.send(json.dumps(message))
                else:
                    await self.upstream.send(json.dumps(message))
        except (ConnectionClosed, OSError):
            pass
        finally:
            if self.frontend is ws:
                self.frontend = None
                self.attachment.detached()

    async def send(self, event):
        async with self.delivery_lock:
            return await self._send_locked(event)

    async def _send_locked(self, event):
        if not self.ready.is_set() or self.selecting or not self.thread:
            raise NotSubmitted("no selected live thread")
        # A scheduled or chat wake is itself a turn/start. A quota refusal is
        # not cleared by submitting another turn; leave it pending instead.
        if not self.can_claim_event(event):
            raise NotSubmitted("Codex quota or account pool unavailable")
        # An event claimed before a thread switch must not drift to that thread.
        if event["binding"].get("thread_id") != self.thread["id"]:
            raise NotSubmitted("thread changed before submission")
        selected = dict(self.thread)
        result = await self.call(
            "turn/start",
            {
                "threadId": selected["id"],
                "input": [],
                "toolOutput": {
                    "name": "cm_notification",
                    "namespace": None,
                    "output": event["text"],
                },
            },
        )
        if event.get("source") == "codex-reconcile" and self.quota_parked():
            with self.queue.locked():
                park_path = self.queue.path / "codex-park"
                try:
                    park = json.loads(park_path.read_text())
                    if park.get("allowed_event") == event.get("id"):
                        park["recovery_turn_id"] = result["turn"]["id"]
                        thread = self.state.threads.get(self.state.foreground)
                        if (thread and thread.last_status == "completed"
                                and thread.completed_id == park["recovery_turn_id"]):
                            park_path.unlink()
                            self.report_dirty.set()
                        else:
                            atomic_write(park_path, park)
                except (OSError, ValueError, KeyError, TypeError, AttributeError):
                    # The submission may have happened; never re-submit it.
                    raise RuntimeError("could not persist Codex recovery turn") from None
        return {
            "kind": "app_server_accepted",
            "turn_id": result["turn"]["id"],
            "transcript_path": selected.get("path"),
        }

    async def interrupt_and_stop(self, request, press_escape, timeout=15.0, validate_identity=None):
        """Interrupt one observed turn and submit one user stop instruction.

        The durable intent is written before any side effect. A repeated or
        interrupted request never replays an Escape or an ambiguous user turn.
        """
        request_id = request.get("request_id")
        uid = request.get("session_uid")
        thread_id = request.get("thread_id")
        note = request.get("note")
        if (not isinstance(request_id, str) or not request_id or len(request_id) > 200
                or uid != self.queue.uid or not isinstance(thread_id, str)
                or not thread_id or not isinstance(note, str) or not note.strip()
                or len(note.encode()) > 4096):
            return {"status": "refused", "reason": "invalid_request"}
        identity = {k: request.get(k) for k in
                    ("request_id", "session_uid", "thread_id", "pid", "incarnation", "note")}
        path = self.queue.path / ("interrupt-" + hashlib.sha256(request_id.encode()).hexdigest() + ".receipt")
        async with self.delivery_lock:
            try:
                if path.exists() and path.stat().st_size > 65536:
                    return {"status": "uncertain", "reason": "receipt_unreadable"}
                previous = json.loads(path.read_text())
            except FileNotFoundError:
                previous = None
            except (OSError, ValueError):
                return {"status": "uncertain", "reason": "receipt_unreadable"}
            if previous is not None:
                saved = previous.get("identity") or {}
                if any(saved.get(k) != identity[k] for k in ("request_id", "session_uid", "note")):
                    return {"status": "refused", "reason": "request_id_conflict"}
                return previous.get("result") or {"status": "uncertain", "reason": "operation_interrupted"}
            if (not self.ready.is_set() or self.selecting or not self.state_enabled
                    or (self.thread or {}).get("id") != thread_id
                    or self.state.foreground != thread_id):
                return {"status": "refused", "reason": "thread_not_proven"}
            if any(method == "turn/start" and (params or {}).get("threadId") == thread_id
                   for method, params in self.requests.values()):
                return {"status": "refused", "reason": "frontend_turn_pending"}
            thread = self.state.threads.get(thread_id)
            if not thread or not thread.turn_id or thread.completed_id == thread.turn_id:
                return {"status": "refused", "reason": "no_active_turn"}
            turn_id = thread.turn_id
            revision = self.identity_revision
            try:
                atomic_write(path, {"identity": identity, "result": None})
            except OSError:
                return {"status": "refused", "reason": "receipt_write_failed"}
            result = {"status": "uncertain", "reason": "interrupt_unconfirmed"}
            try:
                await press_escape()
                deadline = time.monotonic() + timeout
                while time.monotonic() < deadline:
                    if (not self.ready.is_set() or self.identity_revision != revision
                            or (self.thread or {}).get("id") != thread_id):
                        result = {"status": "uncertain", "reason": "thread_changed"}
                        break
                    thread = self.state.threads.get(thread_id)
                    if thread and thread.turn_id != turn_id:
                        result = {"status": "uncertain", "reason": "turn_changed"}
                        break
                    if thread and thread.completed_id == turn_id:
                        if thread.last_status != "interrupted":
                            result = {"status": "uncertain", "reason": "turn_not_interrupted"}
                            break
                        if validate_identity is not None and not await validate_identity():
                            result = {"status": "uncertain", "reason": "incarnation_changed"}
                            break
                        if (self.selecting or self.identity_revision != revision or (self.thread or {}).get("id") != thread_id
                                or self.state.threads.get(thread_id).turn_id != turn_id):
                            result = {"status": "uncertain", "reason": "thread_changed"}
                            break
                        text = f"[cm] Stop: {note.strip()}. Do not resume the interrupted work; wait for new instructions."
                        reply = await self.call("turn/start", {"threadId": thread_id,
                                                "input": [{"type": "text", "text": text}]})
                        new_turn = (reply.get("turn") or {}).get("id")
                        result = ({"status": "delivered", "turn_id": new_turn,
                                   "thread_id": thread_id, "pid": request.get("pid"),
                                   "incarnation": request.get("incarnation")}
                                  if new_turn else {"status": "uncertain", "reason": "missing_turn_receipt"})
                        break
                    await asyncio.sleep(0.05)
            except Exception:
                result = {"status": "uncertain", "reason": "operation_failed"}
            try:
                atomic_write(path, {"identity": identity, "result": result})
            except OSError:
                return {"status": "uncertain", "reason": "receipt_write_failed"}
            return result

    async def serve_interrupt(self, reader, writer):
        """Accept commands only from the currently authenticated CM brain."""
        try:
            sock = writer.get_extra_info("socket")
            peer_pid, _, _ = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            authority = await asyncio.to_thread(control_client.call, "session.interrupt_authority", {})
            if authority.get("pid") != peer_pid:
                return
            raw = await asyncio.wait_for(reader.readline(), 5)
            if len(raw) > 32768:
                return
            request = json.loads(raw)

            async def valid_identity():
                binding = await asyncio.to_thread(control_client.call, "session.interrupt_authority", {})
                return (binding.get("session_pid") == os.getpid() == request.get("pid")
                        and binding.get("incarnation") == request.get("incarnation")
                        and binding.get("thread_id") == request.get("thread_id"))

            if request.get("op") == "capacity_fork_override":
                binding = await asyncio.to_thread(control_client.call, "session.interrupt_authority", {})
                if (binding.get("session_pid") != os.getpid() or request.get("pid") != os.getpid()
                        or binding.get("incarnation") != request.get("incarnation")):
                    return
                async with self.delivery_lock:
                    result = self.capacity_fork.request(request, self)
                writer.write(json.dumps(result).encode() + b"\n")
                await writer.drain()
                return
            if not await valid_identity():
                return

            async def escape():
                await asyncio.to_thread(control_client.call, "session.send_bound_escape", {
                    "session_uid": self.queue.uid, "pid": request.get("pid"),
                    "incarnation": request.get("incarnation"),
                })

            self.interrupt_waiters += 1
            try:
                result = await asyncio.wait_for(
                    self.interrupt_and_stop(request, escape, validate_identity=valid_identity), 20
                )
            finally:
                self.interrupt_waiters -= 1
            writer.write(json.dumps(result).encode() + b"\n")
            await writer.drain()
        except (OSError, ValueError, TimeoutError, ConnectionError,
                control_client.ControlError, control_client.TransportError):
            pass
        finally:
            writer.close()
            with suppress(OSError):
                await writer.wait_closed()

    async def observed(self, event):
        # Bind positive receipt checks to the exact target rollout, including
        # after the frontend switches to another conversation.
        path = event.get("receipt", {}).get("transcript_path") or event.get(
            "binding", {}
        ).get("transcript_path")
        if not path and event.get("binding", {}).get("thread_id") == (
            self.thread or {}
        ).get("id"):
            path = (self.thread or {}).get("path")
        return await asyncio.to_thread(
            transcript_observed, path, "codex", event["marker"]
        )

    async def close(self):
        self.closing = True
        if self.upstream:
            await self.upstream.close()
        if self.reader:
            self.reader.cancel()
            await asyncio.gather(self.reader, return_exceptions=True)
        tasks = [t for t in (self.publisher, self.background_poller) if t] + list(self.compaction_tasks)
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)


def split_args(args, permissions=None):
    """CM-generated embedded argv -> backend configuration + remote UI intent."""
    args = list(args)
    resume = None
    # `fork` (CM's fork-into-a-task) is shaped exactly like `resume`:
    # subcommand first, SESSION_ID last, and no frontend permission flag.
    subcommand = "resume"
    if args and args[0] in ("resume", "fork"):
        subcommand = args.pop(0)
        resume = args.pop()
    backend = []
    frontend = []
    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "-c":
            backend.extend(args[index : index + 2])
            if args[index + 1 : index + 2] and args[index + 1].startswith(
                EFFORT_OVERRIDE
            ):
                # The frontend sends each turn's effort from its own config:
                # without the same override it would use ~/.codex/config.toml.
                frontend.extend(args[index : index + 2])
            index += 2
        elif arg == "--dangerously-bypass-approvals-and-sandbox":
            # Fresh sessions retain CM's launch policy. A remote resume must
            # inherit its stored permissions: Codex 0.154 rejects this flag.
            # Older viewers/daemons still send it, so normalize at the shared
            # launcher too, without injecting a backend permission override.
            if resume is None and permissions is None:
                backend.extend(
                    [
                        "-c",
                        'approval_policy="never"',
                        "-c",
                        'sandbox_mode="danger-full-access"',
                    ]
                )
                frontend.append(arg)
            index += 1
        elif arg == "--no-alt-screen":
            frontend.append(arg)
            index += 1
        elif arg in ("-m", "--model") and index + 1 < len(args):
            # The frontend starts/resumes the thread with it; the backend's
            # default matches so nothing falls back to Codex's own default.
            model = args[index + 1]
            frontend.extend(["-m", model])
            backend.extend(["-m", model, "-c", "model=" + json.dumps(model)])
            index += 2
        else:
            raise ValueError(f"unsupported CM Codex launch argument: {arg}")
    # Override both configs: a remote frontend owns startup menus too.
    backend.extend(["-c", UPDATE_OFF])
    frontend.extend(["-c", UPDATE_OFF])
    if resume:
        if subcommand == "fork":
            # A fork runs in a NEW worktree; without this the frontend stops
            # at a "Working directory · fork" picker whose default is the
            # SOURCE session's directory (verified on codex-cli 0.160.1).
            # With --remote, "current" must be explicit: the frontend cannot
            # infer which directory the remote backend should use.
            frontend.extend(["-c", 'tui.resume_cwd="current"', "--cd", os.getcwd()])
        frontend.extend([subcommand, resume])
    if permissions is not None:
        # The remote resume frontend rejects permission flags. Set the backend
        # defaults and explicit thread RPC instead. Tool-level direct approval
        # is configured separately; `never` alone rejects prompted MCP calls.
        backend.extend(
            [
                "-c",
                "approval_policy=" + json.dumps(permissions["approvalPolicy"]),
                "-c",
                "approvals_reviewer=" + json.dumps(permissions["approvalsReviewer"]),
                "-c",
                'sandbox_mode="danger-full-access"',
            ]
        )
    return backend, frontend


async def _bootstrap_rpc(ws, method, params):
    """One outstanding request on the private, pre-terminal connection."""
    request_id = "cm-bootstrap-" + method
    await ws.send(json.dumps({"id": request_id, "method": method, "params": params}))
    while True:
        message = json.loads(await ws.recv())
        if "id" not in message:  # startup notifications
            continue
        if message["id"] != request_id or "method" in message:
            raise RuntimeError(f"unexpected server request during {method}")
        if "error" in message or not isinstance(message.get("result"), dict):
            raise RuntimeError(f"Codex rejected {method} during fork startup")
        return message["result"]


async def _worktree_fork(ws, source, cwd, policy, model, effort):
    await _bootstrap_rpc(ws, "initialize", {
        "clientInfo": {"name": "cm_fork", "version": "1"},
        "capabilities": {"experimentalApi": True},
    })
    await ws.send(json.dumps({"method": "initialized"}))
    parent = (await _bootstrap_rpc(ws, "thread/read", {
        "threadId": source, "includeTurns": False,
    }))["thread"]
    if parent.get("id") != source or not parent.get("cwd") or parent.get("ephemeral"):
        raise RuntimeError("cannot verify saved Codex fork source")
    if parent["cwd"] == cwd:
        return None  # ordinary same-directory CLI fork

    # Codex 0.178's remote terminal refuses a directory change before it
    # sends thread/fork. Ask the owning backend to restore saved permissions,
    # then verify them against CM's opt-in before a terminal can attach.
    # excludeTurns only bounds the reply. No cutoff, source resume or turn.
    params = apply_launch_model({
        "threadId": source, "cwd": cwd, "runtimeWorkspaceRoots": [cwd],
        "excludeTurns": True, "deferGoalContinuation": True,
    }, model, effort)
    result = await _bootstrap_rpc(ws, "thread/fork", params)
    child = result["thread"]
    child_id = child.get("id")
    if not (isinstance(child_id, str) and child_id != source
            and str(uuid.UUID(child_id)) == child_id and selectable(child)
            and child.get("forkedFromId") == source and child.get("path")
            and child.get("cwd") == result.get("cwd") == cwd
            and result.get("runtimeWorkspaceRoots") == [cwd]
            and result.get("approvalPolicy") == policy["approvalPolicy"]
            and result.get("approvalsReviewer") == policy["approvalsReviewer"]
            and result.get("sandbox") == {"type": "dangerFullAccess"}
            and (result.get("activePermissionProfile") or {}).get("id") == policy["permissions"]
            and result.get("model") == model and result.get("reasoningEffort") == effort):
        raise RuntimeError("cannot verify Codex fork identity, directory or settings")
    return child_id


async def fork_frontend(socket_path, args, frontend, policy, model, effort):
    """Resolve a CM task fork once. Every frontend respawn opens that child."""
    if args[:1] != ["fork"] or policy is None:
        return frontend
    # Do not consume or synthesize the real terminal's initialize handshake.
    # Use a short-lived connection to the same private app-server before the
    # relay starts. No automatic retry if a fork reply is lost.
    try:
        async with asyncio.timeout(INITIALIZE_TIMEOUT_SECS):
            async with unix_connect(
                socket_path, uri="ws://localhost", compression=None,
                max_size=8 << 20, open_timeout=5,
            ) as ws:
                child_id = await _worktree_fork(ws, args[-1], os.getcwd(), policy, model, effort)
    except Exception as exc:
        raise RuntimeError(
            "Codex fork startup failed. Check the saved threads before retrying."
        ) from exc
    if child_id is None:
        return frontend
    _, resume = split_args(["resume", *args[1:-1], child_id], policy)
    return resume


async def terminate(child):
    if child is None or child.returncode is not None:
        return
    with suppress(ProcessLookupError):
        child.terminate()
    try:
        await asyncio.wait_for(child.wait(), 5)
    except TimeoutError:
        with suppress(ProcessLookupError):
            child.kill()
        await child.wait()


def configure_external_editor():
    """Headless CM spawns do not source the operator's interactive shell config."""
    if any(os.environ.get(key, "").strip() for key in ("VISUAL", "EDITOR")):
        return
    for name in ("nvim", "vim", "vi"):
        if editor := shutil.which(name):
            os.environ["VISUAL"] = editor
            os.environ["EDITOR"] = editor
            return


async def spawn_frontend(binary, frontend_args, frontend_socket):
    # Fresh/resume/fork and every detached-frontend relaunch share this gate.
    # Failure exits before another child can consume the inherited PTY input.
    dismiss_cached_update()
    return await asyncio.create_subprocess_exec(
        sys.executable,
        str(Path(__file__).with_name("native_process.py")),
        "--exec-child", str(os.getpid()), binary,
        "--remote", "unix://" + frontend_socket, *frontend_args,
    )


async def launch(args):
    os.environ.update(json.loads(args.cm_env))
    configure_external_editor()
    os.environ["CM_TUI_SESSION_ID"] = args.session_uid
    os.environ["CM_AGENT_ENGINE"] = "codex"
    for key in (
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_SESSION_ID",
    ):
        os.environ.pop(key, None)
    queue = Queue.own()
    model, effort = require_launch_settings(args.codex_args)
    permissions = launch_permissions()
    backend_args, frontend_args = split_args(args.codex_args, permissions)
    binary = os.environ.get("CM_CODEX_BIN", "codex")
    backend = frontend = relay = consumer = None
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        loop.add_signal_handler(sig, stop.set)
    # Short AF_UNIX paths and owner-only access, independent of checkout length.
    with tempfile.TemporaryDirectory(prefix="cm-codex-") as private:
        backend_socket = str(Path(private) / "backend.sock")
        frontend_socket = str(Path(private) / "terminal.sock")
        interrupt_socket = str(Path(private) / "interrupt.sock")
        log_path = queue.path / "backend.log"
        log_fd = os.open(log_path, os.O_CREAT | os.O_TRUNC | os.O_WRONLY, 0o600)
        try:
            backend = await asyncio.create_subprocess_exec(
                sys.executable,
                str(Path(__file__).with_name("native_process.py")),
                binary,
                *backend_args,
                "app-server",
                "--listen",
                "unix://" + backend_socket,
                stdin=asyncio.subprocess.PIPE,
                stdout=log_fd,
                stderr=log_fd,
                start_new_session=True,
            )
            for _ in range(200):
                if Path(backend_socket).exists():
                    break
                if backend.returncode is not None or stop.is_set():
                    raise RuntimeError(
                        f"Codex app-server did not start; see {log_path}"
                    )
                await asyncio.sleep(0.05)
            else:
                raise RuntimeError(
                    f"Codex app-server startup timed out; see {log_path}"
                )
            frontend_args = await fork_frontend(
                backend_socket, args.codex_args, frontend_args, permissions, model, effort,
            )
            relay = Relay(
                backend_socket,
                queue,
                permissions,
                model,
                effort,
            )
            await relay.connect()
            interrupt_server = await asyncio.start_unix_server(relay.serve_interrupt, interrupt_socket)
            atomic_write(queue.path / "interrupt-control", {"socket": interrupt_socket, "pid": os.getpid(), "capacity_fork_override": 2})
            async with unix_serve(
                relay.serve_frontend,
                frontend_socket,
                compression=None,
                max_size=None,
            ), interrupt_server:
                consumer = asyncio.create_task(consume_supervised(queue, relay))


                respawns = 0
                frontend = await spawn_frontend(binary, frontend_args, frontend_socket)
                while True:
                    detach = asyncio.create_task(
                        relay.detached_for(FRONTEND_DETACH_GRACE_SECS)
                    )
                    waiters = [
                        asyncio.create_task(frontend.wait()),
                        asyncio.create_task(backend.wait()),
                        asyncio.create_task(stop.wait()),
                        detach,
                        relay.reader,
                        consumer,
                    ]
                    done, _ = await asyncio.wait(
                        waiters, return_when=asyncio.FIRST_COMPLETED
                    )
                    for task in waiters[:4]:
                        task.cancel()
                    await asyncio.gather(*waiters[:4], return_exceptions=True)
                    if relay.reader in done and backend.returncode is None:
                        # Do not attach a second app-server to a live conversation.
                        # A broken ownership connection is explicit and recoverable
                        # with normal CM restart/resume; queued wakes stay durable.
                        raise RuntimeError("Codex native ownership connection closed")
                    if consumer in done:
                        await consumer
                        raise RuntimeError("Codex native notification consumer stopped")
                    if (
                        backend.returncode is not None
                        and frontend.returncode is None
                        and not stop.is_set()
                    ):
                        raise RuntimeError(f"Codex app-server exited; see {log_path}")
                    if stop.is_set() or backend.returncode is not None:
                        return frontend.returncode or 0
                    stranded = detach in done or (
                        frontend.returncode is not None
                        and relay.attachment.exit_followed_detach()
                    )
                    if not stranded:
                        # The operator quit the terminal while it was attached.
                        return frontend.returncode or 0
                    respawns += 1
                    if respawns > FRONTEND_RESPAWN_LIMIT:
                        raise RuntimeError(
                            "Codex terminal frontend kept detaching from its CM relay; see "
                            f"{log_path}"
                        )
                    print(
                        f"CM native Codex launcher: terminal frontend detached "
                        f"(relaunch {respawns}/{FRONTEND_RESPAWN_LIMIT}); app-server thread kept",
                        file=sys.stderr,
                    )
                    await terminate(frontend)
                    relay.attachment.detached()
                    frontend = await spawn_frontend(binary, frontend_args, frontend_socket)
        finally:
            if consumer:
                consumer.cancel()
                with suppress(asyncio.CancelledError):
                    await consumer
            await terminate(frontend)
            if relay:
                await relay.close()
            if backend and backend.stdin:
                backend.stdin.close()
            await terminate(backend)
            os.close(log_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session-uid", required=True)
    parser.add_argument("--cm-env", required=True)
    parser.add_argument("codex_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.codex_args[:1] == ["--"]:
        args.codex_args.pop(0)
    try:
        return asyncio.run(launch(args))
    except Exception as exc:  # noqa: BLE001 - CLI boundary reports failure after owned-process cleanup
        print(f"CM native Codex launcher: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
