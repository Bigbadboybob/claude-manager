import importlib.machinery
import importlib.util
import errno
import io
import json
import os
import subprocess
import sys
import time
from contextlib import redirect_stdout
from types import SimpleNamespace

import pytest

loader = importlib.machinery.SourceFileLoader('cm_lease_node', 'scripts/cm-lease')
spec = importlib.util.spec_from_loader(loader.name, loader)
node = importlib.util.module_from_spec(spec)
loader.exec_module(node)
REAL_CREATE_WORKDIR = node.create_workdir
REAL_REFRESH_OWNER = node.refresh_retained_owner
REAL_INSPECT_CHECKOUT = node.inspect_checkout
REAL_BUSY_PROCESSES = node.checkout_busy_processes
REAL_LAST_RUN_DETAIL = node.last_run_detail
REAL_RECORD_RUN_SCOPE = node.record_run_scope
REAL_RECORD_RUN_LAUNCHER = node.record_run_launcher
REAL_REAP_ORPHANS = node.reap_orphans

LEASE = '21da6f57-0d54-4e75-a19d-4a9faab79aaa'


def test_slice_unit_has_no_uuid_hierarchy():
    name = node.unit(LEASE)
    assert name == 'cmlease-21da6f570d544e75a19d4a9faab79aaa.slice'
    assert '-' not in name.removeprefix('cmlease-')


@pytest.fixture
def context(tmp_path, monkeypatch):
    state = tmp_path / 'state'
    state.mkdir()
    work = tmp_path / 'work'
    work.mkdir()
    monkeypatch.setattr(node, 'STATE', state)
    monkeypatch.setattr(node, 'CLEANUP_STATE', tmp_path / 'cleanup-state')
    monkeypatch.setattr(node, 'FENCE_STATE', tmp_path / 'fences')
    monkeypatch.setattr(node, 'checkout_busy_processes', lambda path: [])
    monkeypatch.setattr(node, 'inspect_checkout', lambda *args: {'workdir': [1,2], 'checkout': None,
                          'logical_bytes': 0, 'retained_entries': ['OWNER.md']})
    monkeypatch.setattr(node, 'LOG', tmp_path / 'audit.log')
    # Never read the host's real unit state (EACCES for a lease user; Phase 2 #12).
    monkeypatch.setattr(node, 'UNIT_STATE', tmp_path / 'unit-state')
    monkeypatch.setattr(node.time, 'time', lambda: 1000)
    monkeypatch.setattr(node.os, 'chown', lambda *args: None)
    monkeypatch.setattr(node.shutil, 'disk_usage', lambda path: SimpleNamespace(free=100 * 1024 ** 3))
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda _: SimpleNamespace(pw_uid=1, pw_gid=1, pw_dir='/home/cmlease'))
    def make_workdir(path, owner, ident, expires, user):
        path.mkdir()
        (path / 'OWNER.md').write_text(owner)
        return {'device': 1, 'inode': 2, 'sha256': 'test'}
    monkeypatch.setattr(node, 'create_workdir', make_workdir)
    monkeypatch.setattr(node, 'refresh_retained_owner', lambda *args: None)
    monkeypatch.setattr(node, 'last_run_detail', lambda *args: {})
    # Scope publication is covered by the unprivileged run_control fixture;
    # older launch tests mock the privileged filesystem step.
    monkeypatch.setattr(node, 'record_run_scope', lambda *args: None)
    monkeypatch.setattr(node, 'record_run_launcher', lambda *args: None)
    monkeypatch.setattr(node, 'reap_orphans', lambda: {'orphans_stop_requested': 0, 'orphans_still_present': 0,
                          'orphans_deferred': 0, 'orphans_failed': 0, 'orphans_skipped': 0, 'orphans_settled': 0})
    calls = []
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: calls.append(args) or ('1 path' if '/usr/bin/du' in args else ''))
    cfg = dict(user='lucas', max_slots=4, cpus_per_slot=2, mem_gb_per_slot=16,
               max_duration_seconds=3600, workdir_root=str(work))
    args = SimpleNamespace(lease_id=LEASE, owner='agent:daemon:session', slots=1,
                           mem_gb=16, pin=None, expires_epoch=2000)
    return cfg, args, calls


@pytest.fixture
def orphan_control(context, monkeypatch):
    cfg, args, calls = context
    fallback = node.run
    clock = SimpleNamespace(now=0)
    c = SimpleNamespace(cfg=cfg, args=args, units={}, scans=[], stops=[], normal_stops=[], after_scan=None,
                        at_stop=None, timeout=None, partial_show=False, delays={}, clock=clock, stop_options=[])
    monkeypatch.setattr(node, 'time', SimpleNamespace(time=lambda: 1000 + clock.now, monotonic=lambda: clock.now))
    def add(name=None, parent='cmlease.slice', loaded='loaded', active='active', substate='running'):
        name = name or node.unit(LEASE)
        c.units[name] = {'Id': name, 'Slice': parent, 'LoadState': loaded,
                         'ActiveState': active, 'SubState': substate}
        return name
    c.add = add
    def backend(*argv, **kwargs):
        if argv[0] != '/usr/bin/systemctl':
            return fallback(*argv, **kwargs)
        calls.append(argv)
        assert argv[0] == '/usr/bin/systemctl'
        def spend(stage):
            limit = kwargs['timeout']
            if c.timeout == stage or c.delays.get(stage, 0) > limit:
                clock.now += limit
                raise subprocess.TimeoutExpired(argv, limit)
            clock.now += c.delays.get(stage, 0)
        if argv[1] in ('list-units', 'show'):
            assert_run_state_lock_is_free()
            assert 0 < kwargs['timeout'] <= node.ORPHAN_SCAN_SECONDS
            c.scans.append((argv, kwargs))
            spend(argv[1])
            if argv[1] == 'list-units':
                return '\n'.join(name + ' loaded active running' for name in c.units)
            names = argv[2:argv.index('--no-pager')]
            output = '\n\n'.join('\n'.join(key + '=' + value for key, value in c.units[name].items())
                                   for name in names if name in c.units)
            if c.after_scan:
                hook, c.after_scan = c.after_scan, None
                hook()
            if c.partial_show:
                raise subprocess.CalledProcessError(4, argv, output=output)
            return output
        if argv[1] == 'stop':
            if '--no-block' not in argv:
                c.normal_stops.append((argv[-1], clock.now))
                return ''
            assert_run_state_lock_is_free()
            assert argv[2] == '--no-block'
            assert 0 < kwargs['timeout'] <= node.ORPHAN_ENQUEUE_SECONDS
            c.stops.append(argv[-1])
            c.stop_options.append(kwargs)
            if c.at_stop:
                c.at_stop()
            spend('stop')
            return ''
        assert argv[1] in ('start', 'set-property')  # Real grant/release race helpers, with systemd mocked.
        return ''
    monkeypatch.setattr(node, 'run', backend)
    monkeypatch.setattr(node, 'reap_orphans', REAL_REAP_ORPHANS)
    return c


def test_reap_requests_an_orphan_slice_stop_without_holding_the_lock(orphan_control, monkeypatch):
    c = orphan_control
    parent = c.add()
    c.add('cmlease-job-' + '1' * 32 + '.scope', parent)
    fence = node.fence_lease
    def locked_fence(ident):
        assert_run_state_lock_is_held()
        return fence(ident)
    monkeypatch.setattr(node, 'fence_lease', locked_fence)
    result = node.reap(c.cfg)
    assert (result['orphans_stop_requested'], result['orphans_failed'], result['orphans_skipped']) == (1, 0, 0)
    assert c.stops == [parent] and len(c.scans) == 2
    assert node.lease_is_fenced(LEASE)
    event = json.loads(node.LOG.read_text().splitlines()[-1])
    assert event['action'] == 'orphan-slice-stop-requested' and event['lease_id'] == LEASE
    assert event['detail'] == {'unit': parent}


@pytest.mark.parametrize('active,substate', [('active', 'active'), ('inactive', 'dead')])
def test_orphan_sweep_never_touches_a_live_unfenced_lease(orphan_control, active, substate):
    c = orphan_control
    node.grant(c.args, c.cfg)
    c.add(active=active, substate=substate)
    result = node.reap(c.cfg)
    assert result['orphans_stop_requested'] == result['orphans_failed'] == 0 and c.stops == []
    assert result['orphans_settled'] == 0
    assert node.load(LEASE)['configured'] and not node.lease_is_fenced(LEASE)


def test_orphan_sweep_rechecks_a_grant_landed_between_scan_and_stop(orphan_control):
    c = orphan_control
    c.add()
    def grant_between():
        with (node.STATE / '.lock').open('a+') as lock:
            node.fcntl.flock(lock, node.fcntl.LOCK_EX)
            node.grant(c.args, c.cfg)
    c.after_scan = grant_between
    result = node.reap(c.cfg)
    assert result['orphans_stop_requested'] == result['orphans_failed'] == 0 and not c.stops
    assert node.load(LEASE)['configured'] and not node.lease_is_fenced(LEASE)


def test_orphan_sweep_fences_a_crashed_grant_before_stopping_so_its_retry_refuses(orphan_control):
    c = orphan_control
    c.add()
    def late_retry():
        with (node.STATE / '.lock').open('a+') as lock:
            node.fcntl.flock(lock, node.fcntl.LOCK_EX)
            with pytest.raises(node.Refused, match='^lease id fenced by an earlier release$') as refused:
                node.grant(c.args, c.cfg)
            assert 'box capacity exceeded' not in str(refused.value)
    c.at_stop = late_retry
    result = node.reap(c.cfg)
    assert result['orphans_stop_requested'] == 1 and result['orphans_failed'] == 0
    assert node.load(LEASE) is None and not (node.Path(c.cfg['workdir_root']) / LEASE).exists()


@pytest.mark.parametrize('leftover_record', [False, True])
def test_fenced_id_late_slice_is_an_orphan_even_with_a_leftover_record(orphan_control, leftover_record):
    c = orphan_control
    if leftover_record:
        node.grant(c.args, c.cfg)
    node.fence_lease(LEASE)
    parent = c.add()
    result = node.reap(c.cfg)
    assert result['orphans_stop_requested'] == 1 and result['orphans_failed'] == 0
    assert c.stops == [parent]


@pytest.mark.parametrize('name,parent', [
    ('cmlease-not-a-uuid.slice', 'cmlease.slice'),
    ('cmlease-' + 'A' * 32 + '.slice', 'cmlease.slice'),
    ('cmlease-job-bad.scope', node.unit(LEASE)),
    (node.unit(LEASE), 'foreign.slice'),
    ('cmlease-job-' + '1' * 32 + '.scope', 'foreign.slice'),
])
def test_orphan_sweep_skips_malformed_or_foreign_units(orphan_control, name, parent):
    c = orphan_control
    c.add(name, parent)
    result = node.reap(c.cfg)
    assert (result['orphans_stop_requested'], result['orphans_failed'], result['orphans_skipped']) == (0, 0, 1)
    assert c.stops == [] and not node.lease_is_fenced(LEASE)


@pytest.mark.parametrize('stage', ['list-units', 'show', 'stop'])
def test_orphan_sweep_bounds_and_counts_systemd_timeouts(orphan_control, stage):
    c = orphan_control
    c.add()
    c.timeout = stage
    result = node.reap(c.cfg)
    assert result['orphans_failed'] == 1 and result['orphans_stop_requested'] == 0
    event = json.loads(node.LOG.read_text().splitlines()[-1])
    assert event['action'] == ('orphan-slice-request-failed' if stage == 'stop' else 'orphan-scan-failed')
    assert 'timed out' in event['detail']['error']


def test_orphan_sweep_uses_complete_units_from_a_nonzero_show_batch(orphan_control):
    c = orphan_control
    parent = c.add()
    c.add('cmlease-job-' + '1' * 32 + '.scope', parent, loaded='not-found')
    c.partial_show = True
    result = node.reap(c.cfg)
    assert (result['orphans_stop_requested'], result['orphans_failed'], result['orphans_skipped']) == (1, 0, 1)
    assert c.stops == [parent]


def test_orphan_stop_is_not_sent_when_its_fence_cannot_be_published(orphan_control, monkeypatch):
    c = orphan_control
    c.add()
    def fail(*args, **kwargs):
        raise OSError('fence sync failed')
    monkeypatch.setattr(node, 'fence_lease', fail)
    result = node.reap(c.cfg)
    assert result['orphans_failed'] == 1 and result['orphans_stop_requested'] == 0 and c.stops == []


def test_orphan_inventory_uses_one_batch_under_one_deadline(orphan_control, monkeypatch):
    c = orphan_control
    c.add()
    other = node.unit('00000000-0000-4000-8000-000000000001')
    c.add(other)
    times = iter([100, 105])
    monkeypatch.setattr(node, 'time', SimpleNamespace(monotonic=lambda: next(times)))
    candidates, skipped = node.orphan_unit_scan()
    assert set(candidates) == {node.unit(LEASE), other} and skipped == 0
    assert [options['timeout'] for _, options in c.scans] == [20, 15]


def test_main_reap_drops_its_outer_lock_before_running_the_sweep(orphan_control, monkeypatch, capsys):
    c = orphan_control
    state, real_reap = node.STATE, node.reap
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
        def glob(self, pattern): return state.glob(pattern)
    def unlocked_reap(cfg):
        assert_run_state_lock_is_free()  # Fail instead of deadlocking if main kept its lock.
        return real_reap(cfg)
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node, 'config', lambda **kwargs: c.cfg)
    monkeypatch.setattr(node, 'reap', unlocked_reap)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'reap'])
    node.main()
    result = json.loads(capsys.readouterr().out)
    assert result['orphans_stop_requested'] == result['orphans_failed'] == result['orphans_skipped'] == 0
    assert len(c.scans) == 1


def add_orphan_backlog(control, count):
    identifiers = [f'00000000-0000-4000-8000-{index:012x}' for index in range(1, count + 1)]
    for ident in reversed(identifiers):  # Inventory order must not determine sweep fairness.
        control.add(node.unit(ident))
    return identifiers


def test_orphan_stop_is_re_requested_once_per_pass_until_the_unit_disappears(orphan_control):
    c = orphan_control
    parent = c.add()
    first = node.reap(c.cfg)
    assert first['orphans_stop_requested'] == 1 and first['orphans_still_present'] == 0
    before = len(node.LOG.read_text().splitlines())
    second = node.reap(c.cfg)
    assert second['orphans_stop_requested'] == second['orphans_still_present'] == 1
    events = [json.loads(line) for line in node.LOG.read_text().splitlines()[before:]]
    events = [event for event in events if event['lease_id'] == LEASE]
    assert len(events) == 1 and events[0]['action'] == 'orphan-slice-still-present'
    assert c.stops == [parent, parent]
    c.units.clear()
    third = node.reap(c.cfg)
    assert third['orphans_stop_requested'] == third['orphans_still_present'] == 0
    assert json.loads((node.STATE / '.orphan-sweep').read_text())['requested'] == []


@pytest.mark.parametrize('preexisting', [False, True])
def test_orphan_sweep_syncs_a_fence_once_only_after_its_own_success(orphan_control, monkeypatch, preexisting):
    c = orphan_control
    c.add()
    if preexisting:
        node.fence_lease(LEASE)  # Existence from release is not a sweep durability proof.
    fence, synced = node.fence_lease, []
    def synced_fence(ident):
        assert_run_state_lock_is_held()
        synced.append(ident)
        return fence(ident)
    monkeypatch.setattr(node, 'fence_lease', synced_fence)
    first, second = node.reap(c.cfg), node.reap(c.cfg)
    assert first['orphans_stop_requested'] == second['orphans_stop_requested'] == 1
    assert second['orphans_still_present'] == 1 and synced == [LEASE]
    state = json.loads((node.STATE / '.orphan-sweep').read_text())
    assert state['durable_fences'] == [LEASE]
    c.units.clear()
    node.reap(c.cfg)
    assert json.loads((node.STATE / '.orphan-sweep').read_text())['durable_fences'] == [LEASE]
    c.add()
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1 and synced == [LEASE]


def test_failed_fence_sync_is_not_cached_even_when_it_leaves_a_marker(orphan_control, monkeypatch):
    c = orphan_control
    c.add()
    fence, synced = node.fence_lease, []
    def uncertain_fence(ident):
        synced.append(ident)
        fence(ident)
        if len(synced) == 1:
            raise OSError('fence durability uncertain')
    monkeypatch.setattr(node, 'fence_lease', uncertain_fence)
    first = node.reap(c.cfg)
    assert first['orphans_failed'] == 1 and first['orphans_stop_requested'] == 0
    assert node.lease_is_fenced(LEASE)
    assert json.loads((node.STATE / '.orphan-sweep').read_text())['durable_fences'] == []
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1 and synced == [LEASE, LEASE]


def test_legacy_orphan_request_state_does_not_imply_a_durable_sweep_fence(orphan_control, monkeypatch):
    c = orphan_control
    c.add()
    node.fence_lease(LEASE)
    (node.STATE / '.orphan-sweep').write_text(json.dumps({'last_id': LEASE, 'requested': [LEASE]}))
    fence, synced = node.fence_lease, []
    def synced_fence(ident):
        synced.append(ident)
        return fence(ident)
    monkeypatch.setattr(node, 'fence_lease', synced_fence)
    assert node.reap(c.cfg)['orphans_still_present'] == 1
    assert node.reap(c.cfg)['orphans_still_present'] == 1 and synced == [LEASE]


def test_missing_cached_fence_discards_its_proof_before_a_failed_replacement(orphan_control, monkeypatch):
    c = orphan_control
    c.add()
    node.reap(c.cfg)
    (node.FENCE_STATE / LEASE).unlink()
    fence, synced = node.fence_lease, []
    def uncertain_fence(ident):
        synced.append(ident)
        fence(ident)
        if len(synced) == 1:
            raise OSError('replacement fence durability uncertain')
    monkeypatch.setattr(node, 'fence_lease', uncertain_fence)
    assert node.reap(c.cfg)['orphans_failed'] == 1
    assert json.loads((node.STATE / '.orphan-sweep').read_text())['durable_fences'] == []
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1 and synced == [LEASE, LEASE]


def test_retained_inactive_orphan_settles_and_drops_its_request_intent(orphan_control, monkeypatch):
    c = orphan_control
    parent = c.add()
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1
    c.units[parent].update(ActiveState='inactive', SubState='dead')
    def unexpected_fence(ident):
        pytest.fail('a successfully synced sweep fence must not be synced again')
    monkeypatch.setattr(node, 'fence_lease', unexpected_fence)
    for _ in range(2):
        result = node.reap(c.cfg)
        assert result['orphans_settled'] == 1
        assert result['orphans_stop_requested'] == result['orphans_still_present'] == result['orphans_deferred'] == 0
        assert result['orphans_failed'] == 0
    assert c.stops == [parent] and node.lease_is_fenced(LEASE)
    state = json.loads((node.STATE / '.orphan-sweep').read_text())
    assert state['requested'] == [] and state['durable_fences'] == [LEASE]
    assert state['last_id'] == state['settled_last_id'] == LEASE
    assert '--property=ActiveState' in c.scans[1][0] and '--property=SubState' in c.scans[1][0]


def test_first_seen_inactive_orphan_is_fenced_and_records_its_cursor(orphan_control):
    c = orphan_control
    c.add(active='inactive', substate='dead')
    result = node.reap(c.cfg)
    assert result['orphans_settled'] == 1 and result['orphans_stop_requested'] == result['orphans_failed'] == 0
    assert not c.stops and node.lease_is_fenced(LEASE)
    state = json.loads((node.STATE / '.orphan-sweep').read_text())
    assert state == {'last_id': None, 'settled_last_id': LEASE, 'requested': [], 'durable_fences': [LEASE]}


def test_settled_orphan_that_reactivates_gets_a_new_stop_request(orphan_control, monkeypatch):
    c = orphan_control
    parent = c.add()
    assert node.reap(c.cfg)['orphans_stop_requested'] == 1
    def unexpected_fence(ident):
        pytest.fail('reactivation must reuse the successful sweep fence')
    monkeypatch.setattr(node, 'fence_lease', unexpected_fence)
    c.units[parent].update(ActiveState='inactive', SubState='dead')
    assert node.reap(c.cfg)['orphans_settled'] == 1
    c.units[parent].update(ActiveState='active', SubState='active')
    result = node.reap(c.cfg)
    assert result['orphans_stop_requested'] == 1 and result['orphans_settled'] == result['orphans_still_present'] == 0
    assert c.stops == [parent, parent]
    again = node.reap(c.cfg)
    assert again['orphans_stop_requested'] == again['orphans_still_present'] == 1


@pytest.mark.parametrize('active,substate,settled', [
    ('active', 'running', False), ('activating', 'start', False), ('deactivating', 'stop-sigterm', False),
    ('', '', False), ('inactive', '', False), ('inactive', 'dead', True), ('failed', 'failed', True),
])
@pytest.mark.parametrize('scope', ['cmlease-job-' + '1' * 32 + '.scope', 'cmlease-job-malformed.scope'])
def test_inactive_orphan_requires_all_child_scopes_to_be_stopped(orphan_control, active, substate, settled, scope):
    c = orphan_control
    parent = c.add(active='inactive', substate='dead')
    c.add(scope, parent, active=active, substate=substate)
    result = node.reap(c.cfg)
    assert result['orphans_settled'] == int(settled) and result['orphans_stop_requested'] == int(not settled)
    assert result['orphans_failed'] == 0 and result['orphans_skipped'] == int('malformed' in scope)
    assert c.stops == ([] if settled else [parent])


def test_unknown_child_parent_keeps_an_inactive_orphan_eligible_for_stop(orphan_control):
    c = orphan_control
    parent = c.add(active='inactive', substate='dead')
    c.add('cmlease-job-' + '1' * 32 + '.scope', parent='')
    result = node.reap(c.cfg)
    assert result['orphans_settled'] == 0 and result['orphans_stop_requested'] == result['orphans_skipped'] == 1
    assert c.stops == [parent]


def test_active_stop_requests_leave_a_reserved_budget_for_settled_fencing(orphan_control):
    c = orphan_control
    identifiers = add_orphan_backlog(c, 20)
    for ident in identifiers[8:]:
        c.units[node.unit(ident)].update(ActiveState='inactive', SubState='dead')
    c.delays['stop'] = 5
    result = node.reap(c.cfg)
    assert c.clock.now == 20
    assert result['orphans_settled'] == 12 and result['orphans_stop_requested'] == 4
    assert result['orphans_deferred'] == 4 and result['orphans_failed'] == 0
    assert c.stops == [node.unit(ident) for ident in identifiers[:4]]
    state = json.loads((node.STATE / '.orphan-sweep').read_text())
    assert state['last_id'] == identifiers[3] and state['settled_last_id'] == identifiers[-1]
    assert state['requested'] == identifiers[:4] and state['durable_fences'] == identifiers[:4] + identifiers[8:]
    assert all(not node.lease_is_fenced(ident) for ident in identifiers[4:8])


@pytest.mark.parametrize('scan_elapsed,timeout_attempts', [(0, 4), (19.9, 2), (29, 1), (31, 1)])
@pytest.mark.parametrize('enqueue_timeout', [False, True])
def test_both_groups_progress_after_late_inventory_and_bookkeeping_each_pass(
        orphan_control, monkeypatch, scan_elapsed, timeout_attempts, enqueue_timeout):
    c = orphan_control
    identifiers = add_orphan_backlog(c, 6 if enqueue_timeout else 1)
    active_attempts = timeout_attempts if enqueue_timeout else 1
    c.add(active='inactive', substate='dead')
    assert not node.lease_is_fenced(LEASE)
    c.timeout = 'stop' if enqueue_timeout else None
    scan, fence, save = node.orphan_unit_scan, node.fence_lease, node.save_orphan_sweep_state
    settled_fences = []
    def late_inventory(deadline):
        result = scan(deadline)
        c.clock.now += scan_elapsed  # Includes late inventory parsing/processing.
        return result
    def recorded_fence(ident):
        fence(ident)
        if ident == LEASE:
            settled_fences.append(ident)
            c.clock.now = round(c.clock.now + 0.1, 6)
    def bookkeeping(state):
        save(state)
        c.clock.now += 0.2
    monkeypatch.setattr(node, 'orphan_unit_scan', late_inventory)
    monkeypatch.setattr(node, 'fence_lease', recorded_fence)
    monkeypatch.setattr(node, 'save_orphan_sweep_state', bookkeeping)
    for pass_index in range(3):
        before, stop_count = c.clock.now, len(c.stops)
        result = node.reap(c.cfg)
        assert c.clock.now - before <= node.ORPHAN_SWEEP_SECONDS + 2 * node.ORPHAN_ENQUEUE_SECONDS
        assert result['orphans_settled'] == 1 and node.lease_is_fenced(LEASE)
        assert active_attempts > 0 and len(c.stops) > stop_count
        assert result['orphans_failed'] == (active_attempts if enqueue_timeout else 0)
        assert result['orphans_stop_requested'] == (0 if enqueue_timeout else active_attempts)
        assert result['orphans_deferred'] == len(identifiers) - active_attempts
        assert c.stop_options[stop_count]['timeout'] == node.ORPHAN_ENQUEUE_SECONDS
        offset = pass_index * active_attempts % len(identifiers)
        expected = (identifiers[offset:] + identifiers[:offset])[:active_attempts]
        assert c.stops[stop_count:] == [node.unit(ident) for ident in expected]
        state = json.loads((node.STATE / '.orphan-sweep').read_text())
        assert state['settled_last_id'] == LEASE
        assert state['last_id'] == expected[-1]
    assert settled_fences == [LEASE]  # First pass fences it; later passes reuse the proof.


def test_settled_fence_latency_yields_to_active_stops_expiry_and_the_pass_deadline(orphan_control, monkeypatch):
    c = orphan_control
    c.args.expires_epoch = 1001
    node.grant(c.args, c.cfg)
    identifiers = add_orphan_backlog(c, 300)
    for ident in identifiers:
        c.units[node.unit(ident)].update(ActiveState='inactive', SubState='dead')
    active_id = 'ffffffff-ffff-4fff-8fff-ffffffffffff'  # Sorts after the settled backlog.
    active_unit = c.add(node.unit(active_id))
    c.delays.update({'list-units': 0.2, 'show': 0.3})
    fence, ensure, flock = node.fence_lease, node.ensure_orphan_fence, node.fcntl.flock
    orphan_ids = {active_id, *identifiers}
    fenced, checked, checkpoints, expiries = [], [], [], []
    def slow_fence(ident):
        assert_run_state_lock_is_held()
        fence(ident)
        if ident in orphan_ids:
            if ident != active_id:
                assert c.stops == [active_unit]  # Active stop precedes every settled fence.
            fenced.append(ident)
            c.clock.now = round(c.clock.now + 0.1, 6)
    def checked_fence(ident, state):
        checked.append(ident)
        return ensure(ident, state)
    def probe_between_ids(fd, operation):
        if operation & node.fcntl.LOCK_EX and operation & node.fcntl.LOCK_NB:
            # A genuinely independent descriptor must acquire the lock before
            # the next ID. This also proves expiry can run in the gap.
            with (node.STATE / '.lock').open('a+') as contender:
                flock(contender, node.fcntl.LOCK_EX | node.fcntl.LOCK_NB)
                checkpoints.append(len(fenced))
                if len(fenced) == 100 and not expiries:
                    expiries.append(node._reap_leases(c.cfg))
        return flock(fd, operation)
    monkeypatch.setattr(node, 'fence_lease', slow_fence)
    monkeypatch.setattr(node, 'ensure_orphan_fence', checked_fence)
    monkeypatch.setattr(node.fcntl, 'flock', probe_between_ids)
    result = node.reap(c.cfg)
    assert c.clock.now == node.ORPHAN_SWEEP_SECONDS
    assert result['orphans_stop_requested'] == 1 and result['orphans_failed'] == 0
    assert result['orphans_settled'] == 294 and result['orphans_deferred'] == 6
    assert fenced == [active_id, *identifiers[:294]]
    assert set(range(1, len(fenced))) <= set(checkpoints)
    assert not result['released'] and expiries[0]['released'][0]['lease_id'] == LEASE
    assert expiries[0]['failed'] == [] and node.load(LEASE) is None
    assert c.normal_stops == [(node.unit(LEASE), 10.5)]
    state = json.loads((node.STATE / '.orphan-sweep').read_text())
    assert state['last_id'] == active_id and state['settled_last_id'] == identifiers[293]
    assert set(state['durable_fences']) == set(fenced)
    assert all(not node.lease_is_fenced(ident) for ident in identifiers[294:])
    before = len(checked)
    c.stops.clear()
    again = node.reap(c.cfg)
    assert again['orphans_stop_requested'] == again['orphans_still_present'] == 1
    assert again['orphans_settled'] == 300 and again['orphans_deferred'] == again['orphans_failed'] == 0
    assert checked[before:before + 2] == [active_id, identifiers[294]]
    assert fenced == [active_id, *identifiers]


