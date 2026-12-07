"""Production-shaped discovery regression, run only against disposable Postgres.

Set CM_ORG_TEST_DSN as for test_org_api. S8_DISCOVERY_PROFILE=1 prints the
slowest database statements and permits collecting a pre-fix baseline.
"""

import asyncio
import hashlib
import json
import os
import time
import unittest
from pydantic_core import to_json
from collections import defaultdict
from contextlib import asynccontextmanager

from dispatch import org_db, org_discovery, org_profiles
from mcp_server.tests import test_org_api as base


class TimedConnection:
    def __init__(self, conn, timings, round_trip):
        self.conn, self.timings, self.round_trip = conn, timings, round_trip

    def __getattr__(self, name):
        if name not in ("fetch", "fetchrow", "fetchval", "execute", "executemany"):
            return getattr(self.conn, name)

        async def timed(query, *args, **kwargs):
            start = time.perf_counter()
            try:
                if self.round_trip:
                    await asyncio.sleep(self.round_trip)
                return await getattr(self.conn, name)(query, *args, **kwargs)
            finally:
                self.timings[" ".join(query.split())].append(time.perf_counter() - start)
        return timed


class TimedPool:
    def __init__(self, pool, *, round_trip=0):
        self.pool, self.timings, self.round_trip = pool, defaultdict(list), round_trip

    @asynccontextmanager
    async def acquire(self):
        async with self.pool.acquire() as conn:
            yield TimedConnection(conn, self.timings, self.round_trip)


async def seed_scale(conn, *, ingested=22000):
    """100 members, 200 incarnations, 68k item evidence and 1500 commits.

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
        SELECT b.id,n,'Discovery parser '||n,CASE WHEN n<=537 THEN 'active' ELSE 'done' END,'dispatch/org_discovery.py',
               '["dispatch/org_profiles.py"]'::jsonb
        FROM boards b CROSS JOIN generate_series(1,7400) n WHERE b.slug='scale';
        INSERT INTO item_holders(item_id,pid,role,member_id)
        SELECT id,'agent:scale:main-'||(((number-1)%100)+1),'owner','mem_scale_'||(((number-1)%100)+1)
        FROM items WHERE number<=6950;
        INSERT INTO item_holders(item_id,pid,role,member_id)
        SELECT id,'agent:scale:helper-'||number,'reviewer','mem_scale_'||number FROM items WHERE number<=8;
        INSERT INTO item_grants(board_id,item_id,seq,kind,grantor_pid,head_sha,step,reason,risk,message_id,message_check)
        SELECT board_id,id,1,'selection','agent:scale:main-'||number,'abc','test','Scale grant','none','msg','{}'
        FROM items WHERE number<=100;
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
        FROM generate_series(1,1500) n;
        INSERT INTO org_commit_sources(repo,ref,sha,source_key)
        SELECT 'scale-repo','origin/main',lpad(n::text,40,'0'),
               'commit:scale:'||n FROM generate_series(1,1500) n;
        INSERT INTO item_events(board_id,item_id,item_number,actor_pid,type,new,created_at)
        SELECT i.board_id,i.id,i.number,'owner',CASE WHEN n%8=0 THEN 'updated' ELSE 'touched' END,
               CASE WHEN n%8=0 THEN jsonb_build_object('status','done','owner',
                   'agent:scale:main-'||(((n/8-1)%100)+1))
               ELSE jsonb_build_object('note',repeat(md5(n::text),16)) END,
               now()-interval '1 day'+n*interval '0.01 second'
        FROM generate_series(1,545000) n JOIN items i ON i.number=((n-1)%7400)+1;
        INSERT INTO org_evidence(source_key,attribution_role,member_id,kind,occurred_at,
            board_id,item_id,title,ref,weight)
        SELECT 'item_event:'||e.id,'owner','mem_scale_'||(((e.id/8-1)%100)+1),
               'item_closed',e.created_at,e.board_id,e.item_id,
               CASE WHEN e.id=8 THEN 'Archive token' ELSE i.title END,
               jsonb_build_object('type','item_event','id',e.id,'board','scale','n',e.item_number),3
        FROM item_events e JOIN items i ON i.id=e.item_id WHERE e.id%8=0;
        INSERT INTO org_events(subject_type,subject_id,type,new)
        SELECT 'member','mem_scale_'||(((n-1)%100)+1),'assistant_joined',
               jsonb_build_object('pid','agent:scale:helper-'||(((n-1)%100)+1))
        FROM generate_series(1,3855) n;
        """
    )
    await conn.execute("""INSERT INTO org_evidence_ingested(producer,source_id)
        SELECT 'items',id FROM item_events WHERE id<=$1""", ingested)
    await conn.execute("ANALYZE")


