"""Unprivileged node proof: real descriptor I/O; only systemd/UID switch mocked."""
import copy
import fcntl
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
import signal
import stat
import subprocess
import tarfile
from types import SimpleNamespace

import pytest

loader = importlib.machinery.SourceFileLoader('cm_lease_units', 'scripts/cm-lease')
spec = importlib.util.spec_from_loader(loader.name, loader)
node = importlib.util.module_from_spec(spec)
loader.exec_module(node)
LEASE = '21da6f57-0d54-4e75-a19d-4a9faab79aaa'
REAL_IO = node.unit_io
REAL_CHECK_PATH = node.check_path_ancestors
REAL_CHECK_LOCATION = node.validate_output_location
REAL_SUBPROCESS_RUN = subprocess.run
REAL_POPEN = subprocess.Popen


def digest(data):
    return hashlib.sha256(data).hexdigest()


@pytest.fixture
def context(tmp_path, monkeypatch):
    state = tmp_path / 'state'
    state.mkdir()
    work = tmp_path / 'work'
    work.mkdir()
    lease_work = work / LEASE
    lease_work.mkdir()
    out = tmp_path / 'outputs'
    out.mkdir(mode=0o700)
    home = tmp_path / 'unit-home'
    home.mkdir(mode=0o700)
    monkeypatch.setattr(node, 'STATE', state)
    monkeypatch.setattr(node, 'UNIT_STATE', tmp_path / 'unit-state')
    monkeypatch.setattr(node, 'READER_STATE', tmp_path / 'reader-state')
    monkeypatch.setattr(node, 'CLEANUP_STATE', tmp_path / 'cleanup')
    monkeypatch.setattr(node, 'FENCE_STATE', tmp_path / 'fences')
    # Orphan inventory/stop behavior is covered by the node tests; never query
    # the host's loaded units from these unit-class fixtures.
    monkeypatch.setattr(node, 'reap_orphans', lambda: {'orphans_stop_requested': 0, 'orphans_still_present': 0,
                          'orphans_deferred': 0, 'orphans_failed': 0, 'orphans_skipped': 0, 'orphans_settled': 0})
    monkeypatch.setattr(node, 'LINGER_ROOT', tmp_path / 'linger')
    monkeypatch.setattr(node, 'USER_RUNTIME_ROOT', tmp_path / 'runtime')
    monkeypatch.setattr(node, 'LOG', tmp_path / 'audit.log')
    monkeypatch.setattr(node, 'CGROUP', tmp_path / 'cgroups')
    monkeypatch.setattr(node.time, 'time', lambda: 1000)
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda name: SimpleNamespace(
        pw_uid=(99999 if name == 'lucas' else 99998 if name == 'lease-user' else os.getuid()),
        pw_gid=1002, pw_dir=str(home)))
    monkeypatch.setattr(node.os, 'getgrouplist', lambda user, gid: [gid])
    monkeypatch.setattr(node.grp, 'getgrgid', lambda gid: SimpleNamespace(gr_name='unit-user'))
    monkeypatch.setattr(node, 'user_has_nopasswd_sudo', lambda user, groups: False)
    monkeypatch.setattr(node, 'check_path_ancestors', lambda *args: None)
    monkeypatch.setattr(node, 'check_credential_ancestors', lambda *args: None)
    monkeypatch.setattr(node, 'check_output_root_parents', lambda *args: None)
    monkeypatch.setattr(node, 'stop_helper_scope', lambda scope: None)
    monkeypatch.setattr(node, 'validate_output_location', lambda path: None)
    row = {'lease_id': LEASE, 'configured': True, 'expires': 2000, 'workdir': str(lease_work),
               'user': 'lease-user', 'owner': 'agent:test', 'pin': '2,3,10,11', 'mem_gb': 8, 'slots': 2, 'slice': node.unit(LEASE)}
    node.save(LEASE, row)
    cfg = {'user': 'lease-user', 'workdir_root': str(work), 'unit': {'user': 'unit-user',
               'output_roots': [str(out)], 'credentials': {}}}
    script = b'#!/bin/sh\nexec /bin/true "$@"\n'
    (lease_work / 'start.sh').write_bytes(script)
    definition = {'name': 'run', 'exec_script': {'path': str(lease_work / 'start.sh'), 'sha256': digest(script)},
                      'args': ['one', 'two spaces', '$HOME', '%n'], 'working_directory': str(out / 'run'),
                      'mkdirs': [str(out / 'run')],
                      'stdout': str(out / 'stdout'), 'stderr': str(out / 'stderr'), 'runtime_max_seconds': 5000}
    calls, users = [], []
    def local_io(user, request, pass_fds=(), deadline=None, scope_slice=None):
        assert scope_slice == node.unit(LEASE)
        users.append((user, copy.deepcopy(request)))
        # Execute precisely the production payload, retaining descriptor transfer.
        result = REAL_SUBPROCESS_RUN(['/usr/bin/python3', '-I', '-c', node.UNIT_IO, *map(str, pass_fds)],
                                     input=json.dumps(request).encode(), pass_fds=pass_fds, capture_output=True)
        if result.returncode:
            raise node.Refused(result.stderr.decode().splitlines()[-1])
        return result.stdout
    def systemd(*args, **kwargs):
        if args[:2] == ('/usr/bin/systemctl', 'show'):
            if args[2].startswith('user@'):
                return 'inactive'
            calls.append(args)
            return 'LoadState=loaded\nActiveState=inactive\nControlGroup=\nSlice=' + node.unit(LEASE)
        calls.append(args)
        return ''
    def local_holder(argv, **kwargs):
        if '/usr/sbin/runuser' in argv:
            pos = argv.index('/usr/sbin/runuser')
            users.append((argv[pos + 2], {'op': 'outputs'}))
            argv = argv[pos + 4:]
        return REAL_POPEN(argv, **kwargs)
    def fake_mounts(ident, name, fds):
        path = node.UNIT_STATE / ident / ('mount-' + name + '-' + 'a' * 32)
        path.mkdir(mode=0o700)
        pins = []
        for index, fd in enumerate(fds):
            pin = path / ('pin-' + str(index))
            pin.symlink_to('/proc/' + str(os.getpid()) + '/fd/' + str(fd))
            pins.append(str(pin))
        return path, pins
    def fake_cleanup(path):
        for child in path.iterdir(): child.unlink()
        path.rmdir()
    monkeypatch.setattr(node, 'unit_io', local_io)
    monkeypatch.setattr(node, 'run', systemd)
    monkeypatch.setattr(node, 'create_unit_mounts', fake_mounts)
    monkeypatch.setattr(node, 'cleanup_unit_mounts', fake_cleanup)
    monkeypatch.setattr(node.subprocess, 'Popen', local_holder)
    def start(value=None, sha=None):
        path = lease_work / 'spec.json'
        data = json.dumps(definition if value is None else value).encode()
        path.write_bytes(data)
        return node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(path),
                               spec_sha256=sha or digest(data)), cfg)
    return SimpleNamespace(cfg=cfg, row=row, definition=definition, out=out, work=lease_work,
                           calls=calls, users=users, start=start, tmp=tmp_path)


