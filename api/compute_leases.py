"""Compute lease API. Node operations are performed by the external executor.

All reservation transitions run under one PostgreSQL transaction advisory
lock. An uncertain remote operation holds capacity until reconciled.
"""
import base64
import binascii
import hashlib
import json
import logging
import os
import re
import shlex
import uuid
from dataclasses import replace
from datetime import datetime, timedelta, timezone
from pathlib import Path

from fastapi import APIRouter, Depends, HTTPException, Request
from fastapi.encoders import jsonable_encoder
from pydantic import BaseModel, ConfigDict, Field, field_validator, model_validator

from api.auth import verify_token
from dispatch.compute_scheduler import Box, Policy, booking_conflict, box_admits, duration_exceeded, earliest_fit_box, effective_policy, justification_missing, limit_reason, queue_eta, queue_order, request_eta, reservation_state, scheduling_policy, select_box, session_cap_blocked, slots_needed
from dispatch.compute_idle import Sample, idle_average, next_idle_action

router = APIRouter(prefix='/compute', dependencies=[Depends(verify_token)])
logger = logging.getLogger('cm.api.compute')
EP_WORD = re.compile(r'\bEP-[A-Z0-9][A-Z0-9-]*-\d{4}\b')
LOCK_KEY = 746392015
RECENT_LEASE_LIMIT = 50
STATUS_MAX_BYTES = 1024 * 1024
STATUS_DETAIL_BYTES = 16 * 1024
PENDING_ACTION_POSITION_LIMIT = 50
AMENDMENT_LIMIT = 20
# Ordinary lease reads, including the scheduler, never fetch the audit array.
# Keep this projection aligned with compute_leases, excluding amendments.
LEASE_COLUMNS_SQL = ', '.join('l.' + column for column in '''
    id owner team purpose priority class cpus mem_gb duration_seconds pinned
    status release_requested box cpuset slot_ids ssh_target workdir created_at
    granted_at expires_at released_at last_activity_at error justification
    iteration iteration_slug previous_iteration_box previous_iteration_workdir
    holder_name checkout_bytes_freed checkout_logical_bytes checkout_cleanup
    pin_strict affinity_fallback start_after boxes grant_refusals replaced_by
    iteration_placement_snapshot request_token request_fingerprint
'''.split())
# Shared by poll and status. A claim is reclaimable at its exact deadline.
ACTION_READY_SQL = """a.not_before <= {now} AND
    (a.status='pending' OR (a.status='claimed' AND a.claimed_until <= {now}))"""


class Actor(BaseModel):
    pid: str
    session_uid: str
    daemon_id: str
    task_id: str | None = None
    name: str | None = None

    def checked(self):
        if not self.session_uid or not self.daemon_id or self.pid != f'agent:{self.daemon_id}:{self.session_uid}':
            raise HTTPException(422, 'invalid caller identity')
        return self.pid


class LeaseRequest(BaseModel):
    model_config = ConfigDict(populate_by_name=True)
    actor: Actor
    cpus: int = Field(gt=0, strict=True)
    mem_gb: int = Field(gt=0, strict=True)
    duration: int = Field(gt=0, strict=True)
    priority: str
    purpose: str = Field(min_length=1, max_length=2000)
    lease_class: str = Field(alias='class')
    pinned: bool = False
    justification: str = Field(default='', max_length=2000)
    iteration: bool = False
    fresh: bool = False
    # Keep waiting for the warm box even past policy.affinity_wait_max_seconds.
    pin_strict: bool = False
    # Epoch seconds: not placed (and holding no box) before this time (Phase 2 #20).
    start_after: int | None = Field(default=None, gt=0, strict=True)
    # Only these pool boxes may take it (Phase 2 #16; 12-09 IBKR Gateway trusts only d7).
    boxes: list[str] | None = Field(default=None, min_length=1, max_length=8)
    # Phase 2 #92: unique per owner. A retry with the same token returns the request it
    # already made instead of filing a second one; compute_status(request_token=) finds it.
    request_token: str | None = Field(default=None, min_length=8, max_length=64,
                                      pattern=r'^[A-Za-z0-9._:-]+$')


class LeaseChange(BaseModel):
    actor: Actor
    lease_id: uuid.UUID
    duration: int | None = Field(default=None, gt=0, strict=True)
    # An operator releasing another holder's granted lease must say why (Phase 2 #17).
    reason: str | None = Field(default=None, max_length=500)


class LeaseAmend(BaseModel):
    model_config = ConfigDict(extra='forbid')
    actor: Actor
    lease_id: uuid.UUID
    duration_seconds: int | None = Field(default=None, gt=0, strict=True)
    mem_gb: int | None = Field(default=None, gt=0, strict=True)
    cpus: int | None = Field(default=None, gt=0, strict=True)

    @model_validator(mode='after')
    def has_changes(self):
        changes = self.model_dump(exclude_unset=True, exclude={'actor', 'lease_id'})
        if not changes or any(value is None for value in changes.values()):
            raise ValueError('provide duration_seconds, mem_gb or cpus as positive integers')
        return self


class StatusRequest(BaseModel):
    actor: Actor
    lease_id: uuid.UUID | None = None
    history: bool = False
    limit: int = Field(default=20, ge=1, le=RECENT_LEASE_LIMIT, strict=True)
    cursor: str = Field(default='', max_length=512)
    # Phase 2 #92: find the caller's request filed with this token, in any status.
    request_token: str | None = Field(default=None, min_length=8, max_length=64,
                                      pattern=r'^[A-Za-z0-9._:-]+$')
    # Phase 2 #92: an operator (queue_cancel_pids / quarantine_operator_pid) lists
    # another owner's live and queued leases, e.g. when the holder's session is gone.
    owner: str | None = Field(default=None, max_length=200)


def _history_cursor(row):
    value = [str(row['id']), (row['released_at'] or row['created_at']).isoformat()]
    return base64.urlsafe_b64encode(json.dumps(value).encode()).decode()


def _decode_history_cursor(cursor):
    try:
        ident, timestamp = json.loads(base64.b64decode(cursor, altchars=b'-_', validate=True))
        at = datetime.fromisoformat(timestamp)
        if at.tzinfo is None:
            raise ValueError('naive cursor')
        return uuid.UUID(ident), at
    except (ValueError, TypeError, binascii.Error) as exc:
        raise HTTPException(422, 'invalid history cursor') from exc


def _bounded_status_detail(value):
    """Keep small receipts intact, bound large arbitrary log/JUnit payloads."""
    def encoded(item):
        return json.dumps(jsonable_encoder(item), ensure_ascii=True).encode()

    original_bytes = len(encoded(value))
    if original_bytes <= STATUS_DETAIL_BYTES:
        return value, False

    def shorten(item, depth=0):
        if isinstance(item, str):
            # Keep the end of log tails; escaped Unicode still fits the budget.
            return item[-1024:]
        if depth >= 3:
            return '[truncated]'
        if isinstance(item, dict):
            return {str(k)[:128]: shorten(v, depth + 1) for k, v in list(item.items())[:20]}
        if isinstance(item, list):
            return [shorten(v, depth + 1) for v in item[-20:]]
        return item

    bounded = shorten(value)
    if len(encoded(bounded)) > STATUS_DETAIL_BYTES:
        # Preserve the outcome and artifact path even for wide nested receipts.
        bounded = {key: value[key][-256:] if isinstance(value[key], str) else value[key]
                   for key in ('rc', 'path', 'tail', 'error')
                   if isinstance(value, dict) and key in value and
                   isinstance(value[key], (str, int, bool, type(None)))}
        bounded['original_bytes'] = original_bytes
    return bounded, True


def _bounded_status_response(result):
    for lease in result['leases']:
        for key in ('last_run', 'checkout_cleanup', 'cleanup_skipped', 'error'):
            if key in lease:
                lease[key], truncated = _bounded_status_detail(lease[key])
                if truncated:
                    lease[key + '_truncated'] = True
    size = len(json.dumps(jsonable_encoder(result), ensure_ascii=True).encode())
    if size > STATUS_MAX_BYTES:
        raise HTTPException(413, 'compute_status exceeds 1 MiB; request a specific lease_id or a smaller history limit')
    return result


_logged_box_errors = {}


def _box_slots(item, policy):
    slots = item['slots']
    if not isinstance(slots, list) or any(not isinstance(s, str) for s in slots):
        raise TypeError('slots must be a list of CPU-list strings')
    cpus = [int(cpu) for slot in slots for cpu in slot.split(',')]
    if len(cpus) != len(set(cpus)) or any(len(s.split(',')) != policy.cpus_per_slot for s in slots):
        raise ValueError('slot CPU lists overlap or have the wrong size')
    return tuple(slots)


