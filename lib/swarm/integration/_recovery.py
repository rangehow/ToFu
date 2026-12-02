"""Scoped recovery projection; checkpoints own outcomes, logs are evidence only (Rust-backed)."""

from __future__ import annotations

from lib.identity import require_user_id, tenant_scope
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.integration._config import swarm_key_for
from lib.swarm.integration._logs import _read_agent_log
from lib.tasks_pkg.manager import task_user_id

logger = get_logger(__name__)
_rec = _rust_op("recovery")


def recover_agent_result(agent_id: str, *, task_id: str,
                         task: dict | None,
                         swarm_run_id: str = '') -> dict | None:
    """Read only this owner's conversation (or exact task) recovery evidence."""
    try:
        owner = task_user_id(task)
    except ValueError:
        return None
    from lib.swarm import persistence

    key = swarm_key_for(task)
    try:
        row = persistence.load_session(key)
        if row is None and key != task_id:
            row = persistence.load_session(task_id)
    except Exception:
        logger.warning('[Swarm:%s] recovery checkpoint unavailable', task_id,
                       exc_info=True)
        row = None

    checkpoint = None
    source_task_id = task_id
    if row is not None:
        if not isinstance(row, dict):
            return None
        config = row.get('config')
        if not isinstance(config, dict):
            return None
        try:
            if require_user_id(config.get('user_id'), context='swarm recovery') != owner:
                return None
        except ValueError:
            return None
        conv_id = task.get('convId') or ''
        if (conv_id and row.get('conv_id') != conv_id) or (
                not conv_id and row.get('task_id') != task_id):
            return None
        parent_cfg = config.get('parent_cfg') or {}
        tenant_id = task.get('_tenant_id', (task.get('config') or {}).get('_tenant_id'))
        if not isinstance(parent_cfg, dict) or (
                tenant_scope(parent_cfg.get('_tenant_id')) != tenant_scope(tenant_id)):
            return None
        if swarm_run_id and row.get('task_id') != swarm_run_id:
            row = None
    if row is not None:
        agents = row.get('agents')
        matches = [a for a in agents if isinstance(a, dict)
                   and a.get('agent_id') == agent_id] if isinstance(agents, list) else []
        if len(matches) > 1:
            return None
        if matches:
            checkpoint = matches[0]
            source_task_id = row.get('task_id') or task_id
    if not checkpoint and swarm_run_id and swarm_run_id != task_id:
        return None

    result = (checkpoint or {}).get('result')
    answer = result.get('final_answer') if isinstance(result, dict) else ''
    answer = answer if isinstance(answer, str) else ''
    log = _read_agent_log(source_task_id, agent_id) if not answer else None
    return _rec(
        "project_recovered_agent_result",
        agent_id=agent_id,
        source_task_id=source_task_id,
        checkpoint=checkpoint,
        log_text=log[0] if log is not None else None,
    )


def recover_run_result(agent_id: str, *, swarm_run_id: str, task_id: str,
                       task: dict | None) -> dict | None:
    """Project one durable run result of this owner's conversation (or task)."""
    try:
        owner = task_user_id(task)
    except ValueError:
        return None
    from lib.swarm import persistence

    record = persistence.load_run_result(
        owner_id=owner, swarm_run_id=swarm_run_id, agent_id=agent_id)
    if record is None:
        return None
    conv_id = task.get('convId') or ''
    if (conv_id and record.get('conversationId') != conv_id) or (
            not conv_id and record.get('swarmKey') != task_id):
        return None
    tenant_id = task.get('_tenant_id', (task.get('config') or {}).get('_tenant_id'))
    if tenant_scope(record.get('tenantId')) != tenant_scope(tenant_id):
        return None
    return _rec(
        "project_recovered_run_result",
        record=record,
        agent_id=agent_id,
        swarm_run_id=swarm_run_id,
    )
