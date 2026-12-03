"""Owner-scoped session observation and control for bound Coordinators."""
from __future__ import annotations

import hashlib
import json
import time
from collections.abc import Mapping
from copy import deepcopy

from lib.conversations import _rust_bridge as _rb

_STATUS_NEXT_STEP = ('Use the selected Turn currentAttemptId and projectionRevision for control_conversation. '
                     'Resume operations come from settlement.resumeOptions. Read content with get_conversation.')
_HOLD_NEXT_STEP = ('The Worker stops at its checkpoint: its Turn settles interrupted with cause lead_hold and '
                   'poll/get_project_workers show it as held. Its grant, checkout and assignment stay. When '
                   'you want it to run again, read get_conversation_status and call action=resume with the held '
                   "Turn's currentAttemptId and projectionRevision; cancel_project_work ends it instead.")


def _text(arguments, name):
    v = arguments.get(name)
    if not isinstance(v, str) or not v.strip():
        raise ValueError(f'{name} is required')
    return v


def _target(scope, arguments, *, write=False, reach=None):
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.repository import ConversationRepository
    from lib.router.policy import is_router_scope
    from lib.router.watchdog.binding import is_watchdog_scope
    if is_watchdog_scope(scope):
        raise PermissionError('The Watchdog cannot control sessions; notify their Coordinator')
    cid = _text(arguments, 'conversation_id')
    snap = ConversationRepository().get(cid, user_id=scope['user_id'], include_messages=False)
    if snap is None:
        raise PermissionError('Conversation not found in this owner scope')
    meta = getattr(snap, 'metadata', snap)
    settings = meta.get('settings') or {}
    project = normalize_project_path(settings.get('projectPath') or '')
    if not is_router_scope(scope) and project != normalize_project_path(scope['project_path']):
        if reach is None:
            raise PermissionError('Conversation belongs to another project; use its Coordinator or the '
                                  'Global Router, or act under the owner\u2019s delegation (owner_delegation)')
        reach(project)
    if write and settings.get('readOnly'):
        raise PermissionError('Read-only conversations cannot be controlled')
    return cid, meta


def _turn_view(turn):
    return _rb.call('restart_session', {'action': 'turn_view', 'turn': turn})


def _attempt_view(attempt):
    return _rb.call('restart_session', {'action': 'attempt_view', 'attempt': attempt})


def _window_cursor(arguments):
    res = _rb.invoke('restart_session', 'validate_window_cursor',
                     arguments=dict(arguments) if isinstance(arguments, Mapping) else arguments)
    return res['direction'], res['sequence']


def _status_window(conversation_id, owner, arguments, status, fits):
    from lib.conversation_sync.repository import SidecarConversationSyncRepository
    from lib.conversation_sync.service import ConversationSyncService
    lane_id, before = _window_cursor(arguments)
    svc, shown, head = ConversationSyncService(SidecarConversationSyncRepository()), [], 0
    def render(rows, older):
        status['turns'] = [t for _, t, _ in reversed(rows)]
        status['attempts'] = [a for _, _, a in reversed(rows) if a is not None]
        status['window']['next_before_ordinal'] = rows[-1][0] if older and rows else None
        return status
    while True:
        page = svc.turn_page(conversation_id, owner, lane_id=lane_id, expected_sync_sequence=head, before_ordinal=before)
        head = page['syncSeq']
        status['window'] = {'lane_id': lane_id, 'total_turns': page['totalTurns'], 'next_before_ordinal': None}
        attempts = {a['attemptId']: a for a in page['attempts']}
        for turn in reversed(page['turns']):
            att = attempts.get(turn.get('currentAttemptId'))
            row = (turn['ordinal'], _turn_view(turn), _attempt_view(att) if att else None)
            if shown and not fits(json.dumps(render([*shown, row], True), ensure_ascii=False)):
                return render(shown, True)
            shown.append(row)
        if not page['hasMore'] or not page['turns']:
            return render(shown, False)
        before = page['nextBeforeOrdinal']


