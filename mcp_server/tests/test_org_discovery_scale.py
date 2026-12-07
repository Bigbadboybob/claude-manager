"""Production-shaped discovery regression, run only against disposable Postgres.

Set CM_ORG_TEST_DSN as for test_org_api. S8_DISCOVERY_PROFILE=1 prints the
slowest database statements and permits collecting a pre-fix baseline.
"""

import hashlib
import json
import os
import time
import unittest
from collections import defaultdict
from contextlib import asynccontextmanager

from dispatch import org_db, org_discovery
from mcp_server.tests import test_org_api as base


class TimedConnection:
    def __init__(self, conn, timings):
        self.conn, self.timings = conn, timings

    def __getattr__(self, name):
        if name not in ("fetch", "fetchrow", "fetchval", "execute"):
            return getattr(self.conn, name)

        async def timed(query, *args, **kwargs):
            start = time.perf_counter()
            try:
                return await getattr(self.conn, name)(query, *args, **kwargs)
            finally:
                self.timings[" ".join(query.split())].append(time.perf_counter() - start)
        return timed


class TimedPool:
    def __init__(self, pool):
        self.pool, self.timings = pool, defaultdict(list)

    @asynccontextmanager
    async def acquire(self):
        async with self.pool.acquire() as conn:
            yield TimedConnection(conn, self.timings)


async def seed_scale(conn):
    """100 members, 200 incarnations, 600 evidence, 1500 commit sources.

    Each commit has the scanner's maximum 500 paths. Include holds, grants,
    teams and epics so joins and historical attribution are exercised too.
    """
    await conn.execute("""
        INSERT INTO members(id,handle,kind,manager_member_id)
        SELECT 'mem_scale_'||n, 'scale-'||n, 'agent', 'mem_owner'
        FROM generate_series(1,100) n;
        INSERT INTO initiatives(slug,name,kind,lead_member_id)
        SELECT 'scale-'||n, 'Scale team '||n, 'team', 'mem_scale_'||n
        FROM generate_series(1,10) n;
        INSERT INTO team_memberships(team_id,member_id,role)
        SELECT t.id, m.id, 'primary' FROM members m JOIN initiatives t
        ON t.slug='scale-'||(((split_part(m.id,'_',3)::int-1)%10)+1)
        WHERE m.id LIKE 'mem_scale_%';
        INSERT INTO incarnations(member_id,role,pid,daemon_id,session_uid,started_at)
        SELECT 'mem_scale_'||n, 'main', 'agent:scale:main-'||n, 'scale', 'main-'||n,
               now()-interval '1 day' FROM generate_series(1,100) n;
        INSERT INTO incarnations(member_id,role,pid,daemon_id,session_uid,started_at)
        SELECT 'mem_scale_'||n, 'assistant', 'agent:scale:helper-'||n, 'scale', 'helper-'||n,
               now()-interval '1 day' FROM generate_series(1,100) n;
        INSERT INTO session_states(pid,daemon_id,session_uid,state)
        SELECT pid,daemon_id,session_uid,'idle' FROM incarnations;
        INSERT INTO boards(slug,name) VALUES ('scale','Scale');
        INSERT INTO items(board_id,number,title,status,job,links)
        SELECT b.id,n,'Discovery parser '||n,'active','dispatch/org_discovery.py',
               '["dispatch/org_profiles.py"]'::jsonb
        FROM boards b CROSS JOIN generate_series(1,100) n WHERE b.slug='scale';
        INSERT INTO item_holders(item_id,pid,role,member_id)
        SELECT id,'agent:scale:main-'||number,'owner','mem_scale_'||number FROM items;
        INSERT INTO item_holders(item_id,pid,role,member_id)
        SELECT id,'agent:scale:helper-'||number,'reviewer','mem_scale_'||number FROM items;
        INSERT INTO item_grants(board_id,item_id,seq,kind,grantor_pid,head_sha,step,reason,risk,message_id,message_check)
        SELECT board_id,id,1,'selection','agent:scale:main-'||number,'abc','test','Scale grant','none','msg','{}'
        FROM items;
        INSERT INTO groups(board_id,name,kind,epic_status,team_id)
        SELECT b.id,t.name,'epic','active',t.id FROM boards b CROSS JOIN initiatives t
        WHERE b.slug='scale';
        INSERT INTO org_evidence(source_key,attribution_role,member_id,kind,occurred_at,title,ref,weight)
        SELECT 'commit:scale:'||n,'author','mem_scale_'||(((n-1)%100)+1),'commit',
               now()-n*interval '1 second','Discovery commit '||n,
               jsonb_build_object('type','commit','repo','scale-repo','branch','origin/main',
                   'sha',lpad(n::text,40,'0'),'paths',
                   (SELECT jsonb_agg('dispatch/component_'||p||'/source_'||n||'.py')
                    FROM generate_series(1,500) p)),2
        FROM generate_series(1,600) n;
        INSERT INTO org_commit_sources(repo,ref,sha,source_key)
        SELECT 'scale-repo','ref-'||((n-1)/600),lpad(n::text,40,'0'),
               'commit:scale:'||(((n-1)%600)+1) FROM generate_series(1,1500) n;
        """
    )
    await conn.execute("ANALYZE")


@unittest.skipUnless(base.DSN, "set CM_ORG_TEST_DSN to disposable Postgres")
class DiscoveryScale(unittest.IsolatedAsyncioTestCase):
    asyncSetUp = base.OrgApiDb.asyncSetUp
    asyncTearDown = base.OrgApiDb.asyncTearDown

    async def test_prod_scale_discovery_p95(self):
        async with self.pool.acquire() as conn:
            await seed_scale(conn)
        measured = TimedPool(self.pool)
        # Freeze only the display clock so byte comparisons include availability.
        from unittest.mock import patch
        with patch.object(org_db, "utcnow", return_value=org_db.utcnow()):
            for mode in ("who", "owner_of", "directory"):
                samples, digest = [], None
                for _ in range(5):
                    start = time.perf_counter()
                    result = await org_discovery.candidates(measured, base.OWNER, mode=mode, scope="org")
                    # Include JSON encoding in the budget, as on the HTTP path.
                    encoded = json.dumps(result, default=str).encode()
                    samples.append(time.perf_counter()-start)
                    current = hashlib.sha256(encoded).hexdigest()
                    if digest is not None:
                        self.assertEqual(current, digest, "read-only discovery changed its output")
                    digest = current
                p95 = max(samples)  # nearest-rank p95 for five samples
                print(f"DISCOVERY_SCALE {mode} seconds={samples} p95={p95:.4f} bytes={len(encoded)} sha256={digest}", flush=True)
                if not os.environ.get("S8_DISCOVERY_PROFILE"):
                    self.assertLess(p95, 1.5, f"{mode} exceeds discovery p95 budget")
        if os.environ.get("S8_DISCOVERY_PROFILE"):
            for query, times in sorted(measured.timings.items(), key=lambda pair: sum(pair[1]), reverse=True)[:15]:
                print(f"SQL seconds={sum(times):.4f} calls={len(times)} max={max(times):.4f} {query[:300]}", flush=True)
