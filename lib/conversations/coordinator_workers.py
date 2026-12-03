"""Create/delegate/wait adapters for independent ordinary worker conversations."""
from __future__ import annotations

import hashlib
import json
import threading
import time
from collections import deque
from copy import deepcopy
from threading import RLock

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.project_dispatch.acceptance import own_checks
from lib.project_dispatch.admission import require_isolated_worker_root, reread_on_contention
from lib.project_dispatch.delegation import (
    admit_in_memory, issued_worker_policy, origin_attempt, policy_for_task, source_for_task,
    validate_delegation_policy, worker_profile)
from lib.project_dispatch.repository import (
    CommandReused, ProjectDispatchError, ProjectDispatchRepository, SyntheticSource, _validate_schema,
    one_decision)
from lib.project_dispatch.service import ProjectDispatchService
from . import coordinator_births as births

logger = get_logger(__name__)
_TERMINAL = frozenset({'completed', 'failed', 'interrupted', 'truncated', 'superseded', 'cancelled'})
_HELD_DELIVERY = frozenset({'blocked', 'failed', 'preserved'})
_PROMPT_RECHECK_SECONDS = 0.5
_PROMPT_RECHECK_WINDOW_SECONDS = 10.0
_INTERRUPTED = {'aborted': 'cancelled', 'cancelled': 'timeout', 'pending_input': 'pending_input'}
_PENDING = frozenset({'running', 'delivering'})
_NOT_NEWS = _PENDING | {'reviewed', 'cancelled', 'on_hold'}
_REPORTS_KEY = '_coordinatorWorkerReports'
_WAIT_ROWS_KEY = '_coordinatorWaitRows'
_USER_ACTION_FIELDS = ('scope', 'tool', 'errorCode', 'requiredAction', 'modelAction', 'message')
IDLE_WAITS_KEY = '_coordinatorIdleWaits'


def _phase(row) -> str:
    return _rb.call('restart_session', {'action': 'worker_phase', 'row': row})


def _settlement(row) -> tuple:
    return tuple(_rb.call('restart_session', {'action': 'worker_settlement_key', 'row': row}))


def _reports(task) -> dict:
    return task.setdefault(_REPORTS_KEY, {'reported': {}, 'pending': set(), 'seeded': False, 'lock': RLock()})


def _interrupted_phase(repository, assignment_id, error) -> str:
    if isinstance(error, dict) and error.get('unknownEffects'):
        return 'needs_decision'
    resume = repository.restart_resume(repository.read_point(assignment_id))
    return 'resuming' if resume is not None and resume['option'] is not None else 'ended'


def get_workers(task, scope, arguments, *, repository=None):
    _validate_schema(arguments, 'getProjectWorkers')
    from lib.project_dispatch.continuation import worker_summaries
    repository = repository or ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    principal, source, origin, value = _current_request(task, repository)
    project_history = source is None or arguments.get('scope', 'request') == 'project'
    page = repository.history_page(arguments.get('after_id')) if project_history else None
    candidates = page['rows'] if page else value['assignments']
    continuations = dict(zip((r['id'] for r in candidates),
                             page['rowOlderCursors'] if page else (r['id'] for r in candidates)))
    rows = _own_workers(candidates, scope, principal, None if project_history else origin)
    sliced = _rb.invoke('domain_batch2_ops', 'slice_request_workers',
        rows=[{'id': r['id']} for r in rows], project_history=project_history,
        cursor=arguments.get('after_id'), limit=arguments.get('limit', 16),
        older_cursor=page['olderCursor'] if page else None)
    rows = rows[sliced['start_index']:]
    limit = sliced['limit']
    result = {'source_attempt_id': origin['attemptId'] if origin else None,
              'workers': worker_summaries(repository, rows[:limit]),
              'scope': 'project' if project_history else 'request',
              'next_cursor': sliced['next_cursor']}
    for item, row in zip(result['workers'], rows):
        item['source_turn_id'] = row['request']['authorizationSource']['turnId']
        item['current_request'] = row['request']['authorizationSource'] == source
    if loops := _pending_review_loops(task, scope):
        result['review_loops'] = loops
        result['review_loops_next_step'] = ('Pending independent reviews are listed above. Poll each loop_id '
                                            'in its own poll call; its reviewer results are not reviewed by you.')
    if source is None:
        return _readable_page(task, result, 'workers', lambda shown: continuations[rows[shown - 1]['id']])
    from lib.project_dispatch.request_budget import request_view, source_policy
    budget_id = origin['policy'].get('requestBudgetId')
    if not budget_id:
        src = source_policy(repository, task)
        budget_id = src['id'] if src is not None else None
    if budget_id:
        result['request_usage'] = request_view(repository, value, budget_id)
    starting = births.rows(task, exclude={r['id'] for r in candidates})
    if starting and not project_history:
        result['starting_workers'] = starting
    return _readable_page(task, result, 'workers', lambda shown: continuations[rows[shown - 1]['id']])