def _delegated_reach(task, scope):
    def reach(_project):
        from lib import lifecycle_approval as gate
        from lib.router.owner_delegation import router_requester
        gate.check_delegation(scope['user_id'], router_requester(task, scope), 'conversation_control')
    return reach


def inspect_session(scope, arguments, *, model='', task=None):
    from lib.message_queue import get_queue
    from lib.tasks_pkg.compaction.api import fits_tool_result_budget
    from lib.turn_lifecycle import get_attempt, get_turn
    cid, meta = _target(scope, arguments, reach=None if task is None else _delegated_reach(task, scope))
    owner = scope['user_id']
    status = {'conversation_id': cid, 'title': meta.get('title', ''),
              'read_only': bool((meta.get('settings') or {}).get('readOnly')),
              'turns': [], 'attempts': [], 'queue_items': get_queue(cid, user_id=owner)}
    if arguments.get('turn_id'):
        turn = get_turn(cid, _text(arguments, 'turn_id'), user_id=owner, include_projection=False)
        status['turns'] = [_turn_view(turn)]
        if turn.get('currentAttemptId'):
            status['attempts'] = [_attempt_view(get_attempt(turn['currentAttemptId'], user_id=owner))]
        return {**status, 'next_step': _STATUS_NEXT_STEP}
    status['next_step'] = (_STATUS_NEXT_STEP + ' For older Turns of this lane, call again with '
                           'before_ordinal=window.next_before_ordinal (and its lane_id).')
    return _status_window(cid, owner, arguments, status, lambda text: fits_tool_result_budget(text, model=model))


def control_session(task, scope, arguments, *, acting_principal=None, model_source=None):
    from lib.project_dispatch.delegation import audited_coordinator_control, coordinator_control_record
    rec = coordinator_control_record(task, scope, arguments.get('action'), delegated=acting_principal is not None,
        conversation_id=arguments.get('conversation_id'), turn_id=arguments.get('turn_id'), attempt_id=arguments.get('attempt_id'))
    return audited_coordinator_control(
        rec, lambda: _control_session(task, scope, arguments, acting_principal=acting_principal, model_source=model_source),
        lambda r: {'command_id': r.get('command_id') if isinstance(r, Mapping) else None})


