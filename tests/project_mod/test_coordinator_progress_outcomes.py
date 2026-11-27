"""Outcome semantics of board writes through the real Coordinator tool branch."""
from concurrent.futures import CancelledError
from copy import deepcopy
import json
from types import SimpleNamespace

import pytest

from lib.conversations import coordinator_progress, coordinator_progress_translation, coordinator_tools
from lib.conversations.coordinator_progress import CoordinatorTaskProgress, POLICY
from lib.llm.llm_errors import AbortedError
from lib.storage.errors import StorageError
from lib.tools import todo
from lib.tools.result_value import tool_result_failure_verdict
from tests.project_mod.test_coordinator_progress import Store

pytestmark = pytest.mark.unit

_SCOPE = {'user_id': 7, 'project_path': '/project', 'conversation_id': 'coordinator', 'binding_revision': 1}
_INITIAL = {'summary': 'First board', 'tasks': [{'title': 'Ship the fix', 'status': 'in_progress'}],
            'expected_revision': 0}
_UPDATE = {'changes': [{'title': 'Ship the fix', 'status': 'completed'}], 'expected_revision': 1}


@pytest.fixture
def rig(monkeypatch):
    store = Store()
    binding = {'availability': 'available', 'conversationId': 'coordinator', 'revision': 1}
    original_init = CoordinatorTaskProgress.__init__

    def init(self, owner, path, **ports):
        defaults = {'client': store, 'bindings': SimpleNamespace(read=lambda _: deepcopy(binding)),
                    'notify': lambda: None, 'arm': lambda *args: None, 'clock': lambda: 1000}
        original_init(self, owner, path, **{**defaults, **ports})

    monkeypatch.setattr(CoordinatorTaskProgress, '__init__', init)
    monkeypatch.setattr(coordinator_tools, '_scope', lambda task: dict(_SCOPE))
    monkeypatch.setattr(coordinator_progress, '_starting_assignment_ids', lambda task, scope: frozenset())
    monkeypatch.setattr(coordinator_progress_translation, 'progress_translation_target', lambda task, scope: None)
    task = {'id': 'turn', 'convId': 'coordinator'}

    def call(arguments):
        result = coordinator_tools._execute_coordinator_tool(task, 'update_task_progress', deepcopy(arguments))
        return result, json.loads(result)

    def read():
        receipt, result = call({'read': {}})
        assert tool_result_failure_verdict(receipt) is None
        board = deepcopy(store.rows[store.head_key]['value']['board'])
        assert result['summary'] == board['summary'] and result['tasks'] == board['tasks']
        return board

    return SimpleNamespace(store=store, task=task, call=call, read=read)


def _seed(rig):
    result, receipt = rig.call(_INITIAL)
    assert tool_result_failure_verdict(result) is None
    assert receipt['changed'] and result.progress_view['coordinatorProgress']['revision'] == 1
    assert rig.store.puts == 1
    return rig.read()


def _assert_post_commit_failure(rig, result, payload):
    assert tool_result_failure_verdict(result) == 'error'
    assert payload['code'] == 'task_board_post_commit_failure'
    assert payload['execution_started'] is True
    assert payload['details'] == {'committed': True} and 'revision' not in payload['error'].lower()
    assert 'committed' in payload['error'].lower()
    assert 'update_task_progress(read={})' in payload['recovery']
    assert result.progress_view == {'coordinatorProgress': {
        'projectPath': '/project', 'conversationId': 'coordinator', 'bindingRevision': 1, 'revision': 2}}
    board = rig.read()
    assert board['revision'] == 2 and board['tasks'][0]['status'] == 'completed'
    assert rig.store.puts == 2


@pytest.mark.parametrize('bad_state, legacy', [
    ({'version': 99, 'todos': [], 'update_count': 0, 'explanation': ''}, None),
    ({'version': 3, 'boardRef': {'bindingRevision': 1, 'revision': 1}, 'explanation': 'ok'}, None),
    (None, [{'content': '', 'status': 'pending'}]),
    ({'version': 3, 'todos': [], 'update_count': -1, 'explanation': ''}, None),
])
def test_malformed_checklist_is_refused_before_any_board_write(rig, bad_state, legacy):
    before = _seed(rig)
    rig.task['_todoState'] = deepcopy(bad_state)
    rig.task['_todos'] = deepcopy(legacy)
    result, payload = rig.call(_UPDATE)
    assert tool_result_failure_verdict(result) == 'error'
    assert payload['execution_started'] is False
    assert rig.store.puts == 1 and rig.read() == before
    assert rig.task['_todoState'] == bad_state and rig.task['_todos'] == legacy


