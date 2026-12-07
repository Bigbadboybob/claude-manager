"""S6 C2 main-seat consumers, enabled together by one API-side switch.

Bindings are captured even while the switch is off, without changing public
behavior. Only a main session binds a seat: an assistant's delegated work
continues to belong to that assistant. Occupancy transactions materialize a
replacement under task -> board locks, so every existing SQL consumer sees
the same identity and no reader has to infer authority from stale PID history.
"""
from __future__ import annotations

import os
from datetime import timedelta

BACKFILL = '051_member_consumer_bindings'
BOARD_FIELDS = ('orchestrator_pid', 'steward_pid', 'gate_editors', 'waiver_grantors')


def enabled() -> bool:
    return os.environ.get('CM_MEMBER_CONSUMERS', 'off').strip().lower() == 'on'


async def lock_member(conn, member_id: str):
    if enabled():
        await conn.execute("SELECT pg_advisory_xact_lock(hashtext('cm_member_consumers'),hashtext($1))", member_id)


async def inferred_orchestrator(conn, row):
    """Resolve the selected root-task session through its durable main row."""
    if not enabled() or row is None:
        return dict(row) if row else None
    member_id = await conn.fetchval("""SELECT member_id FROM incarnations
        WHERE pid=$1 AND role='main' ORDER BY id DESC LIMIT 1""", row['pid'])
    if not member_id:
        return dict(row)
    main = await conn.fetchrow("""SELECT i.*,m.handle FROM incarnations i JOIN members m ON m.id=i.member_id
        WHERE i.member_id=$1 AND i.role='main' AND i.ended_at IS NULL""", member_id)
    if not main:
        return None
    state = await conn.fetchrow('SELECT * FROM session_states WHERE pid=$1', main['pid'])
    if state:
        return dict(state)
    from dispatch import items_db
    return {'pid': main['pid'], 'daemon_id': main['daemon_id'], 'session_uid': main['session_uid'],
            'name': main['handle'], 'state': 'unknown', 'state_since': None, 'reported_done': False,
            'exited_at': None, 'reported_at': items_db.utcnow()-timedelta(seconds=items_db.STATE_FRESH_S+1)}


async def capture_inferred_locked(conn, pid: str):
    """Bind the inferred seat before closing its main, while task/member locks hold."""
    if not enabled():
        return
    member_id = await conn.fetchval("SELECT member_id FROM incarnations WHERE pid=$1 AND role='main' AND ended_at IS NULL", pid)
    if not member_id:
        return
    boards = await conn.fetch("""SELECT b.*,coalesce(t.coordinator_task_id,b.root_task_id) AS consumer_anchor
        FROM boards b LEFT JOIN initiatives t ON t.id=b.initiative_id
        WHERE b.orchestrator_pid IS NULL AND EXISTS(
            SELECT 1 FROM session_states s JOIN incarnations i ON i.pid=s.pid
             WHERE i.role='main' AND i.member_id=$1
               AND s.task_id=coalesce(t.coordinator_task_id,b.root_task_id))
        ORDER BY b.id FOR UPDATE OF b""", member_id)
    for board in boards:
        # Authority belongs to the main binding even after its process dies
        # or its last report goes stale. Prefer a bound main over unrelated
        # task workers; do not require a deliverable session to capture it.
        selected = await conn.fetchrow("""SELECT s.pid FROM session_states s
            JOIN incarnations i ON i.pid=s.pid AND i.role='main'
            WHERE s.task_id=$1 AND coalesce(s.engine,'')<>'bash'
            ORDER BY (i.ended_at IS NULL) DESC,i.id DESC LIMIT 1""", board['consumer_anchor'])
        selected_member = await conn.fetchval("""SELECT member_id FROM incarnations
            WHERE pid=$1 AND role='main' ORDER BY id DESC LIMIT 1""", selected['pid']) if selected else None
        if selected_member == member_id:
            await conn.execute('UPDATE boards SET orchestrator_pid=$2 WHERE id=$1', board['id'], pid)
            await conn.execute("""INSERT INTO item_events(board_id,actor_pid,type,new,reason)
                VALUES($1,'owner','authority_bound',$2,'inferred member orchestration')""", board['id'], {'orchestrator_pid': pid})


