"""Native storage retry/deadline loop matches the Python client policy."""
from __future__ import annotations

import pytest

from lib.storage import client as storage_client

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(storage_client._native is None,
                       reason='native event-log extension absent'),
]

StorageError = storage_client.StorageError


def _error(code='database_timeout', *, retryable=True, after=25,
           not_dispatched=False, message='x'):
    return StorageError(
        code, message, retryable, after,
        request_not_dispatched=not_dispatched)


def _run(script, *, kind='query', attempts=None, remaining=10.0,
         cancelled=False):
    attempts = attempts or len(script) + 1
    calls = {'attempts': [], 'sleeps': [], 'retries': [], 'exhausted': 0,
             'errors': [], 'cancelled': 0}
    state = {'now': 100.0}

    def attempt(index):
        calls['attempts'].append(index)
        item = script[index] if index < len(script) else 'ok'
        if isinstance(item, BaseException):
            raise item
        return item

    def sleep(delay, index, total, code, error):
        calls['sleeps'].append((delay, index, total, code, str(error)))
        state['now'] += delay

    def on_retry(index, total, delay, code):
        calls['retries'].append((index, total, delay, code))

    def on_exhausted():
        calls['exhausted'] += 1

    def on_error(code):
        calls['errors'].append(code)

    def on_cancelled():
        calls['cancelled'] += 1

    def run():
        return storage_client._native.run_storage_retry_loop(
            kind, attempts, state['now'] + remaining, attempt,
            lambda: state['now'], sleep,
            lambda: cancelled, on_retry, on_exhausted, on_error,
            on_cancelled, StorageError, storage_client._RETRYABLE_CODES)

    return run, calls


def test_read_retries_classified_error_then_succeeds():
    run, calls = _run([_error()])
    assert run() == 'ok'
    assert calls['attempts'] == [0, 1]
    assert calls['sleeps'][0][:4] == (0.025, 0, 2, 'database_timeout')
    assert calls['retries'] == []


def test_command_pre_dispatch_retries_with_metric():
    run, calls = _run([_error(not_dispatched=True)], kind='command')
    assert run() == 'ok'
    assert calls['retries'] == [(0, 2, 0.025, 'database_timeout')]
    assert calls['sleeps']


def test_command_ambiguous_error_is_not_retried():
    run, calls = _run([_error(not_dispatched=False)], kind='command')
    with pytest.raises(StorageError):
        run()
    assert calls['attempts'] == [0]
    assert calls['sleeps'] == []
    assert calls['errors'] == ['database_timeout']


def test_non_retryable_code_is_not_retried():
    run, calls = _run([_error(code='database_conflict', retryable=False)])
    with pytest.raises(StorageError):
        run()
    assert calls['attempts'] == [0]


def test_exhaustion_reports_pre_dispatch_metric():
    run, calls = _run(
        [_error(not_dispatched=True), _error(not_dispatched=True)],
        kind='command', attempts=2)
    with pytest.raises(StorageError):
        run()
    assert calls['exhausted'] == 1
    assert calls['errors'] == ['database_timeout']
    assert calls['attempts'] == [0, 1]


def test_budget_exhaustion_stops_without_sleep():
    run, calls = _run([_error()], remaining=0.01)
    with pytest.raises(StorageError):
        run()
    assert calls['sleeps'] == []
    assert calls['errors'] == ['database_timeout']


def test_cancellation_stops_without_retry():
    run, calls = _run([_error()], cancelled=True)
    with pytest.raises(StorageError):
        run()
    assert calls['cancelled'] == 1
    assert calls['sleeps'] == []
    assert calls['errors'] == []


def test_non_storage_error_propagates():
    run, calls = _run([RuntimeError('boom')])
    with pytest.raises(RuntimeError):
        run()
    assert calls['attempts'] == [0]
    assert calls['errors'] == []


def test_missing_retry_after_defaults_to_50ms():
    run, calls = _run([_error(after=None)])
    assert run() == 'ok'
    assert calls['sleeps'][0][0] == 0.05


def test_negative_retry_after_is_clamped():
    run, calls = _run([_error(after=-1)])
    assert run() == 'ok'
    assert calls['sleeps'][0][0] == 0.0
