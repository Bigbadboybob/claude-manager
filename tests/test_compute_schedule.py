"""Delivery failure must retain an identical, ordered full-table event."""
import asyncio
import os
from datetime import datetime, timezone
from unittest.mock import AsyncMock, patch

import pytest

os.environ.setdefault('CM_DB_DSN', 'postgresql://unused')
os.environ.setdefault('CM_API_TOKEN', 'unused')
os.environ['CM_COMPUTE_SCHEDULE_MIN_INTERVAL_S'] = '0'  # spacing is tested explicitly below
os.environ['CM_COMPUTE_SCHEDULE_FOLD_MIN_PENDING'] = '2'  # the threshold is tested explicitly below
from api import compute_schedule as api


def event(seq):
    return {'seq': seq, 'event_id': f'cm-lease:event-{seq}',
            'event_time': datetime(2026, 12, 3, tzinfo=timezone.utc),
            'schedule': {'available': True, 'bookings': [{'holder': 'CM', 'status': 'queued'}]}}


def test_delivery_order_ack_and_duplicate_retry_after_send_failure():
    conn = AsyncMock()
    conn.fetchval.return_value = True
    conn.fetchrow.side_effect = [event(1), event(1), event(2), None]
    with patch.object(api, 'portal_call', new_callable=AsyncMock) as call:
        call.side_effect = [RuntimeError('lost response'), {'ok': True}, {'ok': True}]
        with pytest.raises(RuntimeError):
            asyncio.run(api.deliver_pending(conn))
        assert not any('UPDATE' in args.args[0] for args in conn.execute.call_args_list)
        asyncio.run(api.deliver_pending(conn))
    payloads = [args.kwargs['payload'] for args in call.call_args_list]
    assert payloads[0] == payloads[1]
    assert [p['event_id'] for p in payloads] == ['cm-lease:event-1', 'cm-lease:event-1', 'cm-lease:event-2']
    updates = [args.args[1] for args in conn.execute.call_args_list if 'UPDATE' in args.args[0]]
    assert updates == [1, 2]
    assert sum('pg_advisory_unlock' in args.args[0] for args in conn.execute.call_args_list) == 2


def test_cancellation_while_waiting_for_publisher_lock_never_sends():
    conn = AsyncMock()
    conn.execute.side_effect = asyncio.CancelledError
    with patch.object(api, 'portal_call', new_callable=AsyncMock) as call:
        with pytest.raises(asyncio.CancelledError):
            asyncio.run(api.deliver_pending(conn))
    call.assert_not_awaited()
    conn.fetchrow.assert_not_awaited()
    assert conn.execute.await_count == 1
    assert 'pg_advisory_lock' in conn.execute.call_args.args[0]


def test_listener_drains_at_start_and_only_after_notifications():
    async def run():
        conn = AsyncMock()
        conn.add_termination_listener = lambda callback: None
        started, finished = asyncio.Event(), asyncio.Event()
        notifications = []
        async def add_listener(channel, callback):
            assert channel == api.CHANNEL
            notifications.append(callback)
            started.set()
        conn.add_listener.side_effect = add_listener
        async def drain(_conn, _delivered=None):
            finished.set()
        with patch.object(api.asyncpg, 'connect', return_value=conn):
            with patch.object(api, 'deliver_pending', new_callable=AsyncMock, side_effect=drain) as deliver:
                task = asyncio.create_task(api.publish_schedule('test-dsn'))
                try:
                    await asyncio.wait_for(started.wait(), 1)
                    await asyncio.wait_for(finished.wait(), 1)
                    assert deliver.await_count == 1
                    finished.clear()
                    # No timer wakes the publisher while the source is idle.
                    await asyncio.sleep(0.01)
                    assert deliver.await_count == 1
                    notifications[0](conn, 1, api.CHANNEL, '2')
                    await asyncio.wait_for(finished.wait(), 1)
                    assert deliver.await_count == 2
                finally:
                    task.cancel()
                    with pytest.raises(asyncio.CancelledError):
                        await task
    asyncio.run(run())


def test_delivery_uses_the_long_timeout_and_reports_progress():
    conn = AsyncMock()
    conn.fetchrow.side_effect = [event(1), event(2), None]
    delivered = []
    with patch.object(api, 'portal_call', new_callable=AsyncMock) as call:
        call.return_value = {'ok': True}
        asyncio.run(api.deliver_pending(conn, delivered))
    assert delivered == [1, 2]
    assert [args.kwargs['timeout'] for args in call.call_args_list] == [api.DELIVERY_TIMEOUT] * 2