def test_start_seals_script_clips_runtime_and_records_no_environment(context):
    c = context
    c.definition.update(environment={'RUN_LABEL': 'a value "quoted" %n'}, allowed_cpus='2,10',
                        memory_max_mb=4096, nice=19, delegate_memory=True)
    result = c.start()
    argv = c.calls[-1]
    assert argv[:2] == ('/usr/bin/systemd-run', '--quiet')
    assert '--unit=cmlease-unit-21da6f570d544e75a19d4a9faab79aaa-run.service' in argv
    assert '--slice=' + node.unit(LEASE) in argv
    assert '--uid=unit-user' in argv and '--gid=1002' in argv
    for prop in ('RuntimeMaxSec=940', 'KillMode=control-group', 'MemorySwapMax=0',
                 'AllowedCPUs=2,10', 'MemoryMax=4096M', 'Nice=19', 'Delegate=memory', 'Type=exec',
                 'NoNewPrivileges=yes', 'RestrictSUIDSGID=yes',
                 'UnsetEnvironment=XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS',
                 'InaccessiblePaths=-/run/user -/var/lib/lxd/unix.socket -/var/snap/lxd/common/lxd/unix.socket',
                 'PrivateUsers=yes', 'CapabilityBoundingSet=', 'AmbientCapabilities=',
                 'ProtectSystem=strict', 'ProtectHome=yes',
                 'TimeoutStartSec=20s', 'TimeoutStopSec=10s'):
        assert '--property=' + prop in argv
    assert any(arg.startswith('--property=StandardOutput=append:' + str(node.UNIT_STATE)) for arg in argv)
    assert '--property=WorkingDirectory=' + str(c.out / 'run') in argv
    assert '--property=TemporaryFileSystem=' + str(c.out) + ':rw,mode=0755' in argv
    assert '--property=ReadWritePaths=' + str(c.out) not in argv
    for path in (c.out / 'run', c.out / 'stdout', c.out / 'stderr'):
        assert '--property=ReadWritePaths=' + str(path) in argv
    assert all('/proc/' not in arg for arg in argv if arg.startswith('--property='))
    script = node.Path(result['script_copy'])
    assert script.read_bytes() == (c.work / 'start.sh').read_bytes()
    assert stat.S_IMODE(script.stat().st_mode) == 0o755
    assert script.stat().st_uid == os.geteuid()
    assert argv[argv.index('--') + 1] == str(script)
    assert argv[argv.index('--') + 2:] == ('one', 'two spaces', '$$HOME', '%n')
    environment = next(arg.split('=', 2)[2] for arg in argv if arg.startswith('--property=Environment='))
    assert json.loads(environment) == 'RUN_LABEL=a value "quoted" %n'
    saved = node.load(LEASE)
    assert saved['units'][0]['spec_sha256'] == result['spec_sha256']
    assert saved['units'][0]['script_sha256'] == digest(script.read_bytes())
    assert 'RUN_LABEL' not in json.dumps(saved)
    assert 'RUN_LABEL' not in node.LOG.read_text()
    assert c.users[0][0] == 'lease-user'
    assert next(user for user, request in c.users if request['op'] == 'outputs') == 'unit-user'
    assert not any(arg.startswith('--property=PrivateNetwork') for arg in argv)
    assert saved['units'][0]['network'] == 'host'


def test_network_none_adds_private_network_and_is_recorded(context):
    c = context
    c.definition['network'] = 'none'
    result = c.start()
    assert '--property=PrivateNetwork=yes' in c.calls[-1]
    assert result['network'] == 'none'
    assert node.load(LEASE)['units'][0]['network'] == 'none'
    audit = [json.loads(line) for line in node.LOG.read_text().splitlines() if '"unit-start"' in line]
    assert audit and audit[-1]['detail']['network'] == 'none'


@pytest.mark.parametrize('action', ['start', 'status', 'stop', 'read'])
def test_no_unit_config_refuses_all_actions(context, action):
    c = context
    c.cfg.pop('unit')
    with pytest.raises(node.Refused, match='unit class not enabled on this box'):
        if action == 'start': c.start()
        elif action == 'status': node.unit_status(LEASE, c.cfg)
        elif action == 'stop': node.unit_stop(LEASE, c.cfg, 'run')
        else: node.unit_read(LEASE, c.cfg, str(c.out / 'stdout'))


def test_main_recovery_and_job_actions_smoke_without_unit_config(context, monkeypatch):
    c = context
    cfg = {key: value for key, value in c.cfg.items() if key != 'unit'}
    monkeypatch.setattr(node, 'config', lambda **kwargs: cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    backing_state = c.tmp / 'state'
    class RootState:
        def mkdir(self, **kwargs): return backing_state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return backing_state / name
    monkeypatch.setattr(node, 'STATE', RootState())
    stale = c.tmp / 'stale-unit'
    stale.mkdir()
    monkeypatch.setattr(node, 'UNIT_STATE', stale.parent)
    calls = []
    monkeypatch.setattr(node, 'grant', lambda args, config: calls.append(('grant', config)) or {'ok': True})
    monkeypatch.setattr(node, 'release', lambda ident, config: calls.append(('release', config)) or {'ok': True})
    monkeypatch.setattr(node, 'probe', lambda ident: calls.append(('probe', ident)) or {'exists': False})
    monkeypatch.setattr(node, 'reap', lambda config: calls.append(('reap', config)) or {'failed': []})
    for argv in (
        ['cm-lease', 'grant', '--lease-id', LEASE, '--owner', 'owner', '--slots', '1', '--mem-gb', '1', '--expires-epoch', '2000'],
        ['cm-lease', 'release', '--lease-id', LEASE],
        ['cm-lease', 'probe', '--lease-id', LEASE],
        ['cm-lease', 'reap'],
    ):
        monkeypatch.setattr(node.sys, 'argv', argv)
        node.main()
    assert [item[0] for item in calls] == ['grant', 'release', 'probe', 'reap']
    class Process:
        def poll(self): return 0
        def wait(self): return 0
    monkeypatch.setattr(node, 'isolated_run_command', lambda *args, **kwargs: ['/bin/true'])
    monkeypatch.setattr(node.subprocess, 'Popen', lambda *args, **kwargs: Process())
    monkeypatch.setattr(node, 'wait_for_scope', lambda *args: 0)
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: '')
    # This smoke test stubs runuser instead of creating capture directories;
    # protected scope publication and launcher identity have separate node tests.
    monkeypatch.setattr(node, 'record_run_scope', lambda *args, **kwargs: None)
    monkeypatch.setattr(node, 'record_run_launcher', lambda *args, **kwargs: None)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'run', '--lease-id', LEASE, '--', '/bin/true'])
    with pytest.raises(SystemExit) as exited:
        node.main()
    assert exited.value.code == 0


@pytest.mark.parametrize('change,reason', [
    ({'configured': False}, 'configuring'), ({'expires': 999}, 'expired'),
    ({'expires': 1060}, 'expires too soon'), ({'units': [{}] * 4}, 'max_units_per_lease'),
])
def test_lease_start_gates(context, change, reason):
    c = context
    node.save(LEASE, {**c.row, **change})
    with pytest.raises(node.Refused, match=reason): c.start()
    assert not c.calls


def test_unknown_lease(context):
    node.record_path(LEASE).unlink()
    with pytest.raises(node.Refused, match='unknown lease'): context.start()


@pytest.mark.parametrize('change,reason', [
    ({'other': 'unknown'}, 'spec keys'), ({'argv': ['/bin/true']}, 'spec keys'),
    ({'name': 'RUN'}, 'unit name'), ({'name': 'a' * 41}, 'unit name'),
    ({'exec_script': {'path': '/etc/passwd', 'sha256': '0' * 64}}, 'workdir'),
    ({'exec_script': {'path': '/tmp/nope', 'sha256': 'bad', 'extra': 1}}, 'exec_script'),
    ({'args': ['a\0b']}, 'args'), ({'args': [1]}, 'args'),
    ({'environment': []}, 'environment'), ({'environment': {'BAD-NAME': 'x'}}, 'environment'),
    ({'environment': {'OK': 'x\0y'}}, 'environment'),
    ({'working_directory': '/etc'}, 'output_roots'), ({'stdout': '/tmp/nope'}, 'output_roots'),
    ({'stderr': 'relative'}, 'absolute path'), ({'credential': 'unknown'}, 'credential'),
    ({'runtime_max_seconds': 0}, 'runtime_max_seconds'), ({'runtime_max_seconds': True}, 'runtime_max_seconds'),
    ({'allowed_cpus': '2,12'}, 'subset'), ({'allowed_cpus': '2,2'}, 'subset'),
    ({'allowed_cpus': '2,02'}, 'subset'), ({'allowed_cpus': '2-3'}, 'subset'),
    ({'memory_max_mb': 8193}, 'memory_max_mb'), ({'memory_max_mb': 0}, 'memory_max_mb'),
    ({'memory_max_mb': True}, 'memory_max_mb'), ({'nice': -1}, 'nice'), ({'nice': 20}, 'nice'),
    ({'nice': True}, 'nice'), ({'delegate_memory': 1}, 'delegate_memory'),
    ({'network': 'host'}, 'network'), ({'network': None}, 'network'), ({'network': True}, 'network'),
    ({'network': 'none', 'credential': 'unknown'}, 'network "none" cannot reach'),
    ({'mkdirs': ['/etc/new']}, 'output_roots'), ({'mkdirs': 'bad'}, 'mkdirs'),
    ({'stage': 'bad'}, 'stage'), ({'stage': [{}]}, 'stage keys'),
])
def test_spec_refusals(context, change, reason):
    with pytest.raises(node.Refused, match=reason): context.start({**context.definition, **change})
    assert not context.calls


