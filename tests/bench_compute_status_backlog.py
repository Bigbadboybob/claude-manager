"""Lease-only benchmark; not collected by pytest. Run from the repo with Python.

Requires asyncpg, the API dependencies and PostgreSQL 17 binaries; no network,
existing database or credentials are used. Creates and removes a private PG
cluster, prints EXPLAIN ANALYZE BUFFERS to stderr and one JSON line to stdout.
Each operation runs 20 times; poll really claims an action on each iteration.
Lock hold timing runs from acquisition acknowledgement through commit
acknowledgement, excluding pool checkout and advisory-lock acquisition wait.
"""
import asyncio
from contextlib import asynccontextmanager
from datetime import datetime, timedelta, timezone
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
from unittest.mock import patch
import uuid

import asyncpg

ROOT = Path(__file__).resolve().parents[1]
PG = Path('/usr/lib/postgresql/17/bin')
ITERATIONS = 20
PORT = 55483  # Unix socket in our private directory; TCP listening is disabled.
MIGRATIONS = (
    '040_compute_leases.sql', '041_compute_notice_answers.sql',
    '042_compute_lease_justification.sql', '043_compute_box_ever_enabled.sql',
    '044_compute_lease_run_details.sql', '045_compute_iteration_leases.sql',
    '046_compute_schedule_outbox.sql', '047_compute_checkout_cleanup.sql',
    '056_compute_affinity_fallback.sql', '057_compute_start_after.sql',
    '058_compute_request_boxes.sql', '059_compute_grant_refusals.sql',
    '060_compute_lease_amend.sql', '061_compute_request_token.sql',
)


def distribution(samples):
    ordered = sorted(samples)
    return {'n': len(samples), 'p50_ms': round(statistics.median(ordered), 3),
            'p95_ms': round(ordered[math.ceil(len(ordered) * 0.95) - 1], 3),
            'max_ms': round(ordered[-1], 3)}


class MeasuredConnection:
    def __init__(self, conn, lock_samples):
        self.conn, self.lock_samples, self.lock_started = conn, lock_samples, None

    def __getattr__(self, name):
        return getattr(self.conn, name)

    async def execute(self, sql, *args, **kwargs):
        result = await self.conn.execute(sql, *args, **kwargs)
        if sql == 'SELECT pg_advisory_xact_lock($1)' and args == (746392015,):
            self.lock_started = time.perf_counter()
        return result

    @asynccontextmanager
    async def transaction(self):
        try:
            async with self.conn.transaction():
                yield
        finally:
            if self.lock_started is not None:
                self.lock_samples.append((time.perf_counter() - self.lock_started) * 1000)


class MeasuredPool:
    def __init__(self, pool, lock_samples):
        self.pool, self.lock_samples = pool, lock_samples

    @asynccontextmanager
    async def acquire(self):
        async with self.pool.acquire() as conn:
            yield MeasuredConnection(conn, self.lock_samples)