def _current_request(task, repository):
    from lib.project_dispatch.continuation import original_delegation
    try:
        principal, source, _ = source_for_task(repository, task)
    except SyntheticSource:
        from lib.identity import PrincipalContext
        return PrincipalContext.from_payload(task.get('_principalContext') or {}), None, None, None
    origin = original_delegation(task, {}, repository=repository)
    budget_id = origin.get('policy', {}).get('requestBudgetId') or getattr(task.get('_coordinatorRequestBudget'), 'budget_id', None)
    value, _ = repository._load(repository._selection(sources=[origin['attemptId']], budgets=[budget_id] if budget_id else []))
    return principal, source, origin, value


def _own_workers(candidates, scope, principal, origin):
    return _rb.invoke('restart_session', 'own_workers_filter',
        candidates=list(candidates), scope=scope, tenant_id=principal.tenant_id,
        origin_attempt_id=origin['attemptId'] if origin is not None else None)


def _readable_page(task, result, key, cursor_after):
    from lib.tasks_pkg.compaction.api import fits_tool_result_budget
    rows = result[key]
    shown = len(rows)
    while shown > 1 and not fits_tool_result_budget(
            json.dumps({**result, key: rows[:shown]}, ensure_ascii=False), model=task.get('model', '')):
        shown -= 1
    return result if shown == len(rows) else {**result, key: rows[:shown], 'next_cursor': cursor_after(shown)}


class DelegationCancelled(PermissionError):
    code = 'delegation_cancelled'
    execution_started = False
    recovery = ('This idempotency_key names a cancelled Worker (cancel_project_work, or the response that '
                'started it was discarded before its dispatch). To delegate this work now, call '
                'delegate_project_work with a new idempotency_key.')


def _delegation_key(origin_attempt_id, idempotency_key):
    return _rb.invoke('restart_session', 'delegation_key',
        origin_attempt_id=str(origin_attempt_id), idempotency_key=str(idempotency_key))


def delegate(task, scope, arguments, *, repository=None, service=None, create=None, early=False,
             coverage_from=None, _worker_role='worker', review_loop_id=None):
    _validate_schema(arguments, 'delegateRequest')
    own_checks(arguments)
    if arguments.get('review'):
        from .review_loops import validate_spec
        validate_spec(arguments['review'])
    repository = repository or ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    admit_in_memory(repository, task)
    key = _delegation_key(origin_attempt(repository, task), arguments['idempotency_key'])
    command = 'coordinator-delegate:' + key
    if arguments.get('attachments'):
        arguments = _admit_delegation_attachments(task, scope, arguments, repository, command,
            coverage_from=coverage_from, worker_role=_worker_role, review_loop_id=review_loop_id)
    from .coordinator_tools import refusal_payload, worker_identity
    birth = births.start(
        task, assignment_id=repository.command_identity(command),
        conversation_id=worker_identity(scope, key)[0], title=arguments['title'],
        digest=hashlib.sha256(json.dumps(arguments, sort_keys=True, separators=(',', ':')).encode()).hexdigest(),
        run=lambda: _settled_birth(task, scope, arguments, repository, service, create, command,
            coverage_from=coverage_from, worker_role=_worker_role, review_loop_id=review_loop_id),
        refusal=lambda err: refusal_payload('delegate_project_work', err),
        conflict=lambda: CommandReused('Command identity reused with changed request/granter',
                                       repository.command_identity(command)),
        early=early, withdraw=lambda b: _withdraw_unadopted(task, repository, service, b))
    if birth.done.is_set():
        if birth.failure is not None:
            raise births.BirthFailed(birth.failure)
        return _with_review_loop(task, scope, key, arguments, birth.assignment_id, birth.result)
    return _with_review_loop(task, scope, key, arguments, birth.assignment_id, {
        'assignment_id': birth.assignment_id, 'conversation_id': birth.conversation_id,
        'task_id': None, 'status': 'starting', 'dispatch': 'starting',
        'next_step': 'The Worker is starting. Delegate other independent work now, then poll the '
                     'assignment IDs with wait_s for results; poll also reports a Worker that could not '
                     'start. Review the actual evidence before reporting delivery.'})