@pytest.mark.parametrize('name', ['TOKEN', 'api_secret', 'PASSWORD', 'someKey', 'dsn', 'pass', 'bypass'])
def test_secret_environment_names_refused(context, name):
    context.definition['environment'] = {name: 'never-printed'}
    with pytest.raises(node.Refused, match='environment'): context.start()
    assert not node.LOG.exists()


def test_sha_mismatch_and_bad_digest(context):
    with pytest.raises(node.Refused, match='spec sha256 mismatch'): context.start(sha='0' * 64)
    with pytest.raises(node.Refused, match='hex digest'): context.start(sha='bad')
    context.definition['exec_script']['sha256'] = '0' * 64
    with pytest.raises(node.Refused, match='sealed copy'): context.start()
    assert not list(node.UNIT_STATE.rglob('*.exec'))


@pytest.mark.parametrize('target', ['spec', 'script', 'stage'])
@pytest.mark.parametrize('ancestor', [False, True])
def test_input_symlinks_refused(context, target, ancestor):
    c = context
    real = c.work / 'real'
    real.mkdir()
    (real / 'input').write_bytes((c.work / 'start.sh').read_bytes())
    link = c.work / 'link'
    link.symlink_to(real if ancestor else real / 'input')
    path = str(link / 'input' if ancestor else link)
    if target == 'script':
        c.definition['exec_script']['path'] = path
        call = c.start
    elif target == 'stage':
        c.definition['stage'] = [{'src': path, 'sha256': digest((real / 'input').read_bytes()),
                                  'dest': str(c.out / 'dest'), 'mode': '0644'}]
        call = c.start
    else:
        # Spec paths reject a symlinked ancestor before opening it.
        call = lambda: node.unit_start(SimpleNamespace(lease_id=LEASE, spec=path, spec_sha256='0' * 64), c.cfg)
    with pytest.raises(node.Refused): call()
    assert not c.calls


def test_spec_final_symlink_and_file_outside_workdir(context):
    c = context
    outside = c.tmp / 'outside.json'
    outside.write_text(json.dumps(c.definition))
    link = c.work / 'spec-link'
    link.symlink_to(outside)
    linked_dir = c.work / 'linked-dir'
    linked_dir.symlink_to(c.tmp)
    for path in (outside, link, linked_dir / 'outside.json'):
        with pytest.raises(node.Refused):
            node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(path), spec_sha256=digest(outside.read_bytes())), c.cfg)
    # A real, matching spec reached through a parent component is refused for its path alone.
    (c.work / 'inputs').mkdir()
    data = json.dumps(c.definition).encode()
    (c.work / 'spec.json').write_bytes(data)
    with pytest.raises(node.Refused, match='parent components'):
        node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(c.work) + '/inputs/../spec.json',
                                        spec_sha256=digest(data)), c.cfg)
    with pytest.raises(node.Refused, match='inside the lease workdir'):
        node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(c.work), spec_sha256=digest(data)), c.cfg)
    assert node.load(LEASE).get('units', []) == []


def test_spec_may_live_in_a_workdir_subdirectory(context):
    c = context
    nested = c.work / 'inputs' / 'specs'
    nested.mkdir(parents=True)
    data = json.dumps(c.definition).encode()
    (nested / 'spec.json').write_bytes(data)
    with pytest.raises(node.Refused):
        node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(nested / 'spec.json'),
                                        spec_sha256='0' * 64), c.cfg)
    assert node.load(LEASE).get('units', []) == []
    result = node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(nested / 'spec.json'),
                                             spec_sha256=digest(data)), c.cfg)
    assert result['name'] == c.definition['name']


def test_mkdir_stage_and_named_reads(context):
    c = context
    run_dir = c.out / 'run'
    data = b'approved file\n'
    (c.work / 'source').write_bytes(data)
    c.definition.update(mkdirs=[str(run_dir)], working_directory=str(run_dir),
                        stage=[{'src': str(c.work / 'source'), 'sha256': digest(data),
                                'dest': str(run_dir / 'input'), 'mode': '0640'}])
    c.start()
    assert stat.S_IMODE(run_dir.stat().st_mode) == 0o750
    assert stat.S_IMODE((run_dir / 'input').stat().st_mode) == 0o640
    assert node.unit_read(LEASE, c.cfg, str(run_dir / 'input')) == data
    assert c.users[-1][0] == 'unit-user'
    archive = node.unit_read(LEASE, c.cfg, str(run_dir), 64 * 1024 ** 2, tar=True)
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        assert tar.getnames() == ['input']
        assert tar.extractfile('input').read() == data
    (c.out / 'unrelated').write_text('not declared')
    for path in (c.out / 'unrelated', c.out, c.tmp / 'outside'):
        with pytest.raises(node.Refused, match='declared output trees'):
            node.unit_read(LEASE, c.cfg, str(path))


@pytest.mark.parametrize('mode', ['0600', '0640', '0644', '0750', '0755', 0o600, 0o755])
def test_supported_stage_modes(context, mode):
    c = context
    source = c.work / 'source'
    source.write_text('pinned')
    c.definition['stage'] = [{'src': str(source), 'sha256': digest(source.read_bytes()),
                              'dest': str(c.out / 'staged'), 'mode': mode}]
    c.start()
    assert stat.S_IMODE((c.out / 'staged').stat().st_mode) == node.stage_mode(mode)


@pytest.mark.parametrize('change,reason', [({'mode': '0777'}, 'stage mode'),
    ({'dest': '/etc/file'}, 'output_roots'), ({'src': '/etc/passwd'}, 'workdir'),
    ({'sha256': 'bad'}, 'digest'), ({'extra': 1}, 'stage keys')])
def test_stage_refusals(context, change, reason):
    c = context
    stage = {'src': str(c.work / 'start.sh'), 'sha256': c.definition['exec_script']['sha256'],
             'dest': str(c.out / 'staged'), 'mode': '0600'}
    c.definition['stage'] = [{**stage, **change}]
    with pytest.raises(node.Refused, match=reason): c.start()


def test_stage_sha_checked_after_write(context, monkeypatch):
    c = context
    c.definition['stage'] = [{'src': str(c.work / 'start.sh'), 'sha256': c.definition['exec_script']['sha256'],
                              'dest': str(c.out / 'bad-copy'), 'mode': '0644'}]
    monkeypatch.setattr(node, 'UNIT_IO', node.UNIT_IO.replace('stream.write(data);', "stream.write(data + b'x');"))
    with pytest.raises(node.Refused, match='after write'): c.start()
    assert (c.out / 'bad-copy').exists()
    assert not c.calls and node.load(LEASE)['units'][0]['state'] == 'preparing'


@pytest.mark.parametrize('kind', ['directory-exists', 'stage-exists', 'stage-symlink', 'stage-ancestor',
                                   'stdout-symlink', 'stderr-symlink', 'cwd-symlink'])
def test_output_path_attacks_and_exclusive_creation(context, kind):
    c = context
    outside = c.tmp / 'outside'
    outside.mkdir()
    victim = outside / 'victim'
    victim.write_text('keep')
    if kind == 'directory-exists': c.definition['mkdirs'] = [str(c.out)]
    elif kind.startswith('stage'):
        dest = c.out / 'staged'
        if kind == 'stage-exists': dest.write_text('keep')
        elif kind == 'stage-symlink': dest.symlink_to(victim)
        else:
            link = c.out / 'link'
            link.symlink_to(outside)
            dest = link / 'victim'
        c.definition['stage'] = [{'src': str(c.work / 'start.sh'),
            'sha256': c.definition['exec_script']['sha256'], 'dest': str(dest), 'mode': '0644'}]
    else:
        key = {'stdout-symlink': 'stdout', 'stderr-symlink': 'stderr', 'cwd-symlink': 'working_directory'}[kind]
        link = c.out / 'link'
        link.symlink_to(outside if key == 'working_directory' else victim)
        c.definition[key] = str(link)
    with pytest.raises(node.Refused): c.start()
    assert victim.read_text() == 'keep'
    assert not c.calls