def test_pre_commit_storage_failure_leaves_board_and_checklist_unchanged(rig, monkeypatch):
    before = _seed(rig)
    checklist = deepcopy(rig.task['_todoState'])

    def fail(*args, **kwargs):
        raise StorageError('database_integrity', 'injected failure before CAS')

    monkeypatch.setattr(CoordinatorTaskProgress, '_prepare_write', fail)
    result, payload = rig.call(_UPDATE)
    assert tool_result_failure_verdict(result) == 'error'
    assert payload['code'] == 'database_integrity' and payload['execution_started'] is False
    assert rig.store.puts == 1 and rig.read() == before
    assert rig.task['_todoState'] == checklist


@pytest.mark.parametrize('failure', [ValueError('injected value error'), KeyError('injected key error'),
                                     RuntimeError('injected runtime error'),
                                     StorageError('database_integrity', 'injected storage error')])
def test_projection_failure_reports_a_committed_board(rig, monkeypatch, failure):
    _seed(rig)

    def fail(*args, **kwargs):
        raise failure

    monkeypatch.setattr(todo, 'adopt_todo_projection', fail)
    result, payload = rig.call(_UPDATE)
    _assert_post_commit_failure(rig, result, payload)
    assert rig.task['_todoState']['boardRef']['revision'] == 1


def test_post_ack_bookkeeping_failure_reports_a_committed_board(rig, monkeypatch):
    from lib.conversations import coordinator_commitments
    _seed(rig)

    def fail(*args, **kwargs):
        raise RuntimeError('injected post-ACK bookkeeping failure')

    monkeypatch.setattr(coordinator_commitments, 'next_commitments', fail)
    result, payload = rig.call(_UPDATE)
    _assert_post_commit_failure(rig, result, payload)
    assert rig.task['_todoState']['boardRef']['revision'] == 1


def test_translation_scheduling_failure_reports_a_committed_board(rig, monkeypatch):
    _seed(rig)
    monkeypatch.setattr(coordinator_progress_translation, 'progress_translation_target',
                        lambda task, scope: 'Japanese')

    def fail(*args, **kwargs):
        raise RuntimeError('injected translation scheduling failure')

    monkeypatch.setattr(coordinator_progress_translation, 'schedule_progress_translation', fail)
    result, payload = rig.call(_UPDATE)
    _assert_post_commit_failure(rig, result, payload)


def test_unchanged_board_failure_does_not_claim_a_new_commit(rig, monkeypatch):
    before = _seed(rig)

    def fail(*args, **kwargs):
        raise RuntimeError('injected projection failure')

    monkeypatch.setattr(todo, 'adopt_todo_projection', fail)
    result, payload = rig.call({'changes': [], 'summary': 'First board', 'expected_revision': 1})
    assert tool_result_failure_verdict(result) == 'error'
    assert payload['execution_started'] is True
    assert payload['details'] == {'committed': False} and 'revision' not in payload['error'].lower()
    assert 'unchanged' in payload['error'].lower()
    assert rig.read() == before and rig.store.puts == 1


def test_a_lost_ack_that_replays_successfully_has_one_committed_revision(rig):
    _seed(rig)
    rig.store.lost_ack = True
    result, payload = rig.call(_UPDATE)
    assert tool_result_failure_verdict(result) is None
    assert payload['changed'] is True and result.progress_view['coordinatorProgress']['revision'] == 2
    assert rig.store.puts == 2 and rig.read()['revision'] == 2
    assert rig.task['_todoState']['boardRef']['revision'] == 2


