"""Explicit responsibility decisions after replacement or item reassignment.

All writers own the task lock before member/header/board rows. Daemon resource
facts are observations only; accepting or releasing them has no process or
filesystem side effects. Immutable work attribution is never rewritten.
"""
from __future__ import annotations

import hashlib
import json
import uuid

from dispatch import member_continuity, org_db


async def _entry(conn, handover_id, kind, key, detail, item_id=None):
    await conn.execute("""INSERT INTO member_handover_entries(handover_id,kind,resource_key,item_id,detail)
        VALUES($1,$2,$3,$4,$5) ON CONFLICT(handover_id,kind,resource_key) DO UPDATE SET
            item_id=coalesce(member_handover_entries.item_id,EXCLUDED.item_id)""",
        handover_id, kind, str(key), item_id, org_db._json_safe(detail))


async def begin_locked(conn, actor, member_id, target, *, source_pid, kind, key, item_id=None):
    if not member_continuity.enabled():
        return None
    await member_continuity.require_compatible(conn)
    handover = await conn.fetchrow("""INSERT INTO member_handovers(member_id,occupancy_id,source_pid,target_pid,kind,request_key)
        VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(request_key) DO NOTHING RETURNING *""",
        member_id, target['id'], source_pid, target['pid'], kind, key)
    if not handover:
        return await conn.fetchval('SELECT id FROM member_handovers WHERE request_key=$1', key)
    hid = handover['id']
    # A->B->C preserves unsettled observations even when B never heartbeats.
    # Keep old checklist decisions as history, with explicit supersession.
    if kind == 'replacement':
        previous = await conn.fetch("""SELECT e.* FROM member_handover_entries e JOIN member_handovers h ON h.id=e.handover_id
            WHERE h.member_id=$1 AND h.id<>$2 AND h.target_pid=$3
              AND h.phase<>'ready' AND e.disposition='pending'
            ORDER BY e.id FOR UPDATE OF e""", member_id, hid, source_pid)
        continued = []
        for entry in previous:
            if entry['kind'] == 'push':
                binding = await conn.fetchrow('SELECT main_member_id FROM item_pushes WHERE id=$1', int(entry['resource_key']))
                if binding and binding['main_member_id'] is None:
                    continue  # delegated deliveries retain their own checklist and pause
                tail = await _pending_push(conn, int(entry['resource_key']))
                if tail and tail['main_member_id'] == member_id and not tail['owner_alert']:
                    await _entry(conn, hid, 'push', tail['id'], {**entry['detail'], 'push_id': tail['id']}, tail['item_id'])
            else:
                await _entry(conn, hid, entry['kind'], entry['resource_key'], entry['detail'], entry['item_id'])
            continued.append(entry['id'])
        await conn.execute("""UPDATE member_handover_entries e SET disposition='superseded',decided_at=now(),
            decided_by=$3,reason='continued in handover '||$2::bigint::text
            WHERE e.id=ANY($1::bigint[]) AND e.disposition='pending'""", continued, hid, actor['pid'])
        await conn.execute("""UPDATE member_handovers SET phase='ready',ready_at=now()
            WHERE member_id=$1 AND id<>$2 AND target_pid=$3 AND phase<>'ready'
              AND NOT EXISTS(SELECT 1 FROM member_handover_entries e
                WHERE e.handover_id=member_handovers.id AND e.disposition='pending')""", member_id, hid, source_pid)
    holds = await conn.fetch("""SELECT i.id,i.board_id,i.number,i.title,i.job,i.eta_at,h.role
        FROM items i JOIN item_holders h ON h.item_id=i.id
        WHERE i.closed_at IS NULL AND i.archived_at IS NULL AND i.link_archived_at IS NULL
          AND h.pid=$1 AND ($2::bigint IS NULL OR i.id=$2) ORDER BY i.board_id,i.number""", target['pid'], item_id)
    for item in holds:
        detail = dict(item)
        await _entry(conn, hid, 'item', item['id'], detail, item['id'])
        if item['role'] in ('reviewer', 'approver'):
            await _entry(conn, hid, 'review', item['id'], detail, item['id'])
        if item['job']:
            await _entry(conn, hid, 'job', item['id'], detail, item['id'])
    pushes = await conn.fetch("""SELECT * FROM item_pushes WHERE pid=$1 AND delivered_at IS NULL AND superseded_by IS NULL
        AND kind<>'compute_lease' AND NOT owner_alert AND ($2::bigint IS NULL OR item_id=$2) ORDER BY id FOR UPDATE""", target['pid'], item_id)
    for push in pushes:
        await _entry(conn, hid, 'push', push['id'], {'push_id': push['id'], 'board_id': push['board_id'],
            'kind': push['kind'], 'text': push['text']}, push['item_id'])
    source_facts = await conn.fetchrow("""SELECT f.resources,f.reported_at FROM member_continuity_facts f JOIN incarnations i ON i.id=f.occupancy_id
        WHERE f.pid=$1 ORDER BY i.id DESC,f.reported_at DESC LIMIT 1""", source_pid)
    facts = source_facts['resources'] if source_facts else {}
    observed_at = source_facts['reported_at'] if source_facts else None
    if kind == 'replacement':
        for monitor in (facts or {}).get('monitors', []):
            await _entry(conn, hid, 'monitor', monitor['id'], {**monitor, 'observed_at': observed_at})
        for workspace in (facts or {}).get('workspaces', []):
            await _entry(conn, hid, 'workspace', f"{workspace.get('daemon_id')}:{workspace['id']}", {**workspace, 'observed_at': observed_at})
        for follow in (facts or {}).get('private_follows', []):
            await _entry(conn, hid, 'private_follow', follow['id'], follow)
    workspaces = await conn.fetch("""SELECT w.*,i.id AS bound_item_id FROM member_workspaces w
        LEFT JOIN items i ON i.board_id=w.board_id AND i.number=w.item_number
        WHERE (w.member_id=$1 OR ($2::bigint IS NOT NULL AND i.id=$2))
          AND w.kind IN ('stream','ephemeral') AND w.state<>'failed'
          AND ($2::bigint IS NULL OR i.id=$2) ORDER BY w.daemon_id,w.id""", member_id, item_id)
    for workspace in workspaces:
        observation = next((w for w in (facts or {}).get('workspaces', [])
            if w.get('daemon_id') == workspace['daemon_id'] and w.get('id') == workspace['id']), {})
        await _entry(conn, hid, 'workspace', f"{workspace['daemon_id']}:{workspace['id']}",
                     {**dict(workspace), 'dirty_state': 'not tracked', **observation,
                      'observed_at': observed_at if observation else None}, workspace['bound_item_id'])
    await _entry(conn, hid, 'untracked', 'external-resources',
                 {'state': 'not tracked', 'detail': 'Ad-hoc locks and external resources: consult item jobs, notes and links.'}, item_id)
    await conn.execute("UPDATE member_handovers SET phase='reconciling' WHERE id=$1", hid)
    await org_db._event(conn, 'member', member_id, 'handover_started', actor,
                        new={'handover_id': hid, 'kind': kind, 'target_pid': target['pid']})
    await sync_flags_locked(conn, hid)
    return hid


