"""Native event-batcher planning/response helpers match the Python oracle."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.storage import event_batcher

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(event_batcher._native is None,
                       reason='native event-log extension absent'),
]


def _builder(event_max_bytes=1_000_000):
    return SimpleNamespace(_event_max_bytes=event_max_bytes)


def _build(builder, task_id='t', sequence=3, event=None, **kwargs):
    return event_batcher.StorageEventBatcher._build_pending_event(
        builder, task_id, sequence,
        event if event is not None else {'type': 'delta', 'n': 1}, **kwargs)


def _oracle_build(builder, task_id='t', sequence=3, event=None, **kwargs):
    return event_batcher.StorageEventBatcher._python_build_pending_event(
        builder, task_id, sequence,
        event if event is not None else {'type': 'delta', 'n': 1}, **kwargs)


@pytest.mark.parametrize('kwargs', [
    {},
    {'require_attempts_live': ['a', 'b']},
    {'worker_claim': {'claim': 1}, 'user_id': 7},
    {'event': {'type': 'x' * 200}},
    {'event': {'kind': 'no-type'}},
    {'event': ['not', 'a', 'dict']},
])
def test_pending_event_build_matches_oracle(kwargs):
    event = kwargs.pop('event', None)
    native = _build(_builder(), event=event, **kwargs)
    oracle = _oracle_build(_builder(), event=event, **kwargs)
    assert native.payload == oracle.payload
    assert native.task_id == oracle.task_id
    assert native.wire_bytes == oracle.wire_bytes
    assert native.retained_bytes == oracle.retained_bytes
    assert native.raw_event_json_bytes == oracle.raw_event_json_bytes
    assert native.task_id_bytes == oracle.task_id_bytes
    assert native.event_type_bytes == oracle.event_type_bytes
    assert native.logical_type_bytes == oracle.logical_type_bytes


def test_oversized_event_refusal_matches_oracle():
    with pytest.raises(event_batcher.StorageError) as native:
        _build(_builder(1), event={'type': 'delta'})
    with pytest.raises(event_batcher.StorageError) as oracle:
        _oracle_build(_builder(1), event={'type': 'delta'})
    assert native.value.code == oracle.value.code
    assert native.value.message == oracle.value.message


def test_unserializable_event_matches_oracle():
    with pytest.raises(event_batcher.StorageError) as native:
        _build(_builder(), event={'bad': object()})
    with pytest.raises(event_batcher.StorageError) as oracle:
        _oracle_build(_builder(), event={'bad': object()})
    assert native.value.code == oracle.value.code == 'database_protocol_error'
    assert native.value.message == oracle.value.message


def _pending(wire=10, barrier=False, raw=5, task=2, event_type=4, logical=1):
    return SimpleNamespace(payload=None if barrier else b'{}', wire_bytes=wire,
                           retained_bytes=wire, raw_event_json_bytes=raw,
                           task_id_bytes=task, event_type_bytes=event_type,
                           logical_type_bytes=logical)


def _plan_oracle(pending, max_batch, max_bytes, capacity, estimate):
    count = batch_bytes = composition_bytes = 0
    for candidate in pending:
        barrier = candidate.payload is None
        cost = (0 if barrier or capacity is None else estimate(
            candidate.raw_event_json_bytes, candidate.task_id_bytes,
            candidate.event_type_bytes, candidate.logical_type_bytes))
        if (not barrier and count
                and (batch_bytes + candidate.wire_bytes > max_bytes
                     or (capacity is not None
                         and composition_bytes + cost > capacity))):
            break
        count += 1
        batch_bytes += candidate.wire_bytes
        composition_bytes += cost
        if barrier or count >= max_batch:
            break
    return count, batch_bytes, composition_bytes


@pytest.mark.parametrize('pending,max_batch,max_bytes,capacity', [
    ([], 10, 100, None),
    ([_pending()], 10, 100, None),
    ([_pending(barrier=True), _pending()], 10, 100, None),
    ([_pending(wire=60), _pending(wire=60)], 10, 100, None),
    ([_pending(wire=10), _pending(wire=10), _pending(wire=10)], 2, 100, None),
    ([_pending(raw=10), _pending(raw=10)], 10, 100, 15),
    ([_pending(raw=1), _pending(raw=20)], 10, 100, 15),
])
def test_batch_plan_matches_oracle(pending, max_batch, max_bytes, capacity):
    estimate = lambda raw, task, event_type, logical: raw
    native = event_batcher._native.plan_event_batch(
        pending, max_batch, max_bytes, capacity, estimate)
    assert native == _plan_oracle(
        pending, max_batch, max_bytes, capacity, estimate)


@pytest.mark.parametrize('response,expected', [
    ({'results': [], 'inserted': 0, 'deduplicated': 0},
     ('ok', [], 0, 0, [])),
    ({'results': [{'applied': True}], 'inserted': 1, 'deduplicated': 2},
     ('ok', [{'applied': True}], 1, 2, [])),
    ({'results': [{'rejected': 'attempt_not_live'}], 'inserted': 0},
     ('ok', [{'rejected': 'attempt_not_live'}], 0, 0, [0])),
    ({'results': [{'rejected': 'other'}]}, ('ok', [{'rejected': 'other'}],
                                            0, 0, [])),
    ({'results': [{}, {}]}, ('ok', [{}, {}], 0, 0, [])),
])
def test_batch_response_classification(response, expected):
    status, message, results, inserted, dedup, stale = (
        event_batcher._native.classify_event_batch_response(
            response, len(response.get('results', []))))
    assert (status, results, inserted, dedup, stale) == expected


def test_batch_response_length_mismatch():
    status, message, results, inserted, dedup, stale = (
        event_batcher._native.classify_event_batch_response(
            {'results': [{}]}, 2))
    assert status == 'error'
    assert message == 'Storage event batch response length mismatch'
    assert results == [] and stale == []


def test_batch_response_non_mapping_is_an_error():
    status, message, *_ = event_batcher._native.classify_event_batch_response(
        [], 1)
    assert status == 'error'
    assert message == 'Storage event batch response is invalid'


def _failure(**kwargs):
    return event_batcher._native.capture_event_batch_failure(
        5, event_batcher.StorageError(**kwargs),
        event_batcher.StorageError, event_batcher.ERROR_CODES)


def test_capture_storage_failure_fields():
    assert _failure(code='database_timeout', message='down', retryable=True,
                    retry_after_ms=25, operation_id='op',
                    request_not_dispatched=True) == (
        5, 'database_timeout', 'down', True, 25, 'op', True)


def test_capture_unknown_code_and_truncation():
    _, code, message, retryable, retry_after, operation_id, *_ = _failure(
        code='not_a_code', message='x' * 2000, operation_id='y' * 300)
    assert code == 'database_internal'
    assert len(message) == 1024
    assert len(operation_id) == 128
    assert retry_after is None


@pytest.mark.parametrize('retryable,retry_after,not_dispatched,expected', [
    (1, 5, 1, (False, 5, False)),
    (True, -1, True, (True, 0, True)),
    (True, True, False, (True, 1, False)),
    (True, 2**63, False, (True, None, False)),
])
def test_capture_flag_semantics(retryable, retry_after, not_dispatched,
                                expected):
    captured = _failure(code='database_timeout', message='m',
                        retryable=retryable, retry_after_ms=retry_after,
                        request_not_dispatched=not_dispatched)
    assert (captured[3], captured[4], captured[6]) == expected


def test_capture_non_storage_error():
    assert event_batcher._native.capture_event_batch_failure(
        3, RuntimeError('boom'), event_batcher.StorageError,
        event_batcher.ERROR_CODES) == (
        3, 'database_internal', 'Storage event batch failed', False, None,
        '', False)


def test_select_earliest_failure():
    native = event_batcher._native.select_earliest_failure
    first = (2, 'database_timeout', 'a', True, None, '', False)
    earlier = (1, 'database_timeout', 'b', True, None, '', False)
    later = (3, 'database_timeout', 'c', True, None, '', False)
    zero = (0, 'database_internal', 'z', False, None, '', False)
    assert native(None, first) == first
    assert native(first, later) == first
    assert native(first, earlier) == earlier
    assert native(None, zero) is None
    assert native(first, zero) == first


def test_barrier_failure():
    native = event_batcher._native.barrier_failure
    failure = (2, 'database_timeout', 'a', True, None, '', False)
    assert native(None, 3) is None
    assert native(failure, 2) == failure
    assert native(failure, 1) is None