def test_unconfirmed_ack_stays_uncertain_and_replays_the_exact_command(rig, monkeypatch):
    _seed(rig)
    command = rig.store.command
    ids = []

    def lose_every_head_ack(operation, payload, command_id):
        result = command(operation, payload, command_id)
        if payload['namespace'] == POLICY['namespace']:
            ids.append(command_id)
            raise StorageError('database_unavailable', 'injected ACK loss', retryable=True)
        return result

    monkeypatch.setattr(rig.store, 'command', lose_every_head_ack)
    result, payload = rig.call(_UPDATE)
    assert tool_result_failure_verdict(result) == 'error'
    assert payload['code'] == 'database_unavailable' and payload['execution_started'] is None
    assert 'update_task_progress(read={})' in payload['recovery']
    assert len(ids) == POLICY['casAttempts'] and len(set(ids)) == 1
    assert rig.store.puts == 2 and rig.read()['revision'] == 2
    assert rig.task['_todoState']['boardRef']['revision'] == 1


@pytest.mark.parametrize('stage', ['post_ack', 'translation', 'projection'])
@pytest.mark.parametrize('failure', [KeyboardInterrupt(), SystemExit(), MemoryError(), RecursionError(),
                                     CancelledError(), AbortedError('stop')])
def test_fatal_and_cancellation_exceptions_are_not_converted(rig, monkeypatch, stage, failure):
    from lib.conversations import coordinator_commitments
    _seed(rig)

    def fail(*args, **kwargs):
        raise failure

    if stage == 'post_ack':
        monkeypatch.setattr(coordinator_commitments, 'next_commitments', fail)
    elif stage == 'translation':
        monkeypatch.setattr(coordinator_progress_translation, 'progress_translation_target',
                            lambda task, scope: 'Japanese')
        monkeypatch.setattr(coordinator_progress_translation, 'schedule_progress_translation', fail)
    else:
        monkeypatch.setattr(todo, 'adopt_todo_projection', fail)
    with pytest.raises(type(failure)):
        rig.call(_UPDATE)
    assert rig.store.puts == 2 and rig.read()['revision'] == 2


def test_binding_change_during_lost_ack_does_not_claim_the_write_never_started(rig, monkeypatch):
    _seed(rig)
    progress = CoordinatorTaskProgress(7, '/project')
    original_scope = progress._scope
    calls = 0
    def changed_after_submission():
        nonlocal calls
        calls += 1
        if calls > 1:
            return None, {'availability': 'unbound'}
        return original_scope()
    # The tool constructs its own progress object, so change the class's
    # scope lookup after its first in-flight attempt.
    monkeypatch.setattr(CoordinatorTaskProgress, '_scope', lambda self: changed_after_submission())
    rig.store.lost_ack = True

    result, payload = rig.call(_UPDATE)

    assert tool_result_failure_verdict(result) == 'error'
    assert payload['execution_started'] is None
    assert 'confirm' in payload['error'].lower()
    assert rig.store.rows[rig.store.head_key]['value']['board']['revision'] == 2


def test_nonretryable_storage_error_after_submission_is_still_unconfirmed(rig, monkeypatch):
    _seed(rig)
    command = rig.store.command
    def committed_then_error(operation, payload, command_id):
        result = command(operation, payload, command_id)
        if payload['namespace'] == POLICY['namespace']:
            raise StorageError('database_integrity', 'injected error after commit')
        return result
    monkeypatch.setattr(rig.store, 'command', committed_then_error)

    result, payload = rig.call(_UPDATE)

    assert tool_result_failure_verdict(result) == 'error'
    assert payload['execution_started'] is None
    assert 'confirm' in payload['error'].lower()
    assert rig.store.rows[rig.store.head_key]['value']['board']['revision'] == 2


def test_unexpected_error_after_submission_does_not_claim_no_effect(rig, monkeypatch):
    _seed(rig)
    command = rig.store.command
    def committed_then_error(operation, payload, command_id):
        result = command(operation, payload, command_id)
        if payload['namespace'] == POLICY['namespace']:
            raise RuntimeError('injected error after commit')
        return result
    monkeypatch.setattr(rig.store, 'command', committed_then_error)

    result, payload = rig.call(_UPDATE)

    assert tool_result_failure_verdict(result) == 'error'
    assert payload['execution_started'] is None
    assert 'confirm' in payload['error'].lower()
    assert rig.store.rows[rig.store.head_key]['value']['board']['revision'] == 2
