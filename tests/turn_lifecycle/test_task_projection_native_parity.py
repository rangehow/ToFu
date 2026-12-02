"""Single-path Rust `_task_projection` base/fold (zero Python fallback)."""
from __future__ import annotations

import copy

import pytest

from lib import turn_lifecycle as life

pytestmark = [pytest.mark.unit]


def test_python_task_projection_fallback_is_deleted():
    assert not hasattr(life, '_python_task_projection')


def _task(**overrides):
    task = {
        'id': 'task', 'status': 'running', '_turnActor': 'assistant',
        '_turnStatus': 'running', 'model': 'm', 'content': 'hello',
        'thinking': 'think', 'toolRounds': [], 'config': {},
    }
    task.update(overrides)
    return task


@pytest.mark.parametrize('task,previous,event,expected_content', [
    (_task(), {}, None, 'hello'),
    (_task(), {'content': 'old', 'thinking': 'old'}, {'type': 'delta', 'content': 'new'}, 'hello'),
    (_task(_turnVisibleRunTurnIds=['turn']), {'content': 'old', 'toolRounds': [
        {'id': 'old', 'status': 'done'}]}, {'type': 'delta'}, 'old'),
    (_task(_mcpImages=[{'id': 'i'}]), {}, None, 'hello'),
    (_task(toolRounds=[{'attemptId': 'a', 'taskId': 'task', 'toolCallId': 'c',
                        'roundNum': 1, 'status': 'running'}]),
     {'toolRounds': [{'attemptId': 'a', 'taskId': 'task', 'toolCallId': 'c',
                      'roundNum': 1, 'status': 'running'}]},
     {'type': 'tool_progress', 'batchTotal': 2, 'batchDone': 1,
      'batchOk': True, 'toolCallId': 'c', 'roundNum': 1}, 'hello'),
])
def test_task_projection_does_not_mutate_inputs(task, previous, event, expected_content):
    before = copy.deepcopy((task, previous, event))
    result = life._task_projection(task, previous, event)
    assert result['content'] == expected_content
    assert (task, previous, event) == before


def test_task_projection_injection_and_file_changes():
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
    result = life._task_projection(copy.deepcopy(task), previous, None)
    assert result['fileChanges']['state'] == 'error'
    assert result['_userSteerInjects'][0]['author'] == 'owner'
    assert result['provenance']['memoryPrefetch'] == {'k': 1}


def test_background_injection_and_api_round_sanitize():
    task = _task(
        apiRounds=[{'id': 1, '_wire_debug': 'secret', 'model': 'm'}],
        _bgCommandInjects=[],
    )
    event = {'type': 'background_command_inject', 'attemptId': 'a',
             'roundNum': 1, 'previews': [{'id': 'p'}]}
    result = life._task_projection(copy.deepcopy(task), {}, event)
    assert result['_bgCommandInjects'][0]['blockId'].startswith(
        'injection:background-command:')
    assert result['apiRounds'] == life.sanitize_api_rounds_for_persist(task['apiRounds'])


def test_background_injection_keeps_prior_committed_delivery():
    previous = {'_bgCommandInjects': [
        {'blockId': 'injection:background-command:kept', 'round': 0}]}
    task = _task(_bgCommandInjects=[])
    event = {'type': 'background_command_inject', 'attemptId': 'a',
             'roundNum': 1, 'previews': [{'id': 'p'}]}
    result = life._task_projection(copy.deepcopy(task), previous, event)
    ids = [item['blockId'] for item in result['_bgCommandInjects']]
    assert 'injection:background-command:kept' in ids
    assert len(ids) == 2
