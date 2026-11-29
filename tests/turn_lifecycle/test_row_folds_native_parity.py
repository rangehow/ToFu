"""Native row-fold transforms match the Python projection oracles."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]

ROUNDS = [
    {},
    {'status': 'running', '_toolResultPublicationClosed': True, 'x': 1},
    {'status': 'done', '_partialOutput': 'x', '_partialOutputTotalChars': 1,
     '_partialOutputTruncated': False, 'x': 1},
    {'status': 'done', 'x': 1},
    {'status': 'error', '_partialOutput': 'keep'},
    'passthrough',
]


@pytest.mark.parametrize('row', ROUNDS)
def test_trim_tool_round_copy(row):
    before = copy.deepcopy(row)
    native = life._native.trim_tool_round_copy(row)
    assert native == life._python_trimmed_tool_rounds([row])[0]
    if not isinstance(row, dict) or (
            '_toolResultPublicationClosed' not in row
            and not (row.get('status') == 'done'
                     and any(field in row for field in (
                         '_partialOutput', '_partialOutputTotalChars',
                         '_partialOutputTruncated')))):
        assert native is row
    assert row == before


def test_trimmed_tool_rounds_matches_python():
    rows = copy.deepcopy(ROUNDS)
    before = copy.deepcopy(rows)
    assert life._trimmed_tool_rounds(rows) == life._python_trimmed_tool_rounds(rows)
    assert rows == before


@pytest.mark.parametrize('segments', [
    [], [{'id': 'a'}], [{'id': 'a', '_round': 1}],
    [{'id': 'a', '_round': 1}, 'plain', {'id': 'b'}],
])
def test_segments_without_round_mirror(segments):
    before = copy.deepcopy(segments)
    native = life._segments_without_round_mirror(segments)
    assert native == life._python_segments_without_round_mirror(segments)
    assert segments == before
    if native and '_round' not in segments[0]:
        assert native[0] is segments[0]


def test_same_rows_returns_the_same_object():
    rows = [{'a': 1}]
    assert life._same_rows(rows) is rows
    assert life._python_same_rows(rows) is rows
