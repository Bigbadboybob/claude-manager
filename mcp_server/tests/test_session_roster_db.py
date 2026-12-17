"""Roster contracts against a disposable scratch Postgres only."""

import asyncio
import json
import os
import unittest
from pathlib import Path
from unittest.mock import patch

os.environ.setdefault("CM_DB_DSN", "postgres://stub")
os.environ.setdefault("CM_API_TOKEN", "stub")
from dispatch import db, org_db, session_roster  # noqa: E402
from dispatch.items_rules import ItemsError  # noqa: E402

DSN = os.environ.get("CM_ITEMS_TEST_DSN")


def filters(**overrides):
    return {"host": None, "member": None, "manager": None, "state": None,
            "task": None, "include_exited": False, "limit": 100, "cursor": None,
            **overrides}


def caller(**overrides):
    return {"pid": "agent:d1:lead", "daemon_id": "d1", "session_uid": "lead",
            "workspace_id": "w", "workspace_uids": [], "task_id": None,
            "generation": 1, "process_identity": 101, "global": False, "owner": False,
            **overrides}


@unittest.skipUnless(DSN, "set CM_ITEMS_TEST_DSN to a disposable scratch database")
class RosterDb(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        import asyncpg
        self.pool = await asyncpg.create_pool(DSN, min_size=1, max_size=4, init=db._init_connection)
        async with self.pool.acquire() as conn:
            await conn.execute("DROP SCHEMA public CASCADE; CREATE SCHEMA public")
        await db.init_db(self.pool)
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO members(id,handle,kind,manager_member_id,revision)
                VALUES ('mem_lead','lead','agent','mem_owner',3),
                       ('mem_child','child','agent','mem_lead',1),
                       ('mem_other','other','agent','mem_owner',1)""")
            await conn.execute("""INSERT INTO incarnations(member_id,role,pid,daemon_id,session_uid,occupancy_generation)
                VALUES ('mem_lead','main','agent:d1:lead','d1','lead',2),
                       ('mem_child','main','agent:d2:child','d2','child',1),
                       ('mem_other','main','agent:d2:other','d2','other',1)""")
            self.root = await conn.fetchval("INSERT INTO tasks(repo_url,name) VALUES ('r','root') RETURNING id")
            self.direct = await conn.fetchval("INSERT INTO tasks(repo_url,name,parent_task_id) VALUES ('r','direct',$1) RETURNING id", self.root)
            self.filed = await conn.fetchval("INSERT INTO tasks(repo_url,name,metadata) VALUES ('r','filed',$1) RETURNING id", {"filer": {"task_id": str(self.direct)}})
            self.filed2 = await conn.fetchval("INSERT INTO tasks(repo_url,name,metadata) VALUES ('r','filed2',$1) RETURNING id", {"filer": {"task_id": str(self.filed)}})
            await conn.execute("""INSERT INTO session_states(pid,daemon_id,session_uid,host_label,task_id,name,engine,state,reported_at)
                VALUES ('agent:d1:lead','d1','lead','same',$1,'lead','codex','working',now()),
                       ('agent:d2:child','d2','child','same',NULL,'child','claude-code','idle',now()),
                       ('agent:d2:other','d2','other','same',NULL,'other','codex','idle',now()),
                       ('agent:d2:tasked','d2','tasked','same',$2,'tasked','codex','idle',now()),
                       ('agent:d1:unknown','d1','unknown','same',$1,'unknown',NULL,'unknown',now()),
                       ('agent:d1:shell','d1','shell','same',$1,'shell','bash','unknown',now())""", self.root, self.filed2)
            await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,member_id,acting_as,reported_at)
                VALUES ('agent:d2:assistant','d2','assistant','mem_child','assistant',now())""")
            await conn.execute("""INSERT INTO session_states
                (pid,daemon_id,session_uid,host_label,name,engine,state,reported_at,roster_stamp_member,roster_stamp_role,roster_stamp_as_of)
                VALUES ('agent:d2:assistant','d2','assistant','same','assistant','codex','working',now(),'mem_child','assistant',now())""")

    async def asyncTearDown(self):
        await self.pool.close()

    async def query(self, c=None, f=None):
        return await session_roster.read(self.pool, c or caller(task_id=str(self.root)), f or filters(), b"fixture-key")

    async def test_antigravity_assistant_appears_in_roster(self):
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE session_states SET engine='antigravity' WHERE pid='agent:d2:assistant'")
        out = await self.query()
        self.assertIn('agent:d2:assistant', {row['session']['pid'] for row in out['rows']})

    async def test_shared_manager_scope_fixture(self):
        fixture = json.loads((Path(__file__).resolve().parents[2] /
            "holder-proto/tests/fixtures/session-scope-parity.json").read_text())
        facts = {f"agent:{entry['daemon_id']}:{entry['session_uid']}": (member['id'], entry['acting_as'])
                 for member in fixture['members'] for entry in member['assistants']}
        # Exercise the actual roster CTE and central authority code over the
        # same manager graph the Rust evaluator consumes.
        prefix = session_roster._SCOPED.split("facts AS MATERIALIZED", 1)[0].rstrip().rstrip(",")
        async with self.pool.acquire() as conn:
            for case in fixture['cases']:
                actor = facts.get(case['caller'])
                target = facts.get(case['target'])
                allowed = False
                roster_allowed = False
                if actor and target and actor[1] == 'main':
                    rows = await conn.fetch(prefix + " SELECT id FROM member_scope", None, actor[0])
                    roster_allowed = target[0] in {r['id'] for r in rows}
                    try:
                        await org_db._require_chain(conn, {'pid': case['caller']}, target[0], 'control', self_ok=True)
                        allowed = True
                    except org_db.OrgError:
                        pass
                self.assertEqual(allowed, case['allowed'], case)
                self.assertEqual(roster_allowed, case['allowed'], case)

    async def test_manager_scope_excludes_tasks_but_keeps_reports_and_cotenants(self):
        with self.assertLogs("dispatch.session_roster", level="WARNING") as logs:
            out = await self.query(c=caller(task_id=str(self.root), session_scope="manager_chain"))
        self.assertTrue(any("agent:d1:lead" in line and "agent:d2:tasked" in line
                            and "method=session_roster" in line for line in logs.output))
        self.assertEqual({r["session"]["uid"] for r in out["rows"]}, {"lead", "child", "assistant"})
        # The rollback flag retains the old task-descendant visibility.
        rollback = await self.query(c=caller(task_id=str(self.root), session_scope="task_tree"))
        self.assertIn("tasked", {r["session"]["uid"] for r in rollback["rows"]})
        # A co-tenant remains visible even for a tasked caller.
        peer = await self.query(c=caller(task_id=str(self.root), session_scope="manager_chain",
                                         workspace_uids=["unknown"]))
        self.assertEqual(peer["coverage"]["unknown_kind_omitted"], 1)

    async def test_manager_scope_assistant_sees_spawns_not_member_siblings(self):
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO org_session_facts
                (pid, daemon_id, session_uid, member_id, acting_as, managed_by_uid, reported_at)
                VALUES ('agent:d2:spawn','d2','spawn','mem_child','worker','assistant',now())""")
            await conn.execute("""INSERT INTO session_states
                (pid,daemon_id,session_uid,host_label,name,engine,state,reported_at,
                 roster_stamp_member,roster_stamp_role,roster_stamp_as_of)
                VALUES ('agent:d2:spawn','d2','spawn','same','spawn','codex','idle',now(),
                        'mem_child','worker',now())""")
        scoped = await self.query(c=caller(pid="agent:d2:assistant", daemon_id="d2",
                                           session_uid="assistant", session_scope="manager_chain"))
        self.assertEqual({r["session"]["uid"] for r in scoped["rows"]}, {"assistant", "spawn"})
        scoped_peer = await self.query(c=caller(pid="agent:d2:assistant", daemon_id="d2",
            session_uid="assistant", session_scope="manager_chain", workspace_uids=["other"]))
        self.assertEqual({r["session"]["uid"] for r in scoped_peer["rows"]}, {"assistant", "spawn", "other"})

    async def test_union_scope_filter_before_count_and_ambiguous_host(self):
        out = await self.query()
        self.assertEqual({r["session"]["uid"] for r in out["rows"]}, {"lead", "child", "assistant", "tasked"})
        self.assertEqual(out["coverage"]["unknown_kind_omitted"], 1)
        self.assertEqual(next(r for r in out["rows"] if r["session"]["uid"] == "assistant")["member"]["acting_as"], "assistant")
        self.assertEqual(next(r for r in out["rows"] if r["session"]["uid"] == "tasked")["member"]["source"], "unknown")
        with self.assertRaises(ItemsError) as exc:
            await self.query(f=filters(host="same"))
        self.assertEqual(exc.exception.code, "ambiguous_host")
        remote = await self.query(f=filters(host="d2", member="child"))
        self.assertEqual({r["session"]["uid"] for r in remote["rows"]}, {"child", "assistant"})

    async def test_cursor_scope_changes_and_global_scope(self):
        first = await self.query(f=filters(limit=1))
        self.assertTrue(first["more"])
        second = await self.query(f=filters(limit=1, cursor=first["next_cursor"]))
        self.assertNotEqual(first["rows"][0]["session"]["pid"], second["rows"][0]["session"]["pid"])
        with self.assertRaises(ItemsError):
            await self.query(f=filters(limit=1, cursor=first["next_cursor"], state="idle"))
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE members SET revision=revision+1 WHERE id='mem_lead'")
        with self.assertRaises(ItemsError):
            await self.query(f=filters(limit=1, cursor=first["next_cursor"]))
        full = await self.query(c=caller(**{"global": True}))
        self.assertIn("other", {r["session"]["uid"] for r in full["rows"]})

    async def test_taskless_local_workspace_and_stale_attribution(self):
        c = caller(pid="agent:d1:unbound", session_uid="unbound", task_id=None,
                   workspace_uids=["local"])
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO session_states(pid,daemon_id,session_uid,host_label,name,engine,state,reported_at)
                VALUES ('agent:d1:local','d1','local','same','local','codex','idle',now()),
                       ('agent:d2:local','d2','local','same','remote','codex','idle',now())""")
            await conn.execute("UPDATE org_session_facts SET reported_at=now()-interval '91 seconds' WHERE pid='agent:d2:assistant'")
        local = await self.query(c=c)
        self.assertEqual([r["session"]["pid"] for r in local["rows"]], ["agent:d1:local"])
        lead = await self.query()
        self.assertNotIn("assistant", {r["session"]["uid"] for r in lead["rows"]})

    async def test_retained_org_stamp_is_not_fresh_proof_when_session_beat_omits_it(self):
        async with self.pool.acquire() as conn:
            await conn.execute("""UPDATE session_states SET task_id=$1,
                roster_stamp_member=NULL, roster_stamp_role=NULL, reported_at=now()
                WHERE pid='agent:d2:assistant'""", self.root)
            await conn.execute("UPDATE org_session_facts SET reported_at=now() WHERE pid='agent:d2:assistant'")
        out = await self.query()
        row = next(r for r in out["rows"] if r["session"]["uid"] == "assistant")
        self.assertIsNone(row["member"]["id"])
        self.assertEqual(row["member"]["source"], "unknown")

    async def test_old_api_beat_does_not_refresh_the_retained_roster_stamp(self):
        async with self.pool.acquire() as conn:
            await conn.execute("""UPDATE session_states SET task_id=$1, reported_at=now(),
                roster_stamp_as_of=now()-interval '1 second' WHERE pid='agent:d2:assistant'""", self.root)
        out = await self.query()
        row = next(r for r in out["rows"] if r["session"]["uid"] == "assistant")
        self.assertIsNone(row["member"]["id"])

    async def test_rebinding_exposes_only_the_open_main_seat(self):
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE incarnations SET ended_at=now() WHERE member_id='mem_child' AND ended_at IS NULL")
            await conn.execute("""INSERT INTO incarnations(member_id,role,pid,daemon_id,session_uid,occupancy_generation)
                VALUES ('mem_child','main','agent:d1:new-main','d1','new-main',2)""")
            await conn.execute("""INSERT INTO session_states(pid,daemon_id,session_uid,host_label,name,engine,state,reported_at)
                VALUES ('agent:d1:new-main','d1','new-main','same','new-main','codex','idle',now())""")
        out = await self.query()
        found = {r["session"]["uid"]: r for r in out["rows"]}
        self.assertNotIn("child", found)
        self.assertEqual(found["new-main"]["member"]["acting_as"], "main")
        self.assertEqual(found["new-main"]["member"]["occupancy_generation"], 2)

    async def test_holds_and_stale_state_keep_sources_distinct(self):
        async with self.pool.acquire() as conn:
            board = await conn.fetchval("INSERT INTO boards(slug,name) VALUES ('fixture-board','fixture') RETURNING id")
            item = await conn.fetchval("""INSERT INTO items(board_id,number,title,status)
                VALUES ($1,1,'held','active') RETURNING id""", board)
            await conn.execute("INSERT INTO item_holders(item_id,pid,role) VALUES ($1,'agent:d2:child','reviewer')", item)
            await conn.execute("""UPDATE session_states SET reported_at=now()-interval '91 seconds',
                agent_state=$1 WHERE pid='agent:d2:child'""", {
                    "source": "relay", "since": 2.0, "observed_at": 3.0,
                    "detail": {"error_kind": "previous_response_not_found"}})
        out = await self.query(f=filters(state="stale"))
        row = out["rows"][0]
        self.assertEqual(row["activity"]["state"], "stale")
        self.assertEqual(row["activity"]["last_known_state"], "idle")
        self.assertEqual(row["activity"]["observed_at_host_clock"], 3.0)
        self.assertEqual(row["limit"]["recovery"], "not_exported")
        self.assertEqual(row["limit"]["error_kind"], "previous_response_not_found")
        self.assertEqual(row["items"], [{"board": "fixture-board", "board_id": str(board),
                         "board_slug_omitted": False, "n": 1, "title": "held",
                         "title_truncated": False, "status": "active", "role": "reviewer"}])

    async def test_old_exit_remains_filterable_and_labels_stale_heartbeat(self):
        async with self.pool.acquire() as conn:
            await conn.execute("""UPDATE session_states SET state='exited',
                exited_at=now()-interval '5 minutes', reported_at=now()-interval '5 minutes'
                WHERE pid='agent:d2:child'""")
        out = await self.query(f=filters(include_exited=True, state="exited"))
        row = next(r for r in out["rows"] if r["session"]["uid"] == "child")
        self.assertEqual(row["activity"]["state"], "stale")
        self.assertEqual(row["activity"]["last_known_state"], "exited")
        self.assertIsNotNone(row["exited_at_api_clock"])

    async def test_seventy_five_rows_fit_one_page_and_unknown_scope_is_not_counted(self):
        async with self.pool.acquire() as conn:
            await conn.executemany("""INSERT INTO session_states
                (pid,daemon_id,session_uid,host_label,task_id,name,engine,state,reported_at)
                VALUES ($1,'d3',$2,'batch',$3,$2,'codex','idle',now())""",
                [(f"agent:d3:u{i:03d}", f"u{i:03d}", self.root) for i in range(75)])
            await conn.execute("""INSERT INTO session_states(pid,daemon_id,session_uid,host_label,engine,state,reported_at)
                VALUES ('agent:d4:hidden','d4','hidden','hidden',NULL,'unknown',now())""")
        out = await self.query(f=filters(host="d3"))
        self.assertEqual(len(out["rows"]), 75)
        self.assertFalse(out["more"])
        self.assertEqual(out["coverage"]["unknown_kind_omitted"], 0)

    async def test_reachable_cycle_refuses_instead_of_granting_partial_reachability(self):
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE tasks SET metadata=$1 WHERE id=$2",
                               {"filer": {"task_id": str(self.filed2)}}, self.root)
        with self.assertRaises(ItemsError) as exc:
            await self.query()
        self.assertEqual(exc.exception.code, "scope_cycle")

    async def test_audit_all_old_only_including_nulls_across_batches_before_pagination(self):
        async with self.pool.acquire() as conn:
            # Duplicate edges, a cycle and a dangling non-UUID filer. UNION
            # terminates the audit walk, while task-tree reads still refuse.
            await conn.execute("UPDATE tasks SET metadata=$1 WHERE id=$2",
                               {"filer": {"task_id": str(self.root)}}, self.direct)
            await conn.execute("UPDATE tasks SET metadata=$1 WHERE id=$2",
                               {"filer": {"task_id": str(self.filed2)}}, self.root)
            await conn.execute("""INSERT INTO tasks(repo_url,name,metadata)
                VALUES ('r','dangling','{"filer":{"task_id":"invalid"}}')""")
            await conn.execute("""INSERT INTO session_states
                (pid,daemon_id,session_uid,task_id,engine,state,reported_at)
                SELECT 'agent:d2:u'||g,'d2','u'||g,$1,'codex','idle',now()
                  FROM generate_series(1,215) g""", self.filed2)
        who = caller(task_id=str(self.root), session_scope="manager_chain")
        with self.assertLogs("dispatch.session_roster", level="WARNING") as logs:
            out = await self.query(c=who, f=filters(limit=1, host="d2"))
        self.assertCountEqual([r.args[1] for r in logs.records],
                              ["agent:d2:tasked"] + [f"agent:d2:u{i}" for i in range(1, 216)])
        self.assertTrue(out["more"])
        self.assertEqual(len(out["rows"]), 1)
        self.assertNotIn("agent:d2:tasked", str(out))
        with self.assertRaises(ItemsError) as exc:
            await self.query()
        self.assertEqual(exc.exception.code, "scope_cycle")

    async def test_assistant_audit_uses_old_member_only_and_respects_filters(self):
        who = caller(pid="agent:d2:assistant", daemon_id="d2", session_uid="assistant",
                     session_scope="manager_chain")
        with self.assertLogs("dispatch.session_roster", level="WARNING") as logs:
            out = await self.query(c=who, f=filters(member="child", state="idle"))
        self.assertEqual([r.args[1] for r in logs.records], ["agent:d2:child"])
        self.assertEqual(out["rows"], [])
        with self.assertNoLogs("dispatch.session_roster", level="WARNING"):
            await self.query(c=who, f=filters(member="other"))
            await self.query(c={**who, "global": True})
            await self.query(c={**who, "workspace_uids": ["child"]})

    async def test_pool_queue_counts_against_deadline(self):
        from contextlib import AsyncExitStack
        async with AsyncExitStack() as stack:
            for _ in range(self.pool.get_max_size()):
                await stack.enter_async_context(self.pool.acquire())
            with self.assertRaises(ItemsError) as exc:
                await asyncio.wait_for(session_roster.read(
                    self.pool, caller(), filters(), b"key",
                    deadline=asyncio.get_running_loop().time() + 0.1), timeout=2)
            self.assertEqual((exc.exception.status, exc.exception.code), (503, "unavailable"))
        await self.query()

    async def test_remaining_deadline_is_local_and_spans_portal_batches(self):
        import asyncpg
        # A single-slot pool makes leaked settings or stuck checkout visible.
        async with asyncpg.create_pool(DSN, min_size=1, max_size=1,
                                       init=db._init_connection) as pool:
            async with pool.acquire() as c:
                initial = await c.fetchval("SHOW statement_timeout")
            deadline = asyncio.get_running_loop().time() + 0.6
            samples = []
            with self.assertRaises((TimeoutError, asyncpg.QueryCanceledError)):
                async with session_roster._snapshot(pool, deadline) as reader:
                    self.assertEqual(await reader.fetchval("SHOW transaction_read_only"), "on")
                    self.assertEqual(await reader.fetchval("SHOW transaction_isolation"), "repeatable read")
                    async for row in reader.audit("""
                        SELECT g, (extract(epoch FROM current_setting('statement_timeout')::interval)
                                     * 1000)::int AS remaining,
                               pg_sleep(CASE WHEN g > 200 THEN 2 ELSE 0 END)
                          FROM generate_series(1,201) g"""):
                        if row["g"] == 1:
                            await asyncio.sleep(0.05)
                        samples.append(row["remaining"])
            self.assertEqual(len(samples), 200)
            self.assertTrue(0 < samples[100] < samples[0] <= 600)
            async with pool.acquire(timeout=1) as c:
                self.assertEqual(await c.fetchval("SHOW statement_timeout"), initial)
                self.assertFalse(c.is_in_transaction())
                self.assertEqual(await c.fetchval("SELECT 1"), 1)

    async def test_query_timeout_disconnect_and_cancellation_clean_up(self):
        from types import SimpleNamespace
        import asyncpg
        from fastapi import HTTPException
        from api.items import session_roster_read
        from api.items_models import RosterBody

        async with asyncpg.create_pool(DSN, min_size=1, max_size=1,
                                       init=db._init_connection) as pool:
            async with pool.acquire() as c:
                initial = await c.fetchval("SHOW statement_timeout")
            body = RosterBody(caller=caller(session_scope="manager_chain"), filters=filters())
            for cause in ("timeout", "disconnect", "cancel"):
                with self.subTest(cause=cause):
                    blocked = asyncio.Event()
                    disconnect = asyncio.Event()

                    async def receive():
                        await disconnect.wait()
                        return {"type": "http.disconnect"}

                    async def slow(reader, pid):
                        blocked.set()
                        await reader.fetchval("SELECT pg_sleep(10) /* roster_test_blocked */")

                    req = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(pool=pool)),
                                          receive=receive)
                    with patch.object(session_roster, "_caller", slow), patch.object(
                            session_roster, "WORK_SECONDS", 0.5 if cause == "timeout" else 6):
                        task = asyncio.create_task(session_roster_read(body, req))
                        await asyncio.wait_for(blocked.wait(), 1)
                        async with self.pool.acquire() as observer:
                            async def active():
                                return await observer.fetchval("""SELECT count(*) FROM pg_stat_activity
                                    WHERE datname=current_database() AND pid <> pg_backend_pid()
                                    AND state='active' AND query LIKE '%roster_test_blocked%'""")
                            async with asyncio.timeout(1):
                                while not await active():
                                    await asyncio.sleep(0.005)
                            if cause == "cancel":
                                task.cancel()
                                with self.assertRaises(asyncio.CancelledError):
                                    await task
                            else:
                                if cause == "disconnect":
                                    disconnect.set()
                                with self.assertRaises(HTTPException) as exc:
                                    await asyncio.wait_for(task, 2)
                                self.assertEqual(exc.exception.status_code, 503)
                                self.assertEqual(exc.exception.detail["code"], "unavailable")
                                self.assertIn("disconnected" if cause == "disconnect" else "timed out",
                                              exc.exception.detail["message"])
                            self.assertEqual(await active(), 0)
                    async with pool.acquire(timeout=1) as c:
                        self.assertEqual(await c.fetchval("SHOW statement_timeout"), initial)
                        self.assertFalse(c.is_in_transaction())
                    disconnect.clear()
                    response = await asyncio.wait_for(session_roster_read(body, req), 2)
                    self.assertEqual(response.status_code, 200)
                    self.assertIn("rows", json.loads(response.body))

    async def test_roster_http_handles_body_disconnect_watch_and_refusals(self):
        import httpx
        from fastapi import FastAPI
        from api.items import router
        from dispatch.config import API_TOKEN

        app = FastAPI()
        app.state.pool = self.pool
        app.include_router(router)
        who = caller(session_scope="manager_chain", task_id=str(self.root))
        async with httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), base_url="http://fixture",
                headers={"authorization": f"Bearer {API_TOKEN}"}) as client:
            async def post(c, **params):
                return await client.post("/session-roster", json={"caller": c, "filters": params})

            response = await post(who, limit=1)
            self.assertEqual(response.status_code, 200)
            data = response.json()
            self.assertTrue(data["more"])
            self.assertEqual(data["scope_basis"]["member_id"], "mem_lead")
            self.assertEqual(len(data["rows"]), 1)
            self.assertNotIn("agent:d2:tasked", response.text)
            self.assertEqual((await post({**who, "pid": "owner"})).status_code, 422)
            self.assertEqual((await post(who, limit=101)).status_code, 422)
            self.assertEqual((await post(who, host="same")).status_code, 409)
            changed = await post(who, limit=2, cursor=data["next_cursor"])
            self.assertEqual(changed.status_code, 409)
            self.assertEqual(changed.json()["detail"]["code"], "cursor_changed")
