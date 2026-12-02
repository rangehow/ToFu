"""Result acknowledgement at the shared verified-provider boundary (Rust-backed filtering)."""
from __future__ import annotations

from lib.swarm._rust_bridge import op as _rust_op

_rec = _rust_op("recovery")


def _writer_epoch(session) -> int:
    return vars(session).get('_checkpoint_writer_epoch', 0)


def _session_run_id(session) -> str:
    tid = getattr(session, 'task_id', None)
    return tid if isinstance(tid, str) else '\x00non_str_run_id'


def _matches_writer(item: dict, session) -> bool:
    return bool(_rec(
        "filter_delivery_hints",
        items=[item],
        expected_run_id=_session_run_id(session),
        expected_epoch=int(_writer_epoch(session)),
    ))


def acknowledge_presented_results(task: dict) -> bool:
    pending = task.get('_swarm_inject_pending') or []
    if not pending:
        return True
    from lib.swarm import persistence
    from lib.swarm.integration import get_active_session
    from lib.swarm.integration._config import swarm_key_for
    key = swarm_key_for(task)
    session = get_active_session(key)
    if session is not None and session.user_id != task.get('_userId'):
        raise ValueError('result acknowledgement belongs to another owner')
    if session is not None:
        pending = _rec(
            "filter_delivery_hints",
            items=pending,
            expected_run_id=_session_run_id(session),
            expected_epoch=int(_writer_epoch(session)),
        )
        if not pending:
            task.pop('_swarm_inject_pending', None)
            return True
        task['_swarm_inject_pending'] = pending
    elif any(item.get('swarm_run_id') for item in pending):
        return False
    ids = list(dict.fromkeys(str(item['agent_id']) for item in pending if item.get('agent_id')))
    if ids and not (task.get('_transientRuntime') or task.get('_invocationStorageFree')):
        epoch = pending[0].get('checkpoint_writer_epoch', 0)
        if session is None or not persistence.mark_delivered(key, ids, task_id=session.task_id,
                **({'checkpoint_writer_epoch': epoch} if epoch else {})):
            return False
    if session is not None:
        session.mark_results_delivered(ids)
    task.pop('_swarm_inject_pending', None)
    return True


def restore_unconsumed_results(task: dict) -> None:
    pending = task.get('_swarm_inject_pending') or []
    if not pending:
        return
    from lib import agent_inbox
    from lib.swarm.integration import get_active_session
    from lib.swarm.integration._config import swarm_key_for
    key = swarm_key_for(task)
    session = get_active_session(key)
    if session is not None and session.user_id != task.get('_userId'):
        raise ValueError('result restoration belongs to another owner')
    if session is not None:
        matching = _rec(
            "filter_delivery_hints",
            items=pending,
            expected_run_id=_session_run_id(session),
            expected_epoch=int(_writer_epoch(session)),
        )
        session.restore_unconsumed_results([item['agent_id'] for item in matching if item.get('agent_id')])
    restored = 0
    try:
        for item in tuple(pending):
            if session is not None and not _matches_writer(item, session):
                restored += 1
                continue
            agent_inbox.enqueue(key, item.get('value') or '', mode='swarm-update',
                                priority=item.get('priority') or 'later',
                                agent_id=item.get('agent_id') or '',
                                extra={'status': item.get('status') or '',
                                       'swarm_run_id': item.get('swarm_run_id') or '',
                                       'checkpoint_writer_epoch': item.get('checkpoint_writer_epoch', 0)})
            restored += 1
    finally:
        del pending[:restored]
        if task.get('_swarm_inject_pending') is pending and not pending:
            task.pop('_swarm_inject_pending', None)


def stage_tool_results(task: dict, session, payloads: list[dict]) -> None:
    if session.user_id != task.get('_userId'):
        raise ValueError('result presentation belongs to another owner')
    from lib.agent_inbox import format_swarm_update
    pending = task.setdefault('_swarm_inject_pending', [])
    epoch = int(_writer_epoch(session))
    matching = _rec(
        "filter_delivery_hints",
        items=pending,
        expected_run_id=_session_run_id(session),
        expected_epoch=epoch,
    )
    known = {item.get('agent_id') for item in matching}
    for row in payloads:
        identity = row['agent_id']
        if identity in known:
            continue
        known.add(identity)
        value = format_swarm_update(
            agent_id=row['agent_id'], swarm_run_id=session.task_id,
            role=row.get('role') or 'general',
            status=row.get('status') or 'completed', elapsed_seconds=row.get('elapsed') or 0,
            tokens=row.get('tokens') or 0, result=row.get('result') or row.get('final_answer') or '',
            output_file=row.get('output_file') or '', error=row.get('error') or '')
        pending.append({'agent_id': row['agent_id'], 'swarm_run_id': session.task_id,
                        'checkpoint_writer_epoch': epoch,
                        'status': row.get('status') or 'completed', 'value': value, 'priority': 'later'})


def current_result_hints(key, items):
    if not items:
        return items
    from lib.swarm.integration import get_active_session
    session = get_active_session(key)
    if session is None:
        from lib.swarm import persistence
        header = persistence.load_session(key, include_agents=False) if any(
            item.get('swarm_run_id') for item in items) else None
        return _rec(
            "filter_delivery_hints",
            items=list(items),
            expected_run_id=header.get('task_id') if header is not None else None,
            expected_epoch=int(header.get('checkpoint_writer_epoch', 0)) if header is not None else 0,
        )
    identity = vars(session).get('_sql_run_identity')
    if identity is not None:
        from lib.swarm import persistence
        row = persistence.load_session(key, identity=identity, include_agents=False)
        if row is None or row.get('checkpoint_writer_epoch', 0) != _writer_epoch(session):
            return []
    return _rec(
        "filter_delivery_hints",
        items=list(items),
        expected_run_id=_session_run_id(session),
        expected_epoch=int(_writer_epoch(session)),
    )
