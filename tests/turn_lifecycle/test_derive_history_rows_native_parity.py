"""Native _derive_history_rows matches the Python projection oracle."""
from __future__ import annotations

import copy
import random

import pytest

from lib import turn_lifecycle as life
from lib.conversation_sync.settled_rows import settle

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


def _memo_fields(memo):
    return (tuple(memo.inputs), tuple(memo.outputs), tuple(memo.live),
            frozenset(memo.shared), memo.charge, memo.weight, memo.distinct)


def _assert_plans(task, values, plans):
    for field, memo in task['_projectionCaptureRows'].items():
        rows = values[field]
        assert id(rows) in plans
        assert _memo_fields(plans[id(rows)]) == _memo_fields(memo)


def _cases():
    return [
        {},
        {'apiRounds': [{'id': 1}, {'id': 2}]},
        {'toolRounds': [{'status': 'done', '_partialOutput': 'x'}],
         'segments': [{'id': 's', '_round': 1}]},
        {'_timingStatusHistory': [{'id': 't'}],
         '_checkpointToolRounds': [settle({'id': 'c'})],
         '_injected_notes': [{'id': 'n'}]},
        {'apiRounds': [settle({'id': i}) for i in range(3)],
         'toolRounds': [settle({'id': i, 'status': 'done'}) for i in range(3)],
         'segments': [settle({'id': i}) for i in range(3)],
         '_timingStatusHistory': [settle({'id': i}) for i in range(2)]},
    ]


@pytest.mark.parametrize('case', _cases())
def test_derive_history_rows_matches_python(case):
    native_task, oracle_task = {}, {}
    native_values = copy.deepcopy(case)
    oracle_values = copy.deepcopy(case)
    native_plans = life._derive_history_rows(native_task, native_values)
    oracle_plans = life._python_derive_history_rows(oracle_task, oracle_values)
    assert native_values == oracle_values
    _assert_plans(native_task, native_values, native_plans)
    _assert_plans(oracle_task, oracle_values, oracle_plans)
    native_memos = native_task['_projectionCaptureRows']
    oracle_memos = oracle_task['_projectionCaptureRows']
    assert set(native_memos) == set(oracle_memos)
    for field in native_memos:
        assert _memo_fields(native_memos[field]) == _memo_fields(oracle_memos[field])


def test_incremental_derive_history_rows_matches_python():
    rows = [settle({'id': i, 'status': 'done'}) for i in range(4)]
    rows.append({'id': 4, 'status': 'running'})
    native_task, oracle_task = {}, {}
    native_values = {'toolRounds': list(rows)}
    oracle_values = {'toolRounds': list(rows)}
    life._derive_history_rows(native_task, native_values)
    life._python_derive_history_rows(oracle_task, oracle_values)
    rows[4]['status'] = 'done'
    rows.append({'id': 5, 'status': 'running'})
    native_plans = life._derive_history_rows(native_task, native_values)
    oracle_plans = life._python_derive_history_rows(oracle_task, oracle_values)
    assert native_values == oracle_values
    _assert_plans(native_task, native_values, native_plans)
    _assert_plans(oracle_task, oracle_values, oracle_plans)


def test_random_row_lists_match_python():
    rng = random.Random(91)
    for _ in range(40):
        rows = []
        for index in range(rng.randrange(0, 12)):
            if rng.random() < 0.6:
                rows.append(settle({'id': index, 'status': 'done'}))
            else:
                rows.append({'id': index, 'status': 'running'})
        native_task, oracle_task = {}, {}
        native_values = {'toolRounds': copy.deepcopy(rows)}
        oracle_values = {'toolRounds': copy.deepcopy(rows)}
        native_plans = life._derive_history_rows(native_task, native_values)
        oracle_plans = life._python_derive_history_rows(oracle_task, oracle_values)
        assert native_values == oracle_values
        _assert_plans(native_task, native_values, native_plans)
        _assert_plans(oracle_task, oracle_values, oracle_plans)