async def sync_flags_locked(conn, hid):
    items = await conn.fetch("""SELECT DISTINCT i.id,i.board_id,i.number FROM items i
        JOIN member_handover_entries e ON e.item_id=i.id WHERE e.handover_id=$1 ORDER BY i.board_id,i.id""", hid)
    for item in items:
        await conn.fetchval('SELECT id FROM boards WHERE id=$1 FOR UPDATE', item['board_id'])
        pending = await conn.fetch("""SELECT DISTINCT h.id,h.member_id FROM member_handovers h
            JOIN member_handover_entries e ON e.handover_id=h.id
            WHERE e.item_id=$1 AND e.disposition='pending' AND h.phase<>'ready' ORDER BY h.id""", item['id'])
        if pending:
            detail = {'handovers': [r['id'] for r in pending], 'members': [r['member_id'] for r in pending]}
            await conn.execute("""INSERT INTO item_flags(item_id,kind,detail) VALUES($1,'handover',$2)
                ON CONFLICT(item_id,kind) WHERE resolved_at IS NULL DO UPDATE SET detail=EXCLUDED.detail""", item['id'], detail)
        else:
            await conn.execute("""UPDATE item_flags SET resolved_at=now(),resolved_by='system:handover',resolution='reconciled'
                WHERE item_id=$1 AND kind='handover' AND resolved_at IS NULL""", item['id'])
        await conn.execute("""INSERT INTO item_events(board_id,item_id,item_number,actor_pid,type,new,reason)
            VALUES($1,$2,$3,'system:handover','handover',$4,'responsibility checklist changed')""",
            item['board_id'], item['id'], item['number'], {'pending': bool(pending)})


