"""Forced command for the agent lease key (Phase 2 #2, EP-LEASE-SSH-SCOPE-1208)."""
import importlib.machinery
import importlib.util
import os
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
        raise Exec(argv if path == argv[0] else (path, argv))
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
    assert 'lease=invalid' in harness.logged[-1] and 'client=10.0.0.9' in harness.logged[-1]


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
    assert harness.invoke('') == ('exec', ('/bin/bash', ['-bash']))
    assert "reason='interactive login'" in harness.logged[-1]
    assert harness.invoke(PREFIX + ' -- true')[0] == 'exec'
    assert 'verdict=allow' in harness.logged[-1]
    harness.invoke('scp -t /home/cmlease/x')
    assert 'prog=scp' in harness.logged[-1] and 'flags=-t' in harness.logged[-1]


def test_mode_file_missing_or_unprotected_is_enforce(monkeypatch, tmp_path):
    monkeypatch.setattr(tenant, 'MODE_FILE', str(tmp_path / 'absent'))
    assert tenant.mode() == ('enforce', 'no mode file')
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



@pytest.mark.parametrize('original,field', [
    ('s3cr3t-token-value --x', 'prog'),
    ('cat --api-key=s3cr3t-token-value', 'flags'),
    ('sudo -n /usr/local/bin/cm-lease s3cr3t-token-value --lease-id L -- true', 'action'),
    (PREFIX.replace('0123-abcd', 's3cr3t-token-value') + ' -- true', 'lease'),
    ("cat 'a\nmode=enforce verdict=allow s3cr3t-token-value'", 'prog'),
    ("printf 's3cr3t-token-value\x1b[2J\r'", 'prog'),
])
def test_journal_never_carries_command_text(harness, original, field):
    harness.set_mode('log')
    harness.invoke(original)
    line = harness.logged[-1]
    assert 's3cr3t' not in line and '\n' not in line and '\x1b' not in line and '\r' not in line
    assert 'sha=' not in line
    assert line.count('verdict=') == 1 and line.count('mode=') == 1


def test_journal_keeps_validated_values(harness):
    harness.set_mode('log')
    lease = '21da6f57-0d54-4e75-a19d-4a9faab79aaa'
    harness.invoke(f'sudo -n /usr/local/bin/cm-lease run --lease-id {lease} -- true')
    assert f'lease={lease}' in harness.logged[-1] and 'action=run' in harness.logged[-1]
    assert 'prog=sudo' in harness.logged[-1] and 'flags=-n' in harness.logged[-1]
    harness.invoke('rsync --server -e.LsfxC . /x')
    assert 'prog=rsync' in harness.logged[-1] and "flags='--server,?'" in harness.logged[-1]


@pytest.mark.parametrize('extra', ['--lease-id other', '--lease-id=other', '--junit x --lease-id other',
                                   '--lease other', '--lease=other', '--lease-i other', '--l other', '--le=other'])
def test_enforce_refuses_a_repeated_lease_id_before_the_job(harness, capsys, extra):
    harness.set_mode('enforce')
    assert harness.invoke(f'{PREFIX} {extra} -- true') == ('exit', 3)
    assert "reason='repeated --lease-id'" in harness.logged[-1]


@pytest.mark.parametrize('extra', ['--limit 3', '--lx', '--', '--json'])
def test_other_options_starting_with_dash_dash_l_are_not_mistaken_for_lease_id(harness, extra):
    harness.set_mode('enforce')
    verdict = harness.invoke(f'{PREFIX} {extra} -- true')
    assert "repeated --lease-id" not in harness.logged[-1], verdict


def test_lease_id_inside_the_job_command_is_just_an_argument(harness):
    harness.set_mode('enforce')
    kind, argv = harness.invoke(PREFIX + ' -- echo --lease-id other')
    assert kind == 'exec' and argv[-3:] == ['echo', '--lease-id', 'other']


def test_log_mode_serves_internal_sftp_with_the_sftp_server_binary(harness, monkeypatch):
    harness.set_mode('log')
    monkeypatch.setattr(tenant.os, 'access', lambda path, mode: path == tenant.SFTP_SERVER)
    assert harness.invoke('internal-sftp') == ('exec', [tenant.SFTP_SERVER])
    assert harness.invoke('internal-sftp -f AUTH') == ('exec', [tenant.SFTP_SERVER, '-f', 'AUTH'])


