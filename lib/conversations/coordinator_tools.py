"""Coordinator adapters over existing conversation and project-dispatch owners."""
from __future__ import annotations

import json

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
_READ_FOLDER = object()
_WORKER_OWNERSHIP_KEYS = ('projectPath', '_coordinatorSource', '_coordinatorCreationKey', '_coordinatorCreationRequest')


def _bound_scope(task: dict) -> dict:
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    scope = coordinator_scope(task)
    if not scope:
        raise PermissionError('Only the bound project Coordinator can use this tool')
    return scope


def _scope(task: dict) -> dict:
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    scope = _bound_scope(task)
    b = ProjectCoordinationRepository(scope['user_id']).read(scope['project_path'])
    if b['availability'] != 'available' or b['conversationId'] != scope['conversation_id'] or b['revision'] != scope['binding_revision']:
        raise PermissionError('Coordinator binding changed; start a new authorized turn')
    return scope


def _summary_assignment_view(view):
    return _rb.call('conversations_ext', {'action': 'summary_assignment_view', 'view': view})


def worker_identity(scope: dict, key: str) -> tuple[str, str]:
    res = _rb.invoke('conversations_ext', 'worker_identity', scope=scope, key=key)
    return res['conversation_id'], res['digest']


def coordinator_folder(scope: dict):
    from lib.conversations.repository import ConversationRepository
    src = ConversationRepository().get(scope['conversation_id'], user_id=scope['user_id'], include_messages=False)
    return ((getattr(src, 'metadata', src) or {}).get('settings') or {}).get('folderId')


def _report_tasks(scope: dict, titles) -> tuple[list[dict], list[str]]:
    from lib.conversations.coordinator_report_links import resolve_tasks
    return resolve_tasks(scope['user_id'], scope['project_path'], scope['conversation_id'], titles)


def _publish_report_files(task: dict, scope: dict, paths) -> list[dict]:
    norm = _rb.invoke('domain_batch2_ops', 'validate_report_file_paths', paths=paths)
    if not norm:
        return []
    from lib.artifacts.events import emit_artifact_event
    from lib.tools.rich_response import publish_file_for_task
    files, receipts = [], []
    for path in norm:
        try:
            receipt = publish_file_for_task(task, path, '', scope['project_path'])
        except InterruptedError:
            raise
        except Exception as error:
            raise ValueError(f'Cannot attach {path}: {type(error).__name__}: {error}. Attach an existing '
                             'PDF, Office, Markdown, HTML, SVG, text or ZIP file inside this project.') from error
        receipts.append(receipt)
        files.append(_rb.invoke('domain_batch2_ops', 'build_report_file_entry', receipt=receipt, path=path))
    for r in receipts:
        emit_artifact_event(task, r['artifact'])
    return files


def _create(scope: dict, arguments: dict, *, folder=_READ_FOLDER) -> dict:
    from lib.conversations.repository import ConversationRepository
    from lib.storage import get_storage_client
    from lib.storage.errors import StorageError
    if folder is _READ_FOLDER:
        _rb.call('conversations_ext', {'action': 'prepare_worker_create', 'scope': scope, 'arguments': arguments, 'folder': None})
        folder = coordinator_folder(scope)
    prep = _rb.call('conversations_ext', {'action': 'prepare_worker_create', 'scope': scope, 'arguments': arguments, 'folder': folder})
    cid, settings = prep['conversation_id'], prep['settings']
    try:
        get_storage_client(write=True).command('conversation.create', {
            'conv_id': cid, 'user_id': scope['user_id'], 'title': prep['trimmed_title'],
            'settings': prep['initial_settings']}, prep['command_id'])
    except StorageError as error:
        if error.code != 'database_conflict':
            raise
        ex = ConversationRepository().get(cid, user_id=scope['user_id'], include_messages=False)
        ex = getattr(ex, 'metadata', ex)
        actual = (ex or {}).get('settings') or {}
        if ex is None or any(actual.get(k) != settings.get(k) for k in _WORKER_OWNERSHIP_KEYS):
            raise ValueError('Conversation creation key conflicts with an existing conversation') from error
    return prep['response']


def _work_receipt(view: dict, decision: str, next_step: str) -> dict:
    return _rb.invoke('conversations_ext', 'work_receipt', view=view, decision=decision, next_step=next_step)


def _audited_worker_control(task, scope, name, arguments, act):
    from lib.project_dispatch.delegation import audited_coordinator_control, coordinator_control_record
    rec = coordinator_control_record(task, scope, name, assignment_id=arguments.get('assignment_id'),
                                     decision=arguments.get('decision'), checkpoint_sha=arguments.get('checkpoint_sha'))
    return audited_coordinator_control(rec, act)


def _review_receipt(view: dict) -> dict:
    return _rb.call('conversations_ext', {'action': 'review_receipt', 'view': view})


