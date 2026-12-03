"""lib/swarm/persistence.py — Durable, DB-backed swarm session/agent state (Rust-backed)."""

from __future__ import annotations

import uuid

from lib.identity import require_user_id
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.persistence_contract import (
    SWARM_CONTINUE_REBIND_MODE, SWARM_DELETE_EXACT_OPERATION, SWARM_LIFECYCLE_GET_OPERATION,
    SWARM_RUN_RESULT_FORMAT, SWARM_RUN_RESULT_NAMESPACE, swarm_archive_result, swarm_run_result_key,  # noqa: F401
)
from lib.timeutil import now_ms

logger = get_logger(__name__)
_exec_rust = _rust_op("execution")
_life_rust = _rust_op("lifecycle")
_now_ms = now_ms


def _storage(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _command(operation: str, payload: dict, *, task: dict | None = None, cancellable: bool = True) -> dict:
    command_id = f'{operation}:{uuid.uuid4().hex}'
    if task is None:
        return _storage(write=True).command(operation, payload, command_id)
    from lib.storage.protocol import FrozenPayload
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    frozen = FrozenPayload(payload)
    return wait_for_persistence(
        task, lambda: _storage(write=True).command(operation, frozen, command_id),
        label=operation, cancellable=cancellable)


def uses_sql_lifecycle() -> bool:
    from lib.storage.client import StorageClient
    from lib.storage.errors import StorageError
    try:
        return isinstance(_storage(), StorageClient)
    except StorageError:
        from lib.storage import storage_status
        if storage_status().get('backend') == 'tofudb':
            return True
        raise


def exact_run_fields(run_id: str) -> dict:
    return {'run_id': run_id} if run_id and uses_sql_lifecycle() else {}


def _checkpoint_writer_fields(run_id: str, checkpoint_writer_epoch: int) -> dict:
    fields = exact_run_fields(run_id)
    if fields:
        fields['checkpoint_writer_epoch'] = checkpoint_writer_epoch
    return fields


def run_identity(swarm_key: str, row: dict) -> dict:
    from lib.conversations.project_identity import normalize_project_path
    config = row['config']
    parent = config.get('parent_cfg') or {}
    owner = require_user_id(config.get('user_id'), context='swarm lifecycle')
    norm_path = normalize_project_path(
        parent.get('canonicalProjectPath') or parent.get('projectPath') or config.get('project_path') or '')
    return _life_rust("build_run_identity", swarm_key=swarm_key, row=row,
                      owner_id=owner, normalized_project_path=norm_path)


def read_lifecycle(identity: dict) -> dict | None:
    return _storage().query(SWARM_LIFECYCLE_GET_OPERATION, identity)


def admit_handoff(identity: dict, *, caller_task_id: str, turn_id: str | None,
                  attempt_id: str | None, stage: str, continue_binding: bool = False,
                  checkpoint_writer_epoch: int = 0) -> None:
    payload = _life_rust(
        "build_admit_handoff_payload", identity=identity, caller_task_id=caller_task_id,
        turn_id=turn_id, attempt_id=attempt_id, stage=stage,
        continue_binding=bool(continue_binding), checkpoint_writer_epoch=int(checkpoint_writer_epoch),
    )
    if _command('swarm.session.save', payload) != {'admitted': True}:
        from lib.storage.errors import StorageError
        raise StorageError('database_protocol_error', 'Swarm handoff not acknowledged')


def rebind_continue(identity: dict, snapshot: dict, config: dict, task: dict, *,
                    activation_failed: bool = False, unbound_only: bool = False) -> int | None:
    from lib.storage.errors import StorageError
    caller = task['config']
    payload = _life_rust(
        "build_rebind_continue_payload", identity=identity, save_mode=SWARM_CONTINUE_REBIND_MODE,
        expected_updated_at=snapshot['updated_at'], config=config, caller_task_id=task['id'],
        turn_id=caller['_turnId'], attempt_id=caller['_attemptId'],
        activation_failed=bool(activation_failed), unbound_only=bool(unbound_only),
    )
    result = _command('swarm.session.save', payload, task=task)
    chk = _life_rust("validate_rebind_continue_response", result=result, activation_failed=bool(activation_failed))
    if not chk.get("ok"):
        raise StorageError('database_protocol_error', chk.get("message") or 'Swarm Continue rebind not acknowledged')
    return chk["epoch"]


def has_committed_stop(*, run_id: str, owner_id: int) -> bool:
    if not uses_sql_lifecycle():
        return False
    return _storage().query(SWARM_LIFECYCLE_GET_OPERATION,
                            {'run_id': run_id, 'owner_id': owner_id}) == {'disposition': 'stop'}


def save_session(swarm_key: str, *, conv_id: str, task_id: str, specs: list, config: dict,
                 status: str = 'running', required: bool = False, save_mode: str | None = None,
                 task: dict | None = None, checkpoint_writer_epoch: int = 0) -> None:
    if not swarm_key:
        return
    try:
        response = _command('swarm.session.save', {
            'swarm_key': swarm_key, 'conv_id': conv_id, 'task_id': task_id,
            'status': status, 'specs': specs, 'config': config, 'now_ms': _now_ms(),
            **({'save_mode': save_mode} if save_mode is not None else {}),
            **({'checkpoint_writer_epoch': checkpoint_writer_epoch} if checkpoint_writer_epoch else {}),
        }, task=task)
        if required and (not isinstance(response, dict) or response.get('saved') is not True):
            from lib.storage.errors import StorageError
            raise StorageError('database_protocol_error', 'Swarm session save not acknowledged')
    except Exception as e:
        logger.error('[SwarmPersist] save_session(%s) FAILED: %s', swarm_key, e, exc_info=True)
        if required:
            raise


def mark_session_terminated(swarm_key: str, *, run_id: str = '', checkpoint_writer_epoch: int = 0) -> None:
    if not swarm_key:
        return
    try:
        _command('swarm.session.terminate', {
            'swarm_key': swarm_key, 'now_ms': _now_ms(),
            **_checkpoint_writer_fields(run_id, checkpoint_writer_epoch),
        })
    except Exception as e:
        logger.warning('[SwarmPersist] mark_session_terminated(%s) failed: %s', swarm_key, e)


def quarantine_ownerless_session(swarm_key: str) -> bool:
    if not swarm_key:
        return False
    try:
        res = _command('swarm.session.quarantine_ownerless', {'swarm_key': swarm_key, 'now_ms': _now_ms()})
        return bool(res.get('changed')) if isinstance(res, dict) else False
    except Exception as e:
        logger.error('[SwarmPersist] quarantine_ownerless_session(%s) FAILED: %s', swarm_key, e, exc_info=True)
        return False


def _retirement_refusal(observation, error):
    if observation is None:
        return
    from lib.storage.errors import StorageError
    is_se = isinstance(error, StorageError)
    outcome = _life_rust("classify_retirement_outcome", is_error=True, is_storage_error=is_se,
                         retryable=bool(getattr(error, 'retryable', False)),
                         code=str(getattr(error, 'code', '') or ''), ack=None)
    if outcome is not None:
        observation['outcome'] = outcome


def _retirement_ack(observation, ack):
    if observation is None:
        return
    outcome = _life_rust("classify_retirement_outcome", is_error=False, is_storage_error=False,
                         retryable=False, code="", ack=ack if isinstance(ack, dict) else None)
    if outcome is not None:
        observation['outcome'] = outcome


def delete_session(swarm_key: str, *, observation=None) -> None:
    if not swarm_key:
        return
    if observation is not None:
        observation.update(requested=True, outcome='unknown', scope='key_only')
    try:
        _retirement_ack(observation, _command('swarm.session.delete', {'swarm_key': swarm_key}))
    except Exception as e:
        _retirement_refusal(observation, e)
        logger.warning('[SwarmPersist] delete_session failed')


def save_agent(swarm_key: str, agent_id: str, *, role: str, objective: str, status: str,
               messages: list, result: dict | None = None, rounds_used: int = 0,
               delivered: bool | None = None, required: bool = False, task: dict | None = None,
               cancellable: bool = True, checkpoint_id: str = '', run_id: str = '',
               checkpoint_writer_epoch: int = 0) -> dict | None:
    if not swarm_key or not agent_id:
        return None
    payload = {
        'swarm_key': swarm_key, 'agent_id': agent_id, 'role': role, 'objective': objective,
        'status': status, 'messages': messages or [], 'result': result or {},
        'rounds_used': rounds_used, 'delivered': delivered, 'now_ms': _now_ms(),
        **({'checkpoint_id': checkpoint_id} if checkpoint_id else {}),
    }
    try:
        payload.update(_checkpoint_writer_fields(run_id, checkpoint_writer_epoch))
        response = _command('swarm.agent.save', payload, task=task if required else None, cancellable=cancellable)
        if 'run_id' in payload and (not isinstance(response, dict) or response.get('saved') is not True):
            from lib.storage.errors import StorageError
            raise StorageError('database_protocol_error', 'Exact swarm checkpoint not acknowledged')
        return dict(response) if isinstance(response, dict) else {}
    except Exception as e:
        logger.error('[SwarmPersist] save_agent(%s/%s) FAILED: %s', swarm_key, agent_id, e, exc_info=True)
        if required:
            raise
        return None


def append_agent_checkpoint(swarm_key: str, agent_id: str, *, base_checkpoint_id: str,
                            base_message_count: int, checkpoint_id: str, messages: list,
                            result: dict, status: str, rounds_used: int, task: dict,
                            cancellable: bool = True, run_id: str = '',
                            checkpoint_writer_epoch: int = 0) -> bool:
    from lib.storage.errors import StorageError
    try:
        response = _command('swarm.agent.append', {
            'swarm_key': swarm_key, 'agent_id': agent_id,
            **_checkpoint_writer_fields(run_id, checkpoint_writer_epoch),
            'base_checkpoint_id': base_checkpoint_id, 'base_message_count': base_message_count,
            'checkpoint_id': checkpoint_id, 'messages': messages, 'result': result,
            'status': status, 'rounds_used': rounds_used, 'now_ms': _now_ms(),
        }, task=task, cancellable=cancellable)
    except StorageError as error:
        if error.code != 'unknown_operation':
            raise
        return False
    return isinstance(response, dict) and response.get('appended') is True


def mark_agent_checkpoint(swarm_key: str, agent_id: str, *, rounds_used: int, result: dict,
                          task: dict | None = None, run_id: str = '',
                          checkpoint_writer_epoch: int = 0) -> bool:
    response = _command('swarm.agent.checkpoint.mark', {
        'swarm_key': swarm_key, **_checkpoint_writer_fields(run_id, checkpoint_writer_epoch),
        'agent_id': agent_id, 'rounds_used': rounds_used, 'result': result, 'now_ms': _now_ms(),
    }, task=task)
    return isinstance(response, dict) and response.get('marked') is True


def mark_delivered(swarm_key: str, agent_ids, *, task_id: str, checkpoint_writer_epoch: int = 0) -> bool:
    if not task_id or not swarm_key:
        return False
    ids = [str(a) for a in (agent_ids or ())]
    if not ids:
        return True
    try:
        res = _command('swarm.agents.acknowledge_results', {
            'swarm_key': swarm_key, 'task_id': task_id, 'agent_ids': ids,
            **({'checkpoint_writer_epoch': checkpoint_writer_epoch} if checkpoint_writer_epoch else {}),
        })
        return isinstance(res, dict) and res.get('acknowledged') is True
    except Exception as e:
        logger.warning('[SwarmPersist] mark_delivered(%s) failed: %s', swarm_key, e)
        return False


class SqlSessionSnapshot(dict):
    """In-process provenance of a loaded SQL snapshot; no new durable field."""


def load_session(swarm_key: str, *, required: bool = False, include_agents: bool = True,
                 agent_id: str | None = None, identity: dict | None = None) -> dict | None:
    if not swarm_key:
        return None
    from lib.storage.client import StorageClient
    from lib.storage.errors import StorageError
    try:
        storage = _storage()
        if agent_id is not None:
            return _load_agent_state(storage, swarm_key, agent_id)
        row = storage.query('swarm.session.get', {'swarm_key': swarm_key, 'include_agents': False})
        if not isinstance(row, dict):
            return None
        if identity is not None and run_identity(swarm_key, row) != identity:
            return None
        if not include_agents:
            return row
        agents: list[dict] = []
        cut = {'swarm_key': swarm_key}
        exact_cut = 'checkpoint_writer_epoch' in row
        if exact_cut:
            cut.update(user_id=run_identity(swarm_key, row)['owner_id'],
                       expected_task_id=row['task_id'], expected_updated_at=row['updated_at'])
        page_request = cut
        while True:
            page = storage.query('swarm.agents.page', page_request)
            chk = _exec_rust(
                "validate_agent_page_response", page=page if isinstance(page, dict) else None,
                exact_cut=exact_cut, prev_snapshot_cut=cut.get('snapshot_cut'),
                prev_after=page_request.get('after_agent_id'),
            )
            if not chk.get("ok"):
                raise StorageError('database_protocol_error', chk.get("message") or 'Invalid swarm agent page')
            info = chk["result"]
            if exact_cut and info.get("snapshot_cut") is not None:
                cut = {**cut, 'snapshot_cut': info["snapshot_cut"]}
            agents.extend(page['agents'])
            cursor = info.get("next_cursor")
            if cursor is None:
                break
            page_request = {**cut, 'after_agent_id': cursor}
        if ('checkpoint_writer_epoch' in row or isinstance(storage, StorageClient)) and storage.query(
                'swarm.session.get', {'swarm_key': swarm_key, 'include_agents': False}) != row:
            raise StorageError('database_conflict', 'Swarm checkpoint cut changed during checkpoint read')
    except Exception as e:
        logger.warning('[SwarmPersist] load_session(%s) failed: %s', swarm_key, e)
        if required:
            raise
        return None
    snapshot = {**row, 'agents': agents}
    return SqlSessionSnapshot(snapshot) if isinstance(storage, StorageClient) else snapshot


def _load_agent_state(storage, swarm_key: str, agent_id: str) -> dict | None:
    from lib.storage.errors import StorageError
    row = storage.query('swarm.agent.state.get', {'swarm_key': swarm_key, 'agent_id': agent_id})
    chk = _life_rust("validate_agent_state_row", row=row if isinstance(row, dict) else None, agent_id=agent_id)
    if not chk.get("ok"):
        raise StorageError('database_protocol_error', chk.get("message") or 'Invalid swarm agent state')
    return chk["row"]


def list_resumable_session_keys() -> list[str]:
    from lib.storage.errors import StorageError
    res = _exec_rust("validate_resumable_rows", rows=_storage().query('swarm.resumable.list', {}))
    if not res.get("ok"):
        raise StorageError('database_protocol_error', res.get("message") or 'Invalid swarm resumable index response')
    return res["keys"]


def _run_result_key(owner_id: int, swarm_run_id: str, agent_id: str) -> str:
    return swarm_run_result_key(owner_id, swarm_run_id, agent_id)


def save_run_result(*, owner_id: int, tenant_id, conversation_id: str, swarm_key: str,
                    swarm_run_id: str, agent_id: str, role: str, objective: str,
                    status: str, result: dict, checkpoint_writer_epoch: int = 0) -> bool:
    owner = require_user_id(owner_id, context='swarm run result')
    if not swarm_run_id or not agent_id:
        raise ValueError('swarm run result requires swarm_run_id and agent_id')
    value = _exec_rust(
        "build_run_result_record", owner=int(owner), tenant_id=tenant_id,
        conversation_id=conversation_id or '', swarm_key=swarm_key or '',
        swarm_run_id=swarm_run_id, agent_id=agent_id, role=role or '', objective=objective or '',
        status=status or 'unknown', result=result if isinstance(result, dict) else {},
        recorded_at_ms=int(_now_ms()), format=SWARM_RUN_RESULT_FORMAT,
    )
    try:
        _command('record.put', {
            'namespace': SWARM_RUN_RESULT_NAMESPACE,
            'key': _run_result_key(owner, swarm_run_id, agent_id), 'value': value,
            **({'checkpoint_writer_epoch': checkpoint_writer_epoch} if checkpoint_writer_epoch else {}),
        })
        return True
    except Exception as e:
        logger.error('[SwarmPersist] save_run_result(%s/%s) FAILED: %s', swarm_run_id, agent_id, e, exc_info=True)
        return False


def load_run_result(*, owner_id: int, swarm_run_id: str, agent_id: str) -> dict | None:
    from lib.storage.errors import StorageError
    owner = require_user_id(owner_id, context='swarm run result')
    row = _storage().query('record.get', {
        'namespace': SWARM_RUN_RESULT_NAMESPACE, 'key': _run_result_key(owner, swarm_run_id, agent_id),
    })
    if row is None:
        return None
    chk = _exec_rust(
        "validate_run_result_record", row=row if isinstance(row, dict) else None,
        format=SWARM_RUN_RESULT_FORMAT, owner=int(owner), swarm_run_id=swarm_run_id, agent_id=agent_id,
    )
    if not chk.get("ok"):
        raise StorageError('database_integrity', chk.get("message") or 'Invalid swarm run result record')
    return chk["value"]


def dispose_run(identity: dict, disposition: str, *, checkpoint_writer_epoch: int | None = None,
                observation=None) -> bool:
    key = identity['swarm_key']
    row = load_session(key, required=True, identity=identity)
    epoch = checkpoint_writer_epoch
    if row is not None:
        observed_epoch = row.get('checkpoint_writer_epoch', 0)
        if epoch is not None and epoch != observed_epoch:
            return False
        epoch = observed_epoch
        if not _archive_snapshot(key, row):
            return False
    elif epoch is None and disposition != 'stop':
        previous = read_lifecycle(identity)
        if previous and previous.get('disposition'):
            epoch = previous.get('checkpoint_writer_epoch', 0)
    if observation is not None:
        observation.update(requested=True, outcome='unknown', scope='exact_run')
    try:
        ack = _command(SWARM_DELETE_EXACT_OPERATION, {
            **identity, 'disposition': disposition,
            **({'checkpoint_writer_epoch': epoch} if epoch and disposition != 'stop' else {}),
        })
    except Exception as error:
        _retirement_refusal(observation, error)
        raise
    receipt = read_lifecycle(identity)
    chk = _life_rust("check_dispose_run_receipt", receipt=receipt, identity=identity, disposition=disposition)
    if chk["identity_matches"]:
        _retirement_ack(observation, ack)
    return bool(chk["ok"])


def archive_session_results(swarm_key: str, *, correlation: dict | None = None) -> bool:
    try:
        row = load_session(swarm_key, required=True)
    except Exception as exc:
        logger.warning('[SwarmPersist] archive_session_results(%s) cannot read session: %s', swarm_key, exc)
        return False
    return True if row is None else _archive_snapshot(swarm_key, row, correlation=correlation)


def _archive_snapshot(swarm_key: str, row: dict, *, correlation: dict | None = None) -> bool:
    config = row.get('config') if isinstance(row.get('config'), dict) else {}
    try:
        owner = require_user_id(config.get('user_id'), context='swarm run archive')
    except ValueError:
        return False
    plan = _exec_rust("plan_archive_snapshot", swarm_key=swarm_key, row=row)
    if correlation is not None:
        correlation.update(owner=owner, conversation=row.get('conv_id'), run=row.get('task_id'))
    if not plan.get("valid"):
        return False
    recorded = not plan.get("has_invalid_agent", False)
    for entry in plan["entries"]:
        recorded = save_run_result(owner_id=owner, **entry) and recorded
    return recorded
