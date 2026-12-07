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
        text = (Path(__file__).parents[2] / 'sql/053_member_continuity.sql').read_text()
        self.assertNotRegex(text, r'\bUPDATE\s+\w+\s+SET')
        self.assertNotIn('CREATE TRIGGER', text)

    def test_continuity_switch_is_independent_of_consumer_inheritance(self):
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONSUMERS': 'on'}, clear=True):
            self.assertFalse(member_continuity.enabled())
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'on'}, clear=True):
            self.assertTrue(member_continuity.enabled())


class ToolContract(unittest.TestCase):
    def test_handover_adds_only_optional_params_and_old_brain_error_is_clear(self):
        from mcp_server import control_client, server
        route = control_client.SocketRoute(Path('/tmp/c3-test.sock'), True)
        with mock.patch.object(control_client, 'resolve_socket_route', return_value=route), \
                mock.patch.object(control_client, 'call', return_value={'handovers': []}) as call:
            server.org(action='handover', member='subject', decision='accept', entry_id=7,
                       reason='taking responsibility', request_id='decision-7')
            self.assertEqual(call.call_args.args[1], {'action': 'handover', 'member': 'subject',
                'decision': 'accept', 'entry_id': 7, 'reason': 'taking responsibility', 'request_id': 'decision-7'})
            call.reset_mock()
            server.org()
            self.assertEqual(call.call_args.args[1], {})
        with mock.patch.object(control_client, 'resolve_socket_route', return_value=route), \
                mock.patch.object(control_client, 'call', side_effect=control_client.ControlError(
                    'invalid_params', "org: unknown action 'handover' (expected set_lead)")), \
                self.assertRaisesRegex(RuntimeError, 'C3 brain/API deploy'):
            server.org(action='handover', member='subject')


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

    async def issue_grant(self, *args, **kwargs):
        return await self.base.issue_grant(self, *args, **kwargs)

    async def beat(self, daemon, sessions=(), acked=()):
        return await self.base.beat(self, daemon, sessions, acked,
            capabilities=('occupancy_v1', 'member_continuity_v1'))

    async def checklist(self, who, member='subject'):
        response = await self.http.post(f'/org/members/{member}/handover', json={'actor': who})
        self.assertEqual(response.status_code, 200, response.text)
        handovers = response.json()['handovers']
        self.assertTrue(handovers, 'expected a durable responsibility checklist')
        return handovers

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

    async def incoming_assistant(self):
        from .test_member_consumers import OWNER
        helper = await self.session('helper', 'd1')
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO incarnations(member_id,role,occupancy_generation,pid,daemon_id,session_uid)
                VALUES('mem_subject','assistant',1,$1,'d1','helper')""", helper['pid'])
            await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,member_id,acting_as,assignment_authoritative)
                VALUES($1,'d1','helper','mem_subject','assistant',true)""", helper['pid'])
        added = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'add_holders': [{**helper, 'role': 'contributor'}]})
        self.assertEqual(added.status_code, 200, added.text)
        return helper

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
        disabled = await member_continuity.projection(self.pool)
        self.assertFalse(disabled['enabled'])
        async with self.pool.acquire() as conn:
            with self.assertRaises(org_db.OrgError) as caught:
                await member_continuity.require_compatible(conn)
        self.assertEqual(caught.exception.code, 'member_continuity_unsupported')
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            self.assertFalse((await member_continuity.projection(self.pool))['enabled'])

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
        self.assertEqual(paused['org']['members']['next']['handover'][0]['handover_id'], handover['id'])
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

    async def test_off_ignores_a_loaded_pending_checklist_when_delivering_pushes(self):
        await self.seed(authorities=False)
        who = await self.session()
        await self.claim()
        self.assertTrue((await self.checklist(who))[-1]['entries'])
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            reply = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        self.assertTrue(reply['pushes'])
        self.assertNotIn('handover', reply['org']['members']['next'])
        self.assertNotIn('member_private_preferences', reply['org'])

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

    async def test_private_preference_delivery_is_host_scoped_and_fixed_scopes_are_disposition_only(self):
        import json

        from .test_member_consumers import actor
        await self.seed(authorities=False)
        before = await member_continuity.projection(self.pool)
        source = next(m for m in before['members'] if m['id'] == 'mem_subject')
        dm = {'source_pid': actor()['pid'], 'source_occupancy_id': source['occupancy_id'],
              'rules': {'peer-rule': {'scope': {'peer': 'private-peer'}, 'reason': 'private-future-preference'}}}
        response = await self.http.post('/hosts/d1/heartbeat', json={'capabilities': ['occupancy_v1', 'member_continuity_v1'],
            'sessions': [actor() | {'state': 'working', 'engine': 'codex'}, actor('mgr') | {'state': 'working', 'engine': 'codex'}],
            'member_continuity_facts': [{'pid': actor()['pid'], 'occupancy_id': source['occupancy_id'],
                'resources': {'dm_follows': dm, 'private_follows': [{'id': 'fixed-group',
                    'scope': {'conversation': 'fixed-private-dm'}, 'state': 'tied to outgoing session'}]}}]})
        self.assertEqual(response.status_code, 200, response.text)
        self.assertNotIn('private-future-preference', json.dumps(response.json()['org']['member_continuity']))
        who = await self.session()
        await self.claim()
        target = await self.beat('d2', [who | {'state': 'working', 'engine': 'codex'}])
        prefs = target['org']['member_private_preferences']
        self.assertEqual(next(p['follows'] for p in prefs if p['member_id'] == 'mem_subject'), dm)
        other = await self.beat('d1', [actor('mgr') | {'state': 'working', 'engine': 'codex'}])
        self.assertNotIn('mem_subject', [p['member_id'] for p in other['org']['member_private_preferences']])
        entry = next(e for e in (await self.checklist(who))[-1]['entries'] if e['kind'] == 'private_follow')
        self.assertEqual(entry['detail']['state'], 'tied to outgoing session')
        await self.decide(who, entry, 'release')
        async with self.pool.acquire() as conn:
            self.assertEqual((await conn.fetchval('SELECT resources FROM member_continuity_facts WHERE pid=$1', actor()['pid']))['dm_follows'], dm)

    async def test_persistent_and_fresh_continuous_fires_have_distinct_handover_behavior(self):
        from dispatch import occupancy

        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE members SET kind='continuous' WHERE id='mem_subject'")
            await conn.execute("INSERT INTO continuous_members(daemon_id,continuous_id,member_id) VALUES('d1','loop','mem_subject')")
        persistent = await occupancy.claim_continuous(self.pool, OWNER, daemon_id='d1', continuous_id='loop',
            session_uid='subject', workspace_id='ws', request_id='persistent', reason='Persistent')
        self.assertNotIn('handover_id', persistent)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM member_handovers'), 0)
        await self.session('fresh', 'd1')
        fresh = await occupancy.claim_continuous(self.pool, OWNER, daemon_id='d1', continuous_id='loop',
            session_uid='fresh', workspace_id='ws', request_id='fresh', reason='Fresh')
        self.assertIsNotNone(fresh['handover_id'])
        again = await occupancy.claim_continuous(self.pool, OWNER, daemon_id='d1', continuous_id='loop',
            session_uid='retry', workspace_id='ws', request_id='fresh', reason='Fresh')
        self.assertEqual(again, fresh)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM member_handovers'), 1)

    async def test_same_uid_revive_after_vacancy_keeps_identity_without_starting_handover(self):
        from .test_member_consumers import actor
        await self.seed(authorities=False)
        before = await member_continuity.projection(self.pool)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE session_states SET state='exited',exited_at=now()-interval '25 hours' WHERE pid=$1", actor()['pid'])
            await conn.execute("UPDATE members SET status='vacant' WHERE id='mem_subject'")
        await self.session('subject', 'd1')
        revived = await self.claim('subject', 'd1', key='same-uid-revive')
        self.assertNotIn('handover_id', revived)
        after = await member_continuity.projection(self.pool)
        self.assertEqual(next(m['occupancy_id'] for m in before['members'] if m['id'] == 'mem_subject'),
                         next(m['occupancy_id'] for m in after['members'] if m['id'] == 'mem_subject'))
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM member_handovers'), 0)

    async def test_incoming_assistant_can_decide_its_own_entries_and_promotion_continues_them(self):
        from dispatch import org_db

        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        helper = await self.incoming_assistant()
        moved = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'owner': helper})
        self.assertEqual(moved.status_code, 200, moved.text)
        old = (await self.checklist(helper))[-1]
        self.assertTrue(old['entries'])
        promoted = await org_db.promote(self.pool, OWNER, pid=helper['pid'], handle='independent',
                                       reason='incoming holder becomes member', with_subtree=False)
        self.assertEqual(promoted['member']['handle'], 'independent')
        continued = (await self.checklist(helper, 'independent'))[-1]
        self.assertNotEqual(continued['id'], old['id'])
        self.assertTrue(continued['entries'])
        for entry in continued['entries']:
            await self.decide(helper, entry, member='independent')
        self.assertEqual((await self.checklist(helper, 'independent'))[-1]['phase'], 'ready')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT phase FROM member_handovers WHERE id=$1', old['id']), 'ready')

    async def test_ack_committing_during_assistant_push_release_does_not_make_a_duplicate_delivery(self):
        from dispatch import items_db, member_handover

        from .test_member_consumers import OWNER, actor
        await self.seed(authorities=False)
        helper = await self.incoming_assistant()
        fetched = await self.beat('d1', [who | {'state': 'working', 'engine': 'codex'} for who in [actor(), actor('mgr'), helper]])
        push = next(p for p in fetched['pushes'] if p['pid'] == helper['pid'])
        moved = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'owner': helper})
        self.assertEqual(moved.status_code, 200, moved.text)
        entry = next(e for e in (await self.checklist(helper))[-1]['entries'] if e['kind'] == 'push' and e['resource_key'] == str(push['id']))
        entered = asyncio.Event()
        pending = member_handover._pending_push

        async def observe_pending(*args):
            entered.set()
            return await pending(*args)

        async with self.pool.acquire() as guard, guard.transaction():
            await items_db._ack_pushes(guard, 'd1', [push['id']], [], items_db.utcnow())
            with mock.patch.object(member_handover, '_pending_push', side_effect=observe_pending):
                releasing = asyncio.create_task(self.decide(helper, entry, 'release'))
                await asyncio.wait_for(entered.wait(), timeout=3)
                await asyncio.sleep(.03)
                self.assertFalse(releasing.done())
        await asyncio.wait_for(releasing, timeout=3)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe LIKE $1", f"handover:release:{entry['id']}:%"), 0)
            self.assertIsNotNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', push['id']))
            self.assertIsNone(await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', push['id']))

    async def test_pending_gate_grant_keeps_its_authority_during_handover(self):
        # Drive the C2 gate issue/edit/revoke API scenario with C3 enabled.
        # Unsettled responsibility does not revoke the successor's authority.
        from .test_member_consumers import actor
        await self.base.test_pending_grant_keeps_content_and_successor_can_issue_edit_and_revoke(self)
        handover = (await self.checklist(actor('next', 'd2')))[-1]
        self.assertEqual(handover['phase'], 'reconciling')
        self.assertTrue(any(e['kind'] == 'item' and e['disposition'] == 'pending' for e in handover['entries']))

    async def test_restarted_manager_can_reconcile_reports_and_receives_their_handbacks(self):
        from dispatch import db

        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        manager = await self.session('manager-next', 'd2')
        await self.claim('manager-next', 'd2', 'mgr')
        await db.init_db(self.pool)
        observed = await self.http.post('/org/occupancy/observe', json={'daemon_id': 'd2', 'sessions': [
            {'session_uid': 'manager-next', 'engine': 'codex', 'reviving': True}]})
        self.assertEqual(observed.status_code, 200, observed.text)
        successor = await self.session()
        await self.claim()
        entries = (await self.checklist(manager))[-1]['entries']
        item = next(e for e in entries if e['kind'] == 'item')
        await self.decide(manager, item, 'release')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT pid FROM item_holders WHERE item_id=$1', self.iid), manager['pid'])
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE member_id='mem_mgr' AND role='main' AND ended_at IS NULL"), 1)
        # The remaining observed resources can be reconciled by Owner too.
        for entry in (await self.checklist(successor))[-1]['entries']:
            if entry['disposition'] == 'pending':
                await self.decide(OWNER, entry)

    async def test_central_workspace_association_preserves_reported_dirty_observation(self):
        await self.seed(authorities=False)
        await self.source_resources()
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO member_workspaces(id,daemon_id,request_id,actor_pid,member_id,
                board_id,item_number,project,repo_url,branch,path,kind,state)
                VALUES('stream','d1','workspace-observation','owner','mem_subject',$1,1,'project','repo',
                    'cm-ws/subject-stream','/tracked/checkout','stream','ready')""", self.bid)
        who = await self.session()
        await self.claim()
        workspace = next(e for e in (await self.checklist(who))[-1]['entries'] if e['kind'] == 'workspace')
        self.assertEqual(workspace['item_id'], self.iid)
        self.assertEqual(workspace['detail']['dirty_state'], 'dirty')
        self.assertIsNotNone(workspace['detail']['observed_at'])

    async def test_reassignment_lists_the_outgoing_members_item_workspace_without_moving_it(self):
        from .test_member_consumers import OWNER, actor
        await self.seed(authorities=False)
        await self.source_resources()
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO member_workspaces(id,daemon_id,request_id,actor_pid,member_id,
                board_id,item_number,project,repo_url,branch,path,kind,state)
                VALUES('stream','d1','workspace-observation','owner','mem_subject',$1,1,'project','repo',
                    'cm-ws/subject-stream','/tracked/checkout','stream','ready')""", self.bid)
        moved = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'owner': actor('mgr')})
        self.assertEqual(moved.status_code, 200, moved.text)
        workspace = next(e for e in (await self.checklist(actor('mgr'), 'mgr'))[-1]['entries'] if e['kind'] == 'workspace')
        self.assertEqual(workspace['detail']['dirty_state'], 'dirty')
        self.assertEqual(workspace['item_id'], self.iid)
        await self.decide(actor('mgr'), workspace, 'release', member='mgr')
        async with self.pool.acquire() as conn:
            saved = await conn.fetchrow("SELECT member_id,path,state FROM member_workspaces WHERE id='stream'")
            self.assertEqual(dict(saved), {'member_id': 'mem_subject', 'path': '/tracked/checkout', 'state': 'ready'})

    async def test_main_replacement_preserves_assistant_checklist_and_null_bound_push_until_handback(self):
        from .test_member_consumers import OWNER
        await self.seed(authorities=False)
        helper = await self.incoming_assistant()
        moved = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'owner': helper})
        self.assertEqual(moved.status_code, 200, moved.text)
        assistant = (await self.checklist(helper))[-1]
        push_entry = next(e for e in assistant['entries'] if e['kind'] == 'push')
        async with self.pool.acquire() as conn:
            before_push = await conn.fetchrow('SELECT * FROM item_pushes WHERE id=$1', int(push_entry['resource_key']))
            self.assertIsNone(before_push['main_member_id'])
        successor = await self.session()
        await self.claim()
        self.assertEqual((await self.checklist(helper))[-1], assistant)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchrow('SELECT * FROM item_pushes WHERE id=$1', before_push['id']), before_push)
        await self.decide(helper, next(e for e in assistant['entries'] if e['kind'] == 'item'), 'release')
        await self.decide(helper, push_entry, 'release')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT pid FROM item_holders WHERE item_id=$1 AND role='owner'", self.iid), successor['pid'])
            self.assertIsNotNone(await conn.fetchval('SELECT superseded_by FROM item_pushes WHERE id=$1', before_push['id']))

    async def test_third_party_owner_blocked_alert_uses_handover_manager_and_off_keeps_orchestrator(self):
        from .test_member_consumers import OWNER, actor
        await self.seed()
        successor = await self.session()
        await self.claim()
        blocked = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1],
            'set': {'status': 'blocked_on_owner', 'blocked_on': 'approve the dependency'}})
        self.assertEqual(blocked.status_code, 200, blocked.text)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT pid FROM item_pushes WHERE kind='owner_blocked' ORDER BY id DESC LIMIT 1"), actor('mgr')['pid'])
        with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
            clear = await self.http.patch('/boards/work/items', json={'actor': OWNER, 'ns': [1], 'set': {'status': 'active'}})
        self.assertEqual(clear.status_code, 200, clear.text)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT pid FROM item_pushes WHERE kind='owner_blocked' ORDER BY id DESC LIMIT 1"), successor['pid'])

    async def test_capability_withdrawal_publishes_disabled_revision_across_restart_until_fleet_recovers(self):
        from dispatch import db

        from .test_member_consumers import actor
        enabled = await member_continuity.projection(self.pool)
        self.assertTrue(enabled['enabled'])
        withdrawn = await self.http.post('/hosts/d2/heartbeat', json={'capabilities': ['occupancy_v1']})
        self.assertEqual(withdrawn.status_code, 409, withdrawn.text)
        async with self.pool.acquire() as conn:
            stored = await conn.fetchrow('SELECT * FROM member_continuity_projection WHERE singleton')
        self.assertFalse(stored['payload']['enabled'], 'withdrawal itself commits a disabled revision')
        self.assertGreater(stored['revision'], enabled['revision'])
        await db.init_db(self.pool)
        reply = await self.beat('d1', [actor() | {'state': 'working', 'engine': 'codex'}])
        disabled = reply['org']['member_continuity']
        self.assertFalse(disabled['enabled'])
        self.assertEqual(disabled['revision'], stored['revision'])
        recovered = await self.beat('d2')
        fresh = recovered['org']['member_continuity']
        self.assertTrue(fresh['enabled'])
        self.assertGreater(fresh['revision'], disabled['revision'])

    async def test_projection_failure_is_explicitly_unavailable_and_off_keeps_legacy_reply(self):
        previous = await member_continuity.projection(self.pool)
        with mock.patch.object(member_continuity, 'projection', side_effect=RuntimeError('projection unavailable')):
            failed = await self.http.post('/hosts/d1/heartbeat', json={'capabilities': ['occupancy_v1', 'member_continuity_v1']})
            self.assertEqual(failed.status_code, 200, failed.text)
            self.assertIn('member_continuity', failed.json()['org'])
            self.assertEqual(failed.json()['org']['member_continuity'], {'unavailable': True, 'revision': previous['revision']})
            with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': 'off'}):
                legacy = await self.http.post('/hosts/d1/heartbeat', json={'capabilities': ['occupancy_v1']})
            self.assertEqual(legacy.status_code, 200, legacy.text)

    async def test_twelve_unavailable_projection_beats_deliver_push_and_mark_once_then_recover(self):
        from .test_member_consumers import actor
        await self.seed(authorities=False)
        previous = await member_continuity.projection(self.pool)
        body = {'capabilities': ['occupancy_v1', 'member_continuity_v1', 'org_marks_v1'], 'sessions': [
            actor(uid) | {'state': 'working', 'engine': 'codex'} for uid in ('subject', 'mgr')]}
        async with self.pool.acquire() as conn:
            mark_id = await conn.fetchval("""INSERT INTO org_workspace_marks(daemon_id,workspace_id,path,member_id)
                VALUES('d1','pending-home','/tracked/home','mem_subject') RETURNING id""")
        pushes, marks = [], []
        with mock.patch.object(member_continuity, 'projection', side_effect=RuntimeError('projection unavailable')):
            for _ in range(12):
                failed = await self.http.post('/hosts/d1/heartbeat', json=body)
                self.assertEqual(failed.status_code, 200, failed.text)
                result = failed.json()
                self.assertIn('member_continuity', result['org'])
                self.assertIn('workspace_marks', result['org'])
                self.assertEqual(result['org']['member_continuity'], {'unavailable': True, 'revision': previous['revision']})
                pushes.extend(p['id'] for p in result['pushes'])
                marks.extend(m['id'] for m in result['org']['workspace_marks'])
                body['acked_push_ids'] = list(dict.fromkeys(pushes))
                body['acked_mark_ids'] = list(dict.fromkeys(marks))
        self.assertEqual(pushes, [self.push_id])
        self.assertEqual(marks, [mark_id])
        recovered = await self.http.post('/hosts/d1/heartbeat', json=body)
        self.assertEqual(recovered.status_code, 200, recovered.text)
        self.assertEqual(recovered.json()['pushes'], [])
        self.assertEqual(recovered.json()['org']['workspace_marks'], [])
        self.assertTrue(recovered.json()['org']['member_continuity']['enabled'])
        async with self.pool.acquire() as conn:
            push = await conn.fetchrow('SELECT * FROM item_pushes WHERE id=$1', self.push_id)
            self.assertIsNotNone(push['delivered_at'])
            self.assertEqual(push['attempts'], 1)
            mark = await conn.fetchrow('SELECT state,attempts FROM org_workspace_marks WHERE id=$1', mark_id)
            self.assertEqual(dict(mark), {'state': 'confirmed', 'attempts': 1})

    async def test_auto_placement_uses_current_liveness_with_continuity_on_and_off(self):
        from .test_member_consumers import actor
        for mode in ('on', 'off'):
            with mock.patch.dict(os.environ, {'CM_MEMBER_CONTINUITY': mode}):
                old = await self.session(f'{mode}-exiting', 'd1')
                async with self.pool.acquire() as conn:
                    await conn.execute("""INSERT INTO org_session_facts(pid,daemon_id,session_uid,workspace_id,worktree_path,auto_place_owner)
                        VALUES($1,'d1',$2,$3,$4,true)""", old['pid'], old['session_uid'], f'{mode}-old-workspace', f'/tracked/{mode}-old')
                newcomer = actor(f'{mode}-newcomer') | {'state': 'working', 'engine': 'codex',
                    'auto_place_owner': True, 'workspace_id': f'{mode}-new-workspace', 'worktree_path': f'/tracked/{mode}-new'}
                response = await self.http.post('/hosts/d1/heartbeat', json={
                    'capabilities': ['occupancy_v1', 'member_continuity_v1', 'org_marks_v1'],
                    'sessions': [actor(uid) | {'state': 'working', 'engine': 'codex'} for uid in ('subject', 'mgr')] + [newcomer]})
                self.assertEqual(response.status_code, 200, response.text)
                placed = response.json()['org']['auto_placed']
                self.assertIn(newcomer['pid'], [p['pid'] for p in placed])
                self.assertNotIn(old['pid'], [p['pid'] for p in placed])
                async with self.pool.acquire() as conn:
                    self.assertEqual(await conn.fetchval('SELECT state FROM session_states WHERE pid=$1', old['pid']), 'exited')
                    self.assertEqual(await conn.fetchval('SELECT count(*) FROM incarnations WHERE pid=$1', old['pid']), 0)
                    self.assertEqual(await conn.fetchval("SELECT count(*) FROM incarnations WHERE pid=$1 AND role='main' AND ended_at IS NULL", newcomer['pid']), 1)