async def join_identity(conn, pid: str) -> tuple[str, str | None]:
    """Under task lock, bind a requested main and re-read it under member lock."""
    if not enabled():
        return pid, None
    member_id = await conn.fetchval("""SELECT member_id FROM incarnations WHERE pid=$1
        AND role='main' ORDER BY (ended_at IS NULL) DESC,id DESC LIMIT 1""", pid)
    assistant = await conn.fetchval("SELECT 1 FROM incarnations WHERE pid=$1 AND role='assistant' AND ended_at IS NULL", pid)
    if not member_id or assistant:
        return pid, None
    await lock_member(conn, member_id)
    current = await conn.fetchval("""SELECT pid FROM incarnations WHERE member_id=$1
        AND role='main' AND ended_at IS NULL""", member_id)
    return current or f'member:{member_id}', member_id


async def resolve_reopened(conn, tx):
    """Resolve revived holds at the common write sink; closed reads stay historical."""
    if not enabled() or not tx.dirty:
        return
    candidates = {it.id: it for n, it in tx.items.items()
                  if n in tx.dirty and it.id and it.closed_at is None
                  and it.archived_at is None and it.link_archived_at is None}
    if not candidates:
        return
    closed = await conn.fetch("""SELECT id FROM items WHERE id=ANY($1::bigint[])
        AND (closed_at IS NOT NULL OR archived_at IS NOT NULL OR link_archived_at IS NOT NULL)""", list(candidates))
    for row in closed:
        it = candidates[row['id']]
        merged = {}
        moves = {}
        for source in it.holders:
            h = dict(source)
            member_id = h.get('_main_member_id')
            if member_id:
                main = await conn.fetchrow("""SELECT i.*,coalesce(s.name,m.handle) AS name FROM incarnations i
                    JOIN members m ON m.id=i.member_id LEFT JOIN session_states s ON s.pid=i.pid
                    WHERE i.member_id=$1 AND i.role='main' AND i.ended_at IS NULL""", member_id)
                h.update(pid=main['pid'] if main else f'member:{member_id}', member_id=member_id)
                if main:
                    h.update(daemon_id=main['daemon_id'],session_uid=main['session_uid'],name=main['name'])
                moves[source['pid']] = {'pid': h['pid'], 'daemon_id': h.get('daemon_id'),
                    'session_uid': h.get('session_uid'), 'main_member_id': member_id}
            prior = merged.setdefault(h['pid'], h)
            if h.get('role') == 'owner':
                prior['role'] = 'owner'
        updated = list(merged.values())
        # Match each outbox source once, before any destinations are applied.
        # A successor may occupy a different member's historical source PID.
        push_moves = [(push, moves[push['pid']]) for push in tx.pushes
                      if push.get('n') == it.n and push['pid'] in moves]
        for push, destination in push_moves:
            push.update(destination)
        if updated != it.holders:
            it.holders = updated
            tx.holders_changed.add(it.n)
            tx._event(it, 'holder_rebound', new={'holders': [h['pid'] for h in updated]}, reason='member main resolved on reopen')
        # BoardTx computed these before resolving the historical holds. Use
        # the final owner object, including a promotion made by this write.
        # Closed items have no live grant, so reopening an unchanged owner
        # also needs to restore its launch grant through the normal rules.
        owner = next((h for h in updated if h.get('role') == 'owner'), None)
        changes = [(n, old, new) for n, old, new in tx.owner_changes if n == it.n]
        tx.owner_changes = [(n, old, new) for n, old, new in tx.owner_changes if n != it.n]
        if changes or owner:
            tx.owner_changes.append((it.n, changes[0][1] if changes else None, owner))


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