def test_orphan_sweep_shares_its_deadline_between_scan_and_enqueue_and_defers_the_rest(orphan_control):
    c = orphan_control
    identifiers = add_orphan_backlog(c, 20)
    c.delays.update({'list-units': 13, 'show': 6, 'stop': 5})
    result = node.reap(c.cfg)
    assert c.clock.now == pytest.approx(19 + 11 * 2 / 3)
    assert result['orphans_stop_requested'] == result['orphans_failed'] == 1
    assert result['orphans_deferred'] == 18
    assert c.stops == [node.unit(ident) for ident in identifiers[:2]]
    assert [options['timeout'] for options in c.stop_options] == [5, pytest.approx(11 * 2 / 3 - 5)]


def test_orphan_cursor_rotates_the_backlog_after_the_last_id_reached(orphan_control, monkeypatch):
    c = orphan_control
    identifiers = add_orphan_backlog(c, 8)
    c.delays['stop'] = 5
    save = node.save_orphan_sweep_state
    def locked_state(state):
        assert_run_state_lock_is_held()
        return save(state)
    monkeypatch.setattr(node, 'save_orphan_sweep_state', locked_state)
    first = node.reap(c.cfg)
    assert first['orphans_stop_requested'] == first['orphans_deferred'] == 4
    state_path = node.STATE / '.orphan-sweep'
    assert json.loads(state_path.read_text())['last_id'] == identifiers[3]
    assert state_path.stat().st_uid == os.geteuid() and not state_path.stat().st_mode & 0o022
    second = node.reap(c.cfg)
    assert c.stops[4:] == [node.unit(ident) for ident in identifiers[4:]]
    assert second['orphans_stop_requested'] == second['orphans_deferred'] == 4
    assert second['orphans_still_present'] == 0
    assert json.loads(state_path.read_text())['last_id'] == identifiers[-1]
    third = node.reap(c.cfg)
    assert third['orphans_stop_requested'] == third['orphans_still_present'] == 4
    assert c.stops[8:] == [node.unit(ident) for ident in identifiers[:4]]


def test_busy_state_lock_defers_the_sweep_without_waiting(orphan_control, monkeypatch):
    c = orphan_control
    parent = c.add()
    monkeypatch.setattr(node, 'orphan_unit_scan', lambda deadline: ({parent: {'lease_id': LEASE, 'settled': False}}, 0))
    real_flock = node.fcntl.flock
    def nonblocking(fd, operation):
        assert operation & node.fcntl.LOCK_NB  # A mutation must fail instead of hanging this test.
        return real_flock(fd, operation)
    with (node.STATE / '.lock').open('a+') as lock:
        real_flock(lock, node.fcntl.LOCK_EX)
        monkeypatch.setattr(node.fcntl, 'flock', nonblocking)
        result = node.reap_orphans()
    assert result['orphans_deferred'] == 1 and result['orphans_stop_requested'] == result['orphans_failed'] == 0
    assert c.clock.now == 0 and not c.stops


def test_many_slow_orphans_do_not_delay_the_next_expiry_pass(orphan_control):
    c = orphan_control
    c.args.expires_epoch = 1002
    node.grant(c.args, c.cfg)
    add_orphan_backlog(c, 20)
    c.timeout = 'stop'
    first = node.reap(c.cfg)
    assert c.clock.now == 20
    assert not first['released'] and node.load(LEASE) is not None
    assert first['orphans_failed'] == 4 and first['orphans_deferred'] == 16
    def expiry_already_ran():
        assert node.load(LEASE) is None
    c.at_stop = expiry_already_ran
    before = c.clock.now
    second = node.reap(c.cfg)
    assert c.clock.now - before == 20
    assert second['released'][0]['lease_id'] == LEASE and second['released'][0]['released']
    assert c.normal_stops == [(node.unit(LEASE), before)]
    assert second['failed'] == [] and second['orphans_failed'] == 4


def test_orphan_minimum_mode_caps_live_recheck_skips_per_group_and_resumes(orphan_control, monkeypatch):
    c = orphan_control
    identifiers = add_orphan_backlog(c, 32)
    for ident in identifiers[16:]:
        c.units[node.unit(ident)].update(ActiveState='inactive', SubState='dead')
    def became_live_after_inventory():
        for ident in identifiers:
            node.save(ident, {'lease_id': ident})
        c.clock.now = 31  # Minimum mode runs even beyond the global deadline.
    c.after_scan = became_live_after_inventory
    load, visited = node.load, []
    def checked_live(ident):
        visited.append(ident)
        return load(ident)
    monkeypatch.setattr(node, 'load', checked_live)
    first = node.reap_orphans()
    assert visited == identifiers[:8] + identifiers[16:24]
    assert first['orphans_deferred'] == 16 and first['orphans_failed'] == 0
    assert first['orphans_stop_requested'] == first['orphans_settled'] == 0 and not c.stops
    state = json.loads((node.STATE / '.orphan-sweep').read_text())
    assert state['last_id'] == identifiers[7] and state['settled_last_id'] == identifiers[23]
    assert state['durable_fences'] == []
    visited.clear()
    second = node.reap_orphans()
    assert visited == identifiers[8:16] + identifiers[24:]
    assert second['orphans_deferred'] == 16 and second['orphans_failed'] == 0
    assert not c.stops


def test_release_absent_fences_a_delayed_grant_before_any_node_work(context):
    cfg, args, calls = context
    result = node.release(LEASE, cfg)
    assert result['released'] and result['already_absent']
    fence = node.FENCE_STATE / LEASE
    assert json.loads(fence.read_text()) == {'lease_id': LEASE, 'fenced_at': 1000}
    assert fence.stat().st_uid == os.geteuid() and fence.stat().st_mode & 0o777 == 0o600
    assert fence.parent.stat().st_mode & 0o777 == 0o700
    before = fence.stat()
    assert node.release(LEASE, cfg)['already_absent']
    assert (fence.stat().st_ino, fence.stat().st_mtime_ns) == (before.st_ino, before.st_mtime_ns)
    assert not list(fence.parent.glob('.*'))
    with pytest.raises(node.Refused, match='^lease id fenced by an earlier release$'):
        node.grant(args, cfg)
    assert node.load(LEASE) is None and not (node.Path(cfg['workdir_root']) / LEASE).exists()
    assert calls == []


def test_normal_release_fences_even_if_cleanup_receipts_are_removed(context):
    cfg, args, calls = context
    node.grant(args, cfg)
    assert node.release(LEASE, cfg)['released']
    node.cleanup_path(LEASE).unlink()
    calls.clear()
    with pytest.raises(node.Refused, match='lease id fenced by an earlier release'):
        node.grant(args, cfg)
    assert node.lease_is_fenced(LEASE) and node.load(LEASE) is None and calls == []


def test_absent_release_fence_survives_a_simulated_reboot(context):
    cfg, args, calls = context
    assert node.release(LEASE, cfg)['already_absent']
    fence = node.FENCE_STATE / LEASE
    inode = fence.stat().st_ino
    (node.STATE / '.lock').touch()
    node.shutil.rmtree(node.STATE)
    node.STATE.mkdir(mode=0o700)
    assert fence.stat().st_ino == inode
    with pytest.raises(node.Refused, match='^lease id fenced by an earlier release$'):
        node.grant(args, cfg)
    assert calls == [] and node.load(LEASE) is None
    assert not (node.Path(cfg['workdir_root']) / LEASE).exists()


def test_persistent_fence_creation_syncs_file_then_rename_then_directory(context, tmp_path, monkeypatch):
    cfg, _, _ = context
    monkeypatch.setattr(node, 'FENCE_STATE', tmp_path / 'new-service-state' / 'fences')
    sync, replace = node.os.fsync, node.os.replace
    events = []
    def synced(fd):
        events.append('directory-sync' if node.stat.S_ISDIR(os.fstat(fd).st_mode) else 'file-sync')
        return sync(fd)
    def renamed(source, target, **kwargs):
        events.append('rename')
        return replace(source, target, **kwargs)
    monkeypatch.setattr(node.os, 'fsync', synced)
    monkeypatch.setattr(node.os, 'replace', renamed)
    assert node.release(LEASE, cfg)['already_absent']
    assert node.FENCE_STATE.parent.stat().st_mode & 0o777 == 0o700
    assert node.FENCE_STATE.stat().st_mode & 0o777 == 0o700
    assert events.index('file-sync') < events.index('rename') < len(events) - 1
    assert events[-1] == 'directory-sync'


@pytest.mark.parametrize('failure', ['file', 'fences', 'parent-link', 'fences-link'])
def test_release_retry_resyncs_existing_fence_and_directory_links_after_eio(context, tmp_path, monkeypatch, failure):
    cfg, _, calls = context
    monkeypatch.setattr(node, 'FENCE_STATE', tmp_path / 'new-service-state' / 'fences')
    fence = node.FENCE_STATE / LEASE
    target = {'file': fence, 'fences': node.FENCE_STATE, 'parent-link': node.FENCE_STATE.parent.parent,
              'fences-link': node.FENCE_STATE.parent}[failure]
    sync = node.os.fsync
    events = []
    failed = False
    def identity(info): return (info.st_dev, info.st_ino)
    def synced(fd):
        nonlocal failed
        info = os.fstat(fd)
        events.append(identity(info))
        ready = (fence.exists() if failure in ('file', 'fences') else
                 node.FENCE_STATE.parent.exists() if failure == 'parent-link' else node.FENCE_STATE.exists())
        if not failed and ready and target.exists() and identity(info) == identity(target.stat()):
            failed = True
            raise OSError(errno.EIO, 'injected fence durability failure')
        return sync(fd)
    monkeypatch.setattr(node.os, 'fsync', synced)
    with pytest.raises(OSError, match='injected fence durability failure'):
        node.release(LEASE, cfg)
    assert failed
    assert fence.exists() is (failure in ('file', 'fences'))
    previous = fence.stat().st_ino if fence.exists() else None
    events.clear()
    assert node.release(LEASE, cfg)['already_absent']
    file_key = identity(fence.stat())
    directory_key = identity(node.FENCE_STATE.stat())
    assert file_key in events and directory_key in events
    assert identity(node.FENCE_STATE.parent.stat()) in events
    assert identity(node.FENCE_STATE.parent.parent.stat()) in events
    assert events.index(file_key) < events.index(directory_key)
    if previous is not None:
        assert fence.stat().st_ino == previous
    assert calls == []


def test_persistent_fence_parent_symlink_is_refused_without_creating_anything(context, tmp_path, monkeypatch):
    cfg, _, _ = context
    outside = tmp_path / 'outside'
    outside.mkdir()
    alias = tmp_path / 'service-alias'
    alias.symlink_to(outside, target_is_directory=True)
    monkeypatch.setattr(node, 'FENCE_STATE', alias / 'fences')
    with pytest.raises((OSError, node.Refused)):
        node.release(LEASE, cfg)
    assert not list(outside.iterdir())


def test_fence_failure_keeps_the_live_reservation_and_never_confirms_absence(context, monkeypatch):
    cfg, args, _ = context
    node.grant(args, cfg)
    def fail_fence(*args, **kwargs):
        raise OSError('fence filesystem full')
    monkeypatch.setattr(node, 'fence_lease', fail_fence)
    with pytest.raises(OSError, match='fence filesystem full'):
        node.release(LEASE, cfg)
    assert node.load(LEASE) is not None
    other = '00000000-0000-4000-8000-000000000001'
    with pytest.raises(OSError, match='fence filesystem full'):
        node.release(other, cfg)


def test_reap_keeps_permanent_fences_regardless_of_age(context, monkeypatch):
    cfg, args, _ = context
    node.release(LEASE, cfg)
    fence = node.FENCE_STATE / LEASE
    os.utime(fence, (0, 0))
    inode = fence.stat().st_ino
    monkeypatch.setattr(node.time, 'time', lambda: 1000 + 100 * 365 * 24 * 3600)
    result = node.reap(cfg)
    assert result['failed'] == [] and 'fences_pruned' not in result
    assert fence.stat().st_ino == inode and node.lease_is_fenced(LEASE)
    with pytest.raises(node.Refused, match='lease id fenced by an earlier release'):
        node.grant(args, cfg)


@pytest.mark.parametrize('operation', ['grant', 'release'])
def test_fence_directory_symlink_never_redirects_an_operation(context, tmp_path, operation):
    cfg, args, calls = context
    outside = tmp_path / 'outside'
    outside.mkdir()
    evidence = outside / LEASE
    evidence.write_text('keep external evidence')
    node.FENCE_STATE.symlink_to(outside, target_is_directory=True)
    with pytest.raises((OSError, node.Refused)):
        node.grant(args, cfg) if operation == 'grant' else node.release(LEASE, cfg)
    assert evidence.read_text() == 'keep external evidence' and not node.load(LEASE)
    assert not (node.Path(cfg['workdir_root']) / LEASE).exists() and calls == []


@pytest.mark.parametrize('replacement', ['symlink', 'directory'])
def test_replaced_fence_directory_cannot_confirm_a_release(context, tmp_path, monkeypatch, replacement):
    cfg, _, _ = context
    outside = tmp_path / 'outside'
    outside.mkdir()
    saved = node.FENCE_STATE.with_name('original-fences')
    directory = node.FENCE_STATE
    replace = node.os.replace
    def replace_directory(source, target, **kwargs):
        if target == LEASE:
            directory.rename(saved)
            if replacement == 'symlink':
                directory.symlink_to(outside, target_is_directory=True)
            else:
                directory.mkdir(mode=0o700)
        return replace(source, target, **kwargs)
    monkeypatch.setattr(node.os, 'replace', replace_directory)
    with pytest.raises(node.Refused, match='fence directory.*unchanged'):
        node.release(LEASE, cfg)
    assert not list(outside.iterdir()) and (saved / LEASE).is_file()
    if replacement == 'directory':
        assert not list(directory.iterdir())


def test_replaced_fence_directory_is_detected_before_grant_work(context, tmp_path, monkeypatch):
    cfg, args, calls = context
    node.release(LEASE, cfg)
    outside = tmp_path / 'outside'
    outside.mkdir()
    directory = node.FENCE_STATE
    original_stat = node.os.stat
    def replace_on_read(path, **kwargs):
        result = original_stat(path, **kwargs)
        if path == LEASE and kwargs.get('dir_fd') is not None:
            directory.rename(node.FENCE_STATE.with_name('original-fences'))
            directory.symlink_to(outside, target_is_directory=True)
        return result
    monkeypatch.setattr(node.os, 'stat', replace_on_read)
    with pytest.raises(node.Refused, match='fence directory.*unchanged'):
        node.grant(args, cfg)
    assert calls == [] and node.load(LEASE) is None and not list(outside.iterdir())


@pytest.mark.parametrize('bad', ['directory-mode', 'directory-owner', 'marker-mode', 'marker-symlink'])
def test_unsafe_fence_metadata_refuses_grants(context, tmp_path, monkeypatch, bad):
    cfg, args, calls = context
    node.release(LEASE, cfg)
    directory = node.FENCE_STATE
    if bad == 'directory-mode':
        directory.chmod(0o707)
    elif bad == 'directory-owner':
        original_fstat = node.os.fstat
        inode = directory.stat().st_ino
        def foreign_owner(fd):
            info = original_fstat(fd)
            if info.st_ino == inode:
                fields = list(info)
                fields[4] = os.geteuid() + 1
                return os.stat_result(fields)
            return info
        monkeypatch.setattr(node.os, 'fstat', foreign_owner)
    elif bad == 'marker-mode':
        (directory / LEASE).chmod(0o666)
    else:
        outside = tmp_path / 'evidence'
        outside.write_text('keep')
        (directory / LEASE).unlink()
        (directory / LEASE).symlink_to(outside)
    with pytest.raises(node.Refused, match='lease fence'):
        node.grant(args, cfg)
    assert calls == [] and node.load(LEASE) is None
    if bad == 'marker-symlink':
        assert outside.read_text() == 'keep'


@pytest.fixture
def run_control(context, monkeypatch):
    """Real capture/registry I/O as the test UID; root ownership/systemd are mocked."""
    cfg, args, calls = context
    row = node.grant(args, cfg)
    uid, gid = os.getuid(), os.getgid()
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda _: SimpleNamespace(pw_uid=uid, pw_gid=gid, pw_dir=row['workdir']))
    original_fstat = os.fstat
    def root_files(fd):
        info = original_fstat(fd)
        # Only the protected scope pointer simulates root ownership. Persistent
        # fences and cleanup state remain owned by the actual test service UID.
        if node.stat.S_ISREG(info.st_mode) and os.readlink(f'/proc/self/fd/{fd}').endswith('/scope'):
            fields = list(info)
            fields[4] = 0
            return os.stat_result(fields)
        return info
    monkeypatch.setattr(node.os, 'fstat', root_files)
    states = {}
    def backend(*argv, **kwargs):
        calls.append(argv)
        if argv[0] == '/usr/sbin/runuser':
            if '-c' not in argv:
                return '0 path'
            index = argv.index('-c')
            output = io.StringIO()
            with monkeypatch.context() as scoped, redirect_stdout(output):
                scoped.setattr(node.sys, 'argv', ['-c', *argv[index + 2:]])
                exec(argv[index + 1], {'__name__': 'cm_run_test_payload'})
            return output.getvalue().strip()
        if argv[:2] == ('/usr/bin/systemctl', 'stop') and argv[-1] in states:
            states[argv[-1]]['active'] = False
        return ''
    def systemd(argv, **kwargs):
        assert argv[:1] == ['/usr/bin/systemctl']
        if argv[1] == 'show':
            if '--property=Id' in argv:
                blocks = []
                for scope in argv[2:argv.index('--no-pager')]:
                    state = states.get(scope)
                    if state is None:
                        blocks.append(f'Id={scope}\nLoadState=not-found\n')
                    else:
                        active = state.get('state', 'active' if state['active'] else 'inactive')
                        blocks.append(f"Id={scope}\nLoadState=loaded\nSlice={state['slice']}\nActiveState={active}\n")
                return SimpleNamespace(returncode=0, stdout='\n'.join(blocks))
            state = states.get(argv[2])
            if state is None:
                return SimpleNamespace(returncode=4, stdout='LoadState=not-found\n')
            active = state.get('state', 'active' if state['active'] else 'inactive')
            return SimpleNamespace(returncode=0, stdout=f"LoadState=loaded\nSlice={state['slice']}\nActiveState={active}\n")
        assert argv[1:3] == ['is-active', '--quiet']
        return SimpleNamespace(returncode=0 if states[argv[-1]]['active'] else 3)
    monkeypatch.setattr(node, 'run', backend)
    monkeypatch.setattr(node.subprocess, 'run', systemd)
    monkeypatch.setattr(node, 'record_run_scope', REAL_RECORD_RUN_SCOPE)
    monkeypatch.setattr(node, 'record_run_launcher', REAL_RECORD_RUN_LAUNCHER)
    def register(name='run-A', scope=None):
        scope = scope or 'cmlease-job-' + node.uuid.uuid4().hex + '.scope'
        with (node.STATE / '.lock').open('a+') as lock:
            node.fcntl.flock(lock, node.fcntl.LOCK_EX)
            node.record_run_scope(LEASE, cfg, name, scope, lock)
            row = node.load(LEASE)
            row['run_scopes'][name].update(launch_pending=False,
                                          launcher={'pid': 99999, 'starttime': '10', 'reaped': True})
            node.save(LEASE, row)
        states[scope] = {'slice': node.unit(LEASE), 'active': True}
        return scope
    scope = register()
    return SimpleNamespace(cfg=cfg, row=row, calls=calls, states=states, scope=scope,
                           path=node.Path(row['workdir']), register=register)


@pytest.fixture
def run_control_cli(run_control, monkeypatch):
    state = node.STATE
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
        def glob(self, pattern): return state.glob(pattern)
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node, 'config', lambda **kwargs: run_control.cfg)
    return run_control


def assert_run_state_lock_is_free():
    with (node.STATE / '.lock').open('a+') as contender:
        node.fcntl.flock(contender, node.fcntl.LOCK_EX | node.fcntl.LOCK_NB)
        node.fcntl.flock(contender, node.fcntl.LOCK_UN)


def assert_run_state_lock_is_held():
    with (node.STATE / '.lock').open('a+') as contender:
        with pytest.raises(BlockingIOError):
            node.fcntl.flock(contender, node.fcntl.LOCK_EX | node.fcntl.LOCK_NB)


def write_launcher_stat(root, pid, starttime):
    directory = root / str(pid)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / 'stat').write_text(f'{pid} (launcher with spaces) S ' + '0 ' * 18 + str(starttime))


@pytest.fixture
def launcher_proc(tmp_path, monkeypatch):
    root = tmp_path / 'proc-launcher'
    root.mkdir()
    monkeypatch.setattr(node, 'PROC', root)
    return root


@pytest.mark.parametrize('start,expected', [('10', False), ('11', True), (None, True), ('broken', False)])
def test_launcher_gone_proof_uses_pid_and_start_time(launcher_proc, start, expected):
    launcher = {'pid': 12345, 'starttime': '10', 'reaped': False}
    if start is not None:
        write_launcher_stat(launcher_proc, launcher['pid'], start)
    assert node.run_launcher_gone(launcher) is expected


@pytest.mark.parametrize('start,terminal', [('10', False), ('11', True)])
def test_not_found_reconciliation_keeps_a_live_launcher_and_accepts_pid_reuse(run_control, launcher_proc,
                                                                          monkeypatch, start, terminal):
    c = run_control
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 1)
    del c.states[c.scope]
    write_launcher_stat(launcher_proc, 12345, start)
    row = node.load(LEASE)
    row['run_scopes']['run-A']['launcher'] = {'pid': 12345, 'starttime': '10', 'reaped': False}
    node.save(LEASE, row)
    with (node.STATE / '.lock').open('a+') as lock:
        node.fcntl.flock(lock, node.fcntl.LOCK_EX)
        node.reconcile_run_scopes(LEASE, lock)
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['finished'] is terminal
    if terminal:
        assert entry['reconciled'] and not entry.get('uncertain')
    else:
        assert entry['uncertain']
        with pytest.raises(node.Refused, match='too many unfinished runs'):
            c.register('run-B')


def test_release_drops_the_registry_after_a_crash_before_popen(run_control):
    c = run_control
    row = node.load(LEASE)
    entry = row['run_scopes']['run-A']
    entry.pop('launcher')
    entry['launch_pending'] = True
    node.save(LEASE, row)
    del c.states[c.scope]
    assert node.release(LEASE, c.cfg)['released']
    assert node.load(LEASE) is None
    assert 'run_scopes' not in node.load_cleanup(LEASE)['row']


def test_missing_runs_with_no_registry_lists_nothing_and_refuses_an_unregistered_stop(run_control):
    c = run_control
    row = node.load(LEASE)
    row.pop('run_scopes')
    node.save(LEASE, row)
    (c.path / 'runs').rename(c.path / 'saved-runs')
    assert node.lease_runs(LEASE, c.cfg) == {'lease_id': LEASE, 'runs': []}
    with pytest.raises(node.Refused, match='run is not recorded for this lease'):
        node.stop_run(LEASE, c.cfg, 'run-A')


def test_pending_entry_without_a_launcher_is_uncertain_and_never_pruned(run_control, monkeypatch):
    c = run_control
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 1)
    row = node.load(LEASE)
    entry = row['run_scopes']['run-A']
    entry.pop('launcher')
    entry.update(launch_pending=True, finished=True)
    node.save(LEASE, row)
    c.states[c.scope].update(active=False, state='failed')
    with pytest.raises(node.Refused, match='too many unfinished runs'):
        c.register('run-B')
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert not entry['finished'] and entry['uncertain'] and entry['launch_pending']


@pytest.mark.parametrize('supervisor_rc', [-9, 137])
def test_killed_supervisor_keeps_an_active_scope_findable_and_stoppable(run_control_cli, launcher_proc,
                                                                    monkeypatch, supervisor_rc):
    c = run_control_cli
    monkeypatch.setattr(node, 'isolated_run_command', lambda *args, **kwargs: ['/bin/true'])
    launched = []
    class Process:
        pid = 12345
        code = None
        def poll(self): return self.code
    def launch(argv, **kwargs):
        scope = next(arg.removeprefix('--unit=') for arg in argv if arg.startswith('--unit='))
        c.states[scope] = {'slice': node.unit(LEASE), 'active': True}
        write_launcher_stat(launcher_proc, Process.pid, '10')
        launched.append(scope)
        return Process()
    def killed(process, scope, lock):
        process.code = supervisor_rc
        (launcher_proc / str(process.pid) / 'stat').unlink()
        node.fcntl.flock(lock, node.fcntl.LOCK_UN)
        return supervisor_rc
    query = node.subprocess.run
    def unlocked_query(argv, **kwargs):
        assert_run_state_lock_is_free()
        return query(argv, **kwargs)
    monkeypatch.setattr(node.subprocess, 'Popen', launch)
    monkeypatch.setattr(node.subprocess, 'run', unlocked_query)
    monkeypatch.setattr(node, 'wait_for_scope', killed)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    with pytest.raises(SystemExit) as exited:
        node.main()
    assert exited.value.code == supervisor_rc
    records = node.load(LEASE)['run_scopes']
    name = next(name for name, entry in records.items() if entry['scope'] == launched[0])
    entry = records[name]
    assert not entry['finished'] and entry['uncertain'] and entry['launcher']['reaped']
    assert 'supervisor exited abnormally' in entry['error']
    assert node.stop_run(LEASE, c.cfg, name)['stopped']
    entry = node.load(LEASE)['run_scopes'][name]
    assert entry['finished'] and not entry.get('uncertain') and entry['stopped_by'] == 'holder'
    assert c.states[c.scope]['active'] and node.load(LEASE)['configured']


@pytest.mark.parametrize('late_scope', [False, True, 'stuck'])
def test_launch_query_failure_kills_and_reaps_before_absence_can_be_terminal(run_control_cli, launcher_proc,
                                                                         monkeypatch, late_scope):
    c = run_control_cli
    monkeypatch.setattr(node, 'isolated_run_command', lambda *args, **kwargs: ['/bin/true'])
    launched, events = [], []
    class Process:
        pid = 12345
        code = None
        def poll(self): return self.code
        def kill(self):
            assert_run_state_lock_is_held()
            entry = node.load(LEASE)['run_scopes'][launched[0][0]]
            assert not entry['finished'] and entry['launcher']['pid'] == self.pid
            if late_scope is True:
                c.states[launched[0][1]] = {'slice': node.unit(LEASE), 'active': True}
            events.append('kill')
            if late_scope != 'stuck':
                self.code = -9
        def wait(self, *, timeout):
            assert_run_state_lock_is_held()
            assert timeout == node.RUN_LAUNCHER_STOP_SECONDS
            events.append('reap')
            if late_scope == 'stuck':
                raise subprocess.TimeoutExpired('launcher', timeout)
            (launcher_proc / str(self.pid) / 'stat').unlink()
            return self.code
    def launch(argv, **kwargs):
        scope = next(arg.removeprefix('--unit=') for arg in argv if arg.startswith('--unit='))
        row = node.load(LEASE)
        name = next(name for name, entry in row['run_scopes'].items() if entry['scope'] == scope)
        launched.append((name, scope))
        write_launcher_stat(launcher_proc, Process.pid, '10')
        return Process()
    query = node.subprocess.run
    def delayed_query(argv, **kwargs):
        if argv[1] == 'is-active' and not events:
            events.append('query-error')
            raise OSError('first activation query failed')
        assert_run_state_lock_is_free()
        assert events[-1] == 'reap'
        return query(argv, **kwargs)
    monkeypatch.setattr(node.subprocess, 'Popen', launch)
    monkeypatch.setattr(node.subprocess, 'run', delayed_query)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    with pytest.raises(OSError, match='first activation query failed'):
        node.main()
    assert events == ['query-error', 'kill', 'reap']
    entry = node.load(LEASE)['run_scopes'][launched[0][0]]
    assert entry['launcher']['pid'] == 12345 and entry['launcher']['starttime'] == '10'
    assert entry['launcher']['reaped'] is (late_scope != 'stuck')
    assert entry['finished'] is (late_scope is False)
    assert bool(entry.get('uncertain')) is (late_scope is True or late_scope == 'stuck')


@pytest.mark.parametrize('action', ['runs', 'run-stop'])
@pytest.mark.parametrize('change,message', [({'expires': 1000}, 'lease expired'),
                                          ({'configured': False}, 'has not finished configuring')])