async def seed(conn, boxes):
    # Same supporting tables and compute migrations as test_compute_api's
    # disposable-PG fixture; unrelated application migrations are unnecessary.
    await conn.execute("""CREATE TABLE members (id text PRIMARY KEY, primary_team_id uuid, handle text,
        status text DEFAULT 'active');
        CREATE TABLE incarnations (member_id text, pid text, ended_at timestamptz,
            started_at timestamptz DEFAULT now(), role text DEFAULT 'main');
        CREATE TABLE item_pushes (id bigserial PRIMARY KEY, daemon_id text, session_uid text,
            pid text, kind text, text text, dedupe text UNIQUE, delivered_at timestamptz, dropped_reason text)""")
    for migration in MIGRATIONS:
        await conn.execute((ROOT / 'sql' / migration).read_text())
    at = datetime.now(timezone.utc)
    leases, actions = [], []

    def action(index, lease_id, box, kind):
        variant = index % 5
        claimed = variant in (1, 2)
        actions.append((uuid.UUID(int=100_000 + index), lease_id, kind, {'box': box},
                        'claimed' if claimed else 'pending', at - timedelta(seconds=600 + index),
                        at + timedelta(hours=1) if variant == 3 else at - timedelta(seconds=1),
                        at + timedelta(hours=1) if variant == 1 else
                        at - timedelta(seconds=1) if variant == 2 else None))

    for box_index, box in enumerate(boxes):
        for local_index, slot in enumerate(box['slots']):
            index = box_index * 10 + local_index
            ident = uuid.UUID(int=index + 1)
            state = 'granting' if local_index == 0 else 'releasing' if local_index == 1 else 'active'
            leases.append((ident, f'agent:bench:owner-{local_index}', 'backlog benchmark', 'normal', 'long',
                           2, 16, 14400, state, box['name'], [slot], slot, box['ssh_target'],
                           f'/work/{ident}', at - timedelta(hours=1), at - timedelta(hours=1),
                           at + timedelta(hours=3), None))
            kind = 'grant' if state == 'granting' else 'release' if state == 'releasing' else 'extend'
            for attempt in range(5):
                action(index * 5 + attempt, ident, box['name'], kind)
    for index in range(5000):
        ident = uuid.UUID(int=1000 + index)
        box = boxes[index % len(boxes)]['name']
        leases.append((ident, f'agent:bench:owner-{index % 10}', 'cleanup backlog', 'normal', 'burst',
                       2, 16, 300, 'released', box, None, None, box, f'/work/{ident}',
                       at - timedelta(hours=4, seconds=index), at - timedelta(hours=4, seconds=index),
                       at - timedelta(hours=3, seconds=index), at - timedelta(seconds=index)))
        action(200 + index, ident, box, 'cleanup')
    # Avoid generating thousands of irrelevant schedule snapshots during setup;
    # all production triggers are restored before any timed operation.
    await conn.execute('ALTER TABLE compute_leases DISABLE TRIGGER USER')
    await conn.executemany("""INSERT INTO compute_leases
        (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids,cpuset,
         ssh_target,workdir,created_at,granted_at,expires_at,released_at)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)""", leases)
    await conn.execute('ALTER TABLE compute_leases ENABLE TRIGGER USER')
    await conn.executemany("""INSERT INTO compute_boxes(name,enabled,ever_enabled,checked_at,evidence)
        VALUES ($1,true,true,now(),'{}'::jsonb)""", [(box['name'],) for box in boxes])
    await conn.executemany("""INSERT INTO compute_lease_actions
        (id,lease_id,kind,payload,status,created_at,not_before,claimed_until)
        VALUES ($1,$2,$3,$4::jsonb,$5,$6,$7,$8)""", actions)
    await conn.execute('ANALYZE')
    counts = dict(await conn.fetchrow("""SELECT (SELECT count(*) FROM compute_boxes) AS boxes,
        count(DISTINCT owner) AS owners, count(*) FILTER (WHERE status <> 'released') AS live_leases,
        count(*) FILTER (WHERE status='released') AS released_leases,
        (SELECT count(*) FROM compute_lease_actions WHERE kind='cleanup' AND status <> 'done') AS unfinished_cleanup_actions,
        (SELECT count(*) FROM compute_lease_actions WHERE kind <> 'cleanup' AND status <> 'done') AS unfinished_other_actions
        FROM compute_leases"""))
    assert counts == {'boxes': 4, 'owners': 10, 'live_leases': 40, 'released_leases': 5000,
                      'unfinished_cleanup_actions': 5000, 'unfinished_other_actions': 200}, counts
    return {**counts,
            'action_states': [dict(row) for row in await conn.fetch("""SELECT
                CASE WHEN not_before > now() THEN 'delayed'
                     WHEN status='claimed' AND claimed_until > now() THEN 'claimed'
                     WHEN status='claimed' THEN 'expired_claim' ELSE 'pending' END AS state,
                count(*) AS count FROM compute_lease_actions GROUP BY 1 ORDER BY 1""")]}


