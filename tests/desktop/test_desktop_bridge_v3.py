"""Negotiated device admission, deadline replay and owner-scoped wake behavior."""
import asyncio
import json
import threading
import time

import pytest
from jsonschema import Draft202012Validator

from lib.desktop import bridge
from lib.desktop_wire import contract, limit, protocol_version

pytestmark = pytest.mark.unit


@pytest.fixture
def queue(monkeypatch):
    bridge.reset_state()
    bridge.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 2,
                                      'active_command_ids': []}, user_id='owner')
    bridge.register_agent('device-b', {'protocol_version': 3, 'execution_slots': 2,
                                      'active_command_ids': []}, user_id='owner')
    yield bridge
    bridge.reset_state()


@pytest.fixture
def clock(monkeypatch):
    state = {'now': time.time()}
    monkeypatch.setattr(bridge.time, 'time', lambda: state['now'])
    return state


def command(cmd_id='work', **extra):
    return dict(id=cmd_id, type='desktop_system_info', params={}, target_agent_id='device-a',
                expires_at=1010, **extra)


def test_wire_authority_matches_consumers():
    wire = {'protocol_version': protocol_version(), 'server_time': 1000,
            'commands': [command()]}
    Draft202012Validator.check_schema(contract())
    Draft202012Validator(contract()).validate(wire)
    assert contract()['properties']['commands']['maxItems'] == limit('command_batch')


def enqueue(queue, cid, kind='desktop_system_info', target='device-a'):
    result, error = queue.enqueue_desktop_command(kind, {}, user_id='owner',
                                                  target_agent_id=target, cmd_id=cid)
    assert error is None and result == cid


def snapshot(queue, cid):
    record = queue.command_snapshot(cid)
    assert record is not None
    return record


def test_server_dispatches_demand_with_stable_replay_horizon_and_explicit_address(queue):
    for index in range(4):
        enqueue(queue, str(index))
    first = queue.take_pending_commands(agent_id='device-a', user_id='owner')
    assert [cmd['id'] for cmd in first] == ['0', '1', '2', '3']
    assert all(cmd['target_agent_id'] == 'device-a' for cmd in first)
    replay = queue.take_pending_commands(agent_id='device-a', user_id='owner')
    assert replay == first  # Lost response retries do not extend expiry.
    queue.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 1,
                                      'active_command_ids': ['0']}, user_id='owner')
    assert [c['id'] for c in queue.take_pending_commands(agent_id='device-a', user_id='owner')] == ['1', '2', '3']
    queue.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 2,
                                      'active_command_ids': ['0', '1']}, user_id='owner')
    assert [c['id'] for c in queue.take_pending_commands(agent_id='device-a', user_id='owner')] == ['2', '3']
    assert queue.take_pending_commands(agent_id='device-b', user_id='owner') == []
    assert queue.take_pending_commands(agent_id='device-a', user_id='other') == []
    assert json.dumps(queue.list_agents('owner'))  # Internal active sets never leak.


def test_cancel_bypasses_saturated_execution_slots(queue):
    enqueue(queue, 'work')
    enqueue(queue, 'cancel', kind='egress_cancel')
    queue.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 0,
                                      'active_command_ids': []}, user_id='owner')
    assert [c['id'] for c in queue.take_pending_commands(agent_id='device-a', user_id='owner')] == ['cancel', 'work']
    assert snapshot(queue, 'work').get('claimed_agent_id') == 'device-a'


def test_legacy_response_batch_is_bounded(queue):
    queue.register_agent('device-a', {}, user_id='owner')
    for index in range(300):
        enqueue(queue, str(index))
    assert len(queue.take_pending_commands(agent_id='device-a', user_id='owner')) == limit('command_batch')


def test_targeted_wake_avoids_other_devices_and_owners(queue):
    calls = []
    loop = type('Loop', (), {'call_soon_threadsafe': lambda _self, callback: calls.append(callback)})()
    for device, owner in [('device-a', 'owner'), ('device-b', 'owner'), ('device-a', 'other')]:
        queue._async_waiters.append({'loop': loop, 'event': threading.Event(),
                                     'agent_id': device, 'user_id': owner})
    enqueue(queue, 'one')
    assert calls == [queue._async_waiters[0]['event'].set]