def test_run_controls_require_a_configured_unexpired_lease(run_control_cli, monkeypatch, action, change, message):
    c = run_control_cli
    row = node.load(LEASE)
    row.update(change)
    node.save(LEASE, row)
    c.calls.clear()
    def unexpected_systemd(*args, **kwargs):
        pytest.fail('inadmissible run control reached systemd')
    monkeypatch.setattr(node.subprocess, 'run', unexpected_systemd)
    command = ['cm-lease', action, '--lease-id', LEASE]
    if action == 'run-stop':
        command += ['--run', 'run-A']
    monkeypatch.setattr(node.sys, 'argv', command)
    with pytest.raises(node.Refused, match=message):
        node.main()
    assert not c.calls and 'stop_requested' not in node.load(LEASE)['run_scopes']['run-A']


@pytest.mark.parametrize('requested_signal', ['TERM', 'KILL', 'INT'])
def test_run_stop_systemd_work_is_bounded_and_outside_the_global_lock(run_control_cli, monkeypatch, capsys,
                                                                    requested_signal):
    c = run_control_cli
    query, backend = node.subprocess.run, node.run
    def unlocked_query(argv, **kwargs):
        assert_run_state_lock_is_free()
        assert kwargs['timeout'] == node.UNIT_IO_TIMEOUT
        intent = node.load(LEASE)['run_scopes']['run-A']['stop_requested']
        assert intent['requested'] and intent['signal'] == requested_signal
        assert intent['by'] == 'holder' and intent['at'] == 1000
        return query(argv, **kwargs)
    def unlocked_stop(*argv, **kwargs):
        assert_run_state_lock_is_free()
        assert kwargs['timeout'] == node.UNIT_STOP_TIMEOUT
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node.subprocess, 'run', unlocked_query)
    monkeypatch.setattr(node, 'run', unlocked_stop)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run-stop', '--lease-id', LEASE,
                                         '--run', 'run-A', '--signal', requested_signal])
    node.main()
    result = json.loads(capsys.readouterr().out)
    assert result['stopped'] is (requested_signal != 'INT')
    assert c.states[c.scope]['active'] is (requested_signal == 'INT')
    if requested_signal == 'INT':
        assert ('/usr/bin/systemctl', 'kill', '--signal=SIGINT', '--kill-whom=all', c.scope) in c.calls
        assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)


def test_lease_released_during_stop_is_not_recreated_or_given_a_stop_receipt(run_control, monkeypatch):
    c = run_control
    backend = node.run
    def release_during_stop(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'stop') and argv[-1] == c.scope:
            assert_run_state_lock_is_free()
            with (node.STATE / '.lock').open('a+') as lock:
                node.fcntl.flock(lock, node.fcntl.LOCK_EX)
                node.release(LEASE, c.cfg)
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', release_during_stop)
    result = node.stop_run(LEASE, c.cfg, 'run-A')
    assert result['lease_changed'] and result['recorded'] is False
    assert node.load(LEASE) is None
    assert 'run_scopes' not in node.load_cleanup(LEASE)['row']
    assert not (c.path / 'runs' / 'run-A' / 'stop.json').exists()
    assert not any(json.loads(line)['action'] == 'run-stop' for line in node.LOG.read_text().splitlines())


@pytest.mark.parametrize('change', ['lease', 'scope', 'directories', 'scope_identity'])
def test_stop_result_is_not_written_into_a_replaced_registry_entry(run_control, monkeypatch, change):
    c = run_control
    backend = node.run
    def replace_during_stop(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'stop'):
            row = node.load(LEASE)
            entry = row['run_scopes']['run-A']
            if change == 'lease':
                row['created'] += 1
            elif change == 'scope':
                entry['scope'] = 'cmlease-job-' + 'f' * 32 + '.scope'
            elif change == 'directories':
                entry['directories'][0][1] += 1
            else:
                entry['scope_identity'][1] += 1
            entry.pop('stop_requested')
            node.save(LEASE, row)
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', replace_during_stop)
    result = node.stop_run(LEASE, c.cfg, 'run-A')
    assert result['lease_changed'] and result['recorded'] is False
    assert not node.load(LEASE)['run_scopes']['run-A']['finished']
    assert not (c.path / 'runs' / 'run-A' / 'stop.json').exists()


@pytest.mark.parametrize('requested_signal', ['TERM', 'KILL'])
def test_holder_stops_one_live_run_and_keeps_the_lease_and_other_runs(run_control, monkeypatch, requested_signal):
    c = run_control
    other = c.register('run-B')
    # A holder-written success rc must never veto stopping a live scope.
    capture = c.path / 'runs' / 'run-A'
    (capture / 'rc').write_text('0\n')
    (capture / 'lease_id').write_text(LEASE + '\n')
    (capture / 'stdout.log').write_text('job output\n')
    result = node.stop_run(LEASE, c.cfg, 'run-A', requested_signal)
    assert result['stopped'] and result['stopped_by'] == 'holder' and result['stopped_at'] == 1000
    assert not c.states[c.scope]['active'] and c.states[other]['active']
    assert node.load(LEASE)['configured']
    assert ('/usr/bin/systemctl', 'stop', c.scope) in c.calls
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) not in c.calls
    kills = [call for call in c.calls if call[:2] == ('/usr/bin/systemctl', 'kill')]
    assert bool(kills) is (requested_signal == 'KILL')
    if kills:
        assert kills == [('/usr/bin/systemctl', 'kill', '--signal=KILL', '--kill-whom=all', c.scope)]
    stopped = json.loads((capture / 'stop.json').read_text())
    assert stopped == {'stopped_by': 'holder', 'stopped_at': 1000, 'signal': requested_signal}
    rc = 143 if requested_signal == 'TERM' else 137
    node.record_run_exit(LEASE, 'run-A', c.scope, rc, f'run supervisor exited abnormally with status {rc}')
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['rc'] == rc and entry['stopped_by'] == 'holder'
    assert entry['exit_reason'] == 'holder_stop' and 'error' not in entry
    log = json.loads(node.LOG.read_text().splitlines()[-1])
    assert log['action'] == 'run-ended' and log['detail']['stopped_by'] == 'holder'
    assert log['detail']['exit_reason'] == 'holder_stop' and 'error' not in log['detail']
    with monkeypatch.context() as scoped:
        scoped.setattr(node.os, 'geteuid', lambda: 0)
        detail = REAL_LAST_RUN_DETAIL(c.path, c.row['user'], LEASE)['last_run']
    assert detail['stopped_by'] == 'holder' and detail['stopped_at'] == 1000
    assert detail['exit_reason'] == 'holder_stop'


@pytest.mark.parametrize('evidence', ['job-exit', 'inactive', 'absent'])
def test_int_requests_a_graceful_interrupt_without_stop_and_waits_for_evidence(run_control, evidence):
    c = run_control
    other = c.register('run-B')
    result = node.stop_run(LEASE, c.cfg, 'run-A', 'INT')
    assert result['stopped'] is False and result['finished'] is False
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['stop_requested']['signal'] == 'INT'
    assert entry['stop_requested']['delivered'] and entry['stop_requested']['outcome'] == 'unconfirmed'
    assert 'stopped_by' not in entry and c.states[c.scope]['active'] and c.states[other]['active']
    assert ('/usr/bin/systemctl', 'kill', '--signal=SIGINT', '--kill-whom=all', c.scope) in c.calls
    assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)
    # A holder-written capture code is never proof that the scope stopped.
    (c.path / 'runs' / 'run-A' / 'rc').write_text('130\n')
    node.lease_runs(LEASE, c.cfg)
    assert node.load(LEASE)['run_scopes']['run-A']['stop_requested']['outcome'] == 'unconfirmed'
    if evidence == 'absent':
        del c.states[c.scope]
    else:
        c.states[c.scope]['active'] = False
    if evidence == 'job-exit':
        node.record_run_exit(LEASE, 'run-A', c.scope, 130, 'run supervisor exited abnormally with status 130')
    result = node.lease_runs(LEASE, c.cfg)['runs'][0]
    assert result['stopped_by'] == 'holder' and result['stop_requested']['outcome'] == 'confirmed'
    assert result['finished'] and not result.get('uncertain')
    if evidence != 'job-exit':
        node.record_run_exit(LEASE, 'run-A', c.scope, 130, 'run supervisor exited abnormally with status 130')
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['rc'] == 130 and entry['exit_reason'] == 'holder_stop' and 'error' not in entry
    assert node.load(LEASE)['configured'] and c.states[other]['active']
    assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)


@pytest.mark.parametrize('collected', [False, True])
def test_failed_int_delivery_followed_by_natural_exit_does_not_attribute_a_holder_stop(run_control, monkeypatch, collected):
    c = run_control
    backend = node.run
    def failed_interrupt(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'kill'):
            if collected:
                del c.states[c.scope]
            else:
                c.states[c.scope]['active'] = False
            with (node.STATE / '.lock').open('a+') as lock:
                node.fcntl.flock(lock, node.fcntl.LOCK_EX)
                node.record_run_exit(LEASE, 'run-A', c.scope, 0)
            raise subprocess.CalledProcessError(1, argv)
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', failed_interrupt)
    result = node.stop_run(LEASE, c.cfg, 'run-A', 'INT')
    assert result['stopped'] is False and result['finished'] is True
    for entry in (node.load(LEASE)['run_scopes']['run-A'], node.lease_runs(LEASE, c.cfg)['runs'][0]):
        assert entry['stop_requested']['signal'] == 'INT'
        assert entry['stop_requested']['outcome'] == 'unconfirmed'
        assert not entry['stop_requested'].get('delivered')
        assert 'stopped_by' not in entry and 'exit_reason' not in entry
        assert entry['rc'] == 0
    assert not (c.path / 'runs' / 'run-A' / 'stop.json').exists()


def test_real_pid_init_capture_tree_keeps_draining_during_one_int_per_process(tmp_path):
    import signal
    run_name = '20261210T185000.000001Z-deadbeef'
    child = r"""import json, os, pathlib, signal, sys, time
work = pathlib.Path(sys.argv[1])
assert signal.getsignal(signal.SIGINT) != signal.SIG_IGN
received = 0
def interrupted(signum, frame):
    global received
    received += 1
    if received != 1:
        os._exit(90)
    time.sleep(0.5)
    print('INT handler completed; output drained', flush=True)
    (work / 'report.xml').write_text('<testsuite tests="1"><testcase name="interrupt"/></testsuite>')
    sys.exit(1)
signal.signal(signal.SIGINT, interrupted)
(work / 'ready.json').write_text(json.dumps({'child': os.getpid(), 'wrapper': os.getppid()}))
while True:
    signal.pause()
"""
    # Real test-user processes and the production payloads; no systemd, root,
    # namespaces or mocked signal/subprocess calls are needed for this proof.
    process = subprocess.Popen([sys.executable, '-I', '-c', node.PID_INIT,
        sys.executable, '-I', '-c', node.CAPTURE_RUN, str(tmp_path), 'report.xml', run_name,
        LEASE, 'none', '', sys.executable, '-I', '-c', child, str(tmp_path)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
    identities = {}
    def identity(pid):
        fields = (node.Path('/proc') / str(pid) / 'stat').read_text().rpartition(')')[2].split()
        return int(fields[1]), fields[19]
    def remember_children(pid):
        try:
            children = (node.Path('/proc') / str(pid) / 'task' / str(pid) / 'children').read_text().split()
        except FileNotFoundError:
            return
        for value in children:
            child_pid = int(value)
            try:
                parent, starttime = identity(child_pid)
            except FileNotFoundError:
                continue
            if parent == pid:
                identities[child_pid] = starttime
                remember_children(child_pid)
    try:
        identities[process.pid] = identity(process.pid)[1]
        deadline = time.monotonic() + 10
        ready = tmp_path / 'ready.json'
        while not ready.exists():
            remember_children(process.pid)
            if process.poll() is not None or time.monotonic() >= deadline:
                pytest.fail('the real PID_INIT/capture/job chain did not become ready')
            time.sleep(0.01)
        # The file can become visible just before its short JSON write completes.
        while True:
            try:
                tree = json.loads(ready.read_text())
                break
            except ValueError:
                assert time.monotonic() < deadline
                time.sleep(0.01)
        assert identity(tree['wrapper'])[0] == process.pid
        assert identity(tree['child'])[0] == tree['wrapper']
        for pid in (tree['wrapper'], tree['child']):
            identities[pid] = identity(pid)[1]
        for pid in (process.pid, tree['wrapper'], tree['child']):
            os.kill(pid, signal.SIGINT)
        stdout, stderr = process.communicate(timeout=10)
        assert process.returncode == 1 and 'KeyboardInterrupt' not in stderr
        assert 'INT handler completed; output drained' in stdout
        capture = tmp_path / 'runs' / run_name
        assert 'INT handler completed; output drained' in (capture / 'stdout.log').read_text()
        assert (tmp_path / 'report.xml').is_file()
        assert (capture / 'junit').read_text() == (tmp_path / 'report.xml').read_text()
        assert (capture / 'rc').read_text().strip() == '1'
    finally:
        if process.poll() is None:
            remember_children(process.pid)
        for pid, starttime in reversed(list(identities.items())):
            try:
                if identity(pid)[1] == starttime:
                    os.kill(pid, signal.SIGKILL)
            except (FileNotFoundError, ProcessLookupError):
                pass
        if process.poll() is None:
            process.kill()
        process.wait(timeout=5)
        process.stdout.close()
        process.stderr.close()


@pytest.mark.parametrize('confirmed,rc', [(False, 143), (True, 137)])
def test_abnormal_exit_error_is_kept_without_a_matching_confirmed_stop(run_control, confirmed, rc):
    c = run_control
    row = node.load(LEASE)
    entry = row['run_scopes']['run-A']
    entry['stop_requested'] = {'signal': 'TERM', 'by': 'holder', 'at': 1000,
                               'outcome': 'confirmed' if confirmed else 'unconfirmed'}
    if confirmed:
        entry.update(stopped_by='holder', stopped_at=1000)
    node.save(LEASE, row)
    error = f'run supervisor exited abnormally with status {rc}'
    node.record_run_exit(LEASE, 'run-A', c.scope, rc, error)
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['rc'] == rc and entry['error'] == error and 'exit_reason' not in entry


def test_run_scope_is_readonly_and_published_with_the_root_registry(run_control):
    c = run_control
    capture = c.path / 'runs' / 'run-A'
    assert (capture / 'scope').read_text() == c.scope + '\n'
    assert (capture / 'scope').stat().st_mode & 0o777 == 0o444
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['scope'] == c.scope and entry['started'] == 1000
    assert entry['scope_identity'] == [(capture / 'scope').stat().st_dev, (capture / 'scope').stat().st_ino]
    assert not list(capture.glob('.scope-*'))


def test_run_stop_refuses_a_foreign_lease_scope(run_control):
    c = run_control
    c.states[c.scope]['slice'] = node.unit('00000000-0000-4000-8000-000000000001')
    with pytest.raises(node.Refused, match='not in this lease slice'):
        node.stop_run(LEASE, c.cfg, 'run-A')
    assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)
    assert node.load(LEASE)['run_scopes']['run-A'].get('stopped_by') is None


@pytest.mark.parametrize('attack', ['scope-symlink', 'scope-replaced', 'scope-writable', 'runs-symlink', 'run-replaced'])
def test_run_stop_refuses_symlinked_or_replaced_capture_records(run_control, attack):
    c = run_control
    runs = c.path / 'runs'
    capture = runs / 'run-A'
    scope = capture / 'scope'
    if attack == 'scope-symlink':
        saved = capture / 'scope.saved'
        scope.rename(saved)
        scope.symlink_to(saved)
    elif attack == 'scope-replaced':
        scope.rename(capture / 'scope.saved')
        scope.write_text(c.scope + '\n')
        scope.chmod(0o444)
    elif attack == 'scope-writable':
        scope.chmod(0o644)
    elif attack == 'runs-symlink':
        runs.rename(c.path / 'saved-runs')
        runs.symlink_to(c.path / 'saved-runs', target_is_directory=True)
    else:
        capture.rename(runs / 'saved')
        capture.mkdir(mode=0o700)
        scope.hardlink_to(runs / 'saved' / 'scope')  # Same file inode, different parent.
    with pytest.raises((OSError, node.Refused)):
        node.stop_run(LEASE, c.cfg, 'run-A')
    assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)


@pytest.mark.parametrize('name', ['', '..', '../run-A', '/tmp/run-A', 'a/b', '-option', 'x' * 129])
def test_run_stop_refuses_bad_run_names(run_control, name):
    with pytest.raises(node.Refused, match='invalid run name'):
        node.stop_run(LEASE, run_control.cfg, name)


def test_stopping_a_finished_run_is_a_clean_noop(run_control):
    c = run_control
    c.states[c.scope]['active'] = False
    node.record_run_exit(LEASE, 'run-A', c.scope, 0)
    result = node.stop_run(LEASE, c.cfg, 'run-A')
    assert result['already_finished'] and not result['stopped'] and result['rc'] == 0
    assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)
    assert not (c.path / 'runs' / 'run-A' / 'stop.json').exists()


def test_full_capture_filesystem_does_not_prevent_stopping_a_run(run_control, monkeypatch):
    c = run_control
    def full(*args, **kwargs):
        raise OSError('no space left for stop receipt')
    monkeypatch.setattr(node, 'atomic_run_record', full)
    result = node.stop_run(LEASE, c.cfg, 'run-A')
    assert result['stopped'] and 'no space left' in result['capture_error']
    assert not c.states[c.scope]['active']
    assert node.load(LEASE)['run_scopes']['run-A']['stopped_by'] == 'holder'


def test_failed_systemd_stop_does_not_report_the_run_as_stopped(run_control, monkeypatch):
    c = run_control
    backend = node.run
    def fail_stop(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'stop'):
            raise subprocess.CalledProcessError(1, argv)
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', fail_stop)
    with pytest.raises(subprocess.CalledProcessError):
        node.stop_run(LEASE, c.cfg, 'run-A')
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert not entry['finished'] and 'stopped_by' not in entry
    assert entry['uncertain'] and entry['stop_requested']['outcome'] == 'unconfirmed'
    assert c.states[c.scope]['active']


def test_natural_exit_before_stop_is_confirmed_keeps_only_an_unconfirmed_intent(run_control, monkeypatch):
    c = run_control
    query = node.subprocess.run
    def natural_exit(argv, **kwargs):
        assert_run_state_lock_is_free()
        if argv[1] == 'show':
            c.states[c.scope]['active'] = False
            with (node.STATE / '.lock').open('a+') as lock:
                node.fcntl.flock(lock, node.fcntl.LOCK_EX)
                node.record_run_exit(LEASE, 'run-A', c.scope, 0)
        return query(argv, **kwargs)
    monkeypatch.setattr(node.subprocess, 'run', natural_exit)
    result = node.stop_run(LEASE, c.cfg, 'run-A')
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert result['already_finished'] and not result['stopped']
    assert entry['finished'] and entry['rc'] == 0 and 'stopped_by' not in entry
    assert entry['stop_requested']['outcome'] == 'unconfirmed'
    assert not (c.path / 'runs' / 'run-A' / 'stop.json').exists()
    assert not any(call[:2] == ('/usr/bin/systemctl', 'stop') for call in c.calls)
    log = json.loads(node.LOG.read_text().splitlines()[-1])
    assert log['action'] == 'run-ended' and 'stopped_by' not in log['detail']
    assert log['detail']['stop_requested']['outcome'] == 'unconfirmed'


def test_stop_confirmation_after_the_supervisor_exits_preserves_both_outcomes(run_control, monkeypatch):
    c = run_control
    backend = node.run
    def supervisor_exits(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'stop'):
            assert_run_state_lock_is_free()
            with (node.STATE / '.lock').open('a+') as lock:
                node.fcntl.flock(lock, node.fcntl.LOCK_EX)
                node.record_run_exit(LEASE, 'run-A', c.scope, 143,
                                     'run supervisor exited abnormally with status 143')
            entry = node.load(LEASE)['run_scopes']['run-A']
            assert 'stopped_by' not in entry and entry['stop_requested']['outcome'] == 'unconfirmed'
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', supervisor_exits)
    assert node.stop_run(LEASE, c.cfg, 'run-A')['stopped']
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['finished'] and entry['rc'] == 143 and entry['stopped_by'] == 'holder'
    assert entry['stop_requested']['outcome'] == 'confirmed'
    assert entry['exit_reason'] == 'holder_stop' and 'error' not in entry


def test_successful_kill_does_not_prove_terminal_state_when_stop_fails(run_control, monkeypatch):
    c = run_control
    backend = node.run
    def failed_stop(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'stop'):
            raise subprocess.CalledProcessError(1, argv)
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', failed_stop)
    with pytest.raises(subprocess.CalledProcessError):
        node.stop_run(LEASE, c.cfg, 'run-A', 'KILL')
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert not entry['finished'] and entry['uncertain']
    assert entry['stopped_by'] == 'holder' and entry['stop_requested']['outcome'] == 'confirmed'


def test_killed_scope_collected_before_stop_is_still_a_success(run_control, monkeypatch):
    c = run_control
    backend = node.run
    def collected(*argv, **kwargs):
        if argv[:2] == ('/usr/bin/systemctl', 'kill'):
            del c.states[c.scope]
        if argv[:2] == ('/usr/bin/systemctl', 'stop'):
            raise subprocess.CalledProcessError(5, argv)
        return backend(*argv, **kwargs)
    monkeypatch.setattr(node, 'run', collected)
    result = node.stop_run(LEASE, c.cfg, 'run-A', 'KILL')
    assert result['stopped'] and result['stopped_by'] == 'holder'
    assert node.load(LEASE)['run_scopes']['run-A']['finished']


def test_runs_listing_separates_registry_and_holder_written_capture_data(run_control):
    c = run_control
    other = c.register('run-B')
    c.states[other]['active'] = False
    node.record_run_exit(LEASE, 'run-B', other, 7)
    (c.path / 'runs' / 'run-B' / 'rc').write_text('99\n')
    result = node.lease_runs(LEASE, c.cfg)
    live, ended = result['runs']
    assert (live['run_name'], live['scope'], live['started'], live['active']) == ('run-A', c.scope, 1000, True)
    assert live['capture'] == {'holder_written': True, 'rc': None}
    assert ended['run_name'] == 'run-B' and ended['rc'] == 7 and not ended['active']
    assert ended['capture'] == {'holder_written': True, 'rc': 99}


def test_unknown_lease_or_unregistered_run_cannot_be_stopped(run_control):
    c = run_control
    with pytest.raises(node.Refused, match='unknown lease'):
        node.stop_run('00000000-0000-4000-8000-000000000001', c.cfg, 'run-A')
    with pytest.raises(node.Refused, match='not recorded for this lease'):
        node.stop_run(LEASE, c.cfg, 'legacy-run')


def test_run_registry_prunes_only_finished_entries_and_disappears_on_release(run_control, monkeypatch):
    c = run_control
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 2)
    second = c.register('run-B')
    with pytest.raises(node.Refused, match='too many unfinished runs'):
        c.register('run-C')
    node.record_run_exit(LEASE, 'run-A', c.scope, 0)
    c.register('run-C')
    assert set(node.load(LEASE)['run_scopes']) == {'run-B', 'run-C'}
    assert c.states[second]['active']
    node.release(LEASE, c.cfg)
    assert node.load(LEASE) is None
    assert 'run_scopes' not in node.load_cleanup(LEASE)['row']


@pytest.mark.parametrize('dead_state', ['gone', 'failed'])
def test_dead_supervisor_records_are_reconciled_outside_the_lock_before_the_cap(run_control, monkeypatch, dead_state):
    c = run_control
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 2)
    other = c.register('run-B')
    row = node.load(LEASE)
    row['run_scopes']['run-A']['uncertain'] = True
    node.save(LEASE, row)
    if dead_state == 'gone':
        del c.states[c.scope]
    else:
        c.states[c.scope].update(active=False, state='failed')
    query = node.subprocess.run
    def unlocked_query(argv, **kwargs):
        assert_run_state_lock_is_free()
        assert 0 < kwargs['timeout'] <= node.RUN_RECONCILE_SECONDS
        return query(argv, **kwargs)
    monkeypatch.setattr(node.subprocess, 'run', unlocked_query)
    with (node.STATE / '.lock').open('a+') as lock:
        node.fcntl.flock(lock, node.fcntl.LOCK_EX)
        node.reconcile_run_scopes(LEASE, lock)
    entry = node.load(LEASE)['run_scopes']['run-A']
    assert entry['finished'] and entry['reconciled'] and entry['rc'] is None and entry['ended'] == 1000
    assert not entry.get('uncertain')
    assert not node.load(LEASE)['run_scopes']['run-B']['finished']
    c.register('run-C')
    assert set(node.load(LEASE)['run_scopes']) == {'run-B', 'run-C'}
    assert c.states[other]['active']


@pytest.mark.parametrize('state', ['foreign', 'unavailable'])
def test_cap_reconciliation_keeps_unproven_or_foreign_runs_unfinished(run_control, monkeypatch, state):
    c = run_control
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 1)
    if state == 'foreign':
        c.states[c.scope].update(active=False, slice=node.unit('00000000-0000-4000-8000-000000000001'))
    else:
        def unavailable(argv, **kwargs):
            assert_run_state_lock_is_free()
            raise subprocess.TimeoutExpired(argv, kwargs['timeout'])
        monkeypatch.setattr(node.subprocess, 'run', unavailable)
    with pytest.raises(node.Refused, match='too many unfinished runs'):
        c.register('run-B')
    assert set(node.load(LEASE)['run_scopes']) == {'run-A'}
    assert not node.load(LEASE)['run_scopes']['run-A']['finished']


def test_reconciliation_does_not_finish_a_replaced_run_record(run_control, monkeypatch):
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 1)
    def replace_during_query(argv, **kwargs):
        assert_run_state_lock_is_free()
        row = node.load(LEASE)
        row['run_scopes']['run-A']['scope_identity'][1] += 1
        node.save(LEASE, row)
        return SimpleNamespace(returncode=4, stdout=f'Id={run_control.scope}\nLoadState=not-found\n')
    monkeypatch.setattr(node.subprocess, 'run', replace_during_query)
    with (node.STATE / '.lock').open('a+') as lock:
        node.fcntl.flock(lock, node.fcntl.LOCK_EX)
        node.reconcile_run_scopes(LEASE, lock)
    assert not node.load(LEASE)['run_scopes']['run-A']['finished']


def test_cap_reconciliation_uses_one_batch_and_one_overall_deadline(run_control, monkeypatch):
    c = run_control
    c.register('run-B')
    c.register('run-C')
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 3)
    times = iter([100, 105])
    monkeypatch.setattr(node, 'time', SimpleNamespace(time=lambda: 1000, monotonic=lambda: next(times)))
    queries = []
    def deadline_expires(argv, **kwargs):
        assert_run_state_lock_is_free()
        assert kwargs['timeout'] == 15
        assert set(argv[2:argv.index('--no-pager')]) == set(c.states)
        queries.append(argv)
        raise subprocess.TimeoutExpired(argv, kwargs['timeout'])
    monkeypatch.setattr(node.subprocess, 'run', deadline_expires)
    with pytest.raises(node.Refused, match='bounded reconciliation did not free a slot'):
        c.register('run-D')
    assert len(queries) == 1
    records = node.load(LEASE)['run_scopes']
    assert set(records) == {'run-A', 'run-B', 'run-C'}
    assert all(not entry['finished'] and entry['uncertain'] for entry in records.values())


def test_uncertain_entry_is_not_pruned_even_if_previously_marked_finished(run_control, monkeypatch):
    c = run_control
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 1)
    row = node.load(LEASE)
    row['run_scopes']['run-A'].update(finished=True, uncertain=True)
    node.save(LEASE, row)
    queries = []
    def unavailable(argv, **kwargs):
        assert_run_state_lock_is_free()
        queries.append(argv)
        raise subprocess.TimeoutExpired(argv, kwargs['timeout'])
    monkeypatch.setattr(node.subprocess, 'run', unavailable)
    with pytest.raises(node.Refused, match='too many unfinished runs'):
        c.register('run-B')
    assert len(queries) == 1
    assert set(node.load(LEASE)['run_scopes']) == {'run-A'}
    assert node.load(LEASE)['run_scopes']['run-A']['uncertain']


def test_batch_reconciliation_settles_only_explicit_terminal_units(run_control, monkeypatch):
    c = run_control
    other = c.register('run-B')
    c.register('run-C')
    monkeypatch.setattr(node, 'MAX_RUN_RECORDS', 3)
    def partial(argv, **kwargs):
        assert_run_state_lock_is_free()
        return SimpleNamespace(returncode=4, stdout=(
            f'Id={c.scope}\nLoadState=not-found\n\n'
            f'Id={other}\nLoadState=loaded\nSlice={node.unit(LEASE)}\nActiveState=active\n'))
    monkeypatch.setattr(node.subprocess, 'run', partial)
    with (node.STATE / '.lock').open('a+') as lock:
        node.fcntl.flock(lock, node.fcntl.LOCK_EX)
        node.reconcile_run_scopes(LEASE, lock)
    records = node.load(LEASE)['run_scopes']
    assert records['run-A']['finished'] and records['run-A']['reconciled']
    assert not records['run-B']['finished'] and not records['run-B'].get('uncertain')
    assert not records['run-C']['finished'] and records['run-C']['uncertain']
    c.register('run-D')
    assert set(node.load(LEASE)['run_scopes']) == {'run-B', 'run-C', 'run-D'}


