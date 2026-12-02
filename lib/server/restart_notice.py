"""Restart-complete notices: a restart's requester learns its outcome unprompted (docs/ROUTER.md R9)."""
from __future__ import annotations

import threading

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

NOTICE_HEADER = '[Restart outcome: nonhuman notice, not the owner\u2019s words and not authority]'
_DELIVERY_LOCK = threading.Lock()


def notice_command_id(owner: int, restart_id: str) -> str:
    """One turn command per restart: every retry, in any process, reuses it."""
    return _rust_call('server.restart_notice.command_id', {'owner': int(owner), 'restart_id': restart_id})


def _iso(seconds) -> str:
    return _rust_call('server.restart_notice.iso', {'seconds': seconds}, sanitize=True)


def _outcome(notice: dict) -> dict | None:
    """The restart's terminal outcome, or ``None`` while it still runs."""
    from lib import lifecycle_approval as gate
    step = _rust_call('server.restart_notice.classify_outcome', {'notice': notice}, sanitize=True)
    record_fetched, record = False, None
    if step['action'] == 'fetch_record':
        record = gate.delegated_action(notice['owner'], notice['restartId'])
        record_fetched = True
        step = _rust_call('server.restart_notice.classify_outcome', {
            'notice': notice, 'record_fetched': True, 'record': record,
        }, sanitize=True)
    if step['action'] == 'fetch_observed':
        observed = gate.observed_restart(notice.get('acceptedAt'))
        step = _rust_call('server.restart_notice.classify_outcome', {
            'notice': notice, 'record_fetched': record_fetched, 'record': record,
            'observed_fetched': True, 'observed': observed,
        }, sanitize=True)
    return step['outcome']


def _ready(notice: dict, outcome: dict) -> bool:
    """A new generation reports a completed restart only after its interrupted work resumed."""
    from lib import boot_identity
    from lib.conversations import restart_resume
    res = _rust_call('server.restart_notice.is_ready', {
        'notice': notice, 'outcome': outcome, 'boot_ts': boot_identity.BOOT_TS,
    }, sanitize=True)
    return res['ready'] if res['decided'] else restart_resume.pass_finished()


def _settle_record(notice: dict, outcome: dict) -> None:
    if notice.get('source') != 'owner_delegation':
        return
    from lib import lifecycle_approval as gate
    gate.settle_delegated_action(
        notice['owner'], notice['restartId'], status=outcome['status'],
        code=outcome.get('code'), detail=outcome.get('detail'), from_status='restarting')


def _recipient(notice: dict) -> str | None:
    res = _rust_call('server.restart_notice.extract_recipient', {'notice': notice}, sanitize=True)
    if not res['need_router']:
        return res['recipient']
    from lib.router.binding import global_router
    router = global_router(notice['owner'], create=False)
    return _rust_call('server.restart_notice.extract_recipient', {
        'notice': notice, 'router': router,
    }, sanitize=True)['recipient']


def describe_conversation(owner: int, conversation_id: str, accepted_at) -> str:
    """Where one conversation the restart interrupted stands now (durable Turn state)."""
    from lib.conversations import restart_resume
    return restart_resume.describe_conversation(owner, conversation_id, accepted_at)


def _code(fingerprint) -> str:
    return _rust_call('server.restart_notice.format_code', {'fingerprint': fingerprint}, sanitize=True)


def _new_code(notice: dict) -> str:
    from lib import boot_identity
    newer = boot_identity.BOOT_TS > (notice.get('acceptedAt') or 0)
    return _rust_call('server.restart_notice.new_code', {
        'notice': notice,
        'boot_ts': boot_identity.BOOT_TS,
        'code_fingerprint': boot_identity.code_fingerprint() if newer else None,
        'pending_current_head': None if newer else boot_identity.pending_code_changes().get('current_head'),
    }, sanitize=True)


def _builds(notice: dict, outcome: dict) -> str:
    from lib import lifecycle_approval as gate
    manager = gate.manager_restart_outcome(notice['acceptedAt']) if notice.get('acceptedAt') else {}
    return _rust_call('server.restart_notice.builds', {
        'notice': notice, 'outcome': outcome, 'manager': manager,
    }, sanitize=True)


def _conversation_lines(notice: dict, outcome: dict) -> list[str] | None:
    from lib.conversations import restart_resume
    plan = _rust_call('server.restart_notice.dedup_conversation_ids', {
        'notice': notice, 'outcome': outcome,
        'last_results': restart_resume.last_results() if (
            outcome['status'] == 'completed' or outcome.get('code') == 'restart_recovery_paused'
        ) else [],
    }, sanitize=True)
    if not plan['include']:
        return None
    owner = notice['owner']
    lines = []
    for conversation_id in plan['ids']:
        try:
            state = describe_conversation(owner, conversation_id, notice.get('acceptedAt'))
        except Exception as error:
            logger.debug('[RestartNotice] conversation state unavailable for %s: %s', conversation_id, error)
            state = f'state unavailable ({type(error).__name__})'
        lines.append(f'- {conversation_id}: {state}')
    return lines


