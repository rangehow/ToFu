"""Model-facing progress hides board bookkeeping without losing durable receipts."""
from copy import deepcopy
import json
from types import SimpleNamespace

import pytest

from lib.conversations import coordinator_tools
from lib.conversations.coordinator_task_history import boards_from_rounds
from lib.tool_input_repair import ingest_tool_call
from lib.tools.contracts import compile_execution_contract_documents
from lib.tools.coordinator import COORDINATOR_TOOLS
from lib.tools.todo import render_todo_snapshot
from tests.project_mod import test_coordinator_progress as progress_fixtures

board = progress_fixtures.board
coordinator_task = progress_fixtures.coordinator_task
coordinator_tool = progress_fixtures.coordinator_tool
pytestmark = pytest.mark.unit


def _tool_call(arguments):
    return {'id': 'progress-call', 'function': {
        'name': 'update_task_progress', 'arguments': json.dumps(arguments)}}


def _round(name, arguments, content, *, at, metadata=None):
    return {'toolName': name, 'toolArgs': json.dumps(arguments), 'toolContent': json.dumps(content),
            'tEnd': at, 'results': [metadata] if metadata is not None else []}


def test_progress_schema_hides_bookkeeping_but_accepts_legacy_calls():
    schema = next(tool for tool in COORDINATOR_TOOLS
                  if tool['function']['name'] == 'update_task_progress')
    assert 'expected_revision' not in schema['function']['parameters']['properties']
    documents = compile_execution_contract_documents(COORDINATOR_TOOLS)
    arguments = {'expected_revision': 1, 'changes': [{'title': 'Outcome', 'status': 'completed'}]}
    call = ingest_tool_call(_tool_call(arguments), known_tools=set(documents),
                            contract_documents_by_name=documents, emit_audit=False)
    assert call.ok and call.fn_args == arguments


def test_legacy_guarded_patch_rebases_and_preserves_task_keys(board, coordinator_task):
    b, c = board, coordinator_task
    b.factory().publish(b.scope, b.request)
    original = b.factory().read_for_coordinator(b.scope)
    # Another writer has advanced the board after the model's stale revision.
    other = b.factory().publish(b.scope, {'changes': [
        {'title': b.request['tasks'][0]['title'], 'progress': 'Another writer advanced this.'}]})
    assert other['board']['revision'] == 2
    legacy = {'expected_revision': 1, 'changes': [
        {'title': b.request['tasks'][1]['title'], 'progress': 'Routine patch.'}]}
    original_call = deepcopy(legacy)
    documents = compile_execution_contract_documents(COORDINATOR_TOOLS)
    ingested = ingest_tool_call(_tool_call(legacy), known_tools=set(documents),
                                contract_documents_by_name=documents, emit_audit=False)
    assert ingested.ok
    receipt = coordinator_tools.execute_coordinator_tool(c.task, 'update_task_progress', ingested.fn_args)
    result = json.loads(receipt)
    assert result['changed'] is True and 'revision' not in result
    assert legacy == original_call  # Do not mutate the model's transcript arguments.
    shown = b.factory().read_for_coordinator(b.scope)
    assert shown['revision'] == 3
    assert shown['tasks'][0]['progress'] == 'Another writer advanced this.'
    assert shown['tasks'][1]['progress'] == 'Routine patch.'
    assert shown['taskKeys'] == original['taskKeys']
    assert receipt.progress_view['coordinatorProgress']['revision'] == 3


def test_read_projection_and_plan_hide_revisions_and_keep_keys(board, coordinator_task):
    b, c = board, coordinator_task
    receipt = coordinator_tools.execute_coordinator_tool(c.task, 'update_task_progress', b.request)
    result = json.loads(receipt)
    assert result['changed'] is True and result['task_count'] == len(b.request['tasks'])
    assert 'revision' not in result and 'revision' not in result['plan'].lower()
    assert result['plan'] == render_todo_snapshot(c.task['_todoState'])
    assert receipt.progress_view['coordinatorProgress']['revision'] == 1
    assert receipt.progress_view['todoState']['boardRef']['revision'] == 1
    shown = c.run(c.task, {'read': {}})
    assert 'revision' not in shown and 'bindingRevision' not in shown
    assert shown['tasks'] == b.request['tasks']
    assert shown['taskKeys'] == b.factory().read_for_coordinator(b.scope)['taskKeys']
    filtered = c.run(c.task, {'read': {'title': b.request['tasks'][1]['title']}})
    assert 'revision' not in filtered and filtered['taskKeys'] == shown['taskKeys'][1:2]


