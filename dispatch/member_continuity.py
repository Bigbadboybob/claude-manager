"""S6 C3 member messaging and explicit handover, independently disabled.

The API owns route revisions. Daemons publish its complete projection through
the messaging coordinator; participant-authored names cannot change a route.
Handover decisions record responsibility separately from immutable attribution.
"""
from __future__ import annotations

import os
import json

CAPABILITY = 'member_continuity_v1'


def enabled() -> bool:
    return os.environ.get('CM_MEMBER_CONTINUITY', 'off').strip().lower() == 'on'


async def require_compatible(conn):
    if not enabled():
        return
    from dispatch import member_consumers, org_db
    if not member_consumers.enabled():
        raise org_db._err(409, 'member_continuity_unsupported',
                          'CM_MEMBER_CONTINUITY=on requires CM_MEMBER_CONSUMERS=on')
    missing = await conn.fetchval("""SELECT daemon_id FROM org_daemons
        WHERE NOT ($1=ANY(capabilities)) ORDER BY daemon_id LIMIT 1""", CAPABILITY)
    if missing:
        raise org_db._err(409, 'member_continuity_unsupported',
                          f'CM_MEMBER_CONTINUITY=on requires {CAPABILITY} on every daemon; {missing} is missing it')


async def projection(pool):
    """One complete API-authored projection, fenced by a durable revision.

    OFF emits nothing on an unactivated database. A disable after activation
    publishes a newer disabled projection so replicas stop using stale routes.
    Repeated heartbeats and API restarts reuse the same revision and payload.
    """
    from dispatch import org_db
    async with pool.acquire() as conn, conn.transaction():
        if not enabled() and not await conn.fetchval(
                'SELECT 1 FROM member_continuity_projection WHERE singleton'):
            return None
        await org_db._lock(conn)
        if enabled():
            await require_compatible(conn)
        await conn.execute('INSERT INTO member_continuity_projection(singleton) VALUES(true) ON CONFLICT DO NOTHING')
        current = await conn.fetchrow('SELECT * FROM member_continuity_projection WHERE singleton FOR UPDATE')
        payload = {'enabled': enabled(), 'members': []}
        if enabled():
            rows = await conn.fetch("""SELECT m.id,m.org_id,m.handle,m.status,i.id AS occupancy_id,
                i.pid,i.occupancy_generation,
                coalesce((SELECT jsonb_agg(a.alias ORDER BY a.alias) FROM member_aliases a
                           WHERE a.member_id=m.id),'[]'::jsonb) AS aliases,
                coalesce((SELECT jsonb_agg(DISTINCT h.pid ORDER BY h.pid) FROM incarnations h
                           WHERE h.member_id=m.id AND h.role='main'),'[]'::jsonb) AS main_history,
                coalesce((SELECT jsonb_agg(DISTINCT f.pid ORDER BY f.pid) FROM org_session_facts f
                           WHERE f.member_id=m.id),'[]'::jsonb) AS participants
                FROM members m LEFT JOIN incarnations i ON i.member_id=m.id
                    AND i.role='main' AND i.ended_at IS NULL ORDER BY m.org_id,m.id""")
            for raw in rows:
                record = dict(raw)
                if record['status'] in ('retired', 'suspended'):
                    record['pid'] = None
                payload['members'].append(record)
        # Normalize before comparison because PostgreSQL jsonb ignores object
        # key order; all arrays above use stable order as well.
        payload = json.loads(json.dumps(payload, sort_keys=True))
        revision = current['revision']
        if payload != current['payload']:
            revision = await conn.fetchval("""UPDATE member_continuity_projection
                SET revision=revision+1,payload=$1 WHERE singleton RETURNING revision""", payload)
        return {'revision': revision, **payload}
