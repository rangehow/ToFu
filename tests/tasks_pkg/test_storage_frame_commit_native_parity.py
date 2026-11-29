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


def _classify(response, request_id='rid'):
    return storage_client._native.classify_storage_response(
        response, request_id, storage_client.PROTOCOL_VERSION)


def _response(**over):
    response = {
        'protocol': storage_client.PROTOCOL_VERSION,
        'request_id': 'rid',
        'ok': True,
        'result': {'applied': True},
    }
    response.update(over)
    return response


def test_response_result():
    assert _classify(_response()) == (
        'result', '', {'applied': True}, None)


def test_response_result_missing_is_none():
    response = _response()
    response.pop('result')
    assert _classify(response) == ('result', '', None, None)


def test_response_protocol_mismatch():
    assert _classify(_response(protocol='other')) == (
        'protocol_error', 'Storage protocol version mismatch', None, None)


def test_response_correlation_failure_for_result():
    assert _classify(_response(request_id='other')) == (
        'protocol_error', 'Storage response correlation failed', None, None)


def test_response_uncorrelated_classified_error_keeps_payload():
    payload = {'code': 'database_timeout', 'message': 'busy',
               'retryable': True, 'retry_after_ms': 25}
    status, message, value, error = _classify(_response(
        request_id='other', ok=False, error=payload))
    assert status == 'error'
    assert message == ''
    assert value is None
    assert error['operation_id'] == 'rid'
    assert error['code'] == 'database_timeout'


def test_response_uncorrelated_non_mapping_error_fails_closed():
    assert _classify(_response(
        request_id='other', ok=False, error='boom'))[0] == 'protocol_error'


def test_response_matched_error_preserves_operation_id():
    payload = {'code': 'database_conflict', 'message': 'conflict',
               'operation_id': 'server-op'}
    status, _, _, error = _classify(_response(ok=False, error=payload))
    assert status == 'error'
    assert error['operation_id'] == 'server-op'


@pytest.mark.parametrize('error', [None, 'boom', 1, []])
def test_response_matched_malformed_error(error):
    status, message, value, payload = _classify(
        _response(ok=False, error=error))
    assert status == 'protocol_error'
    assert message == 'Malformed storage error response'
    assert value is None and payload is None


def _attempt(response=None, error=None):
    def send_recv(request, timeout):
        if error is not None:
            raise error
        return response

    return storage_client._native.storage_rpc_attempt(
        {'protocol': storage_client.PROTOCOL_VERSION}, 'rid', 2.0,
        send_recv, (TimeoutError, storage_client.socket.timeout),
        storage_client.PROTOCOL_VERSION)


def test_attempt_returns_result():
    assert _attempt(_response()) == (
        'result', '', {'applied': True}, None)


def test_attempt_protocol_mismatch():
    assert _attempt(_response(protocol='other')) == (
        'protocol', 'Storage protocol version mismatch', None, None)


def test_attempt_classified_error():
    status, _, _, error = _attempt(_response(
        ok=False, error={'code': 'database_timeout', 'message': 'busy'}))
    assert status == 'error'
    assert error['code'] == 'database_timeout'


@pytest.mark.parametrize('error,expected', [
    (TimeoutError('slow'), 'timeout'),
    (storage_client.socket.timeout('slow'), 'timeout'),
    (OSError('down'), 'unavailable'),
])
def test_attempt_transport_error_mapping(error, expected):
    assert _attempt(error=error)[0] == expected


def test_attempt_other_error_propagates():
    with pytest.raises(RuntimeError):
        _attempt(error=RuntimeError('boom'))
    with pytest.raises(storage_client.StorageError):
        _attempt(error=storage_client.StorageError(
            'database_conflict', 'conflict'))


def test_attempt_end_to_end_with_pooled_exchange(monkeypatch):
    owner = storage_client.StorageClient.__new__(
        storage_client.StorageClient)
    owner._token = 'tok'
    owner._response_frame_admission = type('A', (), {
        'reserve_frame': lambda self, size: type('R', (), {
            'close': lambda self: None})(),
        'observe_frame': lambda self, kind, size: None})()
    owner._pooled_exchange = (
        lambda request, timeout, admit: _response(
            request_id=request['request_id']))
    result = storage_client.StorageClient._attempt(
        owner, 'command', 'event.append_batch', {'events': []},
        timeout=2.0, command_id='cid', priority='event')
    assert result == {'applied': True}
