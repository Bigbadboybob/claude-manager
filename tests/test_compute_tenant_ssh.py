"""Forced command for the agent lease key (Phase 2 #2, EP-LEASE-SSH-SCOPE-1208)."""
import importlib.machinery
import importlib.util
import shlex
import stat
from types import SimpleNamespace

import pytest

loader = importlib.machinery.SourceFileLoader('cm_lease_tenant_ssh', 'scripts/cm-lease-tenant-ssh')
spec = importlib.util.spec_from_loader(loader.name, loader)
tenant = importlib.util.module_from_spec(spec)
loader.exec_module(tenant)

PREFIX = 'sudo -n /usr/local/bin/cm-lease run --lease-id 0123-abcd'


class Exec(Exception):
    pass


@pytest.fixture
def harness(monkeypatch, tmp_path):
    logged = []
    monkeypatch.setattr(tenant.syslog, 'openlog', lambda *a, **kw: None)
    monkeypatch.setattr(tenant.syslog, 'syslog', lambda prio, msg: logged.append(msg))

    def execv(path, argv):
        raise Exec(argv)
    monkeypatch.setattr(tenant.os, 'execv', execv)
    monkeypatch.setattr(tenant.pwd, 'getpwuid', lambda uid: SimpleNamespace(pw_shell='/bin/bash'))
    monkeypatch.setattr(tenant, 'MODE_FILE', str(tmp_path / 'absent.mode'))

    def set_mode(value):
        monkeypatch.setattr(tenant, 'mode', lambda: (value, ''))

    def invoke(original, capsys=None):
        monkeypatch.setenv('SSH_ORIGINAL_COMMAND', original)
        monkeypatch.setenv('SSH_CLIENT', '10.0.0.9 50000 22')
        try:
            return ('exit', tenant.main())
        except Exec as exc:
            return ('exec', exc.args[0])
    return SimpleNamespace(logged=logged, set_mode=set_mode, invoke=invoke)


def test_api_prefix_with_quoted_job_runs_as_argv_without_a_shell(harness):
    harness.set_mode('enforce')
    job = shlex.join(['bash', '-c', 'cd x && uv run pytest -q tests/a.py; echo "$HOME" > out.txt'])
    kind, argv = harness.invoke(PREFIX + ' -- ' + job)
    assert kind == 'exec'
    assert argv == ['/usr/bin/sudo', '-n', '/usr/local/bin/cm-lease', 'run', '--lease-id', '0123-abcd', '--',
                    'bash', '-c', 'cd x && uv run pytest -q tests/a.py; echo "$HOME" > out.txt']
    assert 'verdict=allow' in harness.logged[-1] and 'action=run' in harness.logged[-1]
    assert 'lease=0123-abcd' in harness.logged[-1] and 'client=10.0.0.9' in harness.logged[-1]


@pytest.mark.parametrize('action', ['unit-start', 'unit-status', 'unit-read', 'unit-stop'])
def test_unit_actions_are_tenant_actions(harness, action):
    harness.set_mode('enforce')
    kind, argv = harness.invoke(f'/usr/bin/sudo -n /usr/local/bin/cm-lease {action} --lease-id L --name job1')
    assert kind == 'exec' and argv[3:] == [action, '--lease-id', 'L', '--name', 'job1']


@pytest.mark.parametrize('original,reason', [
    ('', 'interactive login'),
    ('   ', 'interactive login'),
    ('bash', 'not a cm-lease command'),
    ('rm -rf /home/cmlease/lease/0123-abcd/repo', 'not a cm-lease command'),
    ('scp -t /home/cmlease/lease/x', 'not a cm-lease command'),
    ('rsync --server -logDtpre.iLsfxCIvu . /home/cmlease/x', 'not a cm-lease command'),
    ('/usr/lib/openssh/sftp-server', 'not a cm-lease command'),
    ('sudo /usr/local/bin/cm-lease run --lease-id L -- true', 'not a cm-lease command'),
    ('sudo -n cm-lease run --lease-id L -- true', 'not a cm-lease command'),
    ('sudo -n /usr/local/bin/cm-lease release --lease-id L', 'cm-lease action not allowed for tenants'),
    ('sudo -n /usr/local/bin/cm-lease purge --lease-id L', 'cm-lease action not allowed for tenants'),
    ('sudo -n /usr/local/bin/cm-lease run --owner L -- true', 'cm-lease action not allowed for tenants'),
    # The ClockFix 12-09 slip: the second command would run on the host, outside the scope.
    (PREFIX + ' -- bash -c uv run python freeze_cone.py; uv run python freeze_cone.py',
     'unquoted shell operator (quote the job command)'),
    (PREFIX + ' -- pytest -q 2>&1', 'unquoted shell operator (quote the job command)'),
    (PREFIX + ' -- true && rm -rf /home/cmlease/owners', 'unquoted shell operator (quote the job command)'),
    (PREFIX + ' -- true\nrm -rf x', 'unquoted shell operator (quote the job command)'),
    (PREFIX + ' -- true # trailing', 'unquoted shell operator (quote the job command)'),
    (PREFIX + ' -- echo $HOME', 'host shell expansion ($, backtick, glob or ~; quote the job command)'),
    (PREFIX + ' -- bash -c "echo $HOME"', 'host shell expansion ($, backtick, glob or ~; quote the job command)'),
    (PREFIX + ' -- ls *.log', 'host shell expansion ($, backtick, glob or ~; quote the job command)'),
    (PREFIX + ' -- ls ~/x', 'host shell expansion ($, backtick, glob or ~; quote the job command)'),
    (PREFIX + ' -- echo `id`', 'host shell expansion ($, backtick, glob or ~; quote the job command)'),
    (PREFIX + " -- bash -c 'unterminated", 'unparseable quoting'),
])
def test_enforce_refuses_everything_else(harness, capsys, original, reason):
    harness.set_mode('enforce')
    assert harness.invoke(original) == ('exit', 3)
    assert 'verdict=refuse' in harness.logged[-1]
    assert 'reason=' + shlex.quote(reason) in harness.logged[-1]
    assert 'refused (' + reason + ')' in capsys.readouterr().err