async def backfill(pool):
    """One atomic, marker-gated metadata pass, with no behavioral switch.

    Main history is usable only when the row existed when a hold, push or
    grant was recorded. It must not convert a later assistant delegation
    into an inherited hold. Board authority requires a confirmed current main.
    """
    from dispatch import org_db
    async with pool.acquire() as conn:
        if await conn.fetchval('SELECT 1 FROM migrations_applied WHERE name=$1', BACKFILL):
            return
        async with conn.transaction():
            await org_db._lock(conn)
            await conn.fetchrow("""WITH marker AS (
                INSERT INTO migrations_applied(name) VALUES($1)
                ON CONFLICT DO NOTHING RETURNING name),
            holds AS (
                UPDATE item_holders h SET main_member_id=i.member_id FROM incarnations i
                 WHERE EXISTS(SELECT 1 FROM marker) AND h.main_member_id IS NULL
                   AND h.pid=i.pid AND i.role='main' AND i.started_at<=h.added_at
                   AND (i.ended_at IS NULL OR i.ended_at>=h.added_at)
                RETURNING h.item_id),
            pushes AS (
                UPDATE item_pushes p SET main_member_id=i.member_id,main_occupancy_id=i.id FROM incarnations i
                 WHERE EXISTS(SELECT 1 FROM marker) AND p.main_member_id IS NULL
                   AND p.kind<>'compute_lease' AND p.pid=i.pid AND i.role='main'
                   AND i.started_at<=p.created_at AND (i.ended_at IS NULL OR i.ended_at>=p.created_at)
                RETURNING p.id),
            grants AS (
                UPDATE item_grants g SET grantor_member_id=i.member_id FROM incarnations i
                 WHERE EXISTS(SELECT 1 FROM marker) AND g.grantor_member_id IS NULL
                   AND g.grantor_pid=i.pid AND i.role='main' AND i.started_at<=g.created_at
                   AND (i.ended_at IS NULL OR i.ended_at>=g.created_at)
                RETURNING g.id),
            launches AS (
                UPDATE launch_grants g SET main_member_id=i.member_id FROM incarnations i
                 WHERE EXISTS(SELECT 1 FROM marker) AND g.main_member_id IS NULL
                   AND g.pid=i.pid AND i.role='main' AND i.started_at<=g.granted_at
                   AND (i.ended_at IS NULL OR i.ended_at>=g.granted_at)
                RETURNING g.id),
            joins AS (
                UPDATE board_members b SET main_member_id=i.member_id FROM incarnations i
                 WHERE EXISTS(SELECT 1 FROM marker) AND b.main_member_id IS NULL
                   AND b.pid=i.pid AND i.role='main' AND i.started_at<=b.added_at
                   AND (i.ended_at IS NULL OR i.ended_at>=b.added_at)
                RETURNING b.pid),
            fields AS (
                SELECT b.id,v.field,v.pid,consumer_main_member(v.pid) AS member
                  FROM boards b CROSS JOIN LATERAL (
                    SELECT 'orchestrator_pid' AS field,b.orchestrator_pid AS pid
                    UNION ALL SELECT 'steward_pid',b.steward_pid
                    UNION ALL SELECT 'gate_editors',unnest(b.gate_editors)
                    UNION ALL SELECT 'waiver_grantors',unnest(b.waiver_grantors)) v
                 WHERE EXISTS(SELECT 1 FROM marker)),
            captures AS (
                SELECT id,field,jsonb_object_agg(pid,member) AS members FROM fields
                 WHERE member IS NOT NULL GROUP BY id,field),
            bindings AS (
                SELECT id,jsonb_object_agg(field,members) AS value FROM captures GROUP BY id),
            boards AS (
                UPDATE boards b SET consumer_bindings=x.value FROM bindings x
                 WHERE b.id=x.id AND b.consumer_bindings='{}'::jsonb RETURNING b.id)
            SELECT (SELECT count(*) FROM holds) AS holds,
                   (SELECT count(*) FROM pushes) AS pushes,
                   (SELECT count(*) FROM grants) AS grants,
                   (SELECT count(*) FROM launches) AS launches,
                   (SELECT count(*) FROM joins) AS joins,
                   (SELECT count(*) FROM boards) AS boards""", BACKFILL)


