"""S8 workspace reservation. No holder writes; the existing launch/setup owns those.

Membership is read centrally in the same transaction as the reservation, and
checked again before marking it ready. A parent's spawn stamp is never an input.
"""
from __future__ import annotations

import uuid

from dispatch import items_db, org_db


async def _session_member(conn, pid):
    # Open incarnation wins over an old assistant fact after promotion.
    return await conn.fetchrow(
        """SELECT id,handle,kind,acting_as FROM (
           SELECT m.id, m.handle, m.kind, 'main' AS acting_as, 0 AS priority
             FROM incarnations i JOIN members m ON m.id = i.member_id
            WHERE i.pid = $1 AND i.role = 'main' AND i.ended_at IS NULL
              AND m.status = 'active'
            UNION ALL
           SELECT m.id, m.handle, m.kind, f.acting_as, 1 AS priority
             FROM org_session_facts f JOIN members m ON m.id = f.member_id
            WHERE f.pid = $1 AND f.acting_as IN ('assistant', 'worker')
              AND m.status = 'active'
            ) candidates ORDER BY priority LIMIT 1""", pid)


async def _selection(conn, actor, board, n):
    item = await conn.fetchrow(
        """SELECT i.*, t.name AS task_title, t.description AS task_description,
                  t.project AS task_project
             FROM items i LEFT JOIN tasks t ON t.id = i.task_id
            WHERE i.board_id = $1 AND i.number = $2 AND i.archived_at IS NULL""",
        uuid.UUID(str(board['id'])), n)
    if not item or item['status'] in ('done', 'dropped'):
        raise org_db._err(404, 'not_found', f"no open item #{n} on board {board['slug']}")
    member = await _session_member(conn, actor.get('pid'))
    if not member:
        raise org_db._err(403, 'not_member',
                          'item-first spawn needs an active member; adopt the caller first')
    # The owning holder wins only for a lead acting for its report. Assistants
    # may create streams for their own member, but do not acquire lead powers.
    if member['acting_as'] == 'main':
        holders = await conn.fetch(
            "SELECT * FROM item_holders WHERE item_id = $1 ORDER BY (role = 'owner') DESC NULLS LAST, added_at, pid",
            item['id'])
        owner = next((h for h in holders if h.get('role') == 'owner'), None)
        if owner is None and len(holders) == 1:
            owner = holders[0]
        if owner:
            holder = await _session_member(conn, owner['pid'])
            if (holder and member['id'] != holder['id']
                    and member['id'] in {m['id'] for m in await org_db._chain(conn, holder['id'])}):
                member = holder
    return item, dict(member)


def _wire(row, board, item, member):
    return {**dict(row), 'board_id': str(row['board_id']), 'board': board['slug'],
            'acting_as': 'worker' if member['kind'] == 'continuous' else 'assistant',
            'title': (item['task_title'] or item['title']) if item['task_id'] else item['title'],
            'description': item['task_description'] if item['task_id'] else item['description'],
            'created_at': row['created_at'].isoformat(), 'updated_at': row['updated_at'].isoformat()}


async def reserve(pool, actor, *, board, n, daemon_id, request_id, repos=None):
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        board = await items_db._board_by_ref(conn, board)
        item, member = await _selection(conn, actor, board, n)
        prior = await conn.fetchrow(
            'SELECT * FROM member_workspaces WHERE daemon_id=$1 AND actor_pid=$2 AND request_id=$3',
            daemon_id, actor['pid'], request_id)
        if prior:
            if str(prior['board_id']) != str(board['id']) or prior['item_number'] != n:
                raise org_db._err(409, 'request_conflict', 'workspace request_id was used for another item')
            if prior['member_id'] != member['id']:
                raise org_db._err(409, 'member_changed', 'item/caller member changed; use a new workspace request_id')
            return _wire(prior, board, item, member)
        project = item['task_project']
        if not project:
            # Native items have no project field today. Their board's anchor
            # names the project; never fall back to the caller's repository.
            project = await conn.fetchval(
                """SELECT t.project FROM tasks t WHERE t.id = $1
                   UNION ALL SELECT coalesce(i.coordinator_project,t.project) FROM initiatives i
                     LEFT JOIN tasks t ON t.id=i.coordinator_task_id WHERE i.id = $2
                   LIMIT 1""", board.get('root_task_id'), board.get('initiative_id'))
        if not project:
            raise org_db._err(422, 'project_required', 'item has no project: link a project task or repair the board anchor')
        repo_url = (repos or {}).get(project)
        if not repo_url:
            repo_url = await conn.fetchval(
                """SELECT repo_url FROM tasks WHERE project=$1 AND repo_url <> ''
                    GROUP BY repo_url, repo_branch ORDER BY count(*) DESC, max(created_at) DESC LIMIT 1""", project)
        if not repo_url:
            raise org_db._err(422, 'repo_required', f'project {project!r} has no repository')
        ws_id = uuid.uuid4().hex
        row = await conn.fetchrow(
            """INSERT INTO member_workspaces
                   (id, daemon_id, request_id, actor_pid, member_id, board_id, item_number,
                    project, repo_url, branch, kind, state, purpose)
               VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'stream','creating',$11) RETURNING *""",
            ws_id, daemon_id, request_id, actor['pid'], member['id'], uuid.UUID(str(board['id'])),
            n, project, repo_url, f"cm-ws/{member['handle']}-{ws_id[:7]}", item['title'][:400])
        return _wire(row, board, item, member)


