"""Persistent-colleague messaging over the retained identity and ordinary Swarm (Rust-backed)."""
from __future__ import annotations

import copy
import uuid

from lib.swarm import message_service
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.retained import _reconcile, _repository
from lib.swarm.retained_launch import apply_launch_outcome, classify_launch, launch_lookup
from lib.swarm.retained_repository import RetainedAgentError
from lib.swarm.run_messages import RunMessageError, _check_utf8, _raise_msg_err, validate_message

_msgs = _rust_op("messages")
_life = _rust_op("lifecycle")


def _target(task, args, project_path, *, sending):
    if isinstance(args, dict):
        _check_utf8(args.get('idempotency_key'), 'message_invalid_identity', 'idempotency_key must be valid UTF-8')
        _check_utf8(args.get('content'), 'message_invalid_content', 'Message is not valid UTF-8 text')
    else:
        _raise_msg_err(_msgs("validate_retained_message_args", args=None, sending=sending, is_worker=False))
    from lib.swarm.team_messages import worker_binding
    is_worker = worker_binding(task) is not None
    if not is_worker:
        message_service._caller(task)
    res = _msgs("validate_retained_message_args", args=args, sending=sending, is_worker=is_worker)
    _raise_msg_err(res)
    agent_id, op_key, requested_scope = res["agent_id"], res["scope"], res["extra"]
    try:
        repository, scope = _repository(task, project_path=project_path, requested_scope=requested_scope)
        found = repository.get(scope, agent_id)
    except RetainedAgentError as error:
        raise RunMessageError('message_identity_unavailable', str(error)) from error
    if found is None:
        raise RunMessageError('message_identity_unavailable', 'No owned colleague exists in the current scope')
    return repository, scope, agent_id, op_key, found[0]


def _scope_name(scope):
    return 'project' if scope.startswith('p:') else 'conversation'


def _caller_active(task, abort_check=None):
    if (task.get('aborted') or (task.get('abort_event') is not None and task['abort_event'].is_set())
            or (abort_check is not None and abort_check())):
        raise RunMessageError('message_caller_stopped', 'The current caller is stopped; no work was authorized')


def _validate_conversation(task, project_path):
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.repository import ConversationRepository
    owner, _, conv_id = message_service._caller(task)
    if not conv_id:
        raise RunMessageError('message_scope_unavailable', 'Stable messaging requires an owned conversation')
    conv = ConversationRepository().get(conv_id, user_id=owner, include_messages=False)
    settings = conv.metadata.get('settings') if conv is not None else None
    if (not isinstance(settings, dict) or settings.get('archived') or settings.get('readOnly')
            or normalize_project_path(settings.get('projectPath') or '') != normalize_project_path(project_path)):
        raise RunMessageError('message_scope_unavailable', 'Current conversation/project scope is unavailable')


def _owned_session(repository, assignment, agent_id, scope):
    from lib.swarm.persistence import load_session
    row = load_session(assignment['swarm_key'], required=True)
    child = _msgs(
        "check_retained_owned_session", session=row, user_id=repository.user_id,
        tenant_id=repository.tenant_id, scope=scope, retained_agent_id=agent_id,
        child_agent_id=str(assignment.get('agent_id') or ''),
        swarm_run_id=str(assignment.get('swarm_run_id') or ''),
        conversation_id=str(assignment.get('conversation_id') or ''),
    )
    return row if child is not None else None


def _receipt(agent_id, scope, operation, *, state, launch=None, mailbox=None):
    return _msgs("build_retained_receipt", agent_id=agent_id, scope=scope, operation=operation,
                 state=state, launch=launch, mailbox=mailbox)


def _unknown():
    raise RunMessageError(
        'message_activation_unknown',
        'This message is pinned to its original assignment; execution/submission is not yet proved. '
        'Inspect get_agent_messages with the same stable identity and idempotency_key. Do not launch a replacement.',
        submission_state='unknown',
    )


