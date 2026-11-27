"""Destructive board replacements require the model's actual whole-board view."""
from copy import deepcopy

import pytest

from tests.project_mod import test_coordinator_progress as progress_fixtures

board = progress_fixtures.board
coordinator_task = progress_fixtures.coordinator_task
coordinator_tool = progress_fixtures.coordinator_tool
pytestmark = pytest.mark.unit


def _concurrent_task(board):
    board.factory().publish(board.scope, {'changes': [
        {'title': 'Another task', 'status': 'in_progress'}]})


def test_unread_existing_board_cannot_be_replaced(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    result = coordinator_task.run(coordinator_task.task, {'summary': 'Replace', 'tasks': []})

    assert 'error' in result and 'read' in result['error'].lower()
    assert board.factory().read()['board']['tasks'] == board.request['tasks']


def test_title_filtered_read_does_not_authorize_full_replacement(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {'title': board.request['tasks'][0]['title']}})
    result = coordinator_task.run(coordinator_task.task, {'summary': 'Replace', 'tasks': []})

    assert 'error' in result and 'read' in result['error'].lower()
    assert board.factory().read()['board']['tasks'] == board.request['tasks']


def test_replacement_does_not_erase_a_task_added_after_the_models_read(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {}})
    _concurrent_task(board)
    result = coordinator_task.run(coordinator_task.task, {
        'summary': 'Replace', 'tasks': deepcopy(board.request['tasks'])})

    assert 'error' in result and 'read' in result['error'].lower()
    assert [row['title'] for row in board.factory().read()['board']['tasks']][-1] == 'Another task'


def test_complete_read_authorizes_an_intentional_replacement(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {}})
    result = coordinator_task.run(coordinator_task.task, {
        'summary': 'Replace', 'tasks': [], 'remove_titles': [row['title'] for row in board.request['tasks']]})

    assert result['changed'] is True
    assert board.factory().read()['board']['tasks'] == []


def test_stale_checklist_snapshot_cannot_replace_a_newer_board(board, coordinator_task):
    _, _, first = coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'in_progress'}]})
    assert not first['rejected']
    _concurrent_task(board)
    _, _, result = coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'completed'}]})

    assert result['rejected'] and 'read' in result['reason'].lower()
    assert [row['title'] for row in board.factory().read()['board']['tasks']] == ['First', 'Another task']


def test_legacy_revision_does_not_fence_a_routine_patch(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    _concurrent_task(board)
    title = board.request['tasks'][1]['title']
    result = coordinator_task.run(coordinator_task.task, {'expected_revision': 1, 'changes': [
        {'title': title, 'progress': 'New evidence.'}]})

    assert result['changed'] is True
    assert board.factory().read()['board']['tasks'][1]['progress'] == 'New evidence.'


def test_a_field_changed_after_read_is_not_silently_overwritten(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {}})
    title = board.request['tasks'][1]['title']
    board.factory().publish(board.scope, {'changes': [{'title': title, 'progress': 'Newer evidence.'}]})

    result = coordinator_task.run(coordinator_task.task, {'changes': [
        {'title': title, 'progress': 'Older evidence.'}]})

    assert 'error' in result and 'read' in result['error'].lower()
    assert board.factory().read()['board']['tasks'][1]['progress'] == 'Newer evidence.'


def test_a_different_task_changed_after_read_can_be_merged(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {}})
    _concurrent_task(board)
    title = board.request['tasks'][1]['title']

    result = coordinator_task.run(coordinator_task.task, {'changes': [
        {'title': title, 'progress': 'Fresh evidence.'}]})

    assert result['changed'] is True
    current = board.factory().read()['board']['tasks']
    assert current[1]['progress'] == 'Fresh evidence.' and current[-1]['title'] == 'Another task'


def test_own_prior_patch_does_not_look_like_an_external_conflict(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {}})
    title = board.request['tasks'][1]['title']
    first = coordinator_task.run(coordinator_task.task, {'changes': [
        {'title': title, 'progress': 'First update.'}]})
    second = coordinator_task.run(coordinator_task.task, {'changes': [
        {'title': title, 'progress': 'Second update.'}]})

    assert first['changed'] and second['changed']
    assert board.factory().read()['board']['tasks'][1]['progress'] == 'Second update.'


@pytest.mark.parametrize('llm_round', [3, '3', None])
def test_parallel_same_model_round_read_cannot_authorize_replacement(board, coordinator_task, llm_round):
    import json
    from types import SimpleNamespace
    from lib.conversations.coordinator_tools import execute_coordinator_tool

    board.factory().publish(board.scope, board.request)
    context = SimpleNamespace(round_entry={'llmRound': llm_round})
    read = execute_coordinator_tool(coordinator_task.task, 'update_task_progress', {'read': {}},
                                    runtime_context=context)
    result = execute_coordinator_tool(coordinator_task.task, 'update_task_progress',
                                      {'summary': 'Replace', 'tasks': []}, runtime_context=context)

    assert 'error' not in json.loads(read)
    assert 'error' in json.loads(result)
    assert board.factory().read()['board']['tasks'] == board.request['tasks']


