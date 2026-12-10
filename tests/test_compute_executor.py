import importlib.machinery
import importlib.util
import json
import shlex
from types import SimpleNamespace

import pytest

loader = importlib.machinery.SourceFileLoader('cm_compute_executor', 'scripts/cm-compute-executor')
spec = importlib.util.spec_from_loader(loader.name, loader)
executor = importlib.util.module_from_spec(spec)
loader.exec_module(executor)


def test_ssh_route_uses_dedicated_key_without_gcloud_or_agent_config(tmp_path):
    import os
    key = tmp_path / 'executor-key'
    key.write_text('test fixture only')
    key.chmod(0o600)
    route = dict(style='ssh', host='10.0.0.7', user='cmlease-executor', identity_file=str(key),
                 known_hosts_file=str(tmp_path / 'known_hosts'))
    remote = 'sudo -n /usr/local/bin/cm-lease status --lease-id id'
    argv = executor.remote_command(route, remote)
    assert argv[:3] == ['ssh', '-F', '/dev/null']
    assert argv[-5:] == ['-l', 'cmlease-executor', '--', '10.0.0.7', remote]
    assert argv[argv.index('-i') + 1] == str(key)
    assert 'IdentitiesOnly=yes' in argv and 'IdentityAgent=none' in argv
    assert 'ForwardAgent=no' in argv and 'StrictHostKeyChecking=yes' in argv
    assert '--command' not in argv and os.environ.get('SSH_AUTH_SOCK', '') not in argv
    key.chmod(0o644)
    with pytest.raises(ValueError, match='private'):
        executor.remote_command(route, remote)
    key.chmod(0o600)
    link = tmp_path / 'link'
    link.symlink_to(key)
    with pytest.raises(ValueError, match='private'):
        executor.remote_command(dict(route, identity_file=str(link)), remote)
    with pytest.raises(ValueError, match='cmlease-executor'):
        executor.remote_command(dict(route, user='lucas'), remote)
    with pytest.raises(ValueError, match='style'):
        executor.remote_command(dict(route, style='unknown'), remote)


def test_forced_executor_ssh_command_has_no_shell_or_run():
    loader = importlib.machinery.SourceFileLoader('cm_lease_executor_ssh', 'scripts/cm-lease-executor-ssh')
    spec = importlib.util.spec_from_loader(loader.name, loader)
    forced = importlib.util.module_from_spec(spec)
    loader.exec_module(forced)
    assert forced.command('sudo -n /usr/local/bin/cm-lease purge --lease-id uuid') == [
        '/usr/bin/sudo', '-n', '/usr/local/bin/cm-lease', 'purge', '--lease-id', 'uuid']
    for value in ('', 'bash', 'rm -rf /tmp/x', 'sudo -n /usr/local/bin/cm-lease run --lease-id id -- true',
                  '/usr/bin/sudo -n /usr/local/bin/cm-lease reap'):
        with pytest.raises(ValueError, match='management'):
            forced.command(value)
    # Metacharacters remain literal arguments, never a second shell command.
    assert forced.command('sudo -n /usr/local/bin/cm-lease status --lease-id "id; touch /bad"')[-1] == 'id; touch /bad'


def test_node_command_keeps_owner_as_single_argument():
    action = {'kind': 'grant', 'lease_id': 'id', 'payload': {'owner': 'agent:d:s;echo bad',
              'slots': 2, 'mem_gb': 32, 'expires_epoch': 123, 'pin': '0,8,1,9'}}
    parts = shlex.split(executor.command_for(action))
    assert parts[parts.index('--owner') + 1] == 'agent:d:s;echo bad'
    assert parts[parts.index('--pin') + 1] == '0,8,1,9'
    action['payload'].update(iteration=True, iteration_slug='owner-1')
    parts = shlex.split(executor.command_for(action))
    assert '--iteration' in parts and parts[parts.index('--owner-slug') + 1] == 'owner-1'