@pytest.mark.parametrize('failure,state,terminal', [
    ('launch', 'unavailable', True), ('wait-timeout', 'unavailable', False),
    ('wait-refused', 'active', False), ('wait-oserror', 'active', False), ('memory', 'active', False),
    ('wait-refused', 'gone', True), ('wait-refused', 'failed', True),
])
def test_launch_errors_need_terminal_evidence_before_finishing(run_control_cli, launcher_proc, monkeypatch,
                                                             failure, state, terminal):
    c = run_control_cli
    monkeypatch.setattr(node, 'isolated_run_command', lambda *args, **kwargs: ['/bin/true'])
    class Process:
        pid = 12345
        code = None
        def poll(self): return self.code
        def kill(self): self.code = -9
        def wait(self, *, timeout):
            assert timeout == node.RUN_LAUNCHER_STOP_SECONDS
            return self.code
    def launch(argv, **kwargs):
        if failure == 'launch':
            raise OSError('launch failed')
        scope = next(arg.removeprefix('--unit=') for arg in argv if arg.startswith('--unit='))
        if state != 'gone':
            c.states[scope] = {'slice': node.unit(LEASE), 'active': state != 'failed'}
        if state == 'failed':
            c.states[scope]['state'] = 'failed'
        write_launcher_stat(launcher_proc, Process.pid, '25')
        return Process()
    def wait(*args):
        if failure == 'wait-timeout':
            raise subprocess.TimeoutExpired('systemctl', 30)
        if failure == 'wait-refused':
            raise node.Refused('scope did not become active')
        raise OSError('scope query failed')
    monkeypatch.setattr(node.subprocess, 'Popen', launch)
    monkeypatch.setattr(node, 'wait_for_scope', wait)
    query = node.subprocess.run
    queried = []
    def unlocked_query(argv, **kwargs):
        assert_run_state_lock_is_free()
        queried.append(argv)
        if state == 'unavailable':
            raise subprocess.TimeoutExpired(argv, kwargs['timeout'])
        return query(argv, **kwargs)
    monkeypatch.setattr(node.subprocess, 'run', unlocked_query)
    if failure == 'memory':
        def memory(*args):
            raise OSError('memory read failed')
        monkeypatch.setattr(node, 'slice_memory', memory)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    with pytest.raises((OSError, node.Refused, subprocess.TimeoutExpired)):
        node.main()
    assert node.load(LEASE)['configured'] == c.row['configured']
    records = node.load(LEASE)['run_scopes']
    assert len(records) == 2
    entry = next(entry for name, entry in records.items() if name != 'run-A')
    assert entry['finished'] is terminal and entry['error']
    assert entry.get('rc') == (127 if failure == 'launch' else None)
    if terminal:
        assert entry['ended'] == 1000 and not entry.get('uncertain')
    else:
        assert entry['uncertain'] and 'ended' not in entry
    assert bool(queried) is (failure != 'launch')
    log = json.loads(node.LOG.read_text().splitlines()[-1])
    assert log['action'] == ('run-ended' if terminal else 'run-uncertain') and log['detail']['scope'] == entry['scope']
    assert_run_state_lock_is_free()


@pytest.mark.parametrize('tail', [[], ['--signal', 'TERM'], ['--signal', 'KILL'], ['--signal', 'INT']])
def test_tenant_allowlist_accepts_run_controls_as_single_argv(tail):
    loader = importlib.machinery.SourceFileLoader('cm_run_control_tenant', 'scripts/cm-lease-tenant-ssh')
    spec = importlib.util.spec_from_loader(loader.name, loader)
    tenant = importlib.util.module_from_spec(spec)
    loader.exec_module(tenant)
    for args in (['runs', '--lease-id', LEASE], ['run-stop', '--lease-id', LEASE, '--run', 'run-A', *tail]):
        command = ' '.join(['sudo', '-n', '/usr/local/bin/cm-lease', *args])
        argv, _ = tenant.classify(command)
        assert argv == ['/usr/bin/sudo', '-n', '/usr/local/bin/cm-lease', *args]
        parsed = node.parser().parse_args(args)
        assert parsed.lease_id == LEASE
    for extra in ('--run ../other', '--run run-A --signal USR1', '--run run-A --signal KILL extra',
                  '--run run-A --lease-id other', '--run run-A; systemctl stop foreign.scope',
                  '--run=run-A', '--run run-A --signal=KILL'):
        argv, _ = tenant.classify(f'sudo -n /usr/local/bin/cm-lease run-stop --lease-id {LEASE} {extra}')
        assert argv is None
    assert tenant.classify(f'sudo -n /usr/local/bin/cm-lease runs --lease-id {LEASE} extra')[0] is None


@pytest.mark.parametrize('key,bad', [('min_free_gb', 0), ('min_free_gb', True),
                                      ('owner_dir_cap_gb', '20'), ('owner_dir_cap_gb', -1)])
def test_invalid_disk_policy_refuses_grant_but_not_release(context, key, bad):
    cfg, args, _ = context
    node.grant(args, cfg)
    cfg[key] = bad
    other = SimpleNamespace(**vars(args))
    other.lease_id = '00000000-0000-4000-8000-000000000001'
    with pytest.raises(node.Refused, match=key):
        node.grant(other, cfg)
    assert node.release(LEASE, cfg)['released']


def test_grant_refuses_low_free_disk(context, monkeypatch):
    cfg, args, _ = context
    monkeypatch.setattr(node.shutil, 'disk_usage', lambda path: SimpleNamespace(free=14 * 1024 ** 3))
    with pytest.raises(node.Refused, match='insufficient free space'):
        node.grant(args, cfg)
    assert node.load(LEASE) is None


def test_free_space_floor_checks_the_lease_filesystem_not_home(context, monkeypatch):
    """regen2b 12-09: /home (boot disk) at 15 G free, /home/cmlease on /data with 81 G free."""
    cfg, args, _ = context
    work = cfg['workdir_root']
    sizes = {'/home': 14 * 1024 ** 3}
    seen = []
    def usage(path):
        seen.append(str(path))
        return SimpleNamespace(free=sizes.get(str(path), 100 * 1024 ** 3))
    monkeypatch.setattr(node.shutil, 'disk_usage', usage)
    assert node.grant(args, cfg)
    assert '/home' not in seen and seen and all(p.startswith(work) for p in seen)
    other = SimpleNamespace(**vars(args))
    other.lease_id = '00000000-0000-4000-8000-000000000002'
    sizes[str(node.workdir_root(cfg))] = 14 * 1024 ** 3
    with pytest.raises(node.Refused, match=f'insufficient free space on {node.workdir_root(cfg)}'):
        node.grant(other, cfg)


def test_free_space_floor_uses_nearest_existing_parent(tmp_path, monkeypatch):
    """Swarm-Coord 68d72c45: owners/ may not exist yet on a fresh box; never crash."""
    seen = []
    monkeypatch.setattr(node.shutil, 'disk_usage',
                        lambda path: seen.append(str(path)) or SimpleNamespace(free=100 * 1024 ** 3))
    node.require_free_space({}, tmp_path / 'owners' / 'missing')
    assert seen == [str(tmp_path)]


def test_grant_is_idempotent_and_loose_limits_memory_only(context):
    cfg, args, calls = context
    first = node.grant(args, cfg)
    second = node.grant(args, cfg)
    assert first == second
    properties = [call for call in calls if 'set-property' in call]
    assert len(properties) == 2
    assert all(call[4:] == ('MemoryMax=16G',) for call in properties)


def test_interrupted_grant_remains_reserved_and_is_reconfigured(context, monkeypatch):
    cfg, args, calls = context
    def fail(*args, **kwargs):
        raise OSError('lost reply')
    monkeypatch.setattr(node, 'run', fail)
    with pytest.raises(OSError):
        node.grant(args, cfg)
    assert not node.load(LEASE).get('configured')
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: calls.append(args))
    assert node.grant(args, cfg)['configured']
    assert any('set-property' in call for call in calls)


def test_pinned_grant_and_release_address_only_lease_slice(context):
    cfg, args, calls = context
    args.pin = '0,8'
    node.grant(args, cfg)
    properties = next(call for call in calls if 'set-property' in call)
    assert properties[4:] == ('MemoryMax=16G', 'AllowedCPUs=0,8')
    result = node.release(LEASE, cfg)
    assert result['released']
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) in calls
    assert (node.Path(cfg['workdir_root']) / LEASE / 'OWNER.md').exists()
    assert node.release(LEASE, cfg)['already_absent']


def test_grant_rejects_conflicting_duplicate_and_invalid_cpu_count(context):
    cfg, args, calls = context
    args.pin = '0'
    with pytest.raises(node.Refused):
        node.grant(args, cfg)
    args.pin = '0,8'
    node.grant(args, cfg)
    args.mem_gb = 8
    with pytest.raises(node.Refused):
        node.grant(args, cfg)


def test_expired_grant_retry_releases_the_node_reservation(context, monkeypatch):
    cfg, args, calls = context
    node.grant(args, cfg)
    monkeypatch.setattr(node.time, 'time', lambda: 2001)
    result = node.grant(args, cfg)
    assert result['lease_id'] == LEASE and result['expired'] and result['released']
    assert node.load(LEASE) is None
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) in calls


def test_workdir_creation_drops_privileges_before_touching_user_path(monkeypatch, tmp_path):
    calls = []
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: calls.append(args) or '{"device": 1, "inode": 2, "sha256": "x"}')
    marker = node.create_workdir(tmp_path / LEASE, 'agent:daemon:owner', LEASE, 2000, 'lucas')
    assert calls[0][:5] == ('/usr/sbin/runuser', '-u', 'lucas', '--', '/usr/bin/python3')
    assert marker['inode'] == 2
    assert not (tmp_path / LEASE).exists()


def _use_local_workdir_commands(monkeypatch):
    """Execute the runuser payload as this test user, within pytest's tmpdir."""
    calls = []
    def run(*args, **kwargs):
        calls.append(args)
        if args[0] == '/usr/sbin/runuser':
            completed = subprocess.run(args[4:], check=True, text=True, capture_output=True)
            return completed.stdout.strip()
        assert args[:2] in (('/usr/bin/systemctl', 'start'), ('/usr/bin/systemctl', 'stop'),
                            ('/usr/bin/systemctl', 'set-property'))
        return ''
    monkeypatch.setattr(node, 'create_workdir', REAL_CREATE_WORKDIR)
    monkeypatch.setattr(node, 'refresh_retained_owner', REAL_REFRESH_OWNER)
    monkeypatch.setattr(node, 'inspect_checkout', REAL_INSPECT_CHECKOUT)
    monkeypatch.setattr(node, 'run', run)
    return calls


def test_generated_owner_marker_keeps_evidence_out_of_runs(context, monkeypatch):
    # #114 (#6353): a sheet that created runs/Lv91 for JUnit on our old "keep evidence in
    # runs/" advice tripped the runner's network audit. runs/ is cm-lease's run record.
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    text = (node.Path(row['workdir']) / 'OWNER.md').read_text()
    assert 'keep evidence in <dir>/ (e.g. results/)' in text
    assert 'runs/ holds cm-lease run records, never create entries there' in text
    assert 'keep evidence in runs/' not in text


def test_release_preserves_generated_marker_and_workdir_even_when_empty(context, monkeypatch):
    cfg, args, _ = context
    calls = _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    assert (path / 'OWNER.md').is_file()
    assert row['owner_marker']['inode'] == (path / 'OWNER.md').stat().st_ino
    result = node.release(LEASE, cfg)
    assert result['released'] and result['workdir_bytes'] > 0
    assert path.exists() and (path / 'OWNER.md').is_file()
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) in calls


def test_release_preserves_user_files_and_generated_marker(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    (path / 'results.txt').write_text('keep this')
    result = node.release(LEASE, cfg)
    assert result['released'] and result['workdir_bytes'] > 0
    assert (path / 'results.txt').read_text() == 'keep this'
    assert (path / 'OWNER.md').is_file()


def test_release_recreates_deleted_owner_marker_for_retained_files(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    (path / 'OWNER.md').unlink()
    (path / 'result').write_text('keep')
    result = node.release(LEASE, cfg)
    assert result['released'] and 'cleanup_skipped' not in result
    marker = (path / 'OWNER.md').read_text()
    assert args.owner in marker and LEASE in marker and 'delete-after:' in marker
    assert (path / 'result').read_text() == 'keep'


@pytest.mark.parametrize('change', ['edited', 'replaced', 'symlink', 'no_marker'])
def test_release_preserves_unrecognized_owner_file(context, monkeypatch, tmp_path, change):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    owner = path / 'OWNER.md'
    original = owner.read_bytes()
    if change == 'edited':
        owner.write_text('my own notes')
    elif change == 'replaced':
        replacement = path / 'replacement'
        replacement.write_bytes(original)
        replacement.replace(owner)
    elif change == 'symlink':
        external = tmp_path / 'external'
        external.write_text('external data')
        owner.unlink()
        owner.symlink_to(external)
    else:
        saved = node.load(LEASE)
        saved.pop('owner_marker')
        node.save(LEASE, saved)
    repo = path / 'repo'
    repo.mkdir()
    (repo / 'source.py').write_text('checkout')
    (path / 'results.xml').write_text('keep evidence')
    result = node.release(LEASE, cfg)
    assert result['released']
    assert owner.exists() or owner.is_symlink()
    if change == 'edited':
        assert owner.read_text() == 'my own notes'
    if change == 'replaced':
        assert owner.read_bytes() == original
    if change == 'symlink':
        assert owner.is_symlink() and external.read_text() == 'external data'
    # EP-LEASE-PH2-ORDER-1209: a changed marker is preserved and reported,
    # but it never blocks checkout cleanup; evidence stays.
    assert result['owner_marker_preserved']
    assert 'cleanup_skipped' not in result
    assert result['checkout_cleanup_state'] == 'done' and not repo.exists()
    assert (path / 'results.xml').read_text() == 'keep evidence'
    log = [json.loads(line) for line in node.LOG.read_text().splitlines()]
    assert any(e['action'] == 'owner-marker-preserved' and e['lease_id'] == LEASE for e in log)
    if change in ('edited', 'replaced'):
        assert 'OWNER.md changed' in result['owner_marker_preserved']
    # Purge still needs the generated marker's identity from release.
    assert 'retained_owner_marker' not in node.load_cleanup(LEASE)


def test_changed_marker_never_lets_a_symlinked_repo_escape(context, monkeypatch, tmp_path):
    # TR 18c2ece4: with the marker changed, the realpath/identity guards
    # alone must still refuse a repo/ symlink that points outside the lease.
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / 'OWNER.md').write_text('my own notes')
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'evidence').write_text('untouched')
    (path / 'repo').symlink_to(outside, target_is_directory=True)
    result = node.release(LEASE, cfg)
    assert result['owner_marker_preserved']
    assert result['checkout_cleanup_state'] == 'skipped'
    assert (outside / 'evidence').read_text() == 'untouched'
    assert (path / 'repo').is_symlink() and (path / 'OWNER.md').read_text() == 'my own notes'
    log = [json.loads(line) for line in node.LOG.read_text().splitlines()]
    assert [e['action'] for e in log].count('checkout-cleanup-skipped') == 1


def test_marker_removed_but_not_recreated_is_not_called_preserved(context, monkeypatch):
    cfg, args, _ = context
    node.grant(args, cfg)
    def refresh(*args):
        raise subprocess.CalledProcessError(
            1, ['python3'], stderr='Traceback ...\nRuntimeError: OWNER.md not recreated: [Errno 28] No space left on device\n')
    monkeypatch.setattr(node, 'refresh_retained_owner', refresh)
    result = node.release(LEASE, cfg)
    assert 'owner_marker_preserved' not in result
    assert 'No space left' in result['owner_marker_refresh_failed']
    log = [json.loads(line) for line in node.LOG.read_text().splitlines()]
    assert any(e['action'] == 'owner-marker-refresh-failed' for e in log)


def test_release_skip_is_written_to_the_audit_log(context, monkeypatch):
    cfg, args, _ = context
    node.grant(args, cfg)
    monkeypatch.setattr(node, 'inspect_checkout',
                        lambda *args: (_ for _ in ()).throw(RuntimeError('inspect failed')))
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped' and 'inspect failed' in result['cleanup_skipped']
    log = [json.loads(line) for line in node.LOG.read_text().splitlines()]
    skipped = [e for e in log if e['action'] == 'checkout-cleanup-skipped']
    assert skipped and 'inspect failed' in skipped[0]['detail']['reason']


@pytest.mark.parametrize('exit_code', [0, 137])
def test_scope_resets_failed_after_job_exit_without_changing_result(monkeypatch, exit_code):
    calls = []
    class Process:
        code = None
        def poll(self): return self.code
        def wait(self):
            self.code = exit_code
            return self.code
    def run(args, **kwargs):
        calls.append((args, kwargs))
        return SimpleNamespace(returncode=0)
    monkeypatch.setattr(node.subprocess, 'run', run)
    monkeypatch.setattr(node.fcntl, 'flock', lambda *args: None)
    scope = 'cmlease-job-123.scope'
    assert node.wait_for_scope(Process(), scope, object()) == exit_code
    assert calls[-1][0] == ['/usr/bin/systemctl', 'reset-failed', scope]
    assert calls[-1][1]['check'] is False


def test_scope_reset_failure_does_not_replace_job_exit_code(monkeypatch):
    class Process:
        code = None
        def poll(self): return self.code
        def wait(self):
            self.code = 137
            return self.code
    def run(args, **kwargs):
        if args[1] == 'reset-failed':
            raise OSError('systemctl unavailable')
        return SimpleNamespace(returncode=0)
    monkeypatch.setattr(node.subprocess, 'run', run)
    monkeypatch.setattr(node.fcntl, 'flock', lambda *args: None)
    assert node.wait_for_scope(Process(), 'cmlease-job-123.scope', object()) == 137


def test_scope_timeout_stops_and_resets_failed_unit(monkeypatch):
    calls = []
    class Process:
        code = None
        def poll(self): return self.code
        def terminate(self): pass
        def wait(self):
            self.code = -15
            return self.code
    def run(args, **kwargs):
        calls.append(args)
        return SimpleNamespace(returncode=1)
    times = iter([0, 31])
    monkeypatch.setattr(node, 'time', SimpleNamespace(monotonic=lambda: next(times)))
    monkeypatch.setattr(node.subprocess, 'run', run)
    with pytest.raises(node.Refused, match='scope did not become active'):
        node.wait_for_scope(Process(), 'cmlease-job-123.scope', object())
    assert calls[-2:] == [['/usr/bin/systemctl', 'stop', 'cmlease-job-123.scope'],
                          ['/usr/bin/systemctl', 'reset-failed', 'cmlease-job-123.scope']]


@pytest.mark.parametrize('pin', [None, '0,8'])
@pytest.mark.parametrize('default,network,reason,effective', [
    (None, None, '', 'host'),
    ('host', None, '', 'host'),
    ('host', 'none', '', 'none'),
    ('none', None, '', 'none'),
    ('none', 'none', '', 'none'),
    ('none', 'host', 'approved dependency preparation', 'host'),
])
def test_run_scope_requests_collection_on_success_or_failure(context, monkeypatch, pin,
                                                            default, network, reason, effective):
    cfg, args, _ = context
    if default is not None:
        cfg['run_network_default'] = default
    args.pin = pin
    row = node.grant(args, cfg)
    state = node.STATE
    launched = []

    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name

    process = object()
    published = []
    monkeypatch.setattr(node, 'record_run_scope', lambda ident, cfg, name, scope, lock:
                        published.append((ident, name, scope)))
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    flags = ['--network', network] if network else []
    if reason:
        flags += ['--network-reason', reason]
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, *flags, '--', '/bin/true'])
    def launch(argv, **kwargs):
        assert published
        assert published[-1][0] == LEASE and '--unit=' + published[-1][2] in argv
        launched.append(argv)
        return process
    monkeypatch.setattr(node.subprocess, 'Popen', launch)
    monkeypatch.setattr(node, 'wait_for_scope', lambda p, scope, lock: 247 if p is process else -1)
    monkeypatch.setattr(node, 'run_scope_state', lambda *args, **kwargs: {'active': False, 'finished': True})
    with pytest.raises(SystemExit) as exc:
        node.main()
    assert exc.value.code == 247
    argv = launched[0]
    assert argv[:3] == ['/usr/bin/systemd-run', '--quiet', '--scope']
    assert '--slice=' + row['slice'] in argv
    assert '--property=TimeoutStopSec=30s' in argv
    assert '--property=CollectMode=inactive-or-failed' in argv[:argv.index('--')]
    assert not any('Delegate' in a for a in argv) and node.DELEGATE_INIT not in argv
    assert node.DELEGATE_MARKER not in argv
    assert argv[-1] == '/bin/true'
    assert '--chdir=' + row['workdir'] in argv
    assert argv.index('/usr/bin/unshare') < argv.index('/usr/bin/setpriv') < argv.index('--chdir=' + row['workdir'])
    assert '--pid' in argv and '--mount-proc' in argv and '--kill-child=KILL' in argv
    assert '--no-new-privs' in argv and '--bounding-set=-all' in argv
    assert '--pdeathsig=KILL' in argv
    assert argv.index(node.PID_INIT) < argv.index(node.CAPTURE_RUN)
    assert ('/usr/bin/taskset' in argv) is bool(pin)
    assert ('--net' in argv) is (effective == 'none')
    if effective == 'none':
        assert argv.index('/usr/bin/unshare') < argv.index(node.NETWORK_INIT) < argv.index('/usr/bin/setpriv')
    capture = argv.index(node.CAPTURE_RUN)
    assert published[-1][1] == argv[capture + 3]
    assert argv[argv.index(node.MOUNT_TMP) + 1] == row['workdir'] + '/.tmp/' + argv[capture + 3]
    assert argv[capture + 5:capture + 7] == [effective, reason]
    entry = json.loads(node.LOG.read_text().splitlines()[-1])
    assert entry['action'] == 'run'
    assert entry['detail'] == {'network': effective, 'network_reason': reason}



def test_run_delegate_memory_delegates_only_the_job_scope(context, monkeypatch):
    cfg, args, _ = context
    row = node.grant(args, cfg)
    state = node.STATE
    launched = []

    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name

    process = object()
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--delegate-memory', '--', '/bin/true'])
    monkeypatch.setattr(node.subprocess, 'Popen', lambda argv: launched.append(argv) or process)
    monkeypatch.setattr(node, 'wait_for_scope', lambda p, scope, lock: 0)
    with pytest.raises(SystemExit) as exc:
        node.main()
    assert exc.value.code == 0
    argv = launched[0]
    sep = argv.index('--')
    assert '--property=Delegate=memory' in argv[:sep]
    # The delegation helper is the scope's first process, before PID isolation and the privilege drop.
    assert argv[sep + 1:sep + 5] == ['/usr/bin/python3', '-I', '-c', node.DELEGATE_INIT]
    assert argv[sep + 7:sep + 10] == ['/sys/fs/cgroup', '/proc/self/cgroup', row['slice']]
    assert argv.index(node.DELEGATE_INIT) < argv.index('/usr/bin/unshare') < argv.index('/usr/bin/setpriv')
    # The marker is an env assignment after --reset-env, so the job sees CM_LEASE_CGROUP.
    assert argv.index('--reset-env') < argv.index(node.DELEGATE_MARKER) < argv.index(node.PID_INIT)
    entry = json.loads(node.LOG.read_text().splitlines()[-1])
    assert entry['detail'] == {'network': 'host', 'network_reason': '', 'delegate_memory': True}


def test_isolated_run_command_refuses_a_bad_delegate_slice(context, monkeypatch):
    cfg, _, _ = context
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda _: SimpleNamespace(pw_uid=1, pw_gid=1, pw_dir='/h'))
    for bad in ('a/b.slice', 'cmlease.scope', ''):
        if bad == '':
            assert node.DELEGATE_INIT not in node.isolated_run_command(cfg, 'u', '/w', ['/bin/true'], delegate_slice=bad)
            continue
        with pytest.raises(node.Refused, match='invalid lease slice'):
            node.isolated_run_command(cfg, 'u', '/w', ['/bin/true'], delegate_slice=bad)


def _fake_cgroup(tmp_path, rel):
    root = tmp_path / 'cg'
    base = root / rel.strip('/')
    base.mkdir(parents=True)
    for name in ('cgroup.procs', 'cgroup.threads', 'cgroup.subtree_control'):
        (base / name).write_text('')
    proc = tmp_path / 'proc-self-cgroup'
    proc.write_text('0::' + rel + '\n')
    return root, base, proc


def _run_delegate_init(root, proc, lease_slice, *command):
    import os
    import sys
    return subprocess.run([sys.executable, '-I', '-c', node.DELEGATE_INIT, str(os.getuid()), str(os.getgid()),
                           str(root), str(proc), lease_slice, *command],
                          capture_output=True, text=True, timeout=30, check=False)


def test_delegate_init_moves_itself_hands_the_scope_over_and_fills_the_marker(tmp_path):
    rel = '/cmlease.slice/cmlease-abc.slice/cmlease-job-0123.scope'
    root, base, proc = _fake_cgroup(tmp_path, rel)
    result = _run_delegate_init(root, proc, 'cmlease-abc.slice', '/usr/bin/env', node.DELEGATE_MARKER,
                                '/usr/bin/printenv', 'CM_LEASE_CGROUP')
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == str(base)
    assert (base / 'supervisor').is_dir()
    assert (base / 'supervisor' / 'cgroup.procs').read_text().isdigit()
    assert (base / 'cgroup.subtree_control').read_text() == '+memory'


@pytest.mark.parametrize('rel,lease_slice', [
    ('/cmlease.slice/cmlease-abc.slice/cmlease-job-0123.scope', 'cmlease-other.slice'),
    ('/cmlease.slice/cmlease-abc.slice/session-1.scope', 'cmlease-abc.slice'),
    ('/cmlease.slice/cmlease-abc.slice/../cmlease-job-0123.scope', 'cmlease-abc.slice'),
    ('/cmlease-job-0123.scope', 'cmlease-abc.slice'),
])
def test_delegate_init_refuses_any_other_cgroup(tmp_path, rel, lease_slice):
    root = tmp_path / 'cg'
    root.mkdir()
    proc = tmp_path / 'proc-self-cgroup'
    proc.write_text('0::' + rel + '\n')
    result = _run_delegate_init(root, proc, lease_slice, '/usr/bin/touch', str(tmp_path / 'ran'))
    assert result.returncode != 0 and 'refusing to delegate' in result.stderr
    assert not (tmp_path / 'ran').exists()
    assert list(root.iterdir()) == []


def test_delegate_init_refuses_without_the_unified_hierarchy(tmp_path):
    root = tmp_path / 'cg'
    root.mkdir()
    proc = tmp_path / 'proc-self-cgroup'
    proc.write_text('12:memory:/x\n1:name=systemd:/x\n')
    result = _run_delegate_init(root, proc, 'cmlease-abc.slice', '/usr/bin/touch', str(tmp_path / 'ran'))
    assert result.returncode != 0 and 'unified cgroup' in result.stderr
    assert not (tmp_path / 'ran').exists()

@pytest.mark.parametrize('bad', ['invalid', '', None, True, [], {}])
def test_run_network_policy_refuses_invalid_defaults(bad):
    with pytest.raises(node.Refused, match='run_network_default must be'):
        node.run_network_policy({'run_network_default': bad}, 'none')


@pytest.mark.parametrize('reason', ['', '   '])
def test_run_network_host_override_requires_reason(reason):
    with pytest.raises(node.Refused, match='requires a non-empty --network-reason'):
        node.run_network_policy({'run_network_default': 'none'}, 'host', reason)
    assert node.run_network_policy({'run_network_default': 'none'}, 'host', ' approved ') == ('host', 'approved')


@pytest.mark.parametrize('default', ['none', 'invalid'])
def test_run_network_refuses_before_launch(context, monkeypatch, default):
    cfg, args, _ = context
    node.grant(args, cfg)
    cfg['run_network_default'] = default
    state = node.STATE
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE,
                                        '--network', 'host', '--', '/bin/true'])
    monkeypatch.setattr(node.subprocess, 'Popen', lambda *args: pytest.fail('must refuse before launch'))
    message = 'requires a non-empty --network-reason' if default == 'none' else 'run_network_default must be'
    with pytest.raises(node.Refused, match=message):
        node.main()


