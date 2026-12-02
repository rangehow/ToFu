"""Single-path Rust row-fold transforms (zero Python fallback)."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]

ROUNDS = [
    {},
    {'status': 'running', '_toolResultPublicationClosed': True, 'x': 1},
    {'status': 'done', '_partialOutput': 'x', '_partialOutputTotalChars': 1,
     '_partialOutputTruncated': False, 'x': 1},
    {'status': 'done', 'x': 1},
    {'status': 'error', '_partialOutput': 'keep'},
    'passthrough',
]


def test_python_row_fold_fallbacks_are_deleted():
    for name in (
        '_python_trimmed_tool_rounds',
        '_python_segments_without_round_mirror',
        '_python_same_rows',
    ):
        assert not hasattr(life, name)


def test_trimmed_tool_rounds_strips_transient_fields_and_preserves_clean_identity():
    rows = copy.deepcopy(ROUNDS)
    before = copy.deepcopy(rows)
    result = life._trimmed_tool_rounds(rows)
    assert rows == before
    assert result[0] is rows[0]
    assert result[1] == {'status': 'running', 'x': 1}
    assert result[2] == {'status': 'done', 'x': 1}
    assert result[3] is rows[3]
    assert result[4] is rows[4]
    assert result[5] == 'passthrough'


@pytest.mark.parametrize('segments,expected', [
    ([], []),
    ([{'id': 'a'}], [{'id': 'a'}]),
    ([{'id': 'a', '_round': 1}], [{'id': 'a'}]),
    ([{'id': 'a', '_round': 1}, 'plain', {'id': 'b'}], [{'id': 'a'}, 'plain', {'id': 'b'}]),
])
def test_segments_without_round_mirror(segments, expected):
    before = copy.deepcopy(segments)
    result = life._segments_without_round_mirror(segments)
    assert result == expected
    assert segments == before
    if result and isinstance(segments[0], dict) and '_round' not in segments[0]:
        assert result[0] is segments[0]


def test_same_rows_returns_the_same_object():
    rows = [{'a': 1}]
    assert life._same_rows(rows) is rows