def _control_session(task, scope, arguments, *, acting_principal=None, model_source=None):
    from lib.conversation_sync.execution_identity import restore_execution_identity
    from lib.conversation_sync.runtime import conversation_turn_commands
    from lib.project_dispatch.admission import repository_for, turn_dispatch
    from lib.project_dispatch.delegation import source_for_task, worker_control
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.turn_lifecycle import get_attempt, get_turn
    action = _rb.invoke('domain_batch2_ops', 'validate_control_session_args', arguments=dict(arguments))['action']
    if action == 'set_model':
        from .session_model import set_session_model
        if acting_principal is not None:
            return set_session_model(task, scope, acting_principal, arguments, delegated=True)
        principal = model_source or source_for_task(ProjectDispatchRepository(scope['user_id'], scope['project_path']), task)[0]
        return set_session_model(task, scope, principal, arguments)
    cid, _ = _target(scope, arguments, write=True, reach=None if acting_principal is None else lambda _p: None)
    fields = _rb.invoke('domain_batch2_ops', 'validate_control_session_fields', arguments=dict(arguments), action=action)
    turn_id, attempt_id, key, expected = fields['turn_id'], fields['attempt_id'], fields['key'], fields['expected']
    principal = acting_principal or source_for_task(ProjectDispatchRepository(scope['user_id'], scope['project_path']), task, delegated=True)[0]
    owner = scope['user_id']
    turn = get_turn(cid, turn_id, user_id=owner, include_projection=False)
    attempt = get_attempt(attempt_id, user_id=owner, include_execution_config=True)
    _rb.invoke('domain_batch2_ops', 'validate_control_session_attempt',
        attempt=attempt, conversation_id=cid, turn_id=turn_id, principal_tenant_id=principal.tenant_id)
    config = attempt['config']
    cmd_payload = {'action': 'session_control_command_id', 'owner': int(owner), 'coord_id': scope['conversation_id'],
                   'binding_revision': scope['binding_revision'], 'key': key, 'conversation_id': cid,
                   'turn_id': turn_id, 'attempt_id': attempt_id, 'action_name': action,
                   'expected': expected, 'resume_anchor': arguments.get('resume_anchor')}
    if action == 'follow_up':
        cmd_payload['follow_up_extra_key'] = _instruction(arguments)
        cmd_payload['follow_up_extra_value'] = arguments.get('attachments') or []
    command_id = _rb.call('restart_session', cmd_payload)
    if action == 'follow_up':
        return _follow_up(task, scope, arguments, turn=turn, config=config, command_id=command_id)
    replayed = None
    if turn.get('currentAttemptId') != attempt_id:
        if action in ('stop', 'hold'):
            raise ValueError('The current Attempt changed; read get_conversation_status before acting')
        replayed = get_attempt(turn['currentAttemptId'], user_id=owner)
        if replayed.get('commandId') != command_id:
            raise ValueError('The current Attempt changed; read get_conversation_status before acting')
    trusted = turn_dispatch(cid, turn, config, user_id=owner)
    if trusted is not None:
        if acting_principal is None:
            worker_control(repository_for(trusted.binding), task, trusted.checked(), session=True)
        elif principal.kind != 'user':
            worker_control(repository_for(trusted.binding), task, trusted.checked())
    if action in ('hold', 'resume') and trusted is None:
        raise PermissionError(f'{action} applies to a Worker session a lead dispatched; use stop, continue or checkpoint_resume for any other session')
    if action == 'stop':
        result = (conversation_turn_commands.abort_attempt(attempt_id, owner).value
                  if attempt['status'] in {'pending', 'running'}
                  else {'attemptId': attempt_id, 'status': attempt['status'], 'alreadyTerminal': True})
    elif action == 'hold':
        result = _hold(task, scope, turn, attempt)
    elif action == 'resume' and replayed is not None:
        result = {'turn': turn, 'attempt': replayed, 'idempotentReplay': True}
    else:
        operation, anchor = _held_resume_option(turn) if action == 'resume' else (action, arguments.get('resume_anchor'))
        if trusted is not None:
            target_principal, public_config = trusted.principal, {}
        else:
            target_principal, _ = restore_execution_identity({**config, '_turnOwnerUserId': owner})
            public_config = {k: deepcopy(v) for k, v in config.items() if not k.startswith('_')}
        body = {'commandId': command_id, 'operation': operation, 'expectedProjectionRevision': expected,
                'config': public_config, **({'resumeAnchor': anchor} if anchor is not None else {})}
        result = conversation_turn_commands.create_attempt(
            cid, turn_id, owner, body, request_started_at=time.time(),
            principal=target_principal, trusted_dispatch=trusted).value
    return _rb.invoke('conversations_ext', 'shape_control_session_receipt',
        conversation_id=cid, action_name=action, command_id=command_id, result=result, hold_next_step=_HOLD_NEXT_STEP)


def _hold(task, scope, turn, attempt):
    from lib.conversation_sync.runtime import conversation_turn_commands
    from lib.turn_verdict import LEAD_HOLD
    plan = _rb.invoke('domain_batch2_ops', 'plan_hold_attempt', turn=turn, attempt=attempt, lead_hold_cause=LEAD_HOLD)
    if plan['already_held']:
        return plan['result']
    prov = f'held by project lead conversation {scope["conversation_id"]} (task {task.get("id")}, Turn {task.get("_turnId")})'
    return conversation_turn_commands.hold_project_attempt(attempt['attemptId'], scope['user_id'], provenance=prov).value


def _held_resume_option(turn):
    from lib.turn_verdict import LEAD_HOLD
    res = _rb.invoke('restart_session', 'held_resume_option',
                     turn=dict(turn) if isinstance(turn, Mapping) else turn, lead_hold_cause=LEAD_HOLD)
    return res['operation'], res['payload']


def _instruction(arguments):
    from lib.project_dispatch.repository import CONTRACT
    inst = _text(arguments, 'instruction')
    if len(inst) > CONTRACT['$defs']['request']['properties']['brief']['maxLength']:
        raise ValueError('instruction exceeds the project dispatch brief limit')
    return inst