@pytest.mark.parametrize('network', ['none', 'host'])
@pytest.mark.parametrize('reason', ['first\nsecond', 'first\rsecond', 'first\u2028second', '\0', 'x' * 501])
def test_run_network_reason_is_validated_in_all_modes(network, reason):
    with pytest.raises(node.Refused, match='one line.*at most 500 characters'):
        node.run_network_policy({}, network, reason)
    assert node.run_network_policy({}, network, 'x' * 500) == (network, 'x' * 500)


@pytest.mark.parametrize('ip', ['/usr/sbin/ip', '/usr/bin/ip', None])
def test_network_none_requires_ip_and_uses_executable_fallback(context, monkeypatch, ip):
    cfg, _, _ = context
    checked = []
    def executable(path, mode):
        checked.append((path, mode))
        return path in ('/usr/bin/unshare', '/usr/bin/setpriv', ip)
    monkeypatch.setattr(node.os, 'access', executable)
    if ip is None:
        with pytest.raises(node.Refused, match='network "none" requires executable'):
            node.isolated_run_command(cfg, 'lucas', '/work', ['/bin/true'], network='none')
    else:
        argv = node.isolated_run_command(cfg, 'lucas', '/work', ['/bin/true'], network='none')
        assert '--net' in argv
        assert argv[argv.index(node.NETWORK_INIT) + 1] == ip
    assert all(mode == node.os.X_OK for _, mode in checked)


@pytest.mark.parametrize('setup_rc', [0, 1])
def test_network_none_sets_loopback_up_before_privilege_drop(monkeypatch, setup_rc):
    events = []
    def run(argv, *, check):
        events.append(('setup', argv, check))
        if setup_rc:
            raise subprocess.CalledProcessError(setup_rc, argv)
    monkeypatch.setattr(node.subprocess, 'run', run)
    monkeypatch.setattr(node.os, 'execv', lambda path, argv: events.append(('exec', path, argv)))
    monkeypatch.setattr(node.sys, 'argv', ['-c', '/usr/sbin/ip', '/usr/bin/setpriv', '--reuid=1'])
    if setup_rc:
        with pytest.raises(subprocess.CalledProcessError):
            exec(node.NETWORK_INIT)  # noqa: S102 - fixed helper; subprocess and execv are mocked
        assert len(events) == 1
    else:
        exec(node.NETWORK_INIT)  # noqa: S102 - fixed helper; subprocess and execv are mocked
        assert events[1] == ('exec', '/usr/bin/setpriv', ['/usr/bin/setpriv', '--reuid=1'])
    assert events[0] == ('setup', ['/usr/sbin/ip', 'link', 'set', 'lo', 'up'], True)


@pytest.mark.parametrize('network', ['host', 'none'])
@pytest.mark.parametrize('pin', [None, '0,8'])
@pytest.mark.parametrize('delegate', [None, 'cmlease-test.slice'])
def test_run_cache_environment_is_set_after_reset(context, monkeypatch, tmp_path, network, pin, delegate):
    cfg, _, _ = context
    account_home = tmp_path / 'account-home'
    workdir = tmp_path / 'leg'
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda _: SimpleNamespace(pw_uid=1, pw_gid=1,
                                                                      pw_dir=str(account_home)))
    argv = node.isolated_run_command(cfg, 'lucas', workdir, ['/bin/true'], pin, network,
                                     delegate_slice=delegate, run_name='run-A')
    env = argv.index('/usr/bin/env')
    assert argv.index('--reset-env') < env
    assert argv[env + 1:env + 4] == ['--chdir=' + str(workdir),
                                    'XDG_CACHE_HOME=' + str(workdir / '.cache'),
                                    'UV_CACHE_DIR=' + str(account_home / '.cache' / 'uv')]
    assert argv[env + 4] == 'TMPDIR=/tmp'
    mount = argv.index(node.MOUNT_TMP)
    assert argv.index('/usr/bin/unshare') < mount < argv.index('/usr/bin/setpriv') < env
    assert argv[mount + 1:mount + 4] == [str(workdir / '.tmp' / 'run-A'), '1', '--']
    if network == 'none':
        assert mount < argv.index(node.NETWORK_INIT) < argv.index('/usr/bin/setpriv')
    if delegate:
        assert argv.index(node.DELEGATE_INIT) < argv.index('/usr/bin/unshare')
    assert 'UV_CACHE_DIR=' + str(workdir / '.cache' / 'uv') not in argv
    assert not workdir.exists() and not account_home.exists()


@pytest.fixture
def mount_tmp_helper():
    helper = {'__name__': 'cm_lease_mount_tmp_test'}
    exec(node.MOUNT_TMP, helper)  # Fixed helper; its entrypoint does not run on import.
    return helper


@pytest.mark.parametrize('existing', [False, True])
def test_run_tmp_is_prepared_as_the_lease_user_with_private_mode(tmp_path, monkeypatch, existing):
    workdir = tmp_path / 'work'
    workdir.mkdir()
    tmp = workdir / '.tmp'
    if existing:
        tmp.mkdir(mode=0o755)
    calls = []
    def as_user(*argv, timeout):
        calls.append(argv)
        assert argv[:7] == ('/usr/sbin/runuser', '-u', 'cmlease', '--', '/usr/bin/python3', '-I', '-c')
        assert argv[7:] == (node.RUN_TMP_SETUP, str(workdir), 'run-A')
        assert timeout == 10
        # Exercise the as-user payload under this test's own unprivileged UID.
        with monkeypatch.context() as scoped:
            scoped.setattr(sys, 'argv', ['-c', str(workdir), 'run-A'])
            exec(argv[7], {'__name__': 'cm_lease_run_tmp_test'})
    monkeypatch.setattr(node, 'run', as_user)
    node.prepare_run_tmp(workdir, 'cmlease', 'run-A')
    assert len(calls) == 1
    assert tmp.is_dir() and not tmp.is_symlink()
    assert tmp.stat().st_uid == os.geteuid()
    assert tmp.stat().st_mode & 0o777 == 0o700
    leaf = tmp / 'run-A'
    assert leaf.is_dir() and leaf.stat().st_mode & 0o777 == 0o700
    assert leaf.stat().st_uid == os.geteuid()


def test_runs_in_one_lease_bind_distinct_temp_leaves(context, monkeypatch, tmp_path):
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    sources = []
    for run_name in ('run-A', 'run-B'):
        argv = node.isolated_run_command(context[0], 'lucas', tmp_path, ['/bin/true'], run_name=run_name)
        sources.append(argv[argv.index(node.MOUNT_TMP) + 1])
    assert sources == [str(tmp_path / '.tmp' / name) for name in ('run-A', 'run-B')]


@pytest.mark.parametrize('name', ['', '..', '../other', '/tmp/other', 'a/b'])
def test_temp_leaf_refuses_invalid_run_names(context, monkeypatch, name):
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    with pytest.raises(node.Refused, match='invalid run name'):
        node.isolated_run_command(context[0], 'lucas', '/work', ['/bin/true'], run_name=name)


def test_run_tmp_preparation_failure_warns_and_still_builds_the_run(context, monkeypatch, capsys):
    cfg, _, _ = context
    def fail(*args, **kwargs):
        raise subprocess.CalledProcessError(1, args)
    monkeypatch.setattr(node, 'run', fail)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    argv = node.isolated_run_command(cfg, 'lucas', '/work', ['/bin/true'])
    assert argv[-1] == '/bin/true' and node.MOUNT_TMP in argv
    assert 'cannot prepare run .tmp' in capsys.readouterr().err


@pytest.mark.parametrize('bad', ['symlink', 'parent-symlink', 'owner', 'group-mode', 'other-mode', 'file'])
def test_mount_tmp_validation_refuses_unsafe_sources(tmp_path, monkeypatch, mount_tmp_helper, bad):
    workdir = tmp_path / 'work'
    workdir.mkdir()
    tmp = workdir / '.tmp'
    tmp.mkdir(mode=0o700)
    uid = os.geteuid()
    if bad == 'symlink':
        saved = workdir / 'saved'
        tmp.rename(saved)
        tmp.symlink_to(saved, target_is_directory=True)
    elif bad == 'parent-symlink':
        alias = tmp_path / 'alias'
        alias.symlink_to(workdir, target_is_directory=True)
        tmp = alias / '.tmp'
    elif bad == 'owner':
        uid += 1
    elif bad == 'group-mode':
        tmp.chmod(0o710)
    elif bad == 'other-mode':
        tmp.chmod(0o701)
    elif bad == 'file':
        tmp.rmdir()
        tmp.write_text('not a directory')
    mounts = []
    monkeypatch.setitem(mount_tmp_helper, 'mount_bind', lambda *args: mounts.append(args))
    with pytest.raises((OSError, ValueError)):
        mount_tmp_helper['mount_tmp'](str(tmp), uid)
    assert not mounts


def test_mount_tmp_binds_the_validated_descriptor_to_both_temp_directories(tmp_path, monkeypatch, mount_tmp_helper):
    tmp = tmp_path / '.tmp'
    tmp.mkdir(mode=0o700)
    expected = tmp.stat()
    mounted = []
    def mount(source, target):
        assert source.startswith('/proc/self/fd/')
        fd = int(source.rsplit('/', 1)[1])
        info = os.fstat(fd)
        assert (info.st_dev, info.st_ino) == (expected.st_dev, expected.st_ino)
        mounted.append((fd, target))
        if target == '/tmp':
            # A shared-UID job swapping the pathname cannot redirect the next
            # bind: both mount calls use the original pinned directory.
            tmp.rename(tmp_path / 'saved')
            tmp.symlink_to(tmp_path / 'saved', target_is_directory=True)
    monkeypatch.setitem(mount_tmp_helper, 'mount_bind', mount)
    mount_tmp_helper['mount_tmp'](str(tmp), os.geteuid())
    assert [target for _, target in mounted] == ['/tmp', '/var/tmp']
    assert mounted[0][0] == mounted[1][0]
    with pytest.raises(OSError):
        os.fstat(mounted[0][0])


@pytest.mark.parametrize('fail_target', ['/tmp', '/var/tmp'])
def test_mount_tmp_failure_warns_rolls_back_and_executes_the_rest(tmp_path, monkeypatch, capsys,
                                                              mount_tmp_helper, fail_target):
    tmp = tmp_path / '.tmp'
    tmp.mkdir(mode=0o700)
    mounts, unmounts, executed = [], [], []
    def mount(source, target):
        mounts.append(target)
        if target == fail_target:
            raise PermissionError('injected mount failure')
    monkeypatch.setitem(mount_tmp_helper, 'mount_bind', mount)
    monkeypatch.setitem(mount_tmp_helper, 'unmount', unmounts.append)
    monkeypatch.setattr(os, 'execv', lambda path, argv: executed.append((path, argv)))
    mount_tmp_helper['main'](['-c', str(tmp), str(os.geteuid()), '--', '/bin/true', 'argument'])
    assert mounts == (['/tmp'] if fail_target == '/tmp' else ['/tmp', '/var/tmp'])
    assert unmounts == ([] if fail_target == '/tmp' else ['/tmp'])
    assert executed == [('/bin/true', ['/bin/true', 'argument'])]
    warning = capsys.readouterr().err
    assert 'injected mount failure' in warning and 'continuing without the bind' in warning


def test_mount_tmp_validation_failure_still_executes_the_rest(tmp_path, monkeypatch, capsys, mount_tmp_helper):
    tmp = tmp_path / '.tmp'
    tmp.mkdir(mode=0o700)
    mounts, executed = [], []
    monkeypatch.setitem(mount_tmp_helper, 'mount_bind', lambda *args: mounts.append(args))
    monkeypatch.setattr(os, 'execv', lambda path, argv: executed.append((path, argv)))
    mount_tmp_helper['main'](['-c', str(tmp), str(os.geteuid() + 1), '--', '/bin/true'])
    assert not mounts and executed == [('/bin/true', ['/bin/true'])]
    assert 'continuing without the bind' in capsys.readouterr().err


@pytest.mark.parametrize('cache_exists', [False, True])
def test_run_go_offline_defaults_depend_on_the_prefilled_module_cache(context, monkeypatch, tmp_path, cache_exists):
    cfg, _, _ = context
    cache = '/opt/cm-toolchains/gomodcache/current'
    checked = []
    def is_dir(path):
        checked.append(str(path))
        assert str(path) == cache
        return cache_exists
    monkeypatch.setattr(node.Path, 'is_dir', is_dir)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    overrides = ['GOMODCACHE=/custom/modules', 'GOPROXY=file:///custom/proxy', 'GOSUMDB=custom',
                 'GOFLAGS=-mod=vendor', 'GOTOOLCHAIN=custom']
    command = ['/usr/bin/env', *overrides, '/bin/true']
    argv = node.isolated_run_command(cfg, 'lucas', tmp_path, command)
    defaults = ['GOMODCACHE=' + cache, 'GOPROXY=off', 'GOSUMDB=off',
                'GOFLAGS=-mod=mod', 'GOTOOLCHAIN=local']
    env = argv.index('/usr/bin/env')
    init = argv.index(node.PID_INIT)
    assert checked == [cache]
    assert argv.index('--reset-env') < env < init
    assert argv[init + 1:] == command
    for assignment in defaults:
        assert (assignment in argv[env:init]) is cache_exists
    assert not any(arg.startswith('GOCACHE=') for arg in argv[env:init])
    if cache_exists:
        # Execute just the resulting env/command section to prove explicit job
        # assignments win; private TMPDIR setup is covered above.
        probe = 'import json, os; print(json.dumps({k: os.environ[k] for k in ' + repr([s.split('=')[0] for s in overrides]) + '}))'
        job = ['/usr/bin/env', *overrides, sys.executable, '-I', '-c', probe]
        result = subprocess.run([*argv[env:init - 3], *job], capture_output=True, text=True, timeout=30)
        assert result.returncode == 0, result.stderr
        assert json.loads(result.stdout) == dict(assignment.split('=', 1) for assignment in overrides)


def test_pid_isolation_refuses_unsafe_config_root_user_and_missing_utilities(context, monkeypatch):
    cfg, _, _ = context
    for mode in ('host', None, False):
        cfg['process_isolation'] = mode
        with pytest.raises(node.Refused, match='process_isolation must be pid'):
            node.isolated_run_command(cfg, 'lucas', '/work', ['/bin/true'])
    cfg['process_isolation'] = 'pid'
    monkeypatch.setattr(node.os, 'access', lambda *args: False)
    with pytest.raises(node.Refused, match='requires /usr/bin/unshare'):
        node.isolated_run_command(cfg, 'lucas', '/work', ['/bin/true'])
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda user: SimpleNamespace(pw_uid=0, pw_gid=0))
    with pytest.raises(node.Refused, match='non-root lease user'):
        node.isolated_run_command(cfg, 'root', '/work', ['/bin/true'])


def test_invalid_isolation_mode_does_not_prevent_release(context):
    cfg, args, calls = context
    node.grant(args, cfg)
    cfg['process_isolation'] = 'bad'
    assert node.release(LEASE, cfg)['released']
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) in calls


def test_extend_preserves_slice_and_release_stops_that_slice(context, monkeypatch):
    cfg, args, calls = context
    row = node.grant(args, cfg)
    state = node.STATE
    real_geteuid = node.os.geteuid
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'extend', '--lease-id', LEASE, '--expires-epoch', '2500'])
    calls.clear()
    node.main()
    updated = node.load(LEASE)
    assert updated['expires'] == 2500
    assert updated['slice'] == row['slice']
    assert updated['workdir'] == row['workdir']
    assert calls == []
    monkeypatch.setattr(node.os, 'geteuid', real_geteuid)
    monkeypatch.setattr(node, 'STATE', state)
    assert node.release(LEASE, cfg)['released']
    assert ('/usr/bin/systemctl', 'stop', row['slice']) in calls


def test_probe_requires_missing_record_and_inactive_empty_slice(context, monkeypatch):
    cfg, args, calls = context
    monkeypatch.setattr(node, 'run', lambda *a, **k: calls.append(a) or 'LoadState=loaded\nActiveState=inactive\nControlGroup=')
    assert node.probe(LEASE) == {'lease_id': LEASE, 'exists': False, 'unit_inactive': True}
    assert node.unit(LEASE) in calls[-1]
    monkeypatch.setattr(node, 'run', lambda *a, **k: 'LoadState=loaded\nActiveState=active\nControlGroup=/active')
    with pytest.raises(node.Refused):
        node.probe(LEASE)
    node.save(LEASE, {'lease_id': LEASE})
    assert node.probe(LEASE)['exists'] is True
    node.save(LEASE, {})
    assert node.probe(LEASE)['exists'] is True


def test_reap_continues_after_one_lease_fails(context, monkeypatch):
    node.save(LEASE, {'expires': 1})
    second = 'a4c4e6cf-bfad-4e66-8a63-d1fce23ba171'
    node.save(second, {'expires': 1})
    def release(ident, cfg):
        if ident == LEASE:
            raise OSError('stop failed')
        return {'lease_id': ident, 'released': True}
    monkeypatch.setattr(node, 'release', release)
    result = node.reap(context[0])
    assert result['released'] == [{'lease_id': second, 'released': True}]
    assert result['failed'][0]['lease_id'] == LEASE
    assert 'stop failed' in result['failed'][0]['error']
    assert 'stop failed' in node.LOG.read_text()


def test_config_resolves_root_but_defers_invalid_root_to_grant_or_cleanup(tmp_path, monkeypatch):
    real = tmp_path / 'real'
    real.mkdir()
    work = real / 'work'
    work.mkdir()
    link = tmp_path / 'link'
    link.symlink_to(real, target_is_directory=True)
    cfg = dict(user='lucas', max_slots=4, cpus_per_slot=2, mem_gb_per_slot=16,
               max_duration_seconds=3600, workdir_root=str(work / '..' / 'work'))

    class RootOwnedConfig:
        def lstat(self):
            return SimpleNamespace(st_uid=0, st_mode=0o600)
        def is_file(self):
            return True
        def is_symlink(self):
            return False
        def read_text(self):
            return json.dumps(cfg)

    monkeypatch.setattr(node, 'CONFIG', RootOwnedConfig())
    assert node.config()['workdir_root'] == str(work.resolve())
    cfg['workdir_root'] = str(link / 'work')
    loaded = node.config()  # invalid root does not prevent status or release setup
    with pytest.raises(node.Refused, match='symlink ancestors'):
        node.workdir_root(loaded)
    cfg['workdir_root'] = str(link)
    loaded = node.config()
    with pytest.raises(node.Refused, match='symlink ancestors'):
        node.workdir_root(loaded)


def test_release_stops_slice_and_skips_workdir_resolving_outside_root(context, tmp_path):
    cfg, args, calls = context
    node.grant(args, cfg)
    path = node.Path(cfg['workdir_root']) / LEASE
    (path / 'OWNER.md').unlink()
    path.rmdir()
    outside = tmp_path / 'outside'
    outside.mkdir()
    path.symlink_to(outside, target_is_directory=True)
    calls.clear()
    result = node.release(LEASE, cfg)
    assert result['released'] and 'workdir realpath' in result['cleanup_skipped']
    assert node.load(LEASE) is None
    assert calls == [('/usr/bin/systemctl', 'stop', node.unit(LEASE))]
    assert outside.exists()


def test_release_skips_symlink_to_another_lease_directory(context):
    cfg, args, calls = context
    node.grant(args, cfg)
    root = node.Path(cfg['workdir_root'])
    path = root / LEASE
    (path / 'OWNER.md').unlink()
    path.rmdir()
    sibling = root / 'another'
    sibling.mkdir()
    path.symlink_to(sibling, target_is_directory=True)
    result = node.release(LEASE, cfg)
    assert result['released'] and 'workdir realpath' in result['cleanup_skipped']
    assert node.load(LEASE) is None
    assert sibling.exists()


@pytest.mark.parametrize('non_raising_resolve', [False, True])
def test_release_skips_unresolvable_workdir(context, monkeypatch, non_raising_resolve):
    cfg, args, calls = context
    node.grant(args, cfg)
    path = node.Path(cfg['workdir_root']) / LEASE
    (path / 'OWNER.md').unlink()
    path.rmdir()
    path.symlink_to(path)
    # Python <=3.12 raises on a loop; 3.13 may return it as an unresolved
    # path. In the latter case the real cleanup sees exists() is false.
    if non_raising_resolve:
        original_resolve = type(path).resolve
        def resolve(self, *args, **kwargs):
            return self if self == path else original_resolve(self, *args, **kwargs)
        monkeypatch.setattr(type(path), 'resolve', resolve)
    monkeypatch.setattr(node, 'inspect_checkout', REAL_INSPECT_CHECKOUT)
    result = node.release(LEASE, cfg)
    assert result['released']
    assert result.get('cleanup_skipped') or result.get('workdir_bytes') == 0
    assert node.load(LEASE) is None
    assert path.is_symlink()


def test_reap_stops_slice_and_skips_workdir_resolving_outside_root(context, tmp_path, monkeypatch):
    cfg, args, calls = context
    node.grant(args, cfg)
    path = node.Path(cfg['workdir_root']) / LEASE
    (path / 'OWNER.md').unlink()
    path.rmdir()
    outside = tmp_path / 'outside'
    outside.mkdir()
    path.symlink_to(outside, target_is_directory=True)
    monkeypatch.setattr(node.time, 'time', lambda: 2001)
    calls.clear()
    result = node.reap(cfg)
    assert result['failed'] == []
    assert result['released'][0]['released']
    assert 'workdir realpath' in result['released'][0]['cleanup_skipped']
    assert node.load(LEASE) is None
    assert calls == [('/usr/bin/systemctl', 'stop', node.unit(LEASE))]
    assert outside.exists()


@pytest.mark.parametrize('bad_root', ['missing', 'symlink', 'absent_key', 'invalid_type'])
def test_bad_root_cannot_prevent_release(context, tmp_path, bad_root):
    cfg, args, calls = context
    node.grant(args, cfg)
    if bad_root == 'missing':
        cfg['workdir_root'] = str(tmp_path / 'missing')
    elif bad_root == 'symlink':
        link = tmp_path / 'link'
        link.symlink_to(cfg['workdir_root'], target_is_directory=True)
        cfg['workdir_root'] = str(link)
    elif bad_root == 'absent_key':
        del cfg['workdir_root']
    else:
        cfg['workdir_root'] = None
    with pytest.raises(node.Refused):
        node.grant(args, cfg)
    calls.clear()
    result = node.release(LEASE, cfg)
    assert result['released'] and result['cleanup_skipped']
    assert node.load(LEASE) is None
    assert calls == [('/usr/bin/systemctl', 'stop', node.unit(LEASE))]


def test_bad_root_cannot_prevent_reap(context, tmp_path, monkeypatch):
    cfg, args, calls = context
    node.grant(args, cfg)
    cfg['workdir_root'] = str(tmp_path / 'missing')
    monkeypatch.setattr(node.time, 'time', lambda: 2001)
    calls.clear()
    result = node.reap(cfg)
    assert result['failed'] == [] and result['released'][0]['cleanup_skipped']
    assert node.load(LEASE) is None
    assert calls == [('/usr/bin/systemctl', 'stop', node.unit(LEASE))]


def test_failed_slice_stop_keeps_record_even_when_root_is_invalid(context, tmp_path, monkeypatch):
    cfg, args, calls = context
    node.grant(args, cfg)
    cfg['workdir_root'] = str(tmp_path / 'missing')
    def fail(*args, **kwargs):
        raise OSError('systemctl failed')
    monkeypatch.setattr(node, 'run', fail)
    with pytest.raises(OSError, match='systemctl failed'):
        node.release(LEASE, cfg)
    assert node.load(LEASE) is not None


def test_cleanup_failure_does_not_reverse_confirmed_release(context, monkeypatch):
    cfg, args, calls = context
    node.grant(args, cfg)
    def fail(*args, **kwargs):
        raise OSError('du failed')
    monkeypatch.setattr(node, 'inspect_checkout', fail)
    result = node.release(LEASE, cfg)
    assert result['released'] and 'du failed' in result['cleanup_skipped']
    assert node.load(LEASE) is None
    assert calls[-1] == ('/usr/bin/systemctl', 'stop', node.unit(LEASE))


def test_release_deletes_only_checkout_keeps_evidence_and_reports_allocated_hardlinks(context, monkeypatch, tmp_path):
    import os
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    repo = path / 'repo'
    repo.mkdir()
    unique = repo / 'unique'
    unique.write_bytes(b'a' * 32768)
    expected = unique.stat().st_blocks * 512 + repo.stat().st_blocks * 512
    os.link(unique, repo / 'same-inode')
    external = tmp_path / 'outside-hardlink'
    external.write_bytes(b'b' * 32768)
    os.link(external, repo / 'shared-outside')
    (path / 'sync.log').write_text('keep sync')
    (path / 'results.xml').write_text('keep evidence')
    (path / 'repo-main').mkdir()
    (path / 'repo-main' / 'data').write_text('manual checkout stays')
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'done'
    assert result['checkout_bytes_freed'] == expected
    assert result['checkout_logical_bytes'] > 65536
    assert not repo.exists()
    assert (path / 'OWNER.md').is_file() and (path / 'sync.log').read_text() == 'keep sync'
    assert (path / 'results.xml').read_text() == 'keep evidence'
    assert (path / 'repo-main' / 'data').read_text() == 'manual checkout stays'
    assert 'repo-main' in result['checkout_retained_entries']
    assert external.read_bytes() == b'b' * 32768 and external.stat().st_nlink == 1
    assert node.release(LEASE, cfg)['checkout_bytes_freed'] == expected
    with pytest.raises(node.Refused, match='lease id fenced by an earlier release'):
        node.grant(args, cfg)


