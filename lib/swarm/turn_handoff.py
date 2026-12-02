"""Parent-turn handoff for conversation-owned background swarms (Rust-backed deps)."""

from __future__ import annotations

from lib import agent_inbox
from lib.identity import require_user_id
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.delivery import current_result_hints

logger = get_logger(__name__)
_rec = _rust_op("recovery")


def prepare_swarm_turn_end(
    task: dict, *, user_id: int, finish_reason: str,
) -> None:
    """Detach without consuming evidence; an explicit Stop only signals work."""
    from lib.swarm.integration import (
        SWARM_AUTOCONTINUE_ENABLED,
        get_active_session,
        swarm_key_for,
    )

    owner_id = require_user_id(user_id, context='swarm parent handoff')
    key = swarm_key_for(task)
    session = get_active_session(key)
    if session is None or session.user_id != owner_id:
        return
    if task.get('aborted'):
        if task.get('_abort_reason') == 'server_shutdown':
            session.suspend_for_restart()
            return
        session.abort()
        agent_inbox.clear(key, modes=['swarm-update'])
        task.pop('_waiting_on', None)
        return

    if task.get('error') or finish_reason not in {'stop', 'end_turn', 'incomplete'}:
        task.pop('_waiting_on', None)
        return
    status = session.get_status()
    presented = task.get('_swarm_inject_pending') or []
    unread = sorted({str(item.get('agent_id') or '') for item in current_result_hints(key,
        [*agent_inbox.pending_items(key, modes=['swarm-update']), *presented])})
    waiting = _rec(
        "compute_delivery_dependencies",
        status_map=status,
        unread_ids=unread,
        is_terminated=bool(session.is_terminated),
        swarm_key=key,
        autocontinue_enabled=bool(SWARM_AUTOCONTINUE_ENABLED),
    )
    if not waiting:
        task.pop('_waiting_on', None)
        return
    logger.info('[Swarm:%s] parent turn ended with %d unresolved delivery dependencies',
                key, waiting['totalAgents'])
    task['_waiting_on'] = waiting


def resume_swarm_after_turn(task: dict, *, user_id: int) -> None:
    from lib.swarm.integration import get_active_session, swarm_key_for
    owner_id = require_user_id(user_id, context='swarm parent continuation')
    if not task.get('convId') or task.get('aborted'):
        return
    key = swarm_key_for(task)
    session = get_active_session(key)
    if (session is None or session.user_id != owner_id
            or not (session.is_terminated or getattr(session, 'delivery_dependencies_settled', False))):
        return
    if not current_result_hints(key, agent_inbox.pending_items(key, modes=['swarm-update'])):
        return
    if session.on_settled is not None:
        session.on_settled()


def own_detached_swarm(context, *, resume: bool) -> None:
    try:
        if resume:
            from lib.swarm.integration import resume_detached_swarm_for_claim
            resume_detached_swarm_for_claim(context)
        hold_detached_swarm(context)
    except Exception:
        logger.error('[Swarm] detached work of %s could not keep its worker claim',
                     context.claim.task_id, exc_info=True)


def hold_detached_swarm(context) -> None:
    from lib.swarm.integration import detached_swarm_unfinished, sessions_holding_parent
    import lib.tasks_pkg.manager as manager
    while sessions := sessions_holding_parent(context.claim.task_id):
        for session in sessions:
            session.wait_terminated()
    if context.shutdown_event is None or not manager.task_admission_closed():
        return
    try:
        unfinished = detached_swarm_unfinished(context)
    except Exception:
        logger.warning('[Swarm] retained session of %s is unreadable at shutdown; '
                       'deferring its claim', context.claim.task_id, exc_info=True)
        unfinished = True
    if unfinished:
        context.shutdown_event.wait()