def _box(item, policy, p):
    """One pool entry as a Box. An invalid entry disables only its own box.

    A single bad box (e.g. caps left above a trimmed slot list, 12-07 22:35Z)
    used to make the whole pool invalid, so every compute call failed. Now the
    box is kept with configured_enabled=False and config_error set: it is never
    placed on, leases already on it still resolve and drain (its slots are kept
    when they parse), and compute_status names the error.
    """
    name = item['name']
    slots = ()
    try:
        slots = _box_slots(item, policy)
        if not isinstance(item.get('ssh_target'), str) or not re.fullmatch(
                r'[A-Za-z0-9][A-Za-z0-9_.@-]{0,127}', item['ssh_target']):
            raise ValueError('missing or invalid ssh_target')
        run_argv = item.get('run_argv')
        if run_argv is not None and (not isinstance(run_argv, list) or not run_argv or
                any(not isinstance(arg, str) or not arg or '\0' in arg for arg in run_argv)):
            raise ValueError('run_argv must be a non-empty list of non-empty command arguments')
        overrides = item.get('policy_overrides', {})
        allowed = {'max_slots_per_lease', 'max_slots_per_session', 'max_slots_per_team',
                   'long_max_seconds', 'mem_gb_per_slot'}
        if not isinstance(overrides, dict):
            raise TypeError('policy_overrides must be an object')
        if overrides.keys() - allowed:
            raise ValueError(f'unknown policy_overrides keys: {sorted(overrides.keys() - allowed)}')
        for key, value in overrides.items():
            if not isinstance(value, int) or isinstance(value, bool) or value <= 0:
                raise ValueError(f'policy_overrides.{key} must be a positive integer')
            maximum = (p['absolute_max_seconds'] if key == 'long_max_seconds' else
                       None if key == 'mem_gb_per_slot' else len(slots))
            if maximum is not None and value > maximum:
                raise ValueError(f'policy_overrides.{key} must be <= {maximum}')
        # EP-89-CAP-VALIDATOR-1214 (#89): a box session/team override is the holder's
        # overall allowance for a grant on that box (occupancy on every box counts), so
        # it may only raise the global cap; a lower value cannot mean "at most N here".
        for key in ('max_slots_per_session', 'max_slots_per_team'):
            if key in overrides and overrides[key] < p[key]:
                raise ValueError(f'policy_overrides.{key} ({overrides[key]}) is below the global {p[key]}; '
                                 'a box override can only raise this cap (it counts slots on all boxes)')
        reserved = item.get('reserved_slots', [])
        if (not isinstance(reserved, list) or any(not isinstance(s, str) for s in reserved) or
                len(set(reserved)) != len(reserved) or not set(reserved) <= set(slots)):
            raise ValueError('reserved_slots must be a duplicate-free list of the box\'s own slots')
        note = item.get('reserved_note', '')
        if not isinstance(note, str) or len(note) > 200:
            raise ValueError('reserved_note must be a string of at most 200 characters')
        stop_at = item.get('stop_at')
        if stop_at is not None:
            if not isinstance(stop_at, str) or not re.fullmatch(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ', stop_at):
                raise ValueError('stop_at must be a UTC time like 2026-12-09T23:30:00Z')
            stop_at = datetime.fromisoformat(stop_at[:-1]).replace(tzinfo=timezone.utc)
    except (KeyError, ValueError, TypeError, AttributeError) as exc:
        error = f'{type(exc).__name__}: {exc}'[:300]
        if _logged_box_errors.get(name) != error:
            logger.error('compute pool box %s disabled by its invalid entry: %s', name, error)
            _logged_box_errors[name] = error
        ssh_target = item.get('ssh_target') if isinstance(item.get('ssh_target'), str) else ''
        return Box(name, ssh_target, slots, False, config_error=error)
    _logged_box_errors.pop(name, None)
    return Box(name, item['ssh_target'], slots, item.get('enabled') is True,
               tuple(run_argv) if run_argv is not None else None, overrides,
               reserved_slots=frozenset(reserved), reserved_note=note, stop_at=stop_at)


def settings():
    path = os.environ.get('CM_COMPUTE_POOL_CONFIG')
    if not path:
        raise HTTPException(503, 'compute pool is not configured')
    try:
        data = json.loads(Path(path).read_text())
        p = data['policy']
        p.setdefault('transport_failure_threshold', 3)
        p.setdefault('transport_failure_window_seconds', 300)
        p.setdefault('action_claim_seconds', 240)
        for key in ('cpus_per_slot', 'mem_gb_per_slot', 'max_slots_per_session',
                    'max_slots_per_lease', 'max_slots_per_team', 'burst_max_seconds',
                    'long_max_seconds', 'absolute_max_seconds', 'idle_threshold_seconds',
                    'idle_answer_seconds', 'sample_max_gap_seconds', 'notice_limit',
                    'notice_expiry_guard_seconds', 'expiry_warning_seconds',
                    'reclaim_notice_grace_seconds', 'transport_failure_threshold', 'transport_failure_window_seconds', 'action_claim_seconds'):
            if not isinstance(p[key], int) or isinstance(p[key], bool) or p[key] <= 0:
                raise ValueError(f'{key} must be a positive integer')
        operator = p.get('quarantine_operator_pid')
        if operator is not None:
            if not isinstance(operator, str) or not re.fullmatch(r'agent:[^:]+:[^:]+', operator):
                raise ValueError('quarantine_operator_pid must be an agent:daemon_id:session_uid or null')
        p.setdefault('affinity_wait_max_seconds', 0)
        if (not isinstance(p['affinity_wait_max_seconds'], int) or isinstance(p['affinity_wait_max_seconds'], bool)
                or p['affinity_wait_max_seconds'] < 0):
            raise ValueError('affinity_wait_max_seconds must be a non-negative integer (0 = never fall back)')
        cancellers = p.get('queue_cancel_pids', [])
        if (not isinstance(cancellers, list) or len(cancellers) > 10 or
                any(not isinstance(pid, str) or not re.fullmatch(r'agent:[^:]+:[^:]+', pid) for pid in cancellers)):
            raise ValueError('queue_cancel_pids must be a list of at most 10 agent:daemon_id:session_uid')
        if p['action_claim_seconds'] < 210:
            raise ValueError('action_claim_seconds must be at least 210')
        if p['reclaim_notice_grace_seconds'] < 600:
            raise ValueError('reclaim_notice_grace_seconds must be at least 600')
        if not isinstance(p['idle_percent'], (int, float)) or isinstance(p['idle_percent'], bool) or not 0 < p['idle_percent'] <= 100:
            raise ValueError('idle_percent must be in (0, 100]')
        policy = Policy(**{k: p[k] for k in Policy.__dataclass_fields__})
        boxes = []
        names = set()
        for item in data['boxes']:
            name = item['name']
            if not isinstance(name, str) or not name or name in names:
                raise ValueError('box names must be unique non-empty strings')
            names.add(name)
            boxes.append(_box(item, policy, p))
        return p, boxes
    except (OSError, KeyError, ValueError, TypeError) as exc:
        raise HTTPException(503, f'invalid compute pool configuration: {exc}') from exc


def _pool(request):
    return request.app.state.pool


async def _lock(conn):
    await conn.execute('SELECT pg_advisory_xact_lock($1)', LOCK_KEY)


async def _rows(conn):
    return [dict(row) for row in await conn.fetch(
        f"""SELECT {LEASE_COLUMNS_SQL}, a.box AS iteration_affinity_box FROM compute_leases l
           LEFT JOIN compute_iteration_affinity a ON a.owner=l.owner AND l.iteration
           WHERE l.status IN ('queued','granting','active','releasing')""")]


async def _resolve_lease(conn, ident, owner=None):
    """Caller holds the lock; an operator inherits the first row's owner scope."""
    seen = set()
    while ident is not None:
        if ident in seen:
            raise HTTPException(409, 'lease replacement chain contains a cycle')
        seen.add(ident)
        row = await conn.fetchrow(f'SELECT {LEASE_COLUMNS_SQL} FROM compute_leases l WHERE id=$1 AND ($2::text IS NULL OR owner=$2)', ident, owner)
        if row is None:
            if len(seen) == 1:
                return None
            raise HTTPException(404, 'lease replacement not found')
        if owner is None:
            owner = row['owner']
        if row['replaced_by'] is None:
            return row
        ident = row['replaced_by']


def _fits_any_box(row, policy, boxes, *, check_justification=True):
    return any(box_admits(row, box, policy, check_justification=check_justification) for box in boxes)


def _duration_refusal(requested, policies):
    """Name the class limit a too-long request hit and the fix (Phase 2 #39)."""
    lease_class = requested.get('lease_class', requested.get('class'))
    duration = requested.get('duration', requested.get('duration_seconds'))
    limits = {'burst': max(c.burst_max_seconds for c in policies),
              'long': max(c.long_max_seconds for c in policies)}
    detail = (f'duration {duration}s exceeds the {lease_class} class maximum '
              f'({limits.get(lease_class)}s on any eligible box)')
    if lease_class == 'burst' and duration <= limits['long']:
        detail += f"; use class=long (max {limits['long']}s)"
    return detail


def _check_admission(requested, policy, boxes):
    policies = [effective_policy(policy, b) for b in boxes] or [policy]
    if not requested['purpose'].strip():
        raise HTTPException(422, 'purpose must not be blank')
    candidates = [candidate for candidate in policies if not duration_exceeded(requested, candidate)]
    if not candidates:
        raise HTTPException(422, _duration_refusal(requested, policies))
    candidates = [candidate for candidate in candidates
                  if slots_needed(requested, candidate) <= candidate.max_slots_per_session]
    if not candidates:
        raise HTTPException(422, 'request exceeds the configured per-session limit')
    if all(justification_missing(requested, candidate) for candidate in candidates):
        raise HTTPException(422, 'justification is required for requests above the per-lease slot cap')
    if not _fits_any_box(requested, policy, boxes):
        raise HTTPException(422, 'request cannot fit any configured box' + _drain_note(requested, policy, boxes))


def _drain_note(requested, policy, boxes):
    """#95: name the boxes among the request's own targets that only their stop_at
    (a maintenance drain) keeps out, so a temporary drain does not read as never."""
    named, pin = requested.get('boxes'), requested.get('iteration_affinity_box')
    draining = [b for b in boxes if b.stop_at and (not named or b.name in named) and (not pin or b.name == pin)
                and not box_admits(requested, b, policy)
                and box_admits(requested, replace(b, stop_at=None), policy)]
    if not draining:
        return ''
    return ('; ' + ', '.join(f'{b.name} stops at {b.stop_at:%Y-%m-%dT%H:%M:%SZ} (draining)' for b in draining)
            + ': ask for a duration that ends before it, or file again once it reopens')


def _justification_missing(row, policy, boxes):
    candidates = [b for b in boxes if box_admits(row, b, policy, check_justification=False)]
    return (all(justification_missing(row, effective_policy(policy, b)) for b in candidates)
            if candidates else justification_missing(row, policy))


def _json_object(value):
    # Some older writes stored a JSON string inside JSONB.
    for _ in range(2):
        if not isinstance(value, str):
            break
        try:
            value = json.loads(value)
        except ValueError:
            return None
    return value if isinstance(value, dict) else None


async def _record_activity(conn, lease_id, owner=None, *, answer=True, only_issued_notice=False):
    """Reset idleness and close out every notice already issued for this lease.

    Delivery acknowledgements may arrive after this transaction, so comparing
    their timestamps alone can incorrectly turn an answer into silence. CPU
    activity invalidates notices without mislabeling it as an owner answer.
    """
    if only_issued_notice:
        issued = await conn.fetchval("""SELECT EXISTS(SELECT 1 FROM compute_lease_notices n
            JOIN compute_lease_actions a ON a.id=n.action_id WHERE n.lease_id=$1
            AND a.kind IN ('idle_notice','reclaim_notice') AND n.answered_at IS NULL
            AND n.invalidated_at IS NULL)""", lease_id)
        if not issued:
            return False
    changed = await conn.fetchval('''UPDATE compute_leases SET last_activity_at=now()
        WHERE id=$1 AND ($2::text IS NULL OR owner=$2) RETURNING id''', lease_id, owner)
    if changed:
        field = 'answered_at' if answer else 'invalidated_at'
        await conn.execute(f'''UPDATE compute_lease_notices n SET {field}=now()
            FROM compute_lease_actions a WHERE n.action_id=a.id AND n.lease_id=$1
            AND a.kind IN ('idle_notice','reclaim_notice') AND n.{field} IS NULL''', lease_id)
    return bool(changed)


async def _action(conn, lease_id, kind, payload):
    action_id = uuid.uuid4()
    await conn.execute('INSERT INTO compute_lease_actions (id, lease_id, kind, payload) VALUES ($1,$2,$3,$4::jsonb)',
                       action_id, lease_id, kind, payload)
    return action_id


async def _owner_push(conn, row, text, dedupe):
    pieces = row['owner'].split(':', 2)
    if len(pieces) != 3 or pieces[0] != 'agent' or not pieces[1] or not pieces[2]:
        raise ValueError('invalid stored owner identity')
    return await conn.fetchval("""INSERT INTO item_pushes
        (daemon_id, session_uid, pid, kind, text, dedupe)
        VALUES ($1,$2,$3,'compute_lease',$4,$5)
        ON CONFLICT (dedupe) DO NOTHING RETURNING id""",
        pieces[1], pieces[2], row['owner'], text, dedupe)


# Phase 2 #28 / #38: a node refusing a grant for its free-space floor means the
# box's disk is low, not that the request is bad. Skip the box for a while and
# put the request back in the queue instead of failing it.
DISK_LOW_SECONDS = 600
MAX_GRANT_REQUEUES = 3


def _disk_refusal(reason):
    return isinstance(reason, str) and reason.startswith('insufficient free space')


def _disk_low_until(evidence, now):
    """The time a disk-low mark on a box lapses, or None when there is none."""
    raw = (evidence or {}).get('disk_low_until')
    try:
        until = datetime.fromisoformat(raw) if isinstance(raw, str) else None
    except ValueError:
        return None
    return until if until and until.tzinfo is not None and until > now else None


def _placement_boxes(boxes, box_rows, now):
    """Use the same enabled/disk-low snapshot for placement and queue status."""
    enabled = {r['name']: r for r in box_rows if r['enabled']}
    available, disk_low = [], {}
    for box in boxes:
        if not box.configured_enabled or box.name not in enabled:
            continue
        until = _disk_low_until(_json_object(enabled[box.name]['evidence']), now)
        if until:
            disk_low[box.name] = (box, until)
        else:
            available.append(box)
    return available, disk_low


async def _requeue_refused_grant(conn, lease):
    """Only after confirmed node release: a new identity isolates old RPCs."""
    ident = uuid.uuid4()
    await conn.execute("""INSERT INTO compute_leases
        (id,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,
         justification,status,created_at,iteration,iteration_slug,
         previous_iteration_box,previous_iteration_workdir,holder_name,
         pin_strict,start_after,boxes,grant_refusals,amendments)
        SELECT $2,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,
               justification,'queued',created_at,iteration,iteration_slug,
               previous_iteration_box,previous_iteration_workdir,holder_name,
               pin_strict,start_after,boxes,grant_refusals,amendments
        FROM compute_leases WHERE id=$1""", lease['id'], ident)
    await conn.execute("""UPDATE compute_leases SET status='failed', released_at=now(),
        error=$2, replaced_by=$3 WHERE id=$1""", lease['id'], f"{lease['error']}; requeued as {ident}", ident)
    await _owner_push(conn, lease,
        f"[cm-lease] lease {lease['id']} grant refused; requeued as {ident}; "
        "the request is back in the queue in its original place",
        f"compute-lease-requeued:{lease['id']}")
    return ident


async def _restore_unsent_iteration(conn, row, snapshot):
    affinity = snapshot['affinity']
    if affinity is None:
        await conn.execute('DELETE FROM compute_iteration_affinity WHERE owner=$1', row['owner'])
    else:
        await conn.execute("""INSERT INTO compute_iteration_affinity(owner,box,slug,workdir)
            VALUES ($1,$2,$3,$4) ON CONFLICT(owner) DO UPDATE
            SET box=EXCLUDED.box,slug=EXCLUDED.slug,workdir=EXCLUDED.workdir""",
            row['owner'], affinity['box'], affinity['slug'], affinity['workdir'])
    # Restore only placement effects. In particular, fresh requests may have
    # previous_iteration_* metadata before placement that must be retained.
    await conn.execute("""UPDATE compute_leases SET iteration_placement_snapshot=NULL,
        affinity_fallback=$2::jsonb,previous_iteration_box=$3,previous_iteration_workdir=$4 WHERE id=$1""",
        row['id'], snapshot['affinity_fallback'], snapshot['previous_iteration_box'],
        snapshot['previous_iteration_workdir'])


async def _cancel_unsent_disk_grants(conn, box):
    # Poll and completion hold the same advisory lock. claimed_until survives
    # claim expiry/retry: a pending action alone does not prove it was unsent.
    rows = await conn.fetch(f"""SELECT {LEASE_COLUMNS_SQL}, a.id AS action_id FROM compute_leases l
        JOIN compute_lease_actions a ON a.lease_id=l.id
        WHERE l.box=$1 AND l.status='granting' AND a.kind='grant'
          AND a.status='pending' AND a.claimed_until IS NULL AND a.result IS NULL
          AND NOT EXISTS (SELECT 1 FROM compute_lease_actions old
              WHERE old.lease_id=l.id AND old.kind='grant'
                AND (old.claimed_until IS NOT NULL OR old.status='claimed'
                     OR (old.result IS NOT NULL AND old.result->>'cancelled' IS NULL)))""", box)
    for row in rows:
        if row['iteration']:
            snapshot = _json_object(row['iteration_placement_snapshot'])
            if snapshot is None:
                # A pre-migration placement has no recoverable prior affinity.
                # Let its receipt reconcile it, as for an attempted grant.
                logger.warning('keeping unsent iteration grant %s: no prior affinity snapshot', row['id'])
                continue
            await _restore_unsent_iteration(conn, row, snapshot)
        await conn.execute("""UPDATE compute_lease_actions SET status='done',
            result='{"cancelled":"disk low before grant was sent"}'::jsonb WHERE id=$1""", row['action_id'])
        if row['release_requested']:
            await conn.execute("""UPDATE compute_leases SET status='released', released_at=now(),
                error='grant cancelled: disk low before grant was sent' WHERE id=$1""", row['id'])
            detail = 'released'
        else:
            # No RPC ever left the service, so this identity is safe to reuse,
            # including iteration requests (their prior affinity is restored).
            await conn.execute("""UPDATE compute_leases SET status='queued', box=NULL, cpuset=NULL,
                slot_ids=NULL, expires_at=NULL, ssh_target=NULL, pinned=false, granted_at=NULL,
                error=NULL, last_activity_at=now() WHERE id=$1""", row['id'])
            detail = 'back in the queue in its original place'
        await _owner_push(conn, row,
            f"[cm-lease] lease {row['id']} grant cancelled before being sent: disk low on {box}; {detail}",
            f"compute-lease-unsent-disk-low:{row['action_id']}")


async def _mark_disk_low(conn, box, reason):
    row = await conn.fetchrow('SELECT evidence FROM compute_boxes WHERE name=$1', box)
    if row is None:
        return
    evidence = _json_object(row['evidence']) or {}
    evidence['disk_low_until'] = (datetime.now(timezone.utc) + timedelta(seconds=DISK_LOW_SECONDS)).isoformat()
    evidence['disk_low_reason'] = reason[:500]
    await conn.execute('UPDATE compute_boxes SET evidence=$2::jsonb WHERE name=$1', box, evidence)
    await _cancel_unsent_disk_grants(conn, box)
    logger.warning('compute box %s marked disk-low for %ds: %s', box, DISK_LOW_SECONDS, reason)


async def _quarantine_box(conn, box, reason, lease, policy, *, transport=False):
    # The caller holds the scheduling advisory lock. Older writes may have
    # encoded JSON twice, so inspect the decoded object rather than SQL ->>.
    row = await conn.fetchrow('SELECT evidence FROM compute_boxes WHERE name=$1', box)
    if row is None:
        raise ValueError(f'unknown compute box {box}')
    evidence = _json_object(row['evidence']) or {}
    original = evidence.get('quarantine_reason')
    existing_outage = evidence.get('transport_outage_id')
    transport_quarantined = evidence.get('transport_quarantined') is True
    history = evidence.get('quarantine_reasons')
    if not isinstance(history, list):
        history = [original] if original else []
    if reason in history or reason == original:
        await conn.execute('UPDATE compute_boxes SET enabled=false WHERE name=$1', box)
        return False
    evidence['quarantine_reason'] = original or reason
    evidence['quarantine_reasons'] = [*history, reason]
    if transport:
        if not existing_outage:
            evidence['transport_outage_id'] = str(uuid.uuid4())
        evidence['transport_quarantined'] = True
    await conn.execute("""UPDATE compute_boxes SET enabled=false, ever_enabled=true, checked_at=now(),
        evidence=$2::jsonb WHERE name=$1""", box, evidence)
    if transport and transport_quarantined:
        return False
    logger.warning('compute box %s quarantined: %s', box, reason)
    operator = policy.get('quarantine_operator_pid')
    if operator and operator != lease['owner']:
        await _owner_push(conn, {'owner': operator},
            f"[cm-lease] box {box} quarantined: {reason}; manual review required",
            f'compute-box-quarantine-operator:{uuid.uuid4()}')
    return True


async def _record_transport_failure(conn, lease, policy, action):
    box = lease['box']
    evidence = _json_object(await conn.fetchval('SELECT evidence FROM compute_boxes WHERE name=$1', box)) or {}
    attempt = f"{action['id']}:{action['claimed_until']}"
    if evidence.get('last_transport_failure_attempt') == attempt:
        return
    evidence['last_transport_failure_attempt'] = attempt
    evidence.setdefault('transport_outage_id', str(uuid.uuid4()))
    now = await conn.fetchval('SELECT clock_timestamp()')
    try:
        started = datetime.fromisoformat(evidence['transport_failure_started_at'])
        if started.tzinfo is None or started > now:
            raise ValueError('invalid transport failure start')
    except (KeyError, TypeError, ValueError):
        started = now
        evidence['transport_failure_started_at'] = now.isoformat()
    count = evidence.get('consecutive_transport_failures', 0)
    count = count if type(count) is int and count >= 0 else 0
    evidence['consecutive_transport_failures'] = count + 1
    await conn.execute('UPDATE compute_boxes SET evidence=$2::jsonb WHERE name=$1', box, evidence)
    if (count + 1 >= policy['transport_failure_threshold'] and
            (now - started).total_seconds() >= policy['transport_failure_window_seconds']):
        reason = 'consecutive transport failures'
        await _quarantine_box(conn, box, reason, lease, policy, transport=True)
        await _outage_owner_push(conn, lease,
            f"[cm-lease] box {box} quarantined after transport failures; lease {lease['id']} is awaiting reconciliation")


async def _record_transport_success(conn, box):
    evidence = _json_object(await conn.fetchval('SELECT evidence FROM compute_boxes WHERE name=$1', box)) or {}
    evidence.pop('consecutive_transport_failures', None)
    evidence.pop('last_transport_failure_attempt', None)
    evidence.pop('transport_failure_started_at', None)
    if not evidence.get('quarantine_reason'):
        evidence.pop('transport_outage_id', None)
    await conn.execute('UPDATE compute_boxes SET evidence=$2::jsonb WHERE name=$1', box, evidence)


async def _outage_owner_push(conn, lease, text):
    evidence = _json_object(await conn.fetchval('SELECT evidence FROM compute_boxes WHERE name=$1', lease['box'])) or {}
    outage = evidence['transport_outage_id']
    await _owner_push(conn, lease, text, f"compute-lease-outage:{lease['id']}:{outage}")


async def _expired_retry_notice(conn, lease, policy, kind, reason, transport):
    quarantine = f'expired {kind} remains unconfirmed after retryable node error'
    evidence = _json_object(await conn.fetchval('SELECT evidence FROM compute_boxes WHERE name=$1', lease['box'])) or {}
    if not transport or evidence.get('transport_quarantined') is True:
        await _quarantine_box(conn, lease['box'], quarantine, lease, policy, transport=True)
        detail = f"box {lease['box']} quarantined"
    else:
        detail = f"box {lease['box']} transport failures under observation"
    await _outage_owner_push(conn, lease,
        f"[cm-lease] lease {lease['id']} expired while {kind} remains unconfirmed; {detail}: {reason}")


async def _notice_action(conn, row, kind, extra=None):
    payload = {'box': row['box'], 'owner': row['owner'], **(extra or {})}
    action_id = await _action(conn, row['id'], kind, payload)
    text = {
        'idle_notice': f"[cm-lease] lease {row['id']} is idle; release, extend, or check its status",
        'reclaim_notice': f"[cm-lease] lease {row['id']} may be reclaimed after two unanswered idle notices",
        'expiry_notice': f"[cm-lease] lease {row['id']} is approaching expiry",
    }[kind]
    push_id = await _owner_push(conn, row, text, f'compute-lease:{action_id}')
    await conn.execute('INSERT INTO compute_lease_notices (action_id, lease_id, push_id, answer_tracking) VALUES ($1,$2,$3,true)',
                       action_id, row['id'], push_id)


async def _schedule(conn, policy_data, boxes):
    policy = scheduling_policy(Policy(**{k: policy_data[k] for k in Policy.__dataclass_fields__}), boxes)
    box_rows = await conn.fetch('SELECT name, enabled, evidence FROM compute_boxes WHERE enabled')
    boxes, _ = _placement_boxes(boxes, box_rows, datetime.now(timezone.utc))
    rows = await _rows(conn)
    held_boxes = set()
    deferred_boxes = {}
    now = datetime.now(timezone.utc)
    wait_max = policy_data.get('affinity_wait_max_seconds', 0)
    busy = None  # #118: unfinished node actions per box, loaded on the first real choice
    for row in queue_order(rows):
        if _not_started(row, now):
            continue
        affinity = await conn.fetchrow('SELECT box,slug,workdir FROM compute_iteration_affinity WHERE owner=$1', row['owner']) if row.get('iteration') else None
        pinned_box = affinity['box'] if affinity and affinity['box'] else None
        unpinned_from = None
        if _affinity_fallback(row, pinned_box, wait_max, now):
            # Waited past the limit: any box that fits, the warm one first.
            unpinned_from, pinned_box = pinned_box, None
            row['iteration_affinity_box'] = None
        candidates = sorted(boxes, key=lambda b: b.name != unpinned_from) if unpinned_from else boxes
        if row.get('boxes'):
            candidates = [b for b in candidates if b.name in row['boxes']]
        eligible_boxes = [b for b in candidates if (not pinned_box or b.name == pinned_box)
                          and box_admits(row, b, policy)
                          and not session_cap_blocked(row, rows, effective_policy(policy, b))
                          and not booking_conflict(row, b, rows, policy, now)]
        # A box that is disabled or too small cannot help this request yet;
        # it must not hold up its team or reserve other boxes.
        if not eligible_boxes:
            continue
        # Yield capacity to other teams, but never let this team's later
        # requests pass its soft-cap-deferred head on the boxes that head
        # could use. Elsewhere (e.g. while the head is pinned to one box)
        # they may still be placed.
        eligible_boxes = [b for b in eligible_boxes if b.name not in deferred_boxes.get(row['team'], ())]
        if not eligible_boxes:
            continue
        capped = eligible_boxes
        eligible_boxes = [b for b in eligible_boxes if limit_reason(row, rows, policy, boxes, box=b, now=now) is None]
        if not eligible_boxes:
            deferred_boxes.setdefault(row['team'], set()).update(b.name for b in capped)
            continue
        free_boxes = [b for b in eligible_boxes if b.name not in held_boxes]
        choice = None
        if unpinned_from:
            # Past the affinity wait the warm box is still tried first (Swarm-Coord 3aa11b44):
            # its pending actions must not send the request to a fresh workspace elsewhere.
            warm = [b for b in free_boxes if b.name == unpinned_from]
            if warm:
                choice = select_box(row, rows, warm, policy, enabled_boxes=boxes, now=now)
        if choice is None and free_boxes:
            if busy is None:
                busy = await _box_action_counts(conn)
            choice = select_box(row, rows, free_boxes, policy, enabled_boxes=boxes, now=now, busy=busy)
        if not choice:
            # Hold for it only the box where it fits soonest; the others may
            # still serve later, smaller requests (EP-LEASE-BACKFILL-1208).
            held_boxes.update(_capacity_hold(row, rows, eligible_boxes, held_boxes, policy))
            continue
        box, selected = choice
        if row.get('iteration'):
            snapshot = {'affinity': dict(affinity) if affinity else None,
                        'affinity_fallback': _json_object(row.get('affinity_fallback')),
                        'previous_iteration_box': row.get('previous_iteration_box'),
                        'previous_iteration_workdir': row.get('previous_iteration_workdir')}
            await conn.execute('UPDATE compute_leases SET iteration_placement_snapshot=$2::jsonb WHERE id=$1',
                               row['id'], snapshot)
        expires = datetime.now(timezone.utc) + timedelta(seconds=row['duration_seconds'])
        cpuset = ','.join(selected)
        await conn.execute("UPDATE compute_leases SET status='granting', box=$2, cpuset=$3, slot_ids=$4, expires_at=$5, ssh_target=$6, pinned=true WHERE id=$1",
                           row['id'], box.name, cpuset, list(selected), expires, box.ssh_target)
        if unpinned_from and box.name != unpinned_from:
            waited = int((now - _queued_since(row)).total_seconds())
            fallback = {'from_box': unpinned_from, 'waited_s': waited, 'to_box': box.name, 'at': now.isoformat()}
            # Like fresh=true: a new workspace on the new box; the warm one stays where it was.
            await conn.execute("""UPDATE compute_leases SET affinity_fallback=$2::jsonb,
                previous_iteration_box=$3, previous_iteration_workdir=$4 WHERE id=$1""",
                row['id'], fallback, unpinned_from,
                affinity['workdir'] or '/home/cmlease/owners/' + affinity['slug'])
            logger.info('compute lease %s unpinned from %s after %ds queued; granted on %s',
                        row['id'], unpinned_from, waited, box.name)
        if row.get('iteration'):
            await conn.execute("""INSERT INTO compute_iteration_affinity(owner,slug,box)
                VALUES ($1,$2,$3) ON CONFLICT(owner) DO UPDATE SET slug=EXCLUDED.slug,box=EXCLUDED.box""",
                row['owner'], row['iteration_slug'], box.name)
        await _action(conn, row['id'], 'grant', dict(box=box.name, owner=row['owner'],
                      slots=len(selected), mem_gb=row['mem_gb'], pin=cpuset,
                      expires_epoch=int(expires.timestamp()), iteration=row.get('iteration', False),
                      iteration_slug=row.get('iteration_slug')))
        row.update(status='granting', box=box.name, slot_ids=list(selected), expires_at=expires)
        # #118: this grant queues one more node action on the box for the rest of the pass.
        if busy is None:
            busy = await _box_action_counts(conn)  # already includes the grant action just queued
        else:
            busy[box.name] = busy.get(box.name, 0) + 1
        if row.get('iteration'):
            row['iteration_affinity_box'] = box.name


async def _box_action_counts(conn):
    """#118: unfinished node actions per box, read once per scheduling pass."""
    counts = await conn.fetch("""SELECT l.box, count(*) AS n
        FROM compute_lease_actions a JOIN compute_leases l ON l.id=a.lease_id
        WHERE a.status <> 'done' AND a.kind IN ('grant','extend','release','cleanup') AND l.box IS NOT NULL
        GROUP BY l.box""")
    return {row['box']: row['n'] for row in counts}


START_AFTER_MAX_SECONDS = 7 * 24 * 3600


def _not_started(row, now):
    """A request whose start_after is still ahead: listed, but invisible to
    placement, box holds, extensions and idle checks (Phase 2 #20)."""
    start = row.get('start_after')
    return bool(start and start > now)


def _queued_since(row):
    """When a request started competing for capacity: its start_after if set."""
    start = row.get('start_after')
    return max(row['created_at'], start) if start else row['created_at']


def _affinity_fallback(row, pinned_box, wait_max, now):
    """A queued iteration request pinned to a box may go anywhere once it has
    waited wait_max seconds (policy.affinity_wait_max_seconds; 0 = never),
    unless it asked for pin_strict. EP-LEASE-AFFINITY-WAIT-600-1208."""
    if not pinned_box or not wait_max or row.get('pin_strict'):
        return False
    return (now - _queued_since(row)).total_seconds() >= wait_max


def _capacity_hold(row, rows, eligible_boxes, held_boxes, policy):
    """Box names a request that cannot be placed now keeps for itself.

    Only the FIRST capacity-blocked request in queue order holds anything, and
    only the box where it can be placed soonest; later blocked requests wait
    without holding, so every other free pair backfills (EP-LEASE-BACKFILL-1208
    .x2). When no expiry says where it would fit first, it keeps every box it
    could use, as before.
    """
    if held_boxes:
        return set()
    open_boxes = list(eligible_boxes)
    first = earliest_fit_box(row, rows, open_boxes, policy)
    return {first.name} if first else {b.name for b in open_boxes}


def _disk_low_wait(row, policy, boxes, disk_low, now, wait_max=0):
    if _not_started(row, now):
        return None
    affinity = row.get('iteration_affinity_box') if row.get('iteration') else None
    if _affinity_fallback(row, affinity, wait_max, now):
        affinity = None
        row = dict(row, iteration_affinity_box=None)

    def admits(box):
        return ((not affinity or box.name == affinity)
                and (not row.get('boxes') or box.name in row['boxes'])
                and box_admits(row, box, policy))

    if any(admits(box) for box in boxes):
        return None
    return '; '.join(f'disk low on {name} until {until:%H:%MZ}'
                     for name, (box, until) in disk_low.items() if admits(box)) or None


def _cap_text(policy, boxes, key, unit):
    """#90: name the cap that actually applies. A box override raises (or lowers) the
    holder's overall allowance for a grant placed on that box; occupancy on every
    box still counts against it (per-box overrides, 12-06)."""
    text = f'{getattr(policy, key)} slots per {unit}'
    own = [f'{b.policy_overrides[key]} for a grant on {b.name}' for b in boxes if key in b.policy_overrides]
    if own and len(own) == len(boxes):
        return ', '.join(own) + f' (slots per {unit} on all boxes)'
    return text + ('; ' + ', '.join(own) if own else '')


def _queue_waits(rows, policy, boxes, wait_max=0, now=None, *, disk_low=None):
    """Why each queued request is not granted, by walking the queue as _schedule does.

    Read-only: runs on copies, so a request _schedule would grant on its next
    pass occupies its slots for the requests behind it here too. ``boxes`` are
    the enabled boxes; rows come from _rows (with iteration_affinity_box).
    Keep the order of checks identical to _schedule.
    """
    rows = [dict(row) for row in rows]
    now = now or datetime.now(timezone.utc)
    held_boxes, deferred_boxes, waits, stop_notes = set(), {}, {}, {}
    enabled_names = {b.name for b in boxes}
    for row in queue_order(rows):
        if _not_started(row, now):
            waits[row['id']] = 'scheduled to start at ' + row['start_after'].isoformat()
            continue
        affinity = row.get('iteration_affinity_box') if row.get('iteration') else None
        unpinned_from = None
        if _affinity_fallback(row, affinity, wait_max, now):
            unpinned_from, affinity = affinity, None
            row['iteration_affinity_box'] = None
        pinned = (f' (pinned to {affinity})' if affinity else
                  f' (unpinned from {unpinned_from} after {wait_max}s)' if unpinned_from else
                  f" (boxes: {', '.join(row['boxes'])})" if row.get('boxes') else '')
        candidates = sorted(boxes, key=lambda b: b.name != unpinned_from) if unpinned_from else boxes
        if row.get('boxes'):
            candidates = [b for b in candidates if b.name in row['boxes']]
        admitting = [b for b in candidates if (not affinity or b.name == affinity) and box_admits(row, b, policy)]
        # #95: a box held out only by its stop_at (a maintenance drain) is named, so
        # the wait does not read as "no box fits" or as capacity elsewhere.
        stopped = [b for b in candidates if b.stop_at and (not affinity or b.name == affinity)
                   and b not in admitting and box_admits(row, replace(b, stop_at=None), policy)]
        if stopped:
            stop_notes[row['id']] = '; ' + ', '.join(
                f'{b.name} stops at {b.stop_at:%Y-%m-%dT%H:%M:%SZ} (draining, no grant that outlives it)'
                for b in stopped)
        eligible_boxes = [b for b in admitting if not session_cap_blocked(row, rows, effective_policy(policy, b))]
        if not eligible_boxes:
            disk_wait = _disk_low_wait(row, policy, boxes, disk_low or {}, now, wait_max)
            if admitting:
                waits[row['id']] = 'session cap (' + _cap_text(policy, admitting, 'max_slots_per_session', 'session') + ')'
            elif disk_wait:
                waits[row['id']] = disk_wait
            elif affinity:
                # Phase 2 #41: a pin to a disabled/stopped box waits for that box.
                waits[row['id']] = (f'its pinned box {affinity} is not enabled; it waits for that box '
                                    '(refile with --fresh, or without pin_strict, to run elsewhere)'
                                    if affinity not in enabled_names else
                                    f'its iteration box {affinity} cannot take it')
            else:
                waits[row['id']] = 'no enabled box fits'
            continue
        eligible_boxes = [b for b in eligible_boxes if b.name not in deferred_boxes.get(row['team'], ())]
        if not eligible_boxes:
            waits[row['id']] = 'behind an earlier request of its team held by the team cap' + pinned
            continue
        capped = eligible_boxes
        reasons = {b.name: limit_reason(row, rows, policy, boxes, box=b, now=now) for b in capped}
        eligible_boxes = [b for b in capped if reasons[b.name] is None]
        if not eligible_boxes:
            deferred_boxes.setdefault(row['team'], set()).update(b.name for b in capped)
            # #90: report what limit_reason found per box (an override can lift the
            # global justification need), and name the cap of the boxes it blocks on.
            teamed = [b for b in capped if reasons[b.name] == 'soft_team']
            waits[row['id']] = ('team soft cap (' + _cap_text(policy, teamed, 'max_slots_per_team', 'team') + ')'
                                if teamed else 'justification required') + pinned
            continue
        free_boxes = [b for b in eligible_boxes if b.name not in held_boxes]
        choice = select_box(row, rows, free_boxes, policy, enabled_boxes=boxes, now=now)
        if not choice:
            names = ', '.join(b.name for b in eligible_boxes)
            waits[row['id']] = (f'capacity on {names}' if free_boxes else
                                f'capacity on {names}, held for an earlier request') + pinned
            held_boxes.update(_capacity_hold(row, rows, eligible_boxes, held_boxes, policy))
            continue
        box, selected = choice
        waits[row['id']] = f'grantable now on {box.name}' + pinned
        row.update(status='granting', box=box.name, slot_ids=list(selected))
    for lease_id, note in stop_notes.items():
        if lease_id in waits and not waits[lease_id].startswith('grantable now'):
            waits[lease_id] += note
    return waits


def _queue_summary(rows, policy, boxes, now, *, head=10, wait_max=0, disk_low=None):
    """All-holder queue depth, oldest wait and the first entries with their rule."""
    ordered = queue_order(rows)
    waits = _queue_waits(rows, policy, boxes, wait_max, now, disk_low=disk_low) if ordered else {}
    by_priority = {}
    for row in ordered:
        by_priority[row['priority']] = by_priority.get(row['priority'], 0) + 1
    oldest = min((row['created_at'] for row in ordered), default=None)
    return {
        'depth': len(ordered),
        'by_priority': by_priority,
        'oldest_queued_at': oldest,
        'oldest_wait_seconds': int((now - oldest).total_seconds()) if oldest else None,
        'head': [{'position': i + 1, 'lease_id': row['id'], 'priority': row['priority'],
                  'holder': row.get('holder_name') or row['owner'], 'team': row['team'],
                  'cpus': row['cpus'], 'mem_gb': row['mem_gb'], 'class': row.get('class'),
                  'duration': row.get('duration_seconds'), 'queued_at': row['created_at'],
                  'waiting_for': waits.get(row['id'])}
                 for i, row in enumerate(ordered[:head])],
    }


def _safe_queue_summary(rows, policy, boxes, now, wait_max=0, *, disk_low=None):
    """The summary is advisory; a fault in it must not take compute_status down."""
    try:
        return _queue_summary(rows, policy, boxes, now, wait_max=wait_max, disk_low=disk_low)
    except Exception:  # logged; every caller's own status still answers
        logger.exception('compute queue summary failed')
        return {'unavailable': True}


def _public(row, boxes):
    result = dict(row)
    result.pop('holder_name', None)  # Schedule-only metadata; preserve compute_status wire shape.
    amendments = result.pop('amendments', None)
    if amendments is not None:
        result.update(amendments_count=len(amendments), last_amendment=amendments[-1] if amendments else None)
    result.setdefault('amendments_count', 0)
    result.setdefault('last_amendment', None)
    if row['status'] == 'active':
        if row['ssh_target'] and row['workdir']:
            box = next((b for b in boxes if b.name == row['box']), None)
            if box and box.run_argv:
                remote = ['sudo', '-n', '/usr/local/bin/cm-lease', 'run', '--lease-id', str(row['id'])]
                # `gcloud --command` takes one shell string. Quote each
                # appended job argument remotely, preserving the prefix API.
                code = (f'import os, shlex, sys; argv = {list(box.run_argv)!r}; '
                        f'command = {remote!r} + sys.argv[1:]; '
                        "os.execvp(argv[0], argv + ['--command', shlex.join(command)])")
                result['run_prefix'] = shlex.join(['python3', '-c', code])
            else:
                result['run_prefix'] = (f"ssh {shlex.quote(row['ssh_target'])} sudo -n /usr/local/bin/cm-lease run "
                                        f"--lease-id {row['id']}")
    return result


@router.post('/request')
async def request_lease(body: LeaseRequest, request: Request):
    owner = body.actor.checked()
    p, boxes = settings()
    if body.request_token:
        # #92: a retry of a request already filed returns it, even if admission would now
        # refuse (a drain, a lower cap); checked again under the same lock below.
        async with _pool(request).acquire() as conn, conn.transaction():
            await _lock(conn)
            replay = await _replay_token(conn, p, boxes, body, owner)
        if replay:
            return replay
    if body.priority not in ('v221-gate', 'normal', 'low') or body.lease_class not in ('burst', 'long'):
        raise HTTPException(422, 'invalid priority or class; priority must be v221-gate, normal, or low; class must be burst or long')
    policy = Policy(**{k: p[k] for k in Policy.__dataclass_fields__})
    requested = body.model_dump()
    _check_admission(requested, policy, boxes)
    if body.fresh and not body.iteration:
        raise HTTPException(422, 'fresh requires iteration=true')
    if body.pin_strict and (not body.iteration or body.fresh):
        raise HTTPException(422, 'pin_strict requires iteration=true without fresh')
    named_boxes = None
    if body.boxes is not None:
        if body.iteration:
            raise HTTPException(422, 'boxes cannot be combined with iteration (an iteration lease follows its workspace)')
        known = {b.name for b in boxes}
        named_boxes = sorted(set(body.boxes))
        unknown = [name for name in named_boxes if name not in known]
        if unknown:
            raise HTTPException(422, 'unknown box(es): ' + ', '.join(unknown))
    start_after = None
    if body.start_after is not None:
        start_after = datetime.fromtimestamp(body.start_after, tz=timezone.utc)
        now = datetime.now(timezone.utc)
        if start_after > now + timedelta(seconds=START_AFTER_MAX_SECONDS):
            raise HTTPException(422, 'start_after must be within 7 days')
        if start_after <= now:
            start_after = None  # already due: an ordinary request
    ident = uuid.uuid4()
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        replay = await _replay_token(conn, p, boxes, body, owner)
        if replay:
            return replay
        enabled = {r['name'] for r in await conn.fetch('SELECT name FROM compute_boxes WHERE enabled')}
        enabled_boxes = [b for b in boxes if b.configured_enabled and b.name in enabled]
        preexisting = await conn.fetchrow('SELECT * FROM compute_iteration_affinity WHERE owner=$1', owner) if body.iteration and not body.fresh else None
        if preexisting and preexisting['box']:
            requested['iteration_affinity_box'] = preexisting['box']
            _check_admission(requested, policy, [b for b in boxes if b.name == preexisting['box']])
        if named_boxes:
            named = [b for b in boxes if b.name in named_boxes]
            if not _fits_any_box(requested, policy, named):
                note = _drain_note(requested, policy, named)
                raise HTTPException(409, ('none of the named boxes can fit this request now' + note) if note else
                                    'none of the named boxes can ever fit this request')
        elif not _fits_any_box(requested, policy, enabled_boxes) and not preexisting:
            raise HTTPException(409, 'no enabled box fits this request' + _drain_note(requested, policy, enabled_boxes))
        iteration_slug = None
        previous = None
        if body.iteration:
            active = await conn.fetchval("""SELECT EXISTS(SELECT 1 FROM compute_leases WHERE owner=$1
                AND iteration AND status IN ('queued','granting','active','releasing'))""", owner)
            if active:
                raise HTTPException(409, 'an iteration lease is already active for this owner')
            previous = await conn.fetchrow('SELECT * FROM compute_iteration_affinity WHERE owner=$1', owner)
            if previous and not body.fresh:
                iteration_slug = previous['slug']
            else:
                base = re.sub(r'[^A-Za-z0-9_-]+', '-', body.actor.name or body.actor.session_uid).strip('-_')[:48]
                base = base or body.actor.session_uid
                iteration_slug = base
                if body.fresh:
                    iteration_slug = f"{base}-{datetime.now(timezone.utc):%Y%m%dT%H%M}"
                existing = await conn.fetchval('''SELECT EXISTS(SELECT 1 FROM compute_leases WHERE iteration_slug=$1)
                    OR EXISTS(SELECT 1 FROM compute_iteration_affinity WHERE slug=$1)''', iteration_slug)
                if existing:
                    stem = iteration_slug
                    for _ in range(100):
                        iteration_slug = stem + '-' + uuid.uuid4().hex[:4]
                        used = await conn.fetchval('''SELECT EXISTS(SELECT 1 FROM compute_leases WHERE iteration_slug=$1)
                            OR EXISTS(SELECT 1 FROM compute_iteration_affinity WHERE slug=$1)''', iteration_slug)
                        if not used:
                            break
                    else:
                        raise HTTPException(503, 'unable to allocate a unique iteration directory')
        if body.fresh and previous:
            await conn.execute('DELETE FROM compute_iteration_affinity WHERE owner=$1', owner)
        team = await conn.fetchval("""SELECT m.primary_team_id::text FROM incarnations i
            JOIN members m ON m.id=i.member_id WHERE i.pid=$1 AND i.ended_at IS NULL""", owner)
        await conn.execute("""INSERT INTO compute_leases
            (id,owner,team,purpose,priority,class,cpus,mem_gb,duration_seconds,pinned,justification,status,iteration,iteration_slug,previous_iteration_box,previous_iteration_workdir,holder_name,pin_strict,start_after,boxes,request_token,request_fingerprint)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'queued',$12,$13,$14,$15,$16,$17,$18,$19,$20,$21)""", ident, owner,
            team, body.purpose, body.priority, body.lease_class, body.cpus,
            body.mem_gb, body.duration, body.pinned, body.justification.strip() or None, body.iteration, iteration_slug,
            previous['box'] if body.fresh and previous else None, (previous['workdir'] or '/home/cmlease/owners/' + previous['slug']) if body.fresh and previous else None,
            body.actor.name or owner, body.pin_strict, start_after, named_boxes, body.request_token,
            _request_fingerprint(body) if body.request_token else None)
        await _schedule(conn, p, boxes)
        rows = await _rows(conn)
        row = next(x for x in rows if x['id'] == ident)
        result = await _request_result(conn, p, boxes, row, rows)
    if body.iteration:
        result['iteration_slug'] = iteration_slug
        result['iteration_workdir'] = '/home/cmlease/owners/' + iteration_slug
    if body.iteration and body.fresh and previous:
        result['previous_iteration_box'] = previous['box']
        result['previous_iteration_workdir'] = previous['workdir'] or '/home/cmlease/owners/' + previous['slug']
    if body.request_token:
        result['request_token'] = body.request_token
    if body.priority == 'v221-gate':
        logger.info('v221-gate request lease=%s owner=%r team=%r purpose=%r time=%s',
                    ident, owner, team, body.purpose, row['created_at'].isoformat())
    return result


def _request_eta(row, rows, policy, placement_boxes, wait_max, now):
    """(eta, eta_basis) for one queued request (#97), shared by request, amend and status.

    A start_after still ahead is the eta. Otherwise only leases on the boxes this
    request may use count: its named boxes, its effective iteration pin (dropped
    after the affinity fallback, as _schedule does on its copy), enabled and not
    disk-held, and judged against each box's stop_at at that expiry."""
    if _not_started(row, now):
        return row['start_after'], 'start_after'
    lease = dict(row)
    affinity = row.get('iteration_affinity_box') if row.get('iteration') else None
    if _affinity_fallback(row, affinity, wait_max, now):
        affinity = None
    lease['iteration_affinity_box'] = affinity
    candidates = [b for b in placement_boxes if (not row.get('boxes') or b.name in row['boxes'])
                  and (not affinity or b.name == affinity)]
    return request_eta(lease, rows, candidates, policy, now), 'earliest_capacity_change_not_guaranteed_start'


async def _eta_inputs(conn, policy_data, boxes, now):
    """The scheduling policy, placement boxes and affinity wait that _schedule uses."""
    policy = scheduling_policy(Policy(**{k: policy_data[k] for k in Policy.__dataclass_fields__}), boxes)
    box_rows = await conn.fetch('SELECT name, enabled, evidence FROM compute_boxes WHERE enabled')
    placement, _ = _placement_boxes(boxes, box_rows, now)
    return policy, placement, policy_data.get('affinity_wait_max_seconds', 0)


# #92: what a queue operator sees of another owner's live and queued leases.
_OPERATOR_VIEW_FIELDS = ('id', 'status', 'priority', 'class', 'cpus', 'mem_gb', 'duration_seconds', 'purpose',
                         'box', 'slot_ids', 'boxes', 'start_after', 'created_at', 'granted_at', 'expires_at',
                         'release_requested', 'request_token')

def _request_fingerprint(body):
    """#92: sha256 of the request as submitted, normalized (boxes as a sorted set,
    justification stripped, start_after as given). Stored once at INSERT; amend and
    requeue never change it, so a retry is always compared with the original."""
    canonical = {'purpose': body.purpose, 'priority': body.priority, 'class': body.lease_class,
                 'cpus': body.cpus, 'mem_gb': body.mem_gb, 'duration': body.duration, 'pinned': body.pinned,
                 'justification': body.justification.strip(), 'iteration': body.iteration, 'fresh': body.fresh,
                 'pin_strict': body.pin_strict, 'start_after': body.start_after,
                 'boxes': sorted(set(body.boxes)) if body.boxes else None}
    return hashlib.sha256(json.dumps(canonical, sort_keys=True, separators=(',', ':')).encode()).hexdigest()


def _iteration_result(row):
    """The iteration fields a successful request returns, rebuilt from its row (#92 replay)."""
    if not row['iteration'] or not row['iteration_slug']:
        return {}
    result = {'iteration_slug': row['iteration_slug'],
              'iteration_workdir': '/home/cmlease/owners/' + row['iteration_slug']}
    if row['previous_iteration_box'] or row['previous_iteration_workdir']:
        result.update(previous_iteration_box=row['previous_iteration_box'],
                      previous_iteration_workdir=row['previous_iteration_workdir'])
    return result


async def _replay_token(conn, policy_data, boxes, body, owner):
    """#92: the result for a request this owner already filed with body.request_token, or
    None. Same token with a different original request is a 409, never a second lease.
    Caller holds the lock."""
    if not body.request_token:
        return None
    prior = await conn.fetchrow('SELECT id, request_fingerprint FROM compute_leases WHERE owner=$1 AND request_token=$2',
                                owner, body.request_token)
    if prior is None:
        return None
    if prior['request_fingerprint'] != _request_fingerprint(body):
        raise HTTPException(409, f"request_token was already used for a different request (lease {prior['id']}); "
                                 'use a new token for a new request')
    current = await _resolve_lease(conn, prior['id'], owner)
    rows = await _rows(conn)
    live = next((r for r in rows if r['id'] == current['id']), None)
    result = (await _request_result(conn, policy_data, boxes, live, rows) if live else
              {'lease_id': current['id'], 'status': current['status'], 'queue_position': 0, 'eta': None})
    return {**result, **_iteration_result(current), 'request_token': body.request_token,
            'request_token_replayed': True,
            **({'original_lease_id': prior['id']} if prior['id'] != current['id'] else {})}


async def _request_result(conn, policy_data, boxes, row, rows):
    if row['status'] != 'queued':
        return {'lease_id': row['id'], 'status': row['status'], 'queue_position': 0, 'eta': None}
    now = datetime.now(timezone.utc)
    eta, basis = _request_eta(row, rows, *await _eta_inputs(conn, policy_data, boxes, now), now)
    result = {'lease_id': row['id'], 'status': 'queued', 'queue_position': 1 + queue_order(rows).index(row),
              'eta': eta, 'eta_basis': basis}
    if row['start_after']:
        result['start_after'] = row['start_after']
    return result


@router.post('/amend')
async def amend(body: LeaseAmend, request: Request):
    owner = body.actor.checked()
    p, boxes = settings()
    policy = Policy(**{k: p[k] for k in Policy.__dataclass_fields__})
    changes = body.model_dump(exclude_unset=True, exclude={'actor', 'lease_id'})
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        row = await _resolve_lease(conn, body.lease_id, owner)
        if not row:
            raise HTTPException(404, 'lease not found')
        if row['status'] != 'queued':
            raise HTTPException(409, f"lease is {row['status']}; only queued requests can be amended")
        amendments = await conn.fetchval('SELECT amendments FROM compute_leases WHERE id=$1', row['id'])
        changes = {field: value for field, value in changes.items() if row[field] != value}
        if len(amendments) + len(changes) > AMENDMENT_LIMIT:
            raise HTTPException(409, f'amendment limit ({AMENDMENT_LIMIT}) reached; release and refile')
        requested = dict(row)
        requested.update(changes)
        targets = [box for box in boxes if not row['boxes'] or box.name in row['boxes']]
        affinity = await conn.fetchrow('SELECT box FROM compute_iteration_affinity WHERE owner=$1', owner) if row['iteration'] else None
        if affinity and affinity['box']:
            requested['iteration_affinity_box'] = affinity['box']
            targets = [box for box in targets if box.name == affinity['box']]
        _check_admission(requested, policy, targets)
        if not row['boxes'] and not (affinity and affinity['box']):
            enabled = {r['name'] for r in await conn.fetch('SELECT name FROM compute_boxes WHERE enabled')}
            enabled_targets = [box for box in targets if box.configured_enabled and box.name in enabled]
            if not _fits_any_box(requested, policy, enabled_targets):
                raise HTTPException(409, 'no enabled box fits this request' + _drain_note(requested, policy, enabled_targets))
        at = datetime.now(timezone.utc).isoformat()
        entries = [{'at': at, 'field': field, 'old': row[field], 'new': value}
                   for field, value in changes.items()]
        await conn.execute("""UPDATE compute_leases SET duration_seconds=$2,mem_gb=$3,cpus=$4,
            amendments=amendments || $5::jsonb WHERE id=$1""", row['id'],
                           requested['duration_seconds'], requested['mem_gb'], requested['cpus'], entries)
        await _schedule(conn, p, boxes)
        rows = await _rows(conn)
        updated = next(lease for lease in rows if lease['id'] == row['id'])
        return {**_public({**updated, 'amendments': amendments + entries}, boxes),
                **await _request_result(conn, p, boxes, updated, rows)}


async def _pending_action_visibility(conn, leases, now):
    """Caller holds the status lock; aggregate globally, rank only relevant boxes."""
    ids = [lease['id'] for lease in leases if lease['status'] in ('granting', 'releasing', 'extending', 'active')]
    counts = await conn.fetch("""SELECT l.box, count(*) AS pending_actions,
        bool_or(a.lease_id=ANY($1::uuid[]) AND
            (l.status IN ('granting','releasing','extending') OR (l.status='active' AND a.kind='extend'))) AS detail_needed
        FROM compute_lease_actions a JOIN compute_leases l ON l.id=a.lease_id
        WHERE a.status <> 'done' AND a.kind IN ('grant','extend','release','cleanup')
        GROUP BY l.box""", ids)
    action_counts = {row['box']: row['pending_actions'] for row in counts}
    boxes = [row['box'] for row in counts if row['detail_needed'] and row['box'] is not None]
    if not boxes:
        return action_counts, {}
    # Both reads can use the partial unfinished-action index. Filter boxes,
    # take a bounded prefix before WindowAgg, and transfer only own metadata.
    actions = await conn.fetch(f"""WITH scoped AS MATERIALIZED (
        SELECT a.id, a.lease_id, a.kind, a.created_at, a.claimed_until, l.box, l.status AS lease_status,
            CASE WHEN a.not_before > $3 THEN 'delayed'
                 WHEN {ACTION_READY_SQL.format(now='$3')} THEN 'ready'
                 ELSE 'claimed' END AS state,
            a.not_before AS eligible_at,
            CASE WHEN a.result->>'retryable'='true' THEN 'retryable'
                 WHEN NULLIF(trim(a.result->>'error'),'') IS NOT NULL THEN 'error'
                 ELSE 'none' END AS last_result
        FROM compute_lease_actions a JOIN compute_leases l ON l.id=a.lease_id
        WHERE a.status <> 'done' AND a.kind IN ('grant','extend','release','cleanup')
              AND l.box=ANY($2::text[])
    ), ordered AS (
        SELECT *, CASE state WHEN 'claimed' THEN 0 WHEN 'ready' THEN 1 ELSE 2 END AS phase,
            CASE WHEN state='delayed' THEN eligible_at END AS waiting_until
        FROM scoped
    ), ranked AS (
        SELECT id, row_number() OVER (PARTITION BY box ORDER BY (kind='cleanup'), created_at, id) AS position
        FROM unnest($2::text[]) AS wanted(box_name) CROSS JOIN LATERAL (
            SELECT o.* FROM ordered o WHERE o.box=wanted.box_name AND o.state='ready'
            ORDER BY (o.kind='cleanup'), o.created_at, o.id LIMIT $4
        ) prefix
    ) SELECT DISTINCT ON (o.lease_id) o.lease_id, o.kind, o.created_at, o.state, o.last_result,
        o.claimed_until, o.eligible_at, r.position
      FROM ordered o LEFT JOIN ranked r ON r.id=o.id
      WHERE o.lease_id=ANY($1::uuid[]) AND (o.lease_status <> 'active' OR o.kind='extend')
      ORDER BY o.lease_id, o.phase, o.waiting_until, (o.kind='cleanup'), o.created_at, o.id""",
                               ids, boxes, now, PENDING_ACTION_POSITION_LIMIT)
    details = {action['lease_id']: {
        'kind': action['kind'], 'state': action['state'],
        'age_seconds': max(0, int((now - action['created_at']).total_seconds())),
        'position': action['position'],
        **({'position_limit': PENDING_ACTION_POSITION_LIMIT}
           if action['state'] == 'ready' and action['position'] is None else {}),
        **({'claimed_until': action['claimed_until'], 'last_result': action['last_result']}
           if action['state'] == 'claimed' else {}),
        **({'prior_claim_until': action['claimed_until']}
           if action['state'] == 'ready' and action['claimed_until'] is not None else {}),
        **({'eligible_at': action['eligible_at']} if action['state'] == 'delayed' else {}),
    } for action in actions}
    return action_counts, details


@router.post('/status')
async def status(body: StatusRequest, request: Request):
    owner = body.actor.checked()
    if body.lease_id and (body.history or body.cursor):
        raise HTTPException(422, 'lease_id cannot be combined with history or cursor')
    if body.cursor and not body.history:
        raise HTTPException(422, 'cursor requires history=true')
    if body.request_token and (body.lease_id or body.history or body.cursor):
        raise HTTPException(422, 'request_token cannot be combined with lease_id, history or cursor')
    p, boxes = settings()
    operator_view = bool(body.owner and body.owner != owner)
    if operator_view:
        # #92: a holder whose session is gone cannot be asked; a queue operator may look.
        if owner not in _queue_cancellers(p):
            raise HTTPException(403, "only a queue operator may read another owner's leases")
        if body.lease_id or body.history or body.cursor or body.request_token:
            raise HTTPException(422, 'owner= is a live/queued reconciliation view; it cannot be combined '
                                     'with lease_id, history, cursor or request_token')
        async with _pool(request).acquire() as conn, conn.transaction():
            await _lock(conn)
            rows = await _rows(conn)
        ordered = queue_order(rows)
        # Reconciliation fields only: no run prefix, run details, notices or activity changes.
        return {'owner': body.owner, 'leases': [
            {**{key: r[key] for key in _OPERATOR_VIEW_FIELDS},
             **({'queue_position': 1 + ordered.index(r)} if r['status'] == 'queued' else {})}
            for r in rows if r['owner'] == body.owner]}
    token_found = token_row = None
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        selected_lease_id = body.lease_id
        if body.request_token:
            prior = await conn.fetchval('SELECT id FROM compute_leases WHERE owner=$1 AND request_token=$2',
                                        owner, body.request_token)
            token_found = prior is not None
            token_row = await _resolve_lease(conn, prior, owner) if prior else None
            selected_lease_id = token_row['id'] if token_row else None
        if body.lease_id:
            row = await _resolve_lease(conn, body.lease_id, owner)
            if not row:
                raise HTTPException(404, 'lease not found')
            selected_lease_id = row['id']
            await _record_activity(conn, selected_lease_id, owner, only_issued_notice=True)
        rows = await _rows(conn)
        box_rows = await conn.fetch('SELECT name,enabled,evidence FROM compute_boxes')
        box_state = {r['name']: r for r in box_rows}
        enabled = {r['name'] for r in box_rows if r['enabled']}
        enabled_boxes = [b for b in boxes if b.configured_enabled and b.name in enabled]
        now = datetime.now(timezone.utc)
        placement_boxes, disk_low = _placement_boxes(boxes, box_rows, now)
        policy = scheduling_policy(Policy(**{k: p[k] for k in Policy.__dataclass_fields__}), boxes)
        disk_waits = {r['id']: wait for r in rows if r['status'] == 'queued'
                      if (wait := _disk_low_wait(r, policy, placement_boxes, disk_low, now,
                                                p['affinity_wait_max_seconds']))}
        no_fit = {r['id'] for r in rows if r['status'] == 'queued' and
                  not _fits_any_box(r, policy, [b for b in enabled_boxes if not r.get('boxes') or b.name in r['boxes']],
                                    check_justification=False)}
        unjustified = {r['id'] for r in rows if r['status'] == 'queued' and
                       _justification_missing(r, policy, enabled_boxes)}
        affinities = {r['owner']: r for r in await conn.fetch('SELECT owner,box FROM compute_iteration_affinity WHERE owner=$1', owner)}
        mine = ([_public(dict(row), boxes)] if body.lease_id else
                ([_public(dict(token_row), boxes)] if token_row else []) if body.request_token else
                [] if body.history else [_public(r, boxes) for r in rows if r['owner'] == owner])
        for lease in mine:
            if lease['status'] == 'queued':
                # #97: this request's own eta, as the request/amend responses give it.
                raw = next((r for r in rows if r['id'] == lease['id']), None)
                if raw is not None:
                    eta, basis = _request_eta(raw, rows, policy, placement_boxes,
                                              p['affinity_wait_max_seconds'], now)
                    lease.update(eta=eta, eta_basis=basis)
            affinity = affinities.get(owner) if lease.get('iteration') and lease['status'] == 'queued' else None
            if affinity and affinity['box']:
                box = affinity['box']
                state = box_state.get(box)
                evidence = _json_object(state['evidence']) if state else {}
                target = next((b for b in boxes if b.name == box), None)
                mismatch = reservation_state(target, rows, policy)[1] if target else None
                lease['waiting_for_box'] = box
                lease['waiting_reason'] = ('quarantined' if (evidence or {}).get('quarantine_reason') or mismatch else
                                           'disabled' if box not in {b.name for b in enabled_boxes} else 'full')
            if lease['id'] in disk_waits:
                lease['waiting'] = disk_waits[lease['id']]
                if affinity:
                    lease['waiting_reason'] = disk_waits[lease['id']]
            elif lease['id'] in no_fit:
                lease['waiting'] = 'no enabled box fits'
            elif lease['id'] in unjustified:
                lease['waiting'] = 'justification required'
            if lease['id'] in unjustified:
                lease['missing_justification'] = True
        next_cursor = None
        if body.history:
            cursor_id = cursor_at = None
            if body.cursor:
                cursor_id, cursor_at = _decode_history_cursor(body.cursor)
                valid = await conn.fetchval("""SELECT EXISTS(SELECT 1 FROM compute_leases
                    WHERE id=$1 AND owner=$2 AND status IN ('released','failed')
                    AND COALESCE(released_at, created_at)=$3)""", cursor_id, owner, cursor_at)
                if not valid:
                    raise HTTPException(422, 'invalid history cursor for caller')
            recent = await conn.fetch(f"""SELECT {LEASE_COLUMNS_SQL} FROM compute_leases l
                WHERE owner=$1 AND status IN ('released','failed')
                AND ($3::timestamptz IS NULL OR (COALESCE(released_at, created_at),id)<($3,$4::uuid))
                ORDER BY COALESCE(released_at, created_at) DESC, id DESC LIMIT $2""",
                                      owner, body.limit + 1, cursor_at, cursor_id)
            if len(recent) > body.limit:
                next_cursor = _history_cursor(recent[body.limit - 1])
            mine.extend(_public(dict(r), boxes) for r in recent[:body.limit])
        if mine:
            # Read only compact audit summaries for this caller's result rows;
            # neither pool-wide scheduling reads nor public responses get arrays.
            summaries = await conn.fetch("""SELECT id, jsonb_array_length(amendments) AS amendments_count,
                amendments -> -1 AS last_amendment FROM compute_leases
                WHERE id=ANY($1::uuid[]) AND owner=$2""", [lease['id'] for lease in mine], owner)
            summaries = {summary['id']: summary for summary in summaries}
            for lease in mine:
                summary = summaries[lease['id']]
                lease.update(amendments_count=summary['amendments_count'], last_amendment=summary['last_amendment'])
            details = await conn.fetch('SELECT lease_id,detail FROM compute_lease_run_details WHERE lease_id=ANY($1::uuid[])',
                                       [lease['id'] for lease in mine])
            by_id = {entry['lease_id']: _json_object(entry['detail']) for entry in details}
            for lease in mine:
                if lease['id'] in by_id:
                    lease['last_run'] = by_id[lease['id']]
        action_counts, action_details = await _pending_action_visibility(conn, mine, now)
        for lease in mine:
            if lease['id'] in action_details:
                lease['pending_action'] = action_details[lease['id']]
            elif lease['status'] in ('granting', 'releasing', 'extending'):
                lease['pending_action'] = None
        released = {lease['id']: lease for lease in mine
                    if lease['status'] == 'released' or (lease['status'] == 'failed' and lease['released_at'])}
        if released:
            # An expired grant can itself release the node lease. Otherwise
            # the completed release action contains the cleanup outcome.
            results = await conn.fetch("""SELECT lease_id, kind, result
                FROM compute_lease_actions WHERE lease_id=ANY($1::uuid[]) AND status='done'
                AND kind IN ('release', 'grant')
                ORDER BY lease_id, (kind='release') DESC, created_at DESC, id DESC""", list(released))
            for lease in released.values():
                lease.update(cleanup_skipped=None, workdir_bytes=None)
            seen = set()
            for action in results:
                if action['lease_id'] in seen:
                    continue
                result = action['result']
                # Older writes may be JSON strings inside JSONB. A pool with
                # the JSONB codec already decodes the outer layer; a pool
                # without it returns both layers as text.
                for _ in range(2):
                    if not isinstance(result, str):
                        break
                    try:
                        result = json.loads(result)
                    except ValueError:
                        break
                if (isinstance(result, dict) and result.get('released') is True and
                        (action['kind'] == 'release' or result.get('expired') is True)):
                    released[action['lease_id']].update(
                        cleanup_skipped=result.get('cleanup_skipped'),
                        workdir_bytes=result.get('workdir_bytes'))
                    if result.get('last_run') is not None:
                        released[action['lease_id']]['last_run'] = result['last_run']
                    seen.add(action['lease_id'])
        ordered = queue_order(rows)
        queue = [{'lease_id': r['id'], 'priority': r['priority'], 'cpus': r['cpus'],
                  'owner': r['owner'], 'team': r['team'], 'purpose': r['purpose'], 'justification': r['justification'],
                  'position': i + 1,
                  **({'missing_justification': True} if r['id'] in unjustified else {}),
                  **({'waiting': disk_waits[r['id']]} if r['id'] in disk_waits else
                     {'waiting': 'no enabled box fits'} if r['id'] in no_fit else
                     {'waiting': 'justification required'} if r['id'] in unjustified else {})}
                 for i, r in enumerate(ordered) if r['owner'] == owner and
                 (not selected_lease_id or r['id'] == selected_lease_id)
                 # #92: an unknown request_token selects nothing, not the whole queue.
                 and not (body.request_token and token_row is None)]
        occupancy = []
        for b in boxes:
            evidence = _json_object(box_state[b.name]['evidence']) if b.name in box_state else {}
            _, reservation_error = reservation_state(b, rows, policy)
            reason = (evidence or {}).get('quarantine_reason') or reservation_error
            live = [r for r in rows if r['box'] == b.name and r['status'] in ('granting', 'active', 'releasing')]
            reserved = {
                'reserved_slots': sorted(b.reserved_slots),
                'reserved_note': b.reserved_note,
                # A reserved pair is only usable by its row once these leave it.
                'reserved_pending_drain': [
                    {'lease_id': str(r['id']), 'slots': sorted(set(r['slot_ids'] or []) & b.reserved_slots),
                     'expires_at': r['expires_at']}
                    for r in live if set(r['slot_ids'] or []) & b.reserved_slots],
            } if b.reserved_slots else {}
            occupancy.append({'box': b.name, 'enabled': b.configured_enabled and b.name in enabled,
                              'pending_actions': action_counts.get(b.name, 0),
                              'total_slots': len(b.grantable_slots), **reserved,
                              # Grantable pairs only, so free = total - occupied; leases
                              # still on a reserved pair show in reserved_pending_drain.
                              'occupied_slots': sum(len(set(r['slot_ids'] or []) - b.reserved_slots) for r in live),
                              **({'config_error': b.config_error} if b.config_error else {}),
                              # #95: a set stop_at drains the box (no grant that outlives it).
                              **({'stop_at': b.stop_at.strftime('%Y-%m-%dT%H:%M:%SZ')} if b.stop_at else {}),
                              'quarantined': bool(reason), 'quarantine_reason': reason,
                              'quarantine_reasons': (evidence or {}).get('quarantine_reasons', [reason] if reason else []),
                              # Phase 2 #38: no new grants here until this time (a recent free-space refusal).
                              **({'disk_low_until': disk_low[b.name][1].isoformat(),
                                  'disk_low_reason': (evidence or {}).get('disk_low_reason')}
                                 if b.name in disk_low else {})})
        summary = _safe_queue_summary(rows, policy, placement_boxes, now, p['affinity_wait_max_seconds'],
                                      disk_low=disk_low)
        if 'unavailable' not in summary:
            summary['affinity_wait_max_seconds'] = p['affinity_wait_max_seconds']
            summary['affinity_fallbacks_24h'] = await conn.fetchval("""SELECT count(*) FROM compute_leases
                WHERE affinity_fallback IS NOT NULL AND created_at > now() - interval '24 hours'""")
        return _bounded_status_response({'leases': mine, 'queue': queue, 'pool': occupancy,
                'eta': queue_eta(rows, now), 'next_cursor': next_cursor, 'queue_summary': summary,
                **({'request_token_found': token_found} if body.request_token else {})})


def _queue_cancellers(p):
    """Sessions that may cancel another holder's still-queued request.

    The quarantine operator plus policy.queue_cancel_pids. 12-08 06:42Z: an
    errored holder's queued request, pinned to a capped box, held its team's
    later requests while another box sat idle, and only the owner could
    release it.
    """
    operators = set(p.get('queue_cancel_pids', []))
    if p.get('quarantine_operator_pid'):
        operators.add(p['quarantine_operator_pid'])
    return operators


async def _operator_cancel_queued(conn, lease_id, operator, p, boxes, reason=None):
    """Cancel a queued request for its owner, or release a granted one with a stated reason.

    Phase 2 #17 (12-09: NewsAdmit's MCP transport closed on a granted d6 lease; SL-C27's
    Codex session was wedged on a granted 5-pair d7 lease): a holder that cannot act left
    the capacity held until expiry. A granted lease is released only by a listed operator,
    only with a reason (min 10 chars), never while an extension is in flight; the reason is
    logged, stored in the lease's error field and pushed to the holder.
    """
    if operator not in _queue_cancellers(p):
        raise HTTPException(403, "only a queue operator may cancel another holder's lease")
    row = await _resolve_lease(conn, lease_id)
    if not row:
        raise HTTPException(404, 'lease not found')
    lease_id = row['id']
    if row['status'] in ('granting', 'active'):
        return await _operator_release_granted(conn, row, operator, reason)
    if row['status'] == 'releasing' and not row['release_requested']:
        await conn.execute('UPDATE compute_leases SET release_requested=true WHERE id=$1', lease_id)
        await _owner_push(conn, row,
            f'[cm-lease] operator {operator} cancelled lease {lease_id} while releasing; '
            'it will not be requeued if a requeue was pending',
            f'compute-lease-operator-cancel:{lease_id}')
    if row['status'] != 'queued':
        # released / releasing / any terminal state: report it, never invite a retry loop
        return {'lease_id': lease_id, 'status': row['status']}
    note = f'cancelled while queued by operator {operator}'
    await conn.execute("""UPDATE compute_leases SET status='released', released_at=now(), error=$2
        WHERE id=$1 AND status='queued'""", lease_id, note)
    logger.warning('compute lease %s of %s %s', lease_id, row['owner'], note)
    await _owner_push(conn, row, f'[cm-lease] your queued request {lease_id} was {note}; request again if still needed',
                      f'compute-lease-operator-cancel:{lease_id}')
    await _schedule(conn, p, boxes)
    return {'lease_id': lease_id, 'status': 'released', 'cancelled_by_operator': operator}


async def _operator_release_granted(conn, row, operator, reason):
    lease_id = row['id']
    text = (reason or '').strip()
    if len(text) < 10:
        raise HTTPException(403, 'an operator releases a granted lease only with a reason (10+ characters); '
                                 'the holder releases it otherwise')
    pending = await conn.fetchval("SELECT EXISTS(SELECT 1 FROM compute_lease_actions WHERE lease_id=$1 "
                                  "AND kind='extend' AND status <> 'done')", lease_id)
    note = f'released by operator {operator}: {text}'
    if row['status'] == 'granting' or pending:
        # Like the holder's own release: let the grant / extension finish, then tear down.
        await conn.execute('UPDATE compute_leases SET release_requested=true, error=$2 WHERE id=$1', lease_id, note)
        status = 'release_requested'
    else:
        await conn.execute("UPDATE compute_leases SET status='releasing', error=$2 WHERE id=$1 AND status='active'",
                           lease_id, note)
        await _action(conn, lease_id, 'release', {'box': row['box']})
        status = 'releasing'
    logger.warning('compute lease %s of %s on %s %s', lease_id, row['owner'], row['box'], note)
    await _owner_push(conn, row, f'[cm-lease] your granted lease {lease_id} on {row["box"]} was {note}. '
                                 'runs/ and owners/ workspaces are kept; request again if still needed',
                      f'compute-lease-operator-release:{lease_id}')
    return {'lease_id': lease_id, 'status': status, 'released_by_operator': operator, 'reason': text}


@router.post('/release')
async def release(body: LeaseChange, request: Request):
    owner = body.actor.checked()
    p, boxes = settings()
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        row = await _resolve_lease(conn, body.lease_id, owner)
        if not row and owner in _queue_cancellers(p):
            return await _operator_cancel_queued(conn, body.lease_id, owner, p, boxes, body.reason)
        if not row:
            raise HTTPException(404, 'lease not found')
        lease_id = row['id']
        await _record_activity(conn, lease_id, owner)
        if row['status'] == 'queued':
            await conn.execute("UPDATE compute_leases SET status='released', released_at=now(), last_activity_at=now() WHERE id=$1", lease_id)
            await _schedule(conn, p, boxes)
            return {'lease_id': lease_id, 'status': 'released'}
        if row['status'] == 'granting':
            # The remote grant may already be in flight. Keep capacity until
            # it is confirmed and then immediately dispatch teardown.
            await conn.execute('UPDATE compute_leases SET release_requested=true WHERE id=$1', lease_id)
            return {'lease_id': lease_id, 'status': 'release_requested'}
        if row['status'] == 'active':
            pending = await conn.fetchval("SELECT EXISTS(SELECT 1 FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend' AND status <> 'done')", lease_id)
            if pending:
                await conn.execute('UPDATE compute_leases SET release_requested=true WHERE id=$1', lease_id)
                return {'lease_id': lease_id, 'status': 'release_requested'}
            await conn.execute("UPDATE compute_leases SET status='releasing', last_activity_at=now() WHERE id=$1", lease_id)
            await _action(conn, lease_id, 'release', {'box': row['box']})
            return {'lease_id': lease_id, 'status': 'releasing'}
        if row['status'] == 'releasing' and not row['release_requested']:
            # A refused grant on its way back to the queue (#28) must stay released.
            await conn.execute('UPDATE compute_leases SET release_requested=true WHERE id=$1', lease_id)
        # released / releasing / failed and any other settled state: report it,
        # don't ask the holder to retry a release that has nothing left to do
        # (Phase 2 #33; RL-Speed-Boot 5d8bfe16 got a 409 for a failed row).
        return {'lease_id': lease_id, 'status': row['status']}


class QuarantineClear(BaseModel):
    actor: Actor
    box: str = Field(min_length=1, max_length=64)
    reason: str = Field(min_length=1, max_length=500)


# Evidence written by _quarantine_box and the transport-failure counters.
_QUARANTINE_KEYS = ('quarantine_reason', 'quarantine_reasons', 'transport_quarantined', 'transport_outage_id',
                    'consecutive_transport_failures', 'last_transport_failure_attempt',
                    'transport_failure_started_at')


@router.post('/clear-quarantine')
async def clear_quarantine(body: QuarantineClear, request: Request):
    """An operator clears a box quarantine without the executor's credential.

    EP-REGEN1B-CLEAR-1208: 12-08 the only route was the executor-token enable
    call. Callable by the quarantine operator and policy.queue_cancel_pids.
    Refused while any lease row on the box is live (granting, active or
    releasing), since its release must be confirmed first. The box stays
    disabled: the executor enables it on its next pass only after its own
    node drain-check, so that gate is kept.
    """
    operator = body.actor.checked()
    p, boxes = settings()
    if operator not in _queue_cancellers(p):
        raise HTTPException(403, 'only the quarantine operator or policy.queue_cancel_pids may clear a quarantine')
    if not any(b.name == body.box for b in boxes):
        raise HTTPException(404, 'box is not in the pool configuration')
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        row = await conn.fetchrow('SELECT enabled, evidence FROM compute_boxes WHERE name=$1', body.box)
        evidence = _json_object(row['evidence']) if row else None
        if not evidence or not evidence.get('quarantine_reason'):
            raise HTTPException(409, 'box is not quarantined')
        live = await conn.fetch("""SELECT id, owner, status FROM compute_leases
            WHERE box=$1 AND status IN ('granting','active','releasing') ORDER BY created_at""", body.box)
        if live:
            names = ', '.join(f"{r['id']} ({r['status']})" for r in live)
            raise HTTPException(409, f'box still has live leases; confirm their release first: {names}')
        cleared = {'reasons': evidence.get('quarantine_reasons') or [evidence['quarantine_reason']],
                   'cleared_by': operator, 'reason': body.reason,
                   'at': datetime.now(timezone.utc).isoformat()}
        for key in _QUARANTINE_KEYS:
            evidence.pop(key, None)
        history = evidence.get('cleared_quarantines')
        evidence['cleared_quarantines'] = [*(history if isinstance(history, list) else []), cleared][-10:]
        await conn.execute('UPDATE compute_boxes SET enabled=false, checked_at=now(), evidence=$2::jsonb WHERE name=$1',
                           body.box, evidence)
        logger.warning('compute box %s quarantine cleared by %s (%s): %s',
                       body.box, operator, body.reason, cleared['reasons'])
        quarantine_operator = p.get('quarantine_operator_pid')
        if quarantine_operator and quarantine_operator != operator:
            await _owner_push(conn, {'owner': quarantine_operator},
                f"[cm-lease] box {body.box} quarantine cleared by {operator}: {body.reason}",
                f'compute-box-quarantine-cleared:{uuid.uuid4()}')
    return {'box': body.box, 'quarantine_cleared': True, 'cleared_reasons': cleared['reasons'],
            'enabled': False, 'next': 'the executor enables the box after its node drain-check'}


@router.post('/extend')
async def extend(body: LeaseChange, request: Request):
    owner = body.actor.checked()
    if body.duration is None:
        raise HTTPException(422, 'duration is required')
    p, boxes = settings()
    # Commit the acknowledgment separately: a denied extension rolls back its
    # transition, but must not erase evidence that its owner is paying attention.
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        row = await _resolve_lease(conn, body.lease_id, owner)
        if not row:
            raise HTTPException(404, 'lease not found')
        await _record_activity(conn, row['id'], owner)
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        row = await _resolve_lease(conn, body.lease_id, owner)
        if not row:
            raise HTTPException(404, 'lease not found')
        lease_id = row['id']
        if row['status'] != 'active':
            raise HTTPException(409, 'lease is not active')
        if row['expires_at'] <= datetime.now(timezone.utc):
            raise HTTPException(409, 'lease has expired')
        rows = await _rows(conn)
        target = next((box for box in boxes if box.name == row['box']), None)
        if target is None:
            raise HTTPException(503, 'lease box is missing from the pool configuration')
        if not target.configured_enabled and not target.config_error:
            # EP 12-09 (regen2b 23:30Z stop): an operator disables a box to drain it; an
            # extension would outlive the drain. A config_error box keeps today's behaviour.
            raise HTTPException(409, f'box {target.name} is disabled in the pool (draining); '
                                     'this lease cannot be extended - release it and re-request')
        if set(row['slot_ids'] or []) & target.reserved_slots:
            raise HTTPException(409, 'lease CPU pair is reserved' +
                                (f' for {target.reserved_note}' if target.reserved_note else '') +
                                '; it cannot be extended')
        policy = Policy(**{k: p[k] for k in Policy.__dataclass_fields__})
        target_policy = effective_policy(policy, target)
        queue_policy = scheduling_policy(policy, boxes)
        queue_exception = False
        now = datetime.now(timezone.utc)
        if any(r['status'] == 'queued' and r['owner'] != owner and not _not_started(r, now) and
               box_admits(r, target, queue_policy) and not session_cap_blocked(r, rows, target_policy) for r in rows):
            # EP-word exception (Phase 2 #1): a v221-gate lease whose purpose
            # names an EP ruling may take ONE short extension past a queue, so
            # an EP-gated run is not cut off minutes before its END. Logged.
            limit = p.get('ep_extend_max_seconds', 1200)
            used = await conn.fetchval(
                "SELECT count(*) FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend' "
                "AND payload->>'queue_exception' = 'true'", lease_id)
            if not (row['priority'] == 'v221-gate' and EP_WORD.search(row['purpose'] or '')
                    and body.duration <= limit and used == 0):
                raise HTTPException(409, 'other sessions are waiting' + (
                    '' if row['priority'] != 'v221-gate' or not EP_WORD.search(row['purpose'] or '') else
                    f'; the EP-word exception allows one extension of at most {limit} s per lease'))
            queue_exception = True
        if duration_exceeded({'class': row['class'], 'duration': body.duration}, target_policy):
            raise HTTPException(422, 'extension exceeds class duration limit')
        expires = row['expires_at'] + timedelta(seconds=body.duration)
        if not row['granted_at'] or expires > row['granted_at'] + timedelta(seconds=p['absolute_max_seconds']):
            raise HTTPException(422, 'extension exceeds configured total duration')
        if target.stop_at and expires > target.stop_at:
            raise HTTPException(409, f'box {target.name} stops at {target.stop_at:%Y-%m-%dT%H:%M:%SZ}; '
                                     'this extension would run past it')
        pending = await conn.fetchval("SELECT EXISTS(SELECT 1 FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend' AND status <> 'done')", lease_id)
        if pending:
            raise HTTPException(409, 'extension already pending')
        await conn.execute('UPDATE compute_leases SET last_activity_at=now() WHERE id=$1', lease_id)
        payload = {'box': row['box'], 'expires_epoch': int(expires.timestamp())}
        if queue_exception:
            payload['queue_exception'] = True
            logger.info('EP-word extend past queue lease=%s owner=%r seconds=%s purpose=%r',
                        lease_id, owner, body.duration, row['purpose'])
        await _action(conn, lease_id, 'extend', payload)
        result = {'lease_id': lease_id, 'status': 'extending', 'requested_expires_at': expires}
        if queue_exception:
            result['queue_exception'] = True
        return result


def _jsonb_receipt_text(value):
    """PostgreSQL JSONB cannot store NUL or unpaired Unicode surrogates.

    Node log artifacts stay byte-for-byte intact. Only their JSONB projection
    replaces these characters with U+FFFD, including in nested object keys.
    """
    if isinstance(value, str):
        return re.sub('[\x00\ud800-\udfff]', '\ufffd', value)
    if isinstance(value, list):
        return [_jsonb_receipt_text(item) for item in value]
    if isinstance(value, dict):
        result = {}
        for key, item in value.items():
            safe_key = _jsonb_receipt_text(key)
            # Preserve both entries if replacement makes formerly distinct
            # freeform metadata keys identical.
            while safe_key in result:
                safe_key += '\ufffd'
            result[safe_key] = _jsonb_receipt_text(item)
        return result
    return value


class ActionReceipt(BaseModel):
    action_id: uuid.UUID
    result: dict

    @field_validator('result')
    @classmethod
    def jsonb_text(cls, value):
        return _jsonb_receipt_text(value)


class BoxEnable(BaseModel):
    box: str
    local_drained: bool
    node_drained: bool
    node_max_slots: int = Field(gt=0, strict=True)
    node_max_duration_seconds: int = Field(gt=0, strict=True)
    clear_quarantine: bool = False


@router.post('/executor/pre-enable')
async def executor_pre_enable(request: Request):
    """Read-only inventory of queued work before the first box is enabled."""
    p, boxes = settings()
    policy = scheduling_policy(Policy(**{k: p[k] for k in Policy.__dataclass_fields__}), boxes)
    async with _pool(request).acquire() as conn, conn.transaction(isolation='repeatable_read', readonly=True):
        rows = await _rows(conn)
        box_rows = await conn.fetch('SELECT name,enabled,ever_enabled,evidence FROM compute_boxes')
        enabled = {r['name'] for r in box_rows if r['enabled']}
        def was_enabled(row):
            evidence = _json_object(row['evidence']) or {}
            return (row['enabled'] or row['ever_enabled'] or bool(evidence.get('quarantine_reason')) or
                    (evidence.get('local_drained') is True and evidence.get('node_drained') is True))
        queued = [{'lease_id': row['id'], 'owner': row['owner'], 'team': row['team'],
                   'priority': row['priority'], 'cpus': row['cpus'], 'mem_gb': row['mem_gb'],
                   'purpose': row['purpose'], 'created_at': row['created_at'],
                   'missing_justification': _justification_missing(row, policy, boxes)}
                  for row in queue_order(rows)]
        return {'queued_count': len(queued), 'queued': queued,
                'has_ever_enabled': any(was_enabled(row) for row in box_rows),
                'quarantined_boxes': [row['name'] for row in box_rows
                                      if (_json_object(row['evidence']) or {}).get('quarantine_reason')],
                'enabled_boxes': [box.name for box in boxes if box.configured_enabled and box.name in enabled
                                  and not reservation_state(box, rows, policy)[1]]}


async def _reconcile_notices(conn, p, boxes):
    notices = await conn.fetch("""SELECT n.action_id, n.lease_id, a.kind,
            ip.delivered_at, ip.dropped_reason
        FROM compute_lease_notices n JOIN compute_lease_actions a ON a.id=n.action_id
        JOIN item_pushes ip ON ip.id=n.push_id
        WHERE a.status <> 'done' AND ip.delivered_at IS NOT NULL""")
    for notice in notices:
        await conn.execute("UPDATE compute_lease_actions SET status='done', result=$2::jsonb WHERE id=$1",
            notice['action_id'], {'delivered': notice['dropped_reason'] is None})
        if notice['dropped_reason'] is not None:
            continue
        await conn.execute('UPDATE compute_lease_notices SET sent_at=$2 WHERE action_id=$1',
                           notice['action_id'], notice['delivered_at'])
        # Reclamation is considered only on a fresh cgroup sample. The
        # notification receipt alone says nothing about current CPU activity.


@router.post('/executor/enable')
async def executor_enable(body: BoxEnable, request: Request):
    p, boxes = settings()
    box = next((b for b in boxes if b.name == body.box and b.configured_enabled), None)
    if not box or not body.local_drained or not body.node_drained:
        raise HTTPException(409, 'box is not configured for cutover or has not drained')
    if len(box.slots) > body.node_max_slots:
        # Revalidation may discover drift on a previously enabled box. Stop
        # new grants without disturbing its existing reservations.
        async with _pool(request).acquire() as conn, conn.transaction():
            await _lock(conn)
            await conn.execute('UPDATE compute_boxes SET enabled=false WHERE name=$1', body.box)
        raise HTTPException(409, 'configured pool slots exceed node max_slots')
    if body.node_max_duration_seconds < p['absolute_max_seconds']:
        async with _pool(request).acquire() as conn, conn.transaction():
            await _lock(conn)
            await conn.execute('UPDATE compute_boxes SET enabled=false WHERE name=$1', body.box)
        raise HTTPException(409, 'configured absolute_max_seconds exceeds node max_duration_seconds')
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        existing = await conn.fetchrow('SELECT evidence FROM compute_boxes WHERE name=$1', body.box)
        evidence = _json_object(existing['evidence']) if existing else {}
        if evidence is None:
            raise HTTPException(409, 'box evidence is invalid; manual review is required')
        if evidence.get('quarantine_reason') and not body.clear_quarantine:
            raise HTTPException(409, 'box is quarantined; manual review is required')
        await conn.execute("""INSERT INTO compute_boxes (name, enabled, checked_at, evidence, ever_enabled)
            VALUES ($1,true,now(),$2::jsonb,true) ON CONFLICT (name) DO UPDATE
            SET enabled=true, checked_at=now(), evidence=EXCLUDED.evidence, ever_enabled=true""",
            body.box, {'local_drained': True, 'node_drained': True,
                       'node_max_slots': body.node_max_slots,
                       'node_max_duration_seconds': body.node_max_duration_seconds,
                       **{key: value for key, value in evidence.items() if key.startswith('disk_low_')}})
        await _schedule(conn, p, boxes)
    return {'enabled': True, 'box': body.box}


class PollRequest(BaseModel):
    exclude_boxes: list[str] = Field(default_factory=list)


@router.post('/executor/poll')
async def executor_poll(request: Request, body: PollRequest | None = None):
    p, boxes = settings()
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        await _reconcile_notices(conn, p, boxes)
        due = await conn.fetch(f"""SELECT {LEASE_COLUMNS_SQL} FROM compute_leases l WHERE status='active'
            AND expires_at > now() AND expires_at <= now() + make_interval(secs => $1)""",
            float(p['expiry_warning_seconds']))
        for row in due:
            epoch = int(row['expires_at'].timestamp())
            # Pre-fix JSONB rows can contain a JSON string instead of an
            # object. Recognize both forms to avoid reissuing old warnings.
            previous = await conn.fetch("SELECT payload FROM compute_lease_actions WHERE lease_id=$1 AND kind='expiry_notice'", row['id'])
            warned = any((_json_object(action['payload']) or {}).get('expires_epoch') == epoch
                         for action in previous)
            if not warned:
                await _notice_action(conn, row, 'expiry_notice', {'expires_epoch': epoch})
        # Do not free a reservation merely because its clock elapsed. The
        # node release must be confirmed first, even across API restarts.
        expired = await conn.fetch(f"SELECT {LEASE_COLUMNS_SQL} FROM compute_leases l WHERE status='active' AND expires_at <= now()")
        for row in expired:
            if await conn.fetchval("SELECT EXISTS(SELECT 1 FROM compute_lease_actions WHERE lease_id=$1 AND kind IN ('grant','extend','release') AND status <> 'done')", row['id']):
                continue
            await conn.execute("""UPDATE item_pushes SET delivered_at=now(), dropped_reason='lease expired'
                WHERE id IN (SELECT n.push_id FROM compute_lease_notices n JOIN compute_lease_actions a ON a.id=n.action_id
                             WHERE n.lease_id=$1 AND a.status <> 'done') AND delivered_at IS NULL""", row['id'])
            await conn.execute("""UPDATE compute_lease_actions SET status='done', result='{"cancelled":"expired"}'::jsonb
                WHERE lease_id=$1 AND kind IN ('idle_notice','reclaim_notice','expiry_notice') AND status <> 'done'""", row['id'])
            await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", row['id'])
            await _action(conn, row['id'], 'release', {'box': row['box']})
        await _schedule(conn, p, boxes)
        action = await conn.fetchrow(f"""SELECT a.* FROM compute_lease_actions a
            JOIN compute_leases l ON l.id=a.lease_id
            WHERE a.kind IN ('grant','extend','release','cleanup')
                  AND NOT (l.box=ANY($1::text[])) AND {ACTION_READY_SQL.format(now='now()')}
            ORDER BY (a.kind='cleanup'), a.created_at, a.id LIMIT 1 FOR UPDATE OF a""", body.exclude_boxes if body else [])
        if not action:
            return {'action': None}
        await conn.execute("UPDATE compute_lease_actions SET status='claimed', claimed_until=now() + make_interval(secs => $2) WHERE id=$1",
                           action['id'], float(p['action_claim_seconds']))
        payload = action['payload']
        if isinstance(payload, str):
            payload = json.loads(payload)
        if action['kind'] == 'grant':
            # Pending/reclaimed pre-cutover actions can still contain pin=null.
            # Never trust their old optional preference to bypass slot binding.
            cpuset = await conn.fetchval('SELECT cpuset FROM compute_leases WHERE id=$1', action['lease_id'])
            if not cpuset:
                raise HTTPException(409, 'grant has no reserved CPU set; cannot run unbound')
            payload['pin'] = cpuset
        return {'action': {'action_id': action['id'], 'lease_id': action['lease_id'],
                           'kind': action['kind'], 'payload': payload}}


@router.post('/executor/complete')
async def executor_complete(body: ActionReceipt, request: Request):
    p, boxes = settings()
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        action = await conn.fetchrow('SELECT * FROM compute_lease_actions WHERE id=$1 FOR UPDATE', body.action_id)
        if not action:
            raise HTTPException(404, 'action not found')
        if action['status'] == 'done':
            return {'ok': True, 'already_done': True}
        if body.result.get('lease_id') != str(action['lease_id']):
            raise HTTPException(422, 'node result lease ID mismatch')
        lease = await conn.fetchrow(f'SELECT {LEASE_COLUMNS_SQL} FROM compute_leases l WHERE id=$1', action['lease_id'])
        if action['kind'] == 'cleanup':
            if lease['status'] not in ('released','failed'):
                raise HTTPException(409, 'checkout cleanup requires a terminal lease')
            if body.result.get('retryable') is True:
                await conn.execute("""UPDATE compute_lease_actions SET status='pending',claimed_until=NULL,
                    not_before=now()+interval '60 seconds',result=$2::jsonb WHERE id=$1""", action['id'], body.result)
                return {'ok': True, 'retryable': True}
            await _record_checkout_result(conn, lease['id'], body.result)
            if body.result.get('checkout_cleanup_state') == 'pending':
                await conn.execute("""UPDATE compute_lease_actions SET status='pending',claimed_until=NULL,
                    not_before=to_timestamp($2),result=$3::jsonb WHERE id=$1""", action['id'],
                    max(body.result['checkout_cleanup_after_epoch'], datetime.now(timezone.utc).timestamp() + 1), body.result)
                return {'ok': True, 'cleanup_pending': True}
            await conn.execute("UPDATE compute_lease_actions SET status='done',result=$2::jsonb WHERE id=$1", action['id'], body.result)
            return {'ok': True}
        recorded_result = body.result
        if body.result.get('retryable') is True:
            # Retain the last diagnostic only. A late receipt may belong to an
            # earlier attempt, so it never identifies the current claim's state.
            await conn.execute('UPDATE compute_lease_actions SET result=$2::jsonb WHERE id=$1',
                               action['id'], body.result)
        if body.result.get('transport_error') is True and body.result.get('retryable') is True:
            await _record_transport_failure(conn, lease, p, action)
        elif body.result.get('retryable') is not True or body.result.get('transport_error') is False:
            await _record_transport_success(conn, lease['box'])
        if action['kind'] == 'grant':
            if lease['status'] != 'granting':
                raise HTTPException(409, 'unexpected or incomplete grant result')
            if body.result.get('retryable') is True:
                reason = body.result.get('error')
                if not isinstance(reason, str) or not reason.strip():
                    raise HTTPException(422, 'retryable grant error must include a reason')
                reason = 'grant attempt failed: ' + reason[:2000]
                await conn.execute('UPDATE compute_leases SET error=$2 WHERE id=$1', lease['id'], reason)
                if lease['expires_at'] and lease['expires_at'] <= datetime.now(timezone.utc):
                    await _expired_retry_notice(conn, lease, p, 'grant', reason,
                                                body.result.get('transport_error') is True)
                if lease['release_requested']:
                    # The grant may have partially succeeded. Release it on the
                    # node before freeing the reservation.
                    await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", lease['id'])
                    await _action(conn, lease['id'], 'release', {'box': lease['box'], 'failed_grant': True})
                    await conn.execute("UPDATE compute_lease_actions SET status='done', result=$2::jsonb WHERE id=$1",
                                       action['id'], body.result)
                    return {'ok': True, 'releasing': True}
                # Preserve claimed_until to avoid a tight retry loop.
                return {'ok': True, 'retryable': True}
            if body.result.get('refused') is True:
                reason = body.result.get('error')
                if not isinstance(reason, str) or not reason.strip():
                    raise HTTPException(422, 'node refusal must include a reason')
                reason = reason[:2000]
                await conn.execute("UPDATE compute_leases SET status='releasing', error=$2 WHERE id=$1",
                                   lease['id'], 'node refused grant: ' + reason)
                if reason == 'box capacity exceeded':
                    quarantine = 'node refused grant: box capacity exceeded'
                    await _quarantine_box(conn, lease['box'], quarantine, lease, p)
                requeue = False
                if _disk_refusal(reason):
                    await _mark_disk_low(conn, lease['box'], reason)
                    refusals = await conn.fetchval("""UPDATE compute_leases
                        SET grant_refusals=grant_refusals+1 WHERE id=$1 RETURNING grant_refusals""", lease['id'])
                    # Iteration rows keep today's behaviour until their affinity is restored too (#30).
                    requeue = (not lease['iteration'] and not lease['release_requested']
                               and refusals < MAX_GRANT_REQUEUES)
                # A refusal may follow a partial node operation. Keep the slot
                # until release confirms that the node is no longer using it.
                await _action(conn, lease['id'], 'release', {'box': lease['box'], 'failed_grant': True,
                                                             **({'requeue': True} if requeue else {})})
                detail = (f"; box {lease['box']} quarantined; manual review required"
                          if reason == 'box capacity exceeded' else
                          f"; box {lease['box']} skipped for {DISK_LOW_SECONDS // 60} min; "
                          "a new request will go back to the queue after release is confirmed" if requeue else '')
                await _owner_push(conn, lease, f"[cm-lease] lease {lease['id']} grant refused: {reason}{detail}",
                                  f"compute-lease-grant-refused:{action['id']}")
            elif body.result.get('expired') is True and body.result.get('released') is True:
                reason = lease['error'] or 'grant expired before activation'
                await conn.execute("UPDATE compute_leases SET status='failed', released_at=now(), error=$2 WHERE id=$1",
                                   lease['id'], reason)
                await _owner_push(conn, lease, f"[cm-lease] lease {lease['id']} failed: {reason}",
                                  f"compute-lease-grant-expired:{action['id']}")
            elif body.result.get('configured') and body.result.get('workdir'):
                if lease['release_requested']:
                    await conn.execute("UPDATE compute_leases SET status='releasing', granted_at=now(), workdir=$2, error=NULL WHERE id=$1", lease['id'], body.result['workdir'])
                    await _action(conn, lease['id'], 'release', {'box': lease['box']})
                else:
                    await conn.execute("UPDATE compute_leases SET status='active', granted_at=now(), workdir=$2, error=NULL WHERE id=$1", lease['id'], body.result['workdir'])
                    # A queued requester is otherwise silent until it polls
                    # compute_status; tell it the slot is live (once per lease).
                    expires = lease['expires_at'].strftime('%H:%M:%SZ') if lease['expires_at'] else 'unknown'
                    await _owner_push(conn, lease,
                                      f"[cm-lease] lease {lease['id']} granted on {lease['box']} (CPUs {lease['cpuset']}) "
                                      f"until {expires}; run_prefix: ssh {lease['ssh_target']} sudo -n "
                                      f"/usr/local/bin/cm-lease run --lease-id {lease['id']}. "
                                      "Keep evidence in <dir>/ (e.g. results/): repo/ and <dir>/repo/ are disposable "
                                      "checkouts removed at release (EP-LEASE-REPO-DISPOSABLE-1209), and runs/ holds "
                                      "cm-lease's own run records (read or copy them; never create entries there).",
                                      f"compute-lease-granted:{lease['id']}")
                if lease['iteration']:
                    await conn.execute('UPDATE compute_iteration_affinity SET workdir=$2 WHERE owner=$1', lease['owner'], body.result['workdir'])
            else:
                raise HTTPException(409, 'unexpected or incomplete grant result')
        elif action['kind'] == 'extend':
            if lease['status'] != 'active':
                raise HTTPException(409, 'unexpected extension result')
            if body.result.get('retryable') is True:
                reason = body.result.get('error')
                if not isinstance(reason, str) or not reason.strip():
                    raise HTTPException(422, 'retryable extension error must include a reason')
                reason = 'extension attempt failed: ' + reason[:2000]
                await conn.execute('UPDATE compute_leases SET error=$2 WHERE id=$1', lease['id'], reason)
                if lease['expires_at'] and lease['expires_at'] <= datetime.now(timezone.utc):
                    await _expired_retry_notice(conn, lease, p, 'extension', reason,
                                                body.result.get('transport_error') is True)
                    # An extension may have reached the node. Reconcile by
                    # releasing it, retaining the reservation until confirmed.
                    await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", lease['id'])
                    await _action(conn, lease['id'], 'release', {'box': lease['box']})
                    await conn.execute("UPDATE compute_lease_actions SET status='done', result=$2::jsonb WHERE id=$1",
                                       action['id'], body.result)
                    return {'ok': True, 'releasing': True}
                if lease['release_requested']:
                    await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", lease['id'])
                    await _action(conn, lease['id'], 'release', {'box': lease['box']})
                    await conn.execute("UPDATE compute_lease_actions SET status='done', result=$2::jsonb WHERE id=$1", action['id'], body.result)
                    return {'ok': True, 'releasing': True}
                return {'ok': True, 'retryable': True}
            if body.result.get('refused') is True:
                reason = body.result.get('error')
                if not isinstance(reason, str) or not reason.strip():
                    raise HTTPException(422, 'node refusal must include a reason')
                reason = 'extension refused: ' + reason[:2000]
                await conn.execute('UPDATE compute_leases SET error=$2 WHERE id=$1', lease['id'], reason)
                await _owner_push(conn, lease, f"[cm-lease] lease {lease['id']} {reason}",
                                  f"compute-lease-extend-refused:{action['id']}")
                if lease['release_requested'] or (lease['expires_at'] and lease['expires_at'] <= datetime.now(timezone.utc)):
                    await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", lease['id'])
                    await _action(conn, lease['id'], 'release', {'box': lease['box']})
            elif body.result.get('absent') is True and body.result.get('unit_inactive') is True:
                # The extend failed and a node probe proved the slice absent.
                # Still keep the reservation until release is acknowledged.
                await conn.execute("UPDATE compute_leases SET status='releasing', error='extension failed: node lease absent' WHERE id=$1", lease['id'])
                recorded_result = {**body.result, 'ok': False, 'error': 'extension failed: node lease absent'}
                await _action(conn, lease['id'], 'release', {'box': lease['box']})
            else:
                payload = action['payload']
                if isinstance(payload, str):
                    payload = json.loads(payload)
                if body.result.get('expires') != payload['expires_epoch']:
                    raise HTTPException(422, 'node expiry mismatch')
                await conn.execute('UPDATE compute_leases SET expires_at=to_timestamp($2), error=NULL WHERE id=$1', lease['id'], payload['expires_epoch'])
                if lease['release_requested']:
                    await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", lease['id'])
                    await _action(conn, lease['id'], 'release', {'box': lease['box']})
        elif action['kind'] == 'release':
            if lease['status'] != 'releasing':
                raise HTTPException(409, 'unexpected release result')
            if body.result.get('retryable') is True:
                reason = body.result.get('error')
                if not isinstance(reason, str) or not reason.strip():
                    raise HTTPException(422, 'retryable release error must include a reason')
                reason = 'release attempt failed: ' + reason[:2000]
                if lease['granted_at'] is not None or not lease['error']:
                    await conn.execute('UPDATE compute_leases SET error=$2 WHERE id=$1', lease['id'], reason)
                if lease['expires_at'] and lease['expires_at'] <= datetime.now(timezone.utc):
                    await _expired_retry_notice(conn, lease, p, 'release', reason,
                                                body.result.get('transport_error') is True)
                return {'ok': True, 'retryable': True}
            if body.result.get('released') is not True:
                raise HTTPException(409, 'unexpected release result')
            payload = action['payload']
            if isinstance(payload, str):
                payload = json.loads(payload)
            if (payload.get('requeue') is True and not lease['release_requested']
                    and not lease['iteration'] and lease['grant_refusals'] < MAX_GRANT_REQUEUES):
                await _requeue_refused_grant(conn, lease)
            else:
                terminal = 'failed' if payload.get('failed_grant') is True else 'released'
                await conn.execute('UPDATE compute_leases SET status=$2, released_at=now() WHERE id=$1', lease['id'], terminal)
            await conn.execute('DELETE FROM compute_lease_samples WHERE lease_id=$1', lease['id'])
            await conn.execute('DELETE FROM compute_lease_sampling_epochs WHERE lease_id=$1', lease['id'])
        else:
            raise HTTPException(409, 'notice delivery is acknowledged by the owner daemon')
        if body.result.get('released') is True and body.result.get('checkout_cleanup_state') is not None:
            await _record_checkout_result(conn, lease['id'], body.result)
            if body.result['checkout_cleanup_state'] == 'pending':
                cleanup_id = await _action(conn, lease['id'], 'cleanup', {'box': lease['box']})
                await conn.execute('UPDATE compute_lease_actions SET not_before=to_timestamp($2) WHERE id=$1',
                                   cleanup_id, body.result['checkout_cleanup_after_epoch'])
        await conn.execute("UPDATE compute_lease_actions SET status='done', result=$2::jsonb WHERE id=$1", body.action_id, recorded_result)
        await _schedule(conn, p, boxes)
        return {'ok': True}


async def _record_checkout_result(conn, ident, result):
    state = result.get('checkout_cleanup_state')
    if state not in ('pending','done','absent','skipped','retained_iteration'):
        raise HTTPException(422, 'invalid checkout cleanup state')
    for field in ('checkout_bytes_freed', 'checkout_logical_bytes'):
        value = result.get(field)
        if value is not None and (type(value) is not int or value < 0):
            raise HTTPException(422, f'invalid {field}')
    if state == 'pending':
        due = result.get('checkout_cleanup_after_epoch')
        if type(due) not in (int, float) or not 0 <= due <= 253402300799:
            raise HTTPException(422, 'invalid checkout cleanup time')
    detail = {key: value for key, value in result.items() if key.startswith('checkout_') or key == 'cleanup_skipped'}
    await conn.execute('''UPDATE compute_leases SET checkout_bytes_freed=$2,
        checkout_logical_bytes=$3,checkout_cleanup=$4::jsonb WHERE id=$1''', ident,
        result.get('checkout_bytes_freed'), result.get('checkout_logical_bytes'), detail)


class SampleReceipt(BaseModel):
    lease_id: uuid.UUID
    cpu_usage_usec: int = Field(ge=0)
    last_run: dict | None = None

    @field_validator('last_run')
    @classmethod
    def jsonb_text(cls, value):
        return _jsonb_receipt_text(value)


@router.post('/executor/samples')
async def sample_targets(request: Request):
    async with _pool(request).acquire() as conn:
        rows = await conn.fetch("SELECT id, box FROM compute_leases WHERE status='active'")
        return {'leases': [{'lease_id': r['id'], 'box': r['box']} for r in rows]}


async def _idle_decision(conn, row, p, boxes, now):
    records = await conn.fetch("""SELECT sampled_at, usage_usec FROM compute_lease_samples
        WHERE lease_id=$1 AND sampled_at >= $2 ORDER BY sampled_at""", row['id'],
        now - timedelta(seconds=p['idle_threshold_seconds'] + p['sample_max_gap_seconds']))
    samples = [Sample(r['sampled_at'], r['usage_usec']) for r in records]
    average = idle_average(samples, now, len(row['slot_ids']) * p['cpus_per_slot'],
                           p['idle_threshold_seconds'], p['sample_max_gap_seconds'])
    if average is not None and average >= p['idle_percent']:
        return None
    notices = await conn.fetch("""SELECT n.sent_at FROM compute_lease_notices n
        JOIN compute_lease_actions a ON a.id=n.action_id
        WHERE n.lease_id=$1 AND a.kind='idle_notice' AND n.answer_tracking
          AND n.answered_at IS NULL AND n.invalidated_at IS NULL
          AND n.sent_at>$2 ORDER BY n.sent_at""",
                               row['id'], row['last_activity_at'])
    rows = await _rows(conn)
    enabled = {r['name'] for r in await conn.fetch('SELECT name FROM compute_boxes WHERE enabled')}
    enabled_boxes = [b for b in boxes if b.configured_enabled and b.name in enabled]
    target = next((b for b in enabled_boxes if b.name == row['box']), None)
    policy = scheduling_policy(Policy(**{k: p[k] for k in Policy.__dataclass_fields__}), boxes)
    without = [r for r in rows if r['id'] != row['id'] and not _not_started(r, now)]
    fits = bool(target and any(select_box(q, without, [target], policy, enabled_boxes=enabled_boxes)
                               for q in queue_order(without)))
    return next_idle_action(now=now, average=average, threshold=p['idle_percent'],
        last_activity=row['last_activity_at'], notices=[n['sent_at'] for n in notices],
        idle_seconds=p['idle_threshold_seconds'], answer_seconds=p['idle_answer_seconds'],
        notice_limit=p['notice_limit'], expires_at=row['expires_at'],
        expiry_guard_seconds=p['notice_expiry_guard_seconds'], queued_fit=fits)


@router.post('/executor/sample')
async def sample(body: SampleReceipt, request: Request):
    p, boxes = settings()
    async with _pool(request).acquire() as conn, conn.transaction():
        await _lock(conn)
        # Node telemetry describes this exact lease; never credit a replacement.
        row = await conn.fetchrow(f"SELECT {LEASE_COLUMNS_SQL} FROM compute_leases l WHERE id=$1 AND status='active'", body.lease_id)
        if not row:
            return {'accepted': False}
        if body.last_run is not None:
            await conn.execute('''INSERT INTO compute_lease_run_details (lease_id, detail)
                VALUES ($1,$2::jsonb) ON CONFLICT (lease_id) DO UPDATE
                SET detail=EXCLUDED.detail, updated_at=now()''', body.lease_id, body.last_run)
        now = datetime.now(timezone.utc)
        previous = await conn.fetchrow('''SELECT sampled_at, usage_usec FROM compute_lease_samples
            WHERE lease_id=$1 ORDER BY sampled_at DESC LIMIT 1''', body.lease_id)
        initialized = await conn.fetchval('''INSERT INTO compute_lease_sampling_epochs (lease_id)
            VALUES ($1) ON CONFLICT (lease_id) DO NOTHING RETURNING lease_id''', body.lease_id)
        reset = previous is None or initialized is not None
        if previous and initialized is None:
            elapsed = (now - previous['sampled_at']).total_seconds()
            used = body.cpu_usage_usec - previous['usage_usec']
            if elapsed <= 0 or elapsed > p['sample_max_gap_seconds'] or used < 0:
                reset = True  # a gap or counter reset cannot prove idleness
            else:
                cores = len(row['slot_ids']) * p['cpus_per_slot']
                reset = 100 * used / (elapsed * 1_000_000 * cores) >= p['idle_percent']
        await conn.execute('INSERT INTO compute_lease_samples (lease_id, sampled_at, usage_usec) VALUES ($1,$2,$3)',
                           body.lease_id, now, body.cpu_usage_usec)
        await conn.execute('DELETE FROM compute_lease_samples WHERE lease_id=$1 AND sampled_at<$2', body.lease_id,
            now - timedelta(seconds=p['idle_threshold_seconds'] + 2*p['sample_max_gap_seconds']))
        if reset:
            await _record_activity(conn, row['id'], answer=False)
            return {'accepted': True}
        pending = await conn.fetchval("SELECT EXISTS(SELECT 1 FROM compute_lease_actions WHERE lease_id=$1 AND kind IN ('idle_notice','reclaim_notice') AND status <> 'done')", body.lease_id)
        decision = await _idle_decision(conn, dict(row), p, boxes, now)
        if decision and not pending:
            if decision == 'reclaim':
                notified_at = await conn.fetchval("""SELECT max(n.sent_at) FROM compute_lease_notices n
                    JOIN compute_lease_actions a ON a.id=n.action_id WHERE n.lease_id=$1
                    AND a.kind='reclaim_notice' AND n.answer_tracking AND n.answered_at IS NULL
                    AND n.invalidated_at IS NULL AND n.sent_at>$2""", row['id'], row['last_activity_at'])
                pending_extend = await conn.fetchval("SELECT EXISTS(SELECT 1 FROM compute_lease_actions WHERE lease_id=$1 AND kind='extend' AND status <> 'done')", row['id'])
                if (notified_at and (now-notified_at).total_seconds() >= p['reclaim_notice_grace_seconds']
                        and not pending_extend):
                    await conn.execute("UPDATE compute_leases SET status='releasing' WHERE id=$1", row['id'])
                    await _action(conn, row['id'], 'release', {'box': row['box']})
                elif not notified_at:
                    attempted = await conn.fetchval("""SELECT EXISTS(SELECT 1 FROM compute_lease_actions
                        WHERE lease_id=$1 AND kind='reclaim_notice' AND created_at>$2
                        AND created_at>now()-make_interval(secs => $3))""",
                        row['id'], row['last_activity_at'], float(p['reclaim_notice_grace_seconds']))
                    if not attempted:
                        await _notice_action(conn, row, 'reclaim_notice')
            else:
                # Failed deliveries do not count as unanswered notices and do
                # not cause a tight requeue loop when a session is offline.
                attempted = await conn.fetchval("""SELECT EXISTS(SELECT 1 FROM compute_lease_actions
                    WHERE lease_id=$1 AND kind='idle_notice' AND created_at>$2
                    AND created_at>now()-make_interval(secs => $3))""",
                    row['id'], row['last_activity_at'], float(p['idle_answer_seconds']))
                if not attempted:
                    await _notice_action(conn, row, 'idle_notice')
        return {'accepted': True}