async def benchmark(root, api, db, boxes):
    pool = await asyncpg.create_pool(host=str(root), port=PORT, database='postgres',
                                    min_size=1, max_size=2, init=db._init_connection, command_timeout=30)
    try:
        async with pool.acquire() as conn:
            fixture = await seed(conn, boxes)
        actor = api.Actor(pid='agent:bench:owner-0', daemon_id='bench', session_uid='owner-0')
        request = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(pool=pool)))
        lock_samples = []
        measured = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(pool=MeasuredPool(pool, lock_samples))))

        async def measure(call):
            samples = []
            for _ in range(ITERATIONS):
                started = time.perf_counter()
                await call()
                samples.append((time.perf_counter() - started) * 1000)
            return distribution(samples)

        status = await measure(lambda: api.status(api.StatusRequest(actor=actor), measured))
        assert len(lock_samples) == ITERATIONS, 'must time the real advisory-lock section once per status'
        history = await measure(lambda: api.status(api.StatusRequest(actor=actor, history=True), request))
        poll_body = api.PollRequest(exclude_boxes=[box['name'] for box in boxes[1:]])

        async def poll():
            result = await api.executor_poll(request, poll_body)
            assert result['action'] is not None and result['action']['payload']['box'] == boxes[0]['name']

        poll_times = await measure(poll)
        plan = []

        class ExplainConnection:
            async def fetch(self, sql, *args):
                if sql.startswith('WITH scoped AS MATERIALIZED'):
                    rows = await conn.fetch('EXPLAIN (ANALYZE, BUFFERS) ' + sql, *args)
                    plan.extend(row[0] for row in rows)
                    return []
                return await conn.fetch(sql, *args)

        async with pool.acquire() as conn, conn.transaction():
            await api._lock(conn)
            leases = await conn.fetch("SELECT id,status FROM compute_leases WHERE owner=$1 AND status <> 'released'", actor.pid)
            await api._pending_action_visibility(ExplainConnection(), leases, await conn.fetchval('SELECT now()'))
        assert plan, 'must explain the actual production status ranking query'
        print('EXPLAIN (ANALYZE, BUFFERS): production status ranking query', file=sys.stderr)
        print('\n'.join(plan), file=sys.stderr)
        return {'fixture': fixture, 'status': status, 'status_history': history, 'poll_one_box': poll_times,
                'status_advisory_lock_held': distribution(lock_samples),
                'lock_timing': 'acquisition acknowledgement through commit acknowledgement; no concurrent contention',
                'explain': 'stderr', 'poll_claims_committed': ITERATIONS, 'postgres_fsync': False}
    finally:
        await pool.close()


def main():
    if os.geteuid() == 0:
        raise SystemExit('Run as the lease job user; initdb refuses root.')
    with tempfile.TemporaryDirectory(prefix='cm-status-bench-') as directory:
        root = Path(directory)
        (root / 'OWNER.md').write_text('session: Requeue-Fix / #42 bench\ncreated: ' + datetime.now(timezone.utc).date().isoformat()
                                     + '\npurpose: disposable PG backlog benchmark\nkeep: none\ndelete-after: benchmark exit\n')
        config = json.loads((ROOT / 'dispatch/compute-pool.example.json').read_text())
        config['boxes'] = [{'name': name, 'ssh_target': name, 'enabled': True,
                            'slots': [f'{cpu},{cpu+10}' for cpu in range(10)]}
                           for name in ('d6', 'd7', 'd8', 'd9')]
        (root / 'pool.json').write_text(json.dumps(config))
        subprocess.run([str(PG / 'initdb'), '-D', str(root / 'data'), '--no-locale', '--encoding=UTF8', '--auth=trust'],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=30)
        try:
            subprocess.run([str(PG / 'pg_ctl'), '-D', str(root / 'data'), '-l', str(root / 'pg.log'),
                            '-o', f"-F -k {root} -h '' -p {PORT}", '-w', 'start'],
                           check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=30)
            sys.path.insert(0, str(ROOT))
            # Keep dispatch.config's optional home .env loader away from real
            # files. Both the injected pool and config are disposable fixtures.
            with patch.object(Path, 'home', return_value=root), patch.dict(os.environ, {
                    'CM_DB_DSN': 'postgresql://unused', 'CM_API_TOKEN': 'unused',
                    'CM_COMPUTE_POOL_CONFIG': str(root / 'pool.json')}):
                from api import compute_leases as api
                from dispatch import db
                results = asyncio.run(benchmark(root, api, db, config['boxes']))
        finally:
            subprocess.run([str(PG / 'pg_ctl'), '-D', str(root / 'data'), '-m', 'immediate', '-w', 'stop'],
                           check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=30)
    print(json.dumps(results, sort_keys=True))


if __name__ == '__main__':
    main()
