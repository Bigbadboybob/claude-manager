"""Durable, ordered schedule delivery driven by commit notifications."""
import asyncio
import hashlib
import json
import logging
import os
from pathlib import Path

import asyncpg

from api.resources import portal_call

logger = logging.getLogger('cm.api.compute_schedule')
CHANNEL = 'cm_compute_schedule'
DELIVERY_LOCK = 746392016
# The portal appends each full-table event to its history; under load that can
# exceed the 6 s interactive default, and a timed-out send is retried anyway.
DELIVERY_TIMEOUT = 30
MIN_INTERVAL_ENV = 'CM_COMPUTE_SCHEDULE_MIN_INTERVAL_S'
FOLD_DIR_ENV = 'CM_COMPUTE_SCHEDULE_FOLD_DIR'
FOLD_MIN_ENV = 'CM_COMPUTE_SCHEDULE_FOLD_MIN_PENDING'


def fold_dir():
    """Archive directory when folding is on (env set and non-empty), else None."""
    value = os.environ.get(FOLD_DIR_ENV, '').strip()
    return Path(value) if value else None


def fold_min_pending():
    """Pending events needed before a fold (default 10, at least 2).

    Below it events are sent one by one as before, so a fold, and its archive
    file, happens only when a real backlog has built up.
    """
    try:
        return max(2, int(os.environ.get(FOLD_MIN_ENV, '10')))
    except ValueError:
        return 10


async def fold_backlog(conn, directory):
    """Archive every pending event except the newest, then mark them folded.

    Each event is a full-table snapshot, so the newest pending one alone gives
    the portal its current view. A backlog drained one send at a time lagged
    11 h on 12-08 and grew faster than it drained. The skipped events are
    written in seq order to a JSONL file first; the rows are marked only in the
    same transaction that renames the finished file into place. Returns
    (path, count, first_seq, last_seq, sha256) or None when nothing was folded.
    """
    bounds = await conn.fetchrow('''SELECT count(*) AS pending, max(seq) AS newest
        FROM compute_schedule_outbox WHERE delivered_at IS NULL''')
    if bounds is None or bounds['newest'] is None or bounds['pending'] < fold_min_pending():
        return None
    newest = bounds['newest']
    await asyncio.to_thread(directory.mkdir, parents=True, exist_ok=True)
    partial = directory / f'compute-schedule-fold-before-{newest}.jsonl.partial'
    await asyncio.to_thread(partial.write_bytes, b'')
    digest = hashlib.sha256()
    count, first, last, batch = 0, None, None, []
    async with conn.transaction():
        async for row in conn.cursor('''SELECT seq,event_id,event_time,schedule
                FROM compute_schedule_outbox WHERE delivered_at IS NULL AND seq < $1 ORDER BY seq''', newest):
            schedule = row['schedule']
            if isinstance(schedule, str):
                schedule = json.loads(schedule)
            line = (json.dumps({'seq': row['seq'], 'event_id': row['event_id'],
                                'event_time': row['event_time'].isoformat(), 'schedule': schedule},
                               sort_keys=True) + '\n').encode()
            digest.update(line)
            batch.append(line)
            count += 1
            first = row['seq'] if first is None else first
            last = row['seq']
            if len(batch) >= 64:
                await asyncio.to_thread(_append, partial, batch, sync=False)
                batch = []
        await asyncio.to_thread(_append, partial, batch, sync=True)
        if not count:
            await asyncio.to_thread(partial.unlink)
            return None
        await conn.execute('''UPDATE compute_schedule_outbox SET delivered_at=now(), folded_at=now()
            WHERE delivered_at IS NULL AND seq < $1''', newest)
        final = directory / f'compute-schedule-fold-{first}-{last}.jsonl'
        await asyncio.to_thread(os.replace, partial, final)
    sha = digest.hexdigest()
    logger.info('compute schedule folded %d events (seq %d-%d) into %s sha256=%s; sending seq %d',
                count, first, last, final, sha, newest)
    return final, count, first, last, sha