def test_cleanup_is_exact_id_only_and_requires_a_cleanup_receipt(monkeypatch):
    action = {'kind': 'cleanup', 'lease_id': 'released-id', 'payload': {'box': 'box', 'path': '/must/not/be/used'}}
    parts = shlex.split(executor.command_for(action))
    assert parts == ['sudo', '-n', '/usr/local/bin/cm-lease', 'cleanup', '--lease-id', 'released-id']
    routes = {'box': {'argv': ['ssh', 'box']}}
    monkeypatch.setattr(executor.subprocess, 'run', lambda *a, **kw: SimpleNamespace(stdout='{"lease_id":"released-id","checkout_cleanup_state":"done","checkout_bytes_freed":4096}'))
    assert executor.execute(action, routes)['checkout_bytes_freed'] == 4096
    monkeypatch.setattr(executor.subprocess, 'run', lambda *a, **kw: SimpleNamespace(stdout='{"lease_id":"released-id"}'))
    assert executor.execute(action, routes)['retryable'] is True


def test_cutover_is_fail_closed_and_enable_requires_both_drains(monkeypatch, tmp_path):
    calls = []
    cfg = {'cutover_ready': False, 'lq_directory': str(tmp_path),
           'routes': {'box': {'argv': ['gcloud', 'compute', 'ssh', 'vm']}}}
    monkeypatch.setattr(executor, 'local_drained', lambda *_: calls.append('local') or True)
    monkeypatch.setattr(executor.subprocess, 'run', lambda *a, **kw: SimpleNamespace(stdout='{"drained":true,"max_slots":7,"max_duration_seconds":43200}'))
    def api(path, body):
        calls.append((path, body))
        if path == '/compute/executor/pre-enable':
            return {'queued_count': 0, 'queued': [], 'enabled_boxes': [], 'has_ever_enabled': False, 'quarantined_boxes': []}
        return {'enabled': True}
    monkeypatch.setattr(executor, 'api', api)
    enabled = set()
    executor.enable_drained_boxes(cfg, enabled)
    assert calls == [('/compute/executor/pre-enable', {})] and not enabled
    calls.clear()
    cfg['cutover_ready'] = True
    executor.enable_drained_boxes(cfg, enabled)
    assert enabled == {'box'}
    assert calls[-1][1] == {'box': 'box', 'local_drained': True, 'node_drained': True, 'node_max_slots': 7, 'node_max_duration_seconds': 43200}
    executor.enable_drained_boxes(cfg, enabled)
    assert calls.count('local') == 1


def test_pre_enable_lists_old_queue_and_blocks_first_enable_until_review(monkeypatch, tmp_path, caplog):
    calls = []
    queued = [{'lease_id': 'old', 'missing_justification': True}]
    report = {'queued_count': 1, 'queued': queued, 'enabled_boxes': [], 'has_ever_enabled': False, 'quarantined_boxes': []}
    cfg = {'cutover_ready': True, 'lq_directory': str(tmp_path),
           'routes': {'box': {'argv': ['gcloud', 'compute', 'ssh', 'vm']}}}
    monkeypatch.setattr(executor, 'local_drained', lambda *_: calls.append('local') or True)
    monkeypatch.setattr(executor.subprocess, 'run', lambda *a, **kw: SimpleNamespace(stdout='{"drained":true,"max_slots":7,"max_duration_seconds":43200}'))
    def api(path, body):
        calls.append(path)
        if path == '/compute/executor/pre-enable':
            return report
        return {'enabled': True}
    monkeypatch.setattr(executor, 'api', api)
    enabled = set()
    with caplog.at_level('INFO', logger='cm-compute-executor'):
        executor.enable_drained_boxes(cfg, enabled)
    assert calls == ['/compute/executor/pre-enable'] and not enabled
    assert 'old' in caplog.text and 'missing_justification' in caplog.text
    cfg['allow_queued_at_cutover'] = True
    executor.enable_drained_boxes(cfg, enabled)
    assert enabled == {'box'}
    # Once another box is enabled, ordinary queued work must not prevent
    # later boxes from joining the pool.
    cfg['allow_queued_at_cutover'] = False
    report['enabled_boxes'] = []  # all live boxes may now be quarantined
    report['has_ever_enabled'] = True
    enabled.clear()
    executor.enable_drained_boxes(cfg, enabled)
    assert enabled == {'box'}


