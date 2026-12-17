"""Transactional lease reservations on a disposable PostgreSQL instance."""
import asyncio
from contextlib import asynccontextmanager, contextmanager
from datetime import timedelta
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

os.environ.setdefault('CM_DB_DSN', 'postgresql://unused')
os.environ.setdefault('CM_API_TOKEN', 'unused')
import asyncpg
from api import compute_leases as api
from dispatch import db

ROOT = Path(__file__).resolve().parents[1]
PG = Path(os.environ.get('CM_TEST_PG_BIN', '/usr/lib/postgresql/17/bin'))


class ComputePoolSettingsTests(unittest.TestCase):
    def test_policy_override_validation(self):
        cfg = json.loads((ROOT / 'dispatch/compute-pool.example.json').read_text())
        box = cfg['boxes'][0]
        slot_keys = ('max_slots_per_lease', 'max_slots_per_session', 'max_slots_per_team')
        invalid = [{'unknown': 1}, {'cpus_per_slot': 2}, None, [],
                   {'long_max_seconds': cfg['policy']['absolute_max_seconds'] + 1}]
        for key in (*slot_keys, 'long_max_seconds', 'mem_gb_per_slot'):
            invalid.extend({key: value} for value in (True, False, 0, -1, 1.5, '2'))
        invalid.extend({key: len(box['slots']) + 1} for key in slot_keys)
        # EP-89-CAP-VALIDATOR-1214: a session/team override below the global is refused.
        invalid.extend({key: cfg['policy'][key] - 1} for key in ('max_slots_per_session', 'max_slots_per_team'))
        with tempfile.TemporaryDirectory(prefix='cm-pool-overrides-') as tmp:
            root = Path(tmp)
            (root / 'OWNER.md').write_text('owner: BoxCaps-API\ncreated: 2026-12-06\npurpose: config validation\nkeep: none\ndelete-after: test\n')
            path = root / 'pool.json'
            with patch.dict(os.environ, {'CM_COMPUTE_POOL_CONFIG': str(path)}):
                for overrides in invalid:
                    with self.subTest(overrides=overrides):
                        box['policy_overrides'] = overrides
                        path.write_text(json.dumps(cfg))
                        # Only the box with the bad entry is disabled; the pool stays valid.
                        _, boxes = api.settings()
                        self.assertFalse(boxes[0].configured_enabled)
                        self.assertIn('policy_overrides', boxes[0].config_error)
                        self.assertEqual(boxes[0].slots, tuple(box['slots']))
                        self.assertTrue(all(not other.config_error for other in boxes[1:]))
                for value in (1, len(box['slots'])):
                    box['policy_overrides'] = {'max_slots_per_lease': value}
                    box['policy_overrides']['long_max_seconds'] = cfg['policy']['absolute_max_seconds']
                    box['policy_overrides']['mem_gb_per_slot'] = 32
                    path.write_text(json.dumps(cfg))
                    policy, boxes = api.settings()
                    self.assertEqual(boxes[0].policy_overrides, box['policy_overrides'])
                    self.assertEqual(policy['max_slots_per_session'], cfg['policy']['max_slots_per_session'])

    def test_pool_without_overrides_keeps_global_slot_sizing(self):
        cfg = json.loads((ROOT / 'dispatch/compute-pool.example.json').read_text())
        for box in cfg['boxes']:
            box.pop('policy_overrides', None)
        with patch.object(api.Path, 'read_text', return_value=json.dumps(cfg)), \
             patch.dict(os.environ, {'CM_COMPUTE_POOL_CONFIG': '/unused/pool.json'}):
            policy, boxes = api.settings()
        self.assertEqual(policy['mem_gb_per_slot'], 16)
        self.assertTrue(all(not box.policy_overrides for box in boxes))


class ComputeRequestValidationTests(unittest.IsolatedAsyncioTestCase):
    def test_amend_rejects_immutable_fields_and_invalid_or_empty_changes(self):
        actor = api.Actor(pid='agent:d:amender', daemon_id='d', session_uid='amender')
        lease_id = '00000000-0000-4000-8000-000000000051'
        for field, value in {'class': 'long', 'priority': 'v221-gate', 'boxes': ['d6'],
                'pin_strict': True, 'iteration': True, 'fresh': True, 'created_at': '2026-12-10T00:00:00Z',
                'owner': 'agent:d:other', 'purpose': 'replace purpose', 'justification': 'new justification',
                'start_after': 2000000000, 'amendments': [], 'duration': 600}.items():
            with self.subTest(field=field), self.assertRaises(ValueError):
                api.LeaseAmend(actor=actor, lease_id=lease_id, cpus=2, **{field: value})
        for field in ('duration_seconds', 'mem_gb', 'cpus'):
            for value in (0, -1, True, 1.5, '2', None):
                with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                    api.LeaseAmend(actor=actor, lease_id=lease_id, **{field: value})
        with self.assertRaises(ValueError):
            api.LeaseAmend(actor=actor, lease_id=lease_id)

    async def test_iteration_above_four_slots_requires_justification_and_keeps_session_cap(self):
        policy = json.loads((ROOT / 'dispatch/compute-pool.example.json').read_text())['policy']
        for cpus, mem_gb, justification, expected in [
                (10, 80, '', 'justification'), (10, 80, '  ', 'justification'),
                (2, 65, '', 'justification'), (18, 144, 'nine workers', 'per-session')]:
            with self.subTest(cpus=cpus, mem_gb=mem_gb, justification=justification):
                body = api.LeaseRequest(
                    actor=api.Actor(pid='agent:d:booking', daemon_id='d', session_uid='booking'),
                    cpus=cpus, mem_gb=mem_gb, duration=300, priority='normal', purpose='iteration tests',
                    iteration=True, justification=justification, **{'class': 'burst'})
                with patch.object(api, 'settings', return_value=(policy, [])), patch.object(api, '_pool') as pool:
                    with self.assertRaises(api.HTTPException) as exc:
                        await api.request_lease(body, SimpleNamespace())
                self.assertEqual(exc.exception.status_code, 422)
                self.assertIn(expected, exc.exception.detail)
                pool.assert_not_called()

    async def test_invalid_priority_or_class_lists_allowed_values_before_reserving(self):
        for priority, lease_class in [('high', 'burst'), ('normal', 'gpu')]:
            with self.subTest(priority=priority, lease_class=lease_class):
                body = api.LeaseRequest(
                    actor=api.Actor(pid='agent:d:booking', daemon_id='d', session_uid='booking'),
                    cpus=2, mem_gb=16, duration=300, priority=priority,
                    purpose='unit test', **{'class': lease_class})
                with patch.object(api, 'settings', return_value=({}, [])), \
                     patch.object(api, '_pool') as pool:
                    with self.assertRaises(api.HTTPException) as exc:
                        await api.request_lease(body, SimpleNamespace())
                self.assertEqual(exc.exception.status_code, 422)
                self.assertEqual(exc.exception.detail,
                    'invalid priority or class; priority must be v221-gate, normal, or low; '
                    'class must be burst or long')
                pool.assert_not_called()