def execute_coordinator_tool(task: dict, name: str, arguments: dict, *, runtime_context=None) -> str:
    from lib.project_dispatch.delegation import lead_act
    from lib.tools.result_value import tool_result_failure_verdict
    with lead_act(name) as failed:
        result = _execute_coordinator_tool(task, name, arguments, runtime_context=runtime_context)
        if tool_result_failure_verdict(result):
            try:
                p = json.loads(result)
            except ValueError:
                p = None
            p = p if isinstance(p, dict) else {}
            failed(p.get('code') or 'tool_failed', p.get('error') or str(result))
        return result


def _execute_coordinator_tool(task: dict, name: str, arguments: dict, *, runtime_context=None) -> str:
    from lib.project_dispatch.admission import reread_on_contention
    from lib.storage.errors import StorageError
    from . import coordinator_births
    progress = None
    try:
        scope = _bound_scope(task) if name == 'delegate_project_work' else _scope(task)
        if name in {'get_conversation_status', 'control_conversation'}:
            from .session_control import execute_session_tool
            return execute_session_tool(task, scope, name, arguments)
        if name == 'create_conversation':
            result = _create(scope, arguments)
        elif name in {'delegate_project_work', 'poll', 'await_project_workers'}:
            from .coordinator_workers import await_workers, delegate, poll_workers
            result = (delegate(task, scope, arguments) if name == 'delegate_project_work'
                      else poll_workers(task, scope, arguments, runtime_context=runtime_context) if name == 'poll'
                      else await_workers(task, scope, arguments, runtime_context=runtime_context))
        elif name == 'review_project_work':
            from lib.project_dispatch.repository import ProjectDispatchRepository
            from lib.project_dispatch.service import ProjectDispatchService
            result = _review_receipt(_audited_worker_control(task, scope, name, arguments, lambda: reread_on_contention(
                task, lambda: ProjectDispatchService(ProjectDispatchRepository(scope['user_id'], scope['project_path'])
                ).review_for_coordinator(task, scope, arguments), label='coordinator review')))
        elif name == 'get_project_workers':
            from .coordinator_workers import get_workers
            result = reread_on_contention(task, lambda: get_workers(task, scope, arguments),
                                          label='coordinator worker page', effect_free=True)
        elif name in {'finish_project_request', 'cancel_project_work', 'request_user_decision'}:
            from lib.project_dispatch.repository import ProjectDispatchRepository
            if name != 'request_user_decision':
                coordinator_births.wait(task, [arguments.get('assignment_id')] if name == 'cancel_project_work' else None,
                                        deadline=None, interrupted=lambda: bool(task.get('aborted')))
            def command():
                repo = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
                if name == 'finish_project_request':
                    from lib.project_dispatch.continuation import finish_request
                    return finish_request(repo, task, arguments)
                if name == 'request_user_decision':
                    from lib.project_dispatch.continuation import request_decision
                    return request_decision(repo, task, arguments)
                from lib.project_dispatch.service import ProjectDispatchService
                return _work_receipt(ProjectDispatchService(repo).cancel_for_coordinator(task, scope, arguments),
                    'cancelled', 'Grant withdrawn and live Worker attempts stopped; results and receipts '
                    'are preserved. Cancel other unwanted work before finish_project_request.')
            run = lambda: reread_on_contention(task, command, label='coordinator ' + name)
            result = _audited_worker_control(task, scope, name, arguments, run) if name == 'cancel_project_work' else run()
        elif name == 'report_to_user':
            from lib.conversations.coordinator_reports import CoordinatorReports
            req = {k: v for k, v in arguments.items() if k not in ('files', 'tasks')}
            task_refs, unlinked = _report_tasks(scope, arguments.get('tasks'))
            files = _publish_report_files(task, scope, arguments.get('files'))
            result = CoordinatorReports(scope['user_id'], scope['project_path']).publish({
                'owner': scope['user_id'], 'projectPath': scope['project_path'],
                'coordinatorId': scope['conversation_id'], 'bindingRevision': scope['binding_revision'],
            }, req, files=files, tasks=task_refs)
            if task_refs:
                result = {**result, 'tasks': task_refs}
            if unlinked:
                result = {**result, 'unlinked_tasks': unlinked, 'unlinked_note': (
                    'The report was sent; these titles matched no task on your board or its history, so it is '
                    'not listed under them. Use the exact board title next time.')}
            if files:
                result = {**result, 'files': files}
        elif name == 'update_task_progress':
            from lib.conversations.coordinator_progress import (
                CoordinatorTaskProgress, progress_view, publish_task_board, validate_board_call)
            from lib.tools.todo import render_todo_snapshot
            pscope = {'owner': scope['user_id'], 'projectPath': scope['project_path'],
                      'coordinatorId': scope['conversation_id'], 'bindingRevision': scope['binding_revision']}
            req = {k: v for k, v in arguments.items() if k != 'expected_revision'}
            if 'read' in req:
                from lib.conversations.coordinator_board_rebase import remember_board_snapshot
                validate_board_call(req)
                result = CoordinatorTaskProgress(scope['user_id'], scope['project_path']).read_for_coordinator(
                    pscope, title=req['read'].get('title'))
                if 'title' not in req['read']:
                    board = {k: result[k] for k in ('revision', 'updatedAt', 'summary', 'tasks')} if result['revision'] else None
                    remember_board_snapshot(task, pscope, board, runtime_context)
                result.pop('revision')
            else:
                published, plan = publish_task_board(task, pscope, req, runtime_context=runtime_context)
                board = published['board']
                result = {'changed': published['changed'], 'task_count': len(board['tasks']),
                          'plan': render_todo_snapshot(plan),
                          'next_step': 'Shown to the human above this chat and kept as your checklist.'}
                progress = progress_view(pscope, board, plan)
        elif name in {'dispatch_project_assignment', 'get_project_assignment'}:
            from lib.identity import PrincipalContext
            from lib.project_dispatch.repository import ProjectDispatchRepository
            from lib.project_dispatch.service import ProjectDispatchService
            repo = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
            svc, aid = ProjectDispatchService(repo), str(arguments.get('assignment_id') or '')
            principal = PrincipalContext.from_payload(task['_principalContext'])
            def owned_admission():
                a = repo.read(aid)
                if a['request']['coordinatorId'] != scope['conversation_id'] or a['grant']['tenant'] != principal.tenant_id:
                    raise PermissionError('Assignment belongs to another Coordinator or tenant')
                return repo.admission(aid)
            if name == 'dispatch_project_assignment':
                binding = reread_on_contention(task, owned_admission, label='coordinator assignment read', effect_free=True)
                rev = arguments.get('expected_revision')
                if type(rev) is not int or rev != binding['revision']:
                    raise ValueError('expected_revision must match the current human grant revision')
                result = svc.dispatch_authorized(binding)
            else:
                result = reread_on_contention(task, lambda: (owned_admission(), svc.view_for_coordinator(aid, scope=scope))[1],
                                              label='coordinator assignment view', effect_free=True)
                if (arguments.get('view') or 'summary') != 'full':
                    result = _summary_assignment_view(result)
        elif name == 'list_project_leads':
            from lib.router.projects import project_leads
            result = project_leads(scope['user_id'], scope['conversation_id'], arguments)
        elif name == 'restart_server':
            from lib.router.owner_delegation import restart_server
            result = restart_server(task, scope, arguments)
        elif name == 'repair_project':
            from lib.router.project_repair import repair_project
            result = repair_project(task, scope, arguments)
        elif name in _router_only_tools():
            from lib.router.tools import execute_router_tool
            result = execute_router_tool(task, scope, name, arguments)
        elif name in _watchdog_only_tools():
            from lib.router.watchdog.tools import execute_watchdog_tool
            result = execute_watchdog_tool(task, scope, name, arguments)
        else:
            raise ValueError('Unknown Coordinator tool')
        text = json.dumps(result, ensure_ascii=False)
        if progress is None:
            return text
        from lib.conversations.coordinator_progress import ProgressReceipt
        return ProgressReceipt(text, progress)
    except coordinator_births.BirthFailed as failure:
        return failed_result(failure.payload)
    except (PermissionError, ValueError, KeyError, StorageError) as error:
        failure = failed_result(refusal_payload(name, error))
        if name == 'update_task_progress' and getattr(error, 'progress_view', None):
            failure.progress_view = error.progress_view
        return failure


