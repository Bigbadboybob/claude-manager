"""Render root Antigravity transcript messages; completion comes from hooks."""
from __future__ import annotations

import json
from datetime import datetime

from .types import Message, Role, format_cursor


def render_message(row):
    if not isinstance(row, dict) or row.get("status") != "DONE":
        return None
    kind = (row.get("source"), row.get("type"))
    if kind == ("USER_EXPLICIT", "USER_INPUT"):
        role = Role.USER
    elif kind == ("MODEL", "PLANNER_RESPONSE"):
        role = Role.ASSISTANT
    else:
        return None
    content = row.get("content")
    if not isinstance(content, str) or not content.strip():
        return None
    if role == Role.USER and "<USER_REQUEST>" in content and "</USER_REQUEST>" in content:
        content = content.split("<USER_REQUEST>", 1)[1].split("</USER_REQUEST>", 1)[0].strip()
    try:
        ts = datetime.fromisoformat(row.get("created_at", "").replace("Z", "+00:00")).timestamp()
    except (ValueError, TypeError, AttributeError, OverflowError):
        ts = 0.0
    return Message(role=role, content=content, ts=ts)


def parse_lines(contents, start_offset, limit, generation):
    messages = []
    offset = start_offset
    for index, line in enumerate(contents.splitlines()[start_offset:], start_offset):
        if len(messages) >= limit:
            break
        offset = index + 1
        try:
            message = render_message(json.loads(line))
        except (ValueError, TypeError):
            continue
        if message is not None:
            messages.append(message)
    return messages, format_cursor(generation, offset)


def read_messages(path, generation, since, limit=20):
    from . import stream
    return stream.read_messages(path, generation, since, limit, render_message)
