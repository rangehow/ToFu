"""Model-facing run messages (Rust-backed argument validation & read projection)."""
from __future__ import annotations

from collections.abc import Callable

from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.message_contract import NAMESPACE
from lib.swarm.run_messages import (
    RunMessageError, RunMessageRepository, _raise_msg_err, binding_for, mailbox_key,
    validate_message, validate_target,
)
from lib.tasks_pkg.manager import task_user_id

_msgs = _rust_op("messages")


def _caller(task: dict) -> tuple[int, str, str]:
    from lib.swarm.team_messages import worker_binding
    worker = worker_binding(task)
    if not isinstance(task.get('id'), str) or not task['id']:
        raise RunMessageError('message_forbidden', 'A current parent task identity is required')
    if (task.get('_transientRuntime') and worker is None) or task.get('_invocationStorageFree'):
        raise RunMessageError('durable_storage_required', 'Messaging requires durable application storage')
    try:
        owner = task_user_id(task)
    except (ValueError, PermissionError) as error:
        raise RunMessageError('message_forbidden', 'The current caller identity is invalid') from error
    return owner, str(task.get('_tenant_id') or ''), str(worker['conversationId'] if worker else task.get('convId') or '')


def _arguments(args: dict, *, sending: bool) -> tuple[str, str]:
    if not isinstance(args, dict):
        _raise_msg_err(_msgs("validate_message_service_args", args=None, sending=sending))
    # Only agent_id, swarm_run_id and key names are checked here; content/idempotency_key
    # may hold invalid UTF-8 surrogates validated subsequently by validate_message.
    wire_args: dict = {}
    for k, v in args.items():
        if k in ('agent_id', 'swarm_run_id'):
            if isinstance(v, str):
                try:
                    v.encode('utf-8')
                except UnicodeEncodeError as error:
                    raise RunMessageError('message_invalid_identity', f'{k} is required') from error
            wire_args[k] = v if isinstance(v, str) else None
        else:
            wire_args[k] = None
    res = _msgs("validate_message_service_args", args=wire_args, sending=sending)
    _raise_msg_err(res)
    return res["agent_id"], res["run_id"]


def existing_receipt(task: dict, args: dict) -> dict | None:
    """An exact durable retry is evidence lookup, not another execution."""
    owner, tenant, conversation_id = _caller(task)
    agent_id, run_id = _arguments(args, sending=True)
    validate_message(content=args.get('content'), kind=args.get('kind', 'reference'),
                     key=args.get('idempotency_key'))
    key = mailbox_key(owner, tenant, conversation_id, run_id, agent_id)
    from lib.swarm.team_messages import message_key
    message_id = _msgs("uuid5_url", name=key + ':' + message_key(task, args['idempotency_key']))
    try:
        history = read(task, {'agent_id': agent_id, 'swarm_run_id': run_id,
                              'message_id': message_id})
    except RunMessageError as error:
        if error.code not in {'message_run_not_found', 'message_not_found'}:
            raise
        return None
    item = history['messages'][0]
    if item['content'] != args['content'] or item['kind'] != args.get('kind', 'reference'):
        raise RunMessageError('message_idempotency_conflict', 'The same idempotency_key has different content')
    return {'agent_id': agent_id, 'swarm_run_id': run_id, 'message_id': message_id,
            'state': item['state'], 'kind': item['kind'], 'contentChars': item['contentChars'],
            'execution_started': False}


def send(task: dict, args: dict, session, *,
         abort_check: Callable[[], bool] | None = None) -> dict:
    owner, tenant, conversation_id = _caller(task)
    agent_id, run_id = _arguments(args, sending=True)
    def caller_active():
        if (task.get('aborted')
                or (task.get('abort_event') is not None and task['abort_event'].is_set())
                or (abort_check is not None and abort_check())):
            raise RunMessageError('message_run_ended', 'The current caller is stopped; sending cannot wake it')
    caller_active()
    prior = existing_receipt(task, args)
    if prior is not None:
        return prior
    from lib.swarm.team_messages import coordinator_binding, message_key, validate_worker
    worker = validate_worker(task, run_id, session)
    if (session is None or session.task_id != run_id or session.user_id != owner
            or session.conv_id != conversation_id
            or str(session._parent_task_proxy.get('_tenant_id') or '') != tenant
            or (not conversation_id and not worker and task['id'] != run_id)):
        raise RunMessageError('message_run_not_found', 'No owned current run matches this exact handle')
    if callable(getattr(session, 'abort_check', None)) and session.abort_check():
        raise RunMessageError('message_run_ended', 'Execution cancellation authority rejected this run')
    if task.get('aborted') or session.is_terminated or session._aborted or session._restart_suspended:
        raise RunMessageError('message_run_ended', 'The run is stopped, suspended or ended; sending cannot wake it')
    with session._lock:
        spec = next((item for item in session.specs if item.id == agent_id), None)
        terminal = agent_id in session._results_by_id
        agent = getattr(session, '_agents', {}).get(agent_id)
        child = getattr(agent, '_child', None)
        if child is not None and (child.get('aborted') or
                (child.get('abort_event') is not None and child['abort_event'].is_set())):
            terminal = True
    coordinator = worker is not None and agent_id == run_id
    if coordinator:
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        parent = chat_task_runtime.get(run_id)
        if parent is None or parent.get('status') not in {'running', 'pending'} or parent.get('aborted'):
            raise RunMessageError('message_target_not_active', 'Coordinator is not running; messages cannot wake it')
    if (spec is None and not coordinator) or terminal:
        raise RunMessageError('message_target_not_active', 'Target is absent or already settled; use a new explicit assignment')
    binding = (coordinator_binding(session) if coordinator else
               binding_for(session._parent_task_proxy, spec, session.inbox_key, run_id=session.task_id))
    validate_target(binding)
    repository = RunMessageRepository(binding, checkpoint_writer_epoch=getattr(session, '_checkpoint_writer_epoch', 0))
    def active():
        validate_target(binding)
        caller_active()
        validate_worker(task, run_id, session)
        if coordinator and (parent.get('aborted') or parent.get('status') not in {'running', 'pending'}):
            raise RunMessageError('message_run_ended', 'Coordinator stopped during submission')
        if ((callable(getattr(session, 'abort_check', None)) and session.abort_check())
                or session.is_terminated or session._aborted or session._restart_suspended):
            raise RunMessageError('message_run_ended', 'Target run stopped during submission')
        with session._lock:
            ended = agent_id in session._results_by_id
            live_agent = getattr(session, '_agents', {}).get(agent_id)
            live_child = getattr(live_agent, '_child', None)
            stopped = live_child is not None and (
                live_child.get('aborted')
                or (live_child.get('abort_event') is not None
                    and live_child['abort_event'].is_set()))
        if ended or stopped:
            raise RunMessageError('message_run_ended', 'Child settled or was stopped during submission')
    item = repository.submit(
        content=args.get('content'), kind=args.get('kind', 'reference'),
        key=message_key(task, args.get('idempotency_key')), sender_task_id=task['id'], before_commit=active)
    saved_receipt = None
    try:
        saved_receipt = {
            'agent_id': agent_id, 'swarm_run_id': run_id, 'message_id': item['id'],
            'state': item['state'], 'kind': item['kind'], 'contentChars': len(item['content']),
            'execution_started': False,
        }
        active()
    except Exception as error:
        if saved_receipt is not None:
            return saved_receipt
        raise RunMessageError('message_submission_unknown', 'Reconcile the exact message receipt',
                              submission_state='unknown') from error
    return saved_receipt