async def promoted_target_locked(conn, actor, member_id, pid):
    """A promoted incoming assistant keeps its pending responsibility entries."""
    if not member_continuity.enabled():
        return
    current = await conn.fetchrow("SELECT * FROM incarnations WHERE member_id=$1 AND pid=$2 AND role='main' AND ended_at IS NULL", member_id, pid)
    old = await conn.fetch("""SELECT h.id FROM member_handovers h JOIN incarnations i ON i.id=h.occupancy_id
        WHERE h.target_pid=$1 AND h.occupancy_id<>$2 AND h.phase<>'ready' AND i.ended_at IS NOT NULL
        ORDER BY h.id FOR UPDATE OF h""", pid, current['id'])
    if not old:
        return
    ids = [row['id'] for row in old]
    hid = await begin_locked(conn, actor, member_id, current, source_pid=pid,
                             kind='reassignment', key=f"promoted-target:{current['id']}")
    for entry in await conn.fetch("SELECT * FROM member_handover_entries WHERE handover_id=ANY($1::bigint[]) AND disposition='pending' ORDER BY id", ids):
        await _entry(conn, hid, entry['kind'], entry['resource_key'], entry['detail'], entry['item_id'])
    await conn.execute("""UPDATE member_handover_entries SET disposition='superseded',decided_at=now(),
        decided_by=$2,reason='incoming holder promoted; continued in handover '||$3::bigint::text
        WHERE handover_id=ANY($1::bigint[]) AND disposition='pending'""", ids, actor['pid'], hid)
    await conn.execute("UPDATE member_handovers SET phase='ready',ready_at=now() WHERE id=ANY($1::bigint[])", ids)
    await sync_flags_locked(conn, hid)


async def _manager(conn, member_id, fallback=None):
    if (fallback or {}).get('role') == 'assistant':
        row = await conn.fetchrow("SELECT * FROM incarnations WHERE member_id=$1 AND role='main' AND ended_at IS NULL", member_id)
        return dict(row) if row else None
    row = await conn.fetchrow("""SELECT m.manager_member_id,i.* FROM members m LEFT JOIN incarnations i
        ON i.member_id=m.manager_member_id AND i.role='main' AND i.ended_at IS NULL WHERE m.id=$1""", member_id)
    if row and row['manager_member_id'] == 'mem_owner':
        return {'pid': 'owner', 'daemon_id': (fallback or {}).get('daemon_id'),
                'session_uid': 'owner', 'owner_alert': True}
    return dict(row) if row and row['pid'] else None


async def _pending_push(conn, push_id):
    return await conn.fetchrow("""WITH RECURSIVE chain AS (
        SELECT p.*,ARRAY[p.id] AS path FROM item_pushes p WHERE id=$1
        UNION ALL SELECT p.*,c.path||p.id FROM item_pushes p JOIN chain c ON p.id=c.superseded_by
            WHERE NOT p.id=ANY(c.path))
        SELECT p.* FROM item_pushes p JOIN chain c ON c.id=p.id
        WHERE c.superseded_by IS NULL AND p.superseded_by IS NULL AND p.delivered_at IS NULL
        LIMIT 1 FOR UPDATE OF p""", push_id)


