"""Historical Autopilot objective/budget compatibility helpers.

Pure objective extraction & VU progress budget transitions run single-path in
Rust (`tofu-tasks-core::policy_and_modes`).
"""

from __future__ import annotations

import uuid

from lib.goal_runs.run_pins import (
    _anchor_from_messages as _anchor_from_messages,
    _latest_stamped_run_id as _latest_stamped_run_id,
    _snapshot_has_unloaded_prefix as _snapshot_has_unloaded_prefix,
    _snapshot_pinned_run_id as _snapshot_pinned_run_id,
    clear_run_id as _clear_run_id,
    resolve_recent_run_id as _resolve_recent_run_id,
    resolve_run_anchor_turn_id as _resolve_run_anchor_turn_id,
    update_objective_from_receipt as _update_objective_from_receipt,
)
from lib.log import audit_log, get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

_VU_HISTORY_CAP = 6
_PROGRESS_LEDGER_CAP = 8


def _extract_objective(messages: list) -> str:
    """Return the original objective = the FIRST real user message text."""
    from lib.tasks_pkg.compaction._history import history_entries, user_text
    for message in messages or []:
        for entry in history_entries(message):
            if entry['kind'] == 'opening_request':
                return user_text(entry).strip()
    return str(_bridge.call(
        'policy_and_modes.extract_objective',
        {'messages': list(messages or ())},
        sanitize=True,
    ))


def _extract_objective_from_db(conv_id: str, *, user_id: int) -> str:
    """Return the objective derived from the PERSISTED conversation messages."""
    if not conv_id:
        return ''
    try:
        from lib.tasks_pkg.conv_message_builder._load import _load_messages_from_db
        raw = _load_messages_from_db(conv_id, user_id=user_id)
    except Exception as e:
        logger.debug('[Autopilot] objective DB read failed conv=%s: %s',
                     conv_id, e)
        return ''
    if not raw:
        return ''
    return _extract_objective(raw)


def _get_or_persist_objective(
    conv_id: str,
    messages: list,
    *,
    user_id: int,
) -> str:
    """Resolve the pinned autopilot objective for a conversation."""
    if not conv_id:
        return _extract_objective(messages)
    try:
        from lib.conversations import update_conversation_settings
        out = {'objective': ''}

        def _mut(settings):
            existing = (settings.get('autopilotObjective') or '').strip()
            if existing:
                out['objective'] = existing
                return False
            objective = (_extract_objective_from_db(conv_id, user_id=user_id)
                         or _extract_objective(messages))
            out['objective'] = objective
            if not objective:
                return False
            settings['autopilotObjective'] = objective
            logger.info('[Autopilot] conv=%s pinned objective (%d chars)',
                        conv_id, len(objective))
            return None

        res = update_conversation_settings(
            conv_id, _mut, user_id=user_id, notify=False)
        if res is None:
            return _extract_objective(messages)
        return out['objective']
    except Exception as e:
        logger.warning('[Autopilot] objective resolve failed conv=%s: %s — '
                       'deriving from live messages', conv_id, e)
        return _extract_objective(messages)


def _get_or_persist_run_id(conv_id: str, *, user_id: int) -> str:
    """Resolve the immutable autopilot run id for a conversation."""
    new_id = 'ar-' + uuid.uuid4().hex[:12]
    if not conv_id:
        return new_id
    try:
        from lib.conversations import update_conversation_settings
        out = {'id': new_id}

        def _mut(settings):
            existing = (settings.get('autopilotRunId') or '').strip()
            if existing:
                out['id'] = existing
                return False
            settings['autopilotRunId'] = new_id
            logger.info('[Autopilot] conv=%s minted runId=%s', conv_id, new_id)
            return None

        res = update_conversation_settings(
            conv_id, _mut, user_id=user_id, notify=False)
        if res is None:
            return new_id
        return out['id']
    except Exception as e:
        logger.warning('[Autopilot] runId resolve failed conv=%s: %s — '
                       'using ephemeral id', conv_id, e)
        return new_id


def _record_vu_turn_and_check_budget(
    conv_id: str,
    vu_text: str,
    *,
    user_id: int,
    targets: list | None = None,
) -> dict:
    """Increment the run's VU turn count + append its request text, then verdict."""
    out = {'stop': False, 'reason': '', 'turn': 0}
    if not conv_id:
        return out
    try:
        from lib.agent_verdict import autopilot_max_turns, parse_progress
        from lib.conversations import update_conversation_settings

        max_turns = autopilot_max_turns()
        resolved, _remaining = parse_progress(vu_text)

        def _mut(settings):
            hist = settings.get('autopilotVuHistory')
            ledger = settings.get('autopilotProgress')
            res = _bridge.call(
                'policy_and_modes.update_vu_turn_budget',
                {
                    'prev_count': int(settings.get('autopilotTurnCount') or 0),
                    'prev_history': hist if isinstance(hist, list) else [],
                    'prev_ledger': ledger if isinstance(ledger, list) else [],
                    'vu_text': vu_text or '',
                    'resolved': resolved,
                    'targets': [str(t) for t in (targets or []) if t],
                    'max_turns': int(max_turns or 0),
                },
                sanitize=True,
            )
            settings['autopilotTurnCount'] = res['autopilotTurnCount']
            settings['autopilotVuHistory'] = res['autopilotVuHistory']
            settings['autopilotProgress'] = res['autopilotProgress']
            out['turn'] = res['turn']
            out['stop'] = res['stop']
            out['reason'] = res['reason']
            return None

        res = update_conversation_settings(
            conv_id, _mut, user_id=user_id, notify=False)
        if res is None:
            return {'stop': False, 'reason': '', 'turn': 0}
        if out['stop']:
            logger.warning('[Autopilot] conv=%s run budget guard fired: '
                           'reason=%s turn=%d (max_turns=%s)',
                           conv_id, out['reason'], out['turn'], max_turns)
            audit_log('autopilot_budget_stop', conv_id=conv_id,
                      reason=out['reason'], turn=out['turn'], max_turns=max_turns)
        return out
    except Exception as e:
        logger.warning('[Autopilot] budget check failed conv=%s: %s — '
                       'failing open (no stop)', conv_id, e)
        return {'stop': False, 'reason': '', 'turn': 0}


__all__ = [
    '_VU_HISTORY_CAP',
    '_PROGRESS_LEDGER_CAP',
    '_extract_objective',
    '_extract_objective_from_db',
    '_get_or_persist_objective',
    '_update_objective_from_receipt',
    '_get_or_persist_run_id',
    '_record_vu_turn_and_check_budget',
    '_clear_run_id',
    '_resolve_recent_run_id',
    '_resolve_run_anchor_turn_id',
]
