"""Native durable-row reconciliation and batch bisection loop match the oracle."""
from __future__ import annotations

import json
from types import SimpleNamespace

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


def _canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':')).encode()


def _stamp(value):
    return {'stamped': value}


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
    rows = [*(entry.task_event.get('preceding_events') or ()),
            entry.task_event]
    return {row['sequence']: {'stamped': row['event']} for row in rows}


def _read(rows, calls=None):
    def read_events(task_id, *, since_event_id, limit, raise_on_error):
        if calls is not None:
            calls.append((task_id, since_event_id, limit, raise_on_error))
        return [{'event_id': sequence, 'payload': payload}
                for sequence, payload in rows.items()]
    return read_events


def _reconcile(entries, stored, calls=None):
    return life._native.task_event_rows_durable(
        't', entries, _stamp, lambda event: event, _canonical,
        _read(stored, calls))


def test_missing_rows_are_not_durable():
    entry = _entry({'type': 'delta'}, sequence=2)
    assert _reconcile([entry], {}) == ('missing', '')


def test_matching_rows_are_durable():
    entry = _entry({'type': 'delta'}, {'type': 'done'}, sequence=2)
    stored = {sequence: {'stamped': event} for sequence, event in {
        1: {'type': 'delta'}, 2: {'type': 'done'}}.items()}
    assert _reconcile([entry], stored) == ('durable', '')


def test_partial_rows_are_a_conflict():
    entry = _entry({'type': 'delta'}, sequence=2)
    stored = {2: {'stamped': {'type': 'done'}}}
    status, message = _reconcile([entry], stored)
    assert status == 'conflict'
    assert message == ('Turn event batch is partially durable; '
                       'refusing to rebase it')


def test_extra_durable_rows_are_ignored():
    entry = _entry({'type': 'delta'}, sequence=2)
    stored = {2: {'stamped': {'type': 'delta'}},
              99: {'stamped': {'type': 'other'}}}
    assert _reconcile([entry], stored) == ('durable', '')


def test_read_range_covers_the_complete_carrier():
    entry = _entry({'type': 'a'}, {'type': 'b'}, sequence=3)
    calls = []
    assert _reconcile([entry], _rows_for(entry), calls) == ('durable', '')
    assert calls == [('t', 0, 3, True)]


def test_empty_entries_raise():
    with pytest.raises(ValueError):
        _reconcile([], {})


class _BatchEntry:
    def __init__(self, sequence):
        self.sequence = sequence
        self.outcome = None


def _run(driver, scenario, count=4):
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

    driver(entries, chunk, per_event)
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


@pytest.mark.parametrize('scenario', [
    _commit_all, _refuse_then_commit, _unsupported_then_per_event, _stop,
])
def test_batch_driver_matches_python_loop(scenario):
    native = _run(life._native.drive_task_event_batches, scenario)
    oracle = _run(life._python_drive_task_event_batches, scenario)
    assert native == oracle


def test_bisection_processes_head_middle_tail_in_order():
    calls, outcomes = _run(
        life._native.drive_task_event_batches, _refuse_then_commit, count=5)
    assert calls == [
        ('chunk', [1, 2, 3, 4, 5]),
        ('chunk', [1, 2]),
        ('chunk', [3, 4, 5]),
    ]
    assert outcomes == ['carried'] * 5


def test_committed_false_stops_the_loop():
    calls, outcomes = _run(
        life._native.drive_task_event_batches, _stop, count=3)
    assert calls == [('chunk', [1, 2, 3])]
    assert outcomes == [None, None, None]
