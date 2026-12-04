"""One-use, journaled model overrides for CM's guarded native capacity fork."""

from __future__ import annotations

import asyncio
import hashlib
import json
import time
from pathlib import Path

from mcp_server.notifications import atomic_write


class CapacityFork:
    def __init__(self, queue, clock=time.time):
        self.queue = queue
        self.clock = clock
        self.armed = None
        self.inflight = {}

    def path(self, request_id):
        name = hashlib.sha256(request_id.encode()).hexdigest()
        return self.queue.path / ("capacity-fork-" + name + ".receipt")

    def read(self, request_id):
        path = self.path(request_id)
        try:
            if path.stat().st_size > 65536:
                raise ValueError("capacity receipt exceeds limit")
            return json.loads(path.read_text())
        except FileNotFoundError:
            return None

    @staticmethod
    def valid_boundary(identity, relay):
        thread = relay.state.threads.get(identity["thread_id"])
        state = relay.state.snapshot()
        background = state.get("background", {})
        return (relay.ready.is_set() and not relay.selecting and relay.state_enabled
                and (relay.thread or {}).get("id") == identity["thread_id"]
                and thread and thread.last_status == "failed"
                and thread.error_kind in {"serverOverloaded", "other"}
                and not thread.retrying and thread.ended_at == identity["failure_at"]
                and type(identity["relay_turn_seq"]) is int
                and relay.state.turn_seq == identity["relay_turn_seq"]
                and not state.get("pending_requests") and not state.get("child_active")
                and background.get("complete") and not background.get("jobs")
                and not background.get("crons")
                and not any(method in {"turn/start", "thread/fork", "thread/resume"}
                            for method, _ in relay.requests.values()))

    def request(self, request, relay):
        request_id = request.get("request_id")
        if not isinstance(request_id, str) or not 0 < len(request_id) <= 200:
            return {"status": "refused", "reason": "invalid_request_id"}
        action = request.get("action")
        identity = {k: request.get(k) for k in (
            "request_id", "session_uid", "pid", "incarnation", "thread_id", "model",
            "turn_seq", "relay_turn_seq", "failure_at",
            "receipt_path",
        )}
        if identity["session_uid"] != self.queue.uid:
            return {"status": "refused", "reason": "session_changed"}
        saved = self.read(request_id)
        if saved is not None:
            if saved.get("identity") != identity:
                return {"status": "refused", "reason": "request_id_conflict"}
            if action == "cancel" and saved["status"] == "armed":
                saved["status"] = "cancelled"
                atomic_write(self.path(request_id), saved)
                if self.armed and self.armed["identity"] == identity:
                    self.armed = None
            # Never re-arm a consumed, cancelled or uncertain request.
            return saved
        if action != "arm":
            return {"status": "missing"}
        model = identity["model"]
        if not isinstance(model, str) or not model or len(model) > 128:
            return {"status": "refused", "reason": "invalid_model"}
        if not self.valid_boundary(identity, relay):
            return {"status": "refused", "reason": "failed_boundary_changed",
                    "observed_relay_turn_seq": relay.state.turn_seq}
        if self.armed is not None:
            return {"status": "refused", "reason": "another_override_armed"}
        record = {"identity": identity, "status": "armed", "expires_at": self.clock() + 30}
        atomic_write(self.path(request_id), record)
        self.armed = record
        return record

    async def prepare(self, request_id, params, relay):
        record = self.armed
        if (not record or params.get("ephemeral")
                or params.get("threadId") != record["identity"]["thread_id"]):
            return params
        self.armed = None
        if self.clock() > record["expires_at"]:
            record["status"] = "expired"
            atomic_write(self.path(record["identity"]["request_id"]), record)
            return params
        # A lost arm acknowledgement must not change a later manual /fork.
        # The daemon journals successful command submission while still under
        # its input guard. Wait briefly for that write, never infer it from UI.
        deadline = asyncio.get_running_loop().time() + 2
        while True:
            try:
                path = Path(record["identity"]["receipt_path"])
                if path.stat().st_size > 65536:
                    raise ValueError("daemon recovery receipt exceeds limit")
                receipt = json.loads(path.read_text())
            except (OSError, ValueError, TypeError):
                receipt = {}
            matched = (receipt.get("model_request_id") == record["identity"]["request_id"]
                       and receipt.get("requested_model") == record["identity"]["model"]
                       and receipt.get("turn_seq") == record["identity"]["turn_seq"]
                       and receipt.get("relay_turn_seq") == record["identity"]["relay_turn_seq"]
                       and receipt.get("failure_at") == record["identity"]["failure_at"]
                       and receipt.get("model_phase") == "armed")
            if matched and receipt.get("phase") == "submitted":
                break
            if (not matched or receipt.get("phase") != "claimed"
                    or asyncio.get_running_loop().time() >= deadline):
                record.update(status="cancelled", reason="command_submission_not_proven")
                atomic_write(self.path(record["identity"]["request_id"]), record)
                return params
            await asyncio.sleep(0.01)
        # Persist consumption BEFORE the backend write. A dropped transport
        # can never reapply the override to an unrelated later fork.
        if not self.valid_boundary(record["identity"], relay):
            record.update(status="cancelled", reason="failed_boundary_changed")
            atomic_write(self.path(record["identity"]["request_id"]), record)
            return params
        record["status"] = "submitted"
        atomic_write(self.path(record["identity"]["request_id"]), record)
        self.inflight[request_id] = record
        return {**params, "model": record["identity"]["model"]}

    def complete(self, request_id, message, relay):
        record = self.inflight.pop(request_id, None)
        if record is None:
            return
        result = message.get("result", {})
        thread = result.get("thread", {})
        expected = record["identity"]["model"]
        if (result.get("model") == expected and thread.get("id")
                and thread["id"] != record["identity"]["thread_id"]):
            record.update(status="confirmed", model=expected, thread_id=thread["id"],
                          transcript_path=thread.get("path"))
            relay.launch_model = expected
        else:
            record.update(status="uncertain", reason="fork_model_not_confirmed")
        atomic_write(self.path(record["identity"]["request_id"]), record)