@pytest.mark.parametrize('job', [
    "bash -c 'a; b && c | d > e 2>&1'",
    "printf '%s' '$HOME' '*' '~' '#x'",
    'echo "a;b|c" \\; x\\&y',
    'find . -name x -exec true {} \\;',
    'echo a#b x~y',
])
def test_quoted_or_escaped_specials_are_literal(harness, job):
    harness.set_mode('enforce')
    kind, argv = harness.invoke(PREFIX + ' -- ' + job)
    assert kind == 'exec' and argv[7:] == shlex.split(job)


def test_log_mode_runs_the_original_through_the_shell_and_records_the_verdict(harness):
    harness.set_mode('log')
    original = 'cat /home/cmlease/lease/x/runs/out.txt; secret-token-123'
    assert harness.invoke(original) == ('exec', ['/bin/bash', '-c', original])
    line = harness.logged[-1]
    assert 'mode=log' in line and 'verdict=would-refuse' in line and 'shell_ops=1' in line
    assert 'prog=cat' in line and 'secret-token-123' not in line and '/home/cmlease' not in line
    assert harness.invoke('') == ('exec', ['/bin/bash', '-l'])
    assert "reason='interactive login'" in harness.logged[-1]
    assert harness.invoke(PREFIX + ' -- true')[0] == 'exec'
    assert 'verdict=allow' in harness.logged[-1]
    harness.invoke('scp -t /home/cmlease/x')
    assert 'prog=scp' in harness.logged[-1] and 'flags=-t' in harness.logged[-1]


def test_mode_file_missing_is_log_and_unprotected_is_enforce(monkeypatch, tmp_path):
    monkeypatch.setattr(tenant, 'MODE_FILE', str(tmp_path / 'absent'))
    assert tenant.mode() == ('log', 'no mode file')
    path = tmp_path / 'mode'
    path.write_text('log\n')
    monkeypatch.setattr(tenant, 'MODE_FILE', str(path))
    # Owned by the test user, not root: fail closed.
    assert tenant.mode() == ('enforce', 'mode file not root-owned/protected')
    real_lstat = tenant.os.lstat

    def root_owned(mode_bits):
        def fake(name):
            st = real_lstat(name)
            return SimpleNamespace(st_mode=stat.S_IFREG | mode_bits, st_uid=0, st_size=st.st_size)
        return fake
    monkeypatch.setattr(tenant.os, 'lstat', root_owned(0o644))
    assert tenant.mode() == ('log', '')
    path.write_text('enforce\n')
    assert tenant.mode() == ('enforce', '')
    path.write_text('off\n')
    assert tenant.mode() == ('enforce', 'unknown mode value')
    monkeypatch.setattr(tenant.os, 'lstat', root_owned(0o666))
    path.write_text('log\n')
    assert tenant.mode() == ('enforce', 'mode file not root-owned/protected')
    monkeypatch.setattr(tenant.os, 'lstat', lambda name: SimpleNamespace(st_mode=stat.S_IFLNK | 0o777, st_uid=0))
    assert tenant.mode() == ('enforce', 'mode file not root-owned/protected')


def test_wrapper_runs_isolated_python():
    with open('scripts/cm-lease-tenant-ssh', encoding='utf-8') as handle:
        first = handle.readline().strip()
    assert first == '#!/usr/bin/python3 -I'