def _follow_up(task, scope, arguments, *, turn, config, command_id):
    from lib.project_dispatch.admission import repository_for, turn_dispatch
    from lib.project_dispatch.delegation import worker_control
    from lib.project_dispatch.service import FollowUpRefused, ProjectDispatchService
    if arguments.get('resume_anchor') is not None:
        raise ValueError('follow_up takes an instruction, not a resume_anchor')
    trusted = turn_dispatch(turn['conversationId'], turn, config, user_id=scope['user_id'])
    if trusted is None:
        raise FollowUpRefused('follow_up continues a Worker session a Coordinator dispatched; any other session takes its owner\u2019s own messages')
    repo = repository_for(trusted.binding)
    row = repo.read(trusted.binding['assignmentId'])
    worker_control(repo, task, row, session=True)
    if row['grant']['revoked']:
        raise FollowUpRefused('This Worker was cancelled; delegate new work instead of continuing it')
    svc = ProjectDispatchService(repo)
    receipt = {'conversation_id': turn['conversationId'], 'action': 'follow_up', 'command_id': command_id,
               'next_step': 'Poll this assignment_id with wait_s, then review its new result. Acceptance is not completion.'}
    if not svc.continues_in_place(row):
        return {**receipt, **_successor(task, scope, arguments, row, turn, svc)}
    from .lead_attachments import admit
    result = svc.follow_up(row['id'], turn_id=turn['turnId'], attempt_id=arguments['attempt_id'],
        expected_revision=arguments['expected_revision'], instruction=_instruction(arguments),
        command_id=command_id, attachments=admit(task, scope['user_id'], arguments.get('attachments')))
    if result.get('aborted'):
        raise FollowUpRefused('The owner stopped this conversation just now; the follow-up did not start')
    return {**receipt, 'assignment_id': row['id'],
            'turn': _turn_view(result['turn']) if result.get('turn') else None,
            'attempt': _attempt_view(result['attempt']) if result.get('attempt') else None,
            'idempotent_replay': bool(result.get('idempotentReplay'))}


def _successor(task, scope, arguments, row, turn, service):
    from lib.project_dispatch.delegation import successor_brief
    from lib.project_dispatch.publication import delivery_final, delivery_view
    from lib.project_dispatch.repository import CommandReused
    from lib.project_dispatch.service import FollowUpRefused
    from .coordinator_workers import delegate
    ex = row['execution'] or {}
    if ex.get('turnId') != turn['turnId'] or ex.get('attemptId') != arguments['attempt_id']:
        raise FollowUpRefused(f"This Worker session moved on since you read it: its assignment continues from Turn {ex.get('turnId')}. Pin its latest settled Turn.")
    if turn.get('projectionRevision') != arguments['expected_revision']:
        raise FollowUpRefused('The Worker result changed since you read it; read get_conversation_status and pin its current projectionRevision.')
    att = service.attempt_get(ex['attemptId'], user_id=scope['user_id'])
    wg = service.workspace_get or service.repository.get_workspace
    held, unlanded, rework = None, None, (row.get('review') or {}).get('decision') == 'rework'
    if row.get('publication') and not delivery_final(row, att, wg):
        held = (delivery_view(row, att, wg) or {}).get('conflict')
        unlanded = row['publication']['checkpointSha'] if held or rework else None
        if not unlanded:
            raise FollowUpRefused('Its accepted result has not been delivered yet, so a new checkout would miss it. '
                                  'Poll its assignment_id until the delivery is canonical (or held by a conflict, which a follow-up resolves), then follow up.')
    rkey = hashlib.sha256(json.dumps([row['id'], ex['attemptId']]).encode()).hexdigest()
    try:
        worker = delegate(task, scope, {
            'title': 'Follow-up of assignment ' + row['id'],
            'brief': successor_brief(row, _instruction(arguments), held_checkpoint=unlanded),
            **({'rework_of': {'assignmentId': row['id'], 'grantRevision': row['grant']['revision'],
                              'resultRevision': row['review']['resultRevision']}} if rework else {}),
            'idempotency_key': 'follow-up:' + rkey,
            **({'attachments': arguments['attachments']} if arguments.get('attachments') else {}),
        }, create=lambda sc, args: {'conversation_id': turn['conversationId']}, coverage_from=row['id'])
    except CommandReused as reused:
        raise FollowUpRefused(f'This result already continues in assignment {reused.assignment_id} with another instruction; follow up on that session\u2019s latest Turn.') from reused
    return {'assignment_id': worker['assignment_id'], 'continues_assignment': row['id'],
            'dispatch': worker['dispatch'], 'status': worker['status'], 'task_id': worker['task_id'],
            **({'resolves_held_conflict': {'checkpoint_sha': row['publication']['checkpointSha'], 'paths': held['paths']}} if held else {})}


