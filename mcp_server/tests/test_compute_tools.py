import asyncio
from unittest.mock import patch

import pytest

from mcp_server import control_client, server


def test_resource_tools_preserve_portal_result_and_do_not_accept_identity():
    projection = {'complete': False, 'total_hourly_usd': None, 'gaps': ['unpriced']}
    with patch.object(server.control_client, 'call', return_value=projection) as call:
        assert server.resources() is projection
        call.assert_called_once_with('resources.list', {})
        assert server.resource_update('gcp/project/disks/one', notes='', purpose='batch') is projection
        call.assert_called_with('resources.update', {'id': 'gcp/project/disks/one', 'notes': '', 'purpose': 'batch'})
        server.resource_update('id', category='prod')
        call.assert_called_with('resources.update', {'id': 'id', 'category': 'prod'})
        server.compute_schedule()
        call.assert_called_with('compute.schedule', {})
    for name in ('resources', 'resource_update', 'compute_schedule'):
        properties = server.mcp._tool_manager.get_tool(name).parameters['properties']
        assert not {'actor', 'role', 'token', 'session_uid'} & properties.keys()


def test_resource_errors_surface_through_mcp():
    error = control_client.ControlError('unauthorized', 'only Owner or Compute-Manager may promote resources')
    with patch.object(server.control_client, 'call', side_effect=error):
        with pytest.raises(Exception, match='only Owner or Compute-Manager'):
            asyncio.run(server.mcp._tool_manager.call_tool('resource_update', {'id': 'disk', 'category': 'baseline'}))


def test_compute_tools_use_daemon_proxy_and_never_send_caller_identity():
    with patch.object(server.control_client, 'call', return_value={'status': 'queued'}) as call:
        assert server.compute_request(2, 16, 300, 'normal', 'unit tests', 'burst', True)['status'] == 'queued'
        call.assert_called_with('compute.request', {'cpus': 2, 'mem_gb': 16, 'duration': 300,
            'priority': 'normal', 'purpose': 'unit tests', 'class': 'burst', 'pinned': True})
        server.compute_status('lease-id')
        call.assert_called_with('compute.status', {'lease_id': 'lease-id'})
        server.compute_extend('lease-id', 60)
        call.assert_called_with('compute.extend', {'lease_id': 'lease-id', 'duration': 60})
        server.compute_release('lease-id')
        call.assert_called_with('compute.release', {'lease_id': 'lease-id'})
        server.compute_clear_quarantine('regen1b', 'box restarted')
        call.assert_called_with('compute.clear_quarantine', {'box': 'regen1b', 'reason': 'box restarted'})
    properties = server.mcp._tool_manager.get_tool('compute_clear_quarantine').parameters['properties']
    assert set(properties) == {'box', 'reason'}
    assert 'compute.clear_quarantine' in control_client.DAEMON_METHODS


def test_compute_request_description_names_values_and_gate_policy():
    description = server.mcp._tool_manager.get_tool('compute_request').description
    assert 'Priority: v221-gate, normal, or low.' in description
    assert 'Class: burst or long' in description
    assert 'use v221-gate only for work named by EP or the deploy lead' in description
    assert 'authorizing ruling ID in purpose' in description
    assert 'does not verify that authorization' in description


def test_compute_request_preserves_no_enabled_box_error():
    message = 'no compute box is enabled for this request yet; use lq until cutover'
    error = control_client.ControlError('conflict', message)
    with patch.object(server.control_client, 'call', side_effect=error):
        with pytest.raises(control_client.ControlError) as exc:
            server.compute_request(2, 16, 300, 'normal', 'unit test')
        assert exc.value.message == message and exc.value.code == 'conflict'
        with pytest.raises(Exception) as wrapped:
            asyncio.run(server.mcp._tool_manager.call_tool('compute_request', {
                'cpus': 2, 'mem_gb': 16, 'duration': 300,
                'priority': 'normal', 'purpose': 'unit test'}))
        assert message in str(wrapped.value)


def test_compute_status_adds_optional_paging_without_changing_old_calls():
    with patch.object(server.control_client, 'call', return_value={}) as call:
        server.compute_status()
        call.assert_called_with('compute.status', {})
        server.compute_status('lease-id')
        call.assert_called_with('compute.status', {'lease_id': 'lease-id'})
        asyncio.run(server.mcp._tool_manager.call_tool('compute_status', {'history': True, 'limit': 3, 'cursor': 'opaque'}))
        call.assert_called_with('compute.status', {'history': True, 'limit': 3, 'cursor': 'opaque'})
    schema = server.mcp._tool_manager.get_tool('compute_status').parameters
    assert not schema.get('required')
    assert not {'actor', 'role', 'session_uid'} & schema['properties'].keys()


@pytest.mark.parametrize('requested_class', [None, 'long'])
def test_compute_request_accepts_class_alias_through_mcp_validation(requested_class):
    args = {'cpus': 2, 'mem_gb': 16, 'duration': 300,
            'priority': 'normal', 'purpose': 'unit test'}
    if requested_class is not None:
        args['class'] = requested_class
    with patch.object(server.control_client, 'call', return_value={'status': 'queued'}) as call:
        assert asyncio.run(server.mcp._tool_manager.call_tool('compute_request', args)) == {'status': 'queued'}
    assert call.call_args.args[0] == 'compute.request'
    assert call.call_args.args[1]['class'] == (requested_class or 'burst')
    schema = server.mcp._tool_manager.get_tool('compute_request').parameters
    assert schema['properties']['class']['default'] == 'burst'
    assert schema['properties']['justification']['default'] == ''
    assert set(schema['required']) == {'cpus', 'mem_gb', 'duration', 'priority', 'purpose'}
    assert 'justification' in server.mcp._tool_manager.get_tool('compute_request').description


def test_compute_request_forwards_explicit_justification():
    args = {'cpus': 10, 'mem_gb': 80, 'duration': 300, 'priority': 'normal',
            'purpose': 'tests', 'justification': 'five parallel workers'}
    with patch.object(server.control_client, 'call', return_value={'status': 'queued'}) as call:
        asyncio.run(server.mcp._tool_manager.call_tool('compute_request', args))
    assert call.call_args.args[1]['justification'] == 'five parallel workers'


def test_compute_request_forwards_iteration_and_fresh():
    with patch.object(server.control_client, 'call', return_value={'status': 'queued'}) as call:
        result = server.compute_request(2, 16, 300, 'normal', 'iteration', iteration=True, fresh=True)
    assert result['status'] == 'queued'
    assert call.call_args.args[1]['iteration'] is True
    assert call.call_args.args[1]['fresh'] is True


def test_request_token_and_operator_owner_are_forwarded_only_when_set():
    """#92: idempotent requests and an operator's per-owner view; old calls unchanged."""
    with patch.object(server.control_client, 'call', return_value={'status': 'queued'}) as call:
        server.compute_request(2, 16, 300, 'normal', 'tokened', request_token='retry-1234')
        assert call.call_args.args[1]['request_token'] == 'retry-1234'
        server.compute_request(2, 16, 300, 'normal', 'plain')
        assert 'request_token' not in call.call_args.args[1]
        server.compute_status(request_token='retry-1234')
        call.assert_called_with('compute.status', {'request_token': 'retry-1234'})
        server.compute_status(owner='agent:d:gone')
        call.assert_called_with('compute.status', {'owner': 'agent:d:gone'})
    assert 'request_token' in server.mcp._tool_manager.get_tool('compute_request').description