async def reconcile_member_locked(conn, member_id: str) -> dict:
    """Materialize one seat's consumers in its occupancy transaction.

    Caller owns the org/task advisory lock. Lock affected boards in UUID
    order before changing their holders, authority pointers or push routes.
    All SQL readers (including old clients) therefore see one committed
    replacement. Vacancy keeps the seat using an undeliverable member token.
    """
    if not enabled():
        return {'handed_back': [], 'kept': []}
    await lock_member(conn, member_id)
    await require_compatible(conn)
    main = await conn.fetchrow("""SELECT i.*,coalesce(s.name,m.handle) AS name
        FROM incarnations i JOIN members m ON m.id=i.member_id
        LEFT JOIN session_states s ON s.pid=i.pid
        WHERE i.member_id=$1 AND i.role='main' AND i.ended_at IS NULL""", member_id)
    if main:
        await capture_existing_main_locked(conn, member_id, main['pid'])
        await capture_inferred_locked(conn, main['pid'])
    pid = main['pid'] if main else f'member:{member_id}'
    daemon = main['daemon_id'] if main else None
    uid = main['session_uid'] if main else None
    boards = await conn.fetch("""SELECT b.* FROM boards b WHERE
        EXISTS (SELECT 1 FROM item_holders h JOIN items i ON i.id=h.item_id
                 WHERE i.board_id=b.id AND h.main_member_id=$1 AND h.pid<>$2 AND i.closed_at IS NULL)
        OR EXISTS (SELECT 1 FROM board_members j WHERE j.board_id=b.id AND j.main_member_id=$1 AND j.pid<>$2)
        OR EXISTS (SELECT 1 FROM item_pushes p WHERE p.board_id=b.id AND p.main_member_id=$1
                    AND (p.pid<>$2 OR p.main_occupancy_id IS DISTINCT FROM $3)
                    AND p.delivered_at IS NULL AND p.superseded_by IS NULL)
        OR EXISTS (SELECT 1 FROM jsonb_each(b.consumer_bindings) f,
                                jsonb_each_text(f.value) v WHERE v.value=$1 AND v.key<>$2)
        ORDER BY b.id FOR UPDATE""", member_id, pid, main['id'] if main else None)
    handed = []
    for raw_board in boards:
        board = dict(raw_board)
        bid = board['id']
        # A PID may have been reused by another member while consumers were
        # off. Resolve every bound key on this board together: deleting only
        # one member's source first can overwrite another member's old key.
        # Task lock keeps all main identities stable without taking member
        # locks out of order; acknowledgements never mutate these tables.
        holds = await conn.fetch("""SELECT h.*,i.number,
            coalesce(c.pid,'member:'||h.main_member_id) AS current_pid,
            coalesce(c.daemon_id,h.daemon_id) AS current_daemon,
            coalesce(c.session_uid,h.session_uid) AS current_uid,
            coalesce(s.name,m.handle) AS current_name
            FROM item_holders h JOIN items i ON i.id=h.item_id
            LEFT JOIN incarnations c ON c.member_id=h.main_member_id AND c.role='main' AND c.ended_at IS NULL
            LEFT JOIN session_states s ON s.pid=c.pid LEFT JOIN members m ON m.id=h.main_member_id
            WHERE i.board_id=$1 AND h.main_member_id IS NOT NULL
              AND h.pid<>coalesce(c.pid,'member:'||h.main_member_id)
              AND i.closed_at IS NULL AND i.archived_at IS NULL
              AND i.link_archived_at IS NULL ORDER BY i.id,h.pid FOR UPDATE OF h""", bid)
        for h in holds:
            await conn.execute('DELETE FROM item_holders WHERE item_id=$1 AND pid=$2', h['item_id'], h['pid'])
        for h in holds:
            await conn.execute("""INSERT INTO item_holders(item_id,pid,session_uid,daemon_id,name,
                added_at,role,member_id,via_member_id,attribution,main_member_id)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$8)
                ON CONFLICT(item_id,pid) DO UPDATE SET
                    role=CASE WHEN EXCLUDED.role='owner' THEN 'owner' ELSE coalesce(item_holders.role,EXCLUDED.role) END,
                    main_member_id=EXCLUDED.main_member_id,member_id=EXCLUDED.member_id,
                    added_at=least(item_holders.added_at,EXCLUDED.added_at)""",
                h['item_id'], h['current_pid'], h['current_uid'], h['current_daemon'], h['current_name'], h['added_at'], h['role'], h['main_member_id'],
                h['via_member_id'], h['attribution'])
            await conn.execute("""INSERT INTO item_events(board_id,item_id,item_number,actor_pid,type,prev,new,reason)
                VALUES($1,$2,$3,'owner','holder_rebound',$4,$5,'member main changed')""", bid, h['item_id'], h['number'],
                {'pid': h['pid'], 'member_id': h['main_member_id']},
                {'pid': h['current_pid'], 'member_id': h['main_member_id'], 'role': h['role']})
            if h['main_member_id'] == member_id:
                handed.append({'board': board['slug'], 'n': h['number'], 'role': h['role'], 'to': h['current_pid']})
        bindings = {field: dict(values) for field, values in board['consumer_bindings'].items()}
        bound_members = sorted({m for field in BOARD_FIELDS for m in bindings.get(field, {}).values()})
        targets = {m: f'member:{m}' for m in bound_members}
        for current in await conn.fetch("""SELECT member_id,pid FROM incarnations
            WHERE member_id=ANY($1::text[]) AND role='main' AND ended_at IS NULL""", bound_members):
            targets[current['member_id']] = current['pid']
        changed = {}
        for field in BOARD_FIELDS:
            bound = bindings.get(field, {})
            resolved = {targets[m]: m for m in bound.values()}
            if not bound or resolved == bound:
                continue
            if field in ('gate_editors', 'waiver_grantors'):
                changed[field] = sorted(({*board[field]} - set(bound)) | set(resolved))
            else:
                changed[field] = next(iter(resolved))
            bindings[field] = resolved
        if changed:
            cols = ', '.join(f'{key}=${i+3}' for i, key in enumerate(changed))
            await conn.execute(f'UPDATE boards SET consumer_bindings=$2,{cols},updated_at=now() WHERE id=$1',
                               bid, bindings, *changed.values())
            await conn.execute("""INSERT INTO item_events(board_id,actor_pid,type,new,reason)
                VALUES($1,'owner','authority_rebound',$2,'member main changed')""", bid, changed)
        joins = await conn.fetch("""SELECT j.*,coalesce(c.pid,'member:'||j.main_member_id) AS current_pid,
            c.daemon_id AS current_daemon,c.session_uid AS current_uid,coalesce(s.name,m.handle) AS current_name
            FROM board_members j LEFT JOIN incarnations c ON c.member_id=j.main_member_id
                AND c.role='main' AND c.ended_at IS NULL
            LEFT JOIN session_states s ON s.pid=c.pid LEFT JOIN members m ON m.id=j.main_member_id
            WHERE j.board_id=$1 AND j.main_member_id IS NOT NULL
              AND j.pid<>coalesce(c.pid,'member:'||j.main_member_id) ORDER BY j.pid""", bid)
        for join in joins:
            await conn.execute('DELETE FROM board_members WHERE board_id=$1 AND pid=$2', bid, join['pid'])
        for join in joins:
            await conn.execute("""INSERT INTO board_members(board_id,pid,name,session_uid,daemon_id,group_id,
                added_by,reason,added_at,main_member_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
                ON CONFLICT(board_id,pid) DO UPDATE SET main_member_id=EXCLUDED.main_member_id""",
                bid, join['current_pid'], join['current_name'], join['current_uid'], join['current_daemon'],
                join['group_id'], join['added_by'], join['reason'], join['added_at'], join['main_member_id'])
    # Launch scope follows an existing grant, never the act of becoming an
    # owner. Merge an already-present destination grant without broadening it.
    await conn.execute("""UPDATE launch_grants g SET revoked_at=now(),reason='member replacement merged existing grant'
        WHERE g.main_member_id=$1 AND g.pid<>$2 AND g.revoked_at IS NULL
          AND EXISTS(SELECT 1 FROM launch_grants x WHERE x.task_id=g.task_id AND x.pid=$2 AND x.revoked_at IS NULL)""", member_id, pid)
    await conn.execute("""UPDATE launch_grants SET pid=$2,daemon_id=$3,session_uid=$4
        WHERE main_member_id=$1 AND pid<>$2 AND revoked_at IS NULL""", member_id, pid, daemon, uid)
    if main:
        await _retarget_pushes(conn, member_id, main)
    return {'handed_back': handed, 'kept': []}


