"""C3 API/PG acceptance and OFF parity; messaging has replicated Rust tests."""
from __future__ import annotations

import asyncio
import os
import unittest
from pathlib import Path
from unittest import mock

from dispatch import member_continuity

DSN = os.environ.get('CM_ITEMS_TEST_DSN')


class Schema(unittest.TestCase):
    def test_default_is_off_and_schema_has_no_data_updates(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertFalse(member_continuity.enabled())
        text = (Path(__file__).parents[2] / 'sql/052_member_continuity.sql').read_text()
        self.assertNotRegex(text, r'\bUPDATE\s+\w+\s+SET')
        self.assertNotIn('CREATE TRIGGER', text)

    def test_continuity_switch_is_independent_of_consumer_inheritance(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'on'}, clear=True):
            self.assertFalse(member_continuity.enabled())
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'on'}, clear=True):
            self.assertTrue(member_continuity.enabled())


@unittest.skipUnless(DSN, 'requires private PostgreSQL')
class ContinuityDb(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        from . import test_member_consumers as base
        self.base = base.ConsumersDb
        await self.base.asyncSetUp(self)
        env = mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'on'})
        env.start()
        self.addCleanup(env.stop)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE org_daemons SET capabilities=ARRAY['occupancy_v1','member_continuity_v1']")

    async def asyncTearDown(self):
        await self.base.asyncTearDown(self)

    async def seed(self, **kwargs):
        return await self.base.seed(self, **kwargs)

    async def session(self, *args, **kwargs):
        return await self.base.session(self, *args, **kwargs)

    async def claim(self, *args, **kwargs):
        return await self.base.claim(self, *args, **kwargs)

    async def beat(self, daemon, sessions=(), acked=()):
        return await self.base.beat(self, daemon, sessions, acked,
            capabilities=('occupancy_v1', 'member_continuity_v1'))

    async def checklist(self, who, member='subject'):
        response = await self.http.post(f'/org/members/{member}/handover', json={'actor': who})
        self.assertEqual(response.status_code, 200, response.text)
        return response.json()['handovers']

    async def decide(self, who, entry, decision='accept', member='subject', key=None):
        response = await self.http.post(f'/org/members/{member}/handover', json={'actor': who,
            'decision': decision, 'entry_id': entry['id'], 'reason': 'explicit responsibility decision',
            'request_id': key or f"{decision}:{entry['id']}"})
        self.assertEqual(response.status_code, 200, response.text)
        return response.json()

    async def source_resources(self):
        from .test_member_consumers import actor
        projection = await member_continuity.projection(self.pool)
        source = next(r for r in projection['members'] if r['id'] == 'mem_subject')
        await member_continuity.projection(self.pool, daemon_id='d1', facts=[{'pid': actor()['pid'],
            'occupancy_id': source['occupancy_id'], 'resources': {
                'monitors': [{'id': 'watch-main', 'scope': {'channel': 'work'}, 'mode': 'continuous'}],
                'workspaces': [{'id': 'stream', 'daemon_id': 'd1', 'path': '/tracked/checkout', 'dirty_state': 'dirty'}]}}])

    async def test_projection_is_api_owned_stable_across_restart_and_moves_only_on_replacement(self):
        from dispatch import db
        first = await member_continuity.projection(self.pool)
        self.assertTrue(first['enabled'])
        subject = next(r for r in first['members'] if r['id'] == 'mem_subject')
        self.assertEqual(subject['pid'], 'agent:d1:subject')
        self.assertEqual(subject['main_history'], ['agent:d1:subject'])
        await db.init_db(self.pool)
        self.assertEqual(await member_continuity.projection(self.pool), first)
        await self.session()
        await self.claim()
        after = await member_continuity.projection(self.pool)
        self.assertGreater(after['revision'], first['revision'])
        subject = next(r for r in after['members'] if r['id'] == 'mem_subject')
        self.assertEqual(subject['pid'], 'agent:d2:next')
        self.assertEqual(subject['main_history'], ['agent:d1:subject', 'agent:d2:next'])
        self.assertEqual(await member_continuity.projection(self.pool), after)

    async def test_continuity_off_keeps_board_bytes_with_loaded_projection_and_capable_successor(self):
        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        loaded = await member_continuity.projection(self.pool)
        self.assertTrue(loaded['enabled'])
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            before = await self.http.get('/boards/work')
            # C2 also off is the legacy boundary; loaded C3 data cannot
            # activate handover or alter any of its public response bytes.
            with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'off'}):
                await self.session()
                await self.claim()
            after = await self.http.get('/boards/work')
            self.assertEqual(before.content, after.content)
            disabled = await member_continuity.projection(self.pool)
            self.assertFalse(disabled['enabled'])
            self.assertGreater(disabled['revision'], loaded['revision'])
            self.assertEqual(disabled['members'], [])
            self.assertEqual((await self.http.post('/boards/work/items/touch',
                json={'actor': OWNER, 'ns': [1]})).status_code, 200)

    async def test_old_daemon_blocks_on_activation_but_does_not_change_off_behavior(self):
        from dispatch import org_db
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE org_daemons SET capabilities=ARRAY['occupancy_v1'] WHERE daemon_id='d1'")
        with self.assertRaises(org_db.OrgError) as caught:
            await member_continuity.projection(self.pool)
        self.assertEqual(caught.exception.code, 'member_continuity_unsupported')
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            self.assertIsNone(await member_continuity.projection(self.pool))

    async def test_replacement_checklist_requires_each_entry_and_acceptance_unpauses_pushes(self):
        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        changed = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'set': {'status': 'active', 'job': 'running a declared job', 'eta': '1h'}})
        self.assertEqual(changed.status_code, 200, changed.text)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE item_holders SET role='reviewer' WHERE item_id=$1", self.iid)
        await self.source_resources()
        who = await self.session()
        await self.claim()
        handover = (await self.checklist(who))[-1]
        self.assertEqual(handover['phase'], 'reconciling')
        self.assertTrue({'item', 'push', 'job', 'review', 'monitor', 'workspace', 'untracked'} <= {e['kind'] for e in handover['entries']})
        self.assertEqual(next(e['detail']['dirty_state'] for e in handover['entries'] if e['kind'] == 'workspace'), 'dirty')
        paused = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        self.assertEqual(paused['pushes'], [])
        board = (await self.http.get('/boards/work')).json()
        self.assertIn('handover', [f['kind'] for f in board['flags']])
        for entry in handover['entries']:
            await self.decide(who, entry)
        self.assertEqual((await self.checklist(who))[-1]['phase'], 'ready')
        self.assertNotIn('handover', [f['kind'] for f in (await self.http.get('/boards/work')).json()['flags']])
        delivered = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        self.assertTrue(delivered['pushes'])

    async def test_release_hands_item_and_pending_push_to_manager_without_destroying_observed_resources(self):
        from .test_member_consumers import actor
        await self.seed(authorities=False)
        await self.source_resources()
        who = await self.session()
        await self.claim()
        handover = (await self.checklist(who))[-1]
        for entry in handover['entries']:
            await self.decide(who, entry, 'release')
        self.assertEqual((await self.checklist(who))[-1]['phase'], 'ready')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), actor('mgr')['pid'])
            pending = await conn.fetch('SELECT pid,text FROM item_pushes WHERE board_id=$1 AND delivered_at IS NULL AND superseded_by IS NULL', self.bid)
            self.assertTrue(pending)
            self.assertEqual({p['pid'] for p in pending}, {actor('mgr')['pid']})
            resources = await conn.fetchval('SELECT resources FROM member_continuity_facts WHERE pid=$1', actor()['pid'])
            self.assertEqual(resources['workspaces'][0]['dirty_state'], 'dirty')
            self.assertEqual(resources['monitors'][0]['id'], 'watch-main')

    async def test_replacement_during_handover_survives_api_restart_and_same_uid_brain_recovery(self):
        from dispatch import db

        from .test_member_consumers import actor
        await self.seed(authorities=False)
        await self.source_resources()
        b = await self.session('b', 'd2')
        await self.claim('b', 'd2')
        first = (await self.checklist(b))[-1]
        await self.decide(b, next(e for e in first['entries'] if e['kind'] == 'item'))
        c = await self.session('c', 'd2')
        await self.claim('c', 'd2', generation=2)
        continued = (await self.checklist(c))[-1]
        self.assertEqual(len([e for e in continued['entries'] if e['kind'] == 'push']), 1)
        self.assertIn('monitor', [e['kind'] for e in continued['entries']])
        self.assertEqual(next(e for e in continued['entries'] if e['kind'] == 'item')['disposition'], 'pending')
        await db.init_db(self.pool)
        await self.claim('c', 'd2', generation=3, key='brain-recovery-same-uid')
        self.assertEqual((await self.checklist(c))[-1], continued)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM member_handovers'), 2)
        stale = await self.http.post('/org/members/subject/handover', json={'actor': b,
            'decision': 'accept', 'entry_id': continued['entries'][0]['id'], 'request_id': 'stale-b'})
        self.assertEqual(stale.status_code, 403, stale.text)
        old = await self.http.post('/org/members/subject/handover', json={'actor': actor()})
        self.assertEqual(old.status_code, 403, old.text)
        for entry in continued['entries']:
            await self.decide(c, entry)
        self.assertEqual((await self.checklist(c))[-1]['phase'], 'ready')

    async def test_reassignment_uses_the_same_checklist_and_decision_retries_are_idempotent(self):
        from .test_member_consumers import OWNER, actor
        await self.seed(authorities=False)
        response = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'owner': actor('mgr'), 'reason': 'reassign responsibility'})
        self.assertEqual(response.status_code, 200, response.text)
        handover = (await self.checklist(actor('mgr'), 'mgr'))[-1]
        self.assertEqual(handover['kind'], 'reassignment')
        for entry in handover['entries']:
            first = await self.decide(actor('mgr'), entry, member='mgr')
            second = await self.decide(actor('mgr'), entry, member='mgr')
            self.assertEqual(first, second)
        async with self.pool.acquire() as conn:
            before = await conn.fetchval("SELECT count(*) FROM org_events WHERE type='handover_decided'")
            item_events = await conn.fetchval('SELECT count(*) FROM item_events WHERE item_id=$1', self.iid)
        await asyncio.gather(*(self.decide(actor('mgr'), handover['entries'][0], member='mgr', key=f'retry-{i}') for i in range(2)))
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM org_events WHERE type='handover_decided'"), before)
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM item_events WHERE item_id=$1', self.iid), item_events)

    async def test_off_handover_with_loaded_projection_and_current_main_preserves_board_and_outbox_bytes(self):
        from dispatch import member_handover, org_db

        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        await member_continuity.projection(self.pool)
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            await self.session()
            await self.claim()
            before = (await self.http.get('/boards/work')).content
            async with self.pool.acquire() as conn, conn.transaction():
                await org_db._lock(conn)
                main = await conn.fetchrow("SELECT * FROM incarnations WHERE member_id='mem_subject' AND role='main' AND ended_at IS NULL")
                pushes = await conn.fetch('SELECT * FROM item_pushes ORDER BY id')
                self.assertIsNone(await member_handover.begin_locked(conn, OWNER, 'mem_subject', main,
                    source_pid='agent:d1:subject', kind='replacement', key='off-parity'))
                self.assertEqual(await conn.fetch('SELECT * FROM item_pushes ORDER BY id'), pushes)
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM member_handovers'), 0)
            self.assertEqual((await self.http.get('/boards/work')).content, before)

    async def test_board_alerts_route_to_manager_until_entries_are_decided_and_off_retains_target(self):
        from api import board_engine
        from dispatch import items_db

        await self.seed(authorities=False)
        who = await self.session()
        await self.claim()
        async with self.pool.acquire() as conn, conn.transaction():
            await board_engine._push(conn, str(self.bid), who, 'board', 'pending handover alert', items_db.utcnow())
            on = await conn.fetchval("SELECT pid FROM item_pushes WHERE text='pending handover alert'")
            self.assertEqual(on, 'agent:d1:mgr')
            with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
                await board_engine._push(conn, str(self.bid), who, 'board', 'legacy target alert', items_db.utcnow())
            off = await conn.fetchval("SELECT pid FROM item_pushes WHERE text='legacy target alert'")
            self.assertEqual(off, who['pid'])
        entries = (await self.checklist(who))[-1]['entries']
        for entry in entries:
            await self.decide(who, entry)
        async with self.pool.acquire() as conn, conn.transaction():
            await board_engine._push(conn, str(self.bid), who, 'board', 'ready target alert', items_db.utcnow())
            self.assertEqual(await conn.fetchval("SELECT pid FROM item_pushes WHERE text='ready target alert'"), who['pid'])

    async def test_old_brain_heartbeat_cannot_ack_or_change_state_until_continuity_is_off(self):
        from .test_member_consumers import actor
        await self.seed(authorities=False)
        body = {'sessions': [actor() | {'state': 'working', 'engine': 'codex'}],
            'acked_push_ids': [self.push_id], 'capabilities': ['occupancy_v1']}
        refused = await self.http.post('/hosts/d1/heartbeat', json=body)
        self.assertEqual(refused.status_code, 409, refused.text)
        self.assertEqual(refused.json()['detail']['code'], 'member_continuity_unsupported')
        async with self.pool.acquire() as conn:
            self.assertIsNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', self.push_id))
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            accepted = await self.http.post('/hosts/d1/heartbeat', json=body)
            self.assertEqual(accepted.status_code, 200, accepted.text)
        async with self.pool.acquire() as conn:
            self.assertIsNotNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', self.push_id))
