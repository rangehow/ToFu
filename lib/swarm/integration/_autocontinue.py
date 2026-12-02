"""Turn-native continuation after a conversation-owned swarm settles (Rust-backed policy)."""

from __future__ import annotations

import time

from lib import agent_inbox
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.integration._state import (
    _autocontinue_inflight,
    _autocontinue_lock,
)

logger = get_logger(__name__)
_rec = _rust_op("recovery")


def _continuation_command_id(session, source_id: str) -> str:
    specs = [
        [str(spec.id), bool(spec.required_for_completion)]
        for spec in getattr(session, 'specs', ())
    ]
    return _rec("continuation_command_id", specs=specs, source_id=str(source_id))


def can_handoff_idle_wait(task: dict, source_id: str, ids: tuple[str, ...]) -> bool:
    import lib.swarm.integration as integration
    from lib.scheduler.conversation_dispatch import swarm_continuation_available
    from lib.storage.errors import StorageError
    from lib.swarm.restart_recovery import read_continuation_turns
    from lib.tasks_pkg.conversation_delivery import completion_conversation_id
    from lib.tasks_pkg.wait_interruption import PENDING_INPUT_MODES

    conv_id = completion_conversation_id(task)
    turn_id, attempt_id = task.get('_turnId'), task.get('_attemptId')
    if not (integration.SWARM_AUTOCONTINUE_ENABLED and conv_id and turn_id and attempt_id):
        return False
    session = integration.get_active_session(conv_id)
    if (session is None or session.user_id != task.get('_userId')
            or session.conv_id != conv_id or session.continuation_source != source_id
            or not session.wait_covers_pending_delivery(ids)):
        return False
    try:
        turns = read_continuation_turns(conv_id, user_id=session.user_id)['turns']
        tail = turns[-1] if turns else {}
        if (tail.get('turnId') != turn_id or tail.get('currentAttemptId') != attempt_id
                or tail.get('actor') != 'assistant' or tail.get('status') != 'running'):
            return False
        if not _durable_chain_allows(turns, _continuation_command_id(session, source_id),
                                     failure=True, live_parent_turn_id=turn_id):
            return False
        available = swarm_continuation_available(conv_id, user_id=session.user_id)
    except StorageError:
        logger.warning('[Swarm:%s] cannot verify idle wait continuation; keeping the turn live',
                       conv_id, exc_info=True)
        return False
    return (available and not task.get('aborted')
            and not agent_inbox.has_pending(conv_id, modes=PENDING_INPUT_MODES))


def _maybe_autocontinue(
    swarm_key: str,
    user_id: int,
    *,
    source_id: str,
    expected_writer=None,
) -> None:
    import lib.swarm.integration as integration

    if not integration.SWARM_AUTOCONTINUE_ENABLED or not swarm_key:
        return
    owner_id = int(user_id)
    if owner_id < 1:
        raise ValueError("Swarm auto-continuation requires an authenticated owner")
    if not source_id:
        raise ValueError("Swarm auto-continuation requires a stable source id")

    try:
        session = integration.get_active_session(swarm_key)
        if (session is None or session.user_id != owner_id
                or (expected_writer is not None and expected_writer != (
                    session.task_id, vars(session).get('_checkpoint_writer_epoch', 0)))):
            return
        if integration._key_is_live(swarm_key):
            return
        from lib.swarm.delivery import current_result_hints
        updates = [item for item in current_result_hints(swarm_key, agent_inbox.pending_items(
                       swarm_key, modes=['swarm-update']))
                   if item.get('swarm_run_id') == session.task_id]
        if not any(item.get('status') in ('completed', 'failed') for item in updates):
            logger.info("[Swarm:%s] auto-continuation skipped: no stamped success/failure evidence of run %s",
                        swarm_key, session.task_id)
            return

        with _autocontinue_lock:
            if swarm_key in _autocontinue_inflight:
                return
            _autocontinue_inflight.add(swarm_key)
        try:
            integration._start_autocontinue_turn(
                swarm_key, owner_id,
                command_id=_continuation_command_id(session, source_id),
            )
        finally:
            with _autocontinue_lock:
                _autocontinue_inflight.discard(swarm_key)
    except Exception:
        logger.error("[Swarm:%s] auto-continuation failed", swarm_key, exc_info=True)
        with _autocontinue_lock:
            _autocontinue_inflight.discard(swarm_key)


