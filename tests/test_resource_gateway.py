"""Portal wire parity, authority checks and safe failure propagation."""
import asyncio
import os
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import httpx
import pytest
from pydantic import ValidationError

os.environ.setdefault('CM_DB_DSN', 'postgresql://unused')
os.environ.setdefault('CM_API_TOKEN', 'unused')
from api import resources as api


def context():
    conn = AsyncMock()
    pool = MagicMock()
    pool.acquire.return_value.__aenter__.return_value = conn
    return SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace(pool=pool))), conn


def actor(**updates):
    return api.ResourceActor(**({'pid': 'agent:d:session', 'daemon_id': 'd', 'session_uid': 'session'} | updates))


def test_untrusted_roles_and_bad_actor_rejected():
    with pytest.raises(ValidationError):
        api.ResourceUpdate(actor=actor(), id='vm', role='owner')
    with pytest.raises(api.HTTPException):
        actor(pid='owner').checked()


@pytest.mark.parametrize('category', ['prod', 'baseline'])
def test_ordinary_agent_cannot_promote_even_when_named_cm(category):
    request, _ = context()
    claimed = api.ResourceActor(**(actor().model_dump() | {'name': 'Compute-Manager', 'role': 'owner', 'global_perms': True}))
    with patch.dict(os.environ, {'CM_RESOURCE_COMPUTE_MANAGER_SESSION': '', 'CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID': ''}):
        with patch.object(api, 'portal_call', new_callable=AsyncMock) as call:
            with pytest.raises(api.HTTPException) as exc:
                asyncio.run(api.resource_update(api.ResourceUpdate(actor=claimed, id='vm', category=category), request))
    assert exc.value.status_code == 403
    call.assert_not_called()


@pytest.mark.parametrize('who,environment,allowed,role', [
    (api.ResourceActor(pid='owner'), {}, False, 'owner'),
    (actor(), {'CM_RESOURCE_COMPUTE_MANAGER_SESSION': 'session'}, False, 'compute-manager'),
    (actor(), {'CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID': 'mem-cm'}, True, 'compute-manager'),
])
def test_owner_and_explicit_cm_identity_promote(who, environment, allowed, role):
    request, conn = context()
    conn.fetchval.return_value = allowed
    env = {'CM_RESOURCE_COMPUTE_MANAGER_SESSION': '', 'CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID': ''} | environment
    with patch.dict(os.environ, env), patch.object(api, 'portal_call', new_callable=AsyncMock) as call:
        call.return_value = {'revision': 2}
        result = asyncio.run(api.resource_update(api.ResourceUpdate(actor=who, id='projects/p/disks/d', category='prod'), request))
    assert result == {'revision': 2}
    call.assert_awaited_once_with('PATCH', '/api/resources/metadata', actor=who.pid, role=role,
                                 payload={'id': 'projects/p/disks/d', 'category': 'prod'})
    if environment.get('CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID'):
        sql, pid, member = conn.fetchval.call_args.args
        assert "i.role='main'" in sql and "i.ended_at IS NULL" in sql and "m.status='active'" in sql
        assert (pid, member) == (who.pid, 'mem-cm')


def test_retired_or_assistant_member_cannot_promote():
    request, conn = context()
    conn.fetchval.return_value = False
    with patch.dict(os.environ, {'CM_RESOURCE_COMPUTE_MANAGER_SESSION': '', 'CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID': 'mem-cm'}):
        with pytest.raises(api.HTTPException) as exc:
            asyncio.run(api.resource_update(api.ResourceUpdate(actor=actor(), id='vm', category='baseline'), request))
    assert exc.value.status_code == 403


def test_agent_metadata_empty_text_and_read_payloads_are_preserved():
    request, _ = context()
    projection = {'total_hourly_usd': None, 'complete': False, 'gaps': ['unpriced']}
    with patch.dict(os.environ, {'CM_RESOURCE_COMPUTE_MANAGER_SESSION': '', 'CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID': ''}):
        with patch.object(api, 'portal_call', new_callable=AsyncMock, return_value=projection) as call:
            result = asyncio.run(api.resource_update(api.ResourceUpdate(actor=actor(), id='disk', notes='', category='temp'), request))
            assert result is projection
            assert call.call_args.kwargs['payload'] == {'id': 'disk', 'notes': '', 'category': 'temp'}
            assert asyncio.run(api.resources(api.ResourceRead(actor=actor()), request)) is projection
            call.assert_awaited_with('GET', '/api/resources', actor=actor().pid, role='agent')
            assert asyncio.run(api.compute_schedule(api.ResourceRead(actor=actor()), request)) is projection
            call.assert_awaited_with('GET', '/api/resources/bookings', actor=actor().pid, role='agent')


def test_portal_http_wire_and_token_rotation(tmp_path):
    filename = tmp_path / 'service-token'
    filename.write_text('synthetic-first')
    filename.chmod(0o600)
    captured = []

    def handler(request):
        captured.append(request)
        return httpx.Response(200, json={'revision': 7, 'total_hourly_usd': None})

    real_client = httpx.AsyncClient
    async def invoke():
        for token in ('synthetic-first', 'synthetic-rotated'):
            filename.write_text(token)
            with patch.object(api.httpx, 'AsyncClient', return_value=real_client(transport=httpx.MockTransport(handler))):
                result = await api.portal_call('PATCH', '/api/resources/metadata', actor='agent:d:s', role='agent', payload={'id': 'a/b', 'notes': ''})
                assert result['total_hourly_usd'] is None

    with patch.dict(os.environ, {'PORTAL_RESOURCES_URL': 'https://portal.example', 'PORTAL_RESOURCE_TOKEN_FILE': str(filename)}):
        asyncio.run(invoke())
    assert [r.headers['Authorization'] for r in captured] == ['Bearer synthetic-first', 'Bearer synthetic-rotated']
    assert captured[0].headers['X-CM-Actor'] == 'agent:d:s'
    assert captured[0].headers['X-CM-Role'] == 'agent'
    assert captured[0].url.path == '/api/resources/metadata'
    assert captured[0].content == b'{"id":"a/b","notes":""}'


@pytest.mark.parametrize('mode,url', [(0o644, 'https://portal.example'), (0o600, 'http://public.example'), (0o600, 'https://user:pass@portal.example')])
def test_bad_service_configuration_fails_closed(tmp_path, mode, url):
    filename = tmp_path / 'token'
    filename.write_text('synthetic-secret')
    filename.chmod(mode)
    with patch.dict(os.environ, {'PORTAL_RESOURCES_URL': url, 'PORTAL_RESOURCE_TOKEN_FILE': str(filename)}):
        with pytest.raises(api.HTTPException) as exc:
            api.service_config()
    assert exc.value.status_code == 503
    assert 'synthetic-secret' not in exc.value.detail


@pytest.mark.parametrize('status', [302, 401, 403, 409, 422, 500])
def test_upstream_failure_is_sanitized(status):
    real_client = httpx.AsyncClient
    client = real_client(transport=httpx.MockTransport(lambda _: httpx.Response(status, text='private upstream text')))
    with patch.object(api, 'service_config', return_value=('https://portal.example', 'synthetic-secret')):
        with patch.object(api.httpx, 'AsyncClient', return_value=client):
            with pytest.raises(api.HTTPException) as exc:
                asyncio.run(api.portal_call('GET', '/api/resources', actor='a', role='agent'))
    assert exc.value.status_code == (status if status in (403, 409, 422) else 502)
    assert 'private' not in exc.value.detail and 'synthetic-secret' not in exc.value.detail
