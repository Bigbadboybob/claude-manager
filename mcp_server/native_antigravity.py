"""Native Antigravity wake delivery via the launched CLI's local agent API.

The daemon authenticates this child and the bound root for every submission.
The returned CSRF value is CLI-local, never a Google OAuth credential, and is
never stored in queue receipts or diagnostics.
"""

from __future__ import annotations

import asyncio
import os
from contextlib import suppress

from mcp_server import control_client
from mcp_server.notifications import NotSubmitted, Queue, consume_supervised, transcript_observed


class AntigravityAdapter:
    engine = "antigravity"
    adapter_name = "antigravity-agentapi-v1"

    def __init__(self, uid):
        self.uid = uid
        self.bound = None

    def identity(self):
        return {"session_uid": self.uid, "adapter": self.adapter_name, **(self.bound or {})}

    async def _route(self):
        return await asyncio.to_thread(
            control_client.call, "session.agent_report",
            {"session_uid": self.uid, "kind": "antigravity_transport"}, timeout=3,
        )

    @staticmethod
    def _binding(route):
        return {key: route[key] for key in ("conversation_id", "transcript_path", "generation", "root_pid", "root_start")}

    async def diagnostics(self, _events):
        try:
            route = await self._route()
            self.bound = self._binding(route)
            return {}
        except (control_client.ControlError, control_client.TransportError, KeyError):
            self.bound = None
            return {"blocked": "unverified_antigravity_binding"}

    async def observed(self, event):
        binding = event.get("binding") or {}
        if binding.get("adapter") != self.adapter_name or not binding.get("conversation_id"):
            return False
        return await asyncio.to_thread(
            transcript_observed, binding.get("transcript_path"), self.engine,
            event["marker"], binding,
        )

    async def send(self, event):
        try:
            route = await self._route()
            binding = self._binding(route)
        except (control_client.ControlError, control_client.TransportError, KeyError) as exc:
            raise NotSubmitted() from exc
        if any(event.get("binding", {}).get(k) != v for k, v in binding.items()):
            raise NotSubmitted()
        pid, start = binding["root_pid"], binding["root_start"]
        try:
            # Pin the already-verified executable, so pathname replacement
            # cannot change which CLI is executed after the daemon check.
            with open(f"/proc/{pid}/stat") as stream:
                stat = stream.read().rsplit(") ", 1)[1].split()
            if int(stat[19]) != start:
                raise NotSubmitted()
            fd = os.open(f"/proc/{pid}/exe", os.O_RDONLY)
        except (OSError, IndexError, ValueError) as exc:
            raise NotSubmitted() from exc
        try:
            with open(f"/proc/{pid}/stat") as stream:
                if int(stream.read().rsplit(") ", 1)[1].split()[19]) != start:
                    raise NotSubmitted()
            # Do not copy inherited credentials into a helper environment.
            env = {k: os.environ[k] for k in ("HOME", "PATH", "LANG", "LC_ALL", "TMPDIR")
                   if k in os.environ}
            env["AGY_CLI_DISABLE_AUTO_UPDATE"] = "true"
            env["ANTIGRAVITY_LS_ADDRESS"] = f"localhost:{route['port']}"
            env["ANTIGRAVITY_CSRF_TOKEN"] = route["csrf"]
            try:
                process = await asyncio.create_subprocess_exec(
                    f"/proc/self/fd/{fd}", "agentapi", "send-message",
                    binding["conversation_id"], event["text"], env=env, pass_fds=(fd,),
                    stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL,
                    stderr=asyncio.subprocess.DEVNULL,
                )
            except OSError as exc:
                raise NotSubmitted() from exc
            try:
                code = await asyncio.wait_for(process.wait(), 10)
            finally:
                if process.returncode is None:
                    with suppress(ProcessLookupError):
                        process.kill()
                    await process.wait()
            if code != 0:
                raise RuntimeError("agentapi did not confirm submission")
            return {"kind": "agentapi_accepted"}
        finally:
            os.close(fd)


async def run():
    queue = Queue.own()
    await consume_supervised(queue, AntigravityAdapter(queue.uid))