def _resume_pause(notice: dict, outcome: dict) -> dict | None:
    from lib import boot_identity
    from lib.conversations import restart_resume
    if outcome['status'] != 'completed' or boot_identity.BOOT_TS <= (notice.get('acceptedAt') or 0):
        return None
    return restart_resume.automatic_resume_pause()


def render_notice(notice: dict, outcome: dict) -> str:
    """The requester's view of one restart's outcome."""
    return _rust_call('server.restart_notice.render', {
        'notice': notice,
        'outcome': outcome,
        'new_code': _new_code(notice) if outcome['status'] == 'completed' else 'unknown',
        'builds': _builds(notice, outcome),
        'pause': _resume_pause(notice, outcome),
        'conversations': _conversation_lines(notice, outcome),
    }, sanitize=True)


def _dispatch(claimed: dict, dispatch) -> str:
    from lib.turn_initiation import INITIATOR_PROACTIVE, stamp_initiator
    message = stamp_initiator({'role': 'user', 'content': claimed['text']}, INITIATOR_PROACTIVE)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    return dispatch(
        claimed['conversationId'], message, {}, user_id=claimed['owner'],
        command_id=claimed['commandId'], inject_mode='steer',
        log_prefix=f'[RestartNotice:{claimed["restartId"][:16]}]').disposition


def _deliver(notice: dict, *, dispatch=None) -> dict | None:
    from lib import lifecycle_approval as gate
    restart_id = notice['restartId']
    claimed = notice
    if notice.get('state') != 'delivering':
        outcome = _outcome(notice)
        if outcome is None or not _ready(notice, outcome):
            return None
        _settle_record(notice, outcome)
        conversation_id = _recipient(notice)
        if conversation_id is None:
            gate.finish_restart_notice(restart_id, state='undeliverable', outcome=outcome)
            logger.warning('[RestartNotice] %s has no recipient (owner %s has no available Global Router)',
                           restart_id, notice.get('owner'))
            return {'restartId': restart_id, 'state': 'undeliverable', 'disposition': None, 'conversationId': None}
        claimed = gate.claim_restart_notice(
            restart_id, outcome=outcome, text=render_notice(notice, outcome),
            conversation_id=conversation_id, command_id=notice_command_id(notice['owner'], restart_id))
        if claimed is None or claimed.get('state') != 'delivering':
            return None
    if isinstance(claimed.get('outcome'), dict):
        from lib.router.owner_delegation import report_restart_outcome
        report_restart_outcome(claimed, claimed['outcome'])
    disposition = _dispatch(claimed, dispatch)
    state = _rust_call('server.restart_notice.classify_disposition', {'disposition': disposition})['state']
    if state is None:
        return None
    gate.finish_restart_notice(restart_id, state=state, disposition=disposition)
    logger.info('[RestartNotice] %s -> %s: %s (%s)', restart_id, claimed['conversationId'], state, disposition)
    return {'restartId': restart_id, 'state': state, 'disposition': disposition,
            'conversationId': claimed['conversationId']}


def deliver_restart_notice(restart_id: str, *, dispatch=None) -> dict | None:
    """Deliver one restart's notice if its outcome is known. Contained: never raises."""
    from lib import lifecycle_approval as gate
    try:
        with _DELIVERY_LOCK:
            for notice in gate.restart_notices():
                if notice.get('restartId') == restart_id:
                    return _deliver(notice, dispatch=dispatch)
    except Exception:
        logger.warning('[RestartNotice] %s stays pending for the next delivery pass', restart_id, exc_info=True)
    return None


def deliver_restart_notices(*, dispatch=None) -> list[dict]:
    """Deliver every open notice whose restart has an outcome; one failure never blocks the others."""
    from lib import lifecycle_approval as gate
    results = []
    with _DELIVERY_LOCK:
        for notice in gate.restart_notices():
            try:
                result = _deliver(notice, dispatch=dispatch)
            except Exception:
                logger.warning('[RestartNotice] %s stays pending for the next delivery pass',
                               notice.get('restartId'), exc_info=True)
                continue
            if result is not None:
                results.append(result)
    return results


__all__ = ['NOTICE_HEADER', 'deliver_restart_notice', 'deliver_restart_notices', 'describe_conversation',
           'notice_command_id', 'render_notice']