@unittest.skipUnless((PG / 'initdb').exists(), 'PostgreSQL test binaries required')
class ComputeApiTests(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory(prefix='cm-compute-test-')
        cls.root = Path(cls.tmp.name)
        (cls.root / 'OWNER.md').write_text('owner: lease service test\ncreated: 2026-11-25\npurpose: disposable postgres\nkeep: none\ndelete-after: test\n')
        subprocess.run([str(PG / 'initdb'), '-D', str(cls.root / 'data'), '--no-locale', '--encoding=UTF8', '--auth=trust'],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        subprocess.run([str(PG / 'pg_ctl'), '-D', str(cls.root / 'data'), '-l', str(cls.root / 'pg.log'),
                        '-o', f"-F -k {cls.root} -h '' -p 55483", '-w', 'start'],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        cfg = json.loads((ROOT / 'dispatch/compute-pool.example.json').read_text())
        cfg['boxes'] = [dict(cfg['boxes'][0], enabled=True, slots=['0,8'])]
        (cls.root / 'pool.json').write_text(json.dumps(cfg))
        cls.prev = os.environ.get('CM_COMPUTE_POOL_CONFIG')
        os.environ['CM_COMPUTE_POOL_CONFIG'] = str(cls.root / 'pool.json')

    @classmethod
    def tearDownClass(cls):
        subprocess.run([str(PG / 'pg_ctl'), '-D', str(cls.root / 'data'), '-m', 'fast', '-w', 'stop'],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        if cls.prev is None:
            os.environ.pop('CM_COMPUTE_POOL_CONFIG', None)
        else:
            os.environ['CM_COMPUTE_POOL_CONFIG'] = cls.prev
        cls.tmp.cleanup()

    async def asyncSetUp(self):
        self.pool = await asyncpg.create_pool(host=str(self.root), port=55483, database='postgres',
                                               min_size=1, max_size=4, init=db._init_connection)
        async with self.pool.acquire() as conn:
            await conn.execute('DROP TABLE IF EXISTS compute_schedule_outbox, compute_iteration_affinity, compute_lease_run_details, compute_lease_sampling_epochs, compute_lease_notices, compute_lease_samples, compute_lease_actions, compute_leases, compute_boxes, item_pushes, incarnations, members CASCADE')
            await conn.execute("CREATE TABLE members (id text PRIMARY KEY, primary_team_id uuid, handle text, status text DEFAULT 'active')")
            await conn.execute("CREATE TABLE incarnations (member_id text, pid text, ended_at timestamptz, started_at timestamptz DEFAULT now(), role text DEFAULT 'main')")
            await conn.execute('''CREATE TABLE item_pushes (id bigserial PRIMARY KEY, daemon_id text, session_uid text,
                pid text, kind text, text text, dedupe text UNIQUE, delivered_at timestamptz, dropped_reason text)''')
            sql = (ROOT / 'sql/040_compute_leases.sql').read_text()
            await conn.execute(sql)
            await conn.execute(sql)
            answer_sql = (ROOT / 'sql/041_compute_notice_answers.sql').read_text()
            await conn.execute(answer_sql)
            await conn.execute(answer_sql)
            justification_sql = (ROOT / 'sql/042_compute_lease_justification.sql').read_text()
            await conn.execute(justification_sql)
            await conn.execute(justification_sql)
            history_sql = (ROOT / 'sql/043_compute_box_ever_enabled.sql').read_text()
            await conn.execute(history_sql)
            await conn.execute(history_sql)
            run_sql = (ROOT / 'sql/044_compute_lease_run_details.sql').read_text()
            await conn.execute(run_sql)
            await conn.execute(run_sql)
            iteration_sql = (ROOT / 'sql/045_compute_iteration_leases.sql').read_text()
            await conn.execute(iteration_sql)
            await conn.execute(iteration_sql)
            schedule_sql = (ROOT / 'sql/046_compute_schedule_outbox.sql').read_text()
            await conn.execute(schedule_sql)
            await conn.execute(schedule_sql)
            for extra in ('sql/056_compute_affinity_fallback.sql', 'sql/057_compute_start_after.sql',
                          'sql/058_compute_request_boxes.sql', 'sql/059_compute_grant_refusals.sql'):
                await conn.execute((ROOT / extra).read_text())
            await conn.execute((ROOT / 'sql/059_compute_grant_refusals.sql').read_text())
            amend_sql = (ROOT / 'sql/060_compute_lease_amend.sql').read_text()
            await conn.execute(amend_sql)
            await conn.execute(amend_sql)
            token_sql = (ROOT / 'sql/061_compute_request_token.sql').read_text()
            await conn.execute(token_sql)
            await conn.execute(token_sql)
            cleanup_sql = (ROOT / 'sql/047_compute_checkout_cleanup.sql').read_text()
            await conn.execute(cleanup_sql)
            await conn.execute(cleanup_sql)
            await conn.execute("INSERT INTO compute_boxes (name, enabled, checked_at, evidence) VALUES ('d6', true, now(), '{}'::jsonb)")
        self.request = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(pool=self.pool)))

    async def asyncTearDown(self):
        await self.pool.close()

    def body(self, uid):
        return api.LeaseRequest(actor=api.Actor(pid=f'agent:d:{uid}', daemon_id='d', session_uid=uid),
                                cpus=2, mem_gb=16, duration=300, priority='normal',
                                purpose='test a job', **{'class': 'burst'})

    @contextmanager
    def override_config(self, boxes, **policy_overrides):
        path = self.root / 'pool.json'
        original = path.read_text()
        cfg = json.loads(original)
        cfg['boxes'] = boxes
        cfg['policy'].update(policy_overrides)
        path.write_text(json.dumps(cfg))
        try:
            yield
        finally:
            path.write_text(original)

    async def enable_test_boxes(self, boxes):
        async with self.pool.acquire() as conn:
            for box in boxes:
                await conn.execute("""INSERT INTO compute_boxes (name,enabled,checked_at,evidence)
                    VALUES ($1,true,now(),'{}'::jsonb) ON CONFLICT (name) DO UPDATE SET enabled=true""", box['name'])

    async def test_lease_projection_matches_migrated_columns_except_amendments(self):
        async with self.pool.acquire() as conn:
            # Discover future lease-table migrations too, even before they are
            # added to the fixture's explicit supporting-migration list.
            for migration in sorted((ROOT / 'sql').glob('*.sql')):
                sql = migration.read_text()
                if re.search(r'\b(?:CREATE|ALTER)\s+TABLE\s+(?:IF\s+(?:NOT\s+)?EXISTS\s+)?(?:public\.)?compute_leases\b', sql, re.IGNORECASE):
                    await conn.execute(sql)
            columns = {row['column_name'] for row in await conn.fetch("""SELECT column_name
                FROM information_schema.columns WHERE table_schema='public' AND table_name='compute_leases'""")}
        projected = {column.strip().removeprefix('l.') for column in api.LEASE_COLUMNS_SQL.split(',')}
        self.assertSetEqual(projected, columns - {'amendments'},
                            'Update LEASE_COLUMNS_SQL when compute_leases columns change; exclude only amendments')

    async def test_reserving_a_busy_pair_keeps_the_box_placing_and_refuses_its_extend(self):
        """EP-REZ-1208: a reserved pair stays in the slot map (no quarantine), is never
        granted, reports its draining lease, and the lease on it cannot extend."""
        boxes = [{'name': 'rez', 'ssh_target': 'rez', 'enabled': True, 'slots': ['0,8', '1,9', '2,10']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            holder = self.body('on-pair')
            granted = await api.request_lease(holder, self.request)
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['payload']['pin'], '0,8')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(granted['lease_id']), 'configured': True, 'workdir': '/work/rez'}), self.request)
            reserved = [dict(boxes[0], reserved_slots=['0,8'], reserved_note='x12 row 14')]
            with self.override_config(reserved):
                status = await api.status(api.StatusRequest(actor=holder.actor), self.request)
                pool = next(b for b in status['pool'] if b['box'] == 'rez')
                self.assertFalse(pool['quarantined'])
                self.assertEqual((pool['total_slots'], pool['occupied_slots']), (2, 0))
                self.assertEqual(pool['reserved_slots'], ['0,8'])
                self.assertEqual([d['lease_id'] for d in pool['reserved_pending_drain']], [str(granted['lease_id'])])
                with self.assertRaises(api.HTTPException) as exc:
                    await api.extend(api.LeaseChange(actor=holder.actor, lease_id=granted['lease_id'], duration=300),
                                     self.request)
                self.assertEqual(exc.exception.status_code, 409)
                self.assertIn('reserved for x12 row 14', exc.exception.detail)
                other = await api.request_lease(self.body('elsewhere'), self.request)
                self.assertEqual(other['status'], 'granting')
                action = (await api.executor_poll(self.request))['action']
                self.assertEqual(action['payload']['pin'], '1,9')

    async def test_a_lease_on_a_box_disabled_in_the_pool_cannot_extend(self):
        """EP 649e1385 (regen2b drain): disabling a box stops grants and extensions; the
        lease runs to its expiry. Re-enabling restores extensions."""
        box = {'name': 'dr', 'ssh_target': 'dr', 'enabled': True, 'slots': ['0,8', '1,9']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            holder = self.body('draining')
            granted = await api.request_lease(holder, self.request)
            await self._activate(granted)
            with self.override_config([dict(box, enabled=False)]):
                with self.assertRaises(api.HTTPException) as exc:
                    await api.extend(api.LeaseChange(actor=holder.actor, lease_id=granted['lease_id'], duration=300),
                                     self.request)
                self.assertEqual(exc.exception.status_code, 409)
                self.assertIn('box dr is disabled in the pool (draining)', exc.exception.detail)
            extended = await api.extend(api.LeaseChange(actor=holder.actor, lease_id=granted['lease_id'], duration=300),
                                        self.request)
            self.assertNotIn('error', extended)

    async def test_no_extension_runs_past_a_box_stop_at(self):
        """Swarm-Coord 6e346f8d: before the drain, extensions were capped only by the global
        total; a box's stop_at now caps them. A malformed stop_at disables only that box."""
        box = {'name': 'st', 'ssh_target': 'st', 'enabled': True, 'slots': ['0,8', '1,9']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            holder = self.body('near-stop')
            granted = await api.request_lease(holder, self.request)
            await self._activate(granted)
            async with self.pool.acquire() as conn:
                expires = await conn.fetchval('SELECT expires_at FROM compute_leases WHERE id=$1', granted['lease_id'])
            stop = (expires + timedelta(seconds=600)).strftime('%Y-%m-%dT%H:%M:%SZ')
            with self.override_config([dict(box, stop_at=stop)]):
                with self.assertRaises(api.HTTPException) as exc:
                    await api.extend(api.LeaseChange(actor=holder.actor, lease_id=granted['lease_id'], duration=900),
                                     self.request)
                self.assertEqual(exc.exception.status_code, 409)
                self.assertIn(f'box st stops at {stop}', exc.exception.detail)
                ok = await api.extend(api.LeaseChange(actor=holder.actor, lease_id=granted['lease_id'], duration=300),
                                      self.request)
                self.assertNotIn('error', ok)
            with self.override_config([dict(box, stop_at='23:30')]):
                self.assertIn('stop_at must be a UTC time', api.settings()[1][0].config_error)

    async def test_a_drain_is_not_blamed_when_the_box_still_needs_a_justification(self):
        """Review 046ef3b5: a box that would still refuse an unjustified request with its
        stop_at removed is not reported as blocked only by the drain."""
        from datetime import UTC, datetime
        dl = {'name': 'dl', 'ssh_target': 'dl', 'enabled': True, 'slots': ['0,8', '1,9'],
              'policy_overrides': {'max_slots_per_lease': 1}}
        small = {'name': 'small', 'ssh_target': 'small', 'enabled': True, 'slots': ['2,10']}
        stop = (datetime.now(UTC) + timedelta(seconds=120)).strftime('%Y-%m-%dT%H:%M:%SZ')
        with self.override_config([dict(dl, stop_at=stop), small]):
            await self.enable_test_boxes([dl, small])
            wide = self.body('wide-dl').model_copy(update={'cpus': 4, 'boxes': ['dl']})
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(wide, self.request)
            self.assertNotIn('stops at', exc.exception.detail)
            justified = wide.model_copy(update={'justification': 'two-slot run'})
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(justified, self.request)
            self.assertIn(f'dl stops at {stop} (draining)', exc.exception.detail)

    async def test_a_draining_box_is_named_in_the_pool_and_the_wait(self):
        """#95 (TV cc182ec5): d7's stop_at gate blocked every grant while status showed it
        enabled and idle and the waits named other boxes."""
        from datetime import UTC, datetime
        box = {'name': 'dr', 'ssh_target': 'dr', 'enabled': True, 'slots': ['0,8', '1,9']}
        busy = {'name': 'busy', 'ssh_target': 'busy', 'enabled': True, 'slots': ['2,10']}
        stop = (datetime.now(UTC) + timedelta(seconds=120)).strftime('%Y-%m-%dT%H:%M:%SZ')
        # Only the draining box could take it: the refusal names the drain.
        with self.override_config([dict(box, stop_at=stop)]):
            await self.enable_test_boxes([box])
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(self.body('only-dr'), self.request)
            self.assertEqual(exc.exception.status_code, 422)
            self.assertIn(f'dr stops at {stop} (draining)', exc.exception.detail)
        # Review 49d3594d: a request naming the draining box hears about the drain, not
        # "can ever fit"; a request naming another box never hears about dr.
        with self.override_config([dict(box, stop_at=stop), busy]):
            await self.enable_test_boxes([box, busy])
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(self.body('named-dr').model_copy(update={'boxes': ['dr']}), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertIn(f'none of the named boxes can fit this request now; dr stops at {stop} (draining)',
                          exc.exception.detail)
            too_big = self.body('named-busy').model_copy(update={'boxes': ['busy'], 'cpus': 4})
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(too_big, self.request)
            self.assertNotIn('dr', exc.exception.detail.replace('draining', ''))
            self.assertNotIn('stops at', exc.exception.detail)
        # TV's d7 case: another box is full, so the request queues; status names the drain.
        with self.override_config([dict(box, stop_at=stop), busy]):
            await self.enable_test_boxes([box, busy])
            holder = await api.request_lease(self.body('busy-holder'), self.request)
            self.assertEqual(holder['status'], 'granting')
            waiter = self.body('drain-wait')
            self.assertEqual((await api.request_lease(waiter, self.request))['status'], 'queued')
            status = await api.status(api.StatusRequest(actor=waiter.actor), self.request)
            self.assertEqual([p.get('stop_at') for p in status['pool'] if p['box'] == 'dr'], [stop])
            wait = status['queue_summary']['head'][0]['waiting_for']
            self.assertIn('capacity on busy', wait)
            self.assertIn(f'dr stops at {stop} (draining', wait)
        with self.override_config([box, busy]):
            status = await api.status(api.StatusRequest(actor=waiter.actor), self.request)
            self.assertNotIn('stop_at', next(p for p in status['pool'] if p['box'] == 'dr'))

    async def test_a_pinned_request_eta_ignores_leases_on_other_boxes(self):
        """#97 (IL-Search bb9b2d80): a jd-pinned request read a d7 lease's end as its eta."""
        from datetime import UTC, datetime
        boxes = [{'name': 'near', 'ssh_target': 'near', 'enabled': True, 'slots': ['0,8']},
                 {'name': 'far', 'ssh_target': 'far', 'enabled': True, 'slots': ['1,9']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            now = datetime.now(UTC)
            ends = {}
            for uid in ('h1', 'h2'):
                granted = await api.request_lease(self.body(uid), self.request)
                await self._activate(granted)
                async with self.pool.acquire() as conn:
                    box = await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', granted['lease_id'])
                    ends[box] = now + timedelta(minutes=5 if box == 'near' else 50)
                    await conn.execute('UPDATE compute_leases SET expires_at=$2 WHERE id=$1',
                                       granted['lease_id'], ends[box])
            async def my_eta(body):
                mine = (await api.status(api.StatusRequest(actor=body.actor), self.request))['leases']
                return [(lease['eta'], lease['eta_basis']) for lease in mine]
            capacity = 'earliest_capacity_change_not_guaranteed_start'
            pinned = self.body('pinned').model_copy(update={'boxes': ['far']})
            queued = await api.request_lease(pinned, self.request)
            self.assertEqual(queued['status'], 'queued')
            self.assertEqual(queued['eta'], ends['far'])
            self.assertEqual(await my_eta(pinned), [(ends['far'], capacity)])
            anywhere = self.body('anywhere')
            self.assertEqual((await api.request_lease(anywhere, self.request))['eta'], ends['near'])
            both = self.body('both').model_copy(update={'boxes': ['near', 'far']})
            self.assertEqual((await api.request_lease(both, self.request))['eta'], ends['near'])
            near_only = self.body('near-only').model_copy(update={'boxes': ['near']})
            near_q = await api.request_lease(near_only, self.request)
            self.assertEqual(near_q['eta'], ends['near'])
            # Review 49d3594d: near stops 7 min out, so a 300 s request starting when near
            # frees (+5) would outlive it; only far's end counts, and near alone gives None.
            stop = (now + timedelta(minutes=7)).strftime('%Y-%m-%dT%H:%M:%SZ')
            with self.override_config([dict(boxes[0], stop_at=stop), boxes[1]]):
                self.assertEqual(await my_eta(anywhere), [(ends['far'], capacity)])
                self.assertEqual(await my_eta(both), [(ends['far'], capacity)])
                self.assertEqual(await my_eta(near_only), [(None, capacity)])
                # Amend: 60 s now ends before near's stop, so near's end counts again.
                amended = await api.amend(api.LeaseAmend(actor=near_only.actor, lease_id=near_q['lease_id'],
                                                         duration_seconds=60), self.request)
                self.assertEqual((amended['eta'], amended['eta_basis']), (ends['near'], capacity))
            # A disabled box's leases do not count either.
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='near'")
            self.assertEqual(await my_eta(anywhere), [(ends['far'], capacity)])
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=true WHERE name='near'")
            # A booking: its start_after is the eta while ahead; once due but still queued
            # it gets a capacity eta, never a past start_after (status and amend alike).
            start = int((now + timedelta(minutes=30)).timestamp())
            booked = self.body('booked').model_copy(update={'start_after': start})
            booking = await api.request_lease(booked, self.request)
            self.assertEqual((int(booking['eta'].timestamp()), booking['eta_basis']), (start, 'start_after'))
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET start_after=now()-interval '1 second' WHERE id=$1",
                                   booking['lease_id'])
            self.assertEqual(await my_eta(booked), [(ends['near'], capacity)])
            due = await api.amend(api.LeaseAmend(actor=booked.actor, lease_id=booking['lease_id'],
                                                 duration_seconds=240), self.request)
            self.assertEqual((due['eta'], due['eta_basis']), (ends['near'], capacity))
            self.assertIn('start_after', due)

    async def test_queue_waits_report_the_override_cap_not_a_global_justification(self):
        """#90 review 49296d64: with a global lease cap of 1, a 2-slot request needs no
        justification on a box whose own lease cap is 2; held there by that box's team
        cap, its wait names the team cap, not 'justification required'."""
        ov = {'name': 'ov', 'ssh_target': 'ov', 'enabled': True, 'slots': ['0,8', '1,9', '2,10', '3,11'],
              'policy_overrides': {'max_slots_per_lease': 2, 'max_slots_per_team': 2}}
        with self.override_config([ov], max_slots_per_lease=1, max_slots_per_team=1):
            await self.enable_test_boxes([ov])
            await self._members([('a1', 'a'), ('a2', 'a'), ('b1', 'b')])
            self.assertEqual((await api.request_lease(self.body('a1'), self.request))['status'], 'granting')
            other = self.body('b1').model_copy(update={'cpus': 8, 'mem_gb': 16, 'justification': 'whole box'})
            self.assertEqual((await api.request_lease(other, self.request))['status'], 'queued')
            wide = self.body('a2').model_copy(update={'cpus': 4})
            self.assertEqual((await api.request_lease(wide, self.request))['status'], 'queued')
            summary = (await api.status(api.StatusRequest(actor=wide.actor), self.request))['queue_summary']
            waits = {h['holder']: h['waiting_for'] for h in summary['head']}
            self.assertEqual(waits['agent:d:a2'],
                             'team soft cap (2 for a grant on ov (slots per team on all boxes))')

    async def test_a_box_cap_override_below_the_global_disables_only_that_box(self):
        """EP-89-CAP-VALIDATOR-1214 (#89): jd's session/team overrides of 2 (12-13) read as
        'at most 2 here' but meant 'overall allowance 2 for a grant here'. A lowering
        session/team override is refused; equal or higher is fine."""
        good = {'name': 'good', 'ssh_target': 'good', 'enabled': True, 'slots': ['0,8', '1,9']}
        for key in ('max_slots_per_session', 'max_slots_per_team'):
            low = {'name': 'low', 'ssh_target': 'low', 'enabled': True, 'slots': ['2,10', '3,11'],
                   'policy_overrides': {key: 1}}
            with self.override_config([good, low], **{key: 2}):
                _, configured = api.settings()
                errors = {b.name: b.config_error for b in configured}
                self.assertEqual(errors['good'], '')
                self.assertIn(f'policy_overrides.{key} (1) is below the global 2', errors['low'])
            with self.override_config([good, dict(low, policy_overrides={key: 2})], **{key: 2}):
                self.assertEqual({b.name: b.config_error for b in api.settings()[1]}, {'good': '', 'low': ''})

    async def test_queue_waits_name_a_pinned_session_cap_override(self):
        """#90: a request pinned to a box with its own (raised) session cap reads that cap."""
        n = {'name': 'n', 'ssh_target': 'n', 'enabled': True, 'slots': ['0,8', '1,9', '2,10']}
        sc = {'name': 'sc', 'ssh_target': 'sc', 'enabled': True, 'slots': ['3,11', '4,12'],
              'policy_overrides': {'max_slots_per_session': 2}}
        with self.override_config([n, sc], max_slots_per_session=1):
            await self.enable_test_boxes([n, sc])
            holder = self.body('s1')
            first = await api.request_lease(holder.model_copy(update={'boxes': ['sc']}), self.request)
            self.assertEqual(first['status'], 'granting')
            second = await api.request_lease(holder.model_copy(update={'boxes': ['sc'], 'cpus': 4}), self.request)
            self.assertEqual(second['status'], 'queued')
            summary = (await api.status(api.StatusRequest(actor=holder.actor), self.request))['queue_summary']
            self.assertEqual([h['waiting_for'] for h in summary['head']],
                             ['session cap (2 for a grant on sc (slots per session on all boxes))'])

    def test_cap_waits_name_the_cap_that_applies(self):
        """#90 (Latent-Arb 70d00860): a jd-only request read 'team soft cap (12 slots per
        team)' while jd's own cap of 2 held it."""
        from dispatch.compute_scheduler import Box, Policy
        policy = Policy(2, 16, 8, 4, 12)
        jd = Box('jd', 'jd', ('0,8', '1,9'), policy_overrides={'max_slots_per_team': 2})
        d7 = Box('d7', 'd7', ('0,8',))
        self.assertEqual(api._cap_text(policy, [jd], 'max_slots_per_team', 'team'),
                         '2 for a grant on jd (slots per team on all boxes)')
        self.assertEqual(api._cap_text(policy, [d7, jd], 'max_slots_per_team', 'team'),
                         '12 slots per team; 2 for a grant on jd')
        self.assertEqual(api._cap_text(policy, [d7], 'max_slots_per_session', 'session'), '8 slots per session')

    def test_request_eta_follows_the_affinity_fallback_and_pin_strict(self):
        """Review 49d3594d: after the affinity wait a soft pin may go anywhere (as _schedule
        does on its copy), while pin_strict keeps waiting for the warm box."""
        from datetime import UTC, datetime
        from dispatch.compute_scheduler import Box, Policy
        now = datetime.now(UTC)
        policy = Policy(cpus_per_slot=2, mem_gb_per_slot=16, max_slots_per_session=8,
                        max_slots_per_lease=4, max_slots_per_team=12)
        warm, other = Box('warm', 'warm', ('0,8',)), Box('other', 'other', ('0,8',))
        rows = [{'id': 'a', 'status': 'active', 'box': 'warm', 'expires_at': now + timedelta(minutes=50)},
                {'id': 'b', 'status': 'active', 'box': 'other', 'expires_at': now + timedelta(minutes=5)}]

        def row(**over):
            base = dict(id='q', status='queued', priority='normal', cpus=2, mem_gb=16, duration_seconds=300,
                        boxes=None, start_after=None, iteration=True, iteration_affinity_box='warm',
                        pin_strict=False, created_at=now)
            base.update(over)
            return base
        eta = lambda r: api._request_eta(r, rows, policy, [warm, other], 600, now)  # noqa: E731
        self.assertEqual(eta(row())[0], now + timedelta(minutes=50))  # still pinned
        waited = now - timedelta(seconds=601)
        self.assertEqual(eta(row(created_at=waited))[0], now + timedelta(minutes=5))  # fallback
        self.assertEqual(eta(row(created_at=waited, pin_strict=True))[0], now + timedelta(minutes=50))
        # A non-iteration row's stale affinity is ignored, as in placement.
        self.assertEqual(eta(row(iteration=False))[0], now + timedelta(minutes=5))
        # An elapsed start_after is not the eta.
        self.assertEqual(eta(row(iteration=False, start_after=now - timedelta(seconds=1))),
                         (now + timedelta(minutes=5), 'earliest_capacity_change_not_guaranteed_start'))
        ahead = now + timedelta(minutes=9)
        self.assertEqual(eta(row(start_after=ahead)), (ahead, 'start_after'))

    async def test_status_summarises_the_whole_queue_with_each_waiting_rule(self):
        """CM 78df0efa: the caller's own queue hid every other holder's waiters."""
        boxes = [{'name': 'qb', 'ssh_target': 'qb', 'enabled': True, 'slots': ['0,8']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            self.assertEqual((await api.request_lease(self.body('holder'), self.request))['status'], 'granting')
            first = await api.request_lease(self.body('first'), self.request)
            second = await api.request_lease(self.body('second'), self.request)
            self.assertEqual((first['status'], second['status']), ('queued', 'queued'))
            status = await api.status(api.StatusRequest(actor=self.body('second').actor), self.request)
            self.assertEqual([str(q['lease_id']) for q in status['queue']], [str(second['lease_id'])])
            summary = status['queue_summary']
            self.assertEqual((summary['depth'], summary['by_priority']), (2, {'normal': 2}))
            self.assertEqual([str(h['lease_id']) for h in summary['head']],
                             [str(first['lease_id']), str(second['lease_id'])])
            self.assertEqual([h['waiting_for'] for h in summary['head']],
                             ['capacity on qb', 'capacity on qb, held for an earlier request'])
            self.assertEqual(summary['head'][0]['holder'], 'agent:d:first')
            self.assertNotIn('purpose', summary['head'][0])
            self.assertNotIn('justification', summary['head'][0])
            self.assertGreaterEqual(summary['oldest_wait_seconds'], 0)

    async def test_a_head_that_cannot_fit_holds_only_its_soonest_box_and_smaller_requests_backfill(self):
        """EP-LEASE-BACKFILL-1208: a 4-CPU head held every box it could use, so 14
        single-pair requests waited behind it while pairs sat free."""
        from datetime import UTC, datetime, timedelta
        boxes = [{'name': 'soon', 'ssh_target': 'soon', 'enabled': True, 'slots': ['0,8', '1,9']},
                 {'name': 'late', 'ssh_target': 'late', 'enabled': True, 'slots': ['2,10', '3,11']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            busy = [await api.request_lease(self.body(uid), self.request) for uid in ('s1', 's2', 'l1')]
            self.assertEqual([b['status'] for b in busy], ['granting'] * 3)
            now = datetime.now(UTC)
            async with self.pool.acquire() as conn:
                boxes_of = {str(b['lease_id']): await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', b['lease_id'])
                            for b in busy}
                self.assertEqual(sorted(boxes_of.values()), ['late', 'soon', 'soon'])
                for lease_id, box in boxes_of.items():
                    # 'soon' frees both pairs in 5 min; 'late' frees its one busy pair only in 50 min.
                    await conn.execute('UPDATE compute_leases SET expires_at=$2 WHERE id=$1', lease_id,
                                       now + timedelta(minutes=5 if box == 'soon' else 50))
            head = self.body('wide').model_copy(update={'cpus': 4, 'mem_gb': 32})
            self.assertEqual((await api.request_lease(head, self.request))['status'], 'queued')
            small = await api.request_lease(self.body('small'), self.request)
            self.assertEqual(small['status'], 'granting')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', small['lease_id']), 'late')
            # The head keeps its claim on 'soon': once it frees, nobody behind can take it.
            later = await api.request_lease(self.body('later'), self.request)
            self.assertEqual(later['status'], 'queued')
            summary = (await api.status(api.StatusRequest(actor=head.actor), self.request))['queue_summary']
            self.assertEqual([h['waiting_for'] for h in summary['head']],
                             ['capacity on soon, late', 'capacity on soon, late'])

    async def test_only_the_first_blocked_wide_request_holds_a_box(self):
        """EP-LEASE-BACKFILL-1208.x2: three queued 4c heads used to hold a box each,
        so single-pair requests still waited while pairs sat free."""
        from datetime import UTC, datetime, timedelta
        boxes = [{'name': name, 'ssh_target': name, 'enabled': True, 'slots': slots}
                 for name, slots in (('a', ['0,8', '1,9']), ('b', ['2,10', '3,11']), ('c', ['4,12', '5,14']))]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            busy = [await api.request_lease(self.body(uid), self.request) for uid in ('a1', 'a2', 'b1', 'b2', 'c1', 'c2')]
            now = datetime.now(UTC)
            minutes = {'a': 5, 'b': 50, 'c': 60}
            async with self.pool.acquire() as conn:
                on = {}
                for b in busy:
                    box = await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', b['lease_id'])
                    on.setdefault(box, []).append(b['lease_id'])
                    await conn.execute('UPDATE compute_leases SET expires_at=$2 WHERE id=$1', b['lease_id'],
                                       now + timedelta(minutes=minutes[box]))
                self.assertEqual(sorted((k, len(v)) for k, v in on.items()), [('a', 2), ('b', 2), ('c', 2)])
                # One pair free on 'b' and on 'c'; 'a' is full but frees both pairs first.
                for box in ('b', 'c'):
                    await conn.execute("UPDATE compute_leases SET status='released', released_at=now() WHERE id=$1",
                                       on[box][0])
            for uid in ('w1', 'w2', 'w3'):
                wide = self.body(uid).model_copy(update={'cpus': 4, 'mem_gb': 32})
                self.assertEqual((await api.request_lease(wide, self.request))['status'], 'queued')
            placed = []
            for uid in ('s1', 's2', 's3'):
                small = await api.request_lease(self.body(uid), self.request)
                async with self.pool.acquire() as conn:
                    placed.append((small['status'], await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1',
                                                                         small['lease_id'])))
            # w1 holds only 'a' (it frees first); 'b' and 'c' backfill; the third small one waits.
            self.assertEqual(placed, [('granting', 'b'), ('granting', 'c'), ('queued', None)])

    async def test_a_head_holds_the_box_that_frees_first_even_if_another_has_a_free_pair(self):
        from datetime import UTC, datetime, timedelta
        boxes = [{'name': 'soon', 'ssh_target': 'soon', 'enabled': True, 'slots': ['0,8', '1,9']},
                 {'name': 'late', 'ssh_target': 'late', 'enabled': True, 'slots': ['2,10', '3,11']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            busy = [await api.request_lease(self.body(uid), self.request) for uid in ('s1', 's2', 'l1')]
            now = datetime.now(UTC)
            async with self.pool.acquire() as conn:
                for b in busy:
                    box = await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', b['lease_id'])
                    # Now 'late' (one pair free, one ending in 2 min) fits the head first.
                    await conn.execute('UPDATE compute_leases SET expires_at=$2 WHERE id=$1', b['lease_id'],
                                       now + timedelta(minutes=40 if box == 'soon' else 2))
            head = self.body('wide').model_copy(update={'cpus': 4, 'mem_gb': 32})
            self.assertEqual((await api.request_lease(head, self.request))['status'], 'queued')
            small = await api.request_lease(self.body('small'), self.request)
            self.assertEqual(small['status'], 'queued')
            summary = (await api.status(api.StatusRequest(actor=head.actor), self.request))['queue_summary']
            self.assertEqual([h['waiting_for'] for h in summary['head']],
                             ['capacity on soon, late', 'capacity on soon, late'])

    async def test_queue_summary_names_a_request_whose_box_was_disabled_while_it_waited(self):
        boxes = [{'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']},
                 {'name': 'two', 'ssh_target': 'two', 'enabled': True, 'slots': ['1,9', '2,10']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            for uid in ('a', 'b', 'c'):
                self.assertEqual((await api.request_lease(self.body(uid), self.request))['status'], 'granting')
            wide = self.body('wide').model_copy(update={'cpus': 4})
            self.assertEqual((await api.request_lease(wide, self.request))['status'], 'queued')
            summary = (await api.status(api.StatusRequest(actor=wide.actor), self.request))['queue_summary']
            self.assertEqual([h['waiting_for'] for h in summary['head']], ['capacity on two'])
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='two'")
            summary = (await api.status(api.StatusRequest(actor=wide.actor), self.request))['queue_summary']
            self.assertEqual([h['waiting_for'] for h in summary['head']], ['no enabled box fits'])

    async def test_a_fault_in_the_queue_summary_leaves_status_answering(self):
        with patch.object(api, '_queue_summary', side_effect=ValueError('bad row')):
            status = await api.status(api.StatusRequest(actor=self.body('anyone').actor), self.request)
        self.assertEqual(status['queue_summary'], {'unavailable': True})
        self.assertIn('pool', status)

    async def _members(self, pairs):
        import uuid
        teams = {}
        async with self.pool.acquire() as conn:
            for uid, team in pairs:
                teams.setdefault(team, uuid.uuid4())
                await conn.execute('INSERT INTO members (id,primary_team_id) VALUES ($1,$2)', uid, teams[team])
                await conn.execute('INSERT INTO incarnations (member_id,pid) VALUES ($1,$2)', uid, f'agent:d:{uid}')

    async def test_a_capped_head_holds_its_team_only_on_the_boxes_it_could_use(self):
        """12-08 06:20-06:43Z: a team's head pinned to d6 and held there by the soft cap
        kept the team's later requests off regen1b, which sat idle."""
        pin = {'name': 'pin', 'ssh_target': 'pin', 'enabled': True, 'slots': ['0,8', '1,9']}
        wide = {'name': 'wide', 'ssh_target': 'wide', 'enabled': True,
                'slots': ['2,10', '3,11', '4,12', '5,13'],
                'policy_overrides': {'max_slots_per_team': 4, 'long_max_seconds': 600}}
        with self.override_config([pin, wide], max_slots_per_team=1):
            await self.enable_test_boxes([pin, wide])
            await self._members([('t1', 't'), ('t2', 't'), ('t3', 't'), ('o1', 'o')])
            long = {'lease_class': 'long', 'duration': 900}  # only pin allows it (wide: long_max 600)
            self.assertEqual((await api.request_lease(self.body('t1'), self.request))['status'], 'granting')
            other = await api.request_lease(self.body('o1').model_copy(update={**long, 'cpus': 4}), self.request)
            head = await api.request_lease(self.body('t2').model_copy(update=long), self.request)
            later = await api.request_lease(self.body('t3'), self.request)
            self.assertEqual((other['status'], head['status']), ('queued', 'queued'))
            self.assertEqual(later['status'], 'granting')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', later['lease_id']), 'wide')
            summary = (await api.status(api.StatusRequest(actor=self.body('t2').actor), self.request))['queue_summary']
            waits = {str(h['lease_id']): h['waiting_for'] for h in summary['head']}
            self.assertTrue(waits[str(head['lease_id'])].startswith('team soft cap'))

    async def test_another_teams_future_booking_does_not_cap_a_team_on_idle_slots(self):
        """#98 (12-14 16:06Z): one 17:30Z booking of another team held six requests behind
        the team soft cap while jd and d8 sat idle."""
        from datetime import UTC, datetime
        box = {'name': 'tc', 'ssh_target': 'tc', 'enabled': True, 'slots': ['0,8', '1,9', '2,10']}
        with self.override_config([box], max_slots_per_team=1):
            await self.enable_test_boxes([box])
            await self._members([('a1', 'a'), ('a2', 'a'), ('b1', 'b')])
            self.assertEqual((await api.request_lease(self.body('a1'), self.request))['status'], 'granting')
            start = int((datetime.now(UTC) + timedelta(hours=1)).timestamp())
            booking = await api.request_lease(self.body('b1').model_copy(update={'start_after': start}), self.request)
            self.assertEqual(booking['eta_basis'], 'start_after')
            # The booking is not waiting yet, so team a may use an idle pair past its cap
            # (before #98 this queued as 'team soft cap').
            self.assertEqual((await api.request_lease(self.body('a2'), self.request))['status'], 'granting')
            summary = (await api.status(api.StatusRequest(actor=self.body('b1').actor), self.request))['queue_summary']
            self.assertEqual([h['waiting_for'][:21] for h in summary['head']], ['scheduled to start at'])

    async def test_a_request_token_makes_a_retry_return_the_request_already_filed(self):
        """#92 (#563, R7-Corpus 12-14 16:39Z): a call whose reply is lost can be retried
        with the same token without filing a second lease, and status finds it."""
        from datetime import UTC, datetime
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            first = await api.request_lease(self.body('holder').model_copy(update={'request_token': 'tok-0001'}),
                                            self.request)
            self.assertEqual(first['status'], 'granting')
            again = await api.request_lease(self.body('holder').model_copy(update={'request_token': 'tok-0001'}),
                                            self.request)
            self.assertEqual((again['lease_id'], again['request_token_replayed']), (first['lease_id'], True))
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE owner='agent:d:holder'"), 1)
            # A different request under a used token is refused, never a second lease.
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(self.body('holder').model_copy(update={'request_token': 'tok-0001', 'cpus': 4}),
                                        self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertIn('already used for a different request', exc.exception.detail)
            # Another owner may use the same token string.
            other = await api.request_lease(self.body('other').model_copy(update={'request_token': 'tok-0001'}),
                                            self.request)
            self.assertNotEqual(other['lease_id'], first['lease_id'])
            # Status answers committed / not committed.
            found = await api.status(api.StatusRequest(actor=self.body('holder').actor, request_token='tok-0001'),
                                     self.request)
            self.assertTrue(found['request_token_found'])
            self.assertEqual([str(lease['id']) for lease in found['leases']], [str(first['lease_id'])])
            # An unknown token lists none of the owner's other queued requests.
            await api.request_lease(self.body('holder').model_copy(update={'purpose': 'untokened second'}), self.request)
            missing = await api.status(api.StatusRequest(actor=self.body('holder').actor, request_token='tok-9999'),
                                       self.request)
            self.assertEqual((missing['request_token_found'], missing['leases'], missing['queue']), (False, [], []))
            # After release the replay reports the terminal lease, and still files nothing new.
            await api.release(api.LeaseChange(actor=self.body('holder').actor, lease_id=first['lease_id']), self.request)
            after = await api.request_lease(self.body('holder').model_copy(update={'request_token': 'tok-0001'}),
                                            self.request)
            self.assertEqual(after['lease_id'], first['lease_id'])
            # A granting lease's release is recorded as release_requested until the executor acts.
            self.assertIn(after['status'], ('granting', 'releasing', 'released'))
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE owner='agent:d:holder' AND request_token='tok-0001'"), 1)
                self.assertTrue(await conn.fetchval('SELECT release_requested FROM compute_leases WHERE id=$1',
                                                    first['lease_id']))
        # A retry is answered even when admission would now refuse (a drain on the only box).
        stop = (datetime.now(UTC) + timedelta(seconds=60)).strftime('%Y-%m-%dT%H:%M:%SZ')
        with self.override_config([dict(box, stop_at=stop)]):
            replay = await api.request_lease(self.body('other').model_copy(update={'request_token': 'tok-0001'}),
                                             self.request)
            self.assertEqual((replay['lease_id'], replay['request_token_replayed']), (other['lease_id'], True))
        with self.assertRaises(Exception):
            api.LeaseRequest(**{**self.body('x').model_dump(by_alias=True), 'request_token': 'bad token!'})

    async def test_a_request_token_replays_against_the_original_request(self):
        """#92 review 8c66ddef: the fingerprint is of the request as first submitted, so a
        changed booking time or fresh flag is refused, an amend does not move it, two
        simultaneous calls file once, a terminal lease replays as terminal, and a requeued
        lease replays as its replacement."""
        import uuid
        from datetime import UTC, datetime
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            start = int((datetime.now(UTC) + timedelta(hours=1)).timestamp())
            booked = self.body('booker').model_copy(update={'request_token': 'tok-book1', 'start_after': start})
            booking = await api.request_lease(booked, self.request)
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(booked.model_copy(update={'start_after': start + 60}), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            warm = self.body('iter').model_copy(update={'request_token': 'tok-iter1', 'iteration': True})
            first_iter = await api.request_lease(warm, self.request)
            replay_iter = await api.request_lease(warm, self.request)
            self.assertEqual(replay_iter['lease_id'], first_iter['lease_id'])
            self.assertEqual(replay_iter.get('iteration_workdir'), first_iter.get('iteration_workdir'))
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(warm.model_copy(update={'fresh': True}), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            # An amended queued request still replays its ORIGINAL shape; the edited one is refused.
            queued = self.body('amender').model_copy(update={'request_token': 'tok-amd01'})
            filed = await api.request_lease(queued, self.request)
            self.assertEqual(filed['status'], 'queued')
            await api.amend(api.LeaseAmend(actor=queued.actor, lease_id=filed['lease_id'], duration_seconds=600),
                            self.request)
            self.assertEqual((await api.request_lease(queued, self.request))['lease_id'], filed['lease_id'])
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(queued.model_copy(update={'duration': 600}), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            # Two simultaneous calls with one token file one lease.
            racer = self.body('racer').model_copy(update={'request_token': 'tok-race1'})
            a, b = await asyncio.gather(api.request_lease(racer, self.request), api.request_lease(racer, self.request))
            self.assertEqual(a['lease_id'], b['lease_id'])
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE owner='agent:d:racer'"), 1)
                # A requeue (replaced_by chain) replays as the replacement.
                replacement = uuid.uuid4()
                await conn.execute("""INSERT INTO compute_leases (id,owner,team,purpose,priority,class,cpus,mem_gb,
                    duration_seconds,pinned,status) SELECT $2,owner,team,purpose,priority,class,cpus,mem_gb,
                    duration_seconds,pinned,'queued' FROM compute_leases WHERE id=$1""", booking['lease_id'], replacement)
                await conn.execute("UPDATE compute_leases SET status='released', released_at=now(), replaced_by=$2 "
                                   "WHERE id=$1", booking['lease_id'], replacement)
            chained = await api.request_lease(booked, self.request)
            self.assertEqual((chained['lease_id'], chained['original_lease_id']), (replacement, booking['lease_id']))
            # A really released lease replays as released, and nothing new is filed.
            holder = next(x for x in (first_iter, filed, a) if x['status'] == 'granting')
            holder_body = {first_iter['lease_id']: warm, filed['lease_id']: queued, a['lease_id']: racer}[holder['lease_id']]
            await self._activate(holder)
            await api.release(api.LeaseChange(actor=holder_body.actor, lease_id=holder['lease_id']), self.request)
            release = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(holder['lease_id']), 'released': True}), self.request)
            done = await api.request_lease(holder_body, self.request)
            self.assertEqual((done['lease_id'], done['status']), (holder['lease_id'], 'released'))

    async def test_an_operator_lists_another_owners_leases(self):
        """#92: a queue operator reads a gone holder's live/queued leases (the #563 lost
        reply needed a DB read); anyone else is refused."""
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op']):
            await self.enable_test_boxes([box])
            granted = await api.request_lease(self.body('gone'), self.request)
            waiting = await api.request_lease(self.body('gone').model_copy(update={'purpose': 'second'}), self.request)
            with self.assertRaises(api.HTTPException) as exc:
                await api.status(api.StatusRequest(actor=self.body('stranger').actor, owner='agent:d:gone'),
                                 self.request)
            self.assertEqual(exc.exception.status_code, 403)
            async with self.pool.acquire() as conn:
                before = await conn.fetch('SELECT id, last_activity_at FROM compute_leases ORDER BY id')
            view = await api.status(api.StatusRequest(actor=self.body('op').actor, owner='agent:d:gone'), self.request)
            self.assertEqual(view['owner'], 'agent:d:gone')
            self.assertEqual(sorted(str(lease['id']) for lease in view['leases']),
                             sorted([str(granted['lease_id']), str(waiting['lease_id'])]))
            # Reconciliation fields only: no pool, queue summary, run prefix or run details.
            self.assertEqual(set(view), {'owner', 'leases'})
            self.assertTrue(all(set(lease) <= set(api._OPERATOR_VIEW_FIELDS) | {'queue_position'}
                                for lease in view['leases']))
            self.assertEqual([lease.get('queue_position') for lease in view['leases']
                              if lease['id'] == waiting['lease_id']], [1])
            async with self.pool.acquire() as conn:
                after = await conn.fetch('SELECT id, last_activity_at FROM compute_leases ORDER BY id')
            self.assertEqual([tuple(r) for r in before], [tuple(r) for r in after])
            for selector in ({'history': True}, {'lease_id': granted['lease_id']}, {'request_token': 'tok-12345'}):
                with self.assertRaises(api.HTTPException) as exc:
                    await api.status(api.StatusRequest(actor=self.body('op').actor, owner='agent:d:gone', **selector),
                                     self.request)
                self.assertEqual(exc.exception.status_code, 422)
            # Asking for yourself through owner= is the ordinary view.
            own = await api.status(api.StatusRequest(actor=self.body('op').actor, owner='agent:d:op'), self.request)
            self.assertEqual((own['leases'], 'owner' in own), ([], False))

    async def test_an_operator_cancels_only_another_holders_queued_request(self):
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op']):
            await self.enable_test_boxes([box])
            granted = await api.request_lease(self.body('holder'), self.request)
            waiting = await api.request_lease(self.body('waiter'), self.request)
            self.assertEqual((granted['status'], waiting['status']), ('granting', 'queued'))
            with self.assertRaises(api.HTTPException) as exc:
                await api.release(api.LeaseChange(actor=self.body('stranger').actor, lease_id=waiting['lease_id']),
                                  self.request)
            self.assertEqual(exc.exception.status_code, 404)
            with self.assertRaises(api.HTTPException) as exc:
                await api.release(api.LeaseChange(actor=self.body('op').actor, lease_id=granted['lease_id']),
                                  self.request)
            self.assertEqual(exc.exception.status_code, 403)
            result = await api.release(api.LeaseChange(actor=self.body('op').actor, lease_id=waiting['lease_id']),
                                       self.request)
            self.assertEqual((result['status'], result['cancelled_by_operator']), ('released', 'agent:d:op'))
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT status,error FROM compute_leases WHERE id=$1', waiting['lease_id'])
                self.assertEqual(row['status'], 'released')
                self.assertIn('cancelled while queued by operator agent:d:op', row['error'])
                push = await conn.fetchrow('SELECT pid,text FROM item_pushes WHERE dedupe=$1',
                                           f"compute-lease-operator-cancel:{waiting['lease_id']}")
                self.assertEqual(push['pid'], 'agent:d:waiter')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', granted['lease_id']),
                                 'granting')

    async def _activate(self, lease):
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/x'}), self.request)

    async def test_an_operator_releases_a_granted_lease_only_with_a_reason(self):
        """Phase 2 #17: a holder whose session cannot act (12-09 NewsAdmit, SL-C27) no longer
        pins its granted slots until expiry; a listed operator releases it with a logged reason."""
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op']):
            await self.enable_test_boxes([box])
            held = await api.request_lease(self.body('stuck'), self.request)
            await self._activate(held)
            change = lambda who, reason=None: api.LeaseChange(actor=self.body(who).actor, lease_id=held['lease_id'],
                                                              reason=reason)
            with self.assertRaises(api.HTTPException) as exc:          # a stranger still cannot see it
                await api.release(change('stranger', 'holder wedged for an hour'), self.request)
            self.assertEqual(exc.exception.status_code, 404)
            for reason in (None, '', '   ', 'short'):                 # no or trivial reason: refused
                with self.subTest(reason=reason), self.assertRaises(api.HTTPException) as exc:
                    await api.release(change('op', reason), self.request)
                self.assertEqual(exc.exception.status_code, 403)
            result = await api.release(change('op', 'holder session wedged (serverOverloaded) since 16:06Z'),
                                       self.request)
            self.assertEqual((result['status'], result['released_by_operator']), ('releasing', 'agent:d:op'))
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT status,error FROM compute_leases WHERE id=$1', held['lease_id'])
                self.assertEqual(row['status'], 'releasing')
                self.assertIn('released by operator agent:d:op: holder session wedged', row['error'])
                kinds = [r['kind'] for r in await conn.fetch(
                    "SELECT kind FROM compute_lease_actions WHERE lease_id=$1 AND status <> 'done'", held['lease_id'])]
                self.assertEqual(kinds, ['release'])
                push = await conn.fetchrow('SELECT pid,text FROM item_pushes WHERE dedupe=$1',
                                           f"compute-lease-operator-release:{held['lease_id']}")
                self.assertEqual(push['pid'], 'agent:d:stuck')
                self.assertIn('holder session wedged', push['text'])

    async def test_an_operator_release_defers_behind_an_extension_in_flight(self):
        """Swarm-Coord 3c903f1a note 1: like the holder's own release, the operator's is recorded
        as release_requested and runs after the extension, so a wedged holder needs no retry loop."""
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op']):
            await self.enable_test_boxes([box])
            holder = self.body('stuck')
            held = await api.request_lease(holder, self.request)
            await self._activate(held)
            await api.extend(api.LeaseChange(actor=holder.actor, lease_id=held['lease_id'], duration=60), self.request)
            result = await api.release(api.LeaseChange(actor=self.body('op').actor, lease_id=held['lease_id'],
                                                       reason='holder wedged, extension racing'), self.request)
            self.assertEqual(result['status'], 'release_requested')
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT status,release_requested,error FROM compute_leases WHERE id=$1',
                                          held['lease_id'])
                self.assertEqual((row['status'], row['release_requested']), ('active', True))
                self.assertIn('released by operator agent:d:op', row['error'])

    async def test_an_operator_release_of_a_finished_lease_reports_its_status(self):
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op']):
            await self.enable_test_boxes([box])
            held = await api.request_lease(self.body('gone'), self.request)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET status='failed' WHERE id=$1", held['lease_id'])
            result = await api.release(api.LeaseChange(actor=self.body('op').actor, lease_id=held['lease_id'],
                                                       reason='cleanup of a finished lease'), self.request)
            self.assertEqual(result['status'], 'failed')

    async def test_a_holder_release_of_a_failed_lease_reports_its_status(self):
        """Phase 2 #33: a settled row answers with its status, not 409 'retry'."""
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            body = self.body('holder')
            held = await api.request_lease(body, self.request)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET status='failed' WHERE id=$1", held['lease_id'])
            result = await api.release(api.LeaseChange(actor=body.actor, lease_id=held['lease_id']), self.request)
            self.assertEqual(result, {'lease_id': held['lease_id'], 'status': 'failed'})

    async def test_admission_names_the_class_limit_and_a_blank_purpose(self):
        """Phase 2 #39: separate, self-serve refusals instead of 'invalid purpose or duration'."""
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], burst_max_seconds=1800, long_max_seconds=14400):
            await self.enable_test_boxes([box])
            cases = [('burst', 7200, 'test', 'duration 7200s exceeds the burst class maximum (1800s on any '
                      'eligible box); use class=long (max 14400s)'),
                     ('burst', 20000, 'test', 'duration 20000s exceeds the burst class maximum (1800s on any '
                      'eligible box)'),
                     ('long', 20000, 'test', 'duration 20000s exceeds the long class maximum (14400s on any '
                      'eligible box)'),
                     ('burst', 300, '   ', 'purpose must not be blank')]
            for lease_class, duration, purpose, detail in cases:
                with self.subTest(lease_class=lease_class, duration=duration, purpose=purpose):
                    body = self.body('admission')
                    body.lease_class, body.duration, body.purpose = lease_class, duration, purpose
                    with self.assertRaises(api.HTTPException) as exc:
                        await api.request_lease(body, self.request)
                    self.assertEqual((exc.exception.status_code, exc.exception.detail), (422, detail))

    async def test_queued_amend_preserves_fifo_fields_and_appends_field_audit(self):
        await api.request_lease(self.body('busy'), self.request)
        owner = self.body('amender').model_copy(update={'lease_class': 'long', 'duration': 90, 'cpus': 1, 'mem_gb': 8})
        waiting = await api.request_lease(owner, self.request)
        later = await api.request_lease(self.body('later'), self.request)
        async with self.pool.acquire() as conn:
            before = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', waiting['lease_id'])
            order = [row['id'] for row in api.queue_order(await api._rows(conn))]
        changed = await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'],
                                                duration_seconds=5400, mem_gb=16, cpus=2), self.request)
        self.assertEqual((changed['lease_id'], changed['status'], changed['queue_position']),
                         (waiting['lease_id'], 'queued', waiting['queue_position']))
        self.assertEqual(changed['created_at'], before['created_at'])
        self.assertEqual((changed['duration_seconds'], changed['mem_gb'], changed['cpus']), (5400, 16, 2))
        self.assertNotIn('amendments', changed)
        self.assertEqual(changed['amendments_count'], 3)
        self.assertEqual({key: changed['last_amendment'][key] for key in ('field', 'old', 'new')},
                         {'field': 'cpus', 'old': 1, 'new': 2})
        async with self.pool.acquire() as conn:
            after = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', waiting['lease_id'])
            self.assertEqual([row['id'] for row in api.queue_order(await api._rows(conn))], order)
            self.assertEqual(order, [waiting['lease_id'], later['lease_id']])
        self.assertEqual([(entry['field'], entry['old'], entry['new']) for entry in after['amendments']],
                         [('duration_seconds', 90, 5400), ('mem_gb', 8, 16), ('cpus', 1, 2)])
        for entry in after['amendments']:
            self.assertIsNotNone(api.datetime.fromisoformat(entry['at']).tzinfo)
        for field in before.keys():
            if field not in ('duration_seconds', 'mem_gb', 'cpus', 'amendments'):
                self.assertEqual(after[field], before[field], field)
        again = await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], duration_seconds=6000), self.request)
        self.assertNotIn('amendments', again)
        self.assertEqual(again['amendments_count'], 4)
        self.assertEqual({key: again['last_amendment'][key] for key in ('field', 'old', 'new')},
                         {'field': 'duration_seconds', 'old': 5400, 'new': 6000})
        self.assertEqual(again['created_at'], before['created_at'])
        async with self.pool.acquire() as conn:
            audit = await conn.fetchval('SELECT amendments FROM compute_leases WHERE id=$1', waiting['lease_id'])
        self.assertEqual(audit[:3], after['amendments'])
        self.assertEqual(audit[-1], again['last_amendment'])

    async def test_amend_limit_counts_changed_fields_and_refuses_the_twenty_first_entry(self):
        await api.request_lease(self.body('busy'), self.request)
        owner = self.body('amender')
        waiting = await api.request_lease(owner, self.request)
        at = api.datetime.now(api.timezone.utc).isoformat()
        audit = [{'at': at, 'field': 'duration_seconds', 'old': 300 if index % 2 == 0 else 600,
                  'new': 600 if index % 2 == 0 else 300} for index in range(19)]
        async with self.pool.acquire() as conn:
            await conn.execute('UPDATE compute_leases SET duration_seconds=600,amendments=$2::jsonb WHERE id=$1', waiting['lease_id'], audit)
        with self.assertRaises(api.HTTPException) as exc:
            await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], duration_seconds=900, mem_gb=8), self.request)
        self.assertEqual((exc.exception.status_code, exc.exception.detail),
                         (409, 'amendment limit (20) reached; release and refile'))
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT duration_seconds,mem_gb,amendments FROM compute_leases WHERE id=$1', waiting['lease_id'])
        self.assertEqual((row['duration_seconds'], row['mem_gb'], row['amendments']), (600, 16, audit))
        amended = await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], duration_seconds=900), self.request)
        self.assertEqual(amended['amendments_count'], 20)
        self.assertNotIn('amendments', amended)
        with self.assertRaises(api.HTTPException) as exc:
            await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], mem_gb=8), self.request)
        self.assertEqual((exc.exception.status_code, exc.exception.detail),
                         (409, 'amendment limit (20) reached; release and refile'))
        unchanged = await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], duration_seconds=900), self.request)
        self.assertEqual(unchanged['amendments_count'], 20)  # No-op fields consume no entries.
        self.assertEqual(unchanged['last_amendment'], amended['last_amendment'])
        async with self.pool.acquire() as conn:
            saved = await conn.fetchrow('SELECT duration_seconds,mem_gb,amendments FROM compute_leases WHERE id=$1', waiting['lease_id'])
        self.assertEqual((saved['duration_seconds'], saved['mem_gb'], len(saved['amendments'])), (900, 16, 20))
        self.assertEqual(saved['amendments'][:19], audit)

    async def test_capped_audit_is_summarized_in_status_and_never_read_by_the_scheduler(self):
        busy_owner = self.body('busy')
        busy = await api.request_lease(busy_owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(busy['lease_id']), 'configured': True, 'workdir': '/work/busy'}), self.request)
        owner = self.body('amender')
        waiting = await api.request_lease(owner, self.request)
        audit = [{'at': api.datetime.now(api.timezone.utc).isoformat(), 'field': 'duration_seconds',
                  'old': 300 if index % 2 == 0 else 600, 'new': 600 if index % 2 == 0 else 300}
                 for index in range(20)]
        async with self.pool.acquire() as conn:
            await conn.execute('UPDATE compute_leases SET amendments=$2::jsonb WHERE id=$1', waiting['lease_id'], audit)
            schema = {row['column_name'] for row in await conn.fetch("""SELECT column_name FROM information_schema.columns
                WHERE table_schema='public' AND table_name='compute_leases'""")}
        original_rows, queries = api._rows, []
        class ObservedConnection:
            def __init__(self, conn): self.conn = conn
            async def fetch(self, sql, *args):
                queries.append(sql)
                rows = await self.conn.fetch(sql, *args)
                for row in rows:
                    self_keys = set(row.keys())
                    assert 'amendments' not in self_keys
                    assert self_keys - {'iteration_affinity_box'} == schema - {'amendments'}
                return rows
        async def observed(conn):
            return await original_rows(ObservedConnection(conn))
        def check_response(result, state):
            lease = result['leases'][0]
            self.assertEqual((lease['id'], lease['status']), (waiting['lease_id'], state))
            self.assertNotIn('amendments', lease)
            self.assertEqual((lease['amendments_count'], lease['last_amendment']), (20, audit[-1]))
            self.assertNotIn('"amendments":', json.dumps(api.jsonable_encoder(result)))
            self.assertLess(len(json.dumps(api.jsonable_encoder(result))), api.STATUS_MAX_BYTES)
        with patch.object(api, '_rows', observed):
            check_response(await api.status(api.StatusRequest(actor=owner.actor), self.request), 'queued')
            check_response(await api.status(api.StatusRequest(actor=owner.actor, lease_id=waiting['lease_id']), self.request), 'queued')
            await api.release(api.LeaseChange(actor=busy_owner.actor, lease_id=busy['lease_id']), self.request)
            release = (await api.executor_poll(self.request))['action']
            self.assertEqual(release['kind'], 'release')
            await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(busy['lease_id']), 'released': True}), self.request)
            check_response(await api.status(api.StatusRequest(actor=owner.actor), self.request), 'granting')
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET status='released',released_at=now() WHERE id=$1", waiting['lease_id'])
            check_response(await api.status(api.StatusRequest(actor=owner.actor, history=True), self.request), 'released')
        self.assertGreater(len(queries), 3)
        self.assertTrue(all('amendments' not in sql and 'l.*' not in sql for sql in queries))

    async def test_queued_amend_revalidates_class_cpu_memory_and_box_limits(self):
        await api.request_lease(self.body('busy'), self.request)
        owner = self.body('amender')
        waiting = await api.request_lease(owner, self.request)
        for values, message in [
                ({'duration_seconds': 7200}, 'duration 7200s exceeds the burst class maximum (1800s on any eligible box); use class=long (max 14400s)'),
                ({'cpus': 18}, 'request exceeds the configured per-session limit'),
                ({'cpus': 10}, 'justification is required for requests above the per-lease slot cap'),
                ({'cpus': 4}, 'request cannot fit any configured box'),
                ({'mem_gb': 17}, 'request cannot fit any configured box')]:
            with self.subTest(values=values), self.assertRaises(api.HTTPException) as exc:
                await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], **values), self.request)
            self.assertEqual((exc.exception.status_code, exc.exception.detail), (422, message))
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', waiting['lease_id'])
        self.assertEqual((row['duration_seconds'], row['cpus'], row['mem_gb'], row['amendments']), (300, 2, 16, []))

    async def test_queued_amend_respects_named_boxes_and_iteration_affinity(self):
        boxes = [{'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8']},
                 {'name': 'wide', 'ssh_target': 'wide', 'enabled': True, 'slots': ['0,8', '1,9']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            await api.request_lease(self.body('busy').model_copy(update={'boxes': ['warm']}), self.request)
            for iteration in (False, True):
                owner = self.body('iteration-amender' if iteration else 'box-amender')
                if iteration:
                    owner.iteration, owner.pin_strict = True, True
                    async with self.pool.acquire() as conn:
                        await conn.execute("INSERT INTO compute_iteration_affinity(owner,slug,box) VALUES ($1,'amend-workspace','warm')", owner.actor.pid)
                else:
                    owner.boxes = ['warm']
                waiting = await api.request_lease(owner, self.request)
                self.assertEqual(waiting['status'], 'queued')
                with self.subTest(iteration=iteration), self.assertRaises(api.HTTPException) as exc:
                    await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], cpus=4), self.request)
                self.assertEqual((exc.exception.status_code, exc.exception.detail), (422, 'request cannot fit any configured box'))

    async def test_queued_amend_can_make_the_request_grant_immediately(self):
        boxes = [{'name': 'd6', 'ssh_target': 'd6', 'enabled': True, 'slots': ['0,8', '1,9']}]
        with self.override_config(boxes):
            await api.request_lease(self.body('busy'), self.request)
            owner = self.body('amender').model_copy(update={'cpus': 4, 'mem_gb': 32})
            waiting = await api.request_lease(owner, self.request)
            self.assertEqual(waiting['status'], 'queued')
            amended = await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=waiting['lease_id'], cpus=2, mem_gb=16), self.request)
            self.assertEqual((amended['status'], amended['queue_position']), ('granting', 0))
            self.assertEqual(amended['slot_ids'], ['1,9'])
            async with self.pool.acquire() as conn:
                action = await conn.fetchrow("SELECT payload FROM compute_lease_actions WHERE lease_id=$1 AND kind='grant'", waiting['lease_id'])
            self.assertEqual((action['payload']['slots'], action['payload']['mem_gb']), (1, 16))

    async def test_amend_refuses_granting_active_releasing_and_terminal_rows_with_their_status(self):
        owner = self.body('amender')
        lease = await api.request_lease(owner, self.request)
        for state in ('granting', 'active', 'releasing', 'released', 'failed'):
            async with self.pool.acquire() as conn:
                await conn.execute('UPDATE compute_leases SET status=$2 WHERE id=$1', lease['lease_id'], state)
            with self.subTest(state=state), self.assertRaises(api.HTTPException) as exc:
                await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=lease['lease_id'], duration_seconds=600), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertIn(state, exc.exception.detail)
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT duration_seconds,amendments FROM compute_leases WHERE id=$1', lease['lease_id'])
        self.assertEqual((row['duration_seconds'], row['amendments']), (300, []))

    async def test_amend_is_owner_only_even_for_queue_operators(self):
        await api.request_lease(self.body('busy'), self.request)
        owner, foreign = self.body('amender'), self.body('operator')
        waiting = await api.request_lease(owner, self.request)
        config = json.loads((self.root / 'pool.json').read_text())
        with self.override_config(config['boxes'], queue_cancel_pids=[foreign.actor.pid]):
            with self.assertRaises(api.HTTPException) as exc:
                await api.amend(api.LeaseAmend(actor=foreign.actor, lease_id=waiting['lease_id'], duration_seconds=600), self.request)
        self.assertEqual((exc.exception.status_code, exc.exception.detail), (404, 'lease not found'))
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT duration_seconds FROM compute_leases WHERE id=$1', waiting['lease_id']), 300)

    async def test_amend_follows_a_replaced_id_to_the_queued_owner_row(self):
        owner = self.body('amender')
        lease = await api.request_lease(owner, self.request)
        release = await self._refuse_for_disk(lease['lease_id'])
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True, 'already_absent': True}), self.request)
        async with self.pool.acquire() as conn:
            old = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
        amended = await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=lease['lease_id'], duration_seconds=600), self.request)
        self.assertEqual((amended['lease_id'], amended['status']), (old['replaced_by'], 'queued'))
        self.assertEqual(amended['created_at'], old['created_at'])
        self.assertNotIn('amendments', amended)
        self.assertEqual((amended['duration_seconds'], amended['amendments_count'],
                          amended['last_amendment']['old'], amended['last_amendment']['new']), (600, 1, 300, 600))
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT duration_seconds FROM compute_leases WHERE id=$1', lease['lease_id']), 300)
            foreign = self.body('stranger')
            await conn.execute('UPDATE compute_leases SET owner=$2 WHERE id=$1', old['replaced_by'], foreign.actor.pid)
        with self.assertRaises(api.HTTPException) as exc:
            await api.amend(api.LeaseAmend(actor=owner.actor, lease_id=lease['lease_id'], mem_gb=8), self.request)
        self.assertEqual((exc.exception.status_code, exc.exception.detail), (404, 'lease replacement not found'))

    async def test_status_flags_a_box_constrained_request_whose_boxes_are_disabled(self):
        """Swarm-Coord note 3: no_fit honours the request's boxes."""
        one = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        two = {'name': 'two', 'ssh_target': 'two', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([one, two]):
            await self.enable_test_boxes([one, two])
            body = self.body('waiter').model_copy(update={'boxes': ['two']})
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='two'")
            waiting = await api.request_lease(body, self.request)
            self.assertEqual(waiting['status'], 'queued')
            mine = (await api.status(api.StatusRequest(actor=body.actor), self.request))['leases']
            self.assertEqual([l.get('waiting') for l in mine if l['id'] == waiting['lease_id']],
                             ['no enabled box fits'])

    async def test_an_operator_release_of_a_granting_lease_is_requested_not_forced(self):
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op']):
            await self.enable_test_boxes([box])
            held = await api.request_lease(self.body('stuck'), self.request)
            self.assertEqual(held['status'], 'granting')
            result = await api.release(api.LeaseChange(actor=self.body('op').actor, lease_id=held['lease_id'],
                                                       reason='holder gone before the grant landed'), self.request)
            self.assertEqual(result['status'], 'release_requested')
            async with self.pool.acquire() as conn:
                self.assertTrue(await conn.fetchval('SELECT release_requested FROM compute_leases WHERE id=$1',
                                                    held['lease_id']))

    async def test_a_box_constrained_request_waits_for_its_box_and_skips_free_others(self):
        """Phase 2 #16: the IBKR Gateway trusts only d7, so a smoke must never be placed elsewhere."""
        one = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        two = {'name': 'two', 'ssh_target': 'two', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([one, two]):
            await self.enable_test_boxes([one, two])
            first = await api.request_lease(self.body('blocker').model_copy(update={'boxes': ['two']}), self.request)
            self.assertEqual(first['status'], 'granting')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', first['lease_id']),
                                 'two')
            smoke = await api.request_lease(self.body('smoke').model_copy(update={'boxes': ['two']}), self.request)
            self.assertEqual(smoke['status'], 'queued')            # box one is free, but not named
            summary = (await api.status(api.StatusRequest(actor=self.body('smoke').actor), self.request))['queue_summary']
            waits = {str(h['lease_id']): h['waiting_for'] for h in summary['head']}
            self.assertIn('(boxes: two)', waits[str(smoke['lease_id'])])
            other = await api.request_lease(self.body('other'), self.request)
            self.assertEqual(other['status'], 'granting')          # the free box still serves others
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET status='released', released_at=now() WHERE id=$1",
                                   first['lease_id'])
            await self._reschedule()
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT status,box FROM compute_leases WHERE id=$1', smoke['lease_id'])
                self.assertEqual((row['status'], row['box']), ('granting', 'two'))

    async def test_box_constraint_validation(self):
        one = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        two = {'name': 'two', 'ssh_target': 'two', 'enabled': True, 'slots': ['1,9', '2,10']}
        with self.override_config([one, two]):          # 'two' admits cpus=4; the named 'one' never can
            await self.enable_test_boxes([one, two])
            cases = [({'boxes': ['nope']}, 422, 'unknown box(es): nope'),
                     ({'boxes': ['one'], 'iteration': True}, 422,
                      'boxes cannot be combined with iteration (an iteration lease follows its workspace)'),
                     ({'boxes': ['one'], 'cpus': 4}, 409, 'none of the named boxes can ever fit this request')]
            for update, code, detail in cases:
                with self.subTest(update=update), self.assertRaises(api.HTTPException) as exc:
                    await api.request_lease(self.body('x').model_copy(update=update), self.request)
                self.assertEqual((exc.exception.status_code, exc.exception.detail), (code, detail))

    async def test_queue_cancel_pids_must_be_agent_ids(self):
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        for bad in ('agent:d:op', ['owner'], ['agent:d:x'] * 11):
            with self.subTest(bad=bad), self.override_config([box], queue_cancel_pids=bad):
                with self.assertRaises(api.HTTPException) as exc:
                    api.settings()
                self.assertIn('queue_cancel_pids', exc.exception.detail)

    async def _pinned_waiter(self, *, pin_strict):
        """owner's iteration workspace lives on `warm`; `warm` is then full and `cold` free."""
        warm = {'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8']}
        cold = {'name': 'cold', 'ssh_target': 'cold', 'enabled': True, 'slots': ['1,9']}
        await self.enable_test_boxes([warm, cold])
        owner = self.body('owner')
        owner.actor.name = 'Aff-Owner'
        owner.iteration = True
        first = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        self.assertEqual(grant['payload']['box'], 'warm')
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(first['lease_id']), 'configured': True,
            'workdir': '/home/cmlease/owners/Aff-Owner'}), self.request)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=first['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(first['lease_id']), 'released': True}), self.request)
        blocker = await api.request_lease(self.body('blocker'), self.request)
        self.assertEqual(blocker['status'], 'granting')
        owner.pin_strict = pin_strict
        waiting = await api.request_lease(owner, self.request)
        self.assertEqual(waiting['status'], 'queued')
        summary = (await api.status(api.StatusRequest(actor=owner.actor), self.request))['queue_summary']
        self.assertIn('(pinned to warm)', summary['head'][0]['waiting_for'])
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET created_at=now()-interval '700 seconds' WHERE id=$1",
                               waiting['lease_id'])
            async with conn.transaction():
                await api._lock(conn)
                p, boxes = api.settings()
                await api._schedule(conn, p, boxes)
        return owner, waiting

    async def test_a_burst_in_one_pass_spreads_across_boxes(self):
        """#118 (CM 6460ba36): E143's eight grants queued six deep on d6 while d9/d10 were idle."""
        spread = [{'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8', '1,9', '2,10']},
                  {'name': 'two', 'ssh_target': 'two', 'enabled': True, 'slots': ['3,11', '4,12', '5,13']},
                  {'name': 'three', 'ssh_target': 'three', 'enabled': True, 'slots': ['6,14', '7,15', '8,16']}]
        with self.override_config(spread):
            await self.enable_test_boxes(spread)
            from datetime import UTC, datetime
            later = int((datetime.now(UTC) + timedelta(hours=1)).timestamp())
            leases = []
            for uid in ('b1', 'b2', 'b3'):
                # Queued behind a future start, so one later pass decides all three.
                leases.append(await api.request_lease(
                    self.body(uid).model_copy(update={'start_after': later}), self.request))
            self.assertEqual([lease['status'] for lease in leases], ['queued'] * 3)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET start_after=now()-interval '1 second' WHERE id = ANY($1::uuid[])",
                                   [lease['lease_id'] for lease in leases])
                async with conn.transaction():
                    await api._lock(conn)
                    p, boxes = api.settings()
                    await api._schedule(conn, p, boxes)
                placed = await conn.fetch('SELECT box FROM compute_leases WHERE id = ANY($1::uuid[])',
                                          [lease['lease_id'] for lease in leases])
        # First fit would have put all three on 'one'.
        self.assertEqual(sorted(row['box'] for row in placed), ['one', 'three', 'two'])

    async def test_a_box_with_a_pending_action_loses_the_tie(self):
        """#118: a grant already queued on the first box sends the next request to an idle box."""
        pair = [{'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8', '1,9']},
                {'name': 'two', 'ssh_target': 'two', 'enabled': True, 'slots': ['2,10', '3,11']}]
        with self.override_config(pair):
            await self.enable_test_boxes(pair)
            first = await api.request_lease(self.body('p1'), self.request)
            second = await api.request_lease(self.body('p2'), self.request)
            async with self.pool.acquire() as conn:
                boxes = {str(row['id']): row['box'] for row in await conn.fetch(
                    'SELECT id, box FROM compute_leases WHERE id = ANY($1::uuid[])',
                    [first['lease_id'], second['lease_id']])}
        self.assertEqual(boxes[str(first['lease_id'])], 'one')
        self.assertEqual(boxes[str(second['lease_id'])], 'two')

    async def _grant_and_finish(self, lease_id, workdir='/home/cmlease/lease/x'):
        action = (await api.executor_poll(self.request))['action']
        self.assertEqual(action['kind'], 'grant')
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease_id), 'configured': True, 'workdir': workdir}), self.request)
        return action

    async def _release_and_finish(self, body, lease_id):
        await api.release(api.LeaseChange(actor=body.actor, lease_id=lease_id), self.request)
        action = (await api.executor_poll(self.request))['action']
        self.assertEqual(action['kind'], 'release')
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease_id), 'released': True}), self.request)

    async def test_an_affinity_fallback_still_takes_the_busier_warm_box_first(self):
        """#118 review (Swarm-Coord 3aa11b44): past the wait a soft pin tries the warm box first;
        a pending action there must not send it to a cold box with a fresh workspace."""
        cold = {'name': 'cold', 'ssh_target': 'cold', 'enabled': True, 'slots': ['1,9']}
        warm = {'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8', '2,10']}
        with self.override_config([cold, warm], affinity_wait_max_seconds=600):
            await self.enable_test_boxes([cold, warm])
            cblk_body = self.body('cblk')
            cblk = await api.request_lease(cblk_body, self.request)
            await self._grant_and_finish(cblk['lease_id'])  # fills cold
            owner = self.body('owner')
            owner.actor.name = 'Aff-Owner'
            owner.iteration = True
            first = await api.request_lease(owner, self.request)
            grant = await self._grant_and_finish(first['lease_id'], '/home/cmlease/owners/Aff-Owner')
            self.assertEqual(grant['payload']['box'], 'warm')
            await self._release_and_finish(owner, first['lease_id'])
            wblk_body = self.body('wblk').model_copy(update={'cpus': 4, 'mem_gb': 32})
            wblk = await api.request_lease(wblk_body, self.request)
            await self._grant_and_finish(wblk['lease_id'])  # fills warm
            waiting = await api.request_lease(owner, self.request)
            self.assertEqual(waiting['status'], 'queued')
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET created_at=now()-interval '700 seconds' WHERE id=$1",
                                   waiting['lease_id'])
                # Free both boxes in one step (no scheduling pass in between), and leave warm
                # with an unfinished node action while cold has none. Both now fit the owner.
                await conn.execute("UPDATE compute_leases SET status='released', released_at=now() WHERE id = ANY($1::uuid[])",
                                   [wblk['lease_id'], cblk['lease_id']])
                await conn.execute("""INSERT INTO compute_lease_actions (id, lease_id, kind, payload, status)
                    VALUES (gen_random_uuid(), $1, 'extend', '{}'::jsonb, 'pending')""", wblk['lease_id'])
                async with conn.transaction():
                    await api._lock(conn)
                    p, boxes = api.settings()
                    await api._schedule(conn, p, boxes)
                row = await conn.fetchrow('SELECT status, box, affinity_fallback FROM compute_leases WHERE id=$1',
                                          waiting['lease_id'])
        self.assertEqual((row['status'], row['box'], row['affinity_fallback']), ('granting', 'warm', None))

    async def test_a_pinned_request_falls_back_to_any_box_after_the_affinity_wait(self):
        """EP-LEASE-AFFINITY-WAIT-600-1208: 12-08 two requests waited 20+ min pinned to a full d7."""
        with self.override_config([{'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8']},
                                   {'name': 'cold', 'ssh_target': 'cold', 'enabled': True, 'slots': ['1,9']}],
                                  affinity_wait_max_seconds=600):
            owner, waiting = await self._pinned_waiter(pin_strict=False)
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT status,box,affinity_fallback,previous_iteration_box,'
                                          'previous_iteration_workdir FROM compute_leases WHERE id=$1',
                                          waiting['lease_id'])
            self.assertEqual((row['status'], row['box']), ('granting', 'cold'))
            fallback = row['affinity_fallback']
            fallback = json.loads(fallback) if isinstance(fallback, str) else fallback
            self.assertEqual((fallback['from_box'], fallback['to_box']), ('warm', 'cold'))
            self.assertGreaterEqual(fallback['waited_s'], 700)
            self.assertEqual((row['previous_iteration_box'], row['previous_iteration_workdir']),
                             ('warm', '/home/cmlease/owners/Aff-Owner'))
            summary = (await api.status(api.StatusRequest(actor=owner.actor), self.request))['queue_summary']
            self.assertEqual((summary['affinity_fallbacks_24h'], summary['affinity_wait_max_seconds']), (1, 600))

    async def test_pin_strict_keeps_waiting_for_the_warm_box(self):
        with self.override_config([{'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8']},
                                   {'name': 'cold', 'ssh_target': 'cold', 'enabled': True, 'slots': ['1,9']}],
                                  affinity_wait_max_seconds=600):
            owner, waiting = await self._pinned_waiter(pin_strict=True)
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT status,affinity_fallback FROM compute_leases WHERE id=$1',
                                          waiting['lease_id'])
            self.assertEqual((row['status'], row['affinity_fallback']), ('queued', None))
            summary = (await api.status(api.StatusRequest(actor=owner.actor), self.request))['queue_summary']
            self.assertIn('(pinned to warm)', summary['head'][0]['waiting_for'])

    async def _warm_box_disabled(self, *, pin_strict):
        """owner's iteration workspace lives on `warm`, which is then disabled; `cold` is free."""
        warm = {'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8']}
        cold = {'name': 'cold', 'ssh_target': 'cold', 'enabled': True, 'slots': ['1,9']}
        await self.enable_test_boxes([warm, cold])
        owner = self.body('owner')
        owner.actor.name = 'Aff-Owner'
        owner.iteration = True
        first = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        self.assertEqual(grant['payload']['box'], 'warm')
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(first['lease_id']), 'configured': True,
            'workdir': '/home/cmlease/owners/Aff-Owner'}), self.request)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=first['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(first['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='warm'")
        owner.pin_strict = pin_strict
        return owner, await api.request_lease(owner, self.request)

    async def test_a_pin_strict_request_to_a_disabled_box_says_so(self):
        """Phase 2 #41: RL-Speed-Cache 81ba3b18 (pin_strict) waited on stopped regen2b
        with only 'its iteration box regen2b cannot take it'. A temporarily disabled
        box is still waited for (see test_resumed_iteration_admission_uses_only_saved_affinity_box)."""
        with self.override_config([{'name': 'warm', 'ssh_target': 'warm', 'enabled': True, 'slots': ['0,8']},
                                   {'name': 'cold', 'ssh_target': 'cold', 'enabled': True, 'slots': ['1,9']}],
                                  affinity_wait_max_seconds=600):
            owner, request = await self._warm_box_disabled(pin_strict=True)
            self.assertEqual(request['status'], 'queued')
            summary = (await api.status(api.StatusRequest(actor=owner.actor), self.request))['queue_summary']
            self.assertIn('its pinned box warm is not enabled; it waits for that box '
                          '(refile with --fresh, or without pin_strict, to run elsewhere)',
                          summary['head'][0]['waiting_for'])

    async def test_pin_strict_needs_a_plain_iteration_request(self):
        for update in ({'pin_strict': True}, {'pin_strict': True, 'iteration': True, 'fresh': True}):
            with self.subTest(update=update), self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(self.body('strict').model_copy(update=update), self.request)
            self.assertEqual(exc.exception.status_code, 422)

    async def _reschedule(self):
        async with self.pool.acquire() as conn, conn.transaction():
            await api._lock(conn)
            p, boxes = api.settings()
            await api._schedule(conn, p, boxes)

    async def test_start_after_holds_no_box_until_due(self):
        """Phase 2 #20 / EP-BIG-WINDOW-NO-HOL-1209: a full-box request with a future
        start does not hold the box; smaller work is placed until it is due."""
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8', '1,9']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            holder = await api.request_lease(self.body('holder'), self.request)
            self.assertEqual(holder['status'], 'granting')
            start = int(api.datetime.now(api.timezone.utc).timestamp()) + 3600
            big = await api.request_lease(self.body('big').model_copy(update={'cpus': 4, 'start_after': start}),
                                          self.request)
            self.assertEqual(big['status'], 'queued')
            self.assertEqual((int(big['eta'].timestamp()), big['eta_basis']), (start, 'start_after'))
            small = await api.request_lease(self.body('small'), self.request)
            self.assertEqual(small['status'], 'granting')  # the future head holds nothing
            summary = (await api.status(api.StatusRequest(actor=self.body('big').actor), self.request))['queue_summary']
            waits = {str(h['lease_id']): h['waiting_for'] for h in summary['head']}
            self.assertTrue(waits[str(big['lease_id'])].startswith('scheduled to start at '))
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET start_after=now()-interval '1 second' WHERE id=$1",
                                   big['lease_id'])
                await conn.execute("UPDATE compute_leases SET status='released', released_at=now() WHERE id = ANY($1)",
                                   [holder['lease_id'], small['lease_id']])
            await self._reschedule()
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', big['lease_id']),
                                 'granting')

    async def test_without_start_after_the_same_head_holds_the_box(self):
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8', '1,9']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            self.assertEqual((await api.request_lease(self.body('holder'), self.request))['status'], 'granting')
            big = await api.request_lease(self.body('big').model_copy(update={'cpus': 4}), self.request)
            small = await api.request_lease(self.body('small'), self.request)
            self.assertEqual((big['status'], small['status']), ('queued', 'queued'))

    async def test_a_future_request_does_not_block_extension_but_a_due_one_does(self):
        box = {'name': 'box', 'ssh_target': 'box', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            busy_body = self.body('busy')
            busy = await api.request_lease(busy_body, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(busy['lease_id']), 'configured': True, 'workdir': '/work/box'}), self.request)
            start = int(api.datetime.now(api.timezone.utc).timestamp()) + 3600
            later = await api.request_lease(self.body('later').model_copy(update={'start_after': start}), self.request)
            self.assertEqual(later['status'], 'queued')
            result = await api.extend(api.LeaseChange(actor=busy_body.actor, lease_id=busy['lease_id'], duration=60),
                                      self.request)
            self.assertEqual(result['lease_id'], busy['lease_id'])
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET start_after=now()-interval '1 second' WHERE id=$1",
                                   later['lease_id'])
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(api.LeaseChange(actor=busy_body.actor, lease_id=busy['lease_id'], duration=60),
                                 self.request)
            self.assertEqual(exc.exception.detail, 'other sessions are waiting')

    async def test_start_after_bounds(self):
        box = {'name': 'one', 'ssh_target': 'one', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box]):
            await self.enable_test_boxes([box])
            now = int(api.datetime.now(api.timezone.utc).timestamp())
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(self.body('far').model_copy(update={'start_after': now + 8 * 86400}),
                                        self.request)
            self.assertEqual((exc.exception.status_code, exc.exception.detail),
                             (422, 'start_after must be within 7 days'))
            past = await api.request_lease(self.body('past').model_copy(update={'start_after': now - 60}),
                                           self.request)
            self.assertEqual(past['status'], 'granting')  # already due: an ordinary request
            async with self.pool.acquire() as conn:
                self.assertIsNone(await conn.fetchval('SELECT start_after FROM compute_leases WHERE id=$1',
                                                      past['lease_id']))

    async def test_reserved_slots_must_be_the_box_own_slots(self):
        boxes = [{'name': 'bad', 'ssh_target': 'bad', 'enabled': True, 'slots': ['0,8'], 'reserved_slots': ['1,9']}]
        with self.override_config(boxes):
            _, configured = api.settings()
            self.assertFalse(configured[0].configured_enabled)
            self.assertIn('reserved_slots', configured[0].config_error)

    async def test_a_bad_box_entry_disables_only_that_box(self):
        """12-07 22:35Z: caps left above a trimmed slot list made the whole pool invalid
        and every compute call failed for two minutes. Now only that box stops placing;
        a lease already on it keeps its slots and drains, and status names the error."""
        good = {'name': 'good', 'ssh_target': 'good', 'enabled': True, 'slots': ['0,8', '1,9']}
        trimmed = {'name': 'trim', 'ssh_target': 'trim', 'enabled': True, 'slots': ['2,10']}
        with self.override_config([dict(trimmed), good]):
            await self.enable_test_boxes([trimmed, good])
            first = await api.request_lease(self.body('on-trim'), self.request)
            self.assertEqual(first['status'], 'granting')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['payload']['box'], 'trim')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(first['lease_id']), 'configured': True, 'workdir': '/work/trim'}), self.request)
        broken = dict(trimmed, policy_overrides={'max_slots_per_lease': 2})
        with self.override_config([broken, good]):
            status = await api.status(api.StatusRequest(actor=self.body('on-trim').actor), self.request)
            pool = {b['box']: b for b in status['pool']}
            self.assertFalse(pool['trim']['enabled'])
            self.assertIn('policy_overrides.max_slots_per_lease must be <= 1', pool['trim']['config_error'])
            self.assertEqual((pool['trim']['occupied_slots'], pool['trim']['quarantined']), (1, False))
            self.assertTrue(pool['good']['enabled'])
            self.assertNotIn('config_error', pool['good'])
            self.assertEqual([lease['status'] for lease in status['leases']], ['active'])
            second = await api.request_lease(self.body('elsewhere'), self.request)
            self.assertEqual(second['status'], 'granting')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['payload']['box'], 'good')

    async def test_duplicate_box_names_and_bad_global_policy_still_fail_the_whole_pool(self):
        box = {'name': 'twin', 'ssh_target': 'twin', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box, dict(box, ssh_target='other')]):
            with self.assertRaises(api.HTTPException) as exc:
                api.settings()
            self.assertIn('unique', exc.exception.detail)
        with self.override_config([box], cpus_per_slot=0):
            with self.assertRaises(api.HTTPException) as exc:
                api.settings()
            self.assertIn('cpus_per_slot', exc.exception.detail)

    async def test_whole_box_request_admitted_placed_and_extended_only_via_overrides(self):
        slots = [f'{i},{i+44}' for i in range(44)]
        boxes = [{'name': 'normal', 'ssh_target': 'normal', 'enabled': True, 'slots': slots},
                 {'name': 'whole', 'ssh_target': 'whole', 'enabled': True, 'slots': slots, 'policy_overrides': {
                     'max_slots_per_lease': 44, 'max_slots_per_session': 44,
                     'max_slots_per_team': 44, 'long_max_seconds': 18000}}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            body = self.body('whole-box')
            body.cpus, body.mem_gb, body.duration, body.lease_class = 88, 704, 18000, 'long'
            lease = await api.request_lease(body, self.request)
            self.assertEqual(lease['status'], 'granting')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual((action['payload']['box'], action['payload']['slots']), ('whole', 44))
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/whole'}), self.request)
            result = await api.extend(api.LeaseChange(actor=body.actor, lease_id=lease['lease_id'], duration=18000), self.request)
            self.assertEqual(result['status'], 'extending')
            normal = self.body('normal-box')
            normal.lease_class = 'long'
            normal_lease = await api.request_lease(normal, self.request)
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['kind'], 'extend')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(lease['lease_id']), 'expires': action['payload']['expires_epoch']}), self.request)
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['payload']['box'], 'normal')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(normal_lease['lease_id']), 'configured': True, 'workdir': '/work/normal'}), self.request)
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(api.LeaseChange(actor=normal.actor, lease_id=normal_lease['lease_id'], duration=18000), self.request)
            self.assertEqual(exc.exception.detail, 'extension exceeds class duration limit')

    async def test_request_cannot_combine_caps_from_different_boxes_or_use_disabled_override(self):
        slots = [f'{i},{i+44}' for i in range(44)]
        boxes = [{'name': 'size', 'ssh_target': 'size', 'enabled': True, 'slots': slots, 'policy_overrides': {
                     'max_slots_per_lease': 44, 'max_slots_per_session': 44}},
                 {'name': 'duration', 'ssh_target': 'duration', 'enabled': True, 'slots': slots,
                  'policy_overrides': {'long_max_seconds': 18000}}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            body = self.body('whole-box')
            body.cpus, body.mem_gb, body.duration, body.lease_class = 88, 704, 18000, 'long'
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(body, self.request)
            self.assertEqual(exc.exception.detail, 'request exceeds the configured per-session limit')
            boxes[0]['policy_overrides']['long_max_seconds'] = 18000
            boxes[0]['enabled'] = False
        with self.override_config(boxes):
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(body, self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertEqual(exc.exception.detail, 'no enabled box fits this request')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases'), 0)

    async def test_overridden_session_limit_counts_other_box_reservations(self):
        slots = ['0,8', '1,9', '2,10']
        boxes = [{'name': 'normal', 'ssh_target': 'normal', 'enabled': True, 'slots': slots},
                 {'name': 'raised', 'ssh_target': 'raised', 'enabled': True, 'slots': slots,
                  'policy_overrides': {'max_slots_per_session': 3}}]
        with self.override_config(boxes, max_slots_per_session=1):
            await self.enable_test_boxes(boxes)
            body = self.body('same-owner')
            first = await api.request_lease(body, self.request)
            body.cpus, body.mem_gb = 4, 32
            second = await api.request_lease(body, self.request)
            body.cpus, body.mem_gb = 2, 16
            third = await api.request_lease(body, self.request)
            self.assertEqual((first['status'], second['status'], third['status']), ('granting', 'granting', 'queued'))
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', first['lease_id']), 'normal')
                self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', second['lease_id']), 'raised')

    async def test_override_only_waiter_holds_only_eligible_box_and_does_not_block_other_extension(self):
        slots = ['0,8', '1,9']
        boxes = [{'name': 'normal', 'ssh_target': 'normal', 'enabled': True, 'slots': slots},
                 {'name': 'raised', 'ssh_target': 'raised', 'enabled': True, 'slots': slots,
                  'policy_overrides': {'max_slots_per_lease': 2, 'long_max_seconds': 18000}}]
        with self.override_config(boxes, max_slots_per_lease=1):
            await self.enable_test_boxes(boxes)
            busy = self.body('busy')
            busy.duration, busy.lease_class = 18000, 'long'
            await api.request_lease(busy, self.request)
            waiting = self.body('waiting')
            waiting.cpus, waiting.mem_gb, waiting.duration, waiting.lease_class = 4, 32, 18000, 'long'
            queued = await api.request_lease(waiting, self.request)
            self.assertEqual(queued['status'], 'queued')
            status = await api.status(api.StatusRequest(actor=waiting.actor), self.request)
            self.assertNotIn('waiting', status['queue'][0])
            self.assertNotIn('missing_justification', status['queue'][0])
            inventory = await api.executor_pre_enable(self.request)
            self.assertFalse(inventory['queued'][0]['missing_justification'])
            normal = self.body('normal')
            granted = await api.request_lease(normal, self.request)
            self.assertEqual(granted['status'], 'granting')
            for _ in range(2):
                action = (await api.executor_poll(self.request))['action']
                await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                    'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/test'}), self.request)
            extended = await api.extend(api.LeaseChange(actor=normal.actor, lease_id=granted['lease_id'], duration=60), self.request)
            self.assertEqual(extended['status'], 'extending')

    async def test_overridden_team_cap_counts_all_boxes_and_preserves_deferred_team_order(self):
        import uuid
        slots = ['0,8', '1,9', '2,10']
        boxes = [{'name': 'normal', 'ssh_target': 'normal', 'enabled': True, 'slots': slots},
                 {'name': 'raised', 'ssh_target': 'raised', 'enabled': True, 'slots': slots,
                  'policy_overrides': {'max_slots_per_team': 3}}]
        with self.override_config(boxes, max_slots_per_team=1):
            await self.enable_test_boxes(boxes)
            p, configured = api.settings()
            async with self.pool.acquire() as conn, conn.transaction():
                for box in boxes:
                    await conn.execute("""INSERT INTO compute_leases
                        (id,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids)
                        VALUES ($1,$2,'a','busy','normal','burst',2,16,300,'active',$3,$4)""",
                        uuid.uuid4(), f"agent:d:{box['name']}", box['name'], slots[:1])
                head = await self._queue_for_team(conn, 'a', 2, 1)
                later = await self._queue_for_team(conn, 'a', 1, 2)
                other = await self._queue_for_team(conn, 'b', 3, 3)
                await api._schedule(conn, p, configured)
                for ident in (head, later, other):
                    self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', ident), 'queued')
                await conn.execute("UPDATE compute_leases SET status='failed' WHERE id=$1", head)
                await api._schedule(conn, p, configured)
                row = await conn.fetchrow('SELECT status,box FROM compute_leases WHERE id=$1', later)
                self.assertEqual((row['status'], row['box']), ('granting', 'raised'))

    async def test_memory_override_controls_admission_placement_and_reservation_validation(self):
        slots = [f'{i},{i+8}' for i in range(8)]
        boxes = [{'name': 'jd-cpu', 'ssh_target': 'jd-cpu', 'enabled': True, 'slots': slots,
                  'policy_overrides': {'mem_gb_per_slot': 7}}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            body = self.body('jd-cpu')
            body.cpus, body.mem_gb = 16, 64
            body.justification = 'whole-box validation'
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(body, self.request)
            self.assertEqual(exc.exception.status_code, 422)
            body.mem_gb = 48
            lease = await api.request_lease(body, self.request)
            self.assertEqual(lease['status'], 'granting')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual((action['payload']['box'], action['payload']['slots']), ('jd-cpu', 8))
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/jd-cpu'}), self.request)
            status = await api.status(api.StatusRequest(actor=body.actor), self.request)
            target = next(box for box in status['pool'] if box['box'] == 'jd-cpu')
            self.assertFalse(target['quarantined'])
        boxes = [{'name': 'memory', 'ssh_target': 'memory', 'enabled': True, 'slots': slots[:2],
                  'policy_overrides': {'mem_gb_per_slot': 32}}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            body = self.body('memory')
            body.mem_gb = 48  # three global slots, but only two on this box
            lease = await api.request_lease(body, self.request)
            self.assertEqual(lease['status'], 'granting')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual((action['payload']['box'], action['payload']['slots']), ('memory', 2))
            status = await api.status(api.StatusRequest(actor=body.actor), self.request)
            target = next(box for box in status['pool'] if box['box'] == 'memory')
            self.assertEqual(target['occupied_slots'], 2)
            self.assertFalse(target['quarantined'])

    async def test_active_reservations_survive_adding_memory_override_without_recounting(self):
        slots = [f'{i},{i+8}' for i in range(8)]
        boxes = [{'name': 'box', 'ssh_target': 'box', 'enabled': True, 'slots': slots}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            body = self.body('same-owner')
            body.mem_gb = 48
            first = await api.request_lease(body, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(first['lease_id']), 'configured': True, 'workdir': '/work/box'}), self.request)
            path = self.root / 'pool.json'
            cfg = json.loads(path.read_text())
            cfg['boxes'][0]['policy_overrides'] = {'mem_gb_per_slot': 7}
            path.write_text(json.dumps(cfg))
            status = await api.status(api.StatusRequest(actor=body.actor), self.request)
            self.assertEqual(status['pool'][0]['occupied_slots'], 3)
            self.assertFalse(status['pool'][0]['quarantined'])
            self.assertEqual((await api.executor_pre_enable(self.request))['enabled_boxes'], ['box'])
            body.mem_gb = 28  # four new slots, plus the three already recorded
            second = await api.request_lease(body, self.request)
            body.mem_gb = 7
            third = await api.request_lease(body, self.request)
            fourth = await api.request_lease(body, self.request)
            self.assertEqual((second['status'], third['status'], fourth['status']), ('granting', 'granting', 'queued'))
            async with self.pool.acquire() as conn:
                rows = await conn.fetch("SELECT slot_ids FROM compute_leases WHERE status IN ('active','granting')")
                self.assertEqual(sorted(len(row['slot_ids']) for row in rows), [1, 3, 4])
                self.assertEqual(await conn.fetchval('SELECT slot_ids FROM compute_leases WHERE id=$1', first['lease_id']), slots[:3])
                reserved = [slot for row in rows for slot in row['slot_ids']]
                self.assertEqual(len(reserved), len(set(reserved)))
                self.assertEqual(set(reserved), set(slots))
            status = await api.status(api.StatusRequest(actor=body.actor), self.request)
            self.assertEqual(status['pool'][0]['occupied_slots'], 8)
            self.assertFalse(status['pool'][0]['quarantined'])

    async def test_resumed_iteration_admission_uses_only_saved_affinity_box(self):
        slots = [f'{i},{i+8}' for i in range(8)]
        boxes = [{'name': 'pinned', 'ssh_target': 'pinned', 'enabled': False, 'slots': slots,
                  'policy_overrides': {'mem_gb_per_slot': 7}},
                 {'name': 'raised', 'ssh_target': 'raised', 'enabled': True, 'slots': slots,
                  'policy_overrides': {'long_max_seconds': 18000, 'max_slots_per_lease': 8, 'mem_gb_per_slot': 32}}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            body = self.body('iteration-owner')
            body.iteration = True
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO compute_iteration_affinity(owner,slug,box) VALUES ($1,'saved','pinned')", body.actor.pid)
            for cpus, mem, duration, lease_class, justification, detail in [
                    (2, 7, 18000, 'long', '', 'exceeds the long class maximum'),
                    (16, 48, 300, 'burst', '', 'justification'),
                    (16, 64, 300, 'burst', 'whole-box test', 'per-session')]:
                with self.subTest(detail=detail):
                    body.cpus, body.mem_gb, body.duration = cpus, mem, duration
                    body.lease_class, body.justification = lease_class, justification
                    with self.assertRaises(api.HTTPException) as exc:
                        await api.request_lease(body, self.request)
                    self.assertEqual(exc.exception.status_code, 422)
                    self.assertIn(detail, exc.exception.detail)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases'), 0)
            # A valid resume can still wait for its temporarily disabled box.
            body.cpus, body.mem_gb, body.duration = 2, 7, 300
            waiting = await api.request_lease(body, self.request)
            self.assertEqual(waiting['status'], 'queued')
            await api.release(api.LeaseChange(actor=body.actor, lease_id=waiting['lease_id']), self.request)
            body.fresh, body.duration, body.lease_class = True, 18000, 'long'
            fresh = await api.request_lease(body, self.request)
            self.assertEqual(fresh['status'], 'granting')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', fresh['lease_id']), 'raised')

    async def test_no_override_queue_keeps_admission_duration_after_global_limit_changes(self):
        boxes = [{'name': 'box', 'ssh_target': 'box', 'enabled': True, 'slots': ['0,8']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            busy_body = self.body('busy')
            busy = await api.request_lease(busy_body, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(busy['lease_id']), 'configured': True, 'workdir': '/work/box'}), self.request)
            body = self.body('waiting')
            body.duration, body.lease_class = 7200, 'long'
            waiting = await api.request_lease(body, self.request)
            self.assertEqual(waiting['status'], 'queued')
            path = self.root / 'pool.json'
            cfg = json.loads(path.read_text())
            cfg['policy']['long_max_seconds'] = 3600
            path.write_text(json.dumps(cfg))
            status = await api.status(api.StatusRequest(actor=body.actor), self.request)
            self.assertNotIn('waiting', status['queue'][0])
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(api.LeaseChange(actor=busy_body.actor, lease_id=busy['lease_id'], duration=60), self.request)
            self.assertEqual(exc.exception.detail, 'other sessions are waiting')
            fresh = self.body('fresh')
            fresh.duration, fresh.lease_class = 7200, 'long'
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(fresh, self.request)
            self.assertEqual(exc.exception.detail, 'duration 7200s exceeds the long class maximum (3600s on any eligible box)')
            await api.release(api.LeaseChange(actor=busy_body.actor, lease_id=busy['lease_id']), self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(busy['lease_id']), 'released': True}), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', waiting['lease_id']), 'granting')

    async def test_ep_word_v221_lease_gets_one_short_extension_past_a_queue(self):
        boxes = [{'name': 'box', 'ssh_target': 'box', 'enabled': True, 'slots': ['0,8']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            leases = {}
            for uid, priority, purpose in (('gated', 'v221-gate', 'EP-X15-CPU-RESIGN-1208 row legs'),
                                           ('plain', 'v221-gate', 'v221 without a ruling word')):
                body = self.body(uid)
                body.priority, body.purpose, body.duration, body.lease_class = priority, purpose, 3600, 'long'
                leases[uid] = (body, await api.request_lease(body, self.request))
            gated_body, gated = leases['gated']
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(gated['lease_id']), 'configured': True, 'workdir': '/work/box'}), self.request)
            self.assertEqual(leases['plain'][1]['status'], 'queued')
            change = lambda seconds: api.LeaseChange(actor=gated_body.actor, lease_id=gated['lease_id'], duration=seconds)
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(change(1201), self.request)
            self.assertIn('at most 1200 s', exc.exception.detail)
            extended = await api.extend(change(900), self.request)
            self.assertTrue(extended['queue_exception'])
            async with self.pool.acquire() as conn:
                payload = await conn.fetchval("SELECT payload FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend'",
                                              gated['lease_id'])
                payload = json.loads(payload) if isinstance(payload, str) else payload
                self.assertTrue(payload['queue_exception'])
                await conn.execute("UPDATE compute_lease_actions SET status='done' WHERE lease_id=$1 AND kind='extend'",
                                   gated['lease_id'])
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(change(300), self.request)
            self.assertIn('one extension', exc.exception.detail)

    async def test_ep_word_exception_needs_v221_and_an_ep_word(self):
        boxes = [{'name': 'box', 'ssh_target': 'box', 'enabled': True, 'slots': ['0,8']}]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            busy_body = self.body('busy')
            busy_body.purpose = 'EP-X15-CPU-RESIGN-1208 but normal priority'
            busy = await api.request_lease(busy_body, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(busy['lease_id']), 'configured': True, 'workdir': '/work/box'}), self.request)
            waiting = await api.request_lease(self.body('waiting'), self.request)
            self.assertEqual(waiting['status'], 'queued')
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(api.LeaseChange(actor=busy_body.actor, lease_id=busy['lease_id'], duration=60), self.request)
            self.assertEqual(exc.exception.detail, 'other sessions are waiting')

    async def test_all_documented_priorities_and_classes_are_accepted(self):
        for priority in ('v221-gate', 'normal', 'low'):
            for lease_class in ('burst', 'long'):
                with self.subTest(priority=priority, lease_class=lease_class):
                    body = self.body(f'{priority}-{lease_class}')
                    body.priority, body.lease_class = priority, lease_class
                    body.purpose = 'EP ruling booking-test: validate accepted values'
                    lease = await api.request_lease(body, self.request)
                    self.assertIn(lease['status'], ('granting', 'queued'))
                    async with self.pool.acquire() as conn:
                        row = await conn.fetchrow('SELECT priority,class FROM compute_leases WHERE id=$1', lease['lease_id'])
                    self.assertEqual((row['priority'], row['class']), (priority, lease_class))

    async def test_every_new_grant_is_cpu_bound_even_when_caller_requests_loose(self):
        body = self.body('loose')
        self.assertFalse(body.pinned)
        lease = await api.request_lease(body, self.request)
        action = (await api.executor_poll(self.request))['action']
        self.assertEqual(action['payload']['pin'], '0,8')
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT cpuset,pinned FROM compute_leases WHERE id=$1', lease['lease_id'])
        self.assertTrue(row['pinned'])
        self.assertEqual(row['cpuset'], action['payload']['pin'])

    async def test_pending_and_reclaimed_legacy_grants_use_authoritative_reserved_cpuset(self):
        lease = await api.request_lease(self.body('legacy'), self.request)
        async with self.pool.acquire() as conn:
            action = await conn.fetchrow("SELECT id,payload FROM compute_lease_actions WHERE lease_id=$1 AND kind='grant'", lease['lease_id'])
            payload = api._json_object(action['payload'])
            payload['pin'] = None
            await conn.execute('UPDATE compute_lease_actions SET payload=$2::jsonb WHERE id=$1', action['id'], payload)
        first = (await api.executor_poll(self.request))['action']
        self.assertEqual(first['payload']['pin'], '0,8')
        async with self.pool.acquire() as conn:
            payload['pin'] = '99'
            await conn.execute("UPDATE compute_lease_actions SET payload=$2::jsonb,claimed_until=now()-interval '1 second' WHERE id=$1", action['id'], json.dumps(payload))
        retry = (await api.executor_poll(self.request))['action']
        self.assertEqual(retry['action_id'], first['action_id'])
        self.assertEqual(retry['payload']['pin'], '0,8')
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_lease_actions SET claimed_until=now()-interval '1 second' WHERE id=$1", action['id'])
            await conn.execute('UPDATE compute_leases SET cpuset=NULL WHERE id=$1', lease['lease_id'])
        with self.assertRaises(api.HTTPException) as exc:
            await api.executor_poll(self.request)
        self.assertEqual(exc.exception.status_code, 409)
        self.assertIn('cannot run unbound', exc.exception.detail)

    async def test_schedule_contains_all_holders_and_recent_with_no_activity_poll_events(self):
        first_body, second_body = self.body('one'), self.body('two')
        first_body.actor.name, second_body.actor.name = 'First-Holder', 'Second-Holder'
        first = await api.request_lease(first_body, self.request)
        second = await api.request_lease(second_body, self.request)
        async with self.pool.acquire() as conn:
            snapshot = await conn.fetchval('SELECT schedule FROM compute_schedule_outbox ORDER BY seq DESC LIMIT 1')
            rows = {r['holder']: r for r in snapshot['bookings']}
            self.assertEqual(set(rows), {'First-Holder', 'Second-Holder'})
            self.assertEqual(rows['First-Holder']['status'], 'granting')
            self.assertEqual(rows['Second-Holder']['status'], 'queued')
            self.assertEqual(rows['Second-Holder']['box'], '')
            self.assertEqual(rows['First-Holder']['mem_gb'], '16')
            self.assertEqual(rows['First-Holder']['holder_id'], first_body.actor.pid)
            before = await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox')
        await api.status(api.StatusRequest(actor=first_body.actor, lease_id=first['lease_id']), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox'), before)
        await api.release(api.LeaseChange(actor=second_body.actor, lease_id=second['lease_id']), self.request)
        async with self.pool.acquire() as conn:
            snapshot = await conn.fetchval('SELECT schedule FROM compute_schedule_outbox ORDER BY seq DESC LIMIT 1')
            recent = next(r for r in snapshot['bookings'] if r['id'] == str(second['lease_id']))
            self.assertEqual(recent['status'], 'released')
            self.assertIsNotNone(recent['ends_at'])
            self.assertIn('excludes legacy lq', snapshot['coverage'])

    async def release_with_checkout_result(self, detail):
        owner = self.body('checkout-owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/checkout'}), self.request)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True, **detail}), self.request)
        return owner, lease, release

    async def test_checkout_bytes_are_on_lease_status_and_release_history(self):
        owner, lease, release = await self.release_with_checkout_result({
            'checkout_cleanup_state': 'done', 'checkout_bytes_freed': 4096, 'checkout_logical_bytes': 8192})
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        row = next(r for r in status['leases'] if r['id'] == lease['lease_id'])
        self.assertEqual(row['status'], 'released')
        self.assertEqual((row['checkout_bytes_freed'], row['checkout_logical_bytes']), (4096, 8192))
        self.assertEqual(row['checkout_cleanup']['checkout_cleanup_state'], 'done')
        async with self.pool.acquire() as conn:
            history = await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', release['action_id'])
            self.assertEqual(history['checkout_bytes_freed'], 4096)
        self.assertIsNone((await api.executor_poll(self.request))['action'])

    async def test_delayed_checkout_action_does_not_hold_capacity_and_records_eventual_result(self):
        from datetime import datetime, timezone
        due = datetime.now(timezone.utc).timestamp() + 7200
        owner, lease, release = await self.release_with_checkout_result({
            'checkout_cleanup_state': 'pending', 'checkout_bytes_freed': 0, 'checkout_logical_bytes': 8192,
            'checkout_cleanup_after_epoch': due})
        self.assertIsNone((await api.executor_poll(self.request))['action'])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'released')
            await conn.execute("UPDATE compute_lease_actions SET not_before=now() WHERE kind='cleanup'")
        cleanup = (await api.executor_poll(self.request))['action']
        self.assertEqual(cleanup['kind'], 'cleanup')
        retry = await api.executor_complete(api.ActionReceipt(action_id=cleanup['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'transport_error': True, 'error': 'lost SSH'}), self.request)
        self.assertTrue(retry['retryable'])
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            await conn.execute("UPDATE compute_lease_actions SET not_before=now() WHERE kind='cleanup'")
        cleanup = (await api.executor_poll(self.request))['action']
        pending = {'lease_id': str(lease['lease_id']), 'checkout_cleanup_state': 'pending',
                   'checkout_bytes_freed': 1024, 'checkout_logical_bytes': 8192, 'checkout_cleanup_after_epoch': due}
        self.assertTrue((await api.executor_complete(api.ActionReceipt(action_id=cleanup['action_id'], result=pending), self.request))['cleanup_pending'])
        self.assertIsNone((await api.executor_poll(self.request))['action'])
        final = {**pending, 'checkout_cleanup_state': 'done', 'checkout_bytes_freed': 4096}
        await api.executor_complete(api.ActionReceipt(action_id=cleanup['action_id'], result=final), self.request)
        duplicate = await api.executor_complete(api.ActionReceipt(action_id=cleanup['action_id'], result=final), self.request)
        self.assertTrue(duplicate['already_done'])
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'released')
            self.assertEqual(row['checkout_bytes_freed'], 4096)
            self.assertEqual(await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', cleanup['action_id']), final)

    async def test_cleanup_cannot_target_active_lease_and_rejects_negative_accounting(self):
        owner = self.body('active-owner')
        lease = await api.request_lease(owner, self.request)
        async with self.pool.acquire() as conn:
            action_id = await api._action(conn, lease['lease_id'], 'cleanup', {'box': 'd6'})
        with self.assertRaises(api.HTTPException) as exc:
            await api.executor_complete(api.ActionReceipt(action_id=action_id, result={
                'lease_id': str(lease['lease_id']), 'checkout_cleanup_state': 'done', 'checkout_bytes_freed': 4096}), self.request)
        self.assertEqual(exc.exception.status_code, 409)
        async with self.pool.acquire() as conn:
            with self.assertRaises(api.HTTPException):
                await api._record_checkout_result(conn, lease['lease_id'], {'checkout_cleanup_state': 'done', 'checkout_bytes_freed': -1})

    async def test_schedule_outbox_is_atomic_notifies_only_after_commit_and_seed_is_idempotent(self):
        notifications = []
        event = asyncio.Event()
        listener = await asyncpg.connect(host=str(self.root), port=55483, database='postgres')
        await listener.add_listener('cm_compute_schedule', lambda *args: (notifications.append(args[-1]), event.set()))
        try:
            async with self.pool.acquire() as conn:
                before = await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox')
                transaction = conn.transaction()
                await transaction.start()
                await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='d6'")
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox'), before + 1)
                self.assertEqual(notifications, [])
                await transaction.rollback()
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox'), before)
                await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='d6'")
                await asyncio.wait_for(event.wait(), 2)
                self.assertEqual(len(notifications), 1)
                before = await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox')
                await conn.execute((ROOT / 'sql/046_compute_schedule_outbox.sql').read_text())
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_schedule_outbox'), before)
        finally:
            await listener.close()

    async def test_schedule_recent_bound_and_authority_extensions_releases(self):
        body = self.body('holder')
        lease = await api.request_lease(body, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/holder'}), self.request)
        await api.extend(api.LeaseChange(actor=body.actor, lease_id=lease['lease_id'], duration=60), self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'expires': action['payload']['expires_epoch']}), self.request)
        async with self.pool.acquire() as conn:
            latest = await conn.fetchval('SELECT schedule FROM compute_schedule_outbox ORDER BY seq DESC LIMIT 1')
            active = latest['bookings'][0]
            self.assertEqual(active['status'], 'active')
            self.assertIsNotNone(active['starts_at'])
            await conn.execute("""INSERT INTO compute_leases
                (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,released_at)
                SELECT gen_random_uuid(), 'old-' || n, 'old job','normal','burst',2,16,60,'released',
                    now() - n * interval '1 minute' FROM generate_series(1,55) n""")
            snapshot = await conn.fetchval('SELECT schedule FROM compute_schedule_outbox ORDER BY seq DESC LIMIT 1')
            self.assertEqual(len(snapshot['bookings']), 51)
            self.assertNotIn('old-55', {r['holder'] for r in snapshot['bookings']})
            events = await conn.fetch('SELECT event_id,event_time FROM compute_schedule_outbox ORDER BY seq')
            self.assertEqual(len({r['event_id'] for r in events}), len(events))
            times = [r['event_time'] for r in events]
            self.assertEqual(times, sorted(times))

    async def test_member_authorization_queries_current_main_incarnation(self):
        from api.resources import ResourceActor, actor_role
        candidate = ResourceActor(pid='agent:d:cm', daemon_id='d', session_uid='cm')
        async with self.pool.acquire() as conn:
            await conn.execute("INSERT INTO members(id,handle) VALUES ('mem-cm','compute-manager')")
            await conn.execute("INSERT INTO incarnations(member_id,pid,role) VALUES ('mem-cm',$1,'assistant')", candidate.pid)
        with patch.dict(os.environ, {'CM_RESOURCE_COMPUTE_MANAGER_SESSION': '', 'CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID': 'mem-cm'}):
            self.assertEqual(await actor_role(candidate, self.pool), 'agent')
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE incarnations SET role='main'")
            self.assertEqual(await actor_role(candidate, self.pool), 'compute-manager')
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE incarnations SET ended_at=now()")
            self.assertEqual(await actor_role(candidate, self.pool), 'agent')

    async def test_schedule_waiting_publisher_takes_over_without_another_change(self):
        from api import compute_schedule as schedule
        async with self.pool.acquire() as conn:
            await conn.execute('DELETE FROM compute_schedule_outbox WHERE seq <> (SELECT max(seq) FROM compute_schedule_outbox)')
        sending = asyncio.Event()
        calls = []
        async def send(*args, **kwargs):
            calls.append(kwargs['payload'])
            if len(calls) == 1:
                sending.set()
                await asyncio.Event().wait()  # Simulate the leader dying mid-send.
            return {'ok': True}
        async with self.pool.acquire() as first, self.pool.acquire() as second:
            with patch.object(schedule, 'portal_call', side_effect=send):
                leader = asyncio.create_task(schedule.deliver_pending(first))
                await asyncio.wait_for(sending.wait(), 2)
                follower = asyncio.create_task(schedule.deliver_pending(second))
                try:
                    await asyncio.sleep(0.02)
                    self.assertEqual(len(calls), 1)
                    leader.cancel()
                    with self.assertRaises(asyncio.CancelledError):
                        await leader
                    await asyncio.wait_for(follower, 2)
                    self.assertEqual(len(calls), 2)
                    self.assertEqual(calls[0], calls[1])
                    self.assertEqual(await second.fetchval('SELECT count(*) FROM compute_schedule_outbox WHERE delivered_at IS NULL'), 0)
                finally:
                    leader.cancel()
                    follower.cancel()
    async def test_concurrent_requests_reserve_once_and_release_before_next_grant(self):
        first, second = await asyncio.gather(api.request_lease(self.body('one'), self.request),
                                              api.request_lease(self.body('two'), self.request))
        self.assertEqual(sorted([first['status'], second['status']]), ['granting', 'queued'])
        action = (await api.executor_poll(self.request))['action']
        result = {'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result=result), self.request)
        owner = next(x for x in (self.body('one'), self.body('two'))
                     if str(x.actor.pid).endswith(str('one' if first['status'] == 'granting' else 'two')))
        active = first if first['status'] == 'granting' else second
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=active['lease_id']), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE status='queued'"), 1)
        action = (await api.executor_poll(self.request))['action']
        self.assertEqual(action['kind'], 'release')
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'],
            result={'lease_id': str(action['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE status='granting'"), 1)

    async def test_iteration_affinity_wait_and_fresh_escape(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        cfg['boxes'].append(dict(cfg['boxes'][0], name='d7', ssh_target='d7', slots=['1,9']))
        config.write_text(json.dumps(cfg))
        try:
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO compute_boxes (name,enabled,checked_at,evidence) VALUES ('d7',true,now(),'{}'::jsonb)")
            owner = self.body('owner')
            owner.actor.name = 'Lease-Svc'
            owner.iteration = True
            first = await api.request_lease(owner, self.request)
            grant = (await api.executor_poll(self.request))['action']
            self.assertEqual(grant['payload']['box'], 'd6')
            self.assertEqual(grant['payload']['iteration_slug'], 'Lease-Svc')
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(owner, self.request)
            self.assertEqual(exc.exception.status_code, 409)
            await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
                'lease_id': str(first['lease_id']), 'configured': True,
                'workdir': '/home/cmlease/owners/Lease-Svc'}), self.request)
            await api.release(api.LeaseChange(actor=owner.actor, lease_id=first['lease_id']), self.request)
            release = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(first['lease_id']), 'released': True}), self.request)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=false")
            waiting = await api.request_lease(owner, self.request)
            self.assertEqual(waiting['status'], 'queued')
            result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=waiting['lease_id']), self.request)
            row = next(x for x in result['leases'] if x['id'] == waiting['lease_id'])
            self.assertEqual((row['waiting_for_box'], row['waiting_reason']), ('d6', 'disabled'))
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=true WHERE name='d7'")
            other_owner = self.body('other')
            other = await api.request_lease(other_owner, self.request)
            other_action = (await api.executor_poll(self.request))['action']
            self.assertEqual(other_action['payload']['box'], 'd7')
            await api.executor_complete(api.ActionReceipt(action_id=other_action['action_id'], result={
                'lease_id': str(other['lease_id']), 'configured': True, 'workdir': '/work/other'}), self.request)
            await api.release(api.LeaseChange(actor=other_owner.actor, lease_id=other['lease_id']), self.request)
            other_release = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=other_release['action_id'], result={
                'lease_id': str(other['lease_id']), 'released': True}), self.request)
            await api.release(api.LeaseChange(actor=owner.actor, lease_id=waiting['lease_id']), self.request)
            owner.fresh = True
            fresh = await api.request_lease(owner, self.request)
            self.assertEqual(fresh['previous_iteration_box'], 'd6')
            self.assertEqual(fresh['previous_iteration_workdir'], '/home/cmlease/owners/Lease-Svc')
            self.assertTrue(fresh['iteration_slug'].startswith('Lease-Svc-'))
            self.assertEqual(fresh['iteration_workdir'], '/home/cmlease/owners/' + fresh['iteration_slug'])
            next_action = (await api.executor_poll(self.request))['action']
            self.assertEqual(next_action['payload']['box'], 'd7')
            self.assertEqual(next_action['payload']['iteration_slug'], fresh['iteration_slug'])
        finally:
            config.write_text(original)

    async def test_concurrent_iteration_requests_allow_only_one(self):
        owner = self.body('owner')
        owner.iteration = True
        results = await asyncio.gather(api.request_lease(owner, self.request),
                                       api.request_lease(owner, self.request), return_exceptions=True)
        accepted = [r for r in results if isinstance(r, dict)]
        denied = [r for r in results if isinstance(r, api.HTTPException)]
        self.assertEqual(len(accepted), 1)
        self.assertEqual(len(denied), 1)
        self.assertEqual(denied[0].status_code, 409)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE iteration"), 1)

    async def test_fresh_iteration_same_minute_uses_unique_suffix(self):
        owner = self.body('owner')
        owner.actor.name = 'Lease-Svc'
        owner.iteration = owner.fresh = True
        first = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(first['lease_id']), 'configured': True, 'workdir': first['iteration_workdir']}), self.request)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=first['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(first['lease_id']), 'released': True}), self.request)
        real_datetime = api.datetime
        fixed = real_datetime.strptime(first['iteration_slug'][-13:], '%Y%m%dT%H%M').replace(tzinfo=api.timezone.utc)
        class FixedDatetime(real_datetime):
            @classmethod
            def now(cls, tz=None):
                return fixed
        with patch.object(api, 'datetime', FixedDatetime):
            second = await api.request_lease(owner, self.request)
        self.assertRegex(second['iteration_slug'], r'^Lease-Svc-\d{8}T\d{4}-[0-9a-f]{4}$')
        self.assertEqual(second['previous_iteration_workdir'], first['iteration_workdir'])
        self.assertNotEqual(second['iteration_workdir'], first['iteration_workdir'])

    async def test_fresh_requires_iteration(self):
        owner = self.body('owner')
        owner.fresh = True
        with self.assertRaises(api.HTTPException) as exc:
            await api.request_lease(owner, self.request)
        self.assertEqual(exc.exception.status_code, 422)

    async def test_session_capped_waiter_does_not_block_other_grants_or_extensions(self):
        import uuid
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = [f'{i},{i+12}' for i in range(12)]
        cfg_path.write_text(json.dumps(cfg))
        try:
            async with self.pool.acquire() as conn:
                for i in range(8):
                    await conn.execute("""INSERT INTO compute_leases
                        (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids,granted_at,expires_at)
                        VALUES ($1,'agent:d:a','running','normal','burst',2,16,300,'active','d6',$2,now(),now()+interval '5 minutes')""",
                        uuid.uuid4(), [cfg['boxes'][0]['slots'][i]])
            a = await api.request_lease(self.body('a'), self.request)
            self.assertEqual(a['status'], 'queued')
            b_body = self.body('b')
            b = await api.request_lease(b_body, self.request)
            self.assertEqual(b['status'], 'granting')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['lease_id'], b['lease_id'])
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(b['lease_id']), 'configured': True, 'workdir': '/work/b'}), self.request)
            result = await api.extend(api.LeaseChange(actor=b_body.actor, lease_id=b['lease_id'], duration=60), self.request)
            self.assertEqual(result['status'], 'extending')
        finally:
            cfg_path.write_text(original)

    async def test_changed_box_config_skips_mismatched_reservation_without_freeing_capacity(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = ['0,8', '1,9']
        cfg_path.write_text(json.dumps(cfg))
        try:
            owner = self.body('owner')
            owner.cpus, owner.mem_gb = 4, 32
            granted = await api.request_lease(owner, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(granted['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
            cfg['boxes'][0]['slots'] = ['0,8']
            cfg_path.write_text(json.dumps(cfg))
            with self.assertLogs('cm.compute.scheduler', level='ERROR') as logs:
                waiting = await api.request_lease(self.body('waiting'), self.request)
                self.assertEqual(waiting['status'], 'queued')
                self.assertIsNone((await api.executor_poll(self.request))['action'])
            self.assertIn('skipping box d6', '\n'.join(logs.output))
            self.assertEqual(sum('skipping box d6' in line for line in logs.output), 1)
            status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
            self.assertEqual(status['pool'][0]['occupied_slots'], 2)
            self.assertTrue(status['pool'][0]['quarantined'])
            self.assertIn('does not match configured slots', status['pool'][0]['quarantine_reason'])
        finally:
            cfg_path.write_text(original)

    async def test_run_detail_reaches_owner_status_and_terminal_release(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        detail = {'rc': 7, 'tail': 'test failed\n', 'path': '/work/id/runs/one'}
        await api.sample(api.SampleReceipt(lease_id=lease['lease_id'], cpu_usage_usec=0, last_run=detail), self.request)
        result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        self.assertEqual(next(x for x in result['leases'] if x['id'] == lease['lease_id'])['last_run'], detail)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        final = {'rc': 2, 'tail': 'last error\n', 'path': '/work/id/runs/two'}
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True, 'last_run': final}), self.request)
        result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        self.assertEqual(next(x for x in result['leases'] if x['id'] == lease['lease_id'])['last_run'], final)
        other = await api.status(api.StatusRequest(actor=self.body('other').actor), self.request)
        self.assertFalse(any(x['id'] == lease['lease_id'] for x in other['leases']))

    async def test_release_cleanup_results_are_visible_only_to_owner(self):
        async def finish(owner, cleanup):
            body = self.body(owner)
            lease = await api.request_lease(body, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
            await api.release(api.LeaseChange(actor=body.actor, lease_id=lease['lease_id']), self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(lease['lease_id']), 'released': True, **cleanup}), self.request)
            return body, lease['lease_id']

        owner, measured = await finish('owner', {'workdir_bytes': 123})
        _, skipped = await finish('owner', {'cleanup_skipped': 'unsafe workdir'})
        _, private = await finish('other', {'workdir_bytes': 456})
        # Accept both JSONB objects and the JSON-encoded strings written by
        # earlier executor receipts.
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_lease_actions SET result=$2::jsonb WHERE lease_id=$1 AND kind='release'",
                               measured, {'lease_id': str(measured), 'released': True, 'workdir_bytes': 123})
        result = await api.status(api.StatusRequest(actor=owner.actor, history=True), self.request)
        recent = {lease['id']: lease for lease in result['leases']}
        self.assertEqual(set(recent), {measured, skipped})
        self.assertIsNotNone(recent[measured]['released_at'])
        self.assertEqual(recent[measured]['workdir_bytes'], 123)
        self.assertIsNone(recent[measured]['cleanup_skipped'])
        self.assertIsNotNone(recent[skipped]['released_at'])
        self.assertEqual(recent[skipped]['cleanup_skipped'], 'unsafe workdir')
        self.assertIsNone(recent[skipped]['workdir_bytes'])
        selected = await api.status(api.StatusRequest(actor=owner.actor, lease_id=skipped), self.request)
        self.assertEqual(next(x for x in selected['leases'] if x['id'] == skipped)['cleanup_skipped'], 'unsafe workdir')
        with self.assertRaises(api.HTTPException) as exc:
            await api.status(api.StatusRequest(actor=owner.actor, lease_id=private), self.request)
        self.assertEqual(exc.exception.status_code, 404)

    async def test_executor_complete_and_sample_replace_jsonb_invalid_text(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        bad = {'rc': 143, 'tail': 'before\x00after\ud800\U0001f680',
               'nested': [{'bad\x00': '\udfff', 'bad\ufffd': 'keep both keys'}]}
        safe = {'rc': 143, 'tail': 'before\ufffdafter\ufffd\U0001f680',
                'nested': [{'bad\ufffd': '\ufffd', 'bad\ufffd\ufffd': 'keep both keys'}]}
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id',
            'last_run': bad}), self.request)
        result = await api.sample(api.SampleReceipt(lease_id=lease['lease_id'], cpu_usage_usec=0,
                                                    last_run=bad), self.request)
        self.assertTrue(result['accepted'])
        async with self.pool.acquire() as conn:
            detail = api._json_object(await conn.fetchval('SELECT detail FROM compute_lease_run_details WHERE lease_id=$1', lease['lease_id']))
            grant_result = api._json_object(await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', grant['action_id']))
        self.assertEqual(detail, safe)
        self.assertEqual(grant_result['last_run'], safe)
        self.assertIn('\x00', bad['tail'])  # Ingress projection does not edit the source artifact.
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        receipt = api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True, 'last_run': bad,
            'checkout_cleanup_state': 'skipped', 'cleanup_skipped': 'binary\x00tail\udfff'})
        await api.executor_complete(receipt, self.request)
        self.assertTrue((await api.executor_complete(receipt, self.request))['already_done'])
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,checkout_cleanup FROM compute_leases WHERE id=$1', lease['lease_id'])
            result = api._json_object(await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', release['action_id']))
        self.assertEqual(row['status'], 'released')
        self.assertEqual(api._json_object(row['checkout_cleanup'])['cleanup_skipped'], 'binary\ufffdtail\ufffd')
        self.assertEqual(result['last_run'], safe)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        self.assertEqual(status['leases'][0]['last_run'], safe)

    async def test_cleanup_receipt_replaces_jsonb_invalid_nested_values(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True, 'checkout_cleanup_state': 'pending',
            'checkout_cleanup_after_epoch': 0}), self.request)
        cleanup = (await api.executor_poll(self.request))['action']
        self.assertEqual(cleanup['kind'], 'cleanup')
        await api.executor_complete(api.ActionReceipt(action_id=cleanup['action_id'], result={
            'lease_id': str(lease['lease_id']), 'checkout_cleanup_state': 'done',
            'checkout_detail': {'nested': ['\x00', '\ud800', '\U0001f680']}}), self.request)
        async with self.pool.acquire() as conn:
            result = api._json_object(await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', cleanup['action_id']))
        self.assertEqual(result['checkout_detail']['nested'], ['\ufffd', '\ufffd', '\U0001f680'])

    async def test_expired_grant_release_cleanup_is_visible(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'expired': True, 'released': True,
            'cleanup_skipped': 'invalid workdir root'}), self.request)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        result = next(x for x in status['leases'] if x['id'] == lease['lease_id'])
        self.assertIsNotNone(result['released_at'])
        self.assertEqual(result['status'], 'failed')
        self.assertEqual(result['error'], 'grant expired before activation')
        self.assertEqual(result['cleanup_skipped'], 'invalid workdir root')
        self.assertIsNone(result['workdir_bytes'])

    async def test_retryable_node_error_is_recorded_and_expired_grant_fails_and_notifies(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        result = await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'getpwnam: unknown user'}), self.request)
        self.assertTrue(result['retryable'])
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,error FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'granting')
            self.assertIn('getpwnam: unknown user', row['error'])
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_lease_actions WHERE id=$1', action['action_id']), 'claimed')
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'expired': True, 'released': True}), self.request)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        failed = next(x for x in status['leases'] if x['id'] == lease['lease_id'])
        self.assertEqual(failed['status'], 'failed')
        self.assertIn('getpwnam: unknown user', failed['error'])
        async with self.pool.acquire() as conn:
            push = await conn.fetchrow("SELECT pid,text FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND kind='compute_lease'")
            self.assertEqual(push['pid'], owner.actor.pid)
            self.assertIn('getpwnam: unknown user', push['text'])

    async def test_release_requested_during_retryable_grant_releases_before_freeing(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        receipt = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'config error'})
        self.assertTrue((await api.executor_complete(receipt, self.request))['releasing'])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'releasing')
            self.assertTrue(await conn.fetchval('SELECT slot_ids FROM compute_leases WHERE id=$1', lease['lease_id']))
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'failed')

    async def test_expired_unconfirmed_release_quarantines_without_freeing(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        receipt = api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'broken config'})
        await api.executor_complete(receipt, self.request)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
        with self.assertLogs('cm.api.compute', level='WARNING') as logs:
            await api.executor_complete(receipt, self.request)
            await api.executor_complete(receipt, self.request)
        self.assertEqual(len(logs.output), 1)
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,slot_ids,error FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'releasing')
            self.assertTrue(row['slot_ids'])
            self.assertIn('broken config', row['error'])
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_lease_actions WHERE id=$1', release['action_id']), 'claimed')
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE text LIKE '%release remains unconfirmed%'"), 1)
            self.assertFalse(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'released')

    async def test_expired_uncertain_extension_quarantines_then_releases(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.extend(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id'], duration=60), self.request)
        extend = (await api.executor_poll(self.request))['action']
        self.assertEqual(extend['kind'], 'extend')
        receipt = api.ActionReceipt(action_id=extend['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'ssh exit 255'})
        self.assertTrue((await api.executor_complete(receipt, self.request))['retryable'])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'active')
            await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
        self.assertTrue((await api.executor_complete(receipt, self.request))['releasing'])
        self.assertTrue((await api.executor_complete(receipt, self.request))['already_done'])
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,slot_ids,error FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'releasing')
            self.assertTrue(row['slot_ids'])
            self.assertIn('ssh exit 255', row['error'])
            self.assertFalse(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE text LIKE '%extension remains unconfirmed%'"), 1)
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'released')

    async def test_expired_extension_and_failed_release_share_outage_notice(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.extend(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id'], duration=60), self.request)
        extension = (await api.executor_poll(self.request))['action']
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
        with self.assertLogs('cm.api.compute', level='WARNING') as logs:
            await api.executor_complete(api.ActionReceipt(action_id=extension['action_id'], result={
                'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'IAP unavailable'}), self.request)
            release = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'IAP unavailable'}), self.request)
        self.assertEqual(len(logs.output), 1)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid=$1 AND dedupe LIKE 'compute-lease-outage:%'", owner.actor.pid), 1)
            evidence = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
            self.assertEqual(len(evidence['quarantine_reasons']), 2)

    async def test_an_operator_clears_a_quarantine_only_once_the_box_is_drained(self):
        """EP-REGEN1B-CLEAR-1208: 12-08 a quarantine could be cleared only with the executor's token."""
        box = {'name': 'qb', 'ssh_target': 'qb', 'enabled': True, 'slots': ['0,8']}
        with self.override_config([box], queue_cancel_pids=['agent:d:op'], quarantine_operator_pid='agent:d:qop'):
            await self.enable_test_boxes([box])
            owner = self.body('owner')
            lease = await api.request_lease(owner, self.request)
            clear = lambda who, name='qb': api.clear_quarantine(api.QuarantineClear(
                actor=self.body(who).actor, box=name, reason='box restarted'), self.request)
            with self.assertRaises(api.HTTPException) as exc:
                await clear('op')
            self.assertEqual((exc.exception.status_code, exc.exception.detail), (409, 'box is not quarantined'))
            async with self.pool.acquire() as conn, conn.transaction():
                await api._lock(conn)
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
                await api._quarantine_box(conn, 'qb', 'consecutive transport failures', row,
                                          api.settings()[0], transport=True)
            for who, code in (('stranger', 403), ('owner', 403)):
                with self.subTest(who=who), self.assertRaises(api.HTTPException) as exc:
                    await clear(who)
                self.assertEqual(exc.exception.status_code, code)
            with self.assertRaises(api.HTTPException) as exc:
                await clear('op', 'nosuch')
            self.assertEqual(exc.exception.status_code, 404)
            with self.assertRaises(api.HTTPException) as exc:
                await clear('op')
            self.assertEqual(exc.exception.status_code, 409)
            self.assertIn(str(lease['lease_id']), exc.exception.detail)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET status='released', released_at=now() WHERE id=$1",
                                   lease['lease_id'])
            result = await clear('op')
            self.assertEqual((result['quarantine_cleared'], result['enabled'], result['cleared_reasons']),
                             (True, False, ['consecutive transport failures']))
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow("SELECT enabled, evidence FROM compute_boxes WHERE name='qb'")
                evidence = api._json_object(row['evidence'])
                self.assertFalse(row['enabled'])
                self.assertFalse(set(api._QUARANTINE_KEYS) & set(evidence))
                self.assertEqual([(c['cleared_by'], c['reason']) for c in evidence['cleared_quarantines']],
                                 [('agent:d:op', 'box restarted')])
                self.assertEqual(await conn.fetchval(
                    "SELECT count(*) FROM item_pushes WHERE pid='agent:d:qop' AND dedupe LIKE 'compute-box-quarantine-cleared:%'"), 1)
            status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
            self.assertFalse(status['pool'][0]['quarantined'])
            # The executor's ordinary enable (no clear_quarantine flag) now succeeds after its drain-check.
            enabled = await api.executor_enable(api.BoxEnable(box='qb', local_drained=True, node_drained=True,
                node_max_slots=1, node_max_duration_seconds=43200), self.request)
            self.assertTrue(enabled['enabled'])
            with self.assertRaises(api.HTTPException) as exc:
                await clear('op')
            self.assertEqual(exc.exception.status_code, 409)

    async def test_transport_threshold_quarantines_and_success_resets_count(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        fail = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'transport_error': True, 'error': 'IAP down'})
        await api.executor_complete(fail, self.request)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn:
            self.assertNotIn('consecutive_transport_failures', api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'")))
        await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        release = (await api.executor_poll(self.request))['action']
        fail = api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'transport_error': True, 'error': 'IAP down'})
        await api.executor_complete(fail, self.request)
        await api.executor_complete(fail, self.request)  # duplicate receipt is one attempt
        async with self.pool.acquire() as conn:
            evidence = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
            self.assertEqual(evidence['consecutive_transport_failures'], 1)
            await conn.execute("UPDATE compute_lease_actions SET claimed_until=now()-interval '1 second' WHERE id=$1", release['action_id'])
        await api.executor_poll(self.request)
        await api.executor_complete(fail, self.request)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            await conn.execute("UPDATE compute_lease_actions SET claimed_until=now()-interval '1 second' WHERE id=$1", release['action_id'])
        await api.executor_poll(self.request)
        await api.executor_complete(fail, self.request)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            evidence = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
            evidence['transport_failure_started_at'] = (api.datetime.now(api.timezone.utc) - api.timedelta(seconds=301)).isoformat()
            await conn.execute("UPDATE compute_boxes SET evidence=$1::jsonb WHERE name='d6'", evidence)
            await conn.execute("UPDATE compute_lease_actions SET claimed_until=now()-interval '1 second' WHERE id=$1", release['action_id'])
        await api.executor_poll(self.request)
        await api.executor_complete(fail, self.request)
        async with self.pool.acquire() as conn:
            self.assertFalse(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'releasing')
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid=$1", owner.actor.pid), 1)

    async def test_three_short_outage_failures_do_not_quarantine_even_at_expiry(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = ['0,8', '1,9', '2,10']
        config.write_text(json.dumps(cfg))
        try:
            leases = [await api.request_lease(self.body(name), self.request) for name in ('one', 'two', 'three')]
            actions = [(await api.executor_poll(self.request))['action'] for _ in leases]
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second'")
            for action in actions:
                await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                    'lease_id': str(action['lease_id']), 'retryable': True,
                    'transport_error': True, 'error': 'IAP blip'}), self.request)
            async with self.pool.acquire() as conn:
                self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
                evidence = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
                self.assertEqual(evidence['consecutive_transport_failures'], 3)
                self.assertNotIn('quarantine_reason', evidence)
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE status='granting'"), 3)
        finally:
            config.write_text(original)

    async def test_poll_excludes_busy_box_and_claim_uses_configured_seconds(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        cfg['boxes'].append(dict(cfg['boxes'][0], name='d7', ssh_target='d7', slots=['1,9']))
        cfg['policy']['action_claim_seconds'] = 300
        config.write_text(json.dumps(cfg))
        try:
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO compute_boxes (name,enabled,checked_at,evidence) VALUES ('d7',true,now(),'{}'::jsonb)")
            await api.request_lease(self.body('one'), self.request)
            await api.request_lease(self.body('two'), self.request)
            slow = (await api.executor_poll(self.request))['action']
            self.assertEqual(slow['payload']['box'], 'd6')
            fast = (await api.executor_poll(self.request, api.PollRequest(exclude_boxes=['d6'])))['action']
            self.assertEqual(fast['payload']['box'], 'd7')
            async with self.pool.acquire() as conn:
                seconds = await conn.fetchval('SELECT extract(epoch from claimed_until-now()) FROM compute_lease_actions WHERE id=$1', fast['action_id'])
                self.assertGreater(float(seconds), 290)
        finally:
            config.write_text(original)

    async def test_release_wins_pending_extension_after_uncertain_result(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.extend(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id'], duration=60), self.request)
        extend = (await api.executor_poll(self.request))['action']
        self.assertEqual((await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request))['status'], 'release_requested')
        receipt = api.ActionReceipt(action_id=extend['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'transport_error': True, 'error': 'IAP down'})
        self.assertTrue((await api.executor_complete(receipt, self.request))['releasing'])
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval('SELECT slot_ids FROM compute_leases WHERE id=$1', lease['lease_id']))

    async def test_extension_refusal_records_reason_without_quarantine(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.extend(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id'], duration=60), self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'refused': True, 'error': 'expiry outside configured window'}), self.request)
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,error FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'active')
            self.assertIn('expiry outside configured window', row['error'])
            self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid=$1 AND dedupe LIKE 'compute-lease-extend-refused:%'", owner.actor.pid), 1)

    async def test_enable_rejects_node_duration_below_pool_limit(self):
        with self.assertRaises(api.HTTPException) as exc:
            await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True,
                node_max_slots=1, node_max_duration_seconds=43199), self.request)
        self.assertEqual(exc.exception.status_code, 409)
        self.assertIn('max_duration_seconds', exc.exception.detail)
        async with self.pool.acquire() as conn:
            self.assertFalse(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))

    async def test_release_wins_after_extension_succeeds(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        grant = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.extend(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id'], duration=60), self.request)
        extension = (await api.executor_poll(self.request))['action']
        self.assertEqual((await api.release(api.LeaseChange(actor=owner.actor, lease_id=lease['lease_id']), self.request))['status'], 'release_requested')
        await api.executor_complete(api.ActionReceipt(action_id=extension['action_id'], result={
            'lease_id': str(lease['lease_id']), 'expires': extension['payload']['expires_epoch']}), self.request)
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'releasing')
            self.assertTrue(await conn.fetchval('SELECT slot_ids FROM compute_leases WHERE id=$1', lease['lease_id']))

    async def test_retryable_grant_error_clears_on_success(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'temporary error'}), self.request)
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,error FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'active')
            self.assertIsNone(row['error'])

    async def test_successful_grant_notifies_owner_once(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        receipt = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'})
        await api.executor_complete(receipt, self.request)
        await api.executor_complete(receipt, self.request)
        async with self.pool.acquire() as conn:
            pushes = await conn.fetch("SELECT pid,text,dedupe FROM item_pushes WHERE kind='compute_lease'")
        self.assertEqual(len(pushes), 1)
        self.assertEqual(pushes[0]['pid'], owner.actor.pid)
        self.assertEqual(pushes[0]['dedupe'], f"compute-lease-granted:{lease['lease_id']}")
        self.assertIn(str(lease['lease_id']), pushes[0]['text'])
        self.assertIn('granted on d6', pushes[0]['text'])
        self.assertIn('repo/ and <dir>/repo/ are disposable', pushes[0]['text'])
        self.assertIn('cm-lease run --lease-id', pushes[0]['text'])
        # #114 (#6353): runs/ is cm-lease's record; the notice must not steer evidence there.
        self.assertIn("runs/ holds cm-lease's own run records", pushes[0]['text'])
        self.assertNotIn('Keep evidence in runs/', pushes[0]['text'])

    async def test_grant_completed_after_release_request_does_not_notify(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        async with self.pool.acquire() as conn:
            await conn.execute('UPDATE compute_leases SET release_requested=true WHERE id=$1', lease['lease_id'])
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval(
                "SELECT count(*) FROM item_pushes WHERE dedupe LIKE 'compute-lease-granted:%'"), 0)

    async def test_expired_retryable_grant_quarantines_and_notifies_once_without_freeing(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
            # An operator may disable the box while the uncertain grant is in flight.
            await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='d6'")
        receipt = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'invalid node config'})
        await api.executor_complete(receipt, self.request)
        await api.executor_complete(receipt, self.request)
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,error,slot_ids FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'granting')
            self.assertIn('invalid node config', row['error'])
            self.assertTrue(row['slot_ids'])
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_lease_actions WHERE id=$1', action['action_id']), 'claimed')
            pushes = await conn.fetch("SELECT pid,text FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND kind='compute_lease'")
            self.assertEqual(len(pushes), 1)
            self.assertEqual(pushes[0]['pid'], owner.actor.pid)
            self.assertIn('invalid node config', pushes[0]['text'])
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        self.assertTrue(status['pool'][0]['quarantined'])
        self.assertFalse(status['pool'][0]['enabled'])
        with self.assertRaises(api.HTTPException) as exc:
            await api.request_lease(self.body('other'), self.request)
        self.assertEqual(exc.exception.status_code, 409)

    async def test_quarantine_preserves_double_encoded_existing_reason(self):
        lease = await api.request_lease(self.body('owner'), self.request)
        action = (await api.executor_poll(self.request))['action']
        async with self.pool.acquire() as conn:
            # The real codec encodes this string as a JSON string in jsonb.
            await conn.execute("UPDATE compute_boxes SET evidence=$1::jsonb WHERE name='d6'",
                               json.dumps({'quarantine_reason': 'original capacity reason'}))
            await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
        receipt = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'broken config'})
        with patch.object(api.logger, 'warning') as warning:
            await api.executor_complete(receipt, self.request)
            await api.executor_complete(receipt, self.request)
        warning.assert_called_once()
        async with self.pool.acquire() as conn:
            evidence = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
            self.assertEqual(evidence['quarantine_reason'], 'original capacity reason')
            self.assertEqual(evidence['quarantine_reasons'], ['original capacity reason', 'expired grant remains unconfirmed after retryable node error'])
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND kind='compute_lease'"), 1)

    async def test_expiry_notices_deduplicate_legacy_and_new_jsonb_payloads(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn:
            epoch = await conn.fetchval("UPDATE compute_leases SET expires_at=date_trunc('second', now())+interval '2 minutes' WHERE id=$1 RETURNING extract(epoch from expires_at)::bigint", lease['lease_id'])
            # Through the actual codec, this is a JSON string inside JSONB.
            await conn.execute("INSERT INTO compute_lease_actions (id,lease_id,kind,payload) VALUES (gen_random_uuid(),$1,'expiry_notice',$2::jsonb)", lease['lease_id'], json.dumps({'expires_epoch': epoch}))
        for _ in range(3):
            await api.executor_poll(self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE lease_id=$1 AND kind='expiry_notice'", lease['lease_id']), 1)
            await conn.execute("UPDATE compute_leases SET expires_at=expires_at+interval '10 seconds' WHERE id=$1", lease['lease_id'])
        for _ in range(3):
            await api.executor_poll(self.request)
        async with self.pool.acquire() as conn:
            rows = await conn.fetch("SELECT payload, jsonb_typeof(payload) AS json_type FROM compute_lease_actions WHERE lease_id=$1 AND kind='expiry_notice' ORDER BY created_at", lease['lease_id'])
            self.assertEqual([row['json_type'] for row in rows], ['string', 'object'])
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND kind='compute_lease'"), 1)

    async def test_recent_history_is_bounded_but_explicit_old_lease_is_available(self):
        import uuid
        owner = self.body('owner')
        ids = [uuid.uuid4() for _ in range(api.RECENT_LEASE_LIMIT + 1)]
        async with self.pool.acquire() as conn:
            for i, ident in enumerate(ids):
                await conn.execute("""INSERT INTO compute_leases
                    (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,released_at)
                    VALUES ($1,$2,'history','normal','burst',2,16,300,'released',now()+make_interval(secs => $3))""",
                    ident, owner.actor.pid, i)
        empty = await api.status(api.StatusRequest(actor=owner.actor), self.request)
        self.assertEqual(empty['leases'], [])
        result = await api.status(api.StatusRequest(actor=owner.actor, history=True, limit=50), self.request)
        self.assertEqual(len(result['leases']), api.RECENT_LEASE_LIMIT)
        self.assertNotIn(ids[0], [lease['id'] for lease in result['leases']])
        last = await api.status(api.StatusRequest(actor=owner.actor, history=True, cursor=result['next_cursor']), self.request)
        self.assertEqual([lease['id'] for lease in last['leases']], [ids[0]])
        self.assertIsNone(last['next_cursor'])
        result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=ids[0]), self.request)
        self.assertEqual(len(result['leases']), 1)
        oldest = next(lease for lease in result['leases'] if lease['id'] == ids[0])
        self.assertIsNone(oldest['cleanup_skipped'])
        self.assertIsNone(oldest['workdir_bytes'])

    async def test_status_pagination_ties_and_cursor_owner_validation(self):
        import uuid
        owner = self.body('owner').actor
        ids = sorted(uuid.uuid4() for _ in range(5))
        async with self.pool.acquire() as conn:
            for ident in ids:
                await conn.execute("""INSERT INTO compute_leases
                    (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,released_at)
                    VALUES ($1,$2,'history','normal','burst',2,16,300,'released','2026-12-03T00:00:00Z')""",
                                   ident, owner.pid)
        cursor = ''
        found = []
        while True:
            result = await api.status(api.StatusRequest(actor=owner, history=True, limit=2, cursor=cursor), self.request)
            found.extend(lease['id'] for lease in result['leases'])
            cursor = result['next_cursor']
            if not cursor:
                break
            with self.assertRaises(api.HTTPException) as exc:
                await api.status(api.StatusRequest(actor=self.body('other').actor, history=True, cursor=cursor), self.request)
            self.assertEqual(exc.exception.status_code, 422)
        self.assertEqual(found, list(reversed(ids)))
        for kwargs in ({'cursor': 'bad'}, {'history': True, 'cursor': 'bad'},
                       {'lease_id': ids[0], 'history': True}):
            with self.assertRaises(api.HTTPException) as exc:
                await api.status(api.StatusRequest(actor=owner, **kwargs), self.request)
            self.assertEqual(exc.exception.status_code, 422)
        for limit in (0, 51, True):
            with self.assertRaises(ValueError):
                api.StatusRequest(actor=owner, history=True, limit=limit)

    async def test_status_own_queue_preserves_global_positions_and_exact_lease(self):
        await api.request_lease(self.body('busy'), self.request)
        other = await api.request_lease(self.body('other'), self.request)
        mine = await api.request_lease(self.body('mine'), self.request)
        extra = await api.request_lease(self.body('mine'), self.request)
        actor = self.body('mine').actor
        result = await api.status(api.StatusRequest(actor=actor), self.request)
        self.assertEqual({lease['id'] for lease in result['leases']}, {mine['lease_id'], extra['lease_id']})
        self.assertEqual([entry['position'] for entry in result['queue']], [2, 3])
        self.assertNotIn(other['lease_id'], [entry['lease_id'] for entry in result['queue']])
        result = await api.status(api.StatusRequest(actor=actor, lease_id=mine['lease_id']), self.request)
        self.assertEqual([lease['id'] for lease in result['leases']], [mine['lease_id']])
        self.assertEqual([entry['lease_id'] for entry in result['queue']], [mine['lease_id']])

    async def test_status_pending_executor_counts_positions_ages_and_owner_scope(self):
        import uuid
        boxes = [{'name': name, 'ssh_target': name, 'enabled': True, 'slots': ['0,8', '1,9', '2,10', '3,11']}
                 for name in ('d6', 'd7', 'd8')]
        owner, other = self.body('visibility').actor, self.body('private-holder').actor
        release, grant, extension, idle, foreign, cleanup, future, inflight, missing = [
            uuid.UUID(int=index) for index in range(1, 10)]
        reservations = {release: ['0,8'], grant: ['1,9'], foreign: ['2,10'], future: ['3,11'],
                        extension: ['0,8'], idle: ['0,8'], missing: ['1,9']}
        async with self.pool.acquire() as conn:
            at = await conn.fetchval('SELECT now()')
            for ident, actor, state, box in (
                    (release, owner, 'releasing', 'd6'), (grant, owner, 'granting', 'd6'),
                    (extension, owner, 'active', 'd7'), (idle, owner, 'active', 'd8'),
                    (foreign, other, 'granting', 'd6'), (cleanup, other, 'released', 'd6'),
                    (future, other, 'granting', 'd6'), (inflight, other, 'released', 'd6'),
                    (missing, owner, 'releasing', 'd8')):
                await conn.execute("""INSERT INTO compute_leases
                    (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids,cpuset)
                    VALUES ($1,$2,$3,'normal','burst',2,16,300,$4,$5,$6,$7)""",
                                   ident, actor.pid, 'private-purpose' if actor == other else 'visibility',
                                   state, box, reservations.get(ident), ','.join(reservations.get(ident, [])) or None)
            async def action(index, lease, kind, age, state='pending', due=None, claimed_until=None):
                await conn.execute("""INSERT INTO compute_lease_actions
                    (id,lease_id,kind,payload,status,created_at,not_before,claimed_until)
                    VALUES ($1,$2,$3,$4::jsonb,$5,$6,$7,$8)""", uuid.UUID(int=index), lease, kind,
                                   {'box': 'd7' if lease == extension else 'd6', 'purpose': 'private-action'},
                                   state, at - timedelta(seconds=age),
                                   due if due is not None else at - timedelta(seconds=1), claimed_until)
            # Unexpired claims have no rank; expired claims rejoin poll order.
            await action(100, inflight, 'cleanup', 300, 'claimed', claimed_until=at + timedelta(minutes=5))
            await action(101, foreign, 'grant', 60, 'claimed', claimed_until=at - timedelta(seconds=1))
            # Insert tied actions in reverse UUID order: ID breaks the timestamp tie.
            await action(103, grant, 'grant', 40)
            await action(102, release, 'release', 40)
            await action(104, cleanup, 'cleanup', 120)
            await action(105, future, 'grant', 200, due=at + timedelta(hours=1))
            await action(106, extension, 'extend', 20)
            await action(107, release, 'release', 400, 'done')
            await action(108, release, 'idle_notice', 500)  # Not executor work.
        real_datetime = api.datetime
        class FixedDatetime(real_datetime):
            @classmethod
            def now(cls, tz=None):
                return at
        with self.override_config(boxes), patch.object(api, 'datetime', FixedDatetime):
            await self.enable_test_boxes(boxes)
            result = await api.status(api.StatusRequest(actor=owner), self.request)
            self.assertEqual({box['box']: box['pending_actions'] for box in result['pool']},
                             {'d6': 6, 'd7': 1, 'd8': 0})
            leases = {lease['id']: lease for lease in result['leases']}
            self.assertEqual(set(leases), {release, grant, extension, idle, missing})
            self.assertEqual(leases[release]['pending_action'],
                             {'kind': 'release', 'state': 'ready', 'age_seconds': 40, 'position': 2})
            self.assertEqual(leases[grant]['pending_action'],
                             {'kind': 'grant', 'state': 'ready', 'age_seconds': 40, 'position': 3})
            self.assertEqual(leases[extension]['pending_action'],
                             {'kind': 'extend', 'state': 'ready', 'age_seconds': 20, 'position': 1})
            self.assertEqual(leases[extension]['status'], 'active')
            self.assertNotIn('pending_action', leases[idle])
            self.assertIsNone(leases[missing]['pending_action'])
            encoded = json.dumps(api.jsonable_encoder(result))
            for private in (other.pid, 'private-purpose', 'private-action', str(foreign)):
                self.assertNotIn(private, encoded)
            exact = await api.status(api.StatusRequest(actor=owner, lease_id=release), self.request)
            self.assertEqual([lease['id'] for lease in exact['leases']], [release])
            self.assertEqual(exact['leases'][0]['pending_action']['position'], 2)
            other_result = await api.status(api.StatusRequest(actor=other), self.request)
            other_leases = {lease['id']: lease for lease in other_result['leases']}
            self.assertEqual(other_leases[foreign]['pending_action']['position'], 1)
            self.assertEqual(other_leases[foreign]['pending_action']['state'], 'ready')
            self.assertEqual(other_leases[foreign]['pending_action']['prior_claim_until'], at - timedelta(seconds=1))
            self.assertNotIn('claimed_until', other_leases[foreign]['pending_action'])
            self.assertNotIn('last_result', other_leases[foreign]['pending_action'])
            self.assertNotIn('claim_age_seconds', other_leases[foreign]['pending_action'])
            self.assertIsNone(other_leases[future]['pending_action']['position'])
            self.assertEqual(other_leases[future]['pending_action']['state'], 'delayed')
            self.assertEqual(other_leases[future]['pending_action']['eligible_at'], at + timedelta(hours=1))
            self.assertNotIn(release, other_leases)
            poll_body = api.PollRequest(exclude_boxes=['d7', 'd8'])
            first_poll = (await api.executor_poll(self.request, poll_body))['action']
            self.assertEqual((first_poll['action_id'], first_poll['lease_id']), (uuid.UUID(int=101), foreign))
            ready = await api.status(api.StatusRequest(actor=owner), self.request)
            ready = {lease['id']: lease['pending_action'] for lease in ready['leases'] if lease.get('pending_action')}
            self.assertEqual((ready[release]['position'], ready[grant]['position']), (1, 2))
            self.assertEqual((await api.executor_poll(self.request, poll_body))['action']['lease_id'], release)
            async with self.pool.acquire() as conn:
                await conn.execute("""UPDATE compute_lease_actions SET status='claimed', claimed_until=$2,
                    result=$3::jsonb WHERE id=$1""", uuid.UUID(int=103), at + timedelta(minutes=4),
                                   {'error': 'private-diagnostic'})
            claimed = await api.status(api.StatusRequest(actor=owner, lease_id=grant), self.request)
            self.assertEqual(claimed['leases'][0]['pending_action']['last_result'], 'error')
            self.assertIsNone(claimed['leases'][0]['pending_action']['position'])
            self.assertNotIn('private-diagnostic', json.dumps(api.jsonable_encoder(claimed)))
            with self.assertRaises(api.HTTPException) as exc:
                await api.status(api.StatusRequest(actor=owner, lease_id=foreign), self.request)
            self.assertEqual(exc.exception.status_code, 404)

    async def test_status_and_real_poll_share_claim_and_not_before_boundaries(self):
        boxes = [{'name': 'd6', 'ssh_target': 'd6', 'enabled': True,
                  'slots': ['0,8', '1,9', '2,10', '3,11']}]
        with self.override_config(boxes):
            owners = [self.body(name) for name in ('expired', 'equal', 'unexpired', 'delayed')]
            leases = [await api.request_lease(owner, self.request) for owner in owners]
            # Nested endpoint transactions share this real PostgreSQL transaction,
            # so now() and status's clock are exactly equal, without sleeps.
            async with self.pool.acquire() as conn, conn.transaction():
                at = await conn.fetchval('SELECT now()')
                offsets = [(-1, 0), (0, 0), (1, 0), (-1, 1)]
                for index, (lease, (claim_us, due_us)) in enumerate(zip(leases, offsets)):
                    await conn.execute("""UPDATE compute_lease_actions
                        SET status='claimed', claimed_until=$2, not_before=$3, created_at=$4
                        WHERE lease_id=$1 AND kind='grant'""", lease['lease_id'],
                                       at + timedelta(microseconds=claim_us), at + timedelta(microseconds=due_us),
                                       at - timedelta(seconds=60-index))
                @asynccontextmanager
                async def acquire():
                    yield conn
                request = SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(
                    pool=SimpleNamespace(acquire=acquire))))
                real_datetime = api.datetime
                class FixedDatetime(real_datetime):
                    @classmethod
                    def now(cls, tz=None):
                        return at
                with patch.object(api, 'datetime', FixedDatetime):
                    pending = []
                    for owner, lease in zip(owners, leases):
                        result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), request)
                        pending.append(result['leases'][0]['pending_action'])
                    self.assertEqual([action['state'] for action in pending], ['ready', 'ready', 'claimed', 'delayed'])
                    self.assertEqual([action['position'] for action in pending], [1, 2, None, None])
                    self.assertEqual(pending[0]['prior_claim_until'], at - timedelta(microseconds=1))
                    self.assertEqual(pending[1]['prior_claim_until'], at)
                    self.assertEqual(pending[2]['claimed_until'], at + timedelta(microseconds=1))
                    self.assertEqual(pending[3]['eligible_at'], at + timedelta(microseconds=1))
                    for lease in leases[:2]:
                        action = (await api.executor_poll(request))['action']
                        self.assertEqual(action['lease_id'], lease['lease_id'])
                    self.assertIsNone((await api.executor_poll(request))['action'])

    async def test_stale_receipt_for_attempt_a_cannot_classify_reclaimed_attempt_b_or_change_ready_ranks(self):
        boxes = [{'name': 'd6', 'ssh_target': 'd6', 'enabled': True, 'slots': ['0,8', '1,9', '2,10']}]
        with self.override_config(boxes):
            owner, other, another = self.body('claimed'), self.body('ready-one'), self.body('ready-two')
            first = await api.request_lease(owner, self.request)
            granted = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=granted['action_id'], result={
                'lease_id': str(first['lease_id']), 'configured': True, 'workdir': '/work/first'}), self.request)
            await api.release(api.LeaseChange(actor=owner.actor, lease_id=first['lease_id']), self.request)
            attempt_a = (await api.executor_poll(self.request))['action']
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_lease_actions SET claimed_until=now()-interval '1 second' WHERE id=$1",
                                   attempt_a['action_id'])
            attempt_b = (await api.executor_poll(self.request))['action']
            self.assertEqual(attempt_b['action_id'], attempt_a['action_id'])
            async with self.pool.acquire() as conn:
                claimed_until = await conn.fetchval('SELECT claimed_until FROM compute_lease_actions WHERE id=$1',
                                                     attempt_b['action_id'])
            second = await api.request_lease(other, self.request)
            third = await api.request_lease(another, self.request)
            before = await api.status(api.StatusRequest(actor=owner.actor, lease_id=first['lease_id']), self.request)
            self.assertEqual(before['leases'][0]['pending_action']['last_result'], 'none')
            late_receipt = api.ActionReceipt(action_id=attempt_a['action_id'], result={
                'lease_id': str(first['lease_id']), 'retryable': True,
                'transport_error': True, 'error': 'old attempt A SSH timeout'})
            for _ in range(2):  # A late receipt and its duplicate both arrive after B was claimed.
                self.assertTrue((await api.executor_complete(late_receipt, self.request))['retryable'])
                status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=first['lease_id']), self.request)
                pending = status['leases'][0]['pending_action']
                self.assertEqual(pending['state'], 'claimed')
                self.assertIsNone(pending['position'])
                self.assertEqual(pending['claimed_until'], claimed_until)
                self.assertEqual(pending['last_result'], 'retryable')
                self.assertNotIn('claim_age_seconds', pending)
            ready = await api.status(api.StatusRequest(actor=other.actor, lease_id=second['lease_id']), self.request)
            self.assertEqual(ready['leases'][0]['pending_action']['state'], 'ready')
            self.assertEqual(ready['leases'][0]['pending_action']['position'], 1)
            later = await api.status(api.StatusRequest(actor=another.actor, lease_id=third['lease_id']), self.request)
            self.assertEqual(later['leases'][0]['pending_action']['position'], 2)
            next_action = (await api.executor_poll(self.request))['action']
            self.assertEqual(next_action['lease_id'], second['lease_id'])
            claimed = await api.status(api.StatusRequest(actor=other.actor, lease_id=second['lease_id']), self.request)
            self.assertEqual(claimed['leases'][0]['pending_action']['state'], 'claimed')
            self.assertIsNone(claimed['leases'][0]['pending_action']['position'])
            later = await api.status(api.StatusRequest(actor=another.actor, lease_id=third['lease_id']), self.request)
            self.assertEqual(later['leases'][0]['pending_action']['position'], 1)
            self.assertEqual((await api.executor_poll(self.request))['action']['lease_id'], third['lease_id'])
            async with self.pool.acquire() as conn:
                result = await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', attempt_b['action_id'])
                self.assertEqual(result['error'], 'old attempt A SSH timeout')
                self.assertNotIn('_attempt_finished', result)

    async def test_status_caps_ranks_and_skips_other_boxes_history_and_idle_leases(self):
        import uuid
        boxes = [{'name': name, 'ssh_target': name, 'enabled': True, 'slots': ['0,8', '1,9']}
                 for name in ('d6', 'd7')]
        owner = self.body('bounded-visibility').actor
        mine, other, cleanup, idle = [uuid.uuid4() for _ in range(4)]
        async with self.pool.acquire() as conn:
            for ident, who, state, box, slot in ((mine, owner.pid, 'releasing', 'd6', ['0,8']),
                    (other, 'agent:d:other', 'releasing', 'd6', ['1,9']),
                    (cleanup, 'agent:d:other', 'released', 'd7', None),
                    (idle, owner.pid, 'active', 'd7', ['0,8'])):
                await conn.execute("""INSERT INTO compute_leases
                    (id,owner,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids)
                    VALUES ($1,$2,'backlog','normal','burst',2,16,300,$3,$4,$5)""", ident, who, state, box, slot)
            await conn.executemany("""INSERT INTO compute_lease_actions (id,lease_id,kind,payload,created_at)
                VALUES ($1,$2,$3,$4::jsonb,now()-interval '60 seconds')""", [
                    (uuid.uuid4(), other, 'release', {'box': 'd6'}) for _ in range(60)] + [
                    (uuid.uuid4(), cleanup, 'cleanup', {'box': 'd7'}) for _ in range(200)])
            await api._action(conn, mine, 'release', {'box': 'd6'})
        queries, visibility = [], api._pending_action_visibility
        class ObservedConnection:
            def __init__(self, conn): self.conn = conn
            async def fetch(self, sql, *args):
                queries.append((sql, args))
                return await self.conn.fetch(sql, *args)
        async def observed(conn, leases, now):
            return await visibility(ObservedConnection(conn), leases, now)
        with self.override_config(boxes), patch.object(api, '_pending_action_visibility', observed):
            await self.enable_test_boxes(boxes)
            result = await api.status(api.StatusRequest(actor=owner, lease_id=mine), self.request)
            self.assertEqual({box['box']: box['pending_actions'] for box in result['pool']}, {'d6': 61, 'd7': 200})
            pending = result['leases'][0]['pending_action']
            self.assertEqual((pending['kind'], pending['state']), ('release', 'ready'))
            self.assertIsNone(pending['position'])
            self.assertEqual(pending['position_limit'], 50)
            self.assertEqual(len(queries), 2)
            self.assertEqual(queries[1][1][1], ['d6'])
            self.assertEqual(queries[1][1][-1], 50)
            queries.clear()
            history = await api.status(api.StatusRequest(actor=owner, history=True), self.request)
            self.assertEqual(history['leases'], [])
            self.assertEqual(len(queries), 1)
            self.assertIn('GROUP BY l.box', queries[0][0])
            queries.clear()
            status = await api.status(api.StatusRequest(actor=owner, lease_id=idle), self.request)
            self.assertNotIn('pending_action', status['leases'][0])
            self.assertEqual(len(queries), 1)

    async def test_status_bounds_multimegabyte_run_details_and_explicit_final_cap(self):
        owner = self.body('owner')
        lease = await api.request_lease(owner, self.request)
        huge = {'rc': 143, 'tail': '\U0001f680' * 1500000, 'path': '/work/runs/one'}
        async with self.pool.acquire() as conn:
            await conn.execute('INSERT INTO compute_lease_run_details (lease_id,detail) VALUES ($1,$2::jsonb)',
                               lease['lease_id'], huge)
        result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
        row = result['leases'][0]
        self.assertEqual(row['last_run']['rc'], 143)
        self.assertTrue(row['last_run_truncated'])
        self.assertLessEqual(len(json.dumps(row['last_run']).encode()), api.STATUS_DETAIL_BYTES)
        self.assertLess(len(json.dumps(api.jsonable_encoder(result)).encode()), api.STATUS_MAX_BYTES)
        # Even unexpected wide top-level payloads produce a small explicit error.
        with patch.object(api, 'STATUS_MAX_BYTES', 100):
            with self.assertRaises(api.HTTPException) as exc:
                await api.status(api.StatusRequest(actor=owner.actor), self.request)
        self.assertEqual(exc.exception.status_code, 413)
        self.assertIn('specific lease_id', exc.exception.detail)

    async def test_configured_box_stays_off_until_confirmed_drained(self):
        async with self.pool.acquire() as conn:
            await conn.execute('DELETE FROM compute_boxes')
        with self.assertRaises(api.HTTPException) as exc:
            await api.request_lease(self.body('one'), self.request)
        self.assertEqual(exc.exception.status_code, 409)
        self.assertEqual(exc.exception.detail, 'no enabled box fits this request')
        status = await api.status(api.StatusRequest(actor=self.body('one').actor), self.request)
        self.assertFalse(status['pool'][0]['enabled'])
        self.assertEqual(status['queue'], [])
        with self.assertRaises(api.HTTPException):
            await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=False, node_max_slots=1, node_max_duration_seconds=43200), self.request)
        await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True, node_max_slots=1, node_max_duration_seconds=43200), self.request)
        result = await api.request_lease(self.body('one'), self.request)
        self.assertEqual(result['status'], 'granting')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', result['lease_id']), 'granting')

    async def test_enabled_box_too_small_is_refused_until_wide_box_enabled(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'].append({'name': 'wide', 'ssh_target': 'wide', 'enabled': True,
                             'slots': ['0,8', '1,9']})
        cfg_path.write_text(json.dumps(cfg))
        try:
            body = self.body('wide')
            body.cpus, body.mem_gb = 4, 32
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(body, self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertEqual(exc.exception.detail, 'no enabled box fits this request')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases'), 0)
                await conn.execute("INSERT INTO compute_boxes (name,enabled,checked_at,evidence) VALUES ('wide',true,now(),'{}'::jsonb)")
            self.assertEqual((await api.request_lease(body, self.request))['status'], 'granting')
        finally:
            cfg_path.write_text(original)

    async def test_enable_rejects_pool_capacity_larger_than_node(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = ['0,8', '1,9']
        cfg_path.write_text(json.dumps(cfg))
        try:
            # A previously enabled box must be disabled if revalidation
            # discovers that its configured pool exceeds node capacity.
            with self.assertRaises(api.HTTPException) as exc:
                await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True,
                                                       node_max_slots=1, node_max_duration_seconds=43200), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertIn('exceed node max_slots', exc.exception.detail)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_boxes WHERE enabled'), 0)
            await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True,
                                                   node_max_slots=2, node_max_duration_seconds=43200), self.request)
            async with self.pool.acquire() as conn:
                self.assertTrue(await conn.fetchval("SELECT enabled FROM compute_boxes WHERE name='d6'"))
        finally:
            cfg_path.write_text(original)

    async def test_refused_grant_fails_after_confirmed_release_and_notifies_owner(self):
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        refusal = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(granted['lease_id']), 'refused': True, 'error': 'invalid owner'})
        await api.executor_complete(refusal, self.request)
        await api.executor_complete(refusal, self.request)  # duplicate receipt is idempotent
        waiting = await api.request_lease(self.body('two'), self.request)
        self.assertEqual(waiting['status'], 'queued')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', granted['lease_id']), 'releasing')
            self.assertIn('invalid owner', await conn.fetchval('SELECT error FROM compute_leases WHERE id=$1', granted['lease_id']))
            pushes = await conn.fetch("SELECT pid,text FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND kind='compute_lease'")
            self.assertEqual(len(pushes), 1)
            self.assertEqual(pushes[0]['pid'], owner.actor.pid)
            self.assertIn('invalid owner', pushes[0]['text'])
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(granted['lease_id']), 'released': True, 'already_absent': True}), self.request)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        failed = next(x for x in status['leases'] if x['id'] == granted['lease_id'])
        self.assertEqual(failed['status'], 'failed')
        self.assertIn('invalid owner', failed['error'])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', waiting['lease_id']), 'granting')

    async def _refuse_for_disk(self, lease_id):
        action = (await api.executor_poll(self.request))['action']
        self.assertEqual(action['kind'], 'grant')
        self.assertEqual(action['lease_id'], lease_id)
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(lease_id), 'refused': True,
            'error': 'insufficient free space on /home/cmlease/lease: 1 bytes available; minimum 2'}), self.request)
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        return release

    async def _lapse_disk_low(self, box='d6'):
        async with self.pool.acquire() as conn:
            await conn.execute("""UPDATE compute_boxes SET evidence=jsonb_set(evidence::jsonb, '{disk_low_until}',
                to_jsonb('2000-01-01T00:00:00+00:00'::text)) WHERE name=$1""", box)
            async with conn.transaction():
                await api._lock(conn)
                p, boxes = api.settings()
                await api._schedule(conn, p, boxes)

    async def test_a_disk_floor_refusal_requeues_and_skips_the_box_for_a_while(self):
        """Phase 2 #28 / #38: 12-09 d6 under its floor failed four grants outright."""
        owner = self.body('one').model_copy(update={
            'boxes': ['d6'], 'justification': 'preserve request details', 'purpose': 'retry a disk-limited job'})
        refused = await api.request_lease(owner, self.request)
        async with self.pool.acquire() as conn:
            await conn.execute("""UPDATE compute_leases SET team='disk-test-team',
                created_at=now()-interval '1 hour', start_after=now()-interval '2 hours',
                amendments=$2::jsonb WHERE id=$1""", refused['lease_id'], [
                    {'at': api.datetime.now(api.timezone.utc).isoformat(), 'field': 'duration_seconds', 'old': 60, 'new': 300}])
            original = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', refused['lease_id'])
        release = await self._refuse_for_disk(refused['lease_id'])
        # The slot stays held until the node confirms the release.
        waiting = await api.request_lease(self.body('two'), self.request)
        self.assertEqual(waiting['status'], 'queued')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', refused['lease_id']), 'releasing')
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases WHERE owner=$1', owner.actor.pid), 1)
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(refused['lease_id']), 'released': True, 'already_absent': True}), self.request)
        async with self.pool.acquire() as conn:
            old = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', refused['lease_id'])
            row = await conn.fetchrow("SELECT * FROM compute_leases WHERE owner=$1 AND status='queued'", owner.actor.pid)
            push = await conn.fetchval("SELECT text FROM item_pushes WHERE dedupe=$1",
                                       f"compute-lease-requeued:{refused['lease_id']}")
        self.assertIsNotNone(row)
        self.assertNotEqual(row['id'], refused['lease_id'])
        self.assertEqual(old['status'], 'failed')
        self.assertIsNotNone(old['released_at'])
        self.assertTrue(old['error'].startswith('node refused grant: insufficient free space'))
        self.assertTrue(old['error'].endswith(f"; requeued as {row['id']}"))
        self.assertEqual(old['replaced_by'], row['id'])
        self.assertIn(f"requeued as {row['id']}", push)
        for key in ('owner', 'team', 'cpus', 'mem_gb', 'duration_seconds', 'class', 'priority', 'purpose',
                    'justification', 'boxes', 'start_after', 'created_at', 'holder_name', 'iteration',
                    'iteration_slug', 'pin_strict', 'previous_iteration_box', 'previous_iteration_workdir', 'amendments'):
            self.assertEqual(row[key], original[key], key)
        for key in ('box', 'cpuset', 'slot_ids', 'expires_at', 'ssh_target', 'granted_at', 'released_at', 'workdir', 'error'):
            self.assertIsNone(row[key], key)
        self.assertFalse(row['pinned'])
        self.assertFalse(row['release_requested'])
        self.assertEqual(row['grant_refusals'], 1)
        status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
        d6 = next(b for b in status['pool'] if b['box'] == 'd6')
        self.assertIn('insufficient free space', d6['disk_low_reason'])
        self.assertIn('disk_low_until', d6)
        wait = f"disk low on d6 until {api.datetime.fromisoformat(d6['disk_low_until']):%H:%MZ}"
        self.assertEqual(status['leases'][0]['waiting'], wait)
        self.assertEqual(status['queue'][0]['waiting'], wait)
        self.assertEqual(status['queue_summary']['head'][0]['lease_id'], row['id'])
        self.assertEqual(status['queue_summary']['head'][0]['waiting_for'], wait)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', waiting['lease_id']), 'queued')
        # When the mark lapses, the requeued request goes first, in its old place.
        await self._lapse_disk_low()
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', row['id']), 'granting')
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', refused['lease_id']), 'failed')
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', waiting['lease_id']), 'queued')
        status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
        self.assertNotIn('disk_low_until', next(b for b in status['pool'] if b['box'] == 'd6'))
        self.assertNotIn('waiting', status['leases'][0])
        self.assertTrue(status['queue_summary']['head'][0]['waiting_for'].startswith('capacity on d6'))

    async def test_a_disk_refused_grant_stays_released_when_its_holder_releases_it(self):
        owner = self.body('one')
        refused = await api.request_lease(owner, self.request)
        release = await self._refuse_for_disk(refused['lease_id'])
        self.assertEqual((await api.release(api.LeaseChange(actor=owner.actor, lease_id=refused['lease_id']),
                                            self.request))['status'], 'releasing')
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(refused['lease_id']), 'released': True, 'already_absent': True}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', refused['lease_id']), 'failed')
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases WHERE owner=$1', owner.actor.pid), 1)
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe LIKE 'compute-lease-requeued:%'"), 0)

    async def test_disk_refusals_stop_requeueing_after_the_limit(self):
        owner = self.body('one')
        refused = await api.request_lease(owner, self.request)
        lease_id = refused['lease_id']
        ids = {lease_id}
        for attempt in range(api.MAX_GRANT_REQUEUES):
            release = await self._refuse_for_disk(lease_id)
            await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(lease_id), 'released': True, 'already_absent': True}), self.request)
            async with self.pool.acquire() as conn:
                old = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease_id)
                queued = await conn.fetchrow("SELECT * FROM compute_leases WHERE owner=$1 AND status='queued'", owner.actor.pid)
                count = await conn.fetchval('SELECT count(*) FROM compute_leases WHERE owner=$1', owner.actor.pid)
            self.assertEqual(old['status'], 'failed')
            self.assertEqual(old['grant_refusals'], attempt + 1)
            if attempt < api.MAX_GRANT_REQUEUES - 1:
                self.assertIsNotNone(queued)
                self.assertNotIn(queued['id'], ids)
                self.assertEqual(queued['grant_refusals'], attempt + 1)
                self.assertEqual(queued['created_at'], old['created_at'])
                self.assertTrue(old['error'].endswith(f"; requeued as {queued['id']}"))
                ids.add(queued['id'])
                lease_id = queued['id']
                await self._lapse_disk_low()
            else:
                self.assertIsNone(queued)
                self.assertNotIn('requeued as', old['error'])
                self.assertEqual(count, api.MAX_GRANT_REQUEUES)

    async def test_old_receipts_are_inert_and_old_id_releases_the_active_replacement(self):
        boxes = [dict(name=name, ssh_target=name, enabled=True, slots=['0,8']) for name in ('d6', 'd7')]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            owner = self.body('one')
            refused = await api.request_lease(owner, self.request)
            grant = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
                'lease_id': str(refused['lease_id']), 'refused': True,
                'error': 'insufficient free space on d6'}), self.request)
            release = (await api.executor_poll(self.request))['action']
            receipt = api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(refused['lease_id']), 'released': True})
            await api.executor_complete(receipt, self.request)
            replacement = (await api.executor_poll(self.request))['action']
            self.assertEqual(replacement['kind'], 'grant')
            self.assertNotEqual(replacement['lease_id'], refused['lease_id'])
            self.assertEqual(replacement['payload']['box'], 'd7')
            await api.executor_complete(api.ActionReceipt(action_id=replacement['action_id'], result={
                'lease_id': str(replacement['lease_id']), 'configured': True, 'workdir': '/work/new'}), self.request)
            delayed = api.ActionReceipt(action_id=grant['action_id'], result={
                'lease_id': str(refused['lease_id']), 'configured': True, 'workdir': '/work/old'})
            self.assertTrue((await api.executor_complete(delayed, self.request))['already_done'])
            self.assertTrue((await api.executor_complete(receipt, self.request))['already_done'])
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', replacement['lease_id']), 'active')
            released = await api.release(api.LeaseChange(actor=owner.actor, lease_id=refused['lease_id']), self.request)
            self.assertEqual(released, {'lease_id': replacement['lease_id'], 'status': 'releasing'})
            async with self.pool.acquire() as conn:
                old = await conn.fetchrow('SELECT status,box FROM compute_leases WHERE id=$1', refused['lease_id'])
                new = await conn.fetchrow('SELECT status,box,workdir FROM compute_leases WHERE id=$1', replacement['lease_id'])
                self.assertEqual(tuple(old.values()), ('failed', 'd6'))
                self.assertEqual(tuple(new.values()), ('releasing', 'd7', '/work/new'))
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE lease_id=$1 AND kind='release'",
                                                    replacement['lease_id']), 1)

    async def _complete_disk_requeue(self, lease_id):
        release = await self._refuse_for_disk(lease_id)
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(lease_id), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            replacement = await conn.fetchval('SELECT replaced_by FROM compute_leases WHERE id=$1', lease_id)
        self.assertIsNotNone(replacement)
        return replacement

    async def test_release_and_status_follow_the_old_id_to_a_queued_replacement(self):
        owner = self.body('one')
        old = await api.request_lease(owner, self.request)
        replacement = await self._complete_disk_requeue(old['lease_id'])
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=old['lease_id']), self.request)
        self.assertEqual([r['id'] for r in status['leases']], [replacement])
        self.assertEqual([r['lease_id'] for r in status['queue']], [replacement])
        result = await api.release(api.LeaseChange(actor=owner.actor, lease_id=old['lease_id']), self.request)
        self.assertEqual(result, {'lease_id': replacement, 'status': 'released'})
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', old['lease_id']), 'failed')
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', replacement), 'released')

    async def test_release_and_status_follow_two_replacement_hops(self):
        owner = self.body('one')
        original = await api.request_lease(owner, self.request)
        middle = await self._complete_disk_requeue(original['lease_id'])
        await self._lapse_disk_low()
        latest = await self._complete_disk_requeue(middle)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=original['lease_id']), self.request)
        self.assertEqual(status['leases'][0]['id'], latest)
        self.assertEqual(status['queue'][0]['lease_id'], latest)
        result = await api.release(api.LeaseChange(actor=owner.actor, lease_id=original['lease_id']), self.request)
        self.assertEqual(result, {'lease_id': latest, 'status': 'released'})
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT replaced_by FROM compute_leases WHERE id=$1', original['lease_id']), middle)
            self.assertEqual(await conn.fetchval('SELECT replaced_by FROM compute_leases WHERE id=$1', middle), latest)
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', latest), 'released')

    async def test_replacement_chain_is_owner_scoped_at_every_hop(self):
        owner, outsider = self.body('one'), self.body('outsider')
        old = await api.request_lease(owner, self.request)
        replacement = await self._complete_disk_requeue(old['lease_id'])
        for operation, body in (
                (api.release, api.LeaseChange(actor=outsider.actor, lease_id=old['lease_id'])),
                (api.extend, api.LeaseChange(actor=outsider.actor, lease_id=old['lease_id'], duration=60)),
                (api.status, api.StatusRequest(actor=outsider.actor, lease_id=old['lease_id']))):
            with self.assertRaises(api.HTTPException) as exc:
                await operation(body, self.request)
            self.assertEqual(exc.exception.status_code, 404)
        # Even a stored link to another owner's row must never escape scope.
        async with self.pool.acquire() as conn:
            await conn.execute('UPDATE compute_leases SET owner=$2 WHERE id=$1', replacement, outsider.actor.pid)
        for operation, body in (
                (api.release, api.LeaseChange(actor=owner.actor, lease_id=old['lease_id'])),
                (api.extend, api.LeaseChange(actor=owner.actor, lease_id=old['lease_id'], duration=60)),
                (api.status, api.StatusRequest(actor=owner.actor, lease_id=old['lease_id']))):
            with self.assertRaises(api.HTTPException) as exc:
                await operation(body, self.request)
            self.assertEqual(exc.exception.status_code, 404)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', replacement), 'queued')

    async def _active_disk_replacement(self, owner):
        old = await api.request_lease(owner, self.request)
        replacement = await self._complete_disk_requeue(old['lease_id'])
        await self._lapse_disk_low()
        grant = (await api.executor_poll(self.request))['action']
        self.assertEqual((grant['kind'], grant['lease_id']), ('grant', replacement))
        await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
            'lease_id': str(replacement), 'configured': True, 'workdir': '/work/replacement'}), self.request)
        return old['lease_id'], replacement

    async def test_operator_cancels_a_queued_replacement_using_the_old_id(self):
        owner, operator = self.body('one'), self.body('operator')
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=['0,8'])]
        with self.override_config(boxes, queue_cancel_pids=[operator.actor.pid]):
            old = await api.request_lease(owner, self.request)
            replacement = await self._complete_disk_requeue(old['lease_id'])
            result = await api.release(api.LeaseChange(actor=operator.actor, lease_id=old['lease_id']), self.request)
            self.assertEqual(result, {'lease_id': replacement, 'status': 'released',
                                      'cancelled_by_operator': operator.actor.pid})
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', replacement), 'released')
                push = await conn.fetchval('SELECT text FROM item_pushes WHERE dedupe=$1',
                                           f'compute-lease-operator-cancel:{replacement}')
                self.assertIn(str(replacement), push)

    async def test_operator_release_of_an_active_replacement_keeps_the_reason_check(self):
        owner, operator = self.body('one'), self.body('operator')
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=['0,8'])]
        with self.override_config(boxes, queue_cancel_pids=[operator.actor.pid]):
            old, replacement = await self._active_disk_replacement(owner)
            with self.assertRaises(api.HTTPException) as exc:
                await api.release(api.LeaseChange(actor=operator.actor, lease_id=old), self.request)
            self.assertEqual(exc.exception.status_code, 403)
            result = await api.release(api.LeaseChange(actor=operator.actor, lease_id=old,
                reason='holder is unavailable'), self.request)
            self.assertEqual((result['lease_id'], result['status']), (replacement, 'releasing'))
            self.assertEqual(result['released_by_operator'], operator.actor.pid)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE lease_id=$1 AND kind='release'", replacement), 1)
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', old), 'failed')

    async def test_operator_cancellation_while_releasing_prevents_the_requeue(self):
        owner, operator = self.body('one'), self.body('operator')
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=['0,8'])]
        with self.override_config(boxes, queue_cancel_pids=[operator.actor.pid]):
            old = await api.request_lease(owner, self.request)
            release = await self._refuse_for_disk(old['lease_id'])
            self.assertTrue(release['payload']['requeue'])
            result = await api.release(api.LeaseChange(actor=operator.actor, lease_id=old['lease_id']), self.request)
            self.assertEqual(result, {'lease_id': old['lease_id'], 'status': 'releasing'})
            async with self.pool.acquire() as conn:
                self.assertTrue(await conn.fetchval('SELECT release_requested FROM compute_leases WHERE id=$1', old['lease_id']))
            await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(old['lease_id']), 'released': True}), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases WHERE owner=$1', owner.actor.pid), 1)
                self.assertIsNone(await conn.fetchval('SELECT replaced_by FROM compute_leases WHERE id=$1', old['lease_id']))
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', old['lease_id']), 'failed')

    async def test_operator_cannot_follow_a_replacement_into_another_owner(self):
        owner, operator = self.body('one'), self.body('operator')
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=['0,8'])]
        with self.override_config(boxes, queue_cancel_pids=[operator.actor.pid]):
            old = await api.request_lease(owner, self.request)
            replacement = await self._complete_disk_requeue(old['lease_id'])
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET owner='agent:d:foreign' WHERE id=$1", replacement)
            with self.assertRaises(api.HTTPException) as exc:
                await api.release(api.LeaseChange(actor=operator.actor, lease_id=old['lease_id']), self.request)
            self.assertEqual(exc.exception.status_code, 404)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', replacement), 'queued')

    async def test_extend_old_id_targets_and_acknowledges_the_active_replacement(self):
        owner = self.body('one')
        old, replacement = await self._active_disk_replacement(owner)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '3 hours' WHERE id=$1", replacement)
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', replacement)
            await api._notice_action(conn, row, 'idle_notice')
        result = await api.extend(api.LeaseChange(actor=owner.actor, lease_id=old, duration=60), self.request)
        self.assertEqual((result['lease_id'], result['status']), (replacement, 'extending'))
        with self.assertRaises(api.HTTPException) as exc:
            await api.extend(api.LeaseChange(actor=owner.actor, lease_id=old, duration=60), self.request)
        self.assertEqual(exc.exception.detail, 'extension already pending')
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend'", old), 0)
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend'", replacement), 1)
            self.assertIsNotNone(await conn.fetchval('SELECT answered_at FROM compute_lease_notices WHERE lease_id=$1', replacement))
            self.assertTrue(await conn.fetchval("SELECT last_activity_at>now()-interval '1 minute' FROM compute_leases WHERE id=$1", replacement))

    async def test_status_old_id_answers_only_the_replacements_issued_notice(self):
        owner = self.body('one')
        old, replacement = await self._active_disk_replacement(owner)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '3 hours' WHERE id=$1", replacement)
            prior_old = await conn.fetchval('SELECT last_activity_at FROM compute_leases WHERE id=$1', old)
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', replacement)
            await api._notice_action(conn, row, 'idle_notice')
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=old), self.request)
        self.assertEqual(status['leases'][0]['id'], replacement)
        async with self.pool.acquire() as conn:
            self.assertIsNotNone(await conn.fetchval('SELECT answered_at FROM compute_lease_notices WHERE lease_id=$1', replacement))
            self.assertEqual(await conn.fetchval('SELECT last_activity_at FROM compute_leases WHERE id=$1', old), prior_old)
            self.assertTrue(await conn.fetchval("SELECT last_activity_at>now()-interval '1 minute' FROM compute_leases WHERE id=$1", replacement))

    async def test_a_sample_for_the_old_id_does_not_touch_the_replacement(self):
        owner = self.body('one')
        old, replacement = await self._active_disk_replacement(owner)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '3 hours' WHERE id=$1", replacement)
            before = await conn.fetchval('SELECT last_activity_at FROM compute_leases WHERE id=$1', replacement)
        result = await api.sample(api.SampleReceipt(lease_id=old, cpu_usage_usec=9000,
                                                   last_run={'tail': 'stale node'}), self.request)
        self.assertEqual(result, {'accepted': False})
        async with self.pool.acquire() as conn:
            for table in ('compute_lease_samples', 'compute_lease_sampling_epochs', 'compute_lease_run_details'):
                self.assertEqual(await conn.fetchval(f'SELECT count(*) FROM {table} WHERE lease_id=$1', replacement), 0)
            self.assertEqual(await conn.fetchval('SELECT last_activity_at FROM compute_leases WHERE id=$1', replacement), before)

    async def test_replacement_cycles_are_refused_by_holder_and_operator_entry_points(self):
        owner, operator = self.body('one'), self.body('operator')
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=['0,8'])]
        with self.override_config(boxes, queue_cancel_pids=[operator.actor.pid]):
            old = await api.request_lease(owner, self.request)
            replacement = await self._complete_disk_requeue(old['lease_id'])
            async with self.pool.acquire() as conn:
                await conn.execute('UPDATE compute_leases SET replaced_by=$2 WHERE id=$1', replacement, old['lease_id'])
            for operation, body in (
                    (api.release, api.LeaseChange(actor=owner.actor, lease_id=old['lease_id'])),
                    (api.release, api.LeaseChange(actor=operator.actor, lease_id=old['lease_id'])),
                    (api.extend, api.LeaseChange(actor=owner.actor, lease_id=old['lease_id'], duration=60)),
                    (api.status, api.StatusRequest(actor=owner.actor, lease_id=old['lease_id']))):
                with self.assertRaises(api.HTTPException) as exc:
                    await operation(body, self.request)
                self.assertEqual(exc.exception.status_code, 409)

    async def test_holder_release_racing_requeue_is_honored_in_both_lock_orders(self):
        for release_first in (True, False):
            with self.subTest(release_first=release_first):
                await self._lapse_disk_low()
                owner = self.body('race-' + str(release_first))
                old = await api.request_lease(owner, self.request)
                action = await self._refuse_for_disk(old['lease_id'])
                entered, resume = asyncio.Event(), asyncio.Event()
                change = api.LeaseChange(actor=owner.actor, lease_id=old['lease_id'])
                receipt = api.ActionReceipt(action_id=action['action_id'], result={
                    'lease_id': str(old['lease_id']), 'released': True})
                if release_first:
                    original = api._record_activity
                    target = '_record_activity'
                    first_op, first_body = api.release, change
                    second_op, second_body = api.executor_complete, receipt
                else:
                    original = api._requeue_refused_grant
                    target = '_requeue_refused_grant'
                    first_op, first_body = api.executor_complete, receipt
                    second_op, second_body = api.release, change
                async def hold(conn, *args, **kwargs):
                    result = await original(conn, *args, **kwargs)
                    entered.set()
                    await resume.wait()
                    return result
                with patch.object(api, target, side_effect=hold):
                    first = asyncio.create_task(first_op(first_body, self.request))
                    try:
                        await asyncio.wait_for(entered.wait(), 5)
                        second = asyncio.create_task(second_op(second_body, self.request))
                        await asyncio.sleep(0)
                    finally:
                        resume.set()
                    results = await asyncio.wait_for(asyncio.gather(first, second), 5)
                released = results[0 if release_first else 1]
                async with self.pool.acquire() as conn:
                    rows = await conn.fetch('SELECT id,status,replaced_by FROM compute_leases WHERE owner=$1', owner.actor.pid)
                if release_first:
                    self.assertEqual(released, {'lease_id': old['lease_id'], 'status': 'releasing'})
                    self.assertEqual(len(rows), 1)
                    self.assertEqual(rows[0]['status'], 'failed')
                    self.assertIsNone(rows[0]['replaced_by'])
                else:
                    original_row = next(r for r in rows if r['id'] == old['lease_id'])
                    replacement = next(r for r in rows if r['id'] != old['lease_id'])
                    self.assertEqual(original_row['replaced_by'], replacement['id'])
                    self.assertEqual(released, {'lease_id': replacement['id'], 'status': 'released'})
                    self.assertEqual(replacement['status'], 'released')

    async def test_a_disk_refused_iteration_grant_does_not_requeue(self):
        owner = self.body('iteration').model_copy(update={'iteration': True})
        refused = await api.request_lease(owner, self.request)
        release = await self._refuse_for_disk(refused['lease_id'])
        self.assertNotIn('requeue', release['payload'])
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(refused['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            row = await conn.fetchrow('SELECT status,grant_refusals FROM compute_leases WHERE id=$1', refused['lease_id'])
            self.assertEqual(tuple(row.values()), ('failed', 1))
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases WHERE owner=$1', owner.actor.pid), 1)

    async def test_enable_keeps_disk_low_marks_and_does_not_grant_waiters(self):
        owner = self.body('one')
        refused = await api.request_lease(owner, self.request)
        release = await self._refuse_for_disk(refused['lease_id'])
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(refused['lease_id']), 'released': True}), self.request)
        async with self.pool.acquire() as conn:
            marked = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
        for clear in (False, True):
            with self.subTest(clear_quarantine=clear):
                if clear:
                    async with self.pool.acquire() as conn:
                        await conn.execute("""UPDATE compute_boxes SET enabled=false,
                            evidence=jsonb_set(evidence, '{quarantine_reason}', '"manual review"'::jsonb) WHERE name='d6'""")
                await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True,
                    node_max_slots=1, node_max_duration_seconds=86400, clear_quarantine=clear), self.request)
                async with self.pool.acquire() as conn:
                    evidence = api._json_object(await conn.fetchval("SELECT evidence FROM compute_boxes WHERE name='d6'"))
                    self.assertEqual(evidence['disk_low_until'], marked['disk_low_until'])
                    self.assertEqual(evidence['disk_low_reason'], marked['disk_low_reason'])
                    self.assertNotIn('quarantine_reason', evidence)
                    self.assertTrue(evidence['local_drained'])
                    self.assertEqual(await conn.fetchval("SELECT status FROM compute_leases WHERE owner=$1 AND status<>'failed'",
                                                        owner.actor.pid), 'queued')
                    self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE kind='grant' AND status<>'done'"), 0)

    async def test_disk_low_cancels_unsent_grants_including_iteration_but_keeps_claims(self):
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=[f'{i},{i + 8}' for i in range(6)])]
        with self.override_config(boxes):
            refused = await api.request_lease(self.body('refused'), self.request)
            grant = (await api.executor_poll(self.request))['action']
            claims = []
            for uid in ('claimed', 'expired-claim'):
                lease = await api.request_lease(self.body(uid), self.request)
                action = (await api.executor_poll(self.request))['action']
                self.assertEqual(action['lease_id'], lease['lease_id'])
                claims.append((lease, action))
            queued_owner = self.body('unsent')
            unsent = await api.request_lease(queued_owner, self.request)
            iteration_owner = self.body('iteration').model_copy(update={'iteration': True})
            iteration = await api.request_lease(iteration_owner, self.request)
            released_owner = self.body('released')
            released = await api.request_lease(released_owner, self.request)
            await api.release(api.LeaseChange(actor=released_owner.actor, lease_id=released['lease_id']), self.request)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_lease_actions SET claimed_until=now()-interval '1 second' WHERE id=$1",
                                   claims[1][1]['action_id'])
                original = {r['id']: r for r in await conn.fetch('SELECT * FROM compute_leases')}
                pending = await conn.fetch("SELECT id,lease_id FROM compute_lease_actions WHERE status='pending' AND kind='grant'")
                self.assertEqual(len(pending), 3)
            await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
                'lease_id': str(refused['lease_id']), 'refused': True,
                'error': 'insufficient free space on d6'}), self.request)
            async with self.pool.acquire() as conn:
                for action in pending:
                    cancelled = await conn.fetchrow('SELECT status,result FROM compute_lease_actions WHERE id=$1', action['id'])
                    self.assertEqual(cancelled['status'], 'done')
                    self.assertIn('disk low', cancelled['result']['cancelled'])
                for lease in (unsent, iteration):
                    row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
                    self.assertEqual(row['status'], 'queued')
                    self.assertEqual(row['created_at'], original[row['id']]['created_at'])
                    self.assertEqual(row['grant_refusals'], 0)
                    for key in ('box', 'cpuset', 'slot_ids', 'expires_at', 'ssh_target', 'granted_at'):
                        self.assertIsNone(row[key], key)
                affinity = await conn.fetchrow('SELECT box,slug FROM compute_iteration_affinity WHERE owner=$1', iteration_owner.actor.pid)
                self.assertIsNone(affinity)
                for lease, action in claims:
                    self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'granting')
                    self.assertEqual(await conn.fetchval('SELECT status FROM compute_lease_actions WHERE id=$1', action['action_id']), 'claimed')
                row = await conn.fetchrow('SELECT status,released_at FROM compute_leases WHERE id=$1', released['lease_id'])
                self.assertEqual(row['status'], 'released')
                self.assertIsNotNone(row['released_at'])
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases'), 6)
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE kind='release'"), 1)
            status = await api.status(api.StatusRequest(actor=iteration_owner.actor), self.request)
            self.assertNotIn('waiting_for_box', status['leases'][0])
            self.assertTrue(status['leases'][0]['waiting'].startswith('disk low on d6 until '))

    async def test_disk_low_does_not_cancel_a_pending_grant_with_an_old_claim(self):
        boxes = [dict(name='d6', ssh_target='d6', enabled=True, slots=['0,8', '1,9'])]
        with self.override_config(boxes):
            refused = await api.request_lease(self.body('refused'), self.request)
            grant = (await api.executor_poll(self.request))['action']
            attempted = await api.request_lease(self.body('attempted'), self.request)
            action = (await api.executor_poll(self.request))['action']
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_lease_actions SET status='pending' WHERE id=$1", action['action_id'])
            await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
                'lease_id': str(refused['lease_id']), 'refused': True,
                'error': 'insufficient free space on d6'}), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', attempted['lease_id']), 'granting')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_lease_actions WHERE id=$1', action['action_id']), 'pending')

    async def test_cancel_unsent_iteration_fallback_restores_the_warm_affinity(self):
        boxes = [dict(name='warm', ssh_target='warm', enabled=True, slots=['0,8']),
                 dict(name='cold', ssh_target='cold', enabled=True, slots=['1,9'])]
        with self.override_config(boxes, affinity_wait_max_seconds=600):
            owner, waiting = await self._pinned_waiter(pin_strict=False)
            async with self.pool.acquire() as conn:
                before = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', waiting['lease_id'])
                self.assertEqual((before['status'], before['box']), ('granting', 'cold'))
                snapshot = api._json_object(before['iteration_placement_snapshot'])
                self.assertEqual(snapshot['affinity'], {'box': 'warm', 'slug': 'Aff-Owner',
                                                       'workdir': '/home/cmlease/owners/Aff-Owner'})
                self.assertIsNotNone(before['affinity_fallback'])
                async with conn.transaction():
                    await api._lock(conn)
                    await api._mark_disk_low(conn, 'cold', 'insufficient free space on cold')
                    p, configured = api.settings()
                    await api._schedule(conn, p, configured)
                affinity = await conn.fetchrow('SELECT box,slug,workdir FROM compute_iteration_affinity WHERE owner=$1', owner.actor.pid)
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', waiting['lease_id'])
                self.assertEqual(dict(affinity), snapshot['affinity'])
                self.assertEqual(row['status'], 'queued')
                for key in ('affinity_fallback', 'previous_iteration_box', 'previous_iteration_workdir',
                            'iteration_placement_snapshot', 'box', 'slot_ids'):
                    self.assertIsNone(row[key], key)
            status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
            self.assertEqual(status['leases'][0]['waiting_for_box'], 'warm')
            self.assertEqual(status['queue_summary']['affinity_fallbacks_24h'], 0)

    async def _assert_first_iteration_cancellation_restores_no_affinity(self, *, pin_strict):
        boxes = [dict(name=name, ssh_target=name, enabled=True, slots=['0,8']) for name in ('d6', 'd7')]
        with self.override_config(boxes):
            await self.enable_test_boxes(boxes)
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=false WHERE name='d7'")
            owner = self.body('iteration').model_copy(update={'iteration': True, 'pin_strict': pin_strict})
            lease = await api.request_lease(owner, self.request)
            async with self.pool.acquire() as conn:
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
                snapshot = api._json_object(row['iteration_placement_snapshot'])
                self.assertIsNone(snapshot['affinity'])
                self.assertEqual((row['status'], row['box']), ('granting', 'd6'))
                async with conn.transaction():
                    await api._lock(conn)
                    await api._mark_disk_low(conn, 'd6', 'insufficient free space on d6')
                self.assertIsNone(await conn.fetchrow('SELECT * FROM compute_iteration_affinity WHERE owner=$1', owner.actor.pid))
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
                self.assertEqual(row['status'], 'queued')
                for key in ('affinity_fallback', 'previous_iteration_box', 'previous_iteration_workdir',
                            'iteration_placement_snapshot', 'box'):
                    self.assertIsNone(row[key], key)
                # With no speculative pin left, even pin_strict can use d7.
                async with conn.transaction():
                    await api._lock(conn)
                    await conn.execute("UPDATE compute_boxes SET enabled=true WHERE name='d7'")
                    p, configured = api.settings()
                    await api._schedule(conn, p, configured)
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
                self.assertEqual((row['status'], row['box'], row['pin_strict']), ('granting', 'd7', pin_strict))
                affinity = await conn.fetchrow('SELECT box,slug FROM compute_iteration_affinity WHERE owner=$1', owner.actor.pid)
                self.assertEqual((affinity['box'], affinity['slug']), ('d7', lease['iteration_slug']))

    async def test_cancel_first_iteration_grant_leaves_no_affinity(self):
        await self._assert_first_iteration_cancellation_restores_no_affinity(pin_strict=False)

    async def test_cancel_first_pin_strict_iteration_can_place_elsewhere(self):
        await self._assert_first_iteration_cancellation_restores_no_affinity(pin_strict=True)

    async def test_cancel_unsent_fresh_iteration_preserves_its_request_metadata(self):
        owner = self.body('fresh').model_copy(update={'iteration': True, 'fresh': True})
        async with self.pool.acquire() as conn:
            await conn.execute("""INSERT INTO compute_iteration_affinity(owner,box,slug,workdir)
                VALUES ($1,'d6','warm','/home/cmlease/owners/warm')""", owner.actor.pid)
        lease = await api.request_lease(owner, self.request)
        async with self.pool.acquire() as conn:
            async with conn.transaction():
                await api._lock(conn)
                await api._mark_disk_low(conn, 'd6', 'insufficient free space on d6')
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', lease['lease_id'])
            self.assertEqual(row['status'], 'queued')
            self.assertEqual((row['previous_iteration_box'], row['previous_iteration_workdir']),
                             ('d6', '/home/cmlease/owners/warm'))
            self.assertIsNone(row['affinity_fallback'])
            self.assertIsNone(row['iteration_placement_snapshot'])
            self.assertIsNone(await conn.fetchrow('SELECT * FROM compute_iteration_affinity WHERE owner=$1', owner.actor.pid))

    async def test_disk_low_leaves_a_legacy_iteration_grant_without_a_snapshot_alone(self):
        owner = self.body('legacy').model_copy(update={'iteration': True})
        lease = await api.request_lease(owner, self.request)
        async with self.pool.acquire() as conn:
            await conn.execute('UPDATE compute_leases SET iteration_placement_snapshot=NULL WHERE id=$1', lease['lease_id'])
            before = await conn.fetchrow('SELECT * FROM compute_iteration_affinity WHERE owner=$1', owner.actor.pid)
            async with conn.transaction():
                await api._lock(conn)
                await api._mark_disk_low(conn, 'd6', 'insufficient free space on d6')
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', lease['lease_id']), 'granting')
            self.assertEqual(await conn.fetchval("SELECT status FROM compute_lease_actions WHERE lease_id=$1 AND kind='grant'", lease['lease_id']), 'pending')
            self.assertEqual(await conn.fetchrow('SELECT * FROM compute_iteration_affinity WHERE owner=$1', owner.actor.pid), before)

    async def test_status_uses_one_disk_mark_snapshot_and_resumes_advice_after_expiry(self):
        owner = self.body('waiting').model_copy(update={'boxes': ['d6']})
        until = api.datetime.now(api.timezone.utc) + timedelta(minutes=5)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_boxes SET evidence=$1::jsonb WHERE name='d6'",
                               {'disk_low_until': until.isoformat(), 'disk_low_reason': 'insufficient free space'})
        queued = await api.request_lease(owner, self.request)
        self.assertEqual(queued['status'], 'queued')
        # A second evaluation would cross expiry. Status must use the first
        # evaluation for its pool entry, queue advice and holder wait reason.
        with patch.object(api, '_disk_low_until', side_effect=[until, None]) as mark, \
             patch.object(api, '_queue_summary', wraps=api._queue_summary) as summary:
            status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
        self.assertEqual(mark.call_count, 1)
        self.assertEqual(summary.call_args.args[2], [])
        self.assertEqual(status['pool'][0]['disk_low_until'], until.isoformat())
        wait = f'disk low on d6 until {until:%H:%MZ}'
        self.assertEqual(status['queue_summary']['head'][0]['waiting_for'], wait)
        self.assertEqual(status['queue'][0]['waiting'], wait)
        self.assertEqual(status['leases'][0]['waiting'], wait)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_boxes SET evidence=$1::jsonb WHERE name='d6'",
                               {'disk_low_until': (until - timedelta(minutes=10)).isoformat(),
                                'disk_low_reason': 'insufficient free space'})
        with patch.object(api, '_queue_summary', wraps=api._queue_summary) as summary:
            status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
        self.assertEqual([b.name for b in summary.call_args.args[2]], ['d6'])
        self.assertNotIn('disk_low_until', status['pool'][0])
        self.assertNotIn('disk_low_reason', status['pool'][0])
        self.assertNotIn('waiting', status['leases'][0])
        self.assertNotIn('waiting', status['queue'][0])
        self.assertEqual(status['queue_summary']['head'][0]['waiting_for'], 'grantable now on d6 (boxes: d6)')

    async def test_capacity_refusal_quarantines_box_until_explicit_clear(self):
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        receipt = api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(granted['lease_id']), 'refused': True, 'error': 'box capacity exceeded'})
        with self.assertLogs('cm.api.compute', level='WARNING') as logs:
            await api.executor_complete(receipt, self.request)
            await api.executor_complete(receipt, self.request)
        self.assertEqual(len(logs.output), 1)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE text LIKE '%box d6 quarantined%'"), 1)
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid=$1", owner.actor.pid), 1)
            box = await conn.fetchrow("SELECT enabled,evidence FROM compute_boxes WHERE name='d6'")
            self.assertFalse(box['enabled'])
            self.assertEqual(api._json_object(box['evidence'])['quarantine_reason'], 'node refused grant: box capacity exceeded')
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        self.assertTrue(status['pool'][0]['quarantined'])
        self.assertEqual(status['pool'][0]['quarantine_reason'], 'node refused grant: box capacity exceeded')
        with self.assertRaises(api.HTTPException) as exc:
            await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True,
                                                   node_max_slots=1, node_max_duration_seconds=43200), self.request)
        self.assertEqual(exc.exception.status_code, 409)
        self.assertIn('quarantined', exc.exception.detail)
        release = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(granted['lease_id']), 'released': True, 'already_absent': True}), self.request)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        self.assertEqual(next(x for x in status['leases'] if x['id'] == granted['lease_id'])['status'], 'failed')
        await api.executor_enable(api.BoxEnable(box='d6', local_drained=True, node_drained=True,
                                               node_max_slots=1, node_max_duration_seconds=43200, clear_quarantine=True), self.request)
        self.assertEqual((await api.request_lease(self.body('two'), self.request))['status'], 'granting')

    async def test_quarantine_notifies_configured_operator_once(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        cfg['policy']['quarantine_operator_pid'] = 'agent:operator-daemon:operator-session'
        config.write_text(json.dumps(cfg))
        try:
            lease = await api.request_lease(self.body('owner'), self.request)
            action = (await api.executor_poll(self.request))['action']
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
            receipt = api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'bad config'})
            await api.executor_complete(receipt, self.request)
            await api.executor_complete(receipt, self.request)
            async with self.pool.acquire() as conn:
                rows = await conn.fetch("SELECT pid,text FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND kind='compute_lease'")
                self.assertEqual(len(rows), 2)
                operator = next(row for row in rows if row['pid'] == cfg['policy']['quarantine_operator_pid'])
                self.assertIn('box d6 quarantined', operator['text'])
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid=$1", self.body('owner').actor.pid), 1)
        finally:
            config.write_text(original)

    async def test_new_quarantine_reason_is_recorded_and_operator_notified_once(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        cfg['policy']['quarantine_operator_pid'] = 'agent:ops:watcher'
        config.write_text(json.dumps(cfg))
        try:
            owner = self.body('owner')
            lease = await api.request_lease(owner, self.request)
            grant = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=grant['action_id'], result={
                'lease_id': str(lease['lease_id']), 'refused': True, 'error': 'box capacity exceeded'}), self.request)
            release = (await api.executor_poll(self.request))['action']
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second' WHERE id=$1", lease['lease_id'])
            receipt = api.ActionReceipt(action_id=release['action_id'], result={
                'lease_id': str(lease['lease_id']), 'retryable': True, 'error': 'bad config'})
            await api.executor_complete(receipt, self.request)
            await api.executor_complete(receipt, self.request)
            result = await api.status(api.StatusRequest(actor=owner.actor, lease_id=lease['lease_id']), self.request)
            self.assertEqual(result['pool'][0]['quarantine_reasons'], [
                'node refused grant: box capacity exceeded',
                'expired release remains unconfirmed after retryable node error'])
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid='agent:ops:watcher'"), 2)
        finally:
            config.write_text(original)

    async def test_multiple_expired_grants_warn_and_notify_operator_once_per_box(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = ['0,8', '1,9']
        cfg['policy']['quarantine_operator_pid'] = 'agent:ops:watcher'
        config.write_text(json.dumps(cfg))
        try:
            leases = [await api.request_lease(self.body(name), self.request) for name in ('one', 'two')]
            actions = [(await api.executor_poll(self.request))['action'] for _ in leases]
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_leases SET expires_at=now()-interval '1 second'")
            with self.assertLogs('cm.api.compute', level='WARNING') as logs:
                receipts = [api.ActionReceipt(action_id=action['action_id'], result={
                    'lease_id': str(action['lease_id']), 'retryable': True, 'error': 'bad config'})
                    for action in actions]
                arrived = 0
                barrier = asyncio.Event()
                original_lock = api._lock
                async def overlapping_lock(conn):
                    nonlocal arrived
                    arrived += 1
                    if arrived == 2:
                        barrier.set()
                    await asyncio.wait_for(barrier.wait(), timeout=5)
                    await original_lock(conn)
                with patch.object(api, '_lock', side_effect=overlapping_lock):
                    await asyncio.gather(*(api.executor_complete(receipt, self.request) for receipt in receipts))
                await asyncio.gather(*(api.executor_complete(receipt, self.request) for receipt in receipts))
            self.assertEqual(len(logs.output), 1)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid='agent:ops:watcher'"), 1)
                for name in ('one', 'two'):
                    self.assertEqual(await conn.fetchval("SELECT count(*) FROM item_pushes WHERE dedupe NOT LIKE 'compute-lease-granted:%' AND pid=$1", self.body(name).actor.pid), 1)
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE status='granting'"), 2)
        finally:
            config.write_text(original)

    async def test_pre_enable_remembers_quarantined_or_mismatched_boxes(self):
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_boxes SET enabled=false, ever_enabled=true WHERE name='d6'")
        report = await api.executor_pre_enable(self.request)
        self.assertTrue(report['has_ever_enabled'])
        self.assertEqual(report['enabled_boxes'], [])
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_boxes SET ever_enabled=false, evidence='{}'::jsonb WHERE name='d6'")
        self.assertFalse((await api.executor_pre_enable(self.request))['has_ever_enabled'])
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_boxes SET evidence=$1::jsonb WHERE name='d6'", json.dumps({'quarantine_reason': 'old refusal'}))
        self.assertTrue((await api.executor_pre_enable(self.request))['has_ever_enabled'])

    async def test_pre_enable_reports_legacy_queue_without_modifying_rows(self):
        async with self.pool.acquire() as conn:
            await conn.execute('UPDATE compute_boxes SET enabled=false')
            big = await self._queue_for_team(conn, 'a', 8, 1)
            small = await self._queue_for_team(conn, 'b', 1, 2)
        result = await api.executor_pre_enable(self.request)
        self.assertEqual(result['queued_count'], 2)
        self.assertEqual(result['enabled_boxes'], [])
        rows = {row['lease_id']: row for row in result['queued']}
        self.assertTrue(rows[big]['missing_justification'])
        self.assertFalse(rows[small]['missing_justification'])
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_leases WHERE status='queued'"), 2)
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = [f'{i},{i+8}' for i in range(8)]
        cfg_path.write_text(json.dumps(cfg))
        try:
            async with self.pool.acquire() as conn:
                await conn.execute('UPDATE compute_boxes SET enabled=true')
            status = await api.status(api.StatusRequest(actor=self.body('a-1').actor, lease_id=big), self.request)
            lease = next(item for item in status['leases'] if item['id'] == big)
            self.assertTrue(lease['missing_justification'])
            self.assertEqual(lease['waiting'], 'justification required')
        finally:
            cfg_path.write_text(original)

    async def test_box_disabled_in_config_cannot_accept_requests(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['enabled'] = False  # database row is still enabled
        cfg_path.write_text(json.dumps(cfg))
        try:
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(self.body('config-off'), self.request)
            self.assertEqual(exc.exception.status_code, 409)
            self.assertEqual(exc.exception.detail, 'no enabled box fits this request')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases'), 0)
        finally:
            cfg_path.write_text(original)

    async def test_configured_iap_prefix_preserves_job_arguments(self):
        import shlex
        fake_gcloud = self.root / 'gcloud stub'
        fake_gcloud.write_text('#!/usr/bin/python3\nimport json,sys\nprint(json.dumps(sys.argv[1:]))\n')
        fake_gcloud.chmod(0o700)
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        route = [str(fake_gcloud), 'compute', 'ssh', 'instance-name', '--project=prediction-market-scalper',
                 '--zone=us-east4-b', '--tunnel-through-iap']
        cfg['boxes'][0]['run_argv'] = route
        cfg_path.write_text(json.dumps(cfg))
        try:
            owner = self.body('prefix')
            granted = await api.request_lease(owner, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(granted['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
            status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
            lease = next(x for x in status['leases'] if x['id'] == granted['lease_id'])
            self.assertEqual(lease['ssh_target'], 'd6')
            job = ['/bin/echo', 'space value', "single'quote", '$(not-executed);`also-not`', '', 'line\n\n']
            command = lease['run_prefix'] + ' ' + shlex.join(job)
            output = subprocess.run(['/bin/sh', '-c', command], check=True, capture_output=True, text=True).stdout
            arguments = json.loads(output)
            self.assertEqual(arguments[:-2], route[1:])
            self.assertEqual(arguments[-2], '--command')
            self.assertEqual(shlex.split(arguments[-1]), ['sudo', '-n', '/usr/local/bin/cm-lease',
                             'run', '--lease-id', str(granted['lease_id']), *job])
            junit_command = lease['run_prefix'] + ' ' + shlex.join(['--junit', 'result.xml', '--', '/bin/true'])
            arguments = json.loads(subprocess.run(['/bin/sh', '-c', junit_command], check=True, capture_output=True, text=True).stdout)
            self.assertEqual(shlex.split(arguments[-1])[-4:], ['--junit', 'result.xml', '--', '/bin/true'])
        finally:
            cfg_path.write_text(original)

    async def test_ssh_alias_prefix_remains_available_without_run_argv(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0].pop('run_argv', None)
        cfg_path.write_text(json.dumps(cfg))
        try:
            owner = self.body('alias')
            granted = await api.request_lease(owner, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(granted['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
            status = await api.status(api.StatusRequest(actor=owner.actor), self.request)
            lease = next(x for x in status['leases'] if x['id'] == granted['lease_id'])
            self.assertEqual(lease['run_prefix'], f"ssh d6 sudo -n /usr/local/bin/cm-lease run --lease-id {granted['lease_id']}")
        finally:
            cfg_path.write_text(original)

    async def test_invalid_run_argv_disables_only_its_box(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        try:
            for value in ([], ['gcloud', ''], ['gcloud', 1], ['gcloud', 'bad\0arg'], 'gcloud'):
                cfg['boxes'][0]['run_argv'] = value
                cfg_path.write_text(json.dumps(cfg))
                with self.subTest(value=value):
                    _, boxes = api.settings()
                    self.assertFalse(boxes[0].configured_enabled)
                    self.assertIn('run_argv', boxes[0].config_error)
        finally:
            cfg_path.write_text(original)

    async def test_transport_failure_window_must_be_a_positive_integer(self):
        config = self.root / 'pool.json'
        original = config.read_text()
        cfg = json.loads(original)
        try:
            for value in (0, -1, True, 1.5, '300', None):
                cfg['policy']['transport_failure_window_seconds'] = value
                config.write_text(json.dumps(cfg))
                with self.subTest(value=value), self.assertRaises(api.HTTPException) as exc:
                    api.settings()
                self.assertEqual(exc.exception.status_code, 503)
            cfg['policy'].pop('transport_failure_window_seconds')
            config.write_text(json.dumps(cfg))
            self.assertEqual(api.settings()[0]['transport_failure_window_seconds'], 300)
        finally:
            config.write_text(original)

    async def test_reclaim_grace_policy_requires_at_least_ten_minutes(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        try:
            for value in (0, 599, True, 600.0, '600'):
                cfg['policy']['reclaim_notice_grace_seconds'] = value
                cfg_path.write_text(json.dumps(cfg))
                with self.subTest(value=value), self.assertRaises(api.HTTPException) as exc:
                    api.settings()
                self.assertEqual(exc.exception.status_code, 503)
            cfg['policy']['reclaim_notice_grace_seconds'] = 900
            cfg_path.write_text(json.dumps(cfg))
            self.assertEqual(api.settings()[0]['reclaim_notice_grace_seconds'], 900)
        finally:
            cfg_path.write_text(original)

    async def test_request_rejects_resources_larger_than_any_configured_box(self):
        body = self.body('large')
        body.cpus, body.mem_gb = 4, 16  # configured box has only one slot
        with self.assertRaises(api.HTTPException) as exc:
            await api.request_lease(body, self.request)
        self.assertEqual(exc.exception.status_code, 422)
        self.assertIn('cannot fit any configured box', exc.exception.detail)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_leases'), 0)
        body.cpus, body.mem_gb = 2, 17  # memory also makes this a two-slot request
        with self.assertRaises(api.HTTPException) as exc:
            await api.request_lease(body, self.request)
        self.assertIn('cannot fit any configured box', exc.exception.detail)

    async def test_real_request_requires_separate_justification_above_four_slots(self):
        await self._assert_real_justification(False)

    async def test_real_iteration_request_requires_separate_justification_above_four_slots(self):
        await self._assert_real_justification(True)

    async def _assert_real_justification(self, iteration):
        import httpx
        import uuid
        from fastapi import FastAPI
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = [f'{i},{i+8}' for i in range(8)]
        cfg_path.write_text(json.dumps(cfg))
        try:
            app = FastAPI()
            app.state.pool = self.pool
            app.dependency_overrides[api.verify_token] = lambda: None
            app.include_router(api.router)
            request = {'actor': self.body('large').actor.model_dump(), 'cpus': 10, 'mem_gb': 80,
                       'duration': 300, 'priority': 'normal', 'purpose': 'tests', 'class': 'burst', 'iteration': iteration}
            async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url='http://test') as client:
                denied = await client.post('/compute/request', json=request)
                self.assertEqual(denied.status_code, 422)
                self.assertIn('justification', denied.json()['detail'])
                request['justification'] = 'five slots are needed for this parallel test'
                accepted = await client.post('/compute/request', json=request)
                self.assertEqual(accepted.status_code, 200)
                self.assertEqual(accepted.json()['status'], 'granting')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT justification FROM compute_leases WHERE id=$1',
                    uuid.UUID(accepted.json()['lease_id'])), request['justification'])
        finally:
            cfg_path.write_text(original)

    async def test_unavailable_wide_box_does_not_pin_team_queue(self):
        import uuid
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'] = [dict(name='d6', ssh_target='d6', enabled=True,
                             slots=[f'{i},{i+8}' for i in range(7)]),
                        dict(name='df2', ssh_target='df2', enabled=True,
                             slots=[f'{i},{i+8}' for i in range(8)])]
        # A is already at its soft cap. B's eight-slot waiter fits only the
        # disabled box and therefore must not activate the cap for A.
        cfg['policy']['max_slots_per_team'] = 5
        cfg_path.write_text(json.dumps(cfg))
        try:
            team_a, team_b = uuid.uuid4(), uuid.uuid4()
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO compute_boxes (name,enabled,checked_at,evidence) VALUES ('df2',false,now(),'{}'::jsonb)")
                for uid, team in [('a-big', team_a), ('a-small', team_a), ('b-big', team_b)]:
                    await conn.execute('INSERT INTO members (id,primary_team_id) VALUES ($1,$2)', uid, team)
                    await conn.execute('INSERT INTO incarnations (member_id,pid) VALUES ($1,$2)', uid, f'agent:d:{uid}')
                for i in range(5):
                    await conn.execute("""INSERT INTO compute_leases
                        (id,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids,expires_at)
                        VALUES ($1,$2,$3,'running','normal','burst',2,16,300,'active','d6',$4,now()+interval '5 minutes')""",
                        uuid.uuid4(), f'agent:d:running{i}', str(team_a), [cfg['boxes'][0]['slots'][i]])
            # Rows already queued before this admission check still must not
            # pin the team or activate the soft cap after df2 is disabled.
            async with self.pool.acquire() as conn:
                first = {'lease_id': await self._queue_for_team(conn, str(team_a), 8, 1)}
                second = {'lease_id': await self._queue_for_team(conn, str(team_b), 8, 2)}
                await conn.execute("UPDATE compute_leases SET created_at=created_at-interval '1 minute' WHERE id=ANY($1::uuid[])",
                                   [first['lease_id'], second['lease_id']])
            a_big = self.body(f'{team_a}-1')
            small = await api.request_lease(self.body('a-small'), self.request)
            self.assertEqual(small['status'], 'granting')
            status = await api.status(api.StatusRequest(actor=a_big.actor, lease_id=first['lease_id']), self.request)
            self.assertEqual(status['leases'][0]['waiting'], 'no enabled box fits')
            waiting = {entry['lease_id']: entry.get('waiting') for entry in status['queue']}
            self.assertEqual(waiting[first['lease_id']], 'no enabled box fits')
            self.assertNotIn(second['lease_id'], waiting)
            # Configuration-level disablement has the same status semantics.
            cfg['boxes'][1]['enabled'] = False
            cfg_path.write_text(json.dumps(cfg))
            status = await api.status(api.StatusRequest(actor=a_big.actor, lease_id=first['lease_id']), self.request)
            self.assertEqual(status['leases'][0]['waiting'], 'no enabled box fits')
            config_disabled = self.body('config-disabled')
            config_disabled.cpus, config_disabled.mem_gb = 16, 128
            config_disabled.justification = 'requires eight slots'
            with self.assertRaises(api.HTTPException) as exc:
                await api.request_lease(config_disabled, self.request)
            self.assertEqual(exc.exception.status_code, 409)
            cfg['boxes'][1]['enabled'] = True
            cfg_path.write_text(json.dumps(cfg))
            async with self.pool.acquire() as conn:
                await conn.execute("UPDATE compute_boxes SET enabled=true WHERE name='df2'")
            status = await api.status(api.StatusRequest(actor=a_big.actor, lease_id=first['lease_id']), self.request)
            self.assertEqual(status['leases'][0]['waiting'], 'justification required')
            self.assertEqual(status['queue'][0]['waiting'], 'justification required')
        finally:
            cfg_path.write_text(original)

    async def test_refused_extension_still_acknowledges_idle_notice(self):
        owner = self.body('one')
        result = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.request_lease(self.body('two'), self.request)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '3 hours' WHERE id=$1", result['lease_id'])
        with self.assertRaises(api.HTTPException) as exc:
            await api.extend(api.LeaseChange(actor=owner.actor, lease_id=result['lease_id'], duration=60), self.request)
        self.assertEqual(exc.exception.status_code, 409)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT last_activity_at > now()-interval '1 minute' FROM compute_leases WHERE id=$1", result['lease_id']))

    async def test_status_only_answers_an_issued_notice(self):
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(granted['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '3 hours' WHERE id=$1", granted['lease_id'])
        await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        async with self.pool.acquire() as conn, conn.transaction():
            before = await conn.fetchval('SELECT last_activity_at FROM compute_leases WHERE id=$1', granted['lease_id'])
            self.assertTrue(await conn.fetchval("SELECT $1::timestamptz < now()-interval '2 hours'", before))
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
            await api._notice_action(conn, row, 'idle_notice')
        await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        async with self.pool.acquire() as conn:
            answered = await conn.fetchval('SELECT answered_at FROM compute_lease_notices WHERE lease_id=$1', granted['lease_id'])
            self.assertIsNotNone(answered)
            self.assertTrue(await conn.fetchval('SELECT last_activity_at > $2 FROM compute_leases WHERE id=$1', granted['lease_id'], before))
            await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '3 hours' WHERE id=$1", granted['lease_id'])
        await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT last_activity_at < now()-interval '2 hours' FROM compute_leases WHERE id=$1", granted['lease_id']))

    async def test_cancel_during_grant_keeps_slot_until_node_teardown(self):
        owner = self.body('one')
        result = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        cancelled = await api.release(api.LeaseChange(actor=owner.actor, lease_id=result['lease_id']), self.request)
        self.assertEqual(cancelled['status'], 'release_requested')
        waiting = await api.request_lease(self.body('two'), self.request)
        self.assertEqual(waiting['status'], 'queued')
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', result['lease_id']), 'releasing')
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', waiting['lease_id']), 'queued')

    async def test_reclaim_waits_for_observed_final_notice(self):
        from datetime import datetime, timedelta, timezone
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.request_lease(self.body('two'), self.request)
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['policy'].update(idle_threshold_seconds=60, idle_answer_seconds=60, reclaim_notice_grace_seconds=900,
                             sample_max_gap_seconds=15, notice_expiry_guard_seconds=30)
        cfg_path.write_text(json.dumps(cfg))
        try:
            now = datetime.now(timezone.utc)
            async with self.pool.acquire() as conn, conn.transaction():
                await conn.execute("UPDATE compute_leases SET last_activity_at=$2, expires_at=$3 WHERE id=$1",
                    granted['lease_id'], now-timedelta(minutes=3), now+timedelta(hours=1))
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
                for age in (130, 65):
                    await api._notice_action(conn, row, 'idle_notice')
                    notice = await conn.fetchrow('SELECT action_id,push_id FROM compute_lease_notices WHERE sent_at IS NULL ORDER BY push_id DESC LIMIT 1')
                    await conn.execute("UPDATE compute_lease_actions SET status='done' WHERE id=$1", notice['action_id'])
                    await conn.execute('UPDATE compute_lease_notices SET sent_at=$2 WHERE action_id=$1', notice['action_id'], now-timedelta(seconds=age))
                    await conn.execute('UPDATE item_pushes SET delivered_at=$2 WHERE id=$1', notice['push_id'], now-timedelta(seconds=age))
                for i in range(7):
                    await conn.execute('INSERT INTO compute_lease_samples (lease_id,sampled_at,usage_usec) VALUES ($1,$2,$3)',
                        granted['lease_id'], now-timedelta(seconds=60-i*10), i*1_000_000)
                await conn.execute('INSERT INTO compute_lease_sampling_epochs (lease_id) VALUES ($1)', granted['lease_id'])
            await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=6_000_000), self.request)
            await api.executor_poll(self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', granted['lease_id']), 'active')
                push = await conn.fetchval("SELECT n.push_id FROM compute_lease_notices n JOIN compute_lease_actions a ON a.id=n.action_id WHERE a.kind='reclaim_notice'")
                self.assertIsNotNone(push)
                await conn.execute("UPDATE item_pushes SET delivered_at=now(), dropped_reason='offline' WHERE id=$1", push)
            self.assertIsNone((await api.executor_poll(self.request))['action'])
            # Failed delivery must not create a new notice every sample.
            for _ in range(2):
                await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=6_000_000), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE kind='reclaim_notice'"), 1)
                await conn.execute("UPDATE compute_leases SET last_activity_at=now()-interval '1 hour' WHERE id=$1", granted['lease_id'])
                await conn.execute("UPDATE compute_lease_actions SET created_at=now()-interval '901 seconds' WHERE kind='reclaim_notice'")
            await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=6_000_000), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval("SELECT count(*) FROM compute_lease_actions WHERE kind='reclaim_notice'"), 2)
                push = await conn.fetchval("""SELECT n.push_id FROM compute_lease_notices n JOIN compute_lease_actions a
                    ON a.id=n.action_id WHERE a.kind='reclaim_notice' AND a.status <> 'done'""")
                await conn.execute('UPDATE item_pushes SET delivered_at=now() WHERE id=$1', push)
            self.assertIsNone((await api.executor_poll(self.request))['action'])
            # An observed final notice must wait for the configured 15 minutes.
            await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=6_000_000), self.request)
            self.assertIsNone((await api.executor_poll(self.request))['action'])
            async with self.pool.acquire() as conn:
                await conn.execute('UPDATE compute_lease_notices SET sent_at=now()-interval \'601 seconds\' WHERE push_id=$1', push)
            await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=6_000_000), self.request)
            self.assertIsNone((await api.executor_poll(self.request))['action'])
            async with self.pool.acquire() as conn:
                await conn.execute('UPDATE compute_lease_notices SET sent_at=now()-interval \'901 seconds\' WHERE push_id=$1', push)
            await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=6_000_000), self.request)
            release = (await api.executor_poll(self.request))['action']
            self.assertEqual(release['kind'], 'release')
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', granted['lease_id']), 'releasing')
        finally:
            cfg_path.write_text(original)

    async def test_dropped_notice_never_counts_as_delivered(self):
        result = await api.request_lease(self.body('one'), self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn, conn.transaction():
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', result['lease_id'])
            await api._notice_action(conn, row, 'idle_notice')
            push = await conn.fetchval("SELECT push_id FROM compute_lease_notices WHERE lease_id=$1", result['lease_id'])
            await conn.execute("UPDATE item_pushes SET delivered_at=now(), dropped_reason='not observed' WHERE id=$1", push)
        await api.executor_poll(self.request)
        async with self.pool.acquire() as conn:
            notice = await conn.fetchrow("SELECT n.sent_at,a.status,a.result FROM compute_lease_notices n JOIN compute_lease_actions a ON a.id=n.action_id WHERE n.push_id=$1", push)
            self.assertIsNone(notice['sent_at'])
            self.assertEqual(notice['status'], 'done')
            self.assertEqual(notice['result'], {'delivered': False})

    async def test_gate_priority_is_visible_and_audited(self):
        body = self.body('gate')
        body.priority = 'v221-gate'
        body.purpose = 'EP ruling 123'
        with self.assertLogs('cm.api.compute', level='INFO') as logs:
            await api.request_lease(body, self.request)
        self.assertIn('agent:d:gate', logs.output[0])
        self.assertIn('EP ruling 123', logs.output[0])
        self.assertIn('v221-gate', logs.output[0])

    async def test_old_heartbeat_ack_cannot_confirm_lease_delivery(self):
        from datetime import datetime, timezone
        from dispatch import items_db
        async with self.pool.acquire() as conn:
            ident = await conn.fetchval("""INSERT INTO item_pushes
                (daemon_id,session_uid,pid,kind,text,dedupe)
                VALUES ('d','one','agent:d:one','compute_lease','notice','notice-1') RETURNING id""")
            now = datetime.now(timezone.utc)
            await items_db._ack_pushes(conn, 'd', [ident], [], now)
            self.assertIsNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', ident))
            await items_db._ack_pushes(conn, 'other', [], [ident], now)
            self.assertIsNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', ident))
            await items_db._ack_pushes(conn, 'd', [], [ident], now)
            self.assertIsNotNone(await conn.fetchval('SELECT delivered_at FROM item_pushes WHERE id=$1', ident))

    async def test_resumed_interval_resets_clock_before_any_reclaim(self):
        from datetime import datetime, timedelta, timezone
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.request_lease(self.body('two'), self.request)
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['policy'].update(idle_threshold_seconds=600, idle_answer_seconds=60,
                             sample_max_gap_seconds=20, notice_expiry_guard_seconds=30)
        cfg_path.write_text(json.dumps(cfg))
        try:
            now = datetime.now(timezone.utc)
            async with self.pool.acquire() as conn, conn.transaction():
                await conn.execute('UPDATE compute_leases SET last_activity_at=$2, expires_at=$3 WHERE id=$1',
                    granted['lease_id'], now-timedelta(hours=3), now+timedelta(hours=1))
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
                for age in (130, 65):
                    await api._notice_action(conn, row, 'idle_notice')
                    notice = await conn.fetchrow('SELECT action_id,push_id FROM compute_lease_notices WHERE sent_at IS NULL ORDER BY push_id DESC LIMIT 1')
                    await conn.execute("UPDATE compute_lease_actions SET status='done' WHERE id=$1", notice['action_id'])
                    await conn.execute('UPDATE compute_lease_notices SET sent_at=$2 WHERE action_id=$1', notice['action_id'], now-timedelta(seconds=age))
                    await conn.execute('UPDATE item_pushes SET delivered_at=$2 WHERE id=$1', notice['push_id'], now-timedelta(seconds=age))
                # A final notice has been observed, but no new CPU interval has been read yet.
                await api._notice_action(conn, row, 'reclaim_notice')
                push = await conn.fetchval('SELECT push_id FROM compute_lease_notices WHERE sent_at IS NULL')
                await conn.execute('UPDATE item_pushes SET delivered_at=now() WHERE id=$1', push)
                for i in range(61):
                    await conn.execute('INSERT INTO compute_lease_samples (lease_id,sampled_at,usage_usec) VALUES ($1,$2,0)',
                        granted['lease_id'], now-timedelta(seconds=610-i*10))
                await conn.execute('INSERT INTO compute_lease_sampling_epochs (lease_id) VALUES ($1)', granted['lease_id'])
            self.assertIsNone((await api.executor_poll(self.request))['action'])
            # One full-speed interval is only ~1.67% of the 10-minute window.
            await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=20_000_000), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', granted['lease_id']), 'active')
                self.assertTrue(await conn.fetchval("SELECT last_activity_at > now()-interval '10 seconds' FROM compute_leases WHERE id=$1", granted['lease_id']))
                self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_lease_notices WHERE lease_id=$1 AND invalidated_at IS NULL', granted['lease_id']), 0)
        finally:
            cfg_path.write_text(original)

    async def test_api_restart_requires_fresh_idle_window(self):
        from datetime import datetime, timedelta, timezone
        from fastapi import FastAPI
        from api import main

        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        now = datetime.now(timezone.utc)
        async with self.pool.acquire() as conn, conn.transaction():
            await conn.execute("UPDATE compute_leases SET last_activity_at=$2 WHERE id=$1",
                               granted['lease_id'], now-timedelta(hours=3))
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
            await api._notice_action(conn, row, 'idle_notice')
            await conn.execute('INSERT INTO compute_lease_samples (lease_id,sampled_at,usage_usec) VALUES ($1,$2,0)',
                               granted['lease_id'], now-timedelta(seconds=10))
            await conn.execute('INSERT INTO compute_lease_sampling_epochs (lease_id) VALUES ($1)', granted['lease_id'])

        async def wait_forever(*args):
            await asyncio.Event().wait()

        broker = MagicMock()
        broker.stop = AsyncMock()
        # Keep the real test pool open for tearDown while exercising startup.
        pool_proxy = SimpleNamespace(acquire=self.pool.acquire, close=AsyncMock())
        with patch.object(main.db, 'get_pool', AsyncMock(return_value=pool_proxy)), \
             patch.object(main.db, 'init_db', AsyncMock()), \
             patch.object(main, 'dispatch_loop', wait_forever), \
             patch.object(main, 'warm_pool_loop', wait_forever), \
             patch.object(main, 'change_log_maintenance_loop', wait_forever), \
             patch.object(main, 'board_loop', wait_forever), \
             patch.object(main, 'ChangeBroker', return_value=broker):
            async with main.lifespan(FastAPI()):
                async with self.pool.acquire() as conn:
                    self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_lease_sampling_epochs'), 0)
                await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=0), self.request)
                async with self.pool.acquire() as conn:
                    self.assertTrue(await conn.fetchval("SELECT last_activity_at > now()-interval '10 seconds' FROM compute_leases WHERE id=$1", granted['lease_id']))
                    self.assertEqual(await conn.fetchval('SELECT count(*) FROM compute_lease_notices WHERE invalidated_at IS NULL'), 0)

    async def test_status_answer_precedes_delayed_delivery_ack(self):
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        async with self.pool.acquire() as conn, conn.transaction():
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
            await api._notice_action(conn, row, 'idle_notice')
            push = await conn.fetchval('SELECT push_id FROM compute_lease_notices WHERE lease_id=$1', granted['lease_id'])
        await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        async with self.pool.acquire() as conn:
            await conn.execute("UPDATE item_pushes SET delivered_at=now()+interval '1 second' WHERE id=$1", push)
        await api.executor_poll(self.request)
        async with self.pool.acquire() as conn:
            notice = await conn.fetchrow('SELECT n.answered_at,n.sent_at,l.last_activity_at FROM compute_lease_notices n JOIN compute_leases l ON l.id=n.lease_id WHERE n.push_id=$1', push)
            self.assertIsNotNone(notice['answered_at'])
            self.assertGreater(notice['sent_at'], notice['last_activity_at'])
            self.assertEqual(await conn.fetchval("""SELECT count(*) FROM compute_lease_notices n
                JOIN compute_lease_actions a ON a.id=n.action_id WHERE n.lease_id=$1
                AND a.kind='idle_notice' AND n.answered_at IS NULL""", granted['lease_id']), 0)

    async def test_confirmed_missing_extension_retains_slot_until_release_ack(self):
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
        await api.extend(api.LeaseChange(actor=owner.actor, lease_id=granted['lease_id'], duration=60), self.request)
        extend_action = (await api.executor_poll(self.request))['action']
        self.assertEqual(extend_action['kind'], 'extend')
        await api.executor_complete(api.ActionReceipt(action_id=extend_action['action_id'], result={
            'lease_id': str(granted['lease_id']), 'absent': True, 'unit_inactive': True}), self.request)
        waiting = await api.request_lease(self.body('two'), self.request)
        self.assertEqual(waiting['status'], 'queued')
        release = (await api.executor_poll(self.request))['action']
        self.assertEqual(release['kind'], 'release')
        await api.executor_complete(api.ActionReceipt(action_id=release['action_id'], result={
            'lease_id': str(granted['lease_id']), 'released': True, 'already_absent': True}), self.request)
        async with self.pool.acquire() as conn:
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', waiting['lease_id']), 'granting')
            self.assertIn('node lease absent', await conn.fetchval('SELECT error FROM compute_leases WHERE id=$1', granted['lease_id']))
            result = await conn.fetchval('SELECT result FROM compute_lease_actions WHERE id=$1', extend_action['action_id'])
            self.assertIs(result['ok'], False)
        status = await api.status(api.StatusRequest(actor=owner.actor, lease_id=granted['lease_id']), self.request)
        terminal = next(lease for lease in status['leases'] if lease['id'] == granted['lease_id'])
        self.assertEqual(terminal['status'], 'released')
        self.assertIn('extension failed', terminal['error'])

    async def test_soft_cap_ineligible_head_yields_to_other_team(self):
        import uuid
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = ['0,8', '1,9']
        cfg['policy']['max_slots_per_team'] = 1
        cfg_path.write_text(json.dumps(cfg))
        try:
            teams = {'a': uuid.uuid4(), 'b': uuid.uuid4(), 'c': uuid.uuid4()}
            async with self.pool.acquire() as conn:
                for uid, team in [('a1', 'a'), ('a2', 'a'), ('b', 'b'), ('c', 'c')]:
                    await conn.execute('INSERT INTO members (id,primary_team_id) VALUES ($1,$2)', uid, teams[team])
                    await conn.execute('INSERT INTO incarnations (member_id,pid) VALUES ($1,$2)', uid, f'agent:d:{uid}')
            async def activate(uid):
                body = self.body(uid)
                lease = await api.request_lease(body, self.request)
                action = (await api.executor_poll(self.request))['action']
                await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                    'lease_id': str(action['lease_id']), 'configured': True, 'workdir': '/work/id'}), self.request)
                return body, lease
            _, first = await activate('a1')
            c_body, c = await activate('c')
            a_wait = await api.request_lease(self.body('a2'), self.request)
            b_wait = await api.request_lease(self.body('b'), self.request)
            self.assertEqual((a_wait['status'], b_wait['status']), ('queued', 'queued'))
            await api.release(api.LeaseChange(actor=c_body.actor, lease_id=c['lease_id']), self.request)
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['kind'], 'release')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(c['lease_id']), 'released': True}), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', a_wait['lease_id']), 'queued')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', b_wait['lease_id']), 'granting')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', first['lease_id']), 'active')
        finally:
            cfg_path.write_text(original)

    async def _setup_two_busy_teams(self):
        import uuid
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'] = [dict(name=f'box{i}', ssh_target=f'box{i}', enabled=True,
                             slots=[f'{j},{j+8}' for j in range(8)]) for i in range(4)]
        cfg['policy']['max_slots_per_team'] = 12
        cfg_path.write_text(json.dumps(cfg))
        async with self.pool.acquire() as conn:
            for box in cfg['boxes']:
                await conn.execute("INSERT INTO compute_boxes (name,enabled,checked_at,evidence) VALUES ($1,true,now(),'{}'::jsonb)", box['name'])
            for i in range(22):
                box, slot = cfg['boxes'][i // 8], i % 8
                await conn.execute("""INSERT INTO compute_leases
                    (id,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,status,box,slot_ids,expires_at)
                    VALUES ($1,$2,$3,'running','normal','burst',2,16,300,'active',$4,$5,now()+interval '5 minutes')""",
                    uuid.uuid4(), f'agent:d:running{i}', 'a' if i % 2 == 0 else 'b', box['name'], [box['slots'][slot]])
        return cfg_path, original

    async def _queue_for_team(self, conn, team, slots, order, priority='normal'):
        import uuid
        ident = uuid.uuid4()
        await conn.execute("""INSERT INTO compute_leases
            (id,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,status,created_at)
            VALUES ($1,$2,$3,'queued test',$4,'burst',$5,$6,300,'queued',now()+make_interval(secs => $7))""",
            ident, f'agent:d:{team}-{order}', team, priority, slots * 2, slots * 16, order)
        return ident

    async def test_soft_deferred_head_blocks_later_requests_from_each_team(self):
        cfg_path, original = await self._setup_two_busy_teams()
        try:
            p, boxes = api.settings()
            async with self.pool.acquire() as conn, conn.transaction():
                a_big = await self._queue_for_team(conn, 'a', 4, 1)
                b_big = await self._queue_for_team(conn, 'b', 4, 2)
                a_small = await self._queue_for_team(conn, 'a', 1, 3)
                b_small = await self._queue_for_team(conn, 'b', 1, 4, 'low')
                c_small = await self._queue_for_team(conn, 'c', 1, 5, 'low')
                await api._schedule(conn, p, boxes)
                await api._schedule(conn, p, boxes)  # another poll must not rotate small leases in
                for ident in (a_big, b_big, a_small, b_small):
                    self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', ident), 'queued')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', c_small), 'granting')
                # Once A's head goes away, its later request is eligible again.
                await conn.execute("UPDATE compute_leases SET status='failed' WHERE id=$1", a_big)
                await api._schedule(conn, p, boxes)
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', a_small), 'granting')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', b_small), 'queued')
        finally:
            cfg_path.write_text(original)

    async def test_gate_above_team_soft_cap_is_scheduled(self):
        cfg_path, original = await self._setup_two_busy_teams()
        try:
            p, boxes = api.settings()
            async with self.pool.acquire() as conn, conn.transaction():
                gate = await self._queue_for_team(conn, 'a', 4, 1, 'v221-gate')
                other = await self._queue_for_team(conn, 'b', 4, 2)
                small = await self._queue_for_team(conn, 'a', 1, 3)
                await api._schedule(conn, p, boxes)
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', gate), 'granting')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', other), 'queued')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', small), 'queued')
        finally:
            cfg_path.write_text(original)

    async def _capacity_order_scenario(self, first_priority, later_priority, other_box=False):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'][0]['slots'] = ['0,8', '1,9', '2,10', '3,11']
        if other_box:
            cfg['boxes'].append({'name': 'small', 'ssh_target': 'small', 'enabled': True,
                                 'slots': ['0,8', '1,9']})
        cfg_path.write_text(json.dumps(cfg))
        try:
            if other_box:
                async with self.pool.acquire() as conn:
                    await conn.execute("INSERT INTO compute_boxes (name,enabled,checked_at,evidence) VALUES ('small',true,now(),'{}'::jsonb)")
            busy_body = self.body('busy')
            busy_body.cpus, busy_body.mem_gb = 4, 32
            busy = await api.request_lease(busy_body, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(busy['lease_id']), 'configured': True, 'workdir': '/work/busy'}), self.request)
            first = self.body('first')
            first.cpus, first.mem_gb, first.priority = 8, 64, first_priority
            earlier = await api.request_lease(first, self.request)
            self.assertEqual(earlier['status'], 'queued')
            later = self.body('later')
            later.cpus, later.mem_gb, later.priority = 4, 32, later_priority
            second = await api.request_lease(later, self.request)
            self.assertEqual(second['status'], 'granting' if other_box else 'queued')
            if other_box:
                async with self.pool.acquire() as conn:
                    self.assertEqual(await conn.fetchval('SELECT box FROM compute_leases WHERE id=$1', second['lease_id']), 'small')
                return
            await api.release(api.LeaseChange(actor=busy_body.actor, lease_id=busy['lease_id']), self.request)
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['kind'], 'release')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id': str(busy['lease_id']), 'released': True}), self.request)
            async with self.pool.acquire() as conn:
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', earlier['lease_id']), 'granting')
                self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', second['lease_id']), 'queued')
        finally:
            cfg_path.write_text(original)

    async def test_capacity_blocked_gate_holds_box_from_low_priority(self):
        await self._capacity_order_scenario('v221-gate', 'low')

    async def test_capacity_blocked_request_holds_box_within_priority_class(self):
        await self._capacity_order_scenario('normal', 'normal')

    async def test_capacity_blocked_request_allows_use_of_too_small_box(self):
        await self._capacity_order_scenario('v221-gate', 'low', other_box=True)

    async def test_extension_ignores_queue_that_cannot_fit_this_box(self):
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['boxes'].append({'name':'wide', 'ssh_target':'wide', 'enabled':True,
                             'slots':['0,8','1,9']})
        cfg_path.write_text(json.dumps(cfg))
        try:
            async with self.pool.acquire() as conn:
                await conn.execute("INSERT INTO compute_boxes (name, enabled, checked_at, evidence) VALUES ('wide',true,now(),'{}'::jsonb)")
            owner = self.body('one')
            small = await api.request_lease(owner, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id':str(action['lease_id']), 'configured':True, 'workdir':'/work/small'}), self.request)
            wide_owner = self.body('wide-owner')
            wide_owner.cpus, wide_owner.mem_gb = 4, 32
            await api.request_lease(wide_owner, self.request)
            action = (await api.executor_poll(self.request))['action']
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id':str(action['lease_id']), 'configured':True, 'workdir':'/work/wide'}), self.request)
            waiter = self.body('wide-waiter')
            waiter.cpus, waiter.mem_gb = 4, 32
            self.assertEqual((await api.request_lease(waiter, self.request))['status'], 'queued')
            extension = await api.extend(api.LeaseChange(actor=owner.actor, lease_id=small['lease_id'], duration=60), self.request)
            self.assertEqual(extension['status'], 'extending')
            action = (await api.executor_poll(self.request))['action']
            self.assertEqual(action['kind'], 'extend')
            await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
                'lease_id':str(small['lease_id']), 'expires':action['payload']['expires_epoch']}), self.request)
            await api.request_lease(self.body('small-waiter'), self.request)
            with self.assertRaises(api.HTTPException) as exc:
                await api.extend(api.LeaseChange(actor=owner.actor, lease_id=small['lease_id'], duration=60), self.request)
            self.assertEqual(exc.exception.status_code, 409)
        finally:
            cfg_path.write_text(original)

    async def test_upgrade_does_not_reclaim_using_legacy_notice_or_samples(self):
        from datetime import datetime, timedelta, timezone
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id':str(action['lease_id']), 'configured':True, 'workdir':'/work/id'}), self.request)
        await api.request_lease(self.body('two'), self.request)
        now = datetime.now(timezone.utc)
        async with self.pool.acquire() as conn, conn.transaction():
            await conn.execute('UPDATE compute_leases SET last_activity_at=$2, expires_at=$3 WHERE id=$1',
                granted['lease_id'], now-timedelta(hours=3), now+timedelta(hours=1))
            row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
            await api._notice_action(conn, row, 'idle_notice')
            await conn.execute('UPDATE compute_lease_notices SET answer_tracking=false WHERE lease_id=$1', granted['lease_id'])
            await conn.execute('INSERT INTO compute_lease_samples (lease_id,sampled_at,usage_usec) VALUES ($1,$2,0)',
                granted['lease_id'], now-timedelta(seconds=10))
        await api.sample(api.SampleReceipt(lease_id=granted['lease_id'], cpu_usage_usec=0), self.request)
        async with self.pool.acquire() as conn:
            self.assertTrue(await conn.fetchval("SELECT last_activity_at > now()-interval '10 seconds' FROM compute_leases WHERE id=$1", granted['lease_id']))
            self.assertTrue(await conn.fetchval('SELECT invalidated_at IS NOT NULL FROM compute_lease_notices WHERE lease_id=$1', granted['lease_id']))
            self.assertEqual(await conn.fetchval('SELECT status FROM compute_leases WHERE id=$1', granted['lease_id']), 'active')

    async def test_legacy_notices_cannot_authorize_reclaim_after_upgrade(self):
        from datetime import datetime, timedelta, timezone
        owner = self.body('one')
        granted = await api.request_lease(owner, self.request)
        action = (await api.executor_poll(self.request))['action']
        await api.executor_complete(api.ActionReceipt(action_id=action['action_id'], result={
            'lease_id':str(action['lease_id']), 'configured':True, 'workdir':'/work/id'}), self.request)
        await api.request_lease(self.body('two'), self.request)
        cfg_path = self.root / 'pool.json'
        original = cfg_path.read_text()
        cfg = json.loads(original)
        cfg['policy'].update(idle_threshold_seconds=60, idle_answer_seconds=60,
                             sample_max_gap_seconds=15, notice_expiry_guard_seconds=30)
        cfg_path.write_text(json.dumps(cfg))
        try:
            now = datetime.now(timezone.utc)
            async with self.pool.acquire() as conn, conn.transaction():
                await conn.execute('UPDATE compute_leases SET last_activity_at=$2, expires_at=$3 WHERE id=$1',
                    granted['lease_id'], now-timedelta(hours=3), now+timedelta(hours=1))
                row = await conn.fetchrow('SELECT * FROM compute_leases WHERE id=$1', granted['lease_id'])
                for age in (130,65):
                    await api._notice_action(conn, row, 'idle_notice')
                    await conn.execute('''UPDATE compute_lease_notices SET answer_tracking=false,sent_at=$2
                        WHERE action_id=(SELECT action_id FROM compute_lease_notices
                        WHERE lease_id=$1 AND sent_at IS NULL ORDER BY push_id DESC LIMIT 1)''',
                        granted['lease_id'], now-timedelta(seconds=age))
                for i in range(7):
                    await conn.execute('INSERT INTO compute_lease_samples (lease_id,sampled_at,usage_usec) VALUES ($1,$2,0)',
                        granted['lease_id'], now-timedelta(seconds=60-i*10))
                p, boxes = api.settings()
                decision = await api._idle_decision(conn, dict(row), p, boxes, now)
                self.assertNotEqual(decision, 'reclaim')
        finally:
            cfg_path.write_text(original)