def _durable_chain_allows(turns: list[dict], command_id: str, *,
                          failure: bool, live_parent_turn_id: str | None = None) -> bool:
    """One wake per delivery frontier; one failure-bearing wake per human chain."""
    from lib.tasks_pkg.stream_handler._intent_stall import known_external_blocker
    from lib.turn_initiation import INITIATOR_HUMAN, resolve_turn_initiator
    from lib.turn_lifecycle import automatic_recovery_blocker

    annotated = []
    for t in turns:
        proj = t.get('projection') or {}
        sett = t.get('settlement') or {}
        err = sett.get('error') or proj.get('error')
        has_blocker = bool(
            t.get('actor') == 'assistant' and (
                automatic_recovery_blocker(err) is not None
                or t.get('_externalBlocker') is not None
                or known_external_blocker(proj) is not None
            )
        )
        annotated.append({
            **t,
            "_isHumanInitiator": (
                t.get('actor') == 'human'
                and resolve_turn_initiator(t) == INITIATOR_HUMAN
            ),
            "_hasRecoveryBlocker": has_blocker,
        })
    return bool(_rec(
        "durable_chain_allows",
        turns=annotated,
        command_id=str(command_id),
        failure=bool(failure),
        live_parent_turn_id=live_parent_turn_id,
    ))


def _start_autocontinue_turn(
    conversation_id: str,
    user_id: int,
    *,
    command_id: str,
) -> bool:
    """Dispatch an honest virtual-user/assistant pair through turn authority."""
    try:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
        from lib.swarm.delivery import current_result_hints
        from lib.swarm.restart_recovery import read_continuation_turns
        from lib.turn_initiation import INITIATOR_SWARM, stamp_initiator

        owner_id = int(user_id)
        page = read_continuation_turns(conversation_id, user_id=owner_id)
        turns = list(page.get("turns") or [])
        if not turns:
            return False
        updates = current_result_hints(conversation_id,
            agent_inbox.pending_items(conversation_id, modes=['swarm-update']))
        statuses = [str(item.get('status') or '') for item in updates]
        failure = 'failed' in statuses
        if not failure and 'completed' not in statuses:
            return False
        if not _durable_chain_allows(turns, command_id, failure=failure):
            logger.info('[Swarm:%s] continuation blocked by durable Stop, duplicate '
                        'frontier or non-automatic main-task recovery; updates retained',
                        conversation_id)
            return False
        parent_turn_id = turns[-1]['turnId']
        input_projection = _rec(
            "build_autocontinue_input_projection",
            statuses=statuses,
            command_id=command_id,
            now_ms=int(time.time() * 1000),
        )
        stamp_initiator(input_projection, INITIATOR_SWARM)
        dispatch = dispatch_scheduled_turn(
            conversation_id,
            input_projection,
            {},
            user_id=owner_id,
            command_id=command_id,
            log_prefix=f"[Swarm:{conversation_id}]",
            input_actor="virtual_user",
            input_kind="swarm_autocontinue_input",
            turn_kind="swarm_autocontinue_reply",
            parent_turn_id=parent_turn_id,
            require_parent_is_lane_tail=parent_turn_id is not None,
            require_parent_not_stopped=True,
            config_overrides={
                "_swarmAutoContinue": True,
                "schedulerEnabled": False,
            },
        )
        if dispatch.disposition != "started":
            logger.info("[Swarm:%s] auto-continuation stood down: %s",
                        conversation_id, dispatch.disposition)
            return False
        try:
            from lib.agent_core.push import push_event
            push_event(
                "swarm", conversation_id,
                {"type": "swarm_autocontinue_started", "convId": conversation_id,
                 "newTaskId": dispatch.task_id},
                user_id=owner_id,
            )
        except Exception:
            logger.debug("[Swarm:%s] start notification failed", conversation_id, exc_info=True)
        return True
    except Exception:
        logger.error("[Swarm:%s] auto-continuation dispatch failed", conversation_id, exc_info=True)
        return False


__all__ = [
    "_maybe_autocontinue",
    "_start_autocontinue_turn",
]