def _observe(task, repository, scope, agent_id, operation, *, raise_failed=True):
    if operation.get('outcome') is not None:
        outcome = copy.deepcopy(operation['outcome'])
        if raise_failed and outcome.get('status') == 'error':
            raise RunMessageError(outcome['code'], outcome.get('message') or 'Message was rejected',
                                  submission_state=outcome.get('submission_state', 'unknown'))
        if operation['mode'] != 'active_run' or outcome.get('status') == 'error':
            return outcome
    assignment = operation['assignment']
    if operation['mode'] == 'active_run':
        req = {'agent_id': assignment['agent_id'], 'swarm_run_id': assignment['swarm_run_id'],
               'content': operation['request']['content'], 'kind': operation['request']['kind'],
               'idempotency_key': operation['message_id']}
        try:
            mailbox = message_service.existing_receipt({**task, 'convId': assignment['conversation_id']}, req)
        except RunMessageError:
            if operation.get('outcome') is not None:
                return copy.deepcopy(operation['outcome'])
            _unknown()
        if mailbox is not None:
            return _receipt(agent_id, scope, operation, state=mailbox['state'], mailbox=mailbox)
    else:
        val = repository.get(scope, agent_id)
        witness = _msgs("retained_msg_resolve_witness", current=val[0] if val else {}, operation=operation)
        operation, assignment = witness["operation"], witness["assignment"]
        if witness["proved"] or _owned_session(repository, assignment, agent_id, scope) is not None:
            return _receipt(agent_id, scope, operation, state='turn_started')
    _unknown()


def _save_outcome(repository, scope, agent_id, op_key, outcome, *, release=False):
    return repository.change(
        scope, agent_id,
        lambda v: _msgs("retained_msg_save_outcome", value=v, op_key=op_key, outcome=outcome, release=bool(release)),
    )['message_dispatches'][op_key]['outcome']