def test_checkout_grace_survives_reap_and_preserves_a_replacement(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_text('old')
    cfg['checkout_cleanup_grace_hours'] = 2
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'pending'
    assert result['checkout_cleanup_after_epoch'] == 8200
    assert node.reap(cfg)['cleanups'][0]['checkout_cleanup_state'] == 'pending'
    (path / 'repo').rename(path / 'repo-old')
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_text('new checkout')
    monkeypatch.setattr(node.time, 'time', lambda: 8201)
    result = node.reap(cfg)['cleanups'][0]
    assert result['checkout_cleanup_state'] == 'skipped'
    assert (path / 'repo' / 'payload').read_text() == 'new checkout'
    assert (path / 'repo-old' / 'payload').read_text() == 'old'


def test_due_checkout_cleanup_records_receipt_once_and_retains_marker(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_bytes(b'data' * 1024)
    cfg['checkout_cleanup_grace_hours'] = 0.5
    node.release(LEASE, cfg)
    monkeypatch.setattr(node.time, 'time', lambda: 2801)
    result = node.reap(cfg)['cleanups'][0]
    assert result['checkout_cleanup_state'] == 'done' and result['checkout_bytes_freed'] > 0
    assert not (path / 'repo').exists() and (path / 'OWNER.md').is_file()
    assert node.reap(cfg)['cleanups'] == []
    assert node.release(LEASE, cfg)['checkout_bytes_freed'] == result['checkout_bytes_freed']


def test_cleanup_skips_process_cwd_then_retries_without_new_lease(context, monkeypatch, tmp_path):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_text('busy')
    proc = tmp_path / 'proc'
    proc.mkdir()
    (proc / '42').mkdir()
    (proc / '42' / 'cwd').symlink_to(path / 'repo', target_is_directory=True)
    monkeypatch.setattr(node, 'PROC', proc)
    monkeypatch.setattr(node, 'checkout_busy_processes', REAL_BUSY_PROCESSES)
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'pending' and result['checkout_busy_pids'] == [42]
    assert (path / 'repo' / 'payload').exists()
    (proc / '42' / 'cwd').unlink()
    monkeypatch.setattr(node.time, 'time', lambda: 1061)
    assert node.reap(cfg)['cleanups'][0]['checkout_cleanup_state'] == 'done'


@pytest.mark.parametrize('link_root', [True, False])
def test_checkout_symlinks_never_escape_lease(context, monkeypatch, tmp_path, link_root):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'evidence').write_text('untouched')
    if link_root:
        (path / 'repo').symlink_to(outside, target_is_directory=True)
    else:
        (path / 'repo').mkdir()
        (path / 'repo' / 'escape').symlink_to(outside, target_is_directory=True)
        (path / 'repo' / 'loop').symlink_to(path / 'repo')
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == ('skipped' if link_root else 'done')
    assert (outside / 'evidence').read_text() == 'untouched'
    assert (path / 'OWNER.md').exists()


def test_active_or_replaced_workdir_cannot_be_cleaned(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    (path / 'repo').mkdir()
    cfg['checkout_cleanup_grace_hours'] = 1
    node.release(LEASE, cfg)
    monkeypatch.setattr(node.time, 'time', lambda: 4601)
    node.save(LEASE, row)
    with pytest.raises(node.Refused, match='released lease'):
        node.cleanup_checkout(LEASE, cfg)
    node.record_path(LEASE).unlink()
    path.rename(path.with_name('retained-original'))
    path.mkdir()
    (path / 'repo').mkdir()
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped'
    assert (path / 'repo').exists()


def test_partial_cleanup_retries_only_staged_inode_and_keeps_new_checkout(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    repo = path / 'repo'
    (repo / 'readonly').mkdir(parents=True)
    (repo / 'readonly' / 'payload').write_bytes(b'x' * 16384)
    (repo / 'readonly').chmod(0o500)
    result = node.release(LEASE, cfg)
    staged = path / ('.cm-checkout-' + LEASE + '-0')
    assert result['checkout_cleanup_state'] == 'pending' and staged.is_dir()
    (staged / 'readonly').chmod(0o700)
    repo.mkdir()
    (repo / 'fresh').write_text('new checkout must stay')
    monkeypatch.setattr(node.time, 'time', lambda: 1061)
    result = node.reap(cfg)['cleanups'][0]
    assert result['checkout_cleanup_state'] == 'done'
    assert result['checkout_bytes_freed'] > 0 and result['checkout_accounting_complete']
    assert 'cleanup_skipped' not in result
    assert not staged.exists() and (repo / 'fresh').read_text() == 'new checkout must stay'


@pytest.mark.parametrize('hours', [-1, True, '2', float('inf'), float('nan'), 1e308])
def test_invalid_cleanup_grace_never_prevents_slice_release(context, monkeypatch, hours):
    cfg, args, calls = context
    node.grant(args, cfg)
    cfg['checkout_cleanup_grace_hours'] = hours
    result = node.release(LEASE, cfg)
    assert result['released'] and result['checkout_cleanup_state'] == 'skipped'
    assert 'checkout_cleanup_grace_hours' in result['cleanup_skipped']
    assert node.load(LEASE) is None


def test_existing_unrelated_staged_directory_is_never_overwritten(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / 'repo').mkdir()
    (path / 'repo' / 'source').write_text('original')
    staged = path / ('.cm-checkout-' + LEASE + '-0')
    staged.mkdir()
    (staged / 'foreign').write_text('keep')
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped'
    assert (staged / 'foreign').read_text() == 'keep'
    assert (path / 'repo' / 'source').read_text() == 'original'


def test_release_cleans_nested_exports_and_cache_keeps_evidence_and_shared_uv_cache(context, monkeypatch, tmp_path):
    import os
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    roots = [path / 'repo', path / '.cache', path / 'tv5390' / 'repo', path / 'budget-work' / 'repo']
    for root in roots:
        root.mkdir(parents=True)
    venv = roots[2] / '3799e5976e64' / '.venv'
    venv.mkdir(parents=True)
    uv_cache = tmp_path / 'shared-uv-wheel'
    uv_cache.write_bytes(b'u' * 32768)
    os.link(uv_cache, venv / 'wheel')
    unique = roots[0] / 'unique'
    unique.write_bytes(b'd' * 16384)
    os.link(unique, roots[3] / 'same-inode')
    cache_file = roots[1] / 'selector'
    cache_file.write_bytes(b'c' * 8192)
    expected = unique.stat().st_blocks * 512 + cache_file.stat().st_blocks * 512
    for root in roots:
        for directory, _, _ in os.walk(root):
            expected += node.Path(directory).stat().st_blocks * 512
    (path / 'tv5390' / 'sync.log').write_text('keep child log')
    (path / 'runs').mkdir()
    (path / 'runs' / 'result.json').write_text('keep run')
    for name in ('sync.log', 'results.xml', 'evidence.json', 'export.tar'):
        (path / name).write_text('keep evidence')
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'done'
    assert result['checkout_bytes_freed'] == expected
    receipts = result['checkout_candidates']
    assert {receipt['path'] for receipt in receipts} == {'repo', '.cache', 'tv5390/repo', 'budget-work/repo'}
    assert all(receipt['state'] == 'done' for receipt in receipts)
    assert sum(receipt['bytes_freed'] for receipt in receipts) == expected
    assert result['checkout_logical_bytes'] == sum(c['logical_bytes'] for c in node.load_cleanup(LEASE)['identity']['candidates'])
    assert all(not root.exists() for root in roots)
    assert (path / 'tv5390' / 'sync.log').read_text() == 'keep child log'
    assert (path / 'runs' / 'result.json').read_text() == 'keep run'
    assert (path / 'budget-work').is_dir() and (path / 'OWNER.md').is_file()
    for name in ('sync.log', 'results.xml', 'evidence.json', 'export.tar'):
        assert (path / name).read_text() == 'keep evidence'
    assert uv_cache.read_bytes() == b'u' * 32768 and uv_cache.stat().st_nlink == 1
    assert node.release(LEASE, cfg)['checkout_candidates'] == receipts


@pytest.mark.parametrize('relative', ['tv5390/repo', '.cache'])
def test_cleanup_lists_symlinked_candidates_and_never_touches_their_targets(context, monkeypatch, tmp_path, relative):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'evidence').write_text('untouched')
    candidate = path / relative
    candidate.parent.mkdir(exist_ok=True)
    candidate.symlink_to(outside, target_is_directory=True)
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_text('remove')
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped'
    skipped = next(c for c in result['checkout_candidates'] if c['path'] == relative)
    assert skipped['state'] == 'skipped' and skipped['bytes_freed'] == 0
    assert 'real directory' in skipped['error']
    assert candidate.is_symlink() and (outside / 'evidence').read_text() == 'untouched'
    assert not (path / 'repo').exists()


def test_cleanup_ignores_depth_three_repos_and_symlinked_parents(context, monkeypatch, tmp_path):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    deep = path / 'a' / 'b' / 'repo'
    deep.mkdir(parents=True)
    (deep / 'payload').write_text('keep deep export')
    outside = tmp_path / 'outside'
    (outside / 'repo').mkdir(parents=True)
    (outside / 'repo' / 'payload').write_text('keep outside')
    (path / 'linked-child').symlink_to(outside, target_is_directory=True)
    (path / '.cache').mkdir()
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'done'
    assert [c['path'] for c in result['checkout_candidates']] == ['.cache']
    assert (deep / 'payload').read_text() == 'keep deep export'
    assert (outside / 'repo' / 'payload').read_text() == 'keep outside'


@pytest.mark.parametrize('relative', ['tv5390/repo', '.cache'])
def test_cleanup_refuses_replaced_nested_checkout_or_cache(context, monkeypatch, relative):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    candidate = path / relative
    candidate.mkdir(parents=True)
    (candidate / 'payload').write_text('original')
    cfg['checkout_cleanup_grace_hours'] = 1
    node.release(LEASE, cfg)
    saved = candidate.with_name('saved-original')
    candidate.rename(saved)
    candidate.mkdir()
    (candidate / 'replacement').write_text('keep replacement')
    monkeypatch.setattr(node.time, 'time', lambda: 4601)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped'
    assert 'identity changed' in result['checkout_candidates'][0]['error']
    assert (candidate / 'replacement').read_text() == 'keep replacement'
    assert (saved / 'payload').read_text() == 'original'


@pytest.mark.parametrize('symlink_parent', [False, True])
def test_cleanup_refuses_replaced_candidate_parent_even_with_the_same_repo_inode(context, monkeypatch, symlink_parent):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    child = path / 'export'
    (child / 'repo').mkdir(parents=True)
    (child / 'repo' / 'payload').write_text('keep original')
    cfg['checkout_cleanup_grace_hours'] = 1
    node.release(LEASE, cfg)
    saved = path / 'saved-child'
    child.rename(saved)
    if symlink_parent:
        child.symlink_to(saved, target_is_directory=True)
    else:
        child.mkdir()
        (saved / 'repo').rename(child / 'repo')
    monkeypatch.setattr(node.time, 'time', lambda: 4601)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped'
    assert (child / 'repo' / 'payload').read_text() == 'keep original'
    assert not list(path.glob('.cm-checkout-*'))


def test_partial_multi_candidate_cleanup_preserves_completed_receipts_and_retries_only_staged_inode(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / '.cache').mkdir()
    (path / '.cache' / 'payload').write_bytes(b'c' * 8192)
    repo = path / 'export' / 'repo'
    (repo / 'readonly').mkdir(parents=True)
    (repo / 'readonly' / 'payload').write_bytes(b'x' * 16384)
    (repo / 'readonly').chmod(0o500)
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'pending'
    cache_receipt = dict(next(c for c in result['checkout_candidates'] if c['path'] == '.cache'))
    assert cache_receipt['state'] == 'done' and cache_receipt['bytes_freed'] > 0
    staged = path / ('.cm-checkout-' + LEASE + '-1')
    assert staged.is_dir()
    (staged / 'readonly').chmod(0o700)
    repo.mkdir()
    (repo / 'fresh').write_text('keep replacement')
    monkeypatch.setattr(node.time, 'time', lambda: 1061)
    result = node.reap(cfg)['cleanups'][0]
    assert result['checkout_cleanup_state'] == 'done' and result['checkout_accounting_complete']
    assert result['checkout_candidates'][0] == cache_receipt
    assert sum(c['bytes_freed'] for c in result['checkout_candidates']) == result['checkout_bytes_freed']
    assert not staged.exists() and (repo / 'fresh').read_text() == 'keep replacement'


def test_cleanup_settles_skipped_after_an_operator_removed_the_released_workdir(context, monkeypatch):
    # #122 (d10 4bc60116, 12-17): a pending checkout cleanup whose whole workdir
    # was removed by hand settled nowhere; every retry raised IndexError in
    # du_bytes (no total for an absent root) and the executor saw rc 1 forever.
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / '.cache').mkdir()
    (path / '.cache' / 'payload').write_bytes(b'c' * 8192)
    repo = path / 'export' / 'repo'
    # Deterministic partial: inner/payload unlinks, then rmdir(inner) fails
    # EACCES in the read-only 'locked' (as a Go module cache would), so the
    # repo candidate stays pending with a NONZERO partial count (Swarm 176431b1;
    # the real 4bc60116 .cache: skipped with 799,567,872 freed).
    (repo / 'locked' / 'inner').mkdir(parents=True)
    (repo / 'locked' / 'inner' / 'payload').write_bytes(b'x' * 16384)
    (repo / 'locked').chmod(0o500)
    released = node.release(LEASE, cfg)
    assert released['checkout_cleanup_state'] == 'pending'
    cache_receipt = dict(next(c for c in released['checkout_candidates'] if c['path'] == '.cache'))
    assert cache_receipt['state'] == 'done' and cache_receipt['bytes_freed'] > 0
    partial = next(c for c in released['checkout_candidates'] if c['path'] == 'export/repo')
    assert partial['state'] == 'pending' and partial['bytes_freed'] > 0
    partial_freed = partial['bytes_freed']
    freed_before = released['checkout_bytes_freed']
    assert freed_before == cache_receipt['bytes_freed'] + partial_freed
    logical_before = released['checkout_logical_bytes']
    staged = path / ('.cm-checkout-' + LEASE + '-1')
    (staged / 'locked').chmod(0o700)
    node.shutil.rmtree(path)  # the operator's manual purge, outside cm-lease
    monkeypatch.setattr(node.time, 'time', lambda: 1061)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped' and result['workdir_bytes'] == 0
    # No credit for the manual deletion: only bytes cm-lease itself freed count,
    # including the skipped candidate's earlier partial count.
    assert result['checkout_bytes_freed'] == freed_before
    assert result['checkout_logical_bytes'] == logical_before
    assert result['checkout_candidates'][0] == cache_receipt
    repo_receipt = next(c for c in result['checkout_candidates'] if c['path'] == 'export/repo')
    assert repo_receipt['state'] == 'skipped' and repo_receipt.get('error')
    assert repo_receipt['bytes_freed'] == partial_freed
    # Durable: the saved receipt settled, and a replay (the executor's next
    # claim) returns the same settled result instead of failing again.
    assert node.load_cleanup(LEASE)['result']['checkout_cleanup_state'] == 'skipped'
    assert node.cleanup_checkout(LEASE, cfg) == result


def test_cleanup_settles_the_d10_checkpoint_shape_after_manual_removal(context, monkeypatch):
    # #122, Swarm dd817940: the saved d10 4bc60116 checkpoint. Overall pending,
    # repo done, .cache ALREADY skipped with a nonzero partial count, and
    # accounting incomplete. Then the workdir was removed by hand.
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / '.cache').mkdir()
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_bytes(b'r' * 4096)
    cfg['checkout_cleanup_grace_hours'] = 1
    node.release(LEASE, cfg)
    job = node.load_cleanup(LEASE)
    result = job['result']
    by_path = {c['path']: c for c in result['checkout_candidates']}
    assert set(by_path) == {'repo', '.cache'}
    by_path['repo'].update(state='done', bytes_freed=1_813_082_112)
    by_path['repo'].pop('error', None)
    by_path['.cache'].update(state='skipped', bytes_freed=799_567_872,
                             error="[Errno 13] Permission denied: 'yamlprivateh.go'")
    result.update(checkout_cleanup_state='pending', checkout_bytes_freed=2_612_649_984,
                  checkout_logical_bytes=6_319_931_294, checkout_accounting_complete=False,
                  checkout_cleanup_after_epoch=1000)
    node.save_cleanup(LEASE, job)
    node.shutil.rmtree(path)  # Ops' 14:24:46Z manual purge
    monkeypatch.setattr(node.time, 'time', lambda: 4601)
    settled = node.cleanup_checkout(LEASE, cfg)
    assert settled['checkout_cleanup_state'] == 'skipped' and settled['workdir_bytes'] == 0
    assert settled['checkout_bytes_freed'] == 2_612_649_984
    assert settled['checkout_logical_bytes'] == 6_319_931_294
    assert settled['checkout_accounting_complete'] is False
    receipts = {c['path']: c for c in settled['checkout_candidates']}
    assert receipts['repo']['state'] == 'done' and receipts['repo']['bytes_freed'] == 1_813_082_112
    assert receipts['.cache']['state'] == 'skipped' and receipts['.cache']['bytes_freed'] == 799_567_872
    assert node.cleanup_checkout(LEASE, cfg) == settled  # terminal; replay is identical


@pytest.mark.parametrize('stdout,returncode', [('', 0), ('', 1)])
def test_du_bytes_refuses_a_missing_total(monkeypatch, tmp_path, stdout, returncode):
    # #122 scope: du_bytes never returns 0 for no total (owner cap ~:1595 too);
    # it raises a controlled error that only released cleanup may interpret.
    if returncode:
        monkeypatch.setattr(node, 'run', _du_failure(
            1, stdout, "du: cannot access '/w': No such file or directory\n"))
    else:
        monkeypatch.setattr(node, 'run', lambda *a, **k: stdout)
    with pytest.raises(ValueError, match='no total'):
        node.du_bytes('cmlease', tmp_path)


def _released_pending_cleanup(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / '.cache').mkdir()
    (path / '.cache' / 'payload').write_bytes(b'c' * 8192)
    repo = path / 'export' / 'repo'
    (repo / 'readonly').mkdir(parents=True)
    (repo / 'readonly' / 'payload').write_bytes(b'x' * 16384)
    (repo / 'readonly').chmod(0o500)
    released = node.release(LEASE, cfg)
    assert released['checkout_cleanup_state'] == 'pending'
    (path / ('.cm-checkout-' + LEASE + '-1') / 'readonly').chmod(0o700)
    monkeypatch.setattr(node.time, 'time', lambda: 1061)
    return cfg, path, released


def test_cleanup_settles_skipped_when_the_root_vanishes_during_du(context, monkeypatch):
    # The root exists at the candidate pass and is removed while du runs.
    cfg, path, released = _released_pending_cleanup(context, monkeypatch)
    real = node.du_bytes
    def vanishing(user, target):
        node.shutil.rmtree(target)
        return real(user, target)
    monkeypatch.setattr(node, 'du_bytes', vanishing)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['workdir_bytes'] == 0 and 'no total' not in (result.get('cleanup_skipped') or '')
    assert node.load_cleanup(LEASE)['result']['workdir_bytes'] == 0


def test_cleanup_keeps_malformed_du_output_on_an_existing_root_on_the_error_path(context, monkeypatch):
    cfg, path, released = _released_pending_cleanup(context, monkeypatch)
    def malformed(user, target):
        raise ValueError('du printed no total for %s' % target)
    monkeypatch.setattr(node, 'du_bytes', malformed)
    result = node.cleanup_checkout(LEASE, cfg)
    assert path.is_dir()
    assert result['checkout_cleanup_state'] == 'skipped' and 'no total' in result['cleanup_skipped']
    assert result['workdir_bytes'] != 0


def test_cleanup_keeps_a_non_enoent_stat_error_on_the_error_path(context, monkeypatch):
    cfg, path, released = _released_pending_cleanup(context, monkeypatch)
    node.shutil.rmtree(path)
    monkeypatch.setattr(node, 'du_bytes', lambda user, target: (_ for _ in ()).throw(ValueError('du printed no total')))
    real_lstat = node.os.lstat
    def denied(target, *a, **k):
        if node.Path(target) == path:
            raise PermissionError(13, 'Permission denied', str(target))
        return real_lstat(target, *a, **k)
    monkeypatch.setattr(node.os, 'lstat', denied)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'skipped' and 'Permission denied' in result['cleanup_skipped']
    assert result.get('workdir_bytes') != 0


@pytest.mark.parametrize('busy_stage', [False, True])
def test_cleanup_defers_only_busy_candidate_and_checks_its_staging_path(context, monkeypatch, busy_stage):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / '.cache').mkdir()
    (path / 'export' / 'repo').mkdir(parents=True)
    staged = path / ('.cm-checkout-' + LEASE + '-0')
    checked = []
    def busy(candidate):
        checked.append(candidate)
        return [42] if candidate == (staged if busy_stage else path / '.cache') else []
    monkeypatch.setattr(node, 'checkout_busy_processes', busy)
    result = node.release(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'pending' and result['checkout_busy_pids'] == [42]
    assert (path / '.cache').is_dir() and not (path / 'export' / 'repo').exists()
    assert path / '.cache' in checked and staged in checked
    monkeypatch.setattr(node, 'checkout_busy_processes', lambda _: [])
    monkeypatch.setattr(node.time, 'time', lambda: 1061)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'done' and not (path / '.cache').exists()


def test_cleanup_resumes_legacy_top_level_receipt_without_discovering_new_candidates(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    path = node.Path(node.grant(args, cfg)['workdir'])
    (path / 'repo').mkdir()
    (path / 'repo' / 'payload').write_text('old')
    cfg['checkout_cleanup_grace_hours'] = 1
    node.release(LEASE, cfg)
    job = node.load_cleanup(LEASE)
    identity = job['identity']
    job['identity'] = {key: identity[key] for key in ('workdir', 'logical_bytes', 'retained_entries')}
    job['identity']['checkout'] = identity['candidates'][0]['checkout']
    job['result'].pop('checkout_candidates')
    node.save_cleanup(LEASE, job)
    staged = path / ('.cm-checkout-' + LEASE)
    (path / 'repo').rename(staged)
    (path / 'repo').mkdir()
    (path / 'repo' / 'fresh').write_text('keep fresh')
    (path / '.cache').mkdir()
    monkeypatch.setattr(node.time, 'time', lambda: 4601)
    result = node.cleanup_checkout(LEASE, cfg)
    assert result['checkout_cleanup_state'] == 'done' and not staged.exists()
    assert (path / 'repo' / 'fresh').read_text() == 'keep fresh' and (path / '.cache').exists()


def test_status_works_with_bad_workdir_root(context, tmp_path, monkeypatch, capsys):
    cfg, args, calls = context
    node.grant(args, cfg)
    cfg['workdir_root'] = str(tmp_path / 'missing')
    cfg['drain_ignore_datadirs'] = 'invalid'
    cfg['owner_dir_cap_gb'] = 'invalid'
    cfg['min_free_gb'] = False
    state = node.STATE
    cgroup = tmp_path / 'cgroup' / 'lease'
    cgroup.mkdir(parents=True)
    (cgroup / 'cpu.stat').write_text('usage_usec 123\n')
    (cgroup / 'memory.current').write_text('4')
    (cgroup / 'memory.peak').write_text('5')

    class RootOwnedConfig:
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o600)
        def is_file(self): return True
        def is_symlink(self): return False
        def read_text(self): return json.dumps(cfg)

    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name

    real_path = node.Path
    monkeypatch.setattr(node, 'CONFIG', RootOwnedConfig())
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'Path', lambda value: tmp_path / 'cgroup' if value == '/sys/fs/cgroup' else real_path(value))
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: calls.append(args) or '/lease')
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'status', '--lease-id', LEASE])
    node.main()
    result = json.loads(capsys.readouterr().out)
    assert result['lease_id'] == LEASE and result['cpu_usage_usec'] == 123
    assert node.unit(LEASE) in calls[-1]


def test_invalid_drain_config_does_not_prevent_release_or_reap(context, monkeypatch):
    cfg, args, _ = context
    node.grant(args, cfg)
    cfg['drain_ignore_datadirs'] = 'invalid'
    class RootOwnedConfig:
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o600)
        def is_file(self): return True
        def is_symlink(self): return False
        def read_text(self): return json.dumps(cfg)
    monkeypatch.setattr(node, 'CONFIG', RootOwnedConfig())
    assert node.release(LEASE, node.config())['released']
    node.save(LEASE, {'lease_id': LEASE, 'workdir': str(node.Path(cfg['workdir_root']) / LEASE),
                      'user': cfg['user'], 'owner': args.owner, 'expires': 2000})
    monkeypatch.setattr(node.time, 'time', lambda: 2001)
    result = node.reap(node.config())
    assert not result['failed'] and result['released'][0]['released']


def test_drain_check_reports_node_capacity(context, tmp_path, monkeypatch, capsys):
    cfg, _, _ = context
    state = node.STATE
    proc = tmp_path / 'empty-proc'
    proc.mkdir()
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    real_path = node.Path
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node, 'Path', lambda value: proc if value == '/proc' else real_path(value))
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'drain-check'])
    node.main()
    result = json.loads(capsys.readouterr().out)
    assert result == {'drained': True, 'matching_pids': [], 'ignored_pids': [], 'max_slots': cfg['max_slots'], 'max_duration_seconds': cfg['max_duration_seconds']}


@pytest.mark.parametrize('bad', ['bad', None, [123], ['relative/path'], ['/ok', None], ['/bad\0path']])
def test_config_refuses_invalid_drain_ignore_datadirs(context, monkeypatch, bad):
    cfg, _, _ = context
    cfg['drain_ignore_datadirs'] = bad
    class RootOwnedConfig:
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o600)
        def is_file(self): return True
        def is_symlink(self): return False
        def read_text(self): return json.dumps(cfg)
    monkeypatch.setattr(node, 'CONFIG', RootOwnedConfig())
    loaded = node.config()
    with pytest.raises(node.Refused, match='drain_ignore_datadirs'):
        node.drain_ignore_datadirs(loaded)


def test_drain_check_ignores_only_configured_database_processes(context, tmp_path, monkeypatch, capsys):
    cfg, _, _ = context
    state = node.STATE
    proc_root = tmp_path / 'proc'
    proc_root.mkdir()
    datadir = '/home/lucas/ep-lanes/pgtest/data'
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    def process(pid, argv, cwd, exe, parent=1):
        path = proc_root / str(pid)
        path.mkdir()
        (path / 'cmdline').write_bytes(b'\0'.join(x.encode() for x in argv) + b'\0')
        (path / 'stat').write_text(f'{pid} (process name) S {parent} 0')
        (path / 'cwd').symlink_to(cwd)
        (path / 'exe').symlink_to(exe)
    process(101, ['/usr/lib/postgresql/16/bin/postgres', '-D', datadir], '/tmp', '/usr/lib/postgresql/16/bin/postgres')
    process(102, ['postgres: writer'], datadir + '/pg_wal', '/usr/lib/postgresql/16/bin/postgres', parent=101)
    process(103, ['bash', '/home/lucas/ep-lanes/driver.sh'], '/home/lucas/ep-lanes/pgtest/other', '/usr/bin/bash')
    process(104, ['bash', '/home/lucas/ep-lanes/job.sh'], '/home/lucas/ep-lanes/pgtest/other', '/usr/bin/bash')
    process(105, ['postgres', '-D', datadir + '-other'], '/home/lucas/ep-lanes/pgtest/other', '/usr/lib/postgresql/16/bin/postgres')
    process(106, ['postgres: backend'], datadir, '/usr/lib/postgresql/16/bin/postgres')
    process(107, ['postgres: other'], datadir + '/pg_wal', '/usr/lib/postgresql/16/bin/postgres')
    process(108, ['bash', '-D', datadir], '/home/lucas/ep-lanes/pgtest/other', '/usr/bin/bash')
    process(109, ['bash', '/home/lucas/ep-lanes/job.sh'], datadir, '/usr/bin/bash')
    real_path = node.Path
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node, 'Path', lambda value: proc_root if value == '/proc' else real_path(value))
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'drain-check'])
    node.main()
    baseline = json.loads(capsys.readouterr().out)
    assert set(baseline['matching_pids']) == {101, 102, 103, 104, 105, 106, 107, 108, 109}
    assert baseline['ignored_pids'] == [] and not baseline['drained']
    cfg['drain_ignore_datadirs'] = []
    node.main()
    assert json.loads(capsys.readouterr().out) == baseline
    cfg['drain_ignore_datadirs'] = [datadir]
    node.main()
    result = json.loads(capsys.readouterr().out)
    assert {row['pid']: row['datadir'] for row in result['ignored_pids']} == {101: datadir, 102: datadir, 106: datadir}
    assert set(result['matching_pids']) == {103, 104, 105, 107, 108, 109}
    assert not result['drained']
    for pid in (103, 104, 105, 107, 108, 109):
        for entry in (proc_root / str(pid)).iterdir():
            entry.unlink()
        (proc_root / str(pid)).rmdir()
    node.main()
    drained = json.loads(capsys.readouterr().out)
    assert drained['drained'] and {row['pid'] for row in drained['ignored_pids']} == {101, 102, 106}


def test_captured_run_records_command_output_rc_and_junit(tmp_path):
    import sys
    (tmp_path / 'result.xml').write_text('<testsuite/>')
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), 'result.xml', '20261127T040000.000000Z-01234567', LEASE,
                             'host', '',
                             sys.executable, '-c', 'import sys; print("out"); print("err", file=sys.stderr); sys.exit(7)'],
                            capture_output=True, text=True)
    assert result.returncode == 7
    run_dir = next((tmp_path / 'runs').iterdir())
    assert 'out' in result.stdout and 'err' in result.stdout
    assert 'out' in (run_dir / 'stdout.log').read_text() and 'err' in (run_dir / 'stdout.log').read_text()
    assert (run_dir / 'rc').read_text().strip() == '7'
    assert (run_dir / 'junit').read_text() == '<testsuite/>'
    assert 'sys.exit(7)' in (run_dir / 'cmd').read_text()


@pytest.mark.parametrize('delegated', ['', f'/sys/fs/cgroup/cmlease.slice/cmlease-{"a" * 32}.slice/cmlease-job-{"b" * 32}.scope'])
def test_captured_run_records_the_delegated_scope(tmp_path, monkeypatch, delegated):
    import os
    import sys
    name = '20261209T131700.000000Z-01234567'
    env = {k: v for k, v in os.environ.items() if k != 'CM_LEASE_CGROUP'}
    if delegated:
        env['CM_LEASE_CGROUP'] = delegated
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '', name, LEASE,
                             'host', '', sys.executable, '-c', 'print("done")'],
                            check=False, capture_output=True, text=True, env=env)
    assert result.returncode == 0, result.stderr
    receipt = tmp_path / 'runs' / name / 'delegate'
    assert receipt.exists() is bool(delegated)
    if delegated:
        assert receipt.read_text() == delegated + '\n' and receipt.stat().st_mode & 0o777 == 0o600
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: subprocess.run(args[4:], check=True, text=True,
                                                               capture_output=True).stdout.strip())
    detail = node.last_run_detail(tmp_path, 'anyone', LEASE)['last_run']
    assert detail.get('delegate_cgroup', '') == delegated


@pytest.mark.parametrize('network,reason', [('host', ''), ('none', ''), ('host', 'approved exception')])
def test_captured_run_records_network_and_last_run_detail(tmp_path, monkeypatch, network, reason):
    import sys
    name = '20261209T040000.000000Z-01234567'
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '', name, LEASE,
                             network, reason, sys.executable, '-c', 'print("done")'],
                            check=False, capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    network_file = tmp_path / 'runs' / name / 'network'
    assert network_file.read_text() == network + '\n' + (reason + '\n' if reason else '')
    assert network_file.stat().st_mode & 0o777 == 0o600
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: subprocess.run(args[4:], check=True, text=True,
                                                               capture_output=True).stdout.strip())
    detail = node.last_run_detail(tmp_path, 'anyone', LEASE)['last_run']
    assert detail['rc'] == 0 and detail['tail'] == 'done\n'
    assert detail['network'] == network
    assert detail.get('network_reason', '') == reason
    network_file.unlink()
    legacy = node.last_run_detail(tmp_path, 'anyone', LEASE)['last_run']
    assert legacy['rc'] == 0 and legacy['tail'] == 'done\n'
    assert 'network' not in legacy