def test_pre_enable_check_failure_keeps_boxes_disabled(monkeypatch, tmp_path):
    cfg = {'cutover_ready': True, 'lq_directory': str(tmp_path),
           'routes': {'box': {'argv': ['gcloud', 'compute', 'ssh', 'vm']}}}
    monkeypatch.setattr(executor, 'api', lambda *_: {'queued_count': 0, 'queued': ['inconsistent'], 'enabled_boxes': [], 'has_ever_enabled': False, 'quarantined_boxes': []})
    monkeypatch.setattr(executor, 'local_drained', lambda *_: pytest.fail('must not start drain check'))
    enabled = set()
    executor.enable_drained_boxes(cfg, enabled)
    assert not enabled


@pytest.mark.parametrize('reason', ['box capacity exceeded', 'lease id fenced by an earlier release',
                                  'requested CPUs overlap live lease other: 8'])
def test_node_grant_refusal_and_transport_failure_are_reported(monkeypatch, reason):
    import subprocess
    action = {'kind': 'grant', 'lease_id': 'lease-id', 'payload': {'box': 'box', 'owner': 'agent:d:s',
              'slots': 1, 'mem_gb': 16, 'expires_epoch': 123}}
    routes = {'box': {'argv': ['gcloud', 'compute', 'ssh', 'vm']}}
    def fail(returncode, stderr):
        def run(argv, **kwargs):
            raise subprocess.CalledProcessError(returncode, argv, stderr=stderr)
        return run
    monkeypatch.setattr(executor.subprocess, 'run', fail(3, 'banner\n' + json.dumps({'refused': True, 'error': reason}) + '\n'))
    assert executor.execute(action, routes) == {'lease_id': 'lease-id', 'refused': True, 'error': reason}
    monkeypatch.setattr(executor.subprocess, 'run', fail(3, '{"error":"unknown user","refused":false}'))
    assert executor.execute(action, routes) == {'lease_id': 'lease-id', 'retryable': True, 'transport_error': False, 'error': 'unknown user'}
    for code, stderr in [(255, '{"refused":true,"error":"connection lost"}'),
                         (3, 'transport failed')]:
        monkeypatch.setattr(executor.subprocess, 'run', fail(code, stderr))
        result = executor.execute(action, routes)
        assert result['retryable'] is True and 'absent' not in result


def test_failed_extension_requires_explicit_node_absence(monkeypatch):
    import subprocess
    action = {'kind': 'extend', 'lease_id': 'lease-id',
              'payload': {'box': 'box', 'expires_epoch': 123}}
    routes = {'box': {'argv': ['gcloud', 'compute', 'ssh', 'vm']}}
    calls = []
    def run(argv, **kwargs):
        calls.append(argv)
        if len(calls) == 1:
            raise subprocess.CalledProcessError(3, argv)
        return SimpleNamespace(stdout='{"lease_id":"lease-id","exists":false,"unit_inactive":true}')
    monkeypatch.setattr(executor.subprocess, 'run', run)
    assert executor.execute(action, routes) == {'lease_id': 'lease-id', 'absent': True, 'unit_inactive': True}
    assert ' probe ' in calls[1][-1]
    calls.clear()
    def transport_timeout(argv, **kwargs):
        calls.append(argv)
        raise subprocess.TimeoutExpired(argv, 90)
    monkeypatch.setattr(executor.subprocess, 'run', transport_timeout)
    result = executor.execute(action, routes)
    assert result['retryable'] is True and 'absent' not in result
    assert len(calls) == 1


def test_failed_extension_does_not_infer_absence_from_uncertain_probe(monkeypatch):
    import subprocess
    action = {'kind': 'extend', 'lease_id': 'lease-id',
              'payload': {'box': 'box', 'expires_epoch': 123}}
    routes = {'box': {'argv': ['gcloud', 'compute', 'ssh', 'vm']}}
    replies = iter([subprocess.CalledProcessError(255, 'ssh'),
                    SimpleNamespace(stdout='{"lease_id":"lease-id","exists":true}')])
    def run(*args, **kwargs):
        result = next(replies)
        if isinstance(result, Exception):
            raise result
        return result
    monkeypatch.setattr(executor.subprocess, 'run', run)
    result = executor.execute(action, routes)
    assert result['retryable'] is True and 'absent' not in result
    assert 'did not confirm' in result['error']
    replies = iter([subprocess.CalledProcessError(3, 'extend'),
                    subprocess.TimeoutExpired('probe', 90)])
    result = executor.execute(action, routes)
    assert result['retryable'] is True and 'absent' not in result


