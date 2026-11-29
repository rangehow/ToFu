"""Native Turn projection state helpers match the Python oracle."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


def _state(**over):
    state = {
        'attemptId': 'a', 'userId': 7, 'conversationId': 'c',
        'turnId': 't', 'actor': 'assistant', 'projectionRevision': 3,
        'projection': {'content': 'x', '_userSteerInjects': [{'id': 1}]},
        'segmentsStable': True,
    }
    state.update(over)
    return state


def _compare_state(task):
    assert (life._task_projection_state(task, 'a', 7)
            == life._python_task_projection_state(task, 'a', 7))
    assert (life.executor_written_steers(task)
            == life._python_executor_written_steers(task))


@pytest.mark.parametrize('state', [
    None, {}, _state(), _state(attemptId='other'), _state(userId=8),
    _state(projectionRevision=-1), _state(projectionRevision=True),
    _state(projection=[]), _state(segmentsStable=1),
    _state(segmentsStable=None), _state(turnId='other'),
    _state(projection={'content': 'x', '_userSteerInjects': 'x'}),
])
def test_projection_state_validation(state):
    task = {'_turnId': 't'}
    if state is not None:
        task['_turnProjectionState'] = state
    _compare_state(task)


def test_state_is_returned_by_identity():
    state = _state()
    task = {'_turnId': 't', '_turnProjectionState': state,
            '_attemptId': 'a'}
    assert life._task_projection_state(task, 'a', 7) is state
    assert life.executor_written_steers(task) == (3, [{'id': 1}])


def test_remember_state_matches_oracle():
    native_task, oracle_task = {}, {}
    turn = {'conversationId': 'c', 'turnId': 't', 'actor': 'user'}
    projection = {'content': 'x'}
    life._remember_task_projection_state(
        native_task, attempt_id='a', user_id=7, turn=turn,
        projection=projection, projection_revision=4)
    life._python_remember_task_projection_state(
        oracle_task, attempt_id='a', user_id=7, turn=turn,
        projection=projection, projection_revision=4)
    assert native_task == oracle_task
    assert native_task['_turnProjectionState'] is not None
    assert native_task['_turnProjectionState']['projection'] is projection


def test_remember_defaults_from_task_match_oracle():
    native_task = {'convId': 'c', '_turnId': 't', '_turnActor': 'assistant'}
    oracle_task = copy.deepcopy(native_task)
    life._remember_task_projection_state(
        native_task, attempt_id='a', user_id=7, turn={},
        projection={}, projection_revision=0, segments_stable=False)
    life._python_remember_task_projection_state(
        oracle_task, attempt_id='a', user_id=7, turn={},
        projection={}, projection_revision=0, segments_stable=False)
    assert native_task == oracle_task
