"""Input monitor preserves uncertainty instead of completing a stale turn."""
import asyncio
from unittest import mock

from mcp_server import async_monitor


def test_input_receipt_uncertainty_wins_over_stale_turn():
    async def scenario():
        record = {
            'monitor_id': 'mon-input-receipt', 'until': 'turn_end',
            'watching': ['ts-target'], 'mode': 'any', 'note': '',
            'caller': 'ts-sender', 'state': 'watching', 'baselines': {},
            'report_anchors': {}, 'input_delivery_id': 'delivery-1',
        }
        entered = asyncio.Event()
        async def receipt(uid, delivery_id):
            entered.set()
            await asyncio.sleep(0)
            return {'id': delivery_id, 'session_uid': uid, 'status': 'uncertain'}
        async def stale(*args, **kwargs):
            raise AssertionError('must not report a stale completion while receipt is uncertain')
        async def deliver(*args):
            return True
        with mock.patch.object(async_monitor, '_watch_input_receipt', side_effect=receipt), \
             mock.patch.object(async_monitor, '_monitor_sessions', side_effect=stale), \
             mock.patch.object(async_monitor, '_deliver_to_caller', side_effect=deliver), \
             mock.patch.object(async_monitor, 'persist_state'):
            await async_monitor._run_monitor(record, timeout_s=5)
        assert entered.is_set()
        assert record['result']['input_delivery']['id'] == 'delivery-1'
        assert record['result']['input_delivery']['status'] == 'uncertain'
        assert 'uncertain' in async_monitor._format_fire_message(record, record['result'])
    asyncio.run(scenario())


def test_send_input_attaches_delivery_id_to_auto_monitor():
    from mcp_server import server
    async def scenario():
        with mock.patch.object(server.control_client, 'call', return_value={
            'ok': True, 'delivery': 'agent-kitty-async', 'delivery_id': 'delivery-1',
        }), mock.patch.object(server.async_monitor, 'register_monitor', return_value={'monitor_id': 'mon-1'}) as register:
            result = await server.send_input('ts-target', 'note')
        assert result['delivery_id'] == 'delivery-1'
        assert register.call_args.kwargs['input_delivery_id'] == 'delivery-1'
    asyncio.run(scenario())
