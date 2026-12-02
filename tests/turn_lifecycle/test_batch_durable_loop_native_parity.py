"""Single-path Rust durable-row reconciliation and batch bisection loop."""
from __future__ import annotations

import json

import pytest

from lib import turn_lifecycle as life
from lib.storage.errors import StorageError

pytestmark = [pytest.mark.unit]


def test_python_batch_durable_loop_fallbacks_are_deleted():
    for name in (
        '_python_task_event_rows_durable',
        '_python_drive_task_event_batches',
    ):
        assert not hasattr(life, name)


def _entry(*events, sequence=1):
    carrier = {'task_id': 't', 'sequence': sequence,
               'event': events[-1]}
    if len(events) > 1:
        carrier['preceding_events'] = [
            {'task_id': 't', 'sequence': index + 1, 'event': event}
            for index, event in enumerate(events[:-1])]
    return life.TaskEventBatchEntry(
        raw_event={}, sequence=sequence, task_event=carrier)


def _rows_for(entry):
    from lib.event_envelope import stamp_event_format_envelope
    from lib.task_replay.persistence_projection import project_event_usage_for_storage
    rows = [*(entry.task_event.get('preceding_events') or ()),
            entry.task_event]
    return {
        row['sequence']: stamp_event_format_envelope(project_event_usage_for_storage(row['event']))
        for row in rows
    }


def _reconcile(monkeypatch, entries, stored, calls=None):
    def fake_read(task_id, *, since_event_id, limit, raise_on_error):
        if calls is not None:
            calls.append((task_id, since_event_id, limit, raise_on_error))
        return [{'event_id': sequence, 'payload': payload}
                for sequence, payload in stored.items()]

    monkeypatch.setattr('lib.tasks_pkg.event_log.read_events', fake_read)
    return life._task_event_rows_durable('t', entries)


def test_missing_rows_are_not_durable(monkeypatch):
    entry = _entry({'type': 'delta'}, sequence=2)
    assert _reconcile(monkeypatch, [entry], {}) is False


def test_matching_rows_are_durable(monkeypatch):
    entry = _entry({'type': 'delta'}, {'type': 'done'}, sequence=2)
    assert _reconcile(monkeypatch, [entry], _rows_for(entry)) is True


def test_partial_rows_are_a_conflict(monkeypatch):
    entry = _entry({'type': 'delta'}, sequence=2)
    stored = {2: {'type': 'done'}}
    with pytest.raises(StorageError, match='partially durable'):
        _reconcile(monkeypatch, [entry], stored)


def test_extra_durable_rows_are_ignored(monkeypatch):
    entry = _entry({'type': 'delta'}, sequence=2)
    stored = {**_rows_for(entry), 99: {'type': 'other'}}
    assert _reconcile(monkeypatch, [entry], stored) is True


def test_read_range_covers_the_complete_carrier(monkeypatch):
    entry = _entry({'type': 'a'}, {'type': 'b'}, sequence=3)
    calls = []
    assert _reconcile(monkeypatch, [entry], _rows_for(entry), calls) is True
    assert calls == [('t', 0, 3, True)]


def test_empty_entries_raise(monkeypatch):
    with pytest.raises(ValueError):
        _reconcile(monkeypatch, [], {})


class _BatchEntry:
    def __init__(self, sequence):
        self.sequence = sequence
        self.outcome = None


def _run(scenario, count=4):
    entries = [_BatchEntry(index + 1) for index in range(count)]
    calls = []

    def chunk(pending):
        calls.append(('chunk', [entry.sequence for entry in pending]))
        return scenario(pending, calls)

    def per_event(pending):
        calls.append(('per_event', [entry.sequence for entry in pending]))
        for entry in pending:
            entry.outcome = 'carried'
        return True

    life._drive_task_event_batches(entries, chunk, per_event)
    return calls, [entry.outcome for entry in entries]


def _commit_all(pending, calls):
    for entry in pending:
        entry.outcome = 'carried'
    return True, True, None


def _refuse_then_commit(pending, calls):
    if len(calls) == 1:
        return False, True, len(pending)
    for entry in pending:
        entry.outcome = 'carried'
    return True, True, None


def _unsupported_then_per_event(pending, calls):
    return True, False, None


def _stop(pending, calls):
    return False, True, None


def test_commit_all_scenario():
    calls, outcomes = _run(_commit_all)
    assert calls == [('chunk', [1, 2, 3, 4])]
    assert outcomes == ['carried'] * 4


def test_unsupported_falls_back_to_per_event():
    calls, outcomes = _run(_unsupported_then_per_event)
    assert calls == [('chunk', [1, 2, 3, 4]), ('per_event', [1, 2, 3, 4])]
    assert outcomes == ['carried'] * 4


def test_bisection_processes_head_middle_tail_in_order():
    calls, outcomes = _run(_refuse_then_commit, count=5)
    assert calls == [
        ('chunk', [1, 2, 3, 4, 5]),
        ('chunk', [1, 2]),
        ('chunk', [3, 4, 5]),
    ]
    assert outcomes == ['carried'] * 5


def test_committed_false_stops_the_loop():
    calls, outcomes = _run(_stop, count=3)
    assert calls == [('chunk', [1, 2, 3])]
    assert outcomes == [None, None, None]
