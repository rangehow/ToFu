"""Single-path Rust batch-progress folding (zero Python fallback)."""
from __future__ import annotations

import copy
import json
import random

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_batch_progress_fallbacks_are_deleted():
    for name in (
        '_python_batch_round_key',
        '_python_batch_progress_target',
        '_python_merge_batch_progress',
    ):
        assert not hasattr(life, name)


@pytest.mark.parametrize('row,expected', [
    ({}, None),
    ({'call': 'x'}, None),
    ({'toolCallId': 'c'}, ('', '', 'c', None)),
    ({'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c', 'roundNum': 2},
     ('a', 't', 'c', 2)),
    ({'_attemptId': 'a', '_taskId': 't', 'toolCallId': '', 'roundNum': 0},
     ('a', 't', '', 0)),
    ({'attemptId': None, 'taskId': 7, 'toolCallId': '', 'roundNum': True}, None),
    ('not-a-row', None),
])
def test_batch_round_key(row, expected):
    assert life._batch_round_key(row) == expected


@pytest.mark.parametrize('rows,task,event,expected', [
    ([], {}, {}, None),
    ([{'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c'}],
     {'_attemptId': 'a', 'id': 't'}, {'toolCallId': 'c'}, 0),
    ([{'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c'}],
     {'_attemptId': 'a', 'id': 't'}, {'toolCallId': 'other'}, None),
    ([{'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c'},
      {'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c'}],
     {'_attemptId': 'a', 'id': 't'}, {'toolCallId': 'c'}, None),
    ([{'attemptId': 'a', 'taskId': 't', 'roundNum': 2}],
     {'_attemptId': 'a', 'id': 't'}, {'roundNum': 2}, 0),
    ([{'attemptId': 'a', 'taskId': 't', 'roundNum': 2}],
     {'_attemptId': 'a', 'id': 't'}, {'attemptId': 'b', 'roundNum': 2}, None),
    ([{'attemptId': 'a', 'taskId': 't', 'roundNum': 2}],
     {'_attemptId': 'a', 'id': 't'}, {'taskId': 'other', 'roundNum': 2}, None),
])
def test_batch_progress_target(rows, task, event, expected):
    assert life._batch_progress_target(rows, task, event) == expected


def _row(**over):
    row = {'attemptId': 'a', 'taskId': 't', 'toolCallId': 'c', 'roundNum': 1,
           'status': 'running', 'toolName': 'run_command'}
    row.update(over)
    return row


def test_merge_batch_progress_cases():
    # Normal increment
    r1 = life._merge_batch_progress(
        [_row()], [_row(_batchTotal=3, _batchDone=1)],
        {'_attemptId': 'a', 'id': 't'},
        {'type': 'tool_progress', 'batchTotal': 3, 'batchDone': 2, 'batchOk': True, 'toolCallId': 'c'})
    assert r1[0]['_batchTotal'] == 3 and r1[0]['_batchDone'] == 2

    # Terminal status preserved against stale running row
    r2 = life._merge_batch_progress(
        [_row(status='running')], [_row(status='done', _batchTotal=3, _batchDone=2)],
        {'_attemptId': 'a', 'id': 't'},
        {'type': 'tool_progress', 'batchTotal': 3, 'batchDone': 3, 'batchOk': False, 'toolCallId': 'c'})
    assert r2[0]['status'] == 'done' and r2[0]['_batchDone'] == 2

    # Unanswerable status also terminal
    r3 = life._merge_batch_progress(
        [_row(status='running')], [_row(status='unanswerable', _batchTotal=3, _batchDone=2)],
        {'_attemptId': 'a', 'id': 't'},
        {'type': 'tool_progress', 'batchTotal': 3, 'batchDone': 3, 'batchOk': False, 'toolCallId': 'c'})
    assert r3[0]['status'] == 'unanswerable' and r3[0]['_batchDone'] == 2

    # Failed ordinals dedup and sort
    r4 = life._merge_batch_progress(
        [_row()], [_row(_batchTotal=3, _batchDone=1, _batchFailedOrdinals='[1]', _batchFailed=1)],
        {'_attemptId': 'a', 'id': 't'},
        {'type': 'tool_progress', 'batchTotal': 3, 'batchDone': 2, 'batchOk': False, 'toolCallId': 'c'})
    assert r4[0]['_batchFailed'] == 2
    assert json.loads(r4[0]['_batchFailedOrdinals']) == [1, 2]

    # Aborted task does not fold new item
    r5 = life._merge_batch_progress(
        [_row()], [_row(_batchTotal=3, _batchDone=1)],
        {'_attemptId': 'a', 'id': 't', 'aborted': True},
        {'type': 'tool_progress', 'batchTotal': 3, 'batchDone': 2, 'batchOk': True, 'toolCallId': 'c'})
    assert r5[0]['_batchDone'] == 1

    # Terminal event drops _batchFailedOrdinals
    r6 = life._merge_batch_progress(
        [_row(status='done')], [_row(status='done', _batchTotal=3, _batchDone=1, _batchFailedOrdinals='[1]')],
        {'_attemptId': 'a', 'id': 't'},
        {'type': 'done'})
    assert '_batchFailedOrdinals' not in r6[0]


def test_randomized_batch_folding_does_not_mutate_inputs():
    rng = random.Random(71)
    for _ in range(60):
        rows, previous = [], []
        for index in range(rng.randrange(0, 3)):
            row = _row(
                roundNum=index,
                status=rng.choice(['running', 'done', 'error', 'failed']),
                toolCallId=rng.choice(['c', 'd', '']),
            )
            if rng.randrange(0, 2):
                row['_batchTotal'] = rng.choice([2, 3, 4])
                row['_batchDone'] = rng.randrange(0, 4)
                if rng.randrange(0, 2):
                    row['_batchFailed'] = rng.randrange(0, 3)
                    row['_batchFailedOrdinals'] = json.dumps(
                        sorted(rng.sample(range(1, 4), rng.randrange(0, 3))))
            rows.append(row)
            previous.append(copy.deepcopy(row))
        task = {'_attemptId': 'a', 'id': 't', 'aborted': rng.randrange(0, 5) == 0}
        event = {
            'type': rng.choice(['tool_progress', 'delta', 'done', 'error']),
            'batchTotal': rng.choice([0, 2, 3, 4]),
            'batchDone': rng.choice([0, 1, 2, 3, 5]),
            'batchOk': rng.choice([True, False, None]),
            'toolCallId': rng.choice(['c', 'd', '']),
            'roundNum': rng.choice([0, 1, 2]),
        }
        before = copy.deepcopy((rows, previous, task, event))
        out = life._merge_batch_progress(rows, previous, task, event)
        assert len(out) == len(rows)
        assert (rows, previous, task, event) == before
