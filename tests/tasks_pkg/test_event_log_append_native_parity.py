"""Native durable event-append preparation matches the Python append path."""
from __future__ import annotations

import pytest

from lib.tasks_pkg import event_log

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(event_log._native is None,
                       reason='native event-log extension absent'),
]


def _normalize(value):
    return event_log._native.normalize_require_attempts_live(value)


@pytest.mark.parametrize('value', [
    None, [], ['a'], ['a', 'b'], ('a',), 'ab', 'a',
    ['x' * 128], ('a', 'b'), {'a': 1},
])
def test_fence_normalization_matches_oracle(value):
    native = _normalize(value)
    try:
        oracle = event_log._python_normalize_require_attempts_live(value)
    except event_log.EventDurabilityError as exc:
        assert native[0] is False
        assert native[2] == str(exc)
        return
    assert native[0] is True
    assert native[1] == oracle


@pytest.mark.parametrize('value', [
    ['a', 'b', 'c'], [''], [1], ['x' * 129], [None],
])
def test_invalid_fence_raises(value):
    with pytest.raises(event_log.EventDurabilityError):
        event_log._normalize_require_attempts_live(value)
    assert _normalize(value)[0] is False


def test_non_iterable_fence_raises_type_error():
    with pytest.raises(TypeError):
        event_log._normalize_require_attempts_live(7)
    with pytest.raises(TypeError):
        event_log._python_normalize_require_attempts_live(7)


@pytest.mark.parametrize('task_id,event_id,event,message', [
    ('', 1, {}, 'task_id is required for durable events'),
    (None, 1, {}, 'task_id is required for durable events'),
    ('t', None, {},
     'event_id is required; TaskRuntime owns sequence allocation'),
    ('t', 1, [], 'durable task events must be objects'),
    ('t', 1, None, 'durable task events must be objects'),
])
def test_append_input_errors(task_id, event_id, event, message):
    assert event_log._native.append_input_error(
        task_id, event_id, event) == message


def test_append_input_accepts_valid_values():
    assert event_log._native.append_input_error('t', 1, {}) is None
    assert event_log._native.append_input_error(
        't', '2', {'type': 'delta'}) is None


def test_append_request_matches_python_shape():
    projected = {'type': 'delta'}
    batch, single = event_log._native.build_append_request(
        't', '3', projected, ['a'], None, 7, 12.5)
    assert batch == {
        'task_id': 't', 'sequence': 3, 'event': projected, 'wait': True,
        'timeout': 12.5, 'require_attempts_live': ['a'], 'user_id': 7,
    }
    assert single == {
        'task_id': 't', 'sequence': 3, 'event': projected,
        'require_attempts_live': ['a'], 'user_id': 7,
    }
    assert batch['event'] is projected
    assert single['event'] is projected


def test_append_request_omits_optional_keys():
    batch, single = event_log._native.build_append_request(
        't', 1, {}, None, None, None, 1.0)
    assert batch == {
        'task_id': 't', 'sequence': 1, 'event': {}, 'wait': True,
        'timeout': 1.0, 'require_attempts_live': None,
    }
    assert single == {'task_id': 't', 'sequence': 1, 'event': {}}


@pytest.mark.parametrize('result,expected', [
    ({'rejected': 'attempt_not_live'}, 'attempt_not_live'),
    ({'rejected': 'worker_claim_stale'}, 'worker_claim_stale'),
    ({'rejected': 'other'}, None),
    ({'ok': 1}, None),
    ([], None),
    (None, None),
])
def test_append_rejection_reason(result, expected):
    assert event_log._native.append_rejection_reason(result) == expected


def test_stale_message_matches_python():
    assert event_log._native.append_stale_message(
        'abcdefghijk', 4, 'attempt_not_live') == (
            'event 4 for task abcdefgh rejected: publication refused: '
            'attempt_not_live')


def _install_batcher(monkeypatch, batcher):
    monkeypatch.setattr(event_log, '_ensure_sidecar_batcher', lambda: batcher)
    monkeypatch.setattr(event_log, '_invalidate_event_read_caches',
                        lambda task_id: None)


class _Batcher:
    def __init__(self, result=None, error=None):
        self.result = result if result is not None else {'ok': 1}
        self.error = error
        self.kwargs = None

    def append(self, **kwargs):
        self.kwargs = kwargs
        if self.error is not None:
            raise self.error
        return self.result


def test_append_uses_native_batch_request(monkeypatch):
    batcher = _Batcher()
    _install_batcher(monkeypatch, batcher)
    assert event_log.append_persistent_event(
        'task', 3, {'type': 'delta'}, require_attempts_live=['a'],
        worker_claim={'claim': 1}, user_id=7) == {'ok': 1}
    assert batcher.kwargs['task_id'] == 'task'
    assert batcher.kwargs['sequence'] == 3
    assert batcher.kwargs['wait'] is True
    assert batcher.kwargs['require_attempts_live'] == ['a']
    assert batcher.kwargs['worker_claim'] == {'claim': 1}
    assert batcher.kwargs['user_id'] == 7
    assert 'deadline' not in batcher.kwargs


def test_append_falls_back_to_one_semantic_command(monkeypatch):
    import lib.storage as storage

    batcher = _Batcher(error=RuntimeError('batch down'))
    _install_batcher(monkeypatch, batcher)
    calls = []

    class Client:
        def command(self, operation, payload, command_id, **kwargs):
            calls.append((operation, payload, command_id, kwargs))
            return {'rejected': 'worker_claim_stale'}

    monkeypatch.setattr(storage, 'get_storage_client', lambda write=False: Client())
    with pytest.raises(event_log.EventAttemptStaleError):
        event_log.append_persistent_event(
            'task', 3, {'type': 'delta'}, worker_claim={'claim': 1}, user_id=7)
    assert calls[0][0] == 'event.append'
    assert calls[0][1] == {
        'task_id': 'task', 'sequence': 3, 'event': {'type': 'delta'},
        'worker_claim': {'claim': 1}, 'user_id': 7,
    }
    assert calls[0][2] is None
    assert calls[0][3]['priority'] == 'event'
    assert 'deadline' in calls[0][3]
