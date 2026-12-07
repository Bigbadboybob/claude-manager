"""S6 C3 member messaging and explicit handover, independently disabled.

The API owns route revisions. Daemons publish its complete projection through
the messaging coordinator; participant-authored names cannot change a route.
Handover decisions record responsibility separately from immutable attribution.
"""
from __future__ import annotations

import json
import os

CAPABILITY = 'member_continuity_v1'


def enabled() -> bool:
    return os.environ.get('CM_MEMBER_CONTINUITY', 'off').strip().lower() == 'on'


async def require_compatible(conn):
    if not enabled():
        return
    message = await incompatibility(conn)
    if message:
        from dispatch import org_db
        raise org_db._err(409, 'member_continuity_unsupported', message)


async def incompatibility(conn):
    from dispatch import member_consumers
    if not member_consumers.enabled():
        return 'CM_MEMBER_CONTINUITY=on requires CM_MEMBER_CONSUMERS=on'
    missing = await conn.fetchval("""SELECT daemon_id FROM org_daemons
        WHERE NOT ($1=ANY(capabilities)) ORDER BY daemon_id LIMIT 1""", CAPABILITY)
    if missing:
        return f'CM_MEMBER_CONTINUITY=on requires {CAPABILITY} on every daemon; {missing} is missing it'
    return None


async def unavailable(pool):
    """Keep delivery replies usable without asserting fleet compatibility."""
    try:
        async with pool.acquire(timeout=1) as conn:
            revision = await conn.fetchval('SELECT revision FROM member_continuity_projection WHERE singleton', timeout=1)
    except Exception:  # noqa: BLE001
        revision = None
    return {'unavailable': True, 'revision': revision or 0}


async def projection(pool, *, daemon_id=None, facts=()):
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
        active = enabled() and await incompatibility(conn) is None
        if active:
            await ingest_facts_locked(conn, daemon_id, facts)
        await conn.execute('INSERT INTO member_continuity_projection(singleton) VALUES(true) ON CONFLICT DO NOTHING')
        current = await conn.fetchrow('SELECT * FROM member_continuity_projection WHERE singleton FOR UPDATE')
        payload = {'enabled': active, 'members': []}
        if active:
            rows = await conn.fetch("""SELECT m.id,m.org_id,m.handle,m.status,i.id AS occupancy_id,
                i.pid,i.occupancy_generation,
                (SELECT f.resources->'channel_follows' FROM member_continuity_facts f
                    JOIN incarnations h ON h.id=f.occupancy_id AND h.member_id=m.id AND h.role='main'
                    WHERE f.resources ? 'channel_follows'
                    ORDER BY h.occupancy_generation DESC,f.reported_at DESC LIMIT 1) AS channel_follows,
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


async def ingest_facts_locked(conn, daemon_id, facts):
    """Accept bounded daemon facts only for its current API-known incarnation."""
    if not daemon_id:
        return
    for fact in (facts or ())[:1000]:
        if not isinstance(fact, dict):
            continue
        pid = fact.get('pid')
        if not isinstance(pid, str) or not pid.startswith(f'agent:{daemon_id}:'):
            continue
        occupancy_id = fact.get('occupancy_id')
        if type(occupancy_id) is not int or occupancy_id <= 0:
            continue
        incarnation = await conn.fetchrow("""SELECT * FROM incarnations WHERE pid=$1
            AND daemon_id=$2 AND id=$3 AND ended_at IS NULL""", pid, daemon_id, occupancy_id)
        resources = fact.get('resources')
        if not incarnation or not isinstance(resources, dict) or len(json.dumps(resources)) > 256_000:
            continue
        await conn.execute("""INSERT INTO member_continuity_facts(pid,daemon_id,session_uid,occupancy_id,resources)
            VALUES($1,$2,$3,$4,$5) ON CONFLICT(pid,occupancy_id) DO UPDATE SET
                resources=member_continuity_facts.resources||EXCLUDED.resources,reported_at=now()""",
            pid, daemon_id, incarnation['session_uid'], incarnation['id'], resources)


async def private_preferences(conn, daemon_id):
    """Only the successor's host receives peer/incoming-DM preference rules."""
    if not enabled():
        return []
    rows = await conn.fetch("""SELECT i.member_id,i.pid,i.id AS occupancy_id,
        (SELECT f.resources->'dm_follows' FROM member_continuity_facts f
            JOIN incarnations h ON h.id=f.occupancy_id AND h.member_id=i.member_id AND h.role='main'
            WHERE f.resources ? 'dm_follows' ORDER BY h.occupancy_generation DESC,f.reported_at DESC LIMIT 1) AS follows
        FROM incarnations i WHERE i.daemon_id=$1 AND i.role='main' AND i.ended_at IS NULL ORDER BY i.id""", daemon_id)
    return [dict(row) for row in rows]