def test_quarantine_skips_drain_and_inventory_logs_only_on_change(monkeypatch, tmp_path, caplog):
    report = {'queued_count': 1, 'queued': [{'lease_id': 'old'}], 'enabled_boxes': [],
              'has_ever_enabled': False, 'quarantined_boxes': ['box']}
    cfg = {'cutover_ready': True, 'allow_queued_at_cutover': True, 'lq_directory': str(tmp_path),
           'routes': {'box': {'argv': ['ssh', 'box']}}}
    monkeypatch.setattr(executor, '_last_queue_inventory', None)
    monkeypatch.setattr(executor, 'api', lambda *_: report)
    monkeypatch.setattr(executor, 'local_drained', lambda *_: pytest.fail('quarantined box was checked'))
    with caplog.at_level('INFO', logger='cm-compute-executor'):
        executor.enable_drained_boxes(cfg, set())
        executor.enable_drained_boxes(cfg, set())
        report['queued'][0]['lease_id'] = 'new'
        executor.enable_drained_boxes(cfg, set())
        report['has_ever_enabled'] = True
        report['queued'][0]['lease_id'] = 'later'
        executor.enable_drained_boxes(cfg, set())
    records = [r.message for r in caplog.records if 'pre-enable queue count' in r.message]
    assert len(records) == 2 and 'old' in records[0] and 'new' in records[1]


def test_release_failure_is_reported_as_uncertain(monkeypatch):
    import subprocess
    action = {'kind': 'release', 'lease_id': 'lease-id', 'payload': {'box': 'box'}}
    routes = {'box': {'argv': ['ssh', 'box']}}
    def failed(argv, **kwargs):
        raise subprocess.CalledProcessError(3, argv, stderr='{"refused":false,"error":"bad node config"}')
    monkeypatch.setattr(executor.subprocess, 'run', failed)
    assert executor.execute(action, routes) == {'lease_id': 'lease-id', 'retryable': True, 'transport_error': False, 'error': 'bad node config'}
    def timed_out(argv, **kwargs):
        raise subprocess.TimeoutExpired(argv, 90)
    monkeypatch.setattr(executor.subprocess, 'run', timed_out)
    assert executor.execute(action, routes)['retryable'] is True
    monkeypatch.setattr(executor.subprocess, 'run', lambda *a, **kw: SimpleNamespace(stdout='{"lease_id":"lease-id","released":false}'))
    assert executor.execute(action, routes)['error'] == 'node did not confirm release'


def test_quarantined_boxes_are_logged_only_on_change(monkeypatch, tmp_path, caplog):
    report = {'queued_count': 0, 'queued': [], 'enabled_boxes': [],
              'has_ever_enabled': True, 'quarantined_boxes': ['d6']}
    cfg = {'cutover_ready': False, 'lq_directory': str(tmp_path), 'routes': {}}
    monkeypatch.setattr(executor, '_last_quarantined_boxes', frozenset())
    monkeypatch.setattr(executor, 'api', lambda *_: report)
    with caplog.at_level('WARNING', logger='cm-compute-executor'):
        executor.enable_drained_boxes(cfg, set())
        executor.enable_drained_boxes(cfg, set())
        report['quarantined_boxes'] = ['d7', 'd6']
        executor.enable_drained_boxes(cfg, set())
        report['quarantined_boxes'] = []
        executor.enable_drained_boxes(cfg, set())
    records = [r.message for r in caplog.records if r.message.startswith('quarantined compute boxes:')]
    assert records == ['quarantined compute boxes: d6', 'quarantined compute boxes: d6, d7',
                       'quarantined compute boxes: (none)']


