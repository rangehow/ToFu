"""Native frame-failure classification and abort stamping match the oracle."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib import turn_lifecycle as life
from lib.agent_core.storage_errors import StorageError
from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_EVENT_TYPES

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


@pytest.mark.parametrize('code,message', [
    ('storage_payload_too_large', 'too big'),
    ('database_protocol_error', 'Frame EXCEEDS the size limit (67108864)'),
    ('database_protocol_error', 'prefix frame exceeds the size limit suffix'),
    ('database_protocol_error', 'a different protocol failure'),
    ('database_resource_exhausted', life._SETTLEABLE_BUDGET_REFUSAL),
    ('database_resource_exhausted', life._SETTLEABLE_BUDGET_REFUSAL + ' '),
    ('database_resource_exhausted', 'other exhaustion'),
    ('other', 'frame exceeds the size limit'),
])
def test_frame_error_classification_matches_oracle(code, message):
    exc = StorageError(code, message)
    assert (life._is_frame_overflow_error(exc)
            == life._python_is_frame_overflow_error(exc))
    assert (life._is_settleable_budget_refusal(exc)
            == life._python_is_settleable_budget_refusal(exc))


def test_payload_cap_short_circuits_message():
    exc = SimpleNamespace(code='storage_payload_too_large', message='x')
    assert life._is_frame_overflow_error(exc) is True


def test_refused_frame_loggability_matches_oracle():
    settleable = StorageError(
        'database_resource_exhausted', life._SETTLEABLE_BUDGET_REFUSAL)
    other = StorageError('database_resource_exhausted', 'other')
    terminal = sorted(TASK_REPLAY_TERMINAL_EVENT_TYPES)[0]
    for exc in (settleable, other):
        for task_event in (None, {'task_id': 't'}):
            for raw_event in ({'type': 'text_delta'}, {'type': terminal}):
                assert (life._refused_frame_is_loggable(
                    exc, raw_event, task_event)
                    == life._python_refused_frame_is_loggable(
                        exc, raw_event, task_event))


class _AbortEvent:
    def __init__(self):
        self.calls = 0

    def set(self):
        self.calls += 1


def _stamped(task):
    task = dict(task)
    task.pop('_abort_timestamp', None)
    task.pop('abort_event', None)
    return task


def test_frame_overflow_abort_matches_oracle():
    native, oracle = {}, {}
    native_event, oracle_event = _AbortEvent(), _AbortEvent()
    native['abort_event'], oracle['abort_event'] = native_event, oracle_event
    life._signal_frame_overflow_abort(native, 'attempt', 'text_delta')
    life._python_signal_frame_overflow_abort(oracle, 'attempt', 'text_delta')
    assert _stamped(native) == _stamped(oracle)
    assert native['aborted'] is True
    assert native['_abort_reason'] == 'storage_frame_overflow'
    assert isinstance(native['_abort_timestamp'], float)
    assert native_event.calls == oracle_event.calls == 1


def test_authority_integrity_abort_matches_oracle():
    native, oracle = {}, {}
    native_event, oracle_event = _AbortEvent(), _AbortEvent()
    native['abort_event'], oracle['abort_event'] = native_event, oracle_event
    life._signal_authority_integrity_abort(
        native, 'attempt', 'tool_result', detail='corrupt')
    life._python_signal_authority_integrity_abort(
        oracle, 'attempt', 'tool_result', detail='corrupt')
    assert _stamped(native) == _stamped(oracle)
    assert native['_abort_reason'] == 'storage_authority_integrity'
    assert native_event.calls == oracle_event.calls == 1


def test_prior_abort_is_never_clobbered():
    native = {'aborted': True, '_abort_reason': 'user',
              '_abort_timestamp': 1.0, 'abort_event': _AbortEvent()}
    life._signal_frame_overflow_abort(native, 'attempt', 'text_delta')
    life._signal_authority_integrity_abort(
        native, 'attempt', 'text_delta', detail='x')
    assert native == {'aborted': True, '_abort_reason': 'user',
                      '_abort_timestamp': 1.0,
                      'abort_event': native['abort_event']}
    assert native['abort_event'].calls == 0
    assert life._native.stamp_task_abort(native, 'other') is False


def test_stamp_task_abort_without_event():
    task = {}
    assert life._native.stamp_task_abort(task, 'storage_frame_overflow') is True
    assert task['aborted'] is True
    assert task['_abort_reason'] == 'storage_frame_overflow'
    assert isinstance(task['_abort_timestamp'], float)