def send(task: dict, args: dict, *, cfg: dict, all_tools: list, project_path: str,
         on_event=None, abort_check=None) -> dict:
    repository, scope, agent_id, op_key, value = _target(task, args, project_path, sending=True)
    content, kind, intent = args.get('content'), args.get('kind', 'reference'), args.get('intent', 'message')
    validate_message(content=content, kind=kind, key=args['idempotency_key'])
    if not isinstance(intent, str) or intent not in ('message', 'resume'):
        raise RunMessageError('message_invalid_arguments', 'intent must be message or resume')
    _caller_active(task, abort_check)
    _validate_conversation(task, project_path)
    request = {'content': content, 'kind': kind, 'intent': intent}
    existing = (value.get('message_dispatches') or {}).get(op_key)
    if existing is not None:
        if existing['request'] != request:
            raise RunMessageError('message_idempotency_conflict',
                                  'The same idempotency_key has different content, kind or intent')
        return _observe(task, repository, scope, agent_id, existing)
    value = _reconcile(repository, scope, value)
    from lib.swarm.integration import get_active_session, swarm_key_for
    swarm_key = swarm_key_for(task)
    session = get_active_session(swarm_key)
    session_id = session.task_id if session is not None and not session.is_terminated else task['id']
    claim_id, run_id = uuid.uuid4().hex, uuid.uuid4().hex[:16]

    def reserve(current):
        _caller_active(task, abort_check)
        common = dict(current=current, op_key=op_key, request=request, claim_id=claim_id,
                      run_id=run_id, session_id=session_id, conv_id=str(task['convId']),
                      swarm_key=swarm_key, scope=scope, agent_id=agent_id)
        res = _msgs("retained_msg_reserve", owned_session=None, has_checked_session=False, **common)
        if res.get("need_owned_session"):
            row = _owned_session(repository, res["assignment"], agent_id, scope)
            res = _msgs("retained_msg_reserve", owned_session=row, has_checked_session=True, **common)
        _raise_msg_err(res)
        return res["value"]

    try:
        reserved = repository.change(scope, agent_id, reserve)
    except RetainedAgentError as error:
        raise RunMessageError('message_identity_unavailable', str(error)) from error
    operation = reserved['message_dispatches'][op_key]
    if operation['claim_id'] != claim_id:
        return _observe(task, repository, scope, agent_id, operation)
    try:
        _caller_active(task, abort_check)
        _validate_conversation(task, project_path)
        assignment = operation['assignment']
        if operation['mode'] == 'active_run':
            mailbox = message_service.send(
                {**task, 'convId': assignment['conversation_id']},
                {'agent_id': assignment['agent_id'], 'swarm_run_id': assignment['swarm_run_id'],
                 'content': content, 'kind': kind, 'idempotency_key': operation['message_id']},
                get_active_session(assignment['swarm_key']),
                abort_check=lambda: (_caller_active(task, abort_check) or False),
            )
            return _save_outcome(repository, scope, agent_id, op_key,
                                 _receipt(agent_id, scope, operation, state=mailbox['state'], mailbox=mailbox))
        from lib.swarm.integration import execute_swarm_tool
        try:
            launched = execute_swarm_tool(
                'spawn_agents', {'agents': [{'id': assignment['agent_id'], 'role': reserved['role'],
                                             'objective': content, 'max_retries': 0}]},
                task, cfg=cfg, all_tools=all_tools, project_path=project_path,
                on_event=on_event, abort_check=abort_check,
                retained_binding={'scope': scope, 'agent_id': agent_id, 'run_id': assignment['agent_id']},
            )
        except Exception as error:
            raise RunMessageError('message_activation_unknown',
                                  'Ordinary launch did not return an authoritative receipt',
                                  submission_state='unknown') from error
        launch = classify_launch(launched, run_id=assignment['agent_id'],
                                 swarm_key=assignment['swarm_key'], conversation_id=assignment['conversation_id'])
        handle = launch.handle
        lookup = launch_lookup(run_id=assignment['agent_id'], swarm_key=assignment['swarm_key'],
                               session_id=assignment['swarm_run_id'], handle=handle)
        operation = copy.deepcopy(operation)
        operation['launch_lookup'] = lookup
        if launch.state == 'accepted':
            operation['assignment']['swarm_run_id'] = handle['swarm_run_id']

        def record_launch(current):
            dispatches = copy.deepcopy(current.get('message_dispatches') or {})
            dispatches[op_key]['launch_lookup'] = lookup
            if launch.state == 'accepted':
                dispatches[op_key]['assignment'] = operation['assignment']
            current['message_dispatches'] = dispatches
            return current if launch.state == 'rejected' else apply_launch_outcome(
                current, run_id=assignment['agent_id'], generation=operation['generation'], outcome=launch)

        repository.change(scope, agent_id, record_launch)
        if launch.state == 'accepted':
            compact = _msgs("retained_msg_compact_launch", handle=handle,
                            child_agent_id=str(operation['assignment']['agent_id']))
            return _save_outcome(repository, scope, agent_id, op_key,
                                 _receipt(agent_id, scope, operation, state='turn_started', launch=compact))
        if launch.state == 'rejected':
            _save_outcome(repository, scope, agent_id, op_key, {**handle, 'submission_state': 'rejected'}, release=True)
            raise RunMessageError(handle['code'], handle.get('message') or 'Launch rejected')
        _unknown()
    except RunMessageError as error:
        if error.submission_state != 'rejected':
            raise
        outcome = {'status': 'error', 'code': error.code, 'retryable': False, 'message': str(error),
                   'submission_state': 'rejected',
                   'next_action': 'Inspect the original message; use a new key only for a new authorized message.'}
        _save_outcome(repository, scope, agent_id, op_key, outcome, release=operation['mode'] == 'fresh_turn')
        raise
    except Exception as error:
        raise RunMessageError('message_submission_unknown',
                              'Could not persist the final message outcome; inspect the same key and pinned assignment',
                              submission_state='unknown') from error


def read(task: dict, args: dict, *, project_path: str) -> dict:
    repository, scope, agent_id, op_key, value = _target(task, args, project_path, sending=False)
    _validate_conversation(task, project_path)
    operation = (value.get('message_dispatches') or {}).get(op_key)
    if operation is None:
        raise RunMessageError('message_not_found', 'No message matches this stable identity and idempotency_key')
    try:
        outcome = _observe(task, repository, scope, agent_id, operation, raise_failed=False)
    except RunMessageError as error:
        if error.submission_state != 'unknown':
            raise
        outcome = {
            'status': 'error', 'code': error.code, 'message': str(error), 'submission_state': 'unknown',
            'launch_lookup': operation.get('launch_lookup') or {},
            'assignment': {k: operation['assignment'][k] for k in ('agent_id', 'swarm_run_id', 'conversation_id')},
        }
    return _life("build_retained_read_result", outcome=outcome, agent_id=agent_id, operation=operation)