def test_blocked_box_does_not_hold_healthy_box(monkeypatch):
    import threading
    from concurrent.futures import ThreadPoolExecutor
    started, finish, healthy = threading.Event(), threading.Event(), threading.Event()
    cfg = {'routes': {'d6': {}, 'd7': {}}}
    actions = [{'action_id': 'slow', 'lease_id': 'one', 'kind': 'grant', 'payload': {'box': 'd6'}},
               {'action_id': 'fast', 'lease_id': 'two', 'kind': 'grant', 'payload': {'box': 'd7'}}]
    def fake_api(path, body):
        if path == '/compute/executor/poll':
            for action in actions:
                if action['payload']['box'] not in body['exclude_boxes']:
                    actions.remove(action)
                    return {'action': action}
            return {'action': None}
        if body['action_id'] == 'fast':
            healthy.set()
        return {'ok': True}
    def fake_execute(action, routes):
        if action['action_id'] == 'slow':
            started.set()
            assert finish.wait(5)
        return {'lease_id': action['lease_id'], 'configured': True, 'workdir': '/work'}
    monkeypatch.setattr(executor, 'api', fake_api)
    monkeypatch.setattr(executor, 'execute', fake_execute)
    inflight = {}
    try:
        with ThreadPoolExecutor(max_workers=2) as pool:
            assert executor.dispatch_once(cfg, pool, inflight)
            assert started.wait(5)
            assert executor.dispatch_once(cfg, pool, inflight)
            assert healthy.wait(5)
            assert not inflight['d6'].done()
            finish.set()
    finally:
        finish.set()


def test_extension_node_refusal_is_reported_without_absence_probe(monkeypatch):
    import subprocess
    action = {'kind': 'extend', 'lease_id': 'id', 'payload': {'box': 'd6', 'expires_epoch': 123}}
    def failed(argv, **kwargs):
        raise subprocess.CalledProcessError(3, argv, stderr='{"refused":true,"error":"expiry outside configured window"}')
    monkeypatch.setattr(executor.subprocess, 'run', failed)
    assert executor.execute(action, {'d6': {'argv': ['ssh', 'd6']}}) == {
        'lease_id': 'id', 'refused': True, 'error': 'expiry outside configured window'}


def test_sample_forwards_last_run_detail(monkeypatch):
    posted = []
    detail = {'rc': 7, 'tail': 'failed\n', 'path': '/work/runs/one'}
    def fake_api(path, data):
        if path.endswith('/samples'):
            return {'leases': [{'lease_id': 'id', 'box': 'd6'}]}
        posted.append((path, data))
        return {'accepted': True}
    monkeypatch.setattr(executor, 'api', fake_api)
    monkeypatch.setattr(executor.subprocess, 'run', lambda *args, **kwargs: SimpleNamespace(
        stdout=__import__('json').dumps({'lease_id': 'id', 'cpu_usage_usec': 10, 'last_run': detail})))
    executor.sample_leases({'routes': {'d6': {'argv': ['ssh', 'd6']}}, 'sample_parallelism': 1})
    assert posted == [('/compute/executor/sample', {'lease_id': 'id', 'cpu_usage_usec': 10, 'last_run': detail})]


def test_local_drained_counts_only_real_driver_processes(tmp_path, monkeypatch):
    (tmp_path / 'LANE1.sh').write_text('lane_run_df2 0,8\n')
    waiter = ("/bin/bash -c eval 'while pgrep -f \"bash LANE1.sh\" >/dev/null; do sleep 15; done; "
              "grep -a ^LANE1 status.log'")
    listings = {'out': waiter + '\n'}
    monkeypatch.setattr(executor.subprocess, 'run',
                        lambda *a, **k: SimpleNamespace(stdout=listings['out']))
    # A shell that only waits for a driver (and matches its own pgrep) is not a driver.
    assert executor.local_drained('df2', tmp_path) is True
    for driver in ('bash LANE1.sh', '/usr/bin/bash LANE1.sh', 'bash LANE1.sh --flag'):
        listings['out'] = waiter + '\n' + driver + '\n'
        assert executor.local_drained('df2', tmp_path) is False
        assert executor.local_drained('d6', tmp_path) is True
    listings['out'] = 'bash LANE1.shx\nbash -c bash LANE1.sh\n'
    assert executor.local_drained('df2', tmp_path) is True