def test_iteration_directory_reused_and_single_active_lease(context, tmp_path, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    owners = tmp_path / 'owners'
    owners.mkdir()
    monkeypatch.setattr(node, 'OWNERS_ROOT', owners)
    args.iteration, args.owner_slug = True, 'lease-svc'
    first = node.grant(args, cfg)
    workdir = node.Path(first['workdir'])
    (workdir / 'repo').mkdir()
    second = SimpleNamespace(**vars(args))
    second.lease_id = '00000000-0000-4000-8000-000000000001'
    with pytest.raises(node.Refused, match='already has an active lease'):
        node.grant(second, cfg)
    result = node.release(LEASE, cfg)
    assert result['released'] and workdir.exists() and (workdir / 'repo').is_dir()
    again = node.grant(second, cfg)
    assert again['workdir'] == str(workdir)
    assert second.lease_id in (workdir / node.ITERATION_MARKER).read_text()
    assert not (workdir / 'OWNER.md').exists()


def _iteration_grant(context, tmp_path, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    owners = tmp_path / 'owners'
    owners.mkdir()
    monkeypatch.setattr(node, 'OWNERS_ROOT', owners)
    args.iteration, args.owner_slug = True, 'lease-svc'
    return cfg, args, owners / 'lease-svc'


def _record_release(workdir, owner, ident='00000000-0000-4000-8000-0000000000aa', created=1, **extra):
    node.CLEANUP_STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    row = {'iteration': True, 'workdir': str(workdir), 'owner': owner, 'created': created, **extra}
    (node.CLEANUP_STATE / (ident + '.json')).write_text(json.dumps({'row': row, 'result': {'released': True}}))


def test_iteration_human_owner_md_accepted_for_the_recorded_owner(context, tmp_path, monkeypatch):
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    label = 'session: Some-Agent\npurpose: iteration scratch\nkeep: repo\ndelete-after: review\n'
    (workdir / 'OWNER.md').write_text(label)
    _record_release(workdir, args.owner)
    node.grant(args, cfg)
    assert (workdir / 'OWNER.md').read_text() == label
    assert (workdir / node.ITERATION_MARKER).read_text().startswith('owner: %s\n' % args.owner)


@pytest.mark.parametrize('label', ['session: Some-Agent\nkeep: repo\n', 'owner: owner-A\nkeep: repo\n'])
def test_iteration_ambiguous_owner_md_refuses_without_a_release_record(context, tmp_path, monkeypatch, label):
    # Review F1: an overwritten legacy marker must not let a different owner
    # claim the retained workspace on a slug collision.
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    (workdir / 'repo').mkdir()
    (workdir / 'OWNER.md').write_text(label)
    with pytest.raises(node.Refused, match='is ambiguous'):
        node.grant(args, cfg)
    assert not (workdir / node.ITERATION_MARKER).exists()
    assert node.load(args.lease_id) is None


@pytest.mark.parametrize('created', [(5, 2), (1000, 1000), (2, 5)])
def test_iteration_conflicting_release_history_never_trusts_a_human_label(context, tmp_path, monkeypatch, created):
    # Review R3-1: receipt order is not inferred from grant times or names, so
    # any other owner in the history refuses the ambiguous legacy case.
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    (workdir / 'OWNER.md').write_text('session: Some-Agent\nkeep: repo\n')
    _record_release(workdir, 'owner-A', ident='00000000-0000-4000-8000-0000000000ff', created=created[0])
    _record_release(workdir, args.owner, ident='00000000-0000-4000-8000-000000000001', created=created[1])
    with pytest.raises(node.Refused, match='is ambiguous'):
        node.grant(args, cfg)
    assert not (workdir / node.ITERATION_MARKER).exists()


def test_iteration_present_marker_is_authoritative_over_stale_receipts(context, tmp_path, monkeypatch):
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    (workdir / node.ITERATION_MARKER).write_text('owner: %s\n' % args.owner)
    _record_release(workdir, 'owner-A', created=5)
    node.grant(args, cfg)
    assert args.lease_id in (workdir / node.ITERATION_MARKER).read_text()


@pytest.mark.parametrize('bad', ['[]', 'null', '"x"', '7', '{"row": [1]}', '{"row": {"iteration": true}}', '{not json',
                                 '{"row": {"iteration": true, "workdir": 5}}', '{"row": {"iteration": "yes"}}'])
def test_iteration_malformed_receipts_withhold_trust_but_never_crash(context, tmp_path, monkeypatch, bad):
    # Review R3-2: unrelated malformed history must not raise; it only makes
    # the ambiguous legacy case refuse.
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    (workdir / 'OWNER.md').write_text('session: Some-Agent\nkeep: repo\n')
    _record_release(workdir, args.owner)
    (node.CLEANUP_STATE / '00000000-0000-4000-8000-0000000000ee.json').write_text(bad)
    with pytest.raises(node.Refused, match='is ambiguous'):
        node.grant(args, cfg)


@pytest.mark.parametrize('owner', [None, '', 7])
def test_iteration_matching_row_without_a_usable_owner_withholds_trust(context, tmp_path, monkeypatch, owner):
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    (workdir / 'OWNER.md').write_text('session: Some-Agent\nkeep: repo\n')
    _record_release(workdir, args.owner)
    _record_release(workdir, owner, ident='00000000-0000-4000-8000-0000000000ec')
    with pytest.raises(node.Refused, match='is ambiguous'):
        node.grant(args, cfg)


def test_iteration_release_completes_despite_malformed_receipts_and_no_marker(context, tmp_path, monkeypatch):
    # An old node granted without the new marker; the agent then relabelled
    # OWNER.md. Release trusts the active reservation and never scans history.
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    node.grant(args, cfg)
    (workdir / node.ITERATION_MARKER).unlink()
    (workdir / 'OWNER.md').write_text('my own label\n')
    node.CLEANUP_STATE.mkdir(mode=0o700, parents=True, exist_ok=True)
    (node.CLEANUP_STATE / '00000000-0000-4000-8000-0000000000ee.json').write_text('[]')
    _record_release(workdir, 'owner-A', ident='00000000-0000-4000-8000-0000000000ef', created=9)
    result = node.release(LEASE, cfg)
    assert result['released'] and node.load(LEASE) is None
    assert node.load_cleanup(LEASE)['result']['checkout_cleanup_state'] == 'retained_iteration'
    assert (workdir / node.ITERATION_MARKER).read_text().startswith('owner: %s\n' % args.owner)


def test_iteration_grant_release_regrant_keeps_working(context, tmp_path, monkeypatch):
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    node.grant(args, cfg)
    (workdir / 'OWNER.md').write_text('my own label\n')
    assert node.release(LEASE, cfg)['released']
    second = SimpleNamespace(**vars(args))
    second.lease_id = '00000000-0000-4000-8000-000000000001'
    assert node.grant(second, cfg)['workdir'] == str(workdir)
    assert second.lease_id in (workdir / node.ITERATION_MARKER).read_text()


def test_iteration_legacy_node_marker_in_owner_md_still_guards(context, tmp_path, monkeypatch):
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    legacy = 'owner: someone-else\nlast lease: x\nlast used: 1\nkeep: iteration workspace\ndelete-after: owner review\n'
    (workdir / 'OWNER.md').write_text(legacy)
    with pytest.raises(node.Refused, match='belongs to another owner'):
        node.grant(args, cfg)
    assert not (workdir / node.ITERATION_MARKER).exists()
    (workdir / 'OWNER.md').write_text(legacy.replace('someone-else', args.owner))
    node.grant(args, cfg)
    assert (workdir / node.ITERATION_MARKER).read_text().startswith('owner: %s\n' % args.owner)


def test_iteration_marker_wins_over_any_owner_md(context, tmp_path, monkeypatch):
    cfg, args, workdir = _iteration_grant(context, tmp_path, monkeypatch)
    workdir.mkdir()
    (workdir / node.ITERATION_MARKER).write_text('owner: someone-else\n')
    (workdir / 'OWNER.md').write_text('owner: %s\nkeep: iteration workspace\n' % args.owner)
    with pytest.raises(node.Refused, match='belongs to another owner'):
        node.grant(args, cfg)


def test_iteration_cap_refuses_oversized_workdir(context, tmp_path, monkeypatch):
    cfg, args, _ = context
    owners = tmp_path / 'owners'
    owners.mkdir()
    monkeypatch.setattr(node, 'OWNERS_ROOT', owners)
    args.iteration, args.owner_slug = True, 'lease-svc'
    path = owners / args.owner_slug
    path.mkdir()
    cfg['owner_dir_cap_gb'] = 1
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: str(2 * 1024 ** 3) + ' x')
    with pytest.raises(node.Refused, match='owner workdir') as exc:
        node.grant(args, cfg)
    assert str(path) in str(exc.value)
    assert node.load(LEASE) is None


def test_capture_prunes_only_completed_runs_and_reports_last_40_lines(tmp_path, monkeypatch):
    import sys
    runs = tmp_path / 'runs'
    runs.mkdir()
    two_hours_ago = time.time() - 7200
    for i in range(21):
        path = runs / f'20261127T0400{i:02d}.000000Z-00000000'
        path.mkdir()
        (path / 'rc').write_text('0')
        os.utime(path / 'rc', (two_hours_ago + i, two_hours_ago + i))
        (path / 'stdout.log').write_text('old')
    active = runs / '20261127T035959.000000Z-00000000'
    active.mkdir()
    foreign = runs / '20261127-this-is-not-a-run-dir-xxxx'
    foreign.mkdir()
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '',
        '20261127T050000.000000Z-12345678', LEASE, 'host', '', sys.executable, '-c',
        'for i in range(60): print(i)'], capture_output=True, text=True)
    assert result.returncode == 0
    assert active.exists() and foreign.exists()
    assert len([p for p in runs.iterdir() if (p / 'rc').exists()]) == 20
    different = runs / '20261127T060000.000000Z-abcdef12'
    different.mkdir()
    (different / 'lease_id').write_text('another-lease')
    (different / 'rc').write_text('1')
    (different / 'stdout.log').write_text('not this lease')
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: subprocess.run(args[4:], check=True, text=True, capture_output=True).stdout.strip())
    detail = node.last_run_detail(tmp_path, 'anyone', LEASE)['last_run']
    assert detail['rc'] == 0
    lines = detail['tail'].splitlines()
    assert len(lines) == 40 and lines[0] == '20' and lines[-1] == '59'


def test_capture_keeps_a_long_run_that_ended_last_and_anything_ended_within_the_hour(tmp_path):
    """12-09: a 55-min cache build started first and ended last; 20+ shorter runs started after it.
    Ordering by start pruned it ~3 min after its END. Retention is by END time, plus a 1-hour floor."""
    import sys
    runs = tmp_path / 'runs'
    runs.mkdir()
    now = time.time()
    long_run = runs / '20261209T151336.000000Z-4ecc7994'   # started first ...
    long_run.mkdir()
    (long_run / 'rc').write_text('0')
    os.utime(long_run / 'rc', (now - 60, now - 60))         # ... ended a minute ago
    recent = []
    for i in range(25):                                     # started later, ended 10-35 min ago
        path = runs / f'20261209T1520{i:02d}.000000Z-0000000{i % 10}'
        path.mkdir()
        (path / 'rc').write_text('0')
        os.utime(path / 'rc', (now - 600 - 60 * i, now - 600 - 60 * i))
        recent.append(path)
    stale = []
    for i in range(3):                                      # ended hours ago, newest starts of all
        path = runs / f'20261209T1600{i:02d}.000000Z-aaaaaaa{i}'
        path.mkdir()
        (path / 'rc').write_text('0')
        os.utime(path / 'rc', (now - 7200 - i, now - 7200 - i))
        stale.append(path)
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '',
        '20261209T161051.000000Z-fa2a3520', LEASE, 'host', '', sys.executable, '-c', 'print(1)'],
        capture_output=True, text=True)
    assert result.returncode == 0
    assert long_run.exists()                                # ended last: kept
    assert all(p.exists() for p in recent)                  # ended within the hour: kept
    assert not any(p.exists() for p in stale)               # beyond 20 by END and over an hour old


def test_capture_keeps_every_record_of_the_live_lease_and_prunes_only_other_leases(tmp_path):
    """#116 (12-16 #6355): a 165-leg sheet over an hour lost its early leg records to the
    20-newest / 1-hour rule, so the runner's exit network audit failed (missing_legs).
    This lease's records stay while it lives; only other leases' old records are pruned."""
    import sys
    runs = tmp_path / 'runs'
    runs.mkdir()
    now = time.time()
    def record(name, lease, ended_ago):
        path = runs / name
        path.mkdir()
        if lease is not None:
            (path / 'lease_id').write_text(lease + '\n')
        (path / 'rc').write_text('0')
        os.utime(path / 'rc', (now - ended_ago, now - ended_ago))
        return path
    mine = [record(f'20261216T0700{i:02d}.000000Z-1111{i:04x}', LEASE, 7200 - i) for i in range(30)]
    theirs = [record(f'20261215T0700{i:02d}.000000Z-2222{i:04x}', 'an-earlier-lease', 90000 - i) for i in range(5)]
    unowned = record('20261215T060000.000000Z-33330000', None, 90000)
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '',
        '20261216T090000.000000Z-12345678', LEASE, 'none', '', sys.executable, '-c', 'print(1)'],
        capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    assert all(p.exists() for p in mine)                    # 30 > 20 and 2 h old: all kept
    assert not any(p.exists() for p in theirs)              # other lease, old, not in the newest 20
    assert not unowned.exists()                              # no lease_id: treated as another lease's


def test_capture_bounds_the_live_lease_records_at_256(tmp_path):
    import sys
    runs = tmp_path / 'runs'
    runs.mkdir()
    now = time.time()
    paths = []
    for i in range(260):
        path = runs / f'20261216T{i // 60:02d}{i % 60:02d}00.000000Z-{i:08x}'
        path.mkdir()
        (path / 'lease_id').write_text(LEASE + '\n')
        (path / 'rc').write_text('0')
        os.utime(path / 'rc', (now - 10000 + i, now - 10000 + i))
        paths.append(path)
    result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '',
        '20261216T235900.000000Z-12345678', LEASE, 'none', '', sys.executable, '-c', 'print(1)'],
        capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    kept = [p for p in runs.iterdir() if (p / 'rc').is_file()]
    assert len(kept) == 256                                   # 260 old + 1 new, oldest 5 dropped
    assert not any(p.exists() for p in paths[:5]) and all(p.exists() for p in paths[5:])


def test_capture_pruning_failure_never_changes_the_run_exit_status(tmp_path):
    # #116: pruning is best effort; an unremovable (or concurrently removed) record
    # must not turn the job's own rc into a pruning traceback.
    import sys
    runs = tmp_path / 'runs'
    runs.mkdir()
    now = time.time()
    stuck = []
    for i in range(22):
        path = runs / f'20261215T0800{i:02d}.000000Z-4444{i:04x}'
        path.mkdir()
        (path / 'lease_id').write_text('an-earlier-lease\n')
        (path / 'rc').write_text('0')
        (path / 'stdout.log').write_text('x')
        os.utime(path / 'rc', (now - 90000 + i, now - 90000 + i))
        stuck.append(path)
    stuck[0].chmod(0o500)  # its files cannot be unlinked: rmtree raises
    try:
        result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '',
            '20261216T091000.000000Z-12345678', LEASE, 'none', '', sys.executable, '-c',
            'import sys; sys.exit(3)'], capture_output=True, text=True)
    finally:
        stuck[0].chmod(0o700)
    assert result.returncode == 3, result.stderr
    assert 'Traceback' not in result.stderr


def test_capture_skips_unverifiable_records_and_keeps_the_job_rc(tmp_path):
    # #116 review (Swarm-Coord a8e744a4): an undecodable or unreadable lease_id is unverified
    # evidence, not "another lease": such records are never pruned, and the scan cannot turn
    # the job's rc into a traceback. Legacy records (no lease_id file) keep the old rule.
    import sys
    runs = tmp_path / 'runs'
    runs.mkdir()
    now = time.time()
    def record(name, lease_bytes, ended_ago):
        path = runs / name
        path.mkdir()
        if lease_bytes is not None:
            (path / 'lease_id').write_bytes(lease_bytes)
        (path / 'rc').write_text('0')
        os.utime(path / 'rc', (now - ended_ago, now - ended_ago))
        return path
    undecodable = record('20261214T010000.000000Z-aaaa0001', b'\xff\xfe\x00bad', 200000)
    unreadable = record('20261214T010001.000000Z-aaaa0002', b'an-earlier-lease\n', 200001)
    legacy = record('20261214T010002.000000Z-aaaa0003', None, 200002)
    newer = [record(f'20261216T0900{i:02d}.000000Z-bbbb{i:04x}', (LEASE + '\n').encode(), 60 + i) for i in range(25)]
    (unreadable / 'lease_id').chmod(0o000)
    try:
        result = subprocess.run([sys.executable, '-c', node.CAPTURE_RUN, str(tmp_path), '',
            '20261216T091500.000000Z-12345678', LEASE, 'none', '', sys.executable, '-c',
            'import sys; sys.exit(3)'], capture_output=True, text=True)
    finally:
        (unreadable / 'lease_id').chmod(0o600)
    assert result.returncode == 3, result.stderr
    assert 'Traceback' not in result.stderr
    assert undecodable.exists() and unreadable.exists()   # unverified: never pruned
    assert not legacy.exists()                              # no lease_id: old rule, outside the newest 20, >1 h
    assert all(p.exists() for p in newer)


def test_iteration_cap_is_checked_before_run(context, tmp_path, monkeypatch):
    cfg, args, _ = context
    owners = tmp_path / 'owners'
    owners.mkdir()
    monkeypatch.setattr(node, 'OWNERS_ROOT', owners)
    args.iteration, args.owner_slug = True, 'lease-svc'
    monkeypatch.setattr(node, 'prepare_iteration_workdir', lambda path, *args: path.mkdir())
    row = node.grant(args, cfg)
    state = node.STATE
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    def over_cap(*args): raise node.Refused('owner workdir exceeds cap')
    monkeypatch.setattr(node, 'check_owner_dir_cap', over_cap)
    monkeypatch.setattr(node.subprocess, 'Popen', lambda *args, **kwargs: pytest.fail('must not start the job'))
    with pytest.raises(node.Refused, match='exceeds cap'):
        node.main()
    assert node.load(LEASE)['workdir'] == row['workdir']


@pytest.mark.parametrize('network,reason', [('none', ''), ('host', 'approved exception')])
def test_run_records_scope_failure_when_capture_was_killed(context, monkeypatch, network, reason):
    cfg, args, _ = context
    cfg['run_network_default'] = 'none'
    row = node.grant(args, cfg)
    state = node.STATE
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    launched = []
    original_popen = subprocess.Popen
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--network', network,
                                        '--network-reason', reason, '--', '/bin/true'])
    monkeypatch.setattr(node.subprocess, 'Popen', lambda argv: launched.append(argv) or object())
    def killed(process, scope, lock):
        argv = launched[0]
        i = argv.index(node.CAPTURE_RUN)
        workdir, run_name = node.Path(argv[i + 1]), argv[i + 3]
        run_dir = workdir / 'runs' / run_name
        run_dir.mkdir(parents=True)
        (run_dir / 'stdout.log').write_text('oom\n')
        return 247
    monkeypatch.setattr(node, 'wait_for_scope', killed)
    monkeypatch.setattr(node, 'run_scope_state', lambda *args, **kwargs: {'active': False, 'finished': True})
    def run(*argv, **kwargs):
        if argv[0] == '/usr/sbin/runuser':
            with monkeypatch.context() as scoped:
                scoped.setattr(node.subprocess, 'Popen', original_popen)
                return subprocess.run(argv[4:], check=True, text=True, capture_output=True).stdout.strip()
        return ''
    monkeypatch.setattr(node, 'run', run)
    with pytest.raises(SystemExit) as exc:
        node.main()
    assert exc.value.code == 247
    run_dir = next((node.Path(row['workdir']) / 'runs').iterdir())
    assert (run_dir / 'rc').read_text().strip() == '247'
    assert (run_dir / 'cmd').read_text().strip() == '/bin/true'
    assert (run_dir / 'lease_id').read_text().strip() == LEASE
    assert (run_dir / 'stdout.log').read_text() == 'oom\n'
    assert (run_dir / 'network').read_text() == network + '\n' + (reason + '\n' if reason else '')
    assert (run_dir / 'network').stat().st_mode & 0o777 == 0o600
    detail = REAL_LAST_RUN_DETAIL(node.Path(row['workdir']), row['user'], LEASE)['last_run']
    assert detail['network'] == network and detail.get('network_reason', '') == reason


FULL = 8589934592


class _StopAtLaunch(Exception):
    """Raised from the Popen stub: these tests only need the state at launch time."""


def _announce_run(run_control_cli, monkeypatch):
    """#110(d) tests: `cm-lease run` on run_control's real registry and capture I/O
    (root ownership and systemd mocked); run-A from the fixture stays a live sibling."""
    registered = []
    def record(ident, cfg, name, scope, lock):
        REAL_RECORD_RUN_SCOPE(ident, cfg, name, scope, lock)
        registered.append(name)
    monkeypatch.setattr(node, 'record_run_scope', record)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    return registered


def test_run_announces_its_registered_name_before_the_job_starts(run_control_cli, monkeypatch, tmp_path):
    # #110(d): a caller whose ssh is cut must be able to `run-stop --run <name>`
    # without diffing `runs`, so the name is on stderr before the scope starts.
    registered = _announce_run(run_control_cli, monkeypatch)
    err_path = tmp_path / 'stderr'
    seen_at_launch = []
    blocking_at_launch = []
    def launch(argv, **kwargs):
        seen_at_launch.append((err_path.read_text(), dict(node.load(LEASE)['run_scopes'])))
        blocking_at_launch.append(os.get_blocking(node.sys.stderr.fileno()))
        raise _StopAtLaunch
    monkeypatch.setattr(node.subprocess, 'Popen', launch)
    with err_path.open('w') as err:
        with monkeypatch.context() as scoped:
            scoped.setattr(node.sys, 'stderr', err)
            with pytest.raises(_StopAtLaunch):
                node.main()
    assert len(registered) == 1 and node.RUN_NAME_RE.fullmatch(registered[0])
    text, scopes = seen_at_launch[0]
    assert f'CM_LEASE_RUN name={registered[0]}\n' in text
    assert scopes[registered[0]]['launch_pending'] is True  # announced after the reservation exists
    assert blocking_at_launch == [True]  # the job inherits stderr in its original (blocking) mode


@pytest.mark.parametrize('caller', ['cut', 'stalled', 'stale'])
def test_run_that_cannot_announce_never_starts_and_leaves_no_run(run_control_cli, monkeypatch, caller):
    # #110(d) review (Swarm-Coord 32c0e412, fbad54eb): a cut or stalled caller must not
    # leave a launch_pending reservation with no launcher (reconcile would keep it
    # uncertain forever). The run is refused before Popen and its exact entry is removed,
    # under the lock and within RUN_ANNOUNCE_SECONDS; the sibling run-A is untouched.
    # 'stale': select says writable but the pipe is full (another writer took the
    # space); the write must be non-blocking, so this fails fast instead of hanging.
    registered = _announce_run(run_control_cli, monkeypatch)
    cfg = run_control_cli.cfg
    monkeypatch.setattr(node.subprocess, 'Popen', lambda *args, **kwargs: pytest.fail('must not start the job'))
    monkeypatch.setattr(node, 'RUN_ANNOUNCE_SECONDS', 0.2)
    read_end, write_end = os.pipe()
    if caller == 'cut':
        os.close(read_end)  # ssh gone: the write raises EPIPE
        read_end = None
    else:  # ssh alive but not reading: fill the pipe so it never becomes writable
        os.set_blocking(write_end, False)
        try:
            while True:
                os.write(write_end, b'x' * 65536)
        except BlockingIOError:
            pass
        os.set_blocking(write_end, True)
    blocking_at_write = []
    if caller == 'stale':
        real_select, real_write = node.select.select, node.os.write
        def stale_select(r, w, x, timeout=None):
            if w == [write_end]:
                return [], [write_end], []  # readiness that is already stale
            return real_select(r, w, x, timeout)
        def checked_write(fd, data):
            if fd == write_end:
                blocking_at_write.append(os.get_blocking(fd))
                if blocking_at_write[-1]:
                    pytest.fail('announcement write on a blocking descriptor would hang under the lock')
            return real_write(fd, data)
        monkeypatch.setattr(node.select, 'select', stale_select)
        monkeypatch.setattr(node.os, 'write', checked_write)
    err = os.fdopen(write_end, 'w')
    try:
        with monkeypatch.context() as scoped:
            scoped.setattr(node.sys, 'stderr', err)
            started = time.monotonic()
            with pytest.raises(node.Refused, match='cannot announce the run name'):
                node.main()
            assert time.monotonic() - started < 5
        assert os.get_blocking(write_end) is True  # original mode restored before Popen
        if caller == 'stale':
            assert blocking_at_write and not any(blocking_at_write)  # retried, never blocked
    finally:
        try:
            err.close()
        except OSError:
            pass
        if read_end is not None:
            os.close(read_end)
    assert len(registered) == 1  # the reservation really was made ...
    assert set(node.load(LEASE)['run_scopes']) == {'run-A'}  # ... and only it is gone
    runs = node.lease_runs(LEASE, cfg)['runs']
    assert [item['run_name'] for item in runs] == ['run-A']  # `runs` shows no entry for it
    assert runs[0]['active'] is True  # the sibling run was not stopped
    # #110d-g (Swarm-Coord b46b59ec): no run-shaped runs/<name>/ without a `network`
    # record is left for an audit of runs/ to flag; the sibling's directory stays.
    assert not (run_control_cli.path / 'runs' / registered[0]).exists()
    assert (run_control_cli.path / 'runs' / 'run-A').is_dir()


def _refused_announcement(run_control_cli, monkeypatch, after_record=None):
    """#110d-g tests: a real registration whose announcement fails (reader gone);
    returns (registered names, run-not-started audit details)."""
    registered = _announce_run(run_control_cli, monkeypatch)
    original_record = node.record_run_scope
    def record(ident, cfg, name, scope, lock):
        original_record(ident, cfg, name, scope, lock)
        if after_record:
            after_record(run_control_cli.path / 'runs' / name)
    monkeypatch.setattr(node, 'record_run_scope', record)
    monkeypatch.setattr(node.subprocess, 'Popen', lambda *args, **kwargs: pytest.fail('must not start the job'))
    audits, original_audit = [], node.audit
    def audit(action, ident, detail=None, *args, **kwargs):
        if action == 'run-not-started':
            audits.append(detail)
        return original_audit(action, ident, detail, *args, **kwargs)
    monkeypatch.setattr(node, 'audit', audit)
    read_end, write_end = os.pipe()
    os.close(read_end)
    err = os.fdopen(write_end, 'w')
    try:
        with monkeypatch.context() as scoped:
            scoped.setattr(node.sys, 'stderr', err)
            with pytest.raises(node.Refused, match='cannot announce the run name'):
                node.main()
    finally:
        try:
            err.close()
        except OSError:
            pass
    assert set(node.load(LEASE)['run_scopes']) == {'run-A'}  # registry entry gone either way
    return registered, audits


def test_unlaunched_capture_is_removed_and_audited_removed(run_control_cli, monkeypatch):
    registered, audits = _refused_announcement(run_control_cli, monkeypatch)
    assert not (run_control_cli.path / 'runs' / registered[0]).exists()
    assert [a['capture'] for a in audits] == ['removed']


def test_unlaunched_capture_with_holder_files_is_left_untouched(run_control_cli, monkeypatch):
    # #110d-g review (Swarm-Coord 0901ddbf): nothing of the holder's is replaced or
    # deleted, including a pre-existing `not_started`; the audit says retained.
    def holder_writes(run_dir):
        (run_dir / 'holder.txt').write_text('mine\n')
        (run_dir / 'not_started').write_text('holder note\n')
    registered, audits = _refused_announcement(run_control_cli, monkeypatch, holder_writes)
    run_dir = run_control_cli.path / 'runs' / registered[0]
    assert (run_dir / 'holder.txt').read_text() == 'mine\n'
    assert (run_dir / 'not_started').read_text() == 'holder note\n'
    assert (run_dir / 'scope').is_file()  # our record is kept with them
    assert [a['capture'] for a in audits] == ['retained']


