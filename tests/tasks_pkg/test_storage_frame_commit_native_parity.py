"""Native storage request-frame and committed-result boundaries match Python."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.storage import client as storage_client

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(storage_client._native is None,
                       reason='native event-log extension absent'),
]


def _frame(kind='command', operation='event.append_batch', payload=None,
           command_id='cid', priority='event', deadline=123,
           pooled=True, request_id='rid'):
    owner = SimpleNamespace(_token='tok')
    return storage_client.StorageClient._request_frame(
        owner, kind, operation,
        {'events': []} if payload is None else payload,
        timeout=2.0, command_id=command_id, priority=priority,
        deadline_unix_ms=deadline, pooled=pooled, request_id=request_id)


def test_command_frame_shape():
    payload = {'events': [{'task_id': 't'}]}
    frame = _frame(payload=payload)
    assert frame == {
        'protocol': storage_client.PROTOCOL_VERSION,
        'request_id': 'rid',
        'auth': 'tok',
        'kind': 'command',
        'operation': 'event.append_batch',
        'payload': storage_client.wire_payload(payload),
        'deadline_unix_ms': 123,
        'command_id': 'cid',
        'priority': 'event',
        'keep_alive': True,
    }


def test_query_frame_omits_command_fields():
    frame = _frame(kind='query', operation='event.list', command_id=None,
                   priority='user', pooled=False)
    assert frame == {
        'protocol': storage_client.PROTOCOL_VERSION,
        'request_id': 'rid',
        'auth': 'tok',
        'kind': 'query',
        'operation': 'event.list',
        'payload': storage_client.wire_payload({'events': []}),
        'deadline_unix_ms': 123,
    }


def test_frame_computes_deadline_when_absent():
    frame = _frame(deadline=None)
    assert isinstance(frame['deadline_unix_ms'], int)
    assert frame['deadline_unix_ms'] > 0


def _parse(result):
    return storage_client._native.parse_committed_command_result(
        result, 'storage.committed-events/v1')


def test_plain_result_is_published_as_plain():
    result = {'ok': 1}
    assert _parse(result) == ('plain', '', result, None)


def test_non_mapping_is_plain():
    result = ['not', 'a', 'mapping']
    assert _parse(result) == ('plain', '', result, None)


def test_committed_result_extracts_value_and_events():
    result = {
        '_storageCommitContract': 'storage.committed-events/v1',
        'value': {'inserted': 1},
        'events': [{'kind': 'event', 'sequence': 1}],
    }
    status, message, value, events = _parse(result)
    assert status == 'value'
    assert message == ''
    assert value == {'inserted': 1}
    assert events == [{'kind': 'event', 'sequence': 1}]


def test_committed_result_without_value_is_none():
    result = {
        '_storageCommitContract': 'storage.committed-events/v1',
        'events': [],
    }
    status, _, value, events = _parse(result)
    assert status == 'value'
    assert value is None
    assert events == []


def test_contract_version_mismatch():
    status, message, value, events = _parse({
        '_storageCommitContract': 'other/v1', 'events': []})
    assert status == 'error'
    assert message == 'Storage committed-event envelope version mismatch'
    assert value is None and events is None


@pytest.mark.parametrize('events', [None, {}, 'x', [1], [object()]])
def test_malformed_committed_events(events):
    status, message, value, _ = _parse({
        '_storageCommitContract': 'storage.committed-events/v1',
        'events': events,
    })
    assert status == 'error'
    assert message == 'Malformed storage committed-event envelope'
    assert value is None
