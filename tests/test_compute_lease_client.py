"""Parent identity recovery and daemon framing, without live CM credentials."""
import importlib.machinery
import importlib.util
import json
import socket
import struct
from threading import Thread

import pytest

loader = importlib.machinery.SourceFileLoader('cm_lease_client', 'scripts/cm-lease-client')
spec = importlib.util.spec_from_loader(loader.name, loader)
client = importlib.util.module_from_spec(spec)
loader.exec_module(client)
LEASE = '21da6f57-0d54-4e75-a19d-4a9faab79aaa'


@pytest.fixture
def parents(tmp_path, monkeypatch):
    monkeypatch.setattr(client, 'PROC', tmp_path)
    monkeypatch.setattr(client.os, 'getppid', lambda: 300)
    monkeypatch.setenv('CM_TUI_SESSION_ID', 'spoofed-shell-id')
    monkeypatch.setenv('CM_DAEMON_SOCKET', '/must-not-use/tui.sock')
    def process(pid, parent, session='', endpoint=''):
        path = tmp_path / str(pid)
        path.mkdir(exist_ok=True)
        (path / 'stat').write_text(f'{pid} (name with ) parentheses) S {parent} ' + '0 ' * 17 + f'{pid * 100} 0')
        values = ['UNRELATED_SECRET=must-not-be-copied']
        if session:
            values.append('CM_TUI_SESSION_ID=' + session)
        if endpoint:
            values.append('CM_DAEMON_SOCKET=' + endpoint)
        (path / 'environ').write_bytes('\0'.join(values).encode())
        return path
    process(300, 200)
    process(200, 100, 'ts-parent', '/cm/daemon.sock')
    process(100, 1)
    return process


def test_identity_comes_from_parent_not_shell_environment(parents):
    ident, endpoint, parent, identity = client.parent_session()
    assert ident == 'ts-parent' and endpoint == '/cm/daemon.sock'
    assert parent.name == '200' and identity == (100, 20000)


def test_missing_socket_uses_daemon_not_tui(parents):
    parents(200, 100, 'ts-parent')
    assert client.parent_session()[1] == str(client.Path.home() / '.cm/daemon.sock')


@pytest.mark.parametrize('session,endpoint', [('ts-different', '/cm/daemon.sock'), ('ts-parent', '/other/daemon.sock')])
def test_conflicting_ancestor_identity_or_socket_refused(parents, session, endpoint):
    parents(100, 1, session, endpoint)
    with pytest.raises(client.Refused, match='conflicting'):
        client.parent_session()


def test_duplicate_ancestor_identity_is_ok(parents):
    parents(100, 1, 'ts-parent', '/cm/daemon.sock')
    assert client.parent_session()[0] == 'ts-parent'


def test_no_parent_session_never_falls_back_to_shell_identity(parents):
    parents(200, 100)
    with pytest.raises(client.Refused, match='no parent CM session'):
        client.parent_session()


def test_parent_disappearance_or_unreadable_environment_fails_closed(parents):
    path = parents(300, 200)
    (path / 'environ').unlink()
    with pytest.raises(OSError):
        client.parent_session()


def test_changed_process_identity_refused(parents, monkeypatch):
    original = client.process_identity
    calls = 0
    def changed(path):
        nonlocal calls
        calls += 1
        parent, start = original(path)
        return parent, start + calls
    monkeypatch.setattr(client, 'process_identity', changed)
    with pytest.raises(client.Refused, match='parent process changed'):
        client.parent_session()


@pytest.mark.parametrize('action,extra', [
    ('request', ['--cpus', '10', '--mem-gb', '80', '--duration', '300', '--purpose', 'tests',
                 '--iteration', '--justification', 'five workers']),
    ('status', ['--lease-id', LEASE, '--history', '--limit', '3', '--cursor', 'opaque']),
    ('extend', ['--lease-id', LEASE, '--duration', '60']),
    ('release', ['--lease-id', LEASE]),
    ('schedule', []),
])
def test_only_compute_methods_and_own_identity_are_sent(parents, monkeypatch, capsys, action, extra):
    calls = []
    def rpc(ident, endpoint, method, params):
        calls.append((ident, endpoint, method, params))
        return {'uid': 'ts-parent', 'caller_kind': 'session'} if method == 'ping' else {'status': 'ok'}
    monkeypatch.setattr(client, 'rpc', rpc)
    assert client.main([action, *extra]) == 0
    assert calls[0][2:] == ('ping', {})
    assert calls[1][:3] == ('ts-parent', '/cm/daemon.sock', 'compute.' + action)
    params = calls[1][3]
    assert not {'actor', 'role', 'session_uid', 'token', 'action'} & params.keys()
    if action == 'schedule':
        assert params == {}
    if action == 'request':
        assert params['iteration'] and params['justification'] == 'five workers'
        assert params['class'] == 'burst' and params['pinned'] is True
    assert json.loads(capsys.readouterr().out) == {'status': 'ok'}


