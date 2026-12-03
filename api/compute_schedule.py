"""Durable, ordered schedule delivery driven by commit notifications."""
import asyncio
import json
import logging

import asyncpg

from api.resources import portal_call

logger = logging.getLogger('cm.api.compute_schedule')
CHANNEL = 'cm_compute_schedule'
DELIVERY_LOCK = 746392016


async def deliver_pending(conn):
    """One publisher across API processes; retry the same ID after any failure."""
    # Waiters take over if the leading process dies, even without a new source
    # event. A try-lock followed by an indefinite LISTEN wait would strand them.
    await conn.execute('SELECT pg_advisory_lock($1)', DELIVERY_LOCK)
    try:
        while row := await conn.fetchrow('''SELECT seq,event_id,event_time,schedule
                FROM compute_schedule_outbox WHERE delivered_at IS NULL ORDER BY seq LIMIT 1'''):
            schedule = row['schedule']
            if isinstance(schedule, str):
                schedule = json.loads(schedule)
            await portal_call('POST', '/api/resources/booking-events', actor='cm-lease-authority', role='agent',
                              payload={'event_id': row['event_id'], 'event_time': row['event_time'].isoformat(),
                                       'schedule': schedule})
            await conn.execute('UPDATE compute_schedule_outbox SET delivered_at=now() WHERE seq=$1', row['seq'])
    finally:
        await conn.execute('SELECT pg_advisory_unlock($1)', DELIVERY_LOCK)


async def publish_schedule(dsn):
    """LISTEN before draining; termination callbacks reconnect without a poll."""
    backoff = 1
    while True:
        conn = None
        try:
            changed, disconnected = asyncio.Event(), asyncio.Event()
            conn = await asyncpg.connect(dsn)
            conn.add_termination_listener(lambda _, lost=disconnected, wake=changed: (lost.set(), wake.set()))
            await conn.add_listener(CHANNEL, lambda *_, wake=changed: wake.set())
            while not disconnected.is_set():
                # Clearing before reading closes the notify/drain/wait race.
                changed.clear()
                await deliver_pending(conn)
                backoff = 1
                await changed.wait()
        except asyncio.CancelledError:
            raise
        except Exception:  # noqa: BLE001 -- reconnect on DB, HTTP or configuration failure
            # Do not interpolate exception bodies (HTTP credentials may occur).
            logger.warning('compute schedule delivery unavailable; retrying pending events')
        finally:
            if conn is not None:
                await conn.close(timeout=2)
        await asyncio.sleep(backoff)
        backoff = min(backoff * 2, 60)