def _backoffs(deliver_side_effect, rounds=4):
    """Sleeps the publisher takes when every drain fails after ``deliver_side_effect``."""
    async def run():
        sleeps = []
        conn = AsyncMock()
        conn.add_termination_listener = lambda callback: None
        async def sleep(seconds):
            sleeps.append(seconds)
            if len(sleeps) >= rounds:
                raise asyncio.CancelledError
        with patch.object(api.asyncpg, 'connect', return_value=conn), \
                patch.object(api.asyncio, 'sleep', side_effect=sleep), \
                patch.object(api, 'deliver_pending', new_callable=AsyncMock, side_effect=deliver_side_effect), \
                pytest.raises(asyncio.CancelledError):
            await api.publish_schedule('test-dsn')
        return sleeps
    return asyncio.run(run())


def test_a_moving_backlog_keeps_the_short_backoff_after_intermittent_failures():
    seq = iter(range(1, 100))
    async def deliver_one_then_time_out(_conn, delivered):
        delivered.append(next(seq))
        raise RuntimeError('portal timeout')
    assert _backoffs(deliver_one_then_time_out) == [1, 1, 1, 1]


def test_a_stuck_backlog_still_backs_off_exponentially():
    async def fail_at_once(_conn, delivered):
        raise RuntimeError('portal down')
    assert _backoffs(fail_at_once) == [1, 2, 4, 8]


def _drain_with_gap(events, gap):
    conn = AsyncMock()
    conn.fetchrow.side_effect = [*events, None]
    sleeps = []
    async def sleep(seconds):
        sleeps.append(seconds)
    with patch.dict(os.environ, {api.MIN_INTERVAL_ENV: gap}), \
            patch.object(api, 'portal_call', new_callable=AsyncMock, return_value={'ok': True}) as call, \
            patch.object(api.asyncio, 'sleep', side_effect=sleep):
        asyncio.run(api.deliver_pending(conn))
    return sleeps, call.await_count


def test_a_backlog_is_spaced_but_never_after_the_last_send():
    assert _drain_with_gap([event(1), event(2), event(3)], '5') == ([5.0, 5.0], 3)


def test_a_single_new_event_is_sent_without_delay():
    assert _drain_with_gap([event(7)], '5') == ([], 1)


def test_an_unreadable_interval_falls_back_to_the_safe_default():
    with patch.dict(os.environ, {api.MIN_INTERVAL_ENV: 'soon'}):
        assert api.min_interval() == 20.0
    with patch.dict(os.environ, {api.MIN_INTERVAL_ENV: '-3'}):
        assert api.min_interval() == 0.0


class _Cursor:
    def __init__(self, rows):
        self.rows = list(rows)

    def __aiter__(self):
        return self

    async def __anext__(self):
        if not self.rows:
            raise StopAsyncIteration
        return self.rows.pop(0)


class _Transaction:
    def __init__(self, log):
        self.log = log

    async def __aenter__(self):
        self.log.append('begin')

    async def __aexit__(self, exc_type, exc, tb):
        self.log.append('rollback' if exc_type else 'commit')
        return False


def _fold_conn(pending):
    """A connection whose pending outbox is ``pending`` (event dicts, seq order)."""
    from unittest.mock import MagicMock
    log = []
    conn = AsyncMock()
    conn.fetchrow.return_value = ({'pending': len(pending), 'newest': pending[-1]['seq']}
                                  if pending else {'pending': 0, 'newest': None})
    conn.transaction = MagicMock(side_effect=lambda: _Transaction(log))
    def cursor(query, newest):
        log.append(('cursor', newest))
        return _Cursor([e for e in pending if e['seq'] < newest])
    conn.cursor = MagicMock(side_effect=cursor)
    async def execute(query, *args):
        log.append(('execute', query.split()[0], args))
    conn.execute.side_effect = execute
    return conn, log


def test_fold_archives_all_but_the_newest_event_before_marking_them(tmp_path):
    import hashlib
    import json
    pending = [event(4), event(5), {**event(6), 'schedule': '{"available": false}'}, event(7)]
    conn, log = _fold_conn(pending)
    path, count, first, last, sha = asyncio.run(api.fold_backlog(conn, tmp_path / 'archive'))
    assert (count, first, last) == (3, 4, 6)
    assert path == tmp_path / 'archive' / 'compute-schedule-fold-4-6.jsonl'
    data = path.read_bytes()
    assert hashlib.sha256(data).hexdigest() == sha
    lines = [json.loads(line) for line in data.decode().splitlines()]
    assert [line['seq'] for line in lines] == [4, 5, 6]
    assert lines[0]['event_id'] == 'cm-lease:event-4'
    assert lines[2]['schedule'] == {'available': False}  # text JSONB decoded, not double-encoded
    assert not list((tmp_path / 'archive').glob('*.partial'))
    # The newest event stays pending; only older ones are marked, inside the
    # transaction that archived them.
    updates = [entry for entry in log if isinstance(entry, tuple) and entry[0] == 'execute']
    assert len(updates) == 1 and updates[0][1] == 'UPDATE' and updates[0][2] == (7,)
    assert log[0] == 'begin' and log[-1] == 'commit'