@pytest.mark.parametrize('ping', [{'uid': 'someone-else', 'caller_kind': 'session'},
                                  {'uid': 'ts-parent', 'caller_kind': 'operator'}, None])
def test_ping_must_echo_registered_session_before_mutation(parents, monkeypatch, ping):
    calls = []
    monkeypatch.setattr(client, 'rpc', lambda *a: calls.append(a) or ping)
    with pytest.raises(client.Refused, match='registered CM session'):
        client.main(['release', '--lease-id', LEASE])
    assert len(calls) == 1


def test_pid_reuse_between_ping_and_mutation_refused(parents, monkeypatch):
    def ping(*args):
        parents(200, 99, 'ts-parent', '/cm/daemon.sock')
        return {'uid': 'ts-parent', 'caller_kind': 'session'}
    monkeypatch.setattr(client, 'rpc', ping)
    with pytest.raises(client.Refused, match='changed before'):
        client.main(['release', '--lease-id', LEASE])


@pytest.mark.parametrize('argv', [['request', '--session-id', 'other'], ['purge'], ['run'], ['rpc'], ['status', '--actor', 'other']])
def test_cli_has_no_identity_override_or_arbitrary_rpc(argv):
    with pytest.raises(SystemExit):
        client.parser().parse_args(argv)


@pytest.mark.parametrize('kind', ['ok', 'denied', 'oversize', 'short', 'wrong-id'])
def test_real_unix_socket_framing_and_errors(tmp_path, kind):
    endpoint = str(tmp_path / 'daemon.sock')
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(endpoint)
    listener.listen(1)
    seen = []
    def serve():
        with listener, listener.accept()[0] as sock:
            size, = struct.unpack('>I', client.read_exact(sock, 4))
            request = json.loads(client.read_exact(sock, size))
            seen.append(request)
            if kind == 'short':
                sock.sendall(b'\0')
                return
            if kind == 'oversize':
                sock.sendall(struct.pack('>I', client.FRAME_CAP + 1))
                return
            response = {'id': request['id'] if kind != 'wrong-id' else 'wrong', 'ok': kind != 'denied',
                        'result': {'leases': []}, 'error': {'code': 'unauthorized', 'message': 'denied'}}
            body = json.dumps(response).encode()
            sock.sendall(struct.pack('>I', len(body)) + body)
    worker = Thread(target=serve)
    worker.start()
    try:
        if kind == 'ok':
            assert client.rpc('ts-parent', endpoint, 'compute.status', {}) == {'leases': []}
        else:
            with pytest.raises(client.Refused):
                client.rpc('ts-parent', endpoint, 'compute.status', {})
    finally:
        worker.join(timeout=5)
    assert not worker.is_alive()
    assert seen[0]['caller'] == {'session_uid': 'ts-parent'}
    assert 'token_id' not in seen[0]['caller']


@pytest.mark.parametrize('action,extra,expected', [
    ('request', ['--cpus', '2', '--mem-gb', '8', '--duration', '300', '--purpose', 'retry-safe',
                 '--request-token', 'tok-retry-01'], {'request_token': 'tok-retry-01'}),
    ('status', ['--request-token', 'tok-retry-01'], {'request_token': 'tok-retry-01'}),
    ('status', ['--owner', 'agent:d:gone'], {'owner': 'agent:d:gone'}),
])
def test_request_token_and_owner_flags_are_forwarded(parents, monkeypatch, capsys, action, extra, expected):
    """#92: the API-first rollout is usable from the client before the MCP parameters ship."""
    calls = []
    def rpc(ident, endpoint, method, params):
        calls.append((method, params))
        return {'uid': 'ts-parent', 'caller_kind': 'session'} if method == 'ping' else {'status': 'ok'}
    monkeypatch.setattr(client, 'rpc', rpc)
    assert client.main([action, *extra]) == 0
    assert calls[1][0] == 'compute.' + action
    assert expected.items() <= calls[1][1].items()
    assert not {'actor', 'session_uid'} & calls[1][1].keys()
    capsys.readouterr()