async def capture_existing_main_locked(conn, member_id: str, pid: str):
    """Bind retained work when an existing assistant becomes a new main.

    Capture metadata only, including while consumers are off. Do not steal
    a binding already belonging to another seat. The caller owns task lock;
    take board locks before touching board-owned rows.
    """
    boards = await conn.fetch("""SELECT b.* FROM boards b WHERE
        EXISTS(SELECT 1 FROM item_holders h JOIN items i ON i.id=h.item_id
                WHERE i.board_id=b.id AND h.pid=$1 AND h.main_member_id IS NULL)
        OR EXISTS(SELECT 1 FROM board_members j WHERE j.board_id=b.id AND j.pid=$1 AND j.main_member_id IS NULL)
        OR b.orchestrator_pid=$1 OR b.steward_pid=$1
        OR $1=ANY(b.gate_editors) OR $1=ANY(b.waiver_grantors)
        ORDER BY b.id FOR UPDATE""", pid)
    for board in boards:
        bindings = {field: dict(values) for field, values in board['consumer_bindings'].items()}
        for field in BOARD_FIELDS:
            values = board[field] if field in ('gate_editors', 'waiver_grantors') else [board[field]]
            if pid in values:
                bindings.setdefault(field, {}).setdefault(pid, member_id)
        if bindings != board['consumer_bindings']:
            await conn.execute('UPDATE boards SET consumer_bindings=$2 WHERE id=$1', board['id'], bindings)
        await conn.execute("""UPDATE item_holders h SET main_member_id=$3 FROM items i
            WHERE h.item_id=i.id AND i.board_id=$1 AND h.pid=$2 AND h.main_member_id IS NULL""", board['id'], pid, member_id)
        await conn.execute('UPDATE board_members SET main_member_id=$3 WHERE board_id=$1 AND pid=$2 AND main_member_id IS NULL',
                           board['id'], pid, member_id)
    await conn.execute("""UPDATE item_pushes SET main_member_id=$2,
        main_occupancy_id=(SELECT id FROM incarnations WHERE pid=$1 AND role='main' AND ended_at IS NULL)
        WHERE pid=$1 AND main_member_id IS NULL AND kind<>'compute_lease'""", pid, member_id)
    await conn.execute('UPDATE launch_grants SET main_member_id=$2 WHERE pid=$1 AND main_member_id IS NULL', pid, member_id)
    await conn.execute('UPDATE item_grants SET grantor_member_id=$2 WHERE grantor_pid=$1 AND grantor_member_id IS NULL', pid, member_id)


