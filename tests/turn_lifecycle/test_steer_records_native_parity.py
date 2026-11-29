"""Native steer-record folding matches the Python oracles."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


def test_merge_non_list_returns_the_same_object():
    for value in (None, {}, 'x'):
        assert life._merge_user_steer_records([], value) is value
        assert life._python_merge_user_steer_records([], value) is value


@pytest.mark.parametrize('previous,local', [
    (None, []),
    (None, [{'blockId': 'a', 'text': 'x'}]),
    ([], [{'blockId': 'a', 'text': 'x', 'author': 'forged'}]),
    ([{'blockId': 'a', 'deliveryState': 'delivered', 'text': 'old'}],
     [{'blockId': 'a', 'deliveryState': 'pending', 'text': 'new'}]),
    ([{'blockId': 'a', 'deliveryState': 'queued'}],
     [{'blockId': 'a', 'deliveryState': 'delivered'}]),
    ([{'blockId': 'a', 'deliveryState': 'delivered'}],
     [{'blockId': 'a', 'deliveryState': 'queued'}]),
    ([{'blockId': 'a', 'deliveryState': 'pending', 'x': 1}],
     [{'blockId': 'a', 'deliveryState': 'delivered', 'y': 2}]),
    ([{'blockId': 'a', 'deliveryState': 'delivered'}],
     [{'blockId': 'a', 'deliveryState': 'error'}]),
    ([{'blockId': ''}, {'no': 'id'}, 'passthrough'],
     [{'blockId': ''}, {'no': 'id'}, 'local', {'blockId': 'a'},
      {'blockId': 'a', 'y': 2}]),
])
def test_merge_user_steer_records_matches_python(previous, local):
    before = copy.deepcopy((previous, local))
    native = life._merge_user_steer_records(previous, local)
    oracle = life._python_merge_user_steer_records(previous, local)
    assert native == oracle
    assert (previous, local) == before


@pytest.mark.parametrize('projection,authority', [
    (None, None),
    ({}, None),
    ({'_userSteerInjects': 'not-a-list'}, None),
    ({'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     {'_userSteerInjects': []}),
    ({'_userSteerInjects': [{'blockId': 'a', 'author': 'forged'}]},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]}),
    ({'_userSteerInjects': [{'blockId': 'a', 'text': 'x'}]},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]}),
    ({'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'}]}),
    ({'_userSteerInjects': [{'blockId': 'a'}, 'plain']},
     {'_userSteerInjects': [{'blockId': 'a', 'author': 'owner'},
                            {'blockId': 'b', 'author': 'other'}]}),
])
def test_committed_steer_authors_matches_python(projection, authority):
    before = copy.deepcopy((projection, authority))
    native = life.projection_with_committed_steer_authors(projection, authority)
    oracle = life._python_projection_with_committed_steer_authors(projection, authority)
    assert native == oracle
    if oracle is projection:
        assert native is projection
    assert (projection, authority) == before
