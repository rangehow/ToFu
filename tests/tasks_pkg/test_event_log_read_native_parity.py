"""Native durable event-log reads match the Python cold-replay oracle."""
from __future__ import annotations

import pytest

from lib.tasks_pkg import event_log

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(event_log._native is None,
                       reason='native event-log extension absent'),
]


class _Query:
    def __init__(self, pages, error=None):
        self.pages = list(pages)
        self.error = error
        self.calls = []

    def __call__(self, operation, payload):
        self.calls.append((operation, dict(payload)))
        if self.error is not None:
            raise self.error
        return self.pages.pop(0) if self.pages else []


def _rows(start, count):
    return [{'sequence': start + index,
             'event': {'type': 'delta', 'n': start + index}}
            for index in range(count)]


def _read(task_id, since_event_id, limit, query, check=lambda payload: 'ok'):
    return event_log._native.read_event_rows(
        task_id, since_event_id, limit, query, check)


def test_pages_until_the_requested_limit():
    query = _Query([_rows(1, 1000), _rows(1001, 500)])
    rows = _read('t', None, 1500, query)
    assert [row['event_id'] for row in rows] == list(range(1, 1501))
    assert query.calls == [
        ('event.list', {'task_id': 't', 'after_sequence': -1, 'limit': 1000}),
        ('event.list', {'task_id': 't', 'after_sequence': 1000, 'limit': 500}),
    ]


def test_empty_task_and_zero_limit_short_circuit():
    query = _Query([_rows(1, 1)])
    assert _read('', None, 10, query) == []
    assert query.calls == []
    rows = _read('t', None, 0, query)
    assert len(rows) == 1
    assert query.calls[0][1]['limit'] == 1


def test_invalid_limit_uses_the_default_page():
    query = _Query([_rows(1, 1)])
    rows = _read('t', None, 'not-a-number', query)
    assert len(rows) == 1
    assert query.calls[0][1]['limit'] == 1000


def test_since_event_id_and_missing_sequence_cursor():
    query = _Query([[{'event': {'type': 'delta'}}]])
    rows = _read('t', 7, 5, query)
    assert rows == [{'event_id': 0, 'payload': {'type': 'delta'}}]
    assert query.calls[0][1]['after_sequence'] == 7


def test_unreadable_events_are_skipped_but_advance_the_cursor():
    query = _Query([[
        {'sequence': 1, 'event': {'type': 'newer-ignorable'}},
        {'sequence': 2, 'event': {'type': 'delta'}},
    ]])
    rows = _read(
        't', None, 10, query,
        check=lambda payload: ('newer-ignorable'
                               if payload.get('type') == 'newer-ignorable'
                               else 'ok'))
    assert rows == [{'event_id': 2, 'payload': {'type': 'delta'}}]


def test_missing_event_payload_is_an_empty_mapping():
    seen = []
    query = _Query([[{'sequence': 3}]])
    rows = _read('t', None, 10, query, check=lambda payload: seen.append(payload) or 'ok')
    assert rows == [{'event_id': 3, 'payload': {}}]
    assert seen == [{}]


def test_callback_errors_propagate():
    with pytest.raises(ValueError):
        _read('t', None, 10, _Query([], error=ValueError('boom')))
    with pytest.raises(event_log.EventFormatError):
        _read('t', None, 10, _Query([_rows(1, 1)]),
              check=lambda payload: (_ for _ in ()).throw(
                  event_log.EventFormatError('newer')))


def test_production_wrapper_matches_oracle(monkeypatch):
    import lib.storage as storage

    native_client = type('C', (), {'query': _Query([_rows(1, 3)])})()
    oracle_client = type('C', (), {'query': _Query([_rows(1, 3)])})()
    monkeypatch.setattr(storage, 'get_storage_client', lambda: native_client)
    native = event_log.read_events('t', limit=3)
    monkeypatch.setattr(storage, 'get_storage_client', lambda: oracle_client)
    oracle = event_log._python_read_events('t', limit=3)
    assert native == oracle
    assert [row['event_id'] for row in native] == [1, 2, 3]


def test_wrapper_error_policy_matches_oracle(monkeypatch):
    import lib.storage as storage

    client = type('C', (), {'query': _Query([], error=RuntimeError('down'))})()
    monkeypatch.setattr(storage, 'get_storage_client', lambda: client)
    assert event_log.read_events('t') == []
    with pytest.raises(RuntimeError):
        event_log.read_events('t', raise_on_error=True)


def test_wrapper_propagates_event_format_error(monkeypatch):
    import lib.storage as storage

    client = type('C', (), {'query': _Query([_rows(1, 1)])})()
    monkeypatch.setattr(storage, 'get_storage_client', lambda: client)
    monkeypatch.setattr(
        event_log, 'check_event_readable',
        lambda payload: (_ for _ in ()).throw(event_log.EventFormatError('newer')))
    with pytest.raises(event_log.EventFormatError):
        event_log.read_events('t', raise_on_error=False)