async def assignments_locked(conn, tx, previous):
    if not member_continuity.enabled() or getattr(tx, '_handover_decision', False):
        return
    for n, old in previous.items():
        it = tx.items[n]
        if not old or it.closed_at is not None:
            continue
        old_pids = {h['pid'] for h in old}
        new_pids = {h['pid'] for h in it.holders}
        roles = {h['pid']: h.get('role') for h in old}
        added = [h for h in it.holders if h['pid'] not in old_pids
                 or h.get('role') == 'owner' and roles.get(h['pid']) != 'owner']
        transferred = (old_pids-new_pids) | {h['pid'] for h in old if h.get('role') == 'owner'
            and not any(nh['pid'] == h['pid'] and nh.get('role') == 'owner' for nh in it.holders)}
        if not added or not transferred:
            continue
        added.sort(key=lambda h: h.get('role') != 'owner')
        incoming = [row for h in added if (row := await conn.fetchrow(
            "SELECT * FROM incarnations WHERE pid=$1 AND ended_at IS NULL", h['pid']))]
        if not incoming:
            continue  # an unbound legacy participant has no member checklist
        await conn.execute("""UPDATE member_handover_entries e SET disposition='superseded',decided_at=now(),
            decided_by=$3,reason='item reassigned' FROM member_handovers h
            WHERE e.handover_id=h.id AND e.item_id=$1 AND e.disposition='pending'
              AND NOT (h.target_pid=ANY($2::text[]))""", it.id, list(new_pids), tx.actor['pid'])
        await conn.execute("""UPDATE member_handovers h SET phase='ready',ready_at=now()
            WHERE phase<>'ready' AND NOT EXISTS(SELECT 1 FROM member_handover_entries e
                WHERE e.handover_id=h.id AND e.disposition='pending')""")
        revision = await conn.fetchval('SELECT max(id) FROM item_events WHERE item_id=$1', it.id)
        key = f"assignment:{it.id}:{revision}"
        for push in await conn.fetch("""SELECT * FROM item_pushes WHERE item_id=$1 AND pid=ANY($2::text[])
            AND delivered_at IS NULL AND superseded_by IS NULL AND kind<>'compute_lease' AND NOT owner_alert ORDER BY id FOR UPDATE""", it.id, list(old_pids-new_pids)):
            await _route_push(conn, push, incoming[0], key)
        for target in incoming:
            await begin_locked(conn, tx.actor, target['member_id'], target,
                source_pid=next(iter(sorted(transferred))), kind='reassignment', key=f"{key}:{target['id']}", item_id=it.id)


async def alert_targets(conn, board_id, target, *, item_id=None):
    if not member_continuity.enabled():
        return [target]
    members = await conn.fetch("""SELECT DISTINCT h.member_id,h.occupancy_id FROM member_handovers h
        JOIN member_handover_entries e ON e.handover_id=h.id JOIN items i ON i.id=e.item_id
        WHERE i.board_id=$1 AND ($2::bigint IS NULL OR i.id=$2)
          AND e.disposition='pending' AND h.phase<>'ready' ORDER BY h.member_id,h.occupancy_id""", uuid.UUID(str(board_id)), item_id)
    if not members:
        return [target]
    managers = {}
    for member in members:
        incarnation = await conn.fetchrow('SELECT * FROM incarnations WHERE id=$1', member['occupancy_id'])
        manager = await _manager(conn, member['member_id'], {**target, 'role': incarnation['role'] if incarnation else 'main'})
        if manager and manager.get('daemon_id'):
            managers[manager['pid']] = manager
    return list(managers.values())


async def route_tx_alerts(conn, tx):
    if not member_continuity.enabled():
        return
    routed = []
    for push in tx.pushes:
        if push['kind'] in ('assigned', 'description_changed'):
            routed.append(push)
            continue
        item = tx.items.get(push.get('n'))
        targets = await alert_targets(conn, tx.board['id'], push, item_id=item.id if item else None)
        for target in targets:
            if target is push:
                routed.append(push)
                continue
            routed.append({**push, 'pid': target['pid'], 'daemon_id': target['daemon_id'],
                'session_uid': target['session_uid'], 'main_member_id': target.get('member_id'),
                'owner_alert': target.get('owner_alert', False), 'dedupe': push['dedupe']+':handover:'+target['pid']})
    tx.pushes = routed


async def guard_flag_resolution(conn, tx):
    if not member_continuity.enabled() or getattr(tx, '_handover_decision', False):
        return
    for flag in tx.flags_resolved:
        if flag['kind'] == 'handover' and tx.items[flag['n']].closed_at is None:
            raise org_db._err(409, 'handover_pending', 'accept or release checklist entries through org handover')