@pytest.mark.parametrize('ancestor', [False, True])
def test_read_and_tar_refuse_symlinks(context, ancestor):
    c = context
    c.definition['mkdirs'] = [str(c.out / 'run')]
    c.start()
    external = c.tmp / 'external'
    external.mkdir()
    (external / 'secret').write_text('outside')
    link = c.out / 'run' / 'link'
    link.symlink_to(external if ancestor else external / 'secret')
    with pytest.raises(node.Refused):
        node.unit_read(LEASE, c.cfg, str(link / 'secret' if ancestor else link))
    with pytest.raises(node.Refused):
        node.unit_read(LEASE, c.cfg, str(c.out / 'run'), 64 * 1024 ** 2, tar=True)


def test_read_limits_and_tar_limit(context):
    c = context
    c.definition['mkdirs'] = [str(c.out / 'run')]
    c.start()
    path = c.out / 'run' / 'file'
    path.write_bytes(b'x' * 4096)
    # A file over max-bytes is refused with its size, never silently cut (Phase 2 #40).
    with pytest.raises(node.Refused, match='file exceeds byte limit: 4096 bytes, limit 7'):
        node.unit_read(LEASE, c.cfg, str(path), 7)
    assert node.unit_read(LEASE, c.cfg, str(path), 4096) == b'x' * 4096
    for limit in (0, -1, True, 4 * 1024 ** 2 + 1):
        with pytest.raises(node.Refused, match='max-bytes'): node.unit_read(LEASE, c.cfg, str(path), limit)
    with pytest.raises(node.Refused, match='tar exceeds'):
        node.unit_read(LEASE, c.cfg, str(c.out / 'run'), 1024, tar=True)
    with pytest.raises(node.Refused, match='max-bytes'):
        node.unit_read(LEASE, c.cfg, str(c.out / 'run'), 64 * 1024 ** 2 + 1, tar=True)


def test_read_range_pages_a_file(context):
    c = context
    c.definition['mkdirs'] = [str(c.out / 'run')]
    c.start()
    path = c.out / 'run' / 'file'
    payload = bytes(range(256)) * 16  # 4096 bytes, position-dependent content
    path.write_bytes(payload)
    assert node.unit_read_range(LEASE, c.cfg, str(path), 1000, 0) == (payload[:1000], True)
    assert node.unit_read_range(LEASE, c.cfg, str(path), 1000, 3000) == (payload[3000:4000], True)
    assert node.unit_read_range(LEASE, c.cfg, str(path), 1000, 3096) == (payload[3096:], False)
    assert node.unit_read_range(LEASE, c.cfg, str(path), 4096, 0) == (payload, False)
    assert node.unit_read_range(LEASE, c.cfg, str(path), 1000, 9999) == (b'', False)
    pages, offset, more = [], 0, True
    while more:
        data, more = node.unit_read_range(LEASE, c.cfg, str(path), 1500, offset)
        pages.append(data); offset += len(data)
    assert b''.join(pages) == payload
    for offset in (-1, True, '0'):
        with pytest.raises(node.Refused, match='offset'):
            node.unit_read_range(LEASE, c.cfg, str(path), 1000, offset)
    with pytest.raises(node.Refused, match='max-bytes'):
        node.unit_read_range(LEASE, c.cfg, str(path), 4 * 1024 ** 2 + 1, 0)


def test_unit_cap_names_and_uncertain_start_consume_capacity(context, monkeypatch):
    c = context
    c.cfg['unit']['max_units_per_lease'] = 2
    c.start()
    with pytest.raises(node.Refused, match='already recorded'): c.start()
    c.definition['name'] = 'sampler'
    c.definition['mkdirs'] = [str(c.out / 'sampler')]
    c.definition['working_directory'] = str(c.out / 'sampler')
    c.definition['stdout'] = str(c.out / 'sampler.out')
    c.definition['stderr'] = str(c.out / 'sampler.err')
    def fail(*args, **kwargs):
        if args[0] == '/usr/bin/systemctl': return 'inactive'
        raise subprocess.CalledProcessError(1, args)
    monkeypatch.setattr(node, 'run', fail)
    with pytest.raises(node.Refused, match='reservation retained'): c.start()
    assert len(node.load(LEASE)['units']) == 2
    c.definition['name'] = 'third'
    with pytest.raises(node.Refused, match='max_units_per_lease'): c.start()


def test_status_has_only_allowlisted_fields_and_memory_counters(context, monkeypatch):
    c = context
    c.start()
    entry = node.load(LEASE)['units'][0]
    group = '/' + node.unit(LEASE) + '/' + entry['unit']
    directory = node.CGROUP / group.lstrip('/')
    directory.mkdir(parents=True)
    (directory / 'memory.stat').write_text('anon 123\nfile 456\n')
    (directory / 'memory.events').write_text('oom 0\noom_kill 0\n')
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: '\n'.join(
        [key + '=0' for key in node.UNIT_FIELDS] + ['ControlGroup=' + group, 'Environment=SECRET=never']))
    result = node.unit_status(LEASE, c.cfg, 'run')['units'][0]
    assert result['memory.stat'] == {'anon': 123, 'file': 456}
    assert result['memory.events']['oom'] == 0
    assert set(result) == {'name', 'unit', 'network', 'memory.stat', 'memory.events', *node.UNIT_FIELDS}
    assert result['network'] == 'host' and result['PrivateNetwork'] == '0'
    # A collected transient unit reads back systemd's default PrivateNetwork=no; report it as unknown.
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: 'LoadState=not-found\nPrivateNetwork=no\nControlGroup=')
    gone = node.unit_status(LEASE, c.cfg, 'run')['units'][0]
    assert gone['PrivateNetwork'] == '' and gone['network'] == 'host'
    assert 'SECRET' not in json.dumps(result)
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: 'ControlGroup=/system.slice/unrelated.service')
    with pytest.raises(node.Refused, match='outside the lease'): node.unit_status(LEASE, c.cfg)


def test_stop_only_recorded_units(context):
    c = context
    c.start()
    for action in (node.unit_status, node.unit_stop):
        with pytest.raises(node.Refused, match='not recorded'): action(LEASE, c.cfg, 'foreign.service')
    assert node.unit_stop(LEASE, c.cfg, 'run')['stopped']
    assert ('/usr/bin/systemctl', 'stop', node.service_unit(LEASE, 'run')) in c.calls
    assert ('/usr/bin/systemctl', 'reset-failed', node.service_unit(LEASE, 'run')) in c.calls


def test_release_and_reap_stop_slice_and_remove_copies(context, monkeypatch):
    c = context
    c.start()
    monkeypatch.setattr(node, 'last_run_detail', lambda *args: {})
    monkeypatch.setattr(node, 'refresh_retained_owner', lambda *args: None)
    monkeypatch.setattr(node, 'inspect_checkout', lambda *args: {'logical_bytes': 0, 'retained_entries': []})
    monkeypatch.setattr(node, 'cleanup_checkout', lambda ident, cfg: node.load_cleanup(ident)['result'])
    row = node.load(LEASE)
    row['expires'] = 999
    node.save(LEASE, row)
    result = node.reap(c.cfg)
    assert not result['failed'] and result['released'][0]['released']
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) in c.calls
    assert not (node.UNIT_STATE / LEASE).exists()
    assert node.load(LEASE) is None
    assert node.load_cleanup(LEASE)['row']['units']


def test_probe_refuses_recorded_unit_residue(context, monkeypatch):
    c = context
    c.start()
    row = node.load(LEASE)
    node.save_cleanup(LEASE, {'row': row, 'result': {'released': True}})
    node.record_path(LEASE).unlink()
    def show(*args):
        active = args[2].endswith('.service')
        return 'LoadState=loaded\nActiveState=' + ('active' if active else 'inactive') + '\nControlGroup='
    monkeypatch.setattr(node, 'run', show)
    with pytest.raises(node.Refused, match='recorded lease unit'): node.probe(LEASE)
    monkeypatch.setattr(node, 'run', lambda *args: 'LoadState=loaded\nActiveState=inactive\nControlGroup=')
    assert node.probe(LEASE)['exists'] is False