def _uncreated_mailbox_binding(task: dict, agent_id: str, run_id: str,
                               worker: dict | None) -> dict:
    from types import SimpleNamespace
    from lib.swarm.integration import _get_session
    from lib.swarm.persistence import load_session
    from lib.swarm.types import SubTaskSpec

    owner, tenant, conversation_id = _caller(task)
    key = worker['swarmKey'] if worker else (conversation_id or task['id'])
    session = _get_session(key)
    if (session is not None and session.task_id == run_id
            and session.user_id == owner and session.conv_id == conversation_id
            and str(session._parent_task_proxy.get('_tenant_id') or '') == tenant):
        with session._lock:
            spec = next((item for item in session.specs if item.id == agent_id), None)
        parent = session._parent_task_proxy
    else:
        row = load_session(key, required=True, include_agents=False)
        chk = _msgs(
            "msg_service_validate_uncreated_session",
            row=row, run_id=run_id, conversation_id=conversation_id,
            owner=owner, tenant=tenant, agent_id=agent_id,
        )
        _raise_msg_err(chk)
        saved_spec = chk.get("saved_spec")
        spec = SubTaskSpec.from_dict(saved_spec) if saved_spec is not None else None
        parent = {'id': run_id, 'convId': conversation_id, '_userId': owner,
                  '_tenant_id': tenant, 'config': chk["parent_cfg"]}
    if agent_id == run_id:
        spec = SimpleNamespace(id=run_id, retained_agent_id='', retained_run_id='', retained_scope='')
    if spec is None:
        raise RunMessageError('message_run_not_found', 'No recipient in the owned original run matches this exact handle')
    return binding_for(parent, spec, key, run_id=run_id)


def read(task: dict, args: dict) -> dict:
    owner, tenant, conversation_id = _caller(task)
    agent_id, run_id = _arguments(args, sending=False)
    from lib.swarm.team_messages import validate_worker
    worker = validate_worker(task, run_id)
    if not conversation_id and not worker and task['id'] != run_id:
        raise RunMessageError('message_forbidden', 'Unbound runs are visible only to their spawning task')
    from lib.storage import get_storage_client
    row = get_storage_client().query('record.get', {
        'namespace': NAMESPACE, 'key': mailbox_key(owner, tenant, conversation_id, run_id, agent_id)})
    payload = row.get('value') if isinstance(row, dict) else None
    binding = payload.get('binding') if isinstance(payload, dict) else None
    if row is None:
        binding = _uncreated_mailbox_binding(task, agent_id, run_id, worker)
    elif not isinstance(binding, dict):
        from lib.storage.errors import StorageError
        raise StorageError('database_integrity', 'Invalid run message mailbox')
    if (binding.get('owner'), binding.get('tenant'), binding.get('conversationId'),
            binding.get('swarmRunId'), binding.get('agentId')) != (owner, tenant, conversation_id, run_id, agent_id):
        raise RunMessageError('message_forbidden', 'Mailbox ownership does not match')
    validate_target(binding, active_retained=False)
    repository = RunMessageRepository(binding)
    from lib.swarm.persistence import load_session
    execution = load_session(binding['swarmKey'], required=True, agent_id=agent_id)
    ended = bool(_msgs(
        "msg_service_execution_ended",
        execution=execution, run_id=run_id, agent_id=agent_id,
    ))
    if agent_id == run_id:
        from lib.swarm.team_messages import validate_coordinator
        try:
            validate_coordinator(binding)
            ended = False
        except RunMessageError:
            ended = True
    value, _ = repository.load()
    res = _msgs(
        "format_message_service_read",
        value=value,
        agent_id=agent_id,
        run_id=run_id,
        ended=ended,
        message_id=args.get('message_id'),
    )
    _raise_msg_err(res)
    return res["result"]
