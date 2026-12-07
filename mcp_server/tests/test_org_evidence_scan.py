"""The bounded hub job owns ingestion; discovery and profiles only read it."""

import asyncio
import json
import os
import sys
import unittest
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