@pytest.mark.parametrize('frame,code', [
    ({'protocol_version': 99}, 426),
    ({'protocol_version': True}, 426),
    ({'protocol_version': 3, 'execution_slots': -1, 'active_command_ids': []}, 400),
    ({'protocol_version': 3, 'execution_slots': 1, 'active_command_ids': [{}]}, 400),
])
def test_route_rejects_bad_admission_before_settlement(monkeypatch, frame, code):
    from quart import Quart
    from routes import desktop
    monkeypatch.setattr(desktop, '_resolve_bridge_caller', lambda kind: (True, 'owner', 'key'))
    monkeypatch.setattr(desktop, 'register_agent', lambda *a, **kw: pytest.fail('registered bad frame'))
    app = Quart(__name__)
    app.register_blueprint(desktop.desktop_bp)

    async def request():
        response = await app.test_client().post('/api/desktop/poll',
            json={'agent': dict(agent_id='device-a', **frame), 'results': [], 'streams': []})
        assert response.status_code == code

    asyncio.run(request())


def test_poll_negotiation_emits_valid_wire_and_updates_owner_registration(queue, monkeypatch):
    from quart import Quart
    from routes import desktop
    monkeypatch.setattr(desktop, '_resolve_bridge_caller', lambda kind: (True, 'owner', 'key'))

    # The node-registry trust gate has its own specs (test_desktop_node_registry.py).
    async def admitted(*args, **kwargs):
        return None

    monkeypatch.setattr(desktop, '_node_admission', admitted)
    monkeypatch.setattr(desktop, 'register_agent', queue.register_agent)
    monkeypatch.setattr(desktop, 'resolve_results', queue.resolve_results)
    monkeypatch.setattr(desktop, 'resolve_streams', queue.resolve_streams)
    enqueue(queue, 'one')

    async def take(**kwargs):
        kwargs.pop('timeout', None)
        return queue.take_pending_commands(**kwargs)

    monkeypatch.setattr(desktop, 'take_pending_commands_async', take)
    app = Quart(__name__)
    app.register_blueprint(desktop.desktop_bp)

    async def request():
        response = await app.test_client().post('/api/desktop/poll', json={
            'agent': {'agent_id': 'device-a', 'protocol_version': 3,
                      'execution_slots': 1, 'active_command_ids': []},
            'results': [], 'streams': []})
        assert response.status_code == 200
        wire = await response.get_json()
        Draft202012Validator(contract()).validate(wire)
        assert len(wire['commands']) == 1
        record = queue.agent_snapshot('device-a')
        assert record['user_id'] == 'owner'
        assert record['key_id'] == 'key'

    asyncio.run(request())


def test_live_execution_outlives_pickup_deadline_on_other_device_poll(queue, clock):
    result, error = queue.enqueue_desktop_command(
        'desktop_system_info', {}, user_id='owner', target_agent_id='device-a',
        cmd_id='long-work', ttl=90)
    assert error is None and result == 'long-work'
    assert queue.take_pending_commands(agent_id='device-a', user_id='owner')[0]['id'] == 'long-work'
    clock['now'] += 1000
    queue.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 1,
                                      'active_command_ids': ['long-work']}, user_id='owner')
    assert queue.take_pending_commands(agent_id='device-b', user_id='owner') == []
    assert not snapshot(queue, 'long-work')['settled']
    clock['now'] += 1000
    queue.take_pending_commands(agent_id='device-b', user_id='owner')
    record = snapshot(queue, 'long-work')
    assert record['settled']
    assert 'expired' in record['error']


def test_cancel_has_priority_even_when_work_fills_batch(queue):
    queue.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 1000,
                                      'active_command_ids': []}, user_id='owner')
    for index in range(300):
        enqueue(queue, str(index))
    enqueue(queue, 'cancel', kind='paper_build_cancel')
    wire = queue.take_pending_commands(agent_id='device-a', user_id='owner')
    assert wire[0]['id'] == 'cancel'
    assert len(wire) == limit('command_batch')


def test_zero_slots_and_old_queue_age_cannot_refuse_accepted_work(queue, clock):
    for index in range(40):
        enqueue(queue, str(index))
    clock['now'] += 1000
    queue.register_agent('device-a', {'protocol_version': 3, 'execution_slots': 0,
                                      'active_command_ids': []}, user_id='owner')
    batch = queue.take_pending_commands(agent_id='device-a', user_id='owner')
    assert len(batch) == 40 and all(row['deadline_enforced'] is False for row in batch)
    assert all(not snapshot(queue, str(i))['settled'] for i in range(40))
    assert queue.take_pending_commands(agent_id='device-a', user_id='owner') == batch


def test_explicit_pickup_ttl_still_refuses_before_dispatch(queue, clock):
    result, error = queue.enqueue_desktop_command(
        'desktop_system_info', {}, user_id='owner', target_agent_id='device-a',
        cmd_id='explicit', ttl=1)
    assert error is None and result == 'explicit'
    clock['now'] += 2
    assert queue.take_pending_commands(agent_id='device-a', user_id='owner') == []
    record = snapshot(queue, 'explicit')
    assert record['settled'] and 'expired' in record['error']