async def settle(pool, actor, *, workspace_id, daemon_id, state, path, base_sha=None, error=None):
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        row = await conn.fetchrow('SELECT * FROM member_workspaces WHERE id=$1 FOR UPDATE', workspace_id)
        if not row:
            raise org_db._err(404, 'not_found', 'no workspace reservation')
        if row['actor_pid'] != actor.get('pid') or row['daemon_id'] != daemon_id:
            raise org_db._err(403, 'wrong_creator', 'only the reserving session/daemon can settle this workspace')
        if state in ('creating', 'ready', 'validate'):
            board = await items_db._board_by_ref(conn, str(row['board_id']))
            _, member = await _selection(conn, actor, board, row['item_number'])
            if row['member_id'] != member['id']:
                raise org_db._err(409, 'member_changed', 'item/caller member changed during mint; retry with a new request_id')
        if row['state'] == 'ready' and state not in ('ready', 'validate'):
            raise org_db._err(409, 'already_ready', 'a ready workspace cannot return to creating/failed')
        if not path.startswith('/') or state == 'ready' and not (base_sha or row['base_sha']):
            raise org_db._err(422, 'invalid_workspace', 'workspace needs an absolute path and ready requires its base SHA')
        if row['path'] and row['path'] != path or row['base_sha'] and base_sha and row['base_sha'] != base_sha:
            raise org_db._err(409, 'workspace_changed', 'workspace path/base SHA must match its stored record')
        if state == 'validate':
            return {'id': workspace_id, 'state': row['state'], 'member_id': row['member_id']}
        await conn.execute(
            """UPDATE member_workspaces SET state=$2, path=$3, base_sha=coalesce(base_sha,$4),
                   error=$5, updated_at=now() WHERE id=$1""", workspace_id, state, path, base_sha, error)
        return {'id': workspace_id, 'state': state, 'member_id': row['member_id']}


async def reconcile(pool, *, daemon_id, active_workspace_ids, live_workspace_ids,
                    local_creating_workspace_ids=(), older_than_seconds=600):
    """Host-scoped recovery, called after registry restore and retried on outages.

    No process-wide actor is invented: the trusted daemon reports its active
    mints and live workspace IDs, exactly as it reports session facts at heartbeat.
    A live restored spawn completes ready; an abandoned creation fails, keeping
    its recorded branch and files for an explicit retry. Always return current
    central states for locally creating records, including terminal records
    whose earlier settle/reconcile reply was lost.
    """
    active, live = set(active_workspace_ids), set(live_workspace_ids)
    changed = []
    async with pool.acquire() as conn, conn.transaction():
        await org_db._lock(conn)
        rows = await conn.fetch(
            """SELECT * FROM member_workspaces WHERE daemon_id=$1 AND state='creating'
                 AND updated_at < now() - make_interval(secs => $2) FOR UPDATE""",
            daemon_id, float(older_than_seconds))
        for row in rows:
            if row['id'] in active:
                continue
            if row['id'] in live:
                # Incomplete metadata is not grounds to fail a live session.
                if not row['base_sha'] or not row['path']:
                    continue
                state, error = 'ready', None
            else:
                state, error = 'failed', 'brain startup reconciliation: abandoned workspace creation'
            await conn.execute(
                'UPDATE member_workspaces SET state=$2,error=$3,updated_at=now() WHERE id=$1',
                row['id'], state, error)
            changed.append({'id': row['id'], 'state': state})
        current = await conn.fetch(
            'SELECT id,state FROM member_workspaces WHERE daemon_id=$1 AND id=ANY($2::text[])',
            daemon_id, list(set(local_creating_workspace_ids)))
    return {'reconciled': changed, 'states': [dict(row) for row in current]}
