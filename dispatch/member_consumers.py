"""S6 C2 main-seat consumers, enabled together by one API-side switch.

Bindings are captured even while the switch is off, without changing public
behavior. Only a main session binds a seat: an assistant's delegated work
continues to belong to that assistant. Occupancy transactions materialize a
replacement under task -> board locks, so every existing SQL consumer sees
the same identity and no reader has to infer authority from stale PID history.
"""
from __future__ import annotations

import os

BACKFILL = '051_member_consumer_bindings'
BOARD_FIELDS = ('orchestrator_pid', 'steward_pid', 'gate_editors', 'waiver_grantors')


def enabled() -> bool:
    return os.environ.get('CM_MEMBER_CONSUMERS', 'off').strip().lower() == 'on'


async def require_compatible(conn):
    """Fail before changing a seat if an enrolled daemon cannot maintain it."""
    if not enabled():
        return
    missing = await conn.fetchval("""SELECT daemon_id FROM org_daemons
        WHERE NOT ('occupancy_v1'=ANY(capabilities)) ORDER BY daemon_id LIMIT 1""")
    if missing:
        from dispatch import org_db
        raise org_db._err(409, 'member_consumers_unsupported',
                          f'CM_MEMBER_CONSUMERS=on requires occupancy_v1 on every daemon; {missing} is missing it')


async def actor_is_main(conn, pid: str, member_id: str | None) -> bool:
    if not enabled() or not member_id:
        return False
    return bool(await conn.fetchval("""SELECT 1 FROM incarnations
        WHERE member_id=$1 AND pid=$2 AND role='main' AND ended_at IS NULL""", member_id, pid))


def grantor_allowed(board: dict, member_id: str | None) -> bool:
    return bool(enabled() and member_id and member_id in
                (board.get('consumer_bindings', {}).get('waiver_grantors') or {}).values())