async def close_items_locked(conn, tx):
    if not member_continuity.enabled():
        return
    closed = [tx.items[n].id for n in tx.dirty if tx.items[n].closed_at is not None]
    if closed:
        await conn.execute("""UPDATE member_handover_entries SET disposition='released',decided_by=$2,
            decided_at=now(),reason='item closed through normal board rules'
            WHERE item_id=ANY($1::bigint[]) AND disposition='pending'""", closed, tx.actor['pid'])
        await conn.execute("""UPDATE member_handovers h SET phase='ready',ready_at=now() WHERE phase<>'ready'
            AND NOT EXISTS(SELECT 1 FROM member_handover_entries e WHERE e.handover_id=h.id AND e.disposition='pending')""")


async def get_or_decide(pool, actor, ref, *, decision='get', entry_id=None, reason=None, request_id=None):
    if not member_continuity.enabled():
        raise org_db._err(409, 'member_continuity_disabled', 'member continuity is disabled')
    if decision not in ('get', 'accept', 'release'):
        raise org_db._err(422, 'invalid_field', 'decision must be get, accept or release')
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        member_id = await org_db._resolve_member_id(conn, ref)
        if not member_id:
            raise org_db._err(404, 'not_found', 'member not found')
        from dispatch import member_consumers
        await member_consumers.lock_member(conn, member_id)
        exact_target = await conn.fetchval("""SELECT 1 FROM member_handovers h JOIN incarnations i ON i.id=h.occupancy_id
            WHERE h.member_id=$1 AND h.target_pid=$2 AND i.pid=$2 AND i.ended_at IS NULL LIMIT 1""", member_id, actor['pid'])
        target_only = False
        try:
            await org_db._require_chain(conn, actor, member_id, 'reconcile a handover', self_ok=True)
        except org_db.OrgError:
            if not exact_target:
                raise
            target_only = True
        if decision == 'get':
            return await _view(conn, member_id, target_pid=actor['pid'] if target_only else None)
        if not request_id or not entry_id or (decision == 'release' and not (reason or '').strip()):
            raise org_db._err(422, 'invalid_field', 'a decision needs entry_id and request_id; release also needs a reason')
        digest = hashlib.sha256(json.dumps([ref, decision, entry_id, reason], sort_keys=True).encode()).hexdigest()
        stored = await org_db._stored_request(conn, request_id, actor, 'handover')
        if stored:
            if stored.get('decision_digest') != digest:
                raise org_db._err(409, 'idempotency_conflict', 'request_id already names another handover decision')
            return stored
        entry = await conn.fetchrow("""SELECT e.*,h.member_id,h.target_pid,h.occupancy_id,h.phase,h.kind AS handover_kind
            FROM member_handover_entries e JOIN member_handovers h ON h.id=e.handover_id
            WHERE e.id=$1 AND h.member_id=$2 FOR UPDATE OF e,h""", entry_id, member_id)
        if not entry or entry['disposition'] == 'superseded':
            raise org_db._err(409, 'stale_handover', 'entry was not found or continued under a successor')
        if target_only and entry['target_pid'] != actor['pid']:
            raise org_db._err(403, 'not_holder', 'only the incoming holder or its manager may decide this entry')
        current = await conn.fetchrow("SELECT * FROM incarnations WHERE id=$1 AND ended_at IS NULL", entry['occupancy_id'])
        if not current or current['pid'] != entry['target_pid']:
            raise org_db._err(409, 'stale_handover', 'the incoming incarnation changed')
        disposition = 'accepted' if decision == 'accept' else 'released'
        if entry['disposition'] not in ('pending', disposition):
            raise org_db._err(409, 'decision_conflict', 'entry already has another disposition')
        if entry['disposition'] == 'pending':
            if decision == 'release':
                await _release(conn, actor, entry, reason)
            await conn.execute("""UPDATE member_handover_entries SET disposition=$2,decided_by=$3,decided_at=now(),reason=$4
                WHERE id=$1""", entry_id, disposition, actor['pid'], reason)
            await org_db._event(conn, 'member', member_id, 'handover_decided', actor,
                new={'handover_id': entry['handover_id'], 'entry_id': entry_id, 'disposition': disposition}, reason=reason)
            await conn.execute("""UPDATE member_handovers h SET phase='ready',ready_at=now() WHERE id=$1 AND phase<>'ready'
                AND NOT EXISTS(SELECT 1 FROM member_handover_entries e WHERE e.handover_id=h.id AND e.disposition='pending')""", entry['handover_id'])
            await sync_flags_locked(conn, entry['handover_id'])
        response = {**await _view(conn, member_id, target_pid=actor['pid'] if target_only else None), 'decision_digest': digest}
        await org_db._store_request(conn, request_id, actor, 'handover', response)
        return response


