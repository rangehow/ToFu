"""Single-path Rust Turn projection helpers (zero Python fallback)."""
from __future__ import annotations

import copy
import random

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_fallback_helpers_are_deleted():
    for name in (
        '_python_delta_text_fields',
        '_python_later_turn_preview',
        '_python_projection_injection_records',
        '_python_projection_provenance',
        '_python_is_batch_item_progress',
        '_python_task_event_projection_is_progress',
    ):
        assert not hasattr(life, name)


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


@pytest.mark.parametrize('projection,expected', [
    (None, ''),
    ({}, ''),
    ({'content': None}, ''),
    ({'content': 7}, ''),
    ({'content': '\n\n  first line  \nsecond'}, 'first line'),
    ({'content': 'one\rtwo'}, 'one'),
    ({'content': 'one\u2028two'}, 'one'),
    ({'content': 'x' * 200}, 'x' * 160),
])
def test_later_turn_preview(projection, expected):
    assert life._later_turn_preview(projection) == expected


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
    result = life._projection_injection_records(records, 'notes')
    assert records == before
    assert result[0]['blockId'] == 'injection:notes:round-0'
    assert result[1]['blockId'] == 'declared'
    assert result[2]['blockId'] == 'injection:notes:round-unknown'
    assert result[3] == 'passthrough'
    assert result[4]['blockId'] == 'declared~2'
    assert result[5]['blockId'] == 'injection:notes:round-2'


def test_injection_non_list_returns_the_same_object():
    value = {'a': 1}
    assert life._projection_injection_records(value, 'x') is value


@pytest.mark.parametrize('task,previous,same_obj,expected', [
    ({}, None, True, None),
    ({}, {}, True, {}),
    ({'blockId': 'old'}, {}, True, {}),
    ({'_relatedConversations': [{'id': 1}, 'x'], 'model': 'm'}, {'blockId': 'old'},
     False, {'blockId': 'provenance', 'relatedConversations': [{'id': 1}, 'x']}),
    ({'_memoryPrefetch': {'a': 1}, '_preferencesApplied': {'b': 2}}, None,
     False, {'blockId': 'provenance', 'memoryPrefetch': {'a': 1}, 'preferencesApplied': {'b': 2}}),
    ({'_mcpLoginHint': None}, {'blockId': 'old'}, True, {'blockId': 'old'}),
    ({'_projectPathChange': 'p'}, {'blockId': 'old', 'keep': 1},
     False, {'blockId': 'provenance', 'keep': 1, 'projectPathChange': 'p'}),
])
def test_projection_provenance(task, previous, same_obj, expected):
    result = life._projection_provenance(task, previous)
    assert result == expected
    if same_obj:
        assert result is previous


@pytest.mark.parametrize('event,is_batch,is_progress', [
    ({}, False, False),
    ({'type': 'delta'}, False, True),
    ({'type': 'program_output'}, False, True),
    ({'type': 'tool_progress'}, False, True),
    ({'type': 'tool_progress', 'status': 'running'}, False, False),
    ({'type': 'tool_progress', 'batchItem': 1}, True, False),
    ({'type': 'tool_progress', 'batchDone': False}, True, False),
    ({'type': 'other', 'batchItem': 1}, False, False),
])
def test_progress_classification(event, is_batch, is_progress):
    assert life._is_batch_item_progress(event) is is_batch
    assert life.task_event_projection_is_progress(event) is is_progress


def test_randomized_helpers_are_deterministic():
    rng = random.Random(53)
    for _ in range(100):
        task = {}
        for key in ('content', 'thinking', '_turnVisibleRunTurnIds',
                    '_memoryPrefetch', '_relatedConversations', '_projectPathChange'):
            if rng.randrange(0, 3) == 0:
                task[key] = rng.choice([None, '', 'text', {'a': 1}, [{'id': 1}], 7, True])
        previous = {}
        for key in ('content', 'thinking', 'blockId', 'keep'):
            if rng.randrange(0, 3) == 0:
                previous[key] = rng.choice([None, '', 'p', {'b': 2}, [{'id': 2}], 9])
        c, t = life._delta_text_fields(task, previous)
        assert (c, t) == life._delta_text_fields(task, previous)
        prov = life._projection_provenance(task, previous)
        assert prov == life._projection_provenance(task, previous)
        content = rng.choice(['', 'one', ' a\n b ', 'x' * 200, 'a\r\nb', None, 3])
        preview = life._later_turn_preview({'content': content})
        assert len(preview) <= 160