@pytest.mark.parametrize('change,reason', [({'user': ''}, 'unit.user'), ({'user': None}, 'unit.user'),
    ({'max_units_per_lease': 0}, 'max_units_per_lease'), ({'max_units_per_lease': True}, 'max_units_per_lease'),
    ({'output_roots': ['relative']}, 'absolute path'), ({'output_roots': ['/data', '/data']}, 'duplicate'),
    ({'output_roots': ['/data/../etc']}, 'absolute path'), ({'extra': 1}, 'configuration keys')])
def test_unit_config_refusals(context, change, reason):
    cfg = {'user': 'lease-user', 'unit': {**context.cfg['unit'], **change}}
    with pytest.raises(node.Refused, match=reason): node.unit_config(cfg)


def test_missing_account_and_root_account(context, monkeypatch):
    def missing(name): raise KeyError(name)
    monkeypatch.setattr(node.pwd, 'getpwnam', missing)
    with pytest.raises(node.Refused, match='does not exist'): node.unit_config(context.cfg)
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda name: SimpleNamespace(pw_uid=0))
    with pytest.raises(node.Refused, match='must not be root'): node.unit_config(context.cfg)


@pytest.mark.parametrize('attack', ['outside', 'mode', 'owner', 'symlink', 'ancestor-symlink', 'directory'])
def test_credential_path_mode_owner_and_type(context, monkeypatch, attack):
    c = context
    root = c.tmp / 'credentials'
    root.mkdir()
    path = root / 'dummy.env'
    path.write_text('DUMMY=never-returned\n')
    path.chmod(0o600)
    monkeypatch.setattr(node, 'CREDENTIAL_ROOT', root)
    fstat = os.fstat
    def owned(fd):
        result = fstat(fd)
        if result.st_ino == path.stat().st_ino:
            fields = list(result); fields[4] = 1 if attack == 'owner' else 0
            return os.stat_result(fields)
        return result
    monkeypatch.setattr(node.os, 'fstat', owned)
    credential = path
    if attack == 'outside': credential = c.tmp / 'elsewhere'
    elif attack == 'mode': path.chmod(0o640)
    elif attack == 'symlink':
        credential = root / 'link'; credential.symlink_to(path)
    elif attack == 'ancestor-symlink':
        link = root / 'link'; link.symlink_to(root)
        credential = link / path.name
    elif attack == 'directory': credential = root / 'directory'; credential.mkdir()
    c.cfg['unit']['credentials'] = {'dummy': str(credential)}
    with pytest.raises(node.Refused, match='credential'): node.unit_config(c.cfg)


def test_credential_passed_only_as_environmentfile(context, monkeypatch):
    c = context
    root = c.tmp / 'credentials'
    root.mkdir()
    credential = root / 'dummy.env'
    credential.write_text('DUMMY=never-returned')
    credential.chmod(0o600)
    monkeypatch.setattr(node, 'CREDENTIAL_ROOT', root)
    original = os.fstat
    def owned(fd):
        info = original(fd)
        if info.st_ino == credential.stat().st_ino:
            fields = list(info); fields[4] = 0
            return os.stat_result(fields)
        return info
    monkeypatch.setattr(node.os, 'fstat', owned)
    c.cfg['unit']['credentials'] = {'dummy': str(credential)}
    c.definition['credential'] = 'dummy'
    result = c.start()
    assert '--property=EnvironmentFile=' + str(credential) in c.calls[-1]
    assert 'never-returned' not in json.dumps(result) + node.LOG.read_text() + repr(c.calls)


def test_unit_io_drops_privileges_and_hides_payload_on_error(monkeypatch):
    calls = []
    def failed(argv, **kwargs):
        calls.append((argv, kwargs))
        return REAL_POPEN(['/usr/bin/python3', '-c',
                           "import sys; sys.stderr.write('RuntimeError: safe reason\\n'); sys.exit(1)"], **kwargs)
    monkeypatch.setattr(node.subprocess, 'Popen', failed)
    monkeypatch.setattr(node, 'stop_helper_scope', lambda scope: None)
    with pytest.raises(node.Refused, match='safe reason') as error:
        REAL_IO('unit-user', {'op': 'stage', 'data': 'private file bytes'}, scope_slice=node.unit(LEASE))
    pos = calls[0][0].index('/usr/sbin/runuser')
    assert calls[0][0][pos:pos + 5] == ['/usr/sbin/runuser', '-u', 'unit-user', '--', '/usr/bin/python3']
    assert calls[0][0][0] == '/usr/bin/systemd-run'
    assert '--property=MemoryMax=' + str(node.UNIT_HELPER_MEMORY) in calls[0][0]
    assert '--property=TasksMax=' + str(node.UNIT_HELPER_TASKS) in calls[0][0]
    assert '--slice=' + node.unit(LEASE) in calls[0][0]
    assert calls[0][1]['start_new_session'] is True
    assert 'private file bytes' not in str(error.value)


def test_unit_parser_has_four_narrow_actions():
    for action in ('unit-status', 'unit-stop'):
        parsed = node.parser().parse_args([action, '--lease-id', LEASE, '--name', 'run'])
        assert parsed.name == 'run'
    parsed = node.parser().parse_args(['unit-read', '--lease-id', LEASE, '--tar', '/data/run'])
    assert parsed.tar == '/data/run'


@pytest.mark.parametrize('target', ['spec', 'script', 'stage', 'read', 'stdout'])
@pytest.mark.parametrize('kind', ['directory', 'fifo'])
def test_nonregular_paths_refused_without_blocking(context, target, kind):
    c = context
    path = (c.out if target in ('read', 'stdout') else c.work) / 'special'
    if target == 'read':
        c.start()
        path = c.out / 'stdout'
        path.unlink()
    if kind == 'directory': path.mkdir()
    else: os.mkfifo(path)
    if target == 'spec':
        action = lambda: node.unit_start(SimpleNamespace(lease_id=LEASE, spec=str(path), spec_sha256='0' * 64), c.cfg)
    elif target == 'script':
        c.definition['exec_script']['path'] = str(path)
        action = c.start
    elif target == 'stage':
        c.definition['stage'] = [{'src': str(path), 'sha256': '0' * 64, 'dest': str(c.out / 'dest'), 'mode': '0600'}]
        action = c.start
    elif target == 'stdout':
        c.definition['stdout'] = str(path)
        action = c.start
    else:
        action = lambda: node.unit_read(LEASE, c.cfg, str(path))
    with pytest.raises(node.Refused): action()


def test_pinned_outputs_and_sealed_script_survive_path_swap(context, monkeypatch):
    c = context
    victim = c.tmp / 'victim'
    victim.write_text('keep')
    def systemd(*args, **kwargs):
        if args[0] == '/usr/bin/systemctl': return 'inactive'
        stdout = c.out / 'stdout'
        stdout.rename(c.out / 'original-stdout')
        stdout.symlink_to(victim)
        (c.work / 'start.sh').write_text('changed after review')
        path = next(arg.split('append:', 1)[1] for arg in args if arg.startswith('--property=StandardOutput='))
        with open(path, 'a') as stream: stream.write('safe output')
        cwd = next(arg.split('=', 2)[2] for arg in args if arg.startswith('--property=WorkingDirectory='))
        assert node.Path(cwd).resolve() == c.out / 'run'
        staged = node.Path(args[args.index('--') + 1])
        assert staged.read_text().startswith('#!/bin/sh')
    monkeypatch.setattr(node, 'run', systemd)
    c.start()
    assert victim.read_text() == 'keep'
    assert (c.out / 'original-stdout').read_text() == 'safe output'


def test_systemd_start_failure_does_not_echo_environment(context, monkeypatch):
    c = context
    c.definition['environment'] = {'RUN_VALUE': 'private-value'}
    def fail(*args, **kwargs):
        if args[0] == '/usr/bin/systemctl': return 'inactive'
        raise subprocess.CalledProcessError(1, args, stderr='private-value')
    monkeypatch.setattr(node, 'run', fail)
    with pytest.raises(node.Refused) as error: c.start()
    assert 'private-value' not in str(error.value)
    assert 'private-value' not in node.LOG.read_text()
    assert node.load(LEASE)['units']


