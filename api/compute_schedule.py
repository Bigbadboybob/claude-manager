"""Durable, ordered schedule delivery driven by commit notifications."""
import asyncio
import json
import logging
import os

import asyncpg

from api.resources import portal_call

logger = logging.getLogger('cm.api.compute_schedule')
CHANNEL = 'cm_compute_schedule'
DELIVERY_LOCK = 746392016
# The portal appends each full-table event to its history; under load that can
# exceed the 6 s interactive default, and a timed-out send is retried anyway.
DELIVERY_TIMEOUT = 30
MIN_INTERVAL_ENV = 'CM_COMPUTE_SCHEDULE_MIN_INTERVAL_S'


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
        while row := await conn.fetchrow('''SELECT seq,event_id,event_time,schedule
                FROM compute_schedule_outbox WHERE delivered_at IS NULL ORDER BY seq LIMIT 1'''):
            if sent and (gap := min_interval()):
                await asyncio.sleep(gap)
            schedule = row['schedule']
            if isinstance(schedule, str):
                schedule = json.loads(schedule)
            await portal_call('POST', '/api/resources/booking-events', actor='cm-lease-authority', role='agent',
                              payload={'event_id': row['event_id'], 'event_time': row['event_time'].isoformat(),
                                       'schedule': schedule}, timeout=DELIVERY_TIMEOUT)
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