def _with_review_loop(task, scope, key, arguments, assignment_id, result):
    if not arguments.get('review'):
        return result
    from . import review_loops
    loop_id = review_loops.loop_id_for(key)
    review_loops.create(review_loops.scope_for_task(task, scope), loop_id=loop_id,
                        author_assignment_id=assignment_id, title=arguments['title'],
                        brief=arguments['brief'], review=arguments['review'])
    return {**result, 'review_loop_id': loop_id,
            'next_step': ('Independent review is automatic: poll review_loop_id (not the assignment) with wait_s. '
                          'When the author finishes, reviewers with no author context audit it; failed findings '
                          'go back to the author and fresh reviewers re-audit, until every reviewer passes or '
                          'an impasse is reported. Delegate other independent work meanwhile.')}


def _settled_birth(task, scope, arguments, repository, service, create, command, *,
                   coverage_from=None, worker_role='worker', review_loop_id=None):
    from lib.project_dispatch.delegation import lead_act
    with lead_act('delegate_project_work'):
        return reread_on_contention(task, lambda: _born(task, scope, arguments, repository, service,
            create, command, coverage_from=coverage_from, worker_role=worker_role,
            review_loop_id=review_loop_id), label='coordinator delegation')


def _withdraw_unadopted(task, repository, service, birth):
    service = service or ProjectDispatchService(repository)
    reread_on_contention(task, lambda: service.withdraw_unadopted_birth(
        birth.assignment_id,
        f"Withdrawn by Coordinator conversation {task.get('convId') or '?'} (task {task.get('id') or '?'}): "
        f"delegate_project_work started while its response streamed, and no dispatched call of that attempt "
        f"adopted assignment {birth.assignment_id}."),
        label='coordinator early delegation withdrawal', cancellable=False)


def settle_streamed_delegations(task):
    withdrawn = births.withdraw_unadopted(task)
    if withdrawn:
        logger.warning('[Coordinator] task=%s withdrew %d delegation(s) started while a response '
                       'streamed that no dispatched call adopted: %s', task.get('id'), len(withdrawn),
                       ', '.join(b.assignment_id for b in withdrawn))


def _coordinator_folder(task, scope):
    kept = task.get('_coordinatorFolder')
    if kept is None or kept[0] != scope['conversation_id']:
        from .coordinator_tools import coordinator_folder
        kept = task['_coordinatorFolder'] = (scope['conversation_id'], coordinator_folder(scope))
    return kept[1]


def _admit_delegation_attachments(task, scope, arguments, repository, command, *,
                                  coverage_from=None, worker_role='worker', review_loop_id=None):
    from lib.project_dispatch.delegation import lead_act
    from .lead_attachments import admit
    bare = {k: v for k, v in arguments.items() if k != 'attachments'}
    def preflight():
        with one_decision():
            _checked_delegation_request(task, scope, bare, repository, command,
                coverage_from=coverage_from, worker_role=worker_role, review_loop_id=review_loop_id)
    with lead_act('delegate_project_work_attachment_preflight'):
        reread_on_contention(task, preflight, label='coordinator delegation attachment preflight')
        admit_in_memory(repository, task)
        return {**arguments, 'attachments': admit(task, scope['user_id'], arguments['attachments'])}


def _checked_delegation_request(task, scope, arguments, repository, command, *,
                                coverage_from=None, reserve_board=False, worker_role='worker',
                                review_loop_id=None):
    request, key, actual, original = _delegation_request(task, scope, arguments, repository,
        coverage_from=coverage_from, reserve_board=reserve_board, worker_role=worker_role, review_loop_id=review_loop_id)
    if actual != command:
        raise RuntimeError('This delegation changed identity before its Worker was born; delegate again')
    if original is not None and original['grant']['revoked']:
        raise DelegationCancelled(f"Worker {original['id']} of this idempotency_key was cancelled")
    return request, key, original