def _append(path, chunks, *, sync):
    with open(path, 'ab') as out:
        out.writelines(chunks)
        if sync:
            out.flush()
            os.fsync(out.fileno())


def min_interval():
    """Seconds between consecutive sends in one drain (default 20).

    Each event is a full-table snapshot the portal appends on a single event
    loop; draining a backlog back to back held that loop at a full core on
    12-07. Spacing sends caps the portal's share while a single new event is
    still sent at once.
    """
    try:
        return max(0.0, float(os.environ.get(MIN_INTERVAL_ENV, '20')))
    except ValueError:
        return 20.0


async def _next_event(conn):
    """The oldest pending event, after folding older ones away when folding is on."""
    if (directory := fold_dir()) is not None:
        await fold_backlog(conn, directory)
    return await conn.fetchrow('''SELECT seq,event_id,event_time,schedule
        FROM compute_schedule_outbox WHERE delivered_at IS NULL ORDER BY seq LIMIT 1''')


BATCH_ENV = 'CM_COMPUTE_SCHEDULE_BATCH'
BATCH_MAX = 50
# Request body cap: common proxies refuse bodies over 1 MiB, and one event is
# a full-table snapshot (~36 KB on 12-08). A single event is always sent.
BATCH_MAX_BYTES = 900_000
ACKNOWLEDGED = ('appended', 'duplicate')


class BatchRejected(Exception):
    """The portal acknowledged a batch only up to an event it did not append."""


class BatchResponseInvalid(Exception):
    """A batch response that cannot be matched to the events sent; nothing is marked."""


def batch_size():
    """Events per booking-events request: CM_COMPUTE_SCHEDULE_BATCH, 1..50.

    Unset, unreadable or below 2 keeps today's one event per request. The
    batch body is {"events": [<single-event body>, ...]} and needs the portal's
    batch endpoint (Perps-Portal, EP 7527fe2d (c)); keep it unset until then.
    """
    try:
        return max(1, min(BATCH_MAX, int(os.environ.get(BATCH_ENV, '1'))))
    except ValueError:
        return 1


def _body(row):
    schedule = row['schedule']
    if isinstance(schedule, str):
        schedule = json.loads(schedule)
    return {'event_id': row['event_id'], 'event_time': row['event_time'].isoformat(), 'schedule': schedule}


def acknowledged_prefix(rows, response):
    """Seqs the portal acknowledged, in order, up to the first event it did not.

    The response must carry one result per event sent, in the same order and
    with the same event ids; anything else marks nothing.
    """
    results = response.get('results') if isinstance(response, dict) else None
    if not isinstance(results, list) or len(results) != len(rows):
        raise BatchResponseInvalid(f'expected {len(rows)} results')
    acked = []
    for row, result in zip(rows, results, strict=True):
        if not isinstance(result, dict) or result.get('event_id') != row['event_id']:
            raise BatchResponseInvalid(f'result {len(acked)} does not match event {row["seq"]}')
        if result.get('status') not in ACKNOWLEDGED:
            logger.warning('compute schedule event seq %d %s by the portal: %.200s', row['seq'],
                           str(result.get('status'))[:20], str(result.get('error') or ''))
            break
        acked.append(row['seq'])
    return acked


def _within_bytes(events):
    """The longest leading run of events whose batch body fits BATCH_MAX_BYTES (at least one)."""
    size = len(b'{"events": []}')
    for count, event in enumerate(events):
        size += len(json.dumps(event).encode()) + 2
        if size > BATCH_MAX_BYTES and count:
            return events[:count]
    return events


async def _pending(conn, size):
    if (directory := fold_dir()) is not None:
        await fold_backlog(conn, directory)
    return await conn.fetch('''SELECT seq,event_id,event_time,schedule
        FROM compute_schedule_outbox WHERE delivered_at IS NULL ORDER BY seq LIMIT $1''', size)


