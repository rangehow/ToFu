"""Native Turn projection helpers match the Python oracles."""
from __future__ import annotations

import copy
import random

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


@pytest.mark.parametrize('task,previous,expected', [
    ({'content': 'c', 'thinking': 't'}, {}, ('c', 't')),
    ({'content': '', 'thinking': 't'}, {'content': 'p', 'thinking': 'q'}, ('', 't')),
    ({'content': 'c', 'thinking': None}, {'content': 'p', 'thinking': 'q'}, ('c', 'q')),
    ({'_turnVisibleRunTurnIds': ['x'], 'content': 'c', 'thinking': 't'},
     {'content': 'p', 'thinking': 'q'}, ('p', 'q')),
    ({'_turnVisibleRunTurnIds': []}, {'content': 'p'}, ('', '')),
])
def test_delta_text_fields(task, previous, expected):
    assert life._delta_text_fields(task, previous) == expected
    assert life._delta_text_fields(task, previous) == life._python_delta_text_fields(
        task, previous)


@pytest.mark.parametrize('projection', [
    None, {}, {'content': None}, {'content': 7},
    {'content': '\n\n  first line  \nsecond'},
    {'content': 'one\rtwo'}, {'content': 'one\u2028two'},
    {'content': 'x' * 200},
])
def test_later_turn_preview(projection):
    assert life._later_turn_preview(projection) == life._python_later_turn_preview(
        projection)


def test_injection_records_copy_and_disambiguate_block_ids():
    records = [
        {'round': 0},
        {'round': True, 'blockId': '  declared  '},
        {'round': -1, 'blockId': '  '},
        'passthrough',
        {'round': 2, 'blockId': 'declared'},
        {'round': 2},
    ]
    before = copy.deepcopy(records)
    native = life._projection_injection_records(records, 'notes')
    oracle = life._python_projection_injection_records(records, 'notes')
    assert native == oracle
    assert records == before
    assert native[0]['blockId'] == 'injection:notes:round-0'
    assert native[1]['blockId'] == 'declared'
    assert native[3] == 'passthrough'


def test_injection_non_list_returns_the_same_object():
    value = {'a': 1}
    assert life._projection_injection_records(value, 'x') is value
    assert life._python_projection_injection_records(value, 'x') is value


@pytest.mark.parametrize('task,previous', [
    ({}, None),
    ({}, {}),
    ({'blockId': 'old'}, {}),
    ({'_relatedConversations': [{'id': 1}, 'x'], 'model': 'm'}, {'blockId': 'old'}),
    ({'_memoryPrefetch': {'a': 1}, '_preferencesApplied': {'b': 2}}, None),
    ({'_mcpLoginHint': None}, {'blockId': 'old'}),
    ({'_projectPathChange': 'p'}, {'blockId': 'old', 'keep': 1}),
])
def test_projection_provenance(task, previous):
    native = life._projection_provenance(task, previous)
    oracle = life._python_projection_provenance(task, previous)
    assert native == oracle
    if oracle is previous:
        assert native is previous


@pytest.mark.parametrize('event', [
    {}, {'type': 'delta'}, {'type': 'program_output'},
    {'type': 'tool_progress'}, {'type': 'tool_progress', 'status': 'running'},
    {'type': 'tool_progress', 'batchItem': 1},
    {'type': 'tool_progress', 'batchDone': False},
    {'type': 'other', 'batchItem': 1},
])
def test_progress_classification(event):
    assert (life._is_batch_item_progress(event)
            == life._python_is_batch_item_progress(event))
    assert (life.task_event_projection_is_progress(event)
            == life._python_task_event_projection_is_progress(event))


def test_randomized_helpers_match_python():
    rng = random.Random(53)
    for _ in range(500):
        task = {}
        for key in ('content', 'thinking', '_turnVisibleRunTurnIds',
                    '_memoryPrefetch', '_relatedConversations', '_projectPathChange'):
            if rng.randrange(0, 3) == 0:
                task[key] = rng.choice([None, '', 'text', {'a': 1}, [{'id': 1}], 7, True])
        previous = {}
        for key in ('content', 'thinking', 'blockId', 'keep'):
            if rng.randrange(0, 3) == 0:
                previous[key] = rng.choice([None, '', 'p', {'b': 2}, [{'id': 2}], 9])
        assert (life._delta_text_fields(task, previous)
                == life._python_delta_text_fields(task, previous))
        assert (life._projection_provenance(task, previous)
                == life._python_projection_provenance(task, previous))
        content = rng.choice(['', 'one', ' a\n b ', 'x' * 200, 'a\r\nb', None, 3])
        projection = {'content': content}
        assert (life._later_turn_preview(projection)
                == life._python_later_turn_preview(projection))
