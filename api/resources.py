"""Authenticated CM gateway to the portal's single resource projection."""
import os
import stat
from pathlib import Path
from typing import Literal

import httpx
from fastapi import APIRouter, Depends, HTTPException, Request
from pydantic import BaseModel, ConfigDict, Field

from api.auth import verify_token

router = APIRouter(prefix='/resources', dependencies=[Depends(verify_token)])


class ResourceActor(BaseModel):
    # This envelope is stamped by the authenticated daemon, never an MCP arg.
    pid: str
    session_uid: str | None = None
    daemon_id: str | None = None

    def checked(self):
        if self.pid == 'owner' and not self.session_uid and not self.daemon_id:
            return self.pid
        if (not self.session_uid or not self.daemon_id or
                self.pid != f'agent:{self.daemon_id}:{self.session_uid}'):
            raise HTTPException(422, 'invalid caller identity')
        return self.pid


class ResourceRead(BaseModel):
    model_config = ConfigDict(extra='forbid')
    actor: ResourceActor


class ResourceUpdate(ResourceRead):
    id: str = Field(min_length=1, max_length=2048)
    notes: str | None = Field(default=None, max_length=10000)
    category: Literal['prod', 'baseline', 'temp'] | None = None
    purpose: str | None = Field(default=None, max_length=200)


def service_config():
    """Read per request so token rotation needs no process restart."""
    url = os.environ.get('PORTAL_RESOURCES_URL', '').rstrip('/')
    filename = os.environ.get('PORTAL_RESOURCE_TOKEN_FILE', '')
    if not url or not filename:
        raise HTTPException(503, 'portal resources service is not configured')
    try:
        path = Path(filename)
        with path.open() as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or stat.S_IMODE(info.st_mode) != 0o600:
                raise ValueError('token permissions')
            token = stream.read().strip()
        if not token or any(ch.isspace() for ch in token):
            raise ValueError('invalid token')
        parsed = httpx.URL(url)
        if parsed.scheme != 'https' and not (parsed.scheme == 'http' and parsed.host in ('localhost', '127.0.0.1', '::1')):
            raise ValueError('HTTPS required')
        if parsed.username or parsed.password or parsed.query or parsed.fragment:
            raise ValueError('invalid URL')
    except (OSError, ValueError, httpx.InvalidURL):
        raise HTTPException(503, 'portal resources service configuration is invalid') from None
    return url, token


async def portal_call(method, path, *, actor, role, payload=None, timeout=6):
    url, token = service_config()
    headers = {'Authorization': f'Bearer {token}', 'X-CM-Actor': actor, 'X-CM-Role': role}
    try:
        async with httpx.AsyncClient(timeout=timeout, follow_redirects=False) as client:
            response = await client.request(method, url + path, headers=headers, json=payload)
        if not response.is_success:
            # Never reflect arbitrary upstream bodies/headers or credentials.
            status = response.status_code if response.status_code in (403, 404, 409, 422) else 502
            raise HTTPException(status, f'portal resources request failed (HTTP {response.status_code})')
        return response.json()
    except (httpx.HTTPError, ValueError):
        raise HTTPException(502, 'portal resources service unavailable or invalid response') from None


async def actor_role(actor, pool):
    pid = actor.checked()
    if pid == 'owner':
        return 'owner'
    session = os.environ.get('CM_RESOURCE_COMPUTE_MANAGER_SESSION', '')
    if session and actor.session_uid == session:
        return 'compute-manager'
    member_id = os.environ.get('CM_RESOURCE_COMPUTE_MANAGER_MEMBER_ID', '')
    if member_id:
        async with pool.acquire() as conn:
            allowed = await conn.fetchval("""SELECT EXISTS(SELECT 1 FROM incarnations i
                JOIN members m ON m.id=i.member_id WHERE i.pid=$1 AND i.member_id=$2
                AND i.role='main' AND i.ended_at IS NULL AND m.status='active')""", pid, member_id)
        if allowed:
            return 'compute-manager'
    return 'agent'


@router.post('/list')
async def resources(body: ResourceRead, request: Request):
    body.actor.checked()
    return await portal_call('GET', '/api/resources', actor=body.actor.pid, role='agent')


@router.post('/schedule')
async def compute_schedule(body: ResourceRead, request: Request):
    body.actor.checked()
    return await portal_call('GET', '/api/resources/bookings', actor=body.actor.pid, role='agent')


@router.post('/update')
async def resource_update(body: ResourceUpdate, request: Request):
    role = await actor_role(body.actor, request.app.state.pool)
    if body.category in ('prod', 'baseline') and role not in ('owner', 'compute-manager'):
        raise HTTPException(403, 'only Owner or Compute-Manager may promote resources')
    payload = body.model_dump(exclude={'actor'}, exclude_none=True)
    return await portal_call('PATCH', '/api/resources/metadata', actor=body.actor.pid, role=role, payload=payload)