def test_sanitized_systemd_diagnostics_are_bounded_and_never_include_values():
    exc = subprocess.CalledProcessError(1, ['secret-command'], stderr=(
        'Unknown assignment: Environment=SUPER_SECRET=hidden\n'
        'Unknown assignment: SECRETIDENTIFIER=hidden\n'
        'Failed to parse EnvironmentFile=/root/credential=secret\n'
        'Failed to start transient service unit: Cannot set property JobTimeoutUSec, or unknown property.\n'
        'Failed to start transient service unit: secret data follows\n' + 'hidden' * 2000))
    result = node.sanitized_systemd_failure(exc)
    assert result['exit_status'] == 1
    assert 'Unknown assignment: Environment=<redacted>' in result['stderr']
    assert 'Failed to parse EnvironmentFile=<redacted>' in result['stderr']
    assert 'Cannot set property JobTimeoutUSec' in result['stderr']
    assert 'Failed to start transient service unit' in result['stderr']
    assert all(value not in result['stderr'] for value in ('SUPER_SECRET', 'SECRETIDENTIFIER', 'hidden', '/root/credential', 'secret data'))
    assert len(result['stderr']) <= 2048


def test_unpinned_lease_refuses_unit_cpu_override(context):
    c = context
    node.save(LEASE, {**c.row, 'pin': None})
    c.definition['allowed_cpus'] = '2'
    with pytest.raises(node.Refused, match='subset'): c.start()


@pytest.mark.parametrize('access', ['os.O_RDONLY', 'os.O_PATH'])
def test_output_holder_cannot_send_readonly_or_opath_descriptors(context, monkeypatch, access):
    c = context
    victim = c.out / 'readonly'
    victim.write_text('keep')
    code = '''import array,json,os,socket,sys
json.loads(sys.argv[2])
fds = [os.open(%r, os.O_RDONLY|os.O_DIRECTORY), os.open(%r, %s), os.open(%r, %s), os.open(%r, os.O_RDONLY|os.O_DIRECTORY)]
with socket.socket(fileno=int(sys.argv[1])) as sock:
    sock.sendmsg([json.dumps({'count': 4}).encode()], [(socket.SOL_SOCKET,socket.SCM_RIGHTS,array.array('i',fds))])
    sock.recv(1)
''' % (str(c.out), str(victim), access, str(victim), access, str(c.out))
    monkeypatch.setattr(node, 'UNIT_IO', code)
    with pytest.raises(node.Refused, match='already be writable|already exists'):
        node.unit_outputs('unit-user', c.definition, scope_slice=node.unit(LEASE))
    assert victim.read_text() == 'keep'


@pytest.mark.parametrize('action', ['io', 'outputs'])
def test_stopped_helpers_are_killed_on_hard_deadline(context, monkeypatch, action):
    c = context
    processes = []
    launch = node.subprocess.Popen
    def capture(argv, **kwargs):
        process = launch(argv, **kwargs)
        processes.append(process)
        assert kwargs['start_new_session'] is True
        return process
    monkeypatch.setattr(node.subprocess, 'Popen', capture)
    monkeypatch.setattr(node, 'UNIT_IO', 'import os,signal; os.kill(os.getpid(), signal.SIGSTOP)')
    monkeypatch.setattr(node, 'UNIT_IO_TIMEOUT', .2)
    monkeypatch.setattr(node, 'UNIT_OUTPUT_TIMEOUT', .2)
    with pytest.raises(node.Refused, match='hard timeout'):
        if action == 'io': REAL_IO('unit-user', {'op': 'read', 'path': str(c.work / 'start.sh'), 'limit': 1024}, scope_slice=node.unit(LEASE))
        else: node.unit_outputs('unit-user', c.definition, scope_slice=node.unit(LEASE))
    assert processes[0].returncode == -signal.SIGKILL


@pytest.mark.parametrize('key', ['NoNewPrivileges', 'RestrictSUIDSGID', 'InaccessiblePaths', 'UnsetEnvironment'])
def test_spec_cannot_override_unit_confinement(context, key):
    with pytest.raises(node.Refused, match='spec keys'):
        context.start({**context.definition, key: 'no'})


def test_runtime_bus_environment_is_unset_even_if_spec_supplies_it(context):
    c = context
    c.definition['environment'] = {'XDG_RUNTIME_DIR': '/run/user/1001',
                                  'DBUS_SESSION_BUS_ADDRESS': 'unix:path=/some/other/bus'}
    c.start()
    assert '--property=UnsetEnvironment=XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS' in c.calls[-1]


