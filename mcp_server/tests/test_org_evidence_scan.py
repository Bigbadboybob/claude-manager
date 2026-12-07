"""The bounded hub job owns ingestion; discovery and profiles only read it."""

import asyncio
import io
import json
import os
import sys
import unittest
import uuid
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from mcp_server.tests import test_org_profiles as profiles
from mcp_server.tests.test_org_api import DSN, OWNER, pid
from dispatch import db, org_db, org_discovery, org_evidence_scan, org_profiles


class Validation(unittest.IsolatedAsyncioTestCase):
    async def test_invalid_limits_are_rejected_before_database_access(self):
        for options in ({"max_seconds": 0}, {"max_seconds": float("inf")},
                        {"max_seconds": float("nan")}, {"batch_size": 0},
                        {"batch_size": 2001}, {"max_batches": 0}):
            with self.subTest(options=options), self.assertRaises(ValueError):
                await org_evidence_scan.catch_up(None, **options)

    async def test_pool_creation_is_inside_the_deadline(self):
        async def unavailable(*args, **kwargs):
            await asyncio.sleep(10)
        with patch("asyncpg.create_pool", side_effect=unavailable):
            result = await org_evidence_scan.run(max_seconds=0.05)
        self.assertEqual(result["stopped_by"], "deadline")
        self.assertLess(result["elapsed_seconds"], 1)
        self.assertEqual(result["batches"], 0)


class CliExit(unittest.TestCase):
    def test_deadline_has_a_distinct_exit_code(self):
        with patch.object(org_evidence_scan, "run", new=lambda **kwargs: None), \
                patch.object(asyncio, "run", return_value={"stopped_by": "deadline"}), \
                redirect_stdout(io.StringIO()) as output:
            self.assertEqual(org_evidence_scan.main([]), 124)
        self.assertEqual(json.loads(output.getvalue())["stopped_by"], "deadline")


