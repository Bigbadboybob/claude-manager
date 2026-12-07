"""S6 C1 central occupancy against a private PostgreSQL cluster."""
from __future__ import annotations

import asyncio
import os
import unittest
from pathlib import Path
from unittest import mock

os.environ.setdefault("CM_DB_DSN", "postgres://stub")
os.environ.setdefault("CM_API_TOKEN", "stub")

from dispatch import db, occupancy, org_db  # noqa: E402

DSN = os.environ.get("CM_ITEMS_TEST_DSN")
OWNER = {"pid": "owner", "name": "Owner"}


class Schema(unittest.TestCase):
    def test_schema_is_rerunnable_ddl_without_backfill_updates(self):
        text = (Path(__file__).parents[2] / "sql/050_occupancy_core.sql").read_text()
        self.assertNotIn("UPDATE ", text)
        self.assertIn("CREATE TABLE IF NOT EXISTS occupancy_claims", text)


@unittest.skipUnless(DSN, "requires private PostgreSQL")
class OccupancyDb(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        import asyncpg
        import httpx
        from fastapi import FastAPI
        from api.org import router

        self.pool = await asyncpg.create_pool(DSN, min_size=1, max_size=5, init=db._init_connection)
        async with self.pool.acquire() as conn:
            await conn.execute("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
        await db.init_db(self.pool)
        await db.init_db(self.pool)
        app = FastAPI()
        app.state.pool = self.pool
        app.include_router(router)
        self.http = httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://t",
                                      headers={"Authorization": f"Bearer {os.environ['CM_API_TOKEN']}"})
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO org_daemons(daemon_id,capabilities) VALUES('d1',ARRAY['occupancy_v1']),('d2',ARRAY['occupancy_v1'])")
            for member, manager in [("mgr", "owner"), ("subject", "mgr")]:
                await conn.execute("""INSERT INTO members(id,handle,kind,manager_member_id,occupancy_generation)
                    VALUES($1,$2,'agent',$3,1)""", f"mem_{member}", member, f"mem_{manager}")
                await conn.execute("INSERT INTO member_aliases(org_id,alias,member_id) VALUES('main',$1,$2)", member, f"mem_{member}")
                await conn.execute("""INSERT INTO incarnations(member_id,role,occupancy_generation,pid,daemon_id,session_uid)
                    VALUES($1,'main',1,$2,'d1',$3)""", f"mem_{member}", f"agent:d1:{member}", member)
                await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,member_id,acting_as,assignment_authoritative)
                    VALUES($1,'d1',$2,$3,'main',true)""", f"agent:d1:{member}", member, f"mem_{member}")
                await conn.execute("""INSERT INTO session_states(pid,daemon_id,session_uid,engine,state)
                    VALUES($1,'d1',$2,'codex','working')""", f"agent:d1:{member}", member)

    async def asyncTearDown(self):
        await self.http.aclose()
        await self.pool.close()

    async def claim(self, uid, *, member="subject", daemon="d1", generation=1, key=None, **extra):
        return await self.http.post("/org/occupancy/claim", json={
            "actor": OWNER, "member": member, "daemon_id": daemon, "session_uid": uid,
            "workspace_id": "ws", "expected_generation": generation, "replace": True,
            "reason": "replacement", "request_id": key or f"claim:{daemon}:{uid}", **extra})

    async def observe(self, uid, **extra):
        response = await self.http.post("/org/occupancy/observe", json={"daemon_id": "d1", "sessions": [
            {"session_uid": uid, "engine": "codex", "workspace_id": "ws", "reviving": True, **extra}]})
        self.assertEqual(response.status_code, 200, response.text)
        return response.json()["occupancies"][uid]

    async def seed_hold_and_push(self, pid="agent:d1:subject"):
        async with self.pool.acquire() as conn:
            board = await conn.fetchval("INSERT INTO boards(slug,name) VALUES('work','Work') RETURNING id")
            item = await conn.fetchval("INSERT INTO items(board_id,number,title,status) VALUES($1,1,'Work','active') RETURNING id", board)
            await conn.execute("INSERT INTO item_holders(item_id,pid,role) VALUES($1,$2,'owner')", item, pid)
            push = await conn.fetchval("""INSERT INTO item_pushes(board_id,daemon_id,session_uid,pid,kind,text,dedupe)
                VALUES($1,'d1','subject',$2,'assigned','Work','push-1') RETURNING id""", board, pid)
        return item, push

    async def test_two_hosts_race_one_generation_and_claim_does_not_move_holds(self):
        item, push = await self.seed_hold_and_push()
        first, second = await asyncio.gather(self.claim("new-a"), self.claim("new-b", daemon="d2"))
        self.assertEqual(sorted([first.status_code, second.status_code]), [200, 409])
        winner = next(r.json() for r in (first, second) if r.status_code == 200)
        self.assertEqual(winner["occupancy_generation"], 2)
        self.assertIsNotNone(winner["predecessor"])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"), 1)
            self.assertEqual(await conn.fetchval("SELECT pid FROM item_holders WHERE item_id=$1", item), "agent:d1:subject")
            self.assertEqual(await conn.fetchval("SELECT pid FROM item_pushes WHERE id=$1", push), "agent:d1:subject")

    async def test_same_uid_recovery_and_repeated_claim_keep_the_row_and_generation(self):
        first = await self.claim("subject", generation=0)
        self.assertEqual(first.status_code, 200, first.text)
        row = first.json()
        self.assertEqual(row["occupancy_generation"], 1)
        self.assertEqual(await self.observe("subject"), row)
        self.assertEqual((await self.claim("subject", generation=0)).json(), row)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE pid='agent:d1:subject'"), 1)

    async def test_lost_claim_reply_replays_but_not_after_another_replacement(self):
        first = await self.claim("new", key="stable")
        self.assertEqual(first.status_code, 200, first.text)
        self.assertEqual((await self.claim("new", key="stable")).json(), first.json())
        conflict = await self.claim("other", key="stable")
        # A retry may have minted a different UID before it replays the same
        # durable fire token.  While the accepted row is still live, replay
        # returns that original claim rather than minting a second main.
        self.assertEqual(conflict.status_code, 200, conflict.text)
        self.assertEqual(conflict.json(), first.json())
        self.assertEqual((await self.claim("successor", generation=2)).status_code, 200)
        stale = await self.claim("new", key="stable")
        self.assertEqual(stale.json()["detail"]["code"], "occupancy_conflict")

    async def test_fire_token_retry_after_compensation_reuses_the_original_uid(self):
        first = await self.claim("retry-uid", key="fire-token-1")
        self.assertEqual(first.status_code, 200, first.text)
        old = first.json()
        released = await self.http.post("/org/occupancy/release", json={
            "actor": OWNER, "daemon_id": "d1", "session_uid": "retry-uid",
            "occupancy_id": old["occupancy_id"],
            "occupancy_generation": old["occupancy_generation"],
            "reason": "spawn_failed", "request_id": "release-fire-token-1"})
        self.assertEqual(released.status_code, 200, released.text)
        retried = await self.claim("minted-after-restart", key="fire-token-1")
        self.assertEqual(retried.status_code, 200, retried.text)
        self.assertEqual(retried.json()["session_uid"], "retry-uid")

    async def test_repeated_compensation_replay_uses_original_uid_and_current_generation(self):
        original = await self.claim("durable-original", key="durable-replay")
        self.assertEqual(original.status_code, 200, original.text)
        row = original.json()
        for attempt in range(3):
            release_id = f"release:{row['occupancy_id']}:{row['occupancy_generation']}"
            release_body = {"actor": OWNER, "daemon_id": "d1", "session_uid": row["session_uid"],
                            "occupancy_id": row["occupancy_id"], "occupancy_generation": row["occupancy_generation"],
                            "reason": "spawn_failed", "request_id": release_id}
            released = await self.http.post("/org/occupancy/release", json=release_body)
            self.assertEqual(released.status_code, 200, released.text)
            self.assertTrue(released.json()["released"])
            replay = await self.claim(f"discarded-retry-{attempt}", generation=row["occupancy_generation"], key="durable-replay")
            self.assertEqual(replay.status_code, 200, replay.text)
            admitted = replay.json()
            self.assertEqual(admitted["session_uid"], "durable-original")
            self.assertEqual(admitted["occupancy_generation"], row["occupancy_generation"] + 1)
            self.assertNotEqual(admitted["occupancy_id"], row["occupancy_id"])
            # A delayed compensation retry must not close the new incarnation.
            delayed = await self.http.post("/org/occupancy/release", json=release_body)
            self.assertEqual(delayed.json(), released.json())
            async with self.pool.acquire() as conn:
                live = await conn.fetchrow("SELECT * FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL")
                self.assertEqual(live["id"], admitted["occupancy_id"])
                stored = await conn.fetchval("SELECT request FROM occupancy_claims WHERE daemon_id='d1' AND request_id='durable-replay'")
                self.assertEqual(stored["session_uid"], "durable-original")
            row = admitted

    async def test_replay_cannot_reclaim_after_a_newer_replacement_was_released(self):
        first = await self.claim("old-intent", key="old-intent-key")
        self.assertEqual(first.status_code, 200, first.text)
        replacement = await self.claim("new-intent", generation=first.json()["occupancy_generation"])
        self.assertEqual(replacement.status_code, 200, replacement.text)
        row = replacement.json()
        released = await self.http.post("/org/occupancy/release", json={
            "actor": OWNER, "daemon_id": "d1", "session_uid": "new-intent",
            "occupancy_id": row["occupancy_id"], "occupancy_generation": row["occupancy_generation"],
            "reason": "spawn_failed", "request_id": "release-new-intent"})
        self.assertTrue(released.json()["released"])
        stale = await self.claim("old-intent", key="old-intent-key")
        self.assertEqual(stale.status_code, 409, stale.text)
        self.assertEqual(stale.json()["detail"]["code"], "occupancy_conflict")

    async def test_replaced_main_revives_as_assistant_with_notice_and_no_new_main(self):
        replacement = await self.claim("new")
        self.assertEqual(replacement.status_code, 200, replacement.text)
        revived = await self.observe("subject", member_id="mem_subject", acting_as="main")
        self.assertEqual(revived["acting_as"], "assistant")
        self.assertIn("replaced", revived["notice"])
        self.assertEqual((await self.observe("subject"))["occupancy_id"], revived["occupancy_id"])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE pid='agent:d1:subject'"), 2)
            self.assertEqual(await conn.fetchval("SELECT pid FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"), "agent:d1:new")

    async def test_revive_after_vacancy_keeps_occupancy_and_clears_vacancy(self):
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE members SET status='vacant' WHERE id='mem_subject'")
        row = await self.observe("subject")
        self.assertEqual(row["occupancy_generation"], 1)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT status FROM members WHERE id='mem_subject'"), "active")

    async def test_fencing_defaults_to_shadow_and_enforcement_checks_generation(self):
        actor = {"pid": "agent:d1:mgr", "member_id": "mem_mgr", "occupancy_generation": 0}
        body = {"actor": actor, "manager": "mgr", "reason": "same manager"}
        with mock.patch.dict(os.environ, {"CM_OCCUPANCY_FENCING": "shadow"}), self.assertLogs("cm.occupancy", level="WARNING") as logs:
            result = await self.http.post("/org/members/subject/move", json=body)
        self.assertEqual(result.status_code, 200, result.text)
        self.assertIn('"method": "move"', logs.output[0])
        self.assertIn('"member": "mem_mgr"', logs.output[0])
        with mock.patch.dict(os.environ, {"CM_OCCUPANCY_FENCING": "enforce"}):
            result = await self.http.post("/org/members/subject/move", json=body)
        self.assertEqual(result.json()["detail"]["code"], "not_main_session")

    async def test_backfill_is_marker_gated_and_uses_only_current_occupancy(self):
        item, push = await self.seed_hold_and_push()
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO incarnations(member_id,role,occupancy_generation,pid,daemon_id,session_uid)
                VALUES('mem_subject','standby',1,'agent:d1:standby','d1','standby')""")
            standby_item = await conn.fetchval("INSERT INTO items(board_id,number,title,status) SELECT board_id,2,'Standby','active' FROM items WHERE id=$1 RETURNING id", item)
            await conn.execute("INSERT INTO item_holders(item_id,pid,role) VALUES($1,'agent:d1:standby','owner')", standby_item)
            await conn.execute("DELETE FROM migrations_applied WHERE name=$1", occupancy.BACKFILL)
        await asyncio.gather(occupancy.backfill(self.pool), occupancy.backfill(self.pool))
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT member_id FROM item_holders WHERE item_id=$1", item), "mem_subject")
            self.assertEqual(await conn.fetchval("SELECT member_id FROM item_pushes WHERE id=$1", push), "mem_subject")
            self.assertIsNone(await conn.fetchval("SELECT member_id FROM item_holders WHERE item_id=$1", standby_item))
            await conn.execute("UPDATE item_holders SET member_id=NULL WHERE item_id=$1", item)
        await occupancy.backfill(self.pool)
        async with self.pool.acquire() as conn:
            self.assertIsNone(await conn.fetchval("SELECT member_id FROM item_holders WHERE item_id=$1", item))

    async def test_same_uid_rebind_is_idempotent_without_manual_hold_transfer(self):
        response = await self.http.post("/org/members/subject/rebind_main", json={
            "actor": OWNER, "pid": "agent:d1:subject", "reason": "same uid"})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(response.json()["member"]["main"]["occupancy_generation"], 1)

    async def test_fresh_claim_has_generation_plus_one_and_predecessor(self):
        response = await self.claim("fresh-main")
        self.assertEqual(response.status_code, 200, response.text)
        row = response.json()
        self.assertEqual(row["occupancy_generation"], 2)
        self.assertIsNotNone(row["predecessor"])

    async def test_persistent_same_uid_does_not_bump_generation_or_add_row(self):
        first = await self.claim("subject", generation=0)
        self.assertEqual(first.status_code, 200, first.text)
        second = await self.claim("subject", generation=0)
        self.assertEqual(second.status_code, 200, second.text)
        self.assertEqual(first.json(), second.json())
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE pid='agent:d1:subject'"), 1)

    async def test_dead_persistent_respawn_replaces_main_with_predecessor(self):
        response = await self.claim("respawned")
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(response.json()["occupancy_generation"], 2)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"), 1)

    async def test_lost_cas_never_accepts_a_second_main(self):
        first, second = await asyncio.gather(self.claim("winner"), self.claim("loser", daemon="d2"))
        self.assertEqual(sorted((first.status_code, second.status_code)), [200, 409])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"), 1)

    async def test_release_after_claim_closes_the_claim_idempotently(self):
        claimed = await self.claim("to-release")
        self.assertEqual(claimed.status_code, 200, claimed.text)
        response = await self.http.post("/org/occupancy/release", json={
            "actor": OWNER, "daemon_id": "d1", "session_uid": "to-release",
            "reason": "spawn_failed", "request_id": "release-to-release"})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertTrue(response.json()["released"])
        replay = await self.http.post("/org/occupancy/release", json={
            "actor": OWNER, "daemon_id": "d1", "session_uid": "to-release",
            "reason": "spawn_failed", "request_id": "release-to-release"})
        self.assertEqual(replay.json(), response.json())
        async with self.pool.acquire() as conn:
            self.assertIsNone(await conn.fetchval("SELECT pid FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"))

    async def test_release_generation_binding_does_not_close_a_replacement(self):
        claimed = await self.claim("old-main")
        self.assertEqual(claimed.status_code, 200, claimed.text)
        old = claimed.json()
        replacement = await self.claim("new-main", generation=old["occupancy_generation"])
        self.assertEqual(replacement.status_code, 200, replacement.text)
        response = await self.http.post("/org/occupancy/release", json={
            "actor": OWNER, "daemon_id": "d1", "session_uid": "new-main",
            "occupancy_id": old["occupancy_id"],
            "occupancy_generation": old["occupancy_generation"],
            "reason": "late_spawn_failed", "request_id": "release-old-generation"})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertFalse(response.json()["released"])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval(
                "SELECT session_uid FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"),
                "new-main")

    async def test_old_host_without_occupancy_capability_refuses_claim_without_mutating(self):
        async with self.pool.acquire() as conn:
            await conn.execute("DELETE FROM org_daemons WHERE daemon_id='d1'")
        response = await self.claim("legacy-host")
        self.assertEqual(response.status_code, 409, response.text)
        self.assertEqual(response.json()["detail"]["code"], "occupancy_unsupported")

    async def test_old_host_without_occupancy_capability_makes_no_observation(self):
        async with self.pool.acquire() as conn:
            await conn.execute("DELETE FROM org_daemons WHERE daemon_id='d1'")
        response = await self.http.post("/org/occupancy/observe", json={
            "daemon_id": "d1", "sessions": [{"session_uid": "subject", "engine": "codex"}]})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertEqual(response.json(), {"occupancies": {}})

    def test_member_no_checkout_refusal_names_member_and_host(self):
        self.assertEqual(
            occupancy.missing_checkout_message("lane", "sessions"),
            "member 'lane' has no home or stream checkout on host 'sessions'; create its checkout on that host before filling the seat",
        )

    async def test_observed_assistant_can_be_promoted_with_consumers_off(self):
        with mock.patch.dict(os.environ, {"CM_MEMBER_CONSUMERS": "off"}):
            async with self.pool.acquire() as conn:
                await conn.execute("""INSERT INTO session_states(pid,daemon_id,session_uid,engine,state)
                    VALUES('agent:d1:helper','d1','helper','codex','working')""")
                await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,
                    member_id,acting_as,assignment_authoritative)
                    VALUES('agent:d1:helper','d1','helper','mem_subject','assistant',true)""")
            observed = await self.observe("helper", member_id="mem_subject", acting_as="assistant")
            self.assertEqual(observed["acting_as"], "assistant")
            promoted = await org_db.promote(self.pool, OWNER, pid="agent:d1:helper", handle="helper-main",
                                            reason="independent work", with_subtree=False)
            self.assertEqual(promoted["member"]["handle"], "helper-main")
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("""SELECT role FROM incarnations
                    WHERE pid='agent:d1:helper' AND ended_at IS NULL"""), "main")
                self.assertEqual(await conn.fetchval("""SELECT count(*) FROM incarnations
                    WHERE pid='agent:d1:helper' AND role='assistant' AND ended_at IS NOT NULL"""), 1)
