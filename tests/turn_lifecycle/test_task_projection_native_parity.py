"""Native `_task_projection` base/fold matches the Python projection oracle."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(life._native is None,
                       reason='native turn-lifecycle extension absent'),
]


def _task(**overrides):
    task = {
        'id': 'task', 'status': 'running', '_turnActor': 'assistant',
        '_turnStatus': 'running', 'model': 'm', 'content': 'hello',
        'thinking': 'think', 'toolRounds': [], 'config': {},
    }
    task.update(overrides)
    return task


@pytest.mark.parametrize('task,previous,event', [
    (_task(), {}, None),
    (_task(), {'content': 'old', 'thinking': 'old'}, {'type': 'delta', 'content': 'new'}),
    (_task(_turnVisibleRunTurnIds=['turn']), {'content': 'old', 'toolRounds': [
        {'id': 'old', 'status': 'done'}]}, {'type': 'delta'}),
    (_task(_mcpImages=[{'id': 'i'}]), {}, None),
    (_task(toolRounds=[{'attemptId': 'a', 'taskId': 'task', 'toolCallId': 'c',
                        'roundNum': 1, 'status': 'running'}]),
     {'toolRounds': [{'attemptId': 'a', 'taskId': 'task', 'toolCallId': 'c',
                      'roundNum': 1, 'status': 'running'}]},
     {'type': 'tool_progress', 'batchTotal': 2, 'batchDone': 1,
      'batchOk': True, 'toolCallId': 'c', 'roundNum': 1}),
])
def test_task_projection_matches_python(task, previous, event):
    task_native, task_oracle = copy.deepcopy(task), copy.deepcopy(task)
    before = copy.deepcopy((task_native, task_oracle, previous, event))
    native = life._task_projection(task_native, previous, event)
    oracle = life._python_task_projection(task_oracle, previous, event)
    assert native == oracle
    assert task_native == task_oracle
    assert (task_native, task_oracle, previous, event) == before


def test_task_projection_injection_and_file_changes_match():
    task = _task(
        modifiedFileList=[{'path': 'a', 'source': 'local'}],
        modifiedFiles=1,
        _userSteerInjects=[{'blockId': 's', 'text': 'x'}],
        _memoryPrefetch={'k': 1},
        _turnReviewSource={'turn': 't'},
    )
    previous = {'fileChanges': {'taskId': 'task', 'files': [{'path': 'a', 'source': 'local'}],
                                'state': 'error'},
                '_userSteerInjects': [{'blockId': 's', 'author': 'owner'}]}
    native = life._task_projection(copy.deepcopy(task), previous, None)
    oracle = life._python_task_projection(copy.deepcopy(task), previous, None)
    assert native == oracle
    assert native['fileChanges']['state'] == 'error'
    assert native['_userSteerInjects'][0]['author'] == 'owner'
    assert native['provenance']['memoryPrefetch'] == {'k': 1}


def test_background_injection_and_api_round_sanitize_match():
    task = _task(
        apiRounds=[{'id': 1, '_wire_debug': 'secret', 'model': 'm'}],
        _bgCommandInjects=[],
    )
    event = {'type': 'background_command_inject', 'attemptId': 'a',
             'roundNum': 1, 'previews': [{'id': 'p'}]}
    native = life._task_projection(copy.deepcopy(task), {}, event)
    oracle = life._python_task_projection(copy.deepcopy(task), {}, event)
    assert native == oracle
    assert native['_bgCommandInjects'][0]['blockId'].startswith(
        'injection:background-command:')
    assert native['apiRounds'] == oracle['apiRounds']


def test_background_injection_keeps_prior_committed_delivery():
    previous = {'_bgCommandInjects': [
        {'blockId': 'injection:background-command:kept', 'round': 0}]}
    task = _task(_bgCommandInjects=[])
    event = {'type': 'background_command_inject', 'attemptId': 'a',
             'roundNum': 1, 'previews': [{'id': 'p'}]}
    native = life._task_projection(copy.deepcopy(task), previous, event)
    oracle = life._python_task_projection(copy.deepcopy(task), previous, event)
    assert native == oracle
    ids = [item['blockId'] for item in native['_bgCommandInjects']]
    assert 'injection:background-command:kept' in ids
    assert len(ids) == 2