def _set_model_from_context(task, scope, arguments):
    from lib.identity import PrincipalContext
    from lib.project_dispatch.delegation import source_for_task
    from lib.project_dispatch.repository import NonhumanRequest, ProjectDispatchRepository
    from lib.router.owner_delegation import delegated_conversation_control
    principal = PrincipalContext.from_payload(task.get('_principalContext') or {})
    if principal.require_owner() != scope['user_id']:
        raise PermissionError('The task principal belongs to another owner')
    if (task.get('config') or {}).get('planMode'):
        raise PermissionError('Plan mode cannot change a session model')
    if principal.kind == 'user' and task.get('_attended') is not False:
        try:
            source, _, _ = source_for_task(ProjectDispatchRepository(scope['user_id'], scope['project_path']), task)
        except NonhumanRequest:
            pass
        else:
            cross = [False]
            try:
                _target(scope, arguments, write=True, reach=lambda _p: cross.__setitem__(0, True))
            except (PermissionError, ValueError):
                return control_session(task, scope, arguments, model_source=source)
            if not cross[0] and source.kind == 'user':
                return control_session(task, scope, arguments, model_source=source)
    return delegated_conversation_control(task, scope, arguments, control=control_session)


def execute_session_tool(task, scope, name, arguments):
    from lib.conversation_sync.service import ConversationSyncNotFound, ConversationTurnPageStale
    from lib.error_envelope import BadRequest
    from lib.storage.errors import StorageError
    from lib.turn_lifecycle import LaterTurnsRefused, LifecycleConflict, LifecycleNotFound
    try:
        if name == 'get_conversation_status':
            result = inspect_session(scope, arguments, model=task.get('model', ''), task=task)
        elif arguments.get('owner_delegation') is not None:
            from lib.router.owner_delegation import delegated_conversation_control
            result = delegated_conversation_control(task, scope, arguments, control=control_session)
        elif arguments.get('action') == 'set_model':
            result = _set_model_from_context(task, scope, arguments)
        else:
            result = control_session(task, scope, arguments)
    except (PermissionError, ValueError, KeyError, LifecycleNotFound, ConversationSyncNotFound,
            ConversationTurnPageStale, LifecycleConflict, BadRequest, StorageError) as error:
        from .coordinator_tools import failed_result
        res = {'error': str(error), 'code': getattr(error, 'code', 'session_control_refused'),
               'execution_started': getattr(error, 'execution_started', None if name == 'control_conversation' else False),
               'recovery': getattr(error, 'recovery', None) or (
                   'Read get_conversation_status. After an uncertain command ACK, retry unchanged '
                   'arguments with the same idempotency_key; never select a new Attempt silently.')}
        if isinstance(error, LifecycleConflict) and error.turn:
            res['turn'] = _turn_view(error.turn)
        if isinstance(error, LaterTurnsRefused):
            res['later_turns'] = error.later_turns
            res['recovery'] = ('This Turn is not the latest of its lane: regenerating it would discard the later '
                'Turns listed here, and only the owner can approve that in their own UI. A resume operation the '
                'Turn offers (continue, checkpoint_resume) completes it in place and keeps every later Turn; '
                'otherwise act on the latest Turn (follow_up for a Worker you dispatched), or tell the owner which Turn needs their decision.')
        return failed_result(res)
    return json.dumps(result, ensure_ascii=False)
