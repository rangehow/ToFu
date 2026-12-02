"""Persistent-colleague messaging over the retained identity and ordinary Swarm (Rust-backed)."""
from __future__ import annotations

import copy
import uuid

from lib.swarm import message_service
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.retained import _reconcile, _repository
from lib.swarm.retained_launch import apply_launch_outcome, classify_launch, launch_lookup
from lib.swarm.retained_repository import RetainedAgentError
from lib.swarm.run_messages import RunMessageError, _raise_msg_err, validate_message

_msgs = _rust_op("messages")


def _target(task, args, project_path, *, sending):
    if isinstance(args, dict) and isinstance(args.get('idempotency_key'), str):
        try:
            args['idempotency_key'].encode('utf-8')
        except UnicodeEncodeError as error:
            raise RunMessageError('message_invalid_identity', 'idempotency_key must be valid UTF-8') from error
    if isinstance(args, dict) and isinstance(args.get('content'), str):
        try:
            args['content'].encode('utf-8')
        except UnicodeEncodeError as error:
            raise RunMessageError('message_invalid_content', 'Message is not valid UTF-8 text') from error
    from lib.swarm.team_messages import worker_binding
    # Check unknown fields before worker_binding so callers see argument errors first, matching original order.
    if not isinstance(args, dict):
        _raise_msg_err(_msgs("validate_retained_message_args", args=None, sending=sending, is_worker=False))
    is_worker = worker_binding(task) is not None
    if not is_worker:
        message_service._caller(task)
    res = _msgs("validate_retained_message_args", args=args, sending=sending, is_worker=is_worker)
    _raise_msg_err(res)
    agent_id = res["agent_id"]
    op_key = res["scope"]
    requested_scope = res["extra"]
    try:
        repository, scope = _repository(task, project_path=project_path,
                                       requested_scope=requested_scope)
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
        "check_retained_owned_session",
        session=row,
        user_id=repository.user_id,
        tenant_id=repository.tenant_id,
        scope=scope,
        retained_agent_id=agent_id,
        child_agent_id=str(assignment.get('agent_id') or ''),
        swarm_run_id=str(assignment.get('swarm_run_id') or ''),
        conversation_id=str(assignment.get('conversation_id') or ''),
    )
    return row if child is not None else None


def _receipt(agent_id, scope, operation, *, state, launch=None, mailbox=None):
    return _msgs(
        "build_retained_receipt",
        agent_id=agent_id,
        scope=scope,
        operation=operation,
        state=state,
        launch=launch,
        mailbox=mailbox,
    )


def _unknown():
    raise RunMessageError('message_activation_unknown',
        'This message is pinned to its original assignment; execution/submission is not yet proved. '
        'Inspect get_agent_messages with the same stable identity and idempotency_key. Do not launch a replacement.',
        submission_state='unknown')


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
        request = {'agent_id': assignment['agent_id'], 'swarm_run_id': assignment['swarm_run_id'],
                   'content': operation['request']['content'], 'kind': operation['request']['kind'],
                   'idempotency_key': operation['message_id']}
        original_task = {**task, 'convId': assignment['conversation_id']}
        try:
            mailbox = message_service.existing_receipt(original_task, request)
        except RunMessageError:
            if operation.get('outcome') is not None:
                return copy.deepcopy(operation['outcome'])
            _unknown()
        if mailbox is not None:
            return _receipt(agent_id, scope, operation, state=mailbox['state'], mailbox=mailbox)
    else:
        value = repository.get(scope, agent_id)
        current = value[0] if value else {}
        witness = _msgs("retained_msg_resolve_witness", current=current, operation=operation)
        operation = witness["operation"]
        assignment = witness["assignment"]
        proved = bool(witness["proved"])
        if not proved:
            proved = _owned_session(repository, assignment, agent_id, scope) is not None
        if proved:
            return _receipt(agent_id, scope, operation, state='turn_started')
    _unknown()