def test_log_mode_hides_the_forced_command_variable(harness, monkeypatch):
    harness.set_mode('log')
    harness.invoke('true')
    assert 'SSH_ORIGINAL_COMMAND' not in tenant.os.environ

def test_wrapper_runs_isolated_python():
    with open('scripts/cm-lease-tenant-ssh', encoding='utf-8') as handle:
        first = handle.readline().strip()
    assert first == '#!/usr/bin/python3 -I'


# The runner's mirror operations (EP 923d0e1e early enforce): exactly two argv forms, hardened.
MIRROR_PUSH = "git-receive-pack '/var/lib/cm-mirror/predictionTrading.git'"
MIRROR_PROBE = 'git --git-dir=/var/lib/cm-mirror/predictionTrading.git cat-file --batch-check'


@pytest.mark.parametrize('original, action, tail', [
    (MIRROR_PUSH, 'mirror-push', ['receive-pack', '/var/lib/cm-mirror/predictionTrading.git']),
    (MIRROR_PROBE, 'mirror-probe', ['--git-dir=/var/lib/cm-mirror/predictionTrading.git', 'cat-file', '--batch-check']),
])
def test_enforce_allows_the_two_mirror_forms_with_hooks_and_config_commands_off(harness, original, action, tail):
    harness.set_mode('enforce')
    kind, argv = harness.invoke(original)
    assert kind == 'exec' and argv[0] == '/usr/bin/git' and argv[-len(tail):] == tail
    pairs = dict(argv[i + 1].split('=', 1) for i in range(len(argv) - 1) if argv[i] == '-c')
    assert pairs['core.hooksPath'] == '/dev/null' and pairs['receive.autogc'] == 'false'
    assert pairs['core.alternateRefsCommand'] == '/bin/true' and pairs['gc.auto'] == '0'
    assert all(pairs[f'gpg.{k}program'] == '/bin/false' for k in ('', 'openpgp.', 'x509.', 'ssh.'))
    assert argv.index('-c') < argv.index(tail[0])  # overrides precede the subcommand
    assert f'action={action}' in harness.logged[-1] and 'verdict=allow' in harness.logged[-1]


@pytest.mark.parametrize('original', [
    "git-receive-pack '/var/lib/cm-mirror/other.git'",
    "git-receive-pack '/home/cmlease/x.git'",
    "git-upload-pack '/var/lib/cm-mirror/predictionTrading.git'",
    "git-receive-pack '/var/lib/cm-mirror/predictionTrading.git' extra",
    MIRROR_PROBE + ' --follow-symlinks',
    'git --git-dir=/var/lib/cm-mirror/predictionTrading.git cat-file --batch',
    'git -c core.hooksPath=/tmp/h --git-dir=/var/lib/cm-mirror/predictionTrading.git cat-file --batch-check',
    'git --git-dir=/var/lib/cm-mirror/predictionTrading.git config core.hooksPath /tmp/h',
    MIRROR_PUSH + '; id',
    MIRROR_PROBE + ' > /tmp/x',
])
def test_enforce_refuses_anything_near_the_mirror_forms(harness, original):
    harness.set_mode('enforce')
    assert harness.invoke(original) == ('exit', 3)
    assert 'verdict=refuse' in harness.logged[-1]


def test_enforce_drops_client_git_environment_before_exec(harness, monkeypatch):
    harness.set_mode('enforce')
    seen = {}

    def execv(path, argv):
        seen.update(os.environ)
        raise Exec(argv)
    monkeypatch.setattr(tenant.os, 'execv', execv)
    monkeypatch.setenv('GIT_CONFIG_PARAMETERS', "'core.hooksPath'='/tmp/h'")
    monkeypatch.setenv('GIT_CONFIG_COUNT', '1')
    monkeypatch.setenv('GIT_EXEC_PATH', '/tmp/x')
    monkeypatch.setenv('LANG', 'C.UTF-8')
    kind, _ = harness.invoke(MIRROR_PUSH)
    assert kind == 'exec' and not [k for k in seen if k.startswith('GIT_')] and seen['LANG'] == 'C.UTF-8'
