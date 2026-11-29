"""Native batch-entry preparation matches the Python storage-transaction oracle."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


def _entry(raw_event=None, *, sequence=1, projection_source=None,
           preceding_events=None):
    return life.TaskEventBatchEntry(
        raw_event=raw_event or {
            'type': 'delta', 'content': 'abc', 'attemptId': 'a'},
        sequence=sequence,
        projection_source=projection_source,
        preceding_events=preceding_events,
        task_event={'task_id': 't', 'sequence': sequence,
                    'event': {'type': 'delta', 'content': 'abc'}},
    )


def _task(**over):
    task = {'_attemptId': 'a', 'id': 't', 'content': 'abc',
            'thinking': '', '_activityLastLlmRound': 5}
    task.update(over)
    return task


def _prepare(impl, task, entry, **over):
    values = dict(attempt_id='a', user_id=7, actor='assistant',
                  previous={'content': 'ab', 'thinking': '',
                            'toolRounds': []},
                  segments_stable=True, revision=4, fold_due=False,
                  live_flow=False)
    values.update(over)
    return impl(task, entry, **values)


def _compare(task, entry, **over):
    native_task, oracle_task = copy.deepcopy(task), copy.deepcopy(task)
    native_entry = copy.deepcopy(entry)
    oracle_entry = copy.deepcopy(entry)
    native = _prepare(life._prepare_task_event_batch_entry,
                      native_task, native_entry, **over)
    oracle = _prepare(life._python_prepare_task_event_batch_entry,
                      oracle_task, oracle_entry, **over)
    assert dict(native.payload) == dict(oracle.payload)
    assert native.wire == oracle.wire
    assert native.applied_projection == oracle.applied_projection
    assert (native.slim, native.progress, native.rows) == (
        oracle.slim, oracle.progress, oracle.rows)
    assert native_task == oracle_task
    assert native_entry.task_event == oracle_entry.task_event
    return native


@pytest.fixture(autouse=True)
def _fixed_now(monkeypatch):
    monkeypatch.setattr(life, '_now_ms', lambda: 123456789)


def test_slim_progress_entry_matches_oracle():
    prepared = _compare(_task(), _entry())
    assert prepared.slim is True
    assert prepared.progress is True
    assert prepared.payload['now'] == 123456789
    assert prepared.payload['event_type'] == 'projection_updated'
    assert prepared.payload['terminal'] is False


def test_fold_due_entry_builds_a_structural_patch():
    prepared = _compare(_task(), _entry(), fold_due=True)
    assert prepared.slim is False
    assert prepared.payload['projection_patch']['baseRevision'] == 4
    assert prepared.applied_projection['content'] == 'abc'


def test_preceding_events_increase_the_row_count():
    entry = _entry(sequence=3)
    entry.task_event['preceding_events'] = [
        {'task_id': 't', 'sequence': 1, 'event': {'type': 'delta'}},
        {'task_id': 't', 'sequence': 2, 'event': {'type': 'delta'}},
    ]
    prepared = _compare(_task(), entry)
    assert prepared.rows == 3


def test_projection_source_round_trip_matches_oracle():
    source = {'content': 'source', 'thinking': '', 'toolRounds': [],
              '_activityLastLlmRound': 9}
    task = _task(_activityLastLlmRound=5)
    native_task, oracle_task = copy.deepcopy(task), copy.deepcopy(task)
    native = _prepare(life._prepare_task_event_batch_entry, native_task,
                      _entry(projection_source=source))
    oracle = _prepare(life._python_prepare_task_event_batch_entry,
                      oracle_task, _entry(projection_source=source))
    assert native_task == oracle_task
    assert native_task['_activityLastLlmRound'] == 5
    assert native.applied_projection == oracle.applied_projection
    assert native.payload == oracle.payload


def test_live_flow_ignores_the_detached_source():
    source = {'content': 'source', 'thinking': '', 'toolRounds': [],
              '_activityLastLlmRound': 9}
    prepared = _compare(
        _task(_activityLastLlmRound=5), _entry(projection_source=source),
        live_flow=True)
    assert prepared.payload['task_event']['sequence'] == 1


def test_flow_root_and_unstable_segments_are_preserved():
    task = _task(_flowRootAttemptId='root')
    prepared = _compare(task, _entry(), segments_stable=False, fold_due=True)
    assert prepared.payload['flow_root_attempt_id'] == 'root'
    assert isinstance(prepared.applied_projection.get('segments'), list)