def _born(task, scope, arguments, repository, service, create, command, *,
          coverage_from=None, worker_role='worker', review_loop_id=None):
    with one_decision():
        request, key, original = _checked_delegation_request(task, scope, arguments, repository, command,
            coverage_from=coverage_from, reserve_board=True, worker_role=worker_role, review_loop_id=review_loop_id)
        if original is None:
            from lib.project_mod.tool_admission import Cancellation
            require_isolated_worker_root(repository.project, cancel=Cancellation(task),
                progress=lambda: task.__setitem__('_dispatch_heartbeat', time.time()))
        if create is None:
            from functools import partial
            from .coordinator_tools import _create
            create = partial(_create, folder=_coordinator_folder(task, scope))
        worker = create(scope, {'title': arguments['title'], 'idempotency_key': key})
        request['recipientId'] = worker['conversation_id']
        assignment = repository.authorize_from_coordinator(request, task=task, command_id=command, issued=True)
        service = service or ProjectDispatchService(repository)
        outcome = service.dispatch_authorized(repository._admission(assignment))
        if original is None and request.get('boardTaskKeys'):
            from lib.project_dispatch.continuation import assignment_execution_status
            from .coordinator_progress import assign_delegation_task
            def live_assignment(aid):
                r = repository.read_point(aid)
                return {**r, 'execution': {**(r.get('execution') or {}), 'status': assignment_execution_status(repository, r)}}
            assign_delegation_task(task, _progress_scope(repository, scope), arguments['title'],
                assignment['id'], task_keys=request['boardTaskKeys'], client=repository.client,
                bindings=repository.binding_repository, dispatch=live_assignment)
    execution = outcome.get('execution') or {}
    result = {'assignment_id': assignment['id'], 'conversation_id': request['recipientId'],
              'task_id': execution.get('taskId'), 'status': execution.get('status', outcome['dispatch']),
              'dispatch': outcome['dispatch'],
              'next_step': 'Delegate independent work, then poll the assignment IDs with wait_s for results. Review the actual evidence before reporting delivery.'}
    if request.get('boardTaskKeys'):
        result['board_task_keys'] = list(request['boardTaskKeys'])
    return result


def _progress_scope(repository, scope):
    return {'owner': repository.owner, 'projectPath': repository.project,
            'coordinatorId': scope['conversation_id'], 'bindingRevision': scope['binding_revision']}


def _board_task_keys(repository, scope, keys):
    from .coordinator_progress import CoordinatorTaskProgress, board_task_keys
    prog = CoordinatorTaskProgress(repository.owner, repository.project,
                                   client=repository.client, bindings=repository.binding_repository)
    current, _, head = prog.current()
    if current != _progress_scope(repository, scope):
        raise PermissionError('Coordinator binding changed')
    if not set(keys) <= (set(board_task_keys(head)) if head else set()):
        raise ValueError("Board task key not found on this binding's current board; read update_task_progress(read={}) "
                         "and copy its taskKeys. No assignment was created.")
    return list(keys)