def _save_outcome(repository, scope, agent_id, op_key, outcome, *, release=False):
    return repository.change(
        scope, agent_id,
        lambda value: _msgs(
            "retained_msg_save_outcome",
            value=value, op_key=op_key, outcome=outcome, release=bool(release),
        ),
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
            raise RunMessageError('message_idempotency_conflict', 'The same idempotency_key has different content, kind or intent')
        return _observe(task, repository, scope, agent_id, existing)
    value = _reconcile(repository, scope, value)
    from lib.swarm.integration import get_active_session, swarm_key_for
    swarm_key = swarm_key_for(task)
    session = get_active_session(swarm_key)
    session_id = session.task_id if session is not None and not session.is_terminated else task['id']
    claim_id = uuid.uuid4().hex
    run_id = uuid.uuid4().hex[:16]

    def reserve(current):
        _caller_active(task, abort_check)
        res = _msgs(
            "retained_msg_reserve",
            current=current, op_key=op_key, request=request, claim_id=claim_id,
            run_id=run_id, session_id=session_id, conv_id=str(task['convId']),
            swarm_key=swarm_key, scope=scope, agent_id=agent_id,
            owned_session=None, has_checked_session=False,
        )
        if res.get("need_owned_session"):
            row = _owned_session(repository, res["assignment"], agent_id, scope)
            res = _msgs(
                "retained_msg_reserve",
                current=current, op_key=op_key, request=request, claim_id=claim_id,
                run_id=run_id, session_id=session_id, conv_id=str(task['convId']),
                swarm_key=swarm_key, scope=scope, agent_id=agent_id,
                owned_session=row, has_checked_session=True,
            )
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
        if operation['mode'] == 'active_run':
            assignment = operation['assignment']
            mailbox = message_service.send({**task, 'convId': assignment['conversation_id']}, {
                'agent_id': assignment['agent_id'], 'swarm_run_id': assignment['swarm_run_id'],
                'content': content, 'kind': kind, 'idempotency_key': operation['message_id'],
            }, get_active_session(assignment['swarm_key']), abort_check=lambda: (
                _caller_active(task, abort_check) or False))
            outcome = _receipt(agent_id, scope, operation, state=mailbox['state'], mailbox=mailbox)
            return _save_outcome(repository, scope, agent_id, op_key, outcome)
        from lib.swarm.integration import execute_swarm_tool
        try:
            launched = execute_swarm_tool('spawn_agents', {'agents': [{
                'id': operation['assignment']['agent_id'], 'role': reserved['role'],
                'objective': content, 'max_retries': 0,
            }]}, task, cfg=cfg, all_tools=all_tools, project_path=project_path,
                on_event=on_event, abort_check=abort_check,
                retained_binding={'scope': scope, 'agent_id': agent_id,
                                  'run_id': operation['assignment']['agent_id']})
        except Exception as error:
            raise RunMessageError('message_activation_unknown',
                                  'Ordinary launch did not return an authoritative receipt',
                                  submission_state='unknown') from error
        assignment = operation['assignment']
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
            if launch.state == 'rejected':
                return current
            return apply_launch_outcome(current, run_id=assignment['agent_id'],
                generation=operation['generation'], outcome=launch)

        repository.change(scope, agent_id, record_launch)
        if launch.state == 'accepted':
            compact_launch = _msgs(
                "retained_msg_compact_launch",
                handle=handle,
                child_agent_id=str(operation['assignment']['agent_id']),
            )
            outcome = _receipt(agent_id, scope, operation, state='turn_started', launch=compact_launch)
            return _save_outcome(repository, scope, agent_id, op_key, outcome)
        if launch.state == 'rejected':
            outcome = {**handle, 'submission_state': 'rejected'}
            _save_outcome(repository, scope, agent_id, op_key, outcome, release=True)
            raise RunMessageError(handle['code'], handle.get('message') or 'Launch rejected')
        _unknown()
    except RunMessageError as error:
        if error.submission_state != 'rejected':
            raise
        outcome = {'status': 'error', 'code': error.code, 'retryable': False,
                   'message': str(error), 'submission_state': 'rejected',
                   'next_action': 'Inspect the original message; use a new key only for a new authorized message.'}
        _save_outcome(repository, scope, agent_id, op_key, outcome,
                      release=operation['mode'] == 'fresh_turn')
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
        outcome = {'status': 'error', 'code': error.code, 'message': str(error),
                   'submission_state': 'unknown', 'launch_lookup': operation.get('launch_lookup') or {},
                   'assignment': {
                       key: operation['assignment'][key] for key in (
                           'agent_id', 'swarm_run_id', 'conversation_id')}}
    return {**outcome, 'retained_agent_id': agent_id, 'message_id': operation['message_id'],
            'content': operation['request']['content'], 'kind': operation['request']['kind'],
            'intent': operation['request']['intent']}
