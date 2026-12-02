"""Single-path Rust _derive_history_rows verification."""
from __future__ import annotations

import copy
import random

import pytest

from lib import turn_lifecycle as life
from lib.conversation_sync.settled_rows import settle

pytestmark = [pytest.mark.unit]


def test_python_derive_fallback_is_deleted():
    assert not hasattr(life, '_python_derive_history_rows')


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
def test_derive_history_rows_populates_plans(case):
    task = {}
    values = copy.deepcopy(case)
    plans = life._derive_history_rows(task, values)
    _assert_plans(task, values, plans)
    if 'toolRounds' in values and values['toolRounds']:
        for row in values['toolRounds']:
            assert '_partialOutput' not in row
    if 'segments' in values and values['segments']:
        for seg in values['segments']:
            assert '_round' not in seg


def test_incremental_derive_history_rows():
    rows = [settle({'id': i, 'status': 'done'}) for i in range(4)]
    rows.append({'id': 4, 'status': 'running'})
    task = {}
    values = {'toolRounds': list(rows)}
    life._derive_history_rows(task, values)
    rows[4]['status'] = 'done'
    rows.append({'id': 5, 'status': 'running'})
    values = {'toolRounds': list(rows)}
    plans = life._derive_history_rows(task, values)
    _assert_plans(task, values, plans)
    assert len(values['toolRounds']) == 6


def test_random_row_lists_produce_consistent_plans():
    rng = random.Random(91)
    for _ in range(25):
        rows = []
        for index in range(rng.randrange(0, 12)):
            if rng.random() < 0.6:
                rows.append(settle({'id': index, 'status': 'done'}))
            else:
                rows.append({'id': index, 'status': 'running'})
        task = {}
        values = {'toolRounds': copy.deepcopy(rows)}
        plans = life._derive_history_rows(task, values)
        _assert_plans(task, values, plans)