async def _deliver_batches(conn, size, delivered):
    sent = False
    while rows := await _pending(conn, size):
        if sent and (gap := min_interval()):
            await asyncio.sleep(gap)
            if not (rows := await _pending(conn, size)):
                break
        events = _within_bytes([_body(row) for row in rows])
        rows = rows[:len(events)]
        response = await portal_call('POST', '/api/resources/booking-events', actor='cm-lease-authority',
                                     role='agent', payload={'events': events},
                                     timeout=DELIVERY_TIMEOUT)
        acked = acknowledged_prefix(rows, response)
        statuses = {}
        for result in response['results'][:len(acked)]:
            statuses[result['status']] = statuses.get(result['status'], 0) + 1
        # The delivery receipt: what was sent and what the portal acknowledged.
        logger.info('compute schedule batch: %d events seq %d-%d, %d body bytes (json.dumps), acked %d %s',
                    len(rows), rows[0]['seq'], rows[-1]['seq'], len(json.dumps({'events': events}).encode()),
                    len(acked), statuses)
        if acked:
            await conn.execute('UPDATE compute_schedule_outbox SET delivered_at=now() WHERE seq = ANY($1::bigint[])',
                               acked)
            if delivered is not None:
                delivered.extend(acked)
        sent = True
        if len(acked) < len(rows):
            raise BatchRejected(f'portal stopped at seq {rows[len(acked)]["seq"]}')


async def deliver_pending(conn, delivered=None):
    """One publisher across API processes; retry the same ID after any failure.

    ``delivered`` (a list) receives each acknowledged seq, so the caller can tell
    a failing backlog that is still moving from one that is stuck.
    """
    # Waiters take over if the leading process dies, even without a new source
    # event. A try-lock followed by an indefinite LISTEN wait would strand them.
    await conn.execute('SELECT pg_advisory_lock($1)', DELIVERY_LOCK)
    sent = False
    try:
        if (size := batch_size()) > 1:
            await _deliver_batches(conn, size, delivered)
            return
        while (row := await _next_event(conn)) is not None:
            if sent and (gap := min_interval()):
                await asyncio.sleep(gap)
                # Events committed during the gap fold into the newest one.
                if fold_dir() is not None and (row := await _next_event(conn)) is None:
                    break
            await portal_call('POST', '/api/resources/booking-events', actor='cm-lease-authority', role='agent',
                              payload=_body(row), timeout=DELIVERY_TIMEOUT)
            await conn.execute('UPDATE compute_schedule_outbox SET delivered_at=now() WHERE seq=$1', row['seq'])
            sent = True
            if delivered is not None:
                delivered.append(row['seq'])
    finally:
        await conn.execute('SELECT pg_advisory_unlock($1)', DELIVERY_LOCK)


async def publish_schedule(dsn):
    """LISTEN before draining; termination callbacks reconnect without a poll."""
    backoff = 1
    while True:
        conn = None
        delivered = []
        try:
            changed, disconnected = asyncio.Event(), asyncio.Event()
            conn = await asyncpg.connect(dsn)
            conn.add_termination_listener(lambda _, lost=disconnected, wake=changed: (lost.set(), wake.set()))
            await conn.add_listener(CHANNEL, lambda *_, wake=changed: wake.set())
            while not disconnected.is_set():
                # Clearing before reading closes the notify/drain/wait race.
                changed.clear()
                await deliver_pending(conn, delivered)
                backoff = 1
                await changed.wait()
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 -- reconnect on DB, HTTP or configuration failure
            # Do not interpolate exception bodies (HTTP credentials may occur).
            logger.warning('compute schedule delivery unavailable (%s, %d delivered first); retrying pending events',
                           type(exc).__name__, len(delivered))
            # An intermittent failure inside a moving backlog must not decay
            # throughput to one event per maximum backoff.
            if delivered:
                backoff = 1
        finally:
            if conn is not None:
                await conn.close(timeout=2)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 60)