def test_stale_checklist_noop_is_not_reported_as_unchanged(board, coordinator_task):
    todos = [{'content': 'First', 'status': 'in_progress'}]
    _, _, first = coordinator_task.checklist({'todos': todos})
    assert not first['rejected']
    _concurrent_task(board)

    _, _, result = coordinator_task.checklist({'todos': todos})

    assert result['rejected'] and 'read' in result['reason'].lower()
    assert [row['title'] for row in board.factory().read()['board']['tasks']] == ['First', 'Another task']


def test_checklist_projection_failure_does_not_claim_a_rejected_write(board, coordinator_task, monkeypatch):
    from lib.conversations.coordinator_progress import ProgressPostCommitError
    from lib.tools import todo

    coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'in_progress'}]})
    def fail(*args, **kwargs):
        raise ValueError('injected projection failure')
    monkeypatch.setattr(todo, 'board_todo_state', fail)

    with pytest.raises(ProgressPostCommitError) as failure:
        coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'completed'}]})

    assert failure.value.execution_started is True
    assert failure.value.details['committed'] is True
    assert board.factory().read()['board']['tasks'][0]['status'] == 'completed'


def test_checklist_lost_ack_remains_unconfirmed(board, coordinator_task, monkeypatch):
    from lib.conversations.coordinator_progress import POLICY, ProgressWriteUnconfirmed
    from lib.storage.errors import StorageError

    coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'in_progress'}]})
    command = board.store.command
    def lose_ack(operation, payload, command_id):
        result = command(operation, payload, command_id)
        if payload['namespace'] == POLICY['namespace']:
            raise StorageError('database_unavailable', 'lost acknowledgement', retryable=True)
        return result
    monkeypatch.setattr(board.store, 'command', lose_ack)

    with pytest.raises(ProgressWriteUnconfirmed) as failure:
        coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'completed'}]})

    assert failure.value.execution_started is None
    assert board.factory().read()['board']['tasks'][0]['status'] == 'completed'


def test_complete_replacement_requires_explicit_omitted_titles(board, coordinator_task):
    board.factory().publish(board.scope, board.request)
    coordinator_task.run(coordinator_task.task, {'read': {}})
    result = coordinator_task.run(coordinator_task.task, {'summary': 'Replace', 'tasks': []})

    assert 'error' in result and 'remove_titles' in result['error']
    assert board.factory().read()['board']['tasks'] == board.request['tasks']


def test_checklist_cannot_implicitly_remove_a_known_active_task(board, coordinator_task):
    first = [{'content': 'First', 'status': 'in_progress'},
             {'content': 'Second', 'status': 'in_progress'}]
    _, _, initial = coordinator_task.checklist({'todos': first})
    assert not initial['rejected']

    _, _, result = coordinator_task.checklist({'todos': first[:1]})

    assert result['rejected'] and 'remove' in result['reason'].lower()
    assert [row['title'] for row in board.factory().read()['board']['tasks']] == ['First', 'Second']


def test_committed_checklist_failure_refreshes_the_board_and_reports_the_effect(board, coordinator_task, monkeypatch):
    import json
    from lib.tasks_pkg.handlers.misc import _human
    from lib.tools import todo
    from lib.tools.result_value import tool_result_failure_verdict

    coordinator_task.checklist({'todos': [{'content': 'First', 'status': 'in_progress'}]})
    def fail(*args, **kwargs):
        raise ValueError('injected projection failure')
    monkeypatch.setattr(todo, 'board_todo_state', fail)
    monkeypatch.setattr(_human, '_finalize_tool_round',
                        lambda task, rn, entry, results: entry.update(results=results))
    entry = {'llmRound': 3}

    _, content, _ = _human._handle_todo_write(
        coordinator_task.task, {}, 'todo_write', 'call',
        {'todos': [{'content': 'First', 'status': 'completed'}]},
        1, entry, {}, '/project', True)

    payload = json.loads(content)
    assert tool_result_failure_verdict(content) == 'error'
    assert payload['execution_started'] is True and payload['details'] == {'committed': True}
    assert entry['results'][0]['coordinatorProgress']['revision'] == 2
    assert 'todos' not in entry['results'][0]  # No invented checklist projection.
    assert board.factory().read()['board']['tasks'][0]['status'] == 'completed'