def test_only_full_reads_capture_a_binding_scoped_replacement_baseline(board, coordinator_task):
    b, c = board, coordinator_task
    b.factory().publish(b.scope, b.request)
    c.run(c.task, {'read': {'title': b.request['tasks'][0]['title']}})
    assert '_coordinatorBoardRead' not in c.task
    c.run(c.task, {'read': {}})
    baseline = {'scope': b.scope, 'revision': 1, 'board': b.factory().read()['board']}
    assert c.task['_coordinatorBoardRead'] == baseline
    patch = {'changes': [{'title': b.request['tasks'][1]['title'], 'progress': 'Advanced.'}]}
    assert c.run(c.task, patch)['changed']
    # The model authored this patch and there were no unseen changes, so its
    # known complete board advances. A filtered read still cannot change it.
    baseline = {'scope': b.scope, 'revision': 2, 'board': b.factory().read()['board']}
    assert c.task['_coordinatorBoardRead'] == baseline
    c.run(c.task, {'read': {'title': b.request['tasks'][1]['title']}})
    assert c.task['_coordinatorBoardRead'] == baseline
    c.run(c.task, {'read': {}})
    assert c.task['_coordinatorBoardRead'] == {
        'scope': b.scope, 'revision': 2, 'board': b.factory().read()['board']}


def test_empty_read_and_successful_replacement_capture_baseline(board, coordinator_task):
    b, c = board, coordinator_task
    empty = c.run(c.task, {'read': {}})
    assert empty == {'summary': None, 'tasks': [], 'taskKeys': []}
    assert c.task['_coordinatorBoardRead'] == {'scope': b.scope, 'revision': 0, 'board': None}
    result = c.run(c.task, {**b.request, 'expected_revision': 999})
    assert result['changed'] is True and 'revision' not in result
    assert c.task['_coordinatorBoardRead'] == {
        'scope': b.scope, 'revision': 1, 'board': b.factory().read()['board']}


def test_partial_read_and_spoofed_revision_cannot_authorize_replacement(board, coordinator_task):
    b, c = board, coordinator_task
    b.factory().publish(b.scope, b.request)
    c.run(c.task, {'read': {'title': b.request['tasks'][0]['title']}})
    requested = {**b.request, 'summary': 'Replacement.', 'expected_revision': 1}
    refused = c.run(c.task, requested)
    assert 'error' in refused and refused['execution_started'] is False
    assert b.factory().read_for_coordinator(b.scope)['summary'] == b.request['summary']
    assert '_coordinatorBoardRead' not in c.task


def test_stale_complete_baseline_cannot_be_spoofed_by_a_model_revision(board, coordinator_task):
    b, c = board, coordinator_task
    b.factory().publish(b.scope, b.request)
    c.run(c.task, {'read': {}})
    b.factory().publish(b.scope, {'changes': [
        {'title': b.request['tasks'][1]['title'], 'progress': 'Concurrent progress.'}]})
    refused = c.run(c.task, {**b.request, 'summary': 'Replacement.', 'expected_revision': 2})
    assert 'error' in refused and refused['execution_started'] is False
    shown = b.factory().read_for_coordinator(b.scope)
    assert shown['revision'] == 2 and shown['tasks'][1]['progress'] == 'Concurrent progress.'
    assert c.task['_coordinatorBoardRead']['revision'] == 1
    c.run(c.task, {'read': {}})
    replacement = {**b.request, 'summary': 'Reconciled.', 'expected_revision': 1}
    assert c.run(c.task, replacement)['changed'] is True
    assert c.task['_coordinatorBoardRead']['revision'] == 3