@unittest.skipUnless(DSN, "set CM_ORG_TEST_DSN to disposable Postgres")
class EvidenceScanDb(unittest.IsolatedAsyncioTestCase):
    asyncSetUp = profiles.ProfilesDb.asyncSetUp
    asyncTearDown = profiles.ProfilesDb.asyncTearDown
    task = profiles.ProfilesDb.task
    initiative = profiles.ProfilesDb.initiative
    beat = profiles.ProfilesDb.beat
    board_with_holder = profiles.ProfilesDb.board_with_holder
    roster = profiles.ProfilesDb.roster
    apply = profiles.ProfilesDb.apply
    snapshot = profiles.ProfilesDb.snapshot
    swarm = profiles.ProfilesDb.swarm
    workspace_fixture = profiles.ProfilesDb.workspace_fixture
    fixture = profiles.ProfilesDb.fixture
    new_item = profiles.ProfilesDb.new_item
    set_item = profiles.ProfilesDb.set_item

    async def test_connection_initialization_is_inside_the_deadline(self):
        async def stalled(conn):
            await asyncio.sleep(10)
        with patch.object(db, "DB_DSN", DSN), patch.object(db, "_init_connection", side_effect=stalled):
            result = await org_evidence_scan.run(max_seconds=0.1)
        self.assertEqual(result["stopped_by"], "deadline")
        self.assertEqual(result["batches"], 0)
        self.assertLess(result["elapsed_seconds"], 1)

    async def test_each_producer_is_bounded_and_prior_commits_survive_a_later_timeout(self):
        await self.fixture()
        n = await self.new_item("Independent producers")
        async with self.pool.acquire() as conn:
            item = await conn.fetchval("SELECT id FROM items WHERE board_id=$1 AND number=$2", uuid.UUID(self.board["id"]), n)
            await conn.execute("""INSERT INTO groups(board_id,name,kind,epic_status,closed_at,close_record)
                SELECT $1,'Closed '||n,'epic','done',now(),jsonb_build_object('poc_member_id',$2::text)
                FROM generate_series(1,20) n""", uuid.UUID(self.board["id"]), self.mid)
            await conn.execute("""INSERT INTO item_holders(item_id,pid,role,member_id)
                SELECT $1,'reviewer-'||n,'reviewer',$2 FROM generate_series(1,20) n""", item, self.mid)
        async def stalled(*args):
            await asyncio.sleep(10)
        with patch.object(org_profiles, "ingest_epics", side_effect=stalled):
            result = await org_evidence_scan.catch_up(self.pool, batch_size=1, max_seconds=0.3)
        self.assertEqual(result["stopped_by"], "deadline")
        self.assertEqual(result["batches"], 2)
        self.assertEqual(result["processed"]["items"], 1)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM org_evidence_ingested WHERE producer='items'"), 1)
        result = await org_evidence_scan.catch_up(self.pool, batch_size=1, max_batches=1)
        self.assertEqual(result["processed"]["epics"], 1)
        self.assertEqual(result["processed"]["holds"], 1)
        self.assertTrue(all(count <= 1 for count in result["processed"].values()))
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM org_evidence_pending WHERE producer='epics'"), 19)
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM org_evidence_pending WHERE producer='holds'"), 19)
        self.assertTrue((await org_evidence_scan.catch_up(self.pool, batch_size=3))["complete"])

    async def test_concurrent_hold_changes_keep_the_new_generation_pending(self):
        await self.fixture()
        await self.new_item("Generation race", reviewer=True)
        original = org_profiles.ingest_holds
        async def changed(conn, keys):
            await original(conn, keys)
            async with self.pool.acquire() as writer:
                await writer.execute("UPDATE item_holders SET member_id=$1 WHERE role='reviewer'", self.mid)
        with patch.object(org_profiles, "ingest_holds", side_effect=changed):
            await org_evidence_scan.catch_up(self.pool, max_batches=1)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM org_evidence_pending WHERE producer='holds'"), 1)
        self.assertTrue((await org_evidence_scan.catch_up(self.pool))["complete"])

    async def test_read_snapshot_keeps_pending_coverage_after_a_concurrent_ingestion(self):
        await self.fixture()
        await org_evidence_scan.catch_up(self.pool)
        for mode in ("discovery", "member", "session"):
            n = await self.new_item("Snapshot close " + mode)
            await self.set_item(n, {"status": "done"})
            original = org_profiles.evidence_for
            async def caught_up(*args, **kwargs):
                rows = await original(*args, **kwargs)
                self.assertTrue((await org_evidence_scan.catch_up(self.pool))["complete"])
                return rows
            with patch.object(org_profiles, "evidence_for", side_effect=caught_up):
                if mode == "discovery":
                    result = await org_discovery.candidates(self.pool, OWNER, scope="org")
                    complete = result["coverage"]["evidence_complete"]
                elif mode == "member":
                    result = await org_db.get_member(self.pool, "org")
                    complete = result["evidence_complete"]
                else:
                    result = await org_db.member_for_pid(self.pool, pid(self.lane))
                    complete = result["evidence_complete"]
            self.assertFalse(complete, mode)
            self.assertTrue((await org_db.get_member(self.pool, "org"))["evidence_complete"])

    async def test_pending_bootstrap_is_one_statement_and_rerunnable(self):
        await self.fixture()
        migration = (Path(__file__).parents[2] / "sql/054_org_evidence_pending.sql").read_text()
        async with self.pool.acquire() as conn:
            await conn.execute("TRUNCATE org_evidence_pending; DELETE FROM migrations_applied WHERE name='054_org_evidence_pending'")
            await conn.execute(migration)
            before = await conn.fetch("SELECT * FROM org_evidence_pending ORDER BY producer,source_key")
            self.assertTrue(before)
            await conn.execute(migration)
            self.assertEqual(before, await conn.fetch("SELECT * FROM org_evidence_pending ORDER BY producer,source_key"))

    async def test_bounded_batches_resume_and_replay_idempotently(self):
        await self.fixture()
        n = await self.new_item("Background evidence", reviewer=True)
        await self.set_item(n, {"status": "done"})
        first = await org_evidence_scan.catch_up(self.pool, batch_size=1, max_batches=1)
        self.assertEqual(first["processed"]["items"], 1)
        self.assertEqual(first["stopped_by"], "max_batches")
        self.assertFalse(first["complete"])
        done = await org_evidence_scan.catch_up(self.pool, batch_size=2)
        self.assertTrue(done["complete"])
        self.assertEqual(done["stopped_by"], "complete")
        detail = await org_db.get_member(self.pool, "org")
        self.assertTrue(any(e["title"] == {"untrusted_text": "Background evidence"} for e in detail["evidence"]))
        async with self.pool.acquire() as conn:
            before = await conn.fetch("SELECT * FROM org_evidence ORDER BY source_key,member_id,attribution_role")
        again = await org_evidence_scan.catch_up(self.pool)
        self.assertEqual(again["processed"], dict.fromkeys(org_profiles.PRODUCERS, 0))
        self.assertEqual(done["cursors"], again["cursors"])
        async with self.pool.acquire() as conn:
            self.assertEqual(before, await conn.fetch("SELECT * FROM org_evidence ORDER BY source_key,member_id,attribution_role"))

    async def test_deadline_rolls_back_inflight_evidence_and_receipts(self):
        await self.fixture()
        n = await self.new_item("Cancelled close")
        await self.set_item(n, {"status": "done"})
        async with self.pool.acquire() as conn:
            before = await conn.fetchval("SELECT count(*) FROM org_evidence")
            ingested = await conn.fetchval("SELECT count(*) FROM org_evidence_ingested")
        original = org_profiles.ingest_event

        async def stalled(conn, event):
            await original(conn, event)
            await asyncio.sleep(10)

        with patch.object(org_profiles, "ingest_event", side_effect=stalled):
            result = await org_evidence_scan.catch_up(self.pool, max_seconds=0.2)
        self.assertEqual(result["stopped_by"], "deadline")
        self.assertEqual(result["batches"], 0)
        async with self.pool.acquire() as conn:
            self.assertEqual(before, await conn.fetchval("SELECT count(*) FROM org_evidence"))
            self.assertEqual(ingested, await conn.fetchval("SELECT count(*) FROM org_evidence_ingested"))
        self.assertTrue((await org_evidence_scan.catch_up(self.pool))["complete"])

    async def test_reads_ignore_backlog_and_do_not_wait_for_the_ingestion_lock(self):
        await self.fixture()
        await self.new_item("Pending read evidence", reviewer=True)
        async with self.pool.acquire() as locked, self.pool.acquire() as reader:
            async with locked.transaction():
                await locked.execute("SELECT pg_advisory_xact_lock(hashtext('cm_org_evidence'))")
                async with reader.transaction(isolation="repeatable_read", readonly=True), asyncio.timeout(5):
                    pool = db._StartupPool(reader)
                    discovery = await org_discovery.candidates(pool, OWNER, scope="org")
                    member = await org_db.get_member(pool, "org")
                    session = await org_db.member_for_pid(pool, pid(self.lane))
                    self.assertFalse(discovery["coverage"]["evidence_complete"])
                    self.assertFalse(member["evidence_complete"])
                    self.assertFalse(session["evidence_complete"])
                blocked = await org_evidence_scan.catch_up(self.pool, max_seconds=0.1)
                self.assertEqual(blocked["stopped_by"], "deadline")
        self.assertTrue((await org_evidence_scan.catch_up(self.pool))["complete"])

    async def test_cli_runs_against_private_dsn_and_reports_progress(self):
        await self.fixture()
        child = await asyncio.create_subprocess_exec(
            sys.executable, "-m", "dispatch.org_evidence_scan", "--max-batches", "1", "--batch-size", "1",
            env={**os.environ, "CM_DB_DSN": DSN}, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        stdout, stderr = await asyncio.wait_for(child.communicate(), 15)
        self.assertEqual(child.returncode, 0, stderr.decode())
        result = json.loads(stdout)
        self.assertEqual(result["batches"], 4)
        self.assertEqual(result["processed"]["items"], 1)
        self.assertFalse(result["complete"])
