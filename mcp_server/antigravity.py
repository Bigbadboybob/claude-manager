"""Antigravity transport compatibility, without any credential access."""

from contextlib import asynccontextmanager

import anyio
from mcp import types
from mcp.shared.message import SessionMessage


@asynccontextmanager
async def discover_fallback(read_stream, write_stream):
    """The SDK validates unknown requests as -32602; agy needs -32601 to
    fall back from server/discover to the supported initialize protocol.
    Keep this ahead of SDK validation, including behind the CM proxy.
    """
    send, receive = anyio.create_memory_object_stream(0)

    async def forward():
        async with send:
            async for message in read_stream:
                request = None if isinstance(message, Exception) else message.message.root
                if isinstance(request, types.JSONRPCRequest) and request.method == "server/discover":
                    await write_stream.send(SessionMessage(types.JSONRPCMessage(
                        types.JSONRPCError(jsonrpc="2.0", id=request.id,
                                           error=types.ErrorData(code=-32601, message="Method not found"))
                    )))
                else:
                    await send.send(message)

    async with anyio.create_task_group() as group:
        group.start_soon(forward)
        try:
            yield receive
        finally:
            group.cancel_scope.cancel()