async def _view(conn, member_id, target_pid=None):
    await conn.execute("""UPDATE member_handovers h SET phase='ready',ready_at=now() WHERE member_id=$1 AND phase<>'ready'
        AND NOT EXISTS(SELECT 1 FROM member_handover_entries e WHERE e.handover_id=h.id AND e.disposition='pending')""", member_id)
    headers = await conn.fetch('SELECT * FROM member_handovers WHERE member_id=$1 AND ($2::text IS NULL OR target_pid=$2) ORDER BY id', member_id, target_pid)
    result = []
    for header in headers:
        entries = await conn.fetch('SELECT * FROM member_handover_entries WHERE handover_id=$1 ORDER BY id', header['id'])
        result.append({**dict(header), 'entries': [dict(e) for e in entries]})
    return org_db._json_safe({'member_id': member_id, 'handovers': result})


async def pending_summaries(conn, daemon_id):
    rows = await conn.fetch("""SELECT i.session_uid,h.id,h.member_id,h.phase,count(e.id) AS pending_entries
        FROM member_handovers h JOIN incarnations i ON i.id=h.occupancy_id AND i.ended_at IS NULL
        JOIN member_handover_entries e ON e.handover_id=h.id AND e.disposition='pending'
        WHERE i.daemon_id=$1 AND h.phase<>'ready' GROUP BY i.session_uid,h.id ORDER BY h.id""", daemon_id)
    result = {}
    for row in rows:
        result.setdefault(row['session_uid'], []).append({
            'handover_id': row['id'], 'phase': row['phase'], 'pending_entries': row['pending_entries']})
    return result


async def _release(conn, actor, entry, reason):
    manager = await _manager(conn, entry['member_id'], await conn.fetchrow('SELECT * FROM incarnations WHERE id=$1', entry['occupancy_id']))
    if entry['kind'] in ('item', 'push') and not manager:
        raise org_db._err(409, 'manager_unavailable', 'manager has no current main; retain the entry until it can receive the handback')
    if entry['kind'] == 'item':
        from dispatch import items_db
        from dispatch.items_rules import BoardTx
        row = await conn.fetchrow('SELECT board_id,number FROM items WHERE id=$1', entry['item_id'])
        if not row:
            return
        board = await items_db._board_by_ref(conn, str(row['board_id']), lock=True)
        tx = BoardTx(board, await items_db._load_items(conn, board['id'], [row['number']]), actor, org_db.utcnow(), await items_db._load_groups(conn, board['id']))
        holder = next((h for h in tx.items[row['number']].holders if h['pid'] == entry['target_pid']), None)
        if not holder:
            return
        target = {k: manager.get(k) for k in ('pid', 'daemon_id', 'session_uid', 'name')}
        if holder.get('role') == 'owner':
            tx.apply(row['number'], {}, remove=[entry['target_pid']], owner=target, reason=reason)
        else:
            tx.apply(row['number'], {}, remove=[entry['target_pid']], add=[{**target, 'role': holder.get('role')}], reason=reason)
        tx._handover_decision = True
        await items_db._apply(conn, tx, mirror=True)
    elif entry['kind'] == 'push':
        push = await _pending_push(conn, int(entry['resource_key']))
        if not push:
            return
        await _route_push(conn, push, manager, f"release:{entry['id']}")


async def _route_push(conn, push, target, key):
    new = await conn.fetchval("""INSERT INTO item_pushes(board_id,item_id,daemon_id,session_uid,pid,kind,text,dedupe,owner_alert,member_id,created_at)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT(dedupe) DO UPDATE SET dedupe=EXCLUDED.dedupe RETURNING id""",
        push['board_id'], push['item_id'], target['daemon_id'], target['session_uid'], target['pid'], push['kind'], push['text'],
        f"handover:{key}:{push['id']}", target.get('owner_alert', False), push['member_id'], push['created_at'])
    await conn.execute('UPDATE item_pushes SET superseded_by=$2 WHERE id=$1', push['id'], new)
    return new
