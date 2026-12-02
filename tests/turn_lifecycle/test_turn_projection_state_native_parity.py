"""Single-path Rust Turn projection state helpers (zero Python fallback)."""
from __future__ import annotations

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_state_fallbacks_are_deleted():
    for name in (
        '_python_task_projection_state',
        '_python_executor_written_steers',
        '_python_remember_task_projection_state',
    ):
        assert not hasattr(life, name)


def _state(**over):
    state = {
        'attemptId': 'a', 'userId': 7, 'conversationId': 'c',
        'turnId': 't', 'actor': 'assistant', 'projectionRevision': 3,
        'projection': {'content': 'x', '_userSteerInjects': [{'id': 1}]},
        'segmentsStable': True,
    }
    state.update(over)
    return state


@pytest.mark.parametrize('state,valid', [
    (None, False),
    ({}, False),
    (_state(), True),
    (_state(attemptId='other'), False),
    (_state(userId=8), False),
    (_state(projectionRevision=-1), False),
    (_state(projectionRevision=True), False),
    (_state(projection=[]), False),
    (_state(segmentsStable=1), False),
    (_state(segmentsStable=None), False),
    (_state(turnId='other'), False),
    (_state(projection={'content': 'x', '_userSteerInjects': 'x'}), True),
])
def test_projection_state_validation(state, valid):
    task = {'_turnId': 't'}
    if state is not None:
        task['_turnProjectionState'] = state
    result = life._task_projection_state(task, 'a', 7)
    if valid:
        assert result is state
    else:
        assert result is None


def test_state_is_returned_by_identity():
    state = _state()
    task = {'_turnId': 't', '_turnProjectionState': state, '_attemptId': 'a'}
    assert life._task_projection_state(task, 'a', 7) is state
    assert life.executor_written_steers(task) == (3, [{'id': 1}])


def test_executor_written_steers_validation():
    assert life.executor_written_steers({}) is None
    assert life.executor_written_steers({'_attemptId': 'a', '_turnProjectionState': _state(attemptId='b')}) is None
    assert life.executor_written_steers({'_attemptId': 'a', '_turnProjectionState': _state(projectionRevision=True)}) is None
    assert life.executor_written_steers({'_attemptId': 'a', '_turnProjectionState': _state(projection={'_userSteerInjects': 'x'})}) == (3, [])


def test_remember_state_preserves_projection_identity():
    task = {}
    turn = {'conversationId': 'c', 'turnId': 't', 'actor': 'user'}
    projection = {'content': 'x'}
    life._remember_task_projection_state(
        task, attempt_id='a', user_id=7, turn=turn,
        projection=projection, projection_revision=4)
    assert task['_turnProjectionState'] == {
        'attemptId': 'a', 'userId': 7, 'conversationId': 'c',
        'turnId': 't', 'actor': 'user', 'projectionRevision': 4,
        'projection': projection, 'segmentsStable': True,
    }
    assert task['_turnProjectionState']['projection'] is projection


def test_remember_defaults_from_task():
    task = {'convId': 'c', '_turnId': 't', '_turnActor': 'assistant'}
    life._remember_task_projection_state(
        task, attempt_id='a', user_id=7, turn={},
        projection={}, projection_revision=0, segments_stable=False)
    assert task['_turnProjectionState'] == {
        'attemptId': 'a', 'userId': 7, 'conversationId': 'c',
        'turnId': 't', 'actor': 'assistant', 'projectionRevision': 0,
        'projection': {}, 'segmentsStable': False,
    }
