"""C2 consumers through real API/PG paths, with admission independently off."""
from __future__ import annotations

import asyncio
import os
import unittest
from pathlib import Path
from unittest import mock

os.environ.setdefault('CM_DB_DSN', 'postgres://stub')
os.environ.setdefault('CM_API_TOKEN', 'stub')

from dispatch import (
    db,
    gate_db,
    items_db,
    member_consumers,
    occupancy,
    org_db,
    task_object_scope,
)

DSN = os.environ.get('CM_ITEMS_TEST_DSN')
OWNER = {'pid': 'owner', 'name': 'Owner'}
HEAD = 'a' * 40
PROFILE = {'steps': [{'name': 'test', 'kind': 'rc'}], 'waivable': ['test']}


def actor(uid='subject', daemon='d1'):
    return {'pid': f'agent:{daemon}:{uid}', 'daemon_id': daemon, 'session_uid': uid, 'name': uid}


class Schema(unittest.TestCase):
    def test_default_is_off_and_schema_is_rerunnable_without_data_updates(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertFalse(member_consumers.enabled())
        text = (Path(__file__).parents[2] / 'sql/051_member_consumers.sql').read_text()
        self.assertNotRegex(text, r'\bUPDATE\s+\w+\s+SET')
        self.assertNotRegex(text, r'ADD COLUMN (?!IF NOT EXISTS)')


@unittest.skipUnless(DSN, 'requires private PostgreSQL')
class ConsumersDb(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        import asyncpg
        import httpx
        from fastapi import FastAPI

        from api.items import router as items_router
        from api.org import router as org_router

        env = mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'on'})
        env.start()
        self.addCleanup(env.stop)
        self.pool = await asyncpg.create_pool(DSN, min_size=1, max_size=5, init=db._init_connection)
        async with self.pool.acquire() as conn:
            await conn.execute('DROP SCHEMA public CASCADE; CREATE SCHEMA public;')
        await db.init_db(self.pool)
        await db.init_db(self.pool)
        app = FastAPI()
        app.state.pool = self.pool
        app.include_router(items_router)
        app.include_router(org_router)
        self.http = httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url='http://test',
                                      headers={'Authorization': f"Bearer {os.environ['CM_API_TOKEN']}"})
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO org_daemons(daemon_id,capabilities) VALUES('d1',ARRAY['occupancy_v1']),('d2',ARRAY['occupancy_v1'])")
            for uid, manager in [('mgr', 'owner'), ('subject', 'mgr')]:
                await conn.execute("INSERT INTO members(id,handle,kind,manager_member_id,occupancy_generation) VALUES($1,$2,'agent',$3,1)",
                                   f'mem_{uid}', uid, f'mem_{manager}')
                await conn.execute("INSERT INTO member_aliases(org_id,alias,member_id) VALUES('main',$1,$2)", uid, f'mem_{uid}')
                await conn.execute("INSERT INTO incarnations(member_id,role,occupancy_generation,pid,daemon_id,session_uid) VALUES($1,'main',1,$2,'d1',$3)",
                                   f'mem_{uid}', actor(uid)['pid'], uid)
                await conn.execute("INSERT INTO org_session_facts(pid,daemon_id,session_uid,member_id,acting_as,assignment_authoritative) VALUES($1,'d1',$2,$3,'main',true)",
                                   actor(uid)['pid'], uid, f'mem_{uid}')
                await conn.execute("INSERT INTO session_states(pid,daemon_id,session_uid,engine,state,name) VALUES($1,'d1',$2,'codex','working',$2)", actor(uid)['pid'], uid)
        clock = mock.patch.object(items_db, 'utcnow', return_value=items_db.utcnow())
        clock.start()
        self.addCleanup(clock.stop)

    async def asyncTearDown(self):
        await self.http.aclose()
        await self.pool.close()

    async def seed(self, *, authorities=True, grant=False):
        async with self.pool.acquire() as conn:
            self.bid = await conn.fetchval("INSERT INTO boards(slug,name,holder_idle_enabled) VALUES('work','Work',true) RETURNING id")
        r = await self.http.post('/boards/work/items', json={'actor': OWNER, 'items': [
            {'title': 'Work', 'status': 'active', 'holders': [{**actor(), 'role': 'owner'}]}]})
        self.assertEqual(r.status_code, 200, r.text)
        async with self.pool.acquire() as conn:
            self.iid = await conn.fetchval('SELECT id FROM items WHERE board_id=$1 AND number=1', self.bid)
            self.push_id = await conn.fetchval("SELECT id FROM item_pushes WHERE board_id=$1 AND kind='assigned'", self.bid)
        if authorities:
            r = await self.http.patch('/boards/work', json={'actor': OWNER,
                'orchestrator_pid': actor()['pid'], 'steward_pid': actor()['pid'],
                'gate_editors': [actor()['pid']], 'waiver_grantors': [actor()['pid']]})
            self.assertEqual(r.status_code, 200, r.text)
        if grant:
            r = await self.http.put('/boards/work/gate-profiles/check', json={'actor': OWNER,
                'profile': PROFILE, 'default': True, 'reason': 'test profile'})
            self.assertEqual(r.status_code, 200, r.text)
            self.grant = await self.issue_grant(actor())

    async def session(self, uid='next', daemon='d2', state='working'):
        who = actor(uid, daemon)
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO session_states(pid,daemon_id,session_uid,engine,state,name) VALUES($1,$2,$3,'codex',$4,$3) ON CONFLICT(pid) DO UPDATE SET state=$4,exited_at=NULL,reported_at=now()",
                               who['pid'], daemon, uid, state)
        return who

    async def claim(self, uid='next', daemon='d2', member='subject', generation=1, key=None, **extra):
        r = await self.http.post('/org/occupancy/claim', json={'actor': OWNER, 'member': member,
            'daemon_id': daemon, 'session_uid': uid, 'workspace_id': 'ws', 'expected_generation': generation,
            'replace': True, 'reason': 'replacement', 'request_id': key or f'claim:{member}:{daemon}:{uid}', **extra})
        self.assertEqual(r.status_code, 200, r.text)
        return r.json()

    async def issue_grant(self, who, **extra):
        r = await self.http.post('/boards/work/items/1/grants', json={'actor': who, 'head': HEAD,
            'step': 'test', 'kind': 'waiver', 'reason': 'dependency unavailable', 'risk': 'test deferred',
            'message_id': f"message:{who['pid']}", 'message_check': {'found': True, 'sender': who['pid'],
            'contains_head': True, 'contains_step': True, 'contains_kind': True}, **extra})
        self.assertEqual(r.status_code, 200, r.text)
        return r.json()['grant']

    async def beat(self, daemon, sessions=(), acked=(), capabilities=('occupancy_v1',)):
        r = await self.http.post(f'/hosts/{daemon}/heartbeat', json={
            'sessions': list(sessions), 'exited': [], 'acked_push_ids': list(acked), 'capabilities': list(capabilities)})
        self.assertEqual(r.status_code, 200, r.text)
        return r.json()

    async def test_off_board_response_is_byte_identical_across_a_capable_replacement(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed(grant=True)
            await self.session()
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO board_members(board_id,pid,session_uid,daemon_id,added_by) VALUES($1,'agent:d2:next','next','d2','owner')", self.bid)
            now = items_db.utcnow()
            with mock.patch.object(items_db, 'utcnow', return_value=now):
                before = await self.http.get('/boards/work')
                await self.claim()
                after = await self.http.get('/boards/work')
            self.assertEqual(before.status_code, 200, before.text)
            self.assertEqual(before.content, after.content)
            self.assertEqual(after.json()['items'][0]['holders'][0]['pid'], actor()['pid'])

    async def test_off_push_routing_and_ack_keep_the_legacy_delivery(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed()
            await self.session()
            await self.claim()
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT * FROM item_pushes WHERE id=$1', self.push_id)
                self.assertEqual((row['pid'], row['superseded_by'], row['attempts']), (actor()['pid'], None, 0))
            beat = await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}])
            self.assertIn(self.push_id, [p['id'] for p in beat['pushes']])
            await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}], [self.push_id])
            async with self.pool.acquire() as conn:
                self.assertIsNotNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', self.push_id))

    async def test_off_grant_and_editor_authority_remain_with_the_original_pid(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed(grant=True)
            who = await self.session()
            await self.claim()
            r = await self.http.put('/boards/work/gate-profiles/check', json={'actor': who,
                'profile': PROFILE, 'reason': 'successor edit'})
            self.assertEqual(r.status_code, 403, r.text)
            label = self.grant['id']
            r = await self.http.patch(f'/boards/work/items/1/grants/{label}', json={'actor': who, 'revoke': True})
            self.assertEqual(r.status_code, 403, r.text)
            r = await self.http.patch(f'/boards/work/items/1/grants/{label}', json={'actor': actor(), 'revoke': True})
            self.assertEqual(r.status_code, 200, r.text)

    async def test_off_exited_board_join_keeps_legacy_cleanup(self):
        from dispatch import board_members
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed()
            async with self.pool.acquire() as conn:
                await board_members.add(conn, await items_db._board_by_ref(conn, 'work'), actor()['pid'], added_by='owner')
                await conn.execute("UPDATE session_states SET state='exited',exited_at=now()-interval '25 hours' WHERE pid=$1", actor()['pid'])
                self.assertEqual(await board_members.end_exited(conn, 'd1'), 1)
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM board_members WHERE board_id=$1', self.bid), 0)

    async def test_off_item_detail_hides_internal_binding_and_is_byte_identical(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed()
            await self.session()
            body = {'board': 'work', 'n': 1, 'section': 'holders', 'index': 0, 'offset': 0}
            before = await self.http.post('/items/read', json=body)
            self.assertEqual(before.status_code, 200, before.text)
            self.assertNotIn('main_member_id', before.json()['data'])
            await self.claim()
            after = await self.http.post('/items/read', json=body)
            self.assertEqual(before.content, after.content)

    async def test_replacement_moves_holds_flags_capacity_scope_and_existing_launch_grant(self):
        from api import board_engine
        await self.seed(authorities=False)
        who = await self.session()
        async with self.pool.acquire() as conn:
            task = await conn.fetchval("INSERT INTO tasks(repo_url,prompt,name) VALUES('r','brief','task') RETURNING id")
            await conn.execute('UPDATE items SET task_id=$2 WHERE id=$1', self.iid, task)
            await conn.execute("INSERT INTO launch_grants(task_id,pid,daemon_id,session_uid,item_id,granted_by) VALUES($1,$2,'d1','subject',$3,'owner')", task, actor()['pid'], self.iid)
            await conn.execute("UPDATE session_states SET state='idle',state_since=now()-interval '2 hours',idle_since=now()-interval '2 hours' WHERE pid=$1", actor()['pid'])
            await conn.execute("UPDATE items SET touched_at=now()-interval '2 hours',clock_reset_at=now()-interval '2 hours' WHERE id=$1", self.iid)
        await board_engine.tick_board(self.pool, str(self.bid))
        before = (await self.http.get('/boards/work')).json()
        self.assertIn('holder_idle', [f['kind'] for f in before['flags']])
        await self.claim()
        await board_engine.tick_board(self.pool, str(self.bid))
        after = (await self.http.get('/boards/work')).json()
        self.assertEqual(after['items'][0]['holders'][0]['pid'], who['pid'])
        self.assertEqual(after['items'][0]['holders'][0]['state']['state'], 'working')
        self.assertNotIn('holder_idle', [f['kind'] for f in after['flags']])
        self.assertNotIn(who['pid'], [p['pid'] for p in after['free_capacity']])
        snapshot = await task_object_scope.snapshot(self.pool)
        self.assertEqual(snapshot['items'][0]['holders'][0]['pid'], who['pid'])
        grants = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        self.assertEqual([g['pid'] for g in grants['launch_grants']], [who['pid']])
        touched = await self.http.post('/boards/work/items/touch', json={'actor': who, 'ns': [1]})
        self.assertEqual(touched.status_code, 200, touched.text)
        self.assertEqual(touched.json()['touched'], [1])
        stale = await self.http.post('/boards/work/items/touch', json={'actor': actor(), 'ns': [1]})
        self.assertEqual(stale.json()['skipped'][0]['reason'], 'not_holder')

    async def test_assistant_delegation_does_not_turn_into_a_main_hold(self):
        await self.seed()
        helper = await self.session('helper', 'd1')
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO incarnations(member_id,role,occupancy_generation,pid,daemon_id,session_uid) VALUES('mem_subject','assistant',1,$1,'d1','helper')", helper['pid'])
            await conn.execute("INSERT INTO item_holders(item_id,pid,daemon_id,session_uid,role,member_id) VALUES($1,$2,'d1','helper','reviewer','mem_subject')", self.iid, helper['pid'])
        await self.session()
        await self.claim()
        holders = (await self.http.get('/boards/work')).json()['items'][0]['holders']
        self.assertEqual({(h['pid'], h['role']) for h in holders}, {(actor('next', 'd2')['pid'], 'owner'), (helper['pid'], 'reviewer')})

    async def check_push_replacement(self, daemon):
        await self.seed()
        who = await self.session('next', daemon)
        original_text = (await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}]))['pushes'][0]['text']
        await self.claim(daemon=daemon)
        # This ack was queued by the old process before replacement.
        await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}], [self.push_id])
        beat = await self.beat(daemon, [who | {'state': 'working', 'engine': 'codex'}])
        routed = [p for p in beat['pushes'] if p['text'] == original_text]
        self.assertEqual(len(routed), 1)
        self.assertNotEqual(routed[0]['id'], self.push_id)
        self.assertEqual(routed[0]['pid'], who['pid'])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', self.push_id), routed[0]['id'])
            self.assertIsNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', routed[0]['id']))

    async def test_pending_push_moves_across_hosts_without_a_late_ack_consuming_it(self):
        await self.check_push_replacement('d2')

    async def test_pending_push_moves_on_same_host_without_a_late_ack_consuming_it(self):
        await self.check_push_replacement('d1')

    async def test_pending_grant_keeps_content_and_successor_can_issue_edit_and_revoke(self):
        await self.seed(grant=True)
        who = await self.session()
        async with self.pool.acquire() as conn:
            original = dict(await conn.fetchrow('SELECT * FROM item_grants WHERE item_id=$1', self.iid))
        await self.claim()
        async with self.pool.acquire() as conn:
            board = await items_db._board_by_ref(conn, 'work')
            grants = await gate_db._grants(conn, board, [self.iid], {self.iid: PROFILE})
        self.assertEqual(grants[self.iid][0]['problems'], [])
        self.assertEqual(grants[self.iid][0]['grantor_pid'], actor()['pid'])
        r = await self.http.put('/boards/work/gate-profiles/check', json={'actor': who,
            'profile': PROFILE, 'reason': 'successor edit'})
        self.assertEqual(r.status_code, 200, r.text)
        second = await self.issue_grant(who)
        self.assertNotEqual(second['id'], self.grant['id'])
        stale = await self.http.patch(f"/boards/work/items/1/grants/{self.grant['id']}", json={'actor': actor(), 'revoke': True})
        self.assertEqual(stale.status_code, 403, stale.text)
        r = await self.http.patch(f"/boards/work/items/1/grants/{self.grant['id']}", json={'actor': who, 'revoke': True})
        self.assertEqual(r.status_code, 200, r.text)
        async with self.pool.acquire() as conn:
            current = dict(await conn.fetchrow('SELECT * FROM item_grants WHERE id=$1', original['id']))
        self.assertIsNotNone(current.pop('revoked_at'))
        original.pop('revoked_at')
        self.assertEqual(current, original)

    async def test_vacant_seat_keeps_pending_pushes_until_a_real_fill(self):
        await self.seed()
        r = await self.http.post('/org/occupancy/release', json={'actor': OWNER, 'daemon_id': 'd1',
            'session_uid': 'subject', 'reason': 'spawn_failed', 'request_id': 'compensate'})
        self.assertEqual(r.status_code, 200, r.text)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE item_pushes SET attempts=100 WHERE id=$1", self.push_id)
        pending = await self.beat('d1')
        self.assertEqual(pending['pushes'], [])
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT * FROM item_pushes WHERE id=$1', self.push_id)
            self.assertIsNone(row['delivered_at'])
            self.assertIsNone(row['dropped_reason'])
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), 'member:mem_subject')
        await self.session()
        await self.claim()
        beat = await self.beat('d2', [actor('next', 'd2') | {'state': 'working', 'engine': 'codex'}])
        self.assertEqual(len(beat['pushes']), 1)
        self.assertEqual(beat['pushes'][0]['attempts'], 1)

    async def test_same_uid_revive_after_24_hour_vacancy_preserves_hold_and_incarnation(self):
        from dispatch import board_members
        await self.seed()
        async with self.pool.acquire() as conn:
            await board_members.add(conn, await items_db._board_by_ref(conn, 'work'), actor()['pid'], added_by='owner')
            row = await conn.fetchrow("SELECT * FROM incarnations WHERE pid=$1 AND ended_at IS NULL", actor()['pid'])
            await conn.execute("UPDATE members SET status='vacant' WHERE id='mem_subject'")
            await conn.execute("UPDATE session_states SET state='exited',exited_at=now()-interval '25 hours' WHERE pid=$1", actor()['pid'])
            self.assertEqual(await board_members.end_exited(conn, 'd1'), 0)
        await self.session('subject', 'd1')
        revived = await self.http.post('/org/occupancy/observe', json={'daemon_id': 'd1', 'sessions': [
            {'session_uid': 'subject', 'engine': 'codex', 'reviving': True}]})
        self.assertEqual(revived.status_code, 200, revived.text)
        self.assertEqual(revived.json()['occupancies']['subject']['occupancy_id'], row['id'])
        self.assertEqual(revived.json()['occupancies']['subject']['occupancy_generation'], 1)
        self.assertEqual((await self.http.get('/boards/work')).json()['items'][0]['holders'][0]['pid'], actor()['pid'])

    async def test_persistent_and_fresh_continuous_fires_preserve_the_members_work(self):
        await self.seed()
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE members SET kind='continuous' WHERE id='mem_subject'")
            await conn.execute("INSERT INTO continuous_members(daemon_id,continuous_id,member_id) VALUES('d1','loop','mem_subject')")
            row = await conn.fetchrow("SELECT * FROM incarnations WHERE pid=$1 AND ended_at IS NULL", actor()['pid'])
        persistent = await occupancy.claim_continuous(self.pool, OWNER, daemon_id='d1', continuous_id='loop',
            session_uid='subject', workspace_id='ws', request_id='persistent-fire', reason='Persistent')
        self.assertEqual(persistent['occupancy_id'], row['id'])
        await self.session('fresh', 'd1')
        fresh = await occupancy.claim_continuous(self.pool, OWNER, daemon_id='d1', continuous_id='loop',
            session_uid='fresh', workspace_id='ws', request_id='fresh-fire', reason='Fresh')
        self.assertEqual(fresh['occupancy_generation'], 2)
        self.assertEqual((await self.http.get('/boards/work')).json()['items'][0]['holders'][0]['pid'], actor('fresh')['pid'])
        self.assertEqual(await occupancy.claim_continuous(self.pool, OWNER, daemon_id='d1', continuous_id='loop',
            session_uid='retry', workspace_id='ws', request_id='fresh-fire', reason='Fresh'), fresh)

    async def test_manager_after_brain_restart_retains_authority_over_reports(self):
        await self.seed()
        own = await self.http.post('/boards/work/items', json={'actor': OWNER, 'items': [
            {'title': 'Manager work', 'status': 'active', 'holders': [{**actor('mgr'), 'role': 'owner'}]}]})
        self.assertEqual(own.status_code, 200, own.text)
        closed = await self.http.patch('/boards/work/items', json={'actor': actor('mgr'), 'ns': [2], 'set': {'status': 'done'}})
        self.assertEqual(closed.status_code, 200, closed.text)
        who = await self.session('manager-next', 'd2')
        await self.claim('manager-next', 'd2', 'mgr')
        # A brain restart replays the same UID through observation, not a new
        # employee or main. The report is still live throughout.
        r = await self.http.post('/org/occupancy/observe', json={'daemon_id': 'd2', 'sessions': [
            {'session_uid': 'manager-next', 'engine': 'codex', 'reviving': True}]})
        self.assertEqual(r.status_code, 200, r.text)
        result = await org_db.authority(self.pool, who, 'subject', session=actor()['pid'])
        self.assertTrue(result['allowed'])
        self.assertEqual(result['acting_member'], 'mem_mgr')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM items WHERE id=$1', self.iid), 'active')

    async def test_board_admin_authority_and_cached_placement_scope_follow_the_main(self):
        await self.seed()
        who = await self.session()
        async with self.pool.acquire() as conn:
            task = await conn.fetchval("INSERT INTO tasks(repo_url,prompt,name) VALUES('r','brief','task') RETURNING id")
            await conn.execute('UPDATE items SET task_id=$2 WHERE id=$1', self.iid, task)
        await self.claim()
        snapshot = await task_object_scope.snapshot(self.pool)
        self.assertEqual(snapshot['items'][0]['admin_pids'], [who['pid']])
        self.assertEqual(snapshot['items'][0]['admin_members'], ['mem_subject'])
        r = await self.http.patch('/boards/work', json={'actor': who, 'idle_s': 60})
        self.assertEqual(r.status_code, 200, r.text)
        stale = await self.http.patch('/boards/work', json={'actor': actor(), 'idle_s': 120})
        self.assertEqual(stale.status_code, 403, stale.text)

    async def test_old_full_holder_write_preserves_binding_without_new_parameters(self):
        await self.seed()
        who = await self.session()
        await self.claim()
        r = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'set': {'holders': [{**who, 'role': 'owner'}]}})
        self.assertEqual(r.status_code, 200, r.text)
        await self.session('third', 'd1')
        await self.claim('third', 'd1', generation=2)
        self.assertEqual((await self.http.get('/boards/work')).json()['items'][0]['holders'][0]['pid'], actor('third')['pid'])

    async def test_existing_destination_hold_merges_without_duplicate_or_lost_owner(self):
        await self.seed()
        who = await self.session()
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO item_holders(item_id,pid,daemon_id,session_uid,role) VALUES($1,$2,'d2','next','reviewer')", self.iid, who['pid'])
        await self.claim()
        holders = (await self.http.get('/boards/work')).json()['items'][0]['holders']
        self.assertEqual([(h['pid'], h['role']) for h in holders], [(who['pid'], 'owner')])

    async def test_two_api_restarts_on_migrated_database_do_not_replay_handoffs(self):
        await self.seed()
        await self.session()
        await self.claim()
        before = (await self.http.get('/boards/work')).content
        await asyncio.gather(db.init_db(self.pool), db.init_db(self.pool))
        after = (await self.http.get('/boards/work')).content
        self.assertEqual(before, after)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM item_pushes WHERE board_id=$1', self.bid), 2)

    async def test_startup_with_a_single_pool_slot_completes_and_releases_its_guard(self):
        import asyncpg

        pool = await asyncpg.create_pool(DSN, min_size=1, max_size=1, init=db._init_connection)
        try:
            await asyncio.wait_for(asyncio.gather(db.init_db(pool), db.init_db(pool)), timeout=10)
            async with self.pool.acquire() as conn:
                self.assertTrue(await conn.fetchval("SELECT pg_try_advisory_lock(hashtext('cm_schema_init'))"))
                await conn.execute("SELECT pg_advisory_unlock(hashtext('cm_schema_init'))")
        finally:
            await pool.close()

    async def test_startup_guard_contention_has_a_deadline_with_consumers_on_and_off(self):
        async with self.pool.acquire() as holder:
            await holder.execute("SELECT pg_advisory_lock(hashtext('cm_schema_init'))")
            try:
                for mode in ('off', 'on'):
                    with self.subTest(mode=mode), mock.patch.dict(os.environ, {
                            'CM_MEMBER_CONSUMERS': mode, 'CM_SCHEMA_INIT_TIMEOUT_S': '0.15'}):
                        with self.assertLogs('dispatch.db', level='ERROR') as logs:
                            task = asyncio.create_task(db.init_db(self.pool))
                            done, _ = await asyncio.wait([task], timeout=2)
                            if not done:
                                task.cancel()
                                await asyncio.gather(task, return_exceptions=True)
                            self.assertTrue(done, 'startup did not observe the configured deadline')
                            with self.assertRaisesRegex(RuntimeError, 'cm_schema_init.*startup failed'):
                                await task
                        self.assertIn('CM_SCHEMA_INIT_TIMEOUT_S=0.15s', logs.output[0])
                # A contender must never release another connection's guard.
                async with self.pool.acquire() as other:
                    self.assertFalse(await other.fetchval("SELECT pg_try_advisory_lock(hashtext('cm_schema_init'))"))
            finally:
                await holder.execute("SELECT pg_advisory_unlock(hashtext('cm_schema_init'))")
        await asyncio.wait_for(db.init_db(self.pool), timeout=10)

    async def test_startup_deadline_rolls_back_and_releases_an_acquired_guard(self):
        import asyncpg

        async def paused_backfill(pool):
            async with pool.acquire() as conn:
                await conn.execute('BEGIN')
                await asyncio.Future()

        with mock.patch.dict(os.environ, {'CM_SCHEMA_INIT_TIMEOUT_S': '0.3'}), \
                mock.patch.object(occupancy, 'backfill', side_effect=paused_backfill), \
                self.assertRaisesRegex(RuntimeError, 'startup failed'):
            await asyncio.wait_for(db.init_db(self.pool), timeout=3)
        conn = await asyncpg.connect(DSN)
        try:
            self.assertTrue(await conn.fetchval("SELECT pg_try_advisory_lock(hashtext('cm_schema_init'))"))
            await conn.execute("SELECT pg_advisory_unlock(hashtext('cm_schema_init'))")
        finally:
            await conn.close()

    async def test_startup_failure_rolls_back_before_releasing_the_session_guard(self):
        async def broken_backfill(pool):
            async with pool.acquire() as conn:
                await conn.execute('BEGIN')
                await conn.execute('SELECT 1/0')

        with mock.patch.object(occupancy, 'backfill', side_effect=broken_backfill), \
                self.assertRaisesRegex(Exception, 'division by zero'):
            await db.init_db(self.pool)
        import asyncpg
        conn = await asyncpg.connect(DSN)
        try:
            self.assertTrue(await conn.fetchval("SELECT pg_try_advisory_lock(hashtext('cm_schema_init'))"))
            await conn.execute("SELECT pg_advisory_unlock(hashtext('cm_schema_init'))")
        finally:
            await conn.close()
        await asyncio.wait_for(db.init_db(self.pool), timeout=10)

    async def test_claimed_main_push_waits_until_its_process_is_in_the_heartbeat(self):
        await self.seed()
        await self.claim('staging', 'd2')
        async with self.pool.acquire() as conn:
            route = await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', self.push_id)
        # CAS can precede staging/spawn. A beat before registry insertion
        # must not hand this push to a daemon that would discard an unknown UID.
        before_spawn = await self.beat('d2')
        self.assertEqual(before_spawn['pushes'], [])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT attempts FROM item_pushes WHERE id=$1', route), 0)
            self.assertIsNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', route))
        after_spawn = await self.beat('d2', [actor('staging', 'd2') | {'state': 'working', 'engine': 'codex'}])
        self.assertEqual([p['id'] for p in after_spawn['pushes']], [route])

    async def test_old_daemon_is_unchanged_off_and_refused_before_mutation_on(self):
        await self.seed()
        before = (await self.http.get('/boards/work')).content
        r = await self.http.post('/hosts/old/heartbeat', json={'sessions': [], 'capabilities': []})
        self.assertEqual(r.status_code, 409, r.text)
        self.assertEqual((await self.http.get('/boards/work')).content, before)
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            r = await self.http.post('/hosts/old/heartbeat', json={'sessions': []})
            self.assertEqual(r.status_code, 200, r.text)
        await self.session()
        r = await self.http.post('/org/occupancy/claim', json={'actor': OWNER, 'member': 'subject',
            'daemon_id': 'd2', 'session_uid': 'next', 'workspace_id': 'ws', 'expected_generation': 1,
            'replace': True, 'reason': 'replacement', 'request_id': 'incompatible'})
        self.assertEqual(r.status_code, 409, r.text)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT pid FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL"), actor()['pid'])

    async def test_rebind_is_the_same_replacement_path_and_can_fill_a_vacancy(self):
        await self.seed()
        who = await self.session()
        r = await self.http.post('/org/members/subject/rebind_main', json={'actor': OWNER,
            'pid': who['pid'], 'reason': 'replace main', 'request_id': 'rebind'})
        self.assertEqual(r.status_code, 200, r.text)
        self.assertEqual(r.json()['holds']['handed_back'][0]['to'], who['pid'])
        await self.http.post('/org/occupancy/release', json={'actor': OWNER, 'daemon_id': 'd2',
            'session_uid': 'next', 'reason': 'spawn_failed', 'request_id': 'release-next'})
        revived = await self.session('revived', 'd1')
        r = await self.http.post('/org/members/subject/rebind_main', json={'actor': OWNER,
            'pid': revived['pid'], 'reason': 'fill vacancy', 'request_id': 'fill-vacancy'})
        self.assertEqual(r.status_code, 200, r.text)
        self.assertIsNone(r.json()['old_main'])
        self.assertEqual((await self.http.get('/boards/work')).json()['items'][0]['holders'][0]['pid'], revived['pid'])

    async def test_failed_consumer_update_rolls_back_the_whole_replacement(self):
        await self.seed()
        await self.session()
        with mock.patch.object(member_consumers, '_retarget_pushes', side_effect=RuntimeError('storage failure')), self.assertRaisesRegex(RuntimeError, 'storage failure'):
            await self.claim()
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT occupancy_generation FROM members WHERE id='mem_subject'"), 1)
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), actor()['pid'])
            self.assertIsNone(await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', self.push_id))
        await self.claim()
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), actor('next', 'd2')['pid'])
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM item_pushes WHERE board_id=$1', self.bid), 2)

    async def test_two_hosts_racing_a_fill_move_consumers_only_to_the_winner(self):
        await self.seed()
        first = await self.session('first', 'd1')
        second = await self.session('second', 'd2')
        async def submit(who):
            return await self.http.post('/org/occupancy/claim', json={'actor': OWNER, 'member': 'subject',
                'daemon_id': who['daemon_id'], 'session_uid': who['session_uid'], 'workspace_id': 'ws',
                'expected_generation': 1, 'replace': True, 'reason': 'racing replacement',
                'request_id': f"race:{who['pid']}"})
        results = await asyncio.gather(submit(first), submit(second))
        self.assertEqual(sorted(r.status_code for r in results), [200, 409])
        winner = next(r.json() for r in results if r.status_code == 200)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), winner['pid'])
            route = await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', self.push_id)
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_pushes WHERE id=$1', route), winner['pid'])
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM item_pushes WHERE board_id=$1', self.bid), 2)

    async def test_daemon_rollback_withdraws_capability_before_new_inheritance(self):
        await self.seed()
        r = await self.http.post('/hosts/d1/heartbeat', json={'sessions': [], 'capabilities': []})
        self.assertEqual(r.status_code, 409, r.text)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT capabilities FROM org_daemons WHERE daemon_id='d1'"), [])
            self.assertEqual(await conn.fetchval("SELECT state FROM session_states WHERE pid=$1", actor()['pid']), 'working')
        await self.session()
        with self.assertRaisesRegex(org_db.OrgError, 'occupancy_v1'):
            await occupancy.claim(self.pool, OWNER, 'subject', daemon_id='d2', session_uid='next',
                workspace_id='ws', expected_generation=1, replace=True, reason='replace', request_id='after-rollback')

    async def test_push_retention_removes_superseded_chain_without_resurrecting_old_delivery(self):
        from api import board_engine
        await self.seed()
        await self.session()
        await self.claim()
        async with self.pool.acquire() as conn:
            route = await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', self.push_id)
            await conn.execute("UPDATE item_pushes SET delivered_at=now()-interval '90 days' WHERE id=$1", route)
        await board_engine.close_out(self.pool)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM item_pushes WHERE board_id=$1', self.bid), 0)

    async def test_promoted_assistant_keeps_its_work_through_its_next_main_replacement(self):
        await self.seed()
        helper = await self.session('helper', 'd1')
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO org_session_facts(pid,daemon_id,session_uid,member_id,acting_as,assignment_authoritative) VALUES($1,'d1','helper','mem_subject','assistant',true)", helper['pid'])
            await conn.execute("INSERT INTO incarnations(member_id,role,occupancy_generation,pid,daemon_id,session_uid) VALUES('mem_subject','assistant',1,$1,'d1','helper')", helper['pid'])
        r = await self.http.post('/boards/work/items', json={'actor': OWNER, 'items': [
            {'title': 'Helper work', 'status': 'active', 'holders': [{**helper, 'role': 'owner'}]}]})
        self.assertEqual(r.status_code, 200, r.text)
        await org_db.promote(self.pool, OWNER, pid=helper['pid'], handle='new-member',
                             reason='independent work', with_subtree=False)
        who = await self.session('promoted-next', 'd2')
        await self.claim('promoted-next', 'd2', 'new-member')
        items = (await self.http.get('/boards/work')).json()['items']
        self.assertEqual(items[0]['holders'][0]['pid'], actor()['pid'])
        self.assertEqual(items[1]['holders'][0]['pid'], who['pid'])

    async def test_metadata_backfill_is_once_only_and_does_not_change_off_responses(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed(grant=True)
            before = (await self.http.get('/boards/work')).content
            async with self.pool.acquire() as conn:
                await conn.execute('DELETE FROM migrations_applied WHERE name=$1', member_consumers.BACKFILL)
                await conn.execute('UPDATE item_holders SET main_member_id=NULL WHERE item_id=$1', self.iid)
                await conn.execute('UPDATE item_pushes SET main_member_id=NULL WHERE board_id=$1', self.bid)
                await conn.execute('UPDATE item_grants SET grantor_member_id=NULL WHERE item_id=$1', self.iid)
                await conn.execute("UPDATE boards SET consumer_bindings='{}'::jsonb WHERE id=$1", self.bid)
            await asyncio.gather(member_consumers.backfill(self.pool), member_consumers.backfill(self.pool))
            self.assertEqual((await self.http.get('/boards/work')).content, before)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT main_member_id FROM item_holders WHERE item_id=$1', self.iid), 'mem_subject')
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM migrations_applied WHERE name=$1', member_consumers.BACKFILL), 1)

    async def test_c1_off_observed_assistant_can_be_promoted(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed()
            helper = await self.session('observed-helper', 'd1')
            async with self.pool.acquire() as conn:
                await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,
                    member_id,acting_as,assignment_authoritative)
                    VALUES($1,'d1','observed-helper','mem_subject','assistant',true)""", helper['pid'])
            observed = await self.http.post('/org/occupancy/observe', json={'daemon_id': 'd1', 'sessions': [
                {'session_uid': 'observed-helper', 'engine': 'codex', 'member_id': 'mem_subject', 'acting_as': 'assistant'}]})
            self.assertEqual(observed.status_code, 200, observed.text)
            self.assertEqual(observed.json()['occupancies']['observed-helper']['acting_as'], 'assistant')
            promoted = await org_db.promote(self.pool, OWNER, pid=helper['pid'], handle='observed-main',
                                            reason='independent work', with_subtree=False)
            self.assertEqual(promoted['member']['handle'], 'observed-main')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT role FROM incarnations WHERE pid=$1 AND ended_at IS NULL", helper['pid']), 'main')
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE pid=$1 AND role='assistant' AND ended_at IS NOT NULL", helper['pid']), 1)

    async def inferred_case(self, *, coordinator=False, inherit=True, outgoing=None):
        from api import board_engine
        await self.seed(authorities=False)
        who = await self.session()
        async with self.pool.acquire() as conn:
            root = await conn.fetchval("INSERT INTO tasks(repo_url,prompt,name) VALUES('r','root','root') RETURNING id")
            await conn.execute('UPDATE session_states SET task_id=$2 WHERE pid=$1', actor()['pid'], root)
            if coordinator:
                team = await conn.fetchval("INSERT INTO initiatives(name,slug,coordinator_task_id) VALUES('Team','team',$1) RETURNING id", root)
                await conn.execute('UPDATE boards SET initiative_id=$2 WHERE id=$1', self.bid, team)
            else:
                await conn.execute('UPDATE boards SET root_task_id=$2 WHERE id=$1', self.bid, root)
        before = await self.http.get('/boards/work')
        self.assertEqual(before.json()['board']['orchestrator']['pid'], actor()['pid'])
        if outgoing:
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE session_states SET reported_at=now()-interval '2 hours' WHERE pid=$1", actor()['pid'])
                if outgoing == 'exited':
                    await conn.execute("UPDATE session_states SET state='exited',exited_at=now() WHERE pid=$1", actor()['pid'])
        await self.claim()
        after = await self.http.get('/boards/work')
        expected = who['pid'] if inherit else actor()['pid']
        self.assertIsNotNone(after.json()['board']['orchestrator'])
        self.assertEqual(after.json()['board']['orchestrator']['pid'], expected)
        if not inherit:
            self.assertEqual(before.content, after.content)
        async with self.pool.acquire() as conn:
            self.assertIsNone(await conn.fetchval('SELECT task_id FROM session_states WHERE pid=$1', who['pid']))
            self.assertEqual(await conn.fetchval('SELECT exited_at IS NOT NULL FROM session_states WHERE pid=$1', actor()['pid']), outgoing == 'exited')
            selected = await board_engine._orchestrator_row(conn, await items_db._board_by_ref(conn, 'work'), items_db.utcnow())
            self.assertEqual(selected['pid'], expected)
        for caller, status in [(who, 200 if inherit else 403), (actor(), 403 if inherit else 200)]:
            patch = await self.http.patch('/boards/work', json={'actor': caller, 'idle_s': 60})
            self.assertEqual(patch.status_code, status, patch.text)
            edit = await self.http.put('/boards/work/gate-profiles/check', json={
                'actor': caller, 'profile': PROFILE, 'reason': 'inferred orchestrator edit'})
            self.assertEqual(edit.status_code, status, edit.text)

    async def test_inferred_root_orchestrator_follows_a_taskless_successor_while_old_main_lives(self):
        await self.inferred_case()

    async def test_inferred_coordinator_orchestrator_follows_a_taskless_successor(self):
        await self.inferred_case(coordinator=True)

    async def test_inferred_orchestrator_follows_its_member_after_the_old_main_exits(self):
        await self.inferred_case(outgoing='exited')

    async def test_inferred_orchestrator_follows_its_member_when_the_old_main_is_stale(self):
        await self.inferred_case(coordinator=True, outgoing='stale')

    async def test_off_inferred_orchestrator_keeps_legacy_bytes_and_authority(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.inferred_case(inherit=False)

    async def test_reopen_resolves_closed_holders_and_new_pushes_to_the_current_main(self):
        await self.seed()
        closed = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'set': {'status': 'done'}})
        self.assertEqual(closed.status_code, 200, closed.text)
        who = await self.session()
        await self.claim()
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), actor()['pid'])
        reopened = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'reopen': True, 'reason': 'resume work', 'set': {'status': 'active', 'description': 'successor brief'}})
        self.assertEqual(reopened.status_code, 200, reopened.text)
        self.assertEqual((await self.http.get('/boards/work')).json()['items'][0]['holders'][0]['pid'], who['pid'])
        touched = await self.http.post('/boards/work/items/touch', json={'actor': who, 'ns': [1]})
        self.assertEqual(touched.json()['touched'], [1])
        stale = await self.http.post('/boards/work/items/touch', json={'actor': actor(), 'ns': [1]})
        self.assertEqual(stale.json()['skipped'][0]['reason'], 'not_holder')
        delivered = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        descriptions = [p for p in delivered['pushes'] if p['kind'] == 'description_changed']
        self.assertEqual([p['pid'] for p in descriptions], [who['pid']])

    async def test_off_reopen_keeps_the_legacy_pid_holder(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed()
            closed = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'set': {'status': 'done'}})
            self.assertEqual(closed.status_code, 200, closed.text)
            await self.session()
            await self.claim()
            reopened = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
                'reopen': True, 'reason': 'resume work', 'set': {'status': 'active'}})
            self.assertEqual(reopened.status_code, 200, reopened.text)
            self.assertEqual((await self.http.get('/boards/work')).json()['items'][0]['holders'][0]['pid'], actor()['pid'])

    async def closed_holds_after_pid_reuse(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed(authorities=False)
            async with self.pool.acquire() as conn:
                # B sorts before A, and B's destination will be A's source.
                await conn.execute("""INSERT INTO item_holders(item_id,pid,daemon_id,session_uid,role,added_at)
                    VALUES($1,'agent:d1:mgr','d1','mgr','reviewer','2000-01-01')""", self.iid)
                await conn.execute("UPDATE item_holders SET added_at='2001-01-01' WHERE item_id=$1 AND pid=$2", self.iid, actor()['pid'])
            closed = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'set': {'status': 'done'}})
            self.assertEqual(closed.status_code, 200, closed.text)
            await self.session('free', 'd2')
            await self.claim('free', 'd2', 'subject')
            await self.claim('subject', 'd1', 'mgr')
        await member_consumers.reconcile(self.pool)
        reopened = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'reopen': True, 'reason': 'resume both members',
            'set': {'status': 'active', 'description': 'both successors need this brief'}})
        self.assertEqual(reopened.status_code, 200, reopened.text)

    async def test_reopen_preserves_member_bindings_after_off_period_pid_reuse(self):
        await self.closed_holds_after_pid_reuse()
        async with self.pool.acquire() as conn:
            holds = await conn.fetch('SELECT pid,role,main_member_id FROM item_holders WHERE item_id=$1', self.iid)
            self.assertEqual({(h['pid'], h['role'], h['main_member_id']) for h in holds}, {
                (actor('free', 'd2')['pid'], 'owner', 'mem_subject'), (actor()['pid'], 'reviewer', 'mem_mgr')})
        await self.session('third', 'd2')
        await self.claim('third', 'd2', generation=2)
        async with self.pool.acquire() as conn:
            holds = await conn.fetch('SELECT pid,main_member_id FROM item_holders WHERE item_id=$1', self.iid)
            self.assertEqual({(h['pid'], h['main_member_id']) for h in holds}, {
                (actor('third', 'd2')['pid'], 'mem_subject'), (actor()['pid'], 'mem_mgr')})

    async def test_reopen_push_projection_never_rematches_an_already_moved_destination(self):
        await self.closed_holds_after_pid_reuse()
        async with self.pool.acquire() as conn:
            pushes = await conn.fetch("SELECT pid,main_member_id FROM item_pushes WHERE board_id=$1 AND kind='description_changed'", self.bid)
            self.assertEqual({(p['pid'], p['main_member_id']) for p in pushes}, {
                (actor('free', 'd2')['pid'], 'mem_subject'), (actor()['pid'], 'mem_mgr')})
            self.assertEqual(len(pushes), 2)

    async def test_reopen_owner_promotion_grants_only_the_resolved_current_main(self):
        await self.seed(authorities=False)
        async with self.pool.acquire() as conn:
            task = await conn.fetchval("INSERT INTO tasks(repo_url,prompt,name) VALUES('r','brief','task') RETURNING id")
            await conn.execute('UPDATE items SET task_id=$2 WHERE id=$1', self.iid, task)
            await conn.execute("UPDATE item_holders SET role='reviewer' WHERE item_id=$1", self.iid)
        closed = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'set': {'status': 'done'}})
        self.assertEqual(closed.status_code, 200, closed.text)
        who = await self.session()
        await self.claim()
        reopened = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'reopen': True, 'reason': 'successor owns resumed work',
            'set': {'status': 'active', 'holders': [{**actor(), 'role': 'owner'}]}})
        self.assertEqual(reopened.status_code, 200, reopened.text)
        async with self.pool.acquire() as conn:
            grants = await conn.fetch('SELECT pid,main_member_id FROM launch_grants WHERE task_id=$1 AND revoked_at IS NULL', task)
            self.assertEqual([(g['pid'], g['main_member_id']) for g in grants], [(who['pid'], 'mem_subject')])

    async def exit_ack_case(self, *, already_exited=False):
        await self.seed()
        await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}])
        if already_exited:
            await self.beat('d1')
        real_ack = items_db._ack_pushes

        async def observed_ack(conn, *args):
            self.assertEqual(await conn.fetchval('SELECT exited_at IS NOT NULL FROM session_states WHERE pid=$1', actor()['pid']), already_exited)
            await real_ack(conn, *args)

        with mock.patch.object(items_db, '_ack_pushes', side_effect=observed_ack):
            await self.beat('d1', acked=[self.push_id])
        async with self.pool.acquire() as conn:
            self.assertIsNotNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', self.push_id))
            self.assertIsNotNone(await conn.fetchval('SELECT exited_at FROM session_states WHERE pid=$1', actor()['pid']))
        revived = await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}])
        self.assertNotIn(self.push_id, [p['id'] for p in revived['pushes']])

    async def test_current_incarnation_ack_precedes_exit_in_the_same_heartbeat(self):
        await self.exit_ack_case()

    async def test_current_incarnation_ack_is_accepted_after_an_earlier_exit_beat(self):
        await self.exit_ack_case(already_exited=True)

    async def test_vacancy_delayed_ack_keeps_the_delivery_pending_for_successor(self):
        await self.seed()
        fetched = await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}])
        self.assertIn(self.push_id, [p['id'] for p in fetched['pushes']])
        released = await self.http.post('/org/occupancy/release', json={'actor': OWNER, 'daemon_id': 'd1',
            'session_uid': 'subject', 'reason': 'spawn_failed', 'request_id': 'release-before-ack'})
        self.assertEqual(released.status_code, 200, released.text)
        await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}], [self.push_id])
        async with self.pool.acquire() as conn:
            self.assertIsNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', self.push_id))
        who = await self.session()
        await self.claim()
        pending = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        self.assertEqual(len(pending['pushes']), 1)
        self.assertNotEqual(pending['pushes'][0]['id'], self.push_id)

    async def test_same_uid_refill_has_a_new_delivery_identity_for_old_acks(self):
        await self.seed()
        await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}])
        released = await self.http.post('/org/occupancy/release', json={'actor': OWNER, 'daemon_id': 'd1',
            'session_uid': 'subject', 'reason': 'spawn_failed', 'request_id': 'same-uid-release'})
        self.assertEqual(released.status_code, 200, released.text)
        claim = await self.claim('subject', 'd1')
        await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}], [self.push_id])
        async with self.pool.acquire() as conn:
            route = await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', self.push_id)
            current = await conn.fetchrow('SELECT * FROM item_pushes WHERE id=$1', route)
            self.assertIsNone(current['delivered_at'])
            self.assertEqual(current['main_occupancy_id'], claim['occupancy_id'])

    async def test_board_join_and_replacement_share_the_member_lock(self):
        await self.seed()
        await self.session()
        async with self.pool.acquire() as conn:
            late_board = await conn.fetchval("INSERT INTO boards(slug,name) VALUES('late','Late') RETURNING id")
        async with self.pool.acquire() as guard, guard.transaction():
            await member_consumers.lock_member(guard, 'mem_subject')
            joining = asyncio.create_task(self.http.post('/boards/late/members', json={'actor': OWNER, 'pid': actor()['pid']}))
            await asyncio.sleep(.03)
            replacing = asyncio.create_task(self.claim())
            await asyncio.sleep(.03)
            self.assertFalse(joining.done())
            self.assertFalse(replacing.done())
        joined, claimed = await asyncio.wait_for(asyncio.gather(joining, replacing), timeout=5)
        self.assertEqual(joined.status_code, 200, joined.text)
        async with self.pool.acquire() as conn:
            rows = await conn.fetch('SELECT pid,main_member_id FROM board_members WHERE board_id=$1', late_board)
            self.assertEqual([(r['pid'], r['main_member_id']) for r in rows], [(claimed['pid'], 'mem_subject')])
        removed = await self.http.post('/boards/late/members/remove', json={'actor': OWNER, 'pid': claimed['pid']})
        self.assertEqual(removed.status_code, 200, removed.text)
        self.assertTrue(removed.json()['removed'])
        await self.session('third', 'd1')
        await self.claim('third', 'd1', generation=2)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM board_members WHERE board_id=$1', late_board), 0)

    async def test_enable_preserves_both_members_when_a_former_main_pid_was_reused(self):
        from dispatch import board_members
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
            await self.seed()
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO item_holders(item_id,pid,daemon_id,session_uid,role) VALUES($1,'agent:d1:mgr','d1','mgr','reviewer')", self.iid)
                board = await items_db._board_by_ref(conn, 'work')
                await board_members.add(conn, board, actor()['pid'], added_by='owner')
                await board_members.add(conn, board, actor('mgr')['pid'], added_by='owner')
            allowed = [actor()['pid'], actor('mgr')['pid']]
            patch = await self.http.patch('/boards/work', json={'actor': OWNER,
                'gate_editors': allowed, 'waiver_grantors': allowed})
            self.assertEqual(patch.status_code, 200, patch.text)
            await self.session('free', 'd2')
            await self.claim('free', 'd2', 'subject')
            await self.claim('subject', 'd1', 'mgr')
        await member_consumers.reconcile(self.pool)
        async with self.pool.acquire() as conn:
            holds = await conn.fetch('SELECT pid,role,main_member_id FROM item_holders WHERE item_id=$1', self.iid)
            self.assertEqual({(h['pid'], h['role'], h['main_member_id']) for h in holds}, {
                (actor('free', 'd2')['pid'], 'owner', 'mem_subject'), (actor()['pid'], 'reviewer', 'mem_mgr')})
            joins = await conn.fetch('SELECT pid,main_member_id FROM board_members WHERE board_id=$1', self.bid)
            self.assertEqual({(j['pid'], j['main_member_id']) for j in joins}, {
                (actor('free', 'd2')['pid'], 'mem_subject'), (actor()['pid'], 'mem_mgr')})
        settings = (await self.http.get('/boards/work')).json()['board']['settings']
        for field in ('gate_editors', 'waiver_grantors'):
            self.assertEqual(set(settings[field]), {actor('free', 'd2')['pid'], actor()['pid']})