@unittest.skipUnless(base.DSN, "set CM_ORG_TEST_DSN to disposable Postgres")
class DiscoveryScale(unittest.IsolatedAsyncioTestCase):
    asyncSetUp = base.OrgApiDb.asyncSetUp
    asyncTearDown = base.OrgApiDb.asyncTearDown

    async def test_prod_scale_discovery_p95(self):
        async with self.pool.acquire() as conn:
            await seed_scale(conn)
        await self.measure_discovery(complete=False)
        # A discovery call cannot consume the backlog or take the ingestion
        # lock. A read-only transaction also forbids hidden writes.
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM org_evidence_ingested WHERE producer='items'"), 22000)
            async with conn.transaction(isolation="repeatable_read", readonly=True):
                from dispatch.db import _StartupPool
                await org_discovery.candidates(_StartupPool(conn), base.OWNER, scope="org")
            # Model the job having caught up, then measure the no-backlog
            # branch too: the completeness anti-join must scan all receipts.
            await conn.execute("""INSERT INTO org_evidence_ingested(producer,source_id)
                SELECT 'items',id FROM item_events ON CONFLICT DO NOTHING"""
            )
            await org_profiles.refresh(conn)
            await conn.execute("VACUUM ANALYZE")
        await self.measure_discovery(complete=True)
        # Exercise the actual HTTP renderer too; timing ends before client
        # parsing so it measures the API response rather than two JSON walks.
        for mode in ("who", "owner_of", "directory"):
            start = time.perf_counter()
            response = await self.http.post("/org/discovery", json={"actor": base.OWNER, "scope": "org", "mode": mode})
            elapsed = time.perf_counter()-start
            self.assertEqual(response.status_code, 200)
            self.assertTrue(response.json()["coverage"]["evidence_complete"])
            print(f"DISCOVERY_HTTP {mode} seconds={elapsed:.4f} bytes={len(response.content)}", flush=True)
            self.assertLess(elapsed, 1.5)

    async def measure_discovery(self, *, complete):
        # A local socket hides N+1 regressions. Model a modest 10ms database
        # round trip, independently of CPU speed, for every awaited statement.
        measured = TimedPool(self.pool, round_trip=0.01)
        # Freeze only the display clock so byte comparisons include availability.
        from unittest.mock import patch
        with patch.object(org_db, "utcnow", return_value=org_db.utcnow()):
            for mode in ("who", "owner_of", "directory"):
                samples, digest = [], None
                for _ in range(5):
                    start = time.perf_counter()
                    result = await org_discovery.candidates(measured, base.OWNER, mode=mode, scope="org")
                    # Include JSON encoding in the budget, as on the HTTP path.
                    encoded = to_json(result)
                    samples.append(time.perf_counter()-start)
                    self.assertEqual(result["coverage"]["evidence_complete"], complete)
                    current = hashlib.sha256(encoded).hexdigest()
                    if digest is not None:
                        self.assertEqual(current, digest, "read-only discovery changed its output")
                    digest = current
                p95 = max(samples)  # nearest-rank p95 for five samples
                print(f"DISCOVERY_SCALE complete={complete} {mode} seconds={samples} p95={p95:.4f} bytes={len(encoded)} sha256={digest}", flush=True)
                if not os.environ.get("S8_DISCOVERY_PROFILE"):
                    self.assertLess(p95, 1.5, f"{mode} exceeds discovery p95 budget")
                # The native HTTP encoder must retain the previous wire bytes
                # for the production-shaped, JSON-native response.
                self.assertEqual(encoded, json.dumps(result, ensure_ascii=False, allow_nan=False,
                    separators=(",", ":")).encode())
        if os.environ.get("S8_DISCOVERY_PROFILE"):
            for query, times in sorted(measured.timings.items(), key=lambda pair: sum(pair[1]), reverse=True)[:15]:
                print(f"SQL seconds={sum(times):.4f} calls={len(times)} max={max(times):.4f} {query[:300]}", flush=True)
            query = next(q for q in measured.timings if "wanted(mid)" in q)
            async with self.pool.acquire() as conn, conn.transaction(isolation="repeatable_read", readonly=True):
                await conn.execute("SET LOCAL jit=off")
                ids = [r["id"] for r in await conn.fetch("SELECT id FROM members")]
                raw = await conn.fetchval("EXPLAIN (ANALYZE,BUFFERS,FORMAT JSON) " + query, ids, [], 201, True)
                plan = json.loads(raw)[0]
                print("EVIDENCE_PLAN " + json.dumps(plan), flush=True)
