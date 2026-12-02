"""Single-path Rust frame-failure classification and abort stamping."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib import turn_lifecycle as life
from lib.agent_core.storage_errors import StorageError
from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_EVENT_TYPES

pytestmark = [pytest.mark.unit]


def test_python_frame_failure_fallbacks_are_deleted():
    for name in (
        '_python_is_frame_overflow_error',
        '_python_is_settleable_budget_refusal',
        '_python_refused_frame_is_loggable',
        '_python_signal_frame_overflow_abort',
        '_python_signal_authority_integrity_abort',
    ):
        assert not hasattr(life, name)


@pytest.mark.parametrize('code,message,is_overflow,is_budget', [
    ('storage_payload_too_large', 'too big', True, False),
    ('database_protocol_error', 'Frame EXCEEDS the size limit (67108864)', True, False),
    ('database_protocol_error', 'prefix frame exceeds the size limit suffix', True, False),
    ('database_protocol_error', 'a different protocol failure', False, False),
    ('database_resource_exhausted', life._SETTLEABLE_BUDGET_REFUSAL, False, True),
    ('database_resource_exhausted', life._SETTLEABLE_BUDGET_REFUSAL + ' ', False, False),
    ('database_resource_exhausted', 'other exhaustion', False, False),
    ('other', 'frame exceeds the size limit', False, False),
])
def test_frame_error_classification(code, message, is_overflow, is_budget):
    exc = StorageError(code, message)
    assert life._is_frame_overflow_error(exc) is is_overflow
    assert life._is_settleable_budget_refusal(exc) is is_budget


def test_payload_cap_short_circuits_message():
    exc = SimpleNamespace(code='storage_payload_too_large', message='x')
    assert life._is_frame_overflow_error(exc) is True


def test_refused_frame_loggability():
    settleable = StorageError(
        'database_resource_exhausted', life._SETTLEABLE_BUDGET_REFUSAL)
    other = StorageError('database_resource_exhausted', 'other')
    terminal = sorted(TASK_REPLAY_TERMINAL_EVENT_TYPES)[0]
    assert life._refused_frame_is_loggable(settleable, {'type': 'text_delta'}, {'task_id': 't'}) is True
    assert life._refused_frame_is_loggable(settleable, {'type': terminal}, {'task_id': 't'}) is False
    assert life._refused_frame_is_loggable(settleable, {'type': 'text_delta'}, None) is False
    assert life._refused_frame_is_loggable(other, {'type': 'text_delta'}, {'task_id': 't'}) is False


class _AbortEvent:
    def __init__(self):
        self.calls = 0

    def set(self):
        self.calls += 1


def test_frame_overflow_abort_stamps_task_and_sets_event():
    task = {'abort_event': _AbortEvent()}
    life._signal_frame_overflow_abort(task, 'attempt', 'text_delta')
    assert task['aborted'] is True
    assert task['_abort_reason'] == 'storage_frame_overflow'
    assert isinstance(task['_abort_timestamp'], float)
    assert task['abort_event'].calls == 1


def test_authority_integrity_abort_stamps_task_and_sets_event():
    task = {'abort_event': _AbortEvent()}
    life._signal_authority_integrity_abort(
        task, 'attempt', 'tool_result', detail='corrupt')
    assert task['aborted'] is True
    assert task['_abort_reason'] == 'storage_authority_integrity'
    assert isinstance(task['_abort_timestamp'], float)
    assert task['abort_event'].calls == 1


def test_prior_abort_is_never_clobbered():
    task = {'aborted': True, '_abort_reason': 'user',
            '_abort_timestamp': 1.0, 'abort_event': _AbortEvent()}
    life._signal_frame_overflow_abort(task, 'attempt', 'text_delta')
    life._signal_authority_integrity_abort(
        task, 'attempt', 'text_delta', detail='x')
    assert task['_abort_reason'] == 'user'
    assert task['_abort_timestamp'] == 1.0
    assert task['abort_event'].calls == 0
    assert life._stamp_task_abort(task, 'other') is False


def test_stamp_task_abort_without_event():
    task = {}
    assert life._stamp_task_abort(task, 'storage_frame_overflow') is True
    assert task['aborted'] is True
    assert task['_abort_reason'] == 'storage_frame_overflow'
    assert isinstance(task['_abort_timestamp'], float)