def test_fold_with_one_pending_event_writes_and_marks_nothing(tmp_path):
    conn, log = _fold_conn([event(9)])
    assert asyncio.run(api.fold_backlog(conn, tmp_path)) is None
    assert not list(tmp_path.iterdir())
    assert not [entry for entry in log if isinstance(entry, tuple) and entry[0] == 'execute']


def test_fold_marks_nothing_when_the_archive_cannot_be_written(tmp_path):
    conn, log = _fold_conn([event(1), event(2)])
    blocker = tmp_path / 'not-a-dir'
    blocker.write_text('')
    with pytest.raises(OSError):
        asyncio.run(api.fold_backlog(conn, blocker))
    assert not [entry for entry in log if isinstance(entry, tuple) and entry[0] == 'execute']


def test_folding_is_off_unless_its_directory_is_set():
    with patch.dict(os.environ, {api.FOLD_DIR_ENV: ''}):
        assert api.fold_dir() is None
    with patch.dict(os.environ, {api.FOLD_DIR_ENV: '/srv/archive'}):
        assert str(api.fold_dir()) == '/srv/archive'


def test_with_folding_on_each_send_follows_a_fold_and_events_from_the_gap_fold_too(tmp_path):
    conn = AsyncMock()
    conn.fetchrow.side_effect = [event(10), event(12), None]
    folds = []
    async def fold(_conn, directory):
        folds.append(directory)
    async def sleep(_seconds):
        pass
    with patch.dict(os.environ, {api.FOLD_DIR_ENV: str(tmp_path), api.MIN_INTERVAL_ENV: '5'}), \
            patch.object(api, 'fold_backlog', side_effect=fold), \
            patch.object(api, 'portal_call', new_callable=AsyncMock, return_value={'ok': True}) as call, \
            patch.object(api.asyncio, 'sleep', side_effect=sleep):
        asyncio.run(api.deliver_pending(conn))
    # Fold before the first fetch, before the fetch after the first send, and
    # again after its gap (that second fetch drained the outbox).
    assert [args.kwargs['payload']['event_id'] for args in call.call_args_list] == ['cm-lease:event-10']
    assert folds == [tmp_path, tmp_path, tmp_path]


def test_a_backlog_below_the_fold_threshold_is_sent_event_by_event(tmp_path):
    conn, log = _fold_conn([event(1), event(2), event(3)])
    with patch.dict(os.environ, {api.FOLD_MIN_ENV: '4'}):
        assert asyncio.run(api.fold_backlog(conn, tmp_path / 'archive')) is None
    assert not (tmp_path / 'archive').exists()
    assert not [entry for entry in log if isinstance(entry, tuple)]
    with patch.dict(os.environ, {api.FOLD_MIN_ENV: '3'}):
        assert asyncio.run(api.fold_backlog(conn, tmp_path / 'archive'))[1] == 2
    with patch.dict(os.environ, {api.FOLD_MIN_ENV: 'many'}):
        assert api.fold_min_pending() == 10
    with patch.dict(os.environ, {api.FOLD_MIN_ENV: '1'}):
        assert api.fold_min_pending() == 2


def _batch_run(pages, responses, size='3', gap='0'):
    """deliver_pending in batch mode: ``pages`` are successive pending fetches."""
    conn = AsyncMock()
    conn.fetch.side_effect = [*pages, []]
    sleeps = []
    async def sleep(seconds):
        sleeps.append(seconds)
    delivered = []
    error = None
    with patch.dict(os.environ, {api.BATCH_ENV: size, api.MIN_INTERVAL_ENV: gap}), \
            patch.object(api, 'portal_call', new_callable=AsyncMock, side_effect=responses) as call, \
            patch.object(api.asyncio, 'sleep', side_effect=sleep):
        try:
            asyncio.run(api.deliver_pending(conn, delivered))
        except Exception as exc:  # noqa: BLE001 -- returned for the assertions
            error = exc
    marks = [args.args[1] for args in conn.execute.call_args_list if 'UPDATE' in args.args[0]]
    return call, marks, delivered, sleeps, error


def _acks(*pairs):
    return {'results': [{'event_id': f'cm-lease:event-{seq}', 'status': status} for seq, status in pairs]}


def test_batch_size_is_off_unless_set_and_capped_at_fifty():
    for value, size in (('', 1), ('1', 1), ('0', 1), ('many', 1), ('20', 20), ('500', 50)):
        with patch.dict(os.environ, {api.BATCH_ENV: value}):
            assert api.batch_size() == size, value


