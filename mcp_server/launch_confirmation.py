"""Shared launch receipt polling for blocking calls and background monitors."""

import asyncio
import time

from mcp_server import control_client


async def await_launch_confirmation(
    session_uid: str,
    receipt: dict,
    *,
    socket_path,
    timeout_s: float = 360.0,
    interval: float = 0.5,
) -> dict:
    """Poll the receipt on the exact daemon that spawned this process.

    A missing/replaced receipt (including brain adoption) is not confirmation.
    The MCP layer never re-pastes or retries an ambiguous Enter.
    """
    receipt = dict(receipt)
    receipt_id = receipt.get("id")
    deadline = time.monotonic() + timeout_s

    def failed(reason: str) -> dict:
        return {
            **receipt,
            "status": "unconfirmed",
            "submitted": False,
            "confirmed_by": None,
            "reason": reason,
        }

    if not receipt_id:
        return failed("invalid_confirmation_receipt")
    while True:
        if (
            receipt.get("status") in ("confirmed", "delivered")
            and receipt.get("submitted") is True
        ):
            return receipt
        if receipt.get("status") == "unconfirmed":
            return {**receipt, "submitted": False}
        if receipt.get("status") != "pending":
            return failed("invalid_confirmation_receipt")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return failed("confirmation_timeout")
        try:
            resolved = await asyncio.to_thread(
                control_client.call,
                "resolve_authorized_session",
                {"session_uid": session_uid},
                socket_path=socket_path,
                timeout=min(5.0, remaining),
            )
        except control_client.TransportError:
            # A loaded/restarting daemon can miss one short poll. Preserve
            # the obligation until the overall deadline, without re-sending.
            await asyncio.sleep(min(interval, max(0.0, deadline - time.monotonic())))
            continue
        except control_client.ControlError as exc:
            if exc.code in ("conflict", "internal", "busy"):
                await asyncio.sleep(
                    min(interval, max(0.0, deadline - time.monotonic()))
                )
                continue
            return failed("confirmation_unavailable")
        if not isinstance(resolved, dict) or resolved.get("state") == "exited":
            result = failed("session_gone")
            failure = resolved.get("startup_failure") if isinstance(resolved, dict) else None
            # Exact receipt binding; an older incarnation's tombstone is not
            # evidence for this launch. This is content-free daemon metadata.
            if isinstance(failure, dict) and failure.get("receipt_id") == receipt_id:
                result["startup_failure"] = failure
            return result
        current = resolved.get("prompt_delivery")
        if not isinstance(current, dict) or current.get("id") != receipt_id:
            try:
                durable = await asyncio.to_thread(
                    control_client.call, "session.input_receipt",
                    {"session_uid": session_uid, "delivery_id": receipt_id},
                    socket_path=socket_path, timeout=min(5.0, remaining),
                )
            except (control_client.TransportError, control_client.ControlError):
                return failed("confirmation_lost_or_session_replaced")
            if (not isinstance(durable, dict) or durable.get("id") != receipt_id
                    or durable.get("session_uid") != session_uid
                    or durable.get("status") not in ("uncertain", "written", "resolved", "not_sent")):
                return failed("confirmation_lost_or_session_replaced")
            reason = ("input_uncertain" if durable.get("status") == "uncertain"
                      else "pty_write_not_engine_confirmed")
            return {**failed(reason), "input_delivery": durable}
        receipt = dict(current)
        if receipt.get("status") == "pending":
            await asyncio.sleep(min(interval, max(0.0, deadline - time.monotonic())))