def start_streamed_call(task: dict, name: str, arguments: dict) -> None:
    if name != 'delegate_project_work':
        return
    try:
        from .coordinator_workers import delegate
        delegate(task, _bound_scope(task), arguments, early=True)
    except Exception as error:
        logger.info('[Coordinator] %s not started while streaming (task=%s): %s', name, task.get('id'), error)


def refusal_payload(name: str, error: BaseException) -> dict:
    payload = {'action': 'refusal_payload', 'name': name, 'error_str': str(error), 'error_type': type(error).__name__}
    if isinstance(code := getattr(error, 'code', None), str):
        payload['code'] = code
    if isinstance(details := getattr(error, 'details', None), dict):
        payload['details'] = details
    if hasattr(error, 'execution_started'):
        payload['execution_started'] = getattr(error, 'execution_started')
    if (rec := getattr(error, 'recovery', None)) is not None:
        payload['recovery'] = rec
    return _rb.call('conversations_ext', payload)


def failed_result(value: dict) -> str:
    from lib.tools.result_value import TrustedResultText, capture_result
    text = json.dumps(value, ensure_ascii=False)
    return TrustedResultText(text, canonical=capture_result(text, execution_status='error'))


def _router_only_tools() -> frozenset:
    from lib.router.policy import ROUTER_ONLY_TOOLS
    return ROUTER_ONLY_TOOLS


def _watchdog_only_tools() -> frozenset:
    from lib.router.watchdog.policy import WATCHDOG_ONLY_TOOLS
    return WATCHDOG_ONLY_TOOLS
