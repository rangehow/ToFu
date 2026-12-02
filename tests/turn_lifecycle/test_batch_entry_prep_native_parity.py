"""Single-path Rust batch-entry preparation (zero Python fallback)."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_batch_entry_prep_fallback_is_deleted():
    assert not hasattr(life, '_python_prepare_task_event_batch_entry')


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


def _prepare(task, entry, **over):
    values = dict(attempt_id='a', user_id=7, actor='assistant',
                  previous={'content': 'ab', 'thinking': '',
                            'toolRounds': []},
                  segments_stable=True, revision=4, fold_due=False,
                  live_flow=False)
    values.update(over)
    return life._prepare_task_event_batch_entry(task, entry, **values)


@pytest.fixture(autouse=True)
def _fixed_now(monkeypatch):
    monkeypatch.setattr(life, '_now_ms', lambda: 123456789)


def test_slim_progress_entry():
    prepared = _prepare(_task(), _entry())
    assert prepared.slim is True
    assert prepared.progress is True
    assert prepared.payload['now'] == 123456789
    assert prepared.payload['event_type'] == 'projection_updated'
    assert prepared.payload['terminal'] is False
    assert prepared.applied_projection['content'] == 'abc'


def test_fold_due_entry_builds_a_structural_patch():
    prepared = _prepare(_task(), _entry(), fold_due=True)
    assert prepared.slim is False
    assert prepared.payload['projection_patch']['baseRevision'] == 4
    assert prepared.applied_projection['content'] == 'abc'


def test_preceding_events_increase_the_row_count():
    entry = _entry(sequence=3)
    entry.task_event['preceding_events'] = [
        {'task_id': 't', 'sequence': 1, 'event': {'type': 'delta'}},
        {'task_id': 't', 'sequence': 2, 'event': {'type': 'delta'}},
    ]
    prepared = _prepare(_task(), entry)
    assert prepared.rows == 3


def test_projection_source_round_trip():
    source = {'content': 'source', 'thinking': '', 'toolRounds': [],
              '_activityLastLlmRound': 9}
    task = _task(_activityLastLlmRound=5)
    prepared = _prepare(task, _entry(projection_source=copy.deepcopy(source)))
    assert task['_activityLastLlmRound'] == 5
    assert prepared.applied_projection['content'] == 'source'


def test_live_flow_ignores_the_detached_source():
    source = {'content': 'source', 'thinking': '', 'toolRounds': [],
              '_activityLastLlmRound': 9}
    prepared = _prepare(
        _task(_activityLastLlmRound=5), _entry(projection_source=source),
        live_flow=True)
    assert prepared.payload['task_event']['sequence'] == 1
    assert prepared.applied_projection['content'] == 'abc'


def test_flow_root_and_unstable_segments_are_preserved():
    task = _task(_flowRootAttemptId='root')
    prepared = _prepare(task, _entry(), segments_stable=False, fold_due=True)
    assert prepared.payload['flow_root_attempt_id'] == 'root'
    assert isinstance(prepared.applied_projection.get('segments'), list)
