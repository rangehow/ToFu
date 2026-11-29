"""Native batch chunk state machine matches the Python transaction oracle."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life
from lib.agent_core.storage_errors import StorageError

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


@pytest.mark.parametrize('code,message', [
    ('unknown_operation', 'x'),
    ('operation_not_implemented', 'x'),
    ('database_internal', 'unknown_operation'),
    ('database_internal', 'other'),
    ('database_protocol_error', 'Unknown storage operation'),
    ('database_protocol_error', 'other'),
    ('storage_payload_too_large', 'x'),
])
def test_authority_batch_support_matches_oracle(code, message):
    exc = StorageError(code, message)
    assert (life._authority_lacks_turn_event_batch(exc)
            == life._python_authority_lacks_turn_event_batch(exc))


@pytest.mark.parametrize('marker,pending,expected', [
    (None, [1, 2], None),
    ({'attemptId': 'a', 'sequences': [1, 2]}, [1, 2, 3], 2),
    ({'attemptId': 'a', 'sequences': [1, 2]}, [1, 3], None),
    ({'attemptId': 'b', 'sequences': [1]}, [1], None),
    ({'attemptId': 'a', 'sequences': [1, 2]}, [1], None),
    ({'attemptId': 'a', 'sequences': []}, [1], 0),
    ({'attemptId': 'a', 'sequences': 'x'}, [1], None),
])
def test_unknown_marker_prefix(marker, pending, expected):
    assert life._unknown_batch_prefix_length(marker, 'a', pending) == expected


@pytest.mark.parametrize('code,request_not_dispatched,chunk_len,allow_rebase', [
    ('database_timeout', False, 3, True),
    ('database_timeout', True, 3, True),
    ('database_resource_exhausted', False, 1, True),
    ('database_resource_exhausted', False, 2, True),
    ('unknown_operation', False, 2, True),
    ('database_protocol_error', False, 2, True),
    ('storage_payload_too_large', False, 2, True),
    ('turn_projection_stale', False, 2, True),
    ('turn_projection_stale', False, 2, False),
    ('database_integrity', False, 2, True),
    ('database_conflict', False, 2, True),
])
def test_batch_error_classification(code, request_not_dispatched, chunk_len,
                                    allow_rebase):
    exc = StorageError(code, 'message', request_not_dispatched=request_not_dispatched)
    assert (life._classify_batch_error(exc, chunk_len, allow_rebase)
            == life._python_classify_batch_error(exc, chunk_len, allow_rebase))


def _result(applied=True, revision=5, count=1, task_event=...):
    return {'applied': applied,
            'task_event': ({'sequence': 1} if task_event is ...
                           else task_event),
            'projection_revision': revision, 'task_event_count': count}


class _Prepared:
    def __init__(self, rows=1):
        self.rows = rows


@pytest.mark.parametrize('result,rows,revision,expected', [
    ([_result()], [1], 4, 'valid'),
    ([_result(revision=5)], [1], 4, 'valid'),
    ([_result(revision=4)], [1], 4, 'error'),
    ([_result(count=2)], [1], 4, 'error'),
    ([_result(count=True)], [1], 4, 'error'),
    ([_result(applied=False)], [1], 4, 'rejected'),
    ([_result(task_event=None)], [1], 4, 'error'),
    ([], [], 4, 'rejected'),
    ([], [1], 4, 'error'),
    ('x', [1], 4, 'error'),
    ([1], [1], 4, 'error'),
])
def test_batch_result_validation(result, rows, revision, expected):
    assert life._validate_batch_result(result, [_Prepared(row) for row in rows],
                                       revision)[0] == expected


def _task(**over):
    task = {'_attemptId': 'a', 'id': 't', 'content': 'abc', 'thinking': ''}
    task.update(over)
    return task


def _entry(sequence, raw_event=None):
    return life.TaskEventBatchEntry(
        raw_event=raw_event or {'type': 'delta', 'content': 'abc'},
        sequence=sequence,
        task_event={'task_id': 't', 'sequence': sequence,
                    'event': {'type': 'delta'}})


def _state():
    return {'projectionRevision': 4,
            'projection': {'content': 'ab', 'thinking': '', 'toolRounds': []},
            'segmentsStable': True, 'actor': 'assistant',
            'conversationId': 'c', 'turnId': 'u'}


def test_chunk_planning_matches_oracle(monkeypatch):
    monkeypatch.setattr(life, '_now_ms', lambda: 123456789)
    entries = [_entry(1), _entry(2), _entry(3)]
    with monkeypatch.context() as patch:
        patch.setattr(life, '_native', None)
        oracle = life._plan_task_event_batch_chunk(
            _task(), entries, 'a', 7, 'assistant', _state(),
            type('B', (), {'batch_max_events': 2, 'batch_max_bytes': 10**9})(),
            True, False)
    native = life._plan_task_event_batch_chunk(
        _task(), entries, 'a', 7, 'assistant', _state(),
        type('B', (), {'batch_max_events': 2, 'batch_max_bytes': 10**9})(),
        True, False)
    assert len(native[0]) == len(oracle[0]) == 2
    assert native[1:] == oracle[1:]
    for left, right in zip(native[0], oracle[0]):
        assert dict(left.payload) == dict(right.payload)
        assert left.wire == right.wire
        assert left.applied_projection == right.applied_projection


def test_chunk_planning_keeps_the_first_entry_over_budget(monkeypatch):
    monkeypatch.setattr(life, '_now_ms', lambda: 1)
    chunk, _, _ = life._plan_task_event_batch_chunk(
        _task(), [_entry(1), _entry(2)], 'a', 7, 'assistant', _state(),
        type('B', (), {'batch_max_events': 1, 'batch_max_bytes': 1})(),
        False, False)
    assert [prepared.entry.sequence for prepared in chunk] == [1]


def test_unknown_batch_outcome_matches_oracle():
    chunk = []
    for sequence in (1, 2):
        prepared = life._PreparedBatchEntry(
            entry=_entry(sequence),
            payload={}, applied_projection={'content': str(sequence)},
            slim=sequence == 2, progress=False, rows=1, wire=b'')
        chunk.append(prepared)
    native = life._unknown_batch_outcome(
        'a', _state(), chunk, 4, True, False)
    oracle = life._python_unknown_batch_outcome(
        'a', _state(), chunk, 4, True, False)
    assert native == oracle
    assert native['sequences'] == [1, 2]
    assert native['revision'] == 6
    assert native['segmentsStable'] is False
