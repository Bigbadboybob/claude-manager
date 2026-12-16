"""Run only under a compute lease, including the real PostgreSQL round trips."""
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import shlex
import signal
import stat
import subprocess
import sys
import time
from urllib.parse import parse_qs, unquote, urlparse

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / 'scripts/cm-lease-pg'
loader = importlib.machinery.SourceFileLoader('cm_lease_pg', str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
pg = importlib.util.module_from_spec(spec)
loader.exec_module(pg)


@pytest.mark.parametrize('argv', [[], ['--'], ['--pg', '15', '--', 'true'],
                                  ['--db', '', '--', 'true'], ['--db', 'x' * 64, '--', 'true'],
                                  ['--unknown', '--', 'true'], ['true']])
def test_invalid_arguments(argv):
    with pytest.raises(SystemExit) as exc:
        pg.arguments(argv)
    assert exc.value.code == 2


def test_argument_defaults_and_command_options():
    args = pg.arguments(['--', 'python3', '--pg', 'not-a-helper-option'])
    assert (args.pg, args.db, args.timescaledb, args.keep_data, args.setup_sql) == (
        '17', 'lease', False, False, [])
    assert args.command == ['python3', '--pg', 'not-a-helper-option']
    args = pg.arguments(['--pg', '16', '--timescaledb', '--keep-data', '--db', 'custom',
                         '--setup-sql', 'a.sql', '--setup-sql', 'b.sql', '--', 'true'])
    assert args.setup_sql == ['a.sql', 'b.sql'] and args.timescaledb and args.keep_data


def test_missing_binary_and_extension_name_exact_path(tmp_path, monkeypatch, capsys):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(pg, 'PG_ROOT', tmp_path / 'postgresql')
    assert pg.main(['--', 'true']) == 97
    assert str(pg.PG_ROOT / '17/bin/initdb') in capsys.readouterr().err
    bindir = pg.PG_ROOT / '17/bin'
    bindir.mkdir(parents=True)
    for name in ('initdb', 'pg_ctl', 'psql', 'createdb'):
        path = bindir / name
        path.touch(mode=0o755)
    assert pg.main(['--timescaledb', '--', 'true']) == 97
    assert str(pg.PG_ROOT / '17/lib/timescaledb.so') in capsys.readouterr().err
    assert not (tmp_path / '.cm-lease-pg').exists()


@pytest.mark.parametrize('long', [False, True])
def test_socket_path_byte_limit_fallback_and_mode(tmp_path, long):
    root = tmp_path / ('é' * 60 if long else 'short')
    root.mkdir()
    # pytest itself may already use a long root: make the short case deterministic.
    if not long and len(os.fsencode(root / 's/.s.PGSQL.54999')) >= 107:
        root = Path(pg.tempfile.mkdtemp(prefix='cmpg.test.', dir='/tmp'))
    sockdir = None
    try:
        sockdir = pg.socket_directory(root)
        assert len(os.fsencode(sockdir / '.s.PGSQL.54999')) < 107
        assert stat.S_IMODE(sockdir.stat().st_mode) == 0o700
        if long:
            assert sockdir.parent == Path('/tmp')
            assert sockdir.name.startswith('cmpg.')
            assert (sockdir / 'OWNER.md').exists()
        else:
            assert sockdir == root / 's'
        port = pg.free_port(sockdir)
        assert 54000 <= port <= 54999
        assert not (sockdir / f'.s.PGSQL.{port}').exists()
    finally:
        if sockdir:
            pg.shutil.rmtree(sockdir)
        if root.parent == Path('/tmp'):
            pg.shutil.rmtree(root)


@pytest.fixture
def fake_cluster(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(pg, 'binaries', lambda *args: Path('/fake/postgresql/bin'))
    # #117: the default preload depends on the library being installed; tests that
    # care set this themselves, everything else sees a host without TimescaleDB.
    monkeypatch.setattr(pg, 'timescaledb_available', lambda version: False)
    calls = []

    def checked(command, env, logfile):
        command = [str(part) for part in command]
        calls.append((command, dict(env)))
        binary = Path(command[0]).name
        if binary == 'initdb':
            Path(command[command.index('-D') + 1]).mkdir()
        if binary == 'pg_ctl':
            pidfile = Path(command[command.index('-D') + 1]) / 'postmaster.pid'
            if command[-1] == 'start':
                pidfile.write_text('fake postmaster')
            elif command[-1] == 'stop':
                pidfile.unlink()
    monkeypatch.setattr(pg, 'checked', checked)
    return calls, checked


def assert_removed(calls):
    init = next(command for command, env in calls if Path(command[0]).name == 'initdb')
    root = Path(init[init.index('-D') + 1]).parent
    assert not root.exists()
    assert not Path(calls[0][1]['PGHOST']).exists()


def test_environment_scrub_encoding_setup_and_socket_only_options(fake_cluster, tmp_path, monkeypatch):
    poisoned = pg.SCRUB | {'PGHOSTADDR', 'PGHOST', 'PGPORT', 'PGDATABASE', 'PGUSER', 'PGPASSWORD',
                           'PGPASSFILE', 'PGSERVICE', 'PGSERVICEFILE', 'PGOPTIONS', 'PGSSLMODE'}
    for key in poisoned:
        monkeypatch.setenv(key, 'must-not-reach-command')
    monkeypatch.setenv('POSTGRES_CONNECTION_STRING', 'must-not-reach-command')
    monkeypatch.setenv('LOCAL_POSTGRES_CONNECTION_STRING', 'must-not-reach-command')
    monkeypatch.setenv('DATABASE_URL', 'PostgreSQL://user:secret@db.example/real')
    monkeypatch.setenv('FOO', 'host=real-db dbname=real_database user=real_user')
    monkeypatch.setenv('SAFE_TEXT', 'host=only-no-database-name')
    monkeypatch.setenv('UNRELATED_SETTING', 'preserved')
    script = 'import os,json; open("child-env.json","w").write(json.dumps(dict(os.environ)))'
    assert pg.main(['--db', 'db /?&=é', '--timescaledb', '--setup-sql', 'a.sql',
                    '--setup-sql', 'b.sql', '--', sys.executable, '-c', script]) == 0
    env = json.loads((tmp_path / 'child-env.json').read_text())
    assert env['UNRELATED_SETTING'] == 'preserved'
    assert 'DATABASE_URL' not in env and 'FOO' not in env
    assert env['SAFE_TEXT'] == 'host=only-no-database-name'
    assert poisoned.intersection(env) == {'PGHOST', 'PGPORT', 'PGDATABASE', 'PGUSER'}
    assert env['POSTGRES_CONNECTION_STRING'] == env['LOCAL_POSTGRES_CONNECTION_STRING']
    uri = urlparse(env['POSTGRES_CONNECTION_STRING'])
    assert uri.hostname is None
    assert unquote(uri.path[1:]) == 'db /?&=é'
    assert parse_qs(uri.query) == {'host': [env['PGHOST']], 'port': [env['PGPORT']]}
    calls, _ = fake_cluster
    init = calls[0][0]
    assert '--auth=trust' in init and '--no-sync' in init and '--locale=C' in init
    start = next(command for command, _ in calls if command[-1] == 'start')
    settings = shlex.split(start[start.index('-o') + 1])
    assert 'listen_addresses=' in settings
    assert 'shared_preload_libraries=timescaledb' in settings
    assert 'timescaledb.telemetry_level=off' in settings
    sql = [command for command, _ in calls if Path(command[0]).name == 'psql']
    assert sql[0][-1] == 'CREATE EXTENSION timescaledb'
    assert [command[-1] for command in sql[1:]] == ['a.sql', 'b.sql']
    assert all('-X' in command and 'ON_ERROR_STOP=1' in command for command in sql)
    assert_removed(calls)


def _start_settings(calls):
    start = next(command for command, _ in calls if command[-1] == 'start')
    return shlex.split(start[start.index('-o') + 1])


@pytest.mark.parametrize('argv,installed,preload,reason', [
    ([], True, True, 'default (library installed)'),
    ([], False, False, 'library not installed for this version'),
    (['--no-timescaledb-preload'], True, False, '--no-timescaledb-preload'),
    (['--timescaledb'], True, True, '--timescaledb'),
])
def test_timescaledb_preload_default_and_opt_out(fake_cluster, monkeypatch, capsys, argv, installed, preload, reason):
    # #117 (12-16 #6353 follow-up): a sheet without --timescaledb whose setup ran
    # CREATE EXTENSION timescaledb hit "must be preloaded" and saw a dropped connection.
    monkeypatch.setattr(pg, 'timescaledb_available', lambda version: installed)
    assert pg.main([*argv, '--', sys.executable, '-c', 'pass']) == 0
    calls, _ = fake_cluster
    settings = _start_settings(calls)
    assert ('shared_preload_libraries=timescaledb' in settings) is preload
    assert ('timescaledb.telemetry_level=off' in settings) is preload
    sql = [command[-1] for command, _ in calls if Path(command[0]).name == 'psql']
    # Only --timescaledb creates the extension; the default preload never does.
    assert ('CREATE EXTENSION timescaledb' in sql) is ('--timescaledb' in argv)
    err = capsys.readouterr().err
    assert f'timescaledb_preload={"on" if preload else "off"} ({reason})' in err


def test_timescaledb_flags_contradict():
    with pytest.raises(SystemExit) as exc:
        pg.arguments(['--timescaledb', '--no-timescaledb-preload', '--', 'true'])
    assert exc.value.code == 2


@pytest.mark.parametrize('exitcode', [0, 1, 42, 97, 255])
def test_command_exit_status_and_cleanup(fake_cluster, exitcode):
    assert pg.main(['--', sys.executable, '-c', f'raise SystemExit({exitcode})']) == exitcode
    calls, _ = fake_cluster
    assert any(command[-3:] == ['-m', 'immediate', 'stop'] for command, _ in calls)
    assert_removed(calls)


def test_signalled_command_status_and_cleanup(fake_cluster):
    assert pg.main(['--', sys.executable, '-c', 'import os,signal; os.kill(os.getpid(), signal.SIGTERM)']) == 143
    assert_removed(fake_cluster[0])


@pytest.mark.parametrize('stage', ['initdb', 'start', 'createdb', 'extension', 'setup'])
def test_setup_failure_returns_97_with_log_tail_and_cleanup(fake_cluster, monkeypatch, capsys, stage):
    calls, original = fake_cluster

    def fail(command, env, logfile):
        original(command, env, logfile)
        binary = Path(command[0]).name
        matches = {'initdb': binary == 'initdb', 'start': str(command[-1]) == 'start',
                   'createdb': binary == 'createdb', 'extension': '-c' in command,
                   'setup': '-f' in command}
        if matches[stage]:
            logfile.write_text(''.join(f'log-line-{i:03d}\n' for i in range(65)))
            raise pg.SetupError('injected setup failure')
    monkeypatch.setattr(pg, 'checked', fail)
    assert pg.main(['--timescaledb', '--setup-sql', 'fail.sql', '--', sys.executable,
                    '-c', 'raise AssertionError("command must not run")']) == 97
    stderr = capsys.readouterr().err
    assert 'injected setup failure' in stderr
    assert 'log-line-025' in stderr and 'log-line-064' in stderr and 'log-line-024' not in stderr
    assert_removed(calls)


def test_command_exec_failure_cleans_cluster(fake_cluster):
    assert pg.main(['--', '/nonexistent/cm-lease-pg-command']) == 97
    assert_removed(fake_cluster[0])


def test_keep_data_still_stops_and_removes_socket(fake_cluster):
    calls, _ = fake_cluster
    assert pg.main(['--keep-data', '--', sys.executable, '-c', 'pass']) == 0
    init, env = calls[0]
    root = Path(init[init.index('-D') + 1]).parent
    assert (root / 'data').is_dir() and (root / 'OWNER.md').exists()
    assert not (root / 'data/postmaster.pid').exists()
    assert not Path(env['PGHOST']).exists()


def test_stop_failure_preserves_live_data_and_socket_for_recovery(fake_cluster, monkeypatch):
    calls, original = fake_cluster

    def failed_stop(command, env, logfile):
        if command[-1] == 'stop':
            raise pg.SetupError('injected stop failure')
        original(command, env, logfile)
    monkeypatch.setattr(pg, 'checked', failed_stop)
    assert pg.main(['--', sys.executable, '-c', 'pass']) == 97
    init, env = calls[0]
    root = Path(init[init.index('-D') + 1]).parent
    try:
        assert (root / 'data/postmaster.pid').exists()
        assert Path(env['PGHOST']).is_dir()
        assert 'stop failed' in (root / 'OWNER.md').read_text()
    finally:
        # This fixture simulates a live server; no real process needs recovery.
        pg.shutil.rmtree(env['PGHOST'])


@pytest.mark.parametrize('signum', [signal.SIGINT, signal.SIGTERM, signal.SIGHUP])
def test_interrupted_start_still_stops_and_cleans(fake_cluster, monkeypatch, signum):
    calls, original = fake_cluster

    def interrupted(command, env, logfile):
        original(command, env, logfile)
        if command[-1] == 'start':
            raise pg.Interrupted(signum)
    monkeypatch.setattr(pg, 'checked', interrupted)
    assert pg.main(['--', 'must-not-run']) == 128 + signum
    assert_removed(calls)


def real_available(version, timescaledb):
    if not (pg.PG_ROOT / version / 'bin/initdb').exists():
        pytest.skip(f'PostgreSQL {version} not installed')
    if timescaledb and not (pg.PG_ROOT / version / 'lib/timescaledb.so').exists():
        pytest.skip(f'TimescaleDB for PostgreSQL {version} not installed')


PROBE = '''
import json, os, pathlib, subprocess
connection = os.environ['POSTGRES_CONNECTION_STRING']
def sql(query):
    return subprocess.check_output(['psql', '-X', '-v', 'ON_ERROR_STOP=1', '-At',
                                    '--dbname', connection, '-c', query], text=True).strip()
assert sql('select 1') == '1'
assert sql('show listen_addresses') == ''
assert sql('select inet_server_addr() is null') == 't'
assert sql('show fsync') == 'off'
assert sql('show synchronous_commit') == 'off'
assert sql('show full_page_writes') == 'off'
assert sql('show max_connections') == '100'
assert sql('select value from helper_setup') == 'ready'
if os.environ.get('EXPECT_TIMESCALE'):
    assert sql("select count(*) from pg_extension where extname = 'timescaledb'") == '1'
    assert sql('show timescaledb.telemetry_level') == 'off'
data = sql('show data_directory')
pathlib.Path('roundtrip.json').write_text(json.dumps({'data': data, 'socket': os.environ['PGHOST']}))
'''


@pytest.mark.parametrize('version', ['16', '17'])
@pytest.mark.parametrize('timescaledb', [False, True])
def test_real_round_trip(version, timescaledb, tmp_path, monkeypatch):
    real_available(version, timescaledb)
    # Exercise URI, shell and PostgreSQL list quoting, plus the long-path fallback.
    cwd = tmp_path / ('work space, apostrophe\' double" ' + 'é' * 35)
    cwd.mkdir()
    monkeypatch.chdir(cwd)
    first = cwd / 'first.sql'
    first.write_text('CREATE TABLE helper_setup(value text);')
    second = cwd / 'second.sql'
    second.write_text("INSERT INTO helper_setup VALUES ('ready');")
    env = dict(os.environ, PGHOSTADDR='192.0.2.1', PGSERVICE='must-not-use',
               PGPASSFILE='/must-not-read', PGSERVICEFILE='/must-not-read')
    if timescaledb:
        env['EXPECT_TIMESCALE'] = '1'
    else:
        env.pop('EXPECT_TIMESCALE', None)
    command = [str(SCRIPT), '--pg', version, '--db', 'lease space?&',
               '--setup-sql', str(first), '--setup-sql', str(second)]
    if timescaledb:
        command.append('--timescaledb')
    result = subprocess.run([*command, '--', sys.executable, '-c', PROBE],
                            cwd=cwd, env=env, capture_output=True, text=True, timeout=120)
    assert result.returncode == 0, result.stderr
    info = json.loads((cwd / 'roundtrip.json').read_text())
    assert not Path(info['data']).exists()
    assert not Path(info['socket']).exists()
    assert not list((cwd / '.cm-lease-pg').glob('*/data'))


@pytest.mark.parametrize('optout', [False, True])
def test_real_default_preload_lets_the_command_create_timescaledb(optout, tmp_path, monkeypatch):
    # #117, the real #6353 failure: without the flag, CREATE EXTENSION timescaledb in
    # the command must work by default; with the opt-out it fails as before (FATAL).
    real_available('17', True)
    monkeypatch.chdir(tmp_path)
    create = ('import os, subprocess; subprocess.run(["psql", "-X", "-v", "ON_ERROR_STOP=1", "--dbname", '
              'os.environ["POSTGRES_CONNECTION_STRING"], "-c", '
              '"CREATE EXTENSION IF NOT EXISTS timescaledb"], check=True)')
    command = [str(SCRIPT), '--pg', '17', *(['--no-timescaledb-preload'] if optout else []),
               '--', sys.executable, '-c', create]
    result = subprocess.run(command, cwd=tmp_path, capture_output=True, text=True, timeout=120)
    if optout:
        assert result.returncode != 0
        assert 'must be preloaded' in result.stderr
        assert 'timescaledb_preload=off (--no-timescaledb-preload)' in result.stderr
    else:
        assert result.returncode == 0, result.stderr
        assert 'timescaledb_preload=on (default (library installed))' in result.stderr


def test_real_short_socket_directory_with_spaces():
    real_available('17', False)
    # Use a short child of the lease workdir, so the local socket path fits.
    cwd = Path.cwd() / 'p q'
    if len(os.fsencode(cwd / '.cm-lease-pg/tmp12345678/s/.s.PGSQL.54999')) >= 107:
        pytest.skip('lease workdir too long to exercise a local socket with spaces')
    cwd.mkdir()
    try:
        code = '''
import os, pathlib, subprocess
assert ' ' in os.environ['PGHOST']
assert '%20' in os.environ['POSTGRES_CONNECTION_STRING']
assert subprocess.check_output(['psql', '-X', '-At', '--dbname',
    os.environ['POSTGRES_CONNECTION_STRING'], '-c', 'select 1'], text=True).strip() == '1'
pathlib.Path('socket').write_text(os.environ['PGHOST'])
'''
        result = subprocess.run([str(SCRIPT), '--', sys.executable, '-c', code], cwd=cwd,
                                capture_output=True, text=True, timeout=120)
        assert result.returncode == 0, result.stderr
        sockdir = Path((cwd / 'socket').read_text())
        assert sockdir.is_relative_to(cwd) and not sockdir.exists()
        assert not list((cwd / '.cm-lease-pg').glob('*/data'))
    finally:
        pg.shutil.rmtree(cwd)


@pytest.mark.parametrize('keep,fail_sql', [(False, True), (True, False), (True, True)])
def test_real_keep_data_and_setup_failure(keep, fail_sql, tmp_path):
    real_available('17', False)
    setup = tmp_path / 'setup.sql'
    setup.write_text('SELECT missing_helper_function();' if fail_sql else 'SELECT 1;')
    command = [str(SCRIPT), '--setup-sql', str(setup)]
    if keep:
        command.append('--keep-data')
    code = 'from pathlib import Path; Path("command-ran").touch(); raise SystemExit(42)'
    result = subprocess.run([*command, '--', sys.executable, '-c', code], cwd=tmp_path,
                            capture_output=True, text=True, timeout=120)
    assert result.returncode == (97 if fail_sql else 42), result.stderr
    assert (tmp_path / 'command-ran').exists() is (not fail_sql)
    roots = [root for root in (tmp_path / '.cm-lease-pg').iterdir() if root.is_dir()]
    if keep:
        assert len(roots) == 1
        root = roots[0]
        assert (root / 'data/PG_VERSION').read_text().strip() == '17'
        assert not (root / 'data/postmaster.pid').exists()
        assert (root / 'OWNER.md').exists() and (root / 'server.log').exists()
    else:
        assert not roots
    start = next(line for line in result.stderr.splitlines() if ' socket=' in line)
    sockdir = start.split(' socket=', 1)[1].split(' port=', 1)[0]
    assert not Path(sockdir).exists()
    if fail_sql:
        assert 'missing_helper_function' in result.stderr


@pytest.mark.parametrize('signum', [signal.SIGINT, signal.SIGTERM, signal.SIGHUP])
def test_real_helper_signal_stops_cluster_and_command(signum, tmp_path):
    real_available('17', False)
    child_code = '''
import json, os, pathlib, time
pathlib.Path('ready.json').write_text(json.dumps({'pid': os.getpid(), 'socket': os.environ['PGHOST']}))
time.sleep(90)
'''
    process = subprocess.Popen([str(SCRIPT), '--', sys.executable, '-c', child_code],
                               cwd=tmp_path, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        deadline = time.monotonic() + 30
        ready = tmp_path / 'ready.json'
        while not ready.exists() and process.poll() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        assert ready.exists(), process.communicate(timeout=5)
        info = json.loads(ready.read_text())
        process.send_signal(signum)
        stdout, stderr = process.communicate(timeout=15)
        assert process.returncode == 128 + signum, stderr
        assert not Path(info['socket']).exists()
        assert not list((tmp_path / '.cm-lease-pg').glob('*/data'))
        with pytest.raises(ProcessLookupError):
            os.kill(info['pid'], 0)
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate(timeout=5)