def _delegation_request(task, scope, arguments, repository, *, coverage_from=None,
                        reserve_board=False, worker_role='worker', review_loop_id=None):
    _, source, attempt = source_for_task(repository, task, issued=True, delegated=True)
    key = _delegation_key(origin_attempt(repository, task), arguments['idempotency_key'])
    command = 'coordinator-delegate:' + key
    original = repository.find_command(command)
    recorded = original['request'] if original is not None else None
    tier = 'standard' if arguments.get('rework_of') else (arguments.get('tier') or 'standard')
    issued = issued_worker_policy(repository, task, recorded=recorded, tier=tier, role=worker_role)
    policy = policy_for_task(repository, task, attempt)
    from lib.project_dispatch.continuation import ensure_open, original_delegation
    origin = original_delegation(task, policy, repository=repository)
    if key != _delegation_key(origin['attemptId'], arguments['idempotency_key']):
        raise RuntimeError('This delegation changed identity before its Worker was born; delegate again')
    budget_id = policy.get('requestBudgetId')
    current, _ = repository._load(
        repository._selection(budgets=[budget_id], first_of_budgets=[budget_id], cohort=False)
        if budget_id else repository._selection(sources=[origin['attemptId']]))
    ensure_open(current, origin['attemptId'])
    request = {'projectPath': repository.project, 'coordinatorId': scope['conversation_id'],
               'recipientId': original['request']['recipientId'] if original else 'pending-worker',
               'authorizationSource': source, 'brief': arguments['brief'], 'model': issued.model,
               'budget': {}, 'profile': worker_profile(issued), 'delegation': origin}
    if review_loop_id is not None or arguments.get('review'):
        from .review_loops import loop_id_for
        if original is not None:
            if recorded.get('reviewLoopId'):
                request['reviewLoopId'] = recorded['reviewLoopId']
        elif review_loop_id is not None:
            request['reviewLoopId'] = review_loop_id
        elif arguments.get('review'):
            request['reviewLoopId'] = loop_id_for(key)
    if original is not None:
        keys = recorded.get('boardTaskKeys')
        if 'board_task_keys' in arguments and arguments['board_task_keys'] != keys:
            raise CommandReused('Command identity reused with changed board coverage', original['id'])
    elif 'board_task_keys' in arguments:
        keys = _board_task_keys(repository, scope, arguments['board_task_keys'])
    elif arguments.get('rework_of') or coverage_from:
        pred = arguments['rework_of']['assignmentId'] if arguments.get('rework_of') else coverage_from
        prior = repository.read_point(pred)
        keys = (prior['request'].get('boardTaskKeys')
                if prior['request']['coordinatorId'] == scope['conversation_id']
                and prior['grant'].get('bindingRevision') == scope['binding_revision'] else None)
    else:
        keys = None
        if reserve_board:
            from .coordinator_progress import delegation_board_task
            bk = delegation_board_task(task, _progress_scope(repository, scope), arguments['title'],
                                       client=repository.client, bindings=repository.binding_repository)
            keys = [bk] if bk else None
    if keys is not None:
        request['boardTaskKeys'] = deepcopy(keys)
    for arg_k, req_k in (('dependencies', 'dependencies'), ('rework_of', 'reworkOf'), ('attachments', 'attachments')):
        if arguments.get(arg_k):
            request[req_k] = deepcopy(arguments[arg_k])
    checks = own_checks(arguments)
    if not checks and arguments.get('rework_of'):
        checks = repository.read_point(arguments['rework_of']['assignmentId'])['request'].get('acceptance')
    if checks:
        request['acceptance'] = list(checks)
    if policy.get('requestBudgetId') or keys is not None:
        request['delegationInputHash'] = hashlib.sha256(json.dumps(arguments, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
    _validate_schema(request, 'request')
    if original is None:
        validate_delegation_policy(repository, current, request)
    from lib.project_dispatch.delegation import validate_source
    validate_source(repository, request)
    return request, key, command, original


def _settled_failure(service, conversation_id, owner, turn_id):
    return _rb.invoke('conversations_ext', 'settled_failure_from_turn',
                      turn=service.turn_get(conversation_id, turn_id, user_id=owner) or {})


def poll_workers(task, scope, arguments, *, runtime_context=None):
    ids, mode = list(arguments.get('ids') or ()), arguments.get('mode') or 'any'
    if mode not in ('any', 'all'):
        raise ValueError("mode must be 'any' or 'all'")
    if not ids:
        return _running_workers(task, scope)
    from . import review_loops
    loops = [i for i in ids if review_loops.is_loop_id(i)]
    if loops:
        if len(loops) != len(ids):
            raise ValueError('Poll review loops (review-loop-...) in their own poll call, apart from assignment IDs')
        return review_loops.wait(task, review_loops.scope_for_task(task, scope), loops,
                                 wait_s=float(arguments.get('wait_s') or 0), mode=mode, runtime_context=runtime_context)
    _validate_schema({'assignment_ids': ids}, 'awaitWorkersRequest')
    return wait_for_workers(task, scope, ids, wait_s=float(arguments.get('wait_s') or 0), mode=mode, runtime_context=runtime_context)


def await_workers(task, scope, arguments, *, repository=None, service=None, runtime_context=None):
    _validate_schema(arguments, 'awaitWorkersRequest')
    return wait_for_workers(task, scope, arguments['assignment_ids'],
                            wait_s=arguments.get('timeout_seconds', 1800), repository=repository,
                            service=service, runtime_context=runtime_context)


def _pending_review_loops(task, scope):
    from . import review_loops
    try:
        return review_loops.pending_for_scope(review_loops.scope_for_task(task, scope))
    except Exception as error:
        logger.warning('[Coordinator] pending review loops unreadable for task=%s: %s',
                       task.get('id'), type(error).__name__, exc_info=True)
        return []


def _running_workers(task, scope):
    def read():
        from lib.project_dispatch.continuation import worker_summaries
        repo = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
        principal, source, origin, value = _current_request(task, repo)
        if source is None:
            page = repo.history_page(None)
            rows, starting, older = _own_workers(page['rows'], scope, principal, None), [], page['olderCursor'] is not None
        else:
            rows, older = _own_workers(value['assignments'], scope, principal, origin), False
            starting = births.rows(task, exclude={r['id'] for r in value['assignments']})
        workers = []
        for item, row in zip(worker_summaries(repo, rows), rows):
            if item['status'] not in _TERMINAL:
                item['source_turn_id'] = row['request']['authorizationSource']['turnId']
                item['current_request'] = row['request']['authorizationSource'] == source
                workers.append(item)
        return workers + starting, older
    running, older = reread_on_contention(task, read, label='coordinator worker page', effect_free=True)
    loops = _pending_review_loops(task, scope)
    inst = _rb.invoke('domain_batch2_ops', 'build_running_workers_instruction',
        running_len=len(running), shown_len=len(running), older=older, has_loops=bool(loops))
    result = {'workers': running, 'instruction': inst, **({'review_loops': loops} if loops else {})}
    shown = _readable_page(task, result, 'workers', lambda s: None)['workers']
    if len(shown) < len(running):
        inst = _rb.invoke('domain_batch2_ops', 'build_running_workers_instruction',
            running_len=len(running), shown_len=len(shown), older=older, has_loops=bool(loops))
        result = {'workers': shown, 'instruction': inst, **({'review_loops': loops} if loops else {})}
    return result


def wait_for_workers(task, scope, ids, *, wait_s, mode='any', repository=None, service=None,
                     runtime_context=None, loop_attempts=None):
    if len(set(ids)) != len(ids):
        raise ValueError('Worker assignment IDs must be distinct')
    from lib.tasks_pkg.wait_interruption import WaitInterruption
    interruption, ended = WaitInterruption(task, runtime_context=runtime_context), ['']
    def interrupted():
        ended[0] = interruption()
        return bool(ended[0])
    deadline = time.monotonic() + wait_s
    starting = births.wait(task, ids, deadline=deadline, interrupted=interrupted)
    if starting:
        outcome = _INTERRUPTED.get(ended[0], 'timeout')
        res = {'workers': [births.row(b) for b in starting], 'wait': outcome,
               'instruction': 'These Workers are still starting; poll the same assignment IDs again. Starting is not failure.'}
        if outcome == 'pending_input':
            res['waiting'] = interruption.waiting()
        return res
    refused = [births.row(b) for b in births.failures(task, ids).values()]
    repository = repository or ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    recorded = {b.assignment_id for b in births.recorded(task, ids)}
    for ident in ids:
        if ident in recorded:
            continue
        try:
            reread_on_contention(task, lambda ident=ident: repository.read(ident),
                                 label='coordinator worker lookup', effect_free=True)
        except ProjectDispatchError as error:
            if 'not found' not in str(error):
                raise
            refused.append(_rb.invoke('domain_batch2_ops', 'build_missing_assignment_refusal', identity=ident))
    refused_ids = {r['assignment_id'] for r in refused}
    live = [i for i in ids if i not in refused_ids]
    refusal = ('' if not refused else ' Delegations ' + ', '.join(r['assignment_id'] for r in refused)
               + ' could not start a Worker (status failed_to_start): act on each error and its recovery.')
    if not live or (loop_attempts is not None and refused):
        reason = interruption() if loop_attempts is not None else ''
        res = {'workers': refused, 'wait': _INTERRUPTED.get(reason, 'settled'), 'instruction': refusal.strip()}
        if reason == 'pending_input':
            res['waiting'] = interruption.waiting()
        return res
    res = _await_born(task, scope, live, deadline=deadline, mode=mode, interruption=interruption,
                      repository=repository, service=service, runtime_context=runtime_context, loop_attempts=loop_attempts)
    if refused:
        res['workers'] = res['workers'] + refused
        res['instruction'] = res.get('instruction', '') + refusal
    return res


def _runs_here(row, owner) -> bool:
    if not row.get('task_id') or row['status'] in _TERMINAL:
        return False
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    w = chat_task_runtime.get_owned(row['task_id'], user_id=owner)
    return w is not None and w.get('status') in ('pending', 'running') and not w.get('aborted')


def _unread_row(identity):
    return {'assignment_id': identity, 'task_id': None, 'attempt_id': None, 'status': 'unread',
            'review': None, 'delivery': None, 'canonical_delivery': False, 'publication_requested': False}


def _await_born(task, scope, ids, *, deadline, mode, interruption, repository, service, runtime_context, loop_attempts=None):
    repository = repository or ProjectDispatchRepository(scope['user_id'], scope['project_path'])
    service = service or ProjectDispatchService(repository)
    owner, waiting_at_start = repository.owner, bool(interruption())
    def read_snapshots(identities):
        rows = []
        with one_decision():
            for ident in identities:
                view = service.view_for_coordinator(ident, scope=scope)
                row = _rb.invoke('conversations_ext', 'format_worker_snapshot_row', identity=ident, view=view)
                if row['status'] in ('failed', 'interrupted', 'truncated') and row['turn_id']:
                    if failure := _settled_failure(service, row['conversation_id'], owner, row['turn_id']):
                        row['error'] = failure
                if row['status'] == 'interrupted' and row['turn_id']:
                    row['phase'] = _interrupted_phase(repository, ident, row.get('error'))
                rows.append(row)
        return rows
    snapshots = lambda idents: reread_on_contention(task, lambda: read_snapshots(idents), label='coordinator worker results', effect_free=True)
    def read_settlements(identities):
        rows = {}
        with one_decision():
            for ident in identities:
                if rows and not waiting_at_start and interruption():
                    break
                view = service.view_for_coordinator(ident, scope=scope, settlement_only=True)
                rows[ident] = _rb.invoke('conversations_ext', 'format_worker_settlement_row', identity=ident, view=view)
        task['_dispatch_heartbeat'] = time.time()
        return rows
    def poll(identities):
        if not identities:
            task['_dispatch_heartbeat'] = time.time()
            return {}
        return reread_on_contention(task, lambda: read_settlements(identities), label='coordinator worker settlements', effect_free=True)
    reports, named, loop_workers = _reports(task), set(ids), loop_attempts or {}
    watched = list(ids) + [i for i in _unnamed_pending(task, scope, reports) if i not in named and i not in loop_workers]
    def classify(rows):
        return _rb.invoke('domain_batch2_ops', 'classify_wait_news_and_done',
            rows=rows, named_ids=list(named),
            reported={k: list(v) for k, v in reports['reported'].items()},
            loop_attempts=dict(loop_attempts) if loop_attempts is not None else None, mode=mode)
    known = task.setdefault(_WAIT_ROWS_KEY, {})
    latest = {i: known[i] for i in watched if i in known and _runs_here(known[i], owner)}
    latest.update(poll([i for i in watched if i not in latest]))
    current = lambda: [latest.get(i) or _unread_row(i) for i in watched]
    recheck = lambda eh: latest.update(poll([i for i in watched if i not in latest or latest[i]['task_id'] in eh or not _runs_here(latest[i], owner)]))
    rows, outcome = current(), 'settled'
    loop_int = interruption() if loop_attempts is not None else ''
    if loop_int:
        outcome = _INTERRUPTED[loop_int]
    elif not classify(rows)['done']:
        from lib.agent_core.admission import on_terminal
        from lib.tasks_pkg import wait_interruption
        changed, fired, ended_here, subs, prompt_until = threading.Event(), deque(), set(), {}, 0.0
        def signal(tid):
            fired.append(tid); changed.set()
        if runtime_context is not None:
            runtime_context.register_cancel_callback(changed.set)
        try:
            while True:
                if loop_attempts is not None and (reason := interruption()):
                    outcome = _INTERRUPTED[reason]; break
                if classify(rows)['done']:
                    outcome = 'progress'; break
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    outcome = 'timeout'; break
                if loop_attempts is None and (reason := interruption()):
                    outcome = _INTERRUPTED[reason]; break
                fresh = [r['task_id'] for r in rows if r['task_id'] and r['status'] not in _TERMINAL and r['task_id'] not in subs]
                for tid in fresh:
                    subs[tid] = on_terminal(tid, signal)
                if racing := [r['assignment_id'] for r in rows if r['task_id'] in fresh and not _runs_here(r, owner)]:
                    latest.update(poll(racing)); rows = current(); continue
                if fresh:
                    continue
                now = time.monotonic()
                check_at = now + min(remaining, _PROMPT_RECHECK_SECONDS if now < prompt_until else wait_interruption.DURABLE_RECHECK_SECONDS)
                while not interruption() and not changed.wait(min(births.WAIT_SLICE_SECONDS, max(0, check_at - time.monotonic()))):
                    if time.monotonic() >= check_at:
                        break
                if changed.is_set():
                    changed.clear(); prompt_until = time.monotonic() + _PROMPT_RECHECK_WINDOW_SECONDS
                while fired:
                    ended_here.add(fired.popleft())
                recheck(ended_here); rows = current()
        finally:
            for unsub in subs.values():
                unsub()
    for ident, row in latest.items():
        if _runs_here(row, owner):
            known[ident] = row
        else:
            known.pop(ident, None)
    with reports['lock']:
        for row in rows:
            (reports['pending'].add if _phase(row) in _PENDING else reports['pending'].discard)(row['assignment_id'])
        fresh_set = set(classify(rows)['fresh_ids'])
        fresh = [r for r in rows if r['assignment_id'] in fresh_set]
        claimed = {} if outcome == 'cancelled' else {r['assignment_id']: reports['reported'].get(r['assignment_id']) for r in fresh}
        for row in (fresh if claimed else ()):
            reports['reported'][row['assignment_id']] = _settlement(row)
    try:
        settled = snapshots([r['assignment_id'] for r in fresh]) if fresh else []
    except BaseException:
        with reports['lock']:
            for ident, prev in claimed.items():
                reports['reported'].pop(ident, None) if prev is None else reports['reported'].__setitem__(ident, prev)
        raise
    if outcome == 'cancelled':
        from lib.turn_verdict import aborted_wait_text
        return {'workers': settled, 'wait': 'cancelled', 'instruction': aborted_wait_text(task.get('_abort_reason'))}
    with reports['lock']:
        durable = reports.setdefault('observed_results', {})
        for row in settled:
            if row.get('attempt_id') and row.get('result_revision') is not None:
                durable[row['assignment_id']] = {'attemptId': row['attempt_id'], 'resultRevision': row['result_revision'],
                                                 'deliveryStatus': (row.get('delivery') or {}).get('status')}
    summary = _rb.invoke('conversations_ext', 'finalize_worker_wait_summary',
        rows=rows, fresh_ids=[r['assignment_id'] for r in fresh], named_ids=list(named),
        outcome=outcome, is_loop=loop_attempts is not None)
    running, delivering, held, unchanged, status = (
        summary['running'], summary['delivering'], summary['held'], summary['unchanged'], summary['status'])
    with reports['lock']:
        for row in rows:
            if row['assignment_id'] in delivering and row.get('attempt_id') and row.get('result_revision') is not None:
                durable[row['assignment_id']] = {'attemptId': row['attempt_id'], 'resultRevision': row['result_revision'],
                                                 'deliveryStatus': (row.get('delivery') or {}).get('status')}
    result = {'workers': settled, 'pending': {'running': running, 'delivering': delivering},
              **({'held': held} if held else {}), **({'unchanged': unchanged} if unchanged else {}),
              **({'waiting': interruption.waiting()} if status == 'pending_input' else {})}
    yields = status == 'timeout' and _settlement_resumes(task, repository, running + delivering)
    if yields:
        task.setdefault(IDLE_WAITS_KEY, []).append(time.time())
    instruction = _wait_instruction(status, settled, running, delivering, unchanged, named, yields=yields)
    if held:
        instruction += (' held are Workers you paused (control_conversation action=hold): they keep their '
                        'grant and run again only when you call action=resume.')
    return {**result, 'wait': status, 'instruction': instruction}


def _settlement_resumes(task, repository, pending_ids) -> bool:
    if not pending_ids:
        return False
    try:
        rows = [reread_on_contention(task, lambda i=i: repository.read(i), label='coordinator worker lookup', effect_free=True)
                for i in pending_ids]
        sources = {(r['request'].get('delegation') or {}).get('attemptId') for r in rows}
        if None in sources or not all((r['request']['delegation'].get('policy') or {}).get('continuation') for r in rows):
            return False
        value, _ = reread_on_contention(task, lambda: repository._load(repository._selection(sources=sorted(sources))),
                                        label='coordinator request settlements', effect_free=True)
    except (ProjectDispatchError, PermissionError, ValueError):
        logger.info('[Coordinator] task=%s timeout keeps its model round: Worker requests unreadable', task.get('id'), exc_info=True)
        return False
    return not sources & {r['sourceAttemptId'] for r in value.get('coordinatorSettlements', [])}


def _wait_instruction(status, settled, running, delivering, unchanged, named, *, yields=False):
    return _rb.invoke('conversations_ext', 'wait_instruction',
        status=status, settled=list(settled), running=list(running), delivering=list(delivering),
        unchanged=list(unchanged), named=list(named), yields=bool(yields))


def _unnamed_pending(task, scope, reports):
    with reports['lock']:
        if not reports['seeded']:
            try:
                page = reread_on_contention(task, lambda: get_workers(task, scope, {}),
                                            label='coordinator worker page', effect_free=True)
            except (PermissionError, ProjectDispatchError) as error:
                logger.info('[Coordinator] task=%s poll watches only named Workers: %s', task.get('id'), error)
                page = {'workers': []}
            reports['pending'].update(r['assignment_id'] for r in page['workers'] if r['status'] not in _TERMINAL)
            reports['seeded'] = True
        pending = set(reports['pending'])
    born = [b.assignment_id for b in births.recorded(task) if b.done.is_set() and b.failure is None and not b.withdrawn]
    return list(dict.fromkeys(born + sorted(pending - set(born))))
