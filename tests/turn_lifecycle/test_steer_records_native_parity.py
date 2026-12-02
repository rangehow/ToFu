"""Single-path Rust steer-record folding (zero Python fallback)."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_steer_fallbacks_are_deleted():
    for name in (
        '_python_merge_user_steer_records',
        '_python_projection_with_committed_steer_authors',
    ):
        assert not hasattr(life, name)


def test_merge_non_list_returns_the_same_object():
    for value in (None, {}, 'x'):
        assert life._merge_user_steer_records([], value) is value


@pytest.mark.parametrize('previous,local,expected', [
    (None, [], []),
    (None, [{'blockId': 'a', 'text': 'x'}], [{'blockId': 'a', 'text': 'x'}]),
    ([], [{'blockId': 'a', 'text': 'x', 'author': 'forged'}], [{'blockId': 'a', 'text': 'x'}]),
    ([{'blockId': 'a', 'deliveryState': 'delivered', 'text': 'old'}],
     [{'blockId': 'a', 'deliveryState': 'pending', 'text': 'new'}],
     [{'blockId': 'a', 'deliveryState': 'delivered', 'text': 'old'}]),
    ([{'blockId': 'a', 'deliveryState': 'queued'}],
     [{'blockId': 'a', 'deliveryState': 'delivered'}],
     [{'blockId': 'a', 'deliveryState': 'queued'}]),
    ([{'blockId': 'a', 'deliveryState': 'delivered'}],
     [{'blockId': 'a', 'deliveryState': 'queued'}],
     [{'blockId': 'a', 'deliveryState': 'delivered'}]),
    ([{'blockId': 'a', 'deliveryState': 'pending', 'x': 1}],
     [{'blockId': 'a', 'deliveryState': 'delivered', 'y': 2}],
     [{'blockId': 'a', 'deliveryState': 'delivered', 'x': 1, 'y': 2}]),
    ([{'blockId': 'a', 'deliveryState': 'delivered'}],
     [{'blockId': 'a', 'deliveryState': 'error'}],
     [{'blockId': 'a', 'deliveryState': 'error'}]),
    ([{'blockId': ''}, {'no': 'id'}, 'passthrough'],
     [{'blockId': ''}, {'no': 'id'}, 'local', {'blockId': 'a'},
      {'blockId': 'a', 'y': 2}],
     [{'blockId': ''}, {'no': 'id'}, 'passthrough',
      {'blockId': ''}, {'no': 'id'}, 'local', {'blockId': 'a', 'y': 2}]),
])
def test_merge_user_steer_records(previous, local, expected):
    before = copy.deepcopy((previous, local))
    result = life._merge_user_steer_records(previous, local)
    assert result == expected
    assert (previous, local) == before


@pytest.mark.parametrize('projection,authority,same_obj,expected', [
    (None, None, True, None),
    ({}, None, True, {}),
    ({'_userSteerInjects': 'not-a-list'}, None, True, {'_userSteerInjects': 'not-a-list'}),
    ({'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     {'_userSteerInjects': []}, False, {'_userSteerInjects': [{'blockId': 'a'}]}),
    ({'_userSteerInjects': [{'blockId': 'a', 'author': 'forged'}]},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     False, {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]}),
    ({'_userSteerInjects': [{'blockId': 'a', 'text': 'x'}]},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     False, {'_userSteerInjects': [{'blockId': 'a', 'text': 'x', 'author': 'owner'}]}),
    ({'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     True, {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]}),
    ({'_userSteerInjects': [{'blockId': 'a'}, 'plain']},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'},
                            {'blockId': 'b', 'author': 'other'}]},
     False, {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}, 'plain']}),
])
def test_committed_steer_authors(projection, authority, same_obj, expected):
    before = copy.deepcopy((projection, authority))
    result = life.projection_with_committed_steer_authors(projection, authority)
    assert result == expected
    if same_obj:
        assert result is projection
    assert (projection, authority) == before