@pytest.mark.parametrize('more', [False, True])
def test_unit_read_unlocks_before_writing_to_a_slow_caller(context, monkeypatch, capsys, more):
    """more=True: a whole read over max-bytes still writes its first bytes, then says
    TRUNCATED on stderr and exits 4, never silently (Phase 2 #40)."""
    c = context
    state = node.STATE
    class RootOwnedState:
        def mkdir(self, **kwargs): return state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return state / name
    reader_state = c.tmp / 'reader-state'
    reader_state.mkdir()
    class RootOwnedReaderState:
        def mkdir(self, **kwargs): return reader_state.mkdir(**kwargs)
        def lstat(self): return SimpleNamespace(st_uid=0, st_mode=0o700)
        def is_symlink(self): return False
        def __truediv__(self, name): return reader_state / name
        def iterdir(self): return reader_state.iterdir()
    class SlowOutput:
        @property
        def buffer(self): return self
        def write(self, data):
            with (state / '.lock').open('w') as another:
                fcntl.flock(another, fcntl.LOCK_EX | fcntl.LOCK_NB)
            assert data == b'bounded output'
        def flush(self): pass
    monkeypatch.setattr(node, 'STATE', RootOwnedState())
    monkeypatch.setattr(node, 'UNIT_STATE', RootOwnedState())
    monkeypatch.setattr(node, 'READER_STATE', RootOwnedReaderState())
    monkeypatch.setattr(node, 'config', lambda **kwargs: c.cfg)
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.sys, 'argv', ['cm-lease', 'unit-read', '--lease-id', LEASE, '--path', str(c.out / 'stdout')])
    monkeypatch.setattr(node.sys, 'stdout', SlowOutput())
    monkeypatch.setattr(node, 'authorize_unit_read', lambda *args: None)
    def read(*args):
        with (state / '.lock').open('w') as another, pytest.raises(BlockingIOError):
            fcntl.flock(another, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return b'bounded output'
    monkeypatch.setattr(node, 'unit_read_range', lambda *args: (read(*args), more))
    if not more:
        node.main()
        assert 'TRUNCATED' not in capsys.readouterr().err
        return
    with pytest.raises(SystemExit) as exc:
        node.main()
    assert exc.value.code == 4
    assert 'unit-read TRUNCATED: returned the first 14 bytes' in capsys.readouterr().err


def test_service_name_uses_entire_lease_uuid():
    other = '21da6f57-0000-4000-8000-000000000001'
    assert node.service_unit(LEASE, 'run') != node.service_unit(other, 'run')
    assert '21da6f570d544e75a19d4a9faab79aaa' in node.service_unit(LEASE, 'run')


@pytest.mark.parametrize('attack', ['record', 'slice'])
def test_stop_checks_recorded_identity_and_actual_slice(context, monkeypatch, attack):
    c = context
    c.start()
    row = node.load(LEASE)
    if attack == 'record':
        row['units'][0]['unit'] = node.service_unit('21da6f57-0000-4000-8000-000000000001', 'run')
        node.save(LEASE, row)
    else:
        monkeypatch.setattr(node, 'run', lambda *args, **kwargs: 'LoadState=loaded\nSlice=foreign.slice')
    c.calls.clear()
    with pytest.raises(node.Refused, match='recorded unit'): node.unit_stop(LEASE, c.cfg, 'run')
    assert not any(args[:2] == ('/usr/bin/systemctl', 'stop') for args in c.calls)


@pytest.mark.parametrize('credential', [None, {'broken': '/outside/credentials'},
    {'broken': '/etc/cm-lease/credentials/missing.env'}])
def test_bad_credentials_do_not_block_config_or_unit_recovery(context, monkeypatch, credential):
    c = context
    c.start()
    c.cfg['unit']['credentials'] = credential
    # Exercise the production config loader's recovery-friendly validation.
    c.cfg.update(max_slots=8, cpus_per_slot=2, mem_gb_per_slot=16, max_duration_seconds=3600)
    monkeypatch.setattr(node, 'CONFIG', SimpleNamespace(
        lstat=lambda: SimpleNamespace(st_uid=0, st_mode=0o600), is_file=lambda: True,
        is_symlink=lambda: False, read_text=lambda: json.dumps(c.cfg)))
    loaded = node.config()
    assert node.unit_stop(LEASE, loaded, 'run')['stopped']
    assert node.unit_status(LEASE, loaded)['units']
    assert node.unit_read(LEASE, loaded, str(c.out / 'stdout')) == b''
    assert node.probe(LEASE)['exists'] is True
    c.definition['name'] = 'second'
    with pytest.raises(node.Refused, match='credential'): c.start()
    # Release/reap must reach slice stop even with the broken credential config.
    monkeypatch.setattr(node, 'cleanup_checkout', lambda ident, cfg: node.load_cleanup(ident)['result'])
    row = node.load(LEASE)
    row['expires'] = 999
    node.save(LEASE, row)
    assert node.reap(loaded)['released'][0]['released']
    assert ('/usr/bin/systemctl', 'stop', node.unit(LEASE)) in c.calls


@pytest.mark.parametrize('group', ['sudo', 'google-sudoers', 'lxd', 'adm', 'docker'])
def test_privileged_groups_refused(context, monkeypatch, group):
    monkeypatch.setattr(node.grp, 'getgrgid', lambda gid: SimpleNamespace(gr_name=group))
    with pytest.raises(node.Refused, match='privileged group'): node.unit_config(context.cfg)


def test_lucas_and_lease_uid_alias_refused(context, monkeypatch):
    context.cfg['unit']['user'] = 'lucas'
    with pytest.raises(node.Refused, match='lucas'): node.unit_config(context.cfg)
    context.cfg['unit']['user'] = 'unit-user'
    monkeypatch.setattr(node.pwd, 'getpwnam', lambda name: SimpleNamespace(
        pw_uid=99999 if name == 'lucas' else os.getuid(), pw_gid=1002, pw_dir=str(context.tmp / 'unit-home')))
    with pytest.raises(node.Refused, match='dedicated'): node.unit_config(context.cfg)


def test_sudo_linger_runtime_and_active_manager_refused(context, monkeypatch):
    c = context
    monkeypatch.setattr(node, 'user_has_nopasswd_sudo', lambda *args: True)
    with pytest.raises(node.Refused, match='NOPASSWD'): node.unit_config(c.cfg)
    monkeypatch.setattr(node, 'user_has_nopasswd_sudo', lambda *args: False)
    node.LINGER_ROOT.mkdir()
    (node.LINGER_ROOT / 'unit-user').touch()
    with pytest.raises(node.Refused, match='linger'): node.unit_config(c.cfg)
    (node.LINGER_ROOT / 'unit-user').unlink()
    node.USER_RUNTIME_ROOT.mkdir()
    (node.USER_RUNTIME_ROOT / str(os.getuid())).mkdir()
    with pytest.raises(node.Refused, match='runtime directory'): node.unit_config(c.cfg)
    (node.USER_RUNTIME_ROOT / str(os.getuid())).rmdir()
    monkeypatch.setattr(node, 'run', lambda *args, **kwargs: 'active')
    with pytest.raises(node.Refused, match='user manager'): node.unit_config(c.cfg)


def test_unsafe_home_and_output_root_modes_refused(context):
    c = context
    home = c.tmp / 'unit-home'
    home.chmod(0o770)
    with pytest.raises(node.Refused, match='home must be private'): node.unit_config(c.cfg)
    home.chmod(0o700)
    c.out.chmod(0o750)
    with pytest.raises(node.Refused, match='output root must be'): node.unit_config(c.cfg)


def test_output_location_and_writable_ancestors_refused(context):
    for path in ('/home/lucas/data', '/home/other/data', '/run/user/1234'):
        with pytest.raises(node.Refused, match='output roots'): REAL_CHECK_LOCATION(node.Path(path))
    unsafe = context.tmp / 'unsafe'
    unsafe.mkdir(mode=0o777)
    unsafe.chmod(0o777)
    with pytest.raises(node.Refused, match='writable'): REAL_CHECK_PATH(unsafe, os.getuid())


@pytest.mark.parametrize('which', ['stdout', 'stderr'])
def test_parent_limits_chatty_helper_output(context, monkeypatch, which):
    monkeypatch.setattr(node, 'UNIT_IO', "import os; os.write(" + ('1' if which == 'stdout' else '2') + ", b'x' * 4096)")
    monkeypatch.setattr(node, 'UNIT_HELPER_OUTPUT_CAP', 128)
    monkeypatch.setattr(node, 'UNIT_HELPER_STDERR_CAP', 128)
    with pytest.raises(node.Refused, match='byte cap'):
        REAL_IO('unit-user', {'op': 'read', 'path': str(context.work / 'start.sh'), 'limit': 128}, scope_slice=node.unit(LEASE))


def test_large_stdin_to_stopped_helper_times_out(context, monkeypatch):
    monkeypatch.setattr(node, 'UNIT_IO', 'import os,signal; os.kill(os.getpid(), signal.SIGSTOP)')
    monkeypatch.setattr(node, 'UNIT_IO_TIMEOUT', .2)
    with pytest.raises(node.Refused, match='hard timeout'):
        REAL_IO('unit-user', {'op': 'stage', 'data': 'x' * 500000}, scope_slice=node.unit(LEASE))


def test_stage_count_and_aggregate_limits(context, monkeypatch):
    c = context
    item = {'src': str(c.work / 'start.sh'), 'sha256': c.definition['exec_script']['sha256'],
            'dest': str(c.out / 'staged'), 'mode': '0600'}
    c.definition['stage'] = [item] * (node.UNIT_MAX_STAGE_ENTRIES + 1)
    with pytest.raises(node.Refused, match='entry limit'): c.start()
    c.definition['stage'] = [item]
    monkeypatch.setattr(node, 'UNIT_MAX_STAGE_BYTES', 3)
    with pytest.raises(node.Refused, match='exceeds byte limit|aggregate stage'): c.start()
    assert not (c.out / 'staged').exists()


def test_read_rejects_replaced_declared_tree_and_hardlinks(context):
    c = context
    c.start()
    run = c.out / 'run'
    file = run / 'result'
    file.write_text('approved')
    assert node.unit_read(LEASE, c.cfg, str(file)) == b'approved'
    os.link(file, run / 'alias')
    with pytest.raises(node.Refused, match='regular file'): node.unit_read(LEASE, c.cfg, str(file))
    (run / 'alias').unlink()
    run.rename(c.out / 'original')
    run.mkdir()
    (run / 'result').write_text('replacement')
    with pytest.raises(node.Refused, match='identity changed'): node.unit_read(LEASE, c.cfg, str(run / 'result'))


def test_preflight_reports_valid_config_and_never_credential_contents(context):
    c = context
    result = node.unit_preflight(c.cfg)
    assert result == {'enabled': True, 'user': 'unit-user', 'output_roots': [str(c.out)],
                      'credential_names': [], 'sandbox_ready': True, 'network_none_supported': True}
    c.cfg['unit']['user'] = ''
    with pytest.raises(node.Refused, match='unit.user is required'):
        node.unit_preflight(c.cfg)
    with pytest.raises(node.Refused, match='unit.user is required'):
        c.start()
    parsed = node.parser().parse_args(['unit-preflight'])
    assert parsed.action == 'unit-preflight'


def test_unit_config_refuses_systemd_older_than_249(context, monkeypatch):
    monkeypatch.setattr(node.os, 'geteuid', lambda: 0)
    monkeypatch.setattr(node.subprocess, 'run', lambda *args, **kwargs:
                        SimpleNamespace(stdout='systemd 248\n', returncode=0, stderr=''))
    with pytest.raises(node.Refused, match='requires systemd 249'):
        node.unit_config(context.cfg)


def test_output_roots_may_not_overlap(context):
    c = context
    c.cfg['unit']['output_roots'] = [str(c.out), str(c.out / 'nested')]
    with pytest.raises(node.Refused, match='must not overlap'): node.unit_config(c.cfg)


def test_sudo_policy_is_interpreted_by_sudo_and_fails_closed(monkeypatch):
    calls = []
    def query(argv, **kwargs):
        calls.append(argv)
        return SimpleNamespace(returncode=1, stdout='User cmunit is not allowed to run sudo on host.', stderr='')
    monkeypatch.setattr(node.subprocess, 'run', query)
    assert not node.user_has_nopasswd_sudo('cmunit', {'safe'})
    assert calls[0][:4] == ['/usr/bin/sudo', '-n', '-l', '-U']
    monkeypatch.setattr(node.subprocess, 'run', lambda *args, **kwargs:
                        SimpleNamespace(returncode=0, stdout='User cmunit is not allowed to run sudo on host.', stderr=''))
    assert not node.user_has_nopasswd_sudo('cmunit', {'safe'})
    monkeypatch.setattr(node.subprocess, 'run', lambda *args, **kwargs:
                        SimpleNamespace(returncode=0, stdout='User cmunit may run the following commands on host:\n (ALL) ALL', stderr=''))
    assert node.user_has_nopasswd_sudo('cmunit', {'safe'})
    monkeypatch.setattr(node.subprocess, 'run', lambda *args, **kwargs:
                        SimpleNamespace(returncode=0, stdout='(ALL) NOPASSWD: /usr/bin/id', stderr=''))
    assert node.user_has_nopasswd_sudo('cmunit', {'safe'})
    monkeypatch.setattr(node.subprocess, 'run', lambda *args, **kwargs:
                        SimpleNamespace(returncode=0, stdout='unrecognized output', stderr=''))
    with pytest.raises(node.Refused, match='cannot verify'): node.user_has_nopasswd_sudo('cmunit', {'safe'})
    monkeypatch.setattr(node.subprocess, 'run', lambda *args, **kwargs:
                        SimpleNamespace(returncode=1, stdout='', stderr='policy unavailable'))
    with pytest.raises(node.Refused, match='cannot verify'): node.user_has_nopasswd_sudo('cmunit', {'safe'})


def test_helper_scope_is_bounded_and_requires_a_lease():
    scope, argv = node.helper_command('unit-user', node.unit(LEASE), [])
    assert scope.startswith('cmlease-helper-') and scope.endswith('.scope')
    assert '--slice=' + node.unit(LEASE) in argv
    assert '--property=MemoryMax=' + str(node.UNIT_HELPER_MEMORY) in argv
    assert '--property=TasksMax=' + str(node.UNIT_HELPER_TASKS) in argv
    assert '--property=CPUQuota=200%' in argv
    assert '--property=MemorySwapMax=0' in argv
    for invalid in (None, '', 'system.slice', '../other.slice'):
        with pytest.raises(node.Refused, match='exact lease slice'):
            node.helper_command('unit-user', invalid, [])


def test_reap_only_cleans_orphan_mounts_after_probe(context, monkeypatch):
    c = context
    node.UNIT_STATE.mkdir(mode=0o711)
    active = node.UNIT_STATE / LEASE
    active.mkdir()
    other = '00000000-0000-4000-8000-000000000001'
    (node.UNIT_STATE / other).mkdir()
    calls = []
    monkeypatch.setattr(node, 'probe', lambda ident: calls.append(('probe', ident)))
    monkeypatch.setattr(node, 'clean_unit_scripts', lambda ident: calls.append(('clean', ident)))
    node.reap(c.cfg)
    assert calls == [('probe', other), ('clean', other)]


@pytest.mark.parametrize('state,slice_name', [('active', node.unit(LEASE)), ('failed', 'foreign.slice')])
def test_reset_rejects_live_or_foreign_units(context, monkeypatch, state, slice_name):
    calls = []
    def systemd(*args, **kwargs):
        calls.append(args)
        return 'LoadState=loaded\nActiveState=' + state + '\nControlGroup=\nSlice=' + slice_name
    monkeypatch.setattr(node, 'run', systemd)
    entry = {'name': 'run', 'unit': node.service_unit(LEASE, 'run')}
    with pytest.raises(node.Refused, match='cannot reset'):
        node.reset_recorded_units(LEASE, {'units': [entry]})
    assert not any(args[1] == 'reset-failed' for args in calls)


@pytest.mark.parametrize('verified', [True, False])
def test_uncertain_start_cancels_and_retains_reservation(context, monkeypatch, verified):
    c = context
    calls = []
    def systemd(*args, **kwargs):
        calls.append(args)
        if args[0] == '/usr/bin/systemd-run':
            assert kwargs['timeout'] <= 20
            raise subprocess.TimeoutExpired(args, 30)
        if args[:2] == ('/usr/bin/systemctl', 'stop'):
            return ''
        if args[2].startswith('user@'):
            return 'inactive'
        return ('LoadState=loaded\nActiveState=inactive\nControlGroup=' if verified else
                'LoadState=loaded\nActiveState=activating\nControlGroup=/busy')
    monkeypatch.setattr(node, 'run', systemd)
    with pytest.raises(node.Refused, match='reservation retained'):
        c.start()
    entry = node.load(LEASE)['units'][0]
    assert entry['state'] == ('cancelled' if verified else 'starting')
    assert ('/usr/bin/systemctl', 'stop', entry['unit']) in calls
    assert node.Path(entry['mount_dir']).exists()


def test_reader_slot_scan_keeps_lock_and_enforces_caps_under_concurrency(tmp_path, monkeypatch):
    # B5: the slot scan must never unlink the held lock file. If it did, a
    # concurrent caller could lock a fresh inode and exceed the reader caps.
    reader_state = tmp_path / 'reader-state'
    monkeypatch.setattr(node, 'READER_STATE', reader_state)
    first = node.acquire_reader_slot(LEASE)
    lock = reader_state / '.lock'
    assert lock.exists()
    inode = lock.stat().st_ino
    (reader_state / 'unrelated-file').write_text('not a slot')
    node.acquire_reader_slot(LEASE)
    assert lock.stat().st_ino == inode
    assert (reader_state / 'unrelated-file').exists()
    with pytest.raises(node.Refused, match='this lease'):
        node.acquire_reader_slot(LEASE)
    node.release_reader_slot(first)
    for path in reader_state.iterdir():
        if node.READER_SLOT_NAME.fullmatch(path.name):
            path.unlink()
    # Real concurrent allocation from separate live processes, each on its own
    # lease: no more than the node cap may succeed.
    contenders = node.UNIT_MAX_READERS_NODE + 4
    read_end, write_end = os.pipe()
    release_read, release_write = os.pipe()
    children = []
    for index in range(contenders):
        pid = os.fork()
        if pid == 0:
            os.close(read_end); os.close(release_write)
            try:
                node.acquire_reader_slot('21da6f57-0000-4000-8000-%012d' % index)
                outcome = b'1'
            except node.Refused:
                outcome = b'0'
            except BaseException:
                outcome = b'E'
            os.write(write_end, outcome)
            os.read(release_read, 1)  # stay alive so the marker counts as active
            os._exit(0)
        children.append(pid)
    os.close(write_end); os.close(release_read)
    outcomes = b''
    while len(outcomes) < contenders:
        chunk = os.read(read_end, contenders)
        assert chunk, 'a contender exited without reporting'
        outcomes += chunk
    try:
        assert b'E' not in outcomes
        assert outcomes.count(b'1') == node.UNIT_MAX_READERS_NODE
        markers = [p for p in reader_state.iterdir() if node.READER_SLOT_NAME.fullmatch(p.name)]
        assert len(markers) == node.UNIT_MAX_READERS_NODE
        assert lock.stat().st_ino == inode
    finally:
        os.close(release_write)
        for pid in children:
            os.waitpid(pid, 0)
        os.close(read_end)