@pytest.mark.parametrize('failure,expected', [(FileNotFoundError(2, 'gone'), 'absent'),
                                              (PermissionError(13, 'denied'), 'unverified'),
                                              (None, 'unverified')])
def test_unlaunched_capture_open_failure_is_audited_accurately(run_control_cli, monkeypatch, failure, expected):
    # Only a confirmed missing directory is 'absent'; any other open/verify failure is
    # 'unverified' and leaves the directory as it is.
    def fail_open(*args, **kwargs):
        raise failure if failure is not None else node.Refused('run capture directory was replaced')
    real_open = node.open_run_capture
    # Registration itself uses open_run_capture, so fail it only from then on.
    registered, audits = _refused_announcement(
        run_control_cli, monkeypatch, lambda run_dir: monkeypatch.setattr(node, 'open_run_capture', fail_open))
    monkeypatch.setattr(node, 'open_run_capture', real_open)
    assert [a['capture'] for a in audits] == [expected]
    assert (run_control_cli.path / 'runs' / registered[0]).is_dir()  # not touched


def test_unlaunched_capture_removal_error_is_audited_error(run_control_cli, monkeypatch):
    real_rmdir = node.os.rmdir
    def failing_rmdir(path, *args, **kwargs):
        if kwargs.get('dir_fd') is not None:
            raise OSError(16, 'busy')
        return real_rmdir(path, *args, **kwargs)
    registered, audits = _refused_announcement(
        run_control_cli, monkeypatch, lambda run_dir: monkeypatch.setattr(node.os, 'rmdir', failing_rmdir))
    monkeypatch.setattr(node.os, 'rmdir', real_rmdir)
    assert [a['capture'] for a in audits] == ['error']
    assert (run_control_cli.path / 'runs' / registered[0]).is_dir()


@pytest.mark.parametrize('before,after,kills,scope,stderr', [
    # Phase 2 #3: 6e6d292e on jd hit its own 8 GiB MemoryMax and the leg only showed rc 143.
    ({'oom_kill': 2, 'oom': 2, 'oom_local': 2, 'memory_peak': 10, 'memory_max': FULL},
     {'oom_kill': 3, 'oom': 3, 'oom_local': 3, 'memory_peak': FULL, 'memory_max': FULL},
     1, 'lease', 'hit the lease memory limit (oom_kill=1'),
    # #81 r3: no baseline, and kills from a previous run: no OOM claim on stderr.
    ({}, {'oom_kill': 2, 'oom': 2, 'oom_local': 2, 'memory_peak': FULL, 'memory_max': FULL}, None, None, None),
    # #81 r3: a counter reset to zero proves nothing either.
    ({'oom_kill': 3, 'memory_peak': 10, 'memory_max': FULL}, {'oom_kill': 0, 'memory_peak': FULL, 'memory_max': FULL},
     None, None, None),
])
def test_run_receipt_names_an_oom_in_the_lease_slice(context, monkeypatch, capsys, before, after, kills, scope, stderr):
    # The receipt and stderr say which limit a leg hit, and say nothing without proof of a kill.
    cfg, args, _ = context
    row = node.grant(args, cfg)
    state = node.STATE
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    launched = []
    original_popen = subprocess.Popen
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'config', lambda: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.os, 'access', lambda *args: True)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    monkeypatch.setattr(node.subprocess, 'Popen', lambda argv: launched.append(argv) or object())
    readings = iter([before, after])
    monkeypatch.setattr(node, 'slice_memory', lambda slice_name: next(readings))
    def oom(process, scope, lock):
        argv = launched[0]
        i = argv.index(node.CAPTURE_RUN)
        run_dir = node.Path(argv[i + 1]) / 'runs' / argv[i + 3]
        run_dir.mkdir(parents=True)
        (run_dir / 'stdout.log').write_text('...\n')
        return 143
    monkeypatch.setattr(node, 'wait_for_scope', oom)
    monkeypatch.setattr(node, 'run_scope_state', lambda *args, **kwargs: {'active': False, 'finished': True})
    def run(*argv, **kwargs):
        if argv[0] == '/usr/sbin/runuser':
            with monkeypatch.context() as scoped:
                scoped.setattr(node.subprocess, 'Popen', original_popen)
                return subprocess.run(argv[4:], check=True, text=True, capture_output=True).stdout.strip()
        return ''
    monkeypatch.setattr(node, 'run', run)
    with pytest.raises(SystemExit) as exc:
        node.main()
    assert exc.value.code == 143
    err = capsys.readouterr().err
    if stderr:
        assert stderr in err
    else:
        assert 'OOM' not in err and 'memory limit' not in err
    detail = REAL_LAST_RUN_DETAIL(node.Path(row['workdir']), row['user'], LEASE)['last_run']
    assert (detail['rc'], detail['oom_kill'], detail['memory_peak'], detail['memory_max']) == (143, kills, FULL, FULL)
    assert detail.get('oom_scope') == scope


def test_run_memory_record_is_empty_without_counters_and_zero_without_an_oom():
    assert node.run_memory_record({}, {}) == {}
    assert node.run_memory_record({'oom_kill': 4}, {'oom_kill': 4, 'memory_peak': 5}) == {'oom_kill': 0, 'memory_peak': 5}
    assert node.run_memory_record({'oom_kill': 4, 'oom_local': 1}, {'oom_kill': 4, 'oom_local': 1}) == {
        'oom_kill': 0, 'oom_local': 0}
    # No baseline: a zero lifetime count still proves no kill; a non-zero one is unknown, not zero.
    assert node.run_memory_record({}, {'oom_kill': 0}) == {'oom_kill': 0}
    assert node.run_memory_record({}, {'oom_kill': 2}) == {'oom_kill': None}
    # A reset to zero is not a proven zero.
    assert node.run_memory_record({'oom_kill': 3}, {'oom_kill': 0}) == {'oom_kill': None}
    assert node.run_memory_record({'oom_kill': 3}, {'oom_kill': 1}) == {'oom_kill': None}


LEASE_MAX, SLICE_PEAK = 103079215104, 37900000000


def counters(kill, oom, local, peak=SLICE_PEAK):
    return {'oom_kill': kill, 'oom': oom, 'oom_local': local, 'memory_peak': peak, 'memory_max': LEASE_MAX}


def test_an_oom_under_a_nested_cap_is_not_reported_as_the_lease_limit():
    # #81 (TV dc68f3e7): a delegated warm-solver main hit its own 34.7 GB cap
    # while the 96G lease slice peaked at 37.9 GB. The hierarchical oom count grew
    # and the slice's own memory.events.local oom did not.
    nested = node.run_memory_record(counters(0, 0, 0), counters(1, 1, 0))
    assert nested['oom_scope'] == 'nested'
    text = node.oom_message(nested)
    assert 'below this lease hit its own memory limit' in text and 'more mem_gb will not help' in text
    assert 'hit the lease memory limit' not in text and '35.3 GiB of 96.0 GiB' in text

    full = node.run_memory_record(counters(2, 3, 3), counters(3, 4, 4, LEASE_MAX))
    assert full['oom_scope'] == 'lease'
    assert 'hit the lease memory limit (oom_kill=1' in node.oom_message(full)


def test_mixed_and_unattributed_kills_get_neutral_advice():
    mixed = node.run_memory_record(counters(0, 0, 0), counters(2, 2, 1))
    assert mixed['oom_scope'] == 'mixed' and 'check both' in node.oom_message(mixed)
    # A box-wide or parent OOM kills a process here without any limit OOM under the slice.
    external = node.run_memory_record(counters(0, 0, 0), counters(1, 0, 0))
    assert external['oom_scope'] == 'external'
    text = node.oom_message(external)
    assert 'box-wide or parent OOM' in text and 'more mem_gb' not in text


def peaked(sample, peak):
    return {**sample, 'memory_peak': peak, 'memory_max': 100}


# Every case has a rising, fresh peak at the max, so only the counters can keep it neutral.
@pytest.mark.parametrize('before,after', [
    ({'oom_kill': 0, 'oom': 0}, {'oom_kill': 1, 'oom': 1, 'oom_local': 1}),   # local missing before
    ({'oom_kill': 0, 'oom': 0, 'oom_local': 5}, {'oom_kill': 1, 'oom': 1, 'oom_local': 1}),  # local reset
    ({'oom_kill': 0, 'oom_local': 0}, {'oom_kill': 1, 'oom_local': 0}),       # local read twice, no hier
    ({'oom_kill': 0, 'oom_local': 5}, {'oom_kill': 1, 'oom_local': 1}),       # local reset, no hier
    ({'oom_kill': 0, 'oom': 3}, {'oom_kill': 1, 'oom': 1}),                   # hier reset, local absent
    ({'oom_kill': 0, 'oom': 0, 'oom_local': 0}, {'oom_kill': 1, 'oom': 0, 'oom_local': 1}),  # local > hier
])
def test_missing_reset_or_inconsistent_counters_are_unknown_not_zero(before, after):
    record = node.run_memory_record(peaked(before, 10), peaked(after, 100))
    assert record['oom_scope'] == 'unknown'
    text = node.oom_message(record)
    assert 'unknown' in text and 'lease memory limit' not in text and 'more mem_gb will not help' not in text


def test_without_local_events_the_peak_heuristic_is_a_fresh_estimate_only():
    before = {'oom_kill': 0, 'memory_peak': 10, 'memory_max': 100}
    fresh = node.run_memory_record(before, {'oom_kill': 1, 'memory_peak': 99, 'memory_max': 100})
    assert fresh['oom_scope'] == 'lease_estimate' and 'probably hit' in node.oom_message(fresh)
    # A peak left by an earlier run (unchanged this run) is stale evidence, not this run's cause.
    stale = node.run_memory_record({'oom_kill': 0, 'memory_peak': 100, 'memory_max': 100},
                                   {'oom_kill': 1, 'memory_peak': 100, 'memory_max': 100})
    assert stale['oom_scope'] == 'unknown'
    assert node.run_memory_record(before, {'oom_kill': 1, 'memory_peak': 50, 'memory_max': 100})['oom_scope'] == 'unknown'
    unlimited = node.run_memory_record(before, {'oom_kill': 1, 'memory_peak': 99, 'memory_max': None})
    assert unlimited['oom_scope'] == 'unknown' and 'of unlimited' in node.oom_message(unlimited)
    no_peak = node.run_memory_record({'oom_kill': 0}, {'oom_kill': 1})
    assert 'lease peak unknown of unknown' in node.oom_message(no_peak)
    # Local absent on both sides: a paired hierarchical count can still decide or allow the estimate.
    no_limit_oom = node.run_memory_record(peaked({'oom_kill': 0, 'oom': 0}, 10), peaked({'oom_kill': 1, 'oom': 0}, 100))
    assert no_limit_oom['oom_scope'] == 'external'
    some_limit_oom = node.run_memory_record(peaked({'oom_kill': 0, 'oom': 0}, 10), peaked({'oom_kill': 1, 'oom': 1}, 100))
    assert some_limit_oom['oom_scope'] == 'lease_estimate'
    assert 'no memory.events.local' in node.oom_message(some_limit_oom)


def test_slice_memory_reads_the_slices_own_oom_events(monkeypatch, tmp_path):
    cgroup = tmp_path / 'sys/fs/cgroup/cm.slice/cmlease-x.slice'
    cgroup.mkdir(parents=True)
    (cgroup / 'memory.events').write_text('low 0\nhigh 0\nmax 9\noom 2\noom_kill 2\n')
    (cgroup / 'memory.events.local').write_text('low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n')
    (cgroup / 'memory.peak').write_text('100\n')
    (cgroup / 'memory.max').write_text('max\n')
    real_path = node.Path
    monkeypatch.setattr(node, 'Path', lambda value: real_path(str(tmp_path) + value) if value == '/sys/fs/cgroup' else real_path(value))
    monkeypatch.setattr(node, 'run', lambda *argv, **kwargs: '/cm.slice/cmlease-x.slice')
    assert node.slice_memory('cmlease-x.slice') == {'oom_kill': 2, 'oom': 2, 'oom_local': 0,
                                                    'memory_peak': 100, 'memory_max': None}
    (cgroup / 'memory.events.local').unlink()
    (cgroup / 'memory.peak').unlink()
    # Missing files leave their keys out (absent is not zero; a missing peak is not "unlimited").
    assert node.slice_memory('cmlease-x.slice') == {'oom_kill': 2, 'oom': 2, 'memory_max': None}


def test_run_parser_accepts_junit_before_command_separator():
    args = node.parser().parse_args(['run', '--lease-id', LEASE, '--junit', 'results/junit.xml',
                                     '--', 'bash', '-lc', 'echo ok'])
    assert args.junit == 'results/junit.xml'
    assert args.command == ['--', 'bash', '-lc', 'echo ok']


def test_run_parser_accepts_network_and_reason_before_command_separator():
    args = node.parser().parse_args(['run', '--lease-id', LEASE, '--network', 'host',
                                    '--network-reason', 'approved exception', '--', '/bin/true'])
    assert args.network == 'host' and args.network_reason == 'approved exception'
    assert args.command == ['--', '/bin/true']


def test_invalid_free_floor_does_not_block_existing_owner_directory_check(context, tmp_path, monkeypatch):
    cfg, _, _ = context
    cfg['min_free_gb'] = False
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: '100 directory')
    node.check_owner_dir_cap(tmp_path, cfg)


def _released_for_purge(context, monkeypatch):
    cfg, args, _ = context
    _use_local_workdir_commands(monkeypatch)
    row = node.grant(args, cfg)
    path = node.Path(row['workdir'])
    (path / 'evidence.log').write_text('retained for review')
    node.release(LEASE, cfg)
    monkeypatch.setattr(node, 'probe', lambda ident: {'lease_id': ident, 'exists': False, 'unit_inactive': True})
    return cfg, path


def test_release_refreshes_generated_marker_and_saves_purge_identity(context, monkeypatch):
    cfg, path = _released_for_purge(context, monkeypatch)
    job = node.load_cleanup(LEASE)
    assert 'released:' in (path / 'OWNER.md').read_text()
    marker = job['retained_owner_marker']
    assert marker['inode'] == (path / 'OWNER.md').stat().st_ino
    assert marker['workdir'] == [path.stat().st_dev, path.stat().st_ino]
    assert job['result']['released'] is True


def test_purge_deletes_only_released_directory_and_keeps_durable_receipt(context, monkeypatch, tmp_path):
    cfg, path = _released_for_purge(context, monkeypatch)
    outside = tmp_path / 'keep'
    outside.mkdir()
    (outside / 'file').write_text('external')
    (path / 'external-link').symlink_to(outside, target_is_directory=True)
    (path / 'hardlink').hardlink_to(outside / 'file')
    nested = path / 'nested'
    nested.mkdir()
    (nested / 'file').write_text('delete')
    result = node.purge(LEASE, cfg)
    assert result['purged'] and result['workdir'] == str(path)
    assert result['purged_at'] == 1000 and result['purge_bytes_freed'] > 0
    assert result['purge_accounting_complete'] and not path.exists()
    assert (outside / 'file').read_text() == 'external'
    assert node.load_cleanup(LEASE)['purge'] == result
    audit = [json.loads(line) for line in node.LOG.read_text().splitlines()]
    assert audit[-1]['action'] == 'purge' and audit[-1]['detail'] == result
    # A replacement at the same name is never a retry target.
    path.mkdir()
    (path / 'new').write_text('keep')
    assert node.purge(LEASE, cfg)['already_purged']
    assert (path / 'new').read_text() == 'keep'


def test_purge_removes_read_only_directories_left_by_tools(context, monkeypatch):
    # Go's module cache is 0555 dirs of 0444 files; unlink needs the dir writable.
    cfg, path = _released_for_purge(context, monkeypatch)
    cache = path / 'go' / 'pkg' / 'mod' / 'golang.org' / 'x@v1'
    cache.mkdir(parents=True)
    (cache / 'go.mod').write_text('module x\n')
    (cache / 'go.mod').chmod(0o444)
    for d in (cache, cache.parent, cache.parent.parent):
        d.chmod(0o555)
    result = node.purge(LEASE, cfg)
    assert result['purged'] and not path.exists()


def test_purge_failure_names_the_payload_error(context, monkeypatch):
    cfg, path = _released_for_purge(context, monkeypatch)
    monkeypatch.setattr(node, 'PURGE_IO', "import sys\nif sys.argv[2] == 'remove': raise RuntimeError('boom inside')\n"
                        "print('{}')\n")
    with pytest.raises(node.Refused, match='purge remove failed: RuntimeError: boom inside'):
        node.purge(LEASE, cfg)
    assert node.load_cleanup(LEASE)['purge']['purged'] is False


def test_purge_refuses_active_or_unknown_lease(context):
    cfg, args, _ = context
    with pytest.raises(node.Refused, match='released lease receipt'):
        node.purge(LEASE, cfg)
    node.grant(args, cfg)
    with pytest.raises(node.Refused, match='active leases'):
        node.purge(LEASE, cfg)
    assert node.load(LEASE) is not None


def test_purge_refuses_same_device_bind_mount_before_deleting(context, monkeypatch):
    cfg, path = _released_for_purge(context, monkeypatch)
    foreign = path / 'foreign'
    foreign.mkdir()
    (foreign / 'keep').write_text('must survive')
    # Simulate the kernel's differing mount ID for a same-device bind mount.
    # Unprivileged test lanes cannot mount; st_dev alone would miss this case.
    prefix = r'''import builtins, io, os
real_open = builtins.open
def mount_open(name, *args, **kwargs):
    if isinstance(name, str) and name.startswith('/proc/self/fdinfo/'):
        fd = name.rsplit('/', 1)[1]
        if os.readlink('/proc/self/fd/' + fd).endswith('/foreign'):
            return io.StringIO('mnt_id:\t999999999\n')
    return real_open(name, *args, **kwargs)
builtins.open = mount_open
'''
    monkeypatch.setattr(node, 'PURGE_IO', prefix + node.PURGE_IO)
    with pytest.raises(node.Refused, match='purge inspect failed: .*mount boundary'):
        node.purge(LEASE, cfg)
    assert (foreign / 'keep').read_text() == 'must survive'
    assert (path / 'evidence.log').is_file()


@pytest.mark.parametrize('change', ['edited', 'symlink', 'missing', 'replaced-workdir', 'symlink-workdir', 'outside-receipt', 'no-identity'])
def test_purge_refuses_changed_marker_or_directory(context, monkeypatch, tmp_path, change):
    cfg, path = _released_for_purge(context, monkeypatch)
    outside = tmp_path / 'outside'
    outside.mkdir()
    (outside / 'keep').write_text('safe')
    if change == 'edited':
        (path / 'OWNER.md').write_text('owner: someone else')
    elif change == 'symlink':
        (path / 'OWNER.md').unlink()
        (path / 'OWNER.md').symlink_to(outside / 'keep')
    elif change == 'missing':
        (path / 'OWNER.md').unlink()
    elif change in ('replaced-workdir', 'symlink-workdir'):
        old = path.with_name('original')
        path.rename(old)
        if change == 'replaced-workdir':
            path.mkdir()
            (path / 'OWNER.md').write_bytes((old / 'OWNER.md').read_bytes())
        else:
            path.symlink_to(outside, target_is_directory=True)
    else:
        job = node.load_cleanup(LEASE)
        if change == 'outside-receipt':
            job['row']['workdir'] = str(outside)
        else:
            job.pop('retained_owner_marker')
        node.save_cleanup(LEASE, job)
    with pytest.raises((node.Refused, subprocess.CalledProcessError)):
        node.purge(LEASE, cfg)
    assert path.exists() and (outside / 'keep').read_text() == 'safe'
    assert not node.load_cleanup(LEASE).get('purge', {}).get('purged')


def test_purge_refuses_active_reuse_live_cwd_and_uncertain_slice(context, monkeypatch):
    cfg, path = _released_for_purge(context, monkeypatch)
    other = '00000000-0000-4000-8000-000000000001'
    node.save(other, {'workdir': str(path)})
    with pytest.raises(node.Refused, match='acquired by an active lease'):
        node.purge(LEASE, cfg)
    node.record_path(other).unlink()
    monkeypatch.setattr(node, 'checkout_busy_processes', lambda _: [123])
    with pytest.raises(node.Refused, match='live process cwds'):
        node.purge(LEASE, cfg)
    monkeypatch.setattr(node, 'checkout_busy_processes', lambda _: [])
    def uncertain(ident): raise node.Refused('cannot confirm the lease slice is absent')
    monkeypatch.setattr(node, 'probe', uncertain)
    with pytest.raises(node.Refused, match='cannot confirm'):
        node.purge(LEASE, cfg)
    assert path.exists()


def test_purge_refuses_iteration_workspace(context, monkeypatch):
    cfg, path = _released_for_purge(context, monkeypatch)
    job = node.load_cleanup(LEASE)
    job['row']['iteration'] = True
    node.save_cleanup(LEASE, job)
    with pytest.raises(node.Refused, match='iteration'):
        node.purge(LEASE, cfg)
    assert path.exists()


def test_purge_lost_completion_retries_original_inode_with_incomplete_accounting(context, monkeypatch):
    cfg, path = _released_for_purge(context, monkeypatch)
    original_run = node.run
    def lost(*args):
        result = original_run(*args)
        if node.PURGE_IO in args and 'remove' in args:
            raise OSError('lost completion')
        return result
    monkeypatch.setattr(node, 'run', lost)
    with pytest.raises(OSError, match='lost completion'):
        node.purge(LEASE, cfg)
    assert not path.exists() and node.load_cleanup(LEASE)['purge']['purged'] is False
    monkeypatch.setattr(node, 'run', original_run)
    result = node.purge(LEASE, cfg)
    assert result['purged'] and result['already_absent']
    assert not result['purge_accounting_complete']


def test_purge_parser_accepts_only_canonical_lease_id():
    assert node.parser().parse_args(['purge', '--lease-id', LEASE]).lease_id == LEASE
    for extra in (['--path', '/tmp'], ['--lease-id', '*'], ['--lease-id', LEASE.upper()]):
        with pytest.raises(SystemExit):
            node.parser().parse_args(['purge', '--lease-id', LEASE, *extra])


def _du_failure(returncode, stdout, stderr):
    def fail(*args, **kwargs):
        raise subprocess.CalledProcessError(returncode, list(args), output=stdout, stderr=stderr)
    return fail


def test_du_bytes_accepts_total_when_entries_vanish_mid_walk(monkeypatch, tmp_path):
    # The holder's own checkout prune removes files while du walks the owner
    # directory: du exits 1 yet still prints its best-effort total.
    monkeypatch.setattr(node, 'run', _du_failure(
        1, '4096\t/w\n', "du: cannot access '/w/repo/a.py': No such file or directory\n"))
    assert node.du_bytes('cmlease', tmp_path) == 4096


def test_du_bytes_refuses_total_when_a_directory_is_unreadable(monkeypatch, tmp_path):
    # An unreadable directory also exits 1; accepting it would hide bytes from the cap.
    monkeypatch.setattr(node, 'run', _du_failure(
        1, '4096\t/w\n',
        "du: cannot access '/w/a': No such file or directory\n"
        "du: cannot read directory '/w/hidden': Permission denied\n"))
    with pytest.raises(subprocess.CalledProcessError):
        node.du_bytes('cmlease', tmp_path)


def test_du_bytes_refuses_other_exit_codes(monkeypatch, tmp_path):
    monkeypatch.setattr(node, 'run', _du_failure(
        2, '4096\t/w\n', "du: cannot access '/w/a': No such file or directory\n"))
    with pytest.raises(subprocess.CalledProcessError):
        node.du_bytes('cmlease', tmp_path)


def test_owner_dir_cap_still_refuses_a_vanished_entry_total_over_the_cap(context, monkeypatch, tmp_path):
    cfg, _, _ = context
    cfg['owner_dir_cap_gb'] = 1
    monkeypatch.setattr(node, 'run', _du_failure(
        1, f'{2 * 1024 ** 3}\t/w\n', "du: cannot access '/w/x': No such file or directory\n"))
    with pytest.raises(node.Refused, match='cap is'):
        node.check_owner_dir_cap(tmp_path, cfg)


def test_last_run_reports_the_peak_across_runs_not_only_the_newest(tmp_path, monkeypatch):
    """Phase 2 #94 (12-14 #5400 X4A1N): a lock-extend run after the pytest run showed
    2.05 GB while the real peak was 37.7 GiB."""
    runs = tmp_path / 'runs'
    def make(name, rc, memory=None, lease=LEASE):
        d = runs / name
        d.mkdir(parents=True)
        (d / 'lease_id').write_text(lease + '\n')
        (d / 'rc').write_text(f'{rc}\n')
        (d / 'stdout.log').write_text(f'{name}\n')
        if memory is not None:
            (d / 'memory').write_text(json.dumps(memory))
    make('20261214T120000-a', 1, {'memory_peak': 40_500_000_000, 'oom_kill': 0})
    make('20261214T120500-b', 0)  # before memory receipts
    make('20261214T121000-c', 0, {'memory_peak': 2_200_000_000, 'oom_kill': 0})
    make('20261214T121500-x', 0, {'memory_peak': 99_000_000_000}, lease='00000000-0000-4000-8000-000000000000')
    monkeypatch.setattr(node.os, 'geteuid', lambda: 1000)
    monkeypatch.setattr(node, 'run', lambda *argv, **kwargs: subprocess.run(
        argv[4:], check=True, text=True, capture_output=True).stdout.strip())
    detail = REAL_LAST_RUN_DETAIL(tmp_path, 'cmlease', LEASE)['last_run']
    assert detail['memory_peak'] == 2_200_000_000  # newest run's own receipt, as before
    assert (detail['memory_peak_max'], detail['memory_peak_max_run']) == (40_500_000_000, '20261214T120000-a')
    assert [e['run'] for e in detail['runs_memory']] == ['20261214T120000-a', '20261214T120500-b', '20261214T121000-c']
    assert detail['runs_memory'][0] == {'run': '20261214T120000-a', 'rc': 1, 'memory_peak': 40_500_000_000, 'oom_kill': 0}
    assert detail['runs_memory'][1] == {'run': '20261214T120500-b', 'rc': 0}
    # Another lease's run in the same workdir never counts.
    assert all(e['run'] != '20261214T121500-x' for e in detail['runs_memory'])
    # A single run keeps the old shape plus the max.
    single = tmp_path / 'one'
    runs = single / 'runs'
    make('20261214T130000-z', 0, {'memory_peak': 5})
    only = REAL_LAST_RUN_DETAIL(single, 'cmlease', LEASE)['last_run']
    assert 'runs_memory' not in only and only['memory_peak_max'] == 5


def test_peak_survives_a_bad_newest_receipt_and_lies_outside_the_history(tmp_path, monkeypatch):
    """#94 review b73e82b6: a null or unreadable newest receipt must not hide earlier
    evidence, and the max may come from a run older than the 10-run history."""
    runs = tmp_path / 'runs'
    def make(name, memory):
        d = runs / name
        d.mkdir(parents=True)
        (d / 'lease_id').write_text(LEASE + '\n')
        (d / 'rc').write_text('0\n')
        (d / 'stdout.log').write_text(name + '\n')
        if isinstance(memory, str):
            (d / 'memory').write_text(memory)
        else:
            (d / 'memory').write_text(json.dumps(memory))
        return d
    make('20261214T100000-00', {'memory_peak': 40_500_000_000})  # the max, outside the last 10
    for i in range(1, 12):
        make(f'20261214T10{i:02d}00-{i:02d}', {'memory_peak': 1_000 + i, 'oom_kill': 0})
    make('20261214T110000-zz', {'memory_peak': 'big'})  # non-numeric: never counted or shown
    newest = make('20261214T120000-zz', 'null')
    monkeypatch.setattr(node.os, 'geteuid', lambda: 1000)
    monkeypatch.setattr(node, 'run', lambda *argv, **kwargs: subprocess.run(
        argv[4:], check=True, text=True, capture_output=True).stdout.strip())
    detail = REAL_LAST_RUN_DETAIL(tmp_path, 'cmlease', LEASE)['last_run']
    assert detail['rc'] == 0 and 'memory_peak' not in detail  # newest receipt is null
    assert (detail['memory_peak_max'], detail['memory_peak_max_run']) == (40_500_000_000, '20261214T100000-00')
    assert len(detail['runs_memory']) == 10
    assert '20261214T100000-00' not in [e['run'] for e in detail['runs_memory']]
    assert all(e.get('memory_peak') != 'big' for e in detail['runs_memory'])
    # An unreadable newest receipt (a directory: OSError, not FileNotFoundError) keeps it all too.
    (newest / 'memory').unlink()
    (newest / 'memory').mkdir()
    again = REAL_LAST_RUN_DETAIL(tmp_path, 'cmlease', LEASE)['last_run']
    assert again['rc'] == 0 and again['tail'] == '20261214T120000-zz\n'
    assert again['memory_peak_max'] == 40_500_000_000