def test_a_batch_sends_unchanged_bodies_in_order_and_marks_every_acknowledged_event():
    call, marks, delivered, _, error = _batch_run(
        [[event(1), event(2), {**event(3), 'schedule': '{"available": false}'}]],
        [_acks((1, 'appended'), (2, 'duplicate'), (3, 'appended'))])
    assert error is None
    body = call.call_args.kwargs['payload']
    assert [e['event_id'] for e in body['events']] == ['cm-lease:event-1', 'cm-lease:event-2', 'cm-lease:event-3']
    assert body['events'][0] == {'event_id': 'cm-lease:event-1', 'event_time': event(1)['event_time'].isoformat(),
                                 'schedule': event(1)['schedule']}
    assert body['events'][2]['schedule'] == {'available': False}
    assert marks == [[1, 2, 3]] and delivered == [1, 2, 3]


def test_a_rejected_event_stops_the_batch_after_marking_only_what_came_before_it():
    _, marks, delivered, _, error = _batch_run(
        [[event(1), event(2), event(3)]],
        [_acks((1, 'appended'), (2, 'rejected'), (3, 'appended'))])
    assert isinstance(error, api.BatchRejected)
    assert marks == [[1]] and delivered == [1]


def test_a_response_that_does_not_match_the_batch_marks_nothing():
    for response in ({'ok': True}, _acks((1, 'appended')), _acks((1, 'appended'), (3, 'appended'))):
        _, marks, delivered, _, error = _batch_run([[event(1), event(2)]], [response])
        assert isinstance(error, api.BatchResponseInvalid), response
        assert marks == [] and delivered == []


def test_batches_are_spaced_but_a_single_batch_is_sent_at_once():
    _, marks, _, sleeps, error = _batch_run(
        [[event(1), event(2)], [event(3)], [event(3)]],
        [_acks((1, 'appended'), (2, 'appended')), _acks((3, 'appended'))], size='2', gap='5')
    assert error is None and marks == [[1, 2], [3]] and sleeps == [5.0]
    _, _, _, sleeps, _ = _batch_run([[event(4)]], [_acks((4, 'appended'))], gap='5')
    assert sleeps == []


def test_a_batch_stays_under_the_body_cap_but_always_carries_one_event():
    big = {'available': True, 'bookings': [{'holder': 'x' * 400}]}
    rows = [{**event(seq), 'schedule': big} for seq in (1, 2, 3)]
    with patch.object(api, 'BATCH_MAX_BYTES', 1400):  # two ~550-byte events fit, three do not
        call, marks, _, _, error = _batch_run([rows], [_acks((1, 'appended'), (2, 'appended'))])
        assert error is None
        assert [e['event_id'] for e in call.call_args.kwargs['payload']['events']] == [
            'cm-lease:event-1', 'cm-lease:event-2']
        assert marks == [[1, 2]]
    with patch.object(api, 'BATCH_MAX_BYTES', 10):
        call, marks, _, _, _ = _batch_run([rows[:2]], [_acks((1, 'appended'))])
        assert len(call.call_args.kwargs['payload']['events']) == 1 and marks == [[1]]


def test_the_body_cap_bounds_the_serialized_request_including_the_envelope():
    import json
    cap = 5000
    rows = [{**event(seq), 'schedule': {'bookings': [{'holder': 'é✓' * (40 + 17 * seq)}]}} for seq in range(1, 12)]
    with patch.object(api, 'BATCH_MAX_BYTES', cap):
        call, _, _, _, _ = _batch_run([rows], [_acks(*[(s, 'appended') for s in range(1, 12)])] * 1)
    payload = call.call_args_list[0].kwargs['payload']
    sent = len(payload['events'])
    assert 1 < sent < len(rows)
    for kwargs in ({}, {'ensure_ascii': False, 'separators': (',', ':')}):
        assert len(json.dumps(payload, **kwargs).encode()) <= cap
        bigger = {'events': payload['events'] + [api._body(rows[sent])]}
        assert len(json.dumps(bigger).encode()) > cap  # the next event would not have fit


def test_each_batch_logs_its_delivery_receipt(caplog):
    import logging
    with caplog.at_level(logging.INFO, logger='cm.api.compute_schedule'):
        _batch_run([[event(5), event(6)]], [_acks((5, 'appended'), (6, 'duplicate'))])
    lines = [r.getMessage() for r in caplog.records if 'compute schedule batch:' in r.getMessage()]
    assert len(lines) == 1
    assert '2 events seq 5-6' in lines[0] and "acked 2 {'appended': 1, 'duplicate': 1}" in lines[0]