async def _retarget_pushes(conn, member_id, main):
    # A new delivery ID fences late acknowledgements from the old daemon,
    # including replacement on the SAME host. Keep the original outbox row
    # and immutable text/dedupe trail, linked to the successor delivery.
    rows = await conn.fetch("""SELECT * FROM item_pushes WHERE main_member_id=$1
        AND (pid<>$2 OR main_occupancy_id IS DISTINCT FROM $3)
        AND delivered_at IS NULL AND superseded_by IS NULL ORDER BY id FOR UPDATE""", member_id, main['pid'], main['id'])
    for push in rows:
        routed = await conn.fetchval("""INSERT INTO item_pushes(board_id,daemon_id,session_uid,pid,kind,text,
            dedupe,owner_alert,created_at,member_id,main_member_id,main_occupancy_id,item_id)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
            ON CONFLICT(dedupe) DO UPDATE SET dedupe=EXCLUDED.dedupe RETURNING id""",
            push['board_id'], main['daemon_id'], main['session_uid'], main['pid'], push['kind'], push['text'],
            f"main-route:{push['id']}:{main['id']}", push['owner_alert'], push['created_at'],
            push['member_id'], member_id, main['id'], push['item_id'])
        await conn.execute('UPDATE item_pushes SET superseded_by=$2 WHERE id=$1', push['id'], routed)


def delivery_filter(alias: str) -> str:
    if not enabled():
        return 'TRUE'
    from dispatch import member_continuity
    handover = (f" AND NOT EXISTS(SELECT 1 FROM member_handover_entries e WHERE e.kind='push' "
                f"AND e.resource_key={alias}.id::text AND e.disposition='pending')") if member_continuity.enabled() else ''
    return f"""(({alias}.main_member_id IS NULL OR EXISTS(
        SELECT 1 FROM incarnations i WHERE i.member_id={alias}.main_member_id
          AND i.role='main' AND i.ended_at IS NULL AND i.pid={alias}.pid AND i.id={alias}.main_occupancy_id
          AND EXISTS(SELECT 1 FROM session_states s WHERE s.pid=i.pid
                     AND s.exited_at IS NULL AND s.state<>'exited'))){handover})"""


async def ack_filter(conn, daemon_id: str, ids) -> str:
    if not enabled():
        return 'TRUE'
    members = await conn.fetch("""SELECT DISTINCT main_member_id FROM item_pushes
        WHERE daemon_id=$1 AND id=ANY($2::bigint[]) AND main_member_id IS NOT NULL
        AND kind<>'compute_lease' ORDER BY main_member_id""", daemon_id, list(ids))
    for member in members:
        await lock_member(conn, member['main_member_id'])
    # A receipt confirms delivery before process exit, even if this beat or
    # an earlier one marks it gone. Replacement/release, rather than session
    # liveness, fences receipts from an outgoing incarnation.
    return """(item_pushes.superseded_by IS NULL AND (item_pushes.main_member_id IS NULL OR EXISTS(
        SELECT 1 FROM incarnations i WHERE i.member_id=item_pushes.main_member_id
          AND i.role='main' AND i.ended_at IS NULL AND i.pid=item_pushes.pid
          AND i.id=item_pushes.main_occupancy_id)))"""


async def reconcile(pool):
    if not enabled():
        return
    from dispatch import org_db
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        await require_compatible(conn)
        for member in await conn.fetch("SELECT id FROM members WHERE kind<>'owner' ORDER BY id"):
            await reconcile_member_locked(conn, member['id'])
