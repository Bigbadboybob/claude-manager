"""C3 API/PG acceptance and OFF parity; messaging has replicated Rust tests."""
from __future__ import annotations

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