def test_full_read_baseline_belongs_to_a_previous_model_round(board, coordinator_task):
    b, c = board, coordinator_task
    b.factory().publish(b.scope, b.request)
    same_round = SimpleNamespace(round_entry={'llmRound': 4})
    next_round = SimpleNamespace(round_entry={'llmRound': 5})

    def call(arguments, context):
        return json.loads(coordinator_tools.execute_coordinator_tool(
            c.task, 'update_task_progress', arguments, runtime_context=context))

    assert 'error' not in call({'read': {}}, same_round)
    assert c.task['_coordinatorBoardRead']['scope'] == b.scope
    assert c.task['_coordinatorBoardRead']['board'] == b.factory().read()['board']
    replacement = {**b.request, 'summary': 'Reconciled.'}
    refused = call(replacement, same_round)
    assert 'error' in refused and refused['execution_started'] is False
    assert b.factory().read_for_coordinator(b.scope)['revision'] == 1
    assert call(replacement, next_round)['changed'] is True
    assert c.task['_coordinatorBoardRead']['scope'] == b.scope
    assert c.task['_coordinatorBoardRead']['board'] == b.factory().read()['board']


def test_unknown_arguments_are_still_refused_by_board_validation(board, coordinator_task):
    b, c = board, coordinator_task
    result = c.run(c.task, {**b.request, 'bogus': 1})
    assert 'error' in result and b.store.puts == 0


def test_result_metadata_survives_round_finalization_for_history(board, coordinator_task, monkeypatch):
    from lib.tasks_pkg.handlers import _adapter
    from lib.tasks_pkg.handlers.misc import _brain
    from lib.tasks_pkg import tool_runtime

    b, c = board, coordinator_task
    entry = {'toolName': 'update_task_progress', 'toolArgs': json.dumps(b.request), 'tEnd': 100}
    monkeypatch.setattr(tool_runtime, 'active_context_for_call', lambda *args, **kwargs: None)
    monkeypatch.setattr(_adapter, '_finalize_tool_round',
                        lambda task, rn, row, results: row.update(results=results))
    _, content, _ = _brain._handle_coordinator_tools(
        c.task, {}, 'update_task_progress', 'progress-call', b.request,
        0, entry, {}, '/project', True)
    entry['toolContent'] = str(content)
    assert 'revision' not in json.loads(content)
    assert entry['results'][0]['coordinatorProgress']['revision'] == 1
    history = boards_from_rounds([entry])
    assert history[0]['revision'] == 1 and history[0]['tasks'] == b.request['tasks']


def test_history_replays_legacy_and_canonical_progress_receipts():
    first = {'summary': 'First.', 'tasks': [{'title': 'One', 'status': 'in_progress'}]}
    patch = {'changes': [{'title': 'One', 'status': 'completed'}]}
    todos = {'todos': [{'content': 'One', 'status': 'completed'},
                       {'content': 'Two', 'status': 'in_progress'}]}
    rounds = [
        _round('update_task_progress', first, {'changed': True, 'revision': 1}, at=10),
        # Metadata is canonical even if an old toolContent revision disagrees.
        _round('update_task_progress', patch, {'changed': True, 'revision': 999}, at=20,
               metadata={'coordinatorProgress': {'revision': 2}}),
        _round('update_task_progress', patch, {'changed': False}, at=25,
               metadata={'coordinatorProgress': {'revision': 2}}),
        _round('todo_write', todos, 'Checklist updated.', at=30,
               metadata={'coordinatorProgress': {'revision': 3}}),
    ]
    result = boards_from_rounds(rounds)
    assert [entry['revision'] for entry in result] == [1, 2, 3]
    assert [entry['updatedAt'] for entry in result] == [10, 20, 30]
    assert result[1]['tasks'] == [{'title': 'One', 'status': 'completed'}]
    assert result[2]['tasks'] == [{'title': 'One', 'status': 'completed'},
                                   {'title': 'Two', 'status': 'in_progress'}]


def test_history_keeps_a_board_commit_even_when_its_checklist_projection_failed():
    first = {'summary': 'First.', 'tasks': [{'title': 'One', 'status': 'in_progress'}]}
    patch = {'changes': [{'title': 'One', 'status': 'completed'}]}
    rounds = [
        _round('update_task_progress', first, {'changed': True, 'revision': 1}, at=10),
        _round('update_task_progress', patch,
               {'error': 'Checklist failed', 'code': 'task_board_post_commit_failure',
                'details': {'committed': True}}, at=20,
               metadata={'coordinatorProgress': {'revision': 2}}),
    ]
    result = boards_from_rounds(rounds)
    assert [entry['revision'] for entry in result] == [1, 2]
    assert result[-1]['tasks'][0]['status'] == 'completed'
